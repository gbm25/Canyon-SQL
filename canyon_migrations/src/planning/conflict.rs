//! Everything that stops a plan, and the lines a plan shows without stopping.

use crate::dialect::NAME_TRIES;
use crate::model::MAX_IDENT_LEN;
use crate::model::{
    ColumnDef, Ident, Logical, ModelError, QualifiedName, sql_type_words, type_words,
};
use crate::op::Op;
use canyon_core::types::SqlType;
use std::fmt;

/// The `#[canyon_sql::main]` flag that asks the open questions. The messages name it.
pub(crate) const ANSWER_FLAG: &str = "--canyon-interactive";

fn names(list: &[Ident]) -> String {
    list.iter()
        .map(|i| format!("`{i}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Which limit a column goes over. The numbers are the backend's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Limit {
    /// `length = 0`.
    ZeroLength,
    /// A text key column without `length`.
    TextKeyNeedsLength,
    /// The longest `length` of a text key column.
    KeyLength(u32),
    /// The longest `length` of a text column.
    Length(u32),
    /// The most digits for the fractions of a second.
    Precision(u8),
}

/// A column type the way an error shows it: Canyon's spelling of it for this backend, and
/// the Rust field type for it when Canyon maps that type.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShownType {
    /// The type as Canyon writes it for this backend (`integer`, `nvarchar(50)`,
    /// `tinyint(1)`), or as the database shows a type Canyon doesn't map.
    pub(crate) sql: String,
    /// Canyon's type. `None` for a type Canyon doesn't map.
    pub(crate) ty: Option<SqlType>,
    /// The column accepts NULL, so the field is an `Option`.
    pub(crate) nullable: bool,
}

impl ShownType {
    /// `sql` as the backend writes it, Canyon's type (`None` when Canyon doesn't map it),
    /// and whether the column accepts NULL.
    ///
    /// ```
    /// use canyon_core::types::SqlType;
    /// use canyon_migrations::planning::ShownType;
    ///
    /// let t = ShownType::new("bigint", Some(SqlType::BigInt), true);
    /// assert_eq!(t.to_string(), "`bigint` (Rust `Option<i64>`)");
    /// ```
    pub fn new(sql: impl Into<String>, ty: Option<SqlType>, nullable: bool) -> Self {
        Self {
            sql: sql.into(),
            ty,
            nullable,
        }
    }

    /// The Rust field type, with `Option` when the column accepts NULL.
    fn field(&self, rust: &str) -> String {
        if self.nullable {
            format!("Option<{rust}>")
        } else {
            rust.to_owned()
        }
    }
}

impl fmt::Display for ShownType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}`", self.sql)?;
        match self.ty {
            Some(ty) => write!(f, " (Rust `{}`)", self.field(ty.rust_type())),
            None => Ok(()),
        }
    }
}

/// The attribute a field needs, besides its type, to get `ty`: its `length`, or a
/// `precision` other than the default.
fn type_attribute(ty: SqlType) -> Option<String> {
    match ty {
        SqlType::Text { max_len: Some(n) } => Some(format!("#[canyon_column(length = {n})]")),
        SqlType::Time { precision } | SqlType::Timestamp { precision }
            if precision != SqlType::DEFAULT_PRECISION =>
        {
            Some(format!("#[canyon_column(precision = {precision})]"))
        }
        _ => None,
    }
}

/// A desired model we can't turn into a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelIssue {
    Model(ModelError),
    CaseCollision {
        first: QualifiedName,
        second: QualifiedName,
    },
    /// Two columns of one table whose names only differ in case.
    ColumnCaseCollision {
        table: QualifiedName,
        first: Ident,
        second: Ident,
    },
    ForeignKeyTarget {
        table: QualifiedName,
        column: Ident,
        target: QualifiedName,
        target_column: Ident,
    },
    /// A foreign key column whose type isn't the type of the column it points to.
    /// `column_type` is the field's type, and `target_type` the target's: its field's type,
    /// or the database column's type when the target's entity isn't in this run (an
    /// entity of another crate).
    ForeignKeyType {
        table: QualifiedName,
        column: Ident,
        column_type: ShownType,
        target: QualifiedName,
        target_column: Ident,
        target_type: ShownType,
    },
    ForeignKeyNotKey {
        table: QualifiedName,
        columns: Vec<Ident>,
        target: QualifiedName,
    },
    DuplicateForeignKeyName {
        name: Ident,
        first: QualifiedName,
        second: QualifiedName,
    },
    /// Two UNIQUE constraints that Canyon names get the same name in one schema.
    DuplicateUniqueName {
        name: Ident,
        first: QualifiedName,
        second: QualifiedName,
    },
    /// A column over a limit of `database`.
    Limit {
        table: QualifiedName,
        column: Ident,
        limit: Limit,
        database: &'static str,
    },
    RowTooLarge {
        table: QualifiedName,
        bytes: u64,
        max: u64,
        database: &'static str,
    },
    /// A key of more than one column whose index entry can be longer than `database` allows.
    KeyTooLong {
        table: QualifiedName,
        columns: Vec<Ident>,
        bytes: u64,
        max: u64,
        database: &'static str,
    },
    /// A primary key column that allows NULL.
    NullableKey {
        table: QualifiedName,
        column: Ident,
    },
    /// A schema written like the default one, but in other case.
    SchemaCase {
        schema: Ident,
        default: String,
    },
}

impl fmt::Display for ModelIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(e) => write!(f, "{e}."),
            Self::CaseCollision { first, second } => write!(
                f,
                "tables `{first}` and `{second}` only differ in case.\n     SQL Server and MySQL on Windows/macOS treat them as one table. Rename one of them."
            ),
            Self::ColumnCaseCollision {
                table,
                first,
                second,
            } => write!(
                f,
                "columns `{first}` and `{second}` of `{table}` only differ in case.\n     MySQL, and SQL Server with its default collation, treat them as one column. Rename one of them."
            ),
            Self::ForeignKeyTarget {
                table,
                column,
                target,
                target_column,
            } => write!(
                f,
                "{table}: `{column}` references `{target}.{target_column}`, which is neither an entity nor a table in the database.\n     Check `foreign_key(references = ...)`."
            ),
            Self::ForeignKeyType {
                table,
                column,
                column_type,
                target,
                target_column,
                target_type,
            } => {
                write!(
                    f,
                    "{table}: `{column}` is {column_type}, but the column it references, `{target}.{target_column}`, is {target_type}.\n     "
                )?;
                match (column_type.ty, target_type.ty) {
                    (Some(field), Some(wanted)) if field.rust_type() != wanted.rust_type() => {
                        let rust = column_type.field(wanted.rust_type());
                        match type_attribute(wanted) {
                            Some(attr) => write!(f, "Change `{column}` to `{rust}` with `{attr}`."),
                            None => write!(f, "Change `{column}` to `{rust}`."),
                        }
                    }
                    (Some(SqlType::Text { .. }), Some(_)) => {
                        f.write_str("Use the same `length` on both fields.")
                    }
                    (Some(SqlType::Time { .. } | SqlType::Timestamp { .. }), Some(_)) => {
                        f.write_str("Use the same `precision` on both fields.")
                    }
                    _ => f.write_str("Use the same type on both fields."),
                }
            }
            Self::ForeignKeyNotKey {
                table,
                columns,
                target,
            } => write!(
                f,
                "{table}: the foreign key ({}) must reference the primary key of `{target}`, a column marked `#[canyon_column(unique)]`, or columns with a UNIQUE constraint in the database.\n     Point it at the key column(s), or mark the target field `#[canyon_column(unique)]`.",
                names(columns)
            ),
            Self::DuplicateForeignKeyName {
                name,
                first,
                second,
            } => write!(
                f,
                "foreign keys on `{first}` and `{second}` both get the name `{name}`.\n     SQL Server and MySQL need it unique in the schema. Rename one of the tables or columns."
            ),
            Self::DuplicateUniqueName {
                name,
                first,
                second,
            } => write!(
                f,
                "UNIQUE constraints on `{first}` and `{second}` both get the name `{name}`.\n     Canyon keeps these names unique in the schema, as PostgreSQL and SQL Server need. Rename one of the tables or columns."
            ),
            Self::Limit {
                table,
                column,
                limit,
                database,
            } => match limit {
                Limit::ZeroLength => write!(f, "{table}.{column}: `length` must be at least 1."),
                Limit::TextKeyNeedsLength => write!(
                    f,
                    "{table}.{column}: a text key needs `length` on {database}."
                ),
                Limit::KeyLength(max) => write!(
                    f,
                    "{table}.{column}: text keys are limited to {max} characters on {database}."
                ),
                Limit::Length(max) => write!(
                    f,
                    "{table}.{column}: `length` is limited to {max} on {database}; use `String` without `length`."
                ),
                Limit::Precision(max) => write!(
                    f,
                    "{table}.{column}: `precision` is limited to {max} on {database}."
                ),
            },
            Self::RowTooLarge {
                table,
                bytes,
                max,
                database,
            } => write!(
                f,
                "{table}: a row can take {bytes} bytes, {database}'s limit is {max}.\n     Lower some `length` values, or use `String` without `length` for long text."
            ),
            Self::KeyTooLong {
                table,
                columns,
                bytes,
                max,
                database,
            } => write!(
                f,
                "{table}: the key on ({}) can take {bytes} bytes, {database}'s limit for it is {max}.\n     Lower the `length` of its text columns.",
                names(columns)
            ),
            Self::NullableKey { table, column } => write!(
                f,
                "{table}: `{column}` is in the primary key, so it can't be nullable.\n     Use a type that isn't an `Option` for that field."
            ),
            Self::SchemaCase { schema, default } => write!(
                f,
                "schema `{schema}` only differs in case from the default schema `{default}`.\n     Write it as `{default}`, or leave `schema` out."
            ),
        }
    }
}

/// Why Canyon can't drop a foreign key and add it back the same.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotRestorable {
    /// It has options Canyon doesn't write (`ON DELETE CASCADE`, `DEFERRABLE`, ...).
    /// `managed` means its table has an entity, so Canyon would add it back without them.
    Options { options: String, managed: bool },
    /// The connection has no right to alter its table.
    NoAlter,
    /// `target.target_column` changes type, but the key's `column`, on a table Canyon
    /// doesn't manage, keeps the old type, so the database won't accept the key back. We
    /// compare the types, so a PostgreSQL `int` key to a `bigint` is refused too, even
    /// though PostgreSQL would accept it.
    TypeChange {
        column: Ident,
        target: QualifiedName,
        target_column: Ident,
    },
    /// It points to `target (columns)`, the left part of a key (MySQL 8.0 accepts that), but
    /// MySQL only adds a foreign key back on a whole key, with its columns in the same order.
    NotOnAWholeKey {
        target: QualifiedName,
        columns: Vec<Ident>,
    },
}

/// Something that stops a plan until the user decides or fixes it.
// There are few conflicts and they don't live long, so an `Op` inline is simpler than a `Box`
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Conflict {
    InvalidModel(ModelIssue),
    AmbiguousTableRename {
        old: QualifiedName,
        candidates: Vec<QualifiedName>,
    },
    AmbiguousColumnRename {
        table: QualifiedName,
        removed: Vec<ColumnDef>,
        added: Vec<ColumnDef>,
    },
    /// Renames that take each other's names (a swap, or a longer cycle).
    RenameCycle {
        tables: Vec<QualifiedName>,
    },
    /// A rename onto the name of a table that stays.
    RenameTargetTaken {
        old: QualifiedName,
        new: QualifiedName,
    },
    /// A column rename onto the name of a column the table already has.
    ColumnRenameTargetTaken {
        table: QualifiedName,
        old: Ident,
        new: Ident,
    },
    Destructive {
        op: Op,
    },
    NotNullOnTableWithRows {
        table: QualifiedName,
        column: Ident,
    },
    NullsBlockNotNull {
        table: QualifiedName,
        column: Ident,
    },
    ValuesOutOfRange {
        table: QualifiedName,
        column: Ident,
        to: SqlType,
    },
    ValuesTooLong {
        table: QualifiedName,
        column: Ident,
        max_len: u32,
    },
    DuplicateKeyValues {
        table: QualifiedName,
        columns: Vec<Ident>,
    },
    /// Rows with the same value block a new UNIQUE constraint.
    DuplicateUniqueValues {
        table: QualifiedName,
        columns: Vec<Ident>,
    },
    /// MySQL: rows have 0 in the column that becomes `AUTO_INCREMENT`, and MySQL gives
    /// them a new number (or fails when that number is taken).
    ZeroInIdentity {
        table: QualifiedName,
        column: Ident,
    },
    /// A fill would write one value into the empty rows of a column a UNIQUE uses.
    FillBreaksUnique {
        table: QualifiedName,
        column: Ident,
    },
    /// A primary key the plan drops or moves is the target of a foreign key the plan
    /// keeps (one Canyon doesn't manage). Adding the key back would fail.
    KeyReferenced {
        table: QualifiedName,
        columns: Vec<Ident>,
        referenced_by: QualifiedName,
    },
    /// The name of a new UNIQUE, and every name Canyon tries after it, are taken in the
    /// database. Canyon tries `_2_ukey`, `_3_ukey`, ... up to the name length limit, or up
    /// to `_9_ukey` for names cut with a hash. A name is taken by another key, or by an
    /// object the model can't see: on PostgreSQL any relation of the schema, on SQL Server
    /// any object of the schema, and on any backend an index of the table.
    UniqueNameTaken {
        table: QualifiedName,
        name: Ident,
    },
    /// The same for a new foreign key: `name` and every name Canyon tries after it are
    /// taken by other constraints. On PostgreSQL by constraints of the table, on SQL Server
    /// by any object of the schema, and on MySQL by foreign keys of the database.
    ForeignKeyNameTaken {
        table: QualifiedName,
        name: Ident,
    },
    /// A UNIQUE constraint the plan drops is the target of a foreign key the plan keeps
    /// (one Canyon doesn't manage). The database refuses the drop.
    UniqueReferenced {
        table: QualifiedName,
        columns: Vec<Ident>,
        referenced_by: QualifiedName,
    },
    /// The plan has to drop the foreign key `name` of `table` (to change what it uses),
    /// and Canyon can't do it safely. See [`NotRestorable`].
    ForeignKeyNotRestorable {
        table: QualifiedName,
        name: Ident,
        reason: NotRestorable,
    },
    /// MySQL: the plan changes what the foreign key `name` of `referenced_by` points to
    /// (`columns` of `table`), and the privilege views hid that key, because the login has
    /// no right on `referenced_by`. We found it in `INNODB_FOREIGN`. The run would fail in
    /// the middle.
    HiddenForeignKey {
        table: QualifiedName,
        columns: Vec<Ident>,
        name: Ident,
        referenced_by: QualifiedName,
    },
    /// SQL Server rebuilds `table`, and a foreign key of `referenced_by` points to columns
    /// that are neither its primary key nor one of its UNIQUE constraints (a unique index).
    /// The rebuild loses the index, and the key can't be added back.
    RebuildLosesKey {
        table: QualifiedName,
        columns: Vec<Ident>,
        referenced_by: QualifiedName,
    },
    /// SQL Server rebuilds `table` (a new table, with the rows copied), and Canyon's login
    /// can't read the real values of its masked `columns` (no `UNMASK` on them). The copy
    /// would keep the masked values for good.
    RebuildCopiesMasks {
        table: QualifiedName,
        columns: Vec<Ident>,
    },
    OrphanRows {
        table: QualifiedName,
        columns: Vec<Ident>,
        target: QualifiedName,
    },
    LargeRebuild {
        table: QualifiedName,
        estimated_rows: u64,
    },
    /// The plan drops foreign keys of `table` and adds them back (a rename, a type change
    /// or a key change needs it), and MySQL copies the table to add them. The table has
    /// more rows than `rebuild_confirm_rows`, so we ask first. A new key from the code
    /// doesn't ask.
    LargeKeyCopy {
        table: QualifiedName,
        estimated_rows: u64,
    },
    /// `op` is the `describe()` text of the op.
    GeneratedColumn {
        table: QualifiedName,
        column: Ident,
        op: String,
    },
    GeneratedColumnDependency {
        table: QualifiedName,
        column: Ident,
        generated: Vec<Ident>,
    },
    DependedOnByGenerated {
        table: QualifiedName,
        column: Ident,
        generated: Vec<Ident>,
    },
    /// The column's default is a value `to` can't hold, and changing the type writes the
    /// default again. MySQL would refuse it in the middle of the run.
    DefaultDoesntFit {
        table: QualifiedName,
        column: Ident,
        default: String,
        to: SqlType,
    },
    /// The column has a default the database doesn't show (MySQL 8.0.16 on `longtext`),
    /// and `op` (its `describe()` text) writes the column again without it.
    HiddenDefault {
        table: QualifiedName,
        column: Ident,
        op: String,
    },
    /// The value in the decisions for the existing rows doesn't fit the column's type.
    FillValueType {
        table: QualifiedName,
        column: Ident,
        expected: Logical,
    },
    /// NULLs block NOT NULL on a column whose type no fill value can be bound to.
    FillByHand {
        table: QualifiedName,
        column: Ident,
        column_type: Logical,
    },
    /// The planner broke its own rules. It's a bug, not something the user can decide.
    Internal(String),
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidModel(issue) => write!(f, "{issue}"),
            Self::AmbiguousTableRename { old, candidates } => {
                let list: Vec<String> = candidates.iter().map(|c| format!("`{c}`")).collect();
                write!(
                    f,
                    "table `{old}` may have been renamed: {} could be its new name.\n     Run the app with `{ANSWER_FLAG}` to choose, or do it in two runs.",
                    list.join(" or ")
                )
            }
            Self::AmbiguousColumnRename {
                table,
                removed,
                added,
            } => {
                let fmt_cols = |cols: &[ColumnDef]| {
                    cols.iter()
                        .map(|c| format!("`{}` ({})", c.name, type_words(&c.ty)))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                write!(
                    f,
                    "{table}: column {} was removed and {} was added.\n     Is it a rename? Run the app with `{ANSWER_FLAG}` to choose, or do it in two steps.",
                    fmt_cols(removed),
                    fmt_cols(added)
                )
            }
            Self::RenameCycle { tables } => {
                let list: Vec<String> = tables.iter().map(|t| format!("`{t}`")).collect();
                let what = if tables.len() == 2 {
                    "swap names"
                } else {
                    "take each other's names"
                };
                write!(
                    f,
                    "tables {} {what}. Canyon can't do that in one run.\n     Rename one of them to a temporary name first.",
                    list.join(", ")
                )
            }
            Self::RenameTargetTaken { old, new } => write!(
                f,
                "table `{old}` should be renamed to `{new}`, but `{new}` already exists in the database.\n     Drop or rename `{new}` by hand first."
            ),
            Self::ColumnRenameTargetTaken { table, old, new } => write!(
                f,
                "{table}: column `{old}` should be renamed to `{new}`, but `{new}` already exists in the database.\n     Drop or rename `{new}` by hand first."
            ),
            Self::Destructive { op } => write!(
                f,
                "{} would lose data.\n     Run the app with `{ANSWER_FLAG}` to confirm it, or set `allow_destructive = true` for this datasource.",
                capitalize(&op.describe())
            ),
            Self::NotNullOnTableWithRows { table, column } => write!(
                f,
                "{table}: new column `{column}` is NOT NULL and the table has rows.\n     Make the field an `Option`, or add the column as nullable, fill the rows by hand, then make it NOT NULL."
            ),
            Self::NullsBlockNotNull { table, column } => write!(
                f,
                "{table}: `{column}` can't become NOT NULL, some rows have no value.\n     Fill those rows by hand first, or keep the field an `Option`."
            ),
            Self::ValuesOutOfRange { table, column, to } => write!(
                f,
                "{table}: some values of `{column}` don't fit in {}.\n     Keep the wider type, or fix those rows first.",
                sql_type_words(*to)
            ),
            Self::ValuesTooLong {
                table,
                column,
                max_len,
            } => write!(
                f,
                "{table}: some values of `{column}` are longer than {max_len} characters.\n     Raise `length`, or shorten those rows first."
            ),
            Self::DuplicateKeyValues { table, columns } => write!(
                f,
                "{table}: the new primary key ({}) has repeated values.\n     Fix those rows first.",
                names(columns)
            ),
            Self::DuplicateUniqueValues { table, columns } => write!(
                f,
                "{table}: can't add UNIQUE ({}): some rows share a value.\n     Fix those rows first.",
                names(columns)
            ),
            Self::ZeroInIdentity { table, column } => write!(
                f,
                "{table}: some rows have 0 in `{column}`, and MySQL gives them a new number when the column becomes AUTO_INCREMENT (or stops halfway if that number is taken).\n     Change those values by hand first."
            ),
            Self::FillBreaksUnique { table, column } => write!(
                f,
                "{table}: `{column}` has a UNIQUE constraint, so the value set for its empty rows would repeat.\n     Fill those rows by hand first."
            ),
            Self::KeyReferenced {
                table,
                columns,
                referenced_by,
            } => write!(
                f,
                "{table}: the primary key on ({}) would be dropped or moved, but a foreign key of `{referenced_by}` references it.\n     Drop that foreign key by hand first, or keep a key on those columns.",
                names(columns)
            ),
            Self::UniqueNameTaken { table, name } => write!(
                f,
                "{table}: the new UNIQUE constraint's name `{name}` is taken in the database, and so is every name Canyon tries after it (`_2_ukey`, `_3_ukey`, … while they fit in {MAX_IDENT_LEN} bytes; up to `_{NAME_TRIES}_ukey` for names cut short): by indexes, tables or other constraints.\n     Rename or drop some of them by hand first, or rename the table or column the name comes from."
            ),
            Self::ForeignKeyNameTaken { table, name } => write!(
                f,
                "{table}: the new foreign key's name `{name}` is taken in the database, and so is every name Canyon tries after it (`_2_fkey`, `_3_fkey`, … while they fit in {MAX_IDENT_LEN} bytes; up to `_{NAME_TRIES}_fkey` for names cut short): by other constraints (SQL Server: any object of the schema; MySQL: another foreign key of the database).\n     Rename or drop some of them by hand first, or rename the table or column the name comes from."
            ),
            Self::UniqueReferenced {
                table,
                columns,
                referenced_by,
            } => write!(
                f,
                "{table}: the UNIQUE constraint on ({}) would be dropped, but a foreign key of `{referenced_by}` references it.\n     Drop that foreign key by hand first, or keep the UNIQUE.",
                names(columns)
            ),
            Self::ForeignKeyNotRestorable {
                table,
                name,
                reason,
            } => {
                write!(
                    f,
                    "{table}: the plan has to drop the foreign key `{name}` and add it back, but "
                )?;
                const BY_HAND: &str = "\n     Drop that foreign key by hand before the run and add it back after, or keep what it uses as it is.";
                match reason {
                    NotRestorable::Options {
                        options,
                        managed: false,
                    } => write!(
                        f,
                        "it has options Canyon doesn't write back ({options}).{BY_HAND}"
                    ),
                    NotRestorable::Options {
                        options,
                        managed: true,
                    } => write!(
                        f,
                        "it has {options}, which Canyon doesn't model: it would add the key back without it.\n     Remove {options} from that key by hand first, or leave out the change that needs it dropped."
                    ),
                    NotRestorable::NoAlter => {
                        write!(f, "Canyon has no right to alter `{table}`.{BY_HAND}")
                    }
                    NotRestorable::TypeChange {
                        column,
                        target,
                        target_column,
                    } => write!(
                        f,
                        "`{target}.{target_column}` changes type and `{table}.{column}`, on a table Canyon doesn't manage, keeps its own, so the database wouldn't take the key back.{BY_HAND}"
                    ),
                    NotRestorable::NotOnAWholeKey { target, columns } => write!(
                        f,
                        "it points at `{target}` ({}), the left part of a key, and MySQL adds a foreign key back only on a whole key, its columns in the same order.\n     Drop that foreign key by hand before the run and add it back on a whole key after, or keep what it uses as it is.",
                        names(columns)
                    ),
                }
            }
            Self::HiddenForeignKey {
                table,
                columns,
                name,
                referenced_by,
            } => write!(
                f,
                "{table}: the plan changes ({}), and the foreign key `{name}` of `{referenced_by}` points at {}. Canyon's login has no right on `{referenced_by}`, so MySQL hides that key from it, and the run would stop halfway.\n     Drop that foreign key by hand before the run and add it back after, or grant the login `SELECT` and `ALTER` on `{referenced_by}` so Canyon can see the key and drop and add it back itself (when the change allows it).",
                names(columns),
                if columns.len() == 1 { "it" } else { "them" }
            ),
            Self::RebuildLosesKey {
                table,
                columns,
                referenced_by,
            } => write!(
                f,
                "{table}: SQL Server has to rebuild the table, and a foreign key of `{referenced_by}` references ({}), which is neither its primary key nor a UNIQUE constraint (a unique index?). The rebuild would lose it.\n     Make it a UNIQUE constraint, or drop that foreign key by hand first.",
                names(columns)
            ),
            Self::RebuildCopiesMasks { table, columns } => write!(
                f,
                "{table}: SQL Server has to rebuild the table, and Canyon's login can't read the real values of its masked {} {}: it has no `UNMASK`, so the new table would keep the masked values for good.\n     Run the migrations with a login that has `UNMASK` (db_owner has it), or drop the masks by hand before the run. Either way the rebuild loses the masks: add them back after the run.",
                if columns.len() == 1 {
                    "column"
                } else {
                    "columns"
                },
                names(columns)
            ),
            Self::OrphanRows {
                table,
                columns,
                target,
            } => write!(
                f,
                "{table}: some rows of {} point to rows that don't exist in `{target}`.\n     Fix or delete those rows first.",
                names(columns)
            ),
            Self::LargeRebuild {
                table,
                estimated_rows,
            } => write!(
                f,
                "{table}: SQL Server has to rebuild the table (about {estimated_rows} rows) to change its identity column.\n     Run the app with `{ANSWER_FLAG}` to confirm it, or raise `rebuild_confirm_rows`."
            ),
            Self::LargeKeyCopy {
                table,
                estimated_rows,
            } => write!(
                f,
                "{table}: the plan drops foreign keys of the table and adds them back, and MySQL copies the table (about {estimated_rows} rows) to add them.\n     Run the app with `{ANSWER_FLAG}` to confirm it, or raise `rebuild_confirm_rows`."
            ),
            Self::GeneratedColumn { table, column, op } => write!(
                f,
                "{table}: `{column}` is computed from other columns, and \"{op}\" would rewrite it.\n     Canyon doesn't change generated columns: change it by hand, or make the field match the database."
            ),
            Self::GeneratedColumnDependency {
                table,
                column,
                generated,
            } => write!(
                f,
                "{table}: `{column}` changes type, and the table has generated columns ({}) that may use it.\n     The database refuses that change: drop or change those columns by hand first.",
                names(generated)
            ),
            Self::DependedOnByGenerated {
                table,
                column,
                generated,
            } => write!(
                f,
                "{table}: `{column}` would be dropped, and the table has generated columns ({}) that may use it.\n     Drop or change those columns by hand first.",
                names(generated)
            ),
            Self::DefaultDoesntFit {
                table,
                column,
                default,
                to,
            } => write!(
                f,
                "{table}: the default of `{column}` ({default:?}) doesn't fit in {}, and the type change writes it again.\n     Change or drop the default by hand first, or keep the wider type.",
                sql_type_words(*to)
            ),
            Self::HiddenDefault { table, column, op } => write!(
                f,
                "{table}: `{column}` has a default this MySQL version doesn't show, and \"{op}\" would drop it.\n     Upgrade MySQL, or make the change by hand and set the default again."
            ),
            Self::FillValueType {
                table,
                column,
                expected,
            } => write!(
                f,
                "{table}: the value set for the existing rows of `{column}` in the code doesn't fit its type, {}.\n     Set a {} value.",
                type_words(expected),
                type_words(expected)
            ),
            Self::FillByHand {
                table,
                column,
                column_type,
            } => write!(
                f,
                "{table}: `{column}` can't become NOT NULL, some rows have no value, and Canyon can't write a value of its type, {}.\n     Fill those rows by hand first.",
                type_words(column_type)
            ),
            Self::Internal(detail) => write!(
                f,
                "Canyon couldn't plan this change, this is a bug: {detail}.\n     Please report it with this message."
            ),
        }
    }
}

/// Adds the conflicts of `more` that aren't in `out` yet.
pub(crate) fn push_new(out: &mut Vec<Conflict>, more: impl IntoIterator<Item = Conflict>) {
    for c in more {
        if !out.contains(&c) {
            out.push(c);
        }
    }
}

/// The text `run()` fails with, and that the startup prints.
pub(crate) struct ConflictReport<'a> {
    pub(crate) datasource: &'a str,
    pub(crate) conflicts: &'a [Conflict],
}

impl fmt::Display for ConflictReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.conflicts.len();
        writeln!(
            f,
            "Migrations for datasource `{}` stopped: {n} conflict{}, nothing was applied.",
            self.datasource,
            if n == 1 { "" } else { "s" }
        )?;
        write_numbered(f, self.conflicts)
    }
}

/// `conflicts` as a numbered list, each one after an empty line.
pub(crate) fn write_numbered(f: &mut fmt::Formatter<'_>, conflicts: &[Conflict]) -> fmt::Result {
    for (i, conflict) in conflicts.iter().enumerate() {
        write!(f, "\n  {}. {conflict}\n", i + 1)?;
    }
    Ok(())
}

/// A line a plan shows without stopping.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Info {
    Tightenable {
        table: QualifiedName,
        column: Ident,
        column_type: Logical,
        canonical: SqlType,
    },
    Unmanaged {
        table: QualifiedName,
    },
    /// `from` was renamed to `to` without asking (`allow_inferred_renames`), on a guess
    /// from `shared` of its `counted` columns besides the key.
    InferredRename {
        from: QualifiedName,
        to: QualifiedName,
        shared: usize,
        counted: usize,
    },
}

impl fmt::Display for Info {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tightenable {
                table,
                column,
                column_type,
                canonical,
            } => write!(
                f,
                "info: {table}.{column} is {}, the field needs {}. It works; run the app with `{ANSWER_FLAG}` to tighten it.",
                type_words(column_type),
                sql_type_words(*canonical)
            ),
            Self::Unmanaged { table } => write!(
                f,
                "info: table `{table}` has no entity anymore. Canyon left it as it is; drop it by hand if it's not needed."
            ),
            Self::InferredRename {
                from,
                to,
                shared,
                counted,
            } => write!(
                f,
                "info: rename `{from}` → `{to}` (inferred: {shared} of {counted} non-key columns match; `allow_inferred_renames` is enabled for this datasource)."
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Warning {
    Narrower {
        table: QualifiedName,
        column: Ident,
        column_type: Logical,
        field: SqlType,
    },
    /// MySQL: the plan changes `tables` in a way a foreign key into them could block, and
    /// the login can't read `INNODB_FOREIGN` (no `PROCESS`, or with `no_view` the server
    /// doesn't have that table). So the keys of tables it has no right on weren't checked.
    HiddenKeysUnchecked {
        tables: Vec<QualifiedName>,
        no_view: bool,
    },
    /// The table `from` ends the run as `to` and loses its grants on the way. That happens
    /// on a move (SQL Server, MySQL), a rename (MySQL), or a rename or move followed by a
    /// rebuild (SQL Server). With `left_on_old_name` (MySQL) they stay on `from`.
    GrantsDontFollow {
        from: QualifiedName,
        to: QualifiedName,
        left_on_old_name: bool,
    },
    /// The plan rebuilds `table` (SQL Server: a new table, the rows copied, the old one
    /// dropped), and every permission on it goes away with the old table, DENY too. A
    /// table the run also moves or renames gets a `GrantsDontFollow` instead, with its
    /// final name.
    RebuildDropsGrants { table: QualifiedName },
    /// The plan rebuilds `table` (SQL Server) and the new table has no masks. `columns`
    /// were masked, and every login that can read the table sees their real values until
    /// the masks are added back. We only warn when Canyon's login can read those values
    /// (it has `UNMASK`). Otherwise the plan stops (`Conflict::RebuildCopiesMasks`).
    RebuildDropsMasks {
        table: QualifiedName,
        columns: Vec<Ident>,
    },
    /// The name Canyon gives a new key of `table` (`wanted`) is taken, so the key gets the
    /// next free one Canyon tries (`used`: `<table>_<columns>_2_fkey`, `_3_`, ...).
    NameTaken {
        table: QualifiedName,
        wanted: Ident,
        used: Ident,
    },
    /// The plan drops the foreign key `name` of `table` and adds it back, which needs
    /// `REFERENCES` on `target`, and MySQL's privilege views show none for this login. A
    /// grant through a role doesn't show, so it may still be there. Without it the add
    /// fails and the key stays dropped, because there's no transaction.
    NoReferencesGrant {
        table: QualifiedName,
        name: Ident,
        target: QualifiedName,
    },
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Narrower {
                table,
                column,
                column_type,
                field,
            } => write!(
                f,
                "warning: {table}.{column} is {}, smaller than {} for the field. Values that don't fit will fail on insert.",
                type_words(column_type),
                sql_type_words(*field)
            ),
            Self::HiddenKeysUnchecked { tables, no_view } => {
                let tables: Vec<String> = tables.iter().map(|t| format!("`{t}`")).collect();
                let tables = tables.join(", ");
                let fails = "If one blocks a change, the run fails halfway.";
                let select = "Grant this login `SELECT` on the tables that have those keys";
                if *no_view {
                    write!(
                        f,
                        "warning: Canyon couldn't check {tables} for hidden foreign keys: this server has no `information_schema.INNODB_FOREIGN`. {fails} {select}."
                    )
                } else {
                    write!(
                        f,
                        "warning: Canyon couldn't check {tables} for hidden foreign keys: it needs the `PROCESS` privilege. {fails} {select}, or run the migrations with another login that has `PROCESS`."
                    )
                }
            }
            Self::GrantsDontFollow {
                from,
                to,
                left_on_old_name: true,
            } => write!(
                f,
                "warning: `{from}` becomes `{to}` and MySQL leaves its grants on `{from}`. Revoke them on `{from}` and grant them again on `{to}` after the run: any table named `{from}`, in this run or later, gets them."
            ),
            Self::GrantsDontFollow { from, to, .. } => write!(
                f,
                "warning: `{from}` becomes `{to}` and the database drops every permission on it, DENY too. Grant and deny them again on `{to}` after the run."
            ),
            Self::RebuildDropsMasks { table, columns } => write!(
                f,
                "warning: `{table}` is rebuilt and the new table has no masks on {}: every login that can read it sees the real values. Add the masks back after the run.",
                names(columns)
            ),
            Self::RebuildDropsGrants { table } => write!(
                f,
                "warning: `{table}` is rebuilt (a new table takes its rows and its name) and the database drops every permission on it, DENY too. Grant and deny them again on `{table}` after the run."
            ),
            Self::NameTaken {
                table,
                wanted,
                used,
            } => write!(
                f,
                "warning: {table}: the name `{wanted}` is taken in the database, so the new key is called `{used}`."
            ),
            Self::NoReferencesGrant {
                table,
                name,
                target,
            } => write!(
                f,
                "warning: {table}: the plan drops the foreign key `{name}` and adds it back, which needs the REFERENCES privilege on `{target}`. MySQL shows no such grant for this login (grants through a role don't show): without it the add fails and the key stays dropped."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ColumnDef, Logical, NativeType};
    use crate::test_support::{id, q};

    fn col(name: &str, ty: SqlType) -> ColumnDef {
        crate::test_support::col(name, ty, true)
    }

    fn every_conflict() -> Vec<Conflict> {
        vec![
            Conflict::InvalidModel(ModelIssue::CaseCollision {
                first: q("Player"),
                second: q("player"),
            }),
            Conflict::InvalidModel(ModelIssue::ColumnCaseCollision {
                table: q("player"),
                first: id("name"),
                second: id("Name"),
            }),
            Conflict::InvalidModel(ModelIssue::ForeignKeyTarget {
                table: q("player"),
                column: id("league"),
                target: q("league"),
                target_column: id("id"),
            }),
            Conflict::InvalidModel(ModelIssue::ForeignKeyType {
                table: q("player"),
                column: id("league"),
                column_type: ShownType::new("bigint", Some(SqlType::BigInt), false),
                target: q("league"),
                target_column: id("id"),
                target_type: ShownType::new("integer", Some(SqlType::Int), false),
            }),
            Conflict::InvalidModel(ModelIssue::ForeignKeyNotKey {
                table: q("player"),
                columns: vec![id("league"), id("season")],
                target: q("league"),
            }),
            Conflict::InvalidModel(ModelIssue::DuplicateForeignKeyName {
                name: id("a_b_c_fkey"),
                first: q("a_b"),
                second: q("a"),
            }),
            Conflict::InvalidModel(ModelIssue::DuplicateUniqueName {
                name: id("a_b_c_ukey"),
                first: q("a_b"),
                second: q("a"),
            }),
            Conflict::InvalidModel(ModelIssue::Limit {
                table: q("player"),
                column: id("slug"),
                limit: Limit::TextKeyNeedsLength,
                database: "SQL Server",
            }),
            Conflict::InvalidModel(ModelIssue::Limit {
                table: q("player"),
                column: id("slug"),
                limit: Limit::KeyLength(768),
                database: "MySQL",
            }),
            Conflict::InvalidModel(ModelIssue::Limit {
                table: q("player"),
                column: id("bio"),
                limit: Limit::Length(4000),
                database: "SQL Server",
            }),
            Conflict::InvalidModel(ModelIssue::Limit {
                table: q("player"),
                column: id("bio"),
                limit: Limit::ZeroLength,
                database: "PostgreSQL",
            }),
            Conflict::InvalidModel(ModelIssue::Limit {
                table: q("player"),
                column: id("seen"),
                limit: Limit::Precision(6),
                database: "PostgreSQL",
            }),
            Conflict::InvalidModel(ModelIssue::RowTooLarge {
                table: q("player"),
                bytes: 80_008,
                max: 65_535,
                database: "MySQL",
            }),
            Conflict::InvalidModel(ModelIssue::KeyTooLong {
                table: q("player"),
                columns: vec![id("slug"), id("season")],
                bytes: 3076,
                max: 3072,
                database: "MySQL",
            }),
            Conflict::InvalidModel(ModelIssue::NullableKey {
                table: q("player"),
                column: id("id"),
            }),
            Conflict::InvalidModel(ModelIssue::SchemaCase {
                schema: id("DBO"),
                default: "dbo".into(),
            }),
            Conflict::AmbiguousTableRename {
                old: q("player"),
                candidates: vec![q("gamer"), q("athlete")],
            },
            Conflict::AmbiguousColumnRename {
                table: q("player"),
                removed: vec![col("age", SqlType::Int)],
                added: vec![col("birth_date", SqlType::Date)],
            },
            Conflict::RenameCycle {
                tables: vec![q("gamer"), q("player")],
            },
            Conflict::RenameCycle {
                tables: vec![q("a"), q("b"), q("c")],
            },
            Conflict::RenameTargetTaken {
                old: q("player"),
                new: q("gamer"),
            },
            Conflict::ColumnRenameTargetTaken {
                table: q("player"),
                old: id("nick"),
                new: id("name"),
            },
            Conflict::Destructive {
                op: Op::DropColumn {
                    table: q("player"),
                    column: id("nick"),
                },
            },
            Conflict::NotNullOnTableWithRows {
                table: q("league"),
                column: id("region"),
            },
            Conflict::NullsBlockNotNull {
                table: q("league"),
                column: id("region"),
            },
            Conflict::ValuesOutOfRange {
                table: q("league"),
                column: id("points"),
                to: SqlType::SmallInt,
            },
            Conflict::ValuesTooLong {
                table: q("league"),
                column: id("slug"),
                max_len: 50,
            },
            Conflict::ZeroInIdentity {
                table: q("league"),
                column: id("id"),
            },
            Conflict::DuplicateKeyValues {
                table: q("league"),
                columns: vec![id("slug")],
            },
            Conflict::DuplicateUniqueValues {
                table: q("league"),
                columns: vec![id("slug")],
            },
            Conflict::FillBreaksUnique {
                table: q("league"),
                column: id("code"),
            },
            Conflict::KeyReferenced {
                table: q("league"),
                columns: vec![id("id")],
                referenced_by: q("player"),
            },
            Conflict::UniqueNameTaken {
                table: q("league"),
                name: id("league_slug_ukey"),
            },
            Conflict::ForeignKeyNameTaken {
                table: q("player"),
                name: id("player_league_fkey"),
            },
            Conflict::UniqueReferenced {
                table: q("league"),
                columns: vec![id("slug")],
                referenced_by: q("player"),
            },
            Conflict::HiddenForeignKey {
                table: q("league"),
                columns: vec![id("id")],
                name: id("summary_league_fkey"),
                referenced_by: q("reports.summary"),
            },
            Conflict::RebuildLosesKey {
                table: q("league"),
                columns: vec![id("code")],
                referenced_by: q("player"),
            },
            Conflict::RebuildCopiesMasks {
                table: q("player"),
                columns: vec![id("email")],
            },
            Conflict::OrphanRows {
                table: q("player"),
                columns: vec![id("league")],
                target: q("league"),
            },
            Conflict::LargeRebuild {
                table: q("league"),
                estimated_rows: 2_500_000,
            },
            Conflict::LargeKeyCopy {
                table: q("player"),
                estimated_rows: 2_500_000,
            },
            Conflict::GeneratedColumn {
                table: q("league"),
                column: id("total"),
                op: "rebuild table league".into(),
            },
            Conflict::GeneratedColumnDependency {
                table: q("league"),
                column: id("points"),
                generated: vec![id("total"), id("double")],
            },
            Conflict::DependedOnByGenerated {
                table: q("league"),
                column: id("points"),
                generated: vec![id("total")],
            },
            Conflict::DefaultDoesntFit {
                table: q("league"),
                column: id("name"),
                default: "Unnamed league".into(),
                to: SqlType::Text { max_len: Some(5) },
            },
            Conflict::HiddenDefault {
                table: q("league"),
                column: id("notes"),
                op: "make league.notes NOT NULL".into(),
            },
            Conflict::FillValueType {
                table: q("league"),
                column: id("points"),
                expected: Logical::Known(SqlType::SmallInt),
            },
            Conflict::FillByHand {
                table: q("league"),
                column: id("founded"),
                column_type: Logical::Other(NativeType::named("datetime", "datetime")),
            },
            Conflict::ForeignKeyNotRestorable {
                table: q("s1.player"),
                name: id("player_league_fkey"),
                reason: NotRestorable::Options {
                    options: "ON DELETE CASCADE".into(),
                    managed: false,
                },
            },
            Conflict::ForeignKeyNotRestorable {
                table: q("player"),
                name: id("player_league_fkey"),
                reason: NotRestorable::Options {
                    options: "ON DELETE CASCADE".into(),
                    managed: true,
                },
            },
            Conflict::ForeignKeyNotRestorable {
                table: q("s1.player"),
                name: id("player_league_fkey"),
                reason: NotRestorable::NoAlter,
            },
            Conflict::ForeignKeyNotRestorable {
                table: q("s1.player"),
                name: id("player_league_fkey"),
                reason: NotRestorable::TypeChange {
                    column: id("league"),
                    target: q("league"),
                    target_column: id("id"),
                },
            },
            Conflict::ForeignKeyNotRestorable {
                table: q("s1.player"),
                name: id("player_league_fkey"),
                reason: NotRestorable::NotOnAWholeKey {
                    target: q("league"),
                    columns: vec![id("code")],
                },
            },
            Conflict::Internal("no such table `league`".into()),
        ]
    }

    #[test]
    fn conflict_messages() {
        let conflicts = every_conflict();
        insta::assert_snapshot!(
            ConflictReport {
                datasource: "postgres_docker",
                conflicts: &conflicts
            }
            .to_string()
        );
    }

    #[test]
    fn info_and_warning_messages() {
        let i = Info::Tightenable {
            table: q("t"),
            column: id("c"),
            column_type: Logical::Known(SqlType::Text { max_len: None }),
            canonical: SqlType::Text { max_len: Some(10) },
        };
        let w = Warning::Narrower {
            table: q("t"),
            column: id("c"),
            column_type: Logical::Known(SqlType::Text { max_len: Some(100) }),
            field: SqlType::Text { max_len: None },
        };
        let unchecked = Warning::HiddenKeysUnchecked {
            tables: vec![q("t0"), q("reports.daily")],
            no_view: false,
        };
        let no_view = Warning::HiddenKeysUnchecked {
            tables: vec![q("t0")],
            no_view: true,
        };
        let grants = |left_on_old_name| Warning::GrantsDontFollow {
            from: q("player"),
            to: q("league.player"),
            left_on_old_name,
        };
        let (dropped, left) = (grants(false), grants(true));
        let name = Warning::NameTaken {
            table: q("player"),
            wanted: id("player_league_fkey"),
            used: id("player_league_2_fkey"),
        };
        let guess = Info::InferredRename {
            from: q("player"),
            to: q("gamer"),
            shared: 2,
            counted: 3,
        };
        let rebuilt = Warning::RebuildDropsGrants { table: q("league") };
        let masks = Warning::RebuildDropsMasks {
            table: q("player"),
            columns: vec![id("email"), id("phone")],
        };
        let references = Warning::NoReferencesGrant {
            table: q("player"),
            name: id("player_league_fkey"),
            target: q("league"),
        };
        insta::assert_snapshot!(format!(
            "{i}\n{w}\n{}\n{unchecked}\n{no_view}\n{dropped}\n{left}\n{name}\n{guess}\n{rebuilt}\n{masks}\n{references}",
            Info::Unmanaged { table: q("old_t") }
        ));
    }

    #[test]
    fn a_single_conflict_reads_in_the_singular() {
        let one = [Conflict::Internal("x".into())];
        let text = ConflictReport {
            datasource: "d",
            conflicts: &one,
        }
        .to_string();
        assert!(text.contains("1 conflict,"), "{text}");
    }
}
