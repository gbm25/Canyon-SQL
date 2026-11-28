//! A field named with a raw identifier (`r#type`): the migrations make the column `type`,
//! and the CRUD queries, the field enums and the row mapping use that name too.

use super::runner::settings;
use crate::support::per_backend;
use crate::support::test_db::TestDb;
use canyon_sql::CanyonResult;
use canyon_sql::crud::{Delete, Insert, Read, Update};
use canyon_sql::macros::*;
use canyon_sql::migrations::{DbIdentity, EntitySchema, Target, run_models};
use canyon_sql::query::operators::Operator;
use canyon_sql::query::querybuilder::QueryBuilderExt;

#[derive(Debug, Clone, Fields, Crud, CanyonMapper, PartialEq)]
#[canyon_entity(table_name = "gadget")]
pub struct Gadget {
    #[canyon_column(primary_key)]
    id: i32,
    r#type: String,
    label: Option<String>,
}

async fn crud_round_trip(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "raw_ident", async |db| {
        let target = Target {
            datasource,
            conn: db.conn(),
            settings: settings(5),
            identity: DbIdentity::default(),
        };
        run_models(&[target], &[Gadget::table().expect("a valid entity")]).await?;

        let mut gadget = Gadget {
            id: 0,
            r#type: "lamp".to_owned(),
            label: None,
        };
        gadget.insert_with(db.conn()).await?;
        assert_ne!(gadget.id, 0, "the insert returns the new key");
        let found = Gadget::find_by_pk_with(&gadget.id, db.conn()).await?;
        assert_eq!(found.as_ref(), Some(&gadget));

        gadget.r#type = "desk".to_owned();
        assert_eq!(gadget.update_with(db.conn()).await?, 1);
        let found = Gadget::find_by_pk_with(&gadget.id, db.conn()).await?;
        assert_eq!(found.map(|g| g.r#type).as_deref(), Some("desk"));
        assert_eq!(
            Gadget::find_all_with(db.conn()).await?,
            vec![gadget.clone()]
        );

        let filter = GadgetFieldValue::r#type("desk".to_owned());
        let select = Gadget::select_query_with(db.db_type())?.where_value(&filter, Operator::Eq);
        let sql = select.build()?.sql().to_owned();
        assert!(!sql.contains("r#"), "{sql}");

        gadget.delete_with(db.conn()).await?;
        assert_eq!(Gadget::find_by_pk_with(&gadget.id, db.conn()).await?, None);
        Ok(())
    })
    .await
}

per_backend!(crud_on_a_raw_identifier_column, super::crud_round_trip);
