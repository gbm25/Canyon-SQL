//! An app with `#[canyon_sql::main]` and two entities on one table: startup must stop
//! with `InvalidEntities` before it reads any database.

#![allow(dead_code)]

use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "startup_teams")]
struct Team {
    #[canyon_column(primary_key)]
    id: i32,
}

mod other {
    use canyon_sql::macros::{CanyonMapper, canyon_entity};

    #[derive(CanyonMapper)]
    #[canyon_entity(table_name = "startup_teams")]
    pub struct Team {
        #[canyon_column(primary_key)]
        id: i32,
    }
}

#[canyon_sql::main]
fn main() {
    println!("started");
}
