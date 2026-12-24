//! Which tables and columns were renamed since the last run.
//!
//! For tables, the first rule that matches wins:
//! 1. The same entity (the struct's path,
//!    [`EntitySchema::PATH`](crate::registry::EntitySchema::PATH)), one on each side.
//! 2. The same table name.
//! 3. A guess from shared columns.
//!
//! The struct goes first: two entities that swap their `table_name` are two renames (a
//! swap conflict), not two tables that each keep the other's rows. When a struct with no
//! history takes the name a known struct leaves, the model can't tell a renamed table
//! from a new struct on the old name, so we ask (`AmbiguousTableRename`).
//!
//! The guess only counts columns besides the key (with no primary key, `id` is the key).
//! It only pairs an old table that's still in the database with a new one that isn't
//! there yet, or with what an earlier run left when it stopped in the middle of that
//! rename. A new table is a candidate when it has at least `inferred_rename_threshold`
//! percent of the old table's counted columns (rounded up, at least one), with the same
//! name and a compatible type. A table with no counted column is never guessed. When
//! there's exactly one candidate on each side, that's the guess: it's applied with
//! `allow_inferred_renames`, and asked otherwise (`AmbiguousTableRename`). More than one
//! candidate is always asked.
//!
//! An old table with no match is left alone, never dropped. If it's still in the
//! database, and a new entity table that isn't there yet shares a counted column with it,
//! the user says if it's that table renamed (`AmbiguousTableRename`).
//!
//! For the columns of a matched pair: the same name, or else exactly one compatible
//! candidate on each side, or else we ask (`AmbiguousColumnRename`).

use super::conflict::Conflict;
use super::decisions::Decisions;
use crate::model::{
    ColumnDef, Compat, Ident, Logical, QualifiedName, SchemaModel, TableDef, compat,
};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Renames {
    /// Name to new name, in the same schema. For a moved table, the name after the move.
    pub(crate) tables: Vec<(QualifiedName, QualifiedName)>,
    /// Old name to the same name in another schema. These run before `tables`.
    pub(crate) moves: Vec<(QualifiedName, QualifiedName)>,
    /// (new table name, old column, new column).
    pub(crate) columns: Vec<(QualifiedName, Ident, Ident)>,
    /// Old tables with no match. They're not managed anymore, but not dropped.
    pub(crate) unmanaged: Vec<QualifiedName>,
    /// Renames guessed from shared columns and applied without asking
    /// (`allow_inferred_renames`).
    pub(crate) inferred: Vec<Guess>,
}

/// A table rename guessed from shared columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Guess {
    pub(crate) from: QualifiedName,
    pub(crate) to: QualifiedName,
    /// Columns of `from` besides the key that `to` has.
    pub(crate) shared: usize,
    /// Columns of `from` besides the key.
    pub(crate) counted: usize,
}

#[derive(Debug, Clone)]
pub(crate) enum Previous {
    Snapshot(SchemaModel),
    Synthesized(SchemaModel),
}

impl Previous {
    pub(crate) fn model(&self) -> &SchemaModel {
        match self {
            Self::Snapshot(m) | Self::Synthesized(m) => m,
        }
    }
    pub(crate) fn is_snapshot(&self) -> bool {
        matches!(self, Self::Snapshot(_))
    }
}

#[derive(Debug, Clone)]
pub struct LegacyRow {
    pub struct_name: String,
    pub table: String,
}

/// The first run: the database is the previous model, and old `canyon_memory` rows give
/// the struct names.
pub(crate) fn previous_from_database(actual: &SchemaModel, legacy: &[LegacyRow]) -> Previous {
    let mut model = actual.clone();
    for table in model.tables.values_mut() {
        table.entity = legacy
            .iter()
            .find(|row| table.name.schema.is_none() && row.table == table.name.name.as_str())
            .map(|row| row.struct_name.clone());
    }
    Previous::Synthesized(model)
}

/// `true` if `old` (previous model) and `new` (an entity's path, `module_path!()` + name)
/// are the same struct. A name without path (`Player`, from an old `canyon_memory` row or
/// a snapshot from before paths) matches a path that ends with it.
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

/// `true` if `column` is the key of `table`: in its primary key, or named `id` when it has none.
fn is_key(table: &TableDef, column: &Ident) -> bool {
    match &table.primary_key {
        Some(pk) => pk.columns.contains(column),
        None => column.as_str() == "id",
    }
}

/// The columns of `table` a guess counts: all of them except the key.
fn counted(table: &TableDef) -> impl Iterator<Item = &ColumnDef> {
    (table.columns.iter()).filter(|c| !is_key(table, &c.name))
}

/// How many of the counted columns of `old` are also in `new`, with the same name and a
/// type the values fit in. Two unrelated tables that only have `id` in common share
/// nothing here.
fn shared(old: &TableDef, new: &TableDef) -> usize {
    counted(old)
        .filter(|o| counted(new).any(|n| n.name == o.name && compatible(&o.ty, &n.ty)))
        .count()
}

/// How many shared columns a new table needs to be a guessed rename of `old`: `threshold`
/// percent of the counted columns of `old`, rounded up, and at least one. `None` when
/// `old` has no counted column, because then it's never guessed.
fn needed(old: &TableDef, threshold: u8) -> Option<usize> {
    match counted(old).count() {
        0 => None,
        n => Some((n * usize::from(threshold)).div_ceil(100).max(1)),
    }
}

/// `true` if `new` has enough of the counted columns of `old` to be a guessed rename of it.
fn fits(old: &TableDef, new: &TableDef, threshold: u8) -> bool {
    needed(old, threshold).is_some_and(|n| shared(old, new) >= n)
}

/// The renames since the previous model. Only old tables with an `entity` can be renamed
/// or end up in `unmanaged`. A snapshot has one for every table, and a model built from
/// the database only has one for the tables an old `canyon_memory` row named. Tables made
/// by hand are never compared or dropped, except when an entity has the same name.
///
/// The rules run in the order of the module doc, with the user's answers between "same
/// name" and the guess. Each rule takes the tables the earlier ones left.
pub(crate) fn resolve(
    previous: &SchemaModel,
    desired: &SchemaModel,
    actual: &SchemaModel,
    decisions: &Decisions,
) -> (Renames, Vec<Conflict>) {
    let mut m = Matching::new(previous, desired, actual, decisions);
    m.same_struct();
    m.same_name();
    m.answers();
    let lost = m.shared_columns();
    m.lost_structs(lost);
    m.finish()
}

/// The tables no rule has matched yet, and what the rules found so far.
struct Matching<'a> {
    previous: &'a SchemaModel,
    desired: &'a SchemaModel,
    actual: &'a SchemaModel,
    decisions: &'a Decisions,
    old_left: BTreeSet<&'a QualifiedName>,
    new_left: BTreeSet<&'a QualifiedName>,
    /// Matched tables, whose columns are compared at the end.
    pairs: Vec<(&'a TableDef, &'a TableDef)>,
    renames: Renames,
    conflicts: Vec<Conflict>,
}

impl<'a> Matching<'a> {
    fn new(
        previous: &'a SchemaModel,
        desired: &'a SchemaModel,
        actual: &'a SchemaModel,
        decisions: &'a Decisions,
    ) -> Self {
        Matching {
            previous,
            desired,
            actual,
            decisions,
            old_left: previous.tables.keys().collect(),
            new_left: desired.tables.keys().collect(),
            pairs: Vec::new(),
            renames: Renames::default(),
            conflicts: Vec::new(),
        }
    }

    /// `true` for an entity the previous model has: a struct with history.
    fn known(&self, e: &str) -> bool {
        (self.previous.tables.values())
            .any(|o| o.entity.as_deref().is_some_and(|oe| same_entity(oe, e)))
    }

    /// The user's answer for `old`: `Some(new name)`, or `None` for "not a rename".
    fn answer(&self, old: &QualifiedName) -> Option<&'a Option<QualifiedName>> {
        self.decisions.table_renames.get(old)
    }

    /// Leaves the choice to the user: `AmbiguousTableRename` for `old` with these
    /// candidates ("not a rename" keeps the table with its name).
    fn ask(&mut self, old: &QualifiedName, candidates: &[&QualifiedName]) {
        self.conflicts.push(Conflict::AmbiguousTableRename {
            old: old.clone(),
            candidates: candidates.iter().map(|c| (*c).clone()).collect(),
        });
    }

    /// `old` is `new` now. Its columns get compared, and the rename (or move) is planned.
    fn matched(&mut self, old: &'a QualifiedName, new: &'a QualifiedName) {
        self.new_left.remove(new);
        self.pairs
            .push((&self.previous.tables[old], &self.desired.tables[new]));
        pair(old, new, &mut self.renames);
    }

    /// Rule 1: the same struct, one on each side. An old name without path that matches
    /// two paths decides nothing.
    fn same_struct(&mut self) {
        let (previous, desired) = (self.previous, self.desired);
        for old in self.old_left.clone() {
            let Some(old_entity) = &previous.tables[old].entity else {
                continue;
            };
            if self.answer(old).is_some() {
                continue;
            }
            let found: Vec<(&QualifiedName, &str)> = (self.new_left.iter())
                .filter_map(|n| {
                    let e = desired.tables[*n].entity.as_deref()?;
                    same_entity(old_entity, e).then_some((*n, e))
                })
                .collect();
            let [(new, new_entity)] = found[..] else {
                continue;
            };
            let back = (self.old_left.iter())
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
                    .is_some_and(|e| !self.known(e));
            self.old_left.remove(old);
            self.new_left.remove(new);
            if name_to_a_new_struct {
                self.new_left.remove(old);
                self.ask(old, &[new]);
                continue;
            }
            self.matched(old, new);
        }
    }

    /// Rule 2: the same name. Except when the old struct is still wanted with another
    /// table (it moved to another module, so rule 1 missed it) and a struct with no history
    /// takes its name.
    fn same_name(&mut self) {
        let (previous, desired) = (self.previous, self.desired);
        for name in self.new_left.clone() {
            let kept = match self.answer(name) {
                Some(Some(to)) if to != name => continue,
                Some(_) => true,
                None => false,
            };
            if !self.old_left.contains(name) {
                continue;
            }
            let old_entity = previous.tables[name].entity.as_deref();
            let new_entity = desired.tables[name].entity.as_deref();
            // Every new table whose struct has the old struct's name is a candidate
            let moved: Vec<&QualifiedName> = match (old_entity, new_entity) {
                (Some(o), Some(n)) if !kept && last(o) != last(n) && !self.known(n) => {
                    (self.new_left.iter())
                        .filter(|m| {
                            **m != name
                                && desired.tables[**m]
                                    .entity
                                    .as_deref()
                                    .is_some_and(|e| last(e) == last(o))
                        })
                        .copied()
                        .collect()
                }
                _ => Vec::new(),
            };
            self.old_left.remove(name);
            self.new_left.remove(name);
            if !moved.is_empty() {
                for m in &moved {
                    self.new_left.remove(*m);
                }
                self.ask(name, &moved);
                continue;
            }
            self.pairs
                .push((&previous.tables[name], &desired.tables[name]));
        }
    }

    /// The user's answers, for old tables that rules 1 and 2 didn't match. If the target
    /// is gone or taken, we ignore the answer and the next rules decide.
    fn answers(&mut self) {
        for (old, answer) in &self.decisions.table_renames {
            if !self.old_left.contains(old) {
                continue;
            }
            match answer {
                Some(new) => {
                    let Some(new) = self.new_left.get(new).copied() else {
                        continue;
                    };
                    self.matched(old, new);
                }
                None => self.renames.unmanaged.push(old.clone()),
            }
            self.old_left.remove(old);
        }
    }

    /// A rename needs the old table in the database and the new name free there. Except
    /// when an earlier run (MySQL) stopped in the middle: the old name is gone and its move
    /// or rename already ran, so the pair lets the plan go on from there.
    fn can_pair(&self, old: &QualifiedName, new: &QualifiedName) -> bool {
        let in_db = |n: &QualifiedName| self.actual.table(n).is_some();
        if in_db(old) {
            return !in_db(new);
        }
        let moved = QualifiedName {
            schema: new.schema.clone(),
            name: old.name.clone(),
        };
        in_db(new) || in_db(&moved)
    }

    /// Rule 3: shared columns, one candidate on each side. `back` counts over every old
    /// table left, not only the ones we haven't looked at yet. Returns the old tables with
    /// no candidate, for rule 4.
    fn shared_columns(&mut self) -> Vec<&'a QualifiedName> {
        let (previous, desired) = (self.previous, self.desired);
        let threshold = self.decisions.inferred_rename_threshold;
        let rule3: BTreeSet<&QualifiedName> = (self.old_left.iter().copied())
            .filter(|o| previous.tables[*o].entity.is_some())
            .collect();
        let mut lost: Vec<&QualifiedName> = Vec::new();
        for old in self.old_left.clone() {
            let old_table = &previous.tables[old];
            self.old_left.remove(old);
            if old_table.entity.is_none() {
                continue;
            }
            let cands: Vec<&QualifiedName> = (self.new_left.iter())
                .filter(|n| {
                    self.can_pair(old, n) && fits(old_table, &desired.tables[**n], threshold)
                })
                .copied()
                .collect();
            let unique = match cands[..] {
                [] => {
                    lost.push(old);
                    continue;
                }
                [new] => {
                    let new_table = &desired.tables[new];
                    let back = (rule3.iter())
                        .filter(|o| {
                            self.can_pair(o, new)
                                && fits(&previous.tables[**o], new_table, threshold)
                        })
                        .count();
                    (back == 1).then_some(new)
                }
                _ => None,
            };
            match unique {
                Some(new) if self.decisions.allow_inferred_renames => {
                    let new_table = &desired.tables[new];
                    self.renames.inferred.push(Guess {
                        from: old.clone(),
                        to: new.clone(),
                        shared: shared(old_table, new_table),
                        counted: counted(old_table).count(),
                    });
                    self.matched(old, new);
                }
                _ => self.ask(old, &cands),
            }
        }
        lost
    }

    /// Rule 4: a table that lost its struct and is still in the database, and a new entity
    /// table that isn't there yet and shares a column besides the key with it. Did a struct
    /// move and its table get renamed, or are these two unrelated changes? The user says.
    /// Otherwise the old table is just not managed anymore.
    fn lost_structs(&mut self, lost: Vec<&'a QualifiedName>) {
        let (previous, desired, actual) = (self.previous, self.desired, self.actual);
        let fresh: Vec<&QualifiedName> = (self.new_left.iter())
            .filter(|n| desired.tables[**n].entity.is_some() && actual.table(n).is_none())
            .copied()
            .collect();
        for old in lost {
            let old_table = &previous.tables[old];
            let candidates: Vec<&QualifiedName> = (fresh.iter())
                .filter(|n| shared(old_table, &desired.tables[**n]) > 0)
                .copied()
                .collect();
            if candidates.is_empty() || actual.table(old).is_none() {
                self.renames.unmanaged.push(old.clone());
            } else {
                self.ask(old, &candidates);
            }
        }
    }

    /// Compares the columns of every matched pair.
    fn finish(mut self) -> (Renames, Vec<Conflict>) {
        for (old, new) in self.pairs {
            columns(
                old,
                new,
                self.decisions,
                &mut self.renames,
                &mut self.conflicts,
            );
        }
        (self.renames, self.conflicts)
    }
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
                    // Taken or not there, so the next rules decide
                    true
                }
            }
            Some(None) => false, // not a rename: drop one and add the other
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
    use crate::test_support::q;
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
    /// `allow_inferred_renames = true`.
    fn guessing() -> Decisions {
        Decisions {
            allow_inferred_renames: true,
            ..Decisions::default()
        }
    }
    fn asked(old: &str, candidates: &[&str]) -> Conflict {
        Conflict::AmbiguousTableRename {
            old: q(old),
            candidates: candidates.iter().map(|c| q(c)).collect(),
        }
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
        assert!(r.tables.is_empty() && r.inferred.is_empty(), "{r:?}");
        assert_eq!(
            c,
            [asked("player", &["gamer"])],
            "a guess is asked by default"
        );
        let (r, c) = res(&prev, &want, &guessing());
        assert_eq!(r.tables, [(q("player"), q("gamer"))]);
        assert_eq!(
            r.inferred,
            [Guess {
                from: q("player"),
                to: q("gamer"),
                shared: 1,
                counted: 1,
            }]
        );
        assert!(c.is_empty());
    }

    #[test]
    fn exactly_half_the_columns_is_enough() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int), ("z", Date)])]);
        let (r, c) = res(&prev, &want, &guessing());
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
        // `b` shares `x`, 1 of the 3 columns of `a`. That's below half, so rule 3 doesn't take it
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
        // The columns of the pair are asked like always
        assert!(matches!(c[..], [Conflict::AmbiguousColumnRename { .. }]));

        let mut d = none();
        d.table_renames.insert(q("a"), None);
        let (r, c) = res(&prev, &want, &d);
        assert!(r.tables.is_empty() && c.is_empty());
        assert_eq!(r.unmanaged, [q("a")]);

        // An old answer: the table it names is gone, so we ask about the new one again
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
        // `a` → `b` by its struct, and `c` lost its struct. No new table is left, so no question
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
            &[("id", Int), ("body", Date)],
        )]);
        let (r, c) = res(previous.model(), &want, &guessing());
        assert!(r.tables.is_empty() && r.unmanaged.is_empty() && c.is_empty());
        // The same table in a snapshot (where the entity is known) is a rename
        let snapshot = m(vec![t("Note", "notes", &[("id", Int), ("body", Date)])]);
        let (r, _) = res(&snapshot, &want, &guessing());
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

        // The target isn't in the model, so the next rules decide (they find `b`, and ask)
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("gone")));
        let (r, c) = res(&prev, &want, &d);
        assert!(r.tables.is_empty() && r.unmanaged.is_empty());
        assert_eq!(c, [asked("a", &["b"])]);

        // A "not a rename" for a name that still exists in the model is ignored
        let same = m(vec![t("A", "a", &[("x", Int)])]);
        let mut d = none();
        d.table_renames.insert(q("a"), None);
        let (r, _) = res(&prev, &same, &d);
        assert!(r.tables.is_empty() && r.unmanaged.is_empty());
    }

    fn keyed(entity: &str, name: &str, cols: &[&str]) -> TableDef {
        let mut b = TableDef::builder(entity, name)
            .column("id", Int, false)
            .primary_key(None);
        for c in cols {
            b = b.column(c, Int, true);
        }
        b.build().unwrap()
    }

    #[test]
    fn a_keyless_table_counts_every_column_but_id() {
        // No key and no `id`, so every column counts, and 2 of 3 is enough at 50
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int), ("z", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int), ("y", Int), ("w", Int)])]);
        let (r, c) = res(&prev, &want, &guessing());
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert_eq!((r.inferred[0].shared, r.inferred[0].counted), (2, 3));
        // `id` is the key of a table without primary key, so 1 of 3 isn't enough
        let prev = m(vec![t(
            "A",
            "a",
            &[("id", Int), ("x", Int), ("y", Int), ("z", Int)],
        )]);
        let want = m(vec![t("B", "b", &[("id", Int), ("x", Int), ("w", Int)])]);
        let (r, c) = res(&prev, &want, &guessing());
        assert!(r.tables.is_empty());
        assert_eq!(c, [asked("a", &["b"])], "the guard still asks");
    }

    #[test]
    fn a_table_with_only_its_key_is_never_guessed() {
        for (prev, want) in [
            (t("A", "a", &[("id", Int)]), t("B", "b", &[("id", Int)])),
            (keyed("A", "a", &[]), keyed("B", "b", &[])),
        ] {
            let (r, c) = res(&m(vec![prev]), &m(vec![want]), &guessing());
            assert!(r.tables.is_empty() && c.is_empty(), "{r:?} {c:?}");
            assert_eq!(r.unmanaged, [q("a")]);
        }
    }

    #[test]
    fn a_key_with_another_name_makes_id_a_counted_column() {
        let code = |entity: &str, name: &str| {
            (TableDef::builder(entity, name))
                .column("code", Int, false)
                .primary_key(None)
                .column("id", Int, true)
                .build()
                .unwrap()
        };
        let (r, c) = res(
            &m(vec![code("A", "a")]),
            &m(vec![code("B", "b")]),
            &guessing(),
        );
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("a"), q("b"))]);
    }

    #[test]
    fn player_to_invoice_is_never_a_candidate() {
        // Only the key in common: not a rename, and not asked
        let prev = m(vec![t(
            "app::Player",
            "player",
            &[("id", Int), ("name", Text { max_len: Some(50) })],
        )]);
        let want = m(vec![t(
            "app::Invoice",
            "invoice",
            &[
                ("id", Int),
                ("amount", Int),
                ("note", Text { max_len: Some(200) }),
            ],
        )]);
        for d in [none(), guessing()] {
            let (r, c) = res(&prev, &want, &d);
            assert!(r.tables.is_empty() && c.is_empty(), "{r:?} {c:?}");
            assert_eq!(r.unmanaged, [q("player")]);
        }
    }

    #[test]
    fn the_share_needed_is_rounded_up() {
        // 3 counted columns: 33 → 1, 34 → 2, 50 → 2, 66 → 2, 67 → 3, 100 → 3, and 1 → 1
        let old = keyed("A", "a", &["x", "y", "z"]);
        for (threshold, want) in [
            (1, 1),
            (33, 1),
            (34, 2),
            (50, 2),
            (66, 2),
            (67, 3),
            (100, 3),
        ] {
            assert_eq!(needed(&old, threshold), Some(want), "{threshold}");
        }
        // One counted column: always 1
        let one = keyed("A", "a", &["x"]);
        assert_eq!((needed(&one, 1), needed(&one, 100)), (Some(1), Some(1)));
        assert_eq!(needed(&keyed("A", "a", &[]), 50), None);

        // Just below and above each boundary, through `resolve`
        let prev = m(vec![old]);
        let shares = |n: usize| m(vec![keyed("B", "b", &["x", "y", "z", "w"][..n])]);
        let at = |threshold: u8| Decisions {
            inferred_rename_threshold: threshold,
            ..guessing()
        };
        for (shared, threshold, renamed) in [
            (1, 33, true),
            (1, 34, false),
            (2, 66, true),
            (2, 67, false),
            (3, 100, true),
        ] {
            let (r, _) = res(&prev, &shares(shared), &at(threshold));
            assert_eq!(
                !r.tables.is_empty(),
                renamed,
                "{shared} shared at {threshold}"
            );
        }
    }

    #[test]
    fn the_setting_doesnt_take_an_ambiguous_guess() {
        let prev = m(vec![t("A", "a", &[("x", Int), ("y", Int)])]);
        let want = m(vec![
            t("B", "b", &[("x", Int), ("y", Int)]),
            t("C", "c", &[("x", Int), ("y", Int)]),
        ]);
        let (r, c) = res(&prev, &want, &guessing());
        assert!(r.tables.is_empty() && r.inferred.is_empty());
        assert_eq!(c, [asked("a", &["b", "c"])]);
        // Two old tables fit one new one
        let prev = m(vec![
            t("A", "a", &[("x", Int), ("y", Int)]),
            t("B", "b", &[("x", Int), ("y", Int)]),
        ]);
        let want = m(vec![t("C", "c", &[("x", Int), ("y", Int)])]);
        let (r, c) = res(&prev, &want, &guessing());
        assert!(r.tables.is_empty());
        assert_eq!(c, [asked("a", &["c"]), asked("b", &["c"])]);
    }

    #[test]
    fn a_guess_for_a_table_gone_from_the_database_is_not_asked() {
        let prev = m(vec![t("A", "a", &[("x", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int)])]);
        for d in [none(), guessing()] {
            let (r, c) = resolve(&prev, &want, &m(vec![]), &d);
            assert!(c.is_empty() && r.inferred.is_empty(), "{r:?} {c:?}");
            assert!(r.tables.is_empty());
            assert_eq!(r.unmanaged, [q("a")]);
        }
    }

    #[test]
    fn a_guess_onto_a_table_already_in_the_database_is_not_asked() {
        // Two programs on one database: the other program's table is already there
        let prev = m(vec![t("B", "invoice", &[("id", Int), ("name", Int)])]);
        let want = m(vec![t("A", "player", &[("id", Int), ("name", Int)])]);
        let actual = m(vec![
            prev.tables[&q("invoice")].clone(),
            want.tables[&q("player")].clone(),
        ]);
        for d in [none(), guessing()] {
            let (r, c) = resolve(&prev, &want, &actual, &d);
            assert!(c.is_empty() && r.inferred.is_empty(), "{r:?} {c:?}");
            assert_eq!(r.unmanaged, [q("invoice")]);
        }
    }

    #[test]
    fn an_old_table_gone_from_the_database_doesnt_make_a_guess_ambiguous() {
        let prev = m(vec![
            t("A", "a", &[("x", Int), ("y", Int)]),
            t("C", "c", &[("x", Int), ("y", Int)]),
        ]);
        let want = m(vec![t("B", "b", &[("x", Int), ("y", Int)])]);
        let actual = m(vec![prev.tables[&q("a")].clone()]);
        let (r, c) = resolve(&prev, &want, &actual, &guessing());
        assert!(c.is_empty(), "{c:?}");
        assert_eq!(r.tables, [(q("a"), q("b"))]);
        assert_eq!(r.unmanaged, [q("c")]);
    }

    #[test]
    fn a_guess_stopped_partway_is_asked_again() {
        // After the move (s1.a → s2.a), or after the rename itself (a → b)
        for (prev, want, actual, new) in [("s1.a", "s2.b", "s2.a", "s2.b"), ("a", "b", "b", "b")] {
            let x = |entity: &str, name: &str| {
                let mut b = match name.split_once('.') {
                    Some((schema, table)) => TableDef::builder(entity, table).schema(schema),
                    None => TableDef::builder(entity, name),
                };
                b = b.column("x", Int, true);
                b.build().unwrap()
            };
            let prev = m(vec![x("A", prev)]);
            let want = m(vec![x("B", want)]);
            let actual = m(vec![x("A", actual)]);
            let (r, c) = resolve(&prev, &want, &actual, &none());
            assert!(r.unmanaged.is_empty(), "{r:?}");
            assert!(
                matches!(&c[..], [Conflict::AmbiguousTableRename { candidates, .. }] if candidates == &[q(new)])
            );
            let (r, c) = resolve(&prev, &want, &actual, &guessing());
            assert!(c.is_empty() && r.unmanaged.is_empty(), "{r:?} {c:?}");
            assert_eq!(r.inferred.len(), 1);
        }
    }

    #[test]
    fn an_answered_guess_is_not_asked_again() {
        let prev = m(vec![t("A", "a", &[("x", Int)])]);
        let want = m(vec![t("B", "b", &[("x", Int)])]);
        let mut d = none();
        d.table_renames.insert(q("a"), Some(q("b")));
        let (r, c) = res(&prev, &want, &d);
        assert!(
            c.is_empty() && r.inferred.is_empty(),
            "an answer isn't a guess"
        );
        assert_eq!(r.tables, [(q("a"), q("b"))]);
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
        // The struct decides, so the rows of `a` stay with `A`, even though another struct
        // wants a table called `a`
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
        // Two `Account`s in different modules, both renaming their table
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
        // Either `Player` moved to `new_player` and a new `Gamer` takes `player`, or
        // `Player` was renamed to `Gamer` and a new `Player` came. The model can't tell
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

        // The answers: the table follows the struct, or keeps its name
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
        // `Player` moves to another module and renames its table, and a new `Other` takes `player`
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
        // A name without path (an old `canyon_memory` row, or a snapshot from before paths)
        let one = res(
            &m(vec![t("Player", "player", &[("id", Int)])]),
            &m(vec![t("app::Player", "players", &[("id", Int)])]),
            &none(),
        );
        assert_eq!(one.0.tables, [(q("player"), q("players"))]);

        // Two `Account` paths: the struct decides nothing, the table name decides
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
        // A new path with the same table name: rule 2 pairs them, no rename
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
            &guessing(),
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
        let (r, c) = res(&prev, &want, &guessing());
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
