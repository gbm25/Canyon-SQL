//! Throwaway databases for tests that change schemas.
//!
//! A [`TestDb`] lives on the server of one of the datasources in `tests/canyon.toml`.
//! Use [`TestDb::with`]: it drops the database at the end, also when the test fails.
//! It can't when the test is cancelled, see `with`.
//! Names are `canyon_test_<unix-secs>_<random>_<tag>`, so [`sweep_stale`] can find and
//! drop the ones a crashed run left behind.

use super::Backend;
use canyon_sql::connection::{DatabaseConnector, DatabaseType, DbConnection};
use canyon_sql::core::{Canyon, CanyonRows};
use canyon_sql::runtime::futures::FutureExt;
use canyon_sql::{CanyonError, CanyonResult};
use std::hash::{BuildHasher, RandomState};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Every database we make here starts with it.
pub const PREFIX: &str = "canyon_test_";

/// When it's set (for example `Latin1_General_CS_AS`), every SQL Server test database
/// gets that collation instead of the server's default. Then the whole suite runs on a
/// database that compares names exactly. The other backends ignore it.
pub const MSSQL_COLLATION_VAR: &str = "CANYON_TEST_MSSQL_COLLATION";
/// A test database older than this was left behind by a crashed run.
pub const STALE_AFTER_SECS: u64 = 60 * 60;

// PostgreSQL's limit for a name, the smallest of the three backends
const MAX_NAME_LEN: usize = 63;
const MAX_TAG_LEN: usize = 24;
// The longest name `db_name` makes: prefix, secs (10), `_`, 8 hex, `_`, tag
const MAX_DB_NAME_LEN: usize = PREFIX.len() + 10 + 1 + 8 + 1 + MAX_TAG_LEN;
/// The longest suffix [`TestDb::schema`] takes. On MySQL the schema is a database called
/// `<name>_<suffix>`, and it must fit the name limit too.
pub const MAX_SCHEMA_SUFFIX_LEN: usize = MAX_NAME_LEN - MAX_DB_NAME_LEN - 1;

/// `canyon_test_<created_at as 10 digits>_<suffix as 8 hex>_<tag>`.
/// The tag is lowercased, any character outside `[a-z0-9_-]` becomes `_`, it's cut to
/// 24 characters, and it's `db` when empty. That way [`created_at`] can always read the
/// name back. We allow `-` for the tests on database names with unusual characters.
pub fn db_name(tag: &str, created_at: u64, suffix: u32) -> String {
    let mut tag: String = tag
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '-' => c,
            _ => '_',
        })
        .take(MAX_TAG_LEN)
        .collect();
    if tag.is_empty() {
        tag.push_str("db");
    }
    let mut name = format!("{PREFIX}{created_at:010}_{suffix:08x}_{tag}");
    name.truncate(MAX_NAME_LEN);
    name
}

/// The creation time in a name made by [`db_name`]. `None` if the name has any other shape.
pub fn created_at(name: &str) -> Option<u64> {
    let mut parts = name.strip_prefix(PREFIX)?.splitn(3, '_');
    let secs = parts
        .next()
        .filter(|s| s.len() == 10 && s.bytes().all(|b| b.is_ascii_digit()))?;
    parts
        .next()
        .filter(|h| h.len() == 8 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    parts.next().filter(|tag| !tag.is_empty())?;
    secs.parse().ok()
}

/// `true` if [`db_name`] made `name` more than [`STALE_AFTER_SECS`] before `now`.
pub fn is_stale(name: &str, now: u64) -> bool {
    created_at(name).is_some_and(|t| now.saturating_sub(t) > STALE_AFTER_SECS)
}

/// `true` if `name` starts with [`PREFIX`], is at most 63 bytes and only has `[a-z0-9_-]`.
/// We only write names like this into SQL here.
pub fn is_safe_name(name: &str) -> bool {
    name.starts_with(PREFIX) && name.len() <= MAX_NAME_LEN && name.bytes().all(is_name_byte)
}

/// `true` if `suffix` is 1 to [`MAX_SCHEMA_SUFFIX_LEN`] characters of `[a-z0-9_]`.
/// These are the suffixes [`TestDb::schema`] takes.
pub fn is_valid_schema_suffix(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix.len() <= MAX_SCHEMA_SUFFIX_LEN
        && suffix.bytes().all(|b| b != b'-' && is_name_byte(b))
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

pub(crate) fn random_suffix() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    RandomState::new().hash_one((n, SystemTime::now())) as u32
}

/// A database created for one test, on the server of `datasource`.
///
/// ```ignore
/// TestDb::with(datasource, "add_column", async |db| {
///     db.conn().execute("CREATE TABLE t (c INT)", &[]).await?;
///     Ok(())
/// })
/// .await
/// ```
pub struct TestDb {
    name: String,
    datasource: String,
    db_type: DatabaseType,
    conn: DatabaseConnector,
}

impl TestDb {
    /// Runs `body` on a new database and drops the database afterwards, also when `body`
    /// returns an error or panics. If both `body` and the cleanup fail, we return the error
    /// of `body` and only print the cleanup one.
    ///
    /// If this future is dropped before it ends (a timeout or a `select!` around it), the
    /// cleanup doesn't run and the database waits for [`sweep_stale`]. Put timeouts inside
    /// `body` instead.
    pub async fn with<T>(
        datasource: &str,
        tag: &str,
        body: impl AsyncFnOnce(&TestDb) -> CanyonResult<T>,
    ) -> CanyonResult<T> {
        Self::run_in(TestDb::new(datasource, tag).await?, body).await
    }

    /// [`TestDb::with`] on a database with `collation`, for example `Latin1_General_CS_AS`.
    /// Only SQL Server uses it, the other backends ignore it. It wins over
    /// [`MSSQL_COLLATION_VAR`].
    #[cfg_attr(not(all(feature = "migrations", feature = "mssql")), allow(dead_code))]
    pub async fn with_collation<T>(
        datasource: &str,
        tag: &str,
        collation: &str,
        body: impl AsyncFnOnce(&TestDb) -> CanyonResult<T>,
    ) -> CanyonResult<T> {
        Self::run_in(
            TestDb::create(datasource, tag, Some(collation)).await?,
            body,
        )
        .await
    }

    async fn run_in<T>(
        db: TestDb,
        body: impl AsyncFnOnce(&TestDb) -> CanyonResult<T>,
    ) -> CanyonResult<T> {
        let datasource = db.datasource.clone();
        let outcome = AssertUnwindSafe(body(&db)).catch_unwind().await;
        let cleaned = db.cleanup().await;
        if let (Err(error), false) = (&cleaned, matches!(outcome, Ok(Ok(_)))) {
            eprintln!("dropping test database on `{datasource}` failed: {error}");
        }
        match outcome {
            Ok(result) => {
                let value = result?;
                cleaned?;
                Ok(value)
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Creates an empty database on the datasource's server and connects to it. First it
    /// drops the stale leftovers. Prefer [`TestDb::with`]: after `new`, a failing test
    /// leaves the database behind until [`sweep_stale`] finds it. On SQL Server it uses
    /// the collation in [`MSSQL_COLLATION_VAR`], if it's set.
    pub async fn new(datasource: &str, tag: &str) -> CanyonResult<Self> {
        let collation = std::env::var(MSSQL_COLLATION_VAR).ok();
        Self::create(
            datasource,
            tag,
            collation.as_deref().filter(|c| !c.is_empty()),
        )
        .await
    }

    async fn create(datasource: &str, tag: &str, collation: Option<&str>) -> CanyonResult<Self> {
        // Only housekeeping, so a failed sweep doesn't fail the test
        if let Err(error) = sweep_stale(datasource).await {
            eprintln!("sweeping stale test databases on `{datasource}` failed: {error}");
        }

        let canyon = Canyon::instance()?;
        let db_type = canyon.get_connection(datasource)?.get_db_type();
        let mut config = canyon
            .find_datasource_by_name_or_default(datasource)?
            .clone();
        let name = db_name(tag, now_secs(), random_suffix());
        config.properties.db_name = name.clone();
        create_database_with(datasource, &name, collation).await?;

        // The pools only connect when they're used, so `SELECT 1` checks we can reach the database
        let connected = async {
            let conn = DatabaseConnector::new(&config).await?;
            conn.query_rows("SELECT 1", &[]).await?;
            Ok::<_, CanyonError>(conn)
        }
        .await;
        let conn = match connected {
            Ok(conn) => conn,
            Err(error) => {
                // We return the connection error. The drop is only a try
                if let Err(drop_error) = drop_database(datasource, &name).await {
                    eprintln!("dropping `{name}` on `{datasource}` failed: {drop_error}");
                }
                return Err(error);
            }
        };

        Ok(Self {
            name,
            datasource: datasource.to_owned(),
            db_type,
            conn,
        })
    }

    /// A connection pool to this test's database.
    pub fn conn(&self) -> &DatabaseConnector {
        &self.conn
    }

    /// This test's database name, `canyon_test_…`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A connection pool to this test's database as another login, one the test made.
    #[cfg_attr(not(feature = "migrations"), allow(dead_code))]
    pub async fn connect_as(&self, user: &str, password: &str) -> CanyonResult<DatabaseConnector> {
        use canyon_core::connection::datasources::*;
        let canyon = Canyon::instance()?;
        let mut config = canyon
            .find_datasource_by_name_or_default(&self.datasource)?
            .clone();
        config.properties.db_name = self.name.clone();
        let (username, password) = (user.to_owned(), password.to_owned());
        config.auth = match self.db_type {
            #[cfg(feature = "postgres")]
            DatabaseType::PostgreSql => Auth::Postgres(PostgresAuth::Basic { username, password }),
            #[cfg(feature = "mssql")]
            DatabaseType::SqlServer => Auth::SqlServer(SqlServerAuth::Basic { username, password }),
            #[cfg(feature = "mysql")]
            DatabaseType::MySQL => Auth::MySQL(MySQLAuth::Basic { username, password }),
        };
        let conn = DatabaseConnector::new(&config).await?;
        conn.query_rows("SELECT 1", &[]).await?;
        Ok(conn)
    }

    /// The backend of the datasource this database lives on.
    pub fn db_type(&self) -> DatabaseType {
        self.db_type
    }

    #[cfg_attr(not(feature = "migrations"), allow(dead_code))]
    pub fn backend(&self) -> Backend {
        Backend::of(self.db_type)
    }

    /// The name of a second schema for this test. On MySQL a schema is a database, so the
    /// name starts with this database's name, and `cleanup` drops it too.
    ///
    /// # Panics
    /// If `suffix` isn't 1 to [`MAX_SCHEMA_SUFFIX_LEN`] characters of `[a-z0-9_]`.
    /// We check it on every backend, so a bad suffix fails everywhere, not only on MySQL
    /// where it would leave a database behind.
    pub fn schema(&self, suffix: &str) -> String {
        assert!(
            is_valid_schema_suffix(suffix),
            "schema suffix must be 1 to {MAX_SCHEMA_SUFFIX_LEN} characters of [a-z0-9_]: {suffix}"
        );
        match self.backend() {
            Backend::Mysql => format!("{}_{suffix}", self.name),
            _ => suffix.to_owned(),
        }
    }

    /// Closes the connection pool and drops the database. On MySQL it also drops the
    /// databases [`TestDb::schema`] named. The test database is dropped even if one of
    /// those fails.
    pub async fn cleanup(self) -> CanyonResult<()> {
        let Self {
            name,
            datasource,
            db_type,
            conn,
        } = self;
        drop(conn);
        let companions = drop_companions(&datasource, &name, db_type).await;
        let main = drop_database(&datasource, &name).await;
        companions.and(main)
    }
}

/// Runs `body` on a new database ([`TestDb::with`]), for entities whose `schema` is fixed
/// at compile time. On MySQL `schema` is a database of its own on the server, outside the
/// test database. We drop it before and after `body`, also when `body` panics. If both
/// fail, we return the error of `body`.
/// Tests that use the same `schema` must take their own lock around the call.
///
/// # Panics
/// If `schema` doesn't pass [`is_safe_name`] (MySQL only).
#[cfg(feature = "migrations")]
pub async fn with_fixed_schema<T>(
    datasource: &str,
    tag: &str,
    schema: &str,
    body: impl AsyncFnOnce(&TestDb) -> CanyonResult<T>,
) -> CanyonResult<T> {
    TestDb::with(datasource, tag, async |db| {
        let mysql = db.backend() == Backend::Mysql;
        if mysql {
            drop_database(datasource, schema).await?;
        }
        let outcome = AssertUnwindSafe(body(db)).catch_unwind().await;
        let cleaned = match mysql {
            true => drop_database(datasource, schema).await,
            false => Ok(()),
        };
        if let (Err(error), false) = (&cleaned, matches!(outcome, Ok(Ok(_)))) {
            eprintln!("dropping `{schema}` on `{datasource}` failed: {error}");
        }
        match outcome {
            Ok(result) => {
                let value = result?;
                cleaned.map(|()| value)
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
    .await
}

// On MySQL `TestDb::schema` names databases `<name>_<suffix>`. On the other backends the
// schemas are inside the test database and go away with it
#[cfg_attr(not(feature = "mysql"), allow(unused_variables))]
async fn drop_companions(datasource: &str, name: &str, db_type: DatabaseType) -> CanyonResult<()> {
    #[cfg(feature = "mysql")]
    if matches!(db_type, DatabaseType::MySQL) {
        let prefix = format!("{name}_");
        for companion in list_test_databases(datasource)
            .await?
            .into_iter()
            .filter(|n| n.starts_with(&prefix))
        {
            drop_database(datasource, &companion).await?;
        }
    }
    Ok(())
}

/// Names of every `canyon_test_*` database on the datasource's server.
pub async fn list_test_databases(datasource: &str) -> CanyonResult<Vec<String>> {
    let admin = Canyon::instance()?.get_connection(datasource)?;
    // `_` is a wildcard in LIKE, so the pattern can match other names. `is_safe_name` filters them out
    let pattern = format!("{PREFIX}%");
    let rows = admin
        .query_rows(list_sql(admin.get_db_type()), &[&pattern])
        .await?;
    Ok(names_from(rows)
        .into_iter()
        .filter(|name| is_safe_name(name))
        .collect())
}

/// Creates the database `name` on the datasource's server.
///
/// # Panics
/// If `name` doesn't pass [`is_safe_name`].
pub async fn create_database(datasource: &str, name: &str) -> CanyonResult<()> {
    create_database_with(datasource, name, None).await
}

/// [`create_database`] with `collation` on SQL Server (ignored on the other backends).
///
/// # Panics
/// If `name` doesn't pass [`is_safe_name`], or `collation` has more than `[A-Za-z0-9_]`.
pub async fn create_database_with(
    datasource: &str,
    name: &str,
    collation: Option<&str>,
) -> CanyonResult<()> {
    let admin = Canyon::instance()?.get_connection(datasource)?;
    admin
        .execute(&create_sql(admin.get_db_type(), name, collation), &[])
        .await
        .map(|_| ())
}

/// Drops the database `name` from the datasource's server, closing its connections first.
///
/// # Panics
/// If `name` doesn't pass [`is_safe_name`].
pub async fn drop_database(datasource: &str, name: &str) -> CanyonResult<()> {
    let admin = Canyon::instance()?.get_connection(datasource)?;
    admin
        .execute(&drop_sql(admin.get_db_type(), name), &[])
        .await
        .map(|_| ())
}

// A database name can't be a bound parameter, so we only accept names made by `db_name`
fn create_sql(db_type: DatabaseType, name: &str, collation: Option<&str>) -> String {
    assert!(is_safe_name(name), "not a test database name: {name}");
    match Backend::of(db_type) {
        Backend::Pg => format!("CREATE DATABASE \"{name}\""),
        Backend::Mssql => match collation {
            Some(c) => {
                let valid = c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                assert!(valid && !c.is_empty(), "not a collation name: {c}");
                format!("CREATE DATABASE [{name}] COLLATE {c}")
            }
            None => format!("CREATE DATABASE [{name}]"),
        },
        Backend::Mysql => format!("CREATE DATABASE `{name}`"),
    }
}

fn drop_sql(db_type: DatabaseType, name: &str) -> String {
    assert!(is_safe_name(name), "not a test database name: {name}");
    match Backend::of(db_type) {
        Backend::Pg => format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
        // Two sessions dropping the same database kill each other (`ROLLBACK IMMEDIATE`).
        // So the drop takes a lock named after the database, and the session that waited
        // finds it already gone.
        // An applock belongs to the current database. This works because every drop runs
        // from the datasource's database (`master` in `tests/canyon.toml`)
        Backend::Mssql => format!(
            "DECLARE @locked INT; \
             EXEC @locked = sp_getapplock @Resource = N'{name}', @LockMode = 'Exclusive', \
             @LockOwner = 'Session', @LockTimeout = 60000; \
             IF @locked < 0 BEGIN DECLARE @msg NVARCHAR(200) = \
             CONCAT(N'sp_getapplock returned ', @locked, N' for {name}'); \
             THROW 50000, @msg, 1; END; \
             BEGIN TRY IF DB_ID(N'{name}') IS NOT NULL BEGIN \
             ALTER DATABASE [{name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
             DROP DATABASE [{name}]; END END TRY \
             BEGIN CATCH EXEC sp_releaseapplock @Resource = N'{name}', @LockOwner = 'Session'; \
             THROW; END CATCH; \
             EXEC sp_releaseapplock @Resource = N'{name}', @LockOwner = 'Session';"
        ),
        Backend::Mysql => format!("DROP DATABASE IF EXISTS `{name}`"),
    }
}

fn list_sql(db_type: DatabaseType) -> &'static str {
    match Backend::of(db_type) {
        Backend::Pg => "SELECT datname FROM pg_database WHERE datname LIKE $1",
        Backend::Mssql => "SELECT name FROM sys.databases WHERE name LIKE @P1",
        Backend::Mysql => {
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME LIKE ?"
        }
    }
}

fn names_from(rows: CanyonRows) -> Vec<String> {
    match rows {
        #[cfg(feature = "postgres")]
        CanyonRows::Postgres(rows) => rows.iter().map(|row| row.get::<usize, String>(0)).collect(),
        #[cfg(feature = "mssql")]
        CanyonRows::Tiberius(rows) => rows
            .iter()
            .filter_map(|row| row.get::<&str, usize>(0).map(str::to_owned))
            .collect(),
        #[cfg(feature = "mysql")]
        CanyonRows::MySQL(rows) => rows
            .iter()
            .filter_map(|row| row.get::<String, usize>(0))
            .collect(),
    }
}

/// Drops the `canyon_test_*` databases older than [`STALE_AFTER_SECS`], then the test
/// logins older than that, and returns how many it dropped. A cancelled test leaves its
/// login behind, see [`list_test_logins`]. A drop that fails is printed and skipped, the
/// next sweep tries again.
pub async fn sweep_stale(datasource: &str) -> CanyonResult<usize> {
    let now = now_secs();
    let mut dropped = 0;
    for name in list_test_databases(datasource).await? {
        if is_stale(&name, now) {
            match drop_database(datasource, &name).await {
                Ok(()) => dropped += 1,
                Err(error) => {
                    eprintln!("dropping stale `{name}` on `{datasource}` failed: {error}")
                }
            }
        }
    }
    // Logins go after the databases, because PostgreSQL can't drop a role that still owns objects
    for (name, created) in list_test_logins(datasource).await? {
        if now.saturating_sub(created) > STALE_AFTER_SECS {
            match drop_login(datasource, &name).await {
                Ok(()) => dropped += 1,
                Err(error) => {
                    eprintln!("dropping stale login `{name}` on `{datasource}` failed: {error}")
                }
            }
        }
    }
    Ok(dropped)
}

/// `true` for the MySQL user names the tests make: `cna_` and 8 lowercase hex digits.
/// A MySQL user name takes 32 characters at most, so a test database's name doesn't fit.
pub fn is_mysql_test_user(name: &str) -> bool {
    name.strip_prefix("cna_").is_some_and(|hex| {
        hex.len() == 8
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The logins the tests made on the datasource's server, with their creation time in unix
/// seconds.
/// - PostgreSQL roles and SQL Server logins are named like a test database, so the time
///   comes from the name.
/// - MySQL users are `'cna_<hex>'@'%'`. The time is when their password was set, by the
///   server's clock.
pub async fn list_test_logins(datasource: &str) -> CanyonResult<Vec<(String, u64)>> {
    let admin = Canyon::instance()?.get_connection(datasource)?;
    let db_type = admin.get_db_type();
    #[cfg(feature = "mysql")]
    if matches!(db_type, DatabaseType::MySQL) {
        let rows = admin
            .query_rows(
                "SELECT User, CAST(UNIX_TIMESTAMP(password_last_changed) AS SIGNED) \
                 FROM mysql.user WHERE Host = '%' AND User LIKE 'cna%'",
                &[],
            )
            .await?;
        #[allow(unreachable_patterns)]
        let rows = match rows {
            CanyonRows::MySQL(rows) => rows,
            _ => return Ok(Vec::new()),
        };
        return Ok(rows
            .iter()
            .filter_map(|row| {
                let name: String = row.get(0)?;
                let created: Option<i64> = row.get(1)?;
                Some((name, created.map_or(0, |t| t.max(0) as u64)))
            })
            .filter(|(name, _)| is_mysql_test_user(name))
            .collect());
    }
    #[cfg(any(feature = "postgres", feature = "mssql"))]
    {
        let sql = match db_type {
            #[cfg(feature = "postgres")]
            DatabaseType::PostgreSql => "SELECT rolname::text FROM pg_roles WHERE rolname LIKE $1",
            #[cfg(feature = "mssql")]
            DatabaseType::SqlServer => {
                "SELECT name FROM sys.server_principals WHERE type = 'S' AND name LIKE @P1"
            }
            #[allow(unreachable_patterns)]
            _ => return Ok(Vec::new()),
        };
        let pattern = format!("{PREFIX}%");
        let rows = admin.query_rows(sql, &[&pattern]).await?;
        Ok(names_from(rows)
            .into_iter()
            .filter(|name| is_safe_name(name))
            .filter_map(|name| created_at(&name).map(|t| (name, t)))
            .collect())
    }
    #[cfg(not(any(feature = "postgres", feature = "mssql")))]
    {
        let _ = db_type;
        Ok(Vec::new())
    }
}

/// Drops a login [`list_test_logins`] lists.
///
/// # Panics
/// If `name` isn't a test login's name.
pub async fn drop_login(datasource: &str, name: &str) -> CanyonResult<()> {
    let admin = Canyon::instance()?.get_connection(datasource)?;
    let sql = match Backend::of(admin.get_db_type()) {
        Backend::Pg => {
            assert!(is_safe_name(name), "not a test login: {name}");
            format!("DROP ROLE IF EXISTS \"{name}\"")
        }
        Backend::Mssql => {
            assert!(is_safe_name(name), "not a test login: {name}");
            format!("IF SUSER_ID(N'{name}') IS NOT NULL DROP LOGIN [{name}]")
        }
        Backend::Mysql => {
            assert!(is_mysql_test_user(name), "not a test login: {name}");
            format!("DROP USER IF EXISTS '{name}'@'%'")
        }
    };
    admin.execute(&sql, &[]).await.map(|_| ())
}
