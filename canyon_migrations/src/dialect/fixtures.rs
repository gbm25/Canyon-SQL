//! Test data shared by the three dialects' snapshot tests.

use super::DdlDialect;
use crate::model::*;
use crate::op::{Ctx, Op, Param};
use canyon_core::types::SqlType;

pub(crate) use crate::test_support::{id, q};

pub(crate) fn player() -> TableDef {
    TableDef::builder("Player", "player")
        .column("id", SqlType::Int, false)
        .primary_key(Some(Generated::Identity))
        .column("name", SqlType::Text { max_len: Some(100) }, false)
        .column("age", SqlType::Int, true)
        .column("league", SqlType::Int, true)
        .foreign_key("league", "id")
        .build()
        .unwrap()
}

/// `player` as a catalog would report it: real constraint names, native types, one default.
pub(crate) fn actual_player(
    raw_int: &str,
    raw_text: &str,
    default: Option<ColumnDefault>,
) -> TableDef {
    let mut t = player();
    t.primary_key.as_mut().unwrap().name = Some(Ident::from_catalog("player_pkey"));
    t.foreign_keys[0].name = Some(Ident::from_catalog("player_league_fkey"));
    for c in &mut t.columns {
        let raw = if c.name.as_str() == "name" {
            raw_text
        } else {
            raw_int
        };
        c.ty = Logical::Other(NativeType::named(raw, raw)); // the dialect only reads `raw`
    }
    t.columns[2].default = default; // `age`
    t
}

pub(crate) fn ctx<'a>(actual: &'a SchemaModel, default_schema: &'a str) -> Ctx<'a> {
    Ctx {
        default_schema,
        no_backslash_escapes: false,
        actual,
    }
}

/// The statements of `op` as snapshot text, or the error.
pub(crate) fn render<D: DdlDialect>(op: &Op, actual: &SchemaModel, default_schema: &str) -> String {
    match D::lower(op, &ctx(actual, default_schema)) {
        Ok(statements) => statements
            .iter()
            .map(|s| {
                format!(
                    "{}\n  params: {:?}\n  transactional: {}",
                    s.sql, s.params, s.transactional
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => format!("ERROR {e:?}"),
    }
}

pub(crate) fn expr(sql: &str) -> ColumnDefault {
    ColumnDefault::Expr {
        constraint: None,
        sql: CatalogSql::new(sql),
    }
}

pub(crate) fn named(default: ColumnDefault, constraint: &str) -> ColumnDefault {
    let name = Some(Ident::from_catalog(constraint));
    match default {
        ColumnDefault::Expr { sql, .. } => ColumnDefault::Expr {
            constraint: name,
            sql,
        },
        ColumnDefault::Literal { value, .. } => ColumnDefault::Literal {
            constraint: name,
            value,
        },
    }
}

pub(crate) fn literal(value: &str) -> ColumnDefault {
    ColumnDefault::Literal {
        constraint: None,
        value: value.into(),
    }
}

pub(crate) fn all_ops() -> Vec<(&'static str, Op)> {
    let t = q("player");
    let age = ColumnDef {
        name: id("age"),
        ty: Logical::Known(SqlType::BigInt),
        nullable: true,
        default: None,
        extra: ColumnExtra::default(),
    };
    let pk = PrimaryKey {
        name: None,
        columns: vec![id("id")],
        generated: None,
    };
    let fk = player().foreign_keys[0].clone();
    vec![
        ("create_table", Op::CreateTable(player())),
        (
            "create_table_in_schema",
            Op::CreateTable({
                let mut p = player();
                p.name = q("s.player");
                p.foreign_keys.clear();
                p
            }),
        ),
        (
            "rename_table",
            Op::RenameTable {
                from: t.clone(),
                to: id("players"),
                names_taken: Vec::new(),
            },
        ),
        (
            "add_column",
            Op::AddColumn {
                table: t.clone(),
                column: age.clone(),
            },
        ),
        (
            "rename_column",
            Op::RenameColumn {
                table: t.clone(),
                from: id("name"),
                to: id("full_name"),
                names_taken: Vec::new(),
            },
        ),
        (
            "drop_column",
            Op::DropColumn {
                table: t.clone(),
                column: id("age"),
            },
        ),
        (
            "alter_column_type",
            Op::AlterColumnType {
                table: t.clone(),
                column: age,
            },
        ),
        (
            "set_not_null",
            Op::SetNotNull {
                table: t.clone(),
                column: id("age"),
            },
        ),
        (
            "drop_not_null",
            Op::DropNotNull {
                table: t.clone(),
                column: id("age"),
            },
        ),
        (
            "add_primary_key",
            Op::AddPrimaryKey {
                table: t.clone(),
                key: pk,
            },
        ),
        (
            "drop_primary_key",
            Op::DropPrimaryKey {
                table: t.clone(),
                name: Ident::from_catalog("player_pkey"),
            },
        ),
        (
            "add_identity",
            Op::AddIdentity {
                table: t.clone(),
                column: id("id"),
            },
        ),
        (
            "drop_identity",
            Op::DropIdentity {
                table: t.clone(),
                column: id("id"),
            },
        ),
        (
            "add_foreign_key",
            Op::AddForeignKey {
                table: t.clone(),
                key: fk,
            },
        ),
        (
            "drop_foreign_key",
            Op::DropForeignKey {
                table: t.clone(),
                name: Ident::from_catalog("player_league_fkey"),
            },
        ),
        (
            "fill_column",
            Op::FillColumn {
                table: t.clone(),
                column: id("age"),
                value: Param::Int(0),
            },
        ),
        (
            "create_table_with_unique",
            Op::CreateTable({
                let mut p = player();
                p.foreign_keys.clear();
                p.unique_keys.push(unique(None, &["name"]));
                p
            }),
        ),
        (
            "add_unique",
            Op::AddUnique {
                table: t.clone(),
                key: unique(None, &["name"]),
            },
        ),
        (
            "drop_unique",
            Op::DropUnique {
                table: t.clone(),
                name: Ident::from_catalog("player_name_ukey"),
            },
        ),
        ("create_schema", Op::CreateSchema { schema: id("s") }),
        (
            "move_table",
            Op::MoveTable {
                from: t.clone(),
                to_schema: Some(id("s")),
            },
        ),
        (
            "move_table_to_default",
            Op::MoveTable {
                from: q("s.player"),
                to_schema: None,
            },
        ),
    ]
}

/// A UNIQUE on `columns`, named `name` (as a catalog reports it) or by the dialect.
pub(crate) fn unique(name: Option<&str>, columns: &[&str]) -> UniqueKey {
    UniqueKey {
        name: name.map(Ident::from_catalog),
        columns: columns.iter().map(|c| id(c)).collect(),
    }
}

/// `player` with Canyon's UNIQUE on `name` and a hand-made one on `age`.
fn with_uniques(mut t: TableDef) -> TableDef {
    t.unique_keys = vec![
        unique(Some("player_name_ukey"), &["name"]),
        unique(Some("UQ__player__1A2B3C4D"), &["age"]),
    ];
    t
}

/// The rebuild SQL Server uses for identity changes: `from` without identity → `player`.
pub(crate) fn rebuild_op_from(mut from: TableDef) -> Op {
    from.primary_key.as_mut().unwrap().generated = None;
    let to = player();
    let column_map = to
        .columns
        .iter()
        .map(|c| (c.name.clone(), c.name.clone()))
        .collect();
    Op::RebuildTable {
        from,
        to,
        column_map,
    }
}

pub(crate) fn rebuild_op() -> Op {
    rebuild_op_from(player())
}

/// The cases the happy-path fixtures miss: defaults where they get in the way, names
/// that need quoting, schemas. Each dialect snapshots all of them.
/// `collation` is a text collation as the dialect's catalog reports it.
pub(crate) fn edge_cases(
    raw_int: &str,
    raw_text: &str,
    collation: &str,
) -> Vec<(&'static str, Op, SchemaModel)> {
    let model = |t: TableDef| SchemaModel::from_tables(vec![t]).unwrap();
    let with_default = |col: usize, default: ColumnDefault| {
        let mut t = actual_player(raw_int, raw_text, None);
        t.columns[col].default = Some(default);
        t
    };
    let tricky_value = "it's \\ -- ; done";
    vec![
        (
            "add_identity_over_default",
            Op::AddIdentity {
                table: q("player"),
                column: id("id"),
            },
            model(with_default(0, expr("nextval('player_id_seq'::regclass)"))),
        ),
        (
            "set_not_null_with_literal_default",
            Op::SetNotNull {
                table: q("player"),
                column: id("age"),
            },
            model(with_default(
                2,
                named(literal(tricky_value), "DF_player_age"),
            )),
        ),
        (
            "alter_type_keeps_nullability",
            Op::AlterColumnType {
                table: q("player"),
                column: ColumnDef {
                    name: id("age"),
                    ty: Logical::Known(SqlType::BigInt),
                    nullable: false, // the desired side; the column is still NULL
                    default: None,
                    extra: ColumnExtra::default(),
                },
            },
            model(actual_player(raw_int, raw_text, None)),
        ),
        (
            "rebuild_keeps_defaults",
            rebuild_op_from(with_default(2, named(expr("((0))"), "DF_player_age"))),
            SchemaModel::default(),
        ),
        (
            "rename_table_with_odd_name",
            Op::RenameTable {
                from: QualifiedName {
                    schema: None,
                    name: Ident::from_catalog("we.ird]`\""),
                },
                to: id("players"),
                names_taken: Vec::new(),
            },
            SchemaModel::default(),
        ),
        (
            "rename_column_with_odd_names",
            Op::RenameColumn {
                table: QualifiedName {
                    schema: Some(Ident::from_catalog("my.s")),
                    name: Ident::from_catalog("we.ird"),
                },
                from: Ident::from_catalog("c]1"),
                to: id("c2"),
                names_taken: Vec::new(),
            },
            SchemaModel::default(),
        ),
        (
            "foreign_key_from_a_schema",
            Op::AddForeignKey {
                table: q("s.player"),
                key: player().foreign_keys[0].clone(),
            },
            SchemaModel::default(),
        ),
        (
            "drop_not_null_keeps_extras",
            Op::DropNotNull {
                table: q("player"),
                column: id("name"),
            },
            model(with_extras(
                actual_player(raw_int, raw_text, None),
                collation,
            )),
        ),
        (
            "alter_type_to_text_keeps_collation",
            Op::AlterColumnType {
                table: q("player"),
                column: desired("name", SqlType::Text { max_len: Some(200) }),
            },
            model(with_extras(
                actual_player(raw_int, raw_text, None),
                collation,
            )),
        ),
        (
            "alter_type_to_int_drops_collation",
            Op::AlterColumnType {
                table: q("player"),
                column: desired("name", SqlType::BigInt),
            },
            model(with_extras(
                actual_player(raw_int, raw_text, None),
                collation,
            )),
        ),
        (
            "generated_column_is_not_rewritten",
            Op::SetNotNull {
                table: q("player"),
                column: id("age"),
            },
            model({
                let mut t = actual_player(raw_int, raw_text, None);
                t.columns[2].extra.generated = true;
                t
            }),
        ),
        (
            "rebuild_keeps_collation",
            rebuild_op_from(with_extras(player(), collation)),
            SchemaModel::default(),
        ),
        (
            "rebuild_renamed_keeps_collation",
            {
                let mut from = with_extras(player(), collation);
                from.columns[1].name = id("nick");
                from.primary_key.as_mut().unwrap().generated = None;
                let to = player();
                let column_map = to
                    .columns
                    .iter()
                    .map(|c| {
                        let old = if c.name.as_str() == "name" {
                            id("nick")
                        } else {
                            c.name.clone()
                        };
                        (old, c.name.clone())
                    })
                    .collect();
                Op::RebuildTable {
                    from,
                    to,
                    column_map,
                }
            },
            SchemaModel::default(),
        ),
        (
            "rebuild_to_int_drops_collation",
            match rebuild_op_from(with_extras(player(), collation)) {
                Op::RebuildTable {
                    from,
                    mut to,
                    column_map,
                } => {
                    to.columns[1].ty = Logical::Known(SqlType::BigInt);
                    Op::RebuildTable {
                        from,
                        to,
                        column_map,
                    }
                }
                _ => unreachable!(),
            },
            SchemaModel::default(),
        ),
        (
            "rename_table_renames_canyon_uniques",
            Op::RenameTable {
                from: q("player"),
                to: id("players"),
                names_taken: Vec::new(),
            },
            model(with_uniques(actual_player(raw_int, raw_text, None))),
        ),
        (
            "rename_column_renames_canyon_uniques",
            Op::RenameColumn {
                table: q("player"),
                from: id("name"),
                to: id("nick"),
                names_taken: Vec::new(),
            },
            model(with_uniques(actual_player(raw_int, raw_text, None))),
        ),
        (
            "rebuild_adds_uniques_back",
            match rebuild_op_from(with_uniques(player())) {
                Op::RebuildTable {
                    from,
                    to: _,
                    column_map,
                } => Op::RebuildTable {
                    to: with_uniques(player()),
                    from,
                    column_map,
                },
                _ => unreachable!(),
            },
            SchemaModel::default(),
        ),
        (
            "set_not_null_keeps_on_update",
            Op::SetNotNull {
                table: q("stamp"),
                column: id("ts"),
            },
            model(stamp()),
        ),
        (
            "alter_timestamp_precision_moves_current_timestamp",
            Op::AlterColumnType {
                table: q("stamp"),
                column: desired("ts", SqlType::Timestamp { precision: 3 }),
            },
            model(stamp()),
        ),
        (
            "alter_timestamp_to_text_keeps_the_default",
            Op::AlterColumnType {
                table: q("stamp"),
                column: desired("ts", SqlType::Text { max_len: Some(40) }),
            },
            model(stamp()),
        ),
        (
            "rename_table_with_self_reference",
            Op::RenameTable {
                from: q("player"),
                to: id("players"),
                names_taken: Vec::new(),
            },
            model(with_captain(actual_player(raw_int, raw_text, None))),
        ),
        (
            "rename_table_keeps_fk_options",
            Op::RenameTable {
                from: q("player"),
                to: id("players"),
                names_taken: Vec::new(),
            },
            model({
                let mut t = actual_player(raw_int, raw_text, None);
                t.foreign_keys[0].extra.options = Some("ON DELETE CASCADE".into());
                t
            }),
        ),
        (
            "rename_column_with_canyon_fk",
            Op::RenameColumn {
                table: q("player"),
                from: id("league"),
                to: id("division"),
                names_taken: Vec::new(),
            },
            model(actual_player(raw_int, raw_text, None)),
        ),
        (
            "alter_text_with_literal_default_to_unbounded",
            Op::AlterColumnType {
                table: q("player"),
                column: desired("name", SqlType::Text { max_len: None }),
            },
            model(with_default(1, literal("x"))),
        ),
    ]
}

/// `player` with `captain`, a Canyon-named foreign key to its own `id`.
fn with_captain(mut t: TableDef) -> TableDef {
    let mut captain = t.columns[3].clone();
    captain.name = id("captain");
    t.columns.push(captain);
    t.foreign_keys.push(ForeignKey {
        name: Some(Ident::from_catalog("player_captain_fkey")),
        ..ForeignKey::new(vec![id("captain")], q("player"), vec![id("id")])
    });
    t
}

/// `name` with what a catalog reports besides its type: `collation` as the dialect's
/// catalog names it, and a comment.
fn with_extras(mut t: TableDef, collation: &str) -> TableDef {
    t.columns[1].extra = ColumnExtra {
        collation: Some(CatalogSql::new(collation)),
        comment: Some("it's \\ x".into()),
        ..ColumnExtra::default()
    };
    t
}

/// `stamp (ts datetime(6) NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6))`
/// as MySQL reports it (only MySQL has ON UPDATE; the others snapshot it all the same).
fn stamp() -> TableDef {
    let mut t = TableDef::builder("Stamp", "stamp")
        .column("ts", SqlType::Timestamp { precision: 6 }, true)
        .build()
        .unwrap();
    t.entity = None;
    let ts = &mut t.columns[0];
    ts.default = Some(expr("CURRENT_TIMESTAMP(6)"));
    ts.extra.on_update = Some(CatalogSql::new("CURRENT_TIMESTAMP(6)"));
    t
}

fn desired(name: &str, ty: SqlType) -> ColumnDef {
    ColumnDef {
        name: id(name),
        ty: Logical::Known(ty),
        nullable: false,
        default: None,
        extra: ColumnExtra::default(),
    }
}

/// One of each precheck, on `player`.
pub(crate) fn all_prechecks() -> Vec<(&'static str, crate::planning::diff::Precheck)> {
    use crate::dialect::{fk_names, uq_names};
    use crate::planning::diff::Precheck::*;
    use crate::planning::diff::{KeyNames, KeyValue};
    vec![
        ("table_has_rows", TableHasRows(q("player"))),
        (
            "non_null",
            NonNull {
                table: q("player"),
                columns: vec![id("league"), id("age")],
            },
        ),
        (
            "has_nulls",
            HasNulls {
                table: q("player"),
                column: id("age"),
            },
        ),
        (
            "out_of_range",
            OutOfRange {
                table: q("player"),
                column: id("age"),
                min: -128,
                max: 127,
            },
        ),
        (
            "longer_than",
            LongerThan {
                table: q("player"),
                column: id("name"),
                max_len: 50,
            },
        ),
        (
            "duplicates",
            Duplicates {
                table: q("player"),
                columns: vec![id("name"), id("age")],
            },
        ),
        (
            "unique_duplicates",
            UniqueDuplicates {
                table: q("player"),
                columns: vec![id("name"), id("age")],
            },
        ),
        (
            "orphans",
            Orphans {
                table: q("player"),
                columns: vec![id("league")],
                target: q("league"),
                target_columns: vec![id("id")],
            },
        ),
        (
            "filled_orphans",
            FilledOrphans {
                table: q("player"),
                target: q("league"),
                columns: vec![
                    (KeyValue::Column(id("season")), id("season")),
                    (
                        KeyValue::ColumnOrFill(id("division"), crate::op::Param::Text("a".into())),
                        id("division"),
                    ),
                    (KeyValue::Fill(crate::op::Param::Int(7)), id("id")),
                ],
            },
        ),
        (
            "name_taken",
            NameTaken {
                schema: None,
                table: q("player"),
                names: KeyNames::Canyon(uq_names(&q("player"), &[id("name")])),
                foreign_key: false,
                columns: Vec::new(),
            },
        ),
        (
            "name_taken_in_schema",
            NameTaken {
                schema: Some(id("sports")),
                table: q("sports.player"),
                names: KeyNames::Own(id("player_name_ukey")),
                foreign_key: false,
                columns: Vec::new(),
            },
        ),
        (
            "name_taken_by_a_foreign_key",
            NameTaken {
                schema: None,
                table: q("player"),
                names: KeyNames::Canyon(fk_names(&q("player"), &[id("league")])),
                foreign_key: true,
                columns: vec![id("league")],
            },
        ),
        (
            "name_taken_cut_with_a_hash",
            NameTaken {
                schema: None,
                table: q("player"),
                names: KeyNames::Canyon(fk_names(&q(&"t".repeat(60)), &[id("league")])),
                foreign_key: true,
                columns: Vec::new(),
            },
        ),
        ("masked_columns", MaskedColumns(q("player"))),
        (
            "zero_in_key",
            ZeroInKey {
                table: q("player"),
                column: id("id"),
            },
        ),
        ("row_count", RowCount(q("player"))),
        ("row_count_in_schema", RowCount(q("sports.player"))),
        ("row_estimate", RowEstimate(q("player"))),
        ("row_estimate_in_schema", RowEstimate(q("sports.player"))),
        ("no_references_grant", NoReferencesGrant(q("league"))),
        (
            "no_references_grant_in_schema",
            NoReferencesGrant(q("sports.league")),
        ),
    ]
}

pub(crate) fn show(s: &crate::op::Statement) -> String {
    format!(
        "{}\n  params: {:?}\n  transactional: {}",
        s.sql, s.params, s.transactional
    )
}
