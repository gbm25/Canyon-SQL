//! Every way a migration run can fail, with the text the user reads.

use crate::dialect::LowerError;
use crate::introspect::IntrospectError;
use crate::memory::SnapshotError;
use crate::model::{Ident, ModelError, QualifiedName};
use crate::planning::{Conflict, ConflictReport, Warning};
use crate::report::DatasourceReport;
use canyon_core::error::CanyonError;
use std::fmt;

/// What a failed MySQL run did with the foreign keys it had dropped and not added back
/// yet: MySQL can't roll back DDL, so Canyon adds them back itself. Every key the run
/// dropped, also the ones the plan drops for good (unless every op ran and only Canyon's
/// own write after them failed): the run didn't finish, so the database stays as close
/// to how it was as it can. Each add back copies the table that has the
/// key (MySQL checks its rows), so it can take a while on a big table.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Restore {
    pub restored: Vec<ForeignKeyBack>,
    pub not_restored: Vec<ForeignKeyBack>,
}

/// One of those keys, with the names the ops that ran left it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForeignKeyBack {
    pub table: QualifiedName,
    pub name: Ident,
    /// The SQL that adds it back. Empty when Canyon can't write it, or (a bug) can't
    /// follow the ops that ran: then check it by hand.
    pub statements: Vec<String>,
    /// What the plan does with it.
    pub plan: KeyPlan,
}

/// What the plan of a failed run does with a key the run dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyPlan {
    /// The plan adds it back and its table has an entity: the next run adds it back.
    NextRun,
    /// The plan adds it back, but its table has no entity: only this run would have.
    NoEntity,
    /// The plan drops it for good: the next run drops it again.
    ForGood,
    /// The plan drops it for good, and it has options Canyon doesn't write (`ON DELETE
    /// CASCADE`): not added back, since it would come back without them.
    ForGoodWithOptions(String),
    /// The run dropped its table or one of its columns (or what it points at) before it
    /// failed: it can't come back. Its names are the ones it had when it was dropped.
    Gone,
    /// Canyon couldn't follow the ops that ran (a bug): check it by hand.
    Unknown,
}

impl ForeignKeyBack {
    pub(crate) fn new(
        table: QualifiedName,
        name: Ident,
        statements: Vec<String>,
        plan: KeyPlan,
    ) -> Self {
        Self {
            table,
            name,
            statements,
            plan,
        }
    }
}

impl fmt::Display for Restore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let named = |k: &ForeignKeyBack| format!("`{}` of `{}`", k.name, k.table);
        if !self.restored.is_empty() {
            let keys: Vec<String> = (self.restored.iter())
                .map(|k| match k.plan {
                    KeyPlan::ForGood => format!("{} (the plan drops it)", named(k)),
                    _ => named(k),
                })
                .collect();
            write!(
                f,
                "\n  Canyon added back the foreign keys it had dropped: {}.",
                keys.join(", ")
            )?;
        }
        if !self.not_restored.is_empty() {
            write!(
                f,
                "\n  Canyon couldn't add back these foreign keys it had dropped:"
            )?;
            for k in &self.not_restored {
                write!(f, "\n    - {}: ", named(k))?;
                let sql = k.statements.join("; ");
                match (&k.plan, sql.is_empty()) {
                    (KeyPlan::Gone, _) => write!(f, "its table or a column is gone")?,
                    (KeyPlan::Unknown, _) => write!(
                        f,
                        "Canyon can't tell what the plan does with it, check it by hand"
                    )?,
                    (KeyPlan::NextRun, _) => write!(f, "the next run adds it back")?,
                    (KeyPlan::ForGood, true) => {
                        write!(f, "the plan drops it (the next run drops it again)")?;
                    }
                    (KeyPlan::ForGood, false) => write!(
                        f,
                        "the plan drops it (the next run drops it again). Its SQL: {sql}"
                    )?,
                    (KeyPlan::ForGoodWithOptions(options), _) => write!(
                        f,
                        "the plan drops it (the next run drops it again), and Canyon can't write it with `{options}`"
                    )?,
                    (KeyPlan::NoEntity, true) => {
                        write!(f, "Canyon can't write it, add it by hand")?
                    }
                    (KeyPlan::NoEntity, false) => write!(f, "add it by hand: {sql}")?,
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum MigrationError {
    /// Per datasource. Nothing was applied.
    Conflicts(Vec<(String, Vec<Conflict>)>),
    // Boxed: the driver errors are large, and every `Result` carries this type
    Database {
        datasource: String,
        stage: &'static str,
        source: Box<CanyonError>,
    },
    Introspection {
        datasource: String,
        source: Box<IntrospectError>,
    },
    LockTimeout {
        datasource: String,
        waited_secs: u64,
    },
    Snapshot {
        datasource: String,
        source: SnapshotError,
    },
    Apply {
        datasource: String,
        op: String,
        statement: String,
        source: Box<CanyonError>,
        /// The plan ran inside a transaction (false for MySQL).
        transactional: bool,
        /// The transaction was rolled back. Only meaningful when `transactional`.
        rolled_back: bool,
        /// Without a transaction (MySQL): what Canyon did with the foreign keys the run
        /// had dropped to make a change. `None` when there were none.
        restore: Option<Box<Restore>>,
        /// The plan's warnings. The message shows them when what ran stays (no
        /// transaction, or the rollback failed).
        warnings: Vec<Warning>,
    },
    Lower {
        datasource: String,
        source: LowerError,
    },
    /// The plan ran but its COMMIT failed: whether the database kept it isn't known.
    Commit {
        datasource: String,
        source: Box<CanyonError>,
    },
    /// A datasource `canyon.toml` sets up in a way the run can't use: no name, a name the
    /// history can't store, no connection, or the same database as another datasource.
    Config { datasource: String, detail: String },
    /// A datasource would migrate, but the entity set is empty. Nothing was read.
    NoEntities { datasource: String },
    /// The entities can't make a model (two on one table, a bad table). Nothing was read.
    InvalidEntities(Vec<ModelError>),
    /// Something failed before any datasource was involved (reading the configuration).
    Setup {
        stage: &'static str,
        source: Box<CanyonError>,
    },
    /// The user aborted `--canyon-interactive` (`a`, or the input is closed), or stopped
    /// with no conflict left. Nothing ran.
    Aborted,
    /// A datasource failed after others were applied: those stay applied, there is no
    /// transaction across databases. The ones after the failed one were not attempted.
    PartlyApplied {
        applied: Vec<DatasourceReport>,
        not_attempted: Vec<String>,
        error: Box<MigrationError>,
    },
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflicts(per_datasource) => {
                for (i, (datasource, conflicts)) in per_datasource.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    write!(
                        f,
                        "{}",
                        ConflictReport {
                            datasource,
                            conflicts
                        }
                    )?;
                }
                Ok(())
            }
            Self::Database {
                datasource,
                stage,
                source,
            } => write!(
                f,
                "Migrations for datasource `{datasource}` failed while {stage}: {}. Nothing was applied. Check that the database is reachable and the user can run the query, then run again.",
                chain(&**source)
            ),
            Self::Introspection { datasource, source } => write!(
                f,
                "Migrations for datasource `{datasource}` stopped: {}. Nothing was applied. Check that the database is reachable and the user can read its schema, then run again.",
                chain(&**source)
            ),
            Self::LockTimeout {
                datasource,
                waited_secs,
            } => write!(
                f,
                "Another migration is running on `{datasource}`, waited {waited_secs} s. Try again later or raise `lock_timeout_secs`."
            ),
            Self::Snapshot { datasource, source } => {
                write!(
                    f,
                    "Migrations for datasource `{datasource}` failed: {source}."
                )?;
                match source {
                    SnapshotError::Unreadable { .. } => write!(
                        f,
                        " The entities should never hold values read from a database, so this is a Canyon bug: report it with the entity named above. Nothing was applied."
                    ),
                    SnapshotError::UnknownVersion { .. } => write!(
                        f,
                        " It was written by another Canyon version. Run that version, or update Canyon. Nothing was applied."
                    ),
                    _ => write!(
                        f,
                        " It was edited by hand or written by another Canyon version. Run the version that wrote it, or restore the latest row of `canyon_schema_snapshot`. Nothing was applied."
                    ),
                }
            }
            Self::Apply {
                datasource,
                op,
                statement,
                source,
                transactional,
                rolled_back,
                restore,
                warnings,
            } => {
                write!(
                    f,
                    "Migrations for datasource `{datasource}` failed at \"{op}\": {}.\n  Statement: {statement}\n  {}",
                    chain(&**source),
                    match (*transactional, *rolled_back) {
                        (true, true) => format!("`{datasource}` was rolled back."),
                        (true, false) =>
                            "The rollback failed too: check the database before the next run.".to_owned(),
                        (false, _) =>
                            "Statements before this one stay applied (MySQL can't roll back schema changes); the next run continues from here.".to_owned(),
                    }
                )?;
                if let Some(restore) = restore {
                    write!(f, "{restore}")?;
                }
                if !warnings.is_empty() && !(*transactional && *rolled_back) {
                    write!(f, "\n  The plan's warnings, for what ran:")?;
                    for w in warnings {
                        write!(f, "\n  {w}")?;
                    }
                }
                Ok(())
            }
            Self::Commit { datasource, source } => write!(
                f,
                "Migrations for datasource `{datasource}` ran, but committing them failed: {}. The outcome is unknown: check the database and `canyon_migration_history` before the next run.",
                chain(&**source)
            ),
            Self::Lower { datasource, source } => write!(
                f,
                "Migrations for datasource `{datasource}` can't write the SQL: {source}. Nothing was applied. {}",
                lower_advice(source)
            ),
            Self::Config { datasource, detail } => write!(
                f,
                "Migrations for datasource `{datasource}` can't start: {}. Check the datasource in `canyon.toml`.",
                trim_stop(detail)
            ),
            Self::NoEntities { datasource } => write!(
                f,
                "Migrations for datasource `{datasource}` stopped: no entities to migrate. Add `#[canyon_entity]` structs to the crate with `#[canyon_sql::main]` (entities of other crates aren't migrated), or set `migrations = 'disabled'` for this datasource. Nothing was read or written."
            ),
            Self::InvalidEntities(errors) => {
                write!(
                    f,
                    "The entities have {} problem{}, nothing was applied:",
                    errors.len(),
                    if errors.len() == 1 { "" } else { "s" }
                )?;
                for (i, error) in errors.iter().enumerate() {
                    write!(f, "\n  {}. {error}", i + 1)?;
                }
                Ok(())
            }
            Self::Setup { stage, source } => write!(
                f,
                "Migrations couldn't start while {stage}: {}.",
                chain(&**source)
            ),
            Self::Aborted => f.write_str("Aborted: nothing was applied."),
            Self::PartlyApplied {
                applied,
                not_attempted,
                error,
            } => {
                write!(f, "{error}")?;
                // A datasource with nothing to run changed nothing worth naming
                let done: Vec<String> = (applied.iter())
                    .filter(|r| r.statements > 0)
                    .map(|r| {
                        let n = r.statements;
                        format!(
                            "`{}` ({n} statement{})",
                            r.datasource,
                            if n == 1 { "" } else { "s" }
                        )
                    })
                    .collect();
                if !done.is_empty() {
                    write!(
                        f,
                        "\n  Already applied and kept (each database commits on its own): {}.",
                        done.join(", ")
                    )?;
                }
                if !not_attempted.is_empty() {
                    let names: Vec<String> =
                        not_attempted.iter().map(|n| format!("`{n}`")).collect();
                    write!(
                        f,
                        "\n  {} {} not attempted.",
                        names.join(", "),
                        if names.len() == 1 { "was" } else { "were" }
                    )?;
                }
                write!(f, "\n  The next run continues with the rest.")
            }
        }
    }
}

impl std::error::Error for MigrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database { source, .. }
            | Self::Apply { source, .. }
            | Self::Commit { source, .. }
            | Self::Setup { source, .. } => Some(&**source),
            Self::Introspection { source, .. } => Some(&**source),
            Self::Snapshot { source, .. } => Some(source),
            Self::Lower { source, .. } => Some(source),
            Self::PartlyApplied { error, .. } => Some(&**error),
            Self::Conflicts(_)
            | Self::LockTimeout { .. }
            | Self::Config { .. }
            | Self::NoEntities { .. }
            | Self::InvalidEntities(_)
            | Self::Aborted => None,
        }
    }
}

fn lower_advice(error: &LowerError) -> &'static str {
    match error {
        LowerError::GeneratedColumn(_) => {
            "Change the column by hand, or make the field match the database."
        }
        LowerError::DesiredTypeUnknown(_) => "Use a field type Canyon supports.",
        LowerError::UnsupportedType(_) => {
            "Create or change that column by hand, or use another field type."
        }
        _ => "This is a Canyon bug: report it with the entities involved.",
    }
}

/// One closing "." less, so the message can add its own.
fn trim_stop(text: &str) -> &str {
    text.strip_suffix('.').unwrap_or(text)
}

pub(crate) use canyon_core::error::error_chain as chain;

/// What the history table keeps of a failed statement: Canyon's own message and the
/// database's error code, never the server's text (it can quote row values). Only
/// Canyon's message when the database didn't answer with an error.
pub(crate) fn history_error(error: &(dyn std::error::Error + 'static)) -> String {
    let own = error.to_string();
    let own = trim_stop(&own);
    match server_code(error) {
        Some(code) => format!("{own} ({code})"),
        None => own.to_owned(),
    }
}

/// MySQL's lock wait timeout (1205) is the first server error down the chain: the same
/// statement may work on a second try.
pub(crate) fn is_lock_wait(error: &(dyn std::error::Error + 'static)) -> bool {
    server_code(error) == Some(ServerCode::Mysql(1205))
}

/// The code a database server answered with. Shown as `SQLSTATE 23505`,
/// `SQL Server error 2627` or `MySQL error 1062`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(all(feature = "postgres", feature = "mssql", feature = "mysql")),
    allow(dead_code)
)]
pub(crate) enum ServerCode {
    /// PostgreSQL's SQLSTATE.
    Pg(String),
    /// SQL Server's error number.
    Mssql(u32),
    /// MySQL's error number.
    Mysql(u16),
}

impl std::fmt::Display for ServerCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerCode::Pg(state) => write!(f, "SQLSTATE {state}"),
            ServerCode::Mssql(code) => write!(f, "SQL Server error {code}"),
            ServerCode::Mysql(code) => write!(f, "MySQL error {code}"),
        }
    }
}

/// The code of the first server error down the chain.
pub(crate) fn server_code(error: &(dyn std::error::Error + 'static)) -> Option<ServerCode> {
    let mut next = Some(error);
    while let Some(e) = next {
        #[cfg(feature = "postgres")]
        if let Some(db) = (e.downcast_ref::<tokio_postgres::Error>()).and_then(|e| e.as_db_error())
        {
            return Some(ServerCode::Pg(db.code().code().to_owned()));
        }
        #[cfg(feature = "mssql")]
        if let Some(tiberius::error::Error::Server(t)) = e.downcast_ref() {
            return Some(ServerCode::Mssql(t.code()));
        }
        #[cfg(feature = "mysql")]
        if let Some(mysql_async::Error::Server(m)) = e.downcast_ref() {
            return Some(ServerCode::Mysql(m.code));
        }
        next = e.source();
    }
    None
}

impl From<MigrationError> for CanyonError {
    fn from(error: MigrationError) -> Self {
        CanyonError::Migration(Box::new(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{id, q};
    use canyon_core::error::{ConfigurationError, QueryError};
    use std::error::Error;

    /// An error with a reason further down its chain.
    fn driver_error() -> CanyonError {
        ConfigurationError::Read {
            path: "canyon.toml".into(),
            source: std::io::Error::other("permission denied"),
        }
        .into()
    }

    fn all() -> Vec<MigrationError> {
        let ds = || "postgres_docker".to_string();
        vec![
            MigrationError::Conflicts(vec![
                (
                    ds(),
                    vec![Conflict::RenameTargetTaken {
                        old: q("gamer"),
                        new: q("player"),
                    }],
                ),
                (
                    "mysql_docker".into(),
                    vec![Conflict::RenameCycle {
                        tables: vec![q("a"), q("b")],
                    }],
                ),
            ]),
            MigrationError::Database {
                datasource: ds(),
                stage: "checking the data",
                source: Box::new(QueryError::NoRows.into()),
            },
            MigrationError::Introspection {
                datasource: ds(),
                source: Box::new(IntrospectError::Query {
                    stage: "columns",
                    source: driver_error(),
                }),
            },
            MigrationError::LockTimeout {
                datasource: ds(),
                waited_secs: 30,
            },
            MigrationError::Snapshot {
                datasource: ds(),
                source: SnapshotError::UnknownVersion { found: 9 },
            },
            MigrationError::Snapshot {
                datasource: ds(),
                source: SnapshotError::Unreadable {
                    table: "player".into(),
                    column: "age".into(),
                    what: "a default read from the database",
                },
            },
            MigrationError::Apply {
                datasource: ds(),
                op: "alter column player.age".into(),
                statement: "ALTER TABLE \"player\" ALTER COLUMN \"age\" TYPE bigint".into(),
                source: Box::new(driver_error()),
                transactional: true,
                rolled_back: true,
                restore: None,
                // Rolled back: nothing ran, so they aren't shown
                warnings: vec![Warning::GrantsDontFollow {
                    from: q("player"),
                    to: q("players"),
                    left_on_old_name: false,
                }],
            },
            MigrationError::Apply {
                datasource: ds(),
                op: "alter column player.age".into(),
                statement: "ALTER TABLE \"player\" ALTER COLUMN \"age\" TYPE bigint".into(),
                source: Box::new(driver_error()),
                transactional: true,
                rolled_back: false,
                restore: None,
                warnings: Vec::new(),
            },
            MigrationError::Apply {
                datasource: "mysql_docker".into(),
                op: "add column player.age".into(),
                statement: "ALTER TABLE `player` ADD COLUMN `age` int".into(),
                source: Box::new(driver_error()),
                transactional: false,
                rolled_back: false,
                restore: None,
                warnings: Vec::new(),
            },
            MigrationError::Apply {
                datasource: "mysql_docker".into(),
                op: "drop primary key of league".into(),
                statement: "ALTER TABLE `league` DROP PRIMARY KEY".into(),
                source: Box::new(driver_error()),
                transactional: false,
                rolled_back: false,
                restore: Some(Box::new(Restore {
                    restored: vec![
                        ForeignKeyBack::new(q("player"), id("player_league_fkey"), Vec::new(), KeyPlan::NextRun),
                        ForeignKeyBack::new(q("player"), id("player_old_fkey"), Vec::new(), KeyPlan::ForGood),
                    ],
                    not_restored: vec![
                        ForeignKeyBack::new(
                            q("reports.summary"),
                            id("summary_league_fkey"),
                            vec!["ALTER TABLE `reports`.`summary` ADD CONSTRAINT `summary_league_fkey` FOREIGN KEY (`league`) REFERENCES `league` (`id`)".into()],
                            KeyPlan::NoEntity,
                        ),
                        ForeignKeyBack::new(q("player"), id("player_team_fkey"), Vec::new(), KeyPlan::NextRun),
                        ForeignKeyBack::new(q("reports.daily"), id("daily_league_fkey"), Vec::new(), KeyPlan::NoEntity),
                        ForeignKeyBack::new(
                            q("reports.weekly"),
                            id("weekly_league_fkey"),
                            vec!["ALTER TABLE `reports`.`weekly` ADD CONSTRAINT `weekly_league_fkey` FOREIGN KEY (`league`) REFERENCES `league` (`id`)".into()],
                            KeyPlan::ForGood,
                        ),
                        ForeignKeyBack::new(q("reports.monthly"), id("monthly_league_fkey"), Vec::new(), KeyPlan::ForGood),
                        ForeignKeyBack::new(
                            q("reports.yearly"),
                            id("yearly_league_fkey"),
                            Vec::new(),
                            KeyPlan::ForGoodWithOptions("ON DELETE CASCADE".into()),
                        ),
                        ForeignKeyBack::new(q("stats"), id("stats_league_fkey"), Vec::new(), KeyPlan::Gone),
                        ForeignKeyBack::new(q("odds"), id("odds_league_fkey"), Vec::new(), KeyPlan::Unknown),
                    ],
                })),
                warnings: vec![Warning::GrantsDontFollow {
                    from: q("player"),
                    to: q("players"),
                    left_on_old_name: true,
                }],
            },
            MigrationError::Commit {
                datasource: ds(),
                source: Box::new(driver_error()),
            },
            MigrationError::Lower {
                datasource: ds(),
                source: LowerError::GeneratedColumn("total".into()),
            },
            MigrationError::Config {
                datasource: ds(),
                detail: "the datasource has no connection".into(),
            },
            MigrationError::Aborted,
            MigrationError::PartlyApplied {
                applied: vec![DatasourceReport {
                    datasource: ds(),
                    run_id: "r".into(),
                    statements: 2,
                    duration: std::time::Duration::ZERO,
                    infos: Vec::new(),
                    warnings: Vec::new(),
                    warnings_shown: false,
                }],
                not_attempted: vec!["sqlserver_docker".into()],
                error: Box::new(MigrationError::Apply {
                    datasource: "mysql_docker".into(),
                    op: "add column player.age".into(),
                    statement: "ALTER TABLE `player` ADD COLUMN `age` int".into(),
                    source: Box::new(driver_error()),
                    transactional: false,
                    rolled_back: false,
                    restore: None,
                    warnings: Vec::new(),
                }),
            },
            MigrationError::NoEntities { datasource: ds() },
            MigrationError::InvalidEntities(vec![
                ModelError::DuplicateEntityTable {
                    table: "player".into(),
                    entities: vec!["app::Player".into(), "app::models::Player".into()],
                },
                ModelError::KeyWithoutColumn {
                    table: "league".into(),
                },
            ]),
            MigrationError::InvalidEntities(vec![ModelError::DuplicateTable("player".into())]),
            MigrationError::Setup {
                stage: "reading the configuration",
                source: Box::new(driver_error()),
            },
        ]
    }

    #[test]
    fn messages() {
        let text: Vec<String> = all().iter().map(ToString::to_string).collect();
        insta::assert_snapshot!(text.join("\n---\n"));
    }

    #[test]
    fn source_chains() {
        for error in all() {
            let has_source = matches!(
                error,
                MigrationError::Database { .. }
                    | MigrationError::Introspection { .. }
                    | MigrationError::Snapshot { .. }
                    | MigrationError::Apply { .. }
                    | MigrationError::Commit { .. }
                    | MigrationError::Lower { .. }
                    | MigrationError::PartlyApplied { .. }
                    | MigrationError::Setup { .. }
            );
            assert_eq!(error.source().is_some(), has_source, "{error:?}");
        }
        // The driver's reason, two levels down, reaches the message once.
        let text = all()[6].to_string();
        assert_eq!(text.matches("permission denied").count(), 1, "{text}");
    }

    #[test]
    fn no_doubled_stop() {
        let error = MigrationError::Config {
            datasource: "x".into(),
            detail: "no connection.".into(),
        };
        assert!(!error.to_string().contains(".."), "{error}");
        let driver = std::io::Error::other("lost connection.");
        assert_eq!(chain(&driver), "lost connection");
    }

    #[test]
    fn converts_to_canyon_error() {
        let error: CanyonError = MigrationError::LockTimeout {
            datasource: "x".into(),
            waited_secs: 1,
        }
        .into();
        assert!(matches!(error, CanyonError::Migration(_)));
        assert!(error.to_string().starts_with("Another migration"));
    }

    #[test]
    fn history_error_without_a_server_error_is_canyons_message_only() {
        let source = driver_error();
        assert_eq!(
            history_error(&source),
            r#"failed to read Canyon configuration at "canyon.toml""#
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn history_error_keeps_the_mysql_code_not_the_text() {
        let server = mysql_async::Error::Server(mysql_async::ServerError {
            code: 1062,
            message: "Duplicate entry 'alice@example.com' for key 'PRIMARY'".into(),
            state: "23000".into(),
        });
        let source: CanyonError = QueryError::mysql(server).into();
        let stored = history_error(&source);
        assert_eq!(stored, "MySQL query failed (MySQL error 1062)");
        assert!(!stored.contains("alice"), "{stored}");
        // The returned error keeps the whole text
        assert!(chain(&source).contains("alice@example.com"));
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn only_mysql_1205_is_a_lock_wait() {
        let server = |code: u16| -> CanyonError {
            QueryError::mysql(mysql_async::Error::Server(mysql_async::ServerError {
                code,
                message: "x".into(),
                state: "HY000".into(),
            }))
            .into()
        };
        assert!(is_lock_wait(&server(1205)));
        assert!(!is_lock_wait(&server(1206)));
        assert!(!is_lock_wait(&driver_error()));
        assert_eq!(server_code(&server(1205)), Some(ServerCode::Mysql(1205)));
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn history_error_of_a_driver_failure_has_no_code() {
        let source: CanyonError =
            QueryError::sql_server(tiberius::error::Error::Protocol("bad packet".into())).into();
        assert_eq!(history_error(&source), "SQL Server query failed");
    }
}
