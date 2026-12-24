//! The SQL Server catalog: `sys.tables`, `sys.columns` and the key and foreign key views.

use super::{IntrospectError, KeyKind, RawColumn, RawKey, Reader, Session};
use super::{bind_list, key, schema_filter, version};
use crate::dialect::DdlWriter;
use crate::model::{CatalogSql, ColumnDefault, ColumnExtra, Ident, Length, NameRules, NativeType};
use canyon_core::query::querybuilder::syntax::dialect::MsSql;
use canyon_core::rows::CanyonRows;
use tiberius::Row;

pub(super) struct MssqlReader;

const VERSION: &str = "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)) AS v, SCHEMA_NAME() AS s, \
    CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128)) AS c, \
    CAST(ISNULL((SELECT containment FROM sys.databases WHERE database_id = DB_ID()), 0) AS int) AS k";

/// The collation a contained database uses to compare names, whatever its own collation
/// is. SQL Server uses this one for every contained database.
const CONTAINED_CATALOG_COLLATION: &str = "Latin1_General_100_CI_AS_KS_WS_SC";

const COLUMNS: &str = "SELECT SCHEMA_NAME(t.schema_id) AS schema_name, t.name AS table_name, \
    c.name AS column_name, ty.name AS type_name, CAST(c.max_length AS int) AS max_length, \
    CAST(c.precision AS int) AS num_precision, CAST(c.scale AS int) AS num_scale, \
    CAST(c.is_nullable AS int) AS nullable, CAST(c.is_identity AS int) AS is_identity, \
    CAST(c.is_computed AS int) AS is_computed, \
    dc.name AS default_name, dc.definition AS default_sql, c.collation_name AS collation \
    FROM sys.tables t \
    JOIN sys.columns c ON c.object_id = t.object_id \
    JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
    LEFT JOIN sys.default_constraints dc \
      ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id";
// Tables that come with SQL Server (`sysdiagrams`) and the history tables of system
// versioning don't belong to the user
const OWN_TABLES: &str = " AND t.is_ms_shipped = 0 AND t.temporal_type <> 1";
const COLUMNS_ORDER: &str = " ORDER BY 1, 2, c.column_id";

const KEY_CONSTRAINTS: &str = "SELECT SCHEMA_NAME(t.schema_id) AS schema_name, t.name AS table_name, \
    kc.name AS name, CASE kc.type WHEN 'PK' THEN 'p' ELSE 'u' END AS kind, col.name AS column_name, CAST(ic.key_ordinal AS int) AS ord, \
    CAST(NULL AS nvarchar(128)) AS ref_schema, CAST(NULL AS nvarchar(128)) AS ref_table, \
    CAST(NULL AS nvarchar(128)) AS ref_column, CAST(NULL AS nvarchar(400)) AS fk_options, \
    1 AS alterable \
    FROM sys.key_constraints kc \
    JOIN sys.tables t ON t.object_id = kc.parent_object_id \
    JOIN sys.index_columns ic ON ic.object_id = kc.parent_object_id AND ic.index_id = kc.unique_index_id \
    JOIN sys.columns col ON col.object_id = ic.object_id AND col.column_id = ic.column_id";
// A unique index that isn't a constraint isn't in `sys.key_constraints`. We leave out a
// disabled UNIQUE, because it enforces nothing and no foreign key can use it
const KEY_CONSTRAINTS_TAIL: &str = " AND kc.type IN ('PK', 'UQ') \
    AND (kc.type = 'PK' OR EXISTS (SELECT 1 FROM sys.indexes i \
    WHERE i.object_id = kc.parent_object_id AND i.index_id = kc.unique_index_id \
    AND i.is_disabled = 0))";
// SQL Server marks NOT FOR REPLICATION keys as not trusted too, so we check that before WITH NOCHECK
const FOREIGN_KEYS: &str = "SELECT SCHEMA_NAME(t.schema_id) AS schema_name, t.name AS table_name, \
    fk.name AS name, 'f' AS kind, pc.name AS column_name, \
    CAST(fkc.constraint_column_id AS int) AS ord, SCHEMA_NAME(rt.schema_id) AS ref_schema, \
    rt.name AS ref_table, rc.name AS ref_column, \
    CAST(NULLIF(CONCAT_WS(' ', \
      CASE fk.update_referential_action WHEN 1 THEN 'ON UPDATE CASCADE' \
        WHEN 2 THEN 'ON UPDATE SET NULL' WHEN 3 THEN 'ON UPDATE SET DEFAULT' END, \
      CASE fk.delete_referential_action WHEN 1 THEN 'ON DELETE CASCADE' \
        WHEN 2 THEN 'ON DELETE SET NULL' WHEN 3 THEN 'ON DELETE SET DEFAULT' END, \
      CASE WHEN fk.is_disabled = 1 THEN 'NOCHECK (disabled)' \
        WHEN fk.is_not_for_replication = 1 THEN 'NOT FOR REPLICATION' \
        WHEN fk.is_not_trusted = 1 THEN 'WITH NOCHECK' END), '') AS nvarchar(400)) AS fk_options";
const ALTERABLE: &str = ", HAS_PERMS_BY_NAME(QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name), \
    N'OBJECT', N'ALTER') AS alterable";
const FOREIGN_KEYS_FROM: &str = " FROM sys.foreign_keys fk \
    JOIN sys.tables t ON t.object_id = fk.parent_object_id \
    JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
    JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
    JOIN sys.tables rt ON rt.object_id = fkc.referenced_object_id \
    JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id";
const KEYS_ORDER: &str = " ORDER BY 1, 2, 3, 6";

const SCHEMA_COLUMN: &str = "SCHEMA_NAME(t.schema_id)";

/// ` WHERE <schema> NOT IN (…)`: the tables outside the schemas we want.
fn outside(w: &mut DdlWriter<MsSql>, schemas: &[String]) {
    w.raw(" WHERE ").raw(SCHEMA_COLUMN).raw(" NOT IN ");
    bind_list(w, schemas);
}

fn rows<'a>(rows: &'a CanyonRows, stage: &'static str) -> Result<&'a [Row], IntrospectError> {
    rows.get_tiberius_rows()
        .map_err(|e| IntrospectError::decode(stage, e))
}

fn text(row: &Row, stage: &'static str, column: &str) -> Result<Option<String>, IntrospectError> {
    row.try_get::<&str, _>(column)
        .map(|v| v.map(str::to_owned))
        .map_err(|e| IntrospectError::decode(stage, format_args!("`{column}`: {e}")))
}

fn required(row: &Row, stage: &'static str, column: &str) -> Result<String, IntrospectError> {
    text(row, stage, column)?.ok_or_else(|| IntrospectError::missing(stage, column))
}

fn int(row: &Row, stage: &'static str, column: &str) -> Result<i32, IntrospectError> {
    row.try_get::<i32, _>(column)
        .map_err(|e| IntrospectError::decode(stage, format_args!("`{column}`: {e}")))?
        .ok_or_else(|| IntrospectError::missing(stage, column))
}

/// Turns the sizes in `sys.columns` into a native type. `raw` is valid DDL.
pub(super) fn native(type_name: &str, max_length: i32, precision: i32, scale: i32) -> NativeType {
    let name = type_name.to_ascii_lowercase();
    let length = |bytes_per_char: i32| match u32::try_from(max_length / bytes_per_char) {
        Ok(n) if max_length >= 0 => Length::Chars(n),
        _ => Length::Max,
    };
    let (length, digits, raw) = match name.as_str() {
        "nvarchar" | "nchar" => {
            let len = length(2);
            (Some(len), None, sized(&name, len))
        }
        "varchar" | "char" | "varbinary" | "binary" => {
            let len = length(1);
            (Some(len), None, sized(&name, len))
        }
        "time" | "datetime2" | "datetimeoffset" => {
            (None, u8::try_from(scale).ok(), format!("{name}({scale})"))
        }
        "decimal" | "numeric" => (None, None, format!("{name}({precision},{scale})")),
        _ => (None, None, name.clone()),
    };
    NativeType::new(&name, length, digits, &raw)
}

fn sized(name: &str, length: Length) -> String {
    match length {
        Length::Max => format!("{name}(max)"),
        Length::Chars(n) => format!("{name}({n})"),
    }
}

impl Reader for MssqlReader {
    type Dialect = MsSql;

    const VERSION: &'static str = VERSION;
    const SCHEMAS: &'static str = "SELECT name FROM sys.schemas WHERE name IN ";

    fn session(result: &CanyonRows) -> Result<Session, IntrospectError> {
        const S: &str = "version";
        let row = rows(result, S)?
            .first()
            .ok_or_else(|| IntrospectError::missing(S, "row"))?;
        let product = required(row, S, "v")?;
        let server = version::parse_mssql(&product)
            .ok_or_else(|| IntrospectError::decode(S, format_args!("can't parse `{product}`")))?;
        Ok(Session {
            server,
            default_schema: required(row, S, "s")?,
            no_backslash_escapes: false,
            names: match int(row, S, "k")? {
                0 => NameRules::mssql(&required(row, S, "c")?),
                _ => NameRules::mssql(CONTAINED_CATALOG_COLLATION),
            },
        })
    }

    fn columns_query(w: &mut DdlWriter<MsSql>, schemas: &[String]) {
        w.raw(COLUMNS);
        schema_filter(w, SCHEMA_COLUMN, schemas);
        w.raw(OWN_TABLES).raw(COLUMNS_ORDER);
    }

    fn columns(result: &CanyonRows) -> Result<Vec<RawColumn>, IntrospectError> {
        const C: &str = "columns";
        rows(result, C)?
            .iter()
            .map(|row| {
                let default_name = text(row, C, "default_name")?;
                Ok(RawColumn {
                    schema: required(row, C, "schema_name")?,
                    table: required(row, C, "table_name")?,
                    column: required(row, C, "column_name")?,
                    native: native(
                        &required(row, C, "type_name")?,
                        int(row, C, "max_length")?,
                        int(row, C, "num_precision")?,
                        int(row, C, "num_scale")?,
                    ),
                    nullable: int(row, C, "nullable")? == 1,
                    identity: int(row, C, "is_identity")? == 1,
                    default: text(row, C, "default_sql")?.map(|sql| ColumnDefault::Expr {
                        constraint: default_name.as_deref().map(Ident::from_catalog),
                        sql: CatalogSql::new(sql),
                    }),
                    extra: ColumnExtra {
                        collation: text(row, C, "collation")?.map(CatalogSql::new),
                        generated: int(row, C, "is_computed")? == 1,
                        ..ColumnExtra::default()
                    },
                })
            })
            .collect()
    }

    fn keys_query(w: &mut DdlWriter<MsSql>, schemas: &[String]) {
        w.raw(KEY_CONSTRAINTS);
        schema_filter(w, SCHEMA_COLUMN, schemas);
        w.raw(KEY_CONSTRAINTS_TAIL)
            .raw(OWN_TABLES)
            .raw(" UNION ALL ")
            .raw(FOREIGN_KEYS)
            .raw(ALTERABLE)
            .raw(FOREIGN_KEYS_FROM);
        schema_filter(w, SCHEMA_COLUMN, schemas);
        w.raw(OWN_TABLES).raw(KEYS_ORDER);
    }

    fn incoming_columns_query(w: &mut DdlWriter<MsSql>, schemas: &[String], _: &[RawKey]) {
        w.raw(COLUMNS);
        outside(w, schemas);
        w.raw(
            " AND t.object_id IN (SELECT fk.parent_object_id FROM sys.foreign_keys fk \
            JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id \
            WHERE SCHEMA_NAME(rt.schema_id) IN ",
        );
        bind_list(w, schemas);
        w.raw(")").raw(OWN_TABLES).raw(COLUMNS_ORDER);
    }

    // The catalog of one database, already filtered by schema, so we don't need to name the tables
    fn incoming_keys_query(w: &mut DdlWriter<MsSql>, schemas: &[String], _: &[(&str, &str)]) {
        w.raw(FOREIGN_KEYS).raw(ALTERABLE).raw(FOREIGN_KEYS_FROM);
        outside(w, schemas);
        w.raw(" AND SCHEMA_NAME(rt.schema_id) IN ");
        bind_list(w, schemas);
        w.raw(OWN_TABLES).raw(KEYS_ORDER);
    }

    fn keys(result: &CanyonRows) -> Result<Vec<RawKey>, IntrospectError> {
        const K: &str = "keys";
        rows(result, K)?
            .iter()
            .map(|row| {
                Ok(RawKey {
                    schema: required(row, K, "schema_name")?,
                    table: required(row, K, "table_name")?,
                    name: required(row, K, "name")?,
                    kind: match required(row, K, "kind")?.as_str() {
                        "p" => KeyKind::Primary,
                        "u" => KeyKind::Unique,
                        _ => KeyKind::Foreign,
                    },
                    column: required(row, K, "column_name")?,
                    ordinal: u32::try_from(int(row, K, "ord")?).unwrap_or(u32::MAX),
                    ref_schema: text(row, K, "ref_schema")?,
                    ref_table: text(row, K, "ref_table")?,
                    ref_column: text(row, K, "ref_column")?,
                    fk_options: text(row, K, "fk_options")?,
                    alterable: int(row, K, "alterable")? == 1,
                })
            })
            .collect()
    }

    fn names(result: &CanyonRows, stage: &'static str) -> Result<Vec<String>, IntrospectError> {
        rows(result, stage)?
            .iter()
            .map(|row| required(row, stage, "name"))
            .collect()
    }

    fn counts(result: &CanyonRows, stage: &'static str) -> Result<Vec<i64>, IntrospectError> {
        let row =
            (rows(result, stage)?.first()).ok_or_else(|| IntrospectError::missing(stage, "row"))?;
        (0..row.len())
            .map(|i| {
                row.try_get::<i64, _>(i)
                    .map_err(|e| IntrospectError::decode(stage, format_args!("column {i}: {e}")))?
                    .ok_or_else(|| IntrospectError::missing(stage, &format!("column {i}")))
            })
            .collect()
    }

    fn keyed_names(
        result: &CanyonRows,
        stage: &'static str,
    ) -> Result<Vec<(usize, String)>, IntrospectError> {
        rows(result, stage)?
            .iter()
            .map(|row| {
                Ok((
                    key(int(row, stage, "k")?, stage)?,
                    required(row, stage, "name")?,
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Case;

    #[test]
    fn a_contained_database_ignores_case() {
        let rules = NameRules::mssql(CONTAINED_CATALOG_COLLATION);
        assert_eq!(
            (rules.tables, rules.columns),
            (Case::Ignored, Case::Ignored)
        );
    }

    #[test]
    fn native_types_from_sys_columns() {
        let n = native("nvarchar", -1, 0, 0);
        assert_eq!(
            (n.length, n.raw.as_str()),
            (Some(Length::Max), "nvarchar(max)")
        );
        let n = native("nvarchar", 40, 0, 0);
        assert_eq!(
            (n.length, n.raw.as_str()),
            (Some(Length::Chars(20)), "nvarchar(20)")
        );
        let n = native("varchar", 30, 0, 0);
        assert_eq!(
            (n.length, n.raw.as_str()),
            (Some(Length::Chars(30)), "varchar(30)")
        );
        let n = native("datetime2", 8, 27, 7);
        assert_eq!((n.precision, n.raw.as_str()), (Some(7), "datetime2(7)"));
        let n = native("time", 4, 12, 3);
        assert_eq!((n.precision, n.raw.as_str()), (Some(3), "time(3)"));
        assert_eq!(native("decimal", 9, 10, 2).raw.as_str(), "decimal(10,2)");
        assert_eq!(native("INT", 4, 10, 0).raw.as_str(), "int");
    }

    #[test]
    fn keys_include_unique_constraints() {
        let mut w = DdlWriter::<MsSql>::new();
        MssqlReader::keys_query(&mut w, &["dbo".into()]);
        let sql = w.finish().sql;
        assert!(sql.contains("kc.type IN ('PK', 'UQ')"), "{sql}");
        // A disabled UNIQUE enforces nothing, and no foreign key can use it (1776)
        assert!(
            sql.contains(
                "AND (kc.type = 'PK' OR EXISTS (SELECT 1 FROM sys.indexes i \
                WHERE i.object_id = kc.parent_object_id AND i.index_id = kc.unique_index_id \
                AND i.is_disabled = 0))"
            ),
            "{sql}"
        );
        assert!(
            sql.contains("CASE kc.type WHEN 'PK' THEN 'p' ELSE 'u' END AS kind"),
            "{sql}"
        );
    }

    #[test]
    fn both_key_halves_are_filtered() {
        let mut w = DdlWriter::<MsSql>::new();
        MssqlReader::keys_query(&mut w, &["dbo".into(), "s1".into()]);
        let st = w.finish();
        assert_eq!(st.sql.matches("SCHEMA_NAME(t.schema_id) IN (@P").count(), 2);
        assert!(st.sql.contains("IN (@P1, @P2)") && st.sql.contains("IN (@P3, @P4)"));
        assert_eq!(st.sql.matches(OWN_TABLES).count(), 2);
        // A table without an entity may be one that Canyon's login can't alter
        assert!(st.sql.contains(ALTERABLE));
        assert!(st.sql.ends_with(KEYS_ORDER));
        assert_eq!(st.params.len(), 4);
    }

    #[test]
    fn incoming_keys_and_their_columns() {
        let schemas = ["dbo".to_owned(), "s1".to_owned()];
        let mut w = DdlWriter::<MsSql>::new();
        MssqlReader::incoming_keys_query(&mut w, &schemas, &[]);
        let st = w.finish();
        assert!(st.sql.starts_with(FOREIGN_KEYS), "{}", st.sql);
        assert!(
            st.sql.contains(
                " WHERE SCHEMA_NAME(t.schema_id) NOT IN (@P1, @P2) \
                 AND SCHEMA_NAME(rt.schema_id) IN (@P3, @P4)"
            ),
            "{}",
            st.sql
        );
        assert!(st.sql.contains("N'OBJECT', N'ALTER') AS alterable"));
        assert!(st.sql.ends_with(KEYS_ORDER));
        assert_eq!(st.params.len(), 4);

        let mut w = DdlWriter::<MsSql>::new();
        MssqlReader::incoming_columns_query(&mut w, &schemas, &[]);
        let st = w.finish();
        assert!(
            st.sql
                .contains(" WHERE SCHEMA_NAME(t.schema_id) NOT IN (@P1, @P2) AND t.object_id IN")
        );
        assert!(
            st.sql
                .contains("WHERE SCHEMA_NAME(rt.schema_id) IN (@P3, @P4))"),
            "{}",
            st.sql
        );
        assert_eq!(st.params.len(), 4);
    }
}
