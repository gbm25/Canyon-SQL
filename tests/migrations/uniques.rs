//! UNIQUE constraints on the three databases: foreign keys to a unique column, the
//! uniques Canyon makes and drops, the hand-made ones it keeps, and the cases the
//! planner refuses before anything runs. Each test sets up its tables by hand (or
//! through a first run), plans, checks the ops or the conflicts, runs, and reads the
//! database back.

use super::introspection::read;
use super::runner::{id, q, settings};
use crate::support::test_db::TestDb;
use crate::support::{db_test, db_test_on};
use canyon_migrations::introspect::Catalog;
use canyon_migrations::model::{Generated, TableDef, TableDefBuilder};
use canyon_migrations::op::Param;
use canyon_migrations::planning::{
    Conflict, Decisions, ModelIssue, NotRestorable, ShownType, Warning,
};
use canyon_migrations::report::RenderedOp;
use canyon_migrations::runner::{ApplyOptions, prepare_one};
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseConnector, DatabaseType, DbConnection};
use canyon_sql::core::SqlType;
use canyon_sql::migrations::{
    DbIdentity, MigrationError, Report, Target, plan_models, run_models_with,
};

const INT: SqlType = SqlType::Int;
const BIG: SqlType = SqlType::BigInt;

fn text(n: u32) -> SqlType {
    SqlType::Text { max_len: Some(n) }
}

// ---- the harness

// Every variant is named in the checks, one is made per enabled feature
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Backend {
    Pg,
    Mssql,
    Mysql,
}

pub(super) fn backend(db: &TestDb) -> Backend {
    match db.db_type() {
        #[cfg(feature = "postgres")]
        DatabaseType::PostgreSql => Backend::Pg,
        #[cfg(feature = "mssql")]
        DatabaseType::SqlServer => Backend::Mssql,
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => Backend::Mysql,
    }
}

/// Runs each statement as written, but `VARCHAR(` becomes `NVARCHAR(` on SQL Server
/// (what Canyon makes for a text column there).
pub(super) async fn exec(db: &TestDb, statements: &[&str]) -> CanyonResult<()> {
    for sql in statements {
        let sql = match backend(db) {
            Backend::Mssql => sql.replace("VARCHAR(", "NVARCHAR("),
            _ => (*sql).to_owned(),
        };
        db.conn().execute(&sql, &[]).await?;
    }
    Ok(())
}

/// Runs `statements` in one session where MySQL 8.4+ still takes a foreign key to a
/// key that isn't unique or to its left part (`restrict_fk_on_non_standard_key`, error
/// 6125 otherwise). 8.0 has no such setting and always takes them.
#[cfg(feature = "mysql")]
async fn exec_loose_fks(db: &TestDb, statements: &[&str]) -> CanyonResult<()> {
    let session = db.conn().acquire().await?;
    let _ = (session.execute("SET SESSION restrict_fk_on_non_standard_key = OFF", &[])).await;
    for sql in statements {
        session.execute(sql, &[]).await?;
    }
    Ok(())
}

/// The statement fails because a key refuses the row: a foreign key or UNIQUE / primary
/// key violation, not any error (a typo, a NOT NULL).
pub(super) async fn refused(db: &TestDb, sql: &str) {
    let Err(err) = db.conn().execute(sql, &[]).await else {
        panic!("the database took `{sql}`");
    };
    let text = canyon_sql::core::error_chain(&err);
    let by_a_key = match backend(db) {
        // 23503 foreign key, 23505 unique
        Backend::Pg => {
            text.contains("violates foreign key constraint")
                || text.contains("violates unique constraint")
        }
        // 547 foreign key (or CHECK: Canyon makes none), 2627 / 2601 unique
        Backend::Mssql => ["(code: 547,", "(code: 2627,", "(code: 2601,"]
            .iter()
            .any(|c| text.contains(c)),
        // 1452 foreign key, 1062 duplicate
        Backend::Mysql => text.contains("(1452)") || text.contains("(1062)"),
    };
    assert!(by_a_key, "`{sql}` failed, but not on a key: {text}");
}

async fn count(db: &TestDb, from: &str) -> CanyonResult<i64> {
    super::scenarios::num(db, "COUNT(*)", from).await
}

/// The decisions a run takes; `allow_destructive` as given.
pub(super) fn decisions(allow_destructive: bool) -> Decisions {
    Decisions::from_config(allow_destructive, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS)
}

fn target<'a>(conn: &'a DatabaseConnector, d: &Decisions) -> [Target<'a>; 1] {
    let mut s = settings(5);
    s.allow_destructive = d.allow_destructive;
    [Target {
        datasource: "uniques",
        conn,
        settings: s,
        identity: DbIdentity::default(),
    }]
}

/// The plan's ops (Canyon's own tables left out), or its conflicts.
async fn plan(
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
) -> CanyonResult<Result<Vec<RenderedOp>, Vec<Conflict>>> {
    plan_on(db.conn(), db, desired, d).await
}

/// [`plan`] through `conn`, a connection to `db`.
pub(super) async fn plan_on(
    conn: &DatabaseConnector,
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
) -> CanyonResult<Result<Vec<RenderedOp>, Vec<Conflict>>> {
    use canyon_sql::query::querybuilder::syntax::dialect::*;
    let mut s = settings(5);
    s.allow_destructive = d.allow_destructive;
    macro_rules! stage {
        ($d:ty) => {{
            let staged = prepare_one::<$d>(conn, "uniques", desired, &s, d, false).await?;
            match staged.conflicts() {
                [] => Ok(staged.render::<$d>()?),
                conflicts => Err(conflicts.to_vec()),
            }
        }};
    }
    let outcome = match db.db_type() {
        #[cfg(feature = "postgres")]
        DatabaseType::PostgreSql => stage!(PgDialect),
        #[cfg(feature = "mssql")]
        DatabaseType::SqlServer => stage!(MsSql),
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => stage!(MySql),
    };
    Ok(outcome.map(|ops: Vec<RenderedOp>| {
        ops.into_iter()
            .filter(|o| {
                o.description != "create table canyon_migration_history"
                    && o.description != "create table canyon_schema_snapshot"
            })
            .collect()
    }))
}

/// The plan's warnings.
async fn plan_warnings(
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
) -> CanyonResult<Vec<Warning>> {
    let plan = plan_models(&target(db.conn(), d), desired).await?;
    Ok(plan.datasources[0].warnings.clone())
}

/// The names of the foreign keys of `table`.
async fn fk_names(db: &TestDb, table: &str) -> Vec<String> {
    let model = read(db, &[]).await.model;
    (model
        .table(&q(table))
        .expect("the table")
        .foreign_keys
        .iter())
    .filter_map(|fk| fk.name.as_ref().map(ToString::to_string))
    .collect()
}

/// `"<phase> <description>"` of each op.
pub(super) fn shown(ops: &[RenderedOp]) -> Vec<String> {
    ops.iter()
        .map(|o| format!("{} {}", o.phase, o.description))
        .collect()
}

pub(super) fn owned(ops: &[&str]) -> Vec<String> {
    ops.iter().map(|o| (*o).to_owned()).collect()
}

async fn run(db: &TestDb, desired: &[TableDef], d: &Decisions) -> Result<(), MigrationError> {
    run_on(db.conn(), desired, d).await
}

pub(super) async fn run_on(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &Decisions,
) -> Result<(), MigrationError> {
    report_on(conn, desired, d).await.map(|_| ())
}

/// [`run_on`], with the run's report.
pub(super) async fn report_on(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &Decisions,
) -> Result<Report, MigrationError> {
    run_models_with(&target(conn, d), desired, Some(d), &ApplyOptions::default()).await
}

/// [`run_on`], failing on purpose once `fail_after` statements ran.
#[cfg(feature = "mysql")]
pub(super) async fn run_failing_on(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &Decisions,
    fail_after: usize,
) -> Result<(), MigrationError> {
    let options = ApplyOptions {
        fail_after: Some(fail_after),
    };
    run_models_with(&target(conn, d), desired, Some(d), &options)
        .await
        .map(|_| ())
}

/// Plans `want` (`"<phase> <description>"`), runs it, and plans nothing after. Returns the
/// rendered ops, for checks on their SQL.
async fn applies(
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
    want: &[&str],
) -> CanyonResult<Vec<RenderedOp>> {
    applies_on(db.conn(), db, desired, d, want).await
}

/// [`applies`], planned and run through `conn`, a connection to `db`.
pub(super) async fn applies_on(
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

/// The plan and the run stop with exactly `want`, and the database is unchanged.
async fn refuses(
    db: &TestDb,
    desired: &[TableDef],
    d: &Decisions,
    want: &[Conflict],
) -> CanyonResult<()> {
    refuses_on(db.conn(), db, desired, d, want).await
}

/// [`refuses`], planned and run through `conn`; the checks read through `db`'s own.
pub(super) async fn refuses_on(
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

/// `(table, COUNT(*), MAX(id))` of each of Canyon's tables the database has: a run
/// that wrote history or a snapshot changes them.
pub(super) async fn canyon_rows(
    db: &TestDb,
    catalog: &Catalog,
) -> CanyonResult<Vec<(String, i64, i64)>> {
    let mut found = Vec::new();
    for table in &catalog.canyon_tables {
        let rows = count(db, table).await?;
        let last = super::scenarios::num(db, "COALESCE(MAX(id), 0)", table).await?;
        found.push((table.clone(), rows, last));
    }
    Ok(found)
}

/// `(name, columns)` of each UNIQUE of `table`, sorted by name.
fn uniques_in(catalog: &Catalog, table: &str) -> Vec<(String, Vec<String>)> {
    let t = (catalog.model.table(&q(table)))
        .unwrap_or_else(|| panic!("no table {table}: {:?}", catalog.model.tables.keys()));
    let mut found: Vec<_> = (t.unique_keys.iter())
        .map(|u| {
            let name = u.name.as_ref().map(ToString::to_string).unwrap_or_default();
            (name, u.columns.iter().map(ToString::to_string).collect())
        })
        .collect();
    found.sort();
    found
}

async fn uniques(db: &TestDb, table: &str) -> Vec<(String, Vec<String>)> {
    uniques_in(&read(db, &[]).await, table)
}

fn uq(name: &str, columns: &[&str]) -> (String, Vec<String>) {
    (
        name.to_owned(),
        columns.iter().map(|c| (*c).to_owned()).collect(),
    )
}

/// The name of the only UNIQUE of `table` (hand-made ones have the database's name).
async fn only_unique(db: &TestDb, table: &str) -> String {
    let found = uniques(db, table).await;
    assert_eq!(found.len(), 1, "{table}: {found:?}");
    found[0].0.clone()
}

fn not_key(table: &str, column: &str, target: &str) -> Conflict {
    Conflict::InvalidModel(ModelIssue::ForeignKeyNotKey {
        table: q(table),
        columns: vec![id(column)],
        target: q(target),
    })
}

fn duplicates(table: &str, column: &str) -> Conflict {
    Conflict::DuplicateUniqueValues {
        table: q(table),
        columns: vec![id(column)],
    }
}

fn b(entity: &str, table: &str) -> TableDefBuilder {
    TableDef::builder(entity, table)
}

/// `details (id INT PK, external_id BIGINT [unique])`.
fn details(unique: bool) -> TableDef {
    let t = b("Details", "details")
        .column("id", INT, false)
        .primary_key(None)
        .column("external_id", BIG, false);
    let t = if unique { t.unique() } else { t };
    t.build().unwrap()
}

/// `entries (id INT PK, details_id BIGINT NULL [→ details(external_id)])`.
fn entries(fk: bool) -> TableDef {
    let t = b("Entries", "entries")
        .column("id", INT, false)
        .primary_key(None)
        .column("details_id", BIG, true);
    let t = if fk {
        t.foreign_key("details", "external_id")
    } else {
        t
    };
    t.build().unwrap()
}

const HAND_DETAILS: &str =
    "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE)";

// ---- a foreign key to a UNIQUE made by hand

db_test!(fk_to_a_hand_made_unique, async |db| {
    exec(db, &[HAND_DETAILS]).await?;
    let hand = only_unique(db, "details").await;
    match backend(db) {
        Backend::Pg => assert_eq!(hand, "details_external_id_key"),
        Backend::Mssql => assert!(hand.starts_with("UQ__details__"), "{hand}"),
        Backend::Mysql => assert_eq!(hand, "external_id"),
    }
    let d = decisions(false);
    // (a) `details` belongs to no entity
    applies(
        db,
        &[entries(true)],
        &d,
        &[
            "3 create table entries",
            "11 add foreign key entries (details_id) to details",
        ],
    )
    .await?;
    // (b) `details` is an entity now, its field not marked `unique`: the hand-made one stays
    applies(db, &[details(false), entries(true)], &d, &[]).await?;
    assert_eq!(uniques(db, "details").await, [uq(&hand, &["external_id"])]);
    let entries_t = read(db, &[]).await;
    let fks = &entries_t.model.table(&q("entries")).unwrap().foreign_keys;
    assert_eq!(fks.len(), 1);
    assert_eq!(fks[0].ref_columns, [id("external_id")]);
    exec(
        db,
        &["INSERT INTO details (id, external_id) VALUES (1, 10)"],
    )
    .await?;
    exec(db, &["INSERT INTO entries (id, details_id) VALUES (1, 10)"]).await?;
    refused(db, "INSERT INTO entries (id, details_id) VALUES (2, 99)").await;
    Ok(())
});

// ---- the same without the UNIQUE

db_test!(fk_to_a_plain_column_is_refused, async |db| {
    exec(
        db,
        &["CREATE TABLE details (id INT NOT NULL PRIMARY KEY, external_id BIGINT NOT NULL)"],
    )
    .await?;
    let d = decisions(false);
    let want = [not_key("entries", "details_id", "details")];
    refuses(db, &[entries(true)], &d, &want).await?;
    refuses(db, &[details(false), entries(true)], &d, &want).await?;
    assert!(read(db, &[]).await.model.table(&q("entries")).is_none());
    Ok(())
});

// ---- a foreign key of another type than its target

db_test!(fk_type_mismatch_names_both_types, async |db| {
    exec(db, &[HAND_DETAILS]).await?;
    let d = decisions(false);
    let entries_int = b("Entries", "entries")
        .column("id", INT, false)
        .primary_key(None)
        .column("details_id", INT, true)
        .foreign_key("details", "external_id")
        .build()
        .unwrap();
    let int = match backend(db) {
        Backend::Pg => "integer",
        _ => "int",
    };
    let want = [Conflict::InvalidModel(ModelIssue::ForeignKeyType {
        table: q("entries"),
        column: id("details_id"),
        column_type: ShownType::new(int, Some(INT), true),
        target: q("details"),
        target_column: id("external_id"),
        target_type: ShownType::new("bigint", Some(BIG), false),
    })];
    // The target read from the database (test-only: in an app a foreign key always points
    // at an entity, here one of another crate that isn't in the run), then the target's
    // entity in the same run
    refuses(db, std::slice::from_ref(&entries_int), &d, &want).await?;
    refuses(db, &[details(false), entries_int], &d, &want).await?;
    let text = want[0].to_string();
    assert!(
        text.contains(&format!(
            "`details_id` is `{int}` (Rust `Option<i32>`), but the column it references, \
             `details.external_id`, is `bigint` (Rust `i64`).\n     Change `details_id` to `Option<i64>`."
        )),
        "{text}"
    );
    Ok(())
});

// ---- Canyon makes the UNIQUE; it reads back equal

db_test!(declared_unique_from_empty, async |db| {
    let d = decisions(false);
    let desired = [details(true), entries(true)];
    let ops = applies(
        db,
        &desired,
        &d,
        &[
            "3 create table details",
            "3 create table entries",
            "11 add foreign key entries (details_id) to details",
        ],
    )
    .await?;
    let create = &ops[0].statements[0].sql;
    assert!(
        create.contains("CONSTRAINT")
            && create.contains("details_external_id_ukey")
            && create.contains("UNIQUE"),
        "{create}"
    );
    let catalog = read(db, &[]).await;
    assert_eq!(
        uniques_in(&catalog, "details"),
        [uq("details_external_id_ukey", &["external_id"])]
    );
    // Round trip: the table reads back as the desired one, names aside
    let mut back = catalog.model.table(&q("details")).unwrap().clone();
    for u in &mut back.unique_keys {
        u.name = None;
    }
    if let Some(pk) = &mut back.primary_key {
        pk.name = None;
    }
    assert_eq!(back.columns.len(), desired[0].columns.len());
    for (got, want) in back.columns.iter().zip(&desired[0].columns) {
        assert_eq!(
            (&got.name, &got.ty, got.nullable),
            (&want.name, &want.ty, want.nullable)
        );
    }
    assert_eq!(back.primary_key, desired[0].primary_key);
    assert_eq!(back.unique_keys, desired[0].unique_keys);
    // The UNIQUE and the FK are real
    exec(
        db,
        &["INSERT INTO details (id, external_id) VALUES (1, 10)"],
    )
    .await?;
    refused(db, "INSERT INTO details (id, external_id) VALUES (2, 10)").await;
    exec(db, &["INSERT INTO entries (id, details_id) VALUES (1, 10)"]).await?;
    refused(db, "INSERT INTO entries (id, details_id) VALUES (2, 99)").await;
    Ok(())
});

// ---- rows that share a value block a new UNIQUE

db_test!(declared_unique_on_duplicates, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, external_id BIGINT NOT NULL)",
            "INSERT INTO details (id, external_id) VALUES (1, 5)",
            "INSERT INTO details (id, external_id) VALUES (2, 5)",
        ],
    )
    .await?;
    let d = decisions(false);
    refuses(
        db,
        &[details(true)],
        &d,
        &[duplicates("details", "external_id")],
    )
    .await?;
    exec(db, &["UPDATE details SET external_id = 6 WHERE id = 2"]).await?;
    applies(
        db,
        &[details(true)],
        &d,
        &["8 add unique constraint to details (external_id)"],
    )
    .await?;
    assert_eq!(
        uniques(db, "details").await,
        [uq("details_external_id_ukey", &["external_id"])]
    );
    refused(db, "INSERT INTO details (id, external_id) VALUES (3, 5)").await;
    Ok(())
});

// ---- NULLs never collide on PostgreSQL and MySQL; SQL Server takes one

fn q_table() -> TableDef {
    b("Q", "q")
        .column("id", INT, false)
        .primary_key(None)
        .column("c", INT, true)
        .unique()
        .build()
        .unwrap()
}

db_test!(nullable_unique_and_nulls, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE q (id INT NOT NULL PRIMARY KEY, c INT NULL)",
            "INSERT INTO q (id, c) VALUES (1, NULL)",
            "INSERT INTO q (id, c) VALUES (2, NULL)",
            "INSERT INTO q (id, c) VALUES (3, 5)",
        ],
    )
    .await?;
    let d = decisions(false);
    let add = ["8 add unique constraint to q (c)"];
    if backend(db) == Backend::Mssql {
        refuses(db, &[q_table()], &d, &[duplicates("q", "c")]).await?;
        exec(db, &["DELETE FROM q WHERE id = 2"]).await?;
        applies(db, &[q_table()], &d, &add).await?;
        refused(db, "INSERT INTO q (id, c) VALUES (4, NULL)").await;
    } else {
        applies(db, &[q_table()], &d, &add).await?;
        exec(db, &["INSERT INTO q (id, c) VALUES (4, NULL)"]).await?;
    }
    refused(db, "INSERT INTO q (id, c) VALUES (5, 5)").await;
    assert_eq!(uniques(db, "q").await, [uq("q_c_ukey", &["c"])]);
    Ok(())
});

// ---- a Canyon UNIQUE no longer declared is dropped

db_test!(canyon_unique_undeclared_is_dropped, async |db| {
    let d = decisions(false);
    run(db, &[details(true)], &d).await?;
    applies(
        db,
        &[details(false)],
        &d,
        &["6 drop unique constraint details_external_id_ukey of details"],
    )
    .await?;
    assert_eq!(uniques(db, "details").await, []);
    exec(
        db,
        &[
            "INSERT INTO details (id, external_id) VALUES (1, 5)",
            "INSERT INTO details (id, external_id) VALUES (2, 5)",
        ],
    )
    .await?;
    Ok(())
});

db_test!(canyon_unique_dropped_with_its_foreign_key, async |db| {
    let d = decisions(false);
    run(db, &[details(true), entries(true)], &d).await?;
    applies(
        db,
        &[details(false), entries(false)],
        &d,
        &[
            "1 drop foreign key entries_details_id_fkey of entries",
            "6 drop unique constraint details_external_id_ukey of details",
        ],
    )
    .await?;
    assert_eq!(uniques(db, "details").await, []);
    let model = read(db, &[]).await.model;
    assert!(model.table(&q("entries")).unwrap().foreign_keys.is_empty());
    Ok(())
});

// ---- type and nullability changes on UNIQUE columns

db_test!(changes_on_unique_columns, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE t (id INT NOT NULL PRIMARY KEY, code INT NOT NULL, \
             nick VARCHAR(50) NULL, CONSTRAINT t_code_ukey UNIQUE (code), \
             CONSTRAINT uq_t_nick UNIQUE (nick))",
            "INSERT INTO t (id, code, nick) VALUES (1, 1, 'a')",
            "INSERT INTO t (id, code, nick) VALUES (2, 2, 'b')",
        ],
    )
    .await?;
    let desired = b("T", "t")
        .column("id", INT, false)
        .primary_key(None)
        .column("code", BIG, false)
        .unique()
        .column("nick", text(50), false)
        .build()
        .unwrap();
    let in_place = [
        "7 change type of t.code to bigint",
        "7 make t.nick NOT NULL",
    ];
    // SQL Server refuses ALTER COLUMN on a column a UNIQUE uses (5074): drop, change, add back
    let cycled = [
        "6 drop unique constraint t_code_ukey of t",
        "6 drop unique constraint uq_t_nick of t",
        "7 change type of t.code to bigint",
        "7 make t.nick NOT NULL",
        "8 add unique constraint to t (code)",
        "8 add unique constraint to t (nick)",
    ];
    let want: &[&str] = if backend(db) == Backend::Mssql {
        &cycled
    } else {
        &in_place
    };
    applies(db, &[desired], &decisions(false), want).await?;
    assert_eq!(
        uniques(db, "t").await,
        [uq("t_code_ukey", &["code"]), uq("uq_t_nick", &["nick"])],
        "same names, the hand-made one too"
    );
    refused(db, "INSERT INTO t (id, code, nick) VALUES (3, 1, 'c')").await;
    refused(db, "INSERT INTO t (id, code, nick) VALUES (3, 3, 'a')").await;
    assert_eq!(count(db, "t").await?, 2);
    Ok(())
});

// ---- a dropped UNIQUE takes the foreign key along; it comes back on the other one

// Two statements: PostgreSQL keeps only the first of two equal UNIQUEs in one CREATE TABLE
const DETAILS_TWO_UNIQUES: [&str; 2] = [
    "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, code BIGINT NOT NULL, \
     CONSTRAINT details_code_ukey UNIQUE (code))",
    "ALTER TABLE details ADD CONSTRAINT details_code_hand UNIQUE (code)",
];
const ENTRIES_TO_CODE: &str = "CREATE TABLE entries (id INT NOT NULL PRIMARY KEY, \
     details_code BIGINT NULL, CONSTRAINT entries_details_code_fkey \
     FOREIGN KEY (details_code) REFERENCES details (code))";

fn details_code(entity: &str, table: &str, unique: bool) -> TableDef {
    let t = b(entity, table)
        .column("id", INT, false)
        .primary_key(None)
        .column("code", BIG, false);
    let t = if unique { t.unique() } else { t };
    t.build().unwrap()
}

fn entries_code(target: Option<&str>) -> TableDef {
    let t = b("Entries", "entries")
        .column("id", INT, false)
        .primary_key(None)
        .column("details_code", BIG, true);
    match target {
        Some(target) => t.foreign_key(target, "code"),
        None => t,
    }
    .build()
    .unwrap()
}

db_test!(dropped_unique_cycles_the_foreign_key, async |db| {
    exec(
        db,
        &[
            DETAILS_TWO_UNIQUES[0],
            DETAILS_TWO_UNIQUES[1],
            ENTRIES_TO_CODE,
            "INSERT INTO details (id, code) VALUES (1, 10)",
            "INSERT INTO entries (id, details_code) VALUES (1, 10)",
        ],
    )
    .await?;
    applies(
        db,
        &[
            details_code("Details", "details", false),
            entries_code(Some("details")),
        ],
        &decisions(false),
        &[
            "1 drop foreign key entries_details_code_fkey of entries",
            "6 drop unique constraint details_code_ukey of details",
            "11 add foreign key entries (details_code) to details",
        ],
    )
    .await?;
    assert_eq!(
        uniques(db, "details").await,
        [uq("details_code_hand", &["code"])]
    );
    assert_eq!(count(db, "entries WHERE details_code = 10").await?, 1);
    refused(db, "INSERT INTO entries (id, details_code) VALUES (2, 99)").await;
    Ok(())
});

// ---- a foreign key Canyon doesn't manage still needs the UNIQUE

db_test!(unique_an_unmanaged_fk_needs, async |db| {
    let d = decisions(false);
    run(db, &[details(true)], &d).await?;
    exec(
        db,
        &[
            "CREATE TABLE x (id INT NOT NULL PRIMARY KEY, d BIGINT NULL, \
           CONSTRAINT x_d_fkey FOREIGN KEY (d) REFERENCES details (external_id))",
        ],
    )
    .await?;
    refuses(
        db,
        &[details(false)],
        &d,
        &[Conflict::UniqueReferenced {
            table: q("details"),
            columns: vec![id("external_id")],
            referenced_by: q("x"),
        }],
    )
    .await?;
    Ok(())
});

// ---- MySQL backs a foreign key with the UNIQUE on its own column

db_test!(unique_on_a_foreign_key_column, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE d (id INT NOT NULL PRIMARY KEY)",
            "CREATE TABLE c (id INT NOT NULL PRIMARY KEY, p INT NOT NULL, \
             CONSTRAINT c_p_ukey UNIQUE (p), CONSTRAINT c_p_fkey FOREIGN KEY (p) REFERENCES d (id))",
            "INSERT INTO d (id) VALUES (1)",
            "INSERT INTO c (id, p) VALUES (1, 1)",
        ],
    )
    .await?;
    let d_t = b("D", "d")
        .column("id", INT, false)
        .primary_key(None)
        .build()
        .unwrap();
    let c_t = b("C", "c")
        .column("id", INT, false)
        .primary_key(None)
        .column("p", INT, false)
        .foreign_key("d", "id")
        .build()
        .unwrap();
    let want: &[&str] = if backend(db) == Backend::Mysql {
        &[
            "1 drop foreign key c_p_fkey of c",
            "6 drop unique constraint c_p_ukey of c",
            "11 add foreign key c (p) to d",
        ]
    } else {
        &["6 drop unique constraint c_p_ukey of c"]
    };
    applies(db, &[d_t, c_t], &decisions(false), want).await?;
    assert_eq!(uniques(db, "c").await, []);
    exec(db, &["INSERT INTO c (id, p) VALUES (2, 1)"]).await?;
    refused(db, "INSERT INTO c (id, p) VALUES (3, 9)").await;
    if backend(db) == Backend::Mysql {
        let from = "information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() \
                    AND TABLE_NAME = 'c' AND INDEX_NAME = 'c_p_fkey'";
        assert_eq!(count(db, from).await?, 1, "the FK made its own index");
    }
    Ok(())
});

// ---- the UNIQUEs on a dropped column go first, whoever made them

db_test!(drop_column_with_uniques, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE t (id INT NOT NULL PRIMARY KEY, a INT NOT NULL, b INT NULL, \
             CONSTRAINT t_a_ukey UNIQUE (a), CONSTRAINT t_ab_hand UNIQUE (a, b))",
            "INSERT INTO t (id, a, b) VALUES (1, 1, NULL)",
        ],
    )
    .await?;
    let desired = b("T", "t")
        .column("id", INT, false)
        .primary_key(None)
        .column("b", INT, true)
        .build()
        .unwrap();
    applies(
        db,
        &[desired],
        &decisions(true),
        &[
            "6 drop unique constraint t_a_ukey of t",
            "6 drop unique constraint t_ab_hand of t",
            "10 drop column t.a",
        ],
    )
    .await?;
    assert_eq!(uniques(db, "t").await, []);
    assert_eq!(count(db, "t").await?, 1);
    Ok(())
});

// ---- a table rename takes Canyon's UNIQUE name along, so the old one is free

db_test!(table_rename_renames_the_unique, async |db| {
    let d = decisions(false);
    run(db, &[details(true)], &d).await?;
    exec(
        db,
        &["INSERT INTO details (id, external_id) VALUES (1, 10)"],
    )
    .await?;
    let renamed = details_on("Details", "details2");
    let ops = applies(
        db,
        std::slice::from_ref(&renamed),
        &d,
        &["2 rename table details to details2"],
    )
    .await?;
    // The SQL with its parameters (SQL Server binds the names of `sp_rename`)
    let sql: Vec<String> = (ops[0].statements.iter())
        .map(|s| format!("{} {:?}", s.sql, s.params))
        .collect();
    let renames_it = match backend(db) {
        Backend::Pg => "RENAME CONSTRAINT",
        Backend::Mssql => "'OBJECT'",
        Backend::Mysql => "RENAME INDEX",
    };
    assert!(
        sql.iter()
            .any(|s| s.contains(renames_it) && s.contains("details2_external_id_ukey")),
        "{sql:?}"
    );
    assert_eq!(
        uniques(db, "details2").await,
        [uq("details2_external_id_ukey", &["external_id"])]
    );
    // The old name is free for a new table
    applies(
        db,
        &[renamed, details_on("NewDetails", "details")],
        &d,
        &["3 create table details"],
    )
    .await?;
    assert_eq!(
        uniques(db, "details").await,
        [uq("details_external_id_ukey", &["external_id"])]
    );
    assert_eq!(count(db, "details2").await?, 1);
    Ok(())
});

fn details_on(entity: &str, table: &str) -> TableDef {
    b(entity, table)
        .column("id", INT, false)
        .primary_key(None)
        .column("external_id", BIG, false)
        .unique()
        .build()
        .unwrap()
}

// ---- a SQL Server rebuild adds every UNIQUE back before the foreign keys

db_test!(rebuild_keeps_the_uniques, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE d (id INT NOT NULL, external_id BIGINT NOT NULL, code BIGINT NOT NULL, \
             CONSTRAINT d_pkey PRIMARY KEY (id), CONSTRAINT d_external_id_hand UNIQUE (external_id), \
             CONSTRAINT d_code_ukey UNIQUE (code))",
            "CREATE TABLE e (id INT NOT NULL PRIMARY KEY, details_id BIGINT NULL, \
             CONSTRAINT e_details_id_fkey FOREIGN KEY (details_id) REFERENCES d (external_id))",
            "INSERT INTO d (id, external_id, code) VALUES (1, 100, 7)",
            "INSERT INTO e (id, details_id) VALUES (1, 100)",
        ],
    )
    .await?;
    let d_t = b("D", "d")
        .column("id", INT, false)
        .primary_key(Some(Generated::Identity))
        .column("external_id", BIG, false)
        .column("code", BIG, false)
        .unique()
        .build()
        .unwrap();
    let e_t = b("E", "e")
        .column("id", INT, false)
        .primary_key(None)
        .column("details_id", BIG, true)
        .foreign_key("d", "external_id")
        .build()
        .unwrap();
    let want: &[&str] = if backend(db) == Backend::Mssql {
        &[
            "1 drop foreign key e_details_id_fkey of e",
            "9 rebuild table d",
            "11 add foreign key e (details_id) to d",
        ]
    } else {
        &["9 make d.id generated by the database"]
    };
    applies(db, &[d_t, e_t], &decisions(false), want).await?;
    assert_eq!(
        uniques(db, "d").await,
        [
            uq("d_code_ukey", &["code"]),
            uq("d_external_id_hand", &["external_id"])
        ]
    );
    exec(db, &["INSERT INTO d (external_id, code) VALUES (200, 8)"]).await?;
    assert_eq!(count(db, "d WHERE id = 2 AND external_id = 200").await?, 1);
    refused(db, "INSERT INTO d (external_id, code) VALUES (100, 9)").await;
    refused(db, "INSERT INTO d (external_id, code) VALUES (300, 7)").await;
    assert_eq!(count(db, "e WHERE details_id = 100").await?, 1);
    refused(db, "INSERT INTO e (id, details_id) VALUES (2, 999)").await;
    Ok(())
});

// ---- a rebuild would lose a unique *index* a foreign key uses

db_test!(rebuild_would_lose_a_unique_index, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE d2 (id INT NOT NULL PRIMARY KEY, code BIGINT NOT NULL)",
            "CREATE UNIQUE INDEX d2_code_idx ON d2 (code)",
            "CREATE TABLE e2 (id INT NOT NULL PRIMARY KEY, code BIGINT NULL, \
             CONSTRAINT e2_code_fkey FOREIGN KEY (code) REFERENCES d2 (code))",
        ],
    )
    .await?;
    let d2 = b("D2", "d2")
        .column("id", INT, false)
        .primary_key(Some(Generated::Identity))
        .column("code", BIG, false)
        .build()
        .unwrap();
    let d = decisions(false);
    match backend(db) {
        Backend::Mssql => {
            refuses(
                db,
                &[d2],
                &d,
                &[Conflict::RebuildLosesKey {
                    table: q("d2"),
                    columns: vec![id("code")],
                    referenced_by: q("e2"),
                }],
            )
            .await?
        }
        // No rebuild there: the index stays
        _ => {
            applies(db, &[d2], &d, &["9 make d2.id generated by the database"]).await?;
        }
    }
    Ok(())
});

// ---- the same with a type change that cycles the FKs first (SQL Server)

db_test_on!(
    rebuild_after_cycled_keys_would_lose_a_unique_index,
    "mssql",
    crate::constants::SQL_SERVER_DS,
    async |db| {
        exec(
            db,
            &[
                "CREATE TABLE details2 (id INT NOT NULL PRIMARY KEY, code INT NOT NULL)",
                "CREATE UNIQUE INDEX d_code_idx ON details2 (code)",
                "CREATE TABLE e (id INT NOT NULL PRIMARY KEY, dc INT NULL, \
                 CONSTRAINT e_dc_fkey FOREIGN KEY (dc) REFERENCES details2 (code))",
            ],
        )
        .await?;
        let details2 = b("Details2", "details2")
            .column("id", INT, false)
            .primary_key(Some(Generated::Identity))
            .column("code", BIG, false)
            .build()
            .unwrap();
        refuses(
            db,
            &[details2],
            &decisions(false),
            &[
                Conflict::RebuildLosesKey {
                    table: q("details2"),
                    columns: vec![id("code")],
                    referenced_by: q("e"),
                },
                // `e.dc` stays INT, and SQL Server takes a foreign key only between equal
                // types
                Conflict::ForeignKeyNotRestorable {
                    table: q("e"),
                    name: id("e_dc_fkey"),
                    reason: NotRestorable::TypeChange {
                        column: id("dc"),
                        target: q("details2"),
                        target_column: id("code"),
                    },
                },
            ],
        )
        .await
    }
);

// ---- MySQL prefix and functional uniques aren't plain ones

db_test_on!(
    mysql_prefix_and_functional_uniques,
    "mysql",
    crate::constants::MYSQL_DS,
    async |db| {
        exec(
            db,
            &[
                "CREATE TABLE p (id INT NOT NULL PRIMARY KEY, s VARCHAR(100) NULL, code INT NULL)",
                "ALTER TABLE p ADD UNIQUE KEY p_s_ukey (s(10))",
                "ALTER TABLE p ADD UNIQUE KEY p_f ((code + 1))",
                "CREATE UNIQUE INDEX p_code_idx ON p (code)",
            ],
        )
        .await?;
        // Read with no decode error; only the plain one is a UNIQUE
        assert_eq!(uniques(db, "p").await, [uq("p_code_idx", &["code"])]);
        let p = |unique_s: bool| {
            let t = b("P", "p")
                .column("id", INT, false)
                .primary_key(None)
                .column("s", text(100), true);
            let t = if unique_s { t.unique() } else { t };
            t.column("code", INT, true).build().unwrap()
        };
        let r = |column: &str| {
            b("R", "r")
                .column("id", INT, false)
                .primary_key(None)
                .column("pv", if column == "s" { text(100) } else { INT }, true)
                .foreign_key("p", column)
                .build()
                .unwrap()
        };
        let d = decisions(false);
        refuses(db, &[p(false), r("s")], &d, &[not_key("r", "pv", "p")]).await?;
        // The plain unique index is a target
        applies(
            db,
            &[p(false), r("code")],
            &d,
            &["3 create table r", "11 add foreign key r (pv) to p"],
        )
        .await?;
        // The prefix unique has Canyon's name: a declared `unique` on `s` takes the next
        applies(
            db,
            &[p(true), r("code")],
            &d,
            &["8 add unique constraint to p (s)"],
        )
        .await?;
        assert_eq!(
            uniques(db, "p").await,
            [uq("p_code_idx", &["code"]), uq("p_s_2_ukey", &["s"])]
        );
        Ok(())
    }
);

// ---- a deferrable UNIQUE is no target (PostgreSQL)

db_test_on!(
    pg_deferrable_unique,
    "postgres",
    crate::constants::PSQL_DS,
    async |db| {
        exec(
            db,
            &[
                "CREATE TABLE d3 (id INT NOT NULL PRIMARY KEY, code BIGINT NOT NULL, \
               CONSTRAINT d3_code_ukey UNIQUE (code) DEFERRABLE)",
            ],
        )
        .await?;
        assert_eq!(uniques(db, "d3").await, []);
        let d3 = details_code("D3", "d3", false);
        let e3 = b("E3", "e3")
            .column("id", INT, false)
            .primary_key(None)
            .column("code", BIG, true)
            .foreign_key("d3", "code")
            .build()
            .unwrap();
        let d = decisions(false);
        refuses(db, &[d3, e3], &d, &[not_key("e3", "code", "d3")]).await?;
        // Declared now: the name Canyon would give is the deferrable one's, so it takes
        // the next
        applies(
            db,
            &[details_code("D3", "d3", true)],
            &d,
            &["8 add unique constraint to d3 (code)"],
        )
        .await?;
        assert_eq!(only_unique(db, "d3").await, "d3_code_2_ukey");
        Ok(())
    }
);

// ---- a fill value would repeat in a UNIQUE column

db_test!(fill_into_a_unique_column, async |db| {
    let second = match backend(db) {
        // SQL Server holds one NULL only
        Backend::Mssql => "INSERT INTO t (id, code) VALUES (2, 5)",
        _ => "INSERT INTO t (id, code) VALUES (2, NULL)",
    };
    exec(
        db,
        &[
            "CREATE TABLE t (id INT NOT NULL PRIMARY KEY, code INT NULL, \
             CONSTRAINT t_code_hand UNIQUE (code))",
            "INSERT INTO t (id, code) VALUES (1, NULL)",
            second,
        ],
    )
    .await?;
    let desired = b("T", "t")
        .column("id", INT, false)
        .primary_key(None)
        .column("code", INT, false)
        .build()
        .unwrap();
    let mut d = decisions(false);
    d.fill_values.insert((q("t"), id("code")), Param::Int(0));
    refuses(
        db,
        &[desired],
        &d,
        &[Conflict::FillBreaksUnique {
            table: q("t"),
            column: id("code"),
        }],
    )
    .await
});

// ---- a new NOT NULL unique column filled with one value

db_test!(new_unique_column_with_a_fill, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE d (id INT NOT NULL PRIMARY KEY)",
            "INSERT INTO d (id) VALUES (1)",
            "INSERT INTO d (id) VALUES (2)",
        ],
    )
    .await?;
    let desired = b("D", "d")
        .column("id", INT, false)
        .primary_key(None)
        .column("slug", text(20), false)
        .unique()
        .build()
        .unwrap();
    let mut d = decisions(false);
    d.fill_values
        .insert((q("d"), id("slug")), Param::Text("x".to_owned()));
    refuses(
        db,
        std::slice::from_ref(&desired),
        &d,
        &[duplicates("d", "slug")],
    )
    .await?;
    exec(db, &["DELETE FROM d WHERE id = 2"]).await?;
    applies(
        db,
        &[desired],
        &d,
        &[
            "4 add column d.slug (text(20))",
            "4 fill empty values of d.slug",
            "7 make d.slug NOT NULL",
            "8 add unique constraint to d (slug)",
        ],
    )
    .await?;
    assert_eq!(uniques(db, "d").await, [uq("d_slug_ukey", &["slug"])]);
    assert_eq!(count(db, "d WHERE slug = 'x'").await?, 1);
    Ok(())
});

// ---- uniques read in key order; what PostgreSQL adds to them

db_test!(uniques_read_in_key_order, async |db| {
    exec(
        db,
        &[
            "CREATE TABLE m (id INT NOT NULL PRIMARY KEY, a INT NULL, b INT NULL, \
           CONSTRAINT m_ab_ukey UNIQUE (b, a))",
        ],
    )
    .await?;
    assert_eq!(uniques(db, "m").await, [uq("m_ab_ukey", &["b", "a"])]);
    if backend(db) == Backend::Pg {
        exec(
            db,
            &[
                "CREATE TABLE i (id INT NOT NULL PRIMARY KEY, a INT NULL, b INT NULL, \
               CONSTRAINT i_a_ukey UNIQUE (a) INCLUDE (b))",
            ],
        )
        .await?;
        assert_eq!(uniques(db, "i").await, [uq("i_a_ukey", &["a"])]);
        let catalog = read(db, &[]).await;
        if catalog.server.major >= 15 {
            exec(
                db,
                &["CREATE TABLE n (id INT NOT NULL PRIMARY KEY, a INT NULL, \
                   CONSTRAINT n_a_ukey UNIQUE NULLS NOT DISTINCT (a))"],
            )
            .await?;
            assert_eq!(uniques(db, "n").await, [uq("n_a_ukey", &["a"])]);
        }
    }
    Ok(())
});

// ---- the CRUD tables made by hand (`external_id BIGINT NOT NULL UNIQUE`) and their entities

fn crud_tables(db: &TestDb) -> &'static [&'static str] {
    // `tests/crud/foreign_key_operations.rs`, without the schema
    match backend(db) {
        Backend::Pg => &[
            "CREATE TABLE tournament_details (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE, description TEXT NOT NULL)",
            "CREATE TABLE tournament_organizers (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE, name TEXT NOT NULL)",
            "CREATE TABLE tournament_entries (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, details_id BIGINT NOT NULL REFERENCES tournament_details(external_id), organizer_id BIGINT NOT NULL REFERENCES tournament_organizers(external_id), label TEXT NOT NULL)",
        ],
        Backend::Mysql => &[
            "CREATE TABLE tournament_details (id INT AUTO_INCREMENT PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE, description TEXT NOT NULL)",
            "CREATE TABLE tournament_organizers (id INT AUTO_INCREMENT PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE, name TEXT NOT NULL)",
            "CREATE TABLE tournament_entries (id INT AUTO_INCREMENT PRIMARY KEY, details_id BIGINT NOT NULL, organizer_id BIGINT NOT NULL, label TEXT NOT NULL, FOREIGN KEY (details_id) REFERENCES tournament_details(external_id), FOREIGN KEY (organizer_id) REFERENCES tournament_organizers(external_id))",
        ],
        Backend::Mssql => &[
            "CREATE TABLE tournament_details (id INT IDENTITY PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE, description VARCHAR(250) NOT NULL)",
            "CREATE TABLE tournament_organizers (id INT IDENTITY PRIMARY KEY, external_id BIGINT NOT NULL UNIQUE, name VARCHAR(250) NOT NULL)",
            "CREATE TABLE tournament_entries (id INT IDENTITY PRIMARY KEY, details_id BIGINT NOT NULL REFERENCES tournament_details(external_id), organizer_id BIGINT NOT NULL REFERENCES tournament_organizers(external_id), label VARCHAR(250) NOT NULL)",
        ],
    }
}

db_test!(crud_tables_adopt_the_hand_made_uniques, async |db| {
    let statements = crud_tables(db);
    exec(db, statements).await?;
    let before = (
        uniques(db, "tournament_details").await,
        uniques(db, "tournament_organizers").await,
    );
    assert_eq!(before.0.len(), 1);
    assert_eq!(before.1.len(), 1);
    let resolved = canyon_sql::migrations::resolve(None, &[crate::tests_models::ENTITIES]).unwrap();
    let desired: Vec<TableDef> = (resolved.tables.into_iter())
        .filter(|t| t.name.to_string().starts_with("tournament_"))
        .collect();
    assert_eq!(desired.len(), 3);
    // MySQL's TEXT reads as a type Canyon doesn't make: changing it needs a confirmation
    let d = decisions(true);
    let ops = match plan(db, &desired, &d).await? {
        Ok(ops) => shown(&ops),
        Err(conflicts) => panic!("{conflicts:#?}"),
    };
    assert!(
        !ops.iter()
            .any(|o| o.contains("unique") || o.contains("foreign key")),
        "{ops:?}"
    );
    run(db, &desired, &d).await?;
    assert_eq!(plan(db, &desired, &d).await?.map(|o| shown(&o)), Ok(vec![]));
    let after = (
        uniques(db, "tournament_details").await,
        uniques(db, "tournament_organizers").await,
    );
    assert_eq!(after, before, "the hand-made uniques kept their names");
    Ok(())
});

// ---- a hand-made UNIQUE on a table renamed in this run

db_test!(hand_made_unique_on_a_renamed_table, async |db| {
    let d = decisions(false);
    run(
        db,
        &[
            details_code("Details", "details", false),
            entries_code(None),
        ],
        &d,
    )
    .await?;
    exec(
        db,
        &[
            "ALTER TABLE details ADD CONSTRAINT details_code_hand UNIQUE (code)",
            "ALTER TABLE entries ADD CONSTRAINT entries_details_code_fkey \
             FOREIGN KEY (details_code) REFERENCES details (code)",
            "INSERT INTO details (id, code) VALUES (1, 10)",
            "INSERT INTO entries (id, details_code) VALUES (1, 10)",
        ],
    )
    .await?;
    // The foreign key target is checked on the table after this run's rename: the
    // hand-made unique still backs it
    applies(
        db,
        &[
            details_code("Details", "details2", false),
            entries_code(Some("details2")),
        ],
        &d,
        &["2 rename table details to details2"],
    )
    .await?;
    assert_eq!(
        uniques(db, "details2").await,
        [uq("details_code_hand", &["code"])]
    );
    // Marked `unique`: the hand-made one is adopted, no second UNIQUE
    applies(
        db,
        &[
            details_code("Details", "details2", true),
            entries_code(Some("details2")),
        ],
        &d,
        &[],
    )
    .await?;
    assert_eq!(
        uniques(db, "details2").await,
        [uq("details_code_hand", &["code"])]
    );
    refused(db, "INSERT INTO entries (id, details_code) VALUES (2, 99)").await;
    Ok(())
});

// ---- a primary key an unmanaged foreign key needs

pub(super) fn t0(with_old: bool) -> TableDef {
    let t = b("T0", "t0").column("id", BIG, false).primary_key(None);
    let t = if with_old {
        t.column("id_old", INT, false)
    } else {
        t
    };
    t.column("c0", INT, true).build().unwrap()
}

pub(super) const T0: &str = "CREATE TABLE t0 (id_old INT NOT NULL PRIMARY KEY, c0 INT NULL)";

/// Destructive ops allowed; `t0.id_old` wasn't renamed to `id`.
fn not_renamed() -> Decisions {
    let mut d = decisions(true);
    d.column_renames.insert((q("t0"), id("id_old")), None);
    d
}

db_test!(primary_key_an_unmanaged_fk_needs, async |db| {
    exec(
        db,
        &[
            T0,
            "CREATE TABLE t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
             CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
        ],
    )
    .await?;
    refuses(
        db,
        &[t0(false)],
        &not_renamed(),
        &[Conflict::KeyReferenced {
            table: q("t0"),
            columns: vec![id("id_old")],
            referenced_by: q("t1"),
        }],
    )
    .await
});

db_test!(primary_key_moves_onto_a_unique_left_behind, async |db| {
    exec(
        db,
        &[
            T0,
            "ALTER TABLE t0 ADD CONSTRAINT t0_id_old_hand UNIQUE (id_old)",
            "CREATE TABLE t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
             CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
        ],
    )
    .await?;
    applies(
        db,
        &[t0(true)],
        &decisions(true),
        &[
            "1 drop foreign key t1_r_fkey of t1",
            "4 add column t0.id (bigint)",
            "6 drop primary key of t0",
            "8 add primary key to t0 (id)",
            "11 add foreign key t1 (r) to t0",
        ],
    )
    .await?;
    exec(db, &["INSERT INTO t0 (id, id_old) VALUES (1, 5)"]).await?;
    exec(db, &["INSERT INTO t1 (id, r) VALUES (1, 5)"]).await?;
    refused(db, "INSERT INTO t1 (id, r) VALUES (2, 9)").await;
    Ok(())
});

// ---- the same in another schema: the FK is on a table of a schema the model doesn't name

/// `CREATE SCHEMA` for `s1` (a database on MySQL), and how a table of `s1` names `t0`.
pub(super) fn other_schema(db: &TestDb, s1: &str) -> (String, String) {
    let create = match backend(db) {
        Backend::Mysql => format!("CREATE DATABASE {s1}"),
        // Alone in its batch
        Backend::Mssql => format!("EXEC('CREATE SCHEMA {s1}')"),
        Backend::Pg => format!("CREATE SCHEMA {s1}"),
    };
    let parent = match backend(db) {
        Backend::Mysql => format!("{}.t0", db.name()),
        _ => "t0".to_owned(),
    };
    (create, parent)
}

db_test!(primary_key_an_fk_in_another_schema_needs, async |db| {
    let s1 = db.schema("s1");
    let (create_schema, parent) = other_schema(db, &s1);
    let child = format!(
        "CREATE TABLE {s1}.t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
         CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES {parent} (id_old))"
    );
    exec(db, &[T0, &create_schema, &child]).await?;
    // Canyon reads the foreign keys into the model from any schema: the plan stops
    // before anything runs (MySQL used to add `t0.id`, then fail on the key, 1553)
    refuses(
        db,
        &[t0(false)],
        &not_renamed(),
        &[Conflict::KeyReferenced {
            table: q("t0"),
            columns: vec![id("id_old")],
            referenced_by: q(&format!("{s1}.t1")),
        }],
    )
    .await?;
    let t0_now = read(db, &[]).await.model;
    let t0_now = t0_now.table(&q("t0")).expect("t0");
    assert!(t0_now.column("id").is_none(), "nothing added to t0");
    // Only the key's column of `s1.t1` is read, and it stays where it was
    let t1 = read(db, &[])
        .await
        .model
        .table(&q(&format!("{s1}.t1")))
        .cloned();
    let t1 = t1.expect("s1.t1 is read");
    let columns: Vec<String> = t1.columns.iter().map(|c| c.name.to_string()).collect();
    assert_eq!(columns, ["r"]);
    assert_eq!(t1.foreign_keys.len(), 1, "the key is still there");
    exec(db, &["INSERT INTO t0 (id_old) VALUES (5)"]).await?;
    exec(db, &[&format!("INSERT INTO {s1}.t1 (id, r) VALUES (1, 5)")]).await?;
    refused(db, &format!("INSERT INTO {s1}.t1 (id, r) VALUES (2, 9)")).await;
    Ok(())
});

// A key left on those columns: the foreign key of `s1` is dropped and added back in its
// own schema, under its own name
db_test!(primary_key_moves_with_an_fk_in_another_schema, async |db| {
    let s1 = db.schema("s1");
    let (create_schema, parent) = other_schema(db, &s1);
    let child = format!(
        "CREATE TABLE {s1}.t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
         CONSTRAINT t1_r_hand FOREIGN KEY (r) REFERENCES {parent} (id_old))"
    );
    exec(
        db,
        &[
            T0,
            "ALTER TABLE t0 ADD CONSTRAINT t0_id_old_hand UNIQUE (id_old)",
            &create_schema,
            &child,
        ],
    )
    .await?;
    let t1 = format!("{s1}.t1");
    applies(
        db,
        &[t0(true)],
        &decisions(true),
        &[
            &format!("1 drop foreign key t1_r_hand of {t1}"),
            "4 add column t0.id (bigint)",
            "6 drop primary key of t0",
            "8 add primary key to t0 (id)",
            &format!("11 add foreign key {t1} (r) to t0"),
        ],
    )
    .await?;
    let back = read(db, &[])
        .await
        .model
        .table(&q(&t1))
        .cloned()
        .expect("s1.t1");
    let names: Vec<String> = (back.foreign_keys.iter())
        .filter_map(|fk| fk.name.as_ref().map(ToString::to_string))
        .collect();
    assert_eq!(names, ["t1_r_hand"], "same name, same schema");
    exec(db, &["INSERT INTO t0 (id, id_old) VALUES (1, 5)"]).await?;
    exec(db, &[&format!("INSERT INTO {t1} (id, r) VALUES (1, 5)")]).await?;
    refused(db, &format!("INSERT INTO {t1} (id, r) VALUES (2, 9)")).await;
    Ok(())
});

// The same cycle, but the key has ON DELETE CASCADE, which Canyon doesn't write: the plan
// stops instead of adding it back without it
db_test!(
    an_fk_with_options_in_another_schema_isnt_cycled,
    async |db| {
        let s1 = db.schema("s1");
        let (create_schema, parent) = other_schema(db, &s1);
        let child = format!(
            "CREATE TABLE {s1}.t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
         CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES {parent} (id_old) ON DELETE CASCADE)"
        );
        exec(
            db,
            &[
                T0,
                "ALTER TABLE t0 ADD CONSTRAINT t0_id_old_hand UNIQUE (id_old)",
                &create_schema,
                &child,
            ],
        )
        .await?;
        refuses(
            db,
            &[t0(true)],
            &decisions(true),
            &[Conflict::ForeignKeyNotRestorable {
                table: q(&format!("{s1}.t1")),
                name: id("t1_r_fkey"),
                reason: NotRestorable::Options {
                    options: "ON DELETE CASCADE".into(),
                    managed: false,
                },
            }],
        )
        .await
    }
);

// A foreign key of an entity, given ON DELETE CASCADE by hand. Canyon doesn't model the
// option: a change that needs the key dropped and added back stops (Canyon would add it
// back without it), one that doesn't touch the key applies and the option stays
const CASCADE_T1: &str = "CREATE TABLE t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
    CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old) ON DELETE CASCADE)";

fn t1_entity(extra: bool) -> TableDef {
    let t = b("T1", "t1")
        .column("id", INT, false)
        .primary_key(None)
        .column("r", INT, true)
        .foreign_key("t0", "id_old");
    let t = if extra { t.column("x", INT, true) } else { t };
    t.build().unwrap()
}

db_test!(a_managed_fk_with_options_isnt_cycled, async |db| {
    exec(
        db,
        &[
            T0,
            "ALTER TABLE t0 ADD CONSTRAINT t0_id_old_hand UNIQUE (id_old)",
            CASCADE_T1,
        ],
    )
    .await?;
    refuses(
        db,
        &[t0(true), t1_entity(false)],
        &decisions(true),
        &[Conflict::ForeignKeyNotRestorable {
            table: q("t1"),
            name: id("t1_r_fkey"),
            reason: NotRestorable::Options {
                options: "ON DELETE CASCADE".into(),
                managed: true,
            },
        }],
    )
    .await
});

db_test!(
    a_managed_fk_with_options_survives_other_changes,
    async |db| {
        exec(db, &[T0, CASCADE_T1]).await?;
        let same_t0 = b("T0", "t0")
            .column("id_old", INT, false)
            .primary_key(None)
            .column("c0", INT, true)
            .build()
            .unwrap();
        applies(
            db,
            &[same_t0, t1_entity(true)],
            &decisions(false),
            &["4 add column t1.x (integer)"],
        )
        .await?;
        let t1 = read(db, &[])
            .await
            .model
            .table(&q("t1"))
            .cloned()
            .expect("t1");
        assert_eq!(
            t1.foreign_keys[0].extra.options.as_deref(),
            Some("ON DELETE CASCADE"),
            "the option stays"
        );
        exec(db, &["INSERT INTO t0 (id_old) VALUES (5)"]).await?;
        exec(db, &["INSERT INTO t1 (id, r) VALUES (1, 5)"]).await?;
        exec(db, &["DELETE FROM t0 WHERE id_old = 5"]).await?;
        assert_eq!(count(db, "t1").await?, 0, "the cascade still deletes");
        Ok(())
    }
);

// `t0.id_old` becomes BIGINT and the foreign key of `s1` stays INT: Canyon can't change a
// table without an entity, and the database wouldn't take the key back (MySQL 3780)
db_test!(an_fk_in_another_schema_blocks_a_type_change, async |db| {
    let s1 = db.schema("s1");
    let (create_schema, parent) = other_schema(db, &s1);
    let child = format!(
        "CREATE TABLE {s1}.t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
         CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES {parent} (id_old))"
    );
    exec(db, &[T0, &create_schema, &child]).await?;
    let wider = b("T0", "t0")
        .column("id_old", BIG, false)
        .primary_key(None)
        .column("c0", INT, true)
        .build()
        .unwrap();
    refuses(
        db,
        &[wider],
        &decisions(true),
        &[Conflict::ForeignKeyNotRestorable {
            table: q(&format!("{s1}.t1")),
            name: id("t1_r_fkey"),
            reason: NotRestorable::TypeChange {
                column: id("r"),
                target: q("t0"),
                target_column: id("id_old"),
            },
        }],
    )
    .await
});

// ---- a column rename renames Canyon's UNIQUE, so its old name is free

db_test!(column_rename_renames_the_unique, async |db| {
    let d = decisions(false);
    run(db, &[details(true)], &d).await?;
    let renamed = || {
        b("Details", "details")
            .column("id", INT, false)
            .primary_key(None)
            .column("ext_id", BIG, false)
            .unique()
    };
    let ops = applies(
        db,
        &[renamed().build().unwrap()],
        &d,
        &["2 rename column details.external_id to ext_id"],
    )
    .await?;
    let sql: Vec<String> = (ops[0].statements.iter())
        .map(|s| format!("{} {:?}", s.sql, s.params))
        .collect();
    assert!(
        sql.iter().any(|s| s.contains("details_ext_id_ukey")),
        "{sql:?}"
    );
    assert_eq!(
        uniques(db, "details").await,
        [uq("details_ext_id_ukey", &["ext_id"])]
    );
    let both = renamed()
        .column("external_id", BIG, false)
        .unique()
        .build()
        .unwrap();
    applies(
        db,
        &[both],
        &d,
        &[
            "4 add column details.external_id (bigint)",
            "8 add unique constraint to details (external_id)",
        ],
    )
    .await?;
    assert_eq!(
        uniques(db, "details").await,
        [
            uq("details_ext_id_ukey", &["ext_id"]),
            uq("details_external_id_ukey", &["external_id"])
        ]
    );
    Ok(())
});

// ---- Canyon's name taken by an object outside the model

db_test!(unique_name_taken_outside_the_model, async |db| {
    let d = decisions(false);
    let declared = || [details_code("Details", "details", true)];
    exec(
        db,
        &[
            "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, code BIGINT NOT NULL)",
            "CREATE TABLE o (x INT NULL)",
        ],
    )
    .await?;
    // The name taken by something the model can't see: the UNIQUE gets the next one
    let next = async |ops: &[&str]| -> CanyonResult<()> {
        let report = applies(db, &declared(), &d, ops).await;
        report?;
        assert_eq!(only_unique(db, "details").await, "details_code_2_ukey");
        Ok(())
    };
    match backend(db) {
        Backend::Pg => {
            // An index name is a relation name in the schema
            exec(db, &["CREATE INDEX details_code_ukey ON o (x)"]).await?;
            let warnings = plan_warnings(db, &declared(), &d).await?;
            assert_eq!(
                warnings,
                [Warning::NameTaken {
                    table: q("details"),
                    wanted: id("details_code_ukey"),
                    used: id("details_code_2_ukey"),
                }]
            );
            next(&["8 add unique constraint to details (code)"]).await?;
            exec(db, &["DROP TABLE details"]).await?;
            next(&["3 create table details"]).await?;
        }
        Backend::Mssql => {
            // Any constraint of the schema takes the name, an index of another table doesn't
            exec(
                db,
                &["ALTER TABLE o ADD CONSTRAINT details_code_ukey CHECK (x > 0)"],
            )
            .await?;
            next(&["8 add unique constraint to details (code)"]).await?;
            exec(
                db,
                &[
                    "DROP TABLE details",
                    "ALTER TABLE o DROP CONSTRAINT details_code_ukey",
                    "CREATE INDEX details_code_ukey ON o (x)",
                ],
            )
            .await?;
            applies(db, &declared(), &d, &["3 create table details"]).await?;
            assert_eq!(only_unique(db, "details").await, "details_code_ukey");
        }
        Backend::Mysql => {
            // Index names are per table
            exec(db, &["CREATE INDEX details_code_ukey ON o (x)"]).await?;
            applies(
                db,
                &declared(),
                &d,
                &["8 add unique constraint to details (code)"],
            )
            .await?;
            assert_eq!(only_unique(db, "details").await, "details_code_ukey");
        }
    }
    Ok(())
});

// ---- a foreign key whose name is taken gets the next free one

db_test!(foreign_key_name_taken_outside_the_model, async |db| {
    let d = decisions(false);
    exec(
        db,
        &[
            "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, code BIGINT NOT NULL)",
            "CREATE TABLE entries (id INT NOT NULL PRIMARY KEY, details INT NULL)",
            "CREATE TABLE o (id INT NOT NULL PRIMARY KEY, x INT NULL)",
        ],
    )
    .await?;
    let taken = match backend(db) {
        // Constraint names are per table on PostgreSQL
        Backend::Pg => {
            "ALTER TABLE entries ADD CONSTRAINT entries_details_fkey CHECK (details > 0)"
        }
        // Any object of the schema
        Backend::Mssql => "ALTER TABLE o ADD CONSTRAINT entries_details_fkey CHECK (x > 0)",
        // Foreign key names are per database on MySQL
        Backend::Mysql => {
            "ALTER TABLE o ADD CONSTRAINT entries_details_fkey FOREIGN KEY (x) REFERENCES details (id)"
        }
    };
    let entries = b("Entries", "entries")
        .column("id", INT, false)
        .primary_key(None)
        .column("details", INT, true)
        .foreign_key("details", "id")
        .build()
        .unwrap();
    let details = b("Details", "details")
        .column("id", INT, false)
        .primary_key(None)
        .column("code", BIG, false)
        .build()
        .unwrap();
    let desired = [details, entries];
    // A foreign key isn't an index on PostgreSQL and SQL Server: an index of its name
    // doesn't take it
    let index = match backend(db) {
        Backend::Pg => Some((
            "CREATE INDEX entries_details_fkey ON o (x)",
            "DROP INDEX entries_details_fkey",
        )),
        Backend::Mssql => Some((
            "CREATE INDEX entries_details_fkey ON o (x)",
            "DROP INDEX entries_details_fkey ON o",
        )),
        Backend::Mysql => None,
    };
    if let Some((create, drop)) = index {
        exec(db, &[create]).await?;
        assert_eq!(plan_warnings(db, &desired, &d).await?, []);
        exec(db, &[drop]).await?;
    }
    exec(db, &[taken]).await?;
    let warnings = plan_warnings(db, &desired, &d).await?;
    assert_eq!(
        warnings,
        [Warning::NameTaken {
            table: q("entries"),
            wanted: id("entries_details_fkey"),
            used: id("entries_details_2_fkey"),
        }]
    );
    applies(
        db,
        &desired,
        &d,
        &["11 add foreign key entries (details) to details"],
    )
    .await?;
    assert_eq!(fk_names(db, "entries").await, ["entries_details_2_fkey"]);
    Ok(())
});

// ---- no limit at the ninth name: the smallest free number wins

db_test!(key_names_past_the_ninth, async |db| {
    let d = decisions(false);
    exec(
        db,
        &[
            "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, code BIGINT NOT NULL)",
            "CREATE TABLE entries (id INT NOT NULL PRIMARY KEY, details INT NULL)",
            "CREATE TABLE o (id INT NOT NULL PRIMARY KEY, x INT NULL)",
        ],
    )
    .await?;
    // `entries_details_fkey` and `_2_` to `_11_` taken by objects outside the model; on
    // the servers that ignore case one of them in capitals
    for n in 1..=11 {
        let name = match n {
            1 => "entries_details_fkey".to_owned(),
            7 if backend(db) != Backend::Pg => "ENTRIES_DETAILS_7_FKEY".to_owned(),
            n => format!("entries_details_{n}_fkey"),
        };
        let taker = match backend(db) {
            Backend::Pg => {
                format!("ALTER TABLE entries ADD CONSTRAINT {name} CHECK (details > {n})")
            }
            Backend::Mssql => format!("ALTER TABLE o ADD CONSTRAINT {name} CHECK (x > {n})"),
            Backend::Mysql => format!(
                "ALTER TABLE o ADD CONSTRAINT {name} FOREIGN KEY (x) REFERENCES details (id)"
            ),
        };
        exec(db, &[&taker]).await?;
    }
    let desired = [
        b("Details", "details")
            .column("id", INT, false)
            .primary_key(None)
            .column("code", BIG, false)
            .build()
            .unwrap(),
        b("Entries", "entries")
            .column("id", INT, false)
            .primary_key(None)
            .column("details", INT, true)
            .foreign_key("details", "id")
            .build()
            .unwrap(),
    ];
    assert_eq!(
        plan_warnings(db, &desired, &d).await?,
        [Warning::NameTaken {
            table: q("entries"),
            wanted: id("entries_details_fkey"),
            used: id("entries_details_12_fkey"),
        }]
    );
    applies(
        db,
        &desired,
        &d,
        &["11 add foreign key entries (details) to details"],
    )
    .await?;
    assert_eq!(fk_names(db, "entries").await, ["entries_details_12_fkey"]);
    Ok(())
});

// ---- a numbered name follows a rename like the first one: the new table's first
// ---- name, or the next free number (MySQL: foreign keys keep their names)

db_test!(numbered_names_follow_renames, async |db| {
    let d = decisions(false);
    exec(
        db,
        &[
            "CREATE TABLE details (id INT NOT NULL PRIMARY KEY)",
            "CREATE TABLE entries (id INT NOT NULL PRIMARY KEY, details INT NULL, code BIGINT NOT NULL)",
            "CREATE TABLE o (id INT NOT NULL PRIMARY KEY, x INT NULL)",
        ],
    )
    .await?;
    // Objects outside the model holding the names `table` would give the keys
    let takers = |table: &str| -> Vec<String> {
        let (fk, uk) = (
            format!("{table}_details_fkey"),
            format!("{table}_code_ukey"),
        );
        match backend(db) {
            Backend::Pg => vec![
                format!("ALTER TABLE entries ADD CONSTRAINT {fk} CHECK (details > 0)"),
                format!("CREATE INDEX {uk} ON o (x)"),
            ],
            Backend::Mssql => vec![
                format!("ALTER TABLE o ADD CONSTRAINT {fk} CHECK (x > 0)"),
                format!("ALTER TABLE o ADD CONSTRAINT {uk} CHECK (x > 1)"),
            ],
            Backend::Mysql => vec![
                format!(
                    "ALTER TABLE o ADD CONSTRAINT {fk} FOREIGN KEY (x) REFERENCES details (id)"
                ),
                format!("CREATE INDEX {uk} ON entries (code)"),
            ],
        }
    };
    let run_sql = async |statements: Vec<String>| -> CanyonResult<()> {
        let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
        exec(db, &refs).await
    };
    let details = || {
        b("Details", "details")
            .column("id", INT, false)
            .primary_key(None)
            .build()
            .unwrap()
    };
    let entries = |table: &str, code: &str| {
        b("Entries", table)
            .column("id", INT, false)
            .primary_key(None)
            .column("details", INT, true)
            .foreign_key("details", "id")
            .column(code, BIG, false)
            .unique()
            .build()
            .unwrap()
    };
    run_sql(takers("entries")).await?;
    run(db, &[details(), entries("entries", "code")], &d).await?;
    assert_eq!(fk_names(db, "entries").await, ["entries_details_2_fkey"]);
    assert_eq!(
        uniques(db, "entries").await,
        [uq("entries_code_2_ukey", &["code"])]
    );

    // The new table's first names are taken too: the next free number
    run_sql(takers("entry_lines")).await?;
    applies(
        db,
        &[details(), entries("entry_lines", "code")],
        &d,
        &["2 rename table entries to entry_lines"],
    )
    .await?;
    let fk = match backend(db) {
        Backend::Mysql => "entries_details_2_fkey",
        _ => "entry_lines_details_2_fkey",
    };
    assert_eq!(fk_names(db, "entry_lines").await, [fk]);
    assert_eq!(
        uniques(db, "entry_lines").await,
        [uq("entry_lines_code_2_ukey", &["code"])]
    );

    // A column rename: the first name is free, so the key gets it
    applies(
        db,
        &[details(), entries("entry_lines", "ref_code")],
        &d,
        &["2 rename column entry_lines.code to ref_code"],
    )
    .await?;
    assert_eq!(
        uniques(db, "entry_lines").await,
        [uq("entry_lines_ref_code_ukey", &["ref_code"])]
    );
    Ok(())
});

// ---- MySQL names an unnamed UNIQUE after its column, even one ending in `_ukey`

db_test_on!(
    mysql_unique_named_like_its_column,
    "mysql",
    crate::constants::MYSQL_DS,
    async |db| {
        exec(
            db,
            &["CREATE TABLE z (id INT NOT NULL PRIMARY KEY, order_ukey INT NULL UNIQUE)"],
        )
        .await?;
        assert_eq!(uniques(db, "z").await, [uq("order_ukey", &["order_ukey"])]);
        let z = b("Z", "z")
            .column("id", INT, false)
            .primary_key(None)
            .column("order_ukey", INT, true)
            .build()
            .unwrap();
        applies(db, &[z], &decisions(false), &[]).await?;
        assert_eq!(uniques(db, "z").await, [uq("order_ukey", &["order_ukey"])]);
        Ok(())
    }
);

// ---- MySQL foreign keys on the left part of a dropped UNIQUE

db_test_on!(
    mysql_fk_on_a_left_prefix_of_a_unique,
    "mysql",
    crate::constants::MYSQL_DS,
    async |db| {
        exec_loose_fks(
            db,
            &[
                "CREATE TABLE details (id INT NOT NULL PRIMARY KEY, a INT NOT NULL, b INT NOT NULL, \
                 UNIQUE KEY d_ab_hand (a, b))",
                "CREATE TABLE x (id INT NOT NULL PRIMARY KEY, da INT NULL, \
                 CONSTRAINT x_da_fkey FOREIGN KEY (da) REFERENCES details (a))",
                "INSERT INTO details (id, a, b) VALUES (1, 1, 1)",
                "INSERT INTO x (id, da) VALUES (1, 1)",
            ],
        )
        .await?;
        let desired = b("Details", "details")
            .column("id", INT, false)
            .primary_key(None)
            .column("a", INT, false)
            .build()
            .unwrap();
        let d = decisions(true);
        refuses(
            db,
            std::slice::from_ref(&desired),
            &d,
            &[Conflict::UniqueReferenced {
                table: q("details"),
                columns: vec![id("a"), id("b")],
                referenced_by: q("x"),
            }],
        )
        .await?;
        exec(db, &["ALTER TABLE details ADD UNIQUE KEY d_a_hand (a)"]).await?;
        applies(
            db,
            &[desired],
            &d,
            &[
                "1 drop foreign key x_da_fkey of x",
                "6 drop unique constraint d_ab_hand of details",
                "10 drop column details.b",
                "11 add foreign key x (da) to details",
            ],
        )
        .await?;
        assert_eq!(uniques(db, "details").await, [uq("d_a_hand", &["a"])]);
        refused(db, "INSERT INTO x (id, da) VALUES (2, 9)").await;
        Ok(())
    }
);

// ---- the name a column rename freed, taken by a new UNIQUE in a run that also
// cycles a foreign key. One run can't do both: the resolver pairs columns by name first,
// so `slug` can't be renamed while the model still has a `slug`

db_test!(freed_name_reused_while_a_key_is_cycled, async |db| {
    let d = decisions(false);
    let t = |cols: &[&str]| {
        let mut t = b("T", "t").column("id", INT, false).primary_key(None);
        for c in cols {
            t = t.column(c, text(20), false).unique();
        }
        t.build().unwrap()
    };
    run(db, &[t(&["slug"])], &d).await?;
    applies(
        db,
        &[t(&["handle"])],
        &d,
        &["2 rename column t.slug to handle"],
    )
    .await?;
    exec(
        db,
        &[
            DETAILS_TWO_UNIQUES[0],
            DETAILS_TWO_UNIQUES[1],
            ENTRIES_TO_CODE,
            "INSERT INTO details (id, code) VALUES (1, 10)",
            "INSERT INTO entries (id, details_code) VALUES (1, 10)",
        ],
    )
    .await?;
    applies(
        db,
        &[
            t(&["handle", "slug"]),
            details_code("Details", "details", false),
            entries_code(Some("details")),
        ],
        &d,
        &[
            "1 drop foreign key entries_details_code_fkey of entries",
            "4 add column t.slug (text(20))",
            "6 drop unique constraint details_code_ukey of details",
            "8 add unique constraint to t (slug)",
            "11 add foreign key entries (details_code) to details",
        ],
    )
    .await?;
    assert_eq!(
        uniques(db, "t").await,
        [
            uq("t_handle_ukey", &["handle"]),
            uq("t_slug_ukey", &["slug"])
        ]
    );
    assert_eq!(
        uniques(db, "details").await,
        [uq("details_code_hand", &["code"])]
    );
    refused(db, "INSERT INTO entries (id, details_code) VALUES (2, 99)").await;
    Ok(())
});

// ---- MySQL foreign keys on the left part of a primary key that changes.
// MySQL 8.4+ won't add such a key back (6125) and the drop before it can't be rolled
// back, so the plan stops first on every version; with a whole key on `a` it goes round

db_test_on!(
    mysql_fk_on_a_left_prefix_of_a_primary_key,
    "mysql",
    crate::constants::MYSQL_DS,
    async |db| {
        exec_loose_fks(
            db,
            &[
                "CREATE TABLE t (a INT NOT NULL, b INT NOT NULL, c INT NOT NULL, PRIMARY KEY (a, b))",
                "CREATE TABLE x (id INT NOT NULL PRIMARY KEY, da INT NULL, \
                 CONSTRAINT x_da_fkey FOREIGN KEY (da) REFERENCES t (a))",
                "INSERT INTO t (a, b, c) VALUES (1, 1, 1)",
                "INSERT INTO x (id, da) VALUES (1, 1)",
            ],
        )
        .await?;
        let desired = b("T", "t")
            .column("a", INT, false)
            .primary_key(None)
            .column("b", INT, false)
            .column("c", INT, false)
            .primary_key(None)
            .build()
            .unwrap();
        let d = decisions(true);
        refuses(
            db,
            std::slice::from_ref(&desired),
            &d,
            &[Conflict::KeyReferenced {
                table: q("t"),
                columns: vec![id("a")],
                referenced_by: q("x"),
            }],
        )
        .await?;
        exec(db, &["ALTER TABLE t ADD UNIQUE KEY t_a_hand (a)"]).await?;
        applies(
            db,
            &[desired],
            &d,
            &[
                "1 drop foreign key x_da_fkey of x",
                "6 drop primary key of t",
                "8 add primary key to t (a, c)",
                "11 add foreign key x (da) to t",
            ],
        )
        .await?;
        assert_eq!(count(db, "x WHERE da = 1").await?, 1);
        refused(db, "INSERT INTO x (id, da) VALUES (2, 9)").await;
        Ok(())
    }
);

// ---- SQL Server UNIQUE options. `IGNORE_DUP_KEY` is still a key a foreign key
// can use; a disabled one isn't (1776), so introspection leaves it out

db_test_on!(
    mssql_unique_options,
    "mssql",
    crate::constants::SQL_SERVER_DS,
    async |db| {
        exec(
            db,
            &[
                "CREATE TABLE g (id INT NOT NULL PRIMARY KEY, c BIGINT NOT NULL, \
                 CONSTRAINT g_c_hand UNIQUE (c) WITH (IGNORE_DUP_KEY = ON))",
                "CREATE TABLE k (id INT NOT NULL PRIMARY KEY, c BIGINT NOT NULL, \
                 CONSTRAINT k_c_hand UNIQUE (c))",
                "ALTER INDEX k_c_hand ON k DISABLE",
            ],
        )
        .await?;
        assert_eq!(uniques(db, "g").await, [uq("g_c_hand", &["c"])]);
        assert_eq!(uniques(db, "k").await, []);
        let child = |target: &str| {
            b("H", "h")
                .column("id", INT, false)
                .primary_key(None)
                .column("v", BIG, true)
                .foreign_key(target, "c")
                .build()
                .unwrap()
        };
        let d = decisions(false);
        refuses(db, &[child("k")], &d, &[not_key("h", "v", "k")]).await?;
        applies(
            db,
            &[child("g")],
            &d,
            &["3 create table h", "11 add foreign key h (v) to g"],
        )
        .await?;
        Ok(())
    }
);

// ---- DuplicateUniqueName: two declared uniques Canyon would give one name

db_test!(two_uniques_one_name, async |db| {
    let t = |entity: &str, table: &str, column: &str| {
        b(entity, table)
            .column("id", INT, false)
            .primary_key(None)
            .column(column, INT, false)
            .unique()
            .build()
            .unwrap()
    };
    refuses(
        db,
        &[t("Ab", "a_b", "c"), t("A", "a", "b_c")],
        &decisions(false),
        &[Conflict::InvalidModel(ModelIssue::DuplicateUniqueName {
            name: id("a_b_c_ukey"),
            first: q("a"),
            second: q("a_b"),
        })],
    )
    .await
});

// ---- The CRUD models on a database with nothing: the FKs to `external_id` need the
// `unique` on it (with only the database's UNIQUEs this stopped with `ForeignKeyNotKey`)

db_test!(crud_models_on_an_empty_database, async |db| {
    let resolved = canyon_sql::migrations::resolve(None, &[crate::tests_models::ENTITIES]).unwrap();
    let d = decisions(false);
    let ops = match plan(db, &resolved.tables, &d).await? {
        Ok(ops) => shown(&ops),
        Err(conflicts) => panic!("{conflicts:#?}"),
    };
    assert!(
        ops.contains(
            &"11 add foreign key tournament_entries (details_id) to tournament_details".to_owned()
        ) && ops.contains(
            &"11 add foreign key tournament_entries (organizer_id) to tournament_organizers"
                .to_owned()
        ),
        "{ops:?}"
    );
    run(db, &resolved.tables, &d).await?;
    assert_eq!(
        plan(db, &resolved.tables, &d).await?.map(|o| shown(&o)),
        Ok(vec![])
    );
    assert_eq!(
        uniques(db, "tournament_details").await,
        [uq("tournament_details_external_id_ukey", &["external_id"])]
    );
    assert_eq!(
        uniques(db, "tournament_organizers").await,
        [uq(
            "tournament_organizers_external_id_ukey",
            &["external_id"]
        )]
    );
    // The snapshot keeps them
    let json: String = db
        .conn()
        .query_one_for("SELECT model FROM canyon_schema_snapshot", &[])
        .await?;
    let doc = canyon_migrations::memory::SnapshotDoc::from_json(&json).expect("a snapshot");
    let stored = doc.tables.table(&q("tournament_details")).unwrap();
    assert_eq!(stored.unique_keys.len(), 1);
    exec(
        db,
        &[
            "INSERT INTO tournament_details (external_id, description) VALUES (7, 'd')",
            "INSERT INTO tournament_organizers (external_id, name) VALUES (8, 'o')",
            "INSERT INTO tournament_entries (details_id, organizer_id, label) VALUES (7, 8, 'e')",
        ],
    )
    .await?;
    refused(
        db,
        "INSERT INTO tournament_details (external_id, description) VALUES (7, 'again')",
    )
    .await;
    refused(
        db,
        "INSERT INTO tournament_entries (details_id, organizer_id, label) VALUES (9, 8, 'orphan')",
    )
    .await;
    Ok(())
});

// ---- A unique on a table in another schema: made, read back, its FK across schemas

db_test!(unique_in_another_schema, async |db| {
    let s1 = db.schema("s1");
    let details_s1 = b("Details", "details")
        .schema(&s1)
        .column("id", INT, false)
        .primary_key(None)
        .column("external_id", BIG, false)
        .unique()
        .build()
        .unwrap();
    let target = format!("{s1}.details");
    let entries_t = b("Entries", "entries")
        .column("id", INT, false)
        .primary_key(None)
        .column("details_id", BIG, true)
        .foreign_key(&target, "external_id")
        .build()
        .unwrap();
    let d = decisions(false);
    let create_schema = format!("0 create schema {s1}");
    let create_details = format!("3 create table {s1}.details");
    let add_fk = format!("11 add foreign key entries (details_id) to {s1}.details");
    applies(
        db,
        &[details_s1.clone(), entries_t.clone()],
        &d,
        &[
            &create_schema,
            "3 create table entries",
            &create_details,
            &add_fk,
        ],
    )
    .await?;
    let catalog = read(db, &[canyon_migrations::model::Ident::new(&s1).unwrap()]).await;
    assert_eq!(
        uniques_in(&catalog, &target),
        [uq("details_external_id_ukey", &["external_id"])]
    );
    // Undeclared: dropped there too
    let plain = b("Details", "details")
        .schema(&s1)
        .column("id", INT, false)
        .primary_key(None)
        .column("external_id", BIG, false)
        .build()
        .unwrap();
    let drop = format!("6 drop unique constraint details_external_id_ukey of {s1}.details");
    applies(
        db,
        &[plain, entries(false)],
        &d,
        &[
            "1 drop foreign key entries_details_id_fkey of entries",
            &drop,
        ],
    )
    .await?;
    let catalog = read(db, &[canyon_migrations::model::Ident::new(&s1).unwrap()]).await;
    assert_eq!(uniques_in(&catalog, &target), []);
    Ok(())
});
