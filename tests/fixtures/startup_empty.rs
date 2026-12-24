//! An app with `#[canyon_sql::main]` and no entities. The startup must stop with
//! `NoEntities` when a datasource migrates at startup.

#[canyon_sql::main]
fn main() {
    println!("started");
}
