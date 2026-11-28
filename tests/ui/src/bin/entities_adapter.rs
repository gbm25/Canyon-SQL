#![allow(dead_code)]

use canyon_sql::macros::{CanyonMapper, canyon_entity};

use canyon_sql::macros::EntityInsert;

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "users")]
struct User {
    #[canyon_column(primary_key)]
    id: i64,
}

#[derive(EntityInsert)]
#[canyon_crud(maps_to = User)]
#[canyon_entity(table_name = "users")]
struct InsertUser {
    marker: (),
}

const SET: canyon_sql::Entities = canyon_sql::entities![User, InsertUser];

fn main() {}
