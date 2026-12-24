//! What to change to bring a database to the model, and what stops it.

pub(crate) mod conflict;
pub(crate) mod decisions;
pub(crate) mod diff;
pub(crate) mod hidden;
pub(crate) mod names;
pub(crate) mod plan;
pub(crate) mod rename;
pub(crate) mod simulate;
pub mod validate;

#[cfg(test)]
mod proptests;

pub use conflict::{Conflict, Info, ModelIssue, NotRestorable, ShownType, Warning};
pub use decisions::Decisions;
pub use diff::{KeyNames, KeyValue, Precheck};
pub use plan::PrecheckResults;
pub use validate::{mysql_row_bytes, validate};

pub(crate) use crate::model::{sql_type_words, type_words};
pub(crate) use conflict::ConflictReport;
pub(crate) use diff::{Change, DiffOutput, Risk, diff};
pub(crate) use plan::{PlannedOp, finalize, phase};
pub(crate) use rename::{LegacyRow, Previous, previous_from_database, resolve};

use crate::dialect::DdlDialect;
use crate::model::{Ident, ModelError, QualifiedName, SchemaModel};
use crate::op::{NameChange, Op};
use conflict::push_new;
use diff::name_in_db;
use std::collections::{BTreeMap, BTreeSet};

/// What `prepare` found: the diff, the conflicts so far, and the checks to run on the database.
#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) diff: DiffOutput,
    /// From the validation, the renames and the diff. Pass them to `finalize` as they are.
    pub(crate) conflicts: Vec<Conflict>,
    pub(crate) prechecks: Vec<Precheck>,
    /// The desired model with the default schema as `None`. This goes into the snapshot.
    pub(crate) desired: SchemaModel,
    /// The decisions with the default schema as `None`, like the diff used them. Pass
    /// these to `finalize`.
    pub(crate) decisions: Decisions,
}

/// Validates, finds the renames, and compares the models. It collects every conflict
/// instead of stopping at the first one, so the report has all of them.
///
/// `default_schema` is the connection's (`public`, `dbo`, the MySQL database). A table in
/// it is the same as one without schema, in the desired model, the previous one and the
/// decisions. `existing_schemas` are the schemas the database has. The others the model
/// uses get a `CreateSchema`.
pub(crate) fn prepare<D: DdlDialect>(
    desired: &SchemaModel,
    actual: &SchemaModel,
    previous: &Previous,
    decisions: &Decisions,
    default_schema: &str,
    existing_schemas: &[Ident],
) -> Prepared {
    let decisions = normalise_decisions(decisions, default_schema);
    let stop = |conflicts, decisions| Prepared {
        diff: DiffOutput::default(),
        conflicts,
        prechecks: Vec::new(),
        desired: desired.clone(),
        decisions,
    };
    let case = schema_case(desired, default_schema);
    if !case.is_empty() {
        return stop(case, decisions);
    }
    let desired = match normalise(desired, default_schema) {
        Ok(m) => m,
        Err(e) => {
            return stop(
                vec![Conflict::InvalidModel(ModelIssue::Model(e))],
                decisions,
            );
        }
    };
    let previous = match normalise(previous.model(), default_schema) {
        Ok(m) if previous.is_snapshot() => Previous::Snapshot(m),
        Ok(m) => Previous::Synthesized(m),
        Err(e) => {
            let detail =
                format!("the previous model, with `{default_schema}` as the default schema: {e}");
            return stop(vec![Conflict::Internal(detail)], decisions);
        }
    };
    let (renames, from_renames) = resolve(previous.model(), &desired, actual, &decisions);
    let mut diff = diff(&desired, actual, &previous, &renames, &decisions);
    // We validate against the tables as this run's moves and renames leave them, so a
    // renamed target still has its UNIQUEs
    let mut conflicts = validate::<D>(&desired, &diff.after_renames);
    conflicts.extend(from_renames);
    let mut missing: Vec<&Ident> = (desired.tables.keys())
        .filter_map(|n| n.schema.as_ref())
        .filter(|s| !existing_schemas.contains(s))
        .collect();
    missing.sort();
    missing.dedup();
    let create: Vec<Change> = (missing.into_iter())
        .map(|schema| {
            Change::safe(Op::CreateSchema {
                schema: schema.clone(),
            })
        })
        .collect();
    diff.changes.splice(0..0, create);
    push_new(&mut conflicts, std::mem::take(&mut diff.conflicts));
    // Only keep the prechecks this backend needs: `ZeroInKey` where an identity gives a 0
    // a new number, `MaskedColumns` where the table is rebuilt. Where foreign key names
    // are per table, a new table's key can't find its name taken. On MySQL a rename
    // doesn't rename foreign keys (they're dropped and added back), so it doesn't need
    // the name check for them
    for change in &mut diff.changes {
        let rebuilds = D::needs_rebuild(&change.op);
        let rename = matches!(change.op, Op::RenameTable { .. } | Op::RenameColumn { .. });
        change.prechecks.retain(|p| match p {
            Precheck::ZeroInKey { .. } => D::IDENTITY_RENUMBERS_ZERO,
            Precheck::MaskedColumns(_) => rebuilds,
            Precheck::NameTaken {
                foreign_key: true, ..
            } if rename => !D::RENAMES_RECREATE_FOREIGN_KEYS,
            Precheck::NameTaken {
                table,
                foreign_key: true,
                ..
            } => !D::FK_NAMES_PER_TABLE || actual.table(table).is_some(),
            _ => true,
        });
    }
    let mut prechecks: Vec<Precheck> = diff
        .changes
        .iter()
        .flat_map(|c| c.prechecks.iter().cloned())
        .collect();
    if D::ADDING_FOREIGN_KEY_COPIES {
        prechecks.extend(add_back_prechecks(actual, &diff));
    }
    prechecks.sort();
    prechecks.dedup();
    Prepared {
        diff,
        conflicts,
        prechecks,
        desired,
        decisions,
    }
}

/// What the planner needs to know about a foreign key it may drop and add back, where an
/// add copies the table (MySQL): the rows of its table (a big copy asks first), and if we
/// can see that the login has `REFERENCES` on its target, under the name the target has
/// when the key is added (on MySQL grants stay with a name). We only know the keys once
/// the plan is made, so we ask about every key of a table a change touches, on either
/// side. A run with no changes asks nothing.
fn add_back_prechecks(actual: &SchemaModel, diff: &DiffOutput) -> Vec<Precheck> {
    let new_names: BTreeMap<&QualifiedName, &QualifiedName> = (diff.old_names.iter())
        .map(|(new, old)| (old, new))
        .collect();
    let mut touched = BTreeSet::new();
    for change in &diff.changes {
        if let Some(t) = change.op.table() {
            touched.insert(name_in_db(&diff.old_names, t));
        }
        if let Some(NameChange::Table { from, .. }) = change.op.name_change() {
            touched.insert(name_in_db(&diff.old_names, from));
        }
    }
    let mut out = Vec::new();
    for t in actual.tables.values() {
        for fk in &t.foreign_keys {
            if !touched.contains(&t.name) && !touched.contains(&fk.ref_table) {
                continue;
            }
            out.push(Precheck::RowEstimate(t.name.clone()));
            let target = new_names.get(&fk.ref_table).map_or(&fk.ref_table, |n| *n);
            out.push(Precheck::NoReferencesGrant(target.clone()));
        }
    }
    out
}

/// `n` with the default schema as `None`.
fn local(n: &QualifiedName, default_schema: &str) -> QualifiedName {
    QualifiedName {
        schema: n.schema.clone().filter(|s| s.as_str() != default_schema),
        name: n.name.clone(),
    }
}

/// The default schema becomes `None`, in table names and in foreign key targets, so a
/// table in it reads the same with or without the schema. If both `public.player` and
/// `player` are declared, it's the same table twice.
pub(crate) fn normalise(
    model: &SchemaModel,
    default_schema: &str,
) -> Result<SchemaModel, ModelError> {
    let tables = model.tables.values().cloned().map(|mut t| {
        t.name = local(&t.name, default_schema);
        for fk in &mut t.foreign_keys {
            fk.ref_table = local(&fk.ref_table, default_schema);
        }
        t
    });
    SchemaModel::from_tables(tables.collect())
}

/// Schemas written like the default one but in other case. One database would take them
/// as the default schema, another one as a new schema.
fn schema_case(model: &SchemaModel, default_schema: &str) -> Vec<Conflict> {
    let mut found: Vec<&Ident> = (model.tables.values())
        .flat_map(|t| {
            let targets = t.foreign_keys.iter().map(|fk| &fk.ref_table);
            std::iter::once(&t.name).chain(targets)
        })
        .filter_map(|n| n.schema.as_ref())
        .filter(|s| s.as_str() != default_schema && s.as_str().eq_ignore_ascii_case(default_schema))
        .collect();
    found.sort();
    found.dedup();
    found
        .into_iter()
        .map(|schema| {
            Conflict::InvalidModel(ModelIssue::SchemaCase {
                schema: schema.clone(),
                default: default_schema.to_owned(),
            })
        })
        .collect()
}

/// The table names in the answers, with the default schema as `None`.
fn normalise_decisions(decisions: &Decisions, default_schema: &str) -> Decisions {
    let l = |n: &QualifiedName| local(n, default_schema);
    let mut d = decisions.clone();
    d.confirmed = (decisions.confirmed.iter())
        .map(|key| {
            let mut key = key.clone();
            key.table = key.table.as_ref().map(l);
            // The target schema of a move
            if key.kind == "MoveTable" {
                key.name = key.name.filter(|s| s.as_str() != default_schema);
            }
            key
        })
        .collect();
    d.table_renames = (decisions.table_renames.iter())
        .map(|(old, new)| (l(old), new.as_ref().map(l)))
        .collect();
    d.column_renames = (decisions.column_renames.iter())
        .map(|((t, c), new)| ((l(t), c.clone()), new.clone()))
        .collect();
    d.fill_values = (decisions.fill_values.iter())
        .map(|((t, c), v)| ((l(t), c.clone()), v.clone()))
        .collect();
    d.tighten = (decisions.tighten.iter())
        .map(|(t, c)| (l(t), c.clone()))
        .collect();
    d
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use super::*;
    use crate::model::{Generated, TableDef, UniqueKey};
    use crate::test_support::q;
    use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
    use canyon_core::types::SqlType::*;

    #[test]
    fn prepare_then_finalize_returns_every_conflict() {
        let actual = SchemaModel::from_tables(vec![
            TableDef::builder("", "player")
                .column("id", Int, false)
                .primary_key(Some(Generated::Identity))
                .column("born", Date, true)
                .build()
                .unwrap(),
        ])
        .unwrap();
        let legacy = [LegacyRow {
            struct_name: "Player".into(),
            table: "player".into(),
        }];
        let previous = previous_from_database(&actual, &legacy);
        let desired = SchemaModel::from_tables(vec![
            TableDef::builder("Player", "player")
                .column("id", Int, false)
                .primary_key(Some(Generated::Identity))
                .column("score", Int, false)
                .build()
                .unwrap(),
            TableDef::builder("Match", "match")
                .column("id", Int, false)
                .primary_key(Some(Generated::Identity))
                .column("ghost", Int, true)
                .foreign_key("ghost", "id")
                .build()
                .unwrap(),
        ])
        .unwrap();
        let decisions = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);

        let prepared =
            prepare::<PgDialect>(&desired, &actual, &previous, &decisions, "public", &[]);
        assert_eq!(prepared.conflicts.len(), 2, "{:?}", prepared.conflicts);
        assert!(matches!(
            prepared.conflicts[0],
            Conflict::InvalidModel(ModelIssue::ForeignKeyTarget { .. })
        ));
        assert!(matches!(
            prepared.conflicts[1],
            Conflict::AmbiguousColumnRename { .. }
        ));
        // `match` is new, and on PostgreSQL its foreign key's name can't be taken
        assert_eq!(prepared.prechecks, [Precheck::TableHasRows(q("player"))]);

        let results = PrecheckResults::from(std::collections::BTreeMap::from([(
            Precheck::TableHasRows(q("player")),
            3,
        )]));
        let conflicts = prepared.conflicts.clone();
        let err = finalize::<PgDialect>(prepared.diff, &results, &prepared.decisions, conflicts)
            .unwrap_err();
        assert_eq!(err.len(), 3, "{err:?}");
        assert_eq!(err[..2], prepared.conflicts[..]);
        assert!(matches!(err[2], Conflict::NotNullOnTableWithRows { .. }));
    }
    fn player(schema: Option<&str>) -> TableDef {
        let mut b = TableDef::builder("Player", "player");
        if let Some(s) = schema {
            b = b.schema(s);
        }
        b.column("id", Int, false)
            .primary_key(Some(Generated::Identity))
            .build()
            .unwrap()
    }
    fn prepare_pg(desired: &SchemaModel, actual: &SchemaModel, existing: &[Ident]) -> Prepared {
        prepare::<PgDialect>(
            desired,
            actual,
            &previous_from_database(actual, &[]),
            &Decisions::default(),
            "public",
            existing,
        )
    }

    #[test]
    fn the_default_schema_is_the_same_as_none() {
        let mut actual = player(None);
        actual.primary_key.as_mut().unwrap().name = Some(crate::dialect::pk_name(&actual.name));
        actual.entity = None;
        let actual = SchemaModel::from_tables(vec![actual]).unwrap();
        let desired = SchemaModel::from_tables(vec![player(Some("public"))]).unwrap();
        let prepared = prepare_pg(&desired, &actual, &[]);
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        assert!(
            prepared.diff.changes.is_empty(),
            "{:?}",
            prepared.diff.changes
        );
    }

    #[test]
    fn a_table_with_and_without_the_default_schema_is_declared_twice() {
        // A second entity. `from_tables` only rejects the same name twice, and
        // `public.player` and `player` are two names
        let mut other = player(None);
        other.entity = Some("Other".into());
        let desired = SchemaModel::from_tables(vec![player(Some("public")), other]).unwrap();
        let prepared = prepare_pg(&desired, &SchemaModel::default(), &[]);
        assert!(prepared.diff.changes.is_empty());
        assert!(
            matches!(
                &prepared.conflicts[..],
                [Conflict::InvalidModel(ModelIssue::Model(
                    crate::model::ModelError::DuplicateTable(t)
                ))] if t == "player"
            ),
            "{:?}",
            prepared.conflicts
        );
    }

    #[test]
    fn a_missing_schema_is_created_before_its_tables() {
        let desired = SchemaModel::from_tables(vec![
            player(Some("s")),
            TableDef::builder("League", "league")
                .schema("a")
                .column("id", Int, false)
                .build()
                .unwrap(),
            TableDef::builder("Team", "team")
                .schema("old")
                .column("id", Int, false)
                .build()
                .unwrap(),
        ])
        .unwrap();
        let actual = SchemaModel::default();
        let prepared = prepare_pg(&desired, &actual, &[Ident::new("old").unwrap()]);
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        let plan = finalize::<PgDialect>(
            prepared.diff,
            &PrecheckResults::default(),
            &prepared.decisions,
            prepared.conflicts,
        )
        .unwrap();
        let lines: Vec<(u8, String)> = plan
            .ops
            .iter()
            .map(|p| (p.phase, p.op.describe()))
            .collect();
        assert_eq!(
            lines,
            [
                (0, "create schema a".to_string()),
                (0, "create schema s".to_string()),
                (3, "create table a.league".to_string()),
                (3, "create table old.team".to_string()),
                (3, "create table s.player".to_string()),
            ]
        );
    }
    fn nick(schema: Option<&str>, column: &str) -> TableDef {
        let mut b = TableDef::builder("Player", "player");
        if let Some(s) = schema {
            b = b.schema(s);
        }
        b.column("id", Int, false)
            .primary_key(None)
            .column(column, Text { max_len: None }, true)
            .build()
            .unwrap()
    }

    #[test]
    fn a_snapshot_with_the_default_schema_is_normalised_too() {
        let previous = Previous::Snapshot(
            SchemaModel::from_tables(vec![nick(Some("public"), "nick")]).unwrap(),
        );
        let mut have = nick(None, "nick");
        have.entity = None;
        have.primary_key.as_mut().unwrap().name = Some(crate::dialect::pk_name(&have.name));
        let actual = SchemaModel::from_tables(vec![have]).unwrap();
        let desired = SchemaModel::from_tables(vec![nick(None, "name")]).unwrap();
        let prepared = prepare::<PgDialect>(
            &desired,
            &actual,
            &previous,
            &Decisions::default(),
            "public",
            &[],
        );
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        let ops: Vec<String> = (prepared.diff.changes.iter())
            .map(|c| c.op.describe())
            .collect();
        assert_eq!(ops, ["rename column player.nick to name"]);
    }

    #[test]
    fn prepared_desired_has_the_default_schema_as_none() {
        let desired = SchemaModel::from_tables(vec![player(Some("public"))]).unwrap();
        let prepared = prepare_pg(&desired, &SchemaModel::default(), &[]);
        assert_eq!(
            prepared.desired.tables.keys().collect::<Vec<_>>(),
            [&q("player")]
        );
    }

    #[test]
    fn the_default_schema_in_another_case_is_a_conflict() {
        let desired = SchemaModel::from_tables(vec![player(Some("PUBLIC"))]).unwrap();
        let prepared = prepare_pg(&desired, &SchemaModel::default(), &[]);
        assert!(prepared.diff.changes.is_empty());
        assert_eq!(
            prepared.conflicts,
            [Conflict::InvalidModel(ModelIssue::SchemaCase {
                schema: Ident::new("PUBLIC").unwrap(),
                default: "public".into(),
            })]
        );
    }

    /// `details` (with a hand-made UNIQUE on `code`) as the database has it, and the
    /// entities: `Details` on `table` with `column`, and `Entry` with a foreign key to it.
    fn fk_to_a_renamed_target(table: &str, column: &str) -> (SchemaModel, SchemaModel, Previous) {
        let details = |entity: Option<&str>, table: &str, column: &str| {
            let mut t = TableDef::builder(entity.unwrap_or(""), table)
                .column("id", Int, false)
                .primary_key(Some(Generated::Identity))
                .column(column, BigInt, false)
                .build()
                .unwrap();
            t.entity = entity.map(Into::into);
            t
        };
        let mut have = details(None, "details", "code");
        have.primary_key.as_mut().unwrap().name = Some(crate::dialect::pk_name(&have.name));
        have.unique_keys.push(UniqueKey {
            name: Some(Ident::new("details_code_hand").unwrap()),
            columns: vec![Ident::new("code").unwrap()],
        });
        let actual = SchemaModel::from_tables(vec![have]).unwrap();
        let previous = Previous::Snapshot(
            SchemaModel::from_tables(vec![details(Some("Details"), "details", "code")]).unwrap(),
        );
        let entry = TableDef::builder("Entry", "entry")
            .column("id", Int, false)
            .primary_key(Some(Generated::Identity))
            .column("details_code", BigInt, false)
            .foreign_key(table, column)
            .build()
            .unwrap();
        let desired =
            SchemaModel::from_tables(vec![details(Some("Details"), table, column), entry]).unwrap();
        (desired, actual, previous)
    }

    #[test]
    fn a_foreign_key_to_a_renamed_table_keeps_its_hand_made_unique() {
        let (desired, actual, previous) = fk_to_a_renamed_target("details_v2", "code");
        let mut decisions = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        (decisions.table_renames).insert(q("public.details"), Some(q("public.details_v2")));
        let prepared =
            prepare::<PgDialect>(&desired, &actual, &previous, &decisions, "public", &[]);
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        let ops: Vec<String> = (prepared.diff.changes.iter())
            .map(|c| c.op.describe())
            .collect();
        assert_eq!(ops[0], "rename table details to details_v2", "{ops:?}");
    }

    #[test]
    fn a_foreign_key_to_a_renamed_column_keeps_its_hand_made_unique() {
        let (desired, actual, previous) = fk_to_a_renamed_target("details", "ext_code");
        let mut decisions = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        decisions.column_renames.insert(
            (q("public.details"), Ident::new("code").unwrap()),
            Some(Ident::new("ext_code").unwrap()),
        );
        let prepared =
            prepare::<PgDialect>(&desired, &actual, &previous, &decisions, "public", &[]);
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        let ops: Vec<String> = (prepared.diff.changes.iter())
            .map(|c| c.op.describe())
            .collect();
        assert_eq!(ops[0], "rename column details.code to ext_code", "{ops:?}");
    }

    #[test]
    fn answers_with_the_default_schema_are_normalised() {
        // Nothing in common, so only the answer makes it a rename
        let a = TableDef::builder("A", "a")
            .column("x", Int, true)
            .build()
            .unwrap();
        let b = TableDef::builder("B", "b")
            .column("y", Date, true)
            .build()
            .unwrap();
        let mut have = a.clone();
        have.entity = None;
        let actual = SchemaModel::from_tables(vec![have]).unwrap();
        let previous = Previous::Snapshot(SchemaModel::from_tables(vec![a]).unwrap());
        let desired = SchemaModel::from_tables(vec![b]).unwrap();
        let mut decisions = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        decisions
            .table_renames
            .insert(q("public.a"), Some(q("public.b")));
        decisions.column_renames.insert(
            (q("public.b"), Ident::new("x").unwrap()),
            Some(Ident::new("y").unwrap()),
        );
        let prepared =
            prepare::<PgDialect>(&desired, &actual, &previous, &decisions, "public", &[]);
        let ops: Vec<String> = (prepared.diff.changes.iter())
            .map(|c| c.op.describe())
            .collect();
        assert_eq!(
            ops[..2],
            ["rename table a to b", "rename column b.x to y"],
            "{ops:?}"
        );
    }

    #[test]
    fn confirmations_with_the_default_schema_are_normalised() {
        let mut have = player(None);
        have.entity = None;
        have.primary_key.as_mut().unwrap().name = Some(crate::dialect::pk_name(&have.name));
        have.columns.push(nick(None, "nick").columns.remove(1));
        let actual = SchemaModel::from_tables(vec![have]).unwrap();
        let desired = SchemaModel::from_tables(vec![player(None)]).unwrap();
        let drop = Op::DropColumn {
            table: q("public.player"),
            column: Ident::new("nick").unwrap(),
        };
        let mut decisions = Decisions::default();
        decisions.confirmed.insert(drop.confirm_key());
        let prepared = prepare::<PgDialect>(
            &desired,
            &actual,
            &previous_from_database(&actual, &[]),
            &decisions,
            "public",
            &[],
        );
        let local = Op::DropColumn {
            table: q("player"),
            column: Ident::new("nick").unwrap(),
        };
        assert!(prepared.decisions.allows(&local));
        let plan = finalize::<PgDialect>(
            prepared.diff,
            &PrecheckResults::default(),
            &prepared.decisions,
            prepared.conflicts,
        )
        .unwrap_or_else(|c| panic!("{c:?}"));
        let ops: Vec<String> = plan.ops.iter().map(|p| p.op.describe()).collect();
        assert_eq!(ops, ["drop column player.nick"]);
    }

    #[cfg(all(feature = "mysql", feature = "postgres"))]
    #[test]
    fn mysql_asks_about_the_keys_a_plan_may_add_back() {
        use crate::planning::Previous;
        use canyon_core::query::querybuilder::syntax::dialect::{MySql, PgDialect};
        use canyon_core::types::SqlType::Int;
        let table = |name: &str, fk: Option<&str>| {
            let mut b = TableDef::builder("", name)
                .column("id", Int, false)
                .primary_key(None);
            if let Some(target) = fk {
                b = b.column("other", Int, true).foreign_key(target, "id");
            }
            crate::test_support::introspected(b.build().unwrap())
        };
        // `b` points to `a` and `c` to `d`. Only `a` changes (renamed to `a2`)
        let actual = SchemaModel::from_tables(vec![
            table("a", None),
            table("b", Some("a")),
            table("c", Some("d")),
            table("d", None),
        ])
        .unwrap();
        let mut renamed = table("a", None);
        renamed.name = q("a2");
        renamed.entity = Some("A".into());
        let mut want: Vec<TableDef> = actual
            .tables
            .values()
            .filter(|t| t.name != q("a"))
            .cloned()
            .collect();
        want.push(renamed);
        for t in &mut want {
            t.entity.get_or_insert_with(|| t.name.name.to_string());
            for fk in &mut t.foreign_keys {
                if fk.ref_table == q("a") {
                    fk.ref_table = q("a2");
                }
                fk.name = None;
            }
        }
        let desired = SchemaModel::from_tables(want).unwrap();
        let mut d = Decisions::default();
        d.table_renames.insert(q("a"), Some(q("a2")));
        let asked = |p: &Prepared| -> Vec<Precheck> {
            (p.prechecks.iter())
                .filter(|p| matches!(p, Precheck::RowEstimate(_) | Precheck::NoReferencesGrant(_)))
                .cloned()
                .collect()
        };
        let previous = Previous::Synthesized(actual.clone());
        let mysql = prepare::<MySql>(&desired, &actual, &previous, &d, "main", &[]);
        assert_eq!(
            asked(&mysql),
            [
                Precheck::RowEstimate(q("b")),
                Precheck::NoReferencesGrant(q("a2")),
            ]
        );
        let pg = prepare::<PgDialect>(&desired, &actual, &previous, &d, "public", &[]);
        assert_eq!(asked(&pg), []);
    }
}
