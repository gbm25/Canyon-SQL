//! The root crate of the `Canyon-SQL` project.
//!
//! Here it's where all the available functionalities and features
//! reach the top level, grouping them and making them visible
//! through this crate as the library's public API.

#![deny(missing_docs)]

extern crate canyon_core;
extern crate canyon_crud;
extern crate canyon_macros;

#[cfg(feature = "migrations")]
extern crate canyon_migrations;

/// Migrations: Canyon keeps the database tables in line with your entities.
///
/// They run when the program starts. Before the body of `main`, `#[canyon_sql::main]`
/// compares the `#[canyon_entity]` structs of its crate with each datasource that has
/// migrations enabled and `at_startup` (the default), and applies the difference: tables,
/// columns, types, primary keys, foreign keys, `unique` columns and schemas. Renamed
/// tables and columns are found without annotations.
///
/// - A change that could lose data (unless `allow_destructive = true`), or one Canyon
///   can't decide on its own, stops the migrations before any change. The program prints
///   the error and exits with code 1.
/// - If a statement fails, PostgreSQL and SQL Server roll back the whole run. MySQL keeps
///   the statements before it, and the next run goes on from there.
/// - Canyon keeps two tables of its own in each migrated database,
///   `canyon_schema_snapshot` and `canyon_migration_history`. When the database and that
///   snapshot are up to date, nothing is written.
/// - Entities of other crates aren't migrated at startup, and Canyon prints a warning that
///   names them. If the crate of `main` has no `#[canyon_entity]` of its own, the
///   migrations stop with an error and the program exits with code 1. Set
///   `migrations = 'disabled'` for that datasource (with `at_startup = false` the
///   `--canyon-*` flags still stop on it).
/// - `#[canyon_tokio_test]` doesn't run migrations.
///
/// To run them on demand, start the program with one of these flags. Canyon does that step
/// on every datasource with migrations enabled (with `at_startup` or not) and exits before
/// the body of `main`, so the program's own arguments never see the flag:
///
/// | Flag | What it does | Exit code |
/// |---|---|---|
/// | `--canyon-plan` | prints what would change, changes nothing | 0, also with conflicts; 1 when Canyon can't start, the entities are wrong or a database can't be read |
/// | `--canyon-run` | applies the changes | 0, or 1 when the migrations stop |
/// | `--canyon-interactive` | asks the open questions on the terminal, then applies | 0, or 1 when the migrations stop |
///
/// Any other argument starting with `--canyon-` exits with code 2.
///
/// ```text
/// cargo run -- --canyon-plan
/// ./my_app --canyon-interactive
/// ```
///
/// The settings of each datasource are in `canyon.toml`, see
/// [`MigrationsConfig`](::canyon_core::connection::datasources::MigrationsConfig):
///
/// ```toml
/// [canyon_sql]
///
/// [[canyon_sql.datasources]]
/// name = 'league_db'
///
/// [canyon_sql.datasources.auth]
/// postgresql = { basic = { username = 'postgres', password = 'postgres' } }
///
/// [canyon_sql.datasources.properties]
/// host = 'localhost'
/// db_name = 'league'
/// migrations = 'enabled'
/// ```
///
/// With that, this program creates the `teams` and `players` tables, or changes them to
/// match, when it starts:
///
/// ```no_run
/// use canyon_sql::crud::Read;
/// use canyon_sql::date_time::NaiveDateTime;
/// use canyon_sql::macros::{CanyonMapper, Crud, Fields, canyon_entity};
///
/// #[derive(Debug, Fields, Crud, CanyonMapper)]
/// #[canyon_entity(table_name = "teams")]
/// pub struct Team {
///     #[primary_key]
///     id: i32,
///     #[canyon_column(length = 100, unique)]
///     name: String,
///     #[canyon_column(precision = 3)]
///     founded_at: Option<NaiveDateTime>,
/// }
///
/// #[derive(Debug, Fields, Crud, CanyonMapper)]
/// #[canyon_entity(table_name = "players")]
/// pub struct Player {
///     #[primary_key(autoincremental = false)]
///     #[canyon_column(length = 20)]
///     code: String,
///     #[foreign_key(references = Team::id)]
///     team_id: i32,
///     #[canyon_column(precision = 3)]
///     joined_at: NaiveDateTime,
/// }
///
/// #[canyon_sql::main]
/// fn main() {
///     let teams = Team::find_all().await.unwrap();
///     println!("{} teams", teams.len());
/// }
/// ```
///
/// The full guide is in the book: [The migrations](https://github.com/gbm25/canyon-book/blob/main/src/the_migrations.md).
#[cfg(feature = "migrations")]
pub mod migrations {
    // The new engine, with no promise of a public API yet
    #[doc(hidden)]
    pub use canyon_migrations::api::*;
    #[doc(hidden)]
    pub use canyon_migrations::model::{Generated, ModelError, TableDef};
    #[doc(hidden)]
    pub use canyon_migrations::registry::{
        Entities, EntityRegistration, EntitySchema, Resolved, inventory, resolve,
    };
}

#[cfg(feature = "migrations")]
#[doc(hidden)]
pub use canyon_migrations::registry::Entities;

/// Does nothing without `migrations`, so entity libraries don't need a `#[cfg]`.
#[cfg(not(feature = "migrations"))]
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Entities(());

#[cfg(not(feature = "migrations"))]
impl Entities {
    #[doc(hidden)]
    pub const fn __new() -> Self {
        Self(())
    }
}

/// The entities of a crate, as a const: `entities![Invoice, Payment]`.
#[cfg(feature = "migrations")]
#[doc(hidden)]
#[macro_export]
macro_rules! entities {
    ($($entity:path),* $(,)?) => {
        $crate::Entities::__new(const {
            &[$($crate::migrations::EntityRegistration::of::<$entity>()),*]
        })
    };
}

/// Without `migrations` each type is still named (so a typo is still an error), and that's all.
#[cfg(not(feature = "migrations"))]
#[doc(hidden)]
#[macro_export]
macro_rules! entities {
    ($($entity:path),* $(,)?) => {{
        $(let _ = ::core::marker::PhantomData::<$entity>;)*
        $crate::Entities::__new()
    }};
}

pub use canyon_core::error::{CanyonError, CanyonResult};

/// Used by `#[canyon_sql::main]` when Canyon can't start: prints `error` with its causes
/// to stderr and exits with code 1.
#[doc(hidden)]
pub fn __init_failed(error: &CanyonError) -> ! {
    eprintln!(
        "Canyon couldn't start: {}.",
        canyon_core::error::error_chain(error)
    );
    std::process::exit(1)
}

/// Used by `#[canyon_sql::main]` when the migrations at startup fail: prints `error` to
/// stderr and exits with code 1.
#[cfg(feature = "migrations")]
#[doc(hidden)]
pub fn __migrations_failed(error: &canyon_migrations::error::MigrationError) -> ! {
    eprintln!("{error}");
    std::process::exit(1)
}

/// Used by `#[canyon_sql::main]` after a `--canyon-*` flag: prints what the step did to
/// stdout and exits with code 0, or the error to stderr and code 1.
#[cfg(feature = "migrations")]
#[doc(hidden)]
pub fn __on_demand_done(outcome: Result<String, canyon_migrations::error::MigrationError>) -> ! {
    match outcome {
        Ok(text) => {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
            std::process::exit(0)
        }
        Err(error) => __migrations_failed(&error),
    }
}

/// Used by `#[canyon_sql::main]` when a `--canyon-*` argument is wrong: prints `text` to
/// stderr and exits with code 2, before Canyon starts.
#[cfg(feature = "migrations")]
#[doc(hidden)]
pub fn __bad_flag(text: &str) -> ! {
    eprintln!("{text}");
    std::process::exit(2)
}

/// The top level reexport. Here we define the path to some really important
/// things in `Canyon-SQL`, like the `main` macro, the IT macro.
pub use canyon_macros::main;

/// Typed errors returned by Canyon-SQL.
pub mod error {
    pub use canyon_core::error::*;
}

/// Public API for the `Canyon-SQL` proc-macros, and for the external ones
pub mod macros {
    pub use canyon_macros::*;
}

/// connection module serves to reexport the public elements of the `canyon_connection` crate,
/// exposing them through the public API
pub mod connection {
    pub use canyon_core::connection::contracts::DbConnection;
    pub use canyon_core::connection::database_type::DatabaseType;
    pub use canyon_core::connection::db_connector::DatabaseConnector;
}

/// Core runtime, mapping, row and error types.
pub mod core {
    pub use canyon_core::canyon::Canyon;
    pub use canyon_core::error::*;
    pub use canyon_core::mapper::*;
    pub use canyon_core::rows::CanyonRows;
    pub use canyon_core::transaction::Transaction;
    pub use canyon_core::types::{ColumnType, SqlType};
}

/// Crud module serves to reexport the public elements of the `canyon_crud` crate,
/// exposing them through the public API
pub mod crud {
    pub use canyon_crud::crud::*;
    pub use canyon_crud::entity::{EntityCrud, EntityDelete, EntityInsert, EntityUpdate};
}

/// Re-exports the query elements from the `crud`crate
pub mod query {
    pub use canyon_core::query::bounds;
    pub use canyon_core::query::operators;
    pub use canyon_core::query::parameters::QueryParameter;
    pub use canyon_core::query::*;

    pub use canyon_core::query::ColumnRef;
}

/// Reexport the available database clients within Canyon
pub mod db_clients {
    #[cfg(feature = "mysql")]
    pub use canyon_core::connection::mysql_async;
    #[cfg(feature = "mssql")]
    pub use canyon_core::connection::tiberius;
    #[cfg(feature = "postgres")]
    pub use canyon_core::connection::tokio_postgres;
}

/// Reexport the needed runtime dependencies
pub mod runtime {
    pub use canyon_core::connection::futures;
    pub use canyon_core::connection::get_canyon_tokio_runtime;
    pub use canyon_core::connection::tokio;
    pub use canyon_core::connection::tokio_util;
}

/// Module for reexport the `chrono` crate with the allowed public and available types in Canyon
pub mod date_time {
    pub use canyon_crud::chrono::{
        DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc,
    };
}
