//! SQL Server: one transaction for each plan. `IDENTITY` can't be added to or removed from
//! a column, so identity changes rebuild the table.
//!
//! Every statement goes out as its own `sp_executesql` call. A `SET` inside one is undone
//! when the call returns, so anything that needs a `SET` keeps it in the same statement.

use super::{DdlDialect, DdlWriter, LowerError, TypeSql, fill_column};
use super::{SNAPSHOT_TABLE, exists_body, length_param, restated, rewritable};
use super::{actual_column, actual_type, add_foreign_key, add_primary_key, desired_type};
use super::{add_unique, drop_constraint, inline_uniques, known, one};
use super::{fk_name_of, pk_name_of};
use super::{followed_by, names_match, renamed_primary_key};
use crate::model::{ColumnDef, ColumnDefault, Ident, Length, Logical, NativeType};
use crate::model::{QualifiedName, TableDef};
use crate::op::{Ctx, Op, Param, Statement};
use crate::planning::diff::Precheck;
use canyon_core::query::querybuilder::syntax::dialect::MsSql;
use canyon_core::types::SqlType;

type W = DdlWriter<MsSql>;

const LOCK_NAME: &str = "canyon_migrations";

impl DdlDialect for MsSql {
    const NAME: &'static str = "SQL Server";
    const TRANSACTIONAL_DDL: bool = true;
    const MOVE_DROPS_GRANTS: bool = true;
    const REBUILD_DROPS_GRANTS: bool = true;
    const TEXT_KEY_NEEDS_LENGTH: bool = true;
    const MAX_KEY_LENGTH: Option<u32> = Some(450);
    const MAX_LENGTH: u32 = 4000;
    const MAX_PRECISION: u8 = 7;
    // We assume a clustered key (900 bytes). A nonclustered primary key takes 1700, so this
    // can stop a key the server would accept when a clustered index already exists.
    const MAX_PRIMARY_KEY_BYTES: Option<u64> = Some(900);
    const MAX_UNIQUE_KEY_BYTES: Option<u64> = Some(1700);
    const KEY_COLUMNS_BLOCK_TYPE_CHANGE: bool = true;
    const UNIQUE_NULLS_DISTINCT: bool = false;
    const REWRITES_COLUMN: bool = true;
    const GENERATED_BLOCKS_BASE_TYPE_CHANGE: bool = true;
    // The value goes as nvarchar, and the server converts it
    const TEXT_PARAM_TYPES: &'static [&'static str] =
        &["char", "varchar", "nchar", "text", "ntext"];

    // nvarchar takes 2 bytes per character
    fn key_bytes(ty: SqlType) -> u64 {
        // time and datetime2 take 3 to 5 bytes for the fraction, plus 3 for the date
        let fraction = |p: u8| match p {
            0..=2 => 3,
            3..=4 => 4,
            _ => 5,
        };
        match ty {
            SqlType::Bool => 1,
            SqlType::SmallInt => 2,
            SqlType::Int => 4,
            SqlType::BigInt => 8,
            SqlType::Text { max_len } => 2 * u64::from(max_len.unwrap_or(0)),
            SqlType::Date => 3,
            SqlType::Time { precision } => fraction(precision),
            SqlType::Timestamp { precision } => 3 + fraction(precision),
            _ => 0,
        }
    }

    fn type_sql(ty: SqlType) -> Result<TypeSql, LowerError> {
        Ok(TypeSql::new(match ty {
            SqlType::Bool => "bit".into(),
            SqlType::SmallInt => "smallint".into(),
            SqlType::Int => "int".into(),
            SqlType::BigInt => "bigint".into(),
            SqlType::Text { max_len: None } => "nvarchar(max)".into(),
            SqlType::Text { max_len: Some(n) } => format!("nvarchar({n})"),
            SqlType::Date => "date".into(),
            SqlType::Time { precision } => format!("time({precision})"),
            SqlType::Timestamp { precision } => format!("datetime2({precision})"),
            other => return Err(LowerError::UnsupportedType(other)),
        }))
    }

    fn to_logical(native: &NativeType) -> Logical {
        let precision = native.precision.unwrap_or(7); // SQL Server's default scale
        Logical::Known(match (native.name.as_str(), native.length) {
            ("bit", _) => SqlType::Bool,
            ("smallint", _) => SqlType::SmallInt,
            ("int", _) => SqlType::Int,
            ("bigint", _) => SqlType::BigInt,
            ("nvarchar", None | Some(Length::Max)) => SqlType::Text { max_len: None },
            ("nvarchar", Some(Length::Chars(n))) => SqlType::Text { max_len: Some(n) },
            ("date", _) => SqlType::Date,
            ("time", _) => SqlType::Time { precision },
            ("datetime2", _) => SqlType::Timestamp { precision },
            // varchar can't hold every String; datetime has 1/300 s steps; tinyint is unsigned
            _ => return Logical::Other(native.clone()),
        })
    }

    fn needs_rebuild(op: &Op) -> bool {
        matches!(op, Op::AddIdentity { .. } | Op::DropIdentity { .. })
    }

    // T-SQL has no backslash escapes: doubling the quote is all it takes
    fn text_literal(value: &str) -> String {
        format!("N'{}'", value.replace('\'', "''"))
    }

    fn precheck_sql(w: &mut W, p: &Precheck, default_schema: &str) {
        match p {
            Precheck::RowEstimate(table) => {
                // Only the heap (0) or the clustered index (1), because the other indexes repeat the count
                let mut name = W::new();
                name.qualified(table);
                w.raw("SELECT CAST(COALESCE(SUM(p.rows), 0) AS BIGINT) FROM sys.partitions p ")
                    .raw("WHERE p.object_id = OBJECT_ID(")
                    .param(Param::Text(name.into_sql()))
                    .raw(") AND p.index_id IN (0, 1)");
            }
            // Constraint names are objects of the schema, and index names are per table
            Precheck::NameTaken {
                schema,
                table,
                names,
                foreign_key,
                ..
            } => {
                let schema = schema.as_ref().map_or(default_schema, Ident::as_str);
                w.raw("SELECT name FROM sys.objects WHERE schema_id = SCHEMA_ID(")
                    .param(Param::Text(schema.to_owned()))
                    .raw(") AND ");
                names_match(w, "name", names, None);
                // A foreign key isn't an index
                if !foreign_key {
                    let mut quoted = W::new();
                    quoted.qualified(table);
                    w.raw(" UNION SELECT name FROM sys.indexes WHERE object_id = OBJECT_ID(")
                        .param(Param::Text(quoted.into_sql()))
                        .raw(") AND ");
                    names_match(w, "name", names, None);
                }
            }
            // Every masked column, with `-` before the name when the login can't read its
            // real values, and `+` when it can. We check `UNMASK` on the column (from 2022 on
            // it can be granted on the column, the table, the schema or the database).
            // Before 2022 the column check returns NULL and only the database-wide one
            // exists. db_owner and sysadmin have it
            Precheck::MaskedColumns(table) => {
                let mut quoted = W::new();
                quoted.qualified(table);
                let quoted = quoted.into_sql();
                w.raw("SELECT CASE WHEN COALESCE(HAS_PERMS_BY_NAME(")
                    .param(Param::Text(quoted.clone()))
                    .raw(", N'OBJECT', N'UNMASK', c.name, N'COLUMN'), ")
                    .raw("HAS_PERMS_BY_NAME(NULL, N'DATABASE', N'UNMASK')) = 1 ")
                    .raw("THEN N'+' ELSE N'-' END + c.name AS name FROM sys.masked_columns c ")
                    .raw("WHERE c.object_id = OBJECT_ID(")
                    .param(Param::Text(quoted))
                    .raw(") ORDER BY c.column_id");
            }
            // Never asked, because `prepare` only asks it where adding a key copies the table (MySQL)
            Precheck::NoReferencesGrant(_) => {
                w.raw("SELECT CAST(0 AS BIGINT)");
            }
            Precheck::RowCount(table) => {
                w.raw("SELECT CAST(COUNT(*) AS BIGINT) FROM (SELECT TOP (2) 1 AS canyon_one FROM ")
                    .qualified(table)
                    .raw(") AS canyon_r");
            }
            p => {
                w.raw("SELECT CAST(CASE WHEN EXISTS (");
                if let Precheck::LongerThan {
                    table,
                    column,
                    max_len,
                } = p
                {
                    // LEN skips trailing spaces, like ALTER COLUMN does when the column gets shorter
                    w.raw("SELECT 1 FROM ")
                        .qualified(table)
                        .raw(" WHERE LEN(")
                        .ident(column)
                        .raw(") > ")
                        .param(length_param(*max_len));
                } else {
                    exists_body(w, p);
                }
                w.raw(") THEN 1 ELSE 0 END AS BIGINT)");
            }
        }
    }

    fn try_lock() -> Statement {
        let mut w = W::new();
        w.raw("DECLARE @r int; EXEC @r = sp_getapplock @Resource = ")
            .param(Param::Text(LOCK_NAME.into()))
            .raw(", @LockMode = 'Exclusive', @LockOwner = 'Session', @LockTimeout = 0; ")
            .raw("SELECT CAST(CASE WHEN @r >= 0 THEN 1 ELSE 0 END AS BIGINT)");
        w.finish_with(true)
    }

    fn unlock() -> Statement {
        let mut w = W::new();
        w.raw("EXEC sp_releaseapplock @Resource = ")
            .param(Param::Text(LOCK_NAME.into()))
            .raw(", @LockOwner = 'Session'");
        w.finish_with(true)
    }

    fn latest_snapshot() -> Statement {
        let mut w = W::new();
        w.raw("SELECT TOP 1 model FROM ")
            .ident(&Ident::from_catalog(SNAPSHOT_TABLE))
            .raw(" ORDER BY id DESC");
        w.finish_with(true)
    }

    fn lower(op: &Op, ctx: &Ctx<'_>) -> Result<Vec<Statement>, LowerError> {
        match op {
            Op::CreateTable(table) => one(create_table(table, &table.name, true)?),
            Op::RenameTable { from, to, .. } => {
                let mut out = vec![sp_rename(object_name(from, None), to.as_str(), None)];
                // Canyon names constraints after the table, so we rename them too, or a new
                // table with the old name would collide with them
                let renamed = QualifiedName {
                    schema: from.schema.clone(),
                    name: to.clone(),
                };
                let pairs = (renamed_primary_key(ctx.actual_table(from), from, &renamed)
                    .into_iter())
                .chain(
                    followed_by::<Self>(ctx.actual, op)
                        .into_iter()
                        .map(|(_, old, new)| (old, new)),
                );
                for (old, new) in pairs {
                    let constraint = QualifiedName {
                        schema: from.schema.clone(),
                        name: old,
                    };
                    out.push(sp_rename(
                        object_name(&constraint, None),
                        new.as_str(),
                        Some("OBJECT"),
                    ));
                }
                Ok(out)
            }
            Op::AddColumn { table, column } => {
                let mut w = W::new();
                w.raw("ALTER TABLE ").qualified(table).raw(" ADD ");
                column_def(&mut w, column, false)?;
                one(w)
            }
            Op::RenameColumn {
                table, from, to, ..
            } => {
                let mut out = vec![sp_rename(
                    object_name(table, Some(from)),
                    to.as_str(),
                    Some("COLUMN"),
                )];
                // A UNIQUE or a foreign key Canyon named after the column follows the column
                for (_, old, new) in followed_by::<Self>(ctx.actual, op) {
                    let constraint = QualifiedName {
                        schema: table.schema.clone(),
                        name: old,
                    };
                    out.push(sp_rename(
                        object_name(&constraint, None),
                        new.as_str(),
                        Some("OBJECT"),
                    ));
                }
                Ok(out)
            }
            Op::FillColumn {
                table,
                column,
                value,
            } => one(fill_column::<Self>(table, column, value)),
            Op::DropColumn { table, column } => {
                let (_, actual) = actual_column(ctx, table, column)?;
                let mut out = drop_default(table, actual);
                let mut w = W::new();
                w.raw("ALTER TABLE ")
                    .qualified(table)
                    .raw(" DROP COLUMN ")
                    .ident(column);
                out.push(w.finish());
                Ok(out)
            }
            // Only the type, the column keeps the nullability it has now
            Op::AlterColumnType { table, column } => {
                let (_, actual) = actual_column(ctx, table, &column.name)?;
                rewritable(actual)?;
                let ty = desired_type::<Self>(column)?;
                let change = alter_column(
                    table,
                    &restated(actual, known(column)?),
                    &ty,
                    actual.nullable,
                );
                Ok(around_default(table, actual, change))
            }
            Op::SetNotNull { table, column } | Op::DropNotNull { table, column } => {
                let (_, actual) = actual_column(ctx, table, column)?;
                rewritable(actual)?;
                let ty = actual_type::<Self>(actual)?;
                let nullable = matches!(op, Op::DropNotNull { .. });
                Ok(around_default(
                    table,
                    actual,
                    alter_column(table, actual, &ty, nullable),
                ))
            }
            Op::AddPrimaryKey { table, key } => one(add_primary_key::<Self>(table, key)),
            Op::DropPrimaryKey { table, name } | Op::DropForeignKey { table, name } => {
                one(drop_constraint::<Self>(table, name))
            }
            Op::AddForeignKey { table, key } => {
                let name = fk_name_of(table, key);
                one(add_foreign_key::<Self>(table, &name, key, &key.ref_table))
            }
            Op::RebuildTable {
                from,
                to,
                column_map,
            } => rebuild(from, to, column_map),
            Op::AddUnique { table, key } => one(add_unique::<Self>(table, key)),
            Op::DropUnique { table, name } => one(drop_constraint::<Self>(table, name)),
            // `needs_rebuild` says so, and the planner sends a RebuildTable instead
            Op::AddIdentity { .. } | Op::DropIdentity { .. } => {
                Err(LowerError::NotForThisDialect(op.kind()))
            }
            // CREATE SCHEMA must be alone in its batch, so it goes through EXEC. EXEC only
            // takes literals and variables, so we use a variable. QUOTENAME quotes the bound
            // name, so no name ends up in the batch text
            Op::CreateSchema { schema } => {
                let mut w = W::new();
                w.raw("DECLARE @canyon_sql nvarchar(max) = N'CREATE SCHEMA ' + QUOTENAME(")
                    .param(Param::Text(schema.to_string()))
                    .raw("); IF SCHEMA_ID(")
                    .param(Param::Text(schema.to_string()))
                    .raw(") IS NULL EXEC(@canyon_sql)");
                one(w)
            }
            // TRANSFER needs the source schema, even when it's the default one
            Op::MoveTable { from, to_schema } => {
                let default = Ident::from_catalog(ctx.default_schema);
                let source = QualifiedName {
                    schema: Some(from.schema.clone().unwrap_or_else(|| default.clone())),
                    name: from.name.clone(),
                };
                let mut w = W::new();
                w.raw("ALTER SCHEMA ")
                    .ident(to_schema.as_ref().unwrap_or(&default))
                    .raw(" TRANSFER ")
                    .qualified(&source);
                one(w)
            }
        }
    }
}

fn column_def(w: &mut W, column: &ColumnDef, identity: bool) -> Result<(), LowerError> {
    // A rebuild copies columns read from the database, so a type Canyon doesn't map goes
    // back as the catalog wrote it. Desired columns are always `Known`
    let ty = actual_type::<MsSql>(column)?;
    w.ident(&column.name).raw(" ").ty(&ty);
    // Only a column read from the database has one (in the copy of a rebuild)
    if let Some(collation) = &column.extra.collation {
        w.raw(" COLLATE ").catalog_sql(collation);
    }
    if identity {
        w.raw(" IDENTITY(1,1)");
    }
    w.raw(if column.nullable {
        " NULL"
    } else {
        " NOT NULL"
    });
    Ok(())
}

// The copy of a rebuild uses `with_keys = false`, because constraint names are per schema
// and the old table has them until it's dropped
fn create_table(table: &TableDef, name: &QualifiedName, with_keys: bool) -> Result<W, LowerError> {
    let mut w = W::new();
    w.raw("CREATE TABLE ").qualified(name).raw(" (");
    for (i, column) in table.columns.iter().enumerate() {
        if i > 0 {
            w.raw(", ");
        }
        column_def(&mut w, column, table.is_identity(&column.name))?;
    }
    if let (true, Some(pk)) = (with_keys, &table.primary_key) {
        let pk_ident = pk_name_of(&table.name, pk);
        w.raw(", CONSTRAINT ")
            .ident(&pk_ident)
            .raw(" PRIMARY KEY (")
            .idents(&pk.columns)
            .raw(")");
    }
    if with_keys {
        inline_uniques(&mut w, table);
    }
    w.raw(")");
    Ok(w)
}

/// `[schema].[table]` or `[schema].[table].[column]`. `sp_rename` splits its object name on
/// dots, so every part is quoted. The new name is used as it is.
fn object_name(table: &QualifiedName, column: Option<&Ident>) -> String {
    let mut w = W::new();
    w.qualified(table);
    if let Some(column) = column {
        w.raw(".").ident(column);
    }
    w.into_sql()
}

fn sp_rename(object: String, new_name: &str, kind: Option<&'static str>) -> Statement {
    let mut w = W::new();
    w.raw("EXEC sp_rename ")
        .param(Param::Text(object))
        .raw(", ")
        .param(Param::Text(new_name.to_owned()));
    match kind {
        Some("COLUMN") => w.raw(", 'COLUMN'"),
        Some(_) => w.raw(", 'OBJECT'"),
        None => &mut w,
    };
    w.finish()
}

// Without COLLATE a text column falls back to the database collation, so we write the
// column's own collation again. `column` already has its new type (see `restated`)
fn alter_column(
    table: &QualifiedName,
    column: &ColumnDef,
    ty: &TypeSql,
    nullable: bool,
) -> Statement {
    let mut w = W::new();
    w.raw("ALTER TABLE ")
        .qualified(table)
        .raw(" ALTER COLUMN ")
        .ident(&column.name)
        .raw(" ")
        .ty(ty);
    if let Some(collation) = &column.extra.collation {
        w.raw(" COLLATE ").catalog_sql(collation);
    }
    w.raw(if nullable { " NULL" } else { " NOT NULL" });
    w.finish()
}

fn drop_default(table: &QualifiedName, column: &ColumnDef) -> Vec<Statement> {
    let Some(name) = column.default.as_ref().and_then(ColumnDefault::constraint) else {
        return Vec::new();
    };
    vec![drop_constraint::<MsSql>(table, name).finish()]
}

fn add_default(table: &QualifiedName, column: &Ident, default: &ColumnDefault) -> Statement {
    let mut w = W::new();
    w.raw("ALTER TABLE ").qualified(table).raw(" ADD ");
    if let Some(name) = default.constraint() {
        w.raw("CONSTRAINT ").ident(name).raw(" ");
    }
    w.raw("DEFAULT ");
    MsSql::default_sql(&mut w, default);
    w.raw(" FOR ").ident(column);
    w.finish()
}

// SQL Server refuses ALTER COLUMN while a default constraint depends on the column
fn around_default(table: &QualifiedName, column: &ColumnDef, change: Statement) -> Vec<Statement> {
    let mut out = drop_default(table, column);
    out.push(change);
    if let Some(default) = &column.default
        && default.constraint().is_some()
    {
        out.push(add_default(table, &column.name, default));
    }
    out
}

fn rebuild(
    from: &TableDef,
    to: &TableDef,
    column_map: &[(Ident, Ident)],
) -> Result<Vec<Statement>, LowerError> {
    let temp = QualifiedName {
        schema: to.name.schema.clone(),
        name: Ident::from_catalog(&format!("{}__canyon_rebuild", to.name.name)),
    };
    // A computed column would come back as a plain column
    if let Some(column) = from.columns.iter().find(|c| c.extra.generated) {
        rewritable(column)?;
    }
    // The copy keeps each column's collation, like it keeps the defaults below, when its
    // type can have one
    let mut target = to.clone();
    for (old, new) in column_map {
        if let (Some(old), Some(column)) = (
            from.column(old.as_str()),
            target.columns.iter_mut().find(|c| &c.name == new),
        ) && column.extra.collation.is_none()
            && let Logical::Known(ty) = column.ty
        {
            column.extra.collation = restated(old, ty).extra.collation;
        }
    }
    let mut out = vec![create_table(&target, &temp, false)?.finish()];

    // ON, the copy and OFF in one statement, because a SET is undone when its sp_executesql call ends
    let (old_cols, new_cols): (Vec<Ident>, Vec<Ident>) = column_map.iter().cloned().unzip();
    let copies_identity = new_cols.iter().any(|c| to.is_identity(c));
    let mut copy = W::new();
    if copies_identity {
        copy.raw("SET IDENTITY_INSERT ")
            .qualified(&temp)
            .raw(" ON; ");
    }
    copy.raw("INSERT INTO ")
        .qualified(&temp)
        .raw(" (")
        .idents(&new_cols)
        .raw(") SELECT ")
        .idents(&old_cols)
        .raw(" FROM ")
        .qualified(&from.name);
    if copies_identity {
        copy.raw("; SET IDENTITY_INSERT ")
            .qualified(&temp)
            .raw(" OFF");
    }
    out.push(copy.finish());

    let mut drop = W::new();
    drop.raw("DROP TABLE ").qualified(&from.name);
    out.push(drop.finish());
    out.push(sp_rename(
        object_name(&temp, None),
        to.name.name.as_str(),
        None,
    ));
    // The keys come back in the order foreign keys need them: the primary key, then the
    // UNIQUEs (hand-made ones too, with their own names)
    if let Some(pk) = &to.primary_key {
        out.push(add_primary_key::<MsSql>(&to.name, pk).finish());
    }
    for key in &to.unique_keys {
        out.push(add_unique::<MsSql>(&to.name, key).finish());
    }
    // The defaults went away with the old table, so their names are free again now
    for (old, new) in column_map {
        let default = from.column(old.as_str()).and_then(|c| c.default.as_ref());
        if let Some(default) = default
            && !to.is_identity(new)
        {
            out.push(add_default(&to.name, new, default));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::fixtures::*;
    use crate::model::SchemaModel;

    fn actual(default: Option<ColumnDefault>) -> SchemaModel {
        SchemaModel::from_tables(vec![actual_player("int", "nvarchar(100)", default)]).unwrap()
    }

    #[test]
    fn precheck_snapshots() {
        for (name, p) in all_prechecks() {
            let st = MsSql::precheck(&p, "main");
            assert!(st.transactional);
            insta::assert_snapshot!(format!("mssql_precheck_{name}"), show(&st));
        }
    }

    #[test]
    fn lock_and_snapshot_snapshots() {
        for (name, st) in [
            ("try_lock", MsSql::try_lock()),
            ("unlock", MsSql::unlock()),
            ("latest_snapshot", MsSql::latest_snapshot()),
        ] {
            assert!(st.transactional);
            insta::assert_snapshot!(format!("mssql_{name}"), show(&st));
        }
    }

    #[test]
    fn lowering_snapshots() {
        for (name, op) in all_ops() {
            insta::assert_snapshot!(
                format!("mssql_{name}"),
                render::<MsSql>(&op, &actual(None), "dbo")
            );
        }
        insta::assert_snapshot!(
            "mssql_rebuild_table",
            render::<MsSql>(&rebuild_op(), &actual(None), "dbo")
        );
    }

    #[test]
    fn edge_case_snapshots() {
        for (name, op, actual) in edge_cases("int", "nvarchar(100)", "Latin1_General_BIN") {
            insta::assert_snapshot!(
                format!("mssql_edge_{name}"),
                render::<MsSql>(&op, &actual, "dbo")
            );
        }
    }

    #[test]
    fn defaults_are_dropped_and_restored_around_column_changes() {
        let default = Some(named(expr("((0))"), "DF_player_age"));
        for (name, op) in all_ops() {
            if matches!(
                name,
                "drop_column" | "alter_column_type" | "set_not_null" | "drop_not_null"
            ) {
                insta::assert_snapshot!(
                    format!("mssql_{name}_with_default"),
                    render::<MsSql>(&op, &actual(default.clone()), "dbo")
                );
            }
        }
    }

    #[test]
    fn rebuild_keeps_a_type_canyon_does_not_map() {
        let other = Logical::Other(NativeType::named("varchar", "varchar(50)"));
        let mut from = player();
        from.columns[1].ty = other.clone();
        let Op::RebuildTable {
            from,
            mut to,
            column_map,
        } = rebuild_op_from(from)
        else {
            unreachable!()
        };
        to.columns[1].ty = other;
        let op = Op::RebuildTable {
            from,
            to,
            column_map,
        };
        let sql = render::<MsSql>(&op, &actual(None), "dbo");
        assert!(sql.contains("[name] varchar(50) NOT NULL"), "{sql}");
    }

    #[test]
    fn identity_changes_need_a_rebuild() {
        for (name, op) in all_ops() {
            assert_eq!(
                MsSql::needs_rebuild(&op),
                matches!(name, "add_identity" | "drop_identity"),
                "{name}"
            );
        }
    }

    #[test]
    fn text_literals_double_the_quote() {
        assert_eq!(MsSql::text_literal("it's \\x"), r"N'it''s \x'");
    }

    #[test]
    fn types_both_ways() {
        use canyon_core::types::SqlType::*;
        for (ty, sql, native) in [
            (Bool, "bit", n("bit", None, None)),
            (SmallInt, "smallint", n("smallint", None, None)),
            (Int, "int", n("int", None, None)),
            (BigInt, "bigint", n("bigint", None, None)),
            (
                Text { max_len: None },
                "nvarchar(max)",
                n("nvarchar", Some(Length::Max), None),
            ),
            (
                Text { max_len: Some(100) },
                "nvarchar(100)",
                n("nvarchar", Some(Length::Chars(100)), None),
            ),
            (Date, "date", n("date", None, None)),
            (Time { precision: 6 }, "time(6)", n("time", None, Some(6))),
            (
                Timestamp { precision: 7 },
                "datetime2(7)",
                n("datetime2", None, Some(7)),
            ),
        ] {
            assert_eq!(MsSql::type_sql(ty).unwrap().as_str(), sql);
            assert_eq!(MsSql::to_logical(&native), Logical::Known(ty), "{native:?}");
        }
        for other in [
            "varchar",
            "ntext",
            "text",
            "datetime",
            "smalldatetime",
            "tinyint",
            "datetimeoffset",
            "uniqueidentifier",
        ] {
            assert!(
                matches!(MsSql::to_logical(&n(other, None, None)), Logical::Other(_)),
                "{other}"
            );
        }
    }

    fn n(name: &str, length: Option<Length>, precision: Option<u8>) -> NativeType {
        NativeType::new(name, length, precision, name)
    }
}
