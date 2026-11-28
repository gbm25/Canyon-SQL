//! Entities defined outside the crate that migrates them: the `migrator_app` fixture of
//! `tests` lists them through `ENTITIES`.

use canyon_sql::macros::*;

#[derive(Debug, Clone, Fields, Crud, CanyonMapper)]
#[canyon_entity(table_name = "lib_entity")]
pub struct LibEntity {
    #[canyon_column(primary_key)]
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Clone, CanyonMapper)]
#[canyon_entity(table_name = "lib_scoped", schema = "canyon_test_lib_schema")]
pub struct LibScoped {
    #[canyon_column(primary_key)]
    pub id: i32,
    pub label: String,
}

#[derive(Debug, Clone, CanyonMapper)]
#[canyon_entity(table_name = "lib_child", schema = "canyon_test_lib_schema")]
pub struct LibChild {
    #[canyon_column(primary_key)]
    pub id: i32,
    #[canyon_column(foreign_key(references = LibScoped::id))]
    pub scoped: i32,
}

/// Every entity of this crate.
pub const ENTITIES: canyon_sql::Entities = canyon_sql::entities![LibEntity, LibScoped, LibChild];

/// Only `LibEntity`.
pub const PARTIAL: canyon_sql::Entities = canyon_sql::entities![LibEntity];
