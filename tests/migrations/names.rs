//! Names that differ only in case (`player` / `Player`): each server's rule as Canyon
//! reads it, and what a plan does with such names under it. Every test checks the
//! behaviour for the rule the server has, so the same test passes on every mode.

use crate::support::migrations::*;
use crate::support::test_db::TestDb;
use crate::support::{Backend, db_test};
use canyon_migrations::model::{Case, Generated, NameRules, TableDef};
use canyon_migrations::planning::{Conflict, ModelIssue};
use canyon_migrations::runner::{ApplyOptions, MigrationsConfig};
use canyon_sql::CanyonResult;
use canyon_sql::connection::DbConnection;
use canyon_sql::core::SqlType;
use canyon_sql::migrations::run_models_with;

/// The rule as the server answers it, asked without Canyon.
async fn server_rule(db: &TestDb) -> CanyonResult<NameRules> {
    Ok(match db.backend() {
        Backend::Pg => NameRules::default(),
        Backend::Mysql => NameRules::mysql(num(db, "@@lower_case_table_names", "DUAL").await?),
        Backend::Mssql => {
            let sql = "SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128))";
            let collation = texts(db, sql).await?.into_iter().flatten().next();
            NameRules::mssql(&collation.expect("the database has a collation"))
        }
    })
}

db_test!(names_rule_matches_the_server, async |db| {
    assert_eq!(read(db, &[]).await.names, server_rule(db).await?);
    Ok(())
});

// ---- plans

fn all_allowed() -> MigrationsConfig {
    let mut all = settings(5);
    all.allow_destructive = true;
    all
}

/// `name` of entity `Player`: `id` key, then `columns` (text).
fn player(name: &str, columns: &[&str]) -> TableDef {
    table(None, "Player", name, columns)
}

fn table(schema: Option<&str>, entity: &str, name: &str, columns: &[&str]) -> TableDef {
    let mut b = TableDef::builder(entity, name);
    if let Some(schema) = schema {
        b = b.schema(schema);
    }
    b = b
        .column("id", SqlType::Int, false)
        .primary_key(Some(Generated::Identity));
    for c in columns {
        b = b.column(c, SqlType::Text { max_len: Some(50) }, true);
    }
    b.build().expect("a valid table")
}

async fn apply(db: &TestDb, desired: &[TableDef]) -> CanyonResult<()> {
    let target = target(db, all_allowed());
    run_models_with(&target, desired, None, &ApplyOptions::default())
        .await
        .map_err(|e| panic!("the run failed: {e}"))
        .map(|_| ())
}

async fn ops(db: &TestDb, desired: &[TableDef]) -> CanyonResult<Vec<String>> {
    let (outcome, _) = planned(db, &all_allowed(), desired, None).await?;
    Ok(outcome.unwrap_or_else(|c| panic!("conflicts: {c:?}")))
}

/// Runs `start` (if any), checks the plan for `target` is `want`, runs it, and checks
/// the database then reads back as `target`.
async fn plans(
    db: &TestDb,
    start: &[TableDef],
    target: &[TableDef],
    want: &[&str],
) -> CanyonResult<()> {
    if !start.is_empty() {
        apply(db, start).await?;
    }
    assert_eq!(ops(db, target).await?, want, "planned ops");
    apply(db, target).await?;
    assert_eq!(
        ops(db, target).await?,
        Vec::<String>::new(),
        "a second plan"
    );
    Ok(())
}

fn ignores(case: Case) -> bool {
    case == Case::Ignored
}

db_test!(names_a_case_only_rename, async |db| {
    let rules = server_rule(db).await?;
    let want: &[&str] = if ignores(rules.tables) {
        &[]
    } else {
        &["rename table player to Player"]
    };
    plans(
        db,
        &[player("player", &["name"])],
        &[player("Player", &["name"])],
        want,
    )
    .await
});

db_test!(names_an_upper_case_entity_reads_back, async |db| {
    plans(
        db,
        &[],
        &[player("Player", &["name"])],
        &["create table Player"],
    )
    .await
});

db_test!(names_a_rename_from_an_upper_case_entity, async |db| {
    let want = ["rename table Player to Gamer"];
    plans(
        db,
        &[player("Player", &["name"])],
        &[player("Gamer", &["name"])],
        &want,
    )
    .await
});

db_test!(names_a_case_only_column_rename, async |db| {
    let rules = server_rule(db).await?;
    let want: &[&str] = if ignores(rules.columns) {
        &[]
    } else {
        &["rename column player.name to Name"]
    };
    plans(
        db,
        &[player("player", &["name"])],
        &[player("player", &["Name"])],
        want,
    )
    .await
});

db_test!(names_a_foreign_key_to_an_upper_case_entity, async |db| {
    let team = table(None, "Team", "Team", &[]);
    let player = TableDef::builder("Player", "Player")
        .column("id", SqlType::Int, false)
        .primary_key(Some(Generated::Identity))
        .column("team", SqlType::Int, true)
        .foreign_key("Team", "id")
        .build()
        .expect("a valid table");
    let want = [
        "create table Player",
        "create table Team",
        "add foreign key Player (team) to Team",
    ];
    plans(db, &[], &[team, player], &want).await
});

db_test!(names_two_columns_only_differ_in_case, async |db| {
    let target = [player("player", &["name", "Name"])];
    let (outcome, _) = planned(db, &all_allowed(), &target, None).await?;
    let conflicts = outcome.expect_err("two columns that only differ in case stop the run");
    let collision = |c: &Conflict| {
        matches!(
            c,
            Conflict::InvalidModel(ModelIssue::ColumnCaseCollision { .. })
        )
    };
    assert!(conflicts.iter().any(collision), "{conflicts:?}");
    Ok(())
});

db_test!(names_a_case_only_rename_of_a_referenced_key, async |db| {
    let team = |key: &str| {
        TableDef::builder("Team", "team")
            .column(key, SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .build()
            .expect("a valid table")
    };
    let player = |key: &str| {
        TableDef::builder("Player", "player")
            .column("id", SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .column("team", SqlType::Int, true)
            .foreign_key("team", key)
            .build()
            .expect("a valid table")
    };
    let want: &[&str] = if ignores(server_rule(db).await?.columns) {
        &[]
    } else {
        &["rename column team.ID to id"]
    };
    plans(
        db,
        &[team("ID"), player("ID")],
        &[team("id"), player("id")],
        want,
    )
    .await
});

// A schema the database has in another case. On MySQL a schema is a database outside
// the test's, made here in lower case: the entity writes it in capitals only where the
// server takes both as one (a capital name would outlive the test elsewhere)
db_test!(names_a_schema_in_another_case, async |db| {
    let rules = server_rule(db).await?;
    let stats = db.schema("stats");
    let make = match db.backend() {
        Backend::Mysql => format!("CREATE DATABASE `{stats}`"),
        // Alone in its batch on SQL Server
        Backend::Mssql => format!("EXEC('CREATE SCHEMA {stats}')"),
        Backend::Pg => format!("CREATE SCHEMA {stats}"),
    };
    db.conn().execute(&make, &[]).await?;
    let spelled = match db.backend() {
        Backend::Mysql if !ignores(rules.tables) => stats.clone(),
        _ => stats.to_uppercase(),
    };
    let target = [table(Some(&spelled), "Player", "player", &["name"])];
    let create_table = format!("create table {spelled}.player");
    let create_schema = format!("create schema {spelled}");
    let want: Vec<&str> = if ignores(rules.tables) || spelled == stats {
        vec![&create_table]
    } else {
        vec![&create_schema, &create_table]
    };
    plans(db, &[], &target, &want).await
});

// An entity that names the default schema (`schema = "dbo"`) is the table the database
// has without it
db_test!(names_an_explicit_default_schema, async |db| {
    let default = read(db, &[]).await.default_schema;
    let target = [table(Some(&default), "Player", "Player", &["name"])];
    let want: &[&str] = if ignores(server_rule(db).await?.tables) {
        &[]
    } else {
        &["rename table player to Player"]
    };
    plans(db, &[player("player", &["name"])], &target, want).await
});

/// A schema with capitals, on the backends where a schema lives in the test database
/// (on MySQL it's a database of its own, named like the table names, which the tests
/// above cover).
#[cfg(any(feature = "postgres", feature = "mssql"))]
async fn names_an_upper_case_schema(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "names_an_upper_case_schema", async |db| {
        let target = [table(Some("Stats"), "Player", "player", &["name"])];
        plans(
            db,
            &[],
            &target,
            &["create schema Stats", "create table Stats.player"],
        )
        .await
    })
    .await
}

mod names_an_upper_case_schema {
    crate::support::on_backend!(@test postgres, super::names_an_upper_case_schema);
    crate::support::on_backend!(@test mssql, super::names_an_upper_case_schema);
}

// ---- SQL Server in both modes: the server's collation (ignores case) above, an exact one here

#[cfg(feature = "mssql")]
const EXACT: &str = "Latin1_General_CS_AS";

#[cfg(feature = "mssql")]
async fn names_exact_collation_case_only_rename(datasource: &str) -> CanyonResult<()> {
    TestDb::with_collation(datasource, "names_exact_rename", EXACT, async |db| {
        assert_eq!(server_rule(db).await?, NameRules::mssql(EXACT));
        let want = ["rename table player to Player"];
        plans(
            db,
            &[player("player", &["name"])],
            &[player("Player", &["name"])],
            &want,
        )
        .await
    })
    .await
}
crate::support::on_backend!(names_exact_collation_case_only_rename, mssql);

#[cfg(feature = "mssql")]
async fn names_exact_collation_case_only_column_rename(datasource: &str) -> CanyonResult<()> {
    TestDb::with_collation(datasource, "names_exact_column", EXACT, async |db| {
        let want = ["rename column player.name to Name"];
        plans(
            db,
            &[player("player", &["name"])],
            &[player("player", &["Name"])],
            &want,
        )
        .await
    })
    .await
}
crate::support::on_backend!(names_exact_collation_case_only_column_rename, mssql);
