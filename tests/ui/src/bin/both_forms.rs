use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "t")]
struct T {
    #[primary_key]
    #[canyon_column(length = 10)]
    name: String,
}

fn main() {}
