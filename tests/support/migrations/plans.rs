//! Helpers to plan and run through a given connection, used by the UNIQUE and the
//! privileges tests. They check that a plan applies and the database reads back as the
//! target, or that it stops with the given conflicts and changes nothing. Also the
//! tables both kinds of tests use.

use super::*;
use crate::support::Backend;
use crate::support::test_db::TestDb;
use canyon_migrations::model::TableDef;
use canyon_migrations::planning::{Conflict, Decisions};
use canyon_migrations::report::RenderedOp;
use canyon_migrations::runner::ApplyOptions;
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseConnector, DbConnection};
use canyon_sql::migrations::{MigrationError, Report, Target, plan_models_with, run_models_with};

/// Runs each statement as written. On SQL Server `VARCHAR(` becomes `NVARCHAR(`, because
/// that's what Canyon creates for a text column there.
pub(crate) async fn exec(db: &TestDb, statements: &[&str]) -> CanyonResult<()> {
    for sql in statements {
        let sql = match db.backend() {
            Backend::Mssql => sql.replace("VARCHAR(", "NVARCHAR("),
            _ => (*sql).to_owned(),
        };
        db.conn().execute(&sql, &[]).await?;
    }
    Ok(())
}

/// Checks the statement fails because a key refuses the row: a foreign key, UNIQUE or
/// primary key violation. Any other error (a typo, a NOT NULL) fails the check.
pub(crate) async fn refused(db: &TestDb, sql: &str) {
    let Err(err) = db.conn().execute(sql, &[]).await else {
        panic!("the database took `{sql}`");
    };
    let text = canyon_sql::core::error_chain(&err);
    let by_a_key = match db.backend() {
        // 23503 foreign key, 23505 unique
        Backend::Pg => {
            text.contains("violates foreign key constraint")
                || text.contains("violates unique constraint")
        }
        // 547 foreign key (also CHECK, but Canyon makes none), 2627 / 2601 unique
        Backend::Mssql => ["(code: 547,", "(code: 2627,", "(code: 2601,"]
            .iter()
            .any(|c| text.contains(c)),
        // 1452 foreign key, 1062 duplicate
        Backend::Mysql => text.contains("(1452)") || text.contains("(1062)"),
    };
    assert!(by_a_key, "`{sql}` failed, but not on a key: {text}");
}

/// The default decisions, with `allow_destructive` as given.
pub(crate) fn decisions(allow_destructive: bool) -> Decisions {
    Decisions::from_config(allow_destructive, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS)
}

/// `conn` as the only target, called `uniques`. Destructive changes are allowed if `d` allows them.
pub(crate) fn target_on<'a>(conn: &'a DatabaseConnector, d: &Decisions) -> [Target<'a>; 1] {
    let mut s = settings(5);
    s.allow_destructive = d.allow_destructive;
    [target_of("uniques", conn, s)]
}

/// The ops of the plan, or its conflicts, planned through `conn`, a connection to `db`.
/// We leave out the creation of Canyon's own tables.
pub(crate) async fn plan_on(
    conn: &DatabaseConnector,
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
) -> CanyonResult<Result<Vec<RenderedOp>, Vec<Conflict>>> {
    debug_assert_eq!(conn.get_db_type(), db.db_type());
    let plan = plan_models_with(&target_on(conn, d), desired, Some(d)).await?;
    let outcome = plan
        .datasources
        .into_iter()
        .next()
        .expect("one datasource")
        .outcome;
    Ok(outcome.map(|ops| {
        ops.into_iter()
            .filter(|o| !makes_a_canyon_table(&o.description))
            .collect()
    }))
}

/// `"<phase> <description>"` of each op.
pub(crate) fn shown(ops: &[RenderedOp]) -> Vec<String> {
    ops.iter()
        .map(|o| format!("{} {}", o.phase, o.description))
        .collect()
}

pub(crate) fn owned(ops: &[&str]) -> Vec<String> {
    ops.iter().map(|o| (*o).to_owned()).collect()
}

pub(crate) async fn run_on(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &Decisions,
) -> Result<(), MigrationError> {
    report_on(conn, desired, d).await.map(|_| ())
}

/// [`run_on`], returning the report of the run.
pub(crate) async fn report_on(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &Decisions,
) -> Result<Report, MigrationError> {
    run_models_with(
        &target_on(conn, d),
        desired,
        Some(d),
        &ApplyOptions::default(),
    )
    .await
}

/// [`run_on`], but it fails on purpose after `fail_after` statements ran.
#[cfg(feature = "mysql")]
pub(crate) async fn run_failing_on(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &Decisions,
    fail_after: usize,
) -> Result<(), MigrationError> {
    let options = ApplyOptions {
        fail_after: Some(fail_after),
    };
    run_models_with(&target_on(conn, d), desired, Some(d), &options)
        .await
        .map(|_| ())
}

/// Checks the plan through `conn` (a connection to `db`) is `want`, as
/// `"<phase> <description>"`. Then runs it and checks a second plan has nothing to do,
/// so the database reads back as the target. Returns the rendered ops, so the test can
/// check their SQL.
pub(crate) async fn applies_on(
    conn: &DatabaseConnector,
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
    want: &[&str],
) -> CanyonResult<Vec<RenderedOp>> {
    let ops = match plan_on(conn, db, desired, d).await? {
        Ok(ops) => ops,
        Err(conflicts) => panic!("conflicts instead of {want:?}: {conflicts:#?}"),
    };
    assert_eq!(shown(&ops), owned(want), "planned ops");
    run_on(conn, desired, d).await?;
    let again = plan_on(conn, db, desired, d).await?.map(|ops| shown(&ops));
    assert_eq!(
        again,
        Ok(Vec::new()),
        "the database reads back as the target"
    );
    Ok(ops)
}

/// Checks the plan and the run through `conn` both stop with exactly `want`. Then reads
/// the database with `db`'s own connection and checks nothing changed: tables, Canyon's
/// tables and their rows.
pub(crate) async fn refuses_on(
    conn: &DatabaseConnector,
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
    want: &[Conflict],
) -> CanyonResult<()> {
    let before = read(db, &[]).await;
    let rows_before = canyon_rows(db, &before).await?;
    let planned = plan_on(conn, db, desired, d).await?.map(|ops| shown(&ops));
    assert_eq!(planned, Err(want.to_vec()), "planned conflicts");
    let err = run_on(conn, desired, d)
        .await
        .expect_err("a plan with conflicts");
    let MigrationError::Conflicts(found) = &err else {
        panic!("not a conflicts error: {err}");
    };
    let found: Vec<Conflict> = found.iter().flat_map(|(_, c)| c.clone()).collect();
    assert_eq!(found, want, "conflicts of the run");
    let after = read(db, &[]).await;
    assert_eq!(after.model, before.model, "nothing applied");
    assert_eq!(
        after.canyon_tables, before.canyon_tables,
        "no Canyon tables made"
    );
    assert_eq!(
        canyon_rows(db, &after).await?,
        rows_before,
        "no history or snapshot rows"
    );
    Ok(())
}

/// `t0 (id BIGINT PRIMARY KEY, [id_old INT,] c0 INT NULL)`.
pub(crate) fn t0(with_old: bool) -> TableDef {
    let t = TableDef::builder("T0", "t0")
        .column("id", BIG, false)
        .primary_key(None);
    let t = if with_old {
        t.column("id_old", INT, false)
    } else {
        t
    };
    t.column("c0", INT, true).build().unwrap()
}

pub(crate) const T0: &str = "CREATE TABLE t0 (id_old INT NOT NULL PRIMARY KEY, c0 INT NULL)";

/// The `CREATE SCHEMA` for `s1` (a database on MySQL), and the name a table in `s1` uses
/// to point at `t0`.
pub(crate) fn other_schema(db: &TestDb, s1: &str) -> (String, String) {
    let create = match db.backend() {
        Backend::Mysql => format!("CREATE DATABASE {s1}"),
        // CREATE SCHEMA must be alone in its batch, so we wrap it in EXEC
        Backend::Mssql => format!("EXEC('CREATE SCHEMA {s1}')"),
        Backend::Pg => format!("CREATE SCHEMA {s1}"),
    };
    let parent = match db.backend() {
        Backend::Mysql => format!("{}.t0", db.name()),
        _ => "t0".to_owned(),
    };
    (create, parent)
}
