//! Names that only differ in case, on a server that takes them as one name. Before
//! anything is planned, the names read from the database get the spelling the entities
//! use. On those servers `player` and `Player` are the same table, so a plan between them
//! has nothing to do. The planner itself never compares names ignoring case.

use crate::model::{Case, Ident, NameRules, QualifiedName, SchemaModel, fold};
use std::collections::{BTreeMap, BTreeSet};

/// Where the server ignores case, gives the schemas, tables and columns of `model` the
/// spelling of the first of `spellings` that has them, and does the same for `schemas`
/// (the ones that exist). A name only changes when no spelling has it exactly, and that
/// spelling has only one match for it. Foreign key targets and the columns of every key
/// follow. Tables of the default schema have no schema on both sides (`normalise` the
/// spellings first).
pub(crate) fn line_up(
    model: &mut SchemaModel,
    schemas: &mut [Ident],
    spellings: &[&SchemaModel],
    rules: NameRules,
) {
    if rules.tables == Case::Ignored {
        let tables: Vec<Folded<QualifiedName>> = spellings
            .iter()
            .map(|s| Folded::new(tables_of(s)))
            .collect();
        line_up_tables(model, &tables);
        let names: Vec<Folded<Ident>> = spellings
            .iter()
            .map(|s| Folded::new(schemas_of(s)))
            .collect();
        for schema in schemas.iter_mut() {
            if let Some(to) = spelled(schema, &names) {
                *schema = to.clone();
            }
        }
    }
    if rules.columns == Case::Ignored {
        line_up_columns(model, spellings);
    }
}

/// How a server that ignores case compares a name.
trait Key {
    type Key: Ord;
    fn key(&self) -> Self::Key;
}

impl Key for QualifiedName {
    type Key = (Option<String>, String);
    fn key(&self) -> Self::Key {
        (
            self.schema.as_ref().map(|s| fold(s.as_str())),
            fold(self.name.as_str()),
        )
    }
}

impl Key for Ident {
    type Key = String;
    fn key(&self) -> Self::Key {
        fold(self.as_str())
    }
}

/// The names of one spelling, by their folded key, each one once.
struct Folded<'a, T: Key>(BTreeMap<T::Key, BTreeSet<&'a T>>);

impl<'a, T: Key + Ord> Folded<'a, T> {
    fn new(names: impl IntoIterator<Item = &'a T>) -> Self {
        let mut map: BTreeMap<T::Key, BTreeSet<&'a T>> = BTreeMap::new();
        for n in names {
            map.entry(n.key()).or_default().insert(n);
        }
        Self(map)
    }
}

/// The name that matches `name` ignoring case, from the first spelling that has one.
/// `None` when a spelling has `name` exactly, or when the first spelling with a match has
/// several.
fn spelled<'a, T: Key + Ord>(name: &T, spellings: &[Folded<'a, T>]) -> Option<&'a T> {
    let key = name.key();
    let mut found = spellings.iter().filter_map(|f| f.0.get(&key));
    if found.clone().any(|set| set.contains(name)) {
        return None;
    }
    let set = found.next()?;
    match set.len() {
        1 => set.first().copied(),
        _ => None,
    }
}

/// The tables of a spelling, and the tables its foreign keys point to (entities of
/// another crate, tables that aren't entities). A target written like one of its tables
/// but in other case is left out: the table's spelling wins, and validation reports the key.
fn tables_of(s: &SchemaModel) -> impl Iterator<Item = &QualifiedName> {
    let own: BTreeSet<_> = s.tables.keys().map(Key::key).collect();
    let targets = (s.tables.values())
        .flat_map(|t| t.foreign_keys.iter().map(|fk| &fk.ref_table))
        .filter(move |n| !own.contains(&n.key()));
    s.tables.keys().chain(targets)
}

fn schemas_of(s: &SchemaModel) -> impl Iterator<Item = &Ident> {
    tables_of(s).filter_map(|n| n.schema.as_ref())
}

fn line_up_tables(model: &mut SchemaModel, spellings: &[Folded<QualifiedName>]) {
    let renames: BTreeMap<QualifiedName, QualifiedName> = (model.tables.keys())
        .filter_map(|n| spelled(n, spellings).map(|to| (n.clone(), to.clone())))
        // Never onto a name the database already has for another table
        .filter(|(_, to)| !model.tables.contains_key(to))
        .collect();
    let tables = std::mem::take(&mut model.tables);
    model.tables = (tables.into_values())
        .map(|mut t| {
            if let Some(to) = renames.get(&t.name) {
                t.name = to.clone();
            }
            for fk in &mut t.foreign_keys {
                let to = (renames.get(&fk.ref_table)).or_else(|| spelled(&fk.ref_table, spellings));
                if let Some(to) = to {
                    fk.ref_table = to.clone();
                }
            }
            (t.name.clone(), t)
        })
        .collect();
}

/// The columns a spelling knows for `table`: its own when it has the table, and the ones
/// its foreign keys point to.
fn columns_of<'a>(s: &'a SchemaModel, table: &QualifiedName) -> impl Iterator<Item = &'a Ident> {
    let own = (s.table(table).into_iter()).flat_map(|t| t.columns.iter().map(|c| &c.name));
    let targets = (s.tables.values())
        .flat_map(|t| &t.foreign_keys)
        .filter(move |fk| fk.ref_table == *table)
        .flat_map(|fk| &fk.ref_columns);
    own.chain(targets)
}

/// Gives `name` its new spelling when `changes` has one for it.
fn respell(name: &mut Ident, changes: &[(Ident, Ident)]) {
    if let Some((_, to)) = changes.iter().find(|(from, _)| from == name) {
        name.clone_from(to);
    }
}

/// Finds the new spelling of the columns of each table, then applies it to the table's
/// own keys and to every foreign key that points to it.
fn line_up_columns(model: &mut SchemaModel, spellings: &[&SchemaModel]) {
    let mut renamed: BTreeMap<QualifiedName, Vec<(Ident, Ident)>> = BTreeMap::new();
    for t in model.tables.values_mut() {
        let theirs: Vec<Folded<Ident>> = spellings
            .iter()
            .map(|s| Folded::new(columns_of(s, &t.name)))
            .collect();
        let changes: Vec<(Ident, Ident)> = (t.columns.iter())
            .filter_map(|c| spelled(&c.name, &theirs).map(|to| (c.name.clone(), to.clone())))
            .filter(|(_, to)| t.column(to.as_str()).is_none())
            .collect();
        if changes.is_empty() {
            continue;
        }
        let keys = (t.primary_key.iter_mut().flat_map(|pk| &mut pk.columns))
            .chain(t.unique_keys.iter_mut().flat_map(|u| &mut u.columns))
            .chain(t.foreign_keys.iter_mut().flat_map(|fk| &mut fk.columns));
        for c in t.columns.iter_mut().map(|c| &mut c.name).chain(keys) {
            respell(c, &changes);
        }
        renamed.insert(t.name.clone(), changes);
    }
    for fk in model.tables.values_mut().flat_map(|t| &mut t.foreign_keys) {
        if let Some(changes) = renamed.get(&fk.ref_table) {
            for c in &mut fk.ref_columns {
                respell(c, changes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Generated, TableDef};
    use crate::test_support::{id, introspected, models, q};
    use canyon_core::types::SqlType;

    const IGNORED: NameRules = NameRules {
        tables: Case::Ignored,
        columns: Case::Ignored,
    };
    const MYSQL_0: NameRules = NameRules {
        tables: Case::Exact,
        columns: Case::Ignored,
    };

    /// `name` (`id` key) with a `team` column pointing to `team_table`.`team_key`.
    fn player(name: &str, team_table: &str, team_key: &str) -> TableDef {
        TableDef::builder("Player", name)
            .column("id", SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .column("team", SqlType::Int, true)
            .foreign_key(team_table, team_key)
            .build()
            .unwrap()
    }

    fn team(name: &str, key: &str) -> TableDef {
        TableDef::builder("Team", name)
            .column(key, SqlType::Int, false)
            .primary_key(Some(Generated::Identity))
            .unique()
            .build()
            .unwrap()
    }

    fn db(tables: Vec<TableDef>) -> SchemaModel {
        models(tables.into_iter().map(introspected).collect())
    }

    fn names(model: &SchemaModel) -> Vec<String> {
        model.tables.keys().map(ToString::to_string).collect()
    }

    #[test]
    fn a_table_takes_the_entity_spelling() {
        let mut actual = db(vec![player("player", "team", "id"), team("team", "id")]);
        let desired = models(vec![player("Player", "Team", "id"), team("Team", "id")]);
        line_up(&mut actual, &mut [], &[&desired], IGNORED);
        assert_eq!(names(&actual), ["Player", "Team"]);
        let p = actual.table(&q("Player")).unwrap();
        assert_eq!(p.name, q("Player"));
        assert_eq!(p.foreign_keys[0].ref_table, q("Team"));
    }

    #[test]
    fn exact_rules_change_nothing() {
        let mut actual = db(vec![player("player", "team", "ID"), team("team", "ID")]);
        let before = actual.clone();
        let desired = models(vec![player("Player", "Team", "id"), team("Team", "id")]);
        line_up(&mut actual, &mut [], &[&desired], NameRules::default());
        assert_eq!(actual, before);
    }

    #[test]
    fn mysql_0_lines_up_columns_only() {
        let mut actual = db(vec![player("player", "team", "ID"), team("team", "ID")]);
        let desired = models(vec![player("player", "team", "id"), team("team", "id")]);
        let other = models(vec![team("Team", "id")]);
        line_up(&mut actual, &mut [], &[&desired, &other], MYSQL_0);
        assert_eq!(names(&actual), ["player", "team"]);
        assert_eq!(actual.table(&q("team")).unwrap().columns[0].name, id("id"));
    }

    #[test]
    fn the_first_spelling_wins_and_the_second_fills_in() {
        let mut actual = db(vec![team("team", "id"), team("league", "id")]);
        let desired = models(vec![team("Team", "id")]);
        let previous = models(vec![team("TEAM", "id"), team("League", "id")]);
        line_up(&mut actual, &mut [], &[&desired, &previous], IGNORED);
        assert_eq!(names(&actual), ["League", "Team"]);
    }

    #[test]
    fn an_exact_match_stays() {
        let mut actual = db(vec![team("team", "id")]);
        let desired = models(vec![team("Other", "id")]);
        let previous = models(vec![team("team", "id")]);
        let other = models(vec![team("Team", "id")]);
        line_up(
            &mut actual,
            &mut [],
            &[&desired, &previous, &other],
            IGNORED,
        );
        assert_eq!(names(&actual), ["team"]);
    }

    #[test]
    fn a_name_two_tables_match_stays() {
        let mut actual = db(vec![team("team", "id")]);
        // Two tables like these only exist on an exact server, but a spelling (a snapshot)
        // may come from one
        let desired = models(vec![team("Team", "id"), team("TEAM", "id")]);
        line_up(&mut actual, &mut [], &[&desired], IGNORED);
        assert_eq!(names(&actual), ["team"]);
    }

    #[test]
    fn a_column_rename_reaches_keys_and_references() {
        let mut actual = db(vec![player("player", "team", "ID"), team("team", "ID")]);
        let desired = models(vec![player("player", "team", "id"), team("team", "id")]);
        line_up(&mut actual, &mut [], &[&desired], IGNORED);
        let t = actual.table(&q("team")).unwrap();
        assert_eq!(t.columns[0].name, id("id"));
        assert_eq!(t.primary_key.as_ref().unwrap().columns, [id("id")]);
        assert_eq!(t.unique_keys[0].columns, [id("id")]);
        let p = actual.table(&q("player")).unwrap();
        assert_eq!(p.foreign_keys[0].ref_columns, [id("id")]);
        // The UNIQUE keeps its own name, only the columns change
        assert_eq!(t.unique_keys[0].name, Some(id("team_ID_ukey")));
    }

    #[test]
    fn a_key_column_of_the_referencing_table_follows() {
        let mut actual = db(vec![
            TableDef::builder("Player", "player")
                .column("TEAM", SqlType::Int, true)
                .foreign_key("team", "id")
                .build()
                .unwrap(),
            team("team", "id"),
        ]);
        let desired = models(vec![player("player", "team", "id"), team("team", "id")]);
        line_up(&mut actual, &mut [], &[&desired], IGNORED);
        let p = actual.table(&q("player")).unwrap();
        assert_eq!(p.columns[0].name, id("team"));
        assert_eq!(p.foreign_keys[0].columns, [id("team")]);
    }

    #[test]
    fn schemas_take_the_entity_spelling() {
        let mut actual = db(vec![
            TableDef::builder("Team", "team")
                .schema("s1")
                .column("id", SqlType::Int, false)
                .build()
                .unwrap(),
        ]);
        let desired = models(vec![
            TableDef::builder("Team", "team")
                .schema("S1")
                .column("id", SqlType::Int, false)
                .build()
                .unwrap(),
        ]);
        let mut schemas = [id("s1")];
        line_up(&mut actual, &mut schemas, &[&desired], IGNORED);
        assert_eq!(names(&actual), ["S1.team"]);
        assert_eq!(schemas, [id("S1")]);
    }

    #[test]
    fn a_schema_two_tables_and_two_spellings_use_takes_their_spelling() {
        let in_s1 = |schema: &str, name: &str| {
            TableDef::builder("T", name)
                .schema(schema)
                .column("id", SqlType::Int, false)
                .build()
                .unwrap()
        };
        let mut actual = db(vec![in_s1("s1", "a"), in_s1("s1", "b")]);
        let desired = models(vec![in_s1("S1", "a"), in_s1("S1", "b")]);
        let mut schemas = [id("s1")];
        line_up(&mut actual, &mut schemas, &[&desired, &desired], IGNORED);
        assert_eq!(names(&actual), ["S1.a", "S1.b"]);
        assert_eq!(schemas, [id("S1")]);
    }

    #[test]
    fn a_foreign_key_target_that_is_no_entity_takes_its_spelling() {
        // `team` has no entity in this run, only the key of `player` names it
        let mut actual = db(vec![player("player", "team", "ID"), team("team", "ID")]);
        let desired = models(vec![player("player", "Team", "id")]);
        line_up(&mut actual, &mut [], &[&desired], IGNORED);
        assert_eq!(names(&actual), ["Team", "player"]);
        let t = actual.table(&q("Team")).unwrap();
        assert_eq!(t.columns[0].name, id("id"));
        let p = actual.table(&q("player")).unwrap();
        assert_eq!(p.foreign_keys[0].ref_table, q("Team"));
        assert_eq!(p.foreign_keys[0].ref_columns, [id("id")]);
    }

    #[test]
    fn a_table_wins_over_a_key_target_written_otherwise() {
        // `Team` is an entity, and the key of `player` writes it `team`
        let mut actual = db(vec![team("team", "id"), player("player", "team", "id")]);
        let desired = models(vec![team("Team", "id"), player("player", "team", "id")]);
        line_up(&mut actual, &mut [], &[&desired], IGNORED);
        assert_eq!(names(&actual), ["Team", "player"]);
    }
}
