//! Migrations over every datasource at once: plan, run, or ask and then run.
//!
//! We read and plan every datasource before we write to any of them. If one has a
//! conflict, none of them gets a statement, only the read-only checks ran. Each session
//! and its lock are given back whatever happens. If the future is dropped, the sessions
//! are dropped too, and the server frees their locks.
//!
//! Events through `tracing`:
//! - `info`: a datasource was applied (run id, statements, time).
//! - `error`: a statement or one of Canyon's own writes failed (datasource, run id, op).
//!   The database's message only goes to `debug`, because it may have row values in it.
//! - `error`: the prompt of `--canyon-interactive` failed.
//! - `warn`: giving back a session failed, or writing the history of a failure failed.
//! - `warn`: after a failed MySQL run, we can't tell which foreign keys it left dropped,
//!   or can't write the SQL to add one back.
//! - `warn`: an entity with `#[canyon_entity]` that isn't migrated.
//! - `debug`: each statement applied, and why `INNODB_FOREIGN` couldn't be read.
//! - `info` (`warn` when a datasource has a warning): the startup report.
//! - `warn`, one per warning: the warnings of the plan, before a run without a
//!   transaction (MySQL) starts. The report after it doesn't repeat them.
//!
//! At startup without a subscriber, the report goes to stderr, but only when something
//! was applied or there's a warning. The warnings before a MySQL run also go to stderr,
//! at startup or not.

pub use crate::error::MigrationError;
pub use crate::interactive::{Answer, Prompt, Question, StdinPrompt};
use crate::report::to_stderr;
pub use crate::report::{DatasourcePlan, DatasourceReport, PlanReport, RenderedOp, Report};
pub use crate::runner::MigrationsConfig;
#[doc(hidden)]
pub use crate::{planning::Decisions, runner::ApplyOptions};

use crate::model::TableDef;
use crate::registry::{Entities, resolve};
use crate::runner::{Staged, probe_one};
use canyon_core::canyon::Canyon;
use canyon_core::error::CanyonError;
use std::sync::OnceLock;

// Defined before the modules below, because they use it by its plain name
/// Runs `$body` with `$D` set to the dialect of the backend `$db` (a `DatabaseType`).
///
/// For Canyon's tests. Its `cfg`s are checked in the crate that calls it, so that crate
/// needs the same backend features as this one. Canyon's `tests` crate has them.
#[doc(hidden)]
#[macro_export]
macro_rules! with_dialect {
    ($db:expr, $D:ident => $body:expr) => {
        match $db {
            #[cfg(feature = "postgres")]
            $crate::__private::DatabaseType::PostgreSql => {
                type $D = $crate::__private::PgDialect;
                $body
            }
            #[cfg(feature = "mssql")]
            $crate::__private::DatabaseType::SqlServer => {
                type $D = $crate::__private::MsSql;
                $body
            }
            #[cfg(feature = "mysql")]
            $crate::__private::DatabaseType::MySQL => {
                type $D = $crate::__private::MySql;
                $body
            }
        }
    };
}

mod flags;
mod interactive_loop;
mod models;
mod targets;

pub use flags::{__on_demand_flag, OnDemand};
pub use models::{interactive_models, plan_models, plan_models_with, run_models, run_models_with};
pub use targets::{DbIdentity, Target};

use models::{apply_all, release_all};
use targets::configured_targets;

/// How many rounds of questions `interactive_models` asks while the plan still has
/// conflicts, before it gives up. New conflicts can show up if someone else migrates
/// while we ask.
#[doc(hidden)]
pub const MAX_ROUNDS: usize = 5;

/// The crate with `#[canyon_sql::main]`, stored by [`__startup`]. [`plan`], [`run`] and
/// [`interactive`] migrate its entities.
static OWN_CRATE: OnceLock<&'static str> = OnceLock::new();

/// What the migrations would do on every datasource with migrations enabled, for the
/// entities of the crate with `#[canyon_sql::main]`. Writes nothing.
///
/// # Errors
/// [`MigrationError::NoEntities`] without `#[canyon_sql::main]` (use [`plan_with`]), and
/// the same errors as [`plan_models`].
#[doc(hidden)]
pub async fn plan() -> Result<PlanReport, MigrationError> {
    plan_set(OWN_CRATE.get().copied(), &[]).await
}

/// Applies the migrations on every datasource with migrations enabled, for the entities
/// of the crate with `#[canyon_sql::main]`.
///
/// # Errors
/// [`MigrationError::NoEntities`] without `#[canyon_sql::main]` (use [`run_with`]), and
/// the same errors as [`run_models`].
#[doc(hidden)]
pub async fn run() -> Result<Report, MigrationError> {
    run_set(OWN_CRATE.get().copied(), &[]).await
}

/// [`run`], but it asks about the conflicts on the terminal ([`interactive_models`]).
///
/// # Errors
/// As [`run`] and [`interactive_models`].
#[doc(hidden)]
pub async fn interactive() -> Result<Report, MigrationError> {
    interactive_set(OWN_CRATE.get().copied()).await
}

/// [`plan`] for exactly the entities in `lists`.
///
/// # Errors
/// As [`plan`].
#[doc(hidden)]
pub async fn plan_with(lists: &[Entities]) -> Result<PlanReport, MigrationError> {
    plan_set(None, lists).await
}

/// [`run`] for exactly the entities in `lists`. For a program without
/// `#[canyon_sql::main]`, or with `at_startup = false`.
///
/// # Errors
/// As [`run`].
#[doc(hidden)]
pub async fn run_with(lists: &[Entities]) -> Result<Report, MigrationError> {
    run_set(None, lists).await
}

/// `#[canyon_sql::main]` calls it before the body. It stores `own_crate` for [`run`] and
/// the others, then migrates the datasources with `at_startup` to the entities of
/// `own_crate`. Only the first call stores its crate.
///
/// A datasource with migrations enabled but `at_startup = false` can still stop it,
/// because we check the configuration of every enabled datasource (`configured_targets`).
///
/// # Errors
/// As [`run`].
#[doc(hidden)]
pub async fn __startup(own_crate: &'static str) -> Result<(), MigrationError> {
    let own_crate = *OWN_CRATE.get_or_init(|| own_crate);
    let Some((targets, desired)) = entry(Some(own_crate), &[], true).await? else {
        return Ok(());
    };
    let report = run_unlocked_first(&targets, &desired).await?;
    tell_startup(&report);
    Ok(())
}

/// Shows the startup report. With a `tracing` subscriber it's an event: `warn` when a
/// datasource has a warning, `info` otherwise. Without one it goes to stderr like
/// [`warn`], but only when a datasource changed something or has a warning
/// ([`startup_text`]).
fn tell_startup(report: &Report) {
    if tracing::dispatcher::has_been_set() {
        if report
            .datasources
            .iter()
            .any(|d| !d.warnings_to_show().is_empty())
        {
            tracing::warn!(%report, "migrations at startup");
        } else {
            tracing::info!(%report, "migrations at startup");
        }
    } else if let Some(text) = startup_text(report) {
        to_stderr(&text);
    }
}

/// What a startup without a `tracing` subscriber prints: the whole report when a
/// datasource applied statements or has a warning, and nothing when all of them are up
/// to date. An app starts often, and its infos show up again on the next change.
fn startup_text(report: &Report) -> Option<String> {
    let changed = |d: &DatasourceReport| d.statements > 0 || !d.warnings_to_show().is_empty();
    report
        .datasources
        .iter()
        .any(changed)
        .then(|| report.to_string())
}

/// `#[canyon_sql::main]` calls it instead of [`__startup`] and the body when a flag asks
/// for a step. It stores `own_crate` like [`__startup`], then runs `step` on every
/// datasource with migrations enabled, with `at_startup` or not. Returns what to print.
///
/// `--canyon-plan` returns its report also when there are conflicts, because it only
/// shows them.
///
/// # Errors
/// As [`plan`], [`run`] and [`interactive`].
#[doc(hidden)]
pub async fn __on_demand(
    own_crate: &'static str,
    step: OnDemand,
) -> Result<String, MigrationError> {
    let own_crate = Some(*OWN_CRATE.get_or_init(|| own_crate));
    let (datasources, text) = match step {
        OnDemand::Plan => {
            let report = plan_set(own_crate, &[]).await?;
            (report.datasources.len(), report.to_string())
        }
        OnDemand::Run => {
            let report = run_set(own_crate, &[]).await?;
            (report.datasources.len(), report.to_string())
        }
        OnDemand::Interactive => {
            let report = interactive_set(own_crate).await?;
            (report.datasources.len(), report.to_string())
        }
    };
    if datasources == 0 {
        return Ok("No datasource has migrations enabled: nothing to do.\n".to_owned());
    }
    Ok(text)
}

/// [`run_models`], but first a probe without the lock. When every datasource is up to
/// date, nothing is locked or written, so instances that start at the same time don't
/// wait for each other on the lock. The probe stops at the first datasource with
/// something to do, before any precheck. Then we take the lock and plan, like
/// [`run_models`].
async fn run_unlocked_first(
    targets: &[Target<'_>],
    desired: &[TableDef],
) -> Result<Report, MigrationError> {
    if let Some(staged) = probe_all(targets, desired).await? {
        if staged.iter().all(Staged::is_up_to_date) {
            // Writes nothing, each one only reports and gives its session back
            return apply_all(staged, &ApplyOptions::default()).await;
        }
        release_all(staged).await;
    }
    run_models(targets, desired).await
}

/// Probes the targets one by one ([`probe_one`]). Returns `None` as soon as one has
/// something to do. Then, and also on an error, the ones probed so far are released.
async fn probe_all(
    targets: &[Target<'_>],
    desired: &[TableDef],
) -> Result<Option<Vec<Staged>>, MigrationError> {
    let mut staged = Vec::with_capacity(targets.len());
    for t in targets {
        let decisions = Decisions::from_settings(&t.settings);
        let probed = with_dialect!(t.conn.get_db_type(), D => {
            probe_one::<D>(t.conn, t.datasource, desired, &t.settings, &decisions).await
        });
        match probed {
            Ok(Some(s)) => staged.push(s),
            Ok(None) => {
                release_all(staged).await;
                return Ok(None);
            }
            Err(error) => {
                release_all(staged).await;
                return Err(error);
            }
        }
    }
    Ok(Some(staged))
}

async fn plan_set(
    own_crate: Option<&str>,
    lists: &[Entities],
) -> Result<PlanReport, MigrationError> {
    let Some((targets, desired)) = entry(own_crate, lists, false).await? else {
        return Ok(PlanReport::default());
    };
    plan_models(&targets, &desired).await
}

async fn run_set(own_crate: Option<&str>, lists: &[Entities]) -> Result<Report, MigrationError> {
    let Some((targets, desired)) = entry(own_crate, lists, false).await? else {
        return Ok(Report::default());
    };
    run_models(&targets, &desired).await
}

async fn interactive_set(own_crate: Option<&str>) -> Result<Report, MigrationError> {
    let Some((targets, desired)) = entry(own_crate, &[], false).await? else {
        return Ok(Report::default());
    };
    interactive_models(&targets, &desired, Box::new(StdinPrompt)).await
}

/// What every entry point does before a migration session starts: read the
/// configuration, pick the datasources (only the `at_startup` ones when `startup`) and
/// build the set of entities. `None` when no datasource migrates.
///
/// [`MigrationError::NoEntities`] and [`MigrationError::InvalidEntities`] come before any
/// session, lock or catalog read. `Canyon::init` may have opened the pools by then.
async fn entry(
    own_crate: Option<&str>,
    lists: &[Entities],
    startup: bool,
) -> Result<Option<(Vec<Target<'static>>, Vec<TableDef>)>, MigrationError> {
    let canyon = Canyon::init().await.map_err(init_failed)?;
    let mut targets = configured_targets(canyon)?;
    if startup {
        targets.retain(|t| t.settings.at_startup);
    }
    let Some(first) = targets.first() else {
        return Ok(None);
    };
    let resolved = resolve(own_crate, lists).map_err(MigrationError::InvalidEntities)?;
    for path in &resolved.unlisted {
        warn(&unlisted_warning(path, own_crate.is_some()));
    }
    if resolved.tables.is_empty() {
        return Err(MigrationError::NoEntities {
            datasource: first.datasource.to_owned(),
        });
    }
    Ok(Some((targets, resolved.tables)))
}

/// The warning for an entity of another crate that nobody listed. With `own_crate`
/// (startup, the flags, `run()`) there's no list to add it to.
fn unlisted_warning(path: &str, own_crate: bool) -> String {
    if own_crate {
        format!(
            "`{path}` has `#[canyon_entity]` but isn't migrated: only the entities of the crate with `#[canyon_sql::main]` are"
        )
    } else {
        format!("`{path}` has `#[canyon_entity]` but isn't migrated: list it in `run_with`")
    }
}

fn init_failed(source: CanyonError) -> MigrationError {
    let stage = match source {
        CanyonError::Configuration(_) => "reading the configuration",
        CanyonError::Connection(_) => "connecting to the databases",
        _ => "starting Canyon",
    };
    MigrationError::Setup {
        stage,
        source: Box::new(source),
    }
}

/// A warning the user must see. It goes through `tracing` when a subscriber is set, or
/// else to stderr, because the startup runs before `main`'s body could set one.
fn warn(text: &str) {
    if tracing::dispatcher::has_been_set() {
        tracing::warn!("{text}");
    } else {
        to_stderr(&format!("warning: {text}\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Logical;
    use crate::test_support::{id, q};
    use canyon_core::types::SqlType;

    #[test]
    fn the_unlisted_warning_names_what_the_user_can_do() {
        assert!(unlisted_warning("lib::A", false).ends_with("list it in `run_with`"));
        assert!(
            unlisted_warning("lib::A", true)
                .ends_with("only the entities of the crate with `#[canyon_sql::main]` are")
        );
    }

    fn ds(name: &str, statements: usize, warnings: usize, infos: usize) -> DatasourceReport {
        DatasourceReport {
            datasource: name.into(),
            run_id: "run-1".into(),
            statements,
            duration: std::time::Duration::from_millis(12),
            infos: (0..infos)
                .map(|_| crate::planning::Info::Unmanaged { table: q("old") })
                .collect(),
            warnings: (0..warnings)
                .map(|_| crate::planning::Warning::Narrower {
                    table: q("t"),
                    column: id("c"),
                    column_type: Logical::Known(SqlType::Int),
                    field: SqlType::BigInt,
                })
                .collect(),
            warnings_shown: false,
        }
    }

    /// Without a subscriber, a startup that changed something prints the whole report.
    #[test]
    fn startup_text_when_something_ran() {
        let report = Report {
            datasources: vec![ds("pg", 3, 0, 1), ds("mysql", 0, 0, 0)],
        };
        let text = startup_text(&report).expect("statements ran");
        assert_eq!(text, report.to_string());
        assert!(
            text.starts_with("Migrations for datasource `pg`: 3 statements applied in 12 ms"),
            "{text}"
        );
        assert!(text.contains("`mysql`: nothing to change"), "{text}");
    }

    /// A warning is printed even when nothing ran. Up to date with only infos prints nothing.
    #[test]
    fn startup_text_warnings_and_quiet_runs() {
        let warned = Report {
            datasources: vec![ds("pg", 0, 1, 0)],
        };
        assert_eq!(startup_text(&warned), Some(warned.to_string()));
        let quiet = Report {
            datasources: vec![ds("pg", 0, 0, 2), ds("mysql", 0, 0, 0)],
        };
        assert_eq!(startup_text(&quiet), None);
        assert_eq!(startup_text(&Report::default()), None);
        // Warnings already shown before a MySQL run aren't a reason to print the report again
        let mut shown = ds("mysql", 0, 1, 0);
        shown.warnings_shown = true;
        let shown = Report {
            datasources: vec![shown],
        };
        assert_eq!(startup_text(&shown), None);
    }
}
