use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "t")]
struct T {
    #[canyon_column(primary_key)]
    a: i32,
    #[canyon_column(primary_key)]
    b: i32,
}

fn main() {}
