//! MySQL: DDL commits on its own, so statements run one by one, outside a transaction.
//! A schema is a database.

use super::fk_name_of;
use super::{DdlDialect, DdlWriter, LowerError, TypeSql, fill_column};
use super::{SNAPSHOT_TABLE, exists_body, length_param, names_match};
use super::{actual_column, actual_type, add_foreign_key, desired_type, foreign_key_clause, one};
use super::{add_unique, followed_by, inline_uniques};
use super::{is_current_timestamp, known, restated, rewritable};
use crate::model::NativeType;
use crate::model::{ColumnDef, ColumnDefault, ForeignKey, Ident, Length, Logical};
use crate::model::{QualifiedName, TableDef};
use crate::op::{Ctx, Op, Param, Statement};
use crate::planning::diff::Precheck;
use canyon_core::query::querybuilder::syntax::dialect::MySql;
use canyon_core::types::SqlType;

type W = DdlWriter<MySql>;

/// The lock name: 47 characters (the limit is 64), different for each database.
const LOCK_NAME: &str = "CONCAT('canyon_', LEFT(SHA2(DATABASE(), 256), 40))";

impl DdlDialect for MySql {
    const NAME: &'static str = "MySQL";
    const TRANSACTIONAL_DDL: bool = false;
    const MOVE_DROPS_GRANTS: bool = true;
    const RENAME_DROPS_GRANTS: bool = true;
    const GRANTS_STAY_ON_OLD_NAME: bool = true;
    const TEXT_KEY_NEEDS_LENGTH: bool = true;
    const MAX_KEY_LENGTH: Option<u32> = Some(768);
    const MAX_LENGTH: u32 = 16_383;
    const MAX_PRECISION: u8 = 6;
    const MAX_ROW_BYTES: Option<u64> = Some(65_535);
    const MAX_PRIMARY_KEY_BYTES: Option<u64> = Some(3072);
    const MAX_UNIQUE_KEY_BYTES: Option<u64> = Some(3072);
    const MAX_FOREIGN_KEY_BYTES: Option<u64> = Some(3072);
    const REWRITES_COLUMN: bool = true;
    const RESTATES_DEFAULT: bool = true;
    const ADDING_FOREIGN_KEY_COPIES: bool = true;
    const FOREIGN_KEY_LEAVES_INDEX: bool = true;
    const FK_COLUMNS_BLOCK_IDENTITY_CHANGE: bool = true;
    const UNIQUE_MAY_BACK_FOREIGN_KEYS: bool = true;
    const FK_MAY_REFERENCE_INDEX_PREFIX: bool = true;
    const RENAMES_RECREATE_FOREIGN_KEYS: bool = true;
    const IDENTITY_RENUMBERS_ZERO: bool = true;
    const TEXT_PARAM_TYPES: &'static [&'static str] =
        &["char", "varchar", "tinytext", "text", "mediumtext"];

    // utf8mb4 takes 4 bytes per character, without counting the length bytes
    fn key_bytes(ty: SqlType) -> u64 {
        match ty {
            SqlType::Bool => 1,
            SqlType::SmallInt => 2,
            SqlType::Int => 4,
            SqlType::BigInt => 8,
            SqlType::Text { max_len } => 4 * u64::from(max_len.unwrap_or(0)),
            SqlType::Date => 3,
            SqlType::Time { precision } => 3 + u64::from(precision).div_ceil(2),
            SqlType::Timestamp { precision } => 5 + u64::from(precision).div_ceil(2),
            _ => 0,
        }
    }

    fn type_sql(ty: SqlType) -> Result<TypeSql, LowerError> {
        Ok(TypeSql::new(match ty {
            SqlType::Bool => "tinyint(1)".into(),
            SqlType::SmallInt => "smallint".into(),
            SqlType::Int => "int".into(),
            SqlType::BigInt => "bigint".into(),
            SqlType::Text { max_len: None } => "longtext".into(),
            SqlType::Text { max_len: Some(n) } => format!("varchar({n})"),
            SqlType::Date => "date".into(),
            SqlType::Time { precision } => format!("time({precision})"),
            SqlType::Timestamp { precision } => format!("datetime({precision})"),
            other => return Err(LowerError::UnsupportedType(other)),
        }))
    }

    fn to_logical(native: &NativeType) -> Logical {
        let raw = native.raw.as_str();
        if raw.contains("unsigned") {
            return Logical::Other(native.clone());
        }
        let precision = native.precision.unwrap_or(0); // MySQL's default fsp is 0
        Logical::Known(match (native.name.as_str(), native.length) {
            ("tinyint", _) if raw == "tinyint(1)" => SqlType::Bool,
            ("smallint", _) => SqlType::SmallInt,
            ("int", _) => SqlType::Int,
            ("bigint", _) => SqlType::BigInt,
            ("longtext", _) => SqlType::Text { max_len: None },
            ("varchar", Some(Length::Chars(n))) => SqlType::Text { max_len: Some(n) },
            ("date", _) => SqlType::Date,
            ("time", _) => SqlType::Time { precision },
            ("datetime", _) => SqlType::Timestamp { precision },
            // text and mediumtext can't hold every String, and TIMESTAMP converts time zones
            _ => return Logical::Other(native.clone()),
        })
    }

    // Hex has no quote or backslash to escape, so `sql_mode` (NO_BACKSLASH_ESCAPES) can't
    // change how it's read
    fn text_literal(value: &str) -> String {
        use std::fmt::Write;
        let mut out = String::with_capacity(value.len() * 2 + 12);
        out.push_str("_utf8mb4 X'");
        for byte in value.bytes() {
            let _ = write!(out, "{byte:02X}");
        }
        out.push('\'');
        out
    }

    // MySQL wants expression defaults in parentheses (`modify` writes CURRENT_TIMESTAMP
    // without them on a timestamp column)
    fn default_sql(w: &mut W, default: &ColumnDefault) {
        match default {
            ColumnDefault::Expr { sql, .. } => w.raw("(").catalog_sql(sql).raw(")"),
            ColumnDefault::Literal { value, .. } => w.literal(value),
        };
    }

    fn precheck_sql(w: &mut W, p: &Precheck, default_schema: &str) {
        match p {
            Precheck::RowEstimate(table) => {
                let schema = table.schema.as_ref().map_or(default_schema, Ident::as_str);
                w.raw("SELECT CAST(COALESCE(MAX(TABLE_ROWS), 0) AS SIGNED) ")
                    .raw("FROM information_schema.TABLES WHERE TABLE_SCHEMA = ")
                    .param(Param::Text(schema.to_owned()))
                    .raw(" AND TABLE_NAME = ")
                    .param(Param::Text(table.name.as_str().to_owned()));
            }
            // Index names are per table, and foreign key names per database. A foreign key
            // uses an index with its name if the index starts with its columns. Any other
            // index of its table with that name makes it fail (1061)
            Precheck::NameTaken {
                schema,
                table,
                names,
                foreign_key,
                columns,
            } => {
                let schema = schema.as_ref().map_or(default_schema, Ident::as_str);
                if *foreign_key {
                    w.raw(
                        "SELECT CONSTRAINT_NAME AS name FROM information_schema.TABLE_CONSTRAINTS ",
                    )
                    .raw("WHERE CONSTRAINT_SCHEMA = ")
                    .param(Param::Text(schema.to_owned()))
                    .raw(" AND CONSTRAINT_TYPE = 'FOREIGN KEY' AND ");
                    names_match(w, "CONSTRAINT_NAME", names, None);
                    w.raw(" UNION SELECT INDEX_NAME FROM information_schema.STATISTICS ")
                        .raw("WHERE TABLE_SCHEMA = ")
                        .param(Param::Text(schema.to_owned()))
                        .raw(" AND TABLE_NAME = ")
                        .param(Param::Text(table.name.as_str().to_owned()))
                        .raw(" AND ");
                    names_match(w, "INDEX_NAME", names, None);
                    w.raw(" GROUP BY INDEX_NAME");
                    if !columns.is_empty() {
                        // On MySQL column names can't only differ in case, so `=` is right
                        w.raw(" HAVING SUM(");
                        for (i, column) in columns.iter().enumerate() {
                            if i > 0 {
                                w.raw(" OR ");
                            }
                            // A foreign key can't use a prefix index (`SUB_PART`)
                            w.raw("(SEQ_IN_INDEX = ")
                                .number(i + 1)
                                .raw(" AND SUB_PART IS NULL AND COLUMN_NAME = ")
                                .param(Param::Text(column.as_str().to_owned()))
                                .raw(")");
                        }
                        w.raw(") < ").number(columns.len());
                    }
                } else {
                    w.raw("SELECT DISTINCT INDEX_NAME AS name FROM information_schema.STATISTICS ")
                        .raw("WHERE TABLE_SCHEMA = ")
                        .param(Param::Text(schema.to_owned()))
                        .raw(" AND TABLE_NAME = ")
                        .param(Param::Text(table.name.as_str().to_owned()))
                        .raw(" AND ");
                    names_match(w, "INDEX_NAME", names, None);
                }
            }
            // Never asked, because `prepare` only keeps it where a table is rebuilt (SQL Server)
            Precheck::MaskedColumns(_) => {
                w.raw("SELECT NULL AS name FROM DUAL WHERE FALSE");
            }
            // With NO_AUTO_VALUE_ON_ZERO the session keeps a 0 as it is
            Precheck::ZeroInKey { .. } => {
                w.raw("SELECT CAST(EXISTS (");
                exists_body(w, p);
                w.raw(
                    ") AND FIND_IN_SET('NO_AUTO_VALUE_ON_ZERO', @@SESSION.sql_mode) = 0 AS SIGNED)",
                );
            }
            // Only direct grants (global, schema, table, column), like introspection reads
            // the right to alter. A grant on any column of the table counts, so a grant on
            // other columns than the key's doesn't get the warning (the add still fails, 1142)
            Precheck::NoReferencesGrant(table) => {
                let schema = table.schema.as_ref().map_or(default_schema, Ident::as_str);
                w.raw(
                    "SELECT CAST(NOT (EXISTS (SELECT 1 FROM information_schema.USER_PRIVILEGES p ",
                )
                .raw("WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'REFERENCES') ")
                .raw("OR EXISTS (SELECT 1 FROM information_schema.SCHEMA_PRIVILEGES p ")
                .raw("WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'REFERENCES' AND ")
                .param(Param::Text(schema.to_owned()))
                .raw(" LIKE p.TABLE_SCHEMA) ")
                .raw("OR EXISTS (SELECT 1 FROM information_schema.TABLE_PRIVILEGES p ")
                .raw("WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'REFERENCES' ")
                .raw("AND p.TABLE_SCHEMA = ")
                .param(Param::Text(schema.to_owned()))
                .raw(" AND p.TABLE_NAME = ")
                .param(Param::Text(table.name.as_str().to_owned()))
                .raw(") OR EXISTS (SELECT 1 FROM information_schema.COLUMN_PRIVILEGES p ")
                .raw("WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'REFERENCES' ")
                .raw("AND p.TABLE_SCHEMA = ")
                .param(Param::Text(schema.to_owned()))
                .raw(" AND p.TABLE_NAME = ")
                .param(Param::Text(table.name.as_str().to_owned()))
                .raw(")) AS SIGNED) FROM (SELECT ")
                .raw(CURRENT_GRANTEE)
                .raw(" AS grantee) AS g");
            }
            Precheck::RowCount(table) => {
                w.raw("SELECT CAST(COUNT(*) AS SIGNED) FROM (SELECT 1 FROM ")
                    .qualified(table)
                    .raw(" LIMIT 2) AS canyon_r");
            }
            p => {
                w.raw("SELECT CAST(EXISTS (");
                if let Precheck::LongerThan {
                    table,
                    column,
                    max_len,
                } = p
                {
                    // Trailing spaces count, because MODIFY refuses to cut them (1265), unlike
                    // PostgreSQL and SQL Server
                    w.raw("SELECT 1 FROM ")
                        .qualified(table)
                        .raw(" WHERE CHAR_LENGTH(")
                        .ident(column)
                        .raw(") > ")
                        .param(length_param(*max_len));
                } else {
                    exists_body(w, p);
                }
                w.raw(") AS SIGNED)");
            }
        }
    }

    // GET_LOCK names are for the whole server, so one name per database, and two databases
    // can migrate at the same time
    fn try_lock() -> Statement {
        let mut w = W::new();
        w.raw("SELECT CAST(GET_LOCK(")
            .raw(LOCK_NAME)
            .raw(", 0) AS SIGNED)");
        w.finish_with(true)
    }

    fn unlock() -> Statement {
        let mut w = W::new();
        w.raw("SELECT RELEASE_LOCK(").raw(LOCK_NAME).raw(")");
        w.finish_with(true)
    }

    fn latest_snapshot() -> Statement {
        let mut w = W::new();
        w.raw("SELECT model FROM ")
            .ident(&Ident::from_catalog(SNAPSHOT_TABLE))
            .raw(" ORDER BY id DESC LIMIT 1");
        w.finish_with(true)
    }

    // The pool resets the session when it gets the connection back, so the app's
    // connections keep the server's setting
    fn fresh_estimates() -> Option<&'static str> {
        Some("SET SESSION information_schema_stats_expiry = 0")
    }

    // Every add copies the table, so one ALTER for all of them means one copy
    fn add_foreign_keys(
        table: &QualifiedName,
        keys: &[&ForeignKey],
        ctx: &Ctx<'_>,
    ) -> Result<Vec<Statement>, LowerError> {
        let mut w = W::new();
        w.raw("ALTER TABLE ").qualified(table).raw(" ");
        for (i, key) in keys.iter().enumerate() {
            if i > 0 {
                w.raw(", ");
            }
            foreign_key_clause(
                &mut w,
                &fk_name_of(table, key),
                key,
                &fk_target(table, key, ctx),
            );
        }
        Ok(vec![w.finish()])
    }

    fn lower(op: &Op, ctx: &Ctx<'_>) -> Result<Vec<Statement>, LowerError> {
        match op {
            Op::CreateTable(table) => one(create_table(table)?),
            Op::RenameTable { from, to, .. } => {
                let renamed = QualifiedName {
                    schema: from.schema.clone(),
                    name: to.clone(),
                };
                let mut w = W::new();
                w.raw("RENAME TABLE ")
                    .qualified(from)
                    .raw(" TO ")
                    .qualified(&renamed);
                let mut out = vec![w.finish()];
                // The primary key is always called PRIMARY. Foreign keys can't be renamed,
                // so the plan drops the ones Canyon named before the renames and adds them
                // back after (`RENAMES_RECREATE_FOREIGN_KEYS`). A UNIQUE is an index, and
                // renaming it doesn't touch the keys that use it
                for (_, old, new) in followed_by::<Self>(ctx.actual, op) {
                    let mut w = W::new();
                    w.raw("ALTER TABLE ")
                        .qualified(&renamed)
                        .raw(" RENAME INDEX ")
                        .ident(&old)
                        .raw(" TO ")
                        .ident(&new);
                    out.push(w.finish());
                }
                Ok(out)
            }
            Op::AddColumn { table, column } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ").qualified(table).raw(" ADD COLUMN ");
                column_def(&mut w, column, false)?;
                one(w)
            }
            Op::RenameColumn {
                table, from, to, ..
            } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" RENAME COLUMN ")
                    .ident(from)
                    .raw(" TO ")
                    .ident(to);
                let mut out = vec![w.finish()];
                // A UNIQUE Canyon named after the column follows the column
                for (_, old, new) in followed_by::<Self>(ctx.actual, op) {
                    let mut w = W::new();
                    w.raw("ALTER TABLE ")
                        .qualified(table)
                        .raw(" RENAME INDEX ")
                        .ident(&old)
                        .raw(" TO ")
                        .ident(&new);
                    out.push(w.finish());
                }
                Ok(out)
            }
            Op::FillColumn {
                table,
                column,
                value,
            } => one(fill_column::<Self>(table, column, value)),
            Op::DropColumn { table, column } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" DROP COLUMN ")
                    .ident(column);
                one(w)
            }
            // Only the type, the column keeps the nullability it has now
            Op::AlterColumnType { table, column } => {
                let (actual_table, actual) = actual_column(ctx, table, &column.name)?;
                rewritable(actual)?;
                let ty = desired_type::<Self>(column)?;
                let identity = actual_table.is_identity(&actual.name);
                let column = restated(actual, known(column)?);
                one(modify(table, &column, &ty, actual.nullable, identity, ctx))
            }
            Op::SetNotNull { table, column } | Op::DropNotNull { table, column } => {
                let (actual_table, actual) = actual_column(ctx, table, column)?;
                rewritable(actual)?;
                let ty = actual_type::<Self>(actual)?;
                let nullable = matches!(op, Op::DropNotNull { .. });
                let identity = actual_table.is_identity(column);
                one(modify(table, actual, &ty, nullable, identity, ctx))
            }
            Op::AddIdentity { table, column } | Op::DropIdentity { table, column } => {
                let (_, actual) = actual_column(ctx, table, column)?;
                rewritable(actual)?;
                let ty = actual_type::<Self>(actual)?;
                let identity = matches!(op, Op::AddIdentity { .. });
                one(modify(table, actual, &ty, false, identity, ctx))
            }
            Op::AddPrimaryKey { table, key } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" ADD PRIMARY KEY (")
                    .idents(&key.columns)
                    .raw(")");
                one(w)
            }
            Op::DropPrimaryKey { table, .. } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" DROP PRIMARY KEY");
                one(w)
            }
            Op::AddForeignKey { table, key } => {
                let name = fk_name_of(table, key);
                one(add_fk(table, &name, key, ctx))
            }
            Op::DropForeignKey { table, name } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" DROP FOREIGN KEY ")
                    .ident(name);
                one(w)
            }
            Op::RebuildTable { .. } => Err(LowerError::NotForThisDialect(op.kind())),
            Op::AddUnique { table, key } => one(add_unique::<Self>(table, key)),
            Op::DropUnique { table, name } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" DROP INDEX ")
                    .ident(name);
                one(w)
            }
            Op::CreateSchema { schema } => {
                let mut w = W::new();
                w.raw("CREATE DATABASE IF NOT EXISTS ").ident(schema);
                one(w)
            }
            // Back to the default schema means the connection's own database, by its name
            Op::MoveTable { from, to_schema } => {
                let target = QualifiedName {
                    schema: Some(
                        to_schema
                            .clone()
                            .unwrap_or_else(|| Ident::from_catalog(ctx.default_schema)),
                    ),
                    name: from.name.clone(),
                };
                let mut w = W::new();
                w.raw("RENAME TABLE ")
                    .qualified(from)
                    .raw(" TO ")
                    .qualified(&target);
                one(w)
            }
        }
    }
}

// A REFERENCES without database points into the child table's database, not the
// connection's, so a table in another schema names the default one explicitly
fn add_fk(table: &QualifiedName, name: &Ident, key: &ForeignKey, ctx: &Ctx<'_>) -> W {
    add_foreign_key::<MySql>(table, name, key, &fk_target(table, key, ctx))
}

fn fk_target(table: &QualifiedName, key: &ForeignKey, ctx: &Ctx<'_>) -> QualifiedName {
    match (&table.schema, &key.ref_table.schema) {
        (Some(_), None) => QualifiedName {
            schema: Some(Ident::from_catalog(ctx.default_schema)),
            name: key.ref_table.name.clone(),
        },
        _ => key.ref_table.clone(),
    }
}

fn column_def(w: &mut W, column: &ColumnDef, identity: bool) -> Result<(), LowerError> {
    let ty = desired_type::<MySql>(column)?;
    w.ident(&column.name)
        .raw(" ")
        .ty(&ty)
        .raw(if column.nullable {
            " NULL"
        } else {
            " NOT NULL"
        });
    if identity {
        w.raw(" AUTO_INCREMENT");
    }
    Ok(())
}

/// The current user as the privilege views name it, `'user'@'host'`.
pub(crate) const CURRENT_GRANTEE: &str = "CONCAT('''', \
    LEFT(CURRENT_USER(), CHAR_LENGTH(CURRENT_USER()) - CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(), '@', -1)) - 1), \
    '''@''', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '''')";

// MODIFY writes the whole column again, so we write again the default, AUTO_INCREMENT (an
// AUTO_INCREMENT column can't have a default) and the column's `extra`, or MySQL drops
// them. `column` already has its new type (see `restated`)
fn modify(
    table: &QualifiedName,
    column: &ColumnDef,
    ty: &TypeSql,
    nullable: bool,
    identity: bool,
    ctx: &Ctx<'_>,
) -> W {
    let extra = &column.extra;
    let mut w = W::new();
    w.raw("ALTER TABLE ")
        .qualified(table)
        .raw(" MODIFY COLUMN ")
        .ident(&column.name)
        .raw(" ")
        .ty(ty);
    if let Some(collation) = &extra.collation {
        w.raw(" COLLATE ").catalog_sql(collation);
    }
    w.raw(if nullable { " NULL" } else { " NOT NULL" });
    if identity {
        w.raw(" AUTO_INCREMENT");
    } else {
        match &column.default {
            // In parentheses they're stored as expressions (`now(6)`, `0x01`), so we write
            // them without parentheses where MySQL accepts it, and they read back the same
            Some(ColumnDefault::Expr { sql, .. })
                if (is_current_timestamp(sql.as_str()) && is_timestamp(&column.ty))
                    || is_bit_value(sql.as_str()) =>
            {
                w.raw(" DEFAULT ").catalog_sql(sql);
            }
            // A text, blob or JSON column only accepts a default written as an expression
            // (1101 otherwise), so a literal goes in parentheses
            Some(ColumnDefault::Literal { value, .. }) if takes_expression_default(&column.ty) => {
                w.raw(" DEFAULT (").literal(value).raw(")");
            }
            Some(default) => {
                w.raw(" DEFAULT ");
                MySql::default_sql(&mut w, default);
            }
            None => {}
        }
        if let Some(on_update) = &extra.on_update {
            w.raw(" ON UPDATE ").catalog_sql(on_update);
        }
    }
    if extra.invisible {
        w.raw(" INVISIBLE");
    }
    if let Some(comment) = &extra.comment {
        w.raw(" COMMENT ")
            .comment(comment, ctx.no_backslash_escapes);
    }
    w
}

/// `true` for a `bit` value as MySQL shows it: `b'101'`.
pub(crate) fn is_bit_value(sql: &str) -> bool {
    sql.strip_prefix("b'")
        .and_then(|v| v.strip_suffix('\''))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b == b'0' || b == b'1'))
}

/// `true` for a type whose default MySQL only accepts as an expression: `longtext`
/// (Canyon's text without length) and the other text, blob and JSON types.
fn takes_expression_default(ty: &Logical) -> bool {
    match ty {
        Logical::Known(ty) => matches!(ty, SqlType::Text { max_len: None }),
        Logical::Other(native) => matches!(
            native.name.as_str(),
            "tinytext"
                | "text"
                | "mediumtext"
                | "longtext"
                | "tinyblob"
                | "blob"
                | "mediumblob"
                | "longblob"
                | "json"
        ),
    }
}

/// DATETIME or TIMESTAMP, the only types where a `CURRENT_TIMESTAMP` default without
/// parentheses fits.
fn is_timestamp(ty: &Logical) -> bool {
    match ty {
        Logical::Known(ty) => matches!(ty, SqlType::Timestamp { .. }),
        Logical::Other(native) => matches!(native.name.as_str(), "datetime" | "timestamp"),
    }
}

fn create_table(table: &TableDef) -> Result<W, LowerError> {
    let mut w = W::new();
    w.raw("CREATE TABLE ").qualified(&table.name).raw(" (");
    for (i, column) in table.columns.iter().enumerate() {
        if i > 0 {
            w.raw(", ");
        }
        column_def(&mut w, column, table.is_identity(&column.name))?;
    }
    if let Some(pk) = &table.primary_key {
        w.raw(", PRIMARY KEY (").idents(&pk.columns).raw(")");
    }
    inline_uniques(&mut w, table);
    w.raw(")");
    Ok(w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::fixtures::*;
    use crate::model::SchemaModel;

    fn actual(default: Option<ColumnDefault>) -> SchemaModel {
        SchemaModel::from_tables(vec![actual_player("int", "varchar(100)", default)]).unwrap()
    }

    #[test]
    fn precheck_snapshots() {
        for (name, p) in all_prechecks() {
            let st = MySql::precheck(&p, "main");
            assert!(st.transactional);
            insta::assert_snapshot!(format!("mysql_precheck_{name}"), show(&st));
        }
    }

    #[test]
    fn lock_and_snapshot_snapshots() {
        for (name, st) in [
            ("try_lock", MySql::try_lock()),
            ("unlock", MySql::unlock()),
            ("latest_snapshot", MySql::latest_snapshot()),
        ] {
            assert!(st.transactional);
            insta::assert_snapshot!(format!("mysql_{name}"), show(&st));
        }
    }

    #[test]
    fn lowering_snapshots() {
        for (name, op) in all_ops() {
            insta::assert_snapshot!(
                format!("mysql_{name}"),
                render::<MySql>(&op, &actual(None), "canyon")
            );
        }
        insta::assert_snapshot!(
            "mysql_rebuild_table",
            render::<MySql>(&rebuild_op(), &actual(None), "canyon")
        );
    }

    #[test]
    fn edge_case_snapshots() {
        for (name, op, actual) in edge_cases("int", "varchar(100)", "latin1_bin") {
            insta::assert_snapshot!(
                format!("mysql_edge_{name}"),
                render::<MySql>(&op, &actual, "canyon")
            );
        }
    }

    #[test]
    fn modify_restates_defaults() {
        for (label, default) in [("expr", expr("now()")), ("literal", literal("it's"))] {
            for (name, op) in all_ops() {
                if matches!(name, "alter_column_type" | "set_not_null" | "drop_not_null") {
                    insta::assert_snapshot!(
                        format!("mysql_{name}_with_{label}_default"),
                        render::<MySql>(&op, &actual(Some(default.clone())), "canyon")
                    );
                }
            }
        }
    }

    #[test]
    fn text_literals_are_hex() {
        assert_eq!(MySql::text_literal("a'\\"), "_utf8mb4 X'61275C'");
        assert_eq!(MySql::text_literal(""), "_utf8mb4 X''");
    }

    #[test]
    fn bit_values() {
        for (sql, expected) in [
            ("b'1'", true),
            ("b'0101'", true),
            ("b''", false),
            ("b'2'", false),
            ("b'1'); DROP TABLE x; -- ", false),
            ("0x01", false),
        ] {
            assert_eq!(is_bit_value(sql), expected, "{sql}");
        }
    }

    #[test]
    fn comments_are_escaped_for_the_sql_mode() {
        let comment = |value: &str, nbe: bool| {
            let mut w = W::new();
            w.comment(value, nbe);
            w.finish().sql
        };
        assert_eq!(comment(r"it's \ x", false), r"'it''s \\ x'");
        assert_eq!(comment(r"\'", false), r"'\\'''");
        assert_eq!(comment(r"it's \ x", true), r"'it''s \ x'");
        assert_eq!(comment(r"\'", true), r"'\'''");
        assert_eq!(comment("", false), "''");
    }

    #[test]
    fn generated_columns_are_not_rewritten() {
        let mut t = actual_player("int", "varchar(100)", None);
        t.columns[2].extra.generated = true;
        let actual = SchemaModel::from_tables(vec![t]).unwrap();
        let op = Op::SetNotNull {
            table: q("player"),
            column: id("age"),
        };
        assert_eq!(
            MySql::lower(&op, &ctx(&actual, "canyon")),
            Err(LowerError::GeneratedColumn("age".into()))
        );
    }

    #[test]
    fn types_both_ways() {
        use canyon_core::types::SqlType::*;
        for (ty, sql, native) in [
            (Bool, "tinyint(1)", n("tinyint", "tinyint(1)", None, None)),
            (SmallInt, "smallint", n("smallint", "smallint", None, None)),
            (Int, "int", n("int", "int", None, None)),
            (BigInt, "bigint", n("bigint", "bigint", None, None)),
            (
                Text { max_len: None },
                "longtext",
                n("longtext", "longtext", None, None),
            ),
            (
                Text { max_len: Some(100) },
                "varchar(100)",
                n("varchar", "varchar(100)", Some(Length::Chars(100)), None),
            ),
            (Date, "date", n("date", "date", None, None)),
            (
                Time { precision: 6 },
                "time(6)",
                n("time", "time(6)", None, Some(6)),
            ),
            (
                Timestamp { precision: 6 },
                "datetime(6)",
                n("datetime", "datetime(6)", None, Some(6)),
            ),
        ] {
            assert_eq!(MySql::type_sql(ty).unwrap().as_str(), sql);
            assert_eq!(MySql::to_logical(&native), Logical::Known(ty), "{native:?}");
        }
        for (name, raw) in [
            ("tinyint", "tinyint"),
            ("tinyint", "tinyint(4)"),
            ("int", "int unsigned"),
            ("text", "text"),
            ("mediumtext", "mediumtext"),
            ("timestamp", "timestamp(6)"),
            ("decimal", "decimal(10,2)"),
        ] {
            assert!(
                matches!(
                    MySql::to_logical(&n(name, raw, None, None)),
                    Logical::Other(_)
                ),
                "{raw}"
            );
        }
    }

    fn n(name: &str, raw: &str, length: Option<Length>, precision: Option<u8>) -> NativeType {
        NativeType::new(name, length, precision, raw)
    }
}
