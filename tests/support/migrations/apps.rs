//! The apps in `tests/fixtures/` with `#[canyon_sql::main]`, each run from a temp dir
//! (outside the repo) whose `canyon.toml` points at one throwaway database.

use super::read;
use crate::support::test_db::TestDb;
use canyon_sql::runtime::tokio::{process::Command, time::timeout};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

pub(crate) const APP: &str = env!("CARGO_BIN_EXE_startup_app");

pub(crate) const EMPTY: &str = env!("CARGO_BIN_EXE_startup_empty");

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
pub(crate) struct AppDir(pub(crate) PathBuf);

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

pub(crate) struct App(pub(crate) Output);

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
    pub(crate) fn assert_failed(&self, message: &str) {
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
