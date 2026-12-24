//! Which entities migrate, seen as a user sees it. `migrator_app` has no
//! `#[canyon_sql::main]` and migrates the entities of `entity_lib` with `run_with`. Each
//! run starts from a temp dir with a `canyon.toml` that points at one throwaway database.
//!
//! The entities of `entity_lib` with a schema live in `canyon_test_lib_schema`. On MySQL
//! a schema is a database of its own on the server, outside the test database, so these
//! tests take turns and drop it before and after each run.

use crate::support::migrations::apps::*;
use crate::support::migrations::*;
use crate::support::test_db::{TestDb, with_fixed_schema};
use crate::support::{Backend, per_backend};
use canyon_sql::CanyonResult;
use canyon_sql::runtime::tokio::sync::Mutex;

const MIGRATOR: &str = env!("CARGO_BIN_EXE_migrator_app");
const PARTIAL: &str = env!("CARGO_BIN_EXE_migrator_partial");
const LIB_SCHEMA: &str = "canyon_test_lib_schema";
const LIB_TABLES: [&str; 3] = [
    "lib_entity",
    "canyon_test_lib_schema.lib_child",
    "canyon_test_lib_schema.lib_scoped",
];

fn warning(path: &str) -> String {
    format!("WARN `{path}` has `#[canyon_entity]` but isn't migrated: list it in `run_with`")
}

/// Runs `body` on a new database. On MySQL we drop `canyon_test_lib_schema` before and
/// after, and only one test at a time uses it.
async fn with_lib_db(
    datasource: &str,
    tag: &str,
    body: impl AsyncFnOnce(&TestDb, &AppDir) -> CanyonResult<()>,
) -> CanyonResult<()> {
    static MYSQL_LIB_SCHEMA: Mutex<()> = Mutex::const_new(());
    let mysql = Backend::of_datasource(datasource)? == Backend::Mysql;
    let _turn = match mysql {
        true => Some(MYSQL_LIB_SCHEMA.lock().await),
        false => None,
    };
    with_fixed_schema(datasource, tag, LIB_SCHEMA, async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        body(db, &dir).await
    })
    .await
}

/// The tables of the test database and `canyon_test_lib_schema`.
async fn lib_tables(db: &TestDb) -> Vec<String> {
    tables(&read(db, &[id(LIB_SCHEMA)]).await)
}

fn statements(stdout: &str, prefix: &str) -> usize {
    (stdout.trim().strip_prefix(prefix))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("stdout: {stdout}"))
}

/// `run_with(&[entity_lib::ENTITIES])` creates the lib's tables, with their schema and
/// foreign key. It doesn't create the app's own `AppOnly`, it warns about it by path.
/// Listing the lib twice is the same set and runs the same statements.
async fn run_with_migrates_another_crate(datasource: &str) -> CanyonResult<()> {
    let mut counts = Vec::new();
    for mode in ["run_with", "twice"] {
        with_lib_db(datasource, "set_run_with", async |db, dir| {
            let app = dir.run_args(MIGRATOR, &[mode]).await;
            assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
            counts.push(statements(&app.stdout(), "ran "));
            let stderr = app.stderr();
            assert_eq!(stderr.matches(&warning("migrator_app::AppOnly")).count(), 1);
            assert!(!stderr.contains("entity_lib::"), "{mode}: {stderr}");

            let catalog = read(db, &[id(LIB_SCHEMA)]).await;
            assert_eq!(tables(&catalog), LIB_TABLES, "{mode}");
            let child = &catalog.model.tables[&q("canyon_test_lib_schema.lib_child")];
            assert_eq!(child.foreign_keys.len(), 1, "{:?}", child.foreign_keys);
            let fk = &child.foreign_keys[0];
            assert_eq!(fk.columns, [id("scoped")]);
            assert_eq!(fk.ref_table, q("canyon_test_lib_schema.lib_scoped"));
            assert_eq!(fk.ref_columns, [id("id")]);

            let again = dir.run_args(MIGRATOR, &[mode]).await;
            again.assert_ok("ran 0");
            Ok(())
        })
        .await?;
    }
    assert!(counts[0] > 0);
    assert_eq!(counts[0], counts[1], "a list given twice is one set");
    Ok(())
}
per_backend!(run_with_migrates_another_crate);

/// `run()` without `#[canyon_sql::main]`, and `run_with(&[])`, both stop with
/// `NoEntities`. The database stays empty, not even Canyon's tables are created.
async fn no_set_is_no_entities(datasource: &str) -> CanyonResult<()> {
    for mode in ["run", "empty"] {
        with_lib_db(datasource, "set_none", async |db, dir| {
            let app = dir.run_args(MIGRATOR, &[mode]).await;
            let stderr = app.stderr();
            assert_eq!(app.code(), Some(2), "{mode}: {stderr}");
            assert!(
                stderr.contains(&format!(
                    "Migrations for datasource `{datasource}` stopped: no entities to migrate."
                )),
                "{mode}: {stderr}"
            );
            assert!(!stderr.contains("panicked"), "{mode}: {stderr}");
            assert!(app.stdout().is_empty(), "{mode}: {}", app.stdout());
            assert_untouched(db).await;
            assert!(lib_tables(db).await.is_empty());
            Ok(())
        })
        .await?;
    }
    Ok(())
}
per_backend!(no_set_is_no_entities);

/// `run_with(&[entity_lib::PARTIAL])` only creates `lib_entity`. The lib's other entities
/// are registered too, because the binary also names `ENTITIES`. We warn about them and
/// never create them.
async fn a_partial_list_migrates_only_its_entities(datasource: &str) -> CanyonResult<()> {
    with_lib_db(datasource, "set_partial", async |db, dir| {
        let app = dir.run_args(MIGRATOR, &["partial"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        assert!(statements(&app.stdout(), "ran ") > 0);
        let stderr = app.stderr();
        for path in [
            "entity_lib::LibChild",
            "entity_lib::LibScoped",
            "migrator_app::AppClash",
            "migrator_app::AppOnly",
        ] {
            assert_eq!(stderr.matches(&warning(path)).count(), 1, "{stderr}");
        }
        assert!(!stderr.contains("LibEntity"), "{stderr}");
        assert_eq!(lib_tables(db).await, ["lib_entity"]);
        Ok(())
    })
    .await
}
per_backend!(a_partial_list_migrates_only_its_entities);

/// The app lists its own entity next to the lib's. All of them are created, and the only
/// warning is for `AppClash`, which isn't listed.
async fn own_entities_listed_with_the_lib(datasource: &str) -> CanyonResult<()> {
    with_lib_db(datasource, "set_with_app", async |db, dir| {
        let app = dir.run_args(MIGRATOR, &["with_app"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        let stderr = app.stderr();
        assert_eq!(stderr.matches("isn't migrated").count(), 1, "{stderr}");
        assert_eq!(
            stderr.matches(&warning("migrator_app::AppClash")).count(),
            1
        );
        let mut expected = vec!["app_only"];
        expected.extend(LIB_TABLES);
        assert_eq!(lib_tables(db).await, expected);
        Ok(())
    })
    .await
}
per_backend!(own_entities_listed_with_the_lib);

/// Two entities from two lists on the same table stop with `InvalidEntities`, and nothing
/// is touched.
async fn a_table_listed_twice_stops_the_run(datasource: &str) -> CanyonResult<()> {
    with_lib_db(datasource, "set_clash", async |db, dir| {
        let app = dir.run_args(MIGRATOR, &["clash"]).await;
        let stderr = app.stderr();
        assert_eq!(app.code(), Some(2), "stderr: {stderr}");
        for text in [
            "The entities have 1 problem, nothing was applied:",
            "table `lib_entity` is declared by more than one entity: \
             entity_lib::LibEntity, migrator_app::AppClash",
        ] {
            assert!(stderr.contains(text), "stderr: {stderr}");
        }
        assert!(!stderr.contains("panicked"), "stderr: {stderr}");
        assert!(app.stdout().is_empty(), "stdout: {}", app.stdout());
        assert_untouched(db).await;
        assert!(lib_tables(db).await.is_empty());
        Ok(())
    })
    .await
}
per_backend!(a_table_listed_twice_stops_the_run);

/// `plan_with` shows the statements and writes nothing.
async fn plan_with_writes_nothing(datasource: &str) -> CanyonResult<()> {
    with_lib_db(datasource, "set_plan", async |db, dir| {
        let app = dir.run_args(MIGRATOR, &["plan_with"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        assert!(statements(&app.stdout(), "planned ") > 0);
        assert_untouched(db).await;
        assert!(lib_tables(db).await.is_empty());
        Ok(())
    })
    .await
}
per_backend!(plan_with_writes_nothing);

/// What the registry of `migrator_app` has: the lib's three entities, because it names
/// `ENTITIES`, and its own `AppClash` and `AppOnly`. No database needed.
#[test]
fn a_migrator_registers_the_named_lib_and_its_own_crate() {
    let output = std::process::Command::new(MIGRATOR)
        .arg("count")
        .output()
        .expect("the migrator starts");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .collect::<Vec<_>>(),
        [
            "registered entity_lib::LibChild",
            "registered entity_lib::LibEntity",
            "registered entity_lib::LibScoped",
            "registered migrator_app::AppClash",
            "registered migrator_app::AppOnly",
        ]
    );
}

/// A binary that names only one entity of a lib, through `PARTIAL`. This test only
/// records what the linker keeps, nothing depends on it: the lib's other entities never
/// migrate anyway. Today all three registrations are kept, in debug and release. If it
/// fails, the linker changed, not Canyon.
#[test]
fn a_binary_naming_one_entity_of_a_lib() {
    let output = std::process::Command::new(PARTIAL)
        .output()
        .expect("the binary starts");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    eprintln!("{stdout}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "listed lib_entity",
            "registered entity_lib::LibChild",
            "registered entity_lib::LibScoped",
        ],
        "informational: naming one entity of `entity_lib` no longer keeps the registrations \
         of the others (the linker's behaviour changed); update this record"
    );
}
