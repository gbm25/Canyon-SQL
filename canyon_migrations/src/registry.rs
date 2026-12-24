//! Which entities migrate. Entities register themselves at link time (`inventory`). A
//! crate with entities can also export them as an [`Entities`](crate::registry::Entities) list.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{ModelError, TableDef};
#[doc(hidden)]
pub use inventory;

/// Implemented by `#[canyon_entity]` when the `migrations` feature is on.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a Canyon table",
    note = "only `#[canyon_entity]` structs without `#[canyon_crud(maps_to = …)]` are tables"
)]
pub trait EntitySchema {
    /// `"table"` or `"schema.table"`: what a foreign key to this entity points to.
    const TABLE: &'static str;
    /// `module_path!()` plus the struct name, and the first part is the crate. Migrations
    /// follow a table's renames by this path. A struct that moves to another module keeps
    /// its table by the table name. Programs that share entities should get them from one
    /// library crate, so the path is the same in all of them.
    const PATH: &'static str;
    /// The table the entity asks for.
    fn table() -> Result<TableDef, ModelError>;
}

/// One entity, as the registry sees it.
pub struct EntityRegistration {
    /// The entity's path, see [`EntitySchema::PATH`].
    pub(crate) path: &'static str,
    /// The entity's table, see [`EntitySchema::TABLE`].
    pub(crate) name: &'static str,
    /// Builds the table the entity asks for.
    pub(crate) table: fn() -> Result<TableDef, ModelError>,
}

impl EntityRegistration {
    /// The registration of `E`.
    pub const fn of<E: EntitySchema>() -> Self {
        Self {
            path: E::PATH,
            name: E::TABLE,
            table: E::table,
        }
    }
}

inventory::collect!(EntityRegistration);

/// A list of entities a crate exports, built with `entities!`.
#[derive(Clone, Copy)]
pub struct Entities(&'static [EntityRegistration]);

impl Entities {
    #[doc(hidden)]
    pub const fn __new(list: &'static [EntityRegistration]) -> Self {
        Self(list)
    }
}

/// The tables to migrate, and the registered entities that nobody asked for.
#[derive(Debug)]
pub struct Resolved {
    /// The tables the entities ask for, sorted by name.
    pub tables: Vec<TableDef>,
    /// Paths of registered entities that aren't from the own crate and aren't listed, sorted.
    pub unlisted: Vec<&'static str>,
}

/// The set to migrate: the registrations of `own_crate` plus every list. It reports all
/// the model errors at once. It doesn't print anything, the caller shows the warnings.
pub fn resolve(own_crate: Option<&str>, lists: &[Entities]) -> Result<Resolved, Vec<ModelError>> {
    resolve_from(inventory::iter::<EntityRegistration>, own_crate, lists)
}

type Builder = fn() -> Result<TableDef, ModelError>;

fn resolve_from<'a>(
    registered: impl IntoIterator<Item = &'a EntityRegistration>,
    own_crate: Option<&str>,
    lists: &[Entities],
) -> Result<Resolved, Vec<ModelError>> {
    let prefix = own_crate.map(|c| format!("{c}::"));
    // Every registration of each path. The same struct found twice builds the same table,
    // but two structs with the same name in one module (inside functions) don't
    let mut taken: BTreeMap<&'static str, Vec<(&'static str, Builder)>> = BTreeMap::new();
    let mut take = |r: &EntityRegistration| {
        taken.entry(r.path).or_default().push((r.name, r.table));
    };
    for list in lists {
        list.0.iter().for_each(&mut take);
    }
    let mut others = Vec::new();
    for r in registered {
        if prefix.as_deref().is_some_and(|p| r.path.starts_with(p)) {
            take(r);
        } else {
            others.push(r.path);
        }
    }
    let unlisted: Vec<&'static str> = others
        .into_iter()
        .filter(|p| !taken.contains_key(p))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let (mut tables, mut errors) = (Vec::new(), Vec::new());
    let mut failed = Vec::new();
    let mut built = Vec::new();
    for (path, registrations) in &taken {
        let names: BTreeSet<&str> = registrations.iter().map(|(name, _)| *name).collect();
        let clash = || ModelError::DuplicateEntityPath {
            path: (*path).to_owned(),
            tables: names.iter().map(|n| (*n).to_owned()).collect(),
        };
        if names.len() > 1 {
            errors.push(clash());
            continue;
        }
        let (mut first, mut differs, mut own_errors) = (None::<TableDef>, false, Vec::new());
        for (_, table) in registrations {
            match table() {
                Ok(t) => match &first {
                    None => first = Some(t),
                    Some(f) => differs |= *f != t,
                },
                Err(e) if !own_errors.contains(&e) => own_errors.push(e),
                Err(_) => {}
            }
        }
        if differs {
            errors.push(clash());
        } else {
            failed.extend(own_errors);
            built.extend(first.map(|t| (*path, t)));
        }
    }
    errors.extend(failed);
    // A stable sort, so the paths of one table stay sorted
    built.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    let mut rest = built.as_slice();
    while let Some(((_, first), _)) = rest.split_first() {
        let n = rest
            .iter()
            .take_while(|(_, t)| t.name == first.name)
            .count();
        if n > 1 {
            errors.push(ModelError::DuplicateEntityTable {
                table: first.name.to_string(),
                entities: rest[..n].iter().map(|(p, _)| (*p).to_string()).collect(),
            });
        }
        rest = &rest[n..];
    }
    tables.extend(built.into_iter().map(|(_, t)| t));
    if errors.is_empty() {
        Ok(Resolved { tables, unlisted })
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canyon_core::types::SqlType;

    macro_rules! entity {
        ($name:ident, $table:expr, $path:expr) => {
            struct $name;
            impl EntitySchema for $name {
                const TABLE: &'static str = $table;
                const PATH: &'static str = $path;
                fn table() -> Result<TableDef, ModelError> {
                    TableDef::builder(stringify!($name), $table.rsplit('.').next().unwrap())
                        .column("id", SqlType::Int, false)
                        .build()
                }
            }
        };
    }

    entity!(A, "a", "app::A");
    entity!(B, "b", "app::models::B");
    entity!(C, "c", "lib_a::C");
    entity!(D, "d", "app_models::D");
    entity!(A2, "a", "lib_b::A2");

    struct Bad2;
    impl EntitySchema for Bad2 {
        const TABLE: &'static str = "bad2";
        const PATH: &'static str = "app::Bad2";
        fn table() -> Result<TableDef, ModelError> {
            TableDef::builder("Bad2", "").build()
        }
    }

    struct Bad;
    impl EntitySchema for Bad {
        const TABLE: &'static str = "bad";
        const PATH: &'static str = "app::Bad";
        fn table() -> Result<TableDef, ModelError> {
            TableDef::builder("Bad", "").build()
        }
    }

    fn names(r: &Resolved) -> Vec<String> {
        r.tables.iter().map(|t| t.name.to_string()).collect()
    }

    fn all() -> Vec<EntityRegistration> {
        vec![
            EntityRegistration::of::<C>(),
            EntityRegistration::of::<B>(),
            EntityRegistration::of::<A>(),
            EntityRegistration::of::<D>(),
        ]
    }

    #[test]
    fn own_crate_filter() {
        let regs = all();
        let r = resolve_from(&regs, Some("app"), &[]).unwrap();
        assert_eq!(names(&r), ["a", "b"]);
        assert_eq!(r.unlisted, ["app_models::D", "lib_a::C"]);
    }

    #[test]
    fn app_does_not_take_app_models() {
        let regs = [EntityRegistration::of::<D>()];
        let r = resolve_from(&regs, Some("app"), &[]).unwrap();
        assert!(r.tables.is_empty());
        assert_eq!(r.unlisted, ["app_models::D"]);
    }

    #[test]
    fn lists_only() {
        static L: [EntityRegistration; 1] = [EntityRegistration::of::<C>()];
        let regs = all();
        let r = resolve_from(&regs, None, &[Entities::__new(&L)]).unwrap();
        assert_eq!(names(&r), ["c"]);
        assert_eq!(r.unlisted, ["app::A", "app::models::B", "app_models::D"]);
    }

    #[test]
    fn own_and_lists_dedup() {
        static L1: [EntityRegistration; 2] =
            [EntityRegistration::of::<C>(), EntityRegistration::of::<A>()];
        static L2: [EntityRegistration; 1] = [EntityRegistration::of::<C>()];
        let regs = all();
        let r = resolve_from(
            &regs,
            Some("app"),
            &[Entities::__new(&L1), Entities::__new(&L2)],
        )
        .unwrap();
        assert_eq!(names(&r), ["a", "b", "c"]);
        assert_eq!(r.unlisted, ["app_models::D"]);
    }

    #[test]
    fn empty_set_is_ok() {
        let r = resolve_from(&[], Some("app"), &[]).unwrap();
        assert!(r.tables.is_empty() && r.unlisted.is_empty());
    }

    #[test]
    fn table_errors_are_collected() {
        let regs = [
            EntityRegistration::of::<A>(),
            EntityRegistration::of::<Bad>(),
            EntityRegistration::of::<Bad2>(),
        ];
        let errors = resolve_from(&regs, Some("app"), &[]).unwrap_err();
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn two_entities_one_table_names_both() {
        static L: [EntityRegistration; 1] = [EntityRegistration::of::<A2>()];
        let regs = [EntityRegistration::of::<A>()];
        let errors = resolve_from(&regs, Some("app"), &[Entities::__new(&L)]).unwrap_err();
        assert_eq!(
            errors,
            [ModelError::DuplicateEntityTable {
                table: "a".into(),
                entities: vec!["app::A".into(), "lib_b::A2".into()],
            }]
        );
        assert!(errors[0].to_string().contains("app::A, lib_b::A2"));
    }

    #[test]
    fn sorted_by_name_and_non_adjacent_duplicate() {
        // Sorted by path: app::A < app::models::B < app::Z. The tables are a, b, a
        entity!(Z, "a", "app::Z");
        let regs = [EntityRegistration::of::<Z>(), EntityRegistration::of::<B>()];
        let ok = resolve_from(&regs, Some("app"), &[]).unwrap();
        assert_eq!(names(&ok), ["a", "b"]);
        let regs = [
            EntityRegistration::of::<Z>(),
            EntityRegistration::of::<B>(),
            EntityRegistration::of::<A>(),
        ];
        let errors = resolve_from(&regs, Some("app"), &[]).unwrap_err();
        assert_eq!(
            errors,
            [ModelError::DuplicateEntityTable {
                table: "a".into(),
                entities: vec!["app::A".into(), "app::Z".into()],
            }]
        );
    }

    #[test]
    fn one_path_two_tables_is_an_error() {
        // What two `struct Row` in two functions of one module look like
        entity!(R1, "rows_a", "app::Row");
        entity!(R2, "rows_b", "app::Row");
        static L: [EntityRegistration; 1] = [EntityRegistration::of::<R2>()];
        let regs = [EntityRegistration::of::<R1>()];
        let errors = resolve_from(&regs, Some("app"), &[Entities::__new(&L)]).unwrap_err();
        assert_eq!(
            errors,
            [ModelError::DuplicateEntityPath {
                path: "app::Row".into(),
                tables: vec!["rows_a".into(), "rows_b".into()],
            }]
        );
        assert_eq!(
            errors[0].to_string(),
            "two entities share the path `app::Row` (declared inside functions?): move them to modules. Tables: rows_a, rows_b"
        );
        // The same entity found twice is still fine
        let regs = [
            EntityRegistration::of::<R1>(),
            EntityRegistration::of::<R1>(),
        ];
        assert!(resolve_from(&regs, Some("app"), &[]).is_ok());
    }

    #[test]
    fn one_path_one_table_two_structs_is_an_error() {
        // Two `struct Row` in two functions of one module, both on table `rows`
        entity!(R1, "rows", "app::Row");
        struct R2;
        impl EntitySchema for R2 {
            const TABLE: &'static str = "rows";
            const PATH: &'static str = "app::Row";
            fn table() -> Result<TableDef, ModelError> {
                TableDef::builder("R2", "rows")
                    .column("id", SqlType::Int, false)
                    .column("label", SqlType::Text { max_len: None }, true)
                    .build()
            }
        }
        let regs = [
            EntityRegistration::of::<R1>(),
            EntityRegistration::of::<R2>(),
        ];
        let errors = resolve_from(&regs, Some("app"), &[]).unwrap_err();
        assert_eq!(
            errors,
            [ModelError::DuplicateEntityPath {
                path: "app::Row".into(),
                tables: vec!["rows".into()],
            }]
        );
        // Found twice, with a model error, and the error is reported once
        let regs = [
            EntityRegistration::of::<Bad>(),
            EntityRegistration::of::<Bad>(),
        ];
        assert_eq!(resolve_from(&regs, Some("app"), &[]).unwrap_err().len(), 1);
    }

    #[test]
    fn expression_position() {
        fn takes(lists: &[Entities]) -> usize {
            lists.len()
        }
        assert_eq!(
            takes(&[Entities::__new(const { &[EntityRegistration::of::<A>()] })]),
            1
        );
    }

    #[test]
    fn const_set() {
        const L: Entities = Entities::__new(&[EntityRegistration::of::<A>()]);
        let r = resolve_from(&[], None, &[L]).unwrap();
        assert_eq!(names(&r), ["a"]);
    }

    struct Reg1;
    impl EntitySchema for Reg1 {
        const TABLE: &'static str = "reg_one";
        const PATH: &'static str = "canyon_migrations::registry::tests::Reg1";
        fn table() -> Result<TableDef, ModelError> {
            TableDef::builder("Reg1", "reg_one")
                .column("id", SqlType::Int, false)
                .build()
        }
    }
    inventory::submit! { EntityRegistration::of::<Reg1>() }

    #[test]
    fn submitted_entities_are_found() {
        let r = resolve(Some("canyon_migrations"), &[]).unwrap();
        assert!(names(&r).contains(&"reg_one".to_string()));
    }
}
