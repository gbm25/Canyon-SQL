use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "league")]
struct League {
    #[primary_key(autoincremental = false)]
    #[canyon_column(length = 10)]
    code: String,
}

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "player")]
struct Player {
    #[primary_key]
    id: i32,
    #[foreign_key(references = League::code)]
    #[canyon_column(length = 10)]
    league: String,
}

fn main() {}
