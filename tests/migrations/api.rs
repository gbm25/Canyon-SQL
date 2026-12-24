//! The API over several datasources, each one a throwaway database on the same server:
//! the plan, the all-or-nothing run, and the interactive loop with a scripted prompt.

use crate::support::migrations::apply as run_op;
use crate::support::migrations::*;
use crate::support::test_db::TestDb;
use crate::support::{db_test, per_backend};
use canyon_migrations::interactive::{Answer, Prompt, Question};
use canyon_migrations::memory::SnapshotDoc;
use canyon_migrations::model::{Logical, TableDef};
use canyon_migrations::op::Op;
use canyon_migrations::planning::Conflict;
use canyon_sql::connection::{DatabaseConnector, DbConnection};
use canyon_sql::core::{Canyon, SqlType};
use canyon_sql::migrations::{
    ApplyOptions, MAX_ROUNDS, MigrationError, Report, Target, interactive_models, plan_models,
    run_models, run_models_with,
};
use canyon_sql::runtime::tokio;
use canyon_sql::{CanyonError, CanyonResult};
use std::sync::{Arc, Mutex};

fn target<'a>(name: &'a str, db: &'a TestDb) -> Target<'a> {
    target_of(name, db.conn(), settings(5))
}

/// `player (id)`, with `name` if `name` is true, plus a nullable text column for each of `extra`.
fn player(name: bool, extra: &[&str]) -> TableDef {
    let mut b = TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(None);
    if name {
        b = b.column("name", SqlType::Text { max_len: Some(50) }, true);
    }
    for c in extra {
        b = b.column(c, SqlType::Text { max_len: Some(50) }, true);
    }
    b.build().expect("a valid table")
}

fn with_score() -> TableDef {
    TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("name", SqlType::Text { max_len: Some(50) }, true)
        .column("score", SqlType::Int, false)
        .build()
        .expect("a valid table")
}

fn column_names(table: Option<&TableDef>) -> Vec<String> {
    (table.into_iter())
        .flat_map(|t| t.columns.iter())
        .map(|c| c.name.as_str().to_owned())
        .collect()
}

db_test!(plan_writes_nothing, async |db| {
    let plan = plan_models(&[target("a", db)], &[league()]).await?;
    assert_eq!(plan.datasources.len(), 1);
    let ops = plan.datasources[0].outcome.as_ref().expect("no conflicts");
    let described: Vec<&str> = ops.iter().map(|o| o.description.as_str()).collect();
    assert_eq!(
        described,
        [
            "create table canyon_schema_snapshot",
            "create table canyon_migration_history",
            "create table league"
        ]
    );
    assert!(plan.to_string().contains("create table league"));
    let after = read(db, &[]).await;
    assert!(after.model.tables.is_empty(), "{:?}", after.model);
    assert!(after.canyon_tables.is_empty());
    assert!(lock_free_now(db).await?);
    Ok(())
});

async fn one_conflict_writes_nowhere(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "api_clean", async |clean| {
        TestDb::with(datasource, "api_rows", async |busy| {
            for db in [clean, busy] {
                run_op(db, &Op::CreateTable(player(true, &[]))).await?;
            }
            busy.conn()
                .execute("INSERT INTO player (id, name) VALUES (1, 'a')", &[])
                .await?;
            let targets = [target("clean", clean), target("busy", busy)];
            let desired = [with_score()];
            let (clean_before, busy_before) = (read(clean, &[]).await, read(busy, &[]).await);

            // A new NOT NULL column with no value. Only `busy` has rows, so only `busy` has a conflict
            let err = run_models(&targets, &desired)
                .await
                .expect_err("a conflict on `busy`");
            let MigrationError::Conflicts(conflicts) = &err else {
                panic!("expected conflicts, got {err}");
            };
            assert_eq!(
                conflicts,
                &[(
                    "busy".to_owned(),
                    vec![Conflict::NotNullOnTableWithRows {
                        table: q("player"),
                        column: id("score"),
                    }]
                )]
            );
            for (db, before) in [(clean, &clean_before), (busy, &busy_before)] {
                let after = read(db, &[]).await;
                assert_eq!(after.model, before.model);
                assert!(after.canyon_tables.is_empty(), "not even Canyon's tables");
                assert!(lock_free_now(db).await?, "lock released after the conflict");
            }

            // `plan` doesn't fail, it shows the conflict on its datasource
            let plan = plan_models(&targets, &desired).await?;
            assert!(plan.datasources[0].outcome.is_ok());
            assert!(plan.datasources[1].outcome.is_err());

            // With no rows anywhere both datasources apply, with the same run id
            busy.conn().execute("DELETE FROM player", &[]).await?;
            let report = run_models(&targets, &desired).await?;
            let names: Vec<&str> = (report.datasources.iter())
                .map(|r| r.datasource.as_str())
                .collect();
            assert_eq!(names, ["clean", "busy"]);
            assert_eq!(report.datasources[0].run_id, report.datasources[1].run_id);
            for db in [clean, busy] {
                let after = read(db, &[]).await;
                assert_eq!(
                    column_names(after.model.table(&q("player"))),
                    ["id", "name", "score"]
                );
                assert_eq!(after.canyon_tables.len(), 2);
                assert!(lock_free_now(db).await?, "lock released after the run");
            }
            Ok(())
        })
        .await
    })
    .await
}
per_backend!(one_conflict_writes_nowhere);

type Asked = Arc<Mutex<Vec<Question>>>;

/// Gives the answers in order, then aborts. On a "yes" to a confirmation it can first add
/// a column by hand, like someone else changing the database while we ask.
struct Scripted {
    answers: std::vec::IntoIter<Answer>,
    asked: Asked,
    /// Columns to add to `player`, one per confirmation.
    meddle: Option<(DatabaseConnector, tokio::runtime::Handle, Vec<String>)>,
}

impl Prompt for Scripted {
    fn ask(&mut self, question: &Question) -> Answer {
        if let Ok(mut asked) = self.asked.lock() {
            asked.push(question.clone());
        }
        let answer = self.answers.next().unwrap_or(Answer::Abort);
        if let (Question::Confirm { .. }, Some((conn, handle, columns))) =
            (question, &mut self.meddle)
            && let Some(column) = columns.pop()
        {
            let sql = format!("ALTER TABLE player ADD {column} INT");
            handle
                .block_on(conn.execute(&sql, &[]))
                .expect("adding a column by hand");
        }
        answer
    }
}

fn scripted(answers: Vec<Answer>) -> (Box<dyn Prompt + Send>, Asked) {
    let asked = Asked::default();
    let prompt = Scripted {
        answers: answers.into_iter(),
        asked: Arc::clone(&asked),
        meddle: None,
    };
    (Box::new(prompt), asked)
}

fn asked(log: &Asked) -> Vec<Question> {
    log.lock().map(|a| a.clone()).unwrap_or_default()
}

/// The datasource's configuration, pointing at the test's database. It's a macro because
/// the tests can't name the config type.
macro_rules! config_for {
    ($datasource:expr, $db:expr) => {{
        let mut config = Canyon::instance()?
            .find_datasource_by_name_or_default($datasource)?
            .clone();
        config.properties.db_name = $db.name().to_owned();
        config
    }};
}

/// A second pool to the test's database, to use from another runtime.
async fn connect_again(datasource: &str, db: &TestDb) -> CanyonResult<DatabaseConnector> {
    DatabaseConnector::new(&config_for!(datasource, db)).await
}

/// Runs `interactive_models` on a current-thread runtime in its own thread, with a pool
/// made there. On that kind of runtime `block_in_place` panics, so this checks the
/// questions are asked some other way.
async fn interactive_on_current_thread(
    datasource: &str,
    db: &TestDb,
    desired: Vec<TableDef>,
    prompt: Box<dyn Prompt + Send>,
) -> CanyonResult<Result<Report, MigrationError>> {
    let config = config_for!(datasource, db);
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(async move {
            let conn = DatabaseConnector::new(&config).await?;
            let targets = [target_of("a", &conn, settings(5))];
            Ok::<_, CanyonError>(interactive_models(&targets, &desired, prompt).await)
        })
    });
    tokio::task::spawn_blocking(move || thread.join())
        .await
        .expect("the waiting task")
        .expect("the current-thread test thread")
}

async fn interactive_answers_a_rename(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "api_rename", async |db| {
        run_models(&[target("a", db)], &[player(true, &[])]).await?;
        db.conn()
            .execute("INSERT INTO player (id, name) VALUES (1, 'kept')", &[])
            .await?;
        // `name` is gone and two text columns are new. Which one is `name` renamed?
        let desired = vec![player(false, &["nick", "alias"])];
        let (prompt, log) = scripted(vec![Answer::Choose(0)]);
        let report = interactive_on_current_thread(datasource, db, desired.clone(), prompt)
            .await?
            .expect("the rename is answered and applied");
        assert_eq!(report.datasources.len(), 1);
        assert!(report.datasources[0].statements > 0);
        let questions = asked(&log);
        assert!(
            matches!(&questions[..], [Question::ColumnRename { removed, added, .. }]
                if removed.name == id("name") && added.len() == 2),
            "{questions:?}"
        );

        let model = read(db, &[]).await.model;
        assert_eq!(
            column_names(model.table(&q("player"))),
            ["id", "nick", "alias"]
        );
        let nick: String = db
            .conn()
            .query_one_for("SELECT nick FROM player WHERE id = 1", &[])
            .await?;
        assert_eq!(nick, "kept", "renamed, not dropped and added");
        assert_eq!(rows(db, &format!("SELECT 1 FROM {SNAPSHOT}")).await?, 2);
        assert!(lock_free_now(db).await?);

        // The answer is in the snapshot now, so there's nothing to ask and nothing to do
        let (prompt, log) = scripted(Vec::new());
        let report = interactive_models(&[target("a", db)], &desired, prompt).await?;
        assert_eq!(report.datasources[0].statements, 0);
        assert!(asked(&log).is_empty());
        Ok(())
    })
    .await
}
per_backend!(interactive_answers_a_rename);

db_test!(a_no_stops_with_the_conflict, async |db| {
    run_models(&[target("a", db)], &[player(true, &[])]).await?;
    let before = read(db, &[]).await;
    let (prompt, log) = scripted(vec![Answer::No]);
    let err = interactive_models(&[target("a", db)], &[player(false, &[])], prompt)
        .await
        .expect_err("the drop isn't confirmed");
    let MigrationError::Conflicts(conflicts) = &err else {
        panic!("expected conflicts, got {err}");
    };
    assert!(
        matches!(&conflicts[..], [(ds, c)] if ds == "a"
            && matches!(&c[..], [Conflict::Destructive { .. }])),
        "{err}"
    );
    assert!(
        matches!(&asked(&log)[..], [Question::Confirm { .. }]),
        "asked once"
    );
    assert_eq!(read(db, &[]).await.model, before.model);
    assert_eq!(rows(db, &format!("SELECT 1 FROM {SNAPSHOT}")).await?, 1);
    assert!(lock_free_now(db).await?);
    Ok(())
});

db_test!(a_value_for_existing_rows_is_never_asked, async |db| {
    run_models(&[target("a", db)], &[player(true, &[])]).await?;
    db.conn()
        .execute("INSERT INTO player (id, name) VALUES (1, 'a')", &[])
        .await?;
    let before = read(db, &[]).await;
    // A new NOT NULL column on a table with rows. It stops like `run`, nothing is asked
    let (prompt, log) = scripted(vec![Answer::Yes]);
    let err = interactive_models(&[target("a", db)], &[with_score()], prompt)
        .await
        .expect_err("no value for the existing rows");
    let MigrationError::Conflicts(conflicts) = &err else {
        panic!("expected conflicts, got {err}");
    };
    assert_eq!(
        conflicts,
        &[(
            "a".to_owned(),
            vec![Conflict::NotNullOnTableWithRows {
                table: q("player"),
                column: id("score"),
            }]
        )]
    );
    assert!(asked(&log).is_empty(), "{:?}", asked(&log));
    assert_eq!(read(db, &[]).await.model, before.model);
    assert!(lock_free_now(db).await?);
    Ok(())
});

db_test!(nulls_blocking_not_null_are_never_asked, async |db| {
    run_models(&[target("a", db)], &[player(true, &[])]).await?;
    db.conn()
        .execute("INSERT INTO player (id, name) VALUES (1, NULL)", &[])
        .await?;
    let before = read(db, &[]).await;
    // `name` becomes NOT NULL but a row has a NULL. It stops, nothing is asked
    let required = TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("name", SqlType::Text { max_len: Some(50) }, false)
        .build()
        .expect("a valid table");
    let (prompt, log) = scripted(vec![Answer::Yes]);
    let err = interactive_models(&[target("a", db)], &[required], prompt)
        .await
        .expect_err("no value for the NULL rows");
    let MigrationError::Conflicts(conflicts) = &err else {
        panic!("expected conflicts, got {err}");
    };
    assert_eq!(
        conflicts,
        &[(
            "a".to_owned(),
            vec![Conflict::NullsBlockNotNull {
                table: q("player"),
                column: id("name"),
            }]
        )]
    );
    assert!(asked(&log).is_empty(), "{:?}", asked(&log));
    assert_eq!(read(db, &[]).await.model, before.model);
    assert!(lock_free_now(db).await?);
    Ok(())
});

/// `player (id, x)` with one row. Then the entity drops `x` and adds `y` and `z` (NOT NULL).
async fn rename_or_not_null(
    db: &TestDb,
    answer: usize,
) -> CanyonResult<(Result<Report, MigrationError>, Vec<Question>)> {
    let text = SqlType::Text { max_len: Some(50) };
    let before = TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("x", text, true)
        .build()
        .expect("a valid table");
    run_models(&[target("a", db)], &[before]).await?;
    db.conn()
        .execute("INSERT INTO player (id, x) VALUES (1, 'kept')", &[])
        .await?;
    let after = TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("y", text, true)
        .column("z", text, false)
        .build()
        .expect("a valid table");
    let (prompt, log) = scripted(vec![Answer::Choose(answer)]);
    let outcome = interactive_models(&[target("a", db)], &[after], prompt).await;
    Ok((outcome, asked(&log)))
}

async fn a_rename_is_asked_before_a_not_null_conflict(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "api_rename_z", async |db| {
        // `x` renamed to `z`: `z` isn't a new column, so the NOT NULL conflict goes away
        let (outcome, questions) = rename_or_not_null(db, 1).await?;
        outcome.expect("the rename is answered and applied");
        assert!(
            matches!(&questions[..], [Question::ColumnRename { removed, added, .. }]
                if removed.name == id("x") && added.len() == 2),
            "{questions:?}"
        );
        let model = read(db, &[]).await.model;
        // `x` is renamed in place, `y` is added after it
        assert_eq!(column_names(model.table(&q("player"))), ["id", "z", "y"]);
        let z: String = db
            .conn()
            .query_one_for("SELECT z FROM player WHERE id = 1", &[])
            .await?;
        assert_eq!(z, "kept");
        assert!(lock_free_now(db).await?);
        Ok(())
    })
    .await?;
    TestDb::with(datasource, "api_rename_none", async |db| {
        // Not a rename: `z` is a new NOT NULL column on a table with a row, so the run stops
        let (outcome, questions) = rename_or_not_null(db, 2).await?;
        let err = outcome.expect_err("the NOT NULL conflict stays");
        assert!(
            matches!(&questions[..], [Question::ColumnRename { .. }]),
            "{questions:?}"
        );
        let MigrationError::Conflicts(conflicts) = &err else {
            panic!("expected conflicts, got {err}");
        };
        let not_null = Conflict::NotNullOnTableWithRows {
            table: q("player"),
            column: id("z"),
        };
        assert!(
            matches!(&conflicts[..], [(ds, c)] if ds == "a" && c.contains(&not_null)),
            "{err}"
        );
        let after = read(db, &[]).await.model;
        assert_eq!(
            column_names(after.table(&q("player"))),
            ["id", "x"],
            "nothing applied"
        );
        assert!(lock_free_now(db).await?);
        Ok(())
    })
    .await
}
per_backend!(a_rename_is_asked_before_a_not_null_conflict);

/// After each "yes", someone adds a column by hand. The plan under the lock then wants to
/// drop it, so we're asked again in each round. `added` columns are added in total.
async fn meddled(
    datasource: &str,
    db: &TestDb,
    added: usize,
) -> CanyonResult<Result<Report, MigrationError>> {
    run_models(&[target("a", db)], &[player(true, &[])]).await?;
    let columns = (1..=added).rev().map(|i| format!("extra{i}")).collect();
    let log = Asked::default();
    let prompt = Scripted {
        answers: vec![Answer::Yes; MAX_ROUNDS + 2].into_iter(),
        asked: Arc::clone(&log),
        meddle: Some((
            connect_again(datasource, db).await?,
            tokio::runtime::Handle::current(),
            columns,
        )),
    };
    let outcome =
        interactive_models(&[target("a", db)], &[player(false, &[])], Box::new(prompt)).await;
    let confirms = asked(&log)
        .iter()
        .filter(|q| matches!(q, Question::Confirm { .. }))
        .count();
    assert_eq!(confirms, (added + 1).min(MAX_ROUNDS), "{outcome:?}");
    assert!(lock_free_now(db).await?);
    Ok(outcome)
}

async fn new_conflicts_are_asked_again(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "api_meddled", async |db| {
        // One column added while asking. We're asked about it too, then everything is applied
        meddled(datasource, db, 1).await??;
        let model = read(db, &[]).await.model;
        assert_eq!(column_names(model.table(&q("player"))), ["id"]);
        Ok(())
    })
    .await?;
    TestDb::with(datasource, "api_rounds", async |db| {
        // A new column in every round. It gives up after `MAX_ROUNDS` and drops nothing
        let err = meddled(datasource, db, MAX_ROUNDS)
            .await?
            .expect_err("the rounds run out");
        assert!(matches!(err, MigrationError::Conflicts(_)), "{err}");
        let model = read(db, &[]).await.model;
        let mut expected = vec!["id".to_owned(), "name".to_owned()];
        expected.extend((1..=MAX_ROUNDS).map(|i| format!("extra{i}")));
        assert_eq!(column_names(model.table(&q("player"))), expected);
        Ok(())
    })
    .await
}
per_backend!(new_conflicts_are_asked_again);

db_test!(a_declined_tighten_is_remembered, async |db| {
    // The database's `name` is wider than the field. We're offered to tighten it and say no
    let wide = TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("name", SqlType::Text { max_len: Some(100) }, true)
        .build()
        .expect("a valid table");
    run_op(db, &Op::CreateTable(wide)).await?;
    let desired = [player(true, &[])];
    let (prompt, log) = scripted(vec![Answer::No]);
    interactive_models(&[target("a", db)], &desired, prompt).await?;
    assert!(
        matches!(&asked(&log)[..], [Question::Tighten { column, .. }] if *column == id("name")),
        "{:?}",
        asked(&log)
    );
    let json: String = db
        .conn()
        .query_one_for(&format!("SELECT model FROM {SNAPSHOT}"), &[])
        .await?;
    let doc = SnapshotDoc::from_json(&json).expect("a readable snapshot");
    let declined: Vec<_> = (doc.declined_tighten.iter())
        .map(|d| (d.table.clone(), d.column.clone()))
        .collect();
    assert_eq!(declined, [(q("player"), id("name"))]);
    let model = read(db, &[]).await.model;
    let name = (model.table(&q("player")).into_iter())
        .flat_map(|t| t.columns.iter())
        .find(|c| c.name == id("name"))
        .map(|c| c.ty.clone());
    assert_eq!(
        name,
        Some(Logical::Known(SqlType::Text { max_len: Some(100) })),
        "left as it was"
    );

    // We're not asked again while the field stays the same
    let (prompt, log) = scripted(Vec::new());
    let report = interactive_models(&[target("a", db)], &desired, prompt).await?;
    assert!(asked(&log).is_empty(), "{:?}", asked(&log));
    assert_eq!(report.datasources[0].statements, 0);
    assert!(lock_free_now(db).await?);
    Ok(())
});

async fn a_later_failure_keeps_what_was_applied(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "api_part_a", async |a| {
        TestDb::with(datasource, "api_part_b", async |b| {
            TestDb::with(datasource, "api_part_c", async |c| {
                // `a` already has `league` and Canyon's tables, so it runs one statement and
                // doesn't reach `fail_after`. `b` starts empty and fails on purpose
                run_models(&[target("a", a)], &[league()]).await?;
                let targets = [target("a", a), target("b", b), target("c", c)];
                let options = ApplyOptions {
                    fail_after: Some(2),
                };
                let err = run_models_with(&targets, &[league(), player(true, &[])], None, &options)
                    .await
                    .expect_err("`b` fails on purpose");
                let MigrationError::PartlyApplied {
                    applied,
                    not_attempted,
                    error,
                } = &err
                else {
                    panic!("expected a partial run, got {err}");
                };
                let names: Vec<&str> = applied.iter().map(|r| r.datasource.as_str()).collect();
                assert_eq!(names, ["a"]);
                assert_eq!(not_attempted, &["c".to_owned()]);
                let MigrationError::Apply {
                    datasource: failed,
                    transactional,
                    rolled_back,
                    ..
                } = &**error
                else {
                    panic!("expected an apply error, got {error}");
                };
                assert_eq!(failed, "b");
                let text = err.to_string();
                assert!(text.contains("`a` (1 statement)"), "{text}");
                assert!(text.contains("`c` was not attempted"), "{text}");
                assert!(
                    text.contains("`b` was rolled back") == *rolled_back,
                    "{text}"
                );

                let tables = read(a, &[])
                    .await
                    .model
                    .tables
                    .into_keys()
                    .collect::<Vec<_>>();
                assert_eq!(tables, [q("league"), q("player")]);

                // `b` is rolled back where DDL runs in a transaction. On MySQL what ran stays
                let after_b = read(b, &[]).await;
                if *transactional {
                    assert!(*rolled_back, "{text}");
                    assert!(after_b.model.tables.is_empty(), "{:?}", after_b.model);
                    assert!(after_b.canyon_tables.is_empty());
                } else {
                    assert!(
                        !after_b.canyon_tables.is_empty() || !after_b.model.tables.is_empty(),
                        "the statements before the failure stay"
                    );
                }

                // Nobody touched `c`
                let after_c = read(c, &[]).await;
                assert!(after_c.model.tables.is_empty(), "{:?}", after_c.model);
                assert!(after_c.canyon_tables.is_empty());
                for db in [a, b, c] {
                    assert!(lock_free_now(db).await?);
                }
                Ok(())
            })
            .await
        })
        .await
    })
    .await
}
per_backend!(a_later_failure_keeps_what_was_applied);
