//! Helpers shared by the integration tests.
//!
//! How to register a DB test. Each test is called `<name>::<backend>`, so
//! `cargo test <name>` runs it on every backend and `cargo test ::mysql` runs only the
//! MySQL ones.
//! - `db_test!(name, async |db| { … })`: runs on every backend, in its own database.
//! - `db_test_on!(name, mysql, async |db| { … })`: runs on one backend, in its own database.
//! - `per_backend!(name)` and `on_backend!(name, mysql)`: run `async fn name(datasource: &str)`
//!   on every backend or on one. Use them when the test sets up its databases itself,
//!   for example two databases, `with_fixed_schema`, its own connection or a tag it checks.

/// One test per enabled backend, called `<name>::<backend>`. Each one calls
/// `name(datasource)`, an `async fn(&str) -> CanyonResult<()>` written next to the macro.
macro_rules! per_backend {
    ($name:ident) => {
        mod $name {
            crate::support::on_backend!(@test postgres, super::$name);
            crate::support::on_backend!(@test mssql, super::$name);
            crate::support::on_backend!(@test mysql, super::$name);
        }
    };
}
// With this, modules declared before `support` can call it as `crate::support::per_backend!`
#[allow(unused_imports)]
pub(crate) use per_backend;

/// One test on one backend (`postgres`, `mssql` or `mysql`), called `<name>::<backend>`.
/// It calls `name(datasource)`. Put the backend's `#[cfg(feature = ...)]` on `name`.
macro_rules! on_backend {
    ($name:ident, $backend:ident) => {
        mod $name {
            crate::support::on_backend!(@test $backend, super::$name);
        }
    };
    (@test postgres, $body:path) => {
        #[cfg(feature = "postgres")]
        #[canyon_sql::macros::canyon_tokio_test]
        fn postgres() {
            $body(crate::constants::PSQL_DS).await?;
        }
    };
    (@test mssql, $body:path) => {
        #[cfg(feature = "mssql")]
        #[canyon_sql::macros::canyon_tokio_test]
        fn mssql() {
            $body(crate::constants::SQL_SERVER_DS).await?;
        }
    };
    (@test mysql, $body:path) => {
        #[cfg(feature = "mysql")]
        #[canyon_sql::macros::canyon_tokio_test]
        fn mysql() {
            $body(crate::constants::MYSQL_DS).await?;
        }
    };
}
#[allow(unused_imports)]
pub(crate) use on_backend;

/// One test per backend. Each runs `$body(&TestDb)` in its own database (`TestDb::with`).
/// `$name` is the test's name and also the tag of its test database.
macro_rules! db_test {
    ($name:ident, $body:expr) => {
        async fn $name(datasource: &str) -> canyon_sql::CanyonResult<()> {
            crate::support::test_db::TestDb::with(datasource, stringify!($name), $body).await
        }
        crate::support::per_backend!($name);
    };
}
#[allow(unused_imports)]
pub(crate) use db_test;

/// One test on one backend (`postgres`, `mssql` or `mysql`). It runs `$body(&TestDb)` in
/// its own database. `$name` is the test's name and also the tag of its test database.
#[allow(unused_macros)]
macro_rules! db_test_on {
    ($name:ident, postgres, $body:expr) => {
        crate::support::db_test_on!(@fn $name, "postgres", $body);
        crate::support::on_backend!($name, postgres);
    };
    ($name:ident, mssql, $body:expr) => {
        crate::support::db_test_on!(@fn $name, "mssql", $body);
        crate::support::on_backend!($name, mssql);
    };
    ($name:ident, mysql, $body:expr) => {
        crate::support::db_test_on!(@fn $name, "mysql", $body);
        crate::support::on_backend!($name, mysql);
    };
    (@fn $name:ident, $feature:literal, $body:expr) => {
        #[cfg(feature = $feature)]
        async fn $name(datasource: &str) -> canyon_sql::CanyonResult<()> {
            crate::support::test_db::TestDb::with(datasource, stringify!($name), $body).await
        }
    };
}
#[allow(unused_imports)]
pub(crate) use db_test_on;

/// The backend of a test. Match on it when only a value changes between backends, so
/// the arms need no `cfg`. When you need the backend's dialect type, use
/// `canyon_migrations::with_dialect!` instead.
// We only build the variants of the enabled features, but the matches name all of them
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    Pg,
    Mssql,
    Mysql,
}

impl Backend {
    pub fn of(db: canyon_sql::connection::DatabaseType) -> Self {
        use canyon_sql::connection::DatabaseType;
        match db {
            #[cfg(feature = "postgres")]
            DatabaseType::PostgreSql => Self::Pg,
            #[cfg(feature = "mssql")]
            DatabaseType::SqlServer => Self::Mssql,
            #[cfg(feature = "mysql")]
            DatabaseType::MySQL => Self::Mysql,
        }
    }

    /// The placeholder of the `k`-th bound value in a statement, counting from 1.
    #[allow(dead_code)]
    pub fn placeholder(self, k: usize) -> String {
        match self {
            Self::Pg => format!("${k}"),
            Self::Mssql => format!("@P{k}"),
            Self::Mysql => "?".to_owned(),
        }
    }

    /// The backend of `datasource`, one of the datasources in `tests/canyon.toml`.
    #[allow(dead_code)]
    pub fn of_datasource(datasource: &str) -> canyon_sql::CanyonResult<Self> {
        let conn = canyon_sql::core::Canyon::instance()?.get_connection(datasource)?;
        Ok(Self::of(conn.get_db_type()))
    }
}

#[cfg(feature = "migrations")]
pub mod migrations;
pub mod test_db;

#[cfg(test)]
mod test_db_tests;
