use canyon_sql::macros::{CanyonMapper, Crud, canyon_entity};

#[derive(CanyonMapper, Crud)]
#[canyon_entity(table_name = "teams", schema = "league")]
struct Team {
    #[primary_key]
    id: i32,
    name: String,
}

#[derive(CanyonMapper, Crud)]
#[canyon_entity(table_name = "players", schema = "league")]
struct Player {
    #[primary_key]
    id: i32,
    #[foreign_key(references = crate::Team::id)]
    team_id: i32,
    name: String,
}

fn main() {}
