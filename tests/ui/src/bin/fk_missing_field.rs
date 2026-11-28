use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "teams")]
struct Team {
    #[canyon_column(primary_key)]
    id: i64,
}

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "players")]
struct Player {
    #[canyon_column(primary_key)]
    id: i64,
    #[canyon_column(foreign_key(references = Team::missing))]
    team_id: i64,
}

fn main() {}
