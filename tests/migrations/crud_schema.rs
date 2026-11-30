//! `Crud` on entities with `schema = "..."`: the migrations create the schema and the
//! tables, then every CRUD operation and the foreign key lookups run on them.
//!
//! The schema name is fixed at compile time. On MySQL a schema is a database outside
//! the test database: `with_fixed_schema` drops it before and after the run.

use super::runner::settings;
use crate::support::per_backend;
use crate::support::test_db::{TestDb, with_fixed_schema};
use canyon_sql::CanyonResult;
use canyon_sql::crud::{Delete, Insert, Read, Update};
use canyon_sql::macros::*;
use canyon_sql::migrations::{DbIdentity, EntitySchema, Target, run_models};

// Passes `is_safe_name`, so `drop_database` takes it, and `sweep_stale` never sees it as stale
const SCHEMA: &str = "canyon_test_crud_schema";

#[derive(Debug, Clone, Fields, Crud, CanyonMapper, PartialEq)]
#[canyon_entity(table_name = "teams", schema = "canyon_test_crud_schema")]
pub struct Team {
    #[primary_key]
    id: i32,
    name: String,
}

#[derive(Debug, Clone, Fields, Crud, CanyonMapper, PartialEq)]
#[canyon_entity(table_name = "players", schema = "canyon_test_crud_schema")]
pub struct Player {
    #[primary_key]
    id: i32,
    #[foreign_key(references = crate::migrations::crud_schema::Team::id)]
    team_id: i32,
    name: String,
}

async fn crud_round_trip(datasource: &str) -> CanyonResult<()> {
    with_fixed_schema(datasource, "crud_schema", SCHEMA, async |db| {
        crud_on_the_schema(datasource, db).await
    })
    .await
}

async fn crud_on_the_schema(datasource: &str, db: &TestDb) -> CanyonResult<()> {
    let target = Target {
        datasource,
        conn: db.conn(),
        settings: settings(5),
        identity: DbIdentity::default(),
    };
    let tables = [
        Team::table().expect("a valid entity"),
        Player::table().expect("a valid entity"),
    ];
    run_models(&[target], &tables).await?;

    let mut team = Team {
        id: 0,
        name: "Red".to_owned(),
    };
    team.insert_with(db.conn()).await?;
    assert_ne!(team.id, 0, "the insert returns the new key");
    let mut player = Player {
        id: 0,
        team_id: team.id,
        name: "Ana".to_owned(),
    };
    player.insert_with(db.conn()).await?;

    assert_eq!(Team::find_all_with(db.conn()).await?, vec![team.clone()]);
    assert_eq!(Player::count_with(db.conn()).await?, 1);
    assert_eq!(
        Player::find_by_pk_with(&player.id, db.conn()).await?,
        Some(player.clone())
    );
    assert_eq!(player.find_team_with(db.conn()).await?, Some(team.clone()));
    assert_eq!(
        Player::find_all_by_team_with(&team, db.conn()).await?,
        vec![player.clone()]
    );

    player.name = "Bea".to_owned();
    assert_eq!(player.update_with(db.conn()).await?, 1);
    assert_eq!(
        Player::find_all_with(db.conn()).await?,
        vec![player.clone()]
    );

    player.delete_with(db.conn()).await?;
    team.delete_with(db.conn()).await?;
    assert_eq!(Player::count_with(db.conn()).await?, 0);
    assert_eq!(Team::count_with(db.conn()).await?, 0);
    Ok(())
}

per_backend!(crud_on_entities_with_a_schema, super::crud_round_trip);
