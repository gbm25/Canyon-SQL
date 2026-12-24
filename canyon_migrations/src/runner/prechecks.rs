//! The prechecks of a plan, sent in as few round trips as possible: the cheap counts in
//! one row, the names in one set of rows, each chunk as one statement. A check that may
//! scan a table goes alone, so a server's per-statement timeout only covers one scan.

use super::database;
use crate::dialect::{DdlDialect, DdlWriter, MAX_PARAMS};
use crate::error::MigrationError;
use crate::introspect::{IntrospectError, read_counts, read_keyed_names, read_names};
use crate::op::Statement;
use crate::planning::{Precheck, PrecheckResults};
use canyon_core::connection::contracts::DbConnection;
use canyon_core::connection::session::Session;

/// The most prechecks we put in one statement.
const MAX_PRECHECKS: usize = 200;

/// What the statement of a batch returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// One row, where column `i` is the count of precheck `i` of the batch. Only for
    /// checks that read the catalog or a row or two.
    Counts,
    /// One precheck that may scan its table, answered with one row with one count. It goes
    /// alone, so a per-statement timeout (PostgreSQL `statement_timeout`, MySQL
    /// `max_execution_time`) only covers one scan, like when each check was its own query.
    Scan,
    /// Rows of `k`, the position of a precheck in the batch, and a `name` it found.
    Names,
    /// One precheck, just as [`DdlDialect::precheck`] writes it. `MaskedColumns` must come
    /// in the order of the columns, and on SQL Server a derived table doesn't keep it,
    /// because it can't have an `ORDER BY` there.
    Alone,
}

/// Prechecks sent in one statement.
#[derive(Debug)]
struct Batch<'a> {
    answer: Answer,
    prechecks: Vec<&'a Precheck>,
    statement: Statement,
}

/// `prechecks` in batches: every cheap count in as few statements as [`MAX_PRECHECKS`] and
/// [`MAX_PARAMS`] allow, the same for the name checks, and each scan or `MaskedColumns`
/// alone. A single precheck over the limits goes in a batch of its own.
fn batches<'a, D: DdlDialect>(prechecks: &'a [Precheck], default_schema: &str) -> Vec<Batch<'a>> {
    batches_within::<D>(prechecks, default_schema, MAX_PRECHECKS, MAX_PARAMS)
}

fn batches_within<'a, D: DdlDialect>(
    prechecks: &'a [Precheck],
    default_schema: &str,
    max_prechecks: usize,
    max_params: usize,
) -> Vec<Batch<'a>> {
    let mut out = Vec::new();
    for answer in [Answer::Counts, Answer::Names, Answer::Scan, Answer::Alone] {
        let alone = matches!(answer, Answer::Scan | Answer::Alone);
        let mut chunk: Vec<&Precheck> = Vec::new();
        let mut params = 0;
        for p in prechecks.iter().filter(|p| answer_of(p) == answer) {
            let n = D::precheck(p, default_schema).params.len();
            let full = chunk.len() == max_prechecks || params + n > max_params;
            if !chunk.is_empty() && (alone || full) {
                out.push(batch::<D>(
                    answer,
                    std::mem::take(&mut chunk),
                    default_schema,
                ));
                params = 0;
            }
            chunk.push(p);
            params += n;
        }
        if !chunk.is_empty() {
            out.push(batch::<D>(answer, chunk, default_schema));
        }
    }
    out
}

// Every variant is named here, so a new precheck has to pick its batch
fn answer_of(p: &Precheck) -> Answer {
    match p {
        Precheck::MaskedColumns(_) => Answer::Alone,
        Precheck::NameTaken { .. } => Answer::Names,
        // They read the catalog, or a row or two
        Precheck::TableHasRows(_)
        | Precheck::RowCount(_)
        | Precheck::RowEstimate(_)
        | Precheck::NoReferencesGrant(_) => Answer::Counts,
        // They read the whole table when no row matches
        Precheck::NonNull { .. }
        | Precheck::HasNulls { .. }
        | Precheck::OutOfRange { .. }
        | Precheck::LongerThan { .. }
        | Precheck::Duplicates { .. }
        | Precheck::UniqueDuplicates { .. }
        | Precheck::Orphans { .. }
        | Precheck::ZeroInKey { .. }
        | Precheck::FilledOrphans { .. } => Answer::Scan,
    }
}

fn batch<'a, D: DdlDialect>(
    answer: Answer,
    prechecks: Vec<&'a Precheck>,
    default_schema: &str,
) -> Batch<'a> {
    let mut w = DdlWriter::<D>::new();
    match answer {
        // SELECT (<p0>), (<p1>), …
        Answer::Counts => {
            w.raw("SELECT ");
            for (i, p) in prechecks.iter().enumerate() {
                if i > 0 {
                    w.raw(", ");
                }
                w.raw("(");
                D::precheck_sql(&mut w, p, default_schema);
                w.raw(")");
            }
        }
        // SELECT 0 AS k, canyon_n.name FROM (<p0>) AS canyon_n UNION ALL SELECT 1, …
        Answer::Names => {
            for (i, p) in prechecks.iter().enumerate() {
                if i > 0 {
                    w.raw(" UNION ALL ");
                }
                w.raw("SELECT ")
                    .number(i)
                    .raw(" AS k, canyon_n.name FROM (");
                D::precheck_sql(&mut w, p, default_schema);
                w.raw(") AS canyon_n");
            }
        }
        Answer::Scan | Answer::Alone => {
            for p in &prechecks {
                D::precheck_sql(&mut w, p, default_schema);
            }
        }
    }
    Batch {
        answer,
        prechecks,
        statement: w.finish_with(true),
    }
}

/// The answer to every precheck, keyed by the exact value the plan looks it up with. One
/// round trip for the cheap counts and one for the name checks (more past the batch
/// limits), plus one for each check that may scan a table and one for each
/// `MaskedColumns`. In a run it happens under the migration lock, in a plan without it.
///
/// # Errors
/// A query fails, or its answer can't be read.
pub async fn run_prechecks<D: DdlDialect>(
    session: &Session,
    datasource: &str,
    prechecks: &[Precheck],
    default_schema: &str,
) -> Result<PrecheckResults, MigrationError> {
    let mut found = PrecheckResults::default();
    let db_type = session.db_type();
    if let Some(sql) = D::fresh_estimates()
        && prechecks
            .iter()
            .any(|p| matches!(p, Precheck::RowEstimate(_)))
    {
        (session.execute(sql, &[]).await)
            .map_err(|e| database(datasource, "checking the data", e))?;
    }
    for batch in batches::<D>(prechecks, default_schema) {
        let st = &batch.statement;
        match batch.answer {
            Answer::Counts | Answer::Scan => {
                const STAGE: &str = "checking the data";
                let counts = (read_counts(session, db_type, st, STAGE).await)
                    .map_err(|e| failed(datasource, e))?;
                if counts.len() != batch.prechecks.len() {
                    let detail = format!(
                        "{} answers to {} checks",
                        counts.len(),
                        batch.prechecks.len()
                    );
                    return Err(failed(datasource, IntrospectError::decode(STAGE, detail)));
                }
                for (p, n) in batch.prechecks.into_iter().zip(counts) {
                    found
                        .counts
                        .insert(p.clone(), u64::try_from(n).unwrap_or(0));
                }
            }
            Answer::Names => {
                const STAGE: &str = "checking the names";
                let rows = (read_keyed_names(session, db_type, st, STAGE).await)
                    .map_err(|e| failed(datasource, e))?;
                let mut names = vec![Vec::new(); batch.prechecks.len()];
                for (k, name) in rows {
                    let Some(of) = names.get_mut(k) else {
                        let detail = format!("`k` {k} is no place in the batch");
                        return Err(failed(datasource, IntrospectError::decode(STAGE, detail)));
                    };
                    of.push(name);
                }
                for (p, names) in batch.prechecks.into_iter().zip(names) {
                    found.names.insert(p.clone(), names);
                }
            }
            Answer::Alone => {
                const STAGE: &str = "checking the names";
                let names = (read_names(session, db_type, st, STAGE).await)
                    .map_err(|e| failed(datasource, e))?;
                for p in batch.prechecks {
                    found.names.insert(p.clone(), names.clone());
                }
            }
        }
    }
    Ok(found)
}

/// A failed query becomes a database error (the stage names the check), and an answer we
/// can't read becomes an introspection error.
fn failed(datasource: &str, error: IntrospectError) -> MigrationError {
    match error {
        IntrospectError::Query { stage, source } => database(datasource, stage, source),
        error @ IntrospectError::Decode { .. } => MigrationError::Introspection {
            datasource: datasource.to_owned(),
            source: Box::new(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::fixtures::{all_prechecks, show};

    fn all() -> Vec<Precheck> {
        all_prechecks().into_iter().map(|(_, p)| p).collect()
    }

    // Every precheck is in its batch, in order, and each kind is in one statement
    fn kinds<D: DdlDialect>() -> Vec<(Answer, usize)> {
        let prechecks = all();
        let batches = batches::<D>(&prechecks, "main");
        let asked: usize = batches.iter().map(|b| b.prechecks.len()).sum();
        assert_eq!(asked, prechecks.len());
        batches
            .iter()
            .map(|b| (b.answer, b.prechecks.len()))
            .collect()
    }

    // One batch for the cheap counts, one for the names, and one for each of the rest
    fn assert_one_each(kinds: &[(Answer, usize)]) {
        let shared = kinds
            .iter()
            .filter(|(a, _)| matches!(a, Answer::Counts | Answer::Names));
        assert_eq!(shared.count(), 2);
        assert!(
            kinds
                .iter()
                .all(|(a, n)| matches!(a, Answer::Counts | Answer::Names) || *n == 1)
        );
    }

    fn snapshot<D: DdlDialect>(name: &str) {
        let prechecks = all();
        let text: Vec<String> = (batches::<D>(&prechecks, "main").iter())
            .map(|b| format!("{:?}: {}", b.answer, show(&b.statement)))
            .collect();
        insta::assert_snapshot!(name, text.join("\n\n"));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn pg_batches() {
        use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
        let kinds = kinds::<PgDialect>();
        assert_one_each(&kinds);
        snapshot::<PgDialect>("pg_precheck_batches");
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn mssql_batches() {
        use canyon_core::query::querybuilder::syntax::dialect::MsSql;
        let kinds = kinds::<MsSql>();
        assert_one_each(&kinds);
        snapshot::<MsSql>("mssql_precheck_batches");
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_batches() {
        use canyon_core::query::querybuilder::syntax::dialect::MySql;
        let kinds = kinds::<MySql>();
        assert_one_each(&kinds);
        snapshot::<MySql>("mysql_precheck_batches");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn batches_split_at_the_limits() {
        use crate::test_support::q;
        use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
        // 1 parameter each, so the limit on prechecks splits first
        let estimate = |i: usize| Precheck::RowEstimate(q(&format!("t{i}")));
        let many: Vec<Precheck> = (0..450).map(estimate).collect();
        let sizes: Vec<usize> = (batches::<PgDialect>(&many, "main").iter())
            .map(|b| b.prechecks.len())
            .collect();
        assert_eq!(sizes, [MAX_PRECHECKS, MAX_PRECHECKS, 50]);
        // The parameters of each batch are numbered from that batch's start
        let first = &batches::<PgDialect>(&many, "main")[1].statement;
        assert_eq!(first.params.len(), MAX_PRECHECKS);
        assert!(first.sql.contains("$200") && !first.sql.contains("$201"));

        // 1 parameter each and 2 at most, so two per batch
        let few: Vec<Precheck> = (0..5).map(estimate).collect();
        let sizes: Vec<usize> = (batches_within::<PgDialect>(&few, "main", 10, 2).iter())
            .map(|b| b.prechecks.len())
            .collect();
        assert_eq!(sizes, [2, 2, 1]);
        // A precheck over the limit goes alone
        let sizes: Vec<usize> = (batches_within::<PgDialect>(&few[..2], "main", 10, 0).iter())
            .map(|b| b.prechecks.len())
            .collect();
        assert_eq!(sizes, [1, 1]);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn scans_go_alone() {
        use crate::test_support::{id, q};
        use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
        let range = |max| Precheck::OutOfRange {
            table: q("t"),
            column: id("c"),
            min: 0,
            max,
        };
        let prechecks = [range(1), range(2), Precheck::RowCount(q("t"))];
        let answers: Vec<(Answer, usize)> = (batches::<PgDialect>(&prechecks, "public").iter())
            .map(|b| (b.answer, b.prechecks.len()))
            .collect();
        assert_eq!(
            answers,
            [(Answer::Counts, 1), (Answer::Scan, 1), (Answer::Scan, 1)]
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn masked_columns_go_alone() {
        use crate::test_support::q;
        use canyon_core::query::querybuilder::syntax::dialect::MsSql;
        let prechecks = [
            Precheck::MaskedColumns(q("a")),
            Precheck::MaskedColumns(q("b")),
            Precheck::TableHasRows(q("a")),
        ];
        let answers: Vec<(Answer, usize)> = (batches::<MsSql>(&prechecks, "dbo").iter())
            .map(|b| (b.answer, b.prechecks.len()))
            .collect();
        assert_eq!(
            answers,
            [(Answer::Counts, 1), (Answer::Alone, 1), (Answer::Alone, 1)]
        );
    }
}
