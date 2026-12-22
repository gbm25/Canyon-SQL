//! `#[canyon_sql::main]` migrates at startup: the apps in `tests/fixtures/`, each run from
//! a temp dir (outside the repo) whose `canyon.toml` points at one throwaway database.

use super::introspection::read;
use super::runner::{id, lock_for, params, q, rows};
use crate::support::test_db::TestDb;
use crate::support::{is_mysql, per_backend};
use canyon_migrations::model::ForeignKey;
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseType, DbConnection};
use canyon_sql::runtime::tokio::{process::Command, time::timeout};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

pub(crate) const APP: &str = env!("CARGO_BIN_EXE_startup_app");
pub(crate) const EMPTY: &str = env!("CARGO_BIN_EXE_startup_empty");
const DUPLICATE: &str = env!("CARGO_BIN_EXE_startup_duplicate");
const TRACED: &str = env!("CARGO_BIN_EXE_startup_traced");
const HISTORY: &str = "canyon_migration_history";
pub(crate) const ENABLED: &str = "'enabled'";
pub(crate) const NOT_AT_STARTUP: &str = "{ enabled = true, at_startup = false }";

/// The `[[canyon_sql.datasources]]` block of `datasource` in `tests/canyon.toml` (the
/// file `test.sh` points at the local servers), without its header.
pub(crate) fn datasource_block(datasource: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("canyon.toml");
    let config = std::fs::read_to_string(&path).expect("tests/canyon.toml is readable");
    let name = format!("name = '{datasource}'");
    (config.split("[[canyon_sql.datasources]]"))
        .find(|block| block.lines().any(|l| l.trim() == name))
        .unwrap_or_else(|| panic!("`{datasource}` isn't in tests/canyon.toml"))
        .to_owned()
}

/// A config with `datasource` pointed at `db_name` and the given `migrations` value;
/// `port` replaces the host and port with `127.0.0.1:port`.
pub(crate) fn startup_toml(
    datasource: &str,
    db_name: &str,
    migrations: &str,
    port: Option<u16>,
) -> String {
    let mut out = String::from("[canyon_sql]\n\n[[canyon_sql.datasources]]");
    for line in datasource_block(datasource).lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        match (key, port) {
            ("db_name", _) => {
                out.push_str(&format!(
                    "\ndb_name = '{db_name}'\nmigrations = {migrations}"
                ));
            }
            ("host", Some(_)) => out.push_str("\nhost = '127.0.0.1'"),
            ("port", Some(port)) => out.push_str(&format!("\nport = {port}")),
            _ => {
                out.push('\n');
                out.push_str(line);
            }
        }
    }
    out
}

/// A temp dir with a `canyon.toml`, removed on drop.
pub(crate) struct AppDir(PathBuf);

impl AppDir {
    pub(crate) fn new(name: &str, toml: &str) -> Self {
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).expect("the temp dir can be created");
        let dir = Self(dir);
        dir.write(toml);
        dir
    }

    pub(crate) fn write(&self, toml: &str) {
        std::fs::write(self.0.join("canyon.toml"), toml).expect("canyon.toml can be written");
    }

    /// Runs `bin` here, with `STARTUP_APP_MODE` set to `mode`.
    pub(crate) async fn run(&self, bin: &str, mode: Option<&str>) -> App {
        let mut command = Command::new(bin);
        match mode {
            Some(mode) => command.env("STARTUP_APP_MODE", mode),
            None => command.env_remove("STARTUP_APP_MODE"),
        };
        self.output(command).await
    }

    /// Runs `bin` here with `args`.
    pub(crate) async fn run_args(&self, bin: &str, args: &[&str]) -> App {
        let mut command = Command::new(bin);
        command.args(args);
        self.output(command).await
    }

    /// Runs `bin` here with `args`, writing `input` to its stdin and then closing it.
    pub(crate) async fn run_with_input(&self, bin: &str, args: &[&str], input: &str) -> App {
        use canyon_sql::runtime::tokio::io::AsyncWriteExt;
        use std::process::Stdio;
        let mut command = Command::new(bin);
        command
            .args(args)
            .current_dir(&self.0)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("the app starts");
        let mut stdin = child.stdin.take().expect("a piped stdin");
        // An app that stopped before reading closes the pipe: its output tells why
        let _ = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
        let output = timeout(Duration::from_secs(120), child.wait_with_output())
            .await
            .expect("the app ends within 2 minutes")
            .expect("the app runs");
        App(output)
    }

    async fn output(&self, mut command: Command) -> App {
        // tokio's `output` inherits stdin: no app may wait on the test's input
        command
            .current_dir(&self.0)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null());
        let output = timeout(Duration::from_secs(120), command.output())
            .await
            .expect("the app ends within 2 minutes")
            .expect("the app starts");
        App(output)
    }
}

impl Drop for AppDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct App(Output);

impl App {
    pub(crate) fn code(&self) -> Option<i32> {
        self.0.status.code()
    }

    pub(crate) fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.0.stdout).into_owned()
    }

    pub(crate) fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.0.stderr).into_owned()
    }

    pub(crate) fn assert_ok(&self, stdout: &str) {
        assert_eq!(self.code(), Some(0), "stderr: {}", self.stderr());
        assert_eq!(self.stdout().trim(), stdout, "stderr: {}", self.stderr());
    }

    /// Exit code 1, `message` on stderr, no panic, the body never ran.
    fn assert_failed(&self, message: &str) {
        let stderr = self.stderr();
        assert_eq!(self.code(), Some(1), "stderr: {stderr}");
        assert!(stderr.contains(message), "stderr: {stderr}");
        assert!(!stderr.contains("panicked"), "stderr: {stderr}");
        assert!(self.stdout().is_empty(), "stdout: {}", self.stdout());
    }
}

/// Nothing at all in the database, not even Canyon's tables.
pub(crate) async fn assert_untouched(db: &TestDb) {
    let catalog = read(db, &[]).await;
    assert!(catalog.model.tables.is_empty(), "{:?}", catalog.model);
    assert!(
        catalog.canyon_tables.is_empty(),
        "{:?}",
        catalog.canyon_tables
    );
}

pub(crate) fn tables(catalog: &canyon_migrations::introspect::Catalog) -> Vec<String> {
    (catalog.model.tables.keys())
        .map(|t| t.to_string())
        .collect()
}

/// Steps 1 to 3: the first run creates both tables and the typed FK, the second is a
/// no-op, and with `at_startup = false` nothing is read or written.
pub(crate) async fn migrates_once_at_startup(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        // No `tracing` subscriber at startup: the summary goes to stderr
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
per_backend!(migrates_once_at_startup, super::migrates_once_at_startup);

/// With a `tracing` subscriber set before the startup, the summary is a `tracing` event
/// only: it shows once, on every run, never also on stderr on its own.
pub(crate) async fn startup_report_goes_through_tracing(datasource: &str) -> CanyonResult<()> {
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
per_backend!(
    startup_report_goes_through_tracing,
    super::startup_report_goes_through_tracing
);

/// Without a transaction (MySQL) the plan's warnings are shown before the first
/// statement, and the summary after the run doesn't repeat them. Elsewhere they're in
/// the summary.
pub(crate) async fn startup_warnings_before_a_mysql_run(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "startup_warn", async |db| {
        let dir = AppDir::new(
            db.name(),
            &startup_toml(datasource, db.name(), ENABLED, None),
        );
        dir.run(APP, None).await.assert_ok("started");
        // `name` narrower than its field (a warning), the foreign key gone (one statement)
        let (narrow, drop_fk) = match db.db_type() {
            #[cfg(feature = "mysql")]
            DatabaseType::MySQL => (
                "ALTER TABLE startup_leagues MODIFY COLUMN name varchar(100) NOT NULL",
                "ALTER TABLE startup_players DROP FOREIGN KEY startup_players_league_fkey",
            ),
            #[cfg(feature = "postgres")]
            DatabaseType::PostgreSql => (
                "ALTER TABLE startup_leagues ALTER COLUMN name TYPE varchar(100)",
                "ALTER TABLE startup_players DROP CONSTRAINT startup_players_league_fkey",
            ),
            #[cfg(feature = "mssql")]
            DatabaseType::SqlServer => (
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
        if is_mysql(db.db_type()) {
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
per_backend!(
    startup_warnings_before_a_mysql_run,
    super::startup_warnings_before_a_mysql_run
);

/// `at_startup = false` and `migrations = 'disabled'` leave a new database untouched.
pub(crate) async fn not_at_startup_touches_nothing(datasource: &str) -> CanyonResult<()> {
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
per_backend!(
    not_at_startup_touches_nothing,
    super::not_at_startup_touches_nothing
);

/// `run()` in the body, after a startup that didn't migrate, uses the set stored at
/// startup: the app's own entities.
pub(crate) async fn run_uses_the_set_stored_at_startup(datasource: &str) -> CanyonResult<()> {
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
per_backend!(
    run_uses_the_set_stored_at_startup,
    super::run_uses_the_set_stored_at_startup
);

/// `run_with` migrates exactly its lists; an own entity left out is warned about, by path,
/// through `tracing` when a subscriber is set, else on stderr.
pub(crate) async fn run_with_warns_about_unlisted_entities(datasource: &str) -> CanyonResult<()> {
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
per_backend!(
    run_with_warns_about_unlisted_entities,
    super::run_with_warns_about_unlisted_entities
);

/// An app without entities stops at startup with `NoEntities`, before reading anything.
pub(crate) async fn no_entities_stops_startup(datasource: &str) -> CanyonResult<()> {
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
per_backend!(no_entities_stops_startup, super::no_entities_stops_startup);

/// Two entities on one table stop startup with `InvalidEntities`, before reading anything.
pub(crate) async fn invalid_entities_stop_startup(datasource: &str) -> CanyonResult<()> {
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
per_backend!(
    invalid_entities_stop_startup,
    super::invalid_entities_stop_startup
);

/// A port nobody listens on: exit code 1 and a readable message, no panic.
pub(crate) async fn a_closed_port_exits_with_a_message(datasource: &str) -> CanyonResult<()> {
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
    // PostgreSQL and SQL Server connect when Canyon starts, MySQL when the migrations do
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
per_backend!(
    a_closed_port_exits_with_a_message,
    super::a_closed_port_exits_with_a_message
);

/// A `canyon.toml` syntax error on a password line: exit code 1, the line and column,
/// never the password.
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

/// A number where `canyon.toml` wants a string password: exit code 1, never the value.
#[test]
fn a_numeric_password_is_not_printed() {
    let dir = AppDir::new(
        &format!("canyon_startup_numeric_{}", std::process::id()),
        "[canyon_sql]\n\n[[canyon_sql.datasources]]\nname = 'a'\n\n[canyon_sql.datasources.auth]\npostgresql = { basic = { username = 'u', password = 12345678 } }\n\n[canyon_sql.datasources.properties]\nhost = 'h'\ndb_name = 'd'\n",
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

/// An app that is up to date starts without the migration lock: two at once start while
/// another session holds it. With work to do, the start waits for the lock (and here
/// gives up after 1 s), then applies once the lock is free.
pub(crate) async fn an_up_to_date_start_takes_no_lock(datasource: &str) -> CanyonResult<()> {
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
per_backend!(
    an_up_to_date_start_takes_no_lock,
    super::an_up_to_date_start_takes_no_lock
);

/// A guessed rename at startup: `startup_clubs` (`name`, `city`, `country`, `founded` besides the key) migrated
/// with a row, then `startup_app`, whose `startup_leagues` has `name`: 1 of 4, a guess at
/// `inferred_rename_threshold = 25`. Startup never asks: it stops and points at
/// `--canyon-interactive`. With `allow_inferred_renames` it renames and says so. A
/// threshold out of 1–100 is a config error.
pub(crate) async fn a_guessed_rename_at_startup(datasource: &str) -> CanyonResult<()> {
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

        // the default threshold (50 → 2 of 4) doesn't guess; the lost-struct guard asks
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

        // the guess applies; the columns `startup_leagues` doesn't have are dropped
        dir.write(&toml(
            "{ enabled = true, inferred_rename_threshold = 25, allow_inferred_renames = true, \
             allow_destructive = true }",
        ));
        let app = dir.run(APP, None).await;
        app.assert_ok("started");
        assert!(
            app.stderr().contains(
                "info: table `startup_clubs` becomes `startup_leagues`, a guess from the columns \
                 they share (1 of 4 besides the key; `allow_inferred_renames = true`)."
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
        // the snapshot knows it now: nothing to do, nothing said
        let app = dir.run(APP, None).await;
        app.assert_ok("started");
        assert!(app.stderr().is_empty(), "stderr: {}", app.stderr());
        Ok(())
    })
    .await
}
per_backend!(
    a_guessed_rename_at_startup,
    super::a_guessed_rename_at_startup
);
