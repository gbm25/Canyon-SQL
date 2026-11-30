//! Which tables and columns were renamed since the last run.
//!
//! Tables, first match wins: same entity (the struct's path,
//! [`EntitySchema::PATH`](crate::registry::EntitySchema::PATH)), one each way; same name;
//! an old table sharing enough columns with exactly one new one (both ways), else
//! `AmbiguousTableRename`. The struct goes first: two entities that swap their
//! `table_name` are two renames (a swap conflict), not one table each with the other's
//! rows. When a struct with no history takes the name a known struct gives up, the model
//! can't tell a renamed table from a new struct on the old name: `AmbiguousTableRename`.
//! An old table with no match is left alone, not dropped. If it's still in the database and
//! a new entity table not there yet shares a column with it besides the key, the user says
//! whether it's that table renamed: `AmbiguousTableRename`.
//! Columns of a matched pair: same name; else one compatible candidate each way, else
//! `AmbiguousColumnRename`.

use super::conflict::Conflict;
use super::decisions::Decisions;
use crate::model::{
    ColumnDef, Compat, Ident, Logical, QualifiedName, SchemaModel, TableDef, compat,
};
use std::collections::BTreeSet;

/// An old table is a candidate for a new one when at least this share of its columns
/// (numerator, denominator; rounded up) is in the new one, same name and a compatible
/// type.
pub const RENAME_TABLE_MIN_SHARED: (usize, usize) = (1, 2);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Renames {
    /// Name to new name, same schema. For a moved table the name is the one after the move.
    pub tables: Vec<(QualifiedName, QualifiedName)>,
    /// Old name to the same name in another schema. They run before `tables`.
    pub moves: Vec<(QualifiedName, QualifiedName)>,
    /// (new table name, old column, new column).
    pub columns: Vec<(QualifiedName, Ident, Ident)>,
    /// Old tables with no match: no longer managed, not dropped.
    pub unmanaged: Vec<QualifiedName>,
}

#[derive(Debug, Clone)]
pub enum Previous {
    Snapshot(SchemaModel),
    Synthesized(SchemaModel),
}

impl Previous {
    pub fn model(&self) -> &SchemaModel {
        match self {
            Self::Snapshot(m) | Self::Synthesized(m) => m,
        }
    }
    pub fn is_snapshot(&self) -> bool {
        matches!(self, Self::Snapshot(_))
    }
}

#[derive(Debug, Clone)]
pub struct LegacyRow {
    pub struct_name: String,
    pub table: String,
}

/// First run: the database is the previous model; old `canyon_memory` rows give the struct names.
pub fn previous_from_database(actual: &SchemaModel, legacy: &[LegacyRow]) -> Previous {
    let mut model = actual.clone();
    for table in model.tables.values_mut() {
        table.entity = legacy
            .iter()
            .find(|row| table.name.schema.is_none() && row.table == table.name.name.as_str())
            .map(|row| row.struct_name.clone());
    }
    Previous::Synthesized(model)
}

/// `old` (previous model) and `new` (an entity's path, `module_path!()` + name) are the
/// same struct. A bare name (`Player`, from an old `canyon_memory` row or a snapshot
/// written before paths) matches a path ending in it.
fn same_entity(old: &str, new: &str) -> bool {
    old == new || (!old.contains("::") && new.rsplit("::").next() == Some(old))
}

/// The struct name of a path (`app::Player` → `Player`).
fn last(entity: &str) -> &str {
    entity.rsplit("::").next().unwrap_or(entity)
}

fn compatible(old: &Logical, new: &Logical) -> bool {
    match new {
        Logical::Known(ty) => compat(old, *ty) != Compat::Incompatible,
        Logical::Other(_) => old == new,
    }
}

fn shared(old: &TableDef, new: &TableDef) -> usize {
    old.columns
        .iter()
        .filter(|o| {
            new.columns
                .iter()
                .any(|n| n.name == o.name && compatible(&o.ty, &n.ty))
        })
        .count()
}

/// `old` and `new` share a column besides their primary keys (same name, a type that fits).
/// A table without a primary key has `id` as its key: two unrelated keyless tables
/// with an `id` field don't count as sharing a column.
fn shares_a_non_key_column(old: &TableDef, new: &TableDef) -> bool {
    let key = |t: &TableDef, c: &Ident| match &t.primary_key {
        Some(pk) => pk.columns.contains(c),
        None => c.as_str() == "id",
    };
    (old.columns.iter())
        .filter(|o| !key(old, &o.name))
        .any(|o| {
            (new.columns.iter())
                .any(|n| n.name == o.name && !key(new, &n.name) && compatible(&o.ty, &n.ty))
        })
}

fn threshold(old: &TableDef) -> usize {
    let (num, den) = RENAME_TABLE_MIN_SHARED;
    (old.columns.len() * num).div_ceil(den).max(1)
}

/// Renames since the previous model. Only old tables with an `entity` can be renamed or
/// end up in `unmanaged`: a snapshot has one for every table, and a model built from the
/// database has one only for tables an old `canyon_memory` row named. Tables someone made
/// by hand are never diffed or dropped, apart from a same-name match.
pub fn resolve(
    previous: &SchemaModel,
    desired: &SchemaModel,
    actual: &SchemaModel,
    decisions: &Decisions,
) -> (Renames, Vec<Conflict>) {
    let mut renames = Renames::default();
    let mut conflicts = Vec::new();
    let mut old_left: BTreeSet<&QualifiedName> = previous.tables.keys().collect();
    let mut new_left: BTreeSet<&QualifiedName> = desired.tables.keys().collect();
    let mut pairs: Vec<(&TableDef, &TableDef)> = Vec::new();

    // An entity the previous model has: a struct with history
    let known = |e: &str| {
        (previous.tables.values()).any(|o| o.entity.as_deref().is_some_and(|oe| same_entity(oe, e)))
    };
    // The user's answer for `old`: `Some(new name)`, or `None` ("not a rename")
    let answer = |old: &QualifiedName| decisions.table_renames.get(old);
    // A struct with no history wants `name`, which a known struct gives up: renamed table,
    // or a new struct on the old name? The model can't tell, so the user says
    // ("not a rename" keeps the table on its name)
    let mut ask = |old: &QualifiedName, candidates: &[&QualifiedName]| {
        conflicts.push(Conflict::AmbiguousTableRename {
            old: old.clone(),
            candidates: candidates.iter().map(|c| (*c).clone()).collect(),
        });
    };

    // 1. same struct, one each way: a bare old name matching two paths decides nothing
    for old in old_left.clone() {
        let Some(old_entity) = &previous.tables[old].entity else {
            continue;
        };
        if answer(old).is_some() {
            continue;
        }
        let found: Vec<(&QualifiedName, &str)> = (new_left.iter())
            .filter_map(|n| {
                let e = desired.tables[*n].entity.as_deref()?;
                same_entity(old_entity, e).then_some((*n, e))
            })
            .collect();
        let [(new, new_entity)] = found[..] else {
            continue;
        };
        let back = (old_left.iter())
            .filter(|o| {
                previous.tables[**o]
                    .entity
                    .as_deref()
                    .is_some_and(|e| same_entity(e, new_entity))
            })
            .count();
        if back != 1 {
            continue;
        }
        let name_to_a_new_struct = old != new
            && (desired.tables.get(old))
                .and_then(|t| t.entity.as_deref())
                .is_some_and(|e| !known(e));
        old_left.remove(old);
        new_left.remove(new);
        if name_to_a_new_struct {
            new_left.remove(old);
            ask(old, &[new]);
            continue;
        }
        pairs.push((&previous.tables[old], &desired.tables[new]));
        pair(old, new, &mut renames);
    }

    // 2. same name, unless the old struct is still wanted elsewhere (moved to another
    // module, so rule 1 missed it) and a struct with no history takes its name
    for name in new_left.clone() {
        let kept = match answer(name) {
            Some(Some(to)) if to != name => continue,
            Some(_) => true,
            None => false,
        };
        if !old_left.contains(name) {
            continue;
        }
        let old_entity = previous.tables[name].entity.as_deref();
        let new_entity = desired.tables[name].entity.as_deref();
        // the old struct's name elsewhere: every one of them is a candidate
        let moved: Vec<&QualifiedName> = match (old_entity, new_entity) {
            (Some(o), Some(n)) if !kept && last(o) != last(n) && !known(n) => (new_left.iter())
                .filter(|m| {
                    **m != name
                        && desired.tables[**m]
                            .entity
                            .as_deref()
                            .is_some_and(|e| last(e) == last(o))
                })
                .copied()
                .collect(),
            _ => Vec::new(),
        };
        old_left.remove(name);
        new_left.remove(name);
        if !moved.is_empty() {
            for m in &moved {
                new_left.remove(*m);
            }
            ask(name, &moved);
            continue;
        }
        pairs.push((&previous.tables[name], &desired.tables[name]));
    }

    // answers, for old tables rules 1 and 2 didn't match. A target that is gone or taken is
    // ignored and the heuristics decide.
    for (old, answer) in &decisions.table_renames {
        if !old_left.contains(old) {
            continue;
        }
        match answer {
            Some(new) => {
                let Some(new) = new_left.get(new).copied() else {
                    continue;
                };
                pairs.push((&previous.tables[old], &desired.tables[new]));
                pair(old, new, &mut renames);
                new_left.remove(new);
            }
            None => renames.unmanaged.push(old.clone()),
        }
        old_left.remove(old);
    }

    // 3. shared columns, unique both ways. `back` counts over every leftover old table,
    // not just the ones not visited yet.
    let rule3: BTreeSet<&QualifiedName> = old_left
        .iter()
        .copied()
        .filter(|o| previous.tables[*o].entity.is_some())
        .collect();
    let candidates = |old: &TableDef, pool: &BTreeSet<&QualifiedName>| -> Vec<QualifiedName> {
        pool.iter()
            .filter(|n| shared(old, &desired.tables[**n]) >= threshold(old))
            .map(|n| (*n).clone())
            .collect()
    };
    let mut lost: Vec<&QualifiedName> = Vec::new();
    for old in old_left.clone() {
        let old_table = &previous.tables[old];
        if old_table.entity.is_none() {
            old_left.remove(old);
            continue;
        }
        let cands = candidates(old_table, &new_left);
        match cands.as_slice() {
            [] => lost.push(old),
            [new] => {
                let new_table = &desired.tables[new];
                let back: Vec<_> = rule3
                    .iter()
                    .filter(|o| {
                        shared(&previous.tables[**o], new_table) >= threshold(&previous.tables[**o])
                    })
                    .collect();
                if back.len() == 1 {
                    pairs.push((old_table, new_table));
                    pair(old, new, &mut renames);
                    new_left.remove(new);
                } else {
                    conflicts.push(Conflict::AmbiguousTableRename {
                        old: old.clone(),
                        candidates: cands.clone(),
                    });
                }
            }
            _ => conflicts.push(Conflict::AmbiguousTableRename {
                old: old.clone(),
                candidates: cands,
            }),
        }
        old_left.remove(old);
    }

    // 4. a table that lost its struct, still in the database, and a new entity table not
    // there yet sharing a column besides the key: a struct moved and its table renamed, or
    // two unrelated changes? The user says. Otherwise it's just no longer managed
    let fresh: Vec<&QualifiedName> = (new_left.iter())
        .filter(|n| desired.tables[**n].entity.is_some() && actual.table(n).is_none())
        .copied()
        .collect();
    for old in lost {
        let old_table = &previous.tables[old];
        let candidates: Vec<QualifiedName> = (fresh.iter())
            .filter(|n| shares_a_non_key_column(old_table, &desired.tables[**n]))
            .map(|n| (*n).clone())
            .collect();
        if candidates.is_empty() || actual.table(old).is_none() {
            renames.unmanaged.push(old.clone());
        } else {
            conflicts.push(Conflict::AmbiguousTableRename {
                old: old.clone(),
                candidates,
            });
        }
    }

    for (old, new) in pairs {
        columns(old, new, decisions, &mut renames, &mut conflicts);
    }
    (renames, conflicts)
}

/// Splits a matched pair in another schema into a move and, if the name changed too, a
/// rename in the new schema.
fn pair(old: &QualifiedName, new: &QualifiedName, renames: &mut Renames) {
    let mut from = old.clone();
    if old.schema != new.schema {
        from = QualifiedName {
            schema: new.schema.clone(),
            name: old.name.clone(),
        };
        renames.moves.push((old.clone(), from.clone()));
    }
    if from != *new {
        renames.tables.push((from, new.clone()));
    }
}

fn columns(
    old: &TableDef,
    new: &TableDef,
    decisions: &Decisions,
    renames: &mut Renames,
    conflicts: &mut Vec<Conflict>,
) {
    let mut removed: Vec<&ColumnDef> = old
        .columns
        .iter()
        .filter(|c| new.columns.iter().all(|n| n.name != c.name))
        .collect();
    let mut added: Vec<&ColumnDef> = new
        .columns
        .iter()
        .filter(|c| old.columns.iter().all(|o| o.name != c.name))
        .collect();

    removed.retain(|o| {
        match decisions
            .column_renames
            .get(&(new.name.clone(), o.name.clone()))
        {
            Some(Some(target)) => {
                if let Some(pos) = added.iter().position(|n| &n.name == target) {
                    renames
                        .columns
                        .push((new.name.clone(), o.name.clone(), target.clone()));
                    added.remove(pos);
                    false
                } else {
                    // taken or not there: back to the heuristics
                    true
                }
            }
            Some(None) => false, // drop and add
            None => true,
        }
    });

    let mut i = 0;
    while i < removed.len() {
        let o = removed[i];
        let cands: Vec<usize> = (0..added.len())
            .filter(|&k| compatible(&o.ty, &added[k].ty))
            .collect();
        if let [k] = cands[..] {
            let back = removed
                .iter()
                .filter(|r| compatible(&r.ty, &added[k].ty))
                .count();
            if back == 1 {
                renames
                    .columns
                    .push((new.name.clone(), o.name.clone(), added[k].name.clone()));
                added.remove(k);
                removed.remove(i);
                continue;
            }
        }
        i += 1;
    }

    if !removed.is_empty() && !added.is_empty() {
        conflicts.push(Conflict::AmbiguousColumnRename {
            table: new.name.clone(),
            removed: removed.into_iter().cloned().collect(),
            added: added.into_iter().cloned().collect(),
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TableDef;
    use crate::planning::test_support::q;
    use canyon_core::types::SqlType::*;

    fn t(entity: &str, name: &str, cols: &[(&str, canyon_core::types::SqlType)]) -> TableDef {
        let mut b = TableDef::builder(entity, name);
        for (c, ty) in cols {
            b = b.column(c, *ty, true);
        }
        b.build().unwrap()
    }
    fn m(tables: Vec<TableDef>) -> SchemaModel {
        SchemaModel::from_tables(tables).unwrap()
    }
    /// The database as the previous run left it.
    fn res(prev: &SchemaModel, want: &SchemaModel, d: &Decisions) -> (Renames, Vec<Conflict>) {
        resolve(prev, want, prev, d)
    }
    fn none() -> Decisions {
        Decisions::default()
    }

    #[test]
    fn same_table_name_is_the_same_table() {
        let (r, c) = res(
            &m(vec![t("Old", "player", &[("id", Int)])]),
            &m(vec![t("New", "player", &[("id", Int)])]),
            &none(),
        );
        assert!(r.tables.is_empty() && c.is_empty());
    }

    #[test]
    fn same_struct_new_table_name_is_a_rename() {
        let (r, c) = res(
            &m(vec![t("Player", "player", &[("id", Int)])]),
            &m(vec![t("Player", "players", &[("id", Int)])]),
            &none(),
        );
        assert_eq!(r.tables, [(q("player"), q("players"))]);
        assert!(c.is_empty());
    }

    #[test]
    fn struct_renamed_and_a_column_added_is_a_rename() {
        let prev = m(vec![t(
            "Player",
            "player",
            &[("id", Int), ("name", Text { max_len: None })],
        )]);
        let want = m(vec![t(
            "Gamer",
            "gamer",
            &[("id", Int), ("name", Text { max_len: None }), ("age", Int)],
        )]);
        let (r, c) = res(&prev, &want, &none());
        assert_eq!(r.tables, [(q("player"), q("gamer"))]);
        assert!(c.is_empty());
    }

    #[test]
    fn exactly_half_the_columns_is_enough() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int), ("z", Date)])]);
        let (r, c) = res(&prev, &want, &none());
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert!(
            matches!(c[..], [Conflict::AmbiguousColumnRename { .. }]),
            "y gone, z added: ask"
        );
    }

    #[test]
    fn a_lost_table_with_nothing_new_is_unmanaged() {
        let prev = m(vec![
            t("A", "a", &[("x", Int), ("y", Int), ("w", Int)]),
            t("K", "k", &[("id", Int)]),
        ]);
        let want = m(vec![t("K", "k", &[("id", Int)])]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.tables.is_empty() && c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);
    }

    #[test]
    fn a_lost_table_and_a_new_one_sharing_a_column_is_asked() {
        // b shares x, 1 of a's 3 columns: below half, so rule 3 doesn't take it
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int), ("w", Int)])]);
        let want = m(vec![
            t("B", "b", &[("x", Int), ("z", Date)]),
            t("C", "c", &[("id", Int)]),
        ]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.tables.is_empty() && r.unmanaged.is_empty());
        assert_eq!(
            c,
            [Conflict::AmbiguousTableRename {
                old: q("a"),
                candidates: vec![q("b")],
            }]
        );
    }

    #[test]
    fn the_guard_takes_the_answers() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int), ("w", Int)])]);
        let want = m(vec![t("B", "b", &[("id", Int), ("x", Int)])]);

        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("b")));
        let (r, c) = res(&prev, &want, &d);
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert!(r.unmanaged.is_empty());
        // the columns of the pair are asked as usual
        assert!(matches!(c[..], [Conflict::AmbiguousColumnRename { .. }]));

        let mut d = none();
        d.table_renames.insert(q("a"), None);
        let (r, c) = res(&prev, &want, &d);
        assert!(r.tables.is_empty() && c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);

        // stale: the answered table is gone, so the new one is asked again
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("gone")));
        let (r, c) = res(&prev, &want, &d);
        assert!(r.tables.is_empty() && r.unmanaged.is_empty());
        assert!(
            matches!(&c[..], [Conflict::AmbiguousTableRename { candidates, .. }] if candidates == &[q("b")])
        );
    }

    #[test]
    fn an_unrelated_new_table_is_not_asked() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int), ("w", Int)])]);
        let want = m(vec![t("B", "b", &[("id", Int)])]);
        let (r, c) = res(&prev, &want, &none());
        assert!(c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);
    }

    #[test]
    fn the_key_alone_is_not_a_shared_column() {
        let keyed = |entity: &str, name: &str, other: &str| {
            (TableDef::builder(entity, name))
                .column("id", Int, false)
                .primary_key(None)
                .column(other, Int, true)
                .column(&format!("{other}2"), Int, true)
                .build()
                .unwrap()
        };
        let prev = m(vec![keyed("A", "a", "x")]);
        let want = m(vec![keyed("B", "b", "z")]);
        let (r, c) = res(&prev, &want, &none());
        assert!(c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);
    }

    #[test]
    fn a_lost_table_gone_from_the_database_is_not_asked() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int), ("w", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int)])]);
        let (r, c) = resolve(&prev, &want, &m(vec![]), &none());
        assert!(c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);
    }

    #[test]
    fn a_new_table_already_in_the_database_is_not_a_candidate() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int), ("w", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int)])]);
        let actual = m(vec![
            prev.tables[&q("a")].clone(),
            want.tables[&q("b")].clone(),
        ]);
        let (r, c) = resolve(&prev, &want, &actual, &none());
        assert!(c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);
    }

    #[test]
    fn a_keyless_id_alone_is_not_a_shared_column() {
        let prev = m(vec![t("A", "a", &[("id", Int), ("x", Int), ("y", Int)])]);
        let want = m(vec![t("B", "b", &[("id", Int), ("z", Int)])]);
        let (r, c) = res(&prev, &want, &none());
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.unmanaged, [q("a")]);
    }

    #[test]
    fn two_lost_tables_and_one_new_one() {
        let prev = m(vec![
            t("A", "a", &[("x", Int), ("y", Int), ("w", Int)]),
            t("C", "c", &[("p", Int), ("r", Int), ("s", Int)]),
        ]);
        let want = m(vec![t("B", "b", &[("x", Int), ("p", Int)])]);
        let (_, c) = res(&prev, &want, &none());
        assert_eq!(c.len(), 2, "both asked, same candidate");
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("b")));
        let (r, c) = res(&prev, &want, &d);
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert_eq!(r.unmanaged, [q("c")]);
        assert!(matches!(c[..], [Conflict::AmbiguousColumnRename { .. }]));
    }

    #[test]
    fn a_new_table_another_rule_took_is_not_a_guard_candidate() {
        // a → b by its struct, c lost its struct: nothing new is left, so no question
        let prev = m(vec![
            t("A", "a", &[("id", Int)]),
            t("C", "c", &[("x", Int), ("y", Int)]),
        ]);
        let want = m(vec![t("A", "b", &[("id", Int)])]);
        let (r, c) = res(&prev, &want, &none());
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert_eq!(r.unmanaged, [q("c")]);
        assert!(c.is_empty());
    }

    #[test]
    fn an_earlier_old_table_that_also_matched_makes_it_ambiguous() {
        let prev = m(vec![
            t("A", "a", &[("x", Int), ("y", Int)]),
            t("B", "b", &[("x", Int), ("y", Int)]),
        ]);
        let want = m(vec![t("C", "c", &[("x", Int), ("y", Int)])]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.tables.is_empty(), "a and b both fit c: no rename");
        assert_eq!(c.len(), 2);
        assert!(
            c.iter()
                .all(|c| matches!(c, Conflict::AmbiguousTableRename { .. }))
        );
    }

    #[test]
    fn a_hand_made_table_is_left_alone_on_a_first_run() {
        let hand = TableDef::builder("", "notes");
        let hand = hand
            .column("id", Int, true)
            .column("body", Date, true)
            .build()
            .unwrap();
        let mut hand = hand;
        hand.entity = None;
        let actual = m(vec![hand]);
        let previous = previous_from_database(&actual, &[]);
        let want = m(vec![t(
            "Comment",
            "comment",
            &[("id", Int), ("text", Date)],
        )]);
        let (r, c) = res(previous.model(), &want, &none());
        assert!(r.tables.is_empty() && r.unmanaged.is_empty() && c.is_empty());
        // the same table in a snapshot (entity known) is a rename
        let snapshot = m(vec![t("Note", "notes", &[("id", Int), ("body", Date)])]);
        let (r, _) = res(&snapshot, &want, &none());
        assert_eq!(r.tables, [(q("notes"), q("comment"))]);
    }

    #[test]
    fn two_columns_answered_to_the_same_target_are_not_dropped() {
        let prev = m(vec![t("P", "p", &[("id", Int), ("a", Int), ("b", Int)])]);
        let want = m(vec![t("P", "p", &[("id", Int), ("c", Int), ("d", Date)])]);
        let mut d = none();
        let c_ = Ident::new("c").unwrap();
        d.column_renames
            .insert((q("p"), Ident::new("a").unwrap()), Some(c_.clone()));
        d.column_renames
            .insert((q("p"), Ident::new("b").unwrap()), Some(c_));
        let (r, c) = res(&prev, &want, &d);
        assert_eq!(r.columns.len(), 1);
        assert!(
            matches!(&c[..], [Conflict::AmbiguousColumnRename { removed, .. }] if removed.len() == 1)
        );
    }

    #[test]
    fn table_answers_allow_deny_and_stale() {
        let prev = m(vec![t("A", "a", &[("x", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int)])]);
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("b")));
        let (r, c) = res(&prev, &want, &d);
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert!(c.is_empty());

        let mut d = none();
        d.table_renames.insert(q("a"), None);
        let (r, _) = res(&prev, &want, &d);
        assert!(r.tables.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);

        // target not in the model: the heuristics decide (they find b)
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("gone")));
        let (r, _) = res(&prev, &want, &d);
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert!(r.unmanaged.is_empty());

        // a deny for a name that still exists in the model is ignored
        let same = m(vec![t("A", "a", &[("x", Int)])]);
        let mut d = none();
        d.table_renames.insert(q("a"), None);
        let (r, _) = res(&prev, &same, &d);
        assert!(r.tables.is_empty() && r.unmanaged.is_empty());
    }

    #[test]
    fn two_candidates_is_ambiguous() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int)])]);
        let want = m(vec![
            t("B", "b", &[("x", Int), ("y", Int)]),
            t("C", "c", &[("x", Int), ("y", Int)]),
        ]);
        let (_, c) = res(&prev, &want, &none());
        assert!(
            matches!(&c[..], [Conflict::AmbiguousTableRename { candidates, .. }] if candidates.len() == 2)
        );
    }

    #[test]
    fn one_compatible_column_pair_is_a_column_rename() {
        let prev = m(vec![t(
            "P",
            "p",
            &[("id", Int), ("name", Text { max_len: None })],
        )]);
        let want = m(vec![t(
            "P",
            "p",
            &[("id", Int), ("full_name", Text { max_len: None })],
        )]);
        let (r, c) = res(&prev, &want, &none());
        assert_eq!(
            r.columns,
            [(
                q("p"),
                Ident::new("name").unwrap(),
                Ident::new("full_name").unwrap()
            )]
        );
        assert!(c.is_empty());
    }

    #[test]
    fn two_strings_renamed_at_once_is_ambiguous() {
        let s = Text { max_len: None };
        let prev = m(vec![t("P", "p", &[("first_name", s), ("last_name", s)])]);
        let want = m(vec![t("P", "p", &[("given_name", s), ("family_name", s)])]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.columns.is_empty());
        assert!(matches!(c[..], [Conflict::AmbiguousColumnRename { .. }]));
    }

    #[test]
    fn removed_and_added_with_other_types_is_ambiguous() {
        let prev = m(vec![t("P", "p", &[("id", Int), ("age", Int)])]);
        let want = m(vec![t("P", "p", &[("id", Int), ("birth_date", Date)])]);
        let (_, c) = res(&prev, &want, &none());
        assert!(matches!(c[..], [Conflict::AmbiguousColumnRename { .. }]));
    }

    #[test]
    fn decisions_answer_the_ambiguity() {
        let prev = m(vec![t("P", "p", &[("id", Int), ("age", Int)])]);
        let want = m(vec![t("P", "p", &[("id", Int), ("birth_date", Date)])]);
        let mut d = none();
        d.column_renames.insert(
            (q("p"), Ident::new("age").unwrap()),
            Some(Ident::new("birth_date").unwrap()),
        );
        let (r, c) = res(&prev, &want, &d);
        assert!(c.is_empty());
        assert_eq!(r.columns.len(), 1);
        let mut d = none();
        d.column_renames
            .insert((q("p"), Ident::new("age").unwrap()), None);
        let (r, c) = res(&prev, &want, &d);
        assert!(c.is_empty() && r.columns.is_empty(), "None = drop and add");
    }

    #[test]
    fn only_removed_columns_are_not_renames() {
        let prev = m(vec![t("P", "p", &[("id", Int), ("nick", Int)])]);
        let want = m(vec![t("P", "p", &[("id", Int)])]);
        let (r, c) = res(&prev, &want, &none());
        assert!(
            r.columns.is_empty() && c.is_empty(),
            "the diff turns it into a destructive DropColumn"
        );
    }

    #[test]
    fn first_run_uses_legacy_memory_for_struct_names() {
        let actual = m(vec![t("ignored", "league", &[("id", Int)])]);
        let previous = previous_from_database(
            &actual,
            &[LegacyRow {
                struct_name: "League".into(),
                table: "league".into(),
            }],
        );
        assert!(!previous.is_snapshot());
        let want = m(vec![t("app::models::League", "leagues", &[("id", Int)])]);
        let (r, _) = res(previous.model(), &want, &none());
        assert_eq!(r.tables, [(q("league"), q("leagues"))]);
    }

    #[test]
    fn structs_that_swap_table_names_are_two_renames() {
        // `a` keeps `A`'s rows even though a table called `a` is still wanted
        let (r, c) = res(
            &m(vec![
                t("app::A", "a", &[("id", Int)]),
                t("app::B", "b", &[("id", Int)]),
            ]),
            &m(vec![
                t("app::A", "b", &[("id", Int)]),
                t("app::B", "a", &[("id", Int)]),
            ]),
            &none(),
        );
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("a"), q("b")), (q("b"), q("a"))]);
    }

    #[test]
    fn the_struct_path_is_the_identity() {
        // two `Account`s in different modules, both renaming their table
        let (r, c) = res(
            &m(vec![
                t("app::billing::Account", "billing_account", &[("id", Int)]),
                t(
                    "app::auth::Account",
                    "auth_account",
                    &[("id", Int), ("pw", Text { max_len: None })],
                ),
            ]),
            &m(vec![
                t(
                    "app::auth::Account",
                    "logins",
                    &[("id", Int), ("pw", Text { max_len: None })],
                ),
                t("app::billing::Account", "invoices_owner", &[("id", Int)]),
            ]),
            &none(),
        );
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(
            r.tables,
            [
                (q("auth_account"), q("logins")),
                (q("billing_account"), q("invoices_owner"))
            ]
        );
    }

    #[test]
    fn a_new_struct_on_a_name_a_known_struct_gives_up_is_asked() {
        // `Player` moves to `new_player` and a new `Gamer` takes `player`, or `Player`
        // was renamed to `Gamer` and a new `Player` came: the model can't tell
        let prev = m(vec![t("app::Player", "player", &[("id", Int)])]);
        let want = m(vec![
            t("app::Gamer", "player", &[("id", Int)]),
            t("app::Player", "new_player", &[("id", Int)]),
        ]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.tables.is_empty(), "{r:?}");
        assert_eq!(
            c,
            [Conflict::AmbiguousTableRename {
                old: q("player"),
                candidates: vec![q("new_player")],
            }]
        );

        // the answers: the table follows the struct, or keeps its name
        let mut d = none();
        d.table_renames.insert(q("player"), Some(q("new_player")));
        let (r, c) = res(&prev, &want, &d);
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("player"), q("new_player"))]);
        let mut d = none();
        d.table_renames.insert(q("player"), None);
        let (r, c) = res(&prev, &want, &d);
        assert!(c.is_empty() && r.tables.is_empty(), "{r:?} {c:?}");
    }

    #[test]
    fn a_moved_struct_whose_name_a_new_struct_takes_is_asked() {
        // `Player` moves module and renames its table; a new `Other` takes `player`
        let prev = m(vec![t("app::old::Player", "player", &[("id", Int)])]);
        let want = m(vec![
            t("app::new::Player", "players", &[("id", Int)]),
            t("app::Other", "player", &[("id", Int)]),
        ]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.tables.is_empty(), "{r:?}");
        assert_eq!(
            c,
            [Conflict::AmbiguousTableRename {
                old: q("player"),
                candidates: vec![q("players")],
            }]
        );
        let mut d = none();
        d.table_renames.insert(q("player"), Some(q("players")));
        let (r, c) = res(&prev, &want, &d);
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("player"), q("players"))]);
        let mut d = none();
        d.table_renames.insert(q("player"), None);
        let (r, c) = res(&prev, &want, &d);
        assert!(c.is_empty() && r.tables.is_empty(), "{r:?} {c:?}");
    }

    #[test]
    fn every_place_the_moved_struct_might_be_is_a_candidate() {
        let prev = m(vec![t("app::old::Player", "player", &[("id", Int)])]);
        let want = m(vec![
            t("app::Other", "player", &[("id", Int)]),
            t("app::a::Player", "pa", &[("id", Int)]),
            t("app::b::Player", "pb", &[("id", Int)]),
        ]);
        let (r, c) = res(&prev, &want, &none());
        assert!(r.tables.is_empty(), "{r:?}");
        assert_eq!(
            c,
            [Conflict::AmbiguousTableRename {
                old: q("player"),
                candidates: vec![q("pa"), q("pb")],
            }]
        );
    }

    #[test]
    fn same_entity_cases() {
        assert!(same_entity("app::a::P", "app::a::P"));
        assert!(same_entity("P", "app::a::P"));
        assert!(!same_entity("P", "app::a::BigP"));
        assert!(
            !same_entity("a::P", "app::a::P"),
            "a path is never a suffix match"
        );
        assert!(!same_entity("app::a::P", "app::b::P"));
    }

    #[test]
    fn a_bare_name_matches_one_path_only() {
        // A bare name (old `canyon_memory` row, or a snapshot from before paths)
        let one = res(
            &m(vec![t("Player", "player", &[("id", Int)])]),
            &m(vec![t("app::Player", "players", &[("id", Int)])]),
            &none(),
        );
        assert_eq!(one.0.tables, [(q("player"), q("players"))]);

        // Two `Account` paths: the struct decides nothing, the table name does
        let (r, c) = res(
            &m(vec![t("Account", "account", &[("id", Int)])]),
            &m(vec![
                t("app::a::Account", "account", &[("id", Int)]),
                t("app::b::Account", "other", &[("x", BigInt)]),
            ]),
            &none(),
        );
        assert!(r.tables.is_empty() && c.is_empty(), "{r:?} {c:?}");
    }

    #[test]
    fn a_struct_moved_to_another_module_keeps_its_table() {
        // New path, same table name: rule 2 pairs them, no rename
        let (r, c) = res(
            &m(vec![t("app::old::Player", "player", &[("id", Int)])]),
            &m(vec![t("app::new::Player", "player", &[("id", Int)])]),
            &none(),
        );
        assert!(r.tables.is_empty() && c.is_empty());
    }

    #[test]
    fn moved_module_and_renamed_table_falls_back_to_shared_columns() {
        let (r, c) = res(
            &m(vec![t(
                "app::old::Player",
                "player",
                &[("id", Int), ("name", Int)],
            )]),
            &m(vec![t(
                "app::new::Player",
                "players",
                &[("id", Int), ("name", Int)],
            )]),
            &none(),
        );
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("player"), q("players"))]);
    }

    fn in_schema(entity: &str, schema: &str, name: &str) -> TableDef {
        TableDef::builder(entity, name)
            .schema(schema)
            .column("id", Int, true)
            .column("born", Date, true)
            .build()
            .unwrap()
    }

    #[test]
    fn same_struct_in_another_schema_is_a_move() {
        let prev = m(vec![t("Player", "player", &[("id", Int)])]);
        let moved = TableDef::builder("Player", "player")
            .schema("s")
            .column("id", Int, true)
            .build()
            .unwrap();
        let (r, c) = res(&prev, &m(vec![moved]), &none());
        assert_eq!(r.moves, [(q("player"), q("s.player"))]);
        assert!(r.tables.is_empty() && c.is_empty());
    }

    #[test]
    fn move_and_rename_together() {
        let prev = m(vec![t("Player", "player", &[("id", Int)])]);
        let moved = TableDef::builder("Player", "gamer")
            .schema("s")
            .column("id", Int, true)
            .build()
            .unwrap();
        let (r, _) = res(&prev, &m(vec![moved]), &none());
        assert_eq!(r.moves, [(q("player"), q("s.player"))]);
        assert_eq!(r.tables, [(q("s.player"), q("s.gamer"))]);
    }

    #[test]
    fn back_to_the_default_schema_is_a_move() {
        let prev = m(vec![in_schema("Player", "s", "player")]);
        let want = m(vec![t("Player", "player", &[("id", Int), ("born", Date)])]);
        let (r, c) = res(&prev, &want, &none());
        assert_eq!(r.moves, [(q("s.player"), q("player"))]);
        assert!(r.tables.is_empty() && c.is_empty());
    }

    #[test]
    fn shared_columns_work_across_schemas() {
        let prev = m(vec![t("A", "a", &[("id", Int), ("born", Date)])]);
        let want = m(vec![in_schema("B", "s", "b")]);
        let (r, c) = res(&prev, &want, &none());
        assert_eq!(r.moves, [(q("a"), q("s.a"))]);
        assert_eq!(r.tables, [(q("s.a"), q("s.b"))]);
        assert!(c.is_empty());
    }

    #[test]
    fn an_answer_in_another_schema_is_a_move_and_a_rename() {
        let prev = m(vec![t("A", "a", &[("x", Int)])]);
        let want = m(vec![in_schema("B", "s", "b"), t("C", "c", &[("x", Int)])]);
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("s.b")));
        let (r, c) = res(&prev, &want, &d);
        assert_eq!(r.moves, [(q("a"), q("s.a"))]);
        assert_eq!(r.tables, [(q("s.a"), q("s.b"))]);
        assert!(c.is_empty());
    }
}
