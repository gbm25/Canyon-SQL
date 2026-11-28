use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "a", table_name = "b")]
struct T {
    #[canyon_column(primary_key)]
    id: i32,
}

fn main() {}
