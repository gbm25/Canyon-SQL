//! The MySQL catalog: `information_schema`. A schema is a database, and the default one is
//! the connection's database.

use super::{InnodbForeignKey, IntrospectError, KeyKind, RawColumn, RawKey, Reader, Session};
use super::{bind_list, bind_rows, key, schema_filter, version};
use crate::dialect::DdlWriter;
use crate::dialect::mysql::{CURRENT_GRANTEE, is_bit_value};
use crate::model::{
    CatalogSql, ColumnDefault, ColumnExtra, Ident, Length, NameRules, NativeType, QualifiedName,
};
use canyon_core::query::querybuilder::syntax::dialect::MySql;
use canyon_core::rows::CanyonRows;
use mysql_async::Row;
use mysql_async::prelude::FromValue;

pub(super) struct MysqlReader;

const VERSION: &str = "SELECT VERSION(), DATABASE(), \
    FIND_IN_SET('NO_BACKSLASH_ESCAPES', @@SESSION.sql_mode) > 0, @@lower_case_table_names";

const COLUMNS: &str = "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE, \
    c.COLUMN_TYPE, c.CHARACTER_MAXIMUM_LENGTH, c.DATETIME_PRECISION, c.IS_NULLABLE, c.EXTRA, \
    c.COLUMN_DEFAULT, c.COLLATION_NAME, c.COLUMN_COMMENT \
    FROM information_schema.COLUMNS c \
    JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME";
const COLUMNS_TAIL: &str =
    " AND t.TABLE_TYPE = 'BASE TABLE' ORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION";

const KEYS: &str = "SELECT k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, tc.CONSTRAINT_TYPE, \
    k.COLUMN_NAME, k.ORDINAL_POSITION, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, \
    k.REFERENCED_COLUMN_NAME, \
    CASE WHEN tc.CONSTRAINT_TYPE = 'FOREIGN KEY' THEN NULLIF(CONCAT_WS(' ', \
      CASE WHEN rc.UPDATE_RULE NOT IN ('NO ACTION', 'RESTRICT') THEN CONCAT('ON UPDATE ', rc.UPDATE_RULE) END, \
      CASE WHEN rc.DELETE_RULE NOT IN ('NO ACTION', 'RESTRICT') THEN CONCAT('ON DELETE ', rc.DELETE_RULE) END), \
      '') END";
// In InnoDB RESTRICT is the same as NO ACTION, which is what a key Canyon writes gets, so
// neither counts as an option.
// The right to alter a table: the current user's grants, named `'user'@'host'` like the
// privilege views name them. Those views only have direct grants, so a right that comes
// from a role looks missing
const ALTERABLE: &str = ", (EXISTS (SELECT 1 FROM information_schema.USER_PRIVILEGES p \
      WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'ALTER') \
    OR EXISTS (SELECT 1 FROM information_schema.SCHEMA_PRIVILEGES p \
      WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'ALTER' AND k.TABLE_SCHEMA LIKE p.TABLE_SCHEMA) \
    OR EXISTS (SELECT 1 FROM information_schema.TABLE_PRIVILEGES p \
      WHERE p.GRANTEE = g.grantee AND p.PRIVILEGE_TYPE = 'ALTER' \
      AND p.TABLE_SCHEMA = k.TABLE_SCHEMA AND p.TABLE_NAME = k.TABLE_NAME))";
const INCOMING_FROM: &str = " FROM information_schema.REFERENTIAL_CONSTRAINTS rc \
    JOIN information_schema.KEY_COLUMN_USAGE k ON k.CONSTRAINT_SCHEMA = rc.CONSTRAINT_SCHEMA \
      AND k.TABLE_NAME = rc.TABLE_NAME AND k.CONSTRAINT_NAME = rc.CONSTRAINT_NAME \
    JOIN information_schema.TABLE_CONSTRAINTS tc ON tc.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
      AND tc.TABLE_SCHEMA = k.TABLE_SCHEMA AND tc.TABLE_NAME = k.TABLE_NAME \
      AND tc.CONSTRAINT_NAME = k.CONSTRAINT_NAME";
const KEYS_FROM: &str = " FROM information_schema.KEY_COLUMN_USAGE k \
    JOIN information_schema.TABLE_CONSTRAINTS tc ON tc.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
      AND tc.TABLE_SCHEMA = k.TABLE_SCHEMA AND tc.TABLE_NAME = k.TABLE_NAME \
      AND tc.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
    LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS rc ON rc.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
      AND rc.TABLE_NAME = k.TABLE_NAME AND rc.CONSTRAINT_NAME = k.CONSTRAINT_NAME";
// Constraints are joined by name, and a UNIQUE key may have the same name as a foreign key,
// so a foreign key only takes the rows that point to something. A UNIQUE here is any
// unique index. One on a prefix (`s(10)`) or an expression isn't plain columns, so we leave
// it out
const KEYS_TAIL: &str = " AND tc.CONSTRAINT_TYPE IN ('PRIMARY KEY', 'FOREIGN KEY', 'UNIQUE') \
    AND (tc.CONSTRAINT_TYPE = 'FOREIGN KEY') = (k.REFERENCED_TABLE_NAME IS NOT NULL) \
    AND (tc.CONSTRAINT_TYPE <> 'UNIQUE' OR NOT EXISTS (SELECT 1 FROM information_schema.STATISTICS s \
      WHERE s.TABLE_SCHEMA = k.TABLE_SCHEMA AND s.TABLE_NAME = k.TABLE_NAME \
      AND s.INDEX_NAME = k.CONSTRAINT_NAME \
      AND (s.SUB_PART IS NOT NULL OR s.EXPRESSION IS NOT NULL))) \
    ORDER BY k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION";

// InnoDB's own list of foreign keys: every key on the server, whatever the login's rights
// (newer servers need PROCESS for it). Names are `db/name`, written as they are. Unlike
// `INNODB_TABLES`, there are no `@002d` escapes (checked on 8.0.16 and 26.7)
const HIDDEN_KEYS: &str = "SELECT f.ID, f.FOR_NAME, f.REF_NAME, c.FOR_COL_NAME, c.REF_COL_NAME \
    FROM information_schema.INNODB_FOREIGN f \
    JOIN information_schema.INNODB_FOREIGN_COLS c ON c.ID = f.ID \
    WHERE f.REF_NAME IN ";
const HIDDEN_KEYS_TAIL: &str = " ORDER BY f.ID, c.POS";

/// `db/table`, the way `INNODB_FOREIGN` names it.
pub(super) fn innodb_name(schema: &str, table: &str) -> String {
    format!("{schema}/{table}")
}

/// The foreign keys that `INNODB_FOREIGN` has into the tables in `names` (made with
/// [`innodb_name`]).
pub(super) fn hidden_keys_query(w: &mut DdlWriter<MySql>, names: &[String]) {
    w.raw(HIDDEN_KEYS);
    bind_list(w, names);
    w.raw(HIDDEN_KEYS_TAIL);
}

/// `db/name` split at the first `/`, with the default schema as `None`. A database name
/// with a `/` is split wrong, because the name alone can't tell. That only happens for the
/// table that has the key, so the key shows with a wrong name but still stops the plan.
fn split_innodb(
    value: &str,
    default_schema: &str,
    names: NameRules,
) -> Option<(Option<Ident>, Ident)> {
    let (db, name) = value.split_once('/')?;
    if db.is_empty() || name.is_empty() {
        return None;
    }
    let schema = (!names.same_table(db, default_schema)).then(|| Ident::from_catalog(db));
    Some((schema, Ident::from_catalog(name)))
}

/// What we compare the rows of `INNODB_FOREIGN` with.
pub(super) struct HiddenLookup<'a> {
    pub(super) default_schema: &'a str,
    /// The tables we asked about, with the name bound in the query ([`innodb_name`]).
    pub(super) asked: &'a [(String, QualifiedName)],
    /// The `db/name` of every foreign key the catalog shows. Those aren't hidden.
    pub(super) seen: &'a [String],
    /// How the server compares names. With `lower_case_table_names` 1 and 2 InnoDB keeps
    /// them in lower case, while `asked` and `seen` have the entities' spelling.
    pub(super) names: NameRules,
}

/// One key per `ID`, with its columns in order, without the keys the catalog shows. A key
/// whose names don't split, or that points to a table we didn't ask about, is left out too.
pub(super) fn hidden_keys(
    result: &CanyonRows,
    lookup: &HiddenLookup<'_>,
) -> Result<Vec<InnodbForeignKey>, IntrospectError> {
    const H: &str = "foreign keys in INNODB_FOREIGN";
    let rows = (rows(result, H)?.iter())
        .map(|row| {
            Ok([
                required(row, H, 0)?,
                required(row, H, 1)?,
                required(row, H, 2)?,
                required(row, H, 3)?,
                required(row, H, 4)?,
            ])
        })
        .collect::<Result<Vec<[String; 5]>, IntrospectError>>()?;
    Ok(group_hidden(rows, lookup))
}

/// Groups rows of `ID, FOR_NAME, REF_NAME, FOR_COL_NAME, REF_COL_NAME` into keys. The rows
/// of a key come one after the other.
fn group_hidden(rows: Vec<[String; 5]>, lookup: &HiddenLookup<'_>) -> Vec<InnodbForeignKey> {
    let mut keys: Vec<InnodbForeignKey> = Vec::new();
    let mut last: Option<(String, bool)> = None;
    for [fk_id, for_name, ref_name, column, ref_column] in rows {
        let (column, ref_column) = (
            Ident::from_catalog(&column),
            Ident::from_catalog(&ref_column),
        );
        if let Some((id, kept)) = &last
            && *id == fk_id
        {
            if let (Some(key), true) = (keys.last_mut(), *kept) {
                key.columns.push(column);
                key.ref_columns.push(ref_column);
            }
            continue;
        }
        let same = |a: &str, b: &str| lookup.names.same_table(a, b);
        let ref_table = (lookup.asked.iter()).find_map(|(n, t)| same(n, &ref_name).then_some(t));
        let parts = (
            split_innodb(&fk_id, lookup.default_schema, lookup.names),
            split_innodb(&for_name, lookup.default_schema, lookup.names),
            ref_table,
        );
        let (Some((_, name)), Some((schema, table)), Some(ref_table)) = parts else {
            last = Some((fk_id, false));
            continue;
        };
        if lookup.seen.iter().any(|s| same(s, &fk_id)) {
            last = Some((fk_id, false));
            continue;
        }
        last = Some((fk_id, true));
        keys.push(InnodbForeignKey {
            table: QualifiedName {
                schema,
                name: table,
            },
            name,
            columns: vec![column],
            ref_table: ref_table.clone(),
            ref_columns: vec![ref_column],
        });
    }
    keys
}

fn rows<'a>(rows: &'a CanyonRows, stage: &'static str) -> Result<&'a [Row], IntrospectError> {
    rows.get_mysql_rows()
        .map_err(|e| IntrospectError::decode(stage, e))
}

/// A nullable value by position. `Row::get` would panic on a value it can't convert.
fn opt<T: FromValue>(
    row: &Row,
    stage: &'static str,
    i: usize,
) -> Result<Option<T>, IntrospectError> {
    match row.get_opt::<Option<T>, _>(i) {
        Some(Ok(value)) => Ok(value),
        Some(Err(e)) => Err(IntrospectError::decode(
            stage,
            format_args!("column {i}: {e}"),
        )),
        None => Err(IntrospectError::missing(stage, &format!("column {i}"))),
    }
}

fn required<T: FromValue>(row: &Row, stage: &'static str, i: usize) -> Result<T, IntrospectError> {
    opt(row, stage, i)?.ok_or_else(|| IntrospectError::missing(stage, &format!("column {i}")))
}

/// `COLUMN_DEFAULT` is SQL only when `EXTRA` says `DEFAULT_GENERATED`, or for a `bit`
/// value (`b'1'`). Otherwise it's the value itself, without quotes.
fn default_of(
    value: Option<String>,
    extra: &str,
    data_type: &str,
) -> Result<Option<ColumnDefault>, IntrospectError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let bit_value = data_type.eq_ignore_ascii_case("bit") && is_bit_value(&value);
    Ok(Some(if extra.contains("DEFAULT_GENERATED") {
        ColumnDefault::Expr {
            constraint: None,
            sql: expression(value)?,
        }
    } else if bit_value {
        ColumnDefault::Expr {
            constraint: None,
            sql: CatalogSql::new(value),
        }
    } else {
        ColumnDefault::Literal {
            constraint: None,
            value,
        }
    }))
}

/// An expression default as SQL. MySQL 8 shows its quotes escaped with a backslash
/// (`concat(_utf8mb4\'a\')`). We only undo that when it's there, and the result must end
/// outside any quoted text, otherwise text from inside a string would become SQL.
fn expression(value: String) -> Result<CatalogSql, IntrospectError> {
    let sql = if value.contains("\\'") {
        let mut out = String::with_capacity(value.len());
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            out.push(if c == '\\' {
                chars.next().unwrap_or(c)
            } else {
                c
            });
        }
        out
    } else {
        value
    };
    if quotes_balanced(&sql) {
        Ok(CatalogSql::new(sql))
    } else {
        Err(IntrospectError::decode(
            "columns",
            format_args!("can't read the default `{sql}` back as SQL"),
        ))
    }
}

/// `true` if every `'…'`, `"…"` and `` `…` `` is closed (with doubled quotes and backslash
/// escapes inside).
fn quotes_balanced(sql: &str) -> bool {
    let mut open: Option<char> = None;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match open {
            None if matches!(c, '\'' | '"' | '`') => open = Some(c),
            None => {}
            Some(q) if c == '\\' && q != '`' => {
                chars.next();
            }
            Some(q) if c == q => {
                if chars.peek() == Some(&q) {
                    chars.next();
                } else {
                    open = None;
                }
            }
            Some(_) => {}
        }
    }
    open.is_none()
}

/// `on update CURRENT_TIMESTAMP(6)` in `EXTRA`.
fn on_update(extra: &str) -> Option<CatalogSql> {
    const MARK: &str = "on update ";
    let at = extra.to_ascii_lowercase().find(MARK)?;
    extra[at + MARK.len()..]
        .split_whitespace()
        .next()
        .map(CatalogSql::new)
}

impl Reader for MysqlReader {
    type Dialect = MySql;

    const VERSION: &'static str = VERSION;
    const SCHEMAS: &'static str =
        "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME IN ";

    fn session(result: &CanyonRows) -> Result<Session, IntrospectError> {
        const S: &str = "version";
        let row = rows(result, S)?
            .first()
            .ok_or_else(|| IntrospectError::missing(S, "row"))?;
        let version_text: String = required(row, S, 0)?;
        let default_schema: String = opt(row, S, 1)?
            .ok_or_else(|| IntrospectError::decode(S, "the connection has no database selected"))?;
        let server = version::parse_mysql(&version_text).ok_or_else(|| {
            IntrospectError::decode(S, format_args!("can't parse `{version_text}`"))
        })?;
        Ok(Session {
            server,
            default_schema,
            no_backslash_escapes: required::<i64>(row, S, 2)? == 1,
            names: NameRules::mysql(required::<i64>(row, S, 3)?),
        })
    }

    fn columns_query(w: &mut DdlWriter<MySql>, schemas: &[String]) {
        w.raw(COLUMNS);
        schema_filter(w, "c.TABLE_SCHEMA", schemas);
        w.raw(COLUMNS_TAIL);
    }

    fn columns(result: &CanyonRows) -> Result<Vec<RawColumn>, IntrospectError> {
        const C: &str = "columns";
        rows(result, C)?
            .iter()
            .map(|row| {
                let data_type: String = required(row, C, 3)?;
                let column_type: String = required(row, C, 4)?;
                let length = opt::<u64>(row, C, 5)?
                    .and_then(|n| u32::try_from(n).ok())
                    .map(Length::Chars);
                let precision = opt::<u64>(row, C, 6)?.and_then(|n| u8::try_from(n).ok());
                let extra: String = opt(row, C, 8)?.unwrap_or_default();
                let default: Option<String> = opt(row, C, 9)?;
                let default_hidden = default.is_none() && extra.contains("DEFAULT_GENERATED");
                Ok(RawColumn {
                    schema: required(row, C, 0)?,
                    table: required(row, C, 1)?,
                    column: required(row, C, 2)?,
                    native: NativeType::new(&data_type, length, precision, &column_type),
                    nullable: required::<String>(row, C, 7)? == "YES",
                    identity: extra.contains("auto_increment"),
                    default: default_of(default, &extra, &data_type)?,
                    extra: ColumnExtra {
                        collation: opt::<String>(row, C, 10)?.map(CatalogSql::new),
                        comment: opt::<String>(row, C, 11)?.filter(|c| !c.is_empty()),
                        on_update: on_update(&extra),
                        generated: extra.contains("VIRTUAL GENERATED")
                            || extra.contains("STORED GENERATED"),
                        invisible: extra.contains("INVISIBLE"),
                        default_hidden,
                    },
                })
            })
            .collect()
    }

    fn keys_query(w: &mut DdlWriter<MySql>, schemas: &[String]) {
        w.raw(KEYS).raw(", 1").raw(KEYS_FROM);
        schema_filter(w, "k.TABLE_SCHEMA", schemas);
        w.raw(KEYS_TAIL);
    }

    // `information_schema` covers the whole server. We look up `REFERENTIAL_CONSTRAINTS` by
    // the referenced table first, then the key's columns by its name. That takes 0.9 ms
    // with 100 other databases and 2000 keys on the server. Filtering `KEY_COLUMN_USAGE` on
    // the referenced table scans every key instead (20 ms)
    fn incoming_keys_query(w: &mut DdlWriter<MySql>, schemas: &[String], tables: &[(&str, &str)]) {
        w.raw("SELECT STRAIGHT_JOIN ")
            .raw(&KEYS["SELECT ".len()..])
            .raw(ALTERABLE)
            .raw(INCOMING_FROM)
            .raw(" JOIN (SELECT ")
            .raw(CURRENT_GRANTEE)
            .raw(" AS grantee) g");
        w.raw(" WHERE (rc.UNIQUE_CONSTRAINT_SCHEMA, rc.REFERENCED_TABLE_NAME) IN ");
        let rows: Vec<[&str; 2]> = (tables.iter()).map(|&(s, t)| [s, t]).collect();
        bind_rows(w, &rows);
        w.raw(" AND rc.CONSTRAINT_SCHEMA NOT IN ");
        bind_list(w, schemas);
        w.raw(KEYS_TAIL);
    }

    fn incoming_columns_query(w: &mut DdlWriter<MySql>, _: &[String], keys: &[RawKey]) {
        w.raw(COLUMNS)
            .raw(" WHERE (c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME) IN ");
        let rows: Vec<[&str; 3]> = (keys.iter())
            .map(|k| [k.schema.as_str(), k.table.as_str(), k.column.as_str()])
            .collect();
        bind_rows(w, &rows);
        w.raw(COLUMNS_TAIL);
    }

    fn keys(result: &CanyonRows) -> Result<Vec<RawKey>, IntrospectError> {
        const K: &str = "keys";
        rows(result, K)?
            .iter()
            .map(|row| {
                Ok(RawKey {
                    schema: required(row, K, 0)?,
                    table: required(row, K, 1)?,
                    name: required(row, K, 2)?,
                    kind: match required::<String>(row, K, 3)?.as_str() {
                        "PRIMARY KEY" => KeyKind::Primary,
                        "UNIQUE" => KeyKind::Unique,
                        _ => KeyKind::Foreign,
                    },
                    column: required(row, K, 4)?,
                    ordinal: u32::try_from(required::<u64>(row, K, 5)?).unwrap_or(u32::MAX),
                    ref_schema: opt(row, K, 6)?,
                    ref_table: opt(row, K, 7)?,
                    ref_column: opt(row, K, 8)?,
                    fk_options: opt(row, K, 9)?,
                    alterable: required::<i64>(row, K, 10)? == 1,
                })
            })
            .collect()
    }

    fn names(result: &CanyonRows, stage: &'static str) -> Result<Vec<String>, IntrospectError> {
        rows(result, stage)?
            .iter()
            .map(|row| required(row, stage, 0))
            .collect()
    }

    fn counts(result: &CanyonRows, stage: &'static str) -> Result<Vec<i64>, IntrospectError> {
        let row =
            (rows(result, stage)?.first()).ok_or_else(|| IntrospectError::missing(stage, "row"))?;
        (0..row.len()).map(|i| required(row, stage, i)).collect()
    }

    fn keyed_names(
        result: &CanyonRows,
        stage: &'static str,
    ) -> Result<Vec<(usize, String)>, IntrospectError> {
        rows(result, stage)?
            .iter()
            .map(|row| {
                Ok((
                    key(required::<i64>(row, stage, 0)?, stage)?,
                    required(row, stage, 1)?,
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default(value: &str, extra: &str, data_type: &str) -> ColumnDefault {
        default_of(Some(value.into()), extra, data_type)
            .unwrap()
            .unwrap()
    }

    fn literal(value: &str) -> ColumnDefault {
        ColumnDefault::Literal {
            constraint: None,
            value: value.into(),
        }
    }

    fn expr(sql: &str) -> ColumnDefault {
        ColumnDefault::Expr {
            constraint: None,
            sql: CatalogSql::new(sql),
        }
    }

    #[test]
    fn defaults_are_values_unless_generated() {
        assert_eq!(default("x'y", "", "varchar"), literal("x'y"));
        assert_eq!(default("1", "", "tinyint"), literal("1"));
        assert_eq!(
            default(
                "CURRENT_TIMESTAMP(6)",
                "DEFAULT_GENERATED on update CURRENT_TIMESTAMP(6)",
                "datetime"
            ),
            expr("CURRENT_TIMESTAMP(6)")
        );
        assert_eq!(default_of(None, "auto_increment", "int").unwrap(), None);
    }

    #[test]
    fn bit_values_are_sql_by_type_only() {
        assert_eq!(default("b'1'", "", "bit"), expr("b'1'"));
        assert_eq!(default("b'1'", "", "varchar"), literal("b'1'"));
        let sneaky = "b'1'); DROP TABLE x; -- ";
        assert_eq!(default(sneaky, "", "bit"), literal(sneaky));
        assert_eq!(default(sneaky, "", "varchar"), literal(sneaky));
    }

    #[test]
    fn escaped_expressions_are_unescaped() {
        // How MySQL shows `DEFAULT (concat('a','b'))` and `DEFAULT ('it''s')`
        assert_eq!(
            default(
                r"concat(_utf8mb4\'a\',_utf8mb4\'b\')",
                "DEFAULT_GENERATED",
                "varchar"
            ),
            expr("concat(_utf8mb4'a',_utf8mb4'b')")
        );
        assert_eq!(
            default(r"_utf8mb4\'it\\\'s\'", "DEFAULT_GENERATED", "varchar"),
            expr(r"_utf8mb4'it\'s'")
        );
        assert_eq!(
            default("(`n` * 2)", "DEFAULT_GENERATED", "int"),
            expr("(`n` * 2)")
        );
    }

    #[test]
    fn expressions_that_would_end_a_string_early_are_refused() {
        // Not escaped, so it's kept as it is
        assert_eq!(
            default("concat('a','b')", "DEFAULT_GENERATED", "varchar"),
            expr("concat('a','b')")
        );
        // Unescaping these would leave a quote open, and text from inside a string would
        // become SQL, so they're refused
        for value in [r"_utf8mb4'a\'b'", r"concat(\'a)"] {
            assert!(
                default_of(Some(value.into()), "DEFAULT_GENERATED", "varchar").is_err(),
                "{value}"
            );
        }
        assert!(quotes_balanced("'a''b' \"c\" `d`"));
        assert!(!quotes_balanced("'a"));
    }

    #[test]
    fn on_update_comes_from_extra() {
        let read = |extra: &str| on_update(extra).map(|s| s.as_str().to_owned());
        assert_eq!(
            read("DEFAULT_GENERATED on update CURRENT_TIMESTAMP(6)").as_deref(),
            Some("CURRENT_TIMESTAMP(6)")
        );
        assert_eq!(
            read("on update CURRENT_TIMESTAMP INVISIBLE").as_deref(),
            Some("CURRENT_TIMESTAMP")
        );
        assert_eq!(read("DEFAULT_GENERATED"), None);
        assert_eq!(read(""), None);
    }

    /// `UNIQUE` rows are read, but prefix and functional ones are left out, because they
    /// aren't plain columns.
    #[test]
    fn keys_include_plain_uniques_only() {
        let mut w = DdlWriter::<MySql>::new();
        MysqlReader::keys_query(&mut w, &["db".into()]);
        let sql = w.finish().sql;
        assert!(
            sql.contains("tc.CONSTRAINT_TYPE IN ('PRIMARY KEY', 'FOREIGN KEY', 'UNIQUE')"),
            "{sql}"
        );
        assert!(
            sql.contains("s.SUB_PART IS NOT NULL OR s.EXPRESSION IS NOT NULL"),
            "{sql}"
        );
        assert!(
            sql.contains("tc.CONSTRAINT_TYPE <> 'UNIQUE' OR NOT EXISTS"),
            "{sql}"
        );
    }

    #[test]
    fn schemas_are_bound() {
        let mut w = DdlWriter::<MySql>::new();
        MysqlReader::columns_query(&mut w, &["db".into(), "db_s1".into()]);
        let st = w.finish();
        assert!(
            st.sql
                .contains(" WHERE c.TABLE_SCHEMA IN (?, ?) AND t.TABLE_TYPE")
        );
        assert_eq!(st.params.len(), 2);
    }

    #[test]
    fn incoming_keys_and_their_columns() {
        let schemas = ["app".to_owned(), "s1".to_owned()];
        let tables = [("app", "t0"), ("s1", "u")];
        let mut w = DdlWriter::<MySql>::new();
        MysqlReader::incoming_keys_query(&mut w, &schemas, &tables);
        let st = w.finish();
        assert!(
            st.sql.contains(
                " WHERE (rc.UNIQUE_CONSTRAINT_SCHEMA, rc.REFERENCED_TABLE_NAME) IN ((?, ?), (?, ?)) \
                 AND rc.CONSTRAINT_SCHEMA NOT IN (?, ?) AND tc.CONSTRAINT_TYPE"
            ),
            "{}",
            st.sql
        );
        assert!(
            st.sql
                .starts_with("SELECT STRAIGHT_JOIN k.TABLE_SCHEMA, k.TABLE_NAME")
        );
        assert!(st.sql.contains("k.TABLE_SCHEMA LIKE p.TABLE_SCHEMA"));
        assert_eq!(st.params.len(), 6);

        let key = RawKey {
            schema: "other".into(),
            table: "x".into(),
            name: "x_r_fkey".into(),
            kind: KeyKind::Foreign,
            column: "r".into(),
            ordinal: 1,
            ref_schema: Some("app".into()),
            ref_table: Some("t0".into()),
            ref_column: Some("id".into()),
            fk_options: None,
            alterable: true,
        };
        let mut w = DdlWriter::<MySql>::new();
        MysqlReader::incoming_columns_query(&mut w, &schemas, &[key]);
        let st = w.finish();
        assert!(
            st.sql.contains(
                " WHERE (c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME) IN ((?, ?, ?)) AND t.TABLE_TYPE"
            ),
            "{}",
            st.sql
        );
        assert_eq!(st.params.len(), 3);
    }

    #[test]
    fn innodb_names_are_written_as_they_are() {
        assert_eq!(innodb_name("app", "t_0"), "app/t_0");
        assert_eq!(
            innodb_name("shop-prod", "monthly-summary"),
            "shop-prod/monthly-summary"
        );
        assert_eq!(innodb_name("my db", "tête"), "my db/tête");

        let mut w = DdlWriter::<MySql>::new();
        hidden_keys_query(&mut w, &["app/t0".into(), "s1/u".into()]);
        let st = w.finish();
        assert!(
            st.sql.contains(
                "FROM information_schema.INNODB_FOREIGN f \
                 JOIN information_schema.INNODB_FOREIGN_COLS c ON c.ID = f.ID \
                 WHERE f.REF_NAME IN (?, ?) ORDER BY f.ID, c.POS"
            ),
            "{}",
            st.sql
        );
        assert_eq!(st.params.len(), 2);
    }

    #[test]
    fn hidden_keys_match_names_that_only_differ_in_case_where_mysql_ignores_it() {
        let row = |fk: &str, from: &str, to: &str| [fk, from, to, "team", "id"].map(str::to_owned);
        // With lower_case_table_names 1 InnoDB has every name in lower case
        let rows = vec![
            row("app/player_team_fkey", "app/player", "app/team"),
            row("stats/seen_fkey", "stats/daily", "app/team"),
        ];
        let team = QualifiedName {
            schema: None,
            name: Ident::from_catalog("Team"),
        };
        let asked = [("app/team".to_owned(), team.clone())];
        let seen = ["Stats/seen_fkey".to_owned()];
        let lookup = |names| HiddenLookup {
            default_schema: "app",
            asked: &asked,
            seen: &seen,
            names,
        };
        let keys = group_hidden(rows.clone(), &lookup(NameRules::mysql(1)));
        assert_eq!(
            keys,
            [InnodbForeignKey {
                table: QualifiedName {
                    schema: None,
                    name: Ident::from_catalog("player"),
                },
                name: Ident::from_catalog("player_team_fkey"),
                columns: vec![Ident::from_catalog("team")],
                ref_table: team,
                ref_columns: vec![Ident::from_catalog("id")],
            }]
        );
        // Exact names (0): `seen_fkey` is a different key, and both point to `team`, not `Team`
        let asked_exact = [("app/Team".to_owned(), asked[0].1.clone())];
        let exact = HiddenLookup {
            asked: &asked_exact,
            ..lookup(NameRules::mysql(0))
        };
        assert!(group_hidden(rows, &exact).is_empty());
    }

    #[test]
    fn hidden_keys_one_per_id_with_their_columns() {
        let row = |fk: &str, from: &str, to: &str, c: &str, r: &str| {
            [fk, from, to, c, r].map(str::to_owned)
        };
        let rows = vec![
            row("s1/t1_r_fkey", "s1/t1", "app/t0", "a", "x"),
            row("s1/t1_r_fkey", "s1/t1", "app/t0", "b", "y"),
            // A name that doesn't split is left out, and its second row too
            row("t2_fkey", "t2", "app/t0", "a", "x"),
            row("t2_fkey", "t2", "app/t0", "b", "y"),
            row("app/t3_fkey", "app/t3", "app/t0", "r", "x"),
            // Other characters are written as they are, and a `/` in a name stays with it
            row("s-1/k-ey", "s-1/a/b-c", "app/t0", "r-1", "x"),
            // The catalog shows it, so it's left out
            row("s1/seen_fkey", "s1/t1", "app/t0", "a", "x"),
            // It points to a table we didn't ask about, so it's left out
            row("s1/t4_fkey", "s1/t4", "app/zz", "a", "x"),
            // It points into a database whose name has a `/`, and we read it by the name we asked for
            row("s1/t5_fkey", "s1/t5", "a/b/t9", "a", "x"),
        ];
        let t9 = QualifiedName {
            schema: Some(Ident::from_catalog("a/b")),
            name: Ident::from_catalog("t9"),
        };
        let t0 = QualifiedName {
            schema: None,
            name: Ident::from_catalog("t0"),
        };
        let asked = [("app/t0".to_owned(), t0), ("a/b/t9".to_owned(), t9.clone())];
        let seen = ["s1/seen_fkey".to_owned()];
        let lookup = HiddenLookup {
            default_schema: "app",
            asked: &asked,
            seen: &seen,
            names: NameRules::mysql(0),
        };
        let keys = group_hidden(rows, &lookup);
        let ids = |list: &[&str]| {
            list.iter()
                .map(|c| Ident::from_catalog(c))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys,
            [
                InnodbForeignKey {
                    table: QualifiedName {
                        schema: Some(Ident::from_catalog("s1")),
                        name: Ident::from_catalog("t1"),
                    },
                    name: Ident::from_catalog("t1_r_fkey"),
                    columns: ids(&["a", "b"]),
                    ref_table: QualifiedName {
                        schema: None,
                        name: Ident::from_catalog("t0"),
                    },
                    ref_columns: ids(&["x", "y"]),
                },
                InnodbForeignKey {
                    table: QualifiedName {
                        schema: None,
                        name: Ident::from_catalog("t3"),
                    },
                    name: Ident::from_catalog("t3_fkey"),
                    columns: ids(&["r"]),
                    ref_table: QualifiedName {
                        schema: None,
                        name: Ident::from_catalog("t0"),
                    },
                    ref_columns: ids(&["x"]),
                },
                InnodbForeignKey {
                    table: QualifiedName {
                        schema: Some(Ident::from_catalog("s-1")),
                        name: Ident::from_catalog("a/b-c"),
                    },
                    name: Ident::from_catalog("k-ey"),
                    columns: ids(&["r-1"]),
                    ref_table: QualifiedName {
                        schema: None,
                        name: Ident::from_catalog("t0"),
                    },
                    ref_columns: ids(&["x"]),
                },
                InnodbForeignKey {
                    table: QualifiedName {
                        schema: Some(Ident::from_catalog("s1")),
                        name: Ident::from_catalog("t5"),
                    },
                    name: Ident::from_catalog("t5_fkey"),
                    columns: ids(&["a"]),
                    ref_table: t9,
                    ref_columns: ids(&["x"]),
                },
            ]
        );
    }
}
