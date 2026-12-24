//! Plan, run, or ask and then run, over the given targets and entity tables. We stage
//! every datasource before we write to any of them, and every session is given back
//! whatever happens.

use super::interactive_loop::{Asked, ask_all, collect_questions};
use super::targets::{Target, lock_order};
use super::{MAX_ROUNDS, warn};
use crate::error::MigrationError;
use crate::interactive::Prompt;
use crate::memory::{Declined, new_run_id};
use crate::model::TableDef;
use crate::planning::{Conflict, Decisions};
use crate::report::{DatasourcePlan, PlanReport, Report};
use crate::runner::{ApplyOptions, Staged, prepare_one};

/// What the migrations would do on each datasource, without the lock and without writing
/// anything. Conflicts aren't an error here, they're in each [`DatasourcePlan::outcome`].
///
/// # Errors
/// A database can't be read, or the plan can't be written as SQL.
pub async fn plan_models(
    targets: &[Target<'_>],
    desired: &[TableDef],
) -> Result<PlanReport, MigrationError> {
    plan_models_with(targets, desired, None).await
}

/// [`plan_models`], with the same `decisions` for every datasource instead of the ones
/// from `canyon.toml`.
#[doc(hidden)]
pub async fn plan_models_with(
    targets: &[Target<'_>],
    desired: &[TableDef],
    decisions: Option<&Decisions>,
) -> Result<PlanReport, MigrationError> {
    let mut datasources = Vec::with_capacity(targets.len());
    for t in targets {
        let decisions = decisions
            .cloned()
            .unwrap_or_else(|| Decisions::from_settings(&t.settings));
        let staged = stage(t, desired, &decisions, false).await?;
        let outcome = match staged.conflicts() {
            [] => with_dialect!(staged.db_type(), D => staged.render::<D>()).map(Ok),
            conflicts => Ok(Err(conflicts.to_vec())),
        };
        let plan = outcome.map(|outcome| DatasourcePlan {
            datasource: staged.datasource().to_owned(),
            outcome,
            infos: staged.infos().to_vec(),
            warnings: staged.warnings().to_vec(),
        });
        datasources.push(finish(staged, plan).await?);
    }
    Ok(PlanReport { datasources })
}

/// Applies the migrations on every datasource, with the decisions from `canyon.toml`.
///
/// # Errors
/// [`MigrationError::Conflicts`] with the conflicts of every datasource. In that case
/// nothing was written anywhere.
/// Any other error stops the run. The datasources applied before it stay applied
/// ([`MigrationError::PartlyApplied`]).
/// On MySQL a failed run keeps what already ran. [`MigrationError::Apply`] lists it, with
/// the foreign keys that are still dropped. A run that stops before it sees the failure
/// (a dropped future, a killed process) has no error to read, see
/// [`Staged::apply_with`](crate::runner::Staged::apply_with).
pub async fn run_models(
    targets: &[Target<'_>],
    desired: &[TableDef],
) -> Result<Report, MigrationError> {
    run_models_with(targets, desired, None, &ApplyOptions::default()).await
}

/// [`run_models`], with the same `decisions` for every datasource instead of the ones
/// from `canyon.toml`, and test options for each apply.
#[doc(hidden)]
pub async fn run_models_with(
    targets: &[Target<'_>],
    desired: &[TableDef],
    decisions: Option<&Decisions>,
    options: &ApplyOptions,
) -> Result<Report, MigrationError> {
    let decisions: Vec<Decisions> = (targets.iter())
        .map(|t| {
            decisions
                .cloned()
                .unwrap_or_else(|| Decisions::from_settings(&t.settings))
        })
        .collect();
    let staged = stage_all(targets, desired, &decisions, true).await?;
    let conflicts = conflicts_of(&staged);
    if !conflicts.is_empty() {
        release_all(staged).await;
        return Err(MigrationError::Conflicts(conflicts));
    }
    apply_all(staged, options).await
}

/// Plans without the lock and asks `prompt` about the conflicts and the offers to
/// tighten a column. Then takes the lock, reads the database again and plans with the
/// answers. If new conflicts show up then (someone else migrated), we ask about them
/// too, up to [`MAX_ROUNDS`]. When none are left, everything is applied.
///
/// We also ask about tighten offers that only show up under the lock, or that a round of
/// rename answers left unasked. For that the sessions are released, and the plan is made
/// again after.
///
/// The prompt runs on a blocking thread, so it can read the terminal. Nothing is held on
/// the databases while it waits for an answer.
///
/// A blocking read of stdin can't be interrupted. If this future is dropped while a
/// question waits (a Ctrl-C handler, a timeout), the read goes on until a line comes in,
/// and dropping the runtime waits for it. In that case shut the runtime down with
/// `Runtime::shutdown_timeout` or `Runtime::shutdown_background`.
///
/// # Errors
/// [`MigrationError::Conflicts`] when a conflict has no answer that fixes it, an op isn't
/// confirmed, no usable answer comes, the prompt fails, or the rounds run out. Nothing
/// was written then.
/// [`MigrationError::Aborted`] when the user aborts (or the input is closed), or stops
/// when no conflict is left. Nothing was written.
/// Otherwise the same errors as [`run_models`].
pub async fn interactive_models(
    targets: &[Target<'_>],
    desired: &[TableDef],
    prompt: Box<dyn Prompt + Send>,
) -> Result<Report, MigrationError> {
    let mut decisions: Vec<Decisions> = (targets.iter())
        .map(|t| Decisions::from_settings(&t.settings))
        .collect();
    let mut declined: Vec<Vec<Declined>> = vec![Vec::new(); targets.len()];
    let mut prompt = Some(prompt);
    let mut staged = stage_all(targets, desired, &decisions, false).await?;
    let mut locked = false;
    let mut rounds = 0;
    loop {
        let conflicts = conflicts_of(&staged);
        let asked = match collect_questions(&staged, &decisions, &declined) {
            Ok(asked) => asked,
            Err(()) => {
                release_all(staged).await;
                return Err(MigrationError::Conflicts(conflicts));
            }
        };
        // A round of rename answers can clear every conflict before we got to the offers.
        // Offers nobody was asked about yet are asked before the apply
        if locked && conflicts.is_empty() && asked.is_empty() {
            for (s, new) in staged.iter_mut().zip(&declined) {
                for d in new {
                    if !s.doc.declined_tighten.contains(d) {
                        s.doc.declined_tighten.push(d.clone());
                    }
                }
            }
            return apply_all(staged, &ApplyOptions::default()).await;
        }
        release_all(staged).await;
        if !conflicts.is_empty() && rounds == MAX_ROUNDS {
            return Err(MigrationError::Conflicts(conflicts));
        }
        match ask_all(asked, &mut prompt, &mut decisions, &mut declined).await {
            Asked::Progress => {}
            // Asking again would give the same plan
            Asked::Nothing if !conflicts.is_empty() => {
                return Err(MigrationError::Conflicts(conflicts));
            }
            Asked::Nothing => {}
            // The user chose to stop. Showing the conflicts again would only repeat the questions
            Asked::Abort => return Err(MigrationError::Aborted),
            Asked::Stop if conflicts.is_empty() => return Err(MigrationError::Aborted),
            Asked::Stop => return Err(MigrationError::Conflicts(conflicts)),
        }
        if !conflicts.is_empty() {
            rounds += 1;
        }
        staged = stage_all(targets, desired, &decisions, true).await?;
        locked = true;
    }
}

async fn stage(
    t: &Target<'_>,
    desired: &[TableDef],
    decisions: &Decisions,
    lock: bool,
) -> Result<Staged, MigrationError> {
    with_dialect!(t.conn.get_db_type(), D => {
        prepare_one::<D>(t.conn, t.datasource, desired, &t.settings, decisions, lock).await
    })
}

/// Stages every target, one after the other in [`lock_order`]. We hold a lock while we
/// wait for the next one, so the order can't depend on the configuration. The result is
/// in the configured order. On an error, the ones staged so far are released.
async fn stage_all(
    targets: &[Target<'_>],
    desired: &[TableDef],
    decisions: &[Decisions],
    lock: bool,
) -> Result<Vec<Staged>, MigrationError> {
    let mut slots: Vec<Option<Staged>> = (0..targets.len()).map(|_| None).collect();
    for i in lock_order(targets) {
        match stage(&targets[i], desired, &decisions[i], lock).await {
            Ok(s) => slots[i] = Some(s),
            Err(error) => {
                release_all(slots.into_iter().flatten().collect()).await;
                return Err(error);
            }
        }
    }
    Ok(slots.into_iter().flatten().collect())
}

fn conflicts_of(staged: &[Staged]) -> Vec<(String, Vec<Conflict>)> {
    (staged.iter())
        .filter(|s| !s.conflicts().is_empty())
        .map(|s| (s.datasource().to_owned(), s.conflicts().to_vec()))
        .collect()
}

/// Gives back every session and lock. When we get here the outcome is already decided,
/// so a failed release is only logged. The server frees the lock anyway.
pub(super) async fn release_all(staged: Vec<Staged>) {
    for s in staged {
        let datasource = s.datasource().to_owned();
        if let Err(error) = s.release().await {
            warn(&format!(
                "releasing the migration session of `{datasource}` failed: {error}"
            ));
        }
    }
}

/// Releases `staged`, then returns `result`. A release error only counts when `result`
/// is fine.
async fn finish<T>(staged: Staged, result: Result<T, MigrationError>) -> Result<T, MigrationError> {
    match result {
        Ok(value) => staged.release().await.map(|()| value),
        Err(error) => {
            release_all(vec![staged]).await;
            Err(error)
        }
    }
}

/// Applies the datasources one by one, all with the same run id. Stops at the first
/// failure and releases the ones not applied yet.
pub(super) async fn apply_all(
    staged: Vec<Staged>,
    options: &ApplyOptions,
) -> Result<Report, MigrationError> {
    let run_id = new_run_id();
    let mut datasources = Vec::with_capacity(staged.len());
    let mut rest = staged.into_iter();
    while let Some(s) = rest.next() {
        // `apply_with` gives back its own session, also when it fails
        let applied = with_dialect!(s.db_type(), D => s.apply_with::<D>(&run_id, options).await);
        match applied {
            Ok(report) => datasources.push(report),
            Err(error) => {
                let not_attempted: Vec<Staged> = rest.collect();
                let names = (not_attempted.iter())
                    .map(|s| s.datasource().to_owned())
                    .collect();
                release_all(not_attempted).await;
                return Err(if datasources.is_empty() {
                    error
                } else {
                    MigrationError::PartlyApplied {
                        applied: datasources,
                        not_attempted: names,
                        error: Box::new(error),
                    }
                });
            }
        }
    }
    Ok(Report { datasources })
}
