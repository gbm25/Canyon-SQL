//! Turns the changes, the precheck results and the decisions into an ordered plan, or
//! returns every conflict.

use super::conflict::{Conflict, Info, NotRestorable, Warning, push_new};
use super::decisions::Decisions;
use super::diff::{
    Change, DiffOutput, KeyNames, Precheck, Risk, name_in_db, unique_name_after_renames,
};
use super::simulate::apply_in_memory_for;
use crate::dialect::{DdlDialect, KeyKind, NameSeries, fk_name, key_names, pk_name};
use crate::dialect::{fk_name_of, pk_name_after, uq_name_of};
use crate::dialect::{same_ignoring_case, uq_name};
use crate::model::{
    Backs, ColumnDef, ColumnDefault, ForeignKey, Generated, Ident, Length, Logical, PrimaryKey,
    QualifiedName, SchemaModel, TableDef, UniqueKey,
};
use crate::op::{ConfirmKey, NameChange, Op, Param, rebuild_description};
use canyon_core::types::SqlType;
use std::collections::{BTreeMap, BTreeSet};

/// What each precheck found: rows (0 means fine), the rows up to 2 for `RowCount`, the
/// estimated rows for `RowEstimate`, and names for the ones that find names
/// (`NameTaken`, `MaskedColumns`).
#[derive(Debug, Clone, Default)]
pub struct PrecheckResults {
    pub(crate) counts: BTreeMap<Precheck, u64>,
    pub(crate) names: BTreeMap<Precheck, Vec<String>>,
}

impl From<BTreeMap<Precheck, u64>> for PrecheckResults {
    fn from(counts: BTreeMap<Precheck, u64>) -> Self {
        Self {
            counts,
            names: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedOp {
    pub(crate) phase: u8,
    pub(crate) op: Op,
    pub(crate) risk: Risk,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Plan {
    pub(crate) ops: Vec<PlannedOp>,
    pub(crate) infos: Vec<Info>,
    pub(crate) warnings: Vec<Warning>,
}

impl PrecheckResults {
    /// What the count check `p` found. `None` when it wasn't asked.
    pub fn count(&self, p: &Precheck) -> Option<u64> {
        self.counts.get(p).copied()
    }

    /// The names the name check `p` found. `None` when it wasn't asked.
    pub fn names(&self, p: &Precheck) -> Option<&[String]> {
        self.names.get(p).map(Vec::as_slice)
    }

    /// The count `p` found. For a check that finds names, how many names.
    fn value(&self, p: &Precheck) -> u64 {
        match p.finds_names() {
            true => self.found_names(p).len() as u64,
            false => self.counts.get(p).copied().unwrap_or(0),
        }
    }

    fn found_names(&self, p: &Precheck) -> &[String] {
        self.names.get(p).map_or(&[], Vec::as_slice)
    }
}

/// The phase an op runs in. Each phase only needs what the phases before it did:
///
/// 0. create schemas
/// 1. drop foreign keys (by the names the database has now)
/// 2. move tables, rename tables, rename columns
/// 3. create tables
/// 4. add columns, fill NULLs
/// 5. drop identities
/// 6. drop primary keys and UNIQUE constraints
/// 7. change types and nullability
/// 8. add primary keys and UNIQUE constraints
/// 9. add identities, rebuild tables (SQL Server)
/// 10. drop columns. No op drops a table. A SQL Server rebuild in phase 9 drops the old
///     copy, but only after it copied every row.
/// 11. add foreign keys
pub(crate) fn phase(op: &Op) -> u8 {
    match op {
        Op::CreateSchema { .. } => 0,
        Op::DropForeignKey { .. } => 1,
        Op::MoveTable { .. } | Op::RenameTable { .. } | Op::RenameColumn { .. } => 2,
        Op::CreateTable(_) => 3,
        Op::AddColumn { .. } | Op::FillColumn { .. } => 4,
        Op::DropIdentity { .. } => 5,
        Op::DropPrimaryKey { .. } | Op::DropUnique { .. } => 6,
        Op::AlterColumnType { .. } | Op::SetNotNull { .. } | Op::DropNotNull { .. } => 7,
        Op::AddPrimaryKey { .. } | Op::AddUnique { .. } => 8,
        Op::AddIdentity { .. } | Op::RebuildTable { .. } => 9,
        Op::DropColumn { .. } => 10,
        Op::AddForeignKey { .. } => 11,
    }
}

fn rank(op: &Op) -> u8 {
    match op {
        Op::RenameTable { .. } | Op::FillColumn { .. } => 1,
        Op::RenameColumn { .. } => 2,
        _ => 0,
    }
}

/// Sorted by phase, rank, then table. Phase 2 keeps the diff's order, so a rename that
/// frees a name runs before the one that takes it.
fn order(op: &Op) -> (u8, u8, Option<&QualifiedName>) {
    let p = phase(op);
    (p, rank(op), if p == 2 { None } else { op.table() })
}

type Ops = Vec<(Op, Risk)>;

/// Turns the diff's changes into an ordered plan, or returns every conflict: first
/// `conflicts` (from the validation and the renames), then the diff's own, then the
/// planner's. Never a partial plan.
pub(crate) fn finalize<D: DdlDialect>(
    diff: DiffOutput,
    results: &PrecheckResults,
    decisions: &Decisions,
    mut conflicts: Vec<Conflict>,
) -> Result<Plan, Vec<Conflict>> {
    let DiffOutput {
        mut changes,
        infos,
        mut warnings,
        after_renames,
        actual,
        old_names,
        renamed: renamed_by_diff,
        conflicts: from_diff,
        managed,
    } = diff;
    push_new(&mut conflicts, from_diff);
    let renamed = follow_names_taken::<D>(&mut changes, results, &actual, &renamed_by_diff);
    let names = Names {
        actual: &actual,
        old_names: &old_names,
        after_renames: &after_renames,
        renamed: &renamed,
    };

    let mut ops = Ops::new();
    let mut planner = Decide {
        results,
        decisions,
        after_renames: &after_renames,
        conflicts: &mut conflicts,
        large: BTreeSet::new(),
        masked: BTreeSet::new(),
        warnings: Vec::new(),
        filled: BTreeSet::new(),
        rows: BTreeMap::new(),
        blocked: Ops::new(),
        taken: Vec::new(),
    };
    // The foreign keys the entities ask for. Any other ADD FOREIGN KEY in the plan is a key
    // we drop and add back
    let asked: Vec<(QualifiedName, ForeignKey)> = (changes.iter())
        .filter_map(|c| match &c.op {
            Op::AddForeignKey { table, key } => Some((table.clone(), key.clone())),
            _ => None,
        })
        .collect();
    for change in changes {
        planner.change::<D>(change, &mut ops);
    }
    planner.repeated_fill::<D>(&ops);
    let blocked = planner.blocked;
    let taken = planner.taken;
    warnings.extend(planner.warnings);

    let keys = Keys {
        model: &after_renames,
        names,
        managed: &managed,
        adds: Backs::adding::<D>(),
        drops: Backs::dropping::<D>(),
    };
    add_key_dependents::<D>(keys, &mut ops, &mut conflicts);
    // We look for free names only now, after adding the dependent drops, because one of
    // those drops can free the name a new key wants
    let (taken, renamed) = free_names::<D>(&actual, &mut ops, taken);
    push_new(&mut conflicts, taken);
    warnings.extend(renamed);
    // A conflict can hold back an op, for example a key with duplicate values. Then a
    // rebuild may miss something it needs. That's only a bug if no other conflict stops
    // the plan
    let mut lost = Vec::new();
    if let Err(detail) = substitute_rebuilds::<D>(keys, &mut ops, &mut lost)
        && conflicts.is_empty()
        && lost.is_empty()
    {
        conflicts.push(Conflict::Internal(detail));
    }
    push_new(&mut conflicts, lost);
    generated_conflicts::<D>(&after_renames, &ops, &blocked, &mut conflicts);
    if D::RESTATES_DEFAULT {
        default_conflicts(&after_renames, &ops, &mut conflicts);
    }
    if D::ADDING_FOREIGN_KEY_COPIES {
        let added_back = AddedBack {
            asked: &asked,
            old_names: &old_names,
            results,
            decisions,
        };
        push_new(&mut conflicts, added_back.large_copies(&ops));
        warnings.extend(added_back.no_references(&ops));
    }
    let not_restorable = not_restorable(keys, &ops);
    push_new(&mut conflicts, not_restorable);

    if !conflicts.is_empty() {
        return Err(conflicts);
    }
    ops.sort_by(|(a, _), (b, _)| order(a).cmp(&order(b)));
    warnings.extend(grants_dropped::<D>(&ops));
    // Every op must be valid when it runs
    if let Err(detail) = apply_in_memory_for::<D>(&actual, ops.iter().map(|(op, _)| op)) {
        return Err(vec![Conflict::Internal(detail)]);
    }
    let ops = ops
        .into_iter()
        .map(|(op, risk)| PlannedOp {
            phase: phase(&op),
            op,
            risk,
        })
        .collect();
    Ok(Plan {
        ops,
        infos,
        warnings,
    })
}

/// One warning for each table that loses its grants to a move (SQL Server, MySQL), a
/// rename (MySQL) or a rebuild (SQL Server). A table that changes name gets
/// `GrantsDontFollow`, with its name before and after the run (a move and a rename of
/// one table are two ops, and a rebuild comes after both). A table that's only rebuilt
/// gets `RebuildDropsGrants`.
fn grants_dropped<D: DdlDialect>(ops: &[(Op, Risk)]) -> Vec<Warning> {
    // (name before the run, name so far, grants dropped). In phase 2 only one table at a
    // time has a given name, and the ops come sorted by phase
    let mut renamed: Vec<(QualifiedName, QualifiedName, bool)> = Vec::new();
    let mut rebuilt: Vec<QualifiedName> = Vec::new();
    for (op, _) in ops {
        let (from, to, drops) = match (op, op.name_change()) {
            (Op::RenameTable { .. }, Some(NameChange::Table { from, to })) => {
                (from, to, D::RENAME_DROPS_GRANTS)
            }
            (Op::MoveTable { .. }, Some(NameChange::Table { from, to })) => {
                (from, to, D::MOVE_DROPS_GRANTS)
            }
            (Op::RebuildTable { from, .. }, _) if D::REBUILD_DROPS_GRANTS => {
                match renamed.iter_mut().find(|(_, now, _)| *now == from.name) {
                    Some((_, _, dropped)) => *dropped = true,
                    None => rebuilt.push(from.name.clone()),
                }
                continue;
            }
            _ => continue,
        };
        match renamed.iter_mut().find(|(_, now, _)| now == from) {
            Some((_, now, dropped)) => {
                *now = to;
                *dropped |= drops;
            }
            None => renamed.push((from.clone(), to, drops)),
        }
    }
    let moved = (renamed.into_iter())
        .filter(|(_, _, dropped)| *dropped)
        .map(|(from, to, _)| Warning::GrantsDontFollow {
            from,
            to,
            left_on_old_name: D::GRANTS_STAY_ON_OLD_NAME,
        });
    let rebuilt = (rebuilt.into_iter()).map(|table| Warning::RebuildDropsGrants { table });
    moved.chain(rebuilt).collect()
}

/// Step 1: each change and its precheck results become ops or conflicts.
struct Decide<'a> {
    results: &'a PrecheckResults,
    decisions: &'a Decisions,
    after_renames: &'a SchemaModel,
    conflicts: &'a mut Vec<Conflict>,
    /// Tables we already reported as `LargeRebuild`.
    large: BTreeSet<QualifiedName>,
    /// Tables whose masked columns we already looked at (`MaskedColumns`).
    masked: BTreeSet<QualifiedName>,
    /// Warnings found while deciding: masks a rebuild loses.
    warnings: Vec<Warning>,
    /// Columns that get a fill value: new ones on a table with rows, and existing ones
    /// made NOT NULL while they have NULLs.
    filled: BTreeSet<(QualifiedName, Ident)>,
    /// The `RowCount` of each table a new key is added to, by its name after the renames.
    rows: BTreeMap<QualifiedName, u64>,
    /// Ops held back until the user decides. We still report their conflicts with
    /// generated columns, so one round shows every hard conflict.
    blocked: Ops,
    /// New keys whose names the database may already have.
    taken: Vec<Taken>,
}

impl Decide<'_> {
    fn change<D: DdlDialect>(&mut self, change: Change, ops: &mut Ops) {
        let Change {
            op,
            risk,
            prechecks,
        } = change;
        if risk == Risk::Destructive && !self.decisions.allows(&op) {
            self.conflicts
                .push(Conflict::Destructive { op: op.clone() });
            self.blocked.push((op, risk));
            return;
        }
        let mut keep = true;
        let mut held = false;
        let mut replaced = Ops::new();
        // Prechecks have the names before the renames, so we take the names from the op
        for p in &prechecks {
            let found = self.results.value(p);
            let conflict = match (p, &op) {
                (Precheck::RowEstimate(_), _) => {
                    let Some(table) = op.table().filter(|_| D::needs_rebuild(&op)) else {
                        continue;
                    };
                    let confirmed =
                        (self.decisions.confirmed).contains(&ConfirmKey::rebuild(table));
                    if found <= self.decisions.rebuild_confirm_rows || confirmed {
                        continue;
                    }
                    keep = false;
                    held = true;
                    if !self.large.insert(table.clone()) {
                        continue;
                    }
                    Conflict::LargeRebuild {
                        table: table.clone(),
                        estimated_rows: found,
                    }
                }
                (
                    Precheck::RowCount(_),
                    Op::AddPrimaryKey { table, .. } | Op::AddUnique { table, .. },
                ) => {
                    self.rows.insert(table.clone(), found);
                    continue;
                }
                _ if found == 0 => continue,
                (Precheck::MaskedColumns(_), _) => {
                    let Some(table) = op.table().filter(|_| D::needs_rebuild(&op)) else {
                        continue;
                    };
                    let (unreadable, readable) = masked_columns(self.results.found_names(p));
                    if !self.masked.insert(table.clone()) {
                        if !unreadable.is_empty() {
                            keep = false;
                            held = true;
                        }
                        continue;
                    }
                    if unreadable.is_empty() {
                        // The rebuild goes on, and it loses the masks
                        self.warnings.push(Warning::RebuildDropsMasks {
                            table: table.clone(),
                            columns: readable,
                        });
                        continue;
                    }
                    keep = false;
                    held = true;
                    Conflict::RebuildCopiesMasks {
                        table: table.clone(),
                        columns: unreadable,
                    }
                }
                // Already read before the planner runs (`names_taken`)
                (Precheck::NameTaken { .. }, Op::RenameTable { .. } | Op::RenameColumn { .. }) => {
                    continue;
                }
                // Decided once we know every op, because the plan may free the name first
                (
                    Precheck::NameTaken {
                        schema,
                        names,
                        foreign_key,
                        table: old_table,
                        columns,
                    },
                    Op::AddUnique { table, .. }
                    | Op::AddForeignKey { table, .. }
                    | Op::CreateTable(TableDef { name: table, .. }),
                ) => {
                    self.taken.push(Taken {
                        phase: phase(&op),
                        schema: schema.clone(),
                        names: names.clone(),
                        found: self.results.found_names(p).to_vec(),
                        table: table.clone(),
                        old_table: old_table.clone(),
                        foreign_key: *foreign_key,
                        columns: columns.clone(),
                    });
                    continue;
                }
                (Precheck::TableHasRows(_), Op::AddColumn { table, column }) => {
                    keep = false;
                    let missing = || Conflict::NotNullOnTableWithRows {
                        table: table.clone(),
                        column: column.name.clone(),
                    };
                    let value = match self.fill_value::<D>(table, &column.name, &column.ty, missing)
                    {
                        Ok(value) => value,
                        Err(conflict) => {
                            self.conflicts.push(conflict);
                            continue;
                        }
                    };
                    let nullable = ColumnDef {
                        nullable: true,
                        ..column.clone()
                    };
                    self.filled.insert((table.clone(), column.name.clone()));
                    replaced.push((
                        Op::AddColumn {
                            table: table.clone(),
                            column: nullable,
                        },
                        Risk::Safe,
                    ));
                    replaced.push((fill(table, &column.name, value), Risk::Checked));
                    replaced.push((
                        Op::SetNotNull {
                            table: table.clone(),
                            column: column.name.clone(),
                        },
                        Risk::Checked,
                    ));
                    continue;
                }
                (
                    Precheck::TableHasRows(_)
                    | Precheck::NonNull { .. }
                    | Precheck::Orphans { .. }
                    | Precheck::FilledOrphans { .. },
                    Op::AddForeignKey { table, key },
                ) => {
                    keep = false;
                    Conflict::OrphanRows {
                        table: table.clone(),
                        columns: key.columns.clone(),
                        target: key.ref_table.clone(),
                    }
                }
                (Precheck::HasNulls { .. }, Op::SetNotNull { table, column }) => {
                    let ty = (self.after_renames.table(table))
                        .and_then(|t| t.columns.iter().find(|c| &c.name == column))
                        .map(|c| c.ty.clone());
                    let missing = || Conflict::NullsBlockNotNull {
                        table: table.clone(),
                        column: column.clone(),
                    };
                    let value = match ty {
                        Some(ty) => self.fill_value::<D>(table, column, &ty, missing),
                        None => Err(unexpected(p, &op)),
                    };
                    match value {
                        Ok(value) => {
                            self.filled.insert((table.clone(), column.clone()));
                            replaced.push((fill(table, column, value), Risk::Checked));
                            continue;
                        }
                        Err(conflict) => {
                            keep = false;
                            conflict
                        }
                    }
                }
                (Precheck::OutOfRange { .. }, Op::AlterColumnType { table, column }) => {
                    keep = false;
                    match column.ty {
                        Logical::Known(to) => Conflict::ValuesOutOfRange {
                            table: table.clone(),
                            column: column.name.clone(),
                            to,
                        },
                        Logical::Other(_) => unexpected(p, &op),
                    }
                }
                (Precheck::LongerThan { max_len, .. }, Op::AlterColumnType { table, column }) => {
                    keep = false;
                    Conflict::ValuesTooLong {
                        table: table.clone(),
                        column: column.name.clone(),
                        max_len: *max_len,
                    }
                }
                // `prepare` drops it on these backends, but a test that calls `finalize`
                // directly may pass it
                (Precheck::ZeroInKey { .. }, _) if !D::IDENTITY_RENUMBERS_ZERO => continue,
                (Precheck::ZeroInKey { .. }, Op::AddIdentity { table, column }) => {
                    keep = false;
                    Conflict::ZeroInIdentity {
                        table: table.clone(),
                        column: column.clone(),
                    }
                }
                (Precheck::Duplicates { .. }, Op::AddPrimaryKey { table, key }) => {
                    keep = false;
                    Conflict::DuplicateKeyValues {
                        table: table.clone(),
                        columns: key.columns.clone(),
                    }
                }
                (Precheck::UniqueDuplicates { .. }, Op::AddUnique { table, key }) => {
                    keep = false;
                    Conflict::DuplicateUniqueValues {
                        table: table.clone(),
                        columns: key.columns.clone(),
                    }
                }
                _ => {
                    keep = false;
                    unexpected(p, &op)
                }
            };
            self.conflicts.push(conflict);
        }
        ops.append(&mut replaced);
        if keep {
            ops.push((op, risk));
        } else if held {
            self.blocked.push((op, risk));
        }
    }

    /// The user's value for `table.column`, if there is one and it fits the column
    /// (PostgreSQL is strict about types). A column no `Param` can be bound to must be
    /// filled by hand.
    // It doesn't live long, like `Conflict` itself, so no need to box it
    #[allow(clippy::result_large_err)]
    fn fill_value<D: DdlDialect>(
        &self,
        table: &QualifiedName,
        column: &Ident,
        ty: &Logical,
        missing: impl FnOnce() -> Conflict,
    ) -> Result<Param, Conflict> {
        if let Logical::Other(native) = ty
            && !D::TEXT_PARAM_TYPES.contains(&native.name.as_str())
        {
            return Err(Conflict::FillByHand {
                table: table.clone(),
                column: column.clone(),
                column_type: ty.clone(),
            });
        }
        let key = (table.clone(), column.clone());
        let value = self.decisions.fill_values.get(&key).ok_or_else(missing)?;
        if fits(value, ty) {
            return Ok(value.clone());
        }
        Err(Conflict::FillValueType {
            table: table.clone(),
            column: column.clone(),
            expected: ty.clone(),
        })
    }

    /// A fill writes the same value on every row it touches, so a new key with a filled
    /// column can repeat as soon as there are two rows (the `Duplicates` precheck ran on
    /// the rows before the fill). The same happens with a new nullable column in a UNIQUE
    /// where NULLs collide (SQL Server), because it's NULL on every row. One row is fine,
    /// and a key without a `RowCount` counts as many rows. A fill into a column that
    /// already has a UNIQUE is always refused, because Canyon doesn't count the empty rows.
    fn repeated_fill<D: DdlDialect>(&mut self, ops: &Ops) {
        let many = |table: &QualifiedName| self.rows.get(table).is_none_or(|&n| n > 1);
        let filled =
            |table: &QualifiedName, c: &Ident| self.filled.contains(&(table.clone(), c.clone()));
        let all_null = |table: &QualifiedName, c: &Ident| {
            !D::UNIQUE_NULLS_DISTINCT
                && !filled(table, c)
                && has(
                    ops,
                    |op| matches!(op, Op::AddColumn { table: t, column } if t == table && column.name == *c && column.nullable),
                )
        };
        let found = ops.iter().filter_map(|(op, _)| match op {
            Op::AddPrimaryKey { table, key }
                if many(table) && key.columns.iter().any(|c| filled(table, c)) =>
            {
                Some(Conflict::DuplicateKeyValues {
                    table: table.clone(),
                    columns: key.columns.clone(),
                })
            }
            Op::AddUnique { table, key }
                if many(table)
                    && (key.columns.iter()).any(|c| filled(table, c) || all_null(table, c)) =>
            {
                Some(Conflict::DuplicateUniqueValues {
                    table: table.clone(),
                    columns: key.columns.clone(),
                })
            }
            _ => None,
        });
        let mut found: Vec<Conflict> = found.collect();
        // The fill runs in phase 4, when the column's UNIQUEs are still there
        for (table, column) in &self.filled {
            let unique = (self.after_renames.table(table))
                .is_some_and(|t| t.unique_keys.iter().any(|u| u.columns.contains(column)));
            if unique {
                found.push(Conflict::FillBreaksUnique {
                    table: table.clone(),
                    column: column.clone(),
                });
            }
        }
        push_new(self.conflicts, found);
    }
}

fn fill(table: &QualifiedName, column: &Ident, value: Param) -> Op {
    Op::FillColumn {
        table: table.clone(),
        column: column.clone(),
        value,
    }
}

fn unexpected(p: &Precheck, op: &Op) -> Conflict {
    Conflict::Internal(format!(
        "precheck {p:?} doesn't belong to \"{}\"",
        op.describe()
    ))
}

/// `true` if the value fits the column. It's bound to the column as it is when
/// `FillColumn` runs (phase 4, before any type change). An `Other` column here is one of
/// the dialect's `TEXT_PARAM_TYPES`.
pub(super) fn fits(value: &Param, ty: &Logical) -> bool {
    let within =
        |s: &str, max_len: Option<u32>| max_len.is_none_or(|n| s.chars().count() <= n as usize);
    let ty = match ty {
        Logical::Known(ty) => ty,
        Logical::Other(native) => {
            let max_len = match native.length {
                Some(Length::Chars(n)) => Some(n),
                _ => None,
            };
            return matches!(value, Param::Text(s) if within(s, max_len));
        }
    };
    match (value, ty) {
        (Param::Text(s), SqlType::Text { max_len }) => within(s, *max_len),
        (Param::SmallInt(_), SqlType::SmallInt)
        | (Param::Int(_), SqlType::Int)
        | (Param::BigInt(_), SqlType::BigInt)
        | (Param::Bool(_), SqlType::Bool)
        | (Param::Date(_), SqlType::Date)
        | (Param::Time(_), SqlType::Time { .. })
        | (Param::Timestamp(_), SqlType::Timestamp { .. }) => true,
        _ => false,
    }
}

/// The names the database has before the plan, for the drops in phase 1.
#[derive(Clone, Copy)]
struct Names<'a> {
    actual: &'a SchemaModel,
    old_names: &'a BTreeMap<QualifiedName, QualifiedName>,
    /// The database's names, with the tables and columns renamed (`DiffOutput::after_renames`).
    after_renames: &'a SchemaModel,
    /// `actual` once phase 2 ran, with the keys renamed with their table and columns.
    renamed: &'a SchemaModel,
}

/// Splits a `MaskedColumns` answer into the columns the login can't read and the ones it
/// can (`-name` and `+name`).
fn masked_columns(found: &[String]) -> (Vec<Ident>, Vec<Ident>) {
    let (mut unreadable, mut readable) = (Vec::new(), Vec::new());
    for column in found {
        match column.split_at_checked(1) {
            Some(("+", name)) => readable.push(Ident::from_catalog(name)),
            Some((_, name)) => unreadable.push(Ident::from_catalog(name)),
            None => {}
        }
    }
    (unreadable, readable)
}

/// Gives each rename the names its keys can't take (`Op::RenameTable::names_taken`): the
/// ones its `NameTaken` prechecks found that no key of the model has (an index, a CHECK,
/// another object). Returns `actual` once phase 2 ran. It also fixes the names of the
/// UNIQUEs the diff drops after phase 2, which the diff read from `by_diff` (the same
/// model without those names).
fn follow_names_taken<D: DdlDialect>(
    changes: &mut [Change],
    results: &PrecheckResults,
    actual: &SchemaModel,
    by_diff: &SchemaModel,
) -> SchemaModel {
    for change in changes.iter_mut() {
        let (Op::RenameTable { names_taken, .. } | Op::RenameColumn { names_taken, .. }) =
            &mut change.op
        else {
            continue;
        };
        for p in &change.prechecks {
            let Precheck::NameTaken {
                schema,
                table,
                foreign_key,
                ..
            } = p
            else {
                continue;
            };
            // The keys the rename already compares the names with itself, in the same
            // scope (on PostgreSQL a foreign key's name is per table)
            let keys: Vec<Ident> = match *foreign_key && D::FK_NAMES_PER_TABLE {
                true => actual
                    .table(table)
                    .into_iter()
                    .flat_map(key_names)
                    .collect(),
                false => (actual.tables.values())
                    .filter(|t| t.name.schema == *schema)
                    .flat_map(key_names)
                    .collect(),
            };
            for name in results.found_names(p) {
                let name = Ident::from_catalog(name);
                if !keys.contains(&name) && !names_taken.contains(&name) {
                    names_taken.push(name);
                }
            }
        }
        names_taken.sort();
    }
    // Only phase 2, so the keys stay where they are and each key keeps its place in the
    // table's lists (`same_key`). The SQL also runs after phase 1, so where a dropped
    // foreign key frees a name, the database can give a renamed key a smaller number than
    // this model does. The plan only reads the names of the keys it keeps from here
    let phase_2 = (changes.iter()).map(|c| &c.op).filter(|op| phase(op) == 2);
    let Ok(renamed) = apply_in_memory_for::<D>(actual, phase_2) else {
        return by_diff.clone();
    };
    for change in changes.iter_mut() {
        let Op::DropUnique { table, name } = &mut change.op else {
            continue;
        };
        let (Some(before), Some(after)) = (by_diff.table(table), renamed.table(table)) else {
            continue;
        };
        let i = (before.unique_keys.iter()).position(|u| u.name.as_ref() == Some(name));
        let new = i.and_then(|i| same_key(&before.unique_keys, &after.unique_keys, i));
        if let Some(new) = new.and_then(|u| u.name.clone()) {
            *name = new;
        }
    }
    renamed
}

/// The key of `after` at the place of `before[i]`. The moves and renames of phase 2 never
/// add, drop or reorder a table's keys, so a key keeps its place in the list.
pub(crate) fn same_key<'a, K>(before: &[K], after: &'a [K], i: usize) -> Option<&'a K> {
    debug_assert_eq!(before.len(), after.len(), "a rename changed the keys");
    after.get(i)
}

impl Names<'_> {
    fn old_table(&self, t: &QualifiedName) -> QualifiedName {
        name_in_db(self.old_names, t)
    }

    /// The name a key of `t` has in the database now. `name` is its name after the renames,
    /// the way the dialect renames a Canyon name with its table and columns.
    fn actual_fk_name(&self, t: &QualifiedName, name: &Ident) -> Ident {
        let old_t = self.old_table(t);
        let found = (self.renamed.table(t)).and_then(|r| {
            let i = (r.foreign_keys.iter()).position(|k| k.name.as_ref() == Some(name))?;
            let have = self.actual.table(&old_t)?;
            same_key(&r.foreign_keys, &have.foreign_keys, i)?
                .name
                .clone()
        });
        found.unwrap_or_else(|| name.clone())
    }

    /// `None` for a name Canyon gave (any name of the key's series), because the dialect
    /// names it again. The name for any other name.
    fn kept_fk_name(
        &self,
        t: &QualifiedName,
        actual_name: &Ident,
        fk: &ForeignKey,
    ) -> Option<Ident> {
        let old_t = self.old_table(t);
        let canyon = |table: &QualifiedName, columns: &[Ident]| {
            NameSeries::new(KeyKind::ForeignKey, table, columns)
                .number_of(actual_name)
                .is_some()
        };
        if canyon(&old_t, &fk.columns) || canyon(t, &fk.columns) {
            return None;
        }
        let ours = (self.actual.table(&old_t))
            .and_then(|have| {
                (have.foreign_keys.iter()).find(|k| k.name.as_ref() == Some(actual_name))
            })
            .is_some_and(|k| canyon(&old_t, &k.columns));
        (!ours).then(|| actual_name.clone())
    }

    /// Drops `fk` of `t` in phase 1 and adds it back in phase 11, unless a drop of it is
    /// already planned. `name` is the key's name in the database now.
    fn cycle_fk(&self, t: &QualifiedName, name: Ident, fk: &ForeignKey, ops: &mut Ops) {
        let old_t = self.old_table(t);
        let dropped = has(
            ops,
            |op| matches!(op, Op::DropForeignKey { table, name: n } if *table == old_t && *n == name),
        );
        if dropped {
            return;
        }
        let key = ForeignKey {
            name: self.kept_fk_name(t, &name, fk),
            ..fk.clone()
        };
        ops.push((Op::DropForeignKey { table: old_t, name }, Risk::Safe));
        let added = has(
            ops,
            |op| matches!(op, Op::AddForeignKey { table, key: k } if table == t && k.same_structure(&key)),
        );
        if !added {
            ops.push((
                Op::AddForeignKey {
                    table: t.clone(),
                    key,
                },
                Risk::Safe,
            ));
        }
    }
}

fn has(ops: &Ops, f: impl Fn(&Op) -> bool) -> bool {
    ops.iter().any(|(op, _)| f(op))
}

/// What the key checks look at: the model after the renames (real names), the names in
/// the database now, and the tables with an entity.
#[derive(Clone, Copy)]
struct Keys<'a> {
    model: &'a SchemaModel,
    names: Names<'a>,
    managed: &'a BTreeSet<QualifiedName>,
    /// The keys a new foreign key can point to (`Backs::adding`).
    adds: Backs,
    /// The keys a foreign key the database has may use (`Backs::dropping`).
    drops: Backs,
}

/// Step 2. Both sides of a foreign key must keep the same type while they change (MySQL),
/// MySQL won't add or drop an identity on a column a foreign key uses, SQL Server refuses
/// `ALTER COLUMN` on a key column, and no database drops a key a foreign key uses. So we
/// drop those keys first and add them back after. If a foreign key that stays would
/// block the drop of a key, that's a conflict.
fn add_key_dependents<D: DdlDialect>(k: Keys<'_>, ops: &mut Ops, conflicts: &mut Vec<Conflict>) {
    let (model, names) = (k.model, k.names);
    // The bool says it's a type change, not an identity change
    let changed: Vec<(QualifiedName, Ident, bool)> = (ops.iter())
        .filter_map(|(op, _)| match op {
            Op::AlterColumnType { table, column } => {
                Some((table.clone(), column.name.clone(), true))
            }
            Op::AddIdentity { table, column } | Op::DropIdentity { table, column }
                if D::FK_COLUMNS_BLOCK_IDENTITY_CHANGE =>
            {
                Some((table.clone(), column.clone(), false))
            }
            _ => None,
        })
        .collect();
    for (table, column, type_change) in &changed {
        if *type_change
            && D::KEY_COLUMNS_BLOCK_TYPE_CHANGE
            && let Some(pk) = model.table(table).and_then(|t| t.primary_key.as_ref())
            && pk.columns.contains(column)
            && !has(
                ops,
                |op| matches!(op, Op::DropPrimaryKey { table: t, .. } if t == table),
            )
        {
            let old_t = names.old_table(table);
            let canyon = |n: &Ident| *n == pk_name(&old_t) || *n == pk_name(table);
            // Phase 6 runs after the renames, and a Canyon name followed the table
            let name = match &pk.name {
                Some(n) => pk_name_after(n, &old_t, table),
                None => pk_name(table),
            };
            ops.push((
                Op::DropPrimaryKey {
                    table: table.clone(),
                    name,
                },
                Risk::Safe,
            ));
            // The key as it is now, with the identity, because the column keeps it in the database
            let key = PrimaryKey {
                name: pk.name.clone().filter(|n| !canyon(n)),
                ..pk.clone()
            };
            ops.push((
                Op::AddPrimaryKey {
                    table: table.clone(),
                    key,
                },
                Risk::Safe,
            ));
        }
        for t in model.tables.values() {
            for fk in &t.foreign_keys {
                let on_it = t.name == *table && fk.columns.contains(column);
                let to_it = fk.ref_table == *table && fk.ref_columns.contains(column);
                if on_it || to_it {
                    let name = fk_ident(names, &t.name, fk);
                    if k.on_left_part(ops, fk) {
                        // A table with an entity is left to the validation
                        if !k.managed.contains(&t.name) {
                            push_new(
                                conflicts,
                                [Conflict::ForeignKeyNotRestorable {
                                    table: t.name.clone(),
                                    name,
                                    reason: NotRestorable::NotOnAWholeKey {
                                        target: fk.ref_table.clone(),
                                        columns: fk.ref_columns.clone(),
                                    },
                                }],
                            );
                        }
                        continue;
                    }
                    names.cycle_fk(&t.name, name, fk, ops);
                }
            }
        }
    }

    if D::RENAMES_RECREATE_FOREIGN_KEYS {
        cycle_renamed_foreign_keys(model, names, ops);
    }
    if D::KEY_COLUMNS_BLOCK_TYPE_CHANGE {
        cycle_altered_uniques(model, names, ops);
    }
    unique_dependents::<D>(k, ops, conflicts);

    // Foreign keys pointing to a primary key that's dropped go in phase 1, before the drop
    let dropped: Vec<QualifiedName> = (ops.iter())
        .filter_map(|(op, _)| match op {
            Op::DropPrimaryKey { table, .. } => Some(table.clone()),
            _ => None,
        })
        .collect();
    for table in &dropped {
        let Some(pk) = model.table(table).and_then(|t| t.primary_key.as_ref()) else {
            continue;
        };
        for t in model.tables.values() {
            for fk in &t.foreign_keys {
                if fk.ref_table != *table || !fk.ref_columns.iter().all(|c| pk.columns.contains(c))
                {
                    continue;
                }
                let name = fk_ident(names, &t.name, fk);
                let conflict = || Conflict::KeyReferenced {
                    table: table.clone(),
                    columns: fk.ref_columns.clone(),
                    referenced_by: t.name.clone(),
                };
                if k.blocks(ops, conflicts, t, &name, fk, conflict) {
                    continue;
                }
                names.cycle_fk(&t.name, name, fk, ops);
            }
        }
    }
}

impl Keys<'_> {
    /// `true` if `fk` uses the left part of a key of its target (MySQL 8.0 accepts that),
    /// and neither the target nor a key that `ops` add can take it back. Once dropped, it
    /// can't come back. Never on a backend whose two rules are the same.
    fn on_left_part(&self, ops: &Ops, fk: &ForeignKey) -> bool {
        let takes = |key: &[Ident]| self.adds.covers(key, &fk.ref_columns);
        let added = has(ops, |op| match op {
            Op::AddPrimaryKey { table, key } => *table == fk.ref_table && takes(&key.columns),
            Op::AddUnique { table, key } => *table == fk.ref_table && takes(&key.columns),
            _ => false,
        });
        !added
            && self.model.table(&fk.ref_table).is_some_and(|target| {
                !target.backs(&fk.ref_columns, self.adds)
                    && target.backs(&fk.ref_columns, self.drops)
            })
    }

    /// `true` if `fk` of `t` (named `name` in the database now) stays after the plan, and
    /// no key it can point to (`adds`) is left once the plan ran, so adding it back would
    /// fail. On MySQL that key must be a whole key in the same order (1822, and 8.4+
    /// refuses the left part of a key, 6125). A table with an entity is left to the
    /// validation, which already says what to do. A table without one gets `conflict`.
    /// `true` means: don't drop and add back this key.
    fn blocks(
        &self,
        ops: &Ops,
        conflicts: &mut Vec<Conflict>,
        t: &TableDef,
        name: &Ident,
        fk: &ForeignKey,
        conflict: impl FnOnce() -> Conflict,
    ) -> bool {
        if !stays(self.names, ops, &t.name, name, fk)
            || key_after(self, ops, &fk.ref_table, &fk.ref_columns)
        {
            return false;
        }
        if !self.managed.contains(&t.name) {
            push_new(conflicts, [conflict()]);
        }
        true
    }
}

/// The name a UNIQUE of `table` in `after_renames` (real names) has after the renames.
fn unique_name(names: Names<'_>, table: &QualifiedName, u: &UniqueKey) -> Ident {
    match names.after_renames.table(table) {
        Some(have) => unique_name_after_renames(names.renamed, have, u),
        None => uq_name_of(table, u),
    }
}

fn drops_unique(ops: &Ops, table: &QualifiedName, name: &Ident) -> bool {
    has(
        ops,
        |op| matches!(op, Op::DropUnique { table: t, name: n } if t == table && n == name),
    )
}

/// MySQL can't rename a foreign key. When the plan renames a table, a key Canyon named
/// after that table is dropped in phase 1 and comes back in phase 11 with the new name.
/// That way the checks and the key list of a failed run see the drop, and a key pointing
/// to its own table comes back pointing to the new name. Adding the keys copies the table
/// (`foreign_key_checks` on). The adds of one table go in one statement, so it's copied
/// once. The key is missing from phase 1 to phase 11.
///
/// These keys are left as they are, and MySQL keeps them through the rename with their
/// old name: a key that couldn't come back the same (options Canyon doesn't write, no
/// right to alter its table), and every key of a column rename, where only the name
/// would change.
fn cycle_renamed_foreign_keys(model: &SchemaModel, names: Names<'_>, ops: &mut Ops) {
    for t in model.tables.values() {
        let old_t = names.old_table(&t.name);
        if old_t.name == t.name.name {
            continue;
        }
        let Some(have) = names.actual.table(&old_t) else {
            continue;
        };
        for fk in &t.foreign_keys {
            // `model` has the database's key names, and the columns are the renamed ones
            let Some(name) = &fk.name else {
                continue;
            };
            let canyon = (have.foreign_keys.iter())
                .find(|k| k.name.as_ref() == Some(name))
                .is_some_and(|k| *name == fk_name(&old_t, &k.columns));
            let restorable = fk.extra.options.is_none() && !fk.extra.no_alter;
            if canyon && restorable && *name != fk_name(&t.name, &fk.columns) {
                names.cycle_fk(&t.name, name.clone(), fk, ops);
            }
        }
    }
}

/// SQL Server refuses `ALTER COLUMN` on a column a UNIQUE uses, both for its type and for
/// its nullability. So the UNIQUE goes in phase 6 and comes back with the same name in
/// phase 8.
fn cycle_altered_uniques(model: &SchemaModel, names: Names<'_>, ops: &mut Ops) {
    let altered: Vec<(QualifiedName, Ident)> = (ops.iter())
        .filter_map(|(op, _)| match op {
            Op::AlterColumnType { table, column } => Some((table.clone(), column.name.clone())),
            Op::SetNotNull { table, column } | Op::DropNotNull { table, column } => {
                Some((table.clone(), column.clone()))
            }
            _ => None,
        })
        .collect();
    for (table, column) in &altered {
        let Some(t) = model.table(table) else {
            continue;
        };
        for u in t.unique_keys.iter().filter(|u| u.columns.contains(column)) {
            let name = unique_name(names, table, u);
            if drops_unique(ops, table, &name) {
                continue;
            }
            ops.push((
                Op::DropUnique {
                    table: table.clone(),
                    name: name.clone(),
                },
                Risk::Safe,
            ));
            ops.push((
                Op::AddUnique {
                    table: table.clone(),
                    key: UniqueKey {
                        name: Some(name),
                        columns: u.columns.clone(),
                    },
                },
                Risk::Safe,
            ));
        }
    }
}

/// A dropped UNIQUE takes with it the foreign keys that use it. They're dropped in phase 1
/// and added back in phase 11: the ones pointing to it (no database drops a key a foreign
/// key uses), and where it may be their index (MySQL), the ones on its columns. A key
/// pointing to it that stays needs another key on those columns after the plan.
/// Otherwise the plan stops here, because adding it back would fail.
fn unique_dependents<D: DdlDialect>(k: Keys<'_>, ops: &mut Ops, conflicts: &mut Vec<Conflict>) {
    let (model, names) = (k.model, k.names);
    let dropped: Vec<(QualifiedName, UniqueKey)> = (ops.iter())
        .filter_map(|(op, _)| match op {
            Op::DropUnique { table, name } => {
                let u = (model.table(table)?.unique_keys.iter())
                    .find(|u| unique_name(names, table, u) == *name)?;
                Some((table.clone(), u.clone()))
            }
            _ => None,
        })
        .collect();
    for (table, u) in &dropped {
        for t in model.tables.values() {
            for fk in &t.foreign_keys {
                // MySQL lets a key point to the left part of an index
                let to_it = fk.ref_table == *table
                    && Backs::dropping::<D>().covers(&u.columns, &fk.ref_columns);
                let on_it = D::UNIQUE_MAY_BACK_FOREIGN_KEYS
                    && t.name == *table
                    && fk.columns.iter().any(|c| u.columns.contains(c));
                if !to_it && !on_it {
                    continue;
                }
                let name = fk_ident(names, &t.name, fk);
                let conflict = || Conflict::UniqueReferenced {
                    table: table.clone(),
                    columns: u.columns.clone(),
                    referenced_by: t.name.clone(),
                };
                if to_it && k.blocks(ops, conflicts, t, &name, fk, conflict) {
                    continue;
                }
                names.cycle_fk(&t.name, name, fk, ops);
            }
        }
    }
}

/// `true` if the foreign key `name` of `t` is still there after the plan: not dropped, or
/// added back.
fn stays(names: Names<'_>, ops: &Ops, t: &QualifiedName, name: &Ident, fk: &ForeignKey) -> bool {
    let old_t = names.old_table(t);
    let dropped = has(
        ops,
        |op| matches!(op, Op::DropForeignKey { table, name: n } if *table == old_t && n == name),
    );
    let added = has(
        ops,
        |op| matches!(op, Op::AddForeignKey { table, key } if table == t && key.same_structure(fk)),
    );
    !dropped || added
}

/// `true` if, once the plan ran, `table` has a primary key or a UNIQUE that a foreign key
/// to `columns` can point to (`k.adds`).
fn key_after(k: &Keys<'_>, ops: &Ops, table: &QualifiedName, columns: &[Ident]) -> bool {
    let (model, names) = (k.model, k.names);
    let on = |key: &[Ident]| k.adds.covers(key, columns);
    let t = model.table(table);
    let pk_now = (t.and_then(|t| t.primary_key.as_ref())).is_some_and(|pk| on(&pk.columns))
        && !has(
            ops,
            |op| matches!(op, Op::DropPrimaryKey { table: x, .. } if x == table),
        );
    let unique_now = t.is_some_and(|t| {
        (t.unique_keys.iter())
            .any(|u| on(&u.columns) && !drops_unique(ops, table, &unique_name(names, table, u)))
    });
    let added = has(ops, |op| match op {
        Op::AddPrimaryKey { table: x, key } => x == table && on(&key.columns),
        Op::AddUnique { table: x, key } => x == table && on(&key.columns),
        _ => false,
    });
    pk_now || unique_now || added
}

/// A new key whose name the database may already have, from a `NameTaken` precheck. Or a
/// foreign key the planner adds back, which no precheck asked about, so `found` is empty.
struct Taken {
    /// The phase of the op that adds it.
    phase: u8,
    schema: Option<Ident>,
    /// The names Canyon tries, one after the other. Only its own name for a key with a name.
    names: KeyNames,
    /// Which of them the database has now, spelled like the database spells them.
    found: Vec<String>,
    table: QualifiedName,
    /// `table` as the database has it now.
    old_table: QualifiedName,
    foreign_key: bool,
    /// The columns of a new foreign key as the database has them now
    /// (`Precheck::NameTaken`). Empty when we don't know them.
    columns: Vec<Ident>,
}

/// How many keys of `schema` in `m` (only of `table`, when given) are called `name`. A key
/// without name counts with Canyon's name.
fn named(
    m: &SchemaModel,
    schema: &Option<Ident>,
    table: Option<&QualifiedName>,
    name: &Ident,
) -> usize {
    (m.tables.values())
        .filter(|t| t.name.schema == *schema && table.is_none_or(|x| *x == t.name))
        .flat_map(key_names)
        .filter(|n| n == name)
        .count()
}

/// The name each new key gets: the first one Canyon tries that the database doesn't have
/// when the key is added (the ops before it may free one), and that no other key has once
/// the plan ran. A name other than the first gets a warning (`<table>_<columns>_2_fkey`,
/// `_3_`, ... with no limit except the name length, and up to `_9_` for names cut with a
/// hash). No free name is a conflict. The foreign keys the planner adds back are only
/// checked against the model, because no precheck asked about them.
fn free_names<D: DdlDialect>(
    actual: &SchemaModel,
    ops: &mut Ops,
    mut taken: Vec<Taken>,
) -> (Vec<Conflict>, Vec<Warning>) {
    // Cloned, because we write the names into `ops` below while we read these
    let mut sorted: Vec<Op> = ops.iter().map(|(op, _)| op.clone()).collect();
    sorted.sort_by(|a, b| order(a).cmp(&order(b)));
    let after = apply_in_memory_for::<D>(actual, &sorted).ok();
    for (op, _) in ops.iter() {
        if let Op::AddForeignKey { table, key } = op
            && key.name.is_none()
        {
            let names = KeyNames::Canyon(NameSeries::new(KeyKind::ForeignKey, table, &key.columns));
            if !taken
                .iter()
                .any(|t| t.table == *table && t.names.first() == names.first())
            {
                taken.push(Taken {
                    phase: phase(op),
                    schema: table.schema.clone(),
                    names,
                    found: Vec::new(),
                    table: table.clone(),
                    old_table: table.clone(),
                    foreign_key: true,
                    columns: Vec::new(),
                });
            }
        }
    }
    let mut chosen: Vec<(Option<Ident>, Ident)> = Vec::new();
    let (mut conflicts, mut warnings) = (Vec::new(), Vec::new());
    for t in taken {
        // On PostgreSQL a foreign key's name is per table
        let per_table = t.foreign_key && D::FK_NAMES_PER_TABLE;
        let scope = per_table.then_some(&t.table);
        // `actual` has the table with its old name
        let old_scope = per_table.then_some(&t.old_table);
        // The database before the key's phase, built once for each key
        let before = std::cell::OnceCell::new();
        // MySQL keeps the index of a dropped foreign key, with the key's name. So the name
        // stays taken on its table, unless the new key can use that index (the index starts
        // with its columns)
        let index_stays = |name: &Ident| {
            D::FOREIGN_KEY_LEAVES_INDEX
                && actual.table(&t.old_table).is_some_and(|have| {
                    (have.foreign_keys.iter()).any(|fk| {
                        fk.name.as_ref() == Some(name)
                            && (t.columns.is_empty() || !fk.columns.starts_with(&t.columns))
                    })
                })
        };
        let freed = |name: &Ident| {
            if named(actual, &t.schema, old_scope, name) == 0 || index_stays(name) {
                return false;
            }
            let before = before.get_or_init(|| {
                let ops = sorted.iter().filter(|op| phase(op) < t.phase);
                apply_in_memory_for::<D>(actual, ops).ok()
            });
            before
                .as_ref()
                .is_some_and(|m| named(m, &t.schema, scope, name) == 0)
        };
        let found: Vec<Ident> = t.found.iter().map(|n| Ident::from_catalog(n)).collect();
        let free = |n: u32, name: &Ident| {
            // The server compares names its own way, so ignoring case is the safe choice
            let in_db = found.iter().any(|f| same_ignoring_case(f, name));
            if in_db && !freed(name) {
                return false;
            }
            // Once the plan ran, the key itself has the first name
            let held = after
                .as_ref()
                .map_or(0, |m| named(m, &t.schema, scope, name));
            held <= usize::from(n == 1) && !chosen.contains(&(t.schema.clone(), name.clone()))
        };
        // Names that can be taken: in the database, used by a key, or already chosen
        let taken = found.len()
            + after
                .as_ref()
                .map_or(0, |m| m.tables.values().flat_map(key_names).count())
            + chosen.len();
        let first = t.names.first();
        let pick = match &t.names {
            KeyNames::Own(name) => free(1, name).then(|| (1, name.clone())),
            KeyNames::Canyon(series) => series.first_free(taken, free),
        };
        match pick {
            Some((1, name)) => chosen.push((t.schema.clone(), name)),
            Some((_, name)) => {
                for (op, _) in ops.iter_mut() {
                    rename_key(op, &t.table, &first, &name);
                }
                chosen.push((t.schema.clone(), name.clone()));
                warnings.push(Warning::NameTaken {
                    table: t.table.clone(),
                    wanted: first,
                    used: name,
                });
            }
            None if t.foreign_key => conflicts.push(Conflict::ForeignKeyNameTaken {
                table: t.table,
                name: first,
            }),
            None => conflicts.push(Conflict::UniqueNameTaken {
                table: t.table,
                name: first,
            }),
        }
    }
    (conflicts, warnings)
}

/// Gives the key of `op` that Canyon would name `first` the name `name`.
fn rename_key(op: &mut Op, table: &QualifiedName, first: &Ident, name: &Ident) {
    let unnamed_unique =
        |u: &UniqueKey, t: &QualifiedName| u.name.is_none() && uq_name(t, &u.columns) == *first;
    match op {
        Op::AddForeignKey { table: t, key }
            if t == table && key.name.is_none() && fk_name(t, &key.columns) == *first =>
        {
            key.name = Some(name.clone());
        }
        Op::AddUnique { table: t, key } if t == table && unnamed_unique(key, t) => {
            key.name = Some(name.clone());
        }
        Op::CreateTable(new) if new.name == *table => {
            for u in &mut new.unique_keys {
                if unnamed_unique(u, table) {
                    u.name = Some(name.clone());
                }
            }
        }
        _ => {}
    }
}

/// A key's name in the database now. `after_renames` has the real names.
fn fk_ident(names: Names<'_>, t: &QualifiedName, fk: &ForeignKey) -> Ident {
    fk_name_of(&names.old_table(t), fk)
}

/// Step 4: a foreign key the plan drops and adds back (because what it uses changes) must
/// come back the same. Canyon doesn't write its options, can't touch a table it isn't
/// allowed to alter, and can't change the columns of a table without an entity to follow
/// a type change of what they point to. Any of those stops the plan before it runs,
/// because on MySQL a failed add would leave the key dropped.
fn not_restorable(k: Keys<'_>, ops: &Ops) -> Vec<Conflict> {
    let mut found = Vec::new();
    for (op, _) in ops {
        let Op::AddForeignKey { table, key } = op else {
            continue;
        };
        let conflict = |reason| Conflict::ForeignKeyNotRestorable {
            table: table.clone(),
            name: fk_name_of(table, key),
            reason,
        };
        let managed = k.managed.contains(table);
        // Without the right to alter the table, nothing else about the key matters
        if key.extra.no_alter {
            found.push(conflict(NotRestorable::NoAlter));
        } else if let Some(options) = &key.extra.options {
            found.push(conflict(NotRestorable::Options {
                options: options.clone(),
                managed,
            }));
        }
        if managed {
            continue;
        }
        let Some(t) = k.model.table(table) else {
            continue;
        };
        for (column, target_column) in key.columns.iter().zip(&key.ref_columns) {
            let new_type = ops.iter().find_map(|(op, _)| match op {
                Op::AlterColumnType {
                    table: x,
                    column: c,
                } if *x == key.ref_table && c.name == *target_column => Some(&c.ty),
                _ => None,
            });
            let own = t.column(column.as_str()).map(|c| &c.ty);
            if let (Some(new_type), Some(own)) = (new_type, own)
                && new_type != own
            {
                found.push(conflict(NotRestorable::TypeChange {
                    column: column.clone(),
                    target: key.ref_table.clone(),
                    target_column: target_column.clone(),
                }));
            }
        }
    }
    found
}

/// Step 3: ops the dialect can only do with a rebuild (SQL Server identity) become one
/// `RebuildTable` for each table, built from the table as it is after phase 8. Every
/// foreign key on it or pointing to it is dropped before and added back after. The
/// rebuild only brings back the primary key and the UNIQUE constraints. A key pointing to
/// columns where the catalog shows no key (a unique index) can't be added back, so it
/// goes to `lost`.
fn substitute_rebuilds<D: DdlDialect>(
    k: Keys<'_>,
    ops: &mut Ops,
    lost: &mut Vec<Conflict>,
) -> Result<(), String> {
    let names = k.names;
    let (removed, kept): (Ops, Ops) = ops.drain(..).partition(|(op, _)| D::needs_rebuild(op));
    *ops = kept;
    let mut tables: Vec<QualifiedName> = removed
        .iter()
        .filter_map(|(op, _)| op.table().cloned())
        .collect();
    tables.sort();
    tables.dedup();
    if tables.is_empty() {
        return Ok(());
    }
    let mut early: Vec<&Op> = (ops.iter())
        .map(|(op, _)| op)
        .filter(|op| phase(op) <= 8)
        .collect();
    early.sort_by(|a, b| order(a).cmp(&order(b)));
    // From the database as it is, because `after_renames` would apply the renames twice
    let state = apply_in_memory_for::<D>(names.actual, early.iter().copied())?;
    // The database's keys with the names after the renames, before any key changes
    let renamed = (early.iter().copied()).filter(|op| phase(op) <= 2);
    let renamed = apply_in_memory_for::<D>(names.actual, renamed)?;
    // The first table that can't be rebuilt. We still rebuild the others, for the conflicts
    let mut failed = None;
    for name in tables {
        let Some(mut from) = state.table(&name).cloned() else {
            failed.get_or_insert_with(|| format!("table `{name}` is gone before its rebuild"));
            continue;
        };
        // A key pointing to columns where the catalog shows no key uses a unique index
        let keyed = |t: Option<&TableDef>, columns: &[Ident]| {
            t.is_some_and(|t| t.backs(columns, Backs::Exact))
        };
        // Every key still there after the plan, also the ones dropped and added back before this one
        let pointing = (k.model.tables.values())
            .flat_map(|t| t.foreign_keys.iter().map(move |fk| (&t.name, fk)))
            .filter(|(t, fk)| {
                fk.ref_table == name
                    && stays(names, ops, t, &fk_ident(names, t, fk), fk)
                    && !keyed(Some(&from), &fk.ref_columns)
                    && !keyed(renamed.table(&name), &fk.ref_columns)
            });
        let found: Vec<Conflict> = pointing
            .map(|(t, fk)| Conflict::RebuildLosesKey {
                table: name.clone(),
                columns: fk.ref_columns.clone(),
                referenced_by: t.clone(),
            })
            .collect();
        push_new(lost, found);
        for t in state.tables.values() {
            for fk in &t.foreign_keys {
                if fk.ref_table == name || t.name == name {
                    // `k.model` has the database's names (in `state` a column rename
                    // already renamed a Canyon name)
                    let in_db = (k.model.table(&t.name))
                        .and_then(|m| m.foreign_keys.iter().find(|x| x.same_structure(fk)));
                    let actual_name = match in_db {
                        Some(x) => fk_ident(names, &t.name, x),
                        None => names.actual_fk_name(&t.name, &fk_name_of(&t.name, fk)),
                    };
                    names.cycle_fk(&t.name, actual_name, fk, ops);
                }
            }
        }
        from.foreign_keys.clear();
        // The identity the removed ops ask for. It's on if any of them adds it (a key that
        // moves to another column drops it from one and adds it to the other)
        let want = removed
            .iter()
            .any(|(op, _)| matches!(op, Op::AddIdentity { table, .. } if *table == name));
        let mut to = from.clone();
        match to.primary_key.as_mut() {
            Some(pk) => pk.generated = want.then_some(Generated::Identity),
            None if want => {
                failed.get_or_insert_with(|| {
                    format!("`{name}` gets an identity without a primary key")
                });
                continue;
            }
            None => {}
        }
        let column_map = (from.columns.iter())
            .map(|c| (c.name.clone(), c.name.clone()))
            .collect();
        ops.push((
            Op::RebuildTable {
                from,
                to,
                column_map,
            },
            Risk::Checked,
        ));
    }
    failed.map_or(Ok(()), Err)
}

/// Generated columns, looked at per table, because the model doesn't know which columns
/// one uses. Never let through a change the database would refuse.
fn generated_conflicts<D: DdlDialect>(
    state: &SchemaModel,
    ops: &Ops,
    blocked: &Ops,
    out: &mut Vec<Conflict>,
) {
    let mut found = Vec::new();
    for (op, _) in blocked {
        // A rebuild the user hasn't confirmed yet would have the same problem
        if D::needs_rebuild(op)
            && let Some(table) = op.table()
            && let Some(c) =
                (state.table(table)).and_then(|t| t.columns.iter().find(|c| c.extra.generated))
        {
            found.push(Conflict::GeneratedColumn {
                table: table.clone(),
                column: c.name.clone(),
                op: rebuild_description(table),
            });
        }
    }
    for (op, _) in ops.iter().chain(blocked) {
        let (table, column) = match op {
            Op::RebuildTable { from, .. } => {
                if let Some(c) = from.columns.iter().find(|c| c.extra.generated) {
                    found.push(Conflict::GeneratedColumn {
                        table: from.name.clone(),
                        column: c.name.clone(),
                        op: op.describe(),
                    });
                }
                continue;
            }
            Op::AlterColumnType { table, column } => (table, &column.name),
            Op::FillColumn { table, column, .. }
            | Op::SetNotNull { table, column }
            | Op::DropNotNull { table, column }
            | Op::AddIdentity { table, column }
            | Op::DropIdentity { table, column }
            | Op::DropColumn { table, column } => (table, column),
            _ => continue,
        };
        let Some(t) = state.table(table) else {
            continue;
        };
        let Some(c) = t.columns.iter().find(|c| &c.name == column) else {
            continue;
        };
        let generated: Vec<Ident> = (t.columns.iter())
            .filter(|c| c.extra.generated)
            .map(|c| c.name.clone())
            .collect();
        let (table, column) = (table.clone(), column.clone());
        match op {
            Op::DropColumn { .. } if !c.extra.generated && !generated.is_empty() => {
                found.push(Conflict::DependedOnByGenerated {
                    table,
                    column,
                    generated,
                });
            }
            Op::DropColumn { .. } => {}
            // On all three backends an UPDATE can't write a generated column
            Op::FillColumn { .. } if c.extra.generated => found.push(Conflict::GeneratedColumn {
                table,
                column,
                op: op.describe(),
            }),
            _ if c.extra.generated && D::REWRITES_COLUMN => found.push(Conflict::GeneratedColumn {
                table,
                column,
                op: op.describe(),
            }),
            Op::AlterColumnType { .. }
                if !c.extra.generated
                    && D::GENERATED_BLOCKS_BASE_TYPE_CHANGE
                    && !generated.is_empty() =>
            {
                found.push(Conflict::GeneratedColumnDependency {
                    table,
                    column,
                    generated,
                });
            }
            _ => {}
        }
    }
    push_new(out, found);
}

/// The keys a plan drops and adds back, where an add copies the table (MySQL), checked
/// with what `prepare` asked about them (`add_back_prechecks`).
struct AddedBack<'a> {
    /// The new keys from the code, which aren't added back.
    asked: &'a [(QualifiedName, ForeignKey)],
    old_names: &'a BTreeMap<QualifiedName, QualifiedName>,
    results: &'a PrecheckResults,
    decisions: &'a Decisions,
}

impl AddedBack<'_> {
    fn keys<'o>(&self, ops: &'o Ops) -> impl Iterator<Item = (&'o QualifiedName, &'o ForeignKey)> {
        ops.iter().filter_map(|(op, _)| match op {
            Op::AddForeignKey { table, key }
                if !(self.asked.iter()).any(|(t, k)| t == table && k.same_structure(key)) =>
            {
                Some((table, key))
            }
            _ => None,
        })
    }

    /// One conflict for each table with more rows than `rebuild_confirm_rows` that isn't
    /// confirmed, because adding the keys copies it.
    fn large_copies(&self, ops: &Ops) -> Vec<Conflict> {
        let mut tables: Vec<&QualifiedName> = self.keys(ops).map(|(t, _)| t).collect();
        tables.sort();
        tables.dedup();
        (tables.into_iter())
            .filter_map(|table| {
                let rows =
                    (self.results).value(&Precheck::RowEstimate(name_in_db(self.old_names, table)));
                let confirmed = (self.decisions.confirmed).contains(&ConfirmKey::key_copy(table));
                (rows > self.decisions.rebuild_confirm_rows && !confirmed).then(|| {
                    Conflict::LargeKeyCopy {
                        table: table.clone(),
                        estimated_rows: rows,
                    }
                })
            })
            .collect()
    }

    /// Asked with the name the target has when the key is added, because grants stay with
    /// a name.
    fn no_references(&self, ops: &Ops) -> Vec<Warning> {
        self.keys(ops)
            .filter(|(_, key)| {
                (self.results).value(&Precheck::NoReferencesGrant(key.ref_table.clone())) > 0
            })
            .map(|(table, key)| Warning::NoReferencesGrant {
                table: table.clone(),
                name: fk_name_of(table, key),
                target: key.ref_table.clone(),
            })
            .collect()
    }
}

/// Where writing a column again also writes its default again (MySQL `MODIFY`). A literal
/// default the new type can't hold would stop the type change in the middle of the run
/// (1067), and a default the catalog hides would be dropped. We know both before anything
/// runs.
fn default_conflicts(state: &SchemaModel, ops: &Ops, out: &mut Vec<Conflict>) {
    let mut found = Vec::new();
    for (op, _) in ops {
        let (table, column, to) = match op {
            Op::AlterColumnType { table, column } => (table, &column.name, Some(&column.ty)),
            Op::SetNotNull { table, column } | Op::DropNotNull { table, column } => {
                (table, column, None)
            }
            // These are a MODIFY too, but an AUTO_INCREMENT column has no default to lose
            Op::AddIdentity { .. } | Op::DropIdentity { .. } => continue,
            _ => continue,
        };
        let Some(c) =
            (state.table(table)).and_then(|t| t.columns.iter().find(|c| &c.name == column))
        else {
            continue;
        };
        if c.extra.default_hidden {
            found.push(Conflict::HiddenDefault {
                table: table.clone(),
                column: column.clone(),
                op: op.describe(),
            });
        }
        if let (Some(ColumnDefault::Literal { value, .. }), Some(Logical::Known(to))) =
            (&c.default, to)
            && !literal_fits(value, *to)
        {
            found.push(Conflict::DefaultDoesntFit {
                table: table.clone(),
                column: column.clone(),
                default: value.clone(),
                to: *to,
            });
        }
    }
    push_new(out, found);
}

/// `true` for a literal default MySQL accepts for a column of type `ty` in a `MODIFY`,
/// based on what it refuses with 1067 (probed on 8.0.16 and 26.7):
/// - Text: not longer than the length. Trailing spaces don't count, MySQL cuts them.
/// - Integer and `bool` (`tinyint(1)`): a number, with spaces around it allowed, that
///   rounds into the range (`'1.5'` and `'1e3'` pass, `''` and `'12abc'` don't).
/// - Date and timestamp: a value written `YYYY-MM-DD…` must be a real date (a zero date or
///   a zero part is left to the session's `sql_mode`), and a value without any digit is
///   refused.
/// - Time: a value without any digit is refused.
///
/// MySQL reads many other forms (`'20240102'`, `'838:59:59'`). Those pass, and the
/// database has the last word.
fn literal_fits(value: &str, ty: SqlType) -> bool {
    let range = |min: i128, max: i128| {
        let v = value.trim();
        match v.parse::<i128>() {
            Ok(n) => (min..=max).contains(&n),
            Err(_) => v.parse::<f64>().is_ok_and(|f| {
                let f = f.round();
                f.is_finite() && f >= min as f64 && f <= max as f64
            }),
        }
    };
    let has_digit = value.bytes().any(|b| b.is_ascii_digit());
    match ty {
        SqlType::Text { max_len: Some(n) } => {
            value.trim_end_matches(' ').chars().count() <= n as usize
        }
        SqlType::Text { max_len: None } => true,
        SqlType::Bool => range(i8::MIN.into(), i8::MAX.into()),
        SqlType::SmallInt => range(i16::MIN.into(), i16::MAX.into()),
        SqlType::Int => range(i32::MIN.into(), i32::MAX.into()),
        SqlType::BigInt => range(i64::MIN.into(), i64::MAX.into()),
        SqlType::Date | SqlType::Timestamp { .. } => {
            let dashed = value.trim().get(..10).filter(|d| {
                let b = d.as_bytes();
                b[4] == b'-' && b[7] == b'-' && d.bytes().filter(u8::is_ascii_digit).count() == 8
            });
            match dashed {
                // A zero date or a zero part: the session's `sql_mode` decides
                Some(d)
                    if [&d[..4], &d[5..7], &d[8..]]
                        .iter()
                        .any(|p| p.bytes().all(|b| b == b'0')) =>
                {
                    true
                }
                Some(d) => chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok(),
                None => has_digit,
            }
        }
        SqlType::Time { .. } => has_digit,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    // Each test only builds with the backends it names, so with fewer backends some helpers aren't used
    #![cfg_attr(
        not(all(feature = "postgres", feature = "mssql", feature = "mysql")),
        allow(dead_code, unused_imports)
    )]
    use super::*;
    use crate::dialect::{NAME_TRIES, fk_names, uq_names};
    use crate::model::*;
    use crate::planning::diff::{KeyValue, diff};
    use crate::planning::rename::{Previous, Renames};
    use crate::planning::{ModelIssue, NotRestorable, prepare};
    use crate::test_support::{id, introspected, models, q};
    #[cfg(feature = "mssql")]
    use canyon_core::query::querybuilder::syntax::dialect::MsSql;
    #[cfg(feature = "mysql")]
    use canyon_core::query::querybuilder::syntax::dialect::MySql;
    #[cfg(feature = "postgres")]
    use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
    use canyon_core::types::SqlType::{self, *};

    fn league_with(id_ty: SqlType, generated: Option<Generated>) -> TableDef {
        TableDef::builder("League", "league")
            .column("id", id_ty, false)
            .primary_key(generated)
            .column("name", Text { max_len: Some(100) }, false)
            .build()
            .unwrap()
    }
    fn league() -> TableDef {
        league_with(Int, Some(Generated::Identity))
    }
    fn player_with(table: &str, league_ty: SqlType) -> TableDef {
        TableDef::builder("Player", table)
            .column("id", Int, false)
            .primary_key(Some(Generated::Identity))
            .column("name", Text { max_len: None }, false)
            .column("league", league_ty, true)
            .foreign_key("league", "id")
            .build()
            .unwrap()
    }
    fn player() -> TableDef {
        player_with("player", Int)
    }
    fn plain(name: &str, cols: &[(&str, SqlType, bool)]) -> TableDef {
        let mut b = TableDef::builder("", name);
        for (c, ty, nullable) in cols {
            b = b.column(c, *ty, *nullable);
        }
        b.build().unwrap()
    }
    fn generated(mut t: TableDef, column: &str) -> TableDef {
        t.columns
            .iter_mut()
            .find(|c| c.name.as_str() == column)
            .unwrap()
            .extra
            .generated = true;
        t
    }
    fn results(found: &[(Precheck, u64)]) -> PrecheckResults {
        PrecheckResults::from(found.iter().cloned().collect::<BTreeMap<_, _>>())
    }
    /// What a precheck that finds names found.
    fn names_found(found: &[(Precheck, &[&str])]) -> PrecheckResults {
        PrecheckResults {
            names: (found.iter())
                .map(|(p, names)| (p.clone(), names.iter().map(|n| (*n).to_owned()).collect()))
                .collect(),
            ..PrecheckResults::default()
        }
    }
    fn diff_of(desired: &SchemaModel, actual: &SchemaModel, renames: &Renames) -> DiffOutput {
        diff(
            desired,
            actual,
            &Previous::Synthesized(actual.clone()),
            renames,
            &Decisions::default(),
        )
    }
    fn run<D: DdlDialect>(
        desired: &SchemaModel,
        actual: &SchemaModel,
        found: &PrecheckResults,
        decisions: &Decisions,
    ) -> Result<Plan, Vec<Conflict>> {
        let out = diff(
            desired,
            actual,
            &Previous::Synthesized(actual.clone()),
            &Renames::default(),
            decisions,
        );
        finalize::<D>(out, found, decisions, Vec::new())
    }
    fn ok<D: DdlDialect>(desired: &SchemaModel, actual: &SchemaModel) -> Plan {
        run::<D>(
            desired,
            actual,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_or_else(|c| panic!("{c:?}"))
    }
    /// `<phase> <describe>` for each op, and checks the order.
    fn lines(plan: &Plan) -> Vec<String> {
        let phases: Vec<u8> = plan.ops.iter().map(|p| p.phase).collect();
        assert!(phases.is_sorted(), "{phases:?}");
        plan.ops
            .iter()
            .map(|p| format!("{} {}", p.phase, p.op.describe()))
            .collect()
    }
    fn with_fill(table: &str, column: &str, value: Param) -> Decisions {
        let mut d = Decisions::default();
        d.fill_values.insert((q(table), id(column)), value);
        d
    }
    fn rebuilds(plan: &Plan) -> Vec<(&TableDef, &TableDef)> {
        plan.ops
            .iter()
            .filter_map(|p| match &p.op {
                Op::RebuildTable { from, to, .. } => Some((from, to)),
                _ => None,
            })
            .collect()
    }

    // --- UNIQUE constraints ---

    fn details(unique: bool) -> TableDef {
        let b = TableDef::builder("Details", "details")
            .column("id", Int, false)
            .primary_key(None)
            .column("code", BigInt, false);
        if unique { b.unique() } else { b }.build().unwrap()
    }
    fn entries() -> TableDef {
        TableDef::builder("Entry", "entries")
            .column("id", Int, false)
            .primary_key(None)
            .column("details_code", BigInt, true)
            .foreign_key("details", "code")
            .build()
            .unwrap()
    }
    fn hand_unique(mut t: TableDef, name: &str, cols: &[&str]) -> TableDef {
        t.unique_keys.push(UniqueKey {
            name: Some(Ident::from_catalog(name)),
            columns: cols.iter().map(|c| id(c)).collect(),
        });
        t
    }

    #[test]
    fn unique_ops_run_with_the_primary_keys() {
        let t = q("t");
        let drop = Op::DropUnique {
            table: t.clone(),
            name: id("t_c_ukey"),
        };
        let add = Op::AddUnique {
            table: t,
            key: UniqueKey {
                name: None,
                columns: vec![id("c")],
            },
        };
        assert_eq!((phase(&drop), phase(&add)), (6, 8));
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn a_dropped_unique_takes_the_foreign_keys_to_it_along() {
        // Another UNIQUE on `code` stays, so the key goes back on it
        let have = models(vec![
            hand_unique(introspected(details(true)), "details_code_hand", &["code"]),
            introspected(entries()),
        ]);
        let want = models(vec![details(false), entries()]);
        for plan in [ok::<PgDialect>(&want, &have), ok::<MsSql>(&want, &have)] {
            assert_eq!(
                lines(&plan),
                [
                    "1 drop foreign key entries_details_code_fkey of entries",
                    "6 drop unique constraint details_code_ukey of details",
                    "11 add foreign key entries (details_code) to details",
                ]
            );
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_unique_a_foreign_key_still_needs_is_a_conflict() {
        // `entries` has no entity, so its key stays, and nothing else keeps `code` unique
        let have = models(vec![introspected(details(true)), introspected(entries())]);
        let want = models(vec![details(false)]);
        let err = run::<PgDialect>(
            &want,
            &have,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::UniqueReferenced {
                table: q("details"),
                columns: vec![id("code")],
                referenced_by: q("entries"),
            }]
        );
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn mysql_also_drops_the_foreign_keys_on_the_unique_columns() {
        // MySQL may use the unique index as the foreign key's own index (error 1553)
        let child = |unique: bool| {
            let b = TableDef::builder("C", "c")
                .column("id", Int, false)
                .primary_key(None)
                .column("p", Int, false);
            let b = if unique { b.unique() } else { b };
            b.foreign_key("details", "id").build().unwrap()
        };
        let have = models(vec![
            introspected(details(false)),
            introspected(child(true)),
        ]);
        let want = models(vec![details(false), child(false)]);
        assert_eq!(
            lines(&ok::<MySql>(&want, &have)),
            [
                "1 drop foreign key c_p_fkey of c",
                "6 drop unique constraint c_p_ukey of c",
                "11 add foreign key c (p) to details",
            ]
        );
        assert_eq!(
            lines(&ok::<PgDialect>(&want, &have)),
            ["6 drop unique constraint c_p_ukey of c"]
        );
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn sql_server_drops_and_adds_back_a_unique_around_a_column_change() {
        // A type change on Canyon's UNIQUE, and NOT NULL on a hand-made one
        let t = |code: SqlType, nick_null: bool| {
            let t = TableDef::builder("T", "t")
                .column("id", Int, false)
                .primary_key(None)
                .column("code", code, false)
                .unique()
                .column("nick", Text { max_len: Some(50) }, nick_null)
                .build()
                .unwrap();
            hand_unique(t, "UQ__t__1A2B3C4D", &["nick"])
        };
        let have = models(vec![introspected(t(Int, true))]);
        let mut want = t(BigInt, false);
        want.unique_keys.pop();
        let want = models(vec![want]);
        let plan = ok::<MsSql>(&want, &have);
        let mut found = lines(&plan);
        found.sort();
        assert_eq!(
            found,
            [
                "6 drop unique constraint UQ__t__1A2B3C4D of t",
                "6 drop unique constraint t_code_ukey of t",
                "7 change type of t.code to bigint",
                "7 make t.nick NOT NULL",
                "8 add unique constraint to t (code)",
                "8 add unique constraint to t (nick)",
            ]
        );
        // Added back with the names they had
        let names: Vec<_> = (plan.ops.iter())
            .filter_map(|p| match &p.op {
                Op::AddUnique { key, .. } => key.name.as_ref().map(ToString::to_string),
                _ => None,
            })
            .collect();
        assert_eq!(names.len(), 2);
        assert!(
            names.contains(&"t_code_ukey".to_owned())
                && names.contains(&"UQ__t__1A2B3C4D".to_owned())
        );
        // PostgreSQL and MySQL keep the UNIQUE through both changes
        for plan in [ok::<PgDialect>(&want, &have), ok::<MySql>(&want, &have)] {
            assert_eq!(
                lines(&plan),
                [
                    "7 change type of t.code to bigint",
                    "7 make t.nick NOT NULL"
                ]
            );
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn rows_sharing_a_value_block_a_new_unique() {
        let want = models(vec![details(true)]);
        let have = models(vec![introspected(details(false))]);
        let dup = Precheck::UniqueDuplicates {
            table: q("details"),
            columns: vec![id("code")],
        };
        let err = run::<PgDialect>(&want, &have, &results(&[(dup, 1)]), &Decisions::default())
            .unwrap_err();
        assert_eq!(
            err,
            [Conflict::DuplicateUniqueValues {
                table: q("details"),
                columns: vec![id("code")],
            }]
        );
        assert!(ok::<PgDialect>(&want, &have).ops.len() == 1);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_fill_value_repeats_in_a_new_unique_column() {
        let mut want = details(false);
        want.columns.push(
            plain("x", &[("slug", Text { max_len: Some(20) }, false)])
                .columns
                .remove(0),
        );
        want.unique_keys.push(UniqueKey {
            name: None,
            columns: vec![id("slug")],
        });
        let want = models(vec![want]);
        let have = models(vec![introspected(details(false))]);
        let decisions = with_fill("details", "slug", Param::Text("x".into()));
        let found = |rows: u64| {
            results(&[
                (Precheck::TableHasRows(q("details")), 1),
                (Precheck::RowCount(q("details")), rows),
            ])
        };
        let err = run::<PgDialect>(&want, &have, &found(2), &decisions).unwrap_err();
        assert_eq!(
            err,
            [Conflict::DuplicateUniqueValues {
                table: q("details"),
                columns: vec![id("slug")],
            }]
        );
        assert!(run::<PgDialect>(&want, &have, &found(1), &decisions).is_ok());
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn a_fill_into_a_column_with_a_unique_is_a_conflict() {
        // The UPDATE runs while the UNIQUE is there, and every NULL row gets the same value
        let t = |nullable: bool| {
            let t = plain("t", &[("id", Int, false), ("code", Int, nullable)]);
            hand_unique(t, "t_code_hand", &["code"])
        };
        let have = models(vec![introspected(t(true))]);
        let mut want = t(false);
        want.unique_keys.clear();
        let want = models(vec![want]);
        let nulls = results(&[(
            Precheck::HasNulls {
                table: q("t"),
                column: id("code"),
            },
            1,
        )]);
        let decisions = with_fill("t", "code", Param::Int(0));
        for err in [
            run::<PgDialect>(&want, &have, &nulls, &decisions).unwrap_err(),
            run::<MsSql>(&want, &have, &nulls, &decisions).unwrap_err(),
        ] {
            assert_eq!(
                err,
                [Conflict::FillBreaksUnique {
                    table: q("t"),
                    column: id("code"),
                }]
            );
        }
        // No NULLs, so no fill
        assert!(run::<PgDialect>(&want, &have, &PrecheckResults::default(), &decisions).is_ok());
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn sql_server_takes_one_null_in_a_new_unique_column() {
        let mut want = details(false);
        want.columns.push(
            plain("x", &[("slug", Text { max_len: Some(20) }, true)])
                .columns
                .remove(0),
        );
        want.unique_keys.push(UniqueKey {
            name: None,
            columns: vec![id("slug")],
        });
        let want = models(vec![want]);
        let have = models(vec![introspected(details(false))]);
        let found = |rows: u64| results(&[(Precheck::RowCount(q("details")), rows)]);
        let d = Decisions::default();
        assert!(matches!(
            &run::<MsSql>(&want, &have, &found(2), &d).unwrap_err()[..],
            [Conflict::DuplicateUniqueValues { .. }]
        ));
        assert!(run::<MsSql>(&want, &have, &found(1), &d).is_ok());
        assert!(run::<PgDialect>(&want, &have, &found(2), &d).is_ok());
        assert!(run::<MySql>(&want, &have, &found(2), &d).is_ok());
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_sql_server_rebuild_keeps_the_uniques() {
        let keyed = |generated| {
            let t = TableDef::builder("Details", "details")
                .column("id", Int, false)
                .primary_key(generated)
                .column("code", BigInt, false)
                .build()
                .unwrap();
            hand_unique(t, "UQ__details__9F8E7D6C", &["code"])
        };
        let have = models(vec![introspected(keyed(None)), introspected(entries())]);
        let want = models(vec![keyed(Some(Generated::Identity)), entries()]);
        let plan = ok::<MsSql>(&want, &have);
        let rebuilt = rebuilds(&plan);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].1.unique_keys, keyed(None).unique_keys);
        assert!(
            lines(&plan)
                .contains(&"11 add foreign key entries (details_code) to details".to_owned())
        );
    }

    /// The key of `t0` moves from `id_old` to `id`, and `s1.t1` (no entity) points to `id_old`.
    fn moved_key(keep_old_column: bool, hand_on_old: bool) -> (SchemaModel, SchemaModel) {
        let t0 = |pk: &str, with_old: bool| {
            let mut b = TableDef::builder("E0", "t0");
            if with_old {
                b = b.column("id_old", Int, false);
                if pk == "id_old" {
                    b = b.primary_key(None);
                }
            }
            b = b.column("id", Int, false);
            if pk == "id" {
                b = b.primary_key(None);
            }
            b.build().unwrap()
        };
        let mut have_t0 = introspected(t0("id_old", true));
        if hand_on_old {
            have_t0 = hand_unique(have_t0, "t0_id_old_hand", &["id_old"]);
        }
        let mut t1 = plain("t1", &[("id", Int, true)]);
        t1.name = q("s1.t1");
        t1.foreign_keys.push(ForeignKey {
            name: None,
            columns: vec![id("id")],
            ref_table: q("t0"),
            ref_columns: vec![id("id_old")],
            extra: ForeignKeyExtra::default(),
        });
        let have = models(vec![have_t0, introspected(t1)]);
        let want = models(vec![t0("id", keep_old_column)]);
        (want, have)
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_primary_key_a_foreign_key_still_needs_is_a_conflict() {
        let (want, have) = moved_key(false, false);
        let allow = Decisions::from_config(true, u64::MAX);
        let expected = [Conflict::KeyReferenced {
            table: q("t0"),
            columns: vec![id("id_old")],
            referenced_by: q("s1.t1"),
        }];
        let found = PrecheckResults::default();
        assert_eq!(
            run::<PgDialect>(&want, &have, &found, &allow).unwrap_err(),
            expected
        );
        assert_eq!(
            run::<MsSql>(&want, &have, &found, &allow).unwrap_err(),
            expected
        );
        assert_eq!(
            run::<MySql>(&want, &have, &found, &allow).unwrap_err(),
            expected
        );
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn a_moved_primary_key_cycles_the_foreign_key_onto_a_unique_left_behind() {
        let (want, have) = moved_key(true, true);
        for plan in [ok::<PgDialect>(&want, &have), ok::<MySql>(&want, &have)] {
            assert_eq!(
                lines(&plan),
                [
                    "1 drop foreign key t1_id_fkey of s1.t1",
                    "6 drop primary key of t0",
                    "8 add primary key to t0 (id)",
                    "11 add foreign key s1.t1 (id) to t0",
                ]
            );
        }
    }

    fn with_extra(mut have: SchemaModel, options: Option<&str>, no_alter: bool) -> SchemaModel {
        let fk = &mut have.tables.get_mut(&q("s1.t1")).unwrap().foreign_keys[0];
        fk.extra = ForeignKeyExtra {
            options: options.map(str::to_owned),
            no_alter,
        };
        have
    }

    fn not_restorable(reason: NotRestorable) -> Vec<Conflict> {
        vec![Conflict::ForeignKeyNotRestorable {
            table: q("s1.t1"),
            name: id("t1_id_fkey"),
            reason,
        }]
    }

    /// On every backend this build has.
    fn on_every_backend(want: &SchemaModel, have: &SchemaModel, expected: &[Conflict]) {
        let found = PrecheckResults::default();
        let d = Decisions::from_config(true, u64::MAX);
        #[cfg(feature = "postgres")]
        assert_eq!(
            run::<PgDialect>(want, have, &found, &d).unwrap_err(),
            expected
        );
        #[cfg(feature = "mssql")]
        assert_eq!(run::<MsSql>(want, have, &found, &d).unwrap_err(), expected);
        #[cfg(feature = "mysql")]
        assert_eq!(run::<MySql>(want, have, &found, &d).unwrap_err(), expected);
    }

    #[test]
    fn a_foreign_key_with_options_canyon_doesnt_write_is_not_cycled() {
        let (want, have) = moved_key(true, true);
        let have = with_extra(have, Some("ON DELETE CASCADE"), false);
        on_every_backend(
            &want,
            &have,
            &not_restorable(NotRestorable::Options {
                options: "ON DELETE CASCADE".into(),
                managed: false,
            }),
        );
    }

    #[test]
    fn a_foreign_key_on_a_table_canyon_cant_alter_is_not_cycled() {
        let (want, have) = moved_key(true, true);
        let have = with_extra(have, None, true);
        on_every_backend(&want, &have, &not_restorable(NotRestorable::NoAlter));
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_foreign_key_left_with_the_old_type_is_not_cycled() {
        // `t0.id_old` (the key `s1.t1.id` points to) becomes bigint, and `s1.t1` has no entity
        let (_, have) = moved_key(true, false);
        let want = models(vec![
            TableDef::builder("E0", "t0")
                .column("id_old", BigInt, false)
                .primary_key(None)
                .column("id", Int, false)
                .build()
                .unwrap(),
        ]);
        let found = PrecheckResults::default();
        let d = Decisions::from_config(true, u64::MAX);
        let expected = not_restorable(NotRestorable::TypeChange {
            column: id("id"),
            target: q("t0"),
            target_column: id("id_old"),
        });
        for conflicts in [
            run::<PgDialect>(&want, &have, &found, &d).unwrap_err(),
            run::<MsSql>(&want, &have, &found, &d).unwrap_err(),
            run::<MySql>(&want, &have, &found, &d).unwrap_err(),
        ] {
            assert!(
                expected.iter().all(|c| conflicts.contains(c)),
                "{conflicts:?}"
            );
        }
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_managed_foreign_key_with_options_is_not_cycled() {
        // Both sides become bigint, so the key between them has to be dropped and added
        // back, and Canyon would add it back without ON DELETE CASCADE
        let mut have_player = introspected(player());
        have_player.foreign_keys[0].extra.options = Some("ON DELETE CASCADE".into());
        let have = models(vec![introspected(league()), have_player]);
        let want = models(vec![
            league_with(BigInt, Some(Generated::Identity)),
            player_with("player", BigInt),
        ]);
        let expected = Conflict::ForeignKeyNotRestorable {
            table: q("player"),
            name: id("player_league_fkey"),
            reason: NotRestorable::Options {
                options: "ON DELETE CASCADE".into(),
                managed: true,
            },
        };
        let found = PrecheckResults::default();
        let d = Decisions::from_config(true, u64::MAX);
        for conflicts in [
            run::<PgDialect>(&want, &have, &found, &d).unwrap_err(),
            run::<MsSql>(&want, &have, &found, &d).unwrap_err(),
            run::<MySql>(&want, &have, &found, &d).unwrap_err(),
        ] {
            assert!(conflicts.contains(&expected), "{conflicts:?}");
        }
    }

    #[test]
    fn no_right_to_alter_is_the_only_reason_given() {
        let (want, have) = moved_key(true, true);
        let have = with_extra(have, Some("ON DELETE CASCADE"), true);
        on_every_backend(&want, &have, &not_restorable(NotRestorable::NoAlter));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_foreign_key_dropped_for_good_is_not_added_back() {
        // A managed key the model doesn't have anymore: dropped, never added back
        let mut have_player = introspected(player());
        have_player.foreign_keys[0].extra.options = Some("ON DELETE CASCADE".into());
        let have = models(vec![introspected(league()), have_player]);
        let mut bare = player();
        bare.foreign_keys.clear();
        let want = models(vec![league(), bare]);
        assert_eq!(
            lines(&ok::<PgDialect>(&want, &have)),
            ["1 drop foreign key player_league_fkey of player"]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_managed_foreign_key_to_a_dropped_unique_is_left_to_validation() {
        // `entries` has an entity, so the validation says what to do and the planner adds nothing
        let have = models(vec![introspected(details(true)), introspected(entries())]);
        let want = models(vec![details(false), entries()]);
        let conflicts = crate::planning::validate::<PgDialect>(&want, &have);
        let out = diff_of(&want, &have, &Renames::default());
        let err = finalize::<PgDialect>(
            out,
            &PrecheckResults::default(),
            &Decisions::default(),
            conflicts,
        )
        .unwrap_err();
        assert!(
            matches!(
                &err[..],
                [Conflict::InvalidModel(ModelIssue::ForeignKeyNotKey { .. })]
            ),
            "{err:?}"
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_column_rename_renames_canyon_uniques_so_the_name_is_free_again() {
        // `slug` becomes `handle` and keeps its UNIQUE, and a new `slug` gets its own UNIQUE
        let t = |cols: &[&str]| {
            let mut b = TableDef::builder("T", "t")
                .column("id", Int, false)
                .primary_key(None);
            for c in cols {
                b = b.column(c, Text { max_len: Some(50) }, false).unique();
            }
            b.build().unwrap()
        };
        let have = models(vec![introspected(t(&["slug"]))]);
        let want = models(vec![t(&["handle", "slug"])]);
        let renames = Renames {
            columns: vec![(q("t"), id("slug"), id("handle"))],
            ..Renames::default()
        };
        let plan = finalize::<PgDialect>(
            diff_of(&want, &have, &renames),
            &PrecheckResults::default(),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap_or_else(|c| panic!("{c:?}"));
        let ops: Vec<Op> = plan.ops.iter().map(|p| p.op.clone()).collect();
        let result = crate::planning::simulate::apply_in_memory(&have, &ops).unwrap();
        let mut names: Vec<String> = (result.table(&q("t")).unwrap().unique_keys.iter())
            .map(|u| {
                crate::dialect::uq_name(&q("t"), &u.columns).to_string()
                    + "="
                    + u.name.as_ref().map_or("", |n| n.as_str())
            })
            .collect();
        names.sort();
        assert_eq!(names, ["t_handle_ukey=t_handle_ukey", "t_slug_ukey="]);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_freed_name_stays_free_when_the_plan_also_cycles_a_key() {
        // `t.slug` → `handle` frees `t_slug_ukey` for a new `slug`. In another table an
        // undeclared `_ukey` goes, and the key of `entries` is dropped and added back on
        // the hand-made UNIQUE that's left
        let t = |cols: &[&str]| {
            let mut b = TableDef::builder("T", "t")
                .column("id", Int, false)
                .primary_key(None);
            for c in cols {
                b = b.column(c, Text { max_len: Some(50) }, false).unique();
            }
            b.build().unwrap()
        };
        let have = models(vec![
            introspected(t(&["slug"])),
            hand_unique(introspected(details(true)), "details_code_hand", &["code"]),
            introspected(entries()),
        ]);
        let want = models(vec![t(&["handle", "slug"]), details(false), entries()]);
        let renames = Renames {
            columns: vec![(q("t"), id("slug"), id("handle"))],
            ..Renames::default()
        };
        let taken = Precheck::NameTaken {
            schema: None,
            table: q("t"),
            names: KeyNames::Canyon(uq_names(&q("t"), &[id("slug")])),
            foreign_key: false,
            columns: Vec::new(),
        };
        let plan = finalize::<PgDialect>(
            diff_of(&want, &have, &renames),
            &names_found(&[(taken, &["t_slug_ukey"])]),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap_or_else(|c| panic!("{c:?}"));
        assert!(
            lines(&plan)
                .contains(&"11 add foreign key entries (details_code) to details".to_owned())
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_foreign_keys_on_a_left_prefix_of_a_changing_primary_key() {
        // `x.da` points to `t(a)`, the left part of the key `(a, b)` that becomes `(a, c)`
        let t = |second: &str| {
            let mut b = TableDef::builder("T", "t");
            for c in ["a", "b", "c"] {
                b = b.column(c, Int, false);
                if c == "a" || c == second {
                    b = b.primary_key(None);
                }
            }
            b.build().unwrap()
        };
        let mut x = plain("x", &[("id", Int, false), ("da", Int, true)]);
        x.foreign_keys.push(ForeignKey {
            name: None,
            columns: vec![id("da")],
            ref_table: q("t"),
            ref_columns: vec![id("a")],
            extra: ForeignKeyExtra::default(),
        });
        let have = models(vec![introspected(t("b")), introspected(x)]);
        let want = models(vec![t("c")]);
        // MySQL 8.4+ refuses to add it back on the left part of `(a, c)` (6125), and the
        // drop before it can't be rolled back. So it's a conflict on every version
        let allow = Decisions::from_config(true, u64::MAX);
        assert_eq!(
            run::<MySql>(&want, &have, &PrecheckResults::default(), &allow).unwrap_err(),
            [Conflict::KeyReferenced {
                table: q("t"),
                columns: vec![id("a")],
                referenced_by: q("x"),
            }]
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_foreign_keys_on_a_left_prefix_come_back_only_on_a_whole_key() {
        // `x.da` points to `details(a)` through `(a, b)`. `(a, b)` goes and `(a, c)` is
        // left, but MySQL 8.4+ won't add the key back on the left part of `(a, c)`
        let details = |b: bool| {
            let mut t = plain(
                "details",
                &[("id", Int, false), ("a", Int, false), ("c", Int, false)],
            );
            if b {
                t.columns
                    .push(plain("x", &[("b", Int, false)]).columns.remove(0));
                t = hand_unique(t, "d_ab_hand", &["a", "b"]);
            }
            hand_unique(t, "d_ac_hand", &["a", "c"])
        };
        let mut x = plain("x", &[("id", Int, false), ("da", Int, true)]);
        x.foreign_keys.push(ForeignKey {
            name: None,
            columns: vec![id("da")],
            ref_table: q("details"),
            ref_columns: vec![id("a")],
            extra: ForeignKeyExtra::default(),
        });
        let allow = Decisions::from_config(true, u64::MAX);
        let have = models(vec![introspected(details(true)), introspected(x)]);
        let want = models(vec![details(false)]);
        assert_eq!(
            run::<MySql>(&want, &have, &PrecheckResults::default(), &allow).unwrap_err(),
            [Conflict::UniqueReferenced {
                table: q("details"),
                columns: vec![id("a"), id("b")],
                referenced_by: q("x"),
            }]
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_a_type_change_cycles_a_key_on_a_left_part_only_if_it_comes_back() {
        // `x.da` points to `details(a)` through `(a, c)` (MySQL 8.0 accepted it). `a` gets
        // the type of `x.da`, so the key is dropped and added back, but MySQL won't add it
        // back on the left part of `(a, c)`
        let details = |ty: SqlType| {
            let t = plain(
                "details",
                &[("id", Int, false), ("a", ty, false), ("c", Int, false)],
            );
            hand_unique(t, "d_ac_hand", &["a", "c"])
        };
        let mut x = plain("x", &[("id", Int, false), ("da", BigInt, true)]);
        x.foreign_keys.push(ForeignKey {
            name: Some(id("x_da_hand")),
            columns: vec![id("da")],
            ref_table: q("details"),
            ref_columns: vec![id("a")],
            extra: ForeignKeyExtra::default(),
        });
        let allow = Decisions::from_config(true, u64::MAX);
        let have = models(vec![introspected(details(Int)), introspected(x)]);
        let want = models(vec![details(BigInt)]);
        assert_eq!(
            run::<MySql>(&want, &have, &PrecheckResults::default(), &allow).unwrap_err(),
            [Conflict::ForeignKeyNotRestorable {
                table: q("x"),
                name: id("x_da_hand"),
                reason: NotRestorable::NotOnAWholeKey {
                    target: q("details"),
                    columns: vec![id("a")],
                },
            }]
        );
        // The same plan adds a UNIQUE on `a` before the key comes back, so it can come back
        let mut with_unique = details(BigInt);
        with_unique.unique_keys.push(UniqueKey {
            name: None,
            columns: vec![id("a")],
        });
        let want = models(vec![with_unique]);
        assert!(run::<MySql>(&want, &have, &PrecheckResults::default(), &allow).is_ok());
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn mysql_foreign_keys_come_back_only_on_a_key_in_the_same_order() {
        // `x (da, db)` points to `details (a, b)`. Canyon's `(a, b)` goes and a hand-made
        // `(b, a)` is left. PostgreSQL adds the key back on it, MySQL refuses (1822)
        let details = |keys: bool| {
            let t = plain(
                "details",
                &[("id", Int, false), ("a", Int, false), ("b", Int, false)],
            );
            match keys {
                true => hand_unique(
                    hand_unique(t, "d_ba_hand", &["b", "a"]),
                    "details_a_b_ukey",
                    &["a", "b"],
                ),
                false => t,
            }
        };
        let mut x = plain(
            "x",
            &[("id", Int, false), ("da", Int, true), ("db", Int, true)],
        );
        x.foreign_keys.push(ForeignKey {
            name: None,
            columns: vec![id("da"), id("db")],
            ref_table: q("details"),
            ref_columns: vec![id("a"), id("b")],
            extra: ForeignKeyExtra::default(),
        });
        let allow = Decisions::from_config(true, u64::MAX);
        let have = models(vec![introspected(details(true)), introspected(x)]);
        let want = models(vec![details(false)]);
        let found = PrecheckResults::default();
        assert!(run::<PgDialect>(&want, &have, &found, &allow).is_ok());
        assert_eq!(
            run::<MySql>(&want, &have, &found, &allow).unwrap_err(),
            [Conflict::UniqueReferenced {
                table: q("details"),
                columns: vec![id("a"), id("b")],
                referenced_by: q("x"),
            }]
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_rebuild_sees_the_foreign_keys_cycled_before_it() {
        // `e2` (no entity) points to `code` through a unique index. `code` changes type
        // (the key is dropped and added back for it) and the table is rebuilt
        let keyed = |generated, code: SqlType| {
            TableDef::builder("Details", "details")
                .column("id", Int, false)
                .primary_key(generated)
                .column("code", code, false)
                .build()
                .unwrap()
        };
        let have = models(vec![
            introspected(keyed(None, Int)),
            introspected(entries_to(Int)),
        ]);
        let want = models(vec![keyed(Some(Generated::Identity), BigInt)]);
        let err = run::<MsSql>(
            &want,
            &have,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert!(
            err.contains(&Conflict::RebuildLosesKey {
                table: q("details"),
                columns: vec![id("code")],
                referenced_by: q("entries"),
            }),
            "{err:?}"
        );
    }

    fn entries_to(ty: SqlType) -> TableDef {
        TableDef::builder("Entry", "entries")
            .column("id", Int, false)
            .primary_key(None)
            .column("details_code", ty, true)
            .foreign_key("details", "code")
            .build()
            .unwrap()
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_foreign_keys_on_a_left_prefix_of_a_dropped_unique() {
        // InnoDB lets `x.da` point to `details(a)` through the index `(a, b)`
        let details = |b: bool, hand_a: bool| {
            let mut t = plain("details", &[("id", Int, false), ("a", Int, false)]);
            if b {
                t.columns
                    .push(plain("x", &[("b", Int, false)]).columns.remove(0));
                t = hand_unique(t, "d_ab_hand", &["a", "b"]);
            }
            if hand_a {
                t = hand_unique(t, "d_a_hand", &["a"]);
            }
            t
        };
        let mut x = plain("x", &[("id", Int, false), ("da", Int, true)]);
        x.foreign_keys.push(ForeignKey {
            name: None,
            columns: vec![id("da")],
            ref_table: q("details"),
            ref_columns: vec![id("a")],
            extra: ForeignKeyExtra::default(),
        });
        let allow = Decisions::from_config(true, u64::MAX);
        let found = PrecheckResults::default();
        let have = models(vec![
            introspected(details(true, false)),
            introspected(x.clone()),
        ]);
        let want = models(vec![details(false, false)]);
        assert_eq!(
            run::<MySql>(&want, &have, &found, &allow).unwrap_err(),
            [Conflict::UniqueReferenced {
                table: q("details"),
                columns: vec![id("a"), id("b")],
                referenced_by: q("x"),
            }]
        );
        // Another UNIQUE still covers `a`, so the key is dropped and added back around the drop
        let have = models(vec![introspected(details(true, true)), introspected(x)]);
        let want = models(vec![details(false, true)]);
        let plan = run::<MySql>(&want, &have, &found, &allow).unwrap_or_else(|c| panic!("{c:?}"));
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key x_da_fkey of x",
                "6 drop unique constraint d_ab_hand of details",
                "10 drop column details.b",
                "11 add foreign key x (da) to details",
            ]
        );
    }

    fn code_names_taken(found: &[&str]) -> PrecheckResults {
        let taken = Precheck::NameTaken {
            schema: None,
            table: q("details"),
            names: KeyNames::Canyon(uq_names(&q("details"), &[id("code")])),
            foreign_key: false,
            columns: Vec::new(),
        };
        names_found(&[(taken, found)])
    }

    fn unique_names(plan: &Plan) -> Vec<Option<Ident>> {
        (plan.ops.iter())
            .flat_map(|p| match &p.op {
                Op::AddUnique { key, .. } => vec![key.name.clone()],
                Op::CreateTable(t) => t.unique_keys.iter().map(|u| u.name.clone()).collect(),
                _ => vec![],
            })
            .collect()
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn a_taken_unique_name_moves_to_the_next_free_one() {
        let want = models(vec![details(true)]);
        let have = models(vec![introspected(details(false))]);
        let d = Decisions::default();
        // `details_code_ukey` and `_2_` are taken by objects Canyon can't see
        let taken = ["details_code_ukey", "details_code_2_ukey"];
        let plan = run::<PgDialect>(&want, &have, &code_names_taken(&taken), &d).unwrap();
        assert_eq!(unique_names(&plan), [Some(id("details_code_3_ukey"))]);
        assert_eq!(
            plan.warnings,
            [Warning::NameTaken {
                table: q("details"),
                wanted: id("details_code_ukey"),
                used: id("details_code_3_ukey"),
            }]
        );
        // No limit at 9. The smallest free number wins, also in a gap
        let names: Vec<String> = std::iter::once("details_code_ukey".to_owned())
            .chain(
                (2..=11)
                    .filter(|n| *n != 7)
                    .map(|n| format!("details_code_{n}_ukey")),
            )
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let plan = run::<PgDialect>(&want, &have, &code_names_taken(&names), &d).unwrap();
        assert_eq!(unique_names(&plan), [Some(id("details_code_7_ukey"))]);
        let names: Vec<String> = std::iter::once("details_code_ukey".to_owned())
            .chain((2..=11).map(|n| format!("details_code_{n}_ukey")))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let plan = run::<PgDialect>(&want, &have, &code_names_taken(&names), &d).unwrap();
        assert_eq!(unique_names(&plan), [Some(id("details_code_12_ukey"))]);
        // The server may spell it in other case (SQL Server, MySQL)
        let plan =
            run::<MsSql>(&want, &have, &code_names_taken(&["DETAILS_CODE_UKEY"]), &d).unwrap();
        assert_eq!(unique_names(&plan), [Some(id("details_code_2_ukey"))]);
        // The same for the UNIQUE inside a new table
        let fresh = SchemaModel::default();
        let plan = run::<MsSql>(&want, &fresh, &code_names_taken(&taken[..1]), &d).unwrap();
        assert_eq!(unique_names(&plan), [Some(id("details_code_2_ukey"))]);
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_taken_foreign_key_name_moves_to_the_next_free_one() {
        let want = models(vec![league(), player()]);
        let mut bare = player();
        bare.foreign_keys.clear();
        let have = models(vec![introspected(league()), introspected(bare)]);
        let taken = |found: &[&str]| {
            let p = Precheck::NameTaken {
                schema: None,
                table: q("player"),
                names: KeyNames::Canyon(fk_names(&q("player"), &[id("league")])),
                foreign_key: true,
                columns: vec![id("league")],
            };
            names_found(&[(p, found)])
        };
        let d = Decisions::default();
        let first = ["player_league_fkey"];
        for plan in [
            run::<PgDialect>(&want, &have, &taken(&first), &d),
            run::<MsSql>(&want, &have, &taken(&first), &d),
            run::<MySql>(&want, &have, &taken(&first), &d),
        ] {
            let plan = plan.unwrap();
            let names: Vec<_> = (plan.ops.iter())
                .filter_map(|p| match &p.op {
                    Op::AddForeignKey { key, .. } => Some(key.name.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(names, [Some(id("player_league_2_fkey"))]);
            assert_eq!(plan.warnings.len(), 1);
        }
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn every_name_of_a_series_cut_with_a_hash_taken_is_a_conflict() {
        // With `_2_` it goes over the name length limit, so we use the fixed list of 9 cut names
        let table = q(&"t".repeat(60));
        let series = fk_names(&table, &[id("league")]);
        assert!(series.like_pattern().is_none());
        let taken = |found: Vec<String>| Taken {
            phase: 11,
            schema: None,
            names: KeyNames::Canyon(series.clone()),
            found,
            table: table.clone(),
            old_table: table.clone(),
            foreign_key: true,
            columns: Vec::new(),
        };
        let all: Vec<String> = series.names().map(|n| n.to_string()).collect();
        assert_eq!(all.len(), usize::from(NAME_TRIES));
        let (conflicts, warnings) = free_names::<MySql>(
            &SchemaModel::default(),
            &mut Ops::new(),
            vec![taken(all.clone())],
        );
        assert_eq!(
            conflicts,
            [Conflict::ForeignKeyNameTaken {
                table: table.clone(),
                name: series.first(),
            }]
        );
        assert!(warnings.is_empty());
        // The ninth is still tried
        let (conflicts, warnings) = free_names::<MySql>(
            &SchemaModel::default(),
            &mut Ops::new(),
            vec![taken(all[..8].to_vec())],
        );
        assert!(conflicts.is_empty());
        assert!(
            matches!(&warnings[..], [Warning::NameTaken { used, .. }] if used.as_str() == all[8])
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_fallback_name_another_new_key_holds_is_skipped() {
        // `t` gets keys on `a` and on `a_2`. `t_a_fkey` is taken in the database, and
        // `t_a_2_fkey` is the other key's own name
        let mut want = plain(
            "t",
            &[("id", Int, false), ("a", Int, true), ("a_2", Int, true)],
        );
        for c in ["a", "a_2"] {
            (want.foreign_keys).push(ForeignKey::new(vec![id(c)], q("league"), vec![id("id")]));
        }
        let mut bare = want.clone();
        bare.foreign_keys.clear();
        let have = models(vec![introspected(league()), introspected(bare)]);
        let taken = Precheck::NameTaken {
            schema: None,
            table: q("t"),
            names: KeyNames::Canyon(fk_names(&q("t"), &[id("a")])),
            foreign_key: true,
            columns: vec![id("a")],
        };
        let plan = run::<PgDialect>(
            &models(vec![league(), want]),
            &have,
            &names_found(&[(taken, &["t_a_fkey"])]),
            &Decisions::default(),
        )
        .unwrap();
        assert_eq!(
            plan.warnings,
            [Warning::NameTaken {
                table: q("t"),
                wanted: id("t_a_fkey"),
                used: id("t_a_3_fkey"),
            }]
        );
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn foreign_key_names_are_per_table_on_postgres_only() {
        // `other` already has a key named `player_league_fkey`
        let mut other = plain("other", &[("id", Int, false), ("league", Int, true)]);
        other.foreign_keys.push(ForeignKey {
            name: Some(id("player_league_fkey")),
            ..ForeignKey::new(vec![id("league")], q("league"), vec![id("id")])
        });
        let mut bare = player();
        bare.foreign_keys.clear();
        let want = models(vec![league(), player(), other.clone()]);
        let have = models(vec![introspected(league()), introspected(bare), other]);
        let d = Decisions::default();
        let none = PrecheckResults::default();
        let names = |plan: Plan| -> Vec<Option<Ident>> {
            (plan.ops.iter())
                .filter_map(|p| match &p.op {
                    Op::AddForeignKey { key, .. } => Some(key.name.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            names(run::<PgDialect>(&want, &have, &none, &d).unwrap()),
            [None]
        );
        for plan in [
            run::<MsSql>(&want, &have, &none, &d),
            run::<MySql>(&want, &have, &none, &d),
        ] {
            assert_eq!(names(plan.unwrap()), [Some(id("player_league_2_fkey"))]);
        }
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn a_new_key_skips_the_name_mysql_leaves_on_a_renamed_column() {
        // `league` becomes `division`, and a new `league` column gets a key too
        let mut want = player();
        want.columns[2].name = id("division");
        want.foreign_keys[0].columns = vec![id("division")];
        want.columns
            .push(plain("x", &[("league", Int, true)]).columns.remove(0));
        (want.foreign_keys).push(ForeignKey::new(
            vec![id("league")],
            q("league"),
            vec![id("id")],
        ));
        let renames = || Renames {
            columns: vec![(q("player"), id("league"), id("division"))],
            ..Renames::default()
        };
        let new_key_name = |plan: Plan| {
            (plan.ops.iter()).find_map(|p| match &p.op {
                Op::AddForeignKey { key, .. } if key.columns == [id("league")] => {
                    Some(key.name.clone())
                }
                _ => None,
            })
        };
        let mysql = renamed_plan::<MySql>(
            vec![league(), want.clone()],
            vec![league(), player()],
            &renames(),
        );
        assert_eq!(
            new_key_name(mysql.unwrap()),
            Some(Some(id("player_league_2_fkey")))
        );
        let pg =
            renamed_plan::<PgDialect>(vec![league(), want], vec![league(), player()], &renames());
        assert_eq!(new_key_name(pg.unwrap()), Some(None));
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn a_foreign_key_added_back_under_a_new_name_skips_a_name_the_model_has() {
        // MySQL renames `player` to `players`, and a key of another table is already called
        // `players_league_fkey` (on MySQL key names are per database)
        let mut other = plain("other", &[("id", Int, false), ("league", Int, true)]);
        other.foreign_keys.push(ForeignKey {
            name: Some(id("players_league_fkey")),
            ..ForeignKey::new(vec![id("league")], q("league"), vec![id("id")])
        });
        let plan = renamed_plan::<MySql>(
            vec![league(), player_with("players", Int), other.clone()],
            vec![league(), player(), other],
            &table_renamed(),
        )
        .unwrap();
        let names: Vec<_> = (plan.ops.iter())
            .filter_map(|p| match &p.op {
                Op::AddForeignKey { key, .. } => Some(key.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, [Some(id("players_league_2_fkey"))]);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_unique_name_the_plan_frees_first_is_not_taken() {
        // `old` goes to `details2` with its UNIQUE, and a new `old` wants the old name
        let mut old = details(true);
        old.name = q("old");
        let have = models(vec![introspected(old.clone())]);
        let mut moved = details(true);
        moved.name = q("details2");
        let want = models(vec![moved, old]);
        let renames = Renames {
            tables: vec![(q("old"), q("details2"))],
            ..Renames::default()
        };
        let out = diff_of(&want, &have, &renames);
        // The UNIQUE of the new table (the rename asks about `details2_code_ukey`)
        let asked: Vec<Precheck> = (out.changes.iter())
            .filter(|c| matches!(c.op, Op::CreateTable(_)))
            .flat_map(|c| c.prechecks.clone())
            .filter(|p| matches!(p, Precheck::NameTaken { .. }))
            .collect();
        assert_eq!(asked.len(), 1, "{asked:?}");
        // The database has `old_code_ukey` now, and the rename frees it
        let found = names_found(&[(asked[0].clone(), &["old_code_ukey"])]);
        assert!(finalize::<PgDialect>(out, &found, &Decisions::default(), Vec::new()).is_ok());
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn a_name_another_table_holds_stays_taken_for_a_postgres_rename() {
        // `other` has a hand-made key named `players_league_fkey`, and the database returns
        // that name for the foreign key of the renamed table
        let mut other = plain("other", &[("id", Int, false), ("league", Int, true)]);
        other.foreign_keys.push(ForeignKey {
            name: Some(id("players_league_fkey")),
            ..ForeignKey::new(vec![id("league")], q("league"), vec![id("id")])
        });
        let have = models(vec![
            introspected(league()),
            introspected(player()),
            introspected(other.clone()),
        ]);
        let want = models(vec![league(), player_with("players", Int), other]);
        let asked = Precheck::NameTaken {
            schema: None,
            table: q("player"),
            names: KeyNames::Canyon(fk_names(&q("players"), &[id("league")])),
            foreign_key: true,
            columns: Vec::new(),
        };
        let found = names_found(&[(asked, &["players_league_fkey"])]);
        let taken = |plan: Plan| {
            (plan.ops.into_iter())
                .find_map(|p| match p.op {
                    Op::RenameTable { names_taken, .. } => Some(names_taken),
                    _ => None,
                })
                .unwrap()
        };
        let d = Decisions::default();
        // PostgreSQL: a foreign key's name is per table, so it's a name the rename can't
        // take (for example a CHECK of `player`)
        let out = diff_of(&want, &have, &table_renamed());
        let plan = finalize::<PgDialect>(out, &found, &d, Vec::new()).unwrap();
        assert_eq!(taken(plan), [id("players_league_fkey")]);
        // SQL Server: names are per schema, and the key of `other` already has it
        let out = diff_of(&want, &have, &table_renamed());
        let plan = finalize::<MsSql>(out, &found, &d, Vec::new()).unwrap();
        assert_eq!(taken(plan), Vec::<Ident>::new());
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn numbered_unique_names_follow_a_rename_and_skip_names_the_database_has() {
        // `details_code_2_ukey` (its first name was taken when it was added). `details`
        // becomes `ledger`, and the UNIQUE goes after the rename
        let have = models(vec![hand_unique(
            introspected(details(false)),
            "details_code_2_ukey",
            &["code"],
        )]);
        let mut ledger = details(false);
        ledger.name = q("ledger");
        let want = models(vec![ledger]);
        let renames = Renames {
            tables: vec![(q("details"), q("ledger"))],
            ..Renames::default()
        };
        let asked = Precheck::NameTaken {
            schema: None,
            table: q("details"),
            names: KeyNames::Canyon(uq_names(&q("ledger"), &[id("code")])),
            foreign_key: false,
            columns: Vec::new(),
        };
        let out = diff_of(&want, &have, &renames);
        let rename = (out.changes.iter())
            .find(|c| matches!(c.op, Op::RenameTable { .. }))
            .unwrap();
        assert_eq!(rename.prechecks, std::slice::from_ref(&asked));
        let d = Decisions::default();
        let plan = finalize::<PgDialect>(out, &PrecheckResults::default(), &d, Vec::new()).unwrap();
        assert!(
            lines(&plan)
                .contains(&"6 drop unique constraint ledger_code_ukey of ledger".to_owned()),
            "{:?}",
            lines(&plan)
        );
        // The database has `ledger_code_ukey` (an index Canyon can't see), so the next number
        let out = diff_of(&want, &have, &renames);
        let found = names_found(&[(asked, &["ledger_code_ukey", "details_code_2_ukey"])]);
        let plan = finalize::<PgDialect>(out, &found, &d, Vec::new()).unwrap();
        assert!(
            lines(&plan)
                .contains(&"6 drop unique constraint ledger_code_2_ukey of ledger".to_owned()),
            "{:?}",
            lines(&plan)
        );
        // Only the name the model doesn't know is kept for the rename
        let rename = (plan.ops.iter())
            .find(|p| matches!(p.op, Op::RenameTable { .. }))
            .unwrap();
        assert_eq!(
            rename.op,
            Op::RenameTable {
                from: q("details"),
                to: id("ledger"),
                names_taken: vec![id("ledger_code_ukey")],
            }
        );
        let sql = crate::dialect::fixtures::render::<PgDialect>(&rename.op, &have, "public");
        assert!(
            sql.contains(r#"RENAME CONSTRAINT "details_code_2_ukey" TO "ledger_code_2_ukey""#),
            "{sql}"
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_sql_server_rebuild_would_lose_a_unique_index_a_foreign_key_uses() {
        // `entries` points to `code`, which is unique through an index introspection can't see
        let keyed = |generated| {
            TableDef::builder("Details", "details")
                .column("id", Int, false)
                .primary_key(generated)
                .column("code", BigInt, false)
                .build()
                .unwrap()
        };
        let have = models(vec![introspected(keyed(None)), introspected(entries())]);
        let want = models(vec![keyed(Some(Generated::Identity))]);
        let err = run::<MsSql>(
            &want,
            &have,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::RebuildLosesKey {
                table: q("details"),
                columns: vec![id("code")],
                referenced_by: q("entries"),
            }]
        );
    }

    // --- Phases and order ---

    #[test]
    fn every_op_kind_lands_in_its_phase() {
        let t = q("t");
        let c = id("c");
        let col = plain("t", &[("c", Int, true)]).columns.remove(0);
        let table = plain("t", &[("c", Int, true)]);
        let pk = PrimaryKey {
            name: None,
            columns: vec![c.clone()],
            generated: None,
        };
        let fk = ForeignKey {
            name: None,
            columns: vec![c.clone()],
            ref_table: t.clone(),
            ref_columns: vec![c.clone()],
            extra: ForeignKeyExtra::default(),
        };
        let cases = [
            (Op::CreateSchema { schema: id("s") }, 0),
            (
                Op::DropForeignKey {
                    table: t.clone(),
                    name: c.clone(),
                },
                1,
            ),
            (
                Op::MoveTable {
                    from: t.clone(),
                    to_schema: None,
                },
                2,
            ),
            (
                Op::RenameTable {
                    from: t.clone(),
                    to: c.clone(),
                    names_taken: Vec::new(),
                },
                2,
            ),
            (
                Op::RenameColumn {
                    table: t.clone(),
                    from: c.clone(),
                    to: c.clone(),
                    names_taken: Vec::new(),
                },
                2,
            ),
            (Op::CreateTable(table.clone()), 3),
            (
                Op::AddColumn {
                    table: t.clone(),
                    column: col.clone(),
                },
                4,
            ),
            (
                Op::FillColumn {
                    table: t.clone(),
                    column: c.clone(),
                    value: Param::Int(1),
                },
                4,
            ),
            (
                Op::DropIdentity {
                    table: t.clone(),
                    column: c.clone(),
                },
                5,
            ),
            (
                Op::DropPrimaryKey {
                    table: t.clone(),
                    name: c.clone(),
                },
                6,
            ),
            (
                Op::AlterColumnType {
                    table: t.clone(),
                    column: col,
                },
                7,
            ),
            (
                Op::SetNotNull {
                    table: t.clone(),
                    column: c.clone(),
                },
                7,
            ),
            (
                Op::DropNotNull {
                    table: t.clone(),
                    column: c.clone(),
                },
                7,
            ),
            (
                Op::AddPrimaryKey {
                    table: t.clone(),
                    key: pk,
                },
                8,
            ),
            (
                Op::AddIdentity {
                    table: t.clone(),
                    column: c.clone(),
                },
                9,
            ),
            (
                Op::RebuildTable {
                    from: table.clone(),
                    to: table,
                    column_map: Vec::new(),
                },
                9,
            ),
            (
                Op::DropColumn {
                    table: t.clone(),
                    column: c.clone(),
                },
                10,
            ),
            (Op::AddForeignKey { table: t, key: fk }, 11),
        ];
        for (op, want) in cases {
            assert_eq!(phase(&op), want, "{}", op.describe());
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn same_phase_goes_by_table_then_diff_order() {
        let actual = models(vec![
            plain("b", &[("x", Int, true)]),
            plain("a", &[("x", Int, true)]),
        ]);
        let desired = models(vec![
            plain("b", &[("x", Int, true), ("z", Int, true), ("y", Int, true)]),
            plain("a", &[("x", Int, true), ("w", Int, true)]),
        ]);
        let plan = ok::<PgDialect>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "4 add column a.w (integer)",
                "4 add column b.z (integer)",
                "4 add column b.y (integer)",
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn chained_table_renames_keep_the_diff_order() {
        let actual = models(vec![
            plain("a", &[("from_a", Int, true)]),
            plain("b", &[("from_b", Int, true)]),
        ]);
        let desired = models(vec![
            plain("b", &[("from_a", Int, true)]),
            plain("c", &[("from_b", Int, true)]),
        ]);
        let renames = Renames {
            tables: vec![(q("a"), q("b")), (q("b"), q("c"))],
            ..Renames::default()
        };
        let out = diff_of(&desired, &actual, &renames);
        let plan = finalize::<PgDialect>(
            out,
            &PrecheckResults::default(),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            lines(&plan),
            ["2 rename table b to c", "2 rename table a to b"]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn moves_then_table_renames_then_column_renames() {
        let nick = |mut t: TableDef| {
            t.columns[1].name = id("nick");
            t
        };
        let previous = models(vec![league(), nick(player())]);
        let actual = models(vec![introspected(league()), introspected(nick(player()))]);
        let mut league_s = league();
        league_s.name = q("s.league");
        let mut gamer = player_with("gamer", Int);
        gamer.name = q("s.gamer");
        gamer.foreign_keys[0].ref_table = q("s.league");
        let desired = models(vec![league_s, gamer]);
        let decisions = Decisions::default();
        let prepared = crate::planning::prepare::<PgDialect>(
            &desired,
            &actual,
            &Previous::Snapshot(previous),
            &decisions,
            "public",
            &[],
        );
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        let plan = finalize::<PgDialect>(
            prepared.diff,
            &PrecheckResults::default(),
            &prepared.decisions,
            prepared.conflicts,
        )
        .unwrap_or_else(|c| panic!("{c:?}"));
        assert_eq!(
            lines(&plan),
            [
                "0 create schema s",
                "2 move table league to schema s",
                "2 move table player to schema s",
                "2 rename table s.player to gamer",
                "2 rename column s.gamer.nick to name",
            ]
        );
    }

    #[cfg(feature = "postgres")]
    fn planned(previous: SchemaModel, actual: SchemaModel, desired: SchemaModel) -> Vec<String> {
        let decisions = Decisions::default();
        let prepared = crate::planning::prepare::<PgDialect>(
            &desired,
            &actual,
            &Previous::Snapshot(previous),
            &decisions,
            "public",
            &[id("s")],
        );
        assert!(prepared.conflicts.is_empty(), "{:?}", prepared.conflicts);
        let plan = finalize::<PgDialect>(
            prepared.diff,
            &PrecheckResults::default(),
            &prepared.decisions,
            prepared.conflicts,
        )
        .unwrap_or_else(|c| panic!("{c:?}"));
        lines(&plan)
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_moved_table_keeps_its_self_reference() {
        let node = |schema: Option<&str>| {
            let mut b = TableDef::builder("Node", "node");
            if let Some(s) = schema {
                b = b.schema(s);
            }
            let target = if schema.is_some() { "s.node" } else { "node" };
            b.column("id", Int, false)
                .primary_key(None)
                .column("parent", Int, true)
                .foreign_key(target, "id")
                .build()
                .unwrap()
        };
        assert_eq!(
            planned(
                models(vec![node(None)]),
                models(vec![introspected(node(None))]),
                models(vec![node(Some("s"))]),
            ),
            ["2 move table node to schema s"]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_table_moves_back_to_the_default_schema() {
        let mut league_s = league();
        league_s.name = q("s.league");
        let mut player_s = player();
        player_s.foreign_keys[0].ref_table = q("s.league");
        assert_eq!(
            planned(
                models(vec![league_s.clone(), player_s.clone()]),
                models(vec![introspected(league_s), introspected(player_s)]),
                models(vec![league(), player()]),
            ),
            ["2 move table s.league to the default schema"]
        );
    }

    // --- Risks, prechecks and decisions ---

    fn with_region(nullable: bool) -> SchemaModel {
        let mut l = league();
        l.columns.push(
            plain("x", &[("region", Text { max_len: Some(20) }, nullable)])
                .columns
                .remove(0),
        );
        models(vec![l])
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn not_null_column_on_a_table_with_rows_needs_a_value() {
        let actual = models(vec![introspected(league())]);
        let rows = results(&[(Precheck::TableHasRows(q("league")), 1)]);
        let err = run::<PgDialect>(&with_region(false), &actual, &rows, &Decisions::default())
            .unwrap_err();
        assert_eq!(
            err,
            [Conflict::NotNullOnTableWithRows {
                table: q("league"),
                column: id("region")
            }]
        );

        let d = with_fill("league", "region", Param::Text("eu".into()));
        let plan = run::<PgDialect>(&with_region(false), &actual, &rows, &d).unwrap();
        assert_eq!(
            lines(&plan),
            [
                "4 add column league.region (text(20))",
                "4 fill empty values of league.region",
                "7 make league.region NOT NULL",
            ]
        );
        assert!(matches!(&plan.ops[0].op, Op::AddColumn { column, .. } if column.nullable));

        // No rows, so the column is added NOT NULL as it is
        let plan = ok::<PgDialect>(&with_region(false), &actual);
        assert!(
            matches!(&plan.ops[..], [p] if matches!(&p.op, Op::AddColumn { column, .. } if !column.nullable))
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn nulls_block_not_null_unless_filled() {
        let actual = models(vec![introspected(
            with_region(true).tables.into_values().next().unwrap(),
        )]);
        let nulls = results(&[(
            Precheck::HasNulls {
                table: q("league"),
                column: id("region"),
            },
            1,
        )]);
        let err = run::<PgDialect>(&with_region(false), &actual, &nulls, &Decisions::default())
            .unwrap_err();
        assert_eq!(
            err,
            [Conflict::NullsBlockNotNull {
                table: q("league"),
                column: id("region")
            }]
        );
        let d = with_fill("league", "region", Param::Text("eu".into()));
        let plan = run::<PgDialect>(&with_region(false), &actual, &nulls, &d).unwrap();
        assert_eq!(
            lines(&plan),
            [
                "4 fill empty values of league.region",
                "7 make league.region NOT NULL"
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn destructive_ops_need_a_decision() {
        let mut have = introspected(league());
        have.columns
            .push(plain("x", &[("old", Int, true)]).columns.remove(0));
        let actual = models(vec![have]);
        let desired = models(vec![league()]);
        let drop = Op::DropColumn {
            table: q("league"),
            column: id("old"),
        };
        let err = run::<PgDialect>(
            &desired,
            &actual,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert_eq!(err, [Conflict::Destructive { op: drop }]);
        let plan = run::<PgDialect>(
            &desired,
            &actual,
            &PrecheckResults::default(),
            &Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS),
        )
        .unwrap();
        assert_eq!(lines(&plan), ["10 drop column league.old"]);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn failed_prechecks_name_the_columns_after_the_renames() {
        // Narrowing, text shortening and a new key on a renamed table
        let mut have = introspected(plain(
            "league",
            &[
                ("pts", Int, false),
                ("slug", Text { max_len: Some(100) }, false),
            ],
        ));
        have.primary_key = None;
        let actual = models(vec![have]);
        let desired = models(vec![
            TableDef::builder("L", "ligue")
                .column("points", SmallInt, false)
                .column("slug", Text { max_len: Some(10) }, false)
                .primary_key(None)
                .build()
                .unwrap(),
        ]);
        let renames = Renames {
            tables: vec![(q("league"), q("ligue"))],
            columns: vec![(q("ligue"), id("pts"), id("points"))],
            ..Renames::default()
        };
        let d = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        // A real snapshot, so the shorter text is what the code asks for
        let out = diff(
            &desired,
            &actual,
            &Previous::Snapshot(actual.clone()),
            &renames,
            &d,
        );
        let found = results(&[
            (
                Precheck::OutOfRange {
                    table: q("league"),
                    column: id("pts"),
                    min: i16::MIN.into(),
                    max: i16::MAX.into(),
                },
                1,
            ),
            (
                Precheck::LongerThan {
                    table: q("league"),
                    column: id("slug"),
                    max_len: 10,
                },
                1,
            ),
            (
                Precheck::Duplicates {
                    table: q("league"),
                    columns: vec![id("slug")],
                },
                1,
            ),
        ]);
        let err = finalize::<PgDialect>(out, &found, &d, Vec::new()).unwrap_err();
        assert_eq!(
            err,
            [
                Conflict::ValuesOutOfRange {
                    table: q("ligue"),
                    column: id("points"),
                    to: SmallInt
                },
                Conflict::ValuesTooLong {
                    table: q("ligue"),
                    column: id("slug"),
                    max_len: 10
                },
                Conflict::DuplicateKeyValues {
                    table: q("ligue"),
                    columns: vec![id("slug")]
                },
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn fill_value_key_comes_from_the_op_after_the_rename() {
        let actual = models(vec![introspected(league())]);
        let mut ligue = with_region(false).tables.into_values().next().unwrap();
        ligue.name = q("ligue");
        let desired = models(vec![ligue]);
        let renames = Renames {
            tables: vec![(q("league"), q("ligue"))],
            ..Renames::default()
        };
        let rows = results(&[(Precheck::TableHasRows(q("league")), 1)]);

        let err = finalize::<PgDialect>(
            diff_of(&desired, &actual, &renames),
            &rows,
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::NotNullOnTableWithRows {
                table: q("ligue"),
                column: id("region")
            }]
        );

        let d = with_fill("ligue", "region", Param::Text("eu".into()));
        let plan =
            finalize::<PgDialect>(diff_of(&desired, &actual, &renames), &rows, &d, Vec::new())
                .unwrap();
        assert_eq!(
            lines(&plan),
            [
                "2 rename table league to ligue",
                "4 add column ligue.region (text(20))",
                "4 fill empty values of ligue.region",
                "7 make ligue.region NOT NULL",
            ]
        );
    }

    fn team() -> TableDef {
        TableDef::builder("Team", "team")
            .column("id", Int, false)
            .primary_key(None)
            .build()
            .unwrap()
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn orphans_found_on_an_existing_column_block_the_foreign_key() {
        let with_team = |t: TableDef| TableDef {
            columns: [t.columns.clone(), vec![col_team()]].concat(),
            ..t
        };
        fn col_team() -> ColumnDef {
            plain("x", &[("team", Int, true)]).columns.remove(0)
        }
        let have = models(vec![
            introspected(with_team(league())),
            introspected(team()),
        ]);
        let mut want = with_team(league());
        want.foreign_keys = vec![ForeignKey {
            name: None,
            columns: vec![id("team")],
            ref_table: q("team"),
            ref_columns: vec![id("id")],
            extra: ForeignKeyExtra::default(),
        }];
        let desired = models(vec![want, team()]);
        let out = diff_of(&desired, &have, &Renames::default());
        let asked: Vec<Precheck> = (out.changes.iter())
            .flat_map(|c| c.prechecks.iter().cloned())
            .filter(|p| matches!(p, Precheck::Orphans { .. }))
            .collect();
        assert_eq!(asked.len(), 1, "{asked:?}");
        let found = results(&[(asked[0].clone(), 3)]);
        let err =
            finalize::<PgDialect>(out, &found, &Decisions::default(), Vec::new()).unwrap_err();
        assert_eq!(
            err,
            [Conflict::OrphanRows {
                table: q("league"),
                columns: vec![id("team")],
                target: q("team"),
            }]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_fill_value_for_a_new_foreign_key_must_exist_in_the_target() {
        // `league` has rows, the new NOT NULL `team` gets 7 on every row, and the table `team` exists
        let mut want = league();
        want.columns
            .push(plain("x", &[("team", Int, false)]).columns.remove(0));
        want.foreign_keys = vec![ForeignKey {
            name: None,
            columns: vec![id("team")],
            ref_table: q("team"),
            ref_columns: vec![id("id")],
            extra: ForeignKeyExtra::default(),
        }];
        let desired = models(vec![want, team()]);
        let actual = models(vec![introspected(league()), introspected(team())]);
        let mut decisions = Decisions::default();
        decisions
            .fill_values
            .insert((q("league"), id("team")), Param::Int(7));
        let out = diff(
            &desired,
            &actual,
            &Previous::Synthesized(actual.clone()),
            &Renames::default(),
            &decisions,
        );
        let missing = Precheck::FilledOrphans {
            table: q("league"),
            target: q("team"),
            columns: vec![(KeyValue::Fill(Param::Int(7)), id("id"))],
        };
        let add = (out.changes.iter())
            .find(|c| matches!(c.op, Op::AddForeignKey { .. }))
            .unwrap();
        let name = Precheck::NameTaken {
            schema: None,
            table: q("league"),
            names: KeyNames::Canyon(fk_names(&q("league"), &[id("team")])),
            foreign_key: true,
            columns: vec![id("team")],
        };
        assert_eq!(add.prechecks, [missing.clone(), name]);

        let rows = (Precheck::TableHasRows(q("league")), 1);
        let err = run::<PgDialect>(
            &desired,
            &actual,
            &results(&[rows.clone(), (missing.clone(), 1)]),
            &decisions,
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::OrphanRows {
                table: q("league"),
                columns: vec![id("team")],
                target: q("team"),
            }]
        );

        // The target has 7: the column is added nullable, filled, made NOT NULL, then the key
        let plan = run::<PgDialect>(&desired, &actual, &results(&[rows]), &decisions).unwrap();
        let kinds: Vec<&str> = plan.ops.iter().map(|p| p.op.kind()).collect();
        assert_eq!(
            kinds,
            ["AddColumn", "FillColumn", "SetNotNull", "AddForeignKey"]
        );

        // No value yet, or one of another type: nothing to check, the plan stops anyway
        for decisions in [Decisions::default(), {
            let mut d = Decisions::default();
            d.fill_values
                .insert((q("league"), id("team")), Param::Text("7".into()));
            d
        }] {
            let out = diff(
                &desired,
                &actual,
                &Previous::Synthesized(actual.clone()),
                &Renames::default(),
                &decisions,
            );
            assert!((out.changes.iter()).all(|c| {
                !c.prechecks
                    .iter()
                    .any(|p| matches!(p, Precheck::FilledOrphans { .. }))
            }));
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn nulls_filled_under_a_new_foreign_key_must_find_the_value() {
        // `league.team` exists, is nullable and has NULLs. It becomes NOT NULL with 7 in
        // the NULLs, and gets a key to the table `team` that exists
        let team_col = |nullable| plain("x", &[("team", Int, nullable)]).columns.remove(0);
        let mut have = introspected(league());
        have.columns.push(team_col(true));
        let mut want = league();
        want.columns.push(team_col(false));
        want.foreign_keys = vec![ForeignKey {
            name: None,
            columns: vec![id("team")],
            ref_table: q("team"),
            ref_columns: vec![id("id")],
            extra: ForeignKeyExtra::default(),
        }];
        let desired = models(vec![want, team()]);
        let actual = models(vec![have, introspected(team())]);
        let mut decisions = Decisions::default();
        decisions
            .fill_values
            .insert((q("league"), id("team")), Param::Int(7));
        let out = diff(
            &desired,
            &actual,
            &Previous::Synthesized(actual.clone()),
            &Renames::default(),
            &decisions,
        );
        let missing = Precheck::FilledOrphans {
            table: q("league"),
            target: q("team"),
            columns: vec![(KeyValue::ColumnOrFill(id("team"), Param::Int(7)), id("id"))],
        };
        let add = (out.changes.iter())
            .find(|c| matches!(c.op, Op::AddForeignKey { .. }))
            .unwrap();
        let name = Precheck::NameTaken {
            schema: None,
            table: q("league"),
            names: KeyNames::Canyon(fk_names(&q("league"), &[id("team")])),
            foreign_key: true,
            columns: vec![id("team")],
        };
        assert_eq!(add.prechecks, [missing.clone(), name]);

        let nulls = (
            Precheck::HasNulls {
                table: q("league"),
                column: id("team"),
            },
            1,
        );
        let err = run::<PgDialect>(
            &desired,
            &actual,
            &results(&[nulls.clone(), (missing, 1)]),
            &decisions,
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::OrphanRows {
                table: q("league"),
                columns: vec![id("team")],
                target: q("team"),
            }]
        );
        let plan = run::<PgDialect>(&desired, &actual, &results(&[nulls]), &decisions).unwrap();
        let kinds: Vec<&str> = plan.ops.iter().map(|p| p.op.kind()).collect();
        assert_eq!(kinds, ["FillColumn", "SetNotNull", "AddForeignKey"]);

        // Without a value we don't ask about the NULL rows (the plan stops on them anyway)
        let out = diff(
            &desired,
            &actual,
            &Previous::Synthesized(actual.clone()),
            &Renames::default(),
            &Decisions::default(),
        );
        let add = (out.changes.iter())
            .find(|c| matches!(c.op, Op::AddForeignKey { .. }))
            .unwrap();
        assert!(matches!(
            add.prechecks[..],
            [Precheck::Orphans { .. }, Precheck::NameTaken { .. }]
        ));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn rows_found_for_a_foreign_key_are_orphans() {
        // An existing column and a new target table: `NonNull`
        let mut have = introspected(league());
        have.columns
            .push(plain("x", &[("team", Int, true)]).columns.remove(0));
        let mut want = league();
        want.columns
            .push(plain("x", &[("team", Int, true)]).columns.remove(0));
        want = TableDef {
            foreign_keys: vec![ForeignKey {
                name: None,
                columns: vec![id("team")],
                ref_table: q("team"),
                ref_columns: vec![id("id")],
                extra: ForeignKeyExtra::default(),
            }],
            ..want
        };
        let desired = models(vec![want.clone(), team()]);
        let found = results(&[(
            Precheck::NonNull {
                table: q("league"),
                columns: vec![id("team")],
            },
            1,
        )]);
        let err = run::<PgDialect>(&desired, &models(vec![have]), &found, &Decisions::default())
            .unwrap_err();
        let orphans = Conflict::OrphanRows {
            table: q("league"),
            columns: vec![id("team")],
            target: q("team"),
        };
        assert_eq!(err, std::slice::from_ref(&orphans));

        // New NOT NULL column, new target table: `TableHasRows` answers both the NOT NULL
        // question and the orphan question
        want.columns.last_mut().unwrap().nullable = false;
        let desired = models(vec![want, team()]);
        let found = results(&[(Precheck::TableHasRows(q("league")), 1)]);
        let err = run::<PgDialect>(
            &desired,
            &models(vec![introspected(league())]),
            &found,
            &Decisions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [
                Conflict::NotNullOnTableWithRows {
                    table: q("league"),
                    column: id("team")
                },
                orphans
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn checked_change_without_prechecks_has_nothing_to_ask() {
        let actual = models(vec![plain("t", &[("a", Int, true)])]);
        let out = DiffOutput {
            changes: vec![Change {
                op: Op::DropNotNull {
                    table: q("t"),
                    column: id("a"),
                },
                risk: Risk::Checked,
                prechecks: Vec::new(),
            }],
            after_renames: actual.clone(),
            actual,
            ..DiffOutput::default()
        };
        let plan = finalize::<PgDialect>(
            out,
            &PrecheckResults::default(),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(lines(&plan), ["7 make t.a nullable"]);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_constant_fill_in_a_new_primary_key_repeats_from_two_rows() {
        let actual = models(vec![plain("t", &[("b", Int, false)])]);
        let desired = models(vec![
            TableDef::builder("T", "t")
                .column("b", Int, false)
                .column("id", Int, false)
                .primary_key(None)
                .build()
                .unwrap(),
        ]);
        let fill = with_fill("t", "id", Param::Int(1));
        let rows = |n| {
            results(&[
                (Precheck::TableHasRows(q("t")), 1),
                (Precheck::RowCount(q("t")), n),
            ])
        };
        let err = run::<PgDialect>(&desired, &actual, &rows(2), &fill).unwrap_err();
        assert_eq!(
            err,
            [Conflict::DuplicateKeyValues {
                table: q("t"),
                columns: vec![id("id")]
            }]
        );
        // One row can't repeat a value
        let plan = run::<PgDialect>(&desired, &actual, &rows(1), &fill).unwrap();
        assert_eq!(
            lines(&plan),
            [
                "4 add column t.id (integer)",
                "4 fill empty values of t.id",
                "7 make t.id NOT NULL",
                "8 add primary key to t (id)"
            ]
        );
        // An empty table needs no value at all
        let plan = ok::<PgDialect>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            ["4 add column t.id (integer)", "8 add primary key to t (id)"]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn fill_value_must_match_the_column_type() {
        let actual = models(vec![introspected(league())]);
        let rows = results(&[(Precheck::TableHasRows(q("league")), 1)]);
        let wrong = with_fill("league", "region", Param::BigInt(1));
        let err = run::<PgDialect>(&with_region(false), &actual, &rows, &wrong).unwrap_err();
        let expected = Logical::Known(Text { max_len: Some(20) });
        assert_eq!(
            err,
            [Conflict::FillValueType {
                table: q("league"),
                column: id("region"),
                expected: expected.clone()
            }]
        );
        let long = with_fill("league", "region", Param::Text("x".repeat(21)));
        let err = run::<PgDialect>(&with_region(false), &actual, &rows, &long).unwrap_err();
        assert_eq!(
            err,
            [Conflict::FillValueType {
                table: q("league"),
                column: id("region"),
                expected
            }]
        );

        // Integers by width, also on SetNotNull
        let mut have = introspected(league());
        have.columns
            .push(plain("x", &[("rank", SmallInt, true)]).columns.remove(0));
        let mut want = league();
        want.columns
            .push(plain("x", &[("rank", SmallInt, false)]).columns.remove(0));
        let nulls = results(&[(
            Precheck::HasNulls {
                table: q("league"),
                column: id("rank"),
            },
            1,
        )]);
        let (desired, actual) = (models(vec![want]), models(vec![have]));
        let err = run::<PgDialect>(
            &desired,
            &actual,
            &nulls,
            &with_fill("league", "rank", Param::Int(0)),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::FillValueType {
                table: q("league"),
                column: id("rank"),
                expected: Logical::Known(SmallInt)
            }]
        );
        assert!(
            run::<PgDialect>(
                &desired,
                &actual,
                &nulls,
                &with_fill("league", "rank", Param::SmallInt(0))
            )
            .is_ok()
        );
    }

    /// `league` with `region` as the database has it (nullable, `native`) and as the model
    /// wants it (NOT NULL text).
    fn other_region(native: NativeType) -> (SchemaModel, SchemaModel) {
        let mut have = introspected(league());
        let mut region = plain("x", &[("region", Int, true)]).columns.remove(0);
        region.ty = Logical::Other(native);
        have.columns.push(region);
        let desired = with_region(false);
        (desired, models(vec![have]))
    }
    fn region_nulls() -> PrecheckResults {
        results(&[(
            Precheck::HasNulls {
                table: q("league"),
                column: id("region"),
            },
            1,
        )])
    }
    fn fill_and_allow(value: Param) -> Decisions {
        let mut d = with_fill("league", "region", value);
        d.allow_destructive = true;
        d
    }

    #[cfg(all(feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_character_column_canyon_doesnt_map_takes_a_text_fill() {
        let varchar = NativeType::new("varchar", Some(Length::Chars(20)), None, "varchar(20)");
        let (desired, actual) = other_region(varchar.clone());
        let nulls = region_nulls();
        let plan = run::<MsSql>(
            &desired,
            &actual,
            &nulls,
            &fill_and_allow(Param::Text("eu".into())),
        )
        .unwrap();
        assert_eq!(
            lines(&plan),
            [
                "4 fill empty values of league.region",
                "7 change type of league.region to text(20)",
                "7 make league.region NOT NULL",
            ]
        );
        let expected = Logical::Other(varchar);
        for wrong in [Param::Int(1), Param::Text("x".repeat(21))] {
            let err = run::<MsSql>(&desired, &actual, &nulls, &fill_and_allow(wrong)).unwrap_err();
            assert_eq!(
                err,
                [Conflict::FillValueType {
                    table: q("league"),
                    column: id("region"),
                    expected: expected.clone(),
                }]
            );
        }
        // MySQL's `text` has no length
        let (desired, actual) = other_region(NativeType::named("text", "text"));
        let d = fill_and_allow(Param::Text("x".repeat(500)));
        assert!(run::<MySql>(&desired, &actual, &nulls, &d).is_ok());
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_column_no_value_binds_to_is_filled_by_hand() {
        let datetime = NativeType::named("datetime", "datetime");
        let (desired, actual) = other_region(datetime.clone());
        let by_hand = [Conflict::FillByHand {
            table: q("league"),
            column: id("region"),
            column_type: Logical::Other(datetime),
        }];
        let allowed = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        for d in [allowed, fill_and_allow(Param::Text("eu".into()))] {
            let err = run::<MsSql>(&desired, &actual, &region_nulls(), &d).unwrap_err();
            assert_eq!(err, by_hand);
        }
    }

    /// `t (a int, region text(20) nullable)` to `t` keyed on `columns`.
    fn keyed_on(columns: &[&str]) -> (SchemaModel, SchemaModel) {
        let cols = [
            ("a", Int, false),
            ("region", Text { max_len: Some(20) }, true),
        ];
        let actual = models(vec![plain("t", &cols)]);
        let mut want = plain("t", &cols);
        want.entity = Some("T".into());
        want.columns[1].nullable = false;
        want.primary_key = Some(PrimaryKey {
            name: None,
            columns: columns.iter().map(|c| id(c)).collect(),
            generated: None,
        });
        (models(vec![want]), actual)
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_fill_over_the_nulls_of_a_new_key_column_repeats_from_two_rows() {
        let nulls = |n| {
            results(&[
                (
                    Precheck::HasNulls {
                        table: q("t"),
                        column: id("region"),
                    },
                    1,
                ),
                (Precheck::RowCount(q("t")), n),
            ])
        };
        let fill = with_fill("t", "region", Param::Text("eu".into()));
        // Alone, and next to a column that was already there
        for columns in [&["region"][..], &["a", "region"]] {
            let (desired, actual) = keyed_on(columns);
            let err = run::<PgDialect>(&desired, &actual, &nulls(2), &fill).unwrap_err();
            assert_eq!(
                err,
                [Conflict::DuplicateKeyValues {
                    table: q("t"),
                    columns: columns.iter().map(|c| id(c)).collect(),
                }]
            );
            assert!(run::<PgDialect>(&desired, &actual, &nulls(1), &fill).is_ok());
        }
        // No NULLs, so nothing is filled and the precheck decides
        let (desired, actual) = keyed_on(&["a", "region"]);
        assert!(run::<PgDialect>(&desired, &actual, &PrecheckResults::default(), &fill).is_ok());
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_new_filled_column_next_to_an_existing_one_in_a_new_key_repeats_from_two_rows() {
        let actual = models(vec![plain("t", &[("a", Int, false)])]);
        let desired = models(vec![
            TableDef::builder("T", "t")
                .column("a", Int, false)
                .column("b", Int, false)
                .build()
                .map(|mut t| {
                    t.primary_key = Some(PrimaryKey {
                        name: None,
                        columns: vec![id("a"), id("b")],
                        generated: None,
                    });
                    t
                })
                .unwrap(),
        ]);
        let fill = with_fill("t", "b", Param::Int(1));
        let rows = |n| {
            results(&[
                (Precheck::TableHasRows(q("t")), 1),
                (Precheck::RowCount(q("t")), n),
            ])
        };
        let err = run::<PgDialect>(&desired, &actual, &rows(2), &fill).unwrap_err();
        assert_eq!(
            err,
            [Conflict::DuplicateKeyValues {
                table: q("t"),
                columns: vec![id("a"), id("b")],
            }]
        );
        let plan = run::<PgDialect>(&desired, &actual, &rows(1), &fill).unwrap();
        assert_eq!(
            lines(&plan),
            [
                "4 add column t.b (integer)",
                "4 fill empty values of t.b",
                "7 make t.b NOT NULL",
                "8 add primary key to t (a, b)"
            ]
        );
        // The existing column still has to be unique
        let mut dup = rows(1);
        dup.counts.insert(
            Precheck::Duplicates {
                table: q("t"),
                columns: vec![id("a")],
            },
            1,
        );
        assert!(run::<PgDialect>(&desired, &actual, &dup, &fill).is_err());
    }

    #[test]
    fn a_new_key_over_filled_or_nullable_columns_counts_the_rows() {
        let actual = models(vec![plain("t", &[("a", Int, false)])]);
        let keyed = |columns: &[&str], extra: Option<&str>| {
            let mut b = TableDef::builder("T", "t").column("a", Int, false);
            if let Some(c) = extra {
                b = b.column(c, Int, false);
            }
            let mut t = b.build().unwrap();
            t.primary_key = Some(PrimaryKey {
                name: None,
                columns: columns.iter().map(|c| id(c)).collect(),
                generated: None,
            });
            models(vec![t])
        };
        let key_prechecks = |desired: &SchemaModel| {
            diff_of(desired, &actual, &Renames::default())
                .changes
                .into_iter()
                .find(|c| matches!(c.op, Op::AddPrimaryKey { .. }))
                .unwrap()
                .prechecks
        };
        assert_eq!(
            key_prechecks(&keyed(&["a", "b"], Some("b"))),
            [
                Precheck::Duplicates {
                    table: q("t"),
                    columns: vec![id("a")],
                },
                Precheck::RowCount(q("t")),
            ]
        );
        // Nothing can be filled, so no count
        assert_eq!(
            key_prechecks(&keyed(&["a"], None)),
            [Precheck::Duplicates {
                table: q("t"),
                columns: vec![id("a")],
            }]
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_rebuild_after_a_type_change_drops_the_text_collation() {
        let mut have = introspected(league_with(Int, None));
        let mut code = plain("x", &[("code", Text { max_len: Some(10) }, true)])
            .columns
            .remove(0);
        code.extra.collation = Some(CatalogSql::new("Latin1_General_CI_AS"));
        have.columns.push(code);
        let mut want = league();
        want.columns
            .push(plain("x", &[("code", Int, true)]).columns.remove(0));
        let d = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        let plan = run::<MsSql>(
            &models(vec![want]),
            &models(vec![have]),
            &PrecheckResults::default(),
            &d,
        )
        .unwrap();
        let [(_, to)] = rebuilds(&plan)[..] else {
            panic!("{:?}", lines(&plan))
        };
        let code = to.column("code").unwrap();
        assert_eq!(code.ty, Logical::Known(Int));
        assert_eq!(code.extra.collation, None);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn conflicts_passed_in_come_back_with_the_planner_ones() {
        let mut have = introspected(league());
        have.columns
            .push(plain("x", &[("old", Int, true)]).columns.remove(0));
        let mut out = diff_of(
            &models(vec![league()]),
            &models(vec![have]),
            &Renames::default(),
        );
        let cycle = Conflict::RenameCycle {
            tables: vec![q("a"), q("b")],
        };
        out.conflicts.push(cycle.clone());
        let passed = Conflict::Internal("from validate".into());
        let err = finalize::<PgDialect>(
            out,
            &PrecheckResults::default(),
            &Decisions::default(),
            vec![passed.clone(), cycle.clone()],
        )
        .unwrap_err();
        assert_eq!(
            err,
            [
                passed,
                cycle,
                Conflict::Destructive {
                    op: Op::DropColumn {
                        table: q("league"),
                        column: id("old")
                    }
                },
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn an_op_the_model_cant_apply_is_reported_not_planned() {
        let actual = models(vec![plain("t", &[("a", Int, true)])]);
        let out = DiffOutput {
            changes: vec![Change {
                op: Op::DropNotNull {
                    table: q("missing"),
                    column: id("a"),
                },
                risk: Risk::Safe,
                prechecks: Vec::new(),
            }],
            after_renames: actual.clone(),
            actual,
            ..DiffOutput::default()
        };
        let err = finalize::<PgDialect>(
            out,
            &PrecheckResults::default(),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(&err[..], [Conflict::Internal(_)]), "{err:?}");
    }

    // --- Keys around type changes ---

    fn widened() -> (SchemaModel, SchemaModel) {
        (
            models(vec![
                league_with(BigInt, Some(Generated::Identity)),
                player_with("player", BigInt),
            ]),
            models(vec![introspected(league()), introspected(player())]),
        )
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn key_column_type_change_drops_and_adds_the_keys_around_it() {
        let (desired, actual) = widened();
        let plan = ok::<MsSql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "6 drop primary key of league",
                "7 change type of league.id to bigint",
                "7 change type of player.league to bigint",
                "8 add primary key to league (id)",
                "11 add foreign key player (league) to league",
            ]
        );
        let add_pk = plan.ops.iter().find_map(|p| match &p.op {
            Op::AddPrimaryKey { key, .. } => Some(key),
            _ => None,
        });
        assert_eq!(add_pk.unwrap().generated, Some(Generated::Identity));
        assert!(matches!(&plan.ops[5].op, Op::AddForeignKey { key, .. } if key.name.is_none()));

        let plan = ok::<PgDialect>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "7 change type of league.id to bigint",
                "7 change type of player.league to bigint",
                "11 add foreign key player (league) to league",
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn readded_foreign_key_keeps_a_hand_given_name() {
        let (desired, mut actual) = widened();
        let p = actual.tables.get_mut(&q("player")).unwrap();
        p.foreign_keys[0].name = Some(id("fk_by_hand"));
        let plan = ok::<PgDialect>(&desired, &actual);
        assert_eq!(
            plan.ops[0].op,
            Op::DropForeignKey {
                table: q("player"),
                name: id("fk_by_hand")
            }
        );
        assert!(
            matches!(&plan.ops.last().unwrap().op, Op::AddForeignKey { key, .. } if key.name == Some(id("fk_by_hand")))
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn foreign_keys_to_a_dropped_primary_key_are_dropped_and_added_back() {
        let key = |a: &str, b: &str| PrimaryKey {
            name: None,
            columns: vec![id(a), id(b)],
            generated: None,
        };
        let mut want_l = plain("league", &[("a", Int, false), ("b", Int, false)]);
        want_l.primary_key = Some(key("b", "a"));
        let mut have_l = want_l.clone();
        have_l.primary_key = Some(key("a", "b"));
        let mut p = plain("player", &[("la", Int, true), ("lb", Int, true)]);
        p.foreign_keys.push(ForeignKey {
            name: None,
            columns: vec![id("la"), id("lb")],
            ref_table: q("league"),
            ref_columns: vec![id("a"), id("b")],
            extra: ForeignKeyExtra::default(),
        });
        let desired = models(vec![want_l, p.clone()]);
        let actual = models(vec![introspected(have_l), introspected(p)]);
        let plan = ok::<PgDialect>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_la_lb_fkey of player",
                "6 drop primary key of league",
                "8 add primary key to league (b, a)",
                "11 add foreign key player (la, lb) to league",
            ]
        );
    }

    // --- SQL Server rebuilds ---

    fn identity_added() -> (SchemaModel, SchemaModel) {
        (
            models(vec![league(), player()]),
            models(vec![
                introspected(league_with(Int, None)),
                introspected(player()),
            ]),
        )
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn mysql_stops_before_an_identity_renumbers_a_zero() {
        let (desired, actual) = identity_added();
        let zero = results(&[(
            Precheck::ZeroInKey {
                table: q("league"),
                column: id("id"),
            },
            1,
        )]);
        let d = Decisions::default();
        assert_eq!(
            run::<MySql>(&desired, &actual, &zero, &d).unwrap_err(),
            [Conflict::ZeroInIdentity {
                table: q("league"),
                column: id("id"),
            }]
        );
        // The others keep a 0
        assert!(run::<PgDialect>(&desired, &actual, &zero, &d).is_ok());
        assert!(run::<MsSql>(&desired, &actual, &zero, &d).is_ok());
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn sql_server_rebuilds_a_table_to_add_an_identity() {
        let (desired, actual) = identity_added();
        let plan = ok::<MsSql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "9 rebuild table league",
                "11 add foreign key player (league) to league",
            ]
        );
        let [(from, to)] = rebuilds(&plan)[..] else {
            panic!()
        };
        assert_eq!(from.primary_key.as_ref().unwrap().generated, None);
        assert_eq!(
            to.primary_key.as_ref().unwrap().generated,
            Some(Generated::Identity)
        );

        let big = results(&[(Precheck::RowEstimate(q("league")), 2_500_000)]);
        let err = run::<MsSql>(&desired, &actual, &big, &Decisions::default()).unwrap_err();
        assert_eq!(
            err,
            [Conflict::LargeRebuild {
                table: q("league"),
                estimated_rows: 2_500_000
            }]
        );
        let mut d = Decisions::default();
        d.confirmed.insert(ConfirmKey::rebuild(&q("league")));
        assert!(run::<MsSql>(&desired, &actual, &big, &d).is_ok());
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn a_rebuild_stops_on_masked_columns_the_login_cant_read() {
        let (desired, actual) = identity_added();
        let found = |names: &[&str]| names_found(&[(Precheck::MaskedColumns(q("league")), names)]);
        let d = Decisions::default();
        // Only the columns the login can't read are named
        assert_eq!(
            run::<MsSql>(&desired, &actual, &found(&["-name", "+code"]), &d).unwrap_err(),
            [Conflict::RebuildCopiesMasks {
                table: q("league"),
                columns: vec![id("name")],
            }]
        );
        // The login can read them, so the rebuild goes on and warns that the masks go away
        let plan = run::<MsSql>(&desired, &actual, &found(&["+name"]), &d).unwrap();
        assert!(
            plan.warnings.contains(&Warning::RebuildDropsMasks {
                table: q("league"),
                columns: vec![id("name")],
            }),
            "{:?}",
            plan.warnings
        );
        // No masks
        let plan = run::<MsSql>(&desired, &actual, &found(&[]), &d).unwrap();
        assert!(
            !(plan.warnings.iter()).any(|w| matches!(w, Warning::RebuildDropsMasks { .. })),
            "{:?}",
            plan.warnings
        );
        // No rebuild, so no question
        let prepared = prepare::<PgDialect>(
            &desired,
            &actual,
            &Previous::Synthesized(actual.clone()),
            &Decisions::default(),
            "public",
            &[],
        );
        assert!(
            !(prepared.prechecks.iter()).any(|p| matches!(p, Precheck::MaskedColumns(_))),
            "{:?}",
            prepared.prechecks
        );
        let prepared = prepare::<MsSql>(
            &desired,
            &actual,
            &Previous::Synthesized(actual.clone()),
            &Decisions::default(),
            "dbo",
            &[],
        );
        assert!(
            prepared
                .prechecks
                .contains(&Precheck::MaskedColumns(q("league")))
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn postgres_adds_the_identity_in_place() {
        let (desired, actual) = identity_added();
        let big = results(&[(Precheck::RowEstimate(q("league")), 2_500_000)]);
        let plan = run::<PgDialect>(&desired, &actual, &big, &Decisions::default()).unwrap();
        assert_eq!(lines(&plan), ["9 make league.id generated by the database"]);
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn rebuild_drops_and_adds_back_the_tables_own_foreign_keys() {
        let desired = models(vec![league(), player()]);
        let mut have = introspected(player());
        have.primary_key.as_mut().unwrap().generated = None;
        let actual = models(vec![introspected(league()), have]);
        let plan = ok::<MsSql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "9 rebuild table player",
                "11 add foreign key player (league) to league",
            ]
        );
        let [(from, to)] = rebuilds(&plan)[..] else {
            panic!()
        };
        assert!(from.foreign_keys.is_empty() && to.foreign_keys.is_empty());
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn moving_the_identity_to_another_column_is_one_rebuild() {
        let desired = models(vec![
            TableDef::builder("T", "t")
                .column("id", Int, false)
                .column("b", Int, false)
                .primary_key(Some(Generated::Identity))
                .build()
                .unwrap(),
        ]);
        let actual = models(vec![introspected(
            TableDef::builder("T", "t")
                .column("id", Int, false)
                .primary_key(Some(Generated::Identity))
                .column("b", Int, false)
                .build()
                .unwrap(),
        )]);
        let plan = ok::<MsSql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "6 drop primary key of t",
                "8 add primary key to t (b)",
                "9 rebuild table t"
            ]
        );
        let [(_, to)] = rebuilds(&plan)[..] else {
            panic!()
        };
        let pk = to.primary_key.as_ref().unwrap();
        assert_eq!(
            (pk.columns.clone(), pk.generated),
            (vec![id("b")], Some(Generated::Identity))
        );

        let big = results(&[(Precheck::RowEstimate(q("t")), 2_500_000)]);
        let err = run::<MsSql>(&desired, &actual, &big, &Decisions::default()).unwrap_err();
        assert_eq!(
            err,
            [Conflict::LargeRebuild {
                table: q("t"),
                estimated_rows: 2_500_000
            }]
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn dropping_the_identity_is_a_rebuild_too() {
        let desired = models(vec![league_with(Int, None)]);
        let actual = models(vec![introspected(league())]);
        let plan = ok::<MsSql>(&desired, &actual);
        let [(from, to)] = rebuilds(&plan)[..] else {
            panic!("{:?}", lines(&plan))
        };
        assert_eq!(
            from.primary_key.as_ref().unwrap().generated,
            Some(Generated::Identity)
        );
        assert_eq!(to.primary_key.as_ref().unwrap().generated, None);
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn rename_and_rebuild_in_one_plan() {
        // `player` becomes `gamer` and `league` gets an identity. The foreign key is dropped
        // with the names the database has before the rename
        let desired = models(vec![league(), player_with("gamer", Int)]);
        let actual = models(vec![
            introspected(league_with(Int, None)),
            introspected(player()),
        ]);
        let renames = Renames {
            tables: vec![(q("player"), q("gamer"))],
            ..Renames::default()
        };
        let plan = finalize::<MsSql>(
            diff_of(&desired, &actual, &renames),
            &PrecheckResults::default(),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "2 rename table player to gamer",
                "9 rebuild table league",
                "11 add foreign key gamer (league) to league",
            ]
        );
        assert!(matches!(&plan.ops[3].op, Op::AddForeignKey { key, .. } if key.name.is_none()));
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn key_type_change_on_a_rebuilt_table_drops_each_key_once() {
        let desired = models(vec![
            league_with(BigInt, Some(Generated::Identity)),
            player_with("player", BigInt),
        ]);
        let actual = models(vec![
            introspected(league_with(Int, None)),
            introspected(player()),
        ]);
        let plan = ok::<MsSql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "6 drop primary key of league",
                "7 change type of league.id to bigint",
                "7 change type of player.league to bigint",
                "8 add primary key to league (id)",
                "9 rebuild table league",
                "11 add foreign key player (league) to league",
            ]
        );
    }

    /// The warnings of the plan from `actual` to `desired` on `dialect` (`pg`, `mssql` or
    /// `mysql`). A dialect this build doesn't have panics.
    fn plan_warnings(
        desired: &SchemaModel,
        actual: &SchemaModel,
        renames: &Renames,
        dialect: &str,
    ) -> Vec<Warning> {
        let out = diff_of(desired, actual, renames);
        let (found, d) = (PrecheckResults::default(), Decisions::default());
        let plan = match dialect {
            #[cfg(feature = "postgres")]
            "pg" => finalize::<PgDialect>(out, &found, &d, Vec::new()),
            #[cfg(feature = "mssql")]
            "mssql" => finalize::<MsSql>(out, &found, &d, Vec::new()),
            #[cfg(feature = "mysql")]
            "mysql" => finalize::<MySql>(out, &found, &d, Vec::new()),
            other => panic!("no dialect `{other}` in this build"),
        };
        plan.unwrap_or_else(|c| panic!("{c:?}")).warnings
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_sql_server_rebuild_warns_that_the_grants_go() {
        // `player` loses its identity. SQL Server rebuilds it, the others change it in place
        let named = |name: &str| {
            let mut t = player();
            t.name = q(name);
            t
        };
        let mut have = player();
        have.primary_key.as_mut().unwrap().generated = None;
        let actual = models(vec![introspected(league()), introspected(have)]);
        let warnings = |want: &str, renames: Renames, dialect: &str| {
            plan_warnings(
                &models(vec![league(), named(want)]),
                &actual,
                &renames,
                dialect,
            )
        };
        let grants = |to: &str| {
            vec![Warning::GrantsDontFollow {
                from: q("player"),
                to: q(to),
                left_on_old_name: false,
            }]
        };
        assert_eq!(warnings("player", Renames::default(), "pg"), []);
        assert_eq!(warnings("player", Renames::default(), "mysql"), []);
        assert_eq!(
            warnings("player", Renames::default(), "mssql"),
            [Warning::RebuildDropsGrants { table: q("player") }]
        );
        // `sp_rename` keeps them, but the rebuild after it doesn't: one warning, with the final name
        let renamed = Renames {
            tables: vec![(q("player"), q("players"))],
            ..Renames::default()
        };
        assert_eq!(warnings("players", renamed, "mssql"), grants("players"));
        let moved = Renames {
            moves: vec![(q("player"), q("stats.player"))],
            ..Renames::default()
        };
        assert_eq!(
            warnings("stats.player", moved, "mssql"),
            grants("stats.player")
        );
        let both = Renames {
            moves: vec![(q("player"), q("stats.player"))],
            tables: vec![(q("stats.player"), q("stats.players"))],
            ..Renames::default()
        };
        assert_eq!(
            warnings("stats.players", both, "mssql"),
            grants("stats.players")
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_rebuild_warns_for_its_own_table_only() {
        // `league` is rebuilt, and `player` is renamed and keeps its grants, or moved and
        // loses them. One warning for each table, the moves first
        let actual = models(vec![
            introspected(league_with(Int, None)),
            introspected(player()),
        ]);
        let renamed = Renames {
            tables: vec![(q("player"), q("gamer"))],
            ..Renames::default()
        };
        let desired = models(vec![league(), player_with("gamer", Int)]);
        let rebuilt = Warning::RebuildDropsGrants { table: q("league") };
        assert_eq!(
            plan_warnings(&desired, &actual, &renamed, "mssql"),
            std::slice::from_ref(&rebuilt)
        );
        let moved = Renames {
            moves: vec![(q("player"), q("stats.player"))],
            ..Renames::default()
        };
        let mut player = player();
        player.name = q("stats.player");
        let desired = models(vec![league(), player]);
        assert_eq!(
            plan_warnings(&desired, &actual, &moved, "mssql"),
            [
                Warning::GrantsDontFollow {
                    from: q("player"),
                    to: q("stats.player"),
                    left_on_old_name: false,
                },
                rebuilt,
            ]
        );
    }

    // --- MySQL identity on a column with a foreign key ---

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_drops_the_foreign_keys_to_a_column_getting_an_identity() {
        let (desired, actual) = identity_added();
        let plan = ok::<MySql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "9 make league.id generated by the database",
                "11 add foreign key player (league) to league",
            ]
        );
        assert!(matches!(&plan.ops[2].op, Op::AddForeignKey { key, .. } if key.name.is_none()));
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn mysql_drops_the_foreign_keys_to_a_column_losing_its_identity() {
        let desired = models(vec![league_with(Int, None), player()]);
        let actual = models(vec![introspected(league()), introspected(player())]);
        let plan = ok::<MySql>(&desired, &actual);
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "5 stop generating league.id",
                "11 add foreign key player (league) to league",
            ]
        );
        let plan = ok::<PgDialect>(&desired, &actual);
        assert_eq!(lines(&plan), ["5 stop generating league.id"]);
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn mysql_drops_the_own_foreign_key_of_a_column_getting_an_identity() {
        let profile = |generated| {
            TableDef::builder("Profile", "profile")
                .column("id", Int, false)
                .primary_key(generated)
                .foreign_key("league", "id")
                .build()
                .unwrap()
        };
        let desired = models(vec![league(), profile(Some(Generated::Identity))]);
        let actual = models(vec![introspected(league()), introspected(profile(None))]);
        assert_eq!(
            lines(&ok::<MySql>(&desired, &actual)),
            [
                "1 drop foreign key profile_id_fkey of profile",
                "9 make profile.id generated by the database",
                "11 add foreign key profile (id) to league",
            ]
        );
        assert_eq!(
            lines(&ok::<PgDialect>(&desired, &actual)),
            ["9 make profile.id generated by the database"]
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_identity_change_keeps_a_hand_given_name_and_drops_by_the_old_names() {
        let desired = models(vec![league(), player_with("gamer", Int)]);
        let mut have = introspected(player());
        have.foreign_keys[0].name = Some(id("fk_by_hand"));
        let actual = models(vec![introspected(league_with(Int, None)), have]);
        let renames = Renames {
            tables: vec![(q("player"), q("gamer"))],
            ..Renames::default()
        };
        let plan = finalize::<MySql>(
            diff_of(&desired, &actual, &renames),
            &PrecheckResults::default(),
            &Decisions::default(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key fk_by_hand of player",
                "2 rename table player to gamer",
                "9 make league.id generated by the database",
                "11 add foreign key gamer (league) to league",
            ]
        );
        assert!(
            matches!(&plan.ops[3].op, Op::AddForeignKey { key, .. } if key.name == Some(id("fk_by_hand")))
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_identity_and_type_change_drop_the_key_once() {
        let desired = models(vec![
            league_with(BigInt, Some(Generated::Identity)),
            player_with("player", BigInt),
        ]);
        let actual = models(vec![
            introspected(league_with(Int, None)),
            introspected(player()),
        ]);
        assert_eq!(
            lines(&ok::<MySql>(&desired, &actual)),
            [
                "1 drop foreign key player_league_fkey of player",
                "7 change type of league.id to bigint",
                "7 change type of player.league to bigint",
                "9 make league.id generated by the database",
                "11 add foreign key player (league) to league",
            ]
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_keeps_the_foreign_key_through_a_nullability_change() {
        let desired = models(vec![league(), player_with("player", Int)]);
        let mut have = player();
        have.columns[2].nullable = false;
        let actual = models(vec![introspected(league()), introspected(have)]);
        assert_eq!(
            lines(&ok::<MySql>(&desired, &actual)),
            ["7 make player.league nullable"]
        );
    }

    // --- Generated columns ---

    fn scored(total_nullable: bool) -> TableDef {
        plain(
            "t",
            &[("points", Int, false), ("total", Int, total_nullable)],
        )
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn generated_column_is_not_rewritten_where_the_dialect_restates_it() {
        let desired = models(vec![scored(false)]);
        let actual = models(vec![generated(scored(true), "total")]);
        let err = run::<MySql>(
            &desired,
            &actual,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::GeneratedColumn {
                table: q("t"),
                column: id("total"),
                op: "make t.total NOT NULL".into()
            }]
        );
        assert!(
            run::<PgDialect>(
                &desired,
                &actual,
                &PrecheckResults::default(),
                &Decisions::default()
            )
            .is_ok()
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn generated_column_is_never_filled() {
        let desired = models(vec![scored(false)]);
        let actual = models(vec![generated(scored(true), "total")]);
        let nulls = results(&[(
            Precheck::HasNulls {
                table: q("t"),
                column: id("total"),
            },
            1,
        )]);
        let err = run::<PgDialect>(
            &desired,
            &actual,
            &nulls,
            &with_fill("t", "total", Param::Int(0)),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::GeneratedColumn {
                table: q("t"),
                column: id("total"),
                op: "fill empty values of t.total".into()
            }]
        );
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn sql_server_wont_rebuild_a_table_with_a_computed_column() {
        let mut want = scored(true);
        want.primary_key = Some(PrimaryKey {
            name: None,
            columns: vec![id("points")],
            generated: Some(Generated::Identity),
        });
        let mut have = generated(scored(true), "total");
        have.primary_key = Some(PrimaryKey {
            name: Some(id("t_pkey")),
            columns: vec![id("points")],
            generated: None,
        });
        let err = run::<MsSql>(
            &models(vec![want]),
            &models(vec![have]),
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            [Conflict::GeneratedColumn {
                table: q("t"),
                column: id("total"),
                op: "rebuild table t".into()
            }]
        );
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn type_change_on_a_table_with_generated_columns() {
        let desired = models(vec![plain(
            "t",
            &[("points", BigInt, false), ("total", Int, true)],
        )]);
        let actual = models(vec![generated(scored(true), "total")]);
        let conflict = Conflict::GeneratedColumnDependency {
            table: q("t"),
            column: id("points"),
            generated: vec![id("total")],
        };
        for err in [
            run::<PgDialect>(
                &desired,
                &actual,
                &PrecheckResults::default(),
                &Decisions::default(),
            ),
            run::<MsSql>(
                &desired,
                &actual,
                &PrecheckResults::default(),
                &Decisions::default(),
            ),
        ] {
            assert_eq!(err.unwrap_err(), std::slice::from_ref(&conflict));
        }
        assert!(
            run::<MySql>(
                &desired,
                &actual,
                &PrecheckResults::default(),
                &Decisions::default()
            )
            .is_ok()
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn blocked_drop_still_reports_the_generated_column() {
        let desired = models(vec![plain("t", &[("total", Int, true)])]);
        let actual = models(vec![generated(scored(true), "total")]);
        let err = run::<PgDialect>(
            &desired,
            &actual,
            &PrecheckResults::default(),
            &Decisions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err[..], [Conflict::Destructive { .. }, _]),
            "{err:?}"
        );
        assert!(err.contains(&Conflict::DependedOnByGenerated {
            table: q("t"),
            column: id("points"),
            generated: vec![id("total")],
        }));
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn dropping_a_column_of_a_table_with_generated_columns() {
        let desired = models(vec![plain("t", &[("total", Int, true)])]);
        let actual = models(vec![generated(scored(true), "total")]);
        let d = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        let conflict = Conflict::DependedOnByGenerated {
            table: q("t"),
            column: id("points"),
            generated: vec![id("total")],
        };
        for err in [
            run::<PgDialect>(&desired, &actual, &PrecheckResults::default(), &d),
            run::<MsSql>(&desired, &actual, &PrecheckResults::default(), &d),
            run::<MySql>(&desired, &actual, &PrecheckResults::default(), &d),
        ] {
            assert_eq!(err.unwrap_err(), std::slice::from_ref(&conflict));
        }
    }

    /// `player_with(name)` with `captain`, a foreign key to its own `id`.
    fn with_captain(name: &str) -> TableDef {
        let mut t = player_with(name, Int);
        t.columns
            .push(plain("x", &[("captain", Int, true)]).columns.remove(0));
        t.foreign_keys.push(ForeignKey::new(
            vec![id("captain")],
            q(name),
            vec![id("id")],
        ));
        t
    }

    fn renamed_plan<D: DdlDialect>(
        want: Vec<TableDef>,
        have: Vec<TableDef>,
        renames: &Renames,
    ) -> Result<Plan, Vec<Conflict>> {
        let have = models(have.into_iter().map(introspected).collect());
        let out = diff_of(&models(want), &have, renames);
        let (found, d) = (PrecheckResults::default(), Decisions::default());
        finalize::<D>(out, &found, &d, Vec::new())
    }

    fn table_renamed() -> Renames {
        Renames {
            tables: vec![(q("player"), q("players"))],
            ..Renames::default()
        }
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn mysql_drops_and_adds_back_the_canyon_foreign_keys_of_a_renamed_table() {
        let want = || vec![league(), with_captain("players")];
        let have = || vec![league(), with_captain("player")];
        let plan = renamed_plan::<MySql>(want(), have(), &table_renamed()).unwrap();
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "1 drop foreign key player_captain_fkey of player",
                "2 rename table player to players",
                "11 add foreign key players (league) to league",
                "11 add foreign key players (captain) to players",
            ]
        );
        // The dialect names it after the new table, and the key to itself points to the new table
        for p in &plan.ops {
            if let Op::AddForeignKey { key, .. } = &p.op {
                assert_eq!(key.name, None);
            }
        }
        // PostgreSQL and SQL Server rename the keys with the table
        for plan in [
            renamed_plan::<PgDialect>(want(), have(), &table_renamed()),
            renamed_plan::<MsSql>(want(), have(), &table_renamed()),
        ] {
            assert_eq!(lines(&plan.unwrap()), ["2 rename table player to players"]);
        }
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_keeps_a_hand_named_foreign_key_through_a_table_rename() {
        let mut have = with_captain("player");
        have.foreign_keys[1].name = Some(Ident::from_catalog("by_hand"));
        let plan = renamed_plan::<MySql>(
            vec![league(), with_captain("players")],
            vec![league(), have],
            &table_renamed(),
        )
        .unwrap();
        assert_eq!(
            lines(&plan),
            [
                "1 drop foreign key player_league_fkey of player",
                "2 rename table player to players",
                "11 add foreign key players (league) to league",
            ]
        );
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[test]
    fn mysql_keeps_a_foreign_key_with_options_through_a_table_rename() {
        // Adding it back would lose `ON DELETE CASCADE`. MySQL keeps it through the rename
        // with its old name, and the plan is the same on every backend
        let mut have = introspected(player());
        have.foreign_keys[0].extra.options = Some("ON DELETE CASCADE".into());
        for plan in [
            renamed_plan::<MySql>(
                vec![league(), player_with("players", Int)],
                vec![league(), have.clone()],
                &table_renamed(),
            ),
            renamed_plan::<PgDialect>(
                vec![league(), player_with("players", Int)],
                vec![league(), have.clone()],
                &table_renamed(),
            ),
        ] {
            assert_eq!(lines(&plan.unwrap()), ["2 rename table player to players"]);
        }
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn a_column_rename_is_one_op_on_every_backend() {
        let mut want = player();
        want.columns[2].name = id("division");
        want.foreign_keys[0].columns = vec![id("division")];
        let renames = || Renames {
            columns: vec![(q("player"), id("league"), id("division"))],
            ..Renames::default()
        };
        // PostgreSQL and SQL Server rename the key in place (in the SQL). MySQL keeps its old
        // name instead of copying the table to add it back
        for plan in [
            renamed_plan::<MySql>(
                vec![league(), want.clone()],
                vec![league(), player()],
                &renames(),
            ),
            renamed_plan::<PgDialect>(
                vec![league(), want.clone()],
                vec![league(), player()],
                &renames(),
            ),
            renamed_plan::<MsSql>(
                vec![league(), want.clone()],
                vec![league(), player()],
                &renames(),
            ),
        ] {
            assert_eq!(
                lines(&plan.unwrap()),
                ["2 rename column player.league to division"]
            );
        }
    }

    #[cfg(feature = "mssql")]
    #[test]
    fn a_sql_server_rebuild_drops_a_key_by_its_name_before_the_column_rename() {
        // The column rename renames the key in phase 2, and the rebuild drops it in phase 1
        let mut want = player();
        want.columns[2].name = id("division");
        want.foreign_keys[0].columns = vec![id("division")];
        let mut have = player();
        have.primary_key.as_mut().unwrap().generated = None;
        let renames = Renames {
            columns: vec![(q("player"), id("league"), id("division"))],
            ..Renames::default()
        };
        let plan =
            renamed_plan::<MsSql>(vec![league(), want], vec![league(), have], &renames).unwrap();
        let lines = lines(&plan);
        assert!(
            lines.contains(&"1 drop foreign key player_league_fkey of player".to_owned()),
            "{lines:?}"
        );
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn moves_and_renames_warn_where_the_database_drops_the_grants() {
        let table = |name: &str| {
            let mut t = plain("t", &[("id", Int, false)]);
            t.name = q(name);
            t
        };
        let have = models(vec![introspected(table("player"))]);
        let warnings = |want: &str, renames: Renames, dialect: &str| {
            plan_warnings(&models(vec![table(want)]), &have, &renames, dialect)
        };
        let renamed = || Renames {
            tables: vec![(q("player"), q("players"))],
            ..Renames::default()
        };
        let moved = || Renames {
            moves: vec![(q("player"), q("stats.player"))],
            ..Renames::default()
        };
        let both = || Renames {
            moves: vec![(q("player"), q("stats.player"))],
            tables: vec![(q("stats.player"), q("stats.players"))],
            ..Renames::default()
        };
        let grants = |to: &str, left_on_old_name| {
            vec![Warning::GrantsDontFollow {
                from: q("player"),
                to: q(to),
                left_on_old_name,
            }]
        };
        // PostgreSQL keeps them on a rename and on a move, SQL Server keeps them on `sp_rename`
        assert_eq!(warnings("players", renamed(), "pg"), []);
        assert_eq!(warnings("stats.player", moved(), "pg"), []);
        assert_eq!(warnings("stats.players", both(), "pg"), []);
        assert_eq!(warnings("players", renamed(), "mssql"), []);
        let mssql = |to| grants(to, false);
        assert_eq!(
            warnings("stats.player", moved(), "mssql"),
            mssql("stats.player")
        );
        assert_eq!(
            warnings("stats.players", both(), "mssql"),
            mssql("stats.players")
        );
        // MySQL leaves them on the old name, and a move plus a rename is one warning
        let mysql = |to| grants(to, true);
        assert_eq!(warnings("players", renamed(), "mysql"), mysql("players"));
        assert_eq!(
            warnings("stats.player", moved(), "mysql"),
            mysql("stats.player")
        );
        assert_eq!(
            warnings("stats.players", both(), "mysql"),
            mysql("stats.players")
        );
    }

    /// `t` as the database has it (with defaults set by hand) and as the code wants it,
    /// with a real snapshot, so the narrower types are what the code asks for.
    #[cfg(any(feature = "mysql", feature = "postgres"))]
    fn with_defaults<D: DdlDialect>(
        have: Vec<(&str, SqlType, Option<ColumnDefault>, bool)>,
        want: &[(&str, SqlType, bool)],
    ) -> Result<Plan, Vec<Conflict>> {
        let cols: Vec<(&str, SqlType, bool)> =
            have.iter().map(|(c, ty, ..)| (*c, *ty, true)).collect();
        let mut t = introspected(plain("t", &cols));
        for (c, (_, _, default, hidden)) in t.columns.iter_mut().zip(have) {
            c.default = default;
            c.extra.default_hidden = hidden;
        }
        let actual = models(vec![t]);
        let desired = models(vec![plain("t", want)]);
        let d = Decisions::default();
        let out = diff(
            &desired,
            &actual,
            &Previous::Snapshot(actual.clone()),
            &Renames::default(),
            &d,
        );
        finalize::<D>(out, &PrecheckResults::default(), &d, Vec::new())
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    fn lit(value: &str) -> Option<ColumnDefault> {
        Some(ColumnDefault::Literal {
            constraint: None,
            value: value.into(),
        })
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_a_default_the_new_type_cant_hold_stops_the_type_change() {
        let short = Text { max_len: Some(5) };
        let long = Text { max_len: Some(20) };
        let expr = Some(ColumnDefault::Expr {
            constraint: None,
            sql: crate::model::CatalogSql::new("_utf8mb4'abcdefghij'"),
        });
        let err = with_defaults::<MySql>(
            vec![
                ("id", Int, None, false),
                ("s", long, lit("abcdefghij"), false),
                ("fits", long, lit("abcde"), false),
                // MySQL cuts trailing spaces off a default
                ("spaces", long, lit("abc     "), false),
                ("x", long, expr, false),
                ("i", Int, lit("100000"), false),
                ("n", Int, lit("-40000"), false),
                ("j", Int, lit("100"), false),
                ("b", BigInt, lit("3000000000"), false),
            ],
            &[
                ("id", Int, true),
                ("s", short, true),
                ("fits", short, true),
                ("spaces", short, true),
                ("x", short, true),
                ("i", SmallInt, true),
                ("n", SmallInt, true),
                ("j", SmallInt, true),
                ("b", Int, true),
            ],
        )
        .unwrap_err();
        let doesnt_fit = |column: &str, default: &str, to| Conflict::DefaultDoesntFit {
            table: q("t"),
            column: id(column),
            default: default.into(),
            to,
        };
        assert_eq!(
            err,
            [
                doesnt_fit("s", "abcdefghij", short),
                doesnt_fit("i", "100000", SmallInt),
                doesnt_fit("n", "-40000", SmallInt),
                doesnt_fit("b", "3000000000", Int),
            ]
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_default_that_doesnt_fit_is_left_to_the_other_backends() {
        // PostgreSQL and SQL Server don't write the default again, so it only fails later,
        // on an insert
        let plan = with_defaults::<PgDialect>(
            vec![
                ("id", Int, None, false),
                ("s", Text { max_len: Some(20) }, lit("abcdefghij"), true),
            ],
            &[("id", Int, true), ("s", Text { max_len: Some(5) }, true)],
        );
        assert!(plan.is_ok(), "{plan:?}");
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_a_hidden_default_stops_a_change_that_restates_the_column() {
        let long = Text { max_len: None };
        let hidden = |name| (name, long, None, true);
        let have = vec![
            ("id", Int, None, false),
            hidden("a"),
            hidden("b"),
            hidden("kept"),
            ("c", long, None, false),
        ];
        // `a` changes type, `b` only its nullability (also a MODIFY), `kept` doesn't change,
        // and `c` has no hidden default
        let short = Text { max_len: Some(10) };
        let err = with_defaults::<MySql>(
            have,
            &[
                ("id", Int, true),
                ("a", short, true),
                ("b", long, false),
                ("kept", long, true),
                ("c", short, true),
            ],
        )
        .unwrap_err();
        let hidden = |column: &str, op: &str| Conflict::HiddenDefault {
            table: q("t"),
            column: id(column),
            op: op.into(),
        };
        assert_eq!(
            err,
            [
                hidden("a", "change type of t.a to text(10)"),
                hidden("b", "make t.b NOT NULL"),
            ]
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_a_big_table_asks_before_its_keys_are_added_back() {
        let have = models(vec![introspected(league()), introspected(player())]);
        let want = models(vec![league(), player_with("players", Int)]);
        let found = results(&[
            (Precheck::RowEstimate(q("player")), 100),
            (Precheck::NoReferencesGrant(q("league")), 1),
        ]);
        let mut d = Decisions::from_config(false, 7);
        let plan = |d: &Decisions| {
            finalize::<MySql>(
                diff_of(&want, &have, &table_renamed()),
                &found,
                d,
                Vec::new(),
            )
        };
        // The rename drops the key and adds it back, which copies `players` once
        assert_eq!(
            plan(&d).unwrap_err(),
            [Conflict::LargeKeyCopy {
                table: q("players"),
                estimated_rows: 100,
            }]
        );
        d.confirmed.insert(ConfirmKey::key_copy(&q("players")));
        let warnings = plan(&d).unwrap().warnings;
        assert!(
            warnings.contains(&Warning::NoReferencesGrant {
                table: q("players"),
                name: id("players_league_fkey"),
                target: q("league"),
            }),
            "{warnings:?}"
        );
        // Under the threshold, so no question
        let small = Decisions::from_config(false, 100);
        assert!(plan(&small).is_ok());
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_a_key_the_code_adds_never_asks() {
        let mut bare = player();
        bare.foreign_keys.clear();
        let have = models(vec![introspected(league()), introspected(bare)]);
        let want = models(vec![league(), player()]);
        let found = results(&[
            (Precheck::RowEstimate(q("player")), 100),
            (Precheck::NoReferencesGrant(q("league")), 1),
        ]);
        let plan = run::<MySql>(&want, &have, &found, &Decisions::from_config(false, 7)).unwrap();
        assert!(
            !(plan.warnings.iter()).any(|w| matches!(w, Warning::NoReferencesGrant { .. })),
            "{:?}",
            plan.warnings
        );
    }

    #[cfg(all(feature = "postgres", feature = "mssql"))]
    #[test]
    fn key_copies_only_ask_on_mysql() {
        let have = models(vec![introspected(league()), introspected(player())]);
        let want = models(vec![league(), player_with("players", Int)]);
        let found = results(&[
            (Precheck::RowEstimate(q("player")), 100),
            (Precheck::NoReferencesGrant(q("league")), 1),
        ]);
        let d = Decisions::from_config(false, 7);
        let pg = finalize::<PgDialect>(
            diff_of(&want, &have, &table_renamed()),
            &found,
            &d,
            Vec::new(),
        );
        assert!(pg.is_ok(), "{pg:?}");
        let mssql = finalize::<MsSql>(
            diff_of(&want, &have, &table_renamed()),
            &found,
            &d,
            Vec::new(),
        );
        assert!(mssql.is_ok(), "{mssql:?}");
    }

    // What MySQL refuses with 1067 in a MODIFY, as probed on 8.0.16 and 26.7
    #[test]
    fn literal_defaults_are_checked_like_mysql_does() {
        let ts = Timestamp { precision: 6 };
        let time = Time { precision: 6 };
        for (value, ty, fits) in [
            ("N/A", Int, false),
            ("12abc", Int, false),
            ("", Int, false),
            (" 12 ", Int, true),
            ("1.5", Int, true),
            ("1e3", SmallInt, true),
            ("1e9", SmallInt, false),
            ("300", Bool, false),
            ("1", Bool, true),
            ("true", Bool, false),
            ("abc", Date, false),
            ("2024-13-02", Date, false),
            ("2024-01-02", Date, true),
            ("2024-01-02 03:04:05", Date, true),
            ("0000-00-00 00:00:00", ts, true),
            ("2024-00-10", Date, true),
            ("20240102", Date, true),
            ("abc", ts, false),
            ("2024-01-02 03:04:05.123", ts, true),
            ("abc", time, false),
            ("03:04:05", time, true),
            ("anything", Text { max_len: None }, true),
        ] {
            assert_eq!(literal_fits(value, ty), fits, "{value:?} as {ty:?}");
        }
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_a_destructive_change_checks_the_default_too() {
        let cols = |ty| vec![("id", Int, true), ("c", ty, true)];
        let mut t = introspected(plain("t", &cols(Text { max_len: Some(20) })));
        t.columns[1].default = lit("N/A");
        let actual = models(vec![t]);
        let desired = models(vec![plain("t", &cols(Int))]);
        let d = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        let out = diff(
            &desired,
            &actual,
            &Previous::Snapshot(actual.clone()),
            &Renames::default(),
            &d,
        );
        let err = finalize::<MySql>(out, &PrecheckResults::default(), &d, Vec::new()).unwrap_err();
        assert!(
            matches!(&err[..], [Conflict::DefaultDoesntFit { default, to: Int, .. }] if default == "N/A"),
            "{err:?}"
        );
    }

    // MySQL keeps the index of a dropped key, with the key's name. A new key on other
    // columns can't take the name, but one with the same first columns can (MySQL uses that index)
    #[cfg(all(feature = "mysql", feature = "postgres"))]
    #[test]
    fn mysql_a_dropped_keys_index_keeps_its_name() {
        // A hand-made `player_league_fkey` on `old_league`, and the code wants a key on `league`
        let with = |columns: &[&str], name: Option<&str>| {
            let mut t = plain(
                "player",
                &[
                    ("id", Int, false),
                    ("league", Int, true),
                    ("old_league", Int, true),
                ],
            );
            t.foreign_keys.push(ForeignKey {
                name: name.map(id),
                ..ForeignKey::new(
                    columns.iter().map(|c| id(c)).collect(),
                    q("league"),
                    vec![id("id")],
                )
            });
            t
        };
        let have = models(vec![
            introspected(league()),
            introspected(with(&["old_league"], Some("player_league_fkey"))),
        ]);
        let want = models(vec![league(), with(&["league"], None)]);
        let d = Decisions::from_config(true, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        let name_of = |plan: Plan| {
            (plan.ops.into_iter()).find_map(|p| match p.op {
                Op::AddForeignKey { key, .. } => key.name,
                _ => None,
            })
        };
        let asked = |out: &DiffOutput| {
            (out.changes.iter())
                .flat_map(|c| c.prechecks.clone())
                .find(|p| {
                    matches!(
                        p,
                        Precheck::NameTaken {
                            foreign_key: true,
                            ..
                        }
                    )
                })
                .unwrap()
        };
        let out = diff_of(&want, &have, &Renames::default());
        let found = names_found(&[(asked(&out), &["player_league_fkey"])]);
        let plan =
            finalize::<MySql>(out, &found, &d, Vec::new()).unwrap_or_else(|c| panic!("{c:?}"));
        assert_eq!(name_of(plan), Some(id("player_league_2_fkey")));
        // PostgreSQL drops the index with the key, so the name is free again
        let out = diff_of(&want, &have, &Renames::default());
        let found = names_found(&[(asked(&out), &["player_league_fkey"])]);
        let plan =
            finalize::<PgDialect>(out, &found, &d, Vec::new()).unwrap_or_else(|c| panic!("{c:?}"));
        assert_eq!(name_of(plan), None);
    }
}
