use canyon_sql::macros::{CanyonMapper, canyon_entity};

struct NotAnEntity {
    #[allow(dead_code)]
    id: i32,
}

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "t")]
struct T {
    #[canyon_column(primary_key)]
    id: i32,
    #[canyon_column(foreign_key(references = NotAnEntity::id))]
    other: i32,
}

fn main() {}
