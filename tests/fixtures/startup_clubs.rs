//! An app with `#[canyon_sql::main]` and one entity, `Club`, whose table shares only
//! `id` and `name` with `startup_app`'s `startup_leagues`. The `migrations::on_demand`
//! tests migrate it first, so that `startup_app` then asks whether `startup_clubs` was
//! renamed.

#![allow(dead_code)]

use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "startup_clubs")]
struct Club {
    #[primary_key]
    id: i32,
    name: String,
    city: String,
    country: String,
    founded: i32,
}

#[canyon_sql::main]
fn main() {
    println!("started");
}
