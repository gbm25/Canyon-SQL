//! MySQL statements that write a column again or copy a table: the default a type change
//! writes again, the default MySQL 8.0.16 hides, a key name an index already uses, and
//! the foreign keys a plan drops and adds back.

use crate::support::db_test_on;
use crate::support::migrations::plans::exec;
use crate::support::migrations::*;
use crate::support::test_db::TestDb;
use canyon_migrations::model::TableDef;
use canyon_migrations::planning::{Conflict, Decisions, Warning};
use canyon_migrations::runner::{ApplyOptions, MigrationsConfig};
use canyon_sql::CanyonResult;
use canyon_sql::core::SqlType;
use canyon_sql::migrations::{MigrationError, plan_models_with, run_models_with};

async fn run(
    db: &TestDb,
    settings: &MigrationsConfig,
    desired: &[TableDef],
    decisions: Option<&Decisions>,
) -> Result<canyon_sql::migrations::Report, MigrationError> {
    run_models_with(
        &target(db, *settings),
        desired,
        decisions,
        &ApplyOptions::default(),
    )
    .await
}

/// `t (id INT pk, s <s>, n <n>)`, with `s` and `n` nullable.
fn t(s: SqlType, n: SqlType) -> TableDef {
    TableDef::builder("T", "t")
        .column("id", INT, false)
        .primary_key(None)
        .column("s", s, true)
        .column("n", n, true)
        .build()
        .unwrap()
}

async fn column_default(db: &TestDb, table: &str, column: &str) -> CanyonResult<Option<String>> {
    let sql = format!(
        "SELECT COLUMN_DEFAULT FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' AND COLUMN_NAME = '{column}'"
    );
    Ok(texts(db, &sql).await?.into_iter().next().flatten())
}

// MODIFY writes the default again, and the smaller type can't hold it. MySQL would fail
// with 1067 in the middle of the run, so the plan stops before anything runs
db_test_on!(
    mysql_a_default_the_new_type_cant_hold_stops_the_plan,
    mysql,
    async |db| {
        let s = settings(5);
        run(db, &s, &[t(text(20), INT)], None).await?;
        exec(
            db,
            &[
                "ALTER TABLE t ALTER COLUMN s SET DEFAULT 'abcdefghij'",
                "ALTER TABLE t ALTER COLUMN n SET DEFAULT 100000",
            ],
        )
        .await?;
        let narrow = t(text(5), SqlType::SmallInt);
        let (outcome, _) = planned(db, &s, std::slice::from_ref(&narrow), None).await?;
        assert_conflicts(
            "defaults that don't fit",
            &outcome.expect_err("conflicts"),
            &[kind!(DefaultDoesntFit), kind!(DefaultDoesntFit)],
        );
        let err = run(db, &s, std::slice::from_ref(&narrow), None)
            .await
            .expect_err("conflicts");
        assert!(matches!(err, MigrationError::Conflicts(_)), "{err}");
        // Defaults that fit the new type: the run keeps them
        exec(
            db,
            &[
                "ALTER TABLE t ALTER COLUMN s SET DEFAULT 'abc  '",
                "ALTER TABLE t ALTER COLUMN n SET DEFAULT 100",
            ],
        )
        .await?;
        run(db, &s, &[narrow], None).await?;
        assert_eq!(column_default(db, "t", "n").await?.as_deref(), Some("100"));
        assert!(
            column_default(db, "t", "s")
                .await?
                .is_some_and(|d| d.starts_with("abc")),
            "the default stays"
        );
        Ok(())
    }
);

// MySQL 8.0.16 doesn't show an expression default on `longtext`, `EXTRA` only says
// `DEFAULT_GENERATED`. A MODIFY without the default drops it. Newer servers show it, so
// we can write it again and keep it
db_test_on!(
    mysql_a_hidden_default_stops_a_change_that_would_drop_it,
    mysql,
    async |db| {
        exec(
            db,
            &["CREATE TABLE t (id INT NOT NULL PRIMARY KEY, s LONGTEXT NULL DEFAULT ('abc'), n INT NULL)"],
        )
        .await?;
        let s = settings(5);
        let not_null = TableDef::builder("T", "t")
            .column("id", INT, false)
            .primary_key(None)
            .column("s", SqlType::Text { max_len: None }, false)
            .column("n", INT, true)
            .build()
            .unwrap();
        let hidden = column_default(db, "t", "s").await?.is_none();
        let (outcome, _) = planned(db, &s, std::slice::from_ref(&not_null), None).await?;
        if hidden {
            assert_eq!(
                outcome,
                Err(vec![Conflict::HiddenDefault {
                    table: q("t"),
                    column: id("s"),
                    op: "make t.s NOT NULL".into(),
                }])
            );
        } else {
            assert_eq!(outcome, Ok(vec!["make t.s NOT NULL".to_owned()]));
            run(db, &s, &[not_null], None).await?;
            assert!(column_default(db, "t", "s").await?.is_some(), "kept");
        }
        Ok(())
    }
);

fn league() -> TableDef {
    TableDef::builder("League", "league")
        .column("id", INT, false)
        .primary_key(None)
        .build()
        .unwrap()
}

/// `<table> (id pk, name, league)`. With `with_key`, `league` has a foreign key to `league.id`.
fn player(table: &str, with_key: bool) -> TableDef {
    let b = TableDef::builder("Player", table)
        .column("id", INT, false)
        .primary_key(None)
        .column("name", text(20), true)
        .column("league", INT, true);
    let b = if with_key {
        b.foreign_key("league", "id")
    } else {
        b
    };
    b.build().unwrap()
}

// An index with the name we want for a foreign key, on other columns: adding the key
// would fail (1061), so the key gets the next free name. If the index starts with the
// key's columns, MySQL uses it for the key and the name stays
db_test_on!(
    mysql_an_index_holding_a_new_keys_name_moves_it_to_the_next,
    mysql,
    async |db| {
        let s = settings(5);
        run(db, &s, &[league(), player("player", false)], None).await?;
        exec(db, &["CREATE INDEX player_league_fkey ON player (name)"]).await?;
        let report = run(db, &s, &[league(), player("player", true)], None).await?;
        assert_eq!(fk_names(db, "player").await, ["player_league_2_fkey"]);
        assert!(
            (report.datasources[0].warnings.iter()).any(|w| matches!(w, Warning::NameTaken { .. })),
            "{:?}",
            report.datasources[0].warnings
        );

        run(db, &s, &[league(), player("player", false)], None).await?;
        exec(
            db,
            &[
                "DROP INDEX player_league_fkey ON player",
                "CREATE INDEX player_league_fkey ON player (league, name)",
            ],
        )
        .await?;
        run(db, &s, &[league(), player("player", true)], None).await?;
        assert_eq!(fk_names(db, "player").await, ["player_league_fkey"]);
        Ok(())
    }
);

/// `player` with a foreign key to `league` and one to itself (`captain`).
fn two_keys(table: &'static str) -> TableDef {
    TableDef::builder("Player", table)
        .column("id", INT, false)
        .primary_key(None)
        .column("league", INT, true)
        .foreign_key("league", "id")
        .column("captain", INT, true)
        .foreign_key(table, "id")
        .build()
        .unwrap()
}

// Every ADD FOREIGN KEY copies the table, so a renamed table gets its keys back in one
// statement and is copied only once
db_test_on!(
    mysql_a_renamed_table_gets_its_keys_back_in_one_statement,
    mysql,
    async |db| {
        let s = settings(5);
        run(db, &s, &[league(), two_keys("player")], None).await?;
        let want = [league(), two_keys("players")];
        let plan = plan_models_with(&target(db, s), &want, None).await?;
        let ops = plan.datasources[0].outcome.as_ref().expect("a plan");
        let adds: Vec<usize> = (ops.iter())
            .filter(|o| o.description.starts_with("add foreign key players"))
            .map(|o| o.statements.len())
            .collect();
        assert_eq!(adds, [1, 0], "{ops:#?}");
        let sql = &(ops.iter())
            .find(|o| o.description.starts_with("add foreign key players"))
            .unwrap()
            .statements[0]
            .sql;
        assert_eq!(sql.matches("ADD CONSTRAINT").count(), 2, "{sql}");
        run(db, &s, &want, None).await?;
        let mut names = fk_names(db, "players").await;
        names.sort();
        assert_eq!(names, ["players_captain_fkey", "players_league_fkey"]);
        Ok(())
    }
);

// On a big table we ask before adding its keys back, because each add copies it. The row
// count must be fresh: MySQL keeps it for a day unless the session asks for a new one
db_test_on!(
    mysql_a_big_table_asks_before_its_keys_are_added_back,
    mysql,
    async |db| {
        let mut s = settings(5);
        s.rebuild_confirm_rows = 1;
        run(db, &s, &[league(), player("player", true)], None).await?;
        exec(
            db,
            &[
                "INSERT INTO league (id) VALUES (1)",
                "INSERT INTO player (id, name, league) VALUES (1, 'a', 1), (2, 'b', 1), (3, 'c', 1)",
            ],
        )
        .await?;
        let want = [league(), player("players", true)];
        let (outcome, _) = planned(db, &s, &want, None).await?;
        let Err(conflicts) = outcome else {
            panic!("no question: {outcome:?}");
        };
        let [Conflict::LargeKeyCopy { table, .. }] = &conflicts[..] else {
            panic!("{conflicts:?}");
        };
        assert_eq!(*table, q("players"));
        // Under the threshold it runs, and the key is back
        s.rebuild_confirm_rows = 1000;
        run(db, &s, &want, None).await?;
        assert_eq!(fk_names(db, "players").await, ["players_league_fkey"]);
        Ok(())
    }
);

// In a grouped ALTER only the first key has the statement, but the others ran with it.
// A failure after it lists all of them as run, and each one has its history row
db_test_on!(
    mysql_keys_added_in_one_statement_count_as_run,
    mysql,
    async |db| {
        let s = settings(5);
        run(db, &s, &[league(), two_keys("player")], None).await?;
        let want = [league(), two_keys("players")];
        // Two drops, the rename and the grouped add, then we fail on purpose
        let err = run_models_with(
            &target(db, s),
            &want,
            None,
            &ApplyOptions {
                fail_after: Some(4),
            },
        )
        .await
        .expect_err("a forced failure");
        let (ran, missing_keys) = kept(&err);
        let adds: Vec<&String> = (ran.iter())
            .filter(|r| r.starts_with("add foreign key players"))
            .collect();
        assert_eq!(adds.len(), 2, "{err}");
        assert!(missing_keys.is_empty(), "{err}");
        let rows = texts(
            db,
            &format!(
                "SELECT op FROM {HISTORY} WHERE op LIKE 'add foreign key players%' ORDER BY id"
            ),
        )
        .await?;
        assert_eq!(rows.len(), 2, "one history row per key: {rows:?}");
        Ok(())
    }
);
