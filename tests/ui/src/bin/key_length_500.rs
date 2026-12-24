use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "t")]
struct T {
    #[primary_key(autoincremental = false)]
    #[canyon_column(length = 500)]
    code: String,
}

fn main() {}
