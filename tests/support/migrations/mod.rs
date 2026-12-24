//! Helpers the migrations tests share: names, settings, reading the database back,
//! running one op, the lock, small queries and the outcome of a plan.

pub(crate) mod apps;
pub(crate) mod plans;

use crate::support::Backend;
use crate::support::test_db::TestDb;
use canyon_migrations::dialect::DdlDialect;
use canyon_migrations::introspect::{Catalog, introspect};
use canyon_migrations::model::{Ident, QualifiedName, SchemaModel, TableDef};
use canyon_migrations::op::{Ctx, Op, Statement};
use canyon_migrations::planning::{Conflict, Decisions, Info};
use canyon_migrations::runner::MigrationsConfig;
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseConnector, DatabaseType, DbConnection};
use canyon_sql::core::{CanyonRows, SqlType};
use canyon_sql::migrations::{DbIdentity, Target, plan_models_with};
use canyon_sql::query::QueryParameter;

/// A matcher for one `Conflict` variant, with its name: `kind!(KeyTooLong)`. The compiler
/// checks that the variant exists, and a failed assert prints its name.
macro_rules! kind {
    ($variant:ident) => {
        crate::support::migrations::IsConflict(stringify!($variant), |c| {
            matches!(c, canyon_migrations::planning::Conflict::$variant { .. })
        })
    };
}
pub(crate) use kind;

/// A matcher made by [`kind!`].
#[derive(Clone, Copy)]
pub(crate) struct IsConflict(pub(crate) &'static str, pub(crate) fn(&Conflict) -> bool);

impl std::fmt::Debug for IsConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Checks that `found` has exactly the conflicts `want` matches, in the same order.
/// `what` says where they come from, for the failure message.
#[track_caller]
pub(crate) fn assert_conflicts(what: &str, found: &[Conflict], want: &[IsConflict]) {
    let ok = found.len() == want.len() && found.iter().zip(want).all(|(c, w)| (w.1)(c));
    assert!(
        ok,
        "{what}: wanted the conflicts {want:?}, found {found:#?}"
    );
}

pub(crate) const HISTORY: &str = "canyon_migration_history";

pub(crate) const SNAPSHOT: &str = "canyon_schema_snapshot";

pub(crate) const INT: SqlType = SqlType::Int;

pub(crate) const BIG: SqlType = SqlType::BigInt;

pub(crate) fn text(n: u32) -> SqlType {
    SqlType::Text { max_len: Some(n) }
}

pub(crate) fn q(s: &str) -> QualifiedName {
    QualifiedName::parse(s).expect("a valid name")
}

pub(crate) fn id(s: &str) -> Ident {
    Ident::new(s).expect("a valid name")
}

pub(crate) fn settings(lock_timeout_secs: u64) -> MigrationsConfig {
    MigrationsConfig {
        enabled: true,
        at_startup: false,
        lock_timeout_secs,
        ..MigrationsConfig::default()
    }
}

pub(crate) fn league() -> TableDef {
    TableDef::builder("League", "league")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("name", SqlType::Text { max_len: Some(50) }, true)
        .build()
        .expect("a valid table")
}

pub(crate) fn lock_for(db: DatabaseType) -> (Statement, Statement) {
    canyon_migrations::with_dialect!(db, D => (D::try_lock(), D::unlock()))
}

pub(crate) fn params(st: &Statement) -> Vec<&dyn QueryParameter> {
    st.params.iter().map(|p| p.as_query_param()).collect()
}

pub(crate) async fn rows(db: &TestDb, sql: &str) -> CanyonResult<usize> {
    Ok(db.conn().query_rows(sql, &[]).await?.len())
}

/// `true` if another session can take the migration lock right now, without waiting.
pub(crate) async fn lock_free_now(db: &TestDb) -> CanyonResult<bool> {
    let (try_lock, unlock) = lock_for(db.db_type());
    let session = db.conn().acquire().await?;
    let taken: i64 = session
        .query_one_for(&try_lock.sql, &params(&try_lock))
        .await?;
    if taken == 1 {
        session.query_rows(&unlock.sql, &params(&unlock)).await?;
    }
    session.release().await?;
    Ok(taken == 1)
}

/// The first column of every row as text. `NULL` is `None`.
pub(crate) async fn texts(db: &TestDb, sql: &str) -> CanyonResult<Vec<Option<String>>> {
    Ok(match db.conn().query_rows(sql, &[]).await? {
        #[cfg(feature = "postgres")]
        CanyonRows::Postgres(rows) => rows
            .iter()
            .map(|r| r.get::<usize, Option<String>>(0))
            .collect(),
        #[cfg(feature = "mssql")]
        CanyonRows::Tiberius(rows) => rows
            .iter()
            .map(|r| r.get::<&str, usize>(0).map(str::to_owned))
            .collect(),
        #[cfg(feature = "mysql")]
        CanyonRows::MySQL(rows) => rows
            .iter()
            .map(|r| r.get::<Option<String>, usize>(0).flatten())
            .collect(),
    })
}

pub(crate) async fn read(db: &TestDb, schemas: &[Ident]) -> Catalog {
    introspect(db.conn(), db.db_type(), schemas)
        .await
        .expect("introspection works")
}

pub(crate) async fn read_model(db: &TestDb) -> SchemaModel {
    read(db, &[]).await.model
}

pub(crate) fn lower_for(db: DatabaseType, op: &Op, ctx: &Ctx<'_>) -> Vec<Statement> {
    canyon_migrations::with_dialect!(db, D => D::lower(op, ctx)).expect("lowering works")
}

/// Turns `op` into SQL for what the database has now, and runs it.
pub(crate) async fn apply(db: &TestDb, op: &Op) -> CanyonResult<()> {
    let catalog = read(db, &[]).await;
    for st in lower_for(db.db_type(), op, &ctx(&catalog)) {
        db.conn().execute(&st.sql, &params(&st)).await?;
    }
    Ok(())
}

pub(crate) fn ctx(catalog: &Catalog) -> Ctx<'_> {
    Ctx {
        default_schema: &catalog.default_schema,
        no_backslash_escapes: catalog.no_backslash_escapes,
        actual: &catalog.model,
    }
}

/// Reads one number with `SELECT CAST(<expr> AS bigint) FROM <from>`.
pub(crate) async fn num(db: &TestDb, expr: &str, from: &str) -> CanyonResult<i64> {
    let ty = match db.backend() {
        Backend::Mysql => "SIGNED",
        _ => "BIGINT",
    };
    db.conn()
        .query_one_for(&format!("SELECT CAST({expr} AS {ty}) FROM {from}"), &[])
        .await
}

pub(crate) async fn count(db: &TestDb, from: &str) -> CanyonResult<i64> {
    num(db, "COUNT(*)", from).await
}

/// A migration target for `conn`, called like the datasource `name`.
pub(crate) fn target_of<'a>(
    name: &'a str,
    conn: &'a DatabaseConnector,
    settings: MigrationsConfig,
) -> Target<'a> {
    Target {
        datasource: name,
        conn,
        settings,
        identity: DbIdentity::default(),
    }
}

/// The test database as the only target, called `scenario`.
pub(crate) fn target(db: &TestDb, settings: MigrationsConfig) -> [Target<'_>; 1] {
    [target_of("scenario", db.conn(), settings)]
}

/// The descriptions of the ops `plan_models` plans, or its conflicts. We leave out the
/// creation of Canyon's own tables. If `decisions` is given, it's used instead of the
/// ones from `settings`.
pub(crate) async fn planned(
    db: &TestDb,
    settings: &MigrationsConfig,
    desired: &[TableDef],
    decisions: Option<&Decisions>,
) -> CanyonResult<(Result<Vec<String>, Vec<Conflict>>, Vec<Info>)> {
    let plan = plan_models_with(&target(db, *settings), desired, decisions).await?;
    let one = &plan.datasources[0];
    let outcome = match &one.outcome {
        Ok(ops) => Ok(ops
            .iter()
            .map(|o| o.description.clone())
            .filter(|d| !makes_a_canyon_table(d))
            .collect()),
        Err(c) => Err(c.clone()),
    };
    Ok((outcome, one.infos.clone()))
}

/// `true` if the description is the `CREATE TABLE` of Canyon's history or snapshot table.
/// It must be exactly that, so a table in a schema called `canyon_…` doesn't count.
pub(crate) fn makes_a_canyon_table(description: &str) -> bool {
    [HISTORY, SNAPSHOT]
        .iter()
        .any(|t| description == format!("create table {t}"))
}

/// The names of the foreign keys of `table`, as the test's own login sees them. Empty if
/// the table doesn't exist.
pub(crate) async fn fk_names(db: &TestDb, table: &str) -> Vec<String> {
    let model = read(db, &[]).await.model;
    let Some(t) = model.table(&q(table)) else {
        return Vec::new();
    };
    (t.foreign_keys.iter())
        .filter_map(|fk| fk.name.as_ref().map(ToString::to_string))
        .collect()
}

/// `(table, COUNT(*), MAX(id))` for each of Canyon's tables in the database. If a run
/// wrote history or a snapshot, these change.
pub(crate) async fn canyon_rows(
    db: &TestDb,
    catalog: &Catalog,
) -> CanyonResult<Vec<(String, i64, i64)>> {
    let mut found = Vec::new();
    for table in &catalog.canyon_tables {
        let rows = count(db, table).await?;
        let last = num(db, "COALESCE(MAX(id), 0)", table).await?;
        found.push((table.clone(), rows, last));
    }
    Ok(found)
}

/// What a failed run without a transaction (MySQL) left behind: the ops that ran and the
/// foreign keys that are still dropped. Panics on any other error, and on the error of a
/// run inside a transaction.
pub(crate) fn kept(
    err: &canyon_sql::migrations::MigrationError,
) -> (&[String], &[canyon_migrations::error::MissingKey]) {
    use canyon_migrations::error::Kept;
    use canyon_sql::migrations::MigrationError;
    let MigrationError::Apply {
        kept: Some(kept), ..
    } = err
    else {
        panic!("not an apply error without a transaction: {err}");
    };
    let Kept {
        ran, missing_keys, ..
    } = &**kept;
    (ran, missing_keys)
}

/// `table.name` of each foreign key a failed run left dropped.
pub(crate) fn missing(keys: &[canyon_migrations::error::MissingKey]) -> Vec<String> {
    (keys.iter())
        .map(|k| format!("{}.{}", k.table, k.name))
        .collect()
}
