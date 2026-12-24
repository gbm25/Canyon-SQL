use crate::model::{Ident, QualifiedName};
use crate::op::{ConfirmKey, Op, Param};
use canyon_core::connection::datasources::MigrationsConfig;
use std::collections::{BTreeMap, BTreeSet};

/// The answers that turn conflicts into a plan. They come from `canyon.toml` (`run()`) or
/// from the user (`interactive()`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Decisions {
    pub allow_destructive: bool,
    /// The `Op::confirm_key()` of each confirmed op.
    pub confirmed: BTreeSet<ConfirmKey>,
    /// Old name to `Some(new name)`, or to `None` when it's not a rename.
    pub table_renames: BTreeMap<QualifiedName, Option<QualifiedName>>,
    /// (table, old column) to `Some(new name)`, or to `None` when it's not a rename.
    pub column_renames: BTreeMap<(QualifiedName, Ident), Option<Ident>>,
    pub fill_values: BTreeMap<(QualifiedName, Ident), Param>,
    pub tighten: BTreeSet<(QualifiedName, Ident)>,
    pub rebuild_confirm_rows: u64,
    /// A rename guessed from shared columns is applied without asking.
    pub allow_inferred_renames: bool,
    /// The percent (1–100) of an old table's columns besides the key that a new table
    /// needs to be a guessed rename of it.
    pub inferred_rename_threshold: u8,
}

impl Decisions {
    pub const DEFAULT_REBUILD_CONFIRM_ROWS: u64 = 100_000;

    /// The answers that come from a datasource's settings, before anything is asked.
    pub fn from_settings(settings: &MigrationsConfig) -> Self {
        Self {
            allow_destructive: settings.allow_destructive,
            confirmed: BTreeSet::new(),
            table_renames: BTreeMap::new(),
            column_renames: BTreeMap::new(),
            fill_values: BTreeMap::new(),
            tighten: BTreeSet::new(),
            rebuild_confirm_rows: settings.rebuild_confirm_rows,
            allow_inferred_renames: settings.allow_inferred_renames,
            inferred_rename_threshold: settings.inferred_rename_threshold,
        }
    }

    /// Only `allow_destructive` and `rebuild_confirm_rows` are set, every other setting has
    /// its `canyon.toml` default. A datasource's answers come from [`Self::from_settings`].
    pub fn from_config(allow_destructive: bool, rebuild_confirm_rows: u64) -> Self {
        Self::from_settings(&MigrationsConfig {
            allow_destructive,
            rebuild_confirm_rows,
            ..MigrationsConfig::default()
        })
    }

    pub(crate) fn allows(&self, op: &Op) -> bool {
        self.allow_destructive || self.confirmed.contains(&op.confirm_key())
    }
}

impl Default for Decisions {
    fn default() -> Self {
        Self::from_config(false, Self::DEFAULT_REBUILD_CONFIRM_ROWS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_ops_need_the_flag_or_a_confirmation() {
        let op = Op::DropColumn {
            table: QualifiedName::parse("t").unwrap(),
            column: Ident::new("c").unwrap(),
        };
        let mut d = Decisions::from_config(false, Decisions::DEFAULT_REBUILD_CONFIRM_ROWS);
        assert!(!d.allows(&op));
        d.confirmed.insert(op.confirm_key());
        assert!(d.allows(&op));
        assert!(Decisions::from_config(true, 0).allows(&op));
    }

    #[test]
    fn default_keeps_the_rebuild_threshold() {
        let d = Decisions::default();
        assert!(!d.allow_destructive);
        assert_eq!(
            d.rebuild_confirm_rows,
            Decisions::DEFAULT_REBUILD_CONFIRM_ROWS
        );
        assert!(!d.allow_inferred_renames);
        assert_eq!(
            d.inferred_rename_threshold,
            MigrationsConfig::default().inferred_rename_threshold
        );
    }

    #[test]
    fn settings_give_the_inferred_rename_answers() {
        let settings = MigrationsConfig {
            allow_destructive: true,
            allow_inferred_renames: true,
            inferred_rename_threshold: 34,
            rebuild_confirm_rows: 7,
            ..MigrationsConfig::default()
        };
        let d = Decisions::from_settings(&settings);
        assert!(d.allow_destructive && d.allow_inferred_renames);
        assert_eq!(
            (d.inferred_rename_threshold, d.rebuild_confirm_rows),
            (34, 7)
        );
    }
}
