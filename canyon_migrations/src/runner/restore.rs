//! After a failed run on MySQL, the foreign keys the run dropped and hadn't added back
//! yet. MySQL can't roll back DDL, and a key on a table without an entity is never
//! planned again once it's gone: the run adds them all back before it returns the error,
//! also the ones the plan drops for good (the run didn't finish, so the database stays as
//! close to how it was as it can).
//!
//! This only works when the run sees the failure. A run that stops before that is a
//! MySQL limitation: see [`Staged::apply_with`](super::Staged::apply_with).

use crate::dialect::{fk_name, fk_name_of};
use crate::model::{ForeignKey, QualifiedName, SchemaModel};
use crate::op::{NameChange, Op};
use crate::planning::PlannedOp;
use crate::planning::simulate::{Rules, apply_op};

/// A key to add back, with the names the ops that ran left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToRestore {
    pub(super) table: QualifiedName,
    pub(super) key: ForeignKey,
    /// Its table once the whole plan ran (the name an entity has).
    pub(super) final_table: QualifiedName,
    pub(super) kind: Kind,
}

/// What the plan does with a key the run dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Kind {
    /// A later op adds it back. `add_failed`: that op is the one that failed, so it
    /// isn't run again.
    Planned { add_failed: bool },
    /// No op adds it back.
    ForGood,
    /// No op adds it back, and it has options Canyon doesn't write: it would come back
    /// without them, so it isn't added back.
    ForGoodWithOptions(String),
    /// An op that ran dropped its table or one of its columns (or what it points at): it
    /// can't come back. `table` and `key` are as they were when it was dropped.
    Gone,
}

/// `fk` of `table` once `op` ran: renames followed, `None` once its table or one of its
/// columns (or what it points at) is gone.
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

/// What the ops that ran after its drop did to a key.
enum Ran {
    /// Still dropped, with the names they left it.
    Dropped(QualifiedName, ForeignKey),
    /// One of them added it back already.
    AddedBack,
    /// One of them dropped its table or a column.
    Gone,
}

/// `fk` of `table` through `ran`, the ops that ran after its drop.
fn follow_ran(mut table: QualifiedName, mut fk: ForeignKey, ran: &[PlannedOp]) -> Ran {
    for p in ran {
        if adds(&p.op, &table, &fk) {
            return Ran::AddedBack;
        }
        if follow(&mut table, &mut fk, &p.op).is_none() {
            return Ran::Gone;
        }
    }
    Ran::Dropped(table, fk)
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

/// Every key that the first `done` ops of `ops` dropped (each as the database had it
/// then, with the names the ops that ran left it), plus the database as the `done` ops
/// left it (what to write them against). Also a key the plan drops for good, since the
/// run didn't finish; not when every op ran (only Canyon's own write after them failed),
/// nor when an op that ran made a key with its name. `failed_add`: the statement that
/// failed was `ops[done]`'s own; when that op is a key's add, the key is marked.
///
/// # Errors
/// An op can't be applied to the model (a bug: the plan was checked the same way).
pub(super) fn to_restore(
    rules: Rules,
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
        {
            let entry = match follow_ran(table.clone(), fk.clone(), &ran[k + 1..]) {
                Ran::AddedBack => None,
                Ran::Dropped(now_table, mut now_key) => {
                    let last = follow_all(now_table.clone(), now_key.clone(), left);
                    let added =
                        |p: &PlannedOp| (last.as_ref()).is_some_and(|(t, key)| adds(&p.op, t, key));
                    // Back under the name the plan gives it (`None`: Canyon's for the table
                    // as it is now), so a name a rename changed doesn't stay behind
                    let planned = left.iter().find_map(|p| match &p.op {
                        Op::AddForeignKey { key, .. } if added(p) => Some(key.name.clone()),
                        _ => None,
                    });
                    // Only when a rename that ran changed what its name comes from
                    let renamed = now_table != *table || now_key.columns != fk.columns;
                    if renamed && let Some(name) = planned {
                        now_key.name =
                            Some(name.unwrap_or_else(|| fk_name(&now_table, &now_key.columns)));
                    }
                    let kind = if left.iter().any(added) {
                        Kind::Planned {
                            add_failed: failed_add && left.first().is_some_and(added),
                        }
                    } else {
                        match &now_key.extra.options {
                            Some(options) => Kind::ForGoodWithOptions(options.clone()),
                            None => Kind::ForGood,
                        }
                    };
                    Some(ToRestore {
                        final_table: last.map_or_else(|| now_table.clone(), |(t, _)| t),
                        table: now_table,
                        key: now_key,
                        kind,
                    })
                }
                Ran::Gone => Some(ToRestore {
                    table: table.clone(),
                    key: fk.clone(),
                    final_table: table.clone(),
                    kind: Kind::Gone,
                }),
            };
            found.extend(entry);
        }
        apply_op(&mut state, &planned.op, rules)?;
    }
    found.retain(|r| match r.kind {
        Kind::Planned { .. } => true,
        // Every op ran: the plan is done, its drops stay
        _ if left.is_empty() => false,
        Kind::Gone => true,
        // An op that ran made a key with this name (pointed elsewhere): adding this one
        // back would clash
        Kind::ForGood | Kind::ForGoodWithOptions(_) => {
            let named = |fk: &ForeignKey| fk_name_of(&r.table, fk);
            let name = named(&r.key);
            !(state.table(&r.table))
                .is_some_and(|t| t.foreign_keys.iter().any(|fk| named(fk) == name))
        }
    });
    Ok((found, state))
}

/// `op` adds `key` of `table` back: same table, the same key whatever its name.
fn adds(op: &Op, table: &QualifiedName, key: &ForeignKey) -> bool {
    matches!(op, Op::AddForeignKey { table: t, key: k } if t == table && k.same_structure(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ForeignKeyExtra, TableDef};
    use crate::planning::test_support::{id, introspected, q};
    use crate::planning::{Risk, phase};
    use canyon_core::types::SqlType::Int;

    /// MySQL's, the backend that restores keys.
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

    /// `t0 (id PK, n)` and `s1.t1 (id, r → t0 (id))`, the key named `t1_r_fkey`.
    fn actual() -> SchemaModel {
        actual_with(None)
    }

    /// [`actual`], the key with `options`.
    fn actual_with(options: Option<&str>) -> SchemaModel {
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
        let mut key = fk("r", "t0", "id");
        key.extra.options = options.map(str::to_owned);
        t1.foreign_keys.push(key);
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
        to_restore(MYSQL, &actual(), ops, done, false).unwrap().0
    }

    #[test]
    fn a_cycled_key_dropped_before_the_failure_comes_back() {
        let ops = [drop_key(), alter_n(), add_back("t0", "id")];
        let want = ToRestore {
            table: q("s1.t1"),
            key: fk("r", "t0", "id"),
            final_table: q("s1.t1"),
            kind: Kind::Planned { add_failed: false },
        };
        // Failed at the type change, or (a forced failure) just before the add
        assert_eq!(restored(&ops, 1), std::slice::from_ref(&want));
        assert_eq!(restored(&ops, 2), std::slice::from_ref(&want));
        // The add itself failed: marked, so it isn't run again
        let (found, _) = to_restore(MYSQL, &actual(), &ops, 2, true).unwrap();
        assert_eq!(found[0].kind, Kind::Planned { add_failed: true });
        // A failure at the type change isn't the add's
        let (found, _) = to_restore(MYSQL, &actual(), &ops, 1, true).unwrap();
        assert_eq!(found[0].kind, Kind::Planned { add_failed: false });
        // Not dropped yet, or added back already
        assert_eq!(restored(&ops, 0), []);
        assert_eq!(restored(&ops, 3), []);
    }

    #[test]
    fn a_key_dropped_for_good_comes_back_too() {
        let ops = [drop_key(), alter_n()];
        let want = ToRestore {
            table: q("s1.t1"),
            key: fk("r", "t0", "id"),
            final_table: q("s1.t1"),
            kind: Kind::ForGood,
        };
        assert_eq!(restored(&ops, 1), [want]);
        // Not dropped yet
        assert_eq!(restored(&ops, 0), []);
        // Every op ran (only Canyon's own write after them failed): the plan is done
        assert_eq!(restored(&ops, 2), []);
    }

    #[test]
    fn a_key_dropped_for_good_with_options_is_not_added_back() {
        let ops = [drop_key(), alter_n()];
        let found = to_restore(
            MYSQL,
            &actual_with(Some("ON DELETE CASCADE")),
            &ops,
            1,
            false,
        )
        .unwrap()
        .0;
        assert_eq!(
            found[0].kind,
            Kind::ForGoodWithOptions("ON DELETE CASCADE".into())
        );
        // A key the plan adds back: as the plan would
        let ops = [drop_key(), alter_n(), add_back("t0", "id")];
        let found = to_restore(
            MYSQL,
            &actual_with(Some("ON DELETE CASCADE")),
            &ops,
            1,
            false,
        )
        .unwrap()
        .0;
        assert_eq!(found[0].kind, Kind::Planned { add_failed: false });
    }

    #[test]
    fn a_key_whose_target_a_later_op_drops_keeps_its_table() {
        let drop_id = planned(Op::DropColumn {
            table: q("t0"),
            column: id("id"),
        });
        let ops = [drop_key(), alter_n(), drop_id];
        let found = restored(&ops, 1);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, Kind::ForGood);
        assert_eq!(found[0].final_table, q("s1.t1"));
    }

    #[test]
    fn a_key_whose_name_an_op_that_ran_reused_is_left_alone() {
        // Re-pointed under the same name: the new key to `t0 (n)` is `t1_r_fkey` too
        let unique_n = planned(Op::AddUnique {
            table: q("t0"),
            key: crate::model::UniqueKey {
                name: None,
                columns: vec![id("n")],
            },
        });
        let ops = [drop_key(), unique_n, add_back("t0", "n"), alter_n()];
        assert_eq!(restored(&ops, 3), []);
        // Before the new key: the old one comes back
        assert_eq!(restored(&ops, 2)[0].kind, Kind::ForGood);
    }

    #[test]
    fn the_key_comes_back_with_the_names_the_ops_that_ran_left() {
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
        // Failed before the renames: the old names
        assert_eq!(restored(&ops, 1)[0].key, fk("r", "t0", "id"));
        // After them: the new ones
        assert_eq!(restored(&ops, 3)[0].key, fk("r", "t9", "key"));
        assert_eq!(restored(&ops, 1)[0].final_table, q("s1.t1"));
        let (_, state) = to_restore(MYSQL, &actual(), &ops, 3, false).unwrap();
        assert!(state.table(&q("t9")).is_some());
    }

    #[test]
    fn the_planned_name_only_counts_once_a_rename_ran() {
        // `s1.t1` becomes `s1.t2`; the plan adds the key back as `t2_r_2_fkey`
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
        // Failed before the rename: the name it had
        assert_eq!(restored(&ops, 1)[0].key.name, Some(id("t1_r_fkey")));
        // After it: the name the plan gives it
        assert_eq!(restored(&ops, 2)[0].key.name, Some(id("t2_r_2_fkey")));
    }

    #[test]
    fn a_key_whose_column_is_gone_is_listed_as_gone() {
        let drop_r = planned(Op::DropColumn {
            table: q("s1.t1"),
            column: id("r"),
        });
        let ops = [drop_key(), drop_r, alter_n()];
        let found = restored(&ops, 2);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, Kind::Gone);
        assert_eq!(found[0].key, fk("r", "t0", "id"), "as it was dropped");
        // Failed before the column went: it comes back
        assert_eq!(restored(&ops, 1)[0].kind, Kind::ForGood);
    }

    #[test]
    fn a_key_added_back_by_a_later_op_that_ran_is_left_alone() {
        let ops = [drop_key(), add_back("t0", "id"), alter_n()];
        assert_eq!(restored(&ops, 2), []);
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
