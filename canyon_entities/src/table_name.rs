/// A table name as the derives receive it: an optional schema and the table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableName {
    pub schema: Option<String>,
    pub name: String,
}

impl TableName {
    /// Splits `schema.table` at the first dot. Without a dot, there's no schema.
    pub fn parse(dotted: &str) -> TableName {
        match dotted.split_once('.') {
            Some((schema, name)) => TableName {
                schema: Some(schema.to_owned()),
                name: name.to_owned(),
            },
            None => TableName {
                schema: None,
                name: dotted.to_owned(),
            },
        }
    }

    /// `schema.table`, or just `table`, unquoted.
    pub fn sql(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{schema}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TableName;

    #[test]
    fn splits_at_the_first_dot_only() {
        let table = TableName::parse("a.b.c");
        assert_eq!(table.schema.as_deref(), Some("a"));
        assert_eq!(table.name, "b.c");
        assert_eq!(table.sql(), "a.b.c");
    }

    #[test]
    fn without_a_dot_there_is_no_schema() {
        let table = TableName::parse("league");
        assert_eq!(table.schema, None);
        assert_eq!(table.sql(), "league");
    }
}
