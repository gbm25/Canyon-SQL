use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "teams")]
struct Team {
    #[primary_key]
    id: i64,
}

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "players")]
struct Player {
    #[primary_key]
    id: i64,
    #[foreign_key(references = Team::missing)]
    team_id: i64,
}

fn main() {}
