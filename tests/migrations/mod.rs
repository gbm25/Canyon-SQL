//! Integration tests for the migrations feature of `Canyon-SQL`

mod api;
mod crud_schema;
mod engine;
mod entity_set;
mod introspection;
#[cfg(feature = "mysql")]
mod mysql_copies;
mod names;
mod on_demand;
mod prechecks;
mod privileges;
mod raw_idents;
mod registry;
mod runner;
mod scenarios;
mod session;
mod startup;
mod uniques;
