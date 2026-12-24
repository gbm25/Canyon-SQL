//! Reads the real schema of the database into the model: tables, columns, defaults,
//! primary and foreign keys, UNIQUE constraints, and the server version. It only reads.

#[cfg(feature = "mssql")]
mod mssql;
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod pg;
pub(crate) mod version;

use crate::dialect::{DdlDialect, DdlWriter};
#[cfg(feature = "mysql")]
use crate::error::{ServerCode, server_code};
#[cfg(feature = "mysql")]
use crate::model::{Case, fold};
use crate::model::{
    ColumnDef, ColumnDefault, ColumnExtra, ForeignKey, ForeignKeyExtra, Generated, Ident, Logical,
    NameRules, NativeType, PrimaryKey, QualifiedName, SchemaModel, TableDef, UniqueKey,
};
use crate::op::{Param, ServerVersion, Statement};
use canyon_core::connection::contracts::DbConnection;
use canyon_core::connection::database_type::DatabaseType;
use canyon_core::error::CanyonError;
use canyon_core::rows::CanyonRows;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::dialect::SNAPSHOT_TABLE;
use crate::memory::{HISTORY_TABLE, LEGACY_TABLE};

/// Tables Canyon keeps for itself in the default schema. They're never part of the user's model.
pub(crate) const CANYON_TABLES: [&str; 3] = [SNAPSHOT_TABLE, HISTORY_TABLE, LEGACY_TABLE];

/// One column, as a catalog shows it.
#[derive(Debug, Clone)]
pub(crate) struct RawColumn {
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) native: NativeType,
    pub(crate) nullable: bool,
    pub(crate) identity: bool,
    pub(crate) default: Option<ColumnDefault>,
    pub(crate) extra: ColumnExtra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyKind {
    Primary,
    Foreign,
    Unique,
}

/// One row for each column of a key. `ordinal` starts at 1.
#[derive(Debug, Clone)]
pub(crate) struct RawKey {
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) name: String,
    pub(crate) kind: KeyKind,
    pub(crate) column: String,
    pub(crate) ordinal: u32,
    pub(crate) ref_schema: Option<String>,
    pub(crate) ref_table: Option<String>,
    pub(crate) ref_column: Option<String>,
    /// The options of a foreign key that Canyon doesn't write (see [`ForeignKeyExtra`]).
    pub(crate) fk_options: Option<String>,
    /// The connection is allowed to alter the key's table.
    pub(crate) alterable: bool,
}

/// MySQL: a foreign key that `INNODB_FOREIGN` lists, with its names as the database has
/// them (the default schema as `None`). The ones the catalog views didn't show are on
/// tables the login has no right on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InnodbForeignKey {
    pub(crate) table: QualifiedName,
    pub(crate) name: Ident,
    pub(crate) columns: Vec<Ident>,
    pub(crate) ref_table: QualifiedName,
    pub(crate) ref_columns: Vec<Ident>,
}

/// What the database has.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Catalog {
    /// The server's version. No planning rule reads it yet. We keep it for rules that will
    /// depend on the version, and the tests use it to skip cases. It's `None` when Canyon
    /// can't read the version text. That doesn't stop the run, because nothing needs it.
    /// A rule that does need it should take `None` as the oldest version we support.
    pub server: Option<ServerVersion>,
    /// The connection's default schema (MySQL: its database).
    pub default_schema: String,
    /// The schemas we asked for, besides the default one, that exist.
    pub existing_schemas: Vec<Ident>,
    /// MySQL's `NO_BACKSLASH_ESCAPES` sql_mode. Always false on the other backends.
    pub no_backslash_escapes: bool,
    /// How the server compares names. Where it ignores case, the run gives the names read
    /// here the entities' spelling before it plans.
    pub names: NameRules,
    /// Which of Canyon's own tables exist in the default schema, sorted. They aren't in
    /// `model`.
    pub canyon_tables: Vec<String>,
    /// The tables of the schemas we asked for, plus the tables of any other schema with a
    /// foreign key into them. Those only come with that key and its columns.
    ///
    /// Where `names` ignores case, the runner gives these names the entities' spelling
    /// before it plans. So compare them with names the server returns through `names`
    /// (`NameRules::same_table` or `same_column`), never with `==`.
    pub model: SchemaModel,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum IntrospectError {
    Query {
        stage: &'static str,
        source: CanyonError,
    },
    Decode {
        stage: &'static str,
        detail: String,
    },
}

impl fmt::Display for IntrospectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Query { stage, source } => {
                write!(f, "reading the database {stage} failed: {source}")
            }
            Self::Decode { stage, detail } => {
                write!(f, "reading the database {stage} failed: {detail}")
            }
        }
    }
}

impl std::error::Error for IntrospectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Query { source, .. } => Some(source),
            Self::Decode { .. } => None,
        }
    }
}

impl IntrospectError {
    pub(crate) fn decode(stage: &'static str, detail: impl fmt::Display) -> Self {
        Self::Decode {
            stage,
            detail: detail.to_string(),
        }
    }

    pub(crate) fn missing(stage: &'static str, what: &str) -> Self {
        Self::decode(stage, format_args!("no value for `{what}`"))
    }
}

/// The real schema: the connection's default schema plus `schemas` (the other ones the
/// entities use, maybe none), and the server version.
///
/// Run it under the migration lock when you can, and with no DDL transaction open. When
/// `conn` is a pool, each catalog query may go to a different connection, so the reads
/// don't share a snapshot. On SQL Server they wait for another session's uncommitted DDL.
///
/// # Errors
/// A catalog query fails, or returns something that can't be read.
pub async fn introspect(
    conn: &impl DbConnection,
    db_type: DatabaseType,
    schemas: &[Ident],
) -> Result<Catalog, IntrospectError> {
    match db_type {
        #[cfg(feature = "postgres")]
        DatabaseType::PostgreSql => read::<pg::PgReader>(conn, schemas).await,
        #[cfg(feature = "mssql")]
        DatabaseType::SqlServer => read::<mssql::MssqlReader>(conn, schemas).await,
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => read::<mysql::MysqlReader>(conn, schemas).await,
    }
}

/// Runs `statement`, a query whose rows have one text column `name`, and returns them.
///
/// # Errors
/// The query fails, or its rows can't be read as text.
pub(crate) async fn read_names(
    conn: &impl DbConnection,
    db_type: DatabaseType,
    statement: &Statement,
    stage: &'static str,
) -> Result<Vec<String>, IntrospectError> {
    let rows = run(conn, statement, stage).await?;
    match db_type {
        #[cfg(feature = "postgres")]
        DatabaseType::PostgreSql => pg::PgReader::names(&rows, stage),
        #[cfg(feature = "mssql")]
        DatabaseType::SqlServer => mssql::MssqlReader::names(&rows, stage),
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => mysql::MysqlReader::names(&rows, stage),
    }
}

/// Runs `statement`, a query that returns one row of `BIGINT` columns, and returns them in order.
///
/// # Errors
/// The query fails, or its row can't be read as numbers.
pub(crate) async fn read_counts(
    conn: &impl DbConnection,
    db_type: DatabaseType,
    statement: &Statement,
    stage: &'static str,
) -> Result<Vec<i64>, IntrospectError> {
    let rows = run(conn, statement, stage).await?;
    match db_type {
        #[cfg(feature = "postgres")]
        DatabaseType::PostgreSql => pg::PgReader::counts(&rows, stage),
        #[cfg(feature = "mssql")]
        DatabaseType::SqlServer => mssql::MssqlReader::counts(&rows, stage),
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => mysql::MysqlReader::counts(&rows, stage),
    }
}

/// Runs `statement`, a query whose rows have an integer `k` and a text `name`, and
/// returns them.
///
/// # Errors
/// The query fails, or its rows can't be read.
pub(crate) async fn read_keyed_names(
    conn: &impl DbConnection,
    db_type: DatabaseType,
    statement: &Statement,
    stage: &'static str,
) -> Result<Vec<(usize, String)>, IntrospectError> {
    let rows = run(conn, statement, stage).await?;
    match db_type {
        #[cfg(feature = "postgres")]
        DatabaseType::PostgreSql => pg::PgReader::keyed_names(&rows, stage),
        #[cfg(feature = "mssql")]
        DatabaseType::SqlServer => mssql::MssqlReader::keyed_names(&rows, stage),
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => mysql::MysqlReader::keyed_names(&rows, stage),
    }
}

/// MySQL: the foreign keys into `tables` that the database has but `catalog` doesn't show,
/// because they're on tables the login has no right on. We read them from
/// `INNODB_FOREIGN`. Empty on the other backends: PostgreSQL shows those keys, and SQL
/// Server rolls back if a statement breaks one. `Err` when it can't be read (newer servers
/// need PROCESS). Then the plan runs like it would without this check, with a warning.
///
/// # Errors
/// The query fails for another reason, or returns something we can't read. Then the run
/// stops instead of going on without the check.
#[cfg_attr(not(feature = "mysql"), allow(unused_variables))]
pub(crate) async fn hidden_foreign_keys(
    conn: &impl DbConnection,
    db_type: DatabaseType,
    catalog: &Catalog,
    tables: &[QualifiedName],
) -> Result<Result<Vec<InnodbForeignKey>, Unreadable>, IntrospectError> {
    match db_type {
        #[cfg(feature = "mysql")]
        DatabaseType::MySQL => hidden_mysql_keys(conn, catalog, tables).await,
        #[allow(unreachable_patterns)]
        _ => Ok(Ok(Vec::new())),
    }
}

#[cfg(feature = "mysql")]
async fn hidden_mysql_keys(
    conn: &impl DbConnection,
    catalog: &Catalog,
    tables: &[QualifiedName],
) -> Result<Result<Vec<InnodbForeignKey>, Unreadable>, IntrospectError> {
    const STAGE: &str = "foreign keys in INNODB_FOREIGN";
    let default = catalog.default_schema.as_str();
    // Where the server ignores case, InnoDB keeps the names in lower case, so we bind them
    // that way. The model has the entities' spelling
    let asked: Vec<(String, QualifiedName)> = (tables.iter())
        .map(|t| {
            let schema = t.schema.as_ref().map_or(default, Ident::as_str);
            let name = mysql::innodb_name(schema, t.name.as_str());
            let bound = match catalog.names.tables {
                Case::Ignored => fold(&name),
                Case::Exact => name,
            };
            (bound, t.clone())
        })
        .collect();
    if asked.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let names: Vec<String> = asked.iter().map(|(n, _)| n.clone()).collect();
    let mut w = DdlWriter::<<mysql::MysqlReader as Reader>::Dialect>::new();
    mysql::hidden_keys_query(&mut w, &names);
    let st = w.finish();
    let rows = match conn.query_rows(&st.sql, &st.query_params()).await {
        Ok(rows) => rows,
        Err(source) => match unreadable(&source) {
            Some(why) => {
                tracing::debug!(error = %source, "can't read INNODB_FOREIGN");
                return Ok(Err(why));
            }
            None => {
                return Err(IntrospectError::Query {
                    stage: STAGE,
                    source,
                });
            }
        },
    };
    let seen = seen_keys(&catalog.model, default);
    let lookup = mysql::HiddenLookup {
        default_schema: default,
        asked: &asked,
        seen: &seen,
        names: catalog.names,
    };
    let mut keys = mysql::hidden_keys(&rows, &lookup)?;
    respell_ref_columns(&mut keys, &catalog.model, catalog.names);
    Ok(Ok(keys))
}

/// Gives the columns each key points to the model's spelling. Column names ignore case on
/// MySQL, and the model may spell them differently from how InnoDB stored them.
#[cfg(feature = "mysql")]
fn respell_ref_columns(keys: &mut [InnodbForeignKey], model: &SchemaModel, names: NameRules) {
    for key in keys {
        let Some(t) = model.table(&key.ref_table) else {
            continue;
        };
        for c in &mut key.ref_columns {
            if let Some(col) =
                (t.columns.iter()).find(|col| names.same_column(col.name.as_str(), c.as_str()))
            {
                c.clone_from(&col.name);
            }
        }
    }
}

/// Why `INNODB_FOREIGN` couldn't be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) enum Unreadable {
    /// The login isn't allowed (1227: no PROCESS, 1142 and 1044: no right).
    NoRight,
    /// The server has no such table (1109).
    NoView,
}

/// `Some` when `error` says `INNODB_FOREIGN` can't be read. Any other error is `None`.
#[cfg(feature = "mysql")]
fn unreadable(error: &CanyonError) -> Option<Unreadable> {
    match server_code(error)? {
        ServerCode::Mysql(1227 | 1142 | 1044) => Some(Unreadable::NoRight),
        ServerCode::Mysql(1109) => Some(Unreadable::NoView),
        _ => None,
    }
}

/// `db/name` of every foreign key with a name in `model`, like `INNODB_FOREIGN` writes its
/// `ID` (on MySQL key names are unique in each database).
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
fn seen_keys(model: &SchemaModel, default_schema: &str) -> Vec<String> {
    (model.tables.iter())
        .flat_map(|(name, t)| {
            let db = name.schema.as_ref().map_or(default_schema, Ident::as_str);
            (t.foreign_keys.iter())
                .filter_map(move |fk| fk.name.as_ref().map(|n| format!("{db}/{n}")))
        })
        .collect()
}

/// The answers of the first catalog query.
pub(crate) struct Session {
    pub(crate) server: Option<ServerVersion>,
    pub(crate) default_schema: String,
    pub(crate) no_backslash_escapes: bool,
    pub(crate) names: NameRules,
}

/// The catalog queries of one backend, and how to read their rows.
pub(crate) trait Reader {
    type Dialect: DdlDialect;

    /// The version, the default schema, the backend's flags and how it compares names, in one row.
    const VERSION: &'static str;
    /// The start of the query for the asked schemas that exist. The bound list goes after it.
    const SCHEMAS: &'static str;

    fn session(rows: &CanyonRows) -> Result<Session, IntrospectError>;
    /// The columns query, filtered on `schemas` (the default one first).
    fn columns_query(w: &mut DdlWriter<Self::Dialect>, schemas: &[String]);
    fn columns(rows: &CanyonRows) -> Result<Vec<RawColumn>, IntrospectError>;
    /// The keys query, filtered like the columns query.
    fn keys_query(w: &mut DdlWriter<Self::Dialect>, schemas: &[String]);
    fn keys(rows: &CanyonRows) -> Result<Vec<RawKey>, IntrospectError>;
    /// The foreign keys of tables outside `schemas` that point to a table in them, with
    /// rows like the keys query's. `tables` has (schema, table) of each table we read in them.
    fn incoming_keys_query(
        w: &mut DdlWriter<Self::Dialect>,
        schemas: &[String],
        tables: &[(&str, &str)],
    );
    /// The columns query for the tables of `keys`, which the query above found.
    fn incoming_columns_query(
        w: &mut DdlWriter<Self::Dialect>,
        schemas: &[String],
        keys: &[RawKey],
    );
    /// The rows of a query with one text column `name` (the schemas query, a precheck).
    fn names(rows: &CanyonRows, stage: &'static str) -> Result<Vec<String>, IntrospectError>;
    /// The only row of a query with `BIGINT` columns, in order (a batch of count prechecks).
    fn counts(rows: &CanyonRows, stage: &'static str) -> Result<Vec<i64>, IntrospectError>;
    /// The rows of a query with an integer `k` and a text `name` (a batch of name prechecks).
    fn keyed_names(
        rows: &CanyonRows,
        stage: &'static str,
    ) -> Result<Vec<(usize, String)>, IntrospectError>;
}

/// The `k` of a batch row, the position of its precheck in the batch.
pub(crate) fn key<T: TryInto<usize> + Copy + fmt::Display>(
    k: T,
    stage: &'static str,
) -> Result<usize, IntrospectError> {
    k.try_into().map_err(|_| {
        IntrospectError::decode(stage, format_args!("`k` {k} is no place in the batch"))
    })
}

// Each stage reads its rows in its own block, so they're dropped before the next query
async fn read<R: Reader>(
    conn: &impl DbConnection,
    schemas: &[Ident],
) -> Result<Catalog, IntrospectError> {
    let session = {
        let mut w = DdlWriter::<R::Dialect>::new();
        w.raw(R::VERSION);
        R::session(&run(conn, &w.finish(), "version").await?)?
    };
    // We bind the default schema we read above. The server's own `current_schema()` could
    // answer something else on another connection of the pool
    let wanted: Vec<String> = std::iter::once(session.default_schema.clone())
        .chain(schemas.iter().map(ToString::to_string))
        .collect();
    let columns = {
        let mut w = DdlWriter::<R::Dialect>::new();
        R::columns_query(&mut w, &wanted);
        R::columns(&run(conn, &w.finish(), "columns").await?)?
    };
    let mut keys = {
        let mut w = DdlWriter::<R::Dialect>::new();
        R::keys_query(&mut w, &wanted);
        R::keys(&run(conn, &w.finish(), "keys").await?)?
    };
    // Foreign keys from any other schema into the ones we want. A plan that drops what
    // they point to has to see them. Their tables only come with the columns of those keys
    let mut tables: Vec<(&str, &str)> = (columns.iter())
        .map(|c| (c.schema.as_str(), c.table.as_str()))
        .collect();
    tables.dedup();
    let incoming = if tables.is_empty() {
        Vec::new()
    } else {
        let mut w = DdlWriter::<R::Dialect>::new();
        R::incoming_keys_query(&mut w, &wanted, &tables);
        R::keys(&run(conn, &w.finish(), "foreign keys into the model").await?)?
    };
    let mut columns = columns;
    if !incoming.is_empty() {
        let mut w = DdlWriter::<R::Dialect>::new();
        R::incoming_columns_query(&mut w, &wanted, &incoming);
        let theirs = R::columns(&run(conn, &w.finish(), "columns of those keys").await?)?;
        columns.extend(key_columns_only(theirs, &incoming));
        keys.extend(incoming);
    }
    let existing_schemas = if schemas.is_empty() {
        Vec::new()
    } else {
        let mut w = DdlWriter::<R::Dialect>::new();
        w.raw(R::SCHEMAS);
        bind_list(&mut w, &wanted[1..]);
        R::names(&run(conn, &w.finish(), "schemas").await?, "schemas")?
            .iter()
            .map(|name| Ident::from_catalog(name))
            .collect()
    };
    let mut canyon_tables: Vec<String> = columns
        .iter()
        .filter(|c| c.schema == session.default_schema && CANYON_TABLES.contains(&c.table.as_str()))
        .map(|c| c.table.clone())
        .collect();
    canyon_tables.sort();
    canyon_tables.dedup();
    let model = build_model(
        &session.default_schema,
        columns,
        keys,
        R::Dialect::to_logical,
    )?;
    Ok(Catalog {
        server: session.server,
        default_schema: session.default_schema,
        existing_schemas,
        no_backslash_escapes: session.no_backslash_escapes,
        names: session.names,
        canyon_tables,
        model,
    })
}

/// The columns of `theirs` that a key of `keys` uses. A table outside the model only
/// comes with what its foreign keys need, nothing Canyon could compare.
fn key_columns_only(theirs: Vec<RawColumn>, keys: &[RawKey]) -> Vec<RawColumn> {
    (theirs.into_iter())
        .filter(|c| {
            (keys.iter())
                .any(|k| k.schema == c.schema && k.table == c.table && k.column == c.column)
        })
        .collect()
}

/// Runs one catalog query with its bound parameters.
async fn run(
    conn: &impl DbConnection,
    statement: &Statement,
    stage: &'static str,
) -> Result<CanyonRows, IntrospectError> {
    conn.query_rows(&statement.sql, &statement.query_params())
        .await
        .map_err(|source| IntrospectError::Query { stage, source })
}

/// `(<p1>, <p2>, …)` with the names bound.
pub(crate) fn bind_list<D: DdlDialect>(w: &mut DdlWriter<D>, names: &[String]) {
    w.raw("(");
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            w.raw(", ");
        }
        w.param(Param::Text(name.clone()));
    }
    w.raw(")");
}

/// `((<a1>, <b1>), (<a2>, <b2>), …)` with the values bound, for an `IN` on several columns.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) fn bind_rows<D: DdlDialect, const N: usize>(w: &mut DdlWriter<D>, rows: &[[&str; N]]) {
    w.raw("(");
    for (i, row) in rows.iter().enumerate() {
        w.raw(if i > 0 { ", (" } else { "(" });
        for (j, value) in row.iter().enumerate() {
            if j > 0 {
                w.raw(", ");
            }
            w.param(Param::Text((*value).to_owned()));
        }
        w.raw(")");
    }
    w.raw(")");
}

/// ` WHERE <column> IN (…)` over the schemas we want.
pub(crate) fn schema_filter<D: DdlDialect>(
    w: &mut DdlWriter<D>,
    column: &'static str,
    schemas: &[String],
) {
    w.raw(" WHERE ").raw(column).raw(" IN ");
    bind_list(w, schemas);
}

fn qualify(default_schema: &str, schema: &str, table: &str) -> QualifiedName {
    QualifiedName {
        schema: (schema != default_schema).then(|| Ident::from_catalog(schema)),
        name: Ident::from_catalog(table),
    }
}

/// Turns the catalog rows into the model. It leaves Canyon's own tables in the default
/// schema out.
///
/// # Errors
/// A foreign key row without the table or column it points to.
pub(crate) fn build_model(
    default_schema: &str,
    columns: Vec<RawColumn>,
    mut keys: Vec<RawKey>,
    to_logical: fn(&NativeType) -> Logical,
) -> Result<SchemaModel, IntrospectError> {
    let ours =
        |schema: &str, table: &str| schema == default_schema && CANYON_TABLES.contains(&table);
    let mut tables: BTreeMap<QualifiedName, TableDef> = BTreeMap::new();
    let mut identities: BTreeSet<(QualifiedName, Ident)> = BTreeSet::new();

    for raw in columns.into_iter().filter(|c| !ours(&c.schema, &c.table)) {
        let name = qualify(default_schema, &raw.schema, &raw.table);
        let column = Ident::from_catalog(&raw.column);
        if raw.identity {
            identities.insert((name.clone(), column.clone()));
        }
        let table = tables.entry(name.clone()).or_insert_with(|| TableDef {
            entity: None,
            name,
            columns: Vec::new(),
            primary_key: None,
            foreign_keys: Vec::new(),
            unique_keys: Vec::new(),
        });
        table.columns.push(ColumnDef {
            name: column,
            ty: to_logical(&raw.native),
            nullable: raw.nullable,
            default: raw.default,
            extra: raw.extra,
        });
    }

    keys.sort_by(|a, b| {
        (&a.schema, &a.table, &a.name, a.ordinal).cmp(&(&b.schema, &b.table, &b.name, b.ordinal))
    });
    for key in keys {
        let Some(table) = tables.get_mut(&qualify(default_schema, &key.schema, &key.table)) else {
            continue;
        };
        let column = Ident::from_catalog(&key.column);
        let name = Some(Ident::from_catalog(&key.name));
        match key.kind {
            KeyKind::Primary => {
                let pk = table.primary_key.get_or_insert_with(|| PrimaryKey {
                    name,
                    columns: Vec::new(),
                    generated: None,
                });
                pk.columns.push(column);
            }
            KeyKind::Foreign => {
                let (Some(ref_table), Some(ref_column)) = (&key.ref_table, &key.ref_column) else {
                    return Err(IntrospectError::decode(
                        "keys",
                        format_args!(
                            "foreign key `{}` on `{}` has no referenced column",
                            key.name, key.table
                        ),
                    ));
                };
                let ref_column = Ident::from_catalog(ref_column);
                match table.foreign_keys.iter_mut().find(|fk| fk.name == name) {
                    Some(fk) => {
                        fk.columns.push(column);
                        fk.ref_columns.push(ref_column);
                    }
                    None => {
                        let ref_schema = key.ref_schema.as_deref().unwrap_or(default_schema);
                        table.foreign_keys.push(ForeignKey {
                            name,
                            columns: vec![column],
                            ref_table: qualify(default_schema, ref_schema, ref_table),
                            ref_columns: vec![ref_column],
                            extra: ForeignKeyExtra {
                                options: key.fk_options.clone(),
                                no_alter: !key.alterable,
                            },
                        });
                    }
                }
            }
            KeyKind::Unique => match table.unique_keys.iter_mut().find(|u| u.name == name) {
                Some(unique) => unique.columns.push(column),
                None => table.unique_keys.push(UniqueKey {
                    name,
                    columns: vec![column],
                }),
            },
        }
    }

    // In the model only a key of one column can be an identity
    for table in tables.values_mut() {
        if let Some(pk) = table.primary_key.as_mut()
            && let [column] = pk.columns.as_slice()
            && identities.contains(&(table.name.clone(), column.clone()))
        {
            pk.generated = Some(Generated::Identity);
        }
    }

    Ok(SchemaModel { tables })
}

#[cfg(test)]
mod tests {
    use super::*;
    use canyon_core::types::SqlType;

    fn col(schema: &str, table: &str, column: &str, nullable: bool, identity: bool) -> RawColumn {
        RawColumn {
            schema: schema.into(),
            table: table.into(),
            column: column.into(),
            native: NativeType::named(if column == "name" { "xml" } else { "int" }, "x"),
            nullable,
            identity,
            default: None,
            extra: ColumnExtra::default(),
        }
    }

    fn key(
        (schema, table): (&str, &str),
        name: &str,
        kind: KeyKind,
        column: &str,
        ordinal: u32,
        refs: Option<(&str, &str, &str)>,
    ) -> RawKey {
        RawKey {
            schema: schema.into(),
            table: table.into(),
            name: name.into(),
            kind,
            column: column.into(),
            ordinal,
            ref_schema: refs.map(|r| r.0.into()),
            ref_table: refs.map(|r| r.1.into()),
            ref_column: refs.map(|r| r.2.into()),
            fk_options: None,
            alterable: true,
        }
    }

    fn logical(native: &NativeType) -> Logical {
        match native.name.as_str() {
            "int" => Logical::Known(SqlType::Int),
            _ => Logical::Other(native.clone()),
        }
    }

    const P: &str = "public";

    fn sample() -> SchemaModel {
        build_model(
            P,
            vec![
                col(P, "league", "id", false, true),
                col(P, "league", "name", true, false),
                col(P, "comp", "x", false, false),
                col(P, "comp", "y", false, false),
                col(P, "child", "lx", true, false),
                col(P, "child", "ly", true, false),
                col(P, "child", "l", true, false),
                col(P, "canyon_migration_history", "id", false, true),
                col("s1", "canyon_migration_history", "id", false, false),
                col("s1", "child", "league", false, false),
            ],
            vec![
                key(
                    (P, "league"),
                    "league_pkey",
                    KeyKind::Primary,
                    "id",
                    1,
                    None,
                ),
                key((P, "comp"), "comp_pkey", KeyKind::Primary, "y", 2, None),
                key((P, "comp"), "comp_pkey", KeyKind::Primary, "x", 1, None),
                key(
                    (P, "child"),
                    "child_l_fkey",
                    KeyKind::Foreign,
                    "l",
                    1,
                    Some((P, "league", "id")),
                ),
                key(
                    (P, "child"),
                    "child_lx_ly_fkey",
                    KeyKind::Foreign,
                    "ly",
                    2,
                    Some((P, "comp", "y")),
                ),
                key(
                    (P, "child"),
                    "child_lx_ly_fkey",
                    KeyKind::Foreign,
                    "lx",
                    1,
                    Some((P, "comp", "x")),
                ),
                key(
                    (P, "child"),
                    "child_other_fkey",
                    KeyKind::Foreign,
                    "l",
                    1,
                    Some(("other", "t", "id")),
                ),
                key(
                    ("s1", "child"),
                    "child_league_fkey",
                    KeyKind::Foreign,
                    "league",
                    1,
                    Some((P, "league", "id")),
                ),
                key(
                    (P, "canyon_migration_history"),
                    "h_pkey",
                    KeyKind::Primary,
                    "id",
                    1,
                    None,
                ),
            ],
            logical,
        )
        .unwrap()
    }

    fn table<'a>(m: &'a SchemaModel, name: &str) -> &'a TableDef {
        m.tables
            .get(&QualifiedName::parse(name).unwrap())
            .unwrap_or_else(|| panic!("no table {name}"))
    }

    #[test]
    fn canyon_tables_are_left_out_of_the_default_schema_only() {
        let names: Vec<_> = sample().tables.keys().map(ToString::to_string).collect();
        assert_eq!(
            names,
            [
                "child",
                "comp",
                "league",
                "s1.canyon_migration_history",
                "s1.child"
            ]
        );
    }

    #[test]
    fn columns_keep_order_types_and_nullability() {
        let m = sample();
        let league = table(&m, "league");
        assert_eq!(league.entity, None);
        assert_eq!(league.columns[0].name.as_str(), "id");
        assert_eq!(league.columns[0].ty, Logical::Known(SqlType::Int));
        assert!(matches!(league.columns[1].ty, Logical::Other(_)));
        assert!(league.columns[1].nullable && !league.columns[0].nullable);
    }

    #[test]
    fn composite_keys_are_ordered_by_ordinal() {
        let m = sample();
        let id = Ident::from_catalog;
        let pk = table(&m, "comp").primary_key.clone().unwrap();
        assert_eq!(pk.columns, [id("x"), id("y")]);
        assert_eq!(pk.name, Some(id("comp_pkey")));
        let child = table(&m, "child");
        let fk = child
            .foreign_keys
            .iter()
            .find(|f| f.columns.len() == 2)
            .unwrap();
        assert_eq!(fk.columns, [id("lx"), id("ly")]);
        assert_eq!(fk.ref_columns, [id("x"), id("y")]);
        assert_eq!(fk.name, Some(id("child_lx_ly_fkey")));
    }

    #[test]
    fn default_schema_references_become_none() {
        let m = sample();
        let child = table(&m, "child");
        let to = |t: &str| {
            child
                .foreign_keys
                .iter()
                .find(|f| f.ref_table.name.as_str() == t)
                .unwrap()
                .ref_table
                .to_string()
        };
        assert_eq!(to("league"), "league");
        assert_eq!(to("t"), "other.t");
        let s1_child = table(&m, "s1.child");
        assert_eq!(s1_child.name.schema.as_ref().unwrap().as_str(), "s1");
        assert_eq!(s1_child.foreign_keys[0].ref_table.to_string(), "league");
    }

    #[test]
    fn identity_on_a_single_column_pk_is_generated() {
        let m = sample();
        let generated = |t: &str| table(&m, t).primary_key.as_ref().unwrap().generated;
        assert_eq!(generated("league"), Some(Generated::Identity));
        assert_eq!(generated("comp"), None);
    }

    #[test]
    fn identity_outside_the_key_is_not_generated() {
        let m = build_model(
            P,
            vec![
                col(P, "t", "id", false, false),
                col(P, "t", "n", false, true),
            ],
            vec![key((P, "t"), "t_pkey", KeyKind::Primary, "id", 1, None)],
            logical,
        )
        .unwrap();
        assert_eq!(table(&m, "t").primary_key.as_ref().unwrap().generated, None);
    }

    #[test]
    fn unique_keys_are_grouped_by_name_in_key_order() {
        let id = Ident::from_catalog;
        let m = build_model(
            P,
            vec![
                col(P, "t", "id", false, false),
                col(P, "t", "a", false, false),
                col(P, "t", "b", false, false),
            ],
            vec![
                key((P, "t"), "t_pkey", KeyKind::Primary, "id", 1, None),
                key((P, "t"), "t_ab_hand", KeyKind::Unique, "a", 2, None),
                key((P, "t"), "t_ab_hand", KeyKind::Unique, "b", 1, None),
                key((P, "t"), "t_a_ukey", KeyKind::Unique, "a", 1, None),
                // A table Canyon keeps for itself stays out, with its UNIQUEs
                key(
                    (P, "canyon_migration_history"),
                    "h_ukey",
                    KeyKind::Unique,
                    "id",
                    1,
                    None,
                ),
            ],
            logical,
        )
        .unwrap();
        let t = table(&m, "t");
        let uniques: Vec<(Option<Ident>, Vec<Ident>)> = (t.unique_keys.iter())
            .map(|u| (u.name.clone(), u.columns.clone()))
            .collect();
        assert_eq!(
            uniques,
            [
                (Some(id("t_a_ukey")), vec![id("a")]),
                (Some(id("t_ab_hand")), vec![id("b"), id("a")]),
            ]
        );
        assert_eq!(t.primary_key.as_ref().unwrap().columns, [id("id")]);
        assert!(t.foreign_keys.is_empty());
    }

    #[test]
    fn a_foreign_key_without_its_reference_is_an_error() {
        let mut broken = key((P, "t"), "t_x_fkey", KeyKind::Foreign, "x", 1, None);
        broken.ref_table = Some("u".into());
        let result = build_model(
            P,
            vec![col(P, "t", "x", true, false)],
            vec![broken],
            logical,
        );
        assert!(matches!(
            result,
            Err(IntrospectError::Decode { stage: "keys", .. })
        ));
    }

    /// A table outside the model with a foreign key into it. Only the key's columns, its
    /// options and the right to alter it come with it.
    #[test]
    fn a_foreign_key_from_another_schema_brings_its_columns_only() {
        let id = Ident::from_catalog;
        let mut fk = key(
            ("s2", "audit"),
            "audit_l_fkey",
            KeyKind::Foreign,
            "l",
            1,
            Some((P, "league", "id")),
        );
        fk.fk_options = Some("ON DELETE CASCADE".into());
        fk.alterable = false;
        let theirs = vec![
            col("s2", "audit", "id", false, true),
            col("s2", "audit", "l", true, false),
            col("s2", "audit", "note", true, false),
        ];
        let mut columns = vec![col(P, "league", "id", false, true)];
        columns.extend(key_columns_only(theirs, std::slice::from_ref(&fk)));
        let league_pk = key(
            (P, "league"),
            "league_pkey",
            KeyKind::Primary,
            "id",
            1,
            None,
        );
        let m = build_model(P, columns, vec![league_pk, fk], logical).unwrap();
        let audit = table(&m, "s2.audit");
        assert_eq!(audit.entity, None);
        let names: Vec<_> = audit.columns.iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, [id("l")]);
        assert!(audit.primary_key.is_none() && audit.unique_keys.is_empty());
        let fk = &audit.foreign_keys[0];
        assert_eq!(fk.ref_table.to_string(), "league");
        assert_eq!(
            fk.extra,
            ForeignKeyExtra {
                options: Some("ON DELETE CASCADE".into()),
                no_alter: true,
            }
        );
        assert!(table(&m, "league").foreign_keys.is_empty());
    }

    #[test]
    fn seen_keys_are_written_like_innodb_ids() {
        let q = |s: &str| QualifiedName::parse(s).unwrap();
        let id = Ident::from_catalog;
        let mut t1 = TableDef::builder("E1", "t1")
            .schema("s1")
            .column("r", SqlType::Int, true)
            .build()
            .unwrap();
        t1.foreign_keys.push(ForeignKey {
            name: Some(id("seen_fkey")),
            ..ForeignKey::new(vec![id("r")], q("t0"), vec![id("id")])
        });
        let mut t2 = TableDef::builder("E2", "t2")
            .column("r", SqlType::Int, true)
            .build()
            .unwrap();
        t2.foreign_keys.push(ForeignKey {
            name: Some(id("t2_fkey")),
            ..ForeignKey::new(vec![id("r")], q("t0"), vec![id("id")])
        });
        // No name, so nothing to compare
        t2.foreign_keys
            .push(ForeignKey::new(vec![id("r")], q("t0"), vec![id("id")]));
        let model = SchemaModel::from_tables(vec![t1, t2]).unwrap();
        let mut seen = seen_keys(&model, "shop-prod");
        seen.sort();
        assert_eq!(seen, ["s1/seen_fkey", "shop-prod/t2_fkey"]);
    }

    /// No right to read `INNODB_FOREIGN`, or no such table: the plan goes on with a
    /// warning. Any other error (a lost connection) stops the run.
    #[cfg(feature = "mysql")]
    #[test]
    fn only_a_missing_right_skips_the_innodb_check() {
        use canyon_core::error::QueryError;
        let server = |code: u16| -> CanyonError {
            QueryError::mysql(mysql_async::Error::Server(mysql_async::ServerError {
                code,
                message: "x".into(),
                state: "HY000".into(),
            }))
            .into()
        };
        for code in [1227, 1142, 1044] {
            assert_eq!(
                unreadable(&server(code)),
                Some(Unreadable::NoRight),
                "{code}"
            );
        }
        assert_eq!(unreadable(&server(1109)), Some(Unreadable::NoView));
        assert_eq!(unreadable(&server(2013)), None);
        assert_eq!(unreadable(&server(1205)), None);
    }
}
