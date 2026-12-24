//! The names of the constraints Canyon creates. They're the same on every backend.

use crate::model::{
    ForeignKey, Ident, MAX_IDENT_LEN, PrimaryKey, QualifiedName, SchemaModel, TableDef, UniqueKey,
};

pub(crate) fn pk_name(table: &QualifiedName) -> Ident {
    fit(format!("{}_pkey", table.name))
}

pub(crate) fn fk_name(table: &QualifiedName, columns: &[Ident]) -> Ident {
    fk_names(table, columns).first()
}

/// `<table>_<columns>_ukey`. Canyon owns every UNIQUE whose name ends in `_ukey`.
pub(crate) fn uq_name(table: &QualifiedName, columns: &[Ident]) -> Ident {
    uq_names(table, columns).first()
}

/// The name of `pk`, the primary key of `table`: its own name, or the one Canyon gives it.
pub(crate) fn pk_name_of(table: &QualifiedName, pk: &PrimaryKey) -> Ident {
    pk.name.clone().unwrap_or_else(|| pk_name(table))
}

/// The name a primary key called `name` has once its table `from` is called `to`. A
/// Canyon name follows the table (PostgreSQL and SQL Server rename it with the table),
/// any other name stays.
pub(crate) fn pk_name_after(name: &Ident, from: &QualifiedName, to: &QualifiedName) -> Ident {
    if *name == pk_name(from) {
        pk_name(to)
    } else {
        name.clone()
    }
}

/// The name of `fk`, a foreign key of `table`: its own name, or the one Canyon gives it.
pub(crate) fn fk_name_of(table: &QualifiedName, fk: &ForeignKey) -> Ident {
    fk.name
        .clone()
        .unwrap_or_else(|| fk_name(table, &fk.columns))
}

/// The name of `u`, a UNIQUE of `table`: its own name, or the one Canyon gives it.
pub(crate) fn uq_name_of(table: &QualifiedName, u: &UniqueKey) -> Ident {
    u.name.clone().unwrap_or_else(|| uq_name(table, &u.columns))
}

/// How many names Canyon tries for a new key whose numbered names don't fit the name
/// length limit (they're cut with a hash): its name, then `_2` up to `_9`.
pub(crate) const NAME_TRIES: u8 = 9;

/// A key Canyon names: a foreign key (`_fkey`) or a UNIQUE (`_ukey`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyKind {
    ForeignKey,
    Unique,
}

/// The names Canyon gives a key of `table` on `columns`, in the order it tries them:
/// `<table>_<columns>_fkey`, then `<table>_<columns>_2_fkey`, `_3_`, ... with no upper
/// limit while the name fits the name length limit. When the second name doesn't fit
/// (the names are cut with a hash), only the first [`NAME_TRIES`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameSeries {
    kind: KeyKind,
    table: QualifiedName,
    columns: Vec<Ident>,
}

impl NameSeries {
    /// The names Canyon gives a key of `kind` of `table` on `columns`. A foreign key of
    /// `player` on `league` gets `player_league_fkey`, then `player_league_2_fkey`, ...
    pub fn new(kind: KeyKind, table: &QualifiedName, columns: &[Ident]) -> Self {
        Self {
            kind,
            table: table.clone(),
            columns: columns.to_vec(),
        }
    }

    /// The names of a foreign key, or of a UNIQUE.
    pub(crate) fn kind(&self) -> KeyKind {
        self.kind
    }

    /// The name Canyon gives first ([`fk_name`] or [`uq_name`]).
    pub(crate) fn first(&self) -> Ident {
        self.cut(1)
    }

    /// The `n`th name (1 is the first), or `None` after the last one.
    pub(crate) fn nth(&self, n: u32) -> Option<Ident> {
        match n {
            0 => None,
            1 => Some(self.first()),
            n if self.numbered() => {
                let name = self.plain(n);
                (name.len() <= MAX_IDENT_LEN).then(|| Ident::from_catalog(&name))
            }
            n if n <= u32::from(NAME_TRIES) => Some(self.cut(n)),
            _ => None,
        }
    }

    /// Every name, in order. A numbered series almost never ends: it stops at the name
    /// length limit, which a short stem only reaches at `u32::MAX`. So put a limit on it
    /// (`take`, `find`, [`Self::first_free`]).
    pub(crate) fn names(&self) -> impl Iterator<Item = Ident> + '_ {
        (1..=u32::MAX).map_while(|n| self.nth(n))
    }

    /// The first name `free` accepts, with its number. `taken` is how many names can be
    /// taken at most. One of the first `taken + 1` names is free whenever the series is
    /// that long, so the search ends there.
    pub(crate) fn first_free(
        &self,
        taken: usize,
        mut free: impl FnMut(u32, &Ident) -> bool,
    ) -> Option<(u32, Ident)> {
        (1..=u32::MAX)
            .map_while(|n| self.nth(n).map(|name| (n, name)))
            .take(taken.saturating_add(1))
            .find(|(n, name)| free(*n, name))
    }

    /// Which name of the series `name` is (1 is the first).
    pub(crate) fn number_of(&self, name: &Ident) -> Option<u32> {
        if *name == self.first() {
            return Some(1);
        }
        if !self.numbered() {
            return (2..=u32::from(NAME_TRIES)).find(|n| self.cut(*n) == *name);
        }
        let middle = (name.as_str())
            .strip_prefix(self.stem().as_str())?
            .strip_prefix('_')?
            .strip_suffix(self.suffix())?;
        let leading_zero = middle.starts_with('0');
        if middle.is_empty() || leading_zero || !middle.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u32 = middle.parse().ok()?;
        (n >= 2 && self.nth(n).as_ref() == Some(name)).then_some(n)
    }

    /// A `LIKE` pattern (escape character `!`) for every numbered name of the series,
    /// `<table>_<columns>_%_fkey`. `None` when they're cut with a hash.
    pub(crate) fn like_pattern(&self) -> Option<String> {
        self.numbered().then(|| {
            format!(
                "{}!_%{}",
                like_escaped(&self.stem()),
                like_escaped(self.suffix())
            )
        })
    }

    /// `true` when the names are numbered without a hash, because the second name fits.
    fn numbered(&self) -> bool {
        self.plain(2).len() <= MAX_IDENT_LEN
    }

    fn stem(&self) -> String {
        stem(&self.table, &self.columns, 1)
    }

    fn suffix(&self) -> &'static str {
        match self.kind {
            KeyKind::ForeignKey => "_fkey",
            KeyKind::Unique => UNIQUE_SUFFIX,
        }
    }

    /// The `n`th name, never cut.
    fn plain(&self, n: u32) -> String {
        format!("{}{}", stem(&self.table, &self.columns, n), self.suffix())
    }

    /// The `n`th name, cut with a hash when too long.
    fn cut(&self, n: u32) -> Ident {
        match self.kind {
            KeyKind::ForeignKey => fit(self.plain(n)),
            KeyKind::Unique => fit_keeping(stem(&self.table, &self.columns, n), UNIQUE_SUFFIX),
        }
    }
}

/// `text` with the `LIKE` wildcards escaped with `!`: `%`, `_`, `!` and SQL Server's `[`.
fn like_escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '!' | '[') {
            out.push('!');
        }
        out.push(c);
    }
    out
}

/// The names Canyon tries for a new foreign key, in order: [`fk_name`] first.
pub(crate) fn fk_names(table: &QualifiedName, columns: &[Ident]) -> NameSeries {
    NameSeries::new(KeyKind::ForeignKey, table, columns)
}

/// The names Canyon tries for a new UNIQUE, in order: [`uq_name`] first.
pub(crate) fn uq_names(table: &QualifiedName, columns: &[Ident]) -> NameSeries {
    NameSeries::new(KeyKind::Unique, table, columns)
}

/// `<table>_<columns>`, plus `_<n>` from the second try on.
fn stem(table: &QualifiedName, columns: &[Ident], n: u32) -> String {
    let cols: Vec<&str> = columns.iter().map(Ident::as_str).collect();
    match n {
        1 => format!("{}_{}", table.name, cols.join("_")),
        n => format!("{}_{}_{n}", table.name, cols.join("_")),
    }
}

/// What a table or column rename does to the names of the table's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Follow {
    /// Foreign keys follow too. False on MySQL, which can't rename one.
    pub(crate) foreign_keys: bool,
    /// A foreign key's name is per table (PostgreSQL), not per schema.
    pub(crate) fk_names_per_table: bool,
}

impl Follow {
    /// The rules of PostgreSQL and SQL Server, with the stricter scope (names per schema).
    /// With it a UNIQUE gets the same name on every backend.
    pub(crate) const STRICTEST: Self = Self {
        foreign_keys: true,
        fk_names_per_table: false,
    };
    /// MySQL: foreign keys keep their names. Only for tests, the code uses `of::<D>()`.
    #[cfg(test)]
    pub(crate) const NO_FOREIGN_KEYS: Self = Self {
        foreign_keys: false,
        fk_names_per_table: false,
    };

    /// The rules of the dialect `D`.
    pub(crate) fn of<D: super::DdlDialect>() -> Self {
        Self {
            foreign_keys: !D::RENAMES_RECREATE_FOREIGN_KEYS,
            fk_names_per_table: D::FK_NAMES_PER_TABLE,
        }
    }
}

/// A rename of a table (to a new name in its schema) or of one of its columns.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Renamed<'a> {
    Table(&'a QualifiedName),
    Column { from: &'a Ident, to: &'a Ident },
}

impl Renamed<'_> {
    fn uses(&self, columns: &[Ident]) -> bool {
        match self {
            Self::Table(_) => true,
            Self::Column { from, .. } => columns.contains(from),
        }
    }

    fn table(&self, table: &QualifiedName) -> QualifiedName {
        match self {
            Self::Table(to) => (*to).clone(),
            Self::Column { .. } => table.clone(),
        }
    }

    fn columns(&self, columns: &[Ident]) -> Vec<Ident> {
        match self {
            Self::Table(_) => columns.to_vec(),
            Self::Column { from, to } => (columns.iter())
                .map(|c| if c == *from { (*to).clone() } else { c.clone() })
                .collect(),
        }
    }
}

/// A key a rename gives a new name: (kind, name now, new name).
pub(crate) type FollowedKey = (KeyKind, Ident, Ident);

/// The keys of `table` (in `m`, before the rename) that Canyon named (any name of their
/// series, numbered ones too) and whose series the rename changes, each one with the
/// first free name of its new series. Free means no other key in the same scope has it
/// (the table for a foreign key on PostgreSQL, the schema otherwise), and it isn't one of
/// `taken` (names the database has that the model doesn't, like an index or a CHECK,
/// compared ignoring case). The first names go first, so the keys keep their order. A
/// key with no free name keeps its own. Names given by hand never follow.
pub(crate) fn followed_keys(
    m: &SchemaModel,
    table: &QualifiedName,
    renamed: Renamed<'_>,
    follow: Follow,
    taken: &[Ident],
) -> Vec<FollowedKey> {
    let Some(t) = m.table(table) else {
        return Vec::new();
    };
    let keys = following(t, renamed, follow);
    let mut in_schema: Vec<Ident> = (m.tables.values())
        .filter(|x| x.name.schema == table.schema)
        .flat_map(key_names)
        .collect();
    let mut in_table: Vec<Ident> = key_names(t).collect();
    let new_table = renamed.table(table);
    let mut out = Vec::new();
    for (kind, old, columns) in keys {
        for names in [&mut in_schema, &mut in_table] {
            if let Some(i) = names.iter().position(|n| *n == old) {
                names.swap_remove(i);
            }
        }
        let held = match kind == KeyKind::ForeignKey && follow.fk_names_per_table {
            true => &in_table,
            false => &in_schema,
        };
        // Ignoring case, the safe choice on servers that ignore it
        let free = |_: u32, name: &Ident| {
            let held = held.iter().any(|x| same_ignoring_case(x, name));
            !held && !taken.iter().any(|x| same_ignoring_case(x, name))
        };
        let series = NameSeries::new(kind, &new_table, &renamed.columns(&columns));
        let name = (series.first_free(held.len() + taken.len(), free))
            .map_or_else(|| old.clone(), |(_, name)| name);
        in_schema.push(name.clone());
        in_table.push(name.clone());
        if name != old {
            out.push((kind, old, name));
        }
    }
    out
}

/// The new series of each key of `table` (in `m`, before the rename) that follows the
/// rename (see [`followed_keys`]). This is what the name check for a rename asks about.
pub(crate) fn follow_series(
    m: &SchemaModel,
    table: &QualifiedName,
    renamed: Renamed<'_>,
    follow: Follow,
) -> Vec<NameSeries> {
    let Some(t) = m.table(table) else {
        return Vec::new();
    };
    let new_table = renamed.table(table);
    (following(t, renamed, follow).into_iter())
        .map(|(kind, _, columns)| NameSeries::new(kind, &new_table, &renamed.columns(&columns)))
        .collect()
}

/// The keys of `t` a rename may give a new name: the ones Canyon named after what it
/// renames, first names first. (kind, name now, columns now)
fn following(
    t: &TableDef,
    renamed: Renamed<'_>,
    follow: Follow,
) -> Vec<(KeyKind, Ident, Vec<Ident>)> {
    let fks = (t.foreign_keys.iter())
        .filter(|_| follow.foreign_keys)
        .map(|k| (KeyKind::ForeignKey, &k.name, &k.columns));
    let uniques = (t.unique_keys.iter()).map(|u| (KeyKind::Unique, &u.name, &u.columns));
    let mut keys: Vec<(u32, KeyKind, Ident, Vec<Ident>)> = fks
        .chain(uniques)
        .filter(|(_, _, columns)| renamed.uses(columns))
        .filter_map(|(kind, name, columns)| {
            let name = name.as_ref()?;
            let n = NameSeries::new(kind, &t.name, columns).number_of(name)?;
            Some((n, kind, name.clone(), columns.clone()))
        })
        .collect();
    keys.sort_by_key(|(n, ..)| *n);
    (keys.into_iter())
        .map(|(_, kind, name, columns)| (kind, name, columns))
        .collect()
}

/// Every key name of `t`: its own name, or the one Canyon gives a key without a name.
pub(crate) fn key_names(t: &TableDef) -> impl Iterator<Item = Ident> + '_ {
    let pk = (t.primary_key.iter()).map(|pk| pk_name_of(&t.name, pk));
    let fks = (t.foreign_keys.iter()).map(|fk| fk_name_of(&t.name, fk));
    let uniques = (t.unique_keys.iter()).map(|u| uq_name_of(&t.name, u));
    pk.chain(fks).chain(uniques)
}

/// The same name on a server that ignores case (SQL Server and MySQL by default).
pub(crate) fn same_ignoring_case(a: &Ident, b: &Ident) -> bool {
    crate::model::same(crate::model::Case::Ignored, a.as_str(), b.as_str())
}

/// The suffix of the UNIQUE constraints Canyon names. No backend uses it by default.
const UNIQUE_SUFFIX: &str = "_ukey";

/// `true` for a UNIQUE constraint Canyon made (and may drop): its name ends in `_ukey`.
/// One named like its only column is hand-made whatever the suffix, because MySQL names a
/// UNIQUE without a name after its column.
pub(crate) fn is_canyon_unique(name: &Ident, columns: &[Ident]) -> bool {
    name.as_str().ends_with(UNIQUE_SUFFIX) && !matches!(columns, [only] if only == name)
}

// Over 63 bytes we keep 54, then `_` and 8 hex digits of the full name's hash
fn fit(name: String) -> Ident {
    fit_keeping(name, "")
}

/// `fit` for `base` + `suffix`, cutting only `base`, so the suffix always stays.
fn fit_keeping(base: String, suffix: &str) -> Ident {
    let name = format!("{base}{suffix}");
    if name.len() <= MAX_IDENT_LEN {
        return Ident::from_catalog(&name);
    }
    let hash = fnv1a32(&name);
    // Catalog names may not be ASCII, so we cut on a char boundary
    let mut cut = MAX_IDENT_LEN - 9 - suffix.len();
    while !base.is_char_boundary(cut) {
        cut -= 1;
    }
    Ident::from_catalog(&format!("{}_{hash:08x}{suffix}", &base[..cut]))
}

/// FNV-1a 32: it gives the same result in every Rust version, unlike the std hashers.
fn fnv1a32(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names() {
        let t = QualifiedName::parse("player").unwrap();
        assert_eq!(pk_name(&t).as_str(), "player_pkey");
        // Canyon's name follows a table rename, any other name stays
        let to = QualifiedName::parse("players").unwrap();
        assert_eq!(pk_name_after(&pk_name(&t), &t, &to), pk_name(&to));
        let own = Ident::new("pk_mine").unwrap();
        assert_eq!(pk_name_after(&own, &t, &to), own);
        assert_eq!(
            fk_name(&t, &[Ident::new("league").unwrap()]).as_str(),
            "player_league_fkey"
        );
    }

    #[test]
    fn long_names_are_cut_with_a_stable_hash() {
        let t = QualifiedName::parse(&"t".repeat(60)).unwrap();
        let a = pk_name(&t);
        assert_eq!(a.as_str().len(), 63);
        assert_eq!(a, pk_name(&t), "same input, same name");
        let other = QualifiedName::parse(&format!("{}x", "t".repeat(59))).unwrap();
        assert_ne!(a, pk_name(&other));
    }

    #[test]
    fn unique_names_keep_their_suffix_when_cut() {
        let t = QualifiedName::parse("player").unwrap();
        let slug = [Ident::new("slug").unwrap()];
        assert_eq!(uq_name(&t, &slug).as_str(), "player_slug_ukey");
        let long = QualifiedName::parse(&"t".repeat(40)).unwrap();
        let col = [Ident::new(&"c".repeat(30)).unwrap()];
        let name = uq_name(&long, &col);
        assert_eq!(name.as_str().len(), 63);
        assert!(name.as_str().ends_with("_ukey"), "{name}");
        assert!(is_canyon_unique(&name, &col));
        // MySQL's default name for a column that ends in `_ukey`
        let own = Ident::from_catalog("order_ukey");
        assert!(!is_canyon_unique(&own, std::slice::from_ref(&own)));
        assert_eq!(name, uq_name(&long, &col), "same input, same name");
        let other = [Ident::new(&format!("{}x", "c".repeat(29))).unwrap()];
        assert_ne!(name, uq_name(&long, &other));
        // Cut on a char boundary
        let t = QualifiedName {
            schema: None,
            name: Ident::from_catalog(&format!("a{}", "é".repeat(40))),
        };
        let name = uq_name(&t, &slug);
        assert!(name.as_str().len() <= 63 && name.as_str().ends_with("_ukey"));
    }

    #[test]
    fn canyon_owns_the_uniques_with_its_suffix_only() {
        for (name, ours) in [
            ("player_slug_ukey", true),
            ("player_slug_key", false),      // PostgreSQL's default
            ("UQ__player__3BD01989", false), // SQL Server's
            ("slug", false),                 // MySQL's
            ("player_slug_UKEY", false),
        ] {
            let column = [Ident::from_catalog("slug")];
            assert_eq!(
                is_canyon_unique(&Ident::from_catalog(name), &column),
                ours,
                "{name}"
            );
        }
    }

    #[test]
    fn fnv1a_reference_values() {
        assert_eq!(fnv1a32(""), 0x811c9dc5);
        assert_eq!(fnv1a32("a"), 0xe40c292c);
    }

    #[test]
    fn long_non_ascii_names_are_cut_on_a_char_boundary() {
        // "a" + 40 × "é": byte 54 falls inside an "é", so the cut moves back to 53
        let t = QualifiedName {
            schema: None,
            name: Ident::from_catalog(&format!("a{}", "é".repeat(40))),
        };
        let name = pk_name(&t);
        assert_eq!(name.as_str().len(), 53 + 9);
        assert!(name.as_str().is_char_boundary(53));
    }

    #[test]
    fn the_names_tried_follow_the_pattern() {
        let t = QualifiedName::parse("player").unwrap();
        let league = [Ident::new("league").unwrap()];
        let fks = fk_names(&t, &league);
        assert_eq!(fks.first(), fk_name(&t, &league));
        assert_eq!(fks.nth(2).unwrap().as_str(), "player_league_2_fkey");
        assert_eq!(fks.nth(9).unwrap().as_str(), "player_league_9_fkey");
        // No limit at 9
        assert_eq!(fks.nth(10).unwrap().as_str(), "player_league_10_fkey");
        assert_eq!(fks.nth(1234).unwrap().as_str(), "player_league_1234_fkey");
        assert_eq!(fks.nth(0), None);
        let uqs = uq_names(&t, &league);
        assert_eq!(uqs.first(), uq_name(&t, &league));
        assert_eq!(uqs.nth(2).unwrap().as_str(), "player_league_2_ukey");
        assert!(is_canyon_unique(&uqs.nth(2).unwrap(), &league));
        // Cut names stay different, keep the suffix, and stop at 9
        let long = QualifiedName::parse(&"t".repeat(60)).unwrap();
        let cut: Vec<Ident> = uq_names(&long, &league).names().collect();
        assert_eq!(cut.len(), usize::from(NAME_TRIES));
        assert!(
            cut.iter()
                .all(|n| n.as_str().len() == 63 && n.as_str().ends_with("_ukey"))
        );
        let mut unique = cut.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), cut.len());
        let cut: Vec<Ident> = fk_names(&long, &league).names().collect();
        let mut unique = cut.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), usize::from(NAME_TRIES));
    }

    #[test]
    fn numbered_names_end_at_the_identifier_limit() {
        // `<56 bytes>_9_fkey` is 63 bytes, so the names are numbered, but `_10_` doesn't fit
        let t = QualifiedName::parse(&"t".repeat(52)).unwrap();
        let c = [Ident::new("abc").unwrap()];
        let series = fk_names(&t, &c);
        assert!(series.like_pattern().is_some());
        assert_eq!(series.nth(9).unwrap().as_str().len(), 63);
        assert_eq!(series.nth(10), None);
        assert_eq!(series.names().count(), 9);
        // One byte more and the second name would be cut, so we use the list of 9 cut names
        let t = QualifiedName::parse(&"t".repeat(53)).unwrap();
        let series = fk_names(&t, &c);
        assert_eq!(series.like_pattern(), None);
        assert_eq!(series.names().count(), usize::from(NAME_TRIES));
        assert_eq!(
            series.nth(1).unwrap().as_str().len(),
            62,
            "the first still fits"
        );
        assert_eq!(series.nth(2).unwrap().as_str().len(), 63);
    }

    #[test]
    fn a_name_knows_its_number() {
        let t = QualifiedName::parse("player").unwrap();
        let league = [Ident::new("league").unwrap()];
        let series = fk_names(&t, &league);
        for (name, n) in [
            ("player_league_fkey", Some(1)),
            ("player_league_2_fkey", Some(2)),
            ("player_league_17_fkey", Some(17)),
            ("player_league_02_fkey", None),
            ("player_league_1_fkey", None),
            ("player_league_x_fkey", None),
            ("player_league__fkey", None),
            ("player_league_2_ukey", None),
            ("Player_league_2_fkey", None),
            ("player_league_99999999999_fkey", None),
        ] {
            assert_eq!(series.number_of(&Ident::from_catalog(name)), n, "{name}");
        }
        let long = QualifiedName::parse(&"t".repeat(60)).unwrap();
        let cut = uq_names(&long, &league);
        let third = cut.nth(3).unwrap();
        assert_eq!(cut.number_of(&third), Some(3));
    }

    #[test]
    fn the_like_pattern_escapes_the_wildcards() {
        let t = QualifiedName::parse("my_table").unwrap();
        let c = [Ident::from_catalog("a%b[c!")];
        assert_eq!(
            fk_names(&t, &c).like_pattern().unwrap(),
            "my!_table!_a!%b![c!!!_%!_fkey"
        );
        assert_eq!(
            uq_names(&t, &c).like_pattern().unwrap(),
            "my!_table!_a!%b![c!!!_%!_ukey"
        );
    }

    /// `entry (id, details, league)`, with keys on `details` named as given and a UNIQUE on `league`.
    fn entry(fks: &[&str], uniques: &[(&str, &str)]) -> SchemaModel {
        use crate::model::{ColumnDef, ColumnExtra, ForeignKey, Logical, UniqueKey};
        use canyon_core::types::SqlType;
        let column = |name: &str| ColumnDef {
            name: Ident::from_catalog(name),
            ty: Logical::Known(SqlType::Int),
            nullable: true,
            default: None,
            extra: ColumnExtra::default(),
        };
        let mut t = TableDef::builder("Entry", "entry").build().unwrap();
        t.columns = ["id", "details", "league"].map(column).to_vec();
        for name in fks {
            t.foreign_keys.push(ForeignKey {
                name: Some(Ident::from_catalog(name)),
                ..ForeignKey::new(
                    vec![Ident::from_catalog("details")],
                    QualifiedName::parse("details").unwrap(),
                    vec![Ident::from_catalog("id")],
                )
            });
        }
        for (name, column) in uniques {
            t.unique_keys.push(UniqueKey {
                name: Some(Ident::from_catalog(name)),
                columns: vec![Ident::from_catalog(column)],
            });
        }
        SchemaModel::from_tables(vec![t]).unwrap()
    }

    fn renamed_names(
        m: &SchemaModel,
        renamed: Renamed<'_>,
        taken: &[&str],
    ) -> Vec<(String, String)> {
        let follow = Follow {
            foreign_keys: true,
            fk_names_per_table: true,
        };
        let taken: Vec<Ident> = taken.iter().map(|n| Ident::from_catalog(n)).collect();
        let entry = QualifiedName::parse("entry").unwrap();
        (followed_keys(m, &entry, renamed, follow, &taken).into_iter())
            .map(|(_, old, new)| (old.to_string(), new.to_string()))
            .collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        (list.iter())
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    #[test]
    fn numbered_names_follow_a_table_rename() {
        let lines = QualifiedName::parse("entry_lines").unwrap();
        // The numbered name becomes the first name for the new table
        let m = entry(
            &["entry_details_2_fkey"],
            &[("entry_league_3_ukey", "league")],
        );
        assert_eq!(
            renamed_names(&m, Renamed::Table(&lines), &[]),
            pairs(&[
                ("entry_details_2_fkey", "entry_lines_details_fkey"),
                ("entry_league_3_ukey", "entry_lines_league_ukey"),
            ])
        );
        // Two keys of the same series keep their order
        let m = entry(&["entry_details_2_fkey", "entry_details_fkey"], &[]);
        assert_eq!(
            renamed_names(&m, Renamed::Table(&lines), &[]),
            pairs(&[
                ("entry_details_fkey", "entry_lines_details_fkey"),
                ("entry_details_2_fkey", "entry_lines_details_2_fkey"),
            ])
        );
        // A name the database has (an index, a CHECK) is skipped, whatever its case
        let m = entry(&["entry_details_fkey"], &[]);
        assert_eq!(
            renamed_names(
                &m,
                Renamed::Table(&lines),
                &["ENTRY_LINES_DETAILS_FKEY", "entry_lines_details_2_fkey"]
            ),
            pairs(&[("entry_details_fkey", "entry_lines_details_3_fkey")])
        );
        // Names given by hand stay
        let m = entry(
            &["details_link", "entry_details_x_fkey"],
            &[("entry_league_key", "league")],
        );
        assert!(renamed_names(&m, Renamed::Table(&lines), &[]).is_empty());
    }

    #[test]
    fn numbered_names_follow_a_column_rename() {
        let (from, to) = (Ident::from_catalog("details"), Ident::from_catalog("lines"));
        let m = entry(
            &["entry_details_4_fkey"],
            &[("entry_league_2_ukey", "league")],
        );
        // Only the keys on the column
        assert_eq!(
            renamed_names(
                &m,
                Renamed::Column {
                    from: &from,
                    to: &to
                },
                &[]
            ),
            pairs(&[("entry_details_4_fkey", "entry_lines_fkey")])
        );
        // MySQL: foreign keys keep their names
        let mysql = Follow::NO_FOREIGN_KEYS;
        let entry_t = QualifiedName::parse("entry").unwrap();
        let renamed = Renamed::Column {
            from: &from,
            to: &to,
        };
        assert!(followed_keys(&m, &entry_t, renamed, mysql, &[]).is_empty());
    }

    #[test]
    fn a_key_of_another_table_holds_the_name_where_names_are_per_schema() {
        use crate::model::ForeignKey;
        let mut m = entry(&["entry_details_fkey"], &[]);
        let mut other = TableDef::builder("Other", "other").build().unwrap();
        other.foreign_keys.push(ForeignKey {
            name: Some(Ident::from_catalog("entry_lines_details_fkey")),
            ..ForeignKey::new(
                vec![Ident::from_catalog("x")],
                QualifiedName::parse("details").unwrap(),
                vec![Ident::from_catalog("id")],
            )
        });
        m.tables.insert(other.name.clone(), other);
        let (entry_t, lines) = (
            QualifiedName::parse("entry").unwrap(),
            QualifiedName::parse("entry_lines").unwrap(),
        );
        let new = |follow| {
            followed_keys(&m, &entry_t, Renamed::Table(&lines), follow, &[])[0]
                .2
                .to_string()
        };
        // SQL Server: names are per schema
        assert_eq!(new(Follow::STRICTEST), "entry_lines_details_2_fkey");
        // PostgreSQL: a foreign key's name is per table
        let per_table = Follow {
            foreign_keys: true,
            fk_names_per_table: true,
        };
        assert_eq!(new(per_table), "entry_lines_details_fkey");
    }

    #[test]
    fn a_key_name_in_another_case_holds_the_name() {
        // A hand-named key the server sees as the same name (SQL Server, MySQL)
        let m = entry(
            &["entry_details_fkey"],
            &[
                ("ENTRY_LINES_LEAGUE_UKEY", "league"),
                ("entry_league_ukey", "league"),
            ],
        );
        let lines = QualifiedName::parse("entry_lines").unwrap();
        assert_eq!(
            renamed_names(&m, Renamed::Table(&lines), &[]),
            pairs(&[
                ("entry_details_fkey", "entry_lines_details_fkey"),
                ("entry_league_ukey", "entry_lines_league_2_ukey"),
            ])
        );
    }

    #[test]
    fn a_key_with_no_free_name_keeps_its_own() {
        // The names for the new table are cut with a hash: nine names, all taken
        let long = QualifiedName::parse(&"l".repeat(60)).unwrap();
        let details = [Ident::from_catalog("details")];
        let taken: Vec<String> = fk_names(&long, &details)
            .names()
            .map(|n| n.to_string())
            .collect();
        let taken: Vec<&str> = taken.iter().map(String::as_str).collect();
        let m = entry(&["entry_details_fkey"], &[]);
        assert!(renamed_names(&m, Renamed::Table(&long), &taken).is_empty());
        assert_eq!(
            renamed_names(&m, Renamed::Table(&long), &taken[..8]),
            pairs(&[("entry_details_fkey", taken[8])])
        );
    }

    #[test]
    fn long_foreign_key_names_are_cut_too() {
        let t = QualifiedName::parse(&"t".repeat(40)).unwrap();
        let fk = fk_name(&t, &[Ident::new(&"c".repeat(30)).unwrap()]);
        assert_eq!(fk.as_str().len(), 63);
        assert_eq!(fk, fk_name(&t, &[Ident::new(&"c".repeat(30)).unwrap()]));
    }
}
