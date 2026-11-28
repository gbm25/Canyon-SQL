use canyon_sql::macros::{CanyonMapper, Read, canyon_entity};

#[canyon_entity(table_name = "teams")]
#[derive(CanyonMapper, Read)]
struct Team {
    #[primary_key]
    id: i64,
}

fn main() {}
