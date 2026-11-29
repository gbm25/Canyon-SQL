use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "t")]
struct T {
    #[primary_key]
    #[canyon_column(unique)]
    id: i32,
}

fn main() {}
