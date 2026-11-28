#![deny(missing_docs)]
//! A documented entity.

/// Entities live here.
pub mod entities {
    use canyon_sql::macros::{CanyonMapper, Crud, Fields, canyon_entity};

    /// A team.
    #[derive(Debug, Fields, Crud, CanyonMapper)]
    #[canyon_entity(table_name = "teams")]
    pub struct Team {
        /// the id
        #[canyon_column(primary_key)]
        pub id: i64,
        /// the name
        pub name: String,
    }
}

fn main() {}
