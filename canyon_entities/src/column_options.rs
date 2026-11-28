//! Canyon's field attributes: `#[canyon_column(...)]`, plus the old `#[primary_key]` / `#[foreign_key]`.

use crate::field_annotation::{EntityFieldAnnotation, parse_foreign_key_reference};
use proc_macro2::Span;
use syn::meta::ParseNestedMeta;
use syn::parse::Parser;
use syn::spanned::Spanned;
use syn::{Attribute, Expr, LitBool, LitInt, Token};

const KEYS: [&str; 5] = [
    "primary_key",
    "foreign_key",
    "length",
    "precision",
    "unique",
];

#[derive(Debug, Clone)]
pub struct PrimaryKeyOption {
    pub autoincremental: bool,
}

#[derive(Debug, Clone)]
pub struct ForeignKeyOption {
    /// The referenced entity, as written (`League`, `crate::m::League`).
    pub entity: syn::Path,
    /// The referenced field as written (it may be `r#type`); the column name is `field.unraw()`.
    pub field: syn::Ident,
}

#[derive(Debug, Clone, Default)]
pub struct ColumnOptions {
    pub primary_key: Option<PrimaryKeyOption>,
    pub foreign_key: Option<ForeignKeyOption>,
    pub length: Option<(u32, Span)>,
    pub precision: Option<(u8, Span)>,
    pub unique: Option<Span>,
    /// Each old-form attribute, for the deprecation warning.
    pub legacy: Vec<LegacyAttribute>,
}

/// An old `#[primary_key]` / `#[foreign_key]` attribute and what replaces it.
#[derive(Debug, Clone)]
pub struct LegacyAttribute {
    pub span: Span,
    /// `#[primary_key]` or `#[foreign_key]`.
    pub old: &'static str,
    pub new: &'static str,
}

impl ColumnOptions {
    pub fn is_canyon_attr(attr: &Attribute) -> bool {
        ["canyon_column", "primary_key", "foreign_key"]
            .iter()
            .any(|name| attr.path().is_ident(name))
    }

    /// Canyon's attributes of one field; other attributes are left alone.
    pub fn from_attrs(attrs: &[Attribute]) -> syn::Result<Self> {
        let new_form = attrs.iter().find(|a| a.path().is_ident("canyon_column"));
        let legacy = attrs.iter().find(|a| is_legacy(a));
        if let (Some(attr), Some(_)) = (new_form, legacy) {
            return Err(syn::Error::new_spanned(
                attr,
                "this field uses both `#[canyon_column(...)]` and the old `#[primary_key]` / `#[foreign_key]`: keep only `#[canyon_column(...)]`",
            ));
        }

        let mut out = Self::default();
        for attr in attrs {
            if attr.path().is_ident("canyon_column") {
                let has_options =
                    matches!(&attr.meta, syn::Meta::List(list) if !list.tokens.is_empty());
                if !has_options {
                    return Err(syn::Error::new_spanned(
                        attr,
                        "`canyon_column` needs options, e.g. `#[canyon_column(primary_key)]`",
                    ));
                }
                attr.parse_nested_meta(|meta| out.key(&meta))?;
            } else if is_legacy(attr) {
                // the legacy attribute parser, unchanged: same accepted shapes, same messages
                match EntityFieldAnnotation::try_from(&attr)? {
                    EntityFieldAnnotation::PrimaryKey(autoincremental) => {
                        if out
                            .primary_key
                            .replace(PrimaryKeyOption { autoincremental })
                            .is_some()
                        {
                            return Err(syn::Error::new_spanned(
                                attr,
                                "`primary_key` is declared twice on this field",
                            ));
                        }
                        out.legacy.push(LegacyAttribute {
                            span: attr.path().span(),
                            old: "#[primary_key]",
                            new: if autoincremental {
                                "#[canyon_column(primary_key)]"
                            } else {
                                "#[canyon_column(primary_key(autoincremental = false))]"
                            },
                        });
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
                        out.legacy.push(LegacyAttribute {
                            span: attr.path().span(),
                            old: "#[foreign_key]",
                            new: "#[canyon_column(foreign_key(references = …))]",
                        });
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
            reject_value(
                meta,
                "primary_key",
                "use `primary_key` or `primary_key(autoincremental = false)`",
            )?;
            let mut pk = PrimaryKeyOption {
                autoincremental: true,
            };
            let mut seen = false;
            if meta.input.peek(syn::token::Paren) {
                parenthesized_options(meta, |inner| {
                    if inner.path.is_ident("autoincremental") {
                        if std::mem::replace(&mut seen, true) {
                            return Err(inner.error("`autoincremental` is declared twice"));
                        }
                        pk.autoincremental = inner.value()?.parse::<LitBool>()?.value;
                        Ok(())
                    } else {
                        Err(inner.error("expected `autoincremental = true|false`"))
                    }
                })?;
            }
            if self.primary_key.replace(pk).is_some() {
                return Err(meta.error("`primary_key` is declared twice on this field"));
            }
        } else if path.is_ident("foreign_key") {
            reject_value(
                meta,
                "foreign_key",
                "use `foreign_key(references = Entity::field)`",
            )?;
            let mut reference = None;
            if meta.input.peek(syn::token::Paren) {
                parenthesized_options(meta, |inner| {
                    if !inner.path.is_ident("references") {
                        return Err(inner.error("expected `references = Entity::field`"));
                    }
                    let value: Expr = inner.value()?.parse()?;
                    if reference
                        .replace(parse_foreign_key_reference(&value)?)
                        .is_some()
                    {
                        return Err(inner.error("`references` is declared twice"));
                    }
                    Ok(())
                })?;
            }
            let (entity, field) = reference
                .ok_or_else(|| meta.error("`foreign_key` needs `references = Entity::field`"))?;
            if self
                .foreign_key
                .replace(ForeignKeyOption { entity, field })
                .is_some()
            {
                return Err(meta.error("`foreign_key` is declared twice on this field"));
            }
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

fn is_legacy(attr: &Attribute) -> bool {
    attr.path().is_ident("primary_key") || attr.path().is_ident("foreign_key")
}

/// The `(...)` after a key; syn's own `parse_nested_meta` rejects empty parentheses.
fn parenthesized_options(
    meta: &ParseNestedMeta<'_>,
    logic: impl FnMut(ParseNestedMeta<'_>) -> syn::Result<()>,
) -> syn::Result<()> {
    let content;
    syn::parenthesized!(content in meta.input);
    if content.is_empty() {
        return Ok(());
    }
    syn::meta::parser(logic).parse2(content.parse()?)
}

/// `primary_key = true` would leave `= true` unparsed and syn would report a generic error.
fn reject_value(meta: &ParseNestedMeta<'_>, key: &str, instead: &str) -> syn::Result<()> {
    if meta.input.peek(Token![=]) {
        return Err(meta.error(format!("`{key}` takes no value: {instead}")));
    }
    Ok(())
}

/// The closest known key, when it's one or two edits away.
fn suggestion(name: &str) -> Option<&'static str> {
    KEYS.iter()
        .copied()
        .map(|k| (k, edit_distance(name, k)))
        .filter(|(_, d)| *d <= 2)
        .min_by_key(|(_, d)| *d)
        .map(|(k, _)| k)
}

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
    fn new_form() {
        // A text key needs `primary_key(autoincremental = false)` once migrations validate it
        let o = opts(parse_quote!(#[canyon_column(primary_key, length = 100)] id: String)).unwrap();
        assert!(o.primary_key.as_ref().unwrap().autoincremental);
        assert_eq!(o.length.map(|l| l.0), Some(100));
        assert!(o.legacy.is_empty());

        let o = opts(parse_quote!(#[canyon_column(primary_key(autoincremental = false))] id: i32))
            .unwrap();
        assert!(!o.primary_key.unwrap().autoincremental);

        let o =
            opts(parse_quote!(#[canyon_column(foreign_key(references = League::id))] league: i32))
                .unwrap();
        assert_eq!(fk(o), ("League".into(), "id".into()));

        let o = opts(
            parse_quote!(#[canyon_column(foreign_key(references = crate::m::League::id))] league: i32),
        )
        .unwrap();
        assert_eq!(fk(o), ("crate::m::League".into(), "id".into()));

        let o = opts(parse_quote!(#[canyon_column(precision = 3)] at: NaiveDateTime)).unwrap();
        assert_eq!(o.precision.map(|p| p.0), Some(3));

        let o = opts(parse_quote!(#[canyon_column(unique)] name: String)).unwrap();
        assert!(o.unique.is_some());
    }

    #[test]
    fn legacy_form_still_works_and_is_flagged() {
        let o = opts(parse_quote!(#[primary_key] id: i32)).unwrap();
        assert!(o.primary_key.unwrap().autoincremental);
        assert_eq!(o.legacy.len(), 1);
        assert_eq!(o.legacy[0].new, "#[canyon_column(primary_key)]");
        let o = opts(parse_quote!(#[primary_key(autoincremental = "false")] id: i32)).unwrap();
        assert_eq!(
            o.legacy[0].new,
            "#[canyon_column(primary_key(autoincremental = false))]"
        );
        assert!(!o.primary_key.unwrap().autoincremental);
        let o = opts(parse_quote!(#[foreign_key(references = League::id)] league: i32)).unwrap();
        assert_eq!(o.legacy[0].old, "#[foreign_key]");
        assert_eq!(
            o.legacy[0].new,
            "#[canyon_column(foreign_key(references = …))]"
        );
        assert_eq!(fk(o), ("League".into(), "id".into()));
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
            err(parse_quote!(#[primary_key] #[canyon_column(primary_key)] id: i32))
                .contains("both")
        );
        assert!(
            err(parse_quote!(#[canyon_column(foreign_key(table = "t"))] x: i32))
                .contains("expected `references")
        );
        assert!(
            err(parse_quote!(#[canyon_column(foreign_key())] x: i32)).contains("needs `references")
        );
        assert!(
            err(parse_quote!(#[canyon_column(foreign_key(references = "League::id"))] x: i32))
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
        assert!(m.contains("option `foo`. Options:"), "{m}");
        assert!(
            err(parse_quote!(#[canyon_column(uniqe)] x: i32)).contains("did you mean `unique`")
        );
    }

    #[test]
    fn flags_take_no_value() {
        for f in [
            parse_quote!(#[canyon_column(primary_key = true)] id: i32),
            parse_quote!(#[canyon_column(foreign_key = League::id)] id: i32),
            parse_quote!(#[canyon_column(unique = true)] id: i32),
        ] {
            assert!(err(f).contains("takes no value"));
        }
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
            err(parse_quote!(#[canyon_column(unique, primary_key)] x: i32))
                .contains("a primary key is already unique: remove `unique`")
        );
        assert!(
            err(parse_quote!(#[canyon_column(primary_key, unique)] x: i32))
                .contains("a primary key is already unique: remove `unique`")
        );
        assert!(
            err(parse_quote!(#[canyon_column(unique)] #[canyon_column(primary_key)] x: i32))
                .contains("a primary key is already unique")
        );
    }

    #[test]
    fn edge_cases() {
        assert!(err(parse_quote!(#[canyon_column(primary_key(autoincremental = true, autoincremental = false))] id: i32))
            .contains("`autoincremental` is declared twice"));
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

        let o = opts(parse_quote!(#[canyon_column(primary_key())] id: i32)).unwrap();
        assert!(o.primary_key.unwrap().autoincremental);

        let bare = err(parse_quote!(#[canyon_column] id: i32));
        assert!(bare.contains("`canyon_column` needs options"), "{bare}");
        let empty = err(parse_quote!(#[canyon_column()] id: i32));
        assert!(empty.contains("`canyon_column` needs options"), "{empty}");

        let o = opts(
            parse_quote!(#[canyon_column(primary_key)] #[canyon_column(length = 5)] id: String),
        )
        .unwrap();
        assert!(o.primary_key.is_some() && o.length.is_some());
        assert!(
            err(parse_quote!(#[canyon_column(length = 1)] #[canyon_column(length = 2)] s: String))
                .contains("declared twice")
        );
        assert!(err(parse_quote!(#[canyon_column(foreign_key(references = A::id, references = B::id))] x: i32))
            .contains("twice"));
        assert!(
            err(parse_quote!(#[canyon_column(r#type)] x: i32))
                .contains("unknown `canyon_column` option")
        );

        let o =
            opts(parse_quote!(#[canyon_column(foreign_key(references = League::r#type))] x: i32))
                .unwrap();
        let field = o.foreign_key.unwrap().field;
        assert_eq!(field.to_string(), "r#type");
        assert_eq!(syn::ext::IdentExt::unraw(&field).to_string(), "type");
    }

    #[test]
    fn other_attributes_are_ignored() {
        let o = opts(parse_quote!(#[doc = "x"] #[serde(rename = "y")] x: i32)).unwrap();
        assert!(o.primary_key.is_none() && o.legacy.is_empty());
    }
}
