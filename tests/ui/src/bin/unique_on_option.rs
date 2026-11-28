use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "t")]
struct T {
    #[canyon_column(primary_key)]
    id: i32,
    #[canyon_column(unique)]
    code: Option<i64>,
}

fn main() {}
