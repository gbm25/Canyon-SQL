//! The SQL of each backend: types in both directions, and the DDL for every [`crate::op::Op`].

mod naming;
mod writer;

#[cfg(feature = "mssql")]
mod mssql;
#[cfg(feature = "mysql")]
pub(crate) mod mysql;
#[cfg(feature = "postgres")]
mod pg;

#[cfg(test)]
pub(crate) mod fixtures;

pub(crate) use naming::{
    Follow, FollowedKey, Renamed, fk_name_of, follow_series, followed_keys, key_names,
    pk_name_after, pk_name_of, same_ignoring_case, uq_name_of,
};
pub(crate) use naming::{
    KeyKind, NAME_TRIES, NameSeries, fk_name, fk_names, is_canyon_unique, pk_name, uq_name,
    uq_names,
};
pub(crate) use writer::{DdlWriter, MAX_PARAMS, TypeSql};

use crate::model::{CatalogSql, ColumnDef, ColumnDefault, ForeignKey, Ident, Logical};
use crate::model::{NativeType, PrimaryKey, UniqueKey};
use crate::model::{QualifiedName, SchemaModel, TableDef};
use crate::op::{Ctx, Op, Param, Statement};
use crate::planning::diff::{KeyNames, KeyValue, Precheck};
use canyon_core::query::querybuilder::syntax::dialect::SqlDialect;
use canyon_core::types::SqlType;
use std::fmt;

/// DDL for one backend. Implemented for the query builder's dialects.
pub trait DdlDialect: SqlDialect + Sized {
    /// The backend's name, for messages.
    const NAME: &'static str;

    /// DDL can run inside the plan's transaction (MySQL commits it on its own).
    const TRANSACTIONAL_DDL: bool;

    /// Moving a table to another schema drops the grants on it (SQL Server `TRANSFER`).
    const MOVE_DROPS_GRANTS: bool = false;

    /// Renaming a table drops the grants on it (MySQL `RENAME TABLE`).
    const RENAME_DROPS_GRANTS: bool = false;

    /// The grants a rename or a move drops stay on the old name, and any table with that
    /// name gets them, also a table renamed to it in the same run (MySQL).
    const GRANTS_STAY_ON_OLD_NAME: bool = false;

    /// Rebuilding a table drops the grants on it (SQL Server `RebuildTable`: `DROP TABLE`,
    /// then `sp_rename` of the new table).
    const REBUILD_DROPS_GRANTS: bool = false;

    /// A text column in a key needs a `length`.
    const TEXT_KEY_NEEDS_LENGTH: bool = false;

    /// The longest `length` of a text column in a key.
    const MAX_KEY_LENGTH: Option<u32> = None;

    /// The longest `length` of a text column.
    const MAX_LENGTH: u32;

    /// The most digits for the fractions of a second of a time or timestamp.
    const MAX_PRECISION: u8;

    /// The biggest row `CREATE TABLE` accepts, as `mysql_row_bytes` counts it (MySQL).
    const MAX_ROW_BYTES: Option<u64> = None;

    /// The biggest index entry of a primary key, as [`DdlDialect::key_bytes`] counts it.
    /// MySQL refuses a bigger key. SQL Server creates it (a clustered index) with a
    /// warning, then refuses every row that doesn't fit.
    const MAX_PRIMARY_KEY_BYTES: Option<u64> = None;

    /// The same for a UNIQUE constraint (a nonclustered index on SQL Server).
    const MAX_UNIQUE_KEY_BYTES: Option<u64> = None;

    /// The same for the index a foreign key gets on its own columns (MySQL creates one).
    const MAX_FOREIGN_KEY_BYTES: Option<u64> = None;

    /// The bytes a column of type `ty` takes in an index entry, at its longest.
    fn key_bytes(_ty: SqlType) -> u64 {
        0
    }

    /// `ALTER COLUMN` is refused on a primary key column (SQL Server), so the key is
    /// dropped and added back around a type change. A UNIQUE constraint also blocks
    /// nullability changes, so it's dropped and added back around both.
    const KEY_COLUMNS_BLOCK_TYPE_CHANGE: bool = false;

    /// NULLs never count as repeated in a UNIQUE column, so any number of rows can have
    /// one (PostgreSQL, MySQL). SQL Server only allows one NULL.
    const UNIQUE_NULLS_DISTINCT: bool = true;

    /// A UNIQUE index may be the index a foreign key on the same columns needs, and then it
    /// can't be dropped while the key exists (MySQL). Those keys are dropped and added back
    /// around the drop.
    const UNIQUE_MAY_BACK_FOREIGN_KEYS: bool = false;

    /// A foreign key may point to the left part of an index, not only to a whole key
    /// (MySQL). Dropping a UNIQUE also takes those keys with it.
    const FK_MAY_REFERENCE_INDEX_PREFIX: bool = false;

    /// Changing a column's type or nullability writes the whole column again (SQL Server
    /// `ALTER COLUMN`, MySQL `MODIFY`), and a generated column doesn't survive that.
    const REWRITES_COLUMN: bool = false;

    /// Writing a column again also writes its default again, and the new type must hold a
    /// literal default (MySQL `MODIFY`, 1067 otherwise). A default the catalog hides is lost.
    const RESTATES_DEFAULT: bool = false;

    /// `DROP FOREIGN KEY` leaves the index the key had, with its name (MySQL), so that
    /// name stays taken on the table.
    const FOREIGN_KEY_LEAVES_INDEX: bool = false;

    /// Every `ADD FOREIGN KEY` copies the table (MySQL with `foreign_key_checks` on). So
    /// dropping and adding back keys costs a copy of their table, and a failed add leaves
    /// the key dropped (no transaction).
    const ADDING_FOREIGN_KEY_COPIES: bool = false;

    /// A column a foreign key uses, on either side, can't get or lose its identity while
    /// the key exists (MySQL), so the keys are dropped and added back around it.
    const FK_COLUMNS_BLOCK_IDENTITY_CHANGE: bool = false;

    /// The type of a column a generated column uses can't change (PostgreSQL, SQL Server).
    const GENERATED_BLOCKS_BASE_TYPE_CHANGE: bool = false;

    /// A foreign key's name only has to be free among the constraints of its table
    /// (PostgreSQL). On the others, among the schema's (SQL Server) or the database's (MySQL).
    const FK_NAMES_PER_TABLE: bool = false;

    /// Turning on the identity of a column gives the rows with 0 a new number (MySQL
    /// `MODIFY … AUTO_INCREMENT`, unless `sql_mode` has `NO_AUTO_VALUE_ON_ZERO`), so the
    /// plan checks for them first.
    const IDENTITY_RENUMBERS_ZERO: bool = false;

    /// A foreign key can't be renamed (MySQL). When a table rename changes the name of a
    /// key Canyon named after the table, the key is dropped before the renames and added
    /// back after them with the new name. On a column rename the key keeps its old name.
    const RENAMES_RECREATE_FOREIGN_KEYS: bool = false;

    /// Catalog type names (`NativeType::name`) that `to_logical` leaves as `Other` but that
    /// a `Param::Text` can be bound to, so a fill value can still be given for them.
    const TEXT_PARAM_TYPES: &'static [&'static str] = &[];

    /// The column type Canyon creates for `ty`.
    fn type_sql(ty: SqlType) -> Result<TypeSql, LowerError>;

    /// Maps a catalog type back to Canyon's types. `Other` when there's no mapping.
    fn to_logical(native: &NativeType) -> Logical;

    /// `true` for ops this backend can only do by rebuilding the table.
    fn needs_rebuild(_op: &Op) -> bool {
        false
    }

    /// `value` as an escaped string literal of this backend.
    fn text_literal(value: &str) -> String;

    /// The SQL after `DEFAULT` for a default read from this database.
    fn default_sql(w: &mut DdlWriter<Self>, default: &ColumnDefault) {
        match default {
            ColumnDefault::Expr { sql, .. } => w.catalog_sql(sql),
            ColumnDefault::Literal { value, .. } => w.literal(value),
        };
    }

    /// The statements for `op`, in order.
    fn lower(op: &Op, ctx: &Ctx<'_>) -> Result<Vec<Statement>, LowerError>;

    /// Runs on the migration's session before prechecks that read a row estimate, so the
    /// estimate is fresh (MySQL keeps `TABLE_ROWS` for a day by default). It changes the
    /// whole session.
    fn fresh_estimates() -> Option<&'static str> {
        None
    }

    /// Adds the foreign keys `keys` to `table` in one statement. Only called where
    /// `ADDING_FOREIGN_KEY_COPIES` is set (`render_ops`), so a dialect that sets it
    /// overrides this. The default writes each add on its own.
    fn add_foreign_keys(
        table: &QualifiedName,
        keys: &[&ForeignKey],
        ctx: &Ctx<'_>,
    ) -> Result<Vec<Statement>, LowerError> {
        let mut out = Vec::new();
        for key in keys {
            let op = Op::AddForeignKey {
                table: table.clone(),
                key: (*key).clone(),
            };
            out.extend(Self::lower(&op, ctx)?);
        }
        Ok(out)
    }

    /// `value` as a bound integer to compare with a column of any integer width.
    fn bigint_param(w: &mut DdlWriter<Self>, value: i64) {
        w.param(Param::BigInt(value));
    }

    /// One row with one `BIGINT` column: 1 when the data the check looks for is there, 0
    /// when not. For `RowCount` the rows up to 2, and for `RowEstimate` the estimated row
    /// count. For the checks that find names (`NameTaken`, `MaskedColumns`), rows of one
    /// text column `name`. `default_schema` is the schema of a name that has none.
    fn precheck(p: &Precheck, default_schema: &str) -> Statement {
        let mut w = DdlWriter::new();
        Self::precheck_sql(&mut w, p, default_schema);
        w.finish_with(true)
    }

    /// Writes the query of [`precheck`](Self::precheck) into `w`, numbering its parameters
    /// after the ones `w` already has, because the runner puts several in one statement.
    fn precheck_sql(w: &mut DdlWriter<Self>, p: &Precheck, default_schema: &str);

    /// One row with one `BIGINT` column: 1 when the migration lock was taken. It doesn't
    /// wait. The session that took the lock holds it until `unlock` or until the session ends.
    fn try_lock() -> Statement;

    /// Frees the lock `try_lock` took. Only after a `try_lock` that returned 1. Each
    /// backend answers something else (a bool on PostgreSQL, no rows on SQL Server, an int
    /// or NULL on MySQL), so don't read the answer, run it with `query_rows` or `execute`.
    fn unlock() -> Statement;

    /// The `model` of the newest snapshot, in one row. No row when there's no snapshot.
    fn latest_snapshot() -> Statement;
}

/// The table Canyon keeps its schema snapshots in.
pub(crate) const SNAPSHOT_TABLE: &str = "canyon_schema_snapshot";

/// The inner SELECT of the prechecks that are the same on every backend. `false` for the others.
pub(crate) fn exists_body<D: DdlDialect>(w: &mut DdlWriter<D>, p: &Precheck) -> bool {
    match p {
        Precheck::NonNull { columns, .. }
        | Precheck::Duplicates { columns, .. }
        | Precheck::UniqueDuplicates { columns, .. } => {
            debug_assert!(!columns.is_empty(), "a precheck needs at least one column");
        }
        Precheck::Orphans {
            columns,
            target_columns,
            ..
        } => {
            debug_assert!(!columns.is_empty(), "a precheck needs at least one column");
            debug_assert_eq!(
                columns.len(),
                target_columns.len(),
                "a foreign key pairs each column with a target column"
            );
        }
        Precheck::FilledOrphans { columns, .. } => {
            debug_assert!(
                columns
                    .iter()
                    .any(|(v, _)| !matches!(v, KeyValue::Column(_))),
                "a filled key needs at least one filled column"
            );
        }
        _ => {}
    }
    match p {
        Precheck::TableHasRows(t) => {
            w.raw("SELECT 1 FROM ").qualified(t);
        }
        Precheck::NonNull { table, columns } => {
            w.raw("SELECT 1 FROM ").qualified(table).raw(" WHERE ");
            for (i, c) in columns.iter().enumerate() {
                if i > 0 {
                    w.raw(" AND ");
                }
                w.ident(c).raw(" IS NOT NULL");
            }
        }
        Precheck::HasNulls { table, column } => {
            w.raw("SELECT 1 FROM ")
                .qualified(table)
                .raw(" WHERE ")
                .ident(column)
                .raw(" IS NULL");
        }
        Precheck::ZeroInKey { table, column } => {
            w.raw("SELECT 1 FROM ")
                .qualified(table)
                .raw(" WHERE ")
                .ident(column)
                .raw(" = 0");
        }
        Precheck::OutOfRange {
            table,
            column,
            min,
            max,
        } => {
            w.raw("SELECT 1 FROM ")
                .qualified(table)
                .raw(" WHERE ")
                .ident(column)
                .raw(" < ");
            D::bigint_param(w, *min);
            w.raw(" OR ").ident(column).raw(" > ");
            D::bigint_param(w, *max);
        }
        Precheck::Duplicates { table, columns } => {
            w.raw("SELECT 1 FROM ")
                .qualified(table)
                .raw(" GROUP BY ")
                .idents(columns)
                .raw(" HAVING COUNT(*) > 1");
        }
        // Where NULLs count as different, a row with a NULL in any column never collides
        Precheck::UniqueDuplicates { table, columns } => {
            w.raw("SELECT 1 FROM ").qualified(table);
            if D::UNIQUE_NULLS_DISTINCT {
                for (i, c) in columns.iter().enumerate() {
                    w.raw(if i == 0 { " WHERE " } else { " AND " })
                        .ident(c)
                        .raw(" IS NOT NULL");
                }
            }
            w.raw(" GROUP BY ")
                .idents(columns)
                .raw(" HAVING COUNT(*) > 1");
        }
        Precheck::Orphans {
            table,
            columns,
            target,
            target_columns,
        } => {
            w.raw("SELECT 1 FROM ")
                .qualified(table)
                .raw(" AS canyon_c WHERE ");
            for c in columns {
                w.raw("canyon_c.").ident(c).raw(" IS NOT NULL AND ");
            }
            w.raw("NOT EXISTS (SELECT 1 FROM ")
                .qualified(target)
                .raw(" AS canyon_p WHERE ");
            for (i, (c, t)) in columns.iter().zip(target_columns).enumerate() {
                if i > 0 {
                    w.raw(" AND ");
                }
                w.raw("canyon_p.").ident(t).raw(" = canyon_c.").ident(c);
            }
            w.raw(")");
        }
        Precheck::FilledOrphans {
            table,
            target,
            columns,
        } => {
            w.raw("SELECT 1 FROM ")
                .qualified(table)
                .raw(" AS canyon_c WHERE ");
            for (value, _) in columns {
                if let KeyValue::Column(c) = value {
                    w.raw("canyon_c.").ident(c).raw(" IS NOT NULL AND ");
                }
            }
            w.raw("NOT EXISTS (SELECT 1 FROM ")
                .qualified(target)
                .raw(" AS canyon_p WHERE ");
            for (i, (value, t)) in columns.iter().enumerate() {
                if i > 0 {
                    w.raw(" AND ");
                }
                w.raw("canyon_p.").ident(t).raw(" = ");
                match value {
                    KeyValue::Column(c) => {
                        w.raw("canyon_c.").ident(c);
                    }
                    KeyValue::Fill(v) => fill_param(w, v),
                    KeyValue::ColumnOrFill(c, v) => {
                        w.raw("COALESCE(canyon_c.").ident(c).raw(", ");
                        fill_param(w, v);
                        w.raw(")");
                    }
                }
            }
            w.raw(")");
        }
        // These are different on each backend, so each dialect writes them
        Precheck::LongerThan { .. }
        | Precheck::RowCount(_)
        | Precheck::RowEstimate(_)
        | Precheck::NameTaken { .. }
        | Precheck::MaskedColumns(_)
        | Precheck::NoReferencesGrant(_) => {
            return false;
        }
    }
    true
}

/// `(<column> IN (<names>) OR <column> LIKE <pattern> ESCAPE '!')`, the names a
/// `NameTaken` asks about (the `LIKE` part when they're numbered without a hash). `cast`
/// goes around the column and each name (PostgreSQL's catalogs use the type `name`).
pub(crate) fn names_match<D: DdlDialect>(
    w: &mut DdlWriter<D>,
    column: &'static str,
    names: &KeyNames,
    cast: Option<&'static str>,
) {
    // The column (`None`) or a bound value, with the cast when asked
    let text = |w: &mut DdlWriter<D>, value: Option<Param>| {
        if cast.is_some() {
            w.raw("CAST(");
        }
        match value {
            Some(value) => w.param(value),
            None => w.raw(column),
        };
        if let Some(ty) = cast {
            w.raw(" AS ").raw(ty).raw(")");
        }
    };
    w.raw("(");
    text(w, None);
    w.raw(" IN (");
    for (i, name) in names.exact().iter().enumerate() {
        if i > 0 {
            w.raw(", ");
        }
        text(w, Some(Param::Text(name.to_string())));
    }
    w.raw(")");
    if let Some(pattern) = names.like_pattern() {
        w.raw(" OR ");
        text(w, None);
        w.raw(" LIKE ");
        text(w, Some(Param::Text(pattern)));
        w.raw(" ESCAPE '!'");
    }
    w.raw(")");
}

/// A fill value to compare with a target column, which may have another integer width.
fn fill_param<D: DdlDialect>(w: &mut DdlWriter<D>, value: &Param) {
    match value {
        Param::SmallInt(v) => D::bigint_param(w, i64::from(*v)),
        Param::Int(v) => D::bigint_param(w, i64::from(*v)),
        Param::BigInt(v) => D::bigint_param(w, *v),
        other => {
            w.param(other.clone());
        }
    }
}

/// A length, bound as the `int` the databases' length functions return.
pub(crate) fn length_param(max_len: u32) -> Param {
    Param::Int(i32::try_from(max_len).unwrap_or(i32::MAX))
}

/// A request the planner should never make. We return it instead of panicking.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LowerError {
    NotForThisDialect(&'static str),
    MissingActual(String),
    DesiredTypeUnknown(String),
    /// The column is computed from others, and Canyon doesn't write it again.
    GeneratedColumn(String),
    UnsupportedType(SqlType),
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotForThisDialect(op) => write!(f, "`{op}` is not used by this database"),
            Self::MissingActual(what) => write!(f, "{what} is not in the database model"),
            Self::DesiredTypeUnknown(column) => write!(f, "column `{column}` has no Canyon type"),
            Self::GeneratedColumn(column) => write!(
                f,
                "column `{column}` is generated from other columns: Canyon doesn't change it"
            ),
            Self::UnsupportedType(ty) => {
                write!(f, "{ty:?} has no column type on this database yet")
            }
        }
    }
}

impl std::error::Error for LowerError {}

pub(crate) fn one<D: DdlDialect>(w: DdlWriter<D>) -> Result<Vec<Statement>, LowerError> {
    Ok(vec![w.finish()])
}

pub(crate) fn known(column: &ColumnDef) -> Result<SqlType, LowerError> {
    match &column.ty {
        Logical::Known(ty) => Ok(*ty),
        Logical::Other(_) => Err(LowerError::DesiredTypeUnknown(column.name.to_string())),
    }
}

/// The type a desired column asks for.
pub(crate) fn desired_type<D: DdlDialect>(column: &ColumnDef) -> Result<TypeSql, LowerError> {
    D::type_sql(known(column)?)
}

/// The column's type as the database has it, so a change that writes the column again
/// keeps a "compatible" type as it is.
#[cfg(any(feature = "mssql", feature = "mysql"))]
pub(crate) fn actual_type<D: DdlDialect>(column: &ColumnDef) -> Result<TypeSql, LowerError> {
    match &column.ty {
        Logical::Known(ty) => D::type_sql(*ty),
        Logical::Other(native) => Ok(TypeSql::from_catalog(&native.raw)),
    }
}

#[cfg(any(feature = "mssql", feature = "mysql"))]
pub(crate) fn actual_column<'a>(
    ctx: &'a Ctx<'_>,
    table: &QualifiedName,
    column: &Ident,
) -> Result<(&'a TableDef, &'a ColumnDef), LowerError> {
    ctx.actual_column(table, column)
        .ok_or_else(|| LowerError::MissingActual(format!("column {table}.{column}")))
}

/// `actual` the way a statement that changes its type to `new_type` must write it again:
/// - The collation only for text (SQL Server refuses `COLLATE` on an `int`).
/// - A `CURRENT_TIMESTAMP` default and `ON UPDATE` move to the timestamp's new precision
///   (MySQL wants one precision in the whole column). `ON UPDATE` is dropped on any other
///   type (MySQL only allows it on timestamps).
/// - The comment and the rest as they are.
pub(crate) fn restated(actual: &ColumnDef, new_type: SqlType) -> ColumnDef {
    let precision = match new_type {
        SqlType::Timestamp { precision } => Some(precision),
        _ => None,
    };
    let mut column = actual.clone();
    column.ty = Logical::Known(new_type);
    if !matches!(new_type, SqlType::Text { .. }) {
        column.extra.collation = None;
    }
    column.extra.on_update = actual
        .extra
        .on_update
        .as_ref()
        .and(precision)
        .map(current_timestamp);
    if let (Some(ColumnDefault::Expr { constraint, sql }), Some(precision)) =
        (&actual.default, precision)
        && is_current_timestamp(sql.as_str())
    {
        column.default = Some(ColumnDefault::Expr {
            constraint: constraint.clone(),
            sql: current_timestamp(precision),
        });
    }
    column
}

/// `CURRENT_TIMESTAMP` or `CURRENT_TIMESTAMP(n)`, as the catalogs show it.
pub(crate) fn is_current_timestamp(sql: &str) -> bool {
    const KEYWORD: &str = "CURRENT_TIMESTAMP";
    let Some(rest) = sql
        .get(..KEYWORD.len())
        .filter(|head| head.eq_ignore_ascii_case(KEYWORD))
        .map(|_| &sql[KEYWORD.len()..])
    else {
        return false;
    };
    rest.is_empty()
        || rest
            .strip_prefix('(')
            .and_then(|r| r.strip_suffix(')'))
            .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
}

/// `CURRENT_TIMESTAMP` with `precision` digits for the fractions of a second, written the
/// way MySQL shows it.
fn current_timestamp(precision: u8) -> CatalogSql {
    CatalogSql::new(match precision {
        0 => "CURRENT_TIMESTAMP".to_owned(),
        p => format!("CURRENT_TIMESTAMP({p})"),
    })
}

/// Writing a generated column again would turn it into a plain one (MySQL) or fail (SQL Server).
#[cfg(any(feature = "mssql", feature = "mysql"))]
pub(crate) fn rewritable(column: &ColumnDef) -> Result<(), LowerError> {
    if column.extra.generated {
        Err(LowerError::GeneratedColumn(column.name.to_string()))
    } else {
        Ok(())
    }
}

#[cfg_attr(not(any(feature = "postgres", feature = "mssql")), allow(dead_code))]
pub(crate) fn add_primary_key<D: DdlDialect>(
    table: &QualifiedName,
    key: &PrimaryKey,
) -> DdlWriter<D> {
    let name = pk_name_of(table, key);
    let mut w = DdlWriter::new();
    w.raw("ALTER TABLE ")
        .qualified(table)
        .raw(" ADD CONSTRAINT ")
        .ident(&name)
        .raw(" PRIMARY KEY (")
        .idents(&key.columns)
        .raw(")");
    w
}

/// `ALTER TABLE … ADD CONSTRAINT … UNIQUE (…)`, the same on the three backends.
pub(crate) fn add_unique<D: DdlDialect>(table: &QualifiedName, key: &UniqueKey) -> DdlWriter<D> {
    let mut w = DdlWriter::new();
    w.raw("ALTER TABLE ")
        .qualified(table)
        .raw(" ADD CONSTRAINT ")
        .ident(&uq_name_of(table, key))
        .raw(" UNIQUE (")
        .idents(&key.columns)
        .raw(")");
    w
}

/// `, CONSTRAINT … UNIQUE (…)` for each UNIQUE of the table, inside a `CREATE TABLE`.
pub(crate) fn inline_uniques<D: DdlDialect>(w: &mut DdlWriter<D>, table: &TableDef) {
    for key in &table.unique_keys {
        w.raw(", CONSTRAINT ")
            .ident(&uq_name_of(&table.name, key))
            .raw(" UNIQUE (")
            .idents(&key.columns)
            .raw(")");
    }
}

/// `UPDATE … SET column = value WHERE column IS NULL`, with the value bound.
pub(crate) fn fill_column<D: DdlDialect>(
    table: &QualifiedName,
    column: &Ident,
    value: &Param,
) -> DdlWriter<D> {
    let mut w = DdlWriter::new();
    w.raw("UPDATE ")
        .qualified(table)
        .raw(" SET ")
        .ident(column)
        .raw(" = ")
        .param(value.clone())
        .raw(" WHERE ")
        .ident(column)
        .raw(" IS NULL");
    w
}

pub(crate) fn add_foreign_key<D: DdlDialect>(
    table: &QualifiedName,
    name: &Ident,
    key: &ForeignKey,
    ref_table: &QualifiedName,
) -> DdlWriter<D> {
    let mut w = DdlWriter::new();
    w.raw("ALTER TABLE ").qualified(table).raw(" ");
    foreign_key_clause(&mut w, name, key, ref_table);
    w
}

/// `ADD CONSTRAINT <name> FOREIGN KEY (…) REFERENCES <ref_table> (…)`.
pub(crate) fn foreign_key_clause<D: DdlDialect>(
    w: &mut DdlWriter<D>,
    name: &Ident,
    key: &ForeignKey,
    ref_table: &QualifiedName,
) {
    w.raw("ADD CONSTRAINT ")
        .ident(name)
        .raw(" FOREIGN KEY (")
        .idents(&key.columns)
        .raw(") REFERENCES ")
        .qualified(ref_table)
        .raw(" (")
        .idents(&key.ref_columns)
        .raw(")");
}

#[cfg_attr(not(any(feature = "postgres", feature = "mssql")), allow(dead_code))]
pub(crate) fn drop_constraint<D: DdlDialect>(table: &QualifiedName, name: &Ident) -> DdlWriter<D> {
    let mut w = DdlWriter::new();
    w.raw("ALTER TABLE ")
        .qualified(table)
        .raw(" DROP CONSTRAINT ")
        .ident(name);
    w
}

/// The name the primary key of `actual` (the table `from`) gets once the table is called
/// `to`, when it has the name Canyon gives it: (name now, new name).
#[cfg_attr(not(any(feature = "postgres", feature = "mssql")), allow(dead_code))]
pub(crate) fn renamed_primary_key(
    actual: Option<&TableDef>,
    from: &QualifiedName,
    to: &QualifiedName,
) -> Option<(Ident, Ident)> {
    let name = actual?.primary_key.as_ref()?.name.clone()?;
    let new = pk_name_after(&name, from, to);
    (new != name).then_some((name, new))
}

impl crate::model::Backs {
    /// The keys a new foreign key can point to, on the dialect `D`.
    pub(crate) fn adding<D: DdlDialect>() -> Self {
        if D::FK_MAY_REFERENCE_INDEX_PREFIX {
            Self::Ordered
        } else {
            Self::Exact
        }
    }

    /// The keys a foreign key the database has may be using, on the dialect `D`. Dropping
    /// one of them needs the foreign key gone first.
    pub(crate) fn dropping<D: DdlDialect>() -> Self {
        if D::FK_MAY_REFERENCE_INDEX_PREFIX {
            Self::OrderedPrefix
        } else {
            Self::Exact
        }
    }
}

/// The keys of `table` that the rename `op` gives a new name, the way the dialect `D`
/// renames them. `op` is a `RenameTable` or a `RenameColumn`, any other op renames none.
/// `actual` is the database as it is when the op runs.
pub(crate) fn followed_by<D: DdlDialect>(actual: &SchemaModel, op: &Op) -> Vec<FollowedKey> {
    followed_with(actual, op, Follow::of::<D>())
}

/// [`followed_by`], with the dialect's rules given.
pub(crate) fn followed_with(actual: &SchemaModel, op: &Op, follow: Follow) -> Vec<FollowedKey> {
    match op {
        Op::RenameTable {
            from,
            to,
            names_taken,
        } => {
            let to = QualifiedName {
                schema: from.schema.clone(),
                name: to.clone(),
            };
            followed_keys(actual, from, Renamed::Table(&to), follow, names_taken)
        }
        Op::RenameColumn {
            table,
            from,
            to,
            names_taken,
        } => followed_keys(
            actual,
            table,
            Renamed::Column { from, to },
            follow,
            names_taken,
        ),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CatalogSql, ColumnExtra, TableDef};

    #[test]
    fn which_keys_hold_a_foreign_key_per_backend() {
        use crate::model::Backs;
        use canyon_core::query::querybuilder::syntax::dialect as d;
        #[cfg(feature = "postgres")]
        assert_eq!(
            (
                Backs::adding::<d::PgDialect>(),
                Backs::dropping::<d::PgDialect>()
            ),
            (Backs::Exact, Backs::Exact)
        );
        #[cfg(feature = "mssql")]
        assert_eq!(
            (Backs::adding::<d::MsSql>(), Backs::dropping::<d::MsSql>()),
            (Backs::Exact, Backs::Exact)
        );
        #[cfg(feature = "mysql")]
        assert_eq!(
            (Backs::adding::<d::MySql>(), Backs::dropping::<d::MySql>()),
            (Backs::Ordered, Backs::OrderedPrefix)
        );
    }

    /// `#[canyon_entity]` checks the same limits at compile time, with its own copy of them.
    fn limits_agree<D: DdlDialect>(limits: canyon_entities::schema_codegen::BackendLimits) {
        assert_eq!(limits.backends, [D::NAME]);
        assert_eq!(limits.text_key_needs_length, D::TEXT_KEY_NEEDS_LENGTH);
        assert_eq!(limits.key_length, D::MAX_KEY_LENGTH);
        assert_eq!(limits.length, D::MAX_LENGTH);
        assert_eq!(limits.precision, D::MAX_PRECISION);
    }

    #[test]
    fn entity_macro_limits_match_the_dialects() {
        use canyon_entities::schema_codegen::{BackendLimits, MAX_IDENT_LEN};
        assert_eq!(MAX_IDENT_LEN, crate::model::MAX_IDENT_LEN);
        #[cfg(feature = "postgres")]
        limits_agree::<canyon_core::query::querybuilder::syntax::dialect::PgDialect>(
            BackendLimits::from_enabled(true, false, false),
        );
        #[cfg(feature = "mssql")]
        limits_agree::<canyon_core::query::querybuilder::syntax::dialect::MsSql>(
            BackendLimits::from_enabled(false, true, false),
        );
        #[cfg(feature = "mysql")]
        limits_agree::<canyon_core::query::querybuilder::syntax::dialect::MySql>(
            BackendLimits::from_enabled(false, false, true),
        );
    }

    /// NULLs never collide in a UNIQUE on PostgreSQL and MySQL, so those rows don't count
    /// there. SQL Server only allows one NULL, so they count.
    #[cfg(all(feature = "postgres", feature = "mssql", feature = "mysql"))]
    #[test]
    fn unique_duplicates_skip_nulls_where_they_never_collide() {
        use canyon_core::query::querybuilder::syntax::dialect::{MsSql, MySql, PgDialect};
        let p = Precheck::UniqueDuplicates {
            table: QualifiedName::parse("t").unwrap(),
            columns: vec![Ident::new("a").unwrap(), Ident::new("b").unwrap()],
        };
        for sql in [
            PgDialect::precheck(&p, "public").sql,
            MySql::precheck(&p, "db").sql,
        ] {
            assert!(
                sql.contains(" WHERE \"a\" IS NOT NULL AND \"b\" IS NOT NULL GROUP BY ")
                    || sql.contains(" WHERE `a` IS NOT NULL AND `b` IS NOT NULL GROUP BY "),
                "{sql}"
            );
        }
        let sql = MsSql::precheck(&p, "dbo").sql;
        assert!(!sql.contains("IS NOT NULL"), "{sql}");
        // The check of the primary key stays as it was
        let pk = Precheck::Duplicates {
            table: QualifiedName::parse("t").unwrap(),
            columns: vec![Ident::new("a").unwrap()],
        };
        assert!(
            !PgDialect::precheck(&pk, "public")
                .sql
                .contains("IS NOT NULL")
        );
    }

    fn stamp(default: &str, on_update: Option<&str>) -> ColumnDef {
        let mut column = TableDef::builder("T", "t")
            .column("ts", SqlType::Timestamp { precision: 6 }, true)
            .build()
            .unwrap()
            .columns
            .remove(0);
        column.default = Some(ColumnDefault::Expr {
            constraint: None,
            sql: CatalogSql::new(default),
        });
        column.extra = ColumnExtra {
            collation: Some(CatalogSql::new("latin1_bin")),
            comment: Some("kept".into()),
            on_update: on_update.map(CatalogSql::new),
            ..ColumnExtra::default()
        };
        column
    }

    fn default_sql(c: &ColumnDef) -> Option<&str> {
        match &c.default {
            Some(ColumnDefault::Expr { sql, .. }) => Some(sql.as_str()),
            _ => None,
        }
    }

    #[test]
    fn a_new_timestamp_precision_moves_current_timestamp_along() {
        let actual = stamp("CURRENT_TIMESTAMP(6)", Some("CURRENT_TIMESTAMP(6)"));
        let to3 = restated(&actual, SqlType::Timestamp { precision: 3 });
        assert_eq!(default_sql(&to3), Some("CURRENT_TIMESTAMP(3)"));
        assert_eq!(
            to3.extra.on_update.unwrap().as_str(),
            "CURRENT_TIMESTAMP(3)"
        );
        let to0 = restated(&actual, SqlType::Timestamp { precision: 0 });
        assert_eq!(default_sql(&to0), Some("CURRENT_TIMESTAMP"));
        let legacy = stamp("CURRENT_TIMESTAMP", Some("CURRENT_TIMESTAMP"));
        let to6 = restated(&legacy, SqlType::Timestamp { precision: 6 });
        assert_eq!(default_sql(&to6), Some("CURRENT_TIMESTAMP(6)"));
        assert_eq!(
            to6.extra.on_update.unwrap().as_str(),
            "CURRENT_TIMESTAMP(6)"
        );
    }

    #[test]
    fn other_types_keep_what_they_can_hold() {
        let actual = stamp("CURRENT_TIMESTAMP(6)", Some("CURRENT_TIMESTAMP(6)"));
        let text = restated(&actual, SqlType::Text { max_len: Some(40) });
        assert_eq!(
            default_sql(&text),
            Some("CURRENT_TIMESTAMP(6)"),
            "the dialect decides"
        );
        assert_eq!(text.extra.on_update, None);
        assert!(text.extra.collation.is_some());
        let int = restated(&actual, SqlType::BigInt);
        assert_eq!(int.extra.collation, None);
        assert_eq!(int.extra.comment.as_deref(), Some("kept"));
        assert_eq!(int.ty, Logical::Known(SqlType::BigInt));
        let plain = stamp("now()", None);
        let to3 = restated(&plain, SqlType::Timestamp { precision: 3 });
        assert_eq!(default_sql(&to3), Some("now()"));
        assert_eq!(to3.extra.on_update, None);
    }

    #[test]
    fn current_timestamp_forms() {
        for (sql, expected) in [
            ("CURRENT_TIMESTAMP", true),
            ("CURRENT_TIMESTAMP(6)", true),
            ("current_timestamp(3)", true),
            ("CURRENT_TIMESTAMP()", true),
            ("CURRENT_TIMESTAMP(6) + INTERVAL 1 DAY", false),
            ("now(6)", false),
            ("CURRENT_TIMESTAMPX", false),
            ("", false),
        ] {
            assert_eq!(is_current_timestamp(sql), expected, "{sql}");
        }
    }
}
