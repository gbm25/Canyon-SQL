//! After a failed run on MySQL: the foreign keys the run dropped to make a change and
//! didn't add back. MySQL can't roll back DDL, and Canyon doesn't fix what a failed run
//! left. The error lists these keys, each one with the SQL that adds it back.
//!
//! A key the plan drops for good isn't listed, because the plan wanted it gone and the
//! next run drops it again. A key whose table or column was dropped by a statement that
//! ran isn't listed either.

use crate::dialect::fk_name;
use crate::model::{ForeignKey, QualifiedName, SchemaModel};
use crate::op::{NameChange, Op};
use crate::planning::PlannedOp;
use crate::planning::simulate::{Rules, apply_op};

/// A key the run dropped, that the plan adds back later than where it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Missing {
    /// Its table, with the names it has after the ops that ran.
    pub(super) table: QualifiedName,
    /// The key, with the names it has after the ops that ran.
    pub(super) key: ForeignKey,
    /// Its table once the whole plan ran, which is the name an entity has.
    pub(super) final_table: QualifiedName,
}

/// `fk` of `table` after `op` ran, following renames. `None` once its table, one of its
/// columns, or what it points to is gone.
fn follow(table: &mut QualifiedName, fk: &mut ForeignKey, op: &Op) -> Option<()> {
    match op.name_change() {
        Some(NameChange::Table { from, to }) => {
            if fk.ref_table == *from {
                fk.ref_table = to.clone();
            }
            if table == from {
                *table = to;
            }
        }
        Some(NameChange::Column { table: t, from, to }) => {
            let columns = (t == table).then_some(&mut fk.columns).into_iter();
            let refs = (*t == fk.ref_table).then_some(&mut fk.ref_columns);
            for list in columns.chain(refs) {
                for c in list.iter_mut().filter(|c| *c == from) {
                    *c = to.clone();
                }
            }
        }
        None => {}
    }
    let gone = match op {
        Op::RebuildTable { from, .. } => from.name == *table || from.name == fk.ref_table,
        Op::DropColumn { table: t, column } => {
            (t == table && fk.columns.contains(column))
                || (*t == fk.ref_table && fk.ref_columns.contains(column))
        }
        Op::CreateSchema { .. }
        | Op::CreateTable(_)
        | Op::RenameTable { .. }
        | Op::MoveTable { .. }
        | Op::RenameColumn { .. }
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
        | Op::FillColumn { .. } => false,
    };
    (!gone).then_some(())
}

/// `fk` of `table` through `ran`, the ops that ran after its drop. `None` when one of them
/// already added it back, or dropped its table or one of its columns.
fn follow_ran(
    mut table: QualifiedName,
    mut fk: ForeignKey,
    ran: &[PlannedOp],
) -> Option<(QualifiedName, ForeignKey)> {
    for p in ran {
        if adds(&p.op, &table, &fk) {
            return None;
        }
        follow(&mut table, &mut fk, &p.op)?;
    }
    Some((table, fk))
}

/// `fk` of `table` through all of `ops`, in order.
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

/// Every key that the first `done` ops of `ops` dropped and an op after them adds back.
/// Each key is as the database had it then, with the names it has after the ops that
/// ran. Also returns the database as the `done` ops left it, to write the keys' SQL
/// against. The op that failed counts as not run, so when it's the add of a key, that
/// key is listed too.
///
/// # Errors
/// An op can't be applied to the model. That's a bug, because the plan was checked the
/// same way.
pub(super) fn missing_keys(
    rules: Rules,
    actual: &SchemaModel,
    ops: &[PlannedOp],
    done: usize,
) -> Result<(Vec<Missing>, SchemaModel), String> {
    let (ran, left) = ops.split_at(done.min(ops.len()));
    let mut state = actual.clone();
    let mut found = Vec::new();
    for (k, planned) in ran.iter().enumerate() {
        if let Op::DropForeignKey { table, name } = &planned.op
            && let Some(fk) = (state.table(table)).and_then(|t| {
                t.foreign_keys
                    .iter()
                    .find(|fk| fk.name.as_ref() == Some(name))
            })
            && let Some((now_table, mut now_key)) =
                follow_ran(table.clone(), fk.clone(), &ran[k + 1..])
            && let Some((final_table, final_key)) =
                follow_all(now_table.clone(), now_key.clone(), left)
            && let Some(planned_name) = left.iter().find_map(|p| match &p.op {
                Op::AddForeignKey { key, .. } if adds(&p.op, &final_table, &final_key) => {
                    Some(key.name.clone())
                }
                _ => None,
            })
        {
            // We use the name the plan gives the key. `None` means Canyon's name for the
            // table as it is now. We only change it if a rename that already ran changed
            // the table or the columns the name is built from
            let renamed = now_table != *table || now_key.columns != fk.columns;
            if renamed {
                now_key.name =
                    Some(planned_name.unwrap_or_else(|| fk_name(&now_table, &now_key.columns)));
            }
            found.push(Missing {
                table: now_table,
                key: now_key,
                final_table,
            });
        }
        apply_op(&mut state, &planned.op, rules)?;
    }
    Ok((found, state))
}

/// `true` if `op` adds `key` of `table` back: the same table and the same key, whatever its name.
fn adds(op: &Op, table: &QualifiedName, key: &ForeignKey) -> bool {
    matches!(op, Op::AddForeignKey { table: t, key: k } if t == table && k.same_structure(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ForeignKeyExtra, TableDef};
    use crate::planning::{Risk, phase};
    use crate::test_support::{id, introspected, q};
    use canyon_core::types::SqlType::Int;

    /// The rules of MySQL, the backend that runs without a transaction.
    const MYSQL: Rules = Rules {
        follow: crate::dialect::Follow::NO_FOREIGN_KEYS,
        adds: crate::model::Backs::OrderedPrefix,
        drops: crate::model::Backs::OrderedPrefix,
    };

    #[cfg(feature = "mysql")]
    #[test]
    fn the_rules_are_mysql_s() {
        use canyon_core::query::querybuilder::syntax::dialect::MySql;
        assert_eq!(Rules::ran::<MySql>(), MYSQL);
    }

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

    /// `t0 (id PK, n)` and `s1.t1 (id, r → t0 (id))`, with the key named `t1_r_fkey`.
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

    fn missing(ops: &[PlannedOp], done: usize) -> Vec<Missing> {
        missing_keys(MYSQL, &actual(), ops, done).unwrap().0
    }

    #[test]
    fn a_cycled_key_dropped_before_the_failure_is_listed() {
        let ops = [drop_key(), alter_n(), add_back("t0", "id")];
        let want = Missing {
            table: q("s1.t1"),
            key: fk("r", "t0", "id"),
            final_table: q("s1.t1"),
        };
        // It failed at the type change, or at the add itself
        assert_eq!(missing(&ops, 1), std::slice::from_ref(&want));
        assert_eq!(missing(&ops, 2), std::slice::from_ref(&want));
        // Not dropped yet, or already added back
        assert_eq!(missing(&ops, 0), []);
        assert_eq!(missing(&ops, 3), []);
    }

    #[test]
    fn a_key_the_plan_drops_for_good_is_not_listed() {
        let ops = [drop_key(), alter_n()];
        assert_eq!(missing(&ops, 1), []);
        assert_eq!(missing(&ops, 2), []);
    }

    #[test]
    fn a_key_whose_target_a_later_op_drops_is_not_listed() {
        // The plan never adds it back, so it's dropped for good
        let drop_id = planned(Op::DropColumn {
            table: q("t0"),
            column: id("id"),
        });
        let ops = [drop_key(), alter_n(), drop_id];
        assert_eq!(missing(&ops, 1), []);
    }

    #[test]
    fn the_key_is_listed_with_the_names_the_ops_that_ran_left() {
        let rename = |from: &str, to: &str| {
            planned(Op::RenameColumn {
                table: q("t0"),
                from: id(from),
                to: id(to),
                names_taken: Vec::new(),
            })
        };
        let rename_table = planned(Op::RenameTable {
            from: q("t0"),
            to: id("t9"),
            names_taken: Vec::new(),
        });
        let ops = [
            drop_key(),
            rename("id", "key"),
            rename_table,
            alter_n(),
            add_back("t9", "key"),
        ];
        // It failed before the renames, so the old names
        assert_eq!(missing(&ops, 1)[0].key, fk("r", "t0", "id"));
        // After them, the new names
        assert_eq!(missing(&ops, 3)[0].key, fk("r", "t9", "key"));
        assert_eq!(missing(&ops, 1)[0].final_table, q("s1.t1"));
        let (_, state) = missing_keys(MYSQL, &actual(), &ops, 3).unwrap();
        assert!(state.table(&q("t9")).is_some());
    }

    #[test]
    fn the_planned_name_only_counts_once_a_rename_ran() {
        // `s1.t1` becomes `s1.t2`, and the plan adds the key back as `t2_r_2_fkey`
        let rename = planned(Op::RenameTable {
            from: q("s1.t1"),
            to: id("t2"),
            names_taken: Vec::new(),
        });
        let mut back = fk("r", "t0", "id");
        back.name = Some(id("t2_r_2_fkey"));
        let add = planned(Op::AddForeignKey {
            table: q("s1.t2"),
            key: back,
        });
        let ops = [drop_key(), rename, alter_n(), add];
        // It failed before the rename, so the name it had
        assert_eq!(missing(&ops, 1)[0].key.name, Some(id("t1_r_fkey")));
        assert_eq!(missing(&ops, 1)[0].final_table, q("s1.t2"));
        // After it, the name the plan gives it
        assert_eq!(missing(&ops, 2)[0].key.name, Some(id("t2_r_2_fkey")));
        assert_eq!(missing(&ops, 2)[0].table, q("s1.t2"));
    }

    #[test]
    fn a_key_whose_column_is_gone_is_not_listed() {
        let drop_r = planned(Op::DropColumn {
            table: q("s1.t1"),
            column: id("r"),
        });
        let ops = [drop_key(), drop_r, alter_n()];
        assert_eq!(missing(&ops, 2), []);
    }

    #[test]
    fn a_key_added_back_by_a_later_op_that_ran_is_not_listed() {
        let ops = [drop_key(), add_back("t0", "id"), alter_n()];
        assert_eq!(missing(&ops, 2), []);
    }

    #[test]
    fn an_add_back_pairs_each_column_with_its_target() {
        let key = ForeignKey::new(vec![id("a"), id("b")], q("t0"), vec![id("x"), id("y")]);
        let add = |refs: [&str; 2]| Op::AddForeignKey {
            table: q("s1.t1"),
            key: ForeignKey::new(vec![id("b"), id("a")], q("t0"), refs.map(id).to_vec()),
        };
        assert!(adds(&add(["y", "x"]), &q("s1.t1"), &key), "the same pairs");
        assert!(
            !adds(&add(["x", "y"]), &q("s1.t1"), &key),
            "b → x is another key"
        );
    }
}
