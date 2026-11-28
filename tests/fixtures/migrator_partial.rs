//! Names only `entity_lib::PARTIAL` (one of the lib's three entities) and prints
//! `registered <path>` for every entity the registry sees: which of the lib's entities
//! the linker keeps. No database.

fn main() {
    let lists = [entity_lib::PARTIAL];
    let resolved =
        canyon_sql::migrations::resolve(None, &lists).expect("the registered entities build");
    for table in resolved.tables {
        println!("listed {}", table.name);
    }
    for path in resolved.unlisted {
        println!("registered {path}");
    }
}
