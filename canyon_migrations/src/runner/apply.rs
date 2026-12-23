//! Running a plan: one transaction where the backend's DDL allows it (PostgreSQL, SQL
//! Server), statement by statement elsewhere (MySQL), a history row for each statement
//! and the snapshot last.

use super::render::render_ops;
use super::restore::{Kind, ToRestore, to_restore};
use super::{Staged, quiet_release};
use crate::dialect::DdlDialect;
use crate::dialect::fk_name_of;
use crate::error::{
    ForeignKeyBack, KeyPlan, MigrationError, Restore, chain, history_error, is_lock_wait,
};
use crate::memory::{
    HISTORY_TABLE, HistoryRow, insert_history, insert_history_rows, insert_snapshot,
};
use crate::model::QualifiedName;
use crate::op::{Ctx, Op, Statement};
use crate::planning::PlannedOp;
use crate::planning::simulate::Rules;
use crate::report::{DatasourceReport, warn_before_running};
use canyon_core::connection::contracts::DbConnection;
use canyon_core::error::CanyonError;
use chrono::NaiveDateTime;
use std::time::Instant;

/// How [`Staged::apply_with`] runs. Only for tests.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    /// Fail on purpose once this many statements ran.
    pub fail_after: Option<usize>,
}

/// A statement every backend refuses (the function doesn't exist).
const FORCED_FAILURE: &str = "SELECT canyon_forced_failure()";

impl Staged {
    /// Applies the plan and stores the new snapshot, then gives back the lock and the
    /// session, whatever happened. `options` are for tests (the default runs normally).
    ///
    /// An empty plan writes nothing, unless the model or the declined offers differ from
    /// the newest snapshot: then only a new snapshot.
    ///
    /// # Errors
    /// The plan has conflicts, can't be written, or a statement fails. On PostgreSQL and
    /// SQL Server everything is rolled back; on MySQL the statements before the failing
    /// one stay, with their history rows, and the next run continues from there. The
    /// foreign keys the run dropped to make a change are added back first (best effort,
    /// each with a history row); the error says which came back and which didn't.
    ///
    /// On MySQL the plan's warnings are shown before the first statement (`tracing`, or
    /// stderr without a subscriber), since a run that fails or stops keeps what ran; the
    /// report marks them as shown. A failed run's error carries them too.
    ///
    /// A MySQL table rename drops the foreign keys named after the table at the start
    /// and adds them back at the end: rows the app writes meanwhile aren't checked, and
    /// one that breaks a key makes adding it back fail.
    ///
    /// # MySQL: a run that stops halfway
    /// Adding the keys back needs the run to see the failure. If the run stops instead
    /// (an error Canyon can't handle, a lost connection, the caller drops the future, the
    /// process is killed), what ran stays and the keys it dropped stay dropped. The next
    /// run adds back the keys of the entities' tables; a key on a table without an entity
    /// is lost. MySQL can't undo DDL, so Canyon can't recover from it.
    pub async fn apply_with<D: DdlDialect>(
        self,
        run_id: &str,
        options: &ApplyOptions,
    ) -> Result<DatasourceReport, MigrationError> {
        let applied = self.run::<D>(run_id, options).await;
        // The work is done or reported: a failed unlock only gets logged, the server
        // frees the lock with the connection anyway
        quiet_release(self.session, self.unlock, &self.datasource).await;
        applied
    }

    async fn run<D: DdlDialect>(
        &self,
        run_id: &str,
        options: &ApplyOptions,
    ) -> Result<DatasourceReport, MigrationError> {
        let ops = match &self.outcome {
            Ok(ops) => ops,
            Err(conflicts) => {
                return Err(MigrationError::Conflicts(vec![(
                    self.datasource.clone(),
                    conflicts.clone(),
                )]));
            }
        };
        let started = Instant::now();
        if self.is_up_to_date() {
            return Ok(self.report(run_id, 0, started, false));
        }
        // Built before anything runs: a snapshot that can't be stored stops the run here
        let snapshot =
            insert_snapshot::<D>(run_id, &self.doc).map_err(|source| MigrationError::Snapshot {
                datasource: self.datasource.clone(),
                source,
            })?;
        let rendered = render_ops::<D>(ops, &self.catalog, &self.datasource)?;
        // Without a transaction a failure keeps what ran, and a killed run never gets to
        // its report: the warnings go out before the first statement
        let warnings_shown = !self.session.transactional_ddl()
            && !self.warnings.is_empty()
            && rendered.iter().any(|r| !r.statements.is_empty());
        if warnings_shown {
            warn_before_running(&self.datasource, &self.warnings);
        }

        let mut run = Run {
            staged: self,
            ops,
            done: 0,
            run_id,
            transactional: self.session.transactional_ddl(),
            history_ready: self.has_history_table(),
            pending: Vec::new(),
        };
        if run.transactional {
            self.session
                .begin()
                .await
                .map_err(|source| self.database("starting the transaction", source))?;
        }
        let mut count = 0;
        for (i, (op, rendered)) in ops.iter().zip(&rendered).enumerate() {
            for (j, st) in rendered.statements.iter().enumerate() {
                if options.fail_after == Some(count) {
                    run.forced_failure::<D>().await?;
                }
                debug_assert!(
                    st.transactional || !run.transactional,
                    "a statement that can't run in the plan's transaction"
                );
                run.execute::<D>(&rendered.description, st).await?;
                count += 1;
                // The op ran all its statements: a failed history write below still
                // counts it as done
                if j + 1 == rendered.statements.len() {
                    run.done = i + 1;
                }
                // Without a transaction (MySQL) a history row right after its statement,
                // once the table exists; in one they wait for the end
                run.flush::<D>(false).await?;
            }
            // Also an op with no statements
            run.done = i + 1;
            if matches!(&op.op, Op::CreateTable(t) if t.name.schema.is_none() && t.name.name.as_str() == HISTORY_TABLE)
            {
                run.history_ready = true;
            }
            run.flush::<D>(false).await?;
        }
        if options.fail_after == Some(count) {
            run.forced_failure::<D>().await?;
        }
        // In a transaction the rows wait until here: a failure rolls them back anyway
        run.flush::<D>(true).await?;
        run.write::<D>(
            "save the schema snapshot",
            &snapshot,
            "saving the schema snapshot",
        )
        .await?;
        if run.transactional {
            self.session
                .commit()
                .await
                .map_err(|source| MigrationError::Commit {
                    datasource: self.datasource.clone(),
                    source: Box::new(source),
                })?;
        }
        tracing::info!(
            datasource = %self.datasource,
            run_id,
            statements = count,
            duration_ms = started.elapsed().as_millis() as u64,
            "migrations applied"
        );
        Ok(self.report(run_id, count, started, warnings_shown))
    }

    fn has_history_table(&self) -> bool {
        self.catalog
            .canyon_tables
            .iter()
            .any(|t| t == HISTORY_TABLE)
    }

    fn report(
        &self,
        run_id: &str,
        statements: usize,
        started: Instant,
        warnings_shown: bool,
    ) -> DatasourceReport {
        DatasourceReport {
            datasource: self.datasource.clone(),
            run_id: run_id.to_owned(),
            statements,
            duration: started.elapsed(),
            infos: self.infos.clone(),
            warnings: self.warnings.clone(),
            warnings_shown,
        }
    }

    fn database(&self, stage: &'static str, source: CanyonError) -> MigrationError {
        super::database(&self.datasource, stage, source)
    }
}

/// One plan being applied.
struct Run<'a> {
    staged: &'a Staged,
    ops: &'a [PlannedOp],
    /// How many ops of `ops` ran all their statements.
    done: usize,
    run_id: &'a str,
    transactional: bool,
    /// The history table exists (before the run, or created by it so far).
    history_ready: bool,
    /// Statements whose history row isn't written yet: the ones that ran before the
    /// table existed, and in a transaction all of them.
    pending: Vec<Ran>,
}

/// A statement that ran, waiting for its history row.
struct Ran {
    op: String,
    statement: String,
    started_at: NaiveDateTime,
    duration_ms: i64,
}

impl Run<'_> {
    fn history<D: DdlDialect>(
        &self,
        op: &str,
        st: &Statement,
        started_at: NaiveDateTime,
        clock: Instant,
        error: Option<&str>,
    ) -> Statement {
        let ran = Ran::new(op, st, started_at, clock);
        insert_history::<D>(&self.row(&ran, error))
    }

    fn row<'r>(&'r self, ran: &'r Ran, error: Option<&'r str>) -> HistoryRow<'r> {
        HistoryRow {
            run_id: self.run_id,
            datasource: &self.staged.datasource,
            started_at: ran.started_at,
            duration_ms: ran.duration_ms,
            op: &ran.op,
            statement: &ran.statement,
            status: if error.is_some() { "failed" } else { "ok" },
            error,
        }
    }

    /// Runs one statement of the plan and queues its history row.
    async fn execute<D: DdlDialect>(
        &mut self,
        op: &str,
        st: &Statement,
    ) -> Result<(), MigrationError> {
        let started_at = chrono::Utc::now().naive_utc();
        let clock = Instant::now();
        let session = &self.staged.session;
        if let Err(source) = session.execute(&st.sql, &st.query_params()).await {
            return Err(self.fail::<D>(op, st, started_at, clock, source).await);
        }
        tracing::debug!(
            datasource = %self.staged.datasource,
            run_id = self.run_id,
            op,
            duration_ms = clock.elapsed().as_millis() as u64,
            "statement applied"
        );
        self.pending.push(Ran::new(op, st, started_at, clock));
        Ok(())
    }

    /// Writes the queued history rows, once their table exists, in as few INSERTs as
    /// fit. In a transaction only when `last` (before the snapshot).
    async fn flush<D: DdlDialect>(&mut self, last: bool) -> Result<(), MigrationError> {
        if !self.history_ready || (self.transactional && !last) || self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        let rows: Vec<HistoryRow<'_>> = pending.iter().map(|ran| self.row(ran, None)).collect();
        for st in insert_history_rows::<D>(&rows) {
            self.write::<D>(
                "record the migration history",
                &st,
                "writing the migration history",
            )
            .await?;
        }
        Ok(())
    }

    /// Runs a statement of Canyon's own (history, snapshot). A failure is reported like
    /// a failing statement of the plan: on MySQL what ran before it stays.
    async fn write<D: DdlDialect>(
        &self,
        op: &str,
        st: &Statement,
        stage: &'static str,
    ) -> Result<(), MigrationError> {
        let session = &self.staged.session;
        let Err(source) = session.execute(&st.sql, &st.query_params()).await else {
            return Ok(());
        };
        let rolled_back = self.transactional && session.rollback().await.is_ok();
        tracing::error!(datasource = %self.staged.datasource, run_id = self.run_id, op, stage, "migration write failed");
        tracing::debug!(datasource = %self.staged.datasource, run_id = self.run_id, op, error = %source, "migration write failed with");
        Err(self
            .apply_error::<D>(op, st, source, rolled_back, false)
            .await)
    }

    /// The error of a failed statement. Without a transaction, the foreign keys the run
    /// dropped and hadn't added back yet are added back first. `own`: the statement was
    /// `ops[done]`'s (not Canyon's own write, not the forced failure).
    async fn apply_error<D: DdlDialect>(
        &self,
        op: &str,
        st: &Statement,
        source: CanyonError,
        rolled_back: bool,
        own: bool,
    ) -> MigrationError {
        let restore = if self.transactional {
            None
        } else {
            // A lock wait (1205) may pass: then the same add is worth one more try
            let failed_add = own && !is_lock_wait(&source);
            self.restore_foreign_keys::<D>(failed_add)
                .await
                .map(Box::new)
        };
        MigrationError::Apply {
            datasource: self.staged.datasource.clone(),
            op: op.to_owned(),
            statement: st.sql.clone(),
            source: Box::new(source),
            transactional: self.transactional,
            rolled_back,
            restore,
            warnings: self.staged.warnings.clone(),
        }
    }

    /// Writes a history row; a failure is only logged. `false` when it failed.
    async fn record_quietly(&self, row: &Statement) -> bool {
        let staged = self.staged;
        match staged.session.execute(&row.sql, &row.query_params()).await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(datasource = %staged.datasource, run_id = self.run_id, "recording the migration history failed");
                tracing::debug!(datasource = %staged.datasource, run_id = self.run_id, error = %e, "recording the migration history failed with");
                false
            }
        }
    }

    /// Adds back every foreign key the ops that ran dropped (also the ones the plan drops
    /// for good, unless they have options Canyon doesn't write), each with a history row
    /// (when the table is there). Best effort: a key that fails or can't come back is
    /// listed, and the rest go on. `None` when there's no such key.
    async fn restore_foreign_keys<D: DdlDialect>(&self, failed_add: bool) -> Option<Restore> {
        let staged = self.staged;
        let catalog = &staged.catalog;
        let managed =
            |t: &QualifiedName| (staged.doc.tables.table(t)).is_some_and(|t| t.entity.is_some());
        let (keys, state) = match to_restore(
            Rules::ran::<D>(),
            &catalog.model,
            self.ops,
            self.done,
            failed_add,
        ) {
            Ok(found) => found,
            Err(detail) => {
                tracing::warn!(datasource = %staged.datasource, run_id = self.run_id, %detail, "can't tell which foreign keys to add back");
                // Every key the run dropped, as it named them
                let dropped: Vec<ForeignKeyBack> = (self.ops[..self.done.min(self.ops.len())]
                    .iter())
                .filter_map(|p| match &p.op {
                    Op::DropForeignKey { table, name } => Some(ForeignKeyBack::new(
                        table.clone(),
                        name.clone(),
                        Vec::new(),
                        KeyPlan::Unknown,
                    )),
                    _ => None,
                })
                .collect();
                return (!dropped.is_empty()).then(|| Restore {
                    restored: Vec::new(),
                    not_restored: dropped,
                });
            }
        };
        if keys.is_empty() {
            return None;
        }
        let ctx = Ctx {
            default_schema: &catalog.default_schema,
            no_backslash_escapes: catalog.no_backslash_escapes,
            actual: &state,
        };
        let mut restore = Restore {
            restored: Vec::new(),
            not_restored: Vec::new(),
        };
        for ToRestore {
            table,
            key,
            final_table,
            kind,
        } in keys
        {
            let name = fk_name_of(&table, &key);
            let (plan, add_failed) = match kind {
                Kind::Planned { add_failed } if managed(&final_table) => {
                    (KeyPlan::NextRun, add_failed)
                }
                Kind::Planned { add_failed } => (KeyPlan::NoEntity, add_failed),
                Kind::ForGood => (KeyPlan::ForGood, false),
                Kind::ForGoodWithOptions(options) => {
                    let plan = KeyPlan::ForGoodWithOptions(options);
                    let back = ForeignKeyBack::new(table, name, Vec::new(), plan);
                    restore.not_restored.push(back);
                    continue;
                }
                Kind::Gone => {
                    let back = ForeignKeyBack::new(table, name, Vec::new(), KeyPlan::Gone);
                    restore.not_restored.push(back);
                    continue;
                }
            };
            let op = format!("add back foreign key {name} of {table} (the run failed)");
            let add = Op::AddForeignKey {
                table: table.clone(),
                key,
            };
            let statements = match D::lower(&add, &ctx) {
                Ok(statements) => statements,
                Err(e) => {
                    tracing::warn!(datasource = %staged.datasource, run_id = self.run_id, op, error = %e, "can't write a foreign key to add back");
                    let back = ForeignKeyBack::new(table, name, Vec::new(), plan);
                    restore.not_restored.push(back);
                    continue;
                }
            };
            let sql: Vec<String> = statements.iter().map(|st| st.sql.clone()).collect();
            let back = ForeignKeyBack::new(table, name, sql, plan);
            // Its own add is what failed: running it again would fail the same way
            if add_failed {
                restore.not_restored.push(back);
                continue;
            }
            let mut failed = false;
            for st in &statements {
                let started_at = chrono::Utc::now().naive_utc();
                let clock = Instant::now();
                let outcome = staged.session.execute(&st.sql, &st.query_params()).await;
                let error = outcome.as_ref().err().map(|e| history_error(e));
                if self.history_ready {
                    let row = self.history::<D>(&op, st, started_at, clock, error.as_deref());
                    self.record_quietly(&row).await;
                }
                if let Err(e) = outcome {
                    tracing::warn!(datasource = %staged.datasource, run_id = self.run_id, op, "adding back a foreign key failed");
                    tracing::debug!(datasource = %staged.datasource, run_id = self.run_id, op, error = %chain(&e), "adding back a foreign key failed with");
                    failed = true;
                    break;
                }
            }
            if failed {
                restore.not_restored.push(back);
            } else {
                tracing::info!(datasource = %staged.datasource, run_id = self.run_id, op, "foreign key added back");
                restore.restored.push(back);
            }
        }
        Some(restore)
    }

    async fn forced_failure<D: DdlDialect>(&mut self) -> Result<(), MigrationError> {
        let st = Statement {
            sql: FORCED_FAILURE.to_owned(),
            params: Vec::new(),
            transactional: true,
        };
        self.execute::<D>("forced failure", &st).await?;
        // It ran after all: leave it out of the history
        self.pending.pop();
        Ok(())
    }

    /// Stops at the first failing statement (on SQL Server, anything after it would run
    /// outside the rolled-back transaction), rolls back, then records the failure.
    async fn fail<D: DdlDialect>(
        &mut self,
        op: &str,
        st: &Statement,
        started_at: NaiveDateTime,
        clock: Instant,
        source: CanyonError,
    ) -> MigrationError {
        let session = &self.staged.session;
        let rolled_back = self.transactional && session.rollback().await.is_ok();
        // The server's text may quote row values: only at debug level and in the
        // returned error, the history keeps the error code
        let error = chain(&source);
        tracing::error!(
            datasource = %self.staged.datasource,
            run_id = self.run_id,
            op,
            "migration statement failed"
        );
        tracing::debug!(
            datasource = %self.staged.datasource,
            run_id = self.run_id,
            op,
            %error,
            "migration statement failed with"
        );
        // After a rollback only a history table that was there before the run is left;
        // on MySQL the statements that ran stay, and their rows go in first
        let can_record = if self.transactional {
            self.pending.clear();
            self.staged.has_history_table()
        } else {
            self.history_ready
        };
        if can_record {
            let code = history_error(&source);
            let failed = self.history::<D>(op, st, started_at, clock, Some(&code));
            let pending = std::mem::take(&mut self.pending);
            let ok_rows = pending
                .iter()
                .map(|r| insert_history::<D>(&self.row(r, None)));
            for row in ok_rows.chain([failed]) {
                if !self.record_quietly(&row).await {
                    break;
                }
            }
        }
        let own = st.sql != FORCED_FAILURE;
        self.apply_error::<D>(op, st, source, rolled_back, own)
            .await
    }
}

impl Ran {
    fn new(op: &str, st: &Statement, started_at: NaiveDateTime, clock: Instant) -> Self {
        Self {
            op: op.to_owned(),
            statement: st.sql.clone(),
            started_at,
            duration_ms: i64::try_from(clock.elapsed().as_millis()).unwrap_or(i64::MAX),
        }
    }
}
