//! How a server compares names: exactly, or ignoring upper and lower case.

/// How the server compares one kind of name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Case {
    /// `player` and `Player` are two names.
    #[default]
    Exact,
    /// `player` and `Player` are the same name.
    Ignored,
}

/// How the server compares schema and table names (`tables`) and column names
/// (`columns`). We read it from the database on every run.
///
/// ```
/// use canyon_migrations::model::{Case, NameRules};
///
/// // MySQL on Windows (`lower_case_table_names = 1`)
/// let rules = NameRules::mysql(1);
/// assert_eq!(rules.tables, Case::Ignored);
/// assert_eq!(rules.columns, Case::Ignored);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct NameRules {
    /// Schema (MySQL: database) and table names.
    pub tables: Case,
    /// Column names.
    pub columns: Case,
}

impl NameRules {
    /// MySQL: with `lower_case_table_names` 0, database and table names are compared
    /// exactly. With 1 and 2 case is ignored. Column names always ignore case.
    pub fn mysql(lower_case_table_names: i64) -> Self {
        let tables = if lower_case_table_names == 0 {
            Case::Exact
        } else {
            Case::Ignored
        };
        Self {
            tables,
            columns: Case::Ignored,
        }
    }

    /// SQL Server: the database's collation decides for every name. `_CI` ignores case,
    /// `_CS`, `_BIN` and `_BIN2` don't.
    pub fn mssql(collation: &str) -> Self {
        let ignored = (collation.split('_')).any(|part| part.eq_ignore_ascii_case("CI"));
        let case = if ignored { Case::Ignored } else { Case::Exact };
        Self {
            tables: case,
            columns: case,
        }
    }
}

impl NameRules {
    /// `true` if `a` and `b` are the same schema or table on this server.
    #[cfg_attr(not(feature = "mysql"), allow(dead_code))]
    pub(crate) fn same_table(self, a: &str, b: &str) -> bool {
        same(self.tables, a, b)
    }

    /// `true` if `a` and `b` are the same column on this server.
    #[cfg_attr(not(feature = "mysql"), allow(dead_code))]
    pub(crate) fn same_column(self, a: &str, b: &str) -> bool {
        same(self.columns, a, b)
    }
}

/// `name` the way a server that ignores case compares it. Every comparison that ignores
/// case goes through here, so they all agree on what "only differs in case" means.
pub(crate) fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// `true` if `a` and `b` are the same name under `case`.
pub(crate) fn same(case: Case, a: &str, b: &str) -> bool {
    match case {
        Case::Exact => a == b,
        Case::Ignored => fold(a) == fold(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Case::{Exact, Ignored};

    #[test]
    fn mysql_rules_follow_lower_case_table_names() {
        let rules = |tables| NameRules {
            tables,
            columns: Ignored,
        };
        assert_eq!(NameRules::mysql(0), rules(Exact));
        assert_eq!(NameRules::mysql(1), rules(Ignored));
        assert_eq!(NameRules::mysql(2), rules(Ignored));
    }

    #[test]
    fn mssql_rules_follow_the_collation() {
        let rules = |case| NameRules {
            tables: case,
            columns: case,
        };
        assert_eq!(
            NameRules::mssql("SQL_Latin1_General_CP1_CI_AS"),
            rules(Ignored)
        );
        assert_eq!(
            NameRules::mssql("Latin1_General_100_CI_AS_SC_UTF8"),
            rules(Ignored)
        );
        assert_eq!(NameRules::mssql("Latin1_General_CS_AS"), rules(Exact));
        assert_eq!(NameRules::mssql("Latin1_General_BIN2"), rules(Exact));
        assert_eq!(NameRules::mssql("Latin1_General_BIN"), rules(Exact));
    }

    #[test]
    fn postgres_compares_exactly() {
        assert_eq!(
            NameRules::default(),
            NameRules {
                tables: Exact,
                columns: Exact
            }
        );
    }
}
