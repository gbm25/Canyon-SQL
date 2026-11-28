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

/// Reexported elements to the root of the public API
#[cfg(feature = "migrations")]
pub mod migrations {
    // The new engine, no public API promise yet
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

/// Inert without `migrations`: entity libraries need no `#[cfg]`.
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

/// Without `migrations` each type is still named (a typo stays an error), nothing else.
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
