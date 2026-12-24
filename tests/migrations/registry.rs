//! What `#[canyon_entity]` generates: the tables real entities ask for, read through
//! `resolve`. Nothing here needs a database.

#[cfg(feature = "postgres")]
use crate::crud::hex_arch_example::LeagueHex;
use crate::tests_models::{
    ENTITIES, league::League, player::Player, tournament::Tournament,
    tournament_details::TournamentDetails, tournament_entry::TournamentEntry,
    tournament_organizer::TournamentOrganizer,
};
use canyon_sql::core::SqlType;
use canyon_sql::macros::{CanyonMapper, Fields, canyon_entity};
use canyon_sql::migrations::{EntitySchema, Generated, TableDef, resolve};
use canyon_sql::query::bounds::{EntityRuntimeInfo, EntityTable};

const OWN_CRATE: &str = "canyon_integration_tests";
const TEXT: SqlType = SqlType::Text { max_len: None };
const IDENTITY: Option<Generated> = Some(Generated::Identity);

fn league_columns(table: &str, entity: &str) -> TableDef {
    TableDef::builder(entity, table)
        .column("id", SqlType::Int, false)
        .primary_key(IDENTITY)
        .column("ext_id", SqlType::BigInt, false)
        .column("slug", TEXT, false)
        .column("name", TEXT, false)
        .column("region", TEXT, false)
        .column("image_url", TEXT, false)
        .build()
        .unwrap()
}

fn expected() -> Vec<TableDef> {
    vec![
        league_columns("league", <League as EntitySchema>::PATH),
        TableDef::builder(<Player as EntitySchema>::PATH, "player")
            .column("id", SqlType::Int, false)
            .column("ext_id", SqlType::BigInt, false)
            .column("first_name", TEXT, false)
            .column("last_name", TEXT, false)
            .column("summoner_name", TEXT, false)
            .column("image_url", TEXT, true)
            .column("role", TEXT, false)
            .build()
            .unwrap(),
        TableDef::builder(<Tournament as EntitySchema>::PATH, "tournament")
            .column("id", SqlType::Int, false)
            .primary_key(IDENTITY)
            .column("ext_id", SqlType::BigInt, false)
            .column("slug", TEXT, false)
            .column("start_date", SqlType::Date, false)
            .column("end_date", SqlType::Date, false)
            .column("league", SqlType::Int, false)
            .foreign_key("league", "id")
            .build()
            .unwrap(),
        TableDef::builder(
            <TournamentDetails as EntitySchema>::PATH,
            "tournament_details",
        )
        .column("id", SqlType::Int, false)
        .primary_key(IDENTITY)
        .column("external_id", SqlType::BigInt, false)
        .unique()
        .column("description", TEXT, false)
        .build()
        .unwrap(),
        TableDef::builder(
            <TournamentEntry as EntitySchema>::PATH,
            "tournament_entries",
        )
        .column("id", SqlType::Int, false)
        .primary_key(IDENTITY)
        .column("details_id", SqlType::BigInt, false)
        .foreign_key("tournament_details", "external_id")
        .column("organizer_id", SqlType::BigInt, false)
        .foreign_key("tournament_organizers", "external_id")
        .column("label", TEXT, false)
        .build()
        .unwrap(),
        TableDef::builder(
            <TournamentOrganizer as EntitySchema>::PATH,
            "tournament_organizers",
        )
        .column("id", SqlType::Int, false)
        .primary_key(IDENTITY)
        .column("external_id", SqlType::BigInt, false)
        .unique()
        .column("name", TEXT, false)
        .build()
        .unwrap(),
    ]
}

#[test]
fn the_crud_models_as_a_list() {
    let resolved = resolve(None, &[ENTITIES]).unwrap();
    // Sorted by table name
    assert_eq!(resolved.tables, expected());
}

#[test]
fn the_own_crate_has_the_crud_models_and_league_hex() {
    let resolved = resolve(Some(OWN_CRATE), &[]).unwrap();
    let find = |name: &str| {
        resolved
            .tables
            .iter()
            .find(|t| t.name.to_string() == name)
            .unwrap_or_else(|| panic!("no table `{name}`"))
    };
    for table in expected() {
        assert_eq!(find(&table.name.to_string()), &table);
    }
    #[cfg(feature = "postgres")]
    assert_eq!(
        find("league_hex"),
        &league_columns("league_hex", <LeagueHex as EntitySchema>::PATH)
    );
    // The `maps_to` adapters map `league`, so they have no table of their own. Otherwise
    // `league` would be there twice
    let leagues = resolved
        .tables
        .iter()
        .filter(|t| t.name.to_string() == "league");
    assert_eq!(leagues.count(), 1);
    // `entity_lib` is linked because the tests below use it, but its entities aren't from this crate
    assert_eq!(
        resolved.unlisted,
        [
            "entity_lib::LibChild",
            "entity_lib::LibEntity",
            "entity_lib::LibScoped"
        ]
    );
}

/// The entities of another crate, with their schemas, through the crate's `ENTITIES` const.
#[test]
fn another_crates_entities_as_a_list() {
    let resolved = resolve(None, &[entity_lib::ENTITIES]).unwrap();
    let expected = [
        TableDef::builder(<entity_lib::LibEntity as EntitySchema>::PATH, "lib_entity")
            .column("id", SqlType::Int, false)
            .primary_key(IDENTITY)
            .column("name", TEXT, false)
            .build()
            .unwrap(),
        TableDef::builder(<entity_lib::LibChild as EntitySchema>::PATH, "lib_child")
            .schema("canyon_test_lib_schema")
            .column("id", SqlType::Int, false)
            .primary_key(IDENTITY)
            .column("scoped", SqlType::Int, false)
            .foreign_key("canyon_test_lib_schema.lib_scoped", "id")
            .build()
            .unwrap(),
        TableDef::builder(<entity_lib::LibScoped as EntitySchema>::PATH, "lib_scoped")
            .schema("canyon_test_lib_schema")
            .column("id", SqlType::Int, false)
            .primary_key(IDENTITY)
            .column("label", TEXT, false)
            .build()
            .unwrap(),
    ];
    // Sorted by name, the default schema first
    let tables = resolved.tables;
    assert_eq!(tables, expected);
    assert_eq!(
        tables[1].name.to_string(),
        "canyon_test_lib_schema.lib_child"
    );
    let fk = &tables[1].foreign_keys[0];
    assert_eq!(
        fk.ref_table.to_string(),
        "canyon_test_lib_schema.lib_scoped"
    );
    assert_eq!(
        <entity_lib::LibScoped as EntitySchema>::TABLE,
        "canyon_test_lib_schema.lib_scoped"
    );
    assert_eq!(
        <entity_lib::LibChild as EntitySchema>::PATH,
        "entity_lib::LibChild"
    );
    // The registrations of this crate aren't in the set of a list
    assert!(
        !resolved
            .unlisted
            .iter()
            .any(|p| p.starts_with("entity_lib::"))
    );
}

/// A struct we get twice (from two lists, or registered and listed) is only one table.
#[test]
fn a_list_given_twice_is_one_set() {
    let once = resolve(None, &[entity_lib::ENTITIES]).unwrap();
    let twice = resolve(None, &[entity_lib::ENTITIES, entity_lib::PARTIAL]).unwrap();
    assert_eq!(once.tables, twice.tables);
    let own = resolve(Some("entity_lib"), &[entity_lib::ENTITIES]).unwrap();
    assert_eq!(once.tables, own.tables);
}

/// The queries and the migrations use the same table name. `EntityRuntimeInfo` comes from
/// the derives, `EntitySchema` from `#[canyon_entity]`.
#[test]
fn both_table_consts_agree() {
    fn same<E: EntityRuntimeInfo + EntitySchema>() {
        assert_eq!(<E as EntityRuntimeInfo>::TABLE, <E as EntitySchema>::TABLE);
    }
    same::<League>();
    same::<Player>();
    same::<Tournament>();
    same::<TournamentDetails>();
    same::<TournamentEntry>();
    same::<TournamentOrganizer>();
    #[cfg(feature = "postgres")]
    same::<LeagueHex>();
    same::<Archived>();
    assert_eq!(<Archived as EntitySchema>::TABLE, "archive.archived_rows");
}

/// The three places that read `#[canyon_entity]` use the same table name: the
/// `<Entity>Table` enum (`Fields`), the queries (`EntityRuntimeInfo`, from the derives)
/// and the migrations (`EntitySchema`, from the attribute macro). `DbName` has no schema
/// yet, so a join on it doesn't use the entity's schema.
#[test]
fn every_reader_names_the_same_table() {
    fn same<E: EntityRuntimeInfo + EntitySchema>(db_name: impl EntityTable, want: &str) {
        assert_eq!(<E as EntityRuntimeInfo>::TABLE, want);
        assert_eq!(<E as EntitySchema>::TABLE, want);
        assert_eq!(Some(db_name.to_string().as_str()), want.rsplit('.').next());
    }
    same::<Archived>(ArchivedTable::DbName, "archive.archived_rows");
    same::<DefaultName>(DefaultNameTable::DbName, "default_name");
    same::<FullPath>(FullPathTable::DbName, "full_path_rows");
    same::<FullPathInSchema>(FullPathInSchemaTable::DbName, "archive.full_path_in_schema");
}

#[test]
fn paths_start_with_the_crate() {
    assert_eq!(
        <League as EntitySchema>::PATH,
        "canyon_integration_tests::tests_models::league::League"
    );
}

#[derive(CanyonMapper, Fields)]
#[allow(dead_code)]
#[canyon_entity(schema = "archive", table_name = "archived_rows")]
struct Archived {
    #[primary_key]
    id: i32,
}

#[derive(CanyonMapper, Fields)]
#[allow(dead_code)]
#[canyon_entity]
struct DefaultName {
    #[primary_key]
    id: i32,
}

#[derive(CanyonMapper, Fields)]
#[allow(dead_code)]
#[canyon_sql::macros::canyon_entity(table_name = "full_path_rows")]
struct FullPath {
    #[primary_key]
    id: i32,
}

#[derive(CanyonMapper, Fields)]
#[allow(dead_code)]
#[canyon_sql::macros::canyon_entity(schema = "archive")]
struct FullPathInSchema {
    #[primary_key]
    id: i32,
}

/// Names that are Rust or SQL keywords, a key without autoincrement, and foreign keys to
/// the entity itself (written with `Self` and with the struct name).
#[allow(dead_code)]
#[canyon_entity]
struct EdgeNames {
    #[primary_key(autoincremental = false)]
    order: i32,
    #[canyon_column(unique, length = 20)]
    r#type: String,
    #[foreign_key(references = Self::order)]
    parent: Option<i32>,
    #[foreign_key(references = EdgeNames::r#type)]
    #[canyon_column(length = 20)]
    kind: Option<String>,
    #[canyon_column(precision = 3)]
    at: canyon_sql::date_time::NaiveDateTime,
}

#[test]
fn keywords_hand_set_keys_and_self_references() {
    // The entity is the struct's path, which is how we follow renames
    let expected = TableDef::builder(<EdgeNames as EntitySchema>::PATH, "edge_names")
        .column("order", SqlType::Int, false)
        .primary_key(None)
        .column("type", SqlType::Text { max_len: Some(20) }, false)
        .unique()
        .column("parent", SqlType::Int, true)
        .foreign_key("edge_names", "order")
        .column("kind", SqlType::Text { max_len: Some(20) }, true)
        .foreign_key("edge_names", "type")
        .column("at", SqlType::Timestamp { precision: 3 }, false)
        .build()
        .unwrap();
    assert_eq!(EdgeNames::table().unwrap(), expected);
    let pk = expected.primary_key.unwrap();
    assert_eq!(pk.columns.len(), 1);
    assert_eq!(pk.generated, None);
}

/// The CRUD model `tournament_entries` points to `external_id` of both parents. The
/// `unique` on those fields makes them valid targets, also on an empty database.
#[test]
fn the_tournament_parents_have_a_unique_external_id() {
    use canyon_migrations::model::SchemaModel;
    use canyon_migrations::planning::validate;
    use canyon_sql::query::querybuilder::syntax::dialect::*;

    let resolved = resolve(None, &[ENTITIES]).unwrap();
    for parent in ["tournament_details", "tournament_organizers"] {
        let table = resolved
            .tables
            .iter()
            .find(|t| t.name.to_string() == parent)
            .unwrap();
        let uniques: Vec<Vec<String>> = table
            .unique_keys
            .iter()
            .map(|u| u.columns.iter().map(ToString::to_string).collect())
            .collect();
        assert_eq!(uniques, [["external_id"]], "{parent}");
    }
    let desired = SchemaModel::from_tables(resolved.tables).unwrap();
    let empty = SchemaModel::default();
    #[cfg(feature = "postgres")]
    assert_eq!(validate::<PgDialect>(&desired, &empty), []);
    #[cfg(feature = "mssql")]
    assert_eq!(validate::<MsSql>(&desired, &empty), []);
    #[cfg(feature = "mysql")]
    assert_eq!(validate::<MySql>(&desired, &empty), []);
}
