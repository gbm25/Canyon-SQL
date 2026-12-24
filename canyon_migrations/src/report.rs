//! What a run or a plan tells the user.

use crate::op::Statement;
use crate::planning::conflict::write_numbered;
use crate::planning::{Conflict, Info, Warning};
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RenderedOp {
    pub phase: u8,
    pub description: String,
    pub statements: Vec<Statement>,
    /// The op whose statement also does this one (its index in the plan), when this one
    /// has no statement of its own. MySQL adds the foreign keys of a table in one statement.
    pub grouped_with: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct DatasourcePlan {
    pub datasource: String,
    pub outcome: Result<Vec<RenderedOp>, Vec<Conflict>>,
    pub infos: Vec<Info>,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, Default)]
pub struct PlanReport {
    pub datasources: Vec<DatasourcePlan>,
}

impl fmt::Display for PlanReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, ds) in self.datasources.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            match &ds.outcome {
                Err(conflicts) => {
                    let n = conflicts.len();
                    writeln!(
                        f,
                        "Plan for datasource `{}`: {n} conflict{} to solve before running.",
                        ds.datasource,
                        if n == 1 { "" } else { "s" }
                    )?;
                    write_numbered(f, conflicts)?;
                }
                Ok(ops) if ops.is_empty() => writeln!(
                    f,
                    "Plan for datasource `{}`: nothing to change.",
                    ds.datasource
                )?,
                Ok(ops) => {
                    writeln!(
                        f,
                        "Plan for datasource `{}` (nothing is applied):\n",
                        ds.datasource
                    )?;
                    for op in ops {
                        writeln!(f, "  phase {:<2} {}", op.phase, op.description)?;
                        if op.grouped_with.is_some() {
                            writeln!(f, "           (in the statement above)")?;
                        }
                        for st in &op.statements {
                            writeln!(f, "           {}", st.sql)?;
                        }
                    }
                }
            }
            write_notes(f, &ds.warnings, &ds.infos)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DatasourceReport {
    pub datasource: String,
    pub run_id: String,
    pub statements: usize,
    pub duration: Duration,
    pub infos: Vec<Info>,
    pub warnings: Vec<Warning>,
    /// The warnings were shown before the first statement (a run without a transaction,
    /// MySQL), so the report leaves them out.
    pub(crate) warnings_shown: bool,
}

impl DatasourceReport {
    /// The warnings the report shows. None when they were already shown before the run.
    pub(crate) fn warnings_to_show(&self) -> &[Warning] {
        if self.warnings_shown {
            &[]
        } else {
            &self.warnings
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub datasources: Vec<DatasourceReport>,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for ds in &self.datasources {
            if ds.statements == 0 {
                writeln!(
                    f,
                    "Migrations for datasource `{}`: nothing to change.",
                    ds.datasource
                )?;
            } else {
                writeln!(
                    f,
                    "Migrations for datasource `{}`: {} statement{} applied in {} ms (run {}).",
                    ds.datasource,
                    ds.statements,
                    if ds.statements == 1 { "" } else { "s" },
                    ds.duration.as_millis(),
                    ds.run_id
                )?;
            }
            write_notes(f, ds.warnings_to_show(), &ds.infos)?;
        }
        Ok(())
    }
}

/// Writes `text` to stderr and ignores a failed write. A message we can't show isn't
/// worth stopping a running app for (`eprint!` panics when the write fails, for example
/// on a pipe whose reader is gone).
pub(crate) fn to_stderr(text: &str) {
    use std::io::Write as _;
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

/// Shows the warnings of the plan before a run without a transaction (MySQL) starts. A
/// failed or killed run keeps what ran, and its report would never show them. They go
/// through `tracing` when a subscriber is set, or else to stderr.
pub(crate) fn warn_before_running(datasource: &str, warnings: &[Warning]) {
    if tracing::dispatcher::has_been_set() {
        for w in warnings {
            tracing::warn!(datasource, "{w}");
        }
    } else {
        let mut text = format!(
            "Migrations for datasource `{datasource}` are about to run, and MySQL can't roll them back:\n"
        );
        for w in warnings {
            text.push_str(&format!("  {w}\n"));
        }
        to_stderr(&text);
    }
}

fn write_notes(f: &mut fmt::Formatter<'_>, warnings: &[Warning], infos: &[Info]) -> fmt::Result {
    let warnings = warnings.iter().map(ToString::to_string);
    for line in warnings.chain(infos.iter().map(ToString::to_string)) {
        writeln!(f, "  {line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Logical;
    use crate::test_support::{id, q};
    use canyon_core::types::SqlType;

    fn tighten() -> Info {
        Info::Tightenable {
            table: q("league"),
            column: id("region"),
            column_type: Logical::Known(SqlType::Text { max_len: None }),
            canonical: SqlType::Text { max_len: Some(50) },
        }
    }

    #[test]
    fn run_report() {
        let report = Report {
            datasources: vec![
                DatasourceReport {
                    datasource: "postgres_docker".into(),
                    run_id: "18f3a2c1-9b2e4d10".into(),
                    statements: 3,
                    duration: Duration::from_millis(42),
                    infos: vec![tighten()],
                    warnings: vec![],
                    warnings_shown: false,
                },
                DatasourceReport {
                    datasource: "sqlserver_docker".into(),
                    run_id: "18f3a2c1-9b2e4d11".into(),
                    statements: 0,
                    duration: Duration::from_millis(3),
                    infos: vec![],
                    warnings: vec![],
                    warnings_shown: false,
                },
            ],
        };
        insta::assert_snapshot!(report.to_string());
    }

    #[test]
    fn plan_report() {
        let st = |sql: &str| Statement {
            sql: sql.into(),
            params: vec![],
            transactional: true,
        };
        let report = PlanReport {
            datasources: vec![
                DatasourcePlan {
                    datasource: "postgres_docker".into(),
                    outcome: Ok(vec![
                        RenderedOp {
                            grouped_with: None,
                            phase: 3,
                            description: "create table player".into(),
                            statements: vec![st(
                                "CREATE TABLE \"player\" (\"id\" integer GENERATED ALWAYS AS IDENTITY NOT NULL)",
                            )],
                        },
                        RenderedOp {
                            grouped_with: None,
                            phase: 11,
                            description: "add foreign key player (league) to league".into(),
                            statements: vec![st(
                                "ALTER TABLE \"player\" ADD CONSTRAINT \"fk\" FOREIGN KEY (\"league\") REFERENCES \"league\" (\"id\")",
                            )],
                        },
                        // Added in the statement above (MySQL adds a table's keys in one statement)
                        RenderedOp {
                            grouped_with: Some(1),
                            phase: 11,
                            description: "add foreign key player (captain) to player".into(),
                            statements: Vec::new(),
                        },
                    ]),
                    infos: vec![tighten()],
                    warnings: vec![],
                },
                DatasourcePlan {
                    datasource: "mysql_docker".into(),
                    outcome: Ok(vec![]),
                    infos: vec![],
                    warnings: vec![],
                },
                DatasourcePlan {
                    datasource: "sqlserver_docker".into(),
                    outcome: Err(vec![Conflict::RenameCycle {
                        tables: vec![q("gamer"), q("player")],
                    }]),
                    infos: vec![],
                    warnings: vec![],
                },
            ],
        };
        insta::assert_snapshot!(report.to_string());
    }

    #[test]
    fn warnings_shown_before_the_run_stay_out_of_the_report() {
        let warning = Warning::GrantsDontFollow {
            from: q("player"),
            to: q("players"),
            left_on_old_name: true,
        };
        let mut ds = DatasourceReport {
            datasource: "mysql_docker".into(),
            run_id: "r".into(),
            statements: 2,
            duration: Duration::ZERO,
            infos: vec![],
            warnings: vec![warning],
            warnings_shown: false,
        };
        let text = |ds: &DatasourceReport| {
            Report {
                datasources: vec![ds.clone()],
            }
            .to_string()
        };
        assert!(text(&ds).contains("warning: `player` becomes `players`"));
        ds.warnings_shown = true;
        assert!(!text(&ds).contains("warning:"), "{}", text(&ds));
        assert!(ds.warnings_to_show().is_empty());
    }
}
