//! A program that only migrates. It has no `#[canyon_sql::main]`, and its entities come
//! from `entity_lib` through `run_with`. It has two entities of its own, `AppOnly` and
//! `AppClash`, which only migrate when listed. The `migrations::entity_set` tests run it
//! from a directory with their `canyon.toml`.
//!
//! The mode is the first argument:
//! - `run_with`: `run_with(&[entity_lib::ENTITIES])`;
//! - `partial`: `run_with(&[entity_lib::PARTIAL])`;
//! - `twice`: `run_with(&[entity_lib::ENTITIES, entity_lib::ENTITIES])`;
//! - `with_app`: `run_with(&[entity_lib::ENTITIES, APP])`;
//! - `clash`: `run_with(&[entity_lib::ENTITIES, CLASH])`, two entities on `lib_entity`;
//! - `empty`: `run_with(&[])`;
//! - `run`: `run()`, with no set stored (no `#[canyon_sql::main]`);
//! - `plan_with`: `plan_with(&[entity_lib::ENTITIES])`, prints `planned <statements>`;
//! - `count`: prints `registered <path>` for every registered entity, no database.
//!
//! A run prints `ran <statements>`. A failed call prints the error and exits with code 2.

#![allow(dead_code)]

mod log;

use canyon_sql::macros::{CanyonMapper, canyon_entity};
use canyon_sql::migrations::{self, MigrationError, resolve};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "app_only")]
struct AppOnly {
    #[primary_key]
    id: i32,
    note: String,
}

const APP: canyon_sql::Entities = canyon_sql::entities![AppOnly];

/// On the table of `entity_lib`, so listed next to `ENTITIES` it's a duplicate table.
#[derive(CanyonMapper)]
#[canyon_entity(table_name = "lib_entity")]
struct AppClash {
    #[primary_key]
    id: i32,
    other: String,
}

const CLASH: canyon_sql::Entities = canyon_sql::entities![AppClash];

fn main() {
    log::init();
    let mode = std::env::args().nth(1).unwrap_or_default();
    if mode == "count" {
        let resolved = resolve(None, &[]).expect("the registered entities build");
        for path in resolved.unlisted {
            println!("registered {path}");
        }
        return;
    }
    let runtime = canyon_sql::runtime::get_canyon_tokio_runtime();
    match runtime.block_on(migrate(&mode)) {
        Ok(line) => println!("{line}"),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}

async fn migrate(mode: &str) -> Result<String, MigrationError> {
    use entity_lib::{ENTITIES, PARTIAL};
    let lists: &[canyon_sql::Entities] = match mode {
        "run_with" => &[ENTITIES],
        "partial" => &[PARTIAL],
        "twice" => &[ENTITIES, ENTITIES],
        "with_app" => &[ENTITIES, APP],
        "clash" => &[ENTITIES, CLASH],
        "empty" => &[],
        "run" => return ran(migrations::run().await?),
        "plan_with" => {
            let plan = migrations::plan_with(&[ENTITIES]).await?;
            let statements: usize = (plan.datasources.iter())
                .filter_map(|d| d.outcome.as_ref().ok())
                .flatten()
                .map(|op| op.statements.len())
                .sum();
            return Ok(format!("planned {statements}"));
        }
        other => panic!("unknown mode `{other}`"),
    };
    ran(migrations::run_with(lists).await?)
}

fn ran(report: migrations::Report) -> Result<String, MigrationError> {
    let statements: usize = report.datasources.iter().map(|d| d.statements).sum();
    Ok(format!("ran {statements}"))
}
