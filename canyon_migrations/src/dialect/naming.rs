//! Names of the constraints Canyon creates: the same on every backend.

use crate::model::{Ident, MAX_IDENT_LEN, QualifiedName};

pub fn pk_name(table: &QualifiedName) -> Ident {
    fit(format!("{}_pkey", table.name))
}

pub fn fk_name(table: &QualifiedName, columns: &[Ident]) -> Ident {
    fk_try(table, columns, 1)
}

/// `<table>_<columns>_ukey`. Canyon owns every UNIQUE whose name ends in `_ukey`.
pub fn uq_name(table: &QualifiedName, columns: &[Ident]) -> Ident {
    uq_try(table, columns, 1)
}

/// How many names Canyon tries for a new key: its name, then the same with `_2` up to
/// `_9` before the suffix (`player_league_2_fkey`) while the ones before are taken.
pub const NAME_TRIES: u8 = 9;

/// The names Canyon tries for a new foreign key, in order: [`fk_name`] first.
pub fn fk_names(table: &QualifiedName, columns: &[Ident]) -> Vec<Ident> {
    (1..=NAME_TRIES)
        .map(|n| fk_try(table, columns, n))
        .collect()
}

/// The names Canyon tries for a new UNIQUE, in order: [`uq_name`] first.
pub fn uq_names(table: &QualifiedName, columns: &[Ident]) -> Vec<Ident> {
    (1..=NAME_TRIES)
        .map(|n| uq_try(table, columns, n))
        .collect()
}

/// `<table>_<columns>`, then `_<n>` from the second try on.
fn stem(table: &QualifiedName, columns: &[Ident], n: u8) -> String {
    let cols: Vec<&str> = columns.iter().map(Ident::as_str).collect();
    match n {
        1 => format!("{}_{}", table.name, cols.join("_")),
        n => format!("{}_{}_{n}", table.name, cols.join("_")),
    }
}

fn fk_try(table: &QualifiedName, columns: &[Ident], n: u8) -> Ident {
    fit(format!("{}_fkey", stem(table, columns, n)))
}

fn uq_try(table: &QualifiedName, columns: &[Ident], n: u8) -> Ident {
    fit_keeping(stem(table, columns, n), UNIQUE_SUFFIX)
}

/// The suffix of the UNIQUE constraints Canyon names: no backend gives it by default.
const UNIQUE_SUFFIX: &str = "_ukey";

/// A UNIQUE constraint Canyon made (and may drop): its name ends in `_ukey`. One named
/// like its only column is hand-made whatever the suffix: MySQL names an unnamed UNIQUE
/// after its column.
pub fn is_canyon_unique(name: &Ident, columns: &[Ident]) -> bool {
    name.as_str().ends_with(UNIQUE_SUFFIX) && !matches!(columns, [only] if only == name)
}

// Over 63 bytes: keep 54, then `_` and 8 hex of the full name's hash
fn fit(name: String) -> Ident {
    fit_keeping(name, "")
}

/// `fit` for `base` + `suffix`, cutting `base` only: the suffix always stays.
fn fit_keeping(base: String, suffix: &str) -> Ident {
    let name = format!("{base}{suffix}");
    if name.len() <= MAX_IDENT_LEN {
        return Ident::from_catalog(&name);
    }
    let hash = fnv1a32(&name);
    // Catalog names may be non-ASCII: cut on a char boundary
    let mut cut = MAX_IDENT_LEN - 9 - suffix.len();
    while !base.is_char_boundary(cut) {
        cut -= 1;
    }
    Ident::from_catalog(&format!("{}_{hash:08x}{suffix}", &base[..cut]))
}

/// FNV-1a 32: stable across Rust versions, unlike the std hashers.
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
        assert_eq!(fks.len(), usize::from(NAME_TRIES));
        assert_eq!(fks[0], fk_name(&t, &league));
        assert_eq!(fks[1].as_str(), "player_league_2_fkey");
        assert_eq!(fks[8].as_str(), "player_league_9_fkey");
        let uqs = uq_names(&t, &league);
        assert_eq!(uqs[0], uq_name(&t, &league));
        assert_eq!(uqs[1].as_str(), "player_league_2_ukey");
        assert!(is_canyon_unique(&uqs[1], &league));
        // Cut ones stay apart, the suffix kept
        let long = QualifiedName::parse(&"t".repeat(60)).unwrap();
        let cut = uq_names(&long, &league);
        assert!(
            cut.iter()
                .all(|n| n.as_str().len() == 63 && n.as_str().ends_with("_ukey"))
        );
        let mut unique = cut.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), cut.len());
        let cut = fk_names(&long, &league);
        let mut unique = cut.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), cut.len());
    }

    #[test]
    fn long_foreign_key_names_are_cut_too() {
        let t = QualifiedName::parse(&"t".repeat(40)).unwrap();
        let fk = fk_name(&t, &[Ident::new(&"c".repeat(30)).unwrap()]);
        assert_eq!(fk.as_str().len(), 63);
        assert_eq!(fk, fk_name(&t, &[Ident::new(&"c".repeat(30)).unwrap()]));
    }
}
