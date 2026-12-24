//! What `#[canyon_sql::main]` runs at startup, written by hand, after setting a `tracing`
//! subscriber that prints `info` events. Then the startup report only goes through
//! `tracing`, never also to stderr by itself. The macro can't run anything before its
//! startup, so this app calls the same steps itself.

#![allow(dead_code)]

mod log;

use canyon_sql::macros::{CanyonMapper, canyon_entity};

#[derive(CanyonMapper)]
#[canyon_entity(table_name = "startup_traced")]
struct Traced {
    #[primary_key]
    id: i32,
    name: String,
}

// A copy of what `#[canyon_sql::main]` expands to (`canyon_macros/src/lib.rs`:
// `init_tokens`, then the `None` arm of `migrations_tokens`), without the flag step
fn main() {
    log::init_info();
    canyon_sql::runtime::get_canyon_tokio_runtime()
        .handle()
        .block_on(async {
            if let Err(error) = canyon_sql::core::Canyon::init().await {
                canyon_sql::__init_failed(&error);
            }
            if let Err(error) = canyon_sql::migrations::__startup(env!("CARGO_CRATE_NAME")).await {
                canyon_sql::__migrations_failed(&error);
            }
            println!("started");
        });
}
