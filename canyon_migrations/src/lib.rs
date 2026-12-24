//! The migrations engine of Canyon-SQL.
//!
//! Use it through `canyon_sql` with the `migrations` feature: `#[canyon_sql::main]`
//! migrates the database at startup. How it works for a user is in the docs of
//! `canyon_sql::migrations` and in the book:
//! [The migrations](https://github.com/gbm25/canyon-book/blob/main/src/the_migrations.md).
//!
//! The modules of this crate are hidden, because they don't have a stable API yet.

// Only what the facade, the generated code and tests/ use is `pub`. The lint flags the rest
#![warn(unreachable_pub)]

// The snapshot tests keep their files in `tests/snapshots`, so `src` only has code.
// It's a macro so insta still names each file after the test that wrote it.
#[cfg(test)]
macro_rules! snapshot {
    ($($args:tt)*) => {
        insta::with_settings!(
            { snapshot_path => concat!(env!("CARGO_MANIFEST_DIR"), "/tests/snapshots") },
            { insta::assert_snapshot!($($args)*) }
        )
    };
}

// No promise of a public API yet, so everything is hidden until the API is decided
/// Plan and apply the migrations over every datasource with migrations enabled.
#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod dialect;
#[doc(hidden)]
pub mod error;
#[doc(hidden)]
pub mod interactive;
#[doc(hidden)]
pub mod introspect;
/// Canyon's own tables: the snapshot, the history and the old memory.
#[doc(hidden)]
pub mod memory;
#[doc(hidden)]
pub mod model;
#[doc(hidden)]
pub mod op;
#[doc(hidden)]
pub mod planning;
/// Which entities migrate: their registration and the entity sets.
#[doc(hidden)]
pub mod registry;
#[doc(hidden)]
pub mod report;
#[doc(hidden)]
pub mod runner;
#[cfg(test)]
mod test_support;

/// What the exported macros use, so the crate that calls them doesn't need `canyon_core`.
#[doc(hidden)]
pub mod __private {
    pub use canyon_core::connection::database_type::DatabaseType;
    #[cfg(feature = "mssql")]
    pub use canyon_core::query::querybuilder::syntax::dialect::MsSql;
    #[cfg(feature = "mysql")]
    pub use canyon_core::query::querybuilder::syntax::dialect::MySql;
    #[cfg(feature = "postgres")]
    pub use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
}
