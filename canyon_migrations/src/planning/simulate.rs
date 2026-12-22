//! Ops applied to a model in memory: the property tests' oracle, and the SQL Server rebuild's source.

use super::diff::{rename_column_in_model, rename_table_in, retarget_references};
use crate::dialect::DdlDialect;
use crate::dialect::{Follow, FollowedKey, KeyKind, followed_with, pk_name_after, restated};
use crate::dialect::{fk_name_of, uq_name_of};
use crate::model::{
    Backs, Compat, ForeignKey, Generated, Ident, Logical, QualifiedName, SchemaModel, TableDef,
    compat, same_columns,
};
use crate::op::Op;

/// What a backend does that the simulation follows: what a table or column rename does
/// to the names of the keys Canyon named after them, and which keys can hold a foreign
/// key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rules {
    pub follow: Follow,
    /// The keys a new foreign key can be added on.
    pub adds: Backs,
    /// The keys a foreign key may be using: no database drops one while it does.
    pub drops: Backs,
}

impl Rules {
    /// PostgreSQL's and SQL Server's, with names per schema (the stricter scope).
    pub const STRICTEST: Self = Self {
        follow: Follow::STRICTEST,
        adds: Backs::Exact,
        drops: Backs::Exact,
    };

    /// The rules of the dialect `D`.
    pub fn of<D: DdlDialect>() -> Self {
        Self {
            follow: Follow::of::<D>(),
            adds: Backs::adding::<D>(),
            drops: Backs::dropping::<D>(),
        }
    }

    /// The rules of `D` for ops that already ran: the database took every add, so one on
    /// the left part of a key (MySQL 8.0) counts.
    pub fn ran<D: DdlDialect>() -> Self {
        let rules = Self::of::<D>();
        Self {
            adds: rules.drops,
            ..rules
        }
    }
}

/// Applies `ops` in order, the way PostgreSQL and SQL Server would (foreign keys follow
/// renames; their names per schema, the stricter of the two). `Err` names the op that
/// failed.
pub fn apply_in_memory<'a>(
    model: &SchemaModel,
    ops: impl IntoIterator<Item = &'a Op>,
) -> Result<SchemaModel, String> {
    apply_in_memory_with(model, ops, Rules::STRICTEST)
}

/// [`apply_in_memory`] the way `D` does it.
pub fn apply_in_memory_for<'a, D: DdlDialect>(
    model: &SchemaModel,
    ops: impl IntoIterator<Item = &'a Op>,
) -> Result<SchemaModel, String> {
    apply_in_memory_with(model, ops, Rules::of::<D>())
}

/// [`apply_in_memory`] with the backend's rules spelled out (MySQL can't rename a foreign
/// key: the plan drops the ones it renames before the renames, and any other keeps its
/// name).
pub(crate) fn apply_in_memory_with<'a>(
    model: &SchemaModel,
    ops: impl IntoIterator<Item = &'a Op>,
    rules: Rules,
) -> Result<SchemaModel, String> {
    let mut m = model.clone();
    for op in ops {
        apply_op(&mut m, op, rules)?;
    }
    Ok(m)
}

/// Applies `op` to `m` in place. `Err` names the op; `m` is then as it was.
pub(crate) fn apply_op(m: &mut SchemaModel, op: &Op, rules: Rules) -> Result<(), String> {
    apply_one(m, op, rules).map_err(|e| format!("{}: {e}", op.describe()))
}

/// Gives the keys of `t` the names a rename gave them (`followed_keys`), and the
/// primary key named after `from` the one for `to`.
fn rename_keys(t: &mut TableDef, renamed: &[FollowedKey], from: Option<&QualifiedName>) {
    if let Some(from) = from
        && let Some(pk) = t.primary_key.as_mut()
        && let Some(name) = &pk.name
    {
        pk.name = Some(pk_name_after(name, from, &t.name));
    }
    let new_name = |kind: KeyKind, name: &Option<Ident>| {
        (renamed.iter())
            .find(|(k, old, _)| *k == kind && name.as_ref() == Some(old))
            .map(|(_, _, new)| new.clone())
    };
    for fk in &mut t.foreign_keys {
        if let Some(new) = new_name(KeyKind::ForeignKey, &fk.name) {
            fk.name = Some(new);
        }
    }
    for u in &mut t.unique_keys {
        if let Some(new) = new_name(KeyKind::Unique, &u.name) {
            u.name = Some(new);
        }
    }
}

/// The target of `fk` has a key that can hold it (`backs`). A target the model doesn't
/// have (another schema) isn't checked.
fn check_target(m: &SchemaModel, fk: &ForeignKey, backs: Backs) -> Result<(), String> {
    match m.table(&fk.ref_table) {
        Some(target) if !target.backs(&fk.ref_columns, backs) => {
            Err(format!("`{}` has no key on those columns", fk.ref_table))
        }
        _ => Ok(()),
    }
}

/// Every `Err` comes before the first change to `m`: callers of [`apply_op`]
/// (`follow_renames`) go on with `m` after an error.
fn apply_one(m: &mut SchemaModel, op: &Op, rules: Rules) -> Result<(), String> {
    match op {
        Op::CreateSchema { .. } | Op::FillColumn { .. } => {}
        Op::CreateTable(t) => {
            if m.tables.contains_key(&t.name) {
                return Err("table exists".into());
            }
            m.tables.insert(t.name.clone(), t.clone());
        }
        Op::RenameTable { from, to, .. } => {
            let new = QualifiedName {
                schema: from.schema.clone(),
                name: to.clone(),
            };
            if m.tables.contains_key(&new) {
                return Err("table exists".into());
            }
            let renamed = followed_with(m, op, rules.follow);
            if !rename_table_in(m, from, &new) {
                return Err("no such table".into());
            }
            if let Some(t) = m.tables.get_mut(&new) {
                rename_keys(t, &renamed, Some(from));
            }
        }
        Op::MoveTable { from, to_schema } => {
            let new = QualifiedName {
                schema: to_schema.clone(),
                name: from.name.clone(),
            };
            if new != *from && m.tables.contains_key(&new) {
                return Err("table exists".into());
            }
            let mut t = m.tables.remove(from).ok_or("no such table")?;
            t.name = new.clone();
            m.tables.insert(new.clone(), t);
            retarget_references(m, from, &new);
        }
        Op::DropTable(name) => {
            m.tables.remove(name).ok_or("no such table")?;
        }
        Op::RebuildTable { from, to, .. } => {
            if m.tables.remove(&from.name).is_none() {
                return Err("no such table".into());
            }
            m.tables.insert(to.name.clone(), to.clone());
        }
        // A Canyon name follows the column, as the dialects rename it (not a MySQL
        // foreign key)
        Op::RenameColumn {
            table, from, to, ..
        } => {
            let renamed = followed_with(m, op, rules.follow);
            if !rename_column_in_model(m, table, from, to) {
                return Err("no such column, or the new name is taken".into());
            }
            if let Some(t) = m.tables.get_mut(table) {
                rename_keys(t, &renamed, None);
            }
        }
        // A foreign key needs a key on its target; no database drops one it uses
        Op::AddForeignKey { table, key } => {
            check_target(m, key, rules.adds)?;
            let t = m.tables.get_mut(table).ok_or("no such table")?;
            apply_to_table(t, op)?;
        }
        Op::DropPrimaryKey { table, .. } | Op::DropUnique { table, .. } => {
            let t = m.table(table).ok_or("no such table")?;
            let columns = match op {
                Op::DropUnique { name, .. } => (t.unique_keys.iter())
                    .find(|u| uq_name_of(table, u) == *name)
                    .map(|u| u.columns.clone()),
                _ => t.primary_key.as_ref().map(|pk| pk.columns.clone()),
            };
            if let Some(columns) = columns
                && let Some(user) = (m.tables.values()).find(|t| {
                    (t.foreign_keys.iter()).any(|fk| {
                        fk.ref_table == *table && rules.drops.covers(&columns, &fk.ref_columns)
                    })
                })
            {
                return Err(format!("a foreign key of `{}` uses the key", user.name));
            }
            let t = m.tables.get_mut(table).ok_or("no such table")?;
            apply_to_table(t, op)?;
        }
        _ => {
            let name = op.table().ok_or("op without a table")?;
            let t = m.tables.get_mut(name).ok_or("no such table")?;
            apply_to_table(t, op)?;
        }
    }
    Ok(())
}

fn apply_to_table(t: &mut TableDef, op: &Op) -> Result<(), String> {
    match op {
        Op::AddColumn { column, .. } => {
            if t.columns.iter().any(|c| c.name == column.name) {
                return Err("column exists".into());
            }
            t.columns.push(column.clone());
        }
        // SQL Server refuses it, PostgreSQL drops the constraint silently: the plan
        // drops the uniques first
        Op::DropColumn { column, .. } => {
            if let Some(u) = t.unique_keys.iter().find(|u| u.columns.contains(column)) {
                return Err(format!(
                    "the column is in the UNIQUE `{}`",
                    uq_name_of(&t.name, u)
                ));
            }
            let before = t.columns.len();
            t.columns.retain(|c| &c.name != column);
            if t.columns.len() == before {
                return Err("no such column".into());
            }
        }
        // The type only, never the nullability. Restated like the dialects do: no
        // collation on a non-text type, `ON UPDATE` only on a timestamp
        Op::AlterColumnType { column, .. } => {
            let c = t
                .columns
                .iter_mut()
                .find(|c| c.name == column.name)
                .ok_or("no such column")?;
            match &column.ty {
                Logical::Known(ty) => *c = restated(c, *ty),
                Logical::Other(_) => c.ty = column.ty.clone(),
            }
        }
        Op::SetNotNull { column, .. } | Op::DropNotNull { column, .. } => {
            let c = t
                .columns
                .iter_mut()
                .find(|c| &c.name == column)
                .ok_or("no such column")?;
            c.nullable = matches!(op, Op::DropNotNull { .. });
        }
        Op::AddPrimaryKey { key, .. } => t.primary_key = Some(key.clone()),
        Op::DropPrimaryKey { .. } => t.primary_key = None,
        Op::AddIdentity { .. } | Op::DropIdentity { .. } => {
            let pk = t.primary_key.as_mut().ok_or("no primary key")?;
            pk.generated = matches!(op, Op::AddIdentity { .. }).then_some(Generated::Identity);
        }
        Op::AddForeignKey { key, .. } => t.foreign_keys.push(key.clone()),
        Op::DropForeignKey { name, .. } => {
            let before = t.foreign_keys.len();
            let table_name = t.name.clone();
            // A key with a name goes by it only: MySQL leaves Canyon's names behind
            t.foreign_keys
                .retain(|fk| fk_name_of(&table_name, fk) != *name);
            if t.foreign_keys.len() == before {
                return Err("no such foreign key".into());
            }
        }
        Op::AddUnique { key, .. } => {
            let name = uq_name_of(&t.name, key);
            if t.unique_keys.iter().any(|u| uq_name_of(&t.name, u) == name) {
                return Err(format!("a UNIQUE named `{name}` exists"));
            }
            t.unique_keys.push(key.clone());
        }
        Op::DropUnique { name, .. } => {
            let before = t.unique_keys.len();
            let table_name = t.name.clone();
            t.unique_keys
                .retain(|u| uq_name_of(&table_name, u) != *name);
            if t.unique_keys.len() == before {
                return Err("no such unique".into());
            }
        }
        Op::CreateSchema { .. }
        | Op::FillColumn { .. }
        | Op::CreateTable(_)
        | Op::RenameTable { .. }
        | Op::MoveTable { .. }
        | Op::DropTable(_)
        | Op::RebuildTable { .. }
        | Op::RenameColumn { .. } => return Err(format!("{} isn't a column op", op.kind())),
    }
    Ok(())
}

/// `result` meets `desired`: same tables (desired in result), same column names, types
/// compatible (not `Incompatible`), same nullability, same PK columns and identity, same
/// FKs by structure, every desired UNIQUE by columns (others may stay: hand-made ones).
pub fn satisfies(result: &SchemaModel, desired: &SchemaModel) -> Result<(), String> {
    for want in desired.tables.values() {
        let t = &want.name;
        let have = result.table(t).ok_or_else(|| format!("{t}: missing"))?;
        for wc in &want.columns {
            let hc = have
                .columns
                .iter()
                .find(|c| c.name == wc.name)
                .ok_or_else(|| format!("{t}.{}: missing", wc.name))?;
            if let Logical::Known(field) = &wc.ty
                && compat(&hc.ty, *field) == Compat::Incompatible
            {
                return Err(format!(
                    "{t}.{}: {:?} doesn't hold {field:?}",
                    wc.name, hc.ty
                ));
            }
            if hc.nullable != wc.nullable {
                return Err(format!(
                    "{t}.{}: nullable {} vs {}",
                    wc.name, hc.nullable, wc.nullable
                ));
            }
        }
        if have.columns.len() != want.columns.len() {
            return Err(format!(
                "{t}: {} columns, {} wanted",
                have.columns.len(),
                want.columns.len()
            ));
        }
        let pk = |x: &TableDef| {
            x.primary_key
                .as_ref()
                .map(|p| (p.columns.clone(), p.generated))
        };
        if pk(have) != pk(want) {
            return Err(format!("{t}: primary key {:?} vs {:?}", pk(have), pk(want)));
        }
        for fk in &want.foreign_keys {
            let found = have.foreign_keys.iter().any(|h| h.same_structure(fk));
            if !found {
                return Err(format!("{t}: foreign key {:?} missing", fk.columns));
            }
        }
        if have.foreign_keys.len() != want.foreign_keys.len() {
            return Err(format!(
                "{t}: {} foreign keys, {} wanted",
                have.foreign_keys.len(),
                want.foreign_keys.len()
            ));
        }
        for u in &want.unique_keys {
            if !(have.unique_keys.iter()).any(|h| same_columns(&h.columns, &u.columns)) {
                return Err(format!("{t}: UNIQUE {:?} missing", u.columns));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::{fk_name, pk_name};
    use crate::model::{ColumnDef, ForeignKey, ForeignKeyExtra, Ident, PrimaryKey, UniqueKey};
    use crate::planning::test_support::{id, q};
    use canyon_core::types::SqlType;

    fn col(name: &str, ty: SqlType, nullable: bool) -> ColumnDef {
        TableDef::builder("E", "x")
            .column(name, ty, nullable)
            .build()
            .unwrap()
            .columns
            .remove(0)
    }
    fn model(tables: Vec<TableDef>) -> SchemaModel {
        SchemaModel::from_tables(tables).unwrap()
    }
    fn base() -> SchemaModel {
        model(vec![
            TableDef::builder("P", "parent")
                .column("id", SqlType::Int, false)
                .primary_key(None)
                .build()
                .unwrap(),
            TableDef::builder("C", "child")
                .column("id", SqlType::Int, false)
                .primary_key(None)
                .column("pid", SqlType::Int, false)
                .foreign_key("parent", "id")
                .build()
                .unwrap(),
        ])
    }
    fn apply(m: &SchemaModel, op: Op) -> Result<SchemaModel, String> {
        apply_in_memory(m, &[op])
    }
    fn child(m: &SchemaModel) -> &TableDef {
        m.table(&q("child")).unwrap()
    }

    #[test]
    fn create_table_and_duplicate() {
        let t = TableDef::builder("N", "new")
            .column("a", SqlType::Int, true)
            .build()
            .unwrap();
        let m = apply(&base(), Op::CreateTable(t.clone())).unwrap();
        assert!(m.table(&q("new")).is_some());
        assert!(apply(&m, Op::CreateTable(t)).is_err());
    }

    #[test]
    fn schema_and_fill_have_no_effect() {
        let m = base();
        let ops = [
            Op::CreateSchema { schema: id("s") },
            Op::FillColumn {
                table: q("child"),
                column: id("pid"),
                value: crate::op::Param::Int(0),
            },
        ];
        assert_eq!(apply_in_memory(&m, &ops).unwrap(), m);
    }

    fn with_slug_unique(name: Option<&str>) -> SchemaModel {
        let mut m = base();
        let t = m.tables.get_mut(&q("child")).unwrap();
        t.unique_keys.push(UniqueKey {
            name: name.map(Ident::from_catalog),
            columns: vec![id("pid")],
        });
        m
    }

    #[test]
    fn unique_ops() {
        let key = UniqueKey {
            name: None,
            columns: vec![id("pid")],
        };
        let add = Op::AddUnique {
            table: q("child"),
            key: key.clone(),
        };
        let m = apply(&base(), add.clone()).unwrap();
        assert_eq!(child(&m).unique_keys, [key]);
        assert!(apply(&m, add).is_err(), "the same name twice");
        // A unique the dialect named goes by that name
        let drop = |name: &str| Op::DropUnique {
            table: q("child"),
            name: Ident::from_catalog(name),
        };
        let m = apply(&m, drop("child_pid_ukey")).unwrap();
        assert!(child(&m).unique_keys.is_empty());
        assert!(apply(&m, drop("child_pid_ukey")).is_err());
        let m = with_slug_unique(Some("hand"));
        assert!(
            child(&apply(&m, drop("hand")).unwrap())
                .unique_keys
                .is_empty()
        );
    }

    #[test]
    fn a_column_a_unique_uses_cant_be_dropped() {
        let drop = Op::DropColumn {
            table: q("child"),
            column: id("pid"),
        };
        assert!(apply(&with_slug_unique(Some("hand")), drop.clone()).is_err());
        assert!(apply(&base(), drop).is_ok());
    }

    #[test]
    fn renames_carry_unique_columns_and_canyon_names() {
        let mut m = with_slug_unique(Some("child_pid_ukey"));
        let t = m.tables.get_mut(&q("child")).unwrap();
        t.unique_keys.push(UniqueKey {
            name: Some(Ident::from_catalog("hand")),
            columns: vec![id("id")],
        });
        let m = apply_in_memory(
            &m,
            &[
                Op::RenameTable {
                    from: q("child"),
                    to: id("kid"),
                    names_taken: Vec::new(),
                },
                Op::RenameColumn {
                    table: q("kid"),
                    from: id("pid"),
                    to: id("parent"),
                    names_taken: Vec::new(),
                },
            ],
        )
        .unwrap();
        let names: Vec<_> = (m.table(&q("kid")).unwrap().unique_keys.iter())
            .map(|u| (u.name.clone().unwrap().to_string(), u.columns.clone()))
            .collect();
        assert_eq!(
            names,
            [
                ("kid_parent_ukey".to_owned(), vec![id("parent")]),
                ("hand".to_owned(), vec![id("id")])
            ]
        );
    }

    #[test]
    fn foreign_keys_need_a_key_and_keep_it() {
        let fk = |column: &str| Op::AddForeignKey {
            table: q("child"),
            key: ForeignKey {
                name: Some(id("child_x_fkey")),
                columns: vec![id("id")],
                ref_table: q("child"),
                ref_columns: vec![id(column)],
                extra: ForeignKeyExtra::default(),
            },
        };
        assert!(apply(&base(), fk("pid")).is_err(), "no key on `pid`");
        assert!(apply(&with_slug_unique(Some("hand")), fk("pid")).is_ok());
        assert!(apply(&base(), fk("id")).is_ok());
        // No database drops a key a foreign key uses
        let drop_pk = Op::DropPrimaryKey {
            table: q("parent"),
            name: id("parent_pkey"),
        };
        assert!(apply(&base(), drop_pk.clone()).is_err());
        let m = apply(
            &base(),
            Op::DropForeignKey {
                table: q("child"),
                name: id("child_pid_fkey"),
            },
        )
        .unwrap();
        assert!(apply(&m, drop_pk).is_ok());
        let m = apply(&with_slug_unique(Some("hand")), fk("pid")).unwrap();
        let drop_unique = Op::DropUnique {
            table: q("child"),
            name: Ident::from_catalog("hand"),
        };
        assert!(apply(&m, drop_unique).is_err());
    }

    #[test]
    fn a_key_on_the_left_part_of_an_index_needs_the_prefix_rule() {
        let mut m = base();
        let t = m.tables.get_mut(&q("child")).unwrap();
        t.unique_keys.push(UniqueKey {
            name: Some(id("pair")),
            columns: vec![id("pid"), id("id")],
        });
        let add = Op::AddForeignKey {
            table: q("child"),
            key: ForeignKey::new(vec![id("id")], q("child"), vec![id("pid")]),
        };
        assert!(apply(&m, add.clone()).is_err(), "PostgreSQL and SQL Server");
        let mysql = Rules {
            adds: Backs::Ordered,
            drops: Backs::OrderedPrefix,
            ..Rules::STRICTEST
        };
        assert!(
            apply_in_memory_with(&m, [&add], mysql).is_err(),
            "MySQL 8.4+"
        );
        // A key MySQL 8.0 made (a run that already added it)
        let ran = Rules {
            adds: Backs::OrderedPrefix,
            ..mysql
        };
        let m = apply_in_memory_with(&m, [&add], ran).unwrap();
        // The UNIQUE now holds a key: MySQL refuses to drop it
        let drop = Op::DropUnique {
            table: q("child"),
            name: id("pair"),
        };
        assert!(apply_in_memory_with(&m, [&drop], mysql).is_err());
        assert!(apply(&m, drop).is_ok(), "the rule of the others");
    }

    #[test]
    fn an_op_that_fails_leaves_the_model_as_it_was() {
        let m = base();
        let ops = [
            Op::RenameColumn {
                table: q("child"),
                from: id("nope"),
                to: id("x"),
                names_taken: Vec::new(),
            },
            Op::RenameColumn {
                table: q("child"),
                from: id("pid"),
                to: id("id"),
                names_taken: Vec::new(),
            },
            Op::RenameTable {
                from: q("child"),
                to: id("parent"),
                names_taken: Vec::new(),
            },
            Op::MoveTable {
                from: q("nope"),
                to_schema: None,
            },
            Op::DropForeignKey {
                table: q("child"),
                name: id("nope"),
            },
            Op::AddForeignKey {
                table: q("child"),
                key: ForeignKey::new(vec![id("id")], q("child"), vec![id("pid")]),
            },
            Op::DropPrimaryKey {
                table: q("parent"),
                name: id("parent_pkey"),
            },
        ];
        for op in &ops {
            let mut after = m.clone();
            assert!(
                apply_op(&mut after, op, Rules::STRICTEST).is_err(),
                "{}",
                op.describe()
            );
            assert_eq!(after, m, "{}", op.describe());
        }
    }

    #[test]
    fn a_canyon_name_drops_only_the_key_without_a_name_of_its_own() {
        let mut m = base();
        let t = m.tables.get_mut(&q("child")).unwrap();
        let mut hand = t.foreign_keys[0].clone();
        hand.name = Some(id("fk_other"));
        t.foreign_keys.push(hand);
        let m = apply(
            &m,
            Op::DropForeignKey {
                table: q("child"),
                name: fk_name(&q("child"), &[id("pid")]),
            },
        )
        .unwrap();
        let left: Vec<_> = (child(&m).foreign_keys.iter())
            .map(|k| k.name.clone())
            .collect();
        assert_eq!(left, [Some(id("fk_other"))]);
    }

    #[test]
    fn satisfies_wants_every_declared_unique_and_lets_others_be() {
        let want = with_slug_unique(None);
        assert!(satisfies(&base(), &want).is_err());
        assert!(satisfies(&with_slug_unique(Some("any_name")), &want).is_ok());
        // A hand-made one the model doesn't declare stays
        assert!(satisfies(&with_slug_unique(Some("hand")), &base()).is_ok());
    }

    #[test]
    fn rename_table_follows_fks_and_names() {
        let mut m = base();
        let t = m.tables.get_mut(&q("child")).unwrap();
        t.primary_key.as_mut().unwrap().name = Some(pk_name(&q("child")));
        t.foreign_keys[0].name = Some(fk_name(&q("child"), &[id("pid")]));
        let r = apply(
            &m,
            Op::RenameTable {
                from: q("child"),
                to: id("kid"),
                names_taken: Vec::new(),
            },
        )
        .unwrap();
        let kid = r.table(&q("kid")).unwrap();
        assert!(r.table(&q("child")).is_none());
        assert_eq!(
            kid.primary_key.as_ref().unwrap().name,
            Some(pk_name(&q("kid")))
        );
        assert_eq!(
            kid.foreign_keys[0].name,
            Some(fk_name(&q("kid"), &[id("pid")]))
        );
        let r = apply(
            &base(),
            Op::RenameTable {
                from: q("parent"),
                to: id("mother"),
                names_taken: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(child(&r).foreign_keys[0].ref_table, q("mother"));
        let clash = Op::RenameTable {
            from: q("child"),
            to: id("parent"),
            names_taken: Vec::new(),
        };
        assert!(apply(&base(), clash).is_err());
    }

    #[test]
    fn move_table_retargets_references() {
        let r = apply(
            &base(),
            Op::MoveTable {
                from: q("parent"),
                to_schema: Some(id("s")),
            },
        )
        .unwrap();
        assert!(r.table(&q("s.parent")).is_some());
        assert!(r.table(&q("parent")).is_none());
        assert_eq!(child(&r).foreign_keys[0].ref_table, q("s.parent"));
    }

    #[test]
    fn drop_table() {
        let r = apply(&base(), Op::DropTable(q("child"))).unwrap();
        assert!(r.table(&q("child")).is_none());
        assert!(apply(&r, Op::DropTable(q("child"))).is_err());
    }

    #[test]
    fn rebuild_replaces_the_table() {
        let from = child(&base()).clone();
        let mut to = from.clone();
        to.columns.pop();
        to.foreign_keys.clear();
        let r = apply(
            &base(),
            Op::RebuildTable {
                from,
                to: to.clone(),
                column_map: vec![],
            },
        )
        .unwrap();
        assert_eq!(child(&r), &to);
    }

    #[test]
    fn add_rename_drop_column() {
        let m = apply(
            &base(),
            Op::AddColumn {
                table: q("child"),
                column: col("n", SqlType::Int, true),
            },
        )
        .unwrap();
        assert!(child(&m).column("n").is_some());
        let add_again = Op::AddColumn {
            table: q("child"),
            column: col("n", SqlType::Int, true),
        };
        assert!(apply(&m, add_again).is_err());
        let m = apply(
            &m,
            Op::RenameColumn {
                table: q("child"),
                from: id("pid"),
                to: id("parent_id"),
                names_taken: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(child(&m).foreign_keys[0].columns, vec![id("parent_id")]);
        let m = apply(
            &m,
            Op::DropColumn {
                table: q("child"),
                column: id("n"),
            },
        )
        .unwrap();
        assert!(child(&m).column("n").is_none());
        let missing = Op::DropColumn {
            table: q("child"),
            column: id("n"),
        };
        assert!(apply(&m, missing).is_err());
    }

    #[test]
    fn rename_column_retargets_fk_refs() {
        let r = apply(
            &base(),
            Op::RenameColumn {
                table: q("parent"),
                from: id("id"),
                to: id("key"),
                names_taken: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(child(&r).foreign_keys[0].ref_columns, vec![id("key")]);
    }

    #[test]
    fn alter_type_keeps_nullability() {
        let r = apply(
            &base(),
            Op::AlterColumnType {
                table: q("child"),
                column: col("pid", SqlType::BigInt, true),
            },
        )
        .unwrap();
        let c = child(&r).column("pid").unwrap();
        assert_eq!(c.ty, Logical::Known(SqlType::BigInt));
        assert!(!c.nullable);
    }

    #[test]
    fn not_null_toggles() {
        let m = apply(
            &base(),
            Op::DropNotNull {
                table: q("child"),
                column: id("pid"),
            },
        )
        .unwrap();
        assert!(child(&m).column("pid").unwrap().nullable);
        let m = apply(
            &m,
            Op::SetNotNull {
                table: q("child"),
                column: id("pid"),
            },
        )
        .unwrap();
        assert!(!child(&m).column("pid").unwrap().nullable);
    }

    #[test]
    fn primary_key_and_identity() {
        let m = apply(
            &base(),
            Op::DropPrimaryKey {
                table: q("child"),
                name: id("child_pkey"),
            },
        )
        .unwrap();
        assert!(child(&m).primary_key.is_none());
        let no_pk = Op::AddIdentity {
            table: q("child"),
            column: id("id"),
        };
        assert!(apply(&m, no_pk).is_err());
        let key = PrimaryKey {
            name: None,
            columns: vec![id("id")],
            generated: None,
        };
        let m = apply(
            &m,
            Op::AddPrimaryKey {
                table: q("child"),
                key,
            },
        )
        .unwrap();
        let m = apply(
            &m,
            Op::AddIdentity {
                table: q("child"),
                column: id("id"),
            },
        )
        .unwrap();
        assert_eq!(
            child(&m).primary_key.as_ref().unwrap().generated,
            Some(Generated::Identity)
        );
        let m = apply(
            &m,
            Op::DropIdentity {
                table: q("child"),
                column: id("id"),
            },
        )
        .unwrap();
        assert_eq!(child(&m).primary_key.as_ref().unwrap().generated, None);
    }

    #[test]
    fn foreign_keys_add_and_drop() {
        let fk = child(&base()).foreign_keys[0].clone();
        let drop_by_canyon_name = Op::DropForeignKey {
            table: q("child"),
            name: fk_name(&q("child"), &fk.columns),
        };
        let m = apply(&base(), drop_by_canyon_name.clone()).unwrap();
        assert!(child(&m).foreign_keys.is_empty());
        assert!(apply(&m, drop_by_canyon_name).is_err());
        let m = apply(
            &m,
            Op::AddForeignKey {
                table: q("child"),
                key: fk,
            },
        )
        .unwrap();
        assert_eq!(child(&m).foreign_keys.len(), 1);
    }

    #[test]
    fn unknown_table_names_the_op() {
        let err = apply(&base(), Op::DropTable(q("nope"))).unwrap_err();
        assert!(err.contains("drop table nope"), "{err}");
    }

    #[test]
    fn satisfies_reports_table_and_column() {
        let a = base();
        assert!(satisfies(&a, &a).is_ok());
        let mut want = a.clone();
        want.tables
            .get_mut(&q("child"))
            .unwrap()
            .columns
            .iter_mut()
            .find(|c| c.name.as_str() == "pid")
            .unwrap()
            .nullable = true;
        let err = satisfies(&a, &want).unwrap_err();
        assert!(err.contains("child.pid"), "{err}");
        let err = satisfies(&SchemaModel::default(), &a).unwrap_err();
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn a_table_op_given_as_a_column_op_is_an_error() {
        let mut t = base().tables.into_values().next().unwrap();
        let err = apply_to_table(&mut t, &Op::DropTable(q("parent"))).unwrap_err();
        assert_eq!(err, "DropTable isn't a column op");
    }

    #[test]
    fn a_type_change_restates_the_column() {
        let mut t = TableDef::builder("E", "x")
            .column("c", SqlType::Text { max_len: None }, true)
            .build()
            .unwrap();
        t.columns[0].extra.collation = Some(crate::model::CatalogSql::new("latin1_bin"));
        let m = model(vec![t]);
        let out = apply(
            &m,
            Op::AlterColumnType {
                table: q("x"),
                column: col("c", SqlType::Int, true),
            },
        )
        .unwrap();
        let c = &out.table(&q("x")).unwrap().columns[0];
        assert_eq!(c.ty, Logical::Known(SqlType::Int));
        assert_eq!(c.extra.collation, None);
    }
}
