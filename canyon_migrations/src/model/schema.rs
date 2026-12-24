//! Tables, columns and keys.

use super::{CatalogSql, Ident, Logical, ModelError, QualifiedName};
use canyon_core::types::SqlType;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A column default read from the database. `constraint` is only set on SQL Server,
/// because it gives its default constraints a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ColumnDefault {
    /// An expression the catalog gives as SQL (PostgreSQL `pg_get_expr`, SQL Server
    /// `definition`, MySQL with `DEFAULT_GENERATED`). We write it back as it is.
    Expr {
        constraint: Option<Ident>,
        sql: CatalogSql,
    },
    /// A plain value (MySQL `COLUMN_DEFAULT` without `DEFAULT_GENERATED`, which comes
    /// without quotes). It's data, not SQL, so we write it back as an escaped literal.
    Literal {
        constraint: Option<Ident>,
        value: String,
    },
}

impl ColumnDefault {
    #[cfg_attr(not(feature = "mssql"), allow(dead_code))]
    pub(crate) fn constraint(&self) -> Option<&Ident> {
        match self {
            Self::Expr { constraint, .. } | Self::Literal { constraint, .. } => constraint.as_ref(),
        }
    }
}

/// What a column has besides its type, nullability and default. Canyon doesn't manage
/// any of it, but a statement that writes the whole column again (MySQL `MODIFY`, SQL
/// Server `ALTER COLUMN` and table rebuild, PostgreSQL `ALTER COLUMN TYPE`) has to write
/// it too, or the database drops it. Only read from the database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct ColumnExtra {
    /// As the catalog names it. PostgreSQL only shows one that isn't the type's default.
    pub collation: Option<CatalogSql>,
    /// MySQL `COMMENT`. It's data, not SQL, so we write it back as an escaped literal.
    pub comment: Option<String>,
    /// MySQL `ON UPDATE` expression.
    pub on_update: Option<CatalogSql>,
    /// Computed from other columns (`GENERATED ALWAYS AS`, a SQL Server computed column).
    /// Canyon refuses to write one again, because MySQL would turn it into a plain column.
    pub generated: bool,
    /// MySQL `INVISIBLE`.
    pub(crate) invisible: bool,
    /// The column has an expression default the catalog doesn't show (MySQL 8.0.16 on
    /// `longtext`: `EXTRA` says `DEFAULT_GENERATED` but `COLUMN_DEFAULT` is NULL). Writing
    /// the column again would drop it. Only read from the database, never stored.
    #[serde(skip)]
    pub(crate) default_hidden: bool,
}

impl ColumnExtra {
    /// Nothing besides the type, nullability and default.
    pub fn is_empty(&self) -> bool {
        // `default_hidden` is never stored, so alone it doesn't make `extra` worth writing
        Self {
            default_hidden: false,
            ..self.clone()
        } == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ColumnDef {
    pub name: Ident,
    pub ty: Logical,
    pub nullable: bool,
    /// Only read from the database. Canyon doesn't manage defaults yet.
    pub default: Option<ColumnDefault>,
    /// Only read from the database. Left out of the JSON when empty.
    #[serde(default, skip_serializing_if = "ColumnExtra::is_empty")]
    pub extra: ColumnExtra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Generated {
    Identity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PrimaryKey {
    /// `None` in the desired model, where the dialect gives the name. The real name in the
    /// model read from the database.
    pub name: Option<Ident>,
    pub columns: Vec<Ident>,
    pub generated: Option<Generated>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ForeignKey {
    pub name: Option<Ident>,
    pub columns: Vec<Ident>,
    pub ref_table: QualifiedName,
    pub ref_columns: Vec<Ident>,
    /// Only read from the database. Left out of the JSON when empty.
    #[serde(default, skip_serializing_if = "ForeignKeyExtra::is_empty")]
    pub extra: ForeignKeyExtra,
}

impl ForeignKey {
    /// `true` if it's the same key, whatever its name: the same target, and each column
    /// pointing to the same target column. The order of the pairs doesn't matter
    /// (`(a, b) → (x, y)` is the same as `(b, a) → (y, x)`), but the pairing does
    /// (`(a, b) → (y, x)` is a different key).
    pub(crate) fn same_structure(&self, other: &ForeignKey) -> bool {
        fn pairs(k: &ForeignKey) -> BTreeSet<(&Ident, &Ident)> {
            k.columns.iter().zip(&k.ref_columns).collect()
        }
        self.ref_table == other.ref_table
            && self.columns.len() == other.columns.len()
            && self.ref_columns.len() == other.ref_columns.len()
            && pairs(self) == pairs(other)
    }

    pub fn new(columns: Vec<Ident>, ref_table: QualifiedName, ref_columns: Vec<Ident>) -> Self {
        Self {
            name: None,
            columns,
            ref_table,
            ref_columns,
            extra: ForeignKeyExtra::default(),
        }
    }
}

/// What stops Canyon from dropping a foreign key and adding it back the same. Canyon
/// writes a key without any of these, so a plan that has to drop such a key for a while
/// stops before it runs. Only read from the database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct ForeignKeyExtra {
    /// The options Canyon doesn't write, as the catalog shows them (`ON DELETE CASCADE`,
    /// `DEFERRABLE`, `NOT VALID`, ...).
    pub options: Option<String>,
    /// The connection has no right to alter the key's table. On PostgreSQL and SQL Server
    /// we read it for every table. On MySQL a right that comes from a role looks missing,
    /// so we only read it for tables in schemas the model doesn't use.
    pub(crate) no_alter: bool,
}

impl ForeignKeyExtra {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// `true` for the same columns in any order. That's how we compare keys.
pub(crate) fn same_columns(a: &[Ident], b: &[Ident]) -> bool {
    a.len() == b.len() && b.iter().all(|c| a.contains(c)) && a.iter().all(|c| b.contains(c))
}

/// Which keys of a table a foreign key can point to, for some of its columns. The planner
/// and the simulation use this one rule. [`Backs::adding`] and [`Backs::dropping`] give
/// the rule of a dialect.
///
/// MySQL has two rules. A new foreign key can only go on a whole key, with its columns in
/// the same order (InnoDB matches index fields by position, 1822, and 8.4+ refuses the
/// left part of a key, 6125). But a foreign key the database already has may use the
/// left part of an index (made on 8.0), so dropping that index needs the foreign key gone
/// first. The checks for MySQL's hidden keys (`planning/hidden.rs`) are separate:
/// `may_serve` is broader on purpose (any order), and `serves` is [`Backs::Ordered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backs {
    /// A primary key or a UNIQUE on exactly those columns, in any order (PostgreSQL, SQL
    /// Server).
    Exact,
    /// A key on exactly those columns, in the same order (MySQL, adding a foreign key).
    Ordered,
    /// A key that starts with those columns, in the same order (MySQL, a foreign key it
    /// already has).
    OrderedPrefix,
}

impl Backs {
    /// `true` if a foreign key can point to `columns` through a key on `key`.
    pub(crate) fn covers(self, key: &[Ident], columns: &[Ident]) -> bool {
        match self {
            Self::Exact => same_columns(key, columns),
            Self::Ordered => key == columns,
            Self::OrderedPrefix => key.starts_with(columns),
        }
    }
}

/// A UNIQUE constraint. Canyon's own ones have one column and get their name from
/// `uq_name`. The database may have others, with any name and any number of columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UniqueKey {
    /// `None` in the desired model, where the dialect gives the name. The real name in the
    /// model read from the database.
    pub name: Option<Ident>,
    pub columns: Vec<Ident>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TableDef {
    /// The struct's path ([`EntitySchema::PATH`](crate::registry::EntitySchema::PATH)), or
    /// only the struct name when it comes from `canyon_memory` or an older snapshot. `None`
    /// for a table that only exists in the database.
    pub(crate) entity: Option<String>,
    pub name: QualifiedName,
    pub columns: Vec<ColumnDef>,
    pub primary_key: Option<PrimaryKey>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Left out of the JSON when empty, so older snapshots still read the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unique_keys: Vec<UniqueKey>,
}

impl TableDef {
    pub fn builder(entity: &str, table: &str) -> TableDefBuilder {
        TableDefBuilder {
            entity: entity.to_owned(),
            schema: None,
            table: table.to_owned(),
            columns: Vec::new(),
            pk: None,
            fks: Vec::new(),
            uniques: Vec::new(),
            orphan_key: false,
        }
    }

    pub fn column(&self, name: &str) -> Option<&ColumnDef> {
        self.columns.iter().find(|c| c.name.as_str() == name)
    }

    /// `true` if a foreign key can point to `columns` through the primary key or a UNIQUE
    /// of the table, by the rule `how`.
    pub(crate) fn backs(&self, columns: &[Ident], how: Backs) -> bool {
        (self.primary_key.as_ref()).is_some_and(|pk| how.covers(&pk.columns, columns))
            || (self.unique_keys.iter()).any(|u| how.covers(&u.columns, columns))
    }

    pub fn is_identity(&self, column: &Ident) -> bool {
        self.primary_key.as_ref().is_some_and(|pk| {
            pk.generated.is_some() && pk.columns.len() == 1 && &pk.columns[0] == column
        })
    }
}

/// Builds a [`TableDef`] the way the generated `EntitySchema` code does.
#[must_use]
pub struct TableDefBuilder {
    entity: String,
    schema: Option<String>,
    table: String,
    columns: Vec<(String, SqlType, bool)>,
    pk: Option<(Vec<String>, Option<Generated>)>,
    fks: Vec<(String, String, String)>,
    uniques: Vec<String>,
    orphan_key: bool,
}

impl TableDefBuilder {
    pub fn schema(mut self, schema: &str) -> Self {
        self.schema = Some(schema.to_owned());
        self
    }

    pub fn column(mut self, name: &str, ty: SqlType, nullable: bool) -> Self {
        self.columns.push((name.to_owned(), ty, nullable));
        self
    }

    /// Adds the last declared column to the primary key.
    pub fn primary_key(mut self, generated: Option<Generated>) -> Self {
        match self.columns.last() {
            Some((name, ..)) => {
                let (cols, gen_) = self.pk.get_or_insert_with(|| (Vec::new(), None));
                cols.push(name.clone());
                *gen_ = gen_.or(generated);
            }
            None => self.orphan_key = true,
        }
        self
    }

    /// The last declared column points to `column` of `table` (`"t"` or `"s.t"`).
    pub fn foreign_key(mut self, table: &str, column: &str) -> Self {
        match self.columns.last() {
            Some((name, ..)) => self
                .fks
                .push((name.clone(), table.to_owned(), column.to_owned())),
            None => self.orphan_key = true,
        }
        self
    }

    /// A UNIQUE constraint on the last declared column.
    pub fn unique(mut self) -> Self {
        match self.columns.last() {
            Some((name, ..)) => self.uniques.push(name.clone()),
            None => self.orphan_key = true,
        }
        self
    }

    pub fn build(self) -> Result<TableDef, ModelError> {
        let name = QualifiedName::new(self.schema.as_deref(), &self.table)?;
        if self.orphan_key {
            return Err(ModelError::KeyWithoutColumn {
                table: name.to_string(),
            });
        }
        let mut columns: Vec<ColumnDef> = Vec::with_capacity(self.columns.len());
        for (col, ty, nullable) in self.columns {
            let col = Ident::new(&col)?;
            if columns.iter().any(|c| c.name == col) {
                return Err(ModelError::DuplicateColumn {
                    table: name.to_string(),
                    column: col.to_string(),
                });
            }
            columns.push(ColumnDef {
                name: col,
                ty: Logical::Known(ty),
                nullable,
                default: None,
                extra: ColumnExtra::default(),
            });
        }
        if let Some((cols, generated)) = &self.pk {
            let repeated = cols
                .iter()
                .enumerate()
                .find_map(|(i, c)| cols[..i].contains(c).then_some(c));
            if let Some(col) = repeated {
                return Err(ModelError::DuplicateColumn {
                    table: name.to_string(),
                    column: col.clone(),
                });
            }
            // Only a single-column key can be an identity
            if generated.is_some() && cols.len() > 1 {
                return Err(ModelError::IdentityOnCompositeKey {
                    table: name.to_string(),
                });
            }
        }
        let primary_key = self
            .pk
            .map(|(cols, generated)| -> Result<_, ModelError> {
                Ok(PrimaryKey {
                    name: None,
                    columns: cols
                        .iter()
                        .map(|c| Ident::new(c))
                        .collect::<Result<_, _>>()?,
                    generated,
                })
            })
            .transpose()?;
        let repeated = (self.uniques.iter())
            .enumerate()
            .find_map(|(i, c)| self.uniques[..i].contains(c).then_some(c));
        if let Some(col) = repeated {
            return Err(ModelError::DuplicateColumn {
                table: name.to_string(),
                column: col.clone(),
            });
        }
        let unique_keys = (self.uniques.iter())
            .map(|c| -> Result<_, ModelError> {
                Ok(UniqueKey {
                    name: None,
                    columns: vec![Ident::new(c)?],
                })
            })
            .collect::<Result<_, _>>()?;
        let foreign_keys = self
            .fks
            .into_iter()
            .map(|(col, table, ref_col)| -> Result<_, ModelError> {
                Ok(ForeignKey::new(
                    vec![Ident::new(&col)?],
                    QualifiedName::parse(&table)?,
                    vec![Ident::new(&ref_col)?],
                ))
            })
            .collect::<Result<_, _>>()?;
        Ok(TableDef {
            entity: Some(self.entity),
            name,
            columns,
            primary_key,
            foreign_keys,
            unique_keys,
        })
    }
}

/// Every table, by qualified name. They're sorted, so plans always come out in the same
/// order. It's serialized as a list of tables, so reading it back goes through
/// [`SchemaModel::from_tables`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "Vec<TableDef>", try_from = "Vec<TableDef>")]
pub struct SchemaModel {
    pub tables: BTreeMap<QualifiedName, TableDef>,
}

impl From<SchemaModel> for Vec<TableDef> {
    fn from(model: SchemaModel) -> Self {
        model.tables.into_values().collect()
    }
}

impl TryFrom<Vec<TableDef>> for SchemaModel {
    type Error = ModelError;
    fn try_from(tables: Vec<TableDef>) -> Result<Self, Self::Error> {
        Self::from_tables(tables)
    }
}

impl SchemaModel {
    pub fn from_tables(tables: Vec<TableDef>) -> Result<Self, ModelError> {
        let mut map = BTreeMap::new();
        for table in tables {
            let key = table.name.clone();
            if map.insert(key.clone(), table).is_some() {
                return Err(ModelError::DuplicateTable(key.to_string()));
            }
        }
        Ok(Self { tables: map })
    }

    pub fn table(&self, name: &QualifiedName) -> Option<&TableDef> {
        self.tables.get(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canyon_core::types::SqlType;

    #[test]
    fn same_columns_is_symmetric() {
        let (ab, aa) = (ids(&["a", "b"]), ids(&["a", "a"]));
        assert!(!same_columns(&ab, &aa));
        assert!(!same_columns(&aa, &ab));
        assert!(same_columns(&ab, &ids(&["b", "a"])));
    }

    fn ids(cols: &[&str]) -> Vec<Ident> {
        cols.iter().map(|c| Ident::new(c).unwrap()).collect()
    }

    #[test]
    fn a_foreign_key_is_the_same_by_its_pairs_in_any_order() {
        let key = |columns: &[&str], target: &str, refs: &[&str]| {
            ForeignKey::new(
                ids(columns),
                QualifiedName::parse(target).unwrap(),
                ids(refs),
            )
        };
        let ab_xy = key(&["a", "b"], "t", &["x", "y"]);
        assert!(ab_xy.same_structure(&key(&["b", "a"], "t", &["y", "x"])));
        assert!(
            !ab_xy.same_structure(&key(&["a", "b"], "t", &["y", "x"])),
            "pairing"
        );
        assert!(
            !ab_xy.same_structure(&key(&["a", "b"], "u", &["x", "y"])),
            "target"
        );
        assert!(!ab_xy.same_structure(&key(&["a"], "t", &["x"])), "length");
    }

    #[test]
    fn a_left_part_backs_a_foreign_key_only_by_the_prefix_rule() {
        let mut t = TableDef::builder("T", "t")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .column("a", SqlType::Int, false)
            .column("b", SqlType::Int, false)
            .build()
            .unwrap();
        t.unique_keys.push(UniqueKey {
            name: None,
            columns: ids(&["a", "b"]),
        });
        for how in [Backs::Exact, Backs::Ordered, Backs::OrderedPrefix] {
            assert!(t.backs(&ids(&["id"]), how));
            assert!(t.backs(&ids(&["a", "b"]), how));
            assert!(!t.backs(&ids(&["b"]), how), "not the right part");
        }
        assert!(t.backs(&ids(&["b", "a"]), Backs::Exact), "any order");
        assert!(!t.backs(&ids(&["b", "a"]), Backs::Ordered));
        assert!(!t.backs(&ids(&["b", "a"]), Backs::OrderedPrefix));
        assert!(!t.backs(&ids(&["a"]), Backs::Exact));
        assert!(!t.backs(&ids(&["a"]), Backs::Ordered));
        assert!(t.backs(&ids(&["a"]), Backs::OrderedPrefix));
    }

    fn player() -> TableDef {
        TableDef::builder("Player", "player")
            .column("id", SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .column("name", SqlType::Text { max_len: Some(100) }, false)
            .column("league", SqlType::Int, true)
            .foreign_key("league", "id")
            .build()
            .unwrap()
    }

    #[test]
    fn builder_collects_columns_keys_and_foreign_keys() {
        let t = player();
        assert_eq!(t.entity.as_deref(), Some("Player"));
        assert_eq!(t.name.to_string(), "player");
        assert_eq!(t.columns.len(), 3);
        let pk = t.primary_key.as_ref().unwrap();
        assert_eq!(pk.columns, [Ident::new("id").unwrap()]);
        assert_eq!(pk.generated, Some(Generated::Identity));
        assert_eq!(t.foreign_keys[0].ref_table.to_string(), "league");
        assert_eq!(t.foreign_keys[0].columns, [Ident::new("league").unwrap()]);
        assert!(t.is_identity(&Ident::new("id").unwrap()));
        assert!(!t.is_identity(&Ident::new("name").unwrap()));
    }

    #[test]
    fn builder_collects_unique_columns() {
        let t = TableDef::builder("Player", "player")
            .column("id", SqlType::Int, false)
            .primary_key(None)
            .column("slug", SqlType::Text { max_len: Some(100) }, false)
            .unique()
            .column("code", SqlType::BigInt, false)
            .unique()
            .build()
            .unwrap();
        let columns: Vec<_> = t.unique_keys.iter().map(|u| u.columns.clone()).collect();
        assert_eq!(
            columns,
            [[Ident::new("slug").unwrap()], [Ident::new("code").unwrap()]]
        );
        assert!(t.unique_keys.iter().all(|u| u.name.is_none()));
        let orphan = TableDef::builder("X", "x").unique().build();
        assert!(matches!(orphan, Err(ModelError::KeyWithoutColumn { .. })));
        let twice = TableDef::builder("X", "x")
            .column("a", SqlType::Int, false)
            .unique()
            .unique()
            .build();
        assert!(matches!(twice, Err(ModelError::DuplicateColumn { .. })));
    }

    #[test]
    fn builder_reports_bad_names_and_duplicates() {
        let bad = TableDef::builder("X", "x")
            .column("a-b", SqlType::Int, false)
            .build();
        assert!(matches!(bad, Err(ModelError::InvalidIdent(_))));
        let dup = TableDef::builder("X", "x")
            .column("a", SqlType::Int, false)
            .column("a", SqlType::Int, false)
            .build();
        assert!(matches!(dup, Err(ModelError::DuplicateColumn { .. })));
        let twice_in_key = TableDef::builder("X", "x")
            .column("a", SqlType::Int, false)
            .primary_key(None)
            .primary_key(None)
            .build();
        assert!(matches!(
            twice_in_key,
            Err(ModelError::DuplicateColumn { .. })
        ));
        let identity_on_two = TableDef::builder("X", "x")
            .column("a", SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .column("b", SqlType::Int, false)
            .primary_key(None)
            .build();
        assert!(matches!(
            identity_on_two,
            Err(ModelError::IdentityOnCompositeKey { .. })
        ));
        let orphan_key = TableDef::builder("X", "x").primary_key(None).build();
        assert!(matches!(
            orphan_key,
            Err(ModelError::KeyWithoutColumn { .. })
        ));
    }

    #[test]
    fn schema_model_rejects_duplicate_tables_and_orders_by_name() {
        let other = TableDef::builder("Team", "team")
            .column("id", SqlType::Int, false)
            .build()
            .unwrap();
        let model = SchemaModel::from_tables(vec![player(), other.clone()]).unwrap();
        let names: Vec<_> = model.tables.keys().map(ToString::to_string).collect();
        assert_eq!(names, ["player", "team"]);
        assert!(matches!(
            SchemaModel::from_tables(vec![other.clone(), other]),
            Err(ModelError::DuplicateTable(_))
        ));
    }

    #[test]
    fn foreign_key_to_another_schema() {
        let t = TableDef::builder("A", "a")
            .column("b_id", SqlType::Int, false)
            .foreign_key("other.b", "id")
            .build()
            .unwrap();
        assert_eq!(t.foreign_keys[0].ref_table.to_string(), "other.b");
    }

    #[test]
    fn schema_model_json_round_trip_goes_through_from_tables() {
        let model = SchemaModel::from_tables(vec![player()]).unwrap();
        let json = serde_json::to_string(&model).unwrap();
        assert_eq!(serde_json::from_str::<SchemaModel>(&json).unwrap(), model);
        let twice = format!("[{0},{0}]", serde_json::to_string(&player()).unwrap());
        assert!(
            serde_json::from_str::<SchemaModel>(&twice).is_err(),
            "duplicate table"
        );
    }

    #[test]
    fn unique_keys_round_trip_and_stay_out_of_json_when_empty() {
        let mut t = player();
        let json = serde_json::to_string(&t).unwrap();
        assert!(!json.contains("unique_keys"), "{json}");
        assert_eq!(serde_json::from_str::<TableDef>(&json).unwrap(), t);
        t.unique_keys.push(UniqueKey {
            name: None,
            columns: vec![Ident::new("name").unwrap()],
        });
        let model = SchemaModel::from_tables(vec![t]).unwrap();
        let json = serde_json::to_string(&model).unwrap();
        assert!(
            json.contains(r#""unique_keys":[{"name":null,"columns":["name"]}]"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<SchemaModel>(&json).unwrap(), model);
    }

    #[test]
    fn column_extra_stays_out_of_json_when_empty() {
        let column = player().columns[0].clone();
        let json = serde_json::to_string(&column).unwrap();
        assert!(!json.contains("extra"), "{json}");
        assert_eq!(serde_json::from_str::<ColumnDef>(&json).unwrap(), column);
    }

    #[test]
    fn column_extra_sql_never_comes_from_json() {
        for json in [
            r#"{"collation":"x; DROP TABLE t"}"#,
            r#"{"on_update":"0; DROP TABLE t"}"#,
        ] {
            assert!(serde_json::from_str::<ColumnExtra>(json).is_err(), "{json}");
        }
        let comment = serde_json::from_str::<ColumnExtra>(r#"{"comment":"it's"}"#).unwrap();
        assert_eq!(comment.comment.as_deref(), Some("it's"));
    }

    #[test]
    fn catalog_sql_never_comes_from_json() {
        let json = r#"{"Expr":{"constraint":null,"sql":"0; DROP TABLE x"}}"#;
        assert!(serde_json::from_str::<ColumnDefault>(json).is_err());
        let literal = r#"{"Literal":{"constraint":null,"value":"it's"}}"#;
        assert!(serde_json::from_str::<ColumnDefault>(literal).is_ok());
    }
}
