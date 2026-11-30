//! After a failed run on MySQL, the foreign keys the run dropped to make a change and
//! hadn't added back yet. MySQL can't roll back DDL, and a key on a table without an
//! entity is never planned again once it's gone: the run adds them back before it
//! returns the error.

use crate::model::{ForeignKey, QualifiedName, SchemaModel, same_columns};
use crate::op::Op;
use crate::planning::{PlannedOp, apply_in_memory};

/// A key to add back, with the names the ops that ran left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToRestore {
    pub table: QualifiedName,
    pub key: ForeignKey,
    /// Its table once the whole plan ran (the name an entity has).
    pub final_table: QualifiedName,
    /// The op that failed was this key's own add: not run again.
    pub add_failed: bool,
}

/// `fk` of `table` once `op` ran: renames followed, `None` once its table or one of its
/// columns (or what it points at) is gone.
fn follow(table: &mut QualifiedName, fk: &mut ForeignKey, op: &Op) -> Option<()> {
    let rename = |name: &mut QualifiedName, from: &QualifiedName, to: QualifiedName| {
        if name == from {
            *name = to;
        }
    };
    match op {
        Op::RenameTable { from, to } => {
            let to = QualifiedName {
                schema: from.schema.clone(),
                name: to.clone(),
            };
            rename(table, from, to.clone());
            rename(&mut fk.ref_table, from, to);
        }
        Op::MoveTable { from, to_schema } => {
            let to = QualifiedName {
                schema: to_schema.clone(),
                name: from.name.clone(),
            };
            rename(table, from, to.clone());
            rename(&mut fk.ref_table, from, to);
        }
        Op::RenameColumn { table: t, from, to } => {
            let columns = (t == table).then_some(&mut fk.columns).into_iter();
            let refs = (*t == fk.ref_table).then_some(&mut fk.ref_columns);
            for list in columns.chain(refs) {
                for c in list.iter_mut().filter(|c| *c == from) {
                    *c = to.clone();
                }
            }
        }
        Op::DropTable(t) if t == table || *t == fk.ref_table => return None,
        Op::RebuildTable { from, .. } if from.name == *table || from.name == fk.ref_table => {
            return None;
        }
        Op::DropColumn { table: t, column } => {
            let own = t == table && fk.columns.contains(column);
            if own || (*t == fk.ref_table && fk.ref_columns.contains(column)) {
                return None;
            }
        }
        Op::DropTable(_)
        | Op::RebuildTable { .. }
        | Op::CreateSchema { .. }
        | Op::CreateTable(_)
        | Op::AddColumn { .. }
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
        | Op::FillColumn { .. } => {}
    }
    Some(())
}

/// `fk` of `table` through `ops`, in order.
fn follow_all<'a>(
    mut table: QualifiedName,
    mut fk: ForeignKey,
    ops: impl IntoIterator<Item = &'a PlannedOp>,
) -> Option<(QualifiedName, ForeignKey)> {
    for p in ops {
        follow(&mut table, &mut fk, &p.op)?;
    }
    Some((table, fk))
}

/// The keys that the first `done` ops of `ops` dropped (each as the database had it then)
/// and that a later op, not run, was going to add back, plus the database as the `done`
/// ops left it (what to write them against). A key the plan drops for good stays
/// dropped: that's part of what the run was for. `failed_add`: the statement that failed
/// was `ops[done]`'s own; when that op is a key's add, the key is marked `add_failed`.
///
/// # Errors
/// An op can't be applied to the model (a bug: the plan was checked the same way).
pub(super) fn to_restore(
    actual: &SchemaModel,
    ops: &[PlannedOp],
    done: usize,
    failed_add: bool,
) -> Result<(Vec<ToRestore>, SchemaModel), String> {
    let done = done.min(ops.len());
    let (ran, left) = ops.split_at(done);
    let mut state = actual.clone();
    let mut found = Vec::new();
    for (k, planned) in ran.iter().enumerate() {
        if let Op::DropForeignKey { table, name } = &planned.op
            && let Some(fk) = (state.table(table)).and_then(|t| {
                t.foreign_keys
                    .iter()
                    .find(|fk| fk.name.as_ref() == Some(name))
            })
            && let Some((now_table, now_key)) = follow_all(table.clone(), fk.clone(), &ran[k + 1..])
            && let Some((last_table, last_key)) =
                follow_all(now_table.clone(), now_key.clone(), left)
            && left.iter().any(|p| adds(&p.op, &last_table, &last_key))
        {
            let add_failed = failed_add
                && left
                    .first()
                    .is_some_and(|p| adds(&p.op, &last_table, &last_key));
            found.push(ToRestore {
                table: now_table,
                key: now_key,
                final_table: last_table,
                add_failed,
            });
        }
        state = apply_in_memory(&state, std::slice::from_ref(&planned.op))?;
    }
    Ok((found, state))
}

/// `op` adds `key` of `table` back: same table, columns and target.
fn adds(op: &Op, table: &QualifiedName, key: &ForeignKey) -> bool {
    matches!(op, Op::AddForeignKey { table: t, key: k } if t == table
        && same_columns(&k.columns, &key.columns)
        && k.ref_table == key.ref_table
        && same_columns(&k.ref_columns, &key.ref_columns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ForeignKeyExtra, TableDef};
    use crate::planning::test_support::{id, introspected, q};
    use crate::planning::{Risk, phase};
    use canyon_core::types::SqlType::Int;

    fn planned(op: Op) -> PlannedOp {
        PlannedOp {
            phase: phase(&op),
            op,
            risk: Risk::Safe,
        }
    }

    fn fk(columns: &str, ref_table: &str, ref_columns: &str) -> ForeignKey {
        ForeignKey {
            name: Some(id("t1_r_fkey")),
            columns: vec![id(columns)],
            ref_table: q(ref_table),
            ref_columns: vec![id(ref_columns)],
            extra: ForeignKeyExtra::default(),
        }
    }

    /// `t0 (id PK, n)` and `s1.t1 (id, r → t0 (id))`, the key named `t1_r_fkey`.
    fn actual() -> SchemaModel {
        let t0 = TableDef::builder("E0", "t0")
            .column("id", Int, false)
            .primary_key(None)
            .column("n", Int, false)
            .build()
            .unwrap();
        let mut t1 = TableDef::builder("E1", "t1")
            .schema("s1")
            .column("id", Int, false)
            .column("r", Int, true)
            .build()
            .unwrap();
        t1.foreign_keys.push(fk("r", "t0", "id"));
        SchemaModel::from_tables(vec![introspected(t0), introspected(t1)]).unwrap()
    }

    fn drop_key() -> PlannedOp {
        planned(Op::DropForeignKey {
            table: q("s1.t1"),
            name: id("t1_r_fkey"),
        })
    }

    fn add_back(ref_table: &str, ref_column: &str) -> PlannedOp {
        let mut key = fk("r", ref_table, ref_column);
        key.name = None;
        planned(Op::AddForeignKey {
            table: q("s1.t1"),
            key,
        })
    }

    fn alter_n() -> PlannedOp {
        let mut column = actual().table(&q("t0")).unwrap().columns[1].clone();
        column.ty = crate::model::Logical::Known(canyon_core::types::SqlType::BigInt);
        planned(Op::AlterColumnType {
            table: q("t0"),
            column,
        })
    }

    fn restored(ops: &[PlannedOp], done: usize) -> Vec<ToRestore> {
        to_restore(&actual(), ops, done, false).unwrap().0
    }

    #[test]
    fn a_cycled_key_dropped_before_the_failure_comes_back() {
        let ops = [drop_key(), alter_n(), add_back("t0", "id")];
        let want = ToRestore {
            table: q("s1.t1"),
            key: fk("r", "t0", "id"),
            final_table: q("s1.t1"),
            add_failed: false,
        };
        // Failed at the type change, or (a forced failure) just before the add
        assert_eq!(restored(&ops, 1), std::slice::from_ref(&want));
        assert_eq!(restored(&ops, 2), std::slice::from_ref(&want));
        // The add itself failed: marked, so it isn't run again
        let (found, _) = to_restore(&actual(), &ops, 2, true).unwrap();
        assert!(found[0].add_failed);
        // A failure at the type change isn't the add's
        let (found, _) = to_restore(&actual(), &ops, 1, true).unwrap();
        assert!(!found[0].add_failed);
        // Not dropped yet, or added back already
        assert_eq!(restored(&ops, 0), []);
        assert_eq!(restored(&ops, 3), []);
    }

    #[test]
    fn a_key_dropped_for_good_stays_dropped() {
        let ops = [drop_key(), alter_n()];
        assert_eq!(restored(&ops, 1), []);
    }

    #[test]
    fn the_key_comes_back_with_the_names_the_ops_that_ran_left() {
        let rename = |from: &str, to: &str| {
            planned(Op::RenameColumn {
                table: q("t0"),
                from: id(from),
                to: id(to),
            })
        };
        let rename_table = planned(Op::RenameTable {
            from: q("t0"),
            to: id("t9"),
        });
        let ops = [
            drop_key(),
            rename("id", "key"),
            rename_table,
            alter_n(),
            add_back("t9", "key"),
        ];
        // Failed before the renames: the old names
        assert_eq!(restored(&ops, 1)[0].key, fk("r", "t0", "id"));
        // After them: the new ones
        assert_eq!(restored(&ops, 3)[0].key, fk("r", "t9", "key"));
        assert_eq!(restored(&ops, 1)[0].final_table, q("s1.t1"));
        let (_, state) = to_restore(&actual(), &ops, 3, false).unwrap();
        assert!(state.table(&q("t9")).is_some());
    }

    #[test]
    fn a_key_whose_column_is_gone_is_not_added_back() {
        let drop_r = planned(Op::DropColumn {
            table: q("s1.t1"),
            column: id("r"),
        });
        let ops = [drop_key(), drop_r, add_back("t0", "id")];
        assert_eq!(restored(&ops, 2), []);
    }
}
