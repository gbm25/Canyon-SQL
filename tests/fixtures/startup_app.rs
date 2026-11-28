//! An app with `#[canyon_sql::main]` and two entities of its own, run by the
//! `migrations::startup` tests from a directory with their `canyon.toml`.
//!
//! `STARTUP_APP_MODE` picks what the body does after the startup migrations:
//! - unset: prints `started`;
//! - `run`: calls `migrations::run()` (the set stored at startup);
//! - `run_with_league`: calls `migrations::run_with` with `StartupLeague` only;
//! - `run_with_league_quiet`: the same without a `tracing` subscriber.
//!
//! A failed call in the body prints the error and exits with code 2.

#![allow(dead_code)]

mod log;

use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "startup_leagues")]
struct StartupLeague {
    #[canyon_column(primary_key)]
    id: i32,
    name: String,
}

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "startup_players")]
struct StartupPlayer {
    #[canyon_column(primary_key)]
    id: i32,
    #[canyon_column(foreign_key(references = StartupLeague::id))]
    league: i32,
}

const LEAGUES: canyon_sql::Entities = canyon_sql::entities![StartupLeague];

#[canyon_sql::main]
fn main() {
    let mode = std::env::var("STARTUP_APP_MODE").unwrap_or_default();
    if mode != "run_with_league_quiet" {
        log::init();
    }
    let ran = match mode.as_str() {
        "run" => Some(canyon_sql::migrations::run().await),
        "run_with_league" | "run_with_league_quiet" => {
            Some(canyon_sql::migrations::run_with(&[LEAGUES]).await)
        }
        _ => None,
    };
    match ran {
        None => println!("started"),
        Some(Ok(report)) => {
            let statements: usize = report.datasources.iter().map(|d| d.statements).sum();
            println!("ran {statements}");
        }
        Some(Err(error)) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}
