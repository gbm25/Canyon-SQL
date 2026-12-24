//! `#[canyon_sql::main]` migrates at startup. We run the apps in `tests/fixtures/`, each
//! one from a temp dir outside the repo, with a `canyon.toml` that points at one throwaway
//! database.

use crate::support::Backend;
use crate::support::migrations::apps::*;
use crate::support::migrations::*;
use crate::support::per_backend;
use crate::support::test_db::TestDb;
use canyon_migrations::model::ForeignKey;
use canyon_sql::CanyonResult;
use canyon_sql::connection::DbConnection;

const DUPLICATE: &str = env!("CARGO_BIN_EXE_startup_duplicate");
const TRACED: &str = env!("CARGO_BIN_EXE_startup_traced");

/// The first run creates both tables and the typed foreign key, the second does nothing,
/// and with `at_startup = false` nothing is read or written.
async fn migrates_once_at_startup(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        // There's no `tracing` subscriber at startup, so the summary goes to stderr
        let first = dir.run(APP, None).await;
        first.assert_ok("started");
        let summary = format!("Migrations for datasource `{datasource}`: ");
        let stderr = first.stderr();
        assert_eq!(stderr.matches(&summary).count(), 1, "{stderr}");
        assert!(stderr.contains(" statements applied in "), "{stderr}");

        let catalog = read(db, &[]).await;
        assert_eq!(tables(&catalog), ["startup_leagues", "startup_players"]);
        let players = &catalog.model.tables[&q("startup_players")];
        let fks: Vec<&ForeignKey> = players.foreign_keys.iter().collect();
        assert_eq!(fks.len(), 1, "{fks:?}");
        assert_eq!(fks[0].columns, [id("league")]);
        assert_eq!(fks[0].ref_table, q("startup_leagues"));
        assert_eq!(fks[0].ref_columns, [id("id")]);
        let history = format!("SELECT 1 FROM {HISTORY}");
        let applied = rows(db, &history).await?;
        assert!(applied > 0);

        let second = dir.run(APP, None).await;
        second.assert_ok("started");
        assert_eq!(
            rows(db, &history).await?,
            applied,
            "the second run is a no-op"
        );
        assert!(
            !second.stderr().contains(&summary),
            "up to date prints nothing: {}",
            second.stderr()
        );

        dir.write(&startup_toml(datasource, db.name(), NOT_AT_STARTUP, None));
        dir.run(APP, None).await.assert_ok("started");
        assert_eq!(rows(db, &history).await?, applied);
        Ok(())
    })
    .await
}
per_backend!(migrates_once_at_startup);

/// With a `tracing` subscriber set before the startup, the summary is only a `tracing`
/// event. It shows once on every run, and never also on stderr by itself.
async fn startup_report_goes_through_tracing(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_traced", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        let summary = format!("Migrations for datasource `{datasource}`: ");
        for want in [" statements applied in ", "nothing to change"] {
            let app = dir.run(TRACED, None).await;
            app.assert_ok("started");
            let stderr = app.stderr();
            assert_eq!(stderr.matches(&summary).count(), 1, "{stderr}");
            let line = (stderr.lines())
                .find(|l| l.contains(&summary))
                .unwrap_or_default();
            assert!(
                line.starts_with("INFO migrations at startup report=") && line.contains(want),
                "{stderr}"
            );
        }
        assert_eq!(tables(&read(db, &[]).await), ["startup_traced"]);
        Ok(())
    })
    .await
}
per_backend!(startup_report_goes_through_tracing);

/// Without a transaction (MySQL) the warnings of the plan show before the first
/// statement, and the summary after the run doesn't repeat them. On the other backends
/// they're in the summary.
async fn startup_warnings_before_a_mysql_run(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_warn", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        dir.run(APP, None).await.assert_ok("started");
        // `name` is narrower than its field (a warning), and the foreign key is gone (one statement)
        let (narrow, drop_fk) = match db.backend() {
            Backend::Mysql => (
                "ALTER TABLE startup_leagues MODIFY COLUMN name varchar(100) NOT NULL",
                "ALTER TABLE startup_players DROP FOREIGN KEY startup_players_league_fkey",
            ),
            Backend::Pg => (
                "ALTER TABLE startup_leagues ALTER COLUMN name TYPE varchar(100)",
                "ALTER TABLE startup_players DROP CONSTRAINT startup_players_league_fkey",
            ),
            Backend::Mssql => (
                "ALTER TABLE startup_leagues ALTER COLUMN name nvarchar(100) NOT NULL",
                "ALTER TABLE startup_players DROP CONSTRAINT startup_players_league_fkey",
            ),
        };
        for sql in [narrow, drop_fk] {
            db.conn().execute(sql, &[]).await?;
        }
        let app = dir.run(APP, None).await;
        app.assert_ok("started");
        let stderr = app.stderr();
        let warning = "warning: startup_leagues.name is";
        assert_eq!(stderr.matches(warning).count(), 1, "{stderr}");
        let before = "are about to run, and MySQL can't roll them back:";
        let summary = format!("Migrations for datasource `{datasource}`: 1 statement applied");
        let (at_warning, at_summary) = (stderr.find(warning), stderr.find(&summary));
        assert!(at_summary.is_some(), "{stderr}");
        if db.backend() == Backend::Mysql {
            assert!(stderr.contains(before), "{stderr}");
            assert!(at_warning < at_summary, "shown first: {stderr}");
        } else {
            assert!(!stderr.contains(before), "{stderr}");
            assert!(at_warning > at_summary, "in the summary: {stderr}");
        }
        assert_eq!(
            read(db, &[]).await.model.tables[&q("startup_players")]
                .foreign_keys
                .len(),
            1
        );
        Ok(())
    })
    .await
}
per_backend!(startup_warnings_before_a_mysql_run);

/// `at_startup = false` and `migrations = 'disabled'` don't touch a new database.
async fn not_at_startup_touches_nothing(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_off", async |db| {
        for migrations in [NOT_AT_STARTUP, "'disabled'"] {
            let dir = AppDir::new(
                db.name(),
                &startup_toml(datasource, db.name(), migrations, None),
            );
            dir.run(APP, None).await.assert_ok("started");
            assert_untouched(db).await;
        }
        Ok(())
    })
    .await
}
per_backend!(not_at_startup_touches_nothing);

/// `run()` in the body, after a startup that didn't migrate, uses the entities stored at
/// startup: the ones of the app's own crate.
async fn run_uses_the_set_stored_at_startup(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_run", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
        );
        let app = dir.run(APP, Some("run")).await;
        assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
        let statements: usize = (app.stdout().trim().strip_prefix("ran "))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("stdout: {}", app.stdout()));
        assert!(statements > 0);
        let catalog = read(db, &[]).await;
        assert_eq!(tables(&catalog), ["startup_leagues", "startup_players"]);
        Ok(())
    })
    .await
}
per_backend!(run_uses_the_set_stored_at_startup);

/// `run_with` migrates exactly its lists. If an entity of the app is left out, we warn
/// about it by path, through `tracing` when a subscriber is set, or else on stderr.
async fn run_with_warns_about_unlisted_entities(datasource: &str) -> CanyonResult<()> {
    let text = "`startup_app::StartupPlayer` has `#[canyon_entity]` but isn't migrated: list it in `run_with`";
    for (mode, warning) in [
        ("run_with_league", format!("WARN {text}")),
        ("run_with_league_quiet", format!("warning: {text}")),
    ] {
        TestDb::with(datasource, "startup_with", async |db| {
            let dir = AppDir::new(
                db.name(),
                &startup_toml(datasource, db.name(), NOT_AT_STARTUP, None),
            );
            let app = dir.run(APP, Some(mode)).await;
            assert_eq!(app.code(), Some(0), "stderr: {}", app.stderr());
            let stderr = app.stderr();
            assert_eq!(stderr.matches(&warning).count(), 1, "{mode}: {stderr}");
            assert!(!stderr.contains("StartupLeague"), "stderr: {stderr}");
            let catalog = read(db, &[]).await;
            assert_eq!(tables(&catalog), ["startup_leagues"]);
            Ok(())
        })
        .await?;
    }
    Ok(())
}
per_backend!(run_with_warns_about_unlisted_entities);

/// An app without entities stops at startup with `NoEntities`, before it reads anything.
async fn no_entities_stops_startup(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_empty", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        let app = dir.run(EMPTY, None).await;
        app.assert_failed(&format!(
            "Migrations for datasource `{datasource}` stopped: no entities to migrate."
        ));
        assert_untouched(db).await;
        Ok(())
    })
    .await
}
per_backend!(no_entities_stops_startup);

/// Two entities on one table stop the startup with `InvalidEntities`, before it reads anything.
async fn invalid_entities_stop_startup(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_dup", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        let app = dir.run(DUPLICATE, None).await;
        app.assert_failed("The entities have 1 problem, nothing was applied:");
        assert!(
            app.stderr().contains(
                "table `startup_teams` is declared by more than one entity: \
                 startup_duplicate::Team, startup_duplicate::other::Team"
            ),
            "stderr: {}",
            app.stderr()
        );
        assert_untouched(db).await;
        Ok(())
    })
    .await
}
per_backend!(invalid_entities_stop_startup);

/// A port nobody listens on: exit code 1 and a readable message, no panic.
async fn a_closed_port_exits_with_a_message(datasource: &str) -> CanyonResult<()> {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        listener.local_addr().expect("a bound port").port()
    };
    let name = format!("canyon_startup_closed_{port}_{datasource}");
    let dir = AppDir::new(
        &name,
        &startup_toml(datasource, "closed", ENABLED, Some(port)),
    );
    let app = dir.run(APP, None).await;
    // PostgreSQL and SQL Server connect when Canyon starts, MySQL when the migrations start
    let stderr = app.stderr();
    assert!(
        stderr.starts_with("Canyon couldn't start: ")
            || stderr.starts_with(&format!("Migrations for datasource `{datasource}` failed")),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("refused"), "stderr: {stderr}");
    app.assert_failed("");
    Ok(())
}
per_backend!(a_closed_port_exits_with_a_message);

/// A syntax error in `canyon.toml` on a password line: exit code 1, the line and column,
/// but never the password.
#[test]
fn a_broken_config_keeps_its_secrets() {
    let dir = AppDir::new(
        &format!("canyon_startup_broken_{}", std::process::id()),
        "[canyon_sql]\n\n[[canyon_sql.datasources]]\nname = 'a'\n\n[canyon_sql.datasources.auth]\npostgresql = { basic = { username = 'u', password = 'hunter2 } }\n",
    );
    let output = std::process::Command::new(APP)
        .current_dir(&dir.0)
        .env_remove("STARTUP_APP_MODE")
        .output()
        .expect("the app starts");
    let app = App(output);
    app.assert_failed(
        "Canyon couldn't start: failed to deserialize Canyon configuration: TOML parse error at line 7",
    );
    assert!(
        !app.stderr().contains("hunter2"),
        "stderr: {}",
        app.stderr()
    );
}

/// A number where `canyon.toml` wants a password string: exit code 1, but never the value.
/// The datasource uses a backend this build has. Canyon doesn't read the auth of a
/// backend that isn't enabled, so there the password would parse.
#[test]
fn a_numeric_password_is_not_printed() {
    let backend = if cfg!(feature = "postgres") {
        "postgresql"
    } else if cfg!(feature = "mysql") {
        "mysql"
    } else {
        "sqlserver"
    };
    let dir = AppDir::new(
        &format!("canyon_startup_numeric_{}", std::process::id()),
        &format!(
            "[canyon_sql]\n\n[[canyon_sql.datasources]]\nname = 'a'\n\n[canyon_sql.datasources.auth]\n{backend} = {{ basic = {{ username = 'u', password = 12345678 }} }}\n\n[canyon_sql.datasources.properties]\nhost = 'h'\ndb_name = 'd'\n"
        ),
    );
    let output = std::process::Command::new(APP)
        .current_dir(&dir.0)
        .env_remove("STARTUP_APP_MODE")
        .output()
        .expect("the app starts");
    let app = App(output);
    app.assert_failed("Canyon couldn't start: failed to deserialize Canyon configuration");
    assert!(
        !app.stderr().contains("12345678"),
        "stderr: {}",
        app.stderr()
    );
}

/// An app that is up to date starts without the migration lock: two of them start at once
/// while another session holds it. With work to do, the start waits for the lock (here it
/// gives up after 1 s), and applies once the lock is free.
async fn an_up_to_date_start_takes_no_lock(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_nolock", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(
                datasource,
                db.name(),
                "{ enabled = true, lock_timeout_secs = 1 }",
                None,
            ),
        );
        dir.run(APP, None).await.assert_ok("started");

        let (try_lock, unlock) = lock_for(db.db_type());
        let holder = db.conn().acquire().await?;
        let taken: i64 = holder
            .query_one_for(&try_lock.sql, &params(&try_lock))
            .await?;
        assert_eq!(taken, 1, "the test holds the lock");
        let (first, second) =
            canyon_sql::runtime::tokio::join!(dir.run(APP, None), dir.run(APP, None));
        first.assert_ok("started");
        second.assert_ok("started");

        db.conn()
            .query_rows("DROP TABLE startup_players", &[])
            .await?;
        let waited = dir.run(APP, None).await;
        waited.assert_failed(&format!("Another migration is running on `{datasource}`"));
        assert_eq!(tables(&read(db, &[]).await), ["startup_leagues"]);

        holder.query_rows(&unlock.sql, &params(&unlock)).await?;
        holder.release().await?;
        dir.run(APP, None).await.assert_ok("started");
        assert_eq!(
            tables(&read(db, &[]).await),
            ["startup_leagues", "startup_players"]
        );
        Ok(())
    })
    .await
}
per_backend!(an_up_to_date_start_takes_no_lock);

/// A guessed rename at startup. First `startup_clubs` migrates (`name`, `city`, `country`
/// and `founded` besides the key) and we add a row. Then `startup_app` runs, and its
/// `startup_leagues` has `name`: 1 of 4, a guess with `inferred_rename_threshold = 25`.
/// The startup never asks, it stops and points to `--canyon-interactive`. With
/// `allow_inferred_renames` it renames and says so. A threshold outside 1–100 is a config
/// error.
async fn a_guessed_rename_at_startup(datasource: &str) -> CanyonResult<()> {
    const CLUBS: &str = env!("CARGO_BIN_EXE_startup_clubs");
    TestDb::with(datasource, "startup_guess", async |db| {
        let toml = |migrations: &str| startup_toml(datasource, db.name(), migrations, None);
        let dir = AppDir::new(db.name(), &toml(ENABLED));
        dir.run(CLUBS, None).await.assert_ok("started");
        db.conn()
            .execute(
                "INSERT INTO startup_clubs (name, city, country, founded) \
                 VALUES ('kept', 'Oviedo', 'Spain', 1926)",
                &[],
            )
            .await?;

        // The default threshold (50 %, so 2 of 4) doesn't guess, so the guard for a lost struct asks
        let question = "table `startup_clubs` may have been renamed: `startup_leagues` could be its new name.\n     \
                        Run the app with `--canyon-interactive` to choose, or do it in two runs.";
        dir.run(APP, None).await.assert_failed(question);
        dir.write(&toml(
            "{ enabled = true, inferred_rename_threshold = 25 }",
        ));
        dir.run(APP, None).await.assert_failed(question);
        assert_eq!(tables(&read(db, &[]).await), ["startup_clubs"]);

        dir.write(&toml("{ enabled = true, inferred_rename_threshold = 0 }"));
        let app = dir.run(APP, None).await;
        assert_ne!(app.code(), Some(0), "stdout: {}", app.stdout());
        assert!(
            app.stderr()
                .contains("inferred_rename_threshold is a percent from 1 to 100, not 0"),
            "stderr: {}",
            app.stderr()
        );
        assert!(app.stdout().is_empty(), "the body ran: {}", app.stdout());
        assert_eq!(tables(&read(db, &[]).await), ["startup_clubs"]);

        // The guess applies, and the columns `startup_leagues` doesn't have are dropped
        dir.write(&toml(
            "{ enabled = true, inferred_rename_threshold = 25, allow_inferred_renames = true, \
             allow_destructive = true }",
        ));
        let app = dir.run(APP, None).await;
        app.assert_ok("started");
        assert!(
            app.stderr().contains(
                "info: rename `startup_clubs` → `startup_leagues` (inferred: 1 of 4 non-key \
                 columns match; `allow_inferred_renames` is enabled for this datasource)."
            ),
            "stderr: {}",
            app.stderr()
        );
        assert_eq!(
            tables(&read(db, &[]).await),
            ["startup_leagues", "startup_players"]
        );
        assert_eq!(
            rows(db, "SELECT 1 FROM startup_leagues WHERE name = 'kept'").await?,
            1,
            "renamed, the row is kept"
        );
        // The snapshot knows it now, so there's nothing to do and nothing to say
        let app = dir.run(APP, None).await;
        app.assert_ok("started");
        assert!(app.stderr().is_empty(), "stderr: {}", app.stderr());
        Ok(())
    })
    .await
}
per_backend!(a_guessed_rename_at_startup);
