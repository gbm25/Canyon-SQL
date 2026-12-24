//! Helpers the unit tests share. Test data for one area stays next to it
//! (`dialect::fixtures` for the snapshot tests).

use crate::dialect::{fk_name, pk_name, uq_name};
use crate::model::{ColumnDef, Ident, QualifiedName, SchemaModel, TableDef};
use canyon_core::types::SqlType;

pub(crate) fn q(s: &str) -> QualifiedName {
    QualifiedName::parse(s).unwrap()
}

pub(crate) fn id(s: &str) -> Ident {
    Ident::new(s).unwrap()
}

/// A column as an entity declares it.
pub(crate) fn col(name: &str, ty: SqlType, nullable: bool) -> ColumnDef {
    let mut t = TableDef::builder("T", "t")
        .column(name, ty, nullable)
        .build()
        .unwrap();
    t.columns.remove(0)
}

pub(crate) fn models(tables: Vec<TableDef>) -> SchemaModel {
    SchemaModel::from_tables(tables).unwrap()
}

/// The table as introspection returns it: no entity, and every constraint has a name.
pub(crate) fn introspected(mut t: TableDef) -> TableDef {
    t.entity = None;
    if let Some(pk) = t.primary_key.as_mut() {
        pk.name.get_or_insert_with(|| pk_name(&t.name));
    }
    for fk in &mut t.foreign_keys {
        fk.name.get_or_insert_with(|| fk_name(&t.name, &fk.columns));
    }
    for u in &mut t.unique_keys {
        u.name.get_or_insert_with(|| uq_name(&t.name, &u.columns));
    }
    t
}

// Test data lives in `tests/`. A plain `insta::assert_snapshot!` (instead of `snapshot!`),
// or a `proptest!` without `config()`, would write it next to the code again.
#[test]
fn test_data_stays_in_tests() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !root.join("proptest-regressions").exists(),
        "proptest seeds go in tests/proptest-regressions (use `config()`)"
    );
    let mut dirs = vec![root.join("src")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                assert_ne!(
                    path.file_name().unwrap(),
                    "snapshots",
                    "snapshots go in tests/snapshots (use `snapshot!`): {}",
                    path.display()
                );
                dirs.push(path);
            }
        }
    }
}
