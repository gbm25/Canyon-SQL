//! The run of one datasource: take the session and the lock, read the database, plan,
//! and later turn the plan into SQL and apply it (`apply.rs`).
//!
//! Everything up to the plan only reads, so a run with conflicts on any datasource
//! changes nothing anywhere. We take the lock before reading, and it's always given
//! back: by [`Staged::apply_with`], by [`Staged::release`], or by the server when the
//! session's connection goes away.

mod apply;
mod missing;
mod prechecks;
mod render;

pub use apply::ApplyOptions;
pub use canyon_core::connection::datasources::MigrationsConfig;
pub use prechecks::run_prechecks;

use crate::dialect::{DdlDialect, SNAPSHOT_TABLE};
use crate::error::MigrationError;
use crate::introspect::{Catalog, Unreadable, hidden_foreign_keys, introspect};
use crate::memory::{
    Declined, LEGACY_TABLE, SnapshotDoc, canyon_tables, read_legacy, read_snapshot,
};
use crate::model::{Ident, Logical, NameRules, SchemaModel, TableDef};
use crate::op::{Op, Statement};
use crate::planning::names::line_up;
use crate::planning::{
    Conflict, Decisions, Info, ModelIssue, PlannedOp, Previous, Risk, Warning, finalize, hidden,
    normalise, phase, prepare, previous_from_database,
};
use canyon_core::connection::contracts::DbConnection;
use canyon_core::connection::database_type::DatabaseType;
use canyon_core::connection::db_connector::DatabaseConnector;
use canyon_core::connection::session::Session;
use canyon_core::error::CanyonError;
use std::time::{Duration, Instant};

/// How long we wait between two tries to take the migration lock.
const LOCK_RETRY: Duration = Duration::from_millis(500);

/// One datasource, read and planned. It still holds its session, and the migration lock
/// if we asked for it. Finish it with [`Staged::apply_with`] or [`Staged::release`].
pub struct Staged {
    pub(crate) session: Session,
    /// The statement that gives the lock back. `None` when no lock was taken.
    pub(crate) unlock: Option<Statement>,
    pub(crate) datasource: String,
    /// The database as we read it. Turning the plan into SQL starts from it.
    pub(crate) catalog: Catalog,
    /// What the run stores in the snapshot, built once: the model (with the default
    /// schema as `None`) and the tighten offers the user said no to.
    pub(crate) doc: SnapshotDoc,
    /// The newest snapshot. `None` on a first run.
    pub(crate) previous: Option<SnapshotDoc>,
    pub(crate) outcome: Result<Vec<PlannedOp>, Vec<Conflict>>,
    pub(crate) infos: Vec<Info>,
    pub(crate) warnings: Vec<Warning>,
}

/// Opens a session on `conn`, takes the migration lock when `lock` is set (waiting up to
/// `settings.lock_timeout_secs`), reads the database and plans `desired` against it.
/// Nothing is written. Conflicts don't make it fail, they're in [`Staged::conflicts`].
///
/// # Errors
/// The lock isn't free in time, or reading the database or the snapshot fails. The lock
/// and the session are given back before it returns.
pub async fn prepare_one<D: DdlDialect>(
    conn: &DatabaseConnector,
    datasource: &str,
    desired: &[TableDef],
    settings: &MigrationsConfig,
    decisions: &Decisions,
    lock: bool,
) -> Result<Staged, MigrationError> {
    // Only a probe stops before the plan, so `None` here is a bug
    stage::<D>(conn, datasource, desired, settings, decisions, lock, false)
        .await?
        .ok_or_else(|| {
            let detail = "the plan stopped like a probe".to_owned();
            MigrationError::Conflicts(vec![(
                datasource.to_owned(),
                vec![Conflict::Internal(detail)],
            )])
        })
}

/// [`prepare_one`] without the lock. It stops as soon as it knows the plan has something
/// to do (a precheck to run, an op), returns `None` and gives the session back. A probe
/// never runs a precheck or reads `INNODB_FOREIGN`, so instances that start at the same
/// time don't scan any table without the lock.
///
/// # Errors
/// The same errors as [`prepare_one`].
pub async fn probe_one<D: DdlDialect>(
    conn: &DatabaseConnector,
    datasource: &str,
    desired: &[TableDef],
    settings: &MigrationsConfig,
    decisions: &Decisions,
) -> Result<Option<Staged>, MigrationError> {
    stage::<D>(conn, datasource, desired, settings, decisions, false, true).await
}

async fn stage<D: DdlDialect>(
    conn: &DatabaseConnector,
    datasource: &str,
    desired: &[TableDef],
    settings: &MigrationsConfig,
    decisions: &Decisions,
    lock: bool,
    probe: bool,
) -> Result<Option<Staged>, MigrationError> {
    let session = conn
        .acquire()
        .await
        .map_err(|source| database(datasource, "connecting", source))?;
    let unlock = if lock {
        if let Err(error) = take_lock::<D>(&session, datasource, settings.lock_timeout_secs).await {
            quiet_release(session, None, datasource).await;
            return Err(error);
        }
        Some(D::unlock())
    } else {
        None
    };
    match plan::<D>(&session, datasource, desired, decisions, probe).await {
        Ok(Some(planned)) => Ok(Some(Staged {
            session,
            unlock,
            datasource: datasource.to_owned(),
            catalog: planned.catalog,
            doc: planned.doc,
            previous: planned.previous,
            outcome: planned.outcome,
            infos: planned.infos,
            warnings: planned.warnings,
        })),
        Ok(None) => {
            quiet_release(session, unlock, datasource).await;
            Ok(None)
        }
        Err(error) => {
            quiet_release(session, unlock, datasource).await;
            Err(error)
        }
    }
}

impl Staged {
    pub fn datasource(&self) -> &str {
        &self.datasource
    }

    pub fn db_type(&self) -> DatabaseType {
        self.session.db_type()
    }

    /// No ops, no conflict, and the snapshot already has this model and these declined
    /// offers. Applying it writes nothing.
    pub(crate) fn is_up_to_date(&self) -> bool {
        matches!(&self.outcome, Ok(ops) if ops.is_empty())
            && self.previous.as_ref() == Some(&self.doc)
    }

    /// Everything that stops this datasource's plan. Empty when it can be applied.
    pub fn conflicts(&self) -> &[Conflict] {
        match &self.outcome {
            Ok(_) => &[],
            Err(conflicts) => conflicts,
        }
    }

    pub fn infos(&self) -> &[Info] {
        &self.infos
    }

    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Gives the lock back and closes the session, without applying anything.
    ///
    /// # Errors
    /// Unlocking or closing fails. The server frees the lock anyway when the connection
    /// closes.
    pub async fn release(self) -> Result<(), MigrationError> {
        release(self.session, self.unlock, &self.datasource).await
    }
}

struct Planned {
    catalog: Catalog,
    doc: SnapshotDoc,
    previous: Option<SnapshotDoc>,
    outcome: Result<Vec<PlannedOp>, Vec<Conflict>>,
    infos: Vec<Info>,
    warnings: Vec<Warning>,
}

/// Reads the database and the snapshot, runs the prechecks, and plans. A `probe` returns
/// `None` instead of running a precheck or checking hidden keys, because then the plan
/// has something to do.
async fn plan<D: DdlDialect>(
    session: &Session,
    datasource: &str,
    desired: &[TableDef],
    decisions: &Decisions,
    probe: bool,
) -> Result<Option<Planned>, MigrationError> {
    let desired = SchemaModel::from_tables(desired.to_vec());
    let mut schemas = match &desired {
        Ok(model) => schemas_of(model),
        Err(_) => Vec::new(),
    };
    let mut catalog = read(session, datasource, &schemas).await?;
    let previous = if catalog.canyon_tables.iter().any(|t| t == SNAPSHOT_TABLE) {
        let json = read_snapshot::<D>(session)
            .await
            .map_err(|source| database(datasource, "reading the schema snapshot", source))?;
        json.map(|json| SnapshotDoc::from_json(&json))
            .transpose()
            .map_err(|source| MigrationError::Snapshot {
                datasource: datasource.to_owned(),
                source,
            })?
    } else {
        None
    };
    // A table may have moved out of a schema the entities don't use anymore, so we read
    // the schemas of the snapshot too
    if let Some(doc) = &previous {
        let more: Vec<Ident> = (schemas_of(&doc.tables).into_iter())
            .filter(|s| !schemas.contains(s))
            .collect();
        if !more.is_empty() {
            schemas.extend(more);
            schemas.sort();
            catalog = read(session, datasource, &schemas).await?;
        }
    }
    // Where the server ignores case, `player` and `Player` are one table. So the names we
    // read, and the snapshot's names, get the spelling the entities use. A table the
    // entities don't have anymore gets the snapshot's spelling. The plan then sees one table
    let mut previous_tables = previous.as_ref().map(|doc| doc.tables.clone());
    // Without the default schema, like the catalog has it (`dbo.Player` is `player`)
    let rules = catalog.names;
    let local = |m: &SchemaModel| normalise(m, &catalog.default_schema).ok();
    if rules != NameRules::default()
        && let Some(desired) = desired.as_ref().ok().and_then(local)
    {
        if let Some(tables) = &mut previous_tables
            && let Some(mut local_tables) = local(tables)
        {
            line_up(&mut local_tables, &mut [], &[&desired], rules);
            *tables = local_tables;
        }
        let spellings: Vec<&SchemaModel> = std::iter::once(&desired)
            .chain(previous_tables.as_ref())
            .collect();
        line_up(
            &mut catalog.model,
            &mut catalog.existing_schemas,
            &spellings,
            rules,
        );
    }
    let previous_model = match previous_tables {
        Some(tables) => Previous::Snapshot(tables),
        None => {
            let legacy = if catalog.canyon_tables.iter().any(|t| t == LEGACY_TABLE) {
                read_legacy(session)
                    .await
                    .map_err(|source| database(datasource, "reading `canyon_memory`", source))?
            } else {
                Vec::new()
            };
            previous_from_database(&catalog.model, &legacy)
        }
    };

    let desired = match desired {
        Ok(model) => model,
        Err(e) => {
            return Ok(Some(Planned {
                catalog,
                doc: SnapshotDoc::new(SchemaModel::default(), Vec::new()),
                previous,
                outcome: Err(vec![Conflict::InvalidModel(ModelIssue::Model(e))]),
                infos: Vec::new(),
                warnings: Vec::new(),
            }));
        }
    };
    let prepared = prepare::<D>(
        &desired,
        &catalog.model,
        &previous_model,
        decisions,
        &catalog.default_schema,
        &catalog.existing_schemas,
    );
    // A precheck only comes with a change, so the probe can stop here
    if probe && !prepared.prechecks.is_empty() {
        return Ok(None);
    }
    let results = run_prechecks::<D>(
        session,
        datasource,
        &prepared.prechecks,
        &catalog.default_schema,
    )
    .await?;
    // `finalize` only returns the infos and warnings with a plan, so we keep the diff's ones
    let (diff_infos, diff_warnings) = (prepared.diff.infos.clone(), prepared.diff.warnings.clone());
    let declined = carried_declines(previous.as_ref(), &prepared.desired);
    let (outcome, infos, warnings) = match finalize::<D>(
        prepared.diff,
        &results,
        &prepared.decisions,
        prepared.conflicts,
    ) {
        Ok(plan) if probe && !plan.ops.is_empty() => return Ok(None),
        Ok(plan) => {
            let (hidden, unchecked) =
                hidden_key_conflicts(session, datasource, &catalog, &plan.ops).await?;
            if hidden.is_empty() {
                let mut ops = plan.ops;
                let outcome = add_canyon_tables(&mut ops, &catalog.canyon_tables).map(|()| ops);
                let mut warnings = plan.warnings;
                warnings.extend(unchecked);
                (outcome, plan.infos, warnings)
            } else {
                (Err(hidden), diff_infos, diff_warnings)
            }
        }
        Err(conflicts) => (Err(conflicts), diff_infos, diff_warnings),
    };
    let infos = without_declined_tighten(infos, &declined);
    Ok(Some(Planned {
        catalog,
        doc: SnapshotDoc::new(prepared.desired, declined),
        previous,
        outcome,
        infos,
        warnings,
    }))
}

/// MySQL: the foreign keys into the tables the plan changes that `INNODB_FOREIGN` shows
/// but the catalog didn't (the login has no right on their table), and that the plan
/// breaks. We only read it when an op could break one. If the login can't read it, we
/// return a warning instead.
async fn hidden_key_conflicts(
    session: &Session,
    datasource: &str,
    catalog: &Catalog,
    ops: &[PlannedOp],
) -> Result<(Vec<Conflict>, Option<Warning>), MigrationError> {
    let ops = || ops.iter().map(|p| &p.op);
    let tables = hidden::at_risk(&catalog.model, ops());
    if tables.is_empty() {
        return Ok((Vec::new(), None));
    }
    let keys = hidden_foreign_keys(session, session.db_type(), catalog, &tables)
        .await
        .map_err(|source| MigrationError::Introspection {
            datasource: datasource.to_owned(),
            source: Box::new(source),
        })?;
    Ok(match keys {
        Ok(keys) => (hidden::conflicts(&catalog.model, ops(), &keys), None),
        Err(why) => {
            let no_view = why == Unreadable::NoView;
            (
                Vec::new(),
                Some(Warning::HiddenKeysUnchecked { tables, no_view }),
            )
        }
    })
}

async fn read(
    session: &Session,
    datasource: &str,
    schemas: &[Ident],
) -> Result<Catalog, MigrationError> {
    introspect(session, session.db_type(), schemas)
        .await
        .map_err(|source| MigrationError::Introspection {
            datasource: datasource.to_owned(),
            source: Box::new(source),
        })
}

/// The schemas used by a model's tables and foreign keys, sorted.
fn schemas_of(model: &SchemaModel) -> Vec<Ident> {
    let mut found: Vec<Ident> = (model.tables.values())
        .flat_map(|t| {
            let targets = t.foreign_keys.iter().map(|fk| &fk.ref_table);
            std::iter::once(&t.name).chain(targets)
        })
        .filter_map(|n| n.schema.clone())
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The declined offers of the previous snapshot whose column is still in the model with
/// the type that was declined. If the field changed since, we ask again.
fn carried_declines(previous: Option<&SnapshotDoc>, desired: &SchemaModel) -> Vec<Declined> {
    let Some(doc) = previous else {
        return Vec::new();
    };
    (doc.declined_tighten.iter())
        .filter(|d| {
            desired.table(&d.table).is_some_and(|t| {
                (t.columns.iter())
                    .any(|c| c.name == d.column && c.ty == Logical::Known(d.column_type))
            })
        })
        .cloned()
        .collect()
}

/// `infos` without the tighten offers the user said no to before. The note would send
/// them to `--canyon-interactive`, which doesn't ask again.
fn without_declined_tighten(infos: Vec<Info>, declined: &[Declined]) -> Vec<Info> {
    (infos.into_iter())
        .filter(|info| match info {
            Info::Tightenable {
                table,
                column,
                canonical,
                ..
            } => !(declined.iter())
                .any(|d| &d.table == table && &d.column == column && d.column_type == *canonical),
            _ => true,
        })
        .collect()
}

/// Canyon's tables that the database doesn't have are created with the plan, in phase 3
/// like any `CreateTable`, but before every other op. That way no statement runs before
/// the history table that records it exists. They're never in the desired model,
/// otherwise every run would see them as new.
fn add_canyon_tables(ops: &mut Vec<PlannedOp>, existing: &[String]) -> Result<(), Vec<Conflict>> {
    let tables = canyon_tables()
        .map_err(|e| vec![Conflict::Internal(format!("Canyon's own tables: {e}"))])?;
    let missing = (tables.into_iter())
        .filter(|t| !existing.iter().any(|e| e == t.name.name.as_str()))
        .map(|t| {
            let op = Op::CreateTable(t);
            PlannedOp {
                phase: phase(&op),
                op,
                risk: Risk::Safe,
            }
        });
    ops.splice(0..0, missing);
    Ok(())
}

/// Tries every [`LOCK_RETRY`] until `timeout_secs` have passed. It never takes the lock
/// twice, because a try that answered 0 took nothing.
async fn take_lock<D: DdlDialect>(
    session: &Session,
    datasource: &str,
    timeout_secs: u64,
) -> Result<(), MigrationError> {
    let st = D::try_lock();
    let started = Instant::now();
    // `None` means the deadline is too far away to count, so there's no limit
    let deadline = started.checked_add(Duration::from_secs(timeout_secs));
    loop {
        let taken: i64 = session
            .query_one_for(&st.sql, &st.query_params())
            .await
            .map_err(|source| database(datasource, "taking the migration lock", source))?;
        if taken == 1 {
            return Ok(());
        }
        let wait = match deadline {
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => left.min(LOCK_RETRY),
                _ => {
                    return Err(MigrationError::LockTimeout {
                        datasource: datasource.to_owned(),
                        waited_secs: started.elapsed().as_secs(),
                    });
                }
            },
            None => LOCK_RETRY,
        };
        tokio::time::sleep(wait).await;
    }
}

/// Gives back the lock, only if this session took it, and closes the session.
async fn release(
    session: Session,
    unlock: Option<Statement>,
    datasource: &str,
) -> Result<(), MigrationError> {
    // Each backend answers `unlock` with something else, so we run it and never read the answer
    let unlocked = match &unlock {
        Some(st) => session
            .query_rows(&st.sql, &st.query_params())
            .await
            .map(drop),
        None => Ok(()),
    };
    let closed = session.release().await;
    unlocked.map_err(|source| database(datasource, "releasing the migration lock", source))?;
    closed.map_err(|source| database(datasource, "closing the session", source))
}

/// [`release`] when we already have an error to return. A release error is only logged.
async fn quiet_release(session: Session, unlock: Option<Statement>, datasource: &str) {
    if let Err(error) = release(session, unlock, datasource).await {
        tracing::warn!(datasource, %error, "releasing the migration session failed");
    }
}

fn database(datasource: &str, stage: &'static str, source: CanyonError) -> MigrationError {
    MigrationError::Database {
        datasource: datasource.to_owned(),
        stage,
        source: Box::new(source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Generated;
    use crate::test_support::{id, q};
    use canyon_core::types::SqlType;

    #[test]
    fn a_declined_tighten_is_not_offered_again() {
        let tighten = |column: &str| Info::Tightenable {
            table: q("league"),
            column: id(column),
            column_type: Logical::Known(SqlType::Text { max_len: None }),
            canonical: SqlType::Text { max_len: Some(50) },
        };
        let unmanaged = Info::Unmanaged { table: q("old") };
        let declined = [Declined {
            table: q("league"),
            column: id("region"),
            column_type: SqlType::Text { max_len: Some(50) },
        }];
        let infos = vec![tighten("region"), tighten("name"), unmanaged.clone()];
        let kept = without_declined_tighten(infos, &declined);
        assert_eq!(kept, [tighten("name"), unmanaged]);
        // A target type other than the declined one is offered
        let other = Declined {
            column_type: SqlType::Text { max_len: Some(20) },
            ..declined[0].clone()
        };
        assert_eq!(
            without_declined_tighten(vec![tighten("region")], &[other]),
            [tighten("region")]
        );
    }

    #[test]
    fn canyon_tables_go_first() {
        let league = TableDef::builder("League", "league")
            .column("id", SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .build()
            .unwrap();
        let planned = |op: Op| PlannedOp {
            phase: phase(&op),
            op,
            risk: Risk::Safe,
        };
        let mut ops = vec![
            planned(Op::CreateSchema { schema: id("s") }),
            planned(Op::CreateTable(league)),
        ];
        add_canyon_tables(&mut ops, &["canyon_schema_snapshot".to_owned()]).unwrap();
        let names: Vec<String> = (ops.iter())
            .map(|p| format!("{} {}", p.phase, p.op.describe()))
            .collect();
        assert_eq!(
            names,
            [
                "3 create table canyon_migration_history",
                "0 create schema s",
                "3 create table league"
            ]
        );
        let mut none = Vec::new();
        add_canyon_tables(
            &mut none,
            &["canyon_migration_history".into(), SNAPSHOT_TABLE.into()],
        )
        .unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn schemas_come_from_tables_and_targets() {
        let target = TableDef::builder("U", "u")
            .schema("a")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .build()
            .unwrap();
        let t = TableDef::builder("T", "t")
            .schema("b")
            .column("id", SqlType::Int, false)
            .column("u", SqlType::Int, false)
            .foreign_key("a.u", "id")
            .build()
            .unwrap();
        let model = SchemaModel::from_tables(vec![t, target]).unwrap();
        assert_eq!(schemas_of(&model), [id("a"), id("b")]);
    }

    #[test]
    fn only_declines_of_unchanged_columns_carry_over() {
        let table = TableDef::builder("Player", "player")
            .column("id", SqlType::Int, false)
            .column("name", SqlType::Text { max_len: Some(10) }, false)
            .build()
            .unwrap();
        let desired = SchemaModel::from_tables(vec![table]).unwrap();
        let decline = |column: &str| Declined {
            table: q("player"),
            column: id(column),
            column_type: SqlType::Text { max_len: Some(10) },
        };
        let mut retyped = decline("name");
        retyped.column_type = SqlType::Text { max_len: Some(20) };
        let doc = SnapshotDoc::new(
            desired.clone(),
            vec![decline("name"), decline("gone"), retyped],
        );
        assert_eq!(carried_declines(Some(&doc), &desired), [decline("name")]);
        assert!(carried_declines(None, &desired).is_empty());
    }
}
