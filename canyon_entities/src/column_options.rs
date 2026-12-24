//! Canyon's field attributes: `#[primary_key]`, `#[foreign_key(...)]` and `#[canyon_column(...)]`.

use crate::field_annotation::EntityFieldAnnotation;
use proc_macro2::Span;
use syn::meta::ParseNestedMeta;
use syn::spanned::Spanned;
use syn::{Attribute, LitInt, Token};

const KEYS: [&str; 3] = ["length", "precision", "unique"];

#[derive(Debug, Clone)]
pub struct PrimaryKeyOption {
    pub autoincremental: bool,
    /// The path of `#[primary_key]`, for the errors about it.
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct ForeignKeyOption {
    /// The entity the key points to, as written (`League`, `crate::m::League`).
    pub entity: syn::Path,
    /// The field the key points to, as written (it may be `r#type`). The column name is
    /// `field.unraw()`.
    pub field: syn::Ident,
}

#[derive(Debug, Clone, Default)]
pub struct ColumnOptions {
    pub primary_key: Option<PrimaryKeyOption>,
    pub foreign_key: Option<ForeignKeyOption>,
    pub length: Option<(u32, Span)>,
    pub precision: Option<(u8, Span)>,
    pub unique: Option<Span>,
}

impl ColumnOptions {
    pub fn is_canyon_attr(attr: &Attribute) -> bool {
        ["canyon_column", "primary_key", "foreign_key"]
            .iter()
            .any(|name| attr.path().is_ident(name))
    }

    /// Canyon's attributes of one field. Other attributes are left alone.
    pub fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let mut out = Self::default();
        for attr in attrs {
            if attr.path().is_ident("canyon_column") {
                let has_options =
                    matches!(&attr.meta, syn::Meta::List(list) if !list.tokens.is_empty());
                if !has_options {
                    return Err(syn::Error::new_spanned(
                        attr,
                        "`canyon_column` needs options, e.g. `#[canyon_column(length = 100)]`",
                    ));
                }
                attr.parse_nested_meta(|meta| out.key(&meta))?;
            } else if is_key(attr) {
                match EntityFieldAnnotation::try_from(&attr)? {
                    EntityFieldAnnotation::PrimaryKey(autoincremental) => {
                        if out
                            .primary_key
                            .replace(PrimaryKeyOption {
                                autoincremental,
                                span: attr.path().span(),
                            })
                            .is_some()
                        {
                            return Err(syn::Error::new_spanned(
                                attr,
                                "`primary_key` is declared twice on this field",
                            ));
                        }
                    }
                    EntityFieldAnnotation::ForeignKey { entity, field } => {
                        if out
                            .foreign_key
                            .replace(ForeignKeyOption { entity, field })
                            .is_some()
                        {
                            return Err(syn::Error::new_spanned(
                                attr,
                                "`foreign_key` is declared twice on this field",
                            ));
                        }
                    }
                }
            }
        }

        if let (Some(_), Some(span)) = (&out.primary_key, out.unique) {
            return Err(syn::Error::new(
                span,
                "a primary key is already unique: remove `unique`",
            ));
        }
        Ok(out)
    }

    fn key(&mut self, meta: &ParseNestedMeta<'_>) -> syn::Result<()> {
        let path = &meta.path;
        if path.is_ident("primary_key") {
            return Err(meta.error(
                "keys aren't `canyon_column` options: use `#[primary_key]` (or `#[primary_key(autoincremental = false)]`) on the field",
            ));
        } else if path.is_ident("foreign_key") {
            return Err(meta.error(
                "keys aren't `canyon_column` options: use `#[foreign_key(references = Entity::field)]` on the field",
            ));
        } else if path.is_ident("length") {
            let lit = meta
                .value()?
                .parse::<LitInt>()
                .map_err(|e| syn::Error::new(e.span(), "`length` must be an integer"))?;
            if !lit.suffix().is_empty() {
                return Err(syn::Error::new(lit.span(), "`length` must be an integer"));
            }
            let n = lit.base10_parse::<u32>().map_err(|_| {
                syn::Error::new(lit.span(), "`length` must be an integer up to 4294967295")
            })?;
            if n == 0 {
                return Err(syn::Error::new(lit.span(), "`length` must be at least 1"));
            }
            if self.length.replace((n, lit.span())).is_some() {
                return Err(meta.error("`length` is declared twice on this field"));
            }
        } else if path.is_ident("precision") {
            let lit = meta
                .value()?
                .parse::<LitInt>()
                .map_err(|e| syn::Error::new(e.span(), "`precision` must be an integer"))?;
            if !lit.suffix().is_empty() {
                return Err(syn::Error::new(
                    lit.span(),
                    "`precision` must be an integer",
                ));
            }
            let p = lit.base10_parse::<u8>().map_err(|_| {
                syn::Error::new(
                    lit.span(),
                    "`precision` must be an integer between 0 and 255",
                )
            })?;
            if self.precision.replace((p, lit.span())).is_some() {
                return Err(meta.error("`precision` is declared twice on this field"));
            }
        } else if path.is_ident("unique") {
            if meta.input.peek(Token![=]) || meta.input.peek(syn::token::Paren) {
                return Err(meta.error("`unique` takes no value: use `unique`"));
            }
            if self.unique.replace(path.span()).is_some() {
                return Err(meta.error("`unique` is declared twice on this field"));
            }
        } else {
            let name = path
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            let hint = suggestion(&name)
                .map(|s| format!(", did you mean `{s}`?"))
                .unwrap_or_else(|| ".".to_owned());
            return Err(meta.error(format!(
                "unknown `canyon_column` option `{name}`{hint} Options: {}",
                KEYS.join(", ")
            )));
        }
        Ok(())
    }
}

fn is_key(attr: &Attribute) -> bool {
    attr.path().is_ident("primary_key") || attr.path().is_ident("foreign_key")
}

/// The closest known key, when it's one or two changes away.
fn suggestion(name: &str) -> Option<&'static str> {
    KEYS.iter()
        .copied()
        .map(|k| (k, edit_distance(name, k)))
        .filter(|(_, d)| *d <= 2)
        .min_by_key(|(_, d)| *d)
        .map(|(k, _)| k)
}

/// Levenshtein distance, counted in chars. `canyon_migrations` has its own copy, for typos
/// in flags. This crate doesn't depend on any other Canyon crate, so there's no shared
/// place for it.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (row[j + 1] + 1)
                .min(row[j] + 1)
                .min(prev + usize::from(ca != *cb));
            prev = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::ToTokens;
    use syn::{Field, parse_quote};

    fn opts(field: Field) -> syn::Result<ColumnOptions> {
        ColumnOptions::from_attrs(&field.attrs)
    }

    fn err(field: Field) -> String {
        opts(field).err().map(|e| e.to_string()).unwrap_or_default()
    }

    fn fk(o: ColumnOptions) -> (String, String) {
        let fk = o.foreign_key.unwrap();
        (
            fk.entity.to_token_stream().to_string().replace(' ', ""),
            fk.field.to_string(),
        )
    }

    #[test]
    fn edit_distance_counts_single_char_edits() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("unique", "unique"), 0);
        assert_eq!(edit_distance("uniqeu", "unique"), 2);
        assert_eq!(edit_distance("lenght", "length"), 2);
        assert_eq!(edit_distance("nam", "name"), 1);
        assert_eq!(edit_distance("", "name"), 4);
        assert_eq!(edit_distance("é", "e"), 1);
    }

    #[test]
    fn keys_and_column_options() {
        let o = opts(parse_quote!(#[primary_key] id: i32)).unwrap();
        assert!(o.primary_key.unwrap().autoincremental);

        for f in [
            parse_quote!(#[primary_key(autoincremental = false)] id: i32),
            parse_quote!(#[primary_key(autoincremental = "false")] id: i32),
        ] {
            assert!(!opts(f).unwrap().primary_key.unwrap().autoincremental);
        }

        let o = opts(parse_quote!(#[foreign_key(references = League::id)] league: i32)).unwrap();
        assert_eq!(fk(o), ("League".into(), "id".into()));

        let o = opts(parse_quote!(#[foreign_key(references = crate::m::League::id)] league: i32))
            .unwrap();
        assert_eq!(fk(o), ("crate::m::League".into(), "id".into()));

        let o = opts(parse_quote!(#[canyon_column(precision = 3)] at: NaiveDateTime)).unwrap();
        assert_eq!(o.precision.map(|p| p.0), Some(3));

        let o = opts(parse_quote!(#[canyon_column(unique)] name: String)).unwrap();
        assert!(o.unique.is_some());
    }

    #[test]
    fn a_key_with_column_options_on_one_field() {
        let o = opts(parse_quote!(
            #[primary_key(autoincremental = false)] #[canyon_column(length = 100)] id: String
        ))
        .unwrap();
        assert!(!o.primary_key.unwrap().autoincremental);
        assert_eq!(o.length.map(|l| l.0), Some(100));

        let o = opts(parse_quote!(
            #[canyon_column(unique)] #[foreign_key(references = League::code)] league: i64
        ))
        .unwrap();
        assert!(o.unique.is_some());
        assert_eq!(fk(o), ("League".into(), "code".into()));
    }

    #[test]
    fn keys_are_not_column_options() {
        for f in [
            parse_quote!(#[canyon_column(primary_key)] id: i32),
            parse_quote!(#[canyon_column(primary_key(autoincremental = false))] id: i32),
            parse_quote!(#[canyon_column(primary_key = true)] id: i32),
            parse_quote!(#[canyon_column(length = 5, primary_key)] id: String),
        ] {
            let m = err(f);
            assert!(m.contains("use `#[primary_key]`"), "{m}");
        }
        for f in [
            parse_quote!(#[canyon_column(foreign_key(references = League::id))] x: i32),
            parse_quote!(#[canyon_column(foreign_key = League::id)] x: i32),
        ] {
            let m = err(f);
            assert!(
                m.contains("use `#[foreign_key(references = Entity::field)]`"),
                "{m}"
            );
        }
    }

    #[test]
    fn errors() {
        assert!(
            err(parse_quote!(#[canyon_column(lenght = 10)] s: String))
                .contains("did you mean `length`")
        );
        assert!(err(parse_quote!(#[canyon_column(length = "10")] s: String)).contains("integer"));
        assert!(
            err(parse_quote!(#[canyon_column(length = 1, length = 2)] s: String)).contains("twice")
        );
        assert!(
            err(parse_quote!(#[primary_key] #[primary_key] id: i32))
                .contains("`primary_key` is declared twice on this field")
        );
        assert!(
            err(parse_quote!(#[foreign_key(references = A::id)] #[foreign_key(references = B::id)] x: i32))
                .contains("`foreign_key` is declared twice on this field")
        );
        assert!(
            err(parse_quote!(#[foreign_key(table = "t")] x: i32))
                .contains("Unknown annotation argument `table`")
        );
        assert!(
            err(parse_quote!(#[foreign_key(references = "League::id")] x: i32))
                .contains("Expected a typed foreign-key reference")
        );
        assert!(
            err(parse_quote!(#[canyon_column(precision = 9000)] x: NaiveTime))
                .contains("0 and 255")
        );
    }

    #[test]
    fn unknown_key_message() {
        let m = err(parse_quote!(#[canyon_column(foo)] x: i32));
        assert!(
            m.contains("option `foo`. Options: length, precision, unique"),
            "{m}"
        );
        assert!(
            err(parse_quote!(#[canyon_column(uniqe)] x: i32)).contains("did you mean `unique`")
        );
    }

    #[test]
    fn unique_takes_no_value() {
        assert!(
            err(parse_quote!(#[canyon_column(unique = true)] id: i32))
                .contains("`unique` takes no value")
        );
        assert!(
            err(parse_quote!(#[canyon_column(unique(x))] id: i32))
                .contains("`unique` takes no value")
        );
    }

    #[test]
    fn unique_conflicts() {
        assert!(
            err(parse_quote!(#[canyon_column(unique, unique)] x: i32))
                .contains("`unique` is declared twice on this field")
        );
        assert!(
            err(parse_quote!(#[canyon_column(unique)] #[primary_key] x: i32))
                .contains("a primary key is already unique: remove `unique`")
        );
        assert!(
            err(parse_quote!(#[primary_key] #[canyon_column(unique)] x: i32))
                .contains("a primary key is already unique: remove `unique`")
        );
    }

    #[test]
    fn edge_cases() {
        assert!(err(parse_quote!(#[canyon_column(length = 0)] s: String)).contains("at least 1"));
        assert!(
            err(parse_quote!(#[canyon_column(length = 10u8)] s: String))
                .contains("must be an integer")
        );
        assert!(
            err(parse_quote!(#[canyon_column(precision = 3i32)] s: String))
                .contains("must be an integer")
        );
        assert_eq!(
            opts(parse_quote!(#[canyon_column(precision = 0)] s: String))
                .unwrap()
                .precision
                .map(|p| p.0),
            Some(0)
        );

        let bare = err(parse_quote!(#[canyon_column] id: i32));
        assert!(bare.contains("`canyon_column` needs options"), "{bare}");
        let empty = err(parse_quote!(#[canyon_column()] id: i32));
        assert!(empty.contains("`canyon_column` needs options"), "{empty}");

        let o =
            opts(parse_quote!(#[canyon_column(unique)] #[canyon_column(length = 5)] id: String))
                .unwrap();
        assert!(o.unique.is_some() && o.length.is_some());
        assert!(
            err(parse_quote!(#[canyon_column(length = 1)] #[canyon_column(length = 2)] s: String))
                .contains("declared twice")
        );
        assert!(
            err(parse_quote!(#[canyon_column(r#type)] x: i32))
                .contains("unknown `canyon_column` option")
        );

        let o = opts(parse_quote!(#[foreign_key(references = League::r#type)] x: i32)).unwrap();
        let field = o.foreign_key.unwrap().field;
        assert_eq!(field.to_string(), "r#type");
        assert_eq!(syn::ext::IdentExt::unraw(&field).to_string(), "type");
    }

    #[test]
    fn other_attributes_are_ignored() {
        let o = opts(parse_quote!(#[doc = "x"] #[serde(rename = "y")] x: i32)).unwrap();
        assert!(o.primary_key.is_none() && o.foreign_key.is_none());
    }
}
