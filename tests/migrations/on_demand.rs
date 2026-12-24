//! The flags of `#[canyon_sql::main]`. `--canyon-plan`, `--canyon-run` and
//! `--canyon-interactive` do their step on every datasource with migrations enabled,
//! with `at_startup` or not, and exit before the app's body runs. The apps in
//! `tests/fixtures/` print `started` in their body, so we can tell if it ran.

use crate::support::migrations::apps::*;
use crate::support::migrations::*;
use crate::support::per_backend;
use crate::support::test_db::TestDb;
use canyon_sql::CanyonResult;
use canyon_sql::connection::DbConnection;

const CLUBS: &str = env!("CARGO_BIN_EXE_startup_clubs");

/// `true` if the body of the fixture app ran and printed its line.
fn body_ran(stdout: &str) -> bool {
    stdout.lines().any(|line| line == "started")
}

/// `--canyon-plan` shows the plan and writes nothing, both when there's work to do and
/// when there isn't.
async fn plan_flag_changes_nothing(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "flag_plan", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
        );
        let app = dir.run_args(APP, &["--canyon-plan"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        let stdout = app.stdout();
        assert!(
            stdout.starts_with(&format!(
                "Plan for datasource `{datasource}` (nothing is applied):"
            )),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("startup_players"), "stdout: {stdout}");
        assert!(!body_ran(&stdout), "stdout: {stdout}");
        assert_untouched(db).await;

        let app = dir.run_args(APP, &["--canyon-run"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        let app = dir.run_args(APP, &["--canyon-plan"]).await;
        app.assert_ok(&format!(
            "Plan for datasource `{datasource}`: nothing to change."
        ));
        Ok(())
    })
    .await
}
per_backend!(plan_flag_changes_nothing);

/// `--canyon-run` applies the changes even with `at_startup = false`, and exits without
/// running the body. Started without a flag, the app runs its body.
async fn run_flag_applies_and_exits(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "flag_run", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
        );
        let app = dir.run_args(APP, &["--canyon-run"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        let stdout = app.stdout();
        assert!(
            stdout.starts_with(&format!("Migrations for datasource `{datasource}`: "))
                && stdout.contains(" statements applied in "),
            "stdout: {stdout}"
        );
        assert!(!body_ran(&stdout), "stdout: {stdout}");
        let catalog = read(db, &[]).await;
        assert_eq!(tables(&catalog), ["startup_leagues", "startup_players"]);

        dir.run_args(APP, &["--canyon-run"])
            .await
            .assert_ok(&format!(
                "Migrations for datasource `{datasource}`: nothing to change."
            ));
        dir.run_args(APP, &["--app-flag"])
            .await
            .assert_ok("started");
        Ok(())
    })
    .await
}
per_backend!(run_flag_applies_and_exits);

/// First `startup_clubs` migrates and we add a row, then `startup_app` runs. The table
/// `startup_clubs` has no struct anymore and `startup_leagues` has a `name` column like it,
/// so Canyon asks if it's a rename. `--canyon-plan` shows the question, `--canyon-run`
/// stops with code 1, `--canyon-interactive` stops when stdin is closed, and with the
/// answers on stdin it applies the rename.
async fn a_rename_question_on_demand(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "flag_ask", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
        );
        let app = dir.run_args(CLUBS, &["--canyon-run"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        db.conn()
            .execute(
                "INSERT INTO startup_clubs (name, city, country, founded) \
                 VALUES ('kept', 'Oviedo', 'Spain', 1926)",
                &[],
            )
            .await?;
        let question = "table `startup_clubs` may have been renamed: `startup_leagues` could be its new name.\n     \
                        Run the app with `--canyon-interactive` to choose, or do it in two runs.";

        let app = dir.run_args(APP, &["--canyon-plan"]).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        assert!(app.stdout().contains(question), "stdout: {}", app.stdout());

        let app = dir.run_args(APP, &["--canyon-run"]).await;
        assert_eq!(app.code(), Some(1), "stdout: {}", app.stdout());
        assert!(app.stderr().contains(question), "stderr: {}", app.stderr());
        assert!(app.stdout().is_empty(), "the body ran: {}", app.stdout());
        let unchanged = |catalog| assert_eq!(tables(&catalog), ["startup_clubs"]);
        unchanged(read(db, &[]).await);

        // `AppDir` runs the app with a closed stdin (`Stdio::null`)
        let app = dir.run_args(APP, &["--canyon-interactive"]).await;
        assert_eq!(app.code(), Some(1), "stdout: {}", app.stdout());
        assert!(
            app.stdout()
                .contains("no answer: the input is closed, stopping."),
            "stdout: {}",
            app.stdout()
        );
        assert_eq!(
            app.stderr().trim_end(),
            "Aborted: nothing was applied.",
            "the conflicts aren't repeated after an abort"
        );
        unchanged(read(db, &[]).await);

        // `1` picks the rename, then `y` to dropping the columns `startup_leagues` doesn't have
        let app = (dir.run_with_input(APP, &["--canyon-interactive"], "1\ny\ny\ny\ny\ny\n"))
            .await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        let stdout = app.stdout();
        assert!(
            stdout.contains("was table `startup_clubs` renamed?"),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains(&format!("Migrations for datasource `{datasource}`: ")),
            "stdout: {stdout}"
        );
        assert!(!body_ran(&stdout), "stdout: {stdout}");
        let catalog = read(db, &[]).await;
        assert_eq!(tables(&catalog), ["startup_leagues", "startup_players"]);
        assert!(catalog.model.tables.contains_key(&q("startup_leagues")));
        assert_eq!(
            rows(db, "SELECT 1 FROM startup_leagues WHERE name = 'kept'").await?,
            1,
            "renamed, the row is kept"
        );
        Ok(())
    })
    .await
}
per_backend!(a_rename_question_on_demand);

/// A typo in a flag exits with code 2 and touches nothing.
async fn an_unknown_flag_exits_2_and_changes_nothing(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "flag_typo", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
        );
        let app = dir.run_args(APP, &["--canyon-paln"]).await;
        assert_eq!(app.code(), Some(2), "stderr: {}", app.stderr());
        assert!(
            app.stderr().starts_with("Unknown flag `--canyon-paln`."),
            "stderr: {}",
            app.stderr()
        );
        assert!(app.stdout().is_empty(), "stdout: {}", app.stdout());
        assert_untouched(db).await;
        Ok(())
    })
    .await
}
per_backend!(an_unknown_flag_exits_2_and_changes_nothing);

/// `--canyon-plan` with no entities exits with code 1, and the body doesn't run.
async fn plan_flag_with_no_entities_exits_1(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "flag_no_entities", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
        );
        let app = dir.run_args(EMPTY, &["--canyon-plan"]).await;
        assert_eq!(app.code(), Some(1), "stdout: {}", app.stdout());
        assert!(
            app.stderr().contains("no entities to migrate"),
            "stderr: {}",
            app.stderr()
        );
        assert!(!body_ran(&app.stdout()), "stdout: {}", app.stdout());
        Ok(())
    })
    .await
}
per_backend!(plan_flag_with_no_entities_exits_1);

/// `--canyon-run` with migrations disabled has nothing to do and touches nothing.
async fn run_flag_with_migrations_disabled_does_nothing(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "flag_disabled", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), "'disabled'", None),
        );
        (dir.run_args(APP, &["--canyon-run"]).await)
            .assert_ok("No datasource has migrations enabled: nothing to do.");
        assert_untouched(db).await;
        Ok(())
    })
    .await
}
per_backend!(run_flag_with_migrations_disabled_does_nothing);
