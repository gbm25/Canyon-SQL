use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "users")]
struct User {
    #[canyon_column(primary_key)]
    id: i64,
}

const SET: canyon_sql::Entities = canyon_sql::entities![Usr];

fn main() {}
