//! Helpers shared by the integration tests.
//!
//! How a DB test is registered (the test is `<name>::<backend>`, so `cargo test <name>`
//! runs it everywhere and `cargo test ::mysql` runs MySQL's):
//! - `db_test!(name, async |db| { … })`: on every backend, in its own database.
//! - `db_test_on!(name, mysql, async |db| { … })`: on one backend, in its own database.
//! - `per_backend!(name)` / `on_backend!(name, mysql)`: `async fn name(datasource: &str)`
//!   on every backend / on one, for a test that sets up its databases itself (two
//!   databases, `with_fixed_schema`, a connection of its own, a tag it checks).

/// One test per enabled backend, `<name>::<backend>`, each calling
/// `name(datasource)`, an `async fn(&str) -> CanyonResult<()>` next to the macro.
macro_rules! per_backend {
    ($name:ident) => {
        mod $name {
            crate::support::on_backend!(@test postgres, super::$name);
            crate::support::on_backend!(@test mssql, super::$name);
            crate::support::on_backend!(@test mysql, super::$name);
        }
    };
}
// So modules declared before `support` reach it as `crate::support::per_backend!`
#[allow(unused_imports)]
pub(crate) use per_backend;

/// One test on one backend (`postgres`, `mssql` or `mysql`), `<name>::<backend>`,
/// calling `name(datasource)`. Gate `name` with the backend's feature.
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

/// A test per backend: `$body(&TestDb)` in its own database (`TestDb::with`), named
/// `$name` (the test database's tag too).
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

/// One test on one backend (`postgres`, `mssql` or `mysql`): `$body(&TestDb)` in its
/// own database, named `$name` (the test database's tag too).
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

/// The backend, for what differs between them: match on it (or compare) when only a
/// value differs, with no `cfg` on the arms. What needs the backend's dialect type goes
/// through `canyon_migrations::with_dialect!`.
// Every variant is named in the matches, one is made per enabled feature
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

    /// The `k`-th bind placeholder (from 1) in a statement.
    #[allow(dead_code)]
    pub fn placeholder(self, k: usize) -> String {
        match self {
            Self::Pg => format!("${k}"),
            Self::Mssql => format!("@P{k}"),
            Self::Mysql => "?".to_owned(),
        }
    }

    /// The backend of `datasource`, one of `tests/canyon.toml`'s.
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
