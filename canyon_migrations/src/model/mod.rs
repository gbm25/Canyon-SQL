//! The schema model the migrations work on: what the code wants and what the database has.

mod error;
mod ident;
mod schema;
mod types;

pub use error::ModelError;
pub use ident::{Ident, QualifiedName};
pub use schema::{
    ColumnDef, ColumnDefault, ForeignKey, Generated, SchemaModel, TableDef, TableDefBuilder,
};
pub use types::Logical;

pub(crate) use ident::MAX_IDENT_LEN;
pub(crate) use schema::{Backs, ColumnExtra, ForeignKeyExtra, PrimaryKey, UniqueKey, same_columns};
pub(crate) use types::{
    CatalogSql, Compat, Length, NativeType, compat, sql_type_words, type_words,
};
