//! MySQL only shows a login the tables it has a right on, and their foreign keys with
//! them. A key from such a table into one of the model's tables isn't in the catalog the
//! plan starts from, and an op that breaks it fails halfway through the run.
//! `INNODB_FOREIGN` still lists it when the login may read it: these checks say which
//! tables to ask about, and which of the keys found the plan breaks.

use super::Conflict;
use crate::dialect::uq_name;
use crate::introspect::InnodbForeignKey;
use crate::model::{Ident, QualifiedName, SchemaModel, same_columns};
use crate::op::Op;
use std::collections::BTreeMap;

/// The names in the database of what the ops name, as the renames before them leave it.
#[derive(Default)]
struct InDatabase {
    /// Name now → name in the database.
    tables: BTreeMap<QualifiedName, QualifiedName>,
    /// (table in the database, column name now) → column in the database.
    columns: BTreeMap<(QualifiedName, Ident), Ident>,
}

impl InDatabase {
    fn table(&self, t: &QualifiedName) -> QualifiedName {
        self.tables.get(t).cloned().unwrap_or_else(|| t.clone())
    }

    fn column(&self, t: &QualifiedName, c: &Ident) -> Ident {
        (self.columns.get(&(t.clone(), c.clone()))).map_or_else(|| c.clone(), Clone::clone)
    }

    fn moved(&mut self, from: &QualifiedName, to: QualifiedName) {
        let was = self.tables.remove(from).unwrap_or_else(|| from.clone());
        self.tables.insert(to, was);
    }

    /// Takes in the renames of `op`; run it after looking at `op`.
    fn follow(&mut self, op: &Op) {
        match op {
            Op::RenameTable { from, to, .. } => {
                let to = QualifiedName {
                    schema: from.schema.clone(),
                    name: to.clone(),
                };
                self.moved(from, to);
            }
            Op::MoveTable { from, to_schema } => {
                let to = QualifiedName {
                    schema: to_schema.clone(),
                    name: from.name.clone(),
                };
                self.moved(from, to);
            }
            Op::RenameColumn {
                table, from, to, ..
            } => {
                let t = self.table(table);
                let was = (self.columns.remove(&(t.clone(), from.clone())))
                    .unwrap_or_else(|| from.clone());
                self.columns.insert((t, to.clone()), was);
            }
            Op::CreateSchema { .. }
            | Op::CreateTable(_)
            | Op::DropTable(_)
            | Op::AddColumn { .. }
            | Op::DropColumn { .. }
            | Op::AlterColumnType { .. }
            | Op::SetNotNull { .. }
            | Op::DropNotNull { .. }
            | Op::AddPrimaryKey { .. }
            | Op::DropPrimaryKey { .. }
            | Op::AddIdentity { .. }
            | Op::DropIdentity { .. }
            | Op::AddForeignKey { .. }
            | Op::DropForeignKey { .. }
            | Op::AddUnique { .. }
            | Op::DropUnique { .. }
            | Op::RebuildTable { .. }
            | Op::FillColumn { .. } => {}
        }
    }
}

/// What an op does to a table that MySQL refuses while a foreign key points at it.
enum Hit {
    Table,
    Column(Ident),
    PrimaryKey,
    /// `None`: no UNIQUE of the table has that name in the database.
    Unique(Option<Vec<Ident>>),
}

/// `op`'s table (database name) and what it does to it, when that can break a key
/// pointing at the table. Renames and column changes MySQL takes with such a key in
/// place (nullability) are left out.
fn hit(actual: &SchemaModel, names: &InDatabase, op: &Op) -> Option<(QualifiedName, Hit)> {
    let column = |table: &QualifiedName, column: &Ident| {
        let t = names.table(table);
        let c = names.column(&t, column);
        Some((t, Hit::Column(c)))
    };
    match op {
        Op::DropTable(t) => Some((names.table(t), Hit::Table)),
        Op::RebuildTable { from, .. } => Some((names.table(&from.name), Hit::Table)),
        Op::DropColumn { table, column: c }
        | Op::AddIdentity { table, column: c }
        | Op::DropIdentity { table, column: c } => column(table, c),
        Op::AlterColumnType { table, column: c } => column(table, &c.name),
        Op::DropPrimaryKey { table, .. } => Some((names.table(table), Hit::PrimaryKey)),
        Op::DropUnique { table, name } => {
            let t = names.table(table);
            // The name once the renames ran: a Canyon name followed its table
            let columns = actual.table(&t).and_then(|have| {
                (have.unique_keys.iter())
                    .find(|u| u.name.as_ref() == Some(name) || uq_name(table, &u.columns) == *name)
                    .map(|u| u.columns.clone())
            });
            Some((t, Hit::Unique(columns)))
        }
        Op::CreateSchema { .. }
        | Op::CreateTable(_)
        | Op::RenameTable { .. }
        | Op::MoveTable { .. }
        | Op::AddColumn { .. }
        | Op::RenameColumn { .. }
        | Op::SetNotNull { .. }
        | Op::DropNotNull { .. }
        | Op::AddPrimaryKey { .. }
        | Op::AddForeignKey { .. }
        | Op::DropForeignKey { .. }
        | Op::AddUnique { .. }
        | Op::FillColumn { .. } => None,
    }
}

/// The tables of the database (as it is before the plan) that an op of `ops` changes in a
/// way a foreign key into them could block: the ones to ask `INNODB_FOREIGN` about.
pub(crate) fn at_risk<'a>(
    actual: &SchemaModel,
    ops: impl IntoIterator<Item = &'a Op>,
) -> Vec<QualifiedName> {
    let mut names = InDatabase::default();
    let mut found = Vec::new();
    for op in ops {
        if let Some((t, _)) = hit(actual, &names, op)
            && actual.table(&t).is_some()
            && !found.contains(&t)
        {
            found.push(t);
        }
        names.follow(op);
    }
    found
}

/// A key on `key` may be the index a foreign key to `columns` uses: they are its first
/// columns. Counted when such a key is dropped.
fn may_serve(key: &[Ident], columns: &[Ident]) -> bool {
    key.len() >= columns.len() && same_columns(&key[..columns.len()], columns)
}

/// A key on `key` keeps a foreign key to `columns` once the one it used is dropped: the
/// same columns, in the same order (MySQL needs them as the index's leading columns). A
/// key that only starts with them doesn't on MySQL 8.4+ (1553, probe BCK-02).
fn serves(key: &[Ident], columns: &[Ident]) -> bool {
    key == columns
}

/// The keys of `hidden` that `ops` (in the order they run) would break, each as a
/// [`Conflict::HiddenForeignKey`]: its table is dropped, a column it points at is
/// dropped or changed, or every key of the table that serves it is dropped. A unique
/// index the model doesn't show could still serve it: Canyon stops anyway.
pub(crate) fn conflicts<'a>(
    actual: &SchemaModel,
    ops: impl IntoIterator<Item = &'a Op> + Clone,
    hidden: &[InnodbForeignKey],
) -> Vec<Conflict> {
    let mut found = Vec::new();
    for key in hidden {
        let Some(target) = actual.table(&key.ref_table) else {
            continue;
        };
        let mut names = InDatabase::default();
        let mut broken = false;
        let (mut pk_dropped, mut any_unique_dropped) = (false, false);
        let mut uniques_dropped: Vec<Vec<Ident>> = Vec::new();
        for op in ops.clone() {
            if let Some((t, hit)) = hit(actual, &names, op)
                && t == key.ref_table
            {
                match hit {
                    Hit::Table => broken = true,
                    Hit::Column(c) => broken |= key.ref_columns.contains(&c),
                    Hit::PrimaryKey => pk_dropped = true,
                    Hit::Unique(Some(columns)) => uniques_dropped.push(columns),
                    Hit::Unique(None) => any_unique_dropped = true,
                }
            }
            names.follow(op);
        }
        let refs = &key.ref_columns;
        let pk = target.primary_key.as_ref().map(|pk| &pk.columns);
        let uniques: Vec<&Vec<Ident>> = (target.unique_keys.iter()).map(|u| &u.columns).collect();
        let gone = |c: &&&Vec<Ident>| any_unique_dropped || uniques_dropped.contains(c);
        let serving_dropped = (pk_dropped && pk.is_some_and(|c| may_serve(c, refs)))
            || (uniques.iter().filter(|c| may_serve(c, refs))).any(|c| gone(&c));
        let left = (!pk_dropped && pk.is_some_and(|c| serves(c, refs)))
            || (uniques.iter().filter(|c| serves(c, refs))).any(|c| !gone(&c));
        broken |= serving_dropped && !left;
        if broken {
            found.push(Conflict::HiddenForeignKey {
                table: key.ref_table.clone(),
                columns: key.ref_columns.clone(),
                name: key.name.clone(),
                referenced_by: key.table.clone(),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PrimaryKey, TableDef, UniqueKey};
    use crate::planning::test_support::{id, introspected, q};
    use canyon_core::types::SqlType::{BigInt, Int};

    /// `t0 (id_old INT PK, id INT)`, a UNIQUE `t0_id_old_hand` on `id_old` when `unique`.
    fn actual(unique: bool) -> SchemaModel {
        let mut t0 = introspected(
            TableDef::builder("E0", "t0")
                .column("id_old", Int, false)
                .primary_key(None)
                .column("id", Int, false)
                .build()
                .unwrap(),
        );
        if unique {
            t0.unique_keys.push(UniqueKey {
                name: Some(id("t0_id_old_hand")),
                columns: vec![id("id_old")],
            });
        }
        SchemaModel::from_tables(vec![t0]).unwrap()
    }

    fn hidden() -> InnodbForeignKey {
        InnodbForeignKey {
            table: q("s1.t1"),
            name: id("t1_r_fkey"),
            columns: vec![id("r")],
            ref_table: q("t0"),
            ref_columns: vec![id("id_old")],
        }
    }

    fn conflict() -> Conflict {
        Conflict::HiddenForeignKey {
            table: q("t0"),
            columns: vec![id("id_old")],
            name: id("t1_r_fkey"),
            referenced_by: q("s1.t1"),
        }
    }

    fn drop_pk() -> Op {
        Op::DropPrimaryKey {
            table: q("t0"),
            name: id("PRIMARY"),
        }
    }

    fn add_pk(column: &str) -> Op {
        Op::AddPrimaryKey {
            table: q("t0"),
            key: PrimaryKey {
                name: None,
                columns: vec![id(column)],
                generated: None,
            },
        }
    }

    fn alter(table: &str, column: &str) -> Op {
        let mut c = actual(false).table(&q("t0")).unwrap().columns[0].clone();
        c.name = id(column);
        c.ty = crate::model::Logical::Known(BigInt);
        Op::AlterColumnType {
            table: q(table),
            column: c,
        }
    }

    fn check(unique: bool, ops: &[Op]) -> Vec<Conflict> {
        conflicts(&actual(unique), ops, &[hidden()])
    }

    #[test]
    fn a_dropped_primary_key_the_key_needs_is_a_conflict() {
        assert_eq!(check(false, &[drop_pk(), add_pk("id")]), [conflict()]);
        // Dropped and added back on the same column: MySQL still refuses the drop
        assert_eq!(check(false, &[drop_pk(), add_pk("id_old")]), [conflict()]);
    }

    #[test]
    fn a_unique_left_on_the_columns_serves_the_key() {
        assert_eq!(check(true, &[drop_pk(), add_pk("id")]), []);
        let drop_unique = Op::DropUnique {
            table: q("t0"),
            name: id("t0_id_old_hand"),
        };
        assert_eq!(check(true, &[drop_pk(), drop_unique.clone()]), [conflict()]);
        // The primary key stays
        assert_eq!(check(true, &[drop_unique]), []);
        // A UNIQUE name the database doesn't have: it may be the one
        let unknown = Op::DropUnique {
            table: q("t0"),
            name: id("t0_other_ukey"),
        };
        assert_eq!(check(true, &[drop_pk(), unknown]), [conflict()]);
    }

    /// MySQL 8.4+ refuses the drop when only a key that starts with the columns is left
    /// (1553, probe BCK-02); a key that only starts with them may be the one in use.
    #[test]
    fn only_a_whole_key_left_serves_the_key() {
        let with_unique = |columns: &[&str]| {
            let mut model = actual(false);
            let t0 = model.tables.get_mut(&q("t0")).unwrap();
            t0.unique_keys.push(UniqueKey {
                name: Some(id("t0_hand")),
                columns: columns.iter().map(|c| id(c)).collect(),
            });
            model
        };
        let ops = [drop_pk(), add_pk("id")];
        let prefix = with_unique(&["id_old", "id"]);
        assert_eq!(conflicts(&prefix, &ops, &[hidden()]), [conflict()]);
        // The primary key starts with the columns: dropping it may drop the index in use
        let mut model = actual(false);
        let t0 = model.tables.get_mut(&q("t0")).unwrap();
        t0.primary_key.as_mut().unwrap().columns = vec![id("id_old"), id("id")];
        assert_eq!(conflicts(&model, &ops, &[hidden()]), [conflict()]);
        // A whole UNIQUE left is enough
        assert_eq!(conflicts(&with_unique(&["id_old"]), &ops, &[hidden()]), []);
    }

    #[test]
    fn a_whole_key_serves_only_in_the_same_order() {
        let cols = |names: &[&str]| names.iter().map(|n| id(n)).collect::<Vec<_>>();
        assert!(serves(&cols(&["a", "b"]), &cols(&["a", "b"])));
        assert!(!serves(&cols(&["b", "a"]), &cols(&["a", "b"])));
        assert!(!serves(&cols(&["a", "b"]), &cols(&["a"])));
    }

    #[test]
    fn dropping_or_changing_what_it_points_at_is_a_conflict() {
        let drop_column = Op::DropColumn {
            table: q("t0"),
            column: id("id_old"),
        };
        let identity = Op::AddIdentity {
            table: q("t0"),
            column: id("id_old"),
        };
        for op in [
            Op::DropTable(q("t0")),
            drop_column,
            identity,
            alter("t0", "id_old"),
        ] {
            assert_eq!(
                check(false, std::slice::from_ref(&op)),
                [conflict()],
                "{op:?}"
            );
        }
        // Other columns, other tables
        assert_eq!(check(false, &[alter("t0", "id")]), []);
        assert_eq!(check(false, &[Op::DropTable(q("t9"))]), []);
        let not_null = Op::SetNotNull {
            table: q("t0"),
            column: id("id_old"),
        };
        assert_eq!(check(false, &[not_null]), []);
    }

    #[test]
    fn renames_are_followed_back_to_the_database_names() {
        let rename_table = Op::RenameTable {
            from: q("t0"),
            to: id("t0_new"),
            names_taken: Vec::new(),
        };
        let rename_column = Op::RenameColumn {
            table: q("t0_new"),
            from: id("id_old"),
            to: id("key"),
            names_taken: Vec::new(),
        };
        let ops = [rename_table, rename_column, alter("t0_new", "key")];
        assert_eq!(check(false, &ops), [conflict()]);
        assert_eq!(at_risk(&actual(false), &ops), [q("t0")]);
        // A column that takes the old name isn't the one the key points at
        let ops = [
            Op::RenameColumn {
                table: q("t0"),
                from: id("id_old"),
                to: id("key"),
                names_taken: Vec::new(),
            },
            Op::RenameColumn {
                table: q("t0"),
                from: id("id"),
                to: id("id_old"),
                names_taken: Vec::new(),
            },
            alter("t0", "id_old"),
        ];
        assert_eq!(check(false, &ops), []);
    }

    #[test]
    fn only_tables_the_database_has_are_at_risk() {
        let ops = [
            Op::AddColumn {
                table: q("t0"),
                column: actual(false).table(&q("t0")).unwrap().columns[1].clone(),
            },
            drop_pk(),
            add_pk("id"),
            Op::DropTable(q("gone")),
        ];
        assert_eq!(at_risk(&actual(false), &ops), [q("t0")]);
        assert_eq!(
            at_risk(&actual(false), &ops[..1]),
            Vec::<QualifiedName>::new()
        );
    }
}
