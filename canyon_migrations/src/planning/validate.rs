//! Checks on the desired model, before anything is compared.

use super::conflict::{Conflict, Limit, ModelIssue, ShownType};
use crate::dialect::{DdlDialect, is_canyon_unique};
use crate::dialect::{fk_name_of, uq_name_of};
use crate::model::{
    Backs, Case, ColumnDef, Ident, Logical, QualifiedName, SchemaModel, TableDef, UniqueKey, same,
    sql_type_words,
};
use canyon_core::types::SqlType;
use std::collections::{BTreeMap, btree_map::Entry};

/// Checks on the desired model before anything is compared, with the limits of `D`:
/// table names that only differ in case, nullable key columns, lengths and precisions,
/// foreign keys (target, types, a key as the target, unique names), UNIQUE names, and the
/// row size.
pub fn validate<D: DdlDialect>(desired: &SchemaModel, actual: &SchemaModel) -> Vec<Conflict> {
    let tables: Vec<&TableDef> = desired.tables.values().collect();
    let mut issues = case_collisions(&tables);
    for table in &tables {
        column_case_collisions(table, &mut issues);
        nullable_keys(table, &mut issues);
        column_limits::<D>(table, &mut issues);
        foreign_key_targets::<D>(table, desired, actual, &mut issues);
        key_sizes::<D>(table, &mut issues);
        row_size::<D>(table, &mut issues);
    }
    duplicate_names(&tables, &mut issues);
    issues.into_iter().map(Conflict::InvalidModel).collect()
}

fn only_case_differs(a: &str, b: &str) -> bool {
    same(Case::Ignored, a, b)
}

/// Two tables whose `schema.table` only differ in case.
fn case_collisions(tables: &[&TableDef]) -> Vec<ModelIssue> {
    let mut issues = Vec::new();
    for (i, a) in tables.iter().enumerate() {
        for b in &tables[i + 1..] {
            if only_case_differs(&a.name.to_string(), &b.name.to_string()) {
                issues.push(ModelIssue::CaseCollision {
                    first: a.name.clone(),
                    second: b.name.clone(),
                });
            }
        }
    }
    issues
}

/// Two columns of `table` whose names only differ in case. On MySQL they're one column,
/// and on SQL Server too with the usual collations.
fn column_case_collisions(table: &TableDef, issues: &mut Vec<ModelIssue>) {
    for (i, a) in table.columns.iter().enumerate() {
        for b in &table.columns[i + 1..] {
            if only_case_differs(a.name.as_str(), b.name.as_str()) {
                issues.push(ModelIssue::ColumnCaseCollision {
                    table: table.name.clone(),
                    first: a.name.clone(),
                    second: b.name.clone(),
                });
            }
        }
    }
}

/// Nullable primary key columns. PostgreSQL and MySQL make a key column NOT NULL by
/// themselves, SQL Server refuses it.
fn nullable_keys(table: &TableDef, issues: &mut Vec<ModelIssue>) {
    for c in &table.columns {
        if c.nullable
            && table
                .primary_key
                .as_ref()
                .is_some_and(|pk| pk.columns.contains(&c.name))
        {
            issues.push(ModelIssue::NullableKey {
                table: table.name.clone(),
                column: c.name.clone(),
            });
        }
    }
}

/// Lengths and precisions over the limits of `D`. A text column in a key may need a length.
fn column_limits<D: DdlDialect>(table: &TableDef, issues: &mut Vec<ModelIssue>) {
    let key_columns: Vec<_> = table
        .primary_key
        .iter()
        .flat_map(|pk| pk.columns.iter())
        .chain(table.foreign_keys.iter().flat_map(|fk| fk.columns.iter()))
        .chain(table.unique_keys.iter().flat_map(|u| u.columns.iter()))
        .collect();
    for column in &table.columns {
        let Logical::Known(ty) = column.ty else {
            continue;
        };
        let is_key = key_columns.contains(&&column.name);
        let limit = match ty {
            SqlType::Text { max_len: Some(0) } => Some(Limit::ZeroLength),
            SqlType::Text { max_len: None } if is_key && D::TEXT_KEY_NEEDS_LENGTH => {
                Some(Limit::TextKeyNeedsLength)
            }
            SqlType::Text { max_len: Some(n) } => (D::MAX_KEY_LENGTH)
                .filter(|max| is_key && n > *max)
                .map(Limit::KeyLength)
                .or((n > D::MAX_LENGTH).then_some(Limit::Length(D::MAX_LENGTH))),
            SqlType::Time { precision } | SqlType::Timestamp { precision }
                if precision > D::MAX_PRECISION =>
            {
                Some(Limit::Precision(D::MAX_PRECISION))
            }
            _ => None,
        };
        if let Some(limit) = limit {
            issues.push(ModelIssue::Limit {
                table: table.name.clone(),
                column: column.name.clone(),
                limit,
                database: D::NAME,
            });
        }
    }
}

/// The target of each foreign key: the columns exist (in the model or the database), have
/// the same types, and are a key there.
fn foreign_key_targets<D: DdlDialect>(
    table: &TableDef,
    desired: &SchemaModel,
    actual: &SchemaModel,
    issues: &mut Vec<ModelIssue>,
) {
    for fk in &table.foreign_keys {
        let target = desired
            .table(&fk.ref_table)
            .or_else(|| actual.table(&fk.ref_table));
        for (column, target_column) in fk.columns.iter().zip(&fk.ref_columns) {
            let target_col =
                target.and_then(|t| t.columns.iter().find(|c| &c.name == target_column));
            match (target_col, table.columns.iter().find(|c| &c.name == column)) {
                (None, _) => issues.push(ModelIssue::ForeignKeyTarget {
                    table: table.name.clone(),
                    column: column.clone(),
                    target: fk.ref_table.clone(),
                    target_column: target_column.clone(),
                }),
                (Some(t), Some(c)) if t.ty != c.ty => issues.push(ModelIssue::ForeignKeyType {
                    table: table.name.clone(),
                    column: column.clone(),
                    column_type: shown::<D>(c),
                    target: fk.ref_table.clone(),
                    target_column: target_column.clone(),
                    target_type: shown::<D>(t),
                }),
                _ => {}
            }
        }
        // A foreign key must point to the primary key, a declared UNIQUE, or a UNIQUE the
        // database has and keeps. On a table it manages, Canyon drops its own UNIQUE once
        // it's not declared anymore, and we decide that here, before the diff. The same
        // columns in any order count (the pairs decide which goes with which). A missing
        // column is already reported above.
        if let Some(t) = target
            && fk
                .ref_columns
                .iter()
                .all(|r| t.columns.iter().any(|c| &c.name == r))
        {
            let on_ref = |columns: &[Ident]| Backs::Exact.covers(columns, &fk.ref_columns);
            let is_key = (t.primary_key.as_ref()).is_some_and(|pk| on_ref(&pk.columns));
            let declared = (desired.table(&fk.ref_table))
                .is_some_and(|d| d.unique_keys.iter().any(|u| on_ref(&u.columns)));
            let managed = desired.table(&fk.ref_table).is_some();
            let kept = |u: &UniqueKey| {
                !managed || (u.name.as_ref()).is_some_and(|n| !is_canyon_unique(n, &u.columns))
            };
            let db_unique = actual
                .table(&fk.ref_table)
                .is_some_and(|a| (a.unique_keys.iter()).any(|u| on_ref(&u.columns) && kept(u)));
            if !is_key && !declared && !db_unique {
                issues.push(ModelIssue::ForeignKeyNotKey {
                    table: table.name.clone(),
                    columns: fk.columns.clone(),
                    target: fk.ref_table.clone(),
                });
            }
        }
    }
}

/// Keys of several columns that are longer than `D` allows. A key of one column is
/// checked against the `length` limit instead ([`column_limits`]).
fn key_sizes<D: DdlDialect>(table: &TableDef, issues: &mut Vec<ModelIssue>) {
    let keys = (table.primary_key.iter())
        .map(|pk| (&pk.columns, D::MAX_PRIMARY_KEY_BYTES))
        .chain((table.unique_keys.iter()).map(|u| (&u.columns, D::MAX_UNIQUE_KEY_BYTES)))
        .chain((table.foreign_keys.iter()).map(|fk| (&fk.columns, D::MAX_FOREIGN_KEY_BYTES)));
    for (columns, max) in keys {
        let Some(max) = max.filter(|_| columns.len() > 1) else {
            continue;
        };
        let bytes = key_bytes::<D>(table, columns);
        if bytes > max {
            issues.push(ModelIssue::KeyTooLong {
                table: table.name.clone(),
                columns: columns.clone(),
                bytes,
                max,
                database: D::NAME,
            });
        }
    }
}

/// A row larger than `D` allows (MySQL).
fn row_size<D: DdlDialect>(table: &TableDef, issues: &mut Vec<ModelIssue>) {
    if let Some(max) = D::MAX_ROW_BYTES {
        let bytes = mysql_row_bytes(table);
        if bytes > max {
            issues.push(ModelIssue::RowTooLarge {
                table: table.name.clone(),
                bytes,
                max,
                database: D::NAME,
            });
        }
    }
}

/// Two foreign keys or two UNIQUEs with the same name in one schema. Constraint names
/// must be unique per schema on SQL Server, and per database on MySQL. UNIQUE names are
/// index names on PostgreSQL and object names on SQL Server, so one per schema.
fn duplicate_names(tables: &[&TableDef], issues: &mut Vec<ModelIssue>) {
    let mut fk_names: BTreeMap<(Option<Ident>, Ident), QualifiedName> = BTreeMap::new();
    for table in tables {
        for fk in &table.foreign_keys {
            let name = fk_name_of(&table.name, fk);
            match fk_names.entry((table.name.schema.clone(), name.clone())) {
                Entry::Vacant(slot) => {
                    slot.insert(table.name.clone());
                }
                Entry::Occupied(slot) => issues.push(ModelIssue::DuplicateForeignKeyName {
                    name,
                    first: slot.get().clone(),
                    second: table.name.clone(),
                }),
            }
        }
    }
    let mut uq_names: BTreeMap<(Option<Ident>, Ident), QualifiedName> = BTreeMap::new();
    for table in tables {
        for u in &table.unique_keys {
            let name = uq_name_of(&table.name, u);
            match uq_names.entry((table.name.schema.clone(), name.clone())) {
                Entry::Vacant(slot) => {
                    slot.insert(table.name.clone());
                }
                Entry::Occupied(slot) => issues.push(ModelIssue::DuplicateUniqueName {
                    name,
                    first: slot.get().clone(),
                    second: table.name.clone(),
                }),
            }
        }
    }
}

/// The type of `column` as this backend writes it, with Canyon's type.
fn shown<D: DdlDialect>(column: &ColumnDef) -> ShownType {
    let sql = match &column.ty {
        Logical::Known(ty) => D::type_sql(*ty)
            .map(|sql| sql.as_str().to_owned())
            .unwrap_or_else(|_| sql_type_words(*ty)),
        Logical::Other(native) => native.raw.as_str().to_owned(),
    };
    let ty = match &column.ty {
        Logical::Known(ty) => Some(*ty),
        Logical::Other(_) => None,
    };
    ShownType::new(sql, ty, column.nullable)
}

/// The longest index entry of a key on `columns` of `table`, the way `D` counts it.
fn key_bytes<D: DdlDialect>(table: &TableDef, columns: &[Ident]) -> u64 {
    (columns.iter())
        .filter_map(|name| table.columns.iter().find(|c| &c.name == name))
        .map(|c| match c.ty {
            Logical::Known(ty) => D::key_bytes(ty),
            Logical::Other(_) => 0,
        })
        .sum()
}

/// The biggest row size MySQL checks at CREATE (utf8mb4: 4 bytes per character).
pub fn mysql_row_bytes(table: &TableDef) -> u64 {
    table
        .columns
        .iter()
        .map(|c| match c.ty {
            Logical::Known(SqlType::Bool) => 1,
            Logical::Known(SqlType::SmallInt) => 2,
            Logical::Known(SqlType::Int) => 4,
            Logical::Known(SqlType::BigInt) => 8,
            Logical::Known(SqlType::Text { max_len: Some(n) }) => 4 * u64::from(n) + 2,
            Logical::Known(SqlType::Text { max_len: None }) => 12,
            Logical::Known(SqlType::Date) => 3,
            Logical::Known(SqlType::Time { precision }) => 3 + u64::from(precision).div_ceil(2),
            Logical::Known(SqlType::Timestamp { precision }) => {
                5 + u64::from(precision).div_ceil(2)
            }
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SchemaModel, TableDef};
    #[cfg(feature = "mssql")]
    use canyon_core::query::querybuilder::syntax::dialect::MsSql;
    #[cfg(feature = "mysql")]
    use canyon_core::query::querybuilder::syntax::dialect::MySql;
    #[cfg(feature = "postgres")]
    use canyon_core::query::querybuilder::syntax::dialect::PgDialect;
    use canyon_core::types::SqlType;

    use crate::test_support::models;

    fn issues<D: DdlDialect>(m: &SchemaModel) -> Vec<Conflict> {
        validate::<D>(m, &SchemaModel::default())
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    fn text_key(len: Option<u32>) -> SchemaModel {
        models(vec![
            TableDef::builder("T", "t")
                .column("slug", SqlType::Text { max_len: len }, false)
                .primary_key(None)
                .build()
                .unwrap(),
        ])
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    fn text_column(len: u32) -> SchemaModel {
        models(vec![
            TableDef::builder("T", "t")
                .column("body", SqlType::Text { max_len: Some(len) }, true)
                .build()
                .unwrap(),
        ])
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    fn timestamp_column(precision: u8) -> SchemaModel {
        models(vec![
            TableDef::builder("T", "t")
                .column("at", SqlType::Timestamp { precision }, true)
                .build()
                .unwrap(),
        ])
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    fn is_limit(found: &[Conflict]) -> bool {
        matches!(found, [Conflict::InvalidModel(ModelIssue::Limit { .. })])
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn text_key_without_length_is_fine_on_postgres_only() {
        let m = text_key(None);
        assert!(issues::<PgDialect>(&m).is_empty());
        assert!(is_limit(&issues::<MsSql>(&m)));
        assert!(is_limit(&issues::<MySql>(&m)));
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn key_length_limits() {
        let m = text_key(Some(450));
        assert!(issues::<MsSql>(&m).is_empty());
        assert!(issues::<MySql>(&m).is_empty());
        let m = text_key(Some(451));
        assert!(is_limit(&issues::<MsSql>(&m)));
        assert!(issues::<MySql>(&m).is_empty());
        assert!(issues::<PgDialect>(&m).is_empty());
        let m = text_key(Some(769));
        assert!(is_limit(&issues::<MySql>(&m)));
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn length_limits() {
        let m = text_column(4000);
        assert!(issues::<MsSql>(&m).is_empty());
        assert!(is_limit(&issues::<MsSql>(&text_column(4001))));
        assert!(issues::<MySql>(&text_column(16_383)).is_empty());
        // A column that long is also too big for a MySQL row
        assert!(matches!(
            issues::<MySql>(&text_column(16_384))[..],
            [
                Conflict::InvalidModel(ModelIssue::Limit { .. }),
                Conflict::InvalidModel(ModelIssue::RowTooLarge { .. })
            ]
        ));
        assert!(issues::<PgDialect>(&text_column(16_384)).is_empty());
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn precision_limits() {
        assert!(issues::<MsSql>(&timestamp_column(7)).is_empty());
        assert!(is_limit(&issues::<MsSql>(&timestamp_column(8))));
        assert!(issues::<PgDialect>(&timestamp_column(6)).is_empty());
        assert!(is_limit(&issues::<PgDialect>(&timestamp_column(7))));
        assert!(is_limit(&issues::<MySql>(&timestamp_column(7))));
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn limit_messages_name_this_backend_and_its_number() {
        let text = |found: Vec<Conflict>| found.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        assert_eq!(
            text(issues::<MsSql>(&text_key(Some(451)))),
            ["t.slug: text keys are limited to 450 characters on SQL Server."]
        );
        assert_eq!(
            text(issues::<MySql>(&text_key(Some(769)))),
            ["t.slug: text keys are limited to 768 characters on MySQL."]
        );
        assert_eq!(
            text(issues::<MsSql>(&text_column(4001))),
            ["t.body: `length` is limited to 4000 on SQL Server; use `String` without `length`."]
        );
        assert_eq!(
            text(issues::<PgDialect>(&timestamp_column(7))),
            ["t.at: `precision` is limited to 6 on PostgreSQL."]
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn zero_length_is_refused() {
        let m = models(vec![
            TableDef::builder("T", "t")
                .column("body", SqlType::Text { max_len: Some(0) }, true)
                .build()
                .unwrap(),
        ]);
        assert_eq!(
            issues::<PgDialect>(&m),
            [Conflict::InvalidModel(ModelIssue::Limit {
                table: QualifiedName::parse("t").unwrap(),
                column: Ident::new("body").unwrap(),
                limit: Limit::ZeroLength,
                database: "PostgreSQL",
            })]
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn a_nullable_key_column_is_refused() {
        let m = models(vec![
            TableDef::builder("T", "t")
                .column("id", SqlType::Int, true)
                .primary_key(None)
                .build()
                .unwrap(),
        ]);
        assert_eq!(
            issues::<PgDialect>(&m),
            [Conflict::InvalidModel(ModelIssue::NullableKey {
                table: QualifiedName::parse("t").unwrap(),
                column: Ident::new("id").unwrap(),
            })]
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn case_collision() {
        let m = models(vec![
            TableDef::builder("A", "player")
                .column("id", SqlType::Int, false)
                .build()
                .unwrap(),
            TableDef::builder("B", "Player")
                .column("id", SqlType::Int, false)
                .build()
                .unwrap(),
        ]);
        assert!(matches!(
            issues::<PgDialect>(&m)[..],
            [Conflict::InvalidModel(ModelIssue::CaseCollision { .. })]
        ));
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn column_case_collision() {
        let m = models(vec![
            TableDef::builder("Player", "player")
                .column("name", SqlType::Int, true)
                .column("Name", SqlType::Int, true)
                .build()
                .unwrap(),
        ]);
        assert_eq!(
            issues::<PgDialect>(&m),
            [Conflict::InvalidModel(ModelIssue::ColumnCaseCollision {
                table: QualifiedName::parse("player").unwrap(),
                first: Ident::new("name").unwrap(),
                second: Ident::new("Name").unwrap(),
            })]
        );
    }

    #[cfg(feature = "postgres")]
    fn league() -> TableDef {
        TableDef::builder("League", "league")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .build()
            .unwrap()
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn fk_target_missing() {
        let player = TableDef::builder("Player", "player")
            .column("league", SqlType::Int, true)
            .foreign_key("league", "id")
            .build()
            .unwrap();
        let m = models(vec![player.clone()]);
        assert!(matches!(
            issues::<PgDialect>(&m)[..],
            [Conflict::InvalidModel(ModelIssue::ForeignKeyTarget { .. })]
        ));
        // A table that only the database has is a valid target
        let actual = models(vec![league()]);
        assert!(validate::<PgDialect>(&m, &actual).is_empty());
        // A missing column on a table that exists isn't
        let m = models(vec![
            league(),
            TableDef::builder("Player", "player")
                .column("league", SqlType::Int, true)
                .foreign_key("league", "code")
                .build()
                .unwrap(),
        ]);
        assert!(matches!(
            issues::<PgDialect>(&m)[..],
            [Conflict::InvalidModel(ModelIssue::ForeignKeyTarget { .. })]
        ));
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn fk_must_reference_the_primary_key() {
        let player = |target: &str| {
            TableDef::builder("Player", "player")
                .column("league", SqlType::Int, true)
                .foreign_key("league", target)
                .build()
                .unwrap()
        };
        let keyed = TableDef::builder("League", "league")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .column("code", SqlType::Int, false)
            .build()
            .unwrap();
        let m = models(vec![keyed.clone(), player("code")]);
        assert!(matches!(
            issues::<PgDialect>(&m)[..],
            [Conflict::InvalidModel(ModelIssue::ForeignKeyNotKey { .. })]
        ));
        assert!(issues::<PgDialect>(&models(vec![keyed.clone(), player("id")])).is_empty());
        // No primary key at all, and the target may come from the database
        let keyless = TableDef::builder("League", "league")
            .column("id", SqlType::Int, false)
            .build()
            .unwrap();
        let m = models(vec![player("id")]);
        assert!(matches!(
            validate::<PgDialect>(&m, &models(vec![keyless]))[..],
            [Conflict::InvalidModel(ModelIssue::ForeignKeyNotKey { .. })]
        ));
        assert!(validate::<PgDialect>(&m, &models(vec![keyed])).is_empty());
    }

    #[cfg(feature = "postgres")]
    fn details(unique: Option<(&str, &[&str])>) -> TableDef {
        let mut t = TableDef::builder("Details", "details")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .column("code", SqlType::BigInt, false)
            .column("season", SqlType::BigInt, false)
            .build()
            .unwrap();
        if let Some((name, columns)) = unique {
            t.unique_keys.push(UniqueKey {
                name: Some(Ident::from_catalog(name)),
                columns: columns.iter().map(|c| Ident::new(c).unwrap()).collect(),
            });
        }
        t
    }

    #[cfg(feature = "postgres")]
    fn entry(target_column: &str) -> TableDef {
        TableDef::builder("Entry", "entry")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .column("details_code", SqlType::BigInt, false)
            .foreign_key("details", target_column)
            .build()
            .unwrap()
    }

    #[cfg(feature = "postgres")]
    fn not_key(found: &[Conflict]) -> bool {
        matches!(
            found,
            [Conflict::InvalidModel(ModelIssue::ForeignKeyNotKey { .. })]
        )
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn fk_may_reference_a_unique_constraint_in_the_database() {
        // The target is only in the database, with a UNIQUE on `code`
        let desired = models(vec![entry("code")]);
        let with_unique = models(vec![details(Some(("details_code_key", &["code"])))]);
        assert!(validate::<PgDialect>(&desired, &with_unique).is_empty());
        let without = models(vec![details(None)]);
        assert!(not_key(&validate::<PgDialect>(&desired, &without)));
        // The target is managed too, and the database's UNIQUE still counts
        let desired = models(vec![details(None), entry("code")]);
        assert!(validate::<PgDialect>(&desired, &with_unique).is_empty());
        assert!(not_key(&validate::<PgDialect>(&desired, &without)));
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn a_target_created_in_this_run_has_no_unique_from_the_database() {
        let desired = models(vec![details(None), entry("code")]);
        assert!(not_key(&issues::<PgDialect>(&desired)));
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn a_unique_on_more_columns_is_not_the_foreign_key_target() {
        let desired = models(vec![entry("code")]);
        let actual = models(vec![details(Some(("details_hand", &["code", "season"])))]);
        assert!(not_key(&validate::<PgDialect>(&desired, &actual)));
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn fk_may_reference_a_declared_unique() {
        // The target is created in this run, with the UNIQUE declared
        let mut declared = details(None);
        declared.unique_keys.push(UniqueKey {
            name: None,
            columns: vec![Ident::new("code").unwrap()],
        });
        assert!(issues::<PgDialect>(&models(vec![declared.clone(), entry("code")])).is_empty());
        // Declared, and the database has it with another name, so Canyon takes it as its own
        let actual = models(vec![details(Some(("details_code_key", &["code"])))]);
        assert!(validate::<PgDialect>(&models(vec![declared, entry("code")]), &actual).is_empty());
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn a_canyon_unique_this_plan_drops_is_no_target() {
        // Canyon's own UNIQUE, no longer declared, so the plan drops it
        let desired = models(vec![details(None), entry("code")]);
        let canyon = models(vec![details(Some(("details_code_ukey", &["code"])))]);
        assert!(not_key(&validate::<PgDialect>(&desired, &canyon)));
        // A table without entity keeps all its UNIQUEs
        assert!(validate::<PgDialect>(&models(vec![entry("code")]), &canyon).is_empty());
    }

    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn unique_text_columns_have_the_key_limits() {
        let slug = |len| {
            models(vec![
                TableDef::builder("T", "t")
                    .column("slug", SqlType::Text { max_len: len }, false)
                    .unique()
                    .build()
                    .unwrap(),
            ])
        };
        assert!(issues::<PgDialect>(&slug(None)).is_empty());
        assert!(is_limit(&issues::<MsSql>(&slug(None))));
        assert!(is_limit(&issues::<MySql>(&slug(None))));
        assert!(is_limit(&issues::<MsSql>(&slug(Some(451)))));
        assert!(issues::<MsSql>(&slug(Some(450))).is_empty());
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn duplicate_unique_name_in_one_schema() {
        // `a_b`.`c` and `a`.`b_c` both give `a_b_c_ukey`
        let t = |table: &str, column: &str, schema: Option<&str>| {
            let mut b = TableDef::builder("E", table);
            if let Some(s) = schema {
                b = b.schema(s);
            }
            b.column(column, SqlType::Int, false)
                .unique()
                .build()
                .unwrap()
        };
        assert!(matches!(
            issues::<PgDialect>(&models(vec![t("a_b", "c", None), t("a", "b_c", None)]))[..],
            [Conflict::InvalidModel(
                ModelIssue::DuplicateUniqueName { .. }
            )]
        ));
        let apart = models(vec![t("a_b", "c", Some("one")), t("a", "b_c", Some("two"))]);
        assert!(issues::<PgDialect>(&apart).is_empty());
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn fk_type_mismatch() {
        use crate::test_support::{id, q};
        let m = models(vec![
            league(),
            TableDef::builder("Player", "player")
                .column("league", SqlType::BigInt, true)
                .foreign_key("league", "id")
                .build()
                .unwrap(),
        ]);
        let found = issues::<PgDialect>(&m);
        assert_eq!(
            found,
            [Conflict::InvalidModel(ModelIssue::ForeignKeyType {
                table: q("player"),
                column: id("league"),
                column_type: ShownType::new("bigint", Some(SqlType::BigInt), true),
                target: q("league"),
                target_column: id("id"),
                target_type: ShownType::new("integer", Some(SqlType::Int), false),
            })]
        );
        assert_eq!(
            found[0].to_string(),
            "player: `league` is `bigint` (Rust `Option<i64>`), but the column it references, \
             `league.id`, is `integer` (Rust `i32`).\n     Change `league` to `Option<i32>`."
        );
    }

    /// The hint line of a foreign key type conflict from `column` to `target`.
    fn fk_hint(column: ShownType, target: ShownType) -> String {
        use crate::test_support::{id, q};
        let text = Conflict::InvalidModel(ModelIssue::ForeignKeyType {
            table: q("t"),
            column: id("c"),
            column_type: column,
            target: q("u"),
            target_column: id("id"),
            target_type: target,
        })
        .to_string();
        text.rsplit("\n     ").next().unwrap_or_default().to_owned()
    }

    fn text(n: u32) -> Option<SqlType> {
        Some(SqlType::Text { max_len: Some(n) })
    }

    #[test]
    fn fk_type_hint_by_kind() {
        let time = |precision| Some(SqlType::Timestamp { precision });
        assert_eq!(
            fk_hint(
                ShownType::new("varchar(10)", text(10), false),
                ShownType::new("varchar(20)", text(20), false)
            ),
            "Use the same `length` on both fields."
        );
        assert_eq!(
            fk_hint(
                ShownType::new("timestamp(3)", time(3), false),
                ShownType::new("timestamp(6)", time(6), false)
            ),
            "Use the same `precision` on both fields."
        );
        // A target type Canyon doesn't map, so there's no Rust type to name
        assert_eq!(
            fk_hint(
                ShownType::new("integer", Some(SqlType::Int), false),
                ShownType::new("numeric(10,2)", None, false)
            ),
            "Use the same type on both fields."
        );
    }

    #[test]
    fn fk_type_hint_names_the_attribute_the_target_needs() {
        let int = ShownType::new("integer", Some(SqlType::Int), true);
        assert_eq!(
            fk_hint(int.clone(), ShownType::new("varchar(10)", text(10), false)),
            "Change `c` to `Option<String>` with `#[canyon_column(length = 10)]`."
        );
        assert_eq!(
            fk_hint(
                int.clone(),
                ShownType::new("time(3)", Some(SqlType::Time { precision: 3 }), false)
            ),
            "Change `c` to `Option<NaiveTime>` with `#[canyon_column(precision = 3)]`."
        );
        let default = SqlType::Timestamp {
            precision: SqlType::DEFAULT_PRECISION,
        };
        assert_eq!(
            fk_hint(int, ShownType::new("timestamp(6)", Some(default), false)),
            "Change `c` to `Option<NaiveDateTime>`."
        );
    }

    fn flag_column(ty: Logical) -> ColumnDef {
        ColumnDef {
            name: crate::test_support::id("c"),
            ty,
            nullable: false,
            default: None,
            extra: Default::default(),
        }
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn shown_keeps_an_unmapped_type_as_the_database_writes_it() {
        let numeric = crate::model::NativeType::named("numeric", "numeric(10,2)");
        assert_eq!(
            shown::<PgDialect>(&flag_column(Logical::Other(numeric))),
            ShownType::new("numeric(10,2)", None, false)
        );
    }

    #[test]
    #[cfg(feature = "mssql")]
    fn shown_uses_the_sql_server_spelling() {
        let bool = Logical::Known(SqlType::Bool);
        assert_eq!(
            shown::<MsSql>(&flag_column(bool)),
            ShownType::new("bit", Some(SqlType::Bool), false)
        );
    }

    #[test]
    #[cfg(feature = "mysql")]
    fn shown_uses_the_mysql_spelling() {
        let bool = Logical::Known(SqlType::Bool);
        assert_eq!(
            shown::<MySql>(&flag_column(bool)),
            ShownType::new("tinyint(1)", Some(SqlType::Bool), false)
        );
    }

    /// `t` with a primary key on `a` and `b`, text columns of those lengths.
    #[cfg(any(feature = "mssql", feature = "mysql"))]
    fn wide_key(a: u32, b: SqlType) -> SchemaModel {
        models(vec![
            TableDef::builder("T", "t")
                .column("a", SqlType::Text { max_len: Some(a) }, false)
                .primary_key(None)
                .column("b", b, false)
                .primary_key(None)
                .build()
                .unwrap(),
        ])
    }

    #[cfg(any(feature = "mssql", feature = "mysql"))]
    fn key_too_long(bytes: u64, max: u64, database: &'static str) -> Vec<Conflict> {
        vec![Conflict::InvalidModel(ModelIssue::KeyTooLong {
            table: QualifiedName::new(None, "t").unwrap(),
            columns: vec![Ident::new("a").unwrap(), Ident::new("b").unwrap()],
            bytes,
            max,
            database,
        })]
    }

    /// The limits the servers gave (latest and oldest supported): 3072 bytes on MySQL, with
    /// 4 per character, and 900 on SQL Server for the (clustered) primary key, with 2 per
    /// character.
    #[test]
    #[cfg(feature = "mysql")]
    fn mysql_key_bytes() {
        let text = |n| SqlType::Text { max_len: Some(n) };
        assert!(issues::<MySql>(&wide_key(500, text(268))).is_empty());
        assert_eq!(
            issues::<MySql>(&wide_key(500, text(269))),
            key_too_long(3076, 3072, "MySQL")
        );
        assert!(issues::<MySql>(&wide_key(767, SqlType::Int)).is_empty());
        assert!(issues::<MySql>(&wide_key(766, SqlType::BigInt)).is_empty());
        assert_eq!(
            issues::<MySql>(&wide_key(767, SqlType::BigInt)),
            key_too_long(3076, 3072, "MySQL")
        );
        assert!(issues::<MySql>(&wide_key(766, SqlType::Timestamp { precision: 0 })).is_empty());
        assert_eq!(
            issues::<MySql>(&wide_key(767, SqlType::Timestamp { precision: 0 })),
            key_too_long(3073, 3072, "MySQL")
        );
        assert!(issues::<MySql>(&wide_key(765, SqlType::Timestamp { precision: 6 })).is_empty());
    }

    #[test]
    #[cfg(feature = "mssql")]
    fn mssql_key_bytes() {
        let text = |n| SqlType::Text { max_len: Some(n) };
        assert!(issues::<MsSql>(&wide_key(448, SqlType::Int)).is_empty());
        assert_eq!(
            issues::<MsSql>(&wide_key(449, SqlType::Int)),
            key_too_long(902, 900, "SQL Server")
        );
        assert_eq!(
            issues::<MsSql>(&wide_key(250, text(250))),
            key_too_long(1000, 900, "SQL Server")
        );
        assert!(issues::<MsSql>(&wide_key(441, SqlType::Timestamp { precision: 7 })).is_empty());
        // A UNIQUE of several columns is a nonclustered index: 1700 bytes
        let unique = |b: u32| {
            let mut t = TableDef::builder("T", "t")
                .column("id", SqlType::Int, false)
                .primary_key(None)
                .column("a", text(450), false)
                .column("b", text(b), false)
                .build()
                .unwrap();
            t.unique_keys.push(UniqueKey {
                name: None,
                columns: vec![Ident::new("a").unwrap(), Ident::new("b").unwrap()],
            });
            models(vec![t])
        };
        assert!(issues::<MsSql>(&unique(400)).is_empty());
        assert_eq!(
            issues::<MsSql>(&unique(401)),
            key_too_long(1702, 1700, "SQL Server")
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn postgres_has_no_key_budget() {
        let m = models(vec![
            TableDef::builder("T", "t")
                .column(
                    "a",
                    SqlType::Text {
                        max_len: Some(5000),
                    },
                    false,
                )
                .primary_key(None)
                .column(
                    "b",
                    SqlType::Text {
                        max_len: Some(5000),
                    },
                    false,
                )
                .primary_key(None)
                .build()
                .unwrap(),
        ]);
        assert!(issues::<PgDialect>(&m).is_empty());
    }

    #[test]
    #[cfg(feature = "mysql")]
    fn mysql_row_size() {
        let mut b = TableDef::builder("T", "t");
        for i in 0..5 {
            b = b.column(
                &format!("c{i}"),
                SqlType::Text {
                    max_len: Some(4000),
                },
                true,
            );
        }
        let m = models(vec![b.build().unwrap()]);
        assert!(matches!(
            issues::<MySql>(&m)[..],
            [Conflict::InvalidModel(ModelIssue::RowTooLarge { .. })]
        ));
        assert_eq!(
            mysql_row_bytes(&m.tables.values().next().unwrap().clone()),
            5 * 16_002
        );
    }

    #[cfg(feature = "postgres")]
    fn self_reference(table: &str, column: &str, schema: Option<&str>) -> TableDef {
        let mut b = TableDef::builder("E", table);
        if let Some(s) = schema {
            b = b.schema(s);
        }
        let target = match schema {
            Some(s) => format!("{s}.{table}"),
            None => table.to_owned(),
        };
        b.column("id", SqlType::Int, false)
            .primary_key(None)
            .column(column, SqlType::Int, true)
            .foreign_key(&target, "id")
            .build()
            .unwrap()
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn duplicate_fk_name_in_one_schema() {
        // `a_b`.`c` and `a`.`b_c` both give `a_b_c_fkey`
        let m = models(vec![
            self_reference("a_b", "c", None),
            self_reference("a", "b_c", None),
        ]);
        assert!(matches!(
            issues::<PgDialect>(&m)[..],
            [Conflict::InvalidModel(
                ModelIssue::DuplicateForeignKeyName { .. }
            )]
        ));
    }

    /// Case collisions first, then the checks of each table, then the duplicate names.
    #[test]
    #[cfg(feature = "postgres")]
    fn issues_come_in_check_order() {
        let m = models(vec![
            TableDef::builder("A", "player")
                .column("id", SqlType::Int, true)
                .primary_key(None)
                .build()
                .unwrap(),
            TableDef::builder("B", "Player")
                .column("id", SqlType::Int, false)
                .build()
                .unwrap(),
            self_reference("a_b", "c", None),
            self_reference("a", "b_c", None),
        ]);
        let found = issues::<PgDialect>(&m);
        assert!(
            matches!(
                found[..],
                [
                    Conflict::InvalidModel(ModelIssue::CaseCollision { .. }),
                    Conflict::InvalidModel(ModelIssue::NullableKey { .. }),
                    Conflict::InvalidModel(ModelIssue::DuplicateForeignKeyName { .. }),
                ]
            ),
            "{found:?}"
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn same_fk_name_in_two_schemas_is_fine() {
        let m = models(vec![
            self_reference("a", "b_c", Some("one")),
            self_reference("a", "b_c", Some("two")),
        ]);
        assert!(issues::<PgDialect>(&m).is_empty());
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn valid_model_has_no_issues_postgres() {
        assert!(issues::<PgDialect>(&valid()).is_empty());
    }

    #[test]
    #[cfg(feature = "mssql")]
    fn valid_model_has_no_issues_mssql() {
        assert!(issues::<MsSql>(&valid()).is_empty());
    }

    #[test]
    #[cfg(feature = "mysql")]
    fn valid_model_has_no_issues_mysql() {
        assert!(issues::<MySql>(&valid()).is_empty());
    }

    #[cfg(any(feature = "postgres", feature = "mssql", feature = "mysql"))]
    fn valid() -> SchemaModel {
        models(vec![
            TableDef::builder("League", "league")
                .column("id", SqlType::Int, false)
                .primary_key(None)
                .column("name", SqlType::Text { max_len: Some(100) }, false)
                .build()
                .unwrap(),
            TableDef::builder("Player", "player")
                .column("id", SqlType::Int, false)
                .primary_key(None)
                .column("league", SqlType::Int, true)
                .foreign_key("league", "id")
                .column("seen", SqlType::Timestamp { precision: 3 }, true)
                .build()
                .unwrap(),
        ])
    }
}
