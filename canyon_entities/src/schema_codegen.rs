//! What `#[canyon_entity]` generates with the `migrations` feature: the entity's desired
//! table (`EntitySchema`), its registration, and the checks the compiler can run.

use crate::entity::CanyonEntity;
use crate::entity_fields::EntityField;
use proc_macro2::{Literal, Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, Meta, Token};

/// The longest name Canyon creates (PostgreSQL's limit, the smallest of the backends).
pub const MAX_IDENT_LEN: usize = 63;

/// The rule of the migrations' `Ident::new`: `[A-Za-z_][A-Za-z0-9_]*`, at most 63 bytes.
pub fn is_valid_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let valid_start = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    valid_start
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= MAX_IDENT_LEN
}

/// Same text as the migrations' `ModelError::InvalidIdent`.
fn invalid_ident(name: &str, span: Span) -> TokenStream {
    error(
        span,
        &format!(
            "`{name}` is not a valid name: use letters, digits and `_`, start with a letter or `_`, at most {MAX_IDENT_LEN} characters"
        ),
    )
}

fn error(span: Span, message: &str) -> TokenStream {
    syn::Error::new(span, message).to_compile_error()
}

/// One backend's limits: the values of its `DdlDialect` consts.
#[derive(Debug, Clone, Copy)]
struct Backend {
    name: &'static str,
    text_key_needs_length: bool,
    key_length: Option<u32>,
    length: u32,
    precision: u8,
}

const POSTGRES: Backend = Backend {
    name: "PostgreSQL",
    text_key_needs_length: false,
    key_length: None,
    length: 10_485_760,
    precision: 6,
};
const MSSQL: Backend = Backend {
    name: "SQL Server",
    text_key_needs_length: true,
    key_length: Some(450),
    length: 4000,
    precision: 7,
};
const MYSQL: Backend = Backend {
    name: "MySQL",
    text_key_needs_length: true,
    key_length: Some(768),
    length: 16_383,
    precision: 6,
};

/// The limits every enabled backend accepts: the smallest of each.
#[derive(Debug, Clone)]
pub struct BackendLimits {
    pub text_key_needs_length: bool,
    pub key_length: Option<u32>,
    pub length: u32,
    pub precision: u8,
    /// The enabled backends, for the messages.
    pub backends: Vec<&'static str>,
    enabled: Vec<Backend>,
}

impl BackendLimits {
    pub fn from_enabled(postgres: bool, mssql: bool, mysql: bool) -> BackendLimits {
        let enabled: Vec<Backend> = [(postgres, POSTGRES), (mssql, MSSQL), (mysql, MYSQL)]
            .into_iter()
            .filter_map(|(on, b)| on.then_some(b))
            .collect();
        BackendLimits {
            text_key_needs_length: enabled.iter().any(|b| b.text_key_needs_length),
            key_length: enabled.iter().filter_map(|b| b.key_length).min(),
            length: enabled.iter().map(|b| b.length).min().unwrap_or(u32::MAX),
            precision: enabled.iter().map(|b| b.precision).min().unwrap_or(u8::MAX),
            backends: enabled.iter().map(|b| b.name).collect(),
            enabled,
        }
    }

    /// The backends that need a `length` on a text key.
    pub fn text_key_backends(&self) -> String {
        self.names(|b| b.text_key_needs_length)
    }

    /// The backends whose key length limit is the smallest.
    pub fn key_length_backends(&self) -> String {
        self.names(|b| b.key_length.is_some() && b.key_length == self.key_length)
    }

    pub fn length_backends(&self) -> String {
        self.names(|b| b.length == self.length)
    }

    pub fn precision_backends(&self) -> String {
        self.names(|b| b.precision == self.precision)
    }

    /// "A", "A and B", "A, B and C".
    fn names(&self, pick: impl Fn(&Backend) -> bool) -> String {
        let names: Vec<&str> = self
            .enabled
            .iter()
            .filter(|b| pick(b))
            .map(|b| b.name)
            .collect();
        match names.split_last() {
            None => String::new(),
            Some((last, [])) => (*last).to_owned(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        }
    }
}

/// `impl EntitySchema`, the `inventory` registration and the compile-time checks of one
/// entity. `table` and `schema` come with the span of where they were written.
pub fn schema_tokens(
    entity: &CanyonEntity,
    table: (&str, Span),
    schema: Option<(&str, Span)>,
    limits: &BackendLimits,
) -> TokenStream {
    let struct_name = &entity.struct_name;
    let entity_name = struct_name.to_string();
    let (table, table_span) = table;
    let mut checks = Vec::new();

    if !is_valid_ident(table) {
        checks.push(invalid_ident(table, table_span));
    }
    let schema_call = schema.map(|(s, span)| {
        if !is_valid_ident(s) {
            checks.push(invalid_ident(s, span));
        }
        quote! { .schema(#s) }
    });
    let qualified = match schema {
        Some((s, _)) => format!("{s}.{table}"),
        None => table.to_owned(),
    };

    let keys: Vec<&EntityField> = entity
        .fields
        .iter()
        .filter(|f| f.options.primary_key.is_some())
        .collect();
    let composite = keys.len() > 1;
    if composite
        && let Some(auto) = keys.iter().find(|f| {
            f.options
                .primary_key
                .as_ref()
                .is_some_and(|pk| pk.autoincremental)
        })
    {
        checks.push(error(
            auto.name.span(),
            "a composite primary key can't be autoincremental: use `primary_key(autoincremental = false)` on each of its fields",
        ));
    }

    let columns: Vec<TokenStream> = entity
        .fields
        .iter()
        .map(|field| column_tokens(field, struct_name, composite, limits, &mut checks))
        .collect();

    quote! {
        impl ::canyon_sql::migrations::EntitySchema for #struct_name {
            const TABLE: &'static str = #qualified;
            const PATH: &'static str = ::core::concat!(::core::module_path!(), "::", #entity_name);
            fn table() -> ::core::result::Result<::canyon_sql::migrations::TableDef, ::canyon_sql::migrations::ModelError> {
                ::canyon_sql::migrations::TableDef::builder(#entity_name, #table)
                    #schema_call
                    #(#columns)*
                    .build()
            }
        }
        ::canyon_sql::migrations::inventory::submit! {
            ::canyon_sql::migrations::EntityRegistration::of::<#struct_name>()
        }
        #(#checks)*
    }
}

/// The builder calls of one field; its checks go to `checks`.
fn column_tokens(
    field: &EntityField,
    struct_name: &syn::Ident,
    composite_key: bool,
    limits: &BackendLimits,
    checks: &mut Vec<TokenStream>,
) -> TokenStream {
    let options = &field.options;
    let column = field.name.unraw().to_string();
    if !is_valid_ident(&column) {
        checks.push(invalid_ident(&column, field.name.span()));
    }

    let ty = &field.field_type;
    let ty_span = ty.span();
    let column_type = quote_spanned!(ty_span=> <#ty as ::canyon_sql::core::ColumnType>);
    let nullable = quote! { #column_type::NULLABLE };
    let mut sql = quote! { #column_type::SQL };

    if let Some((n, span)) = options.length {
        let n_lit = spanned_literal(Literal::u32_unsuffixed(n), span);
        let with_length = quote_spanned!(span=> .with_length(#n_lit));
        checks.push(quote_spanned!(span=> const _: ::canyon_sql::core::SqlType = #column_type::SQL #with_length;));
        sql = quote! { #sql #with_length };
        if n > limits.length {
            checks.push(error(
                span,
                &format!(
                    "`length` is limited to {} on {}; use String without length",
                    limits.length,
                    limits.length_backends()
                ),
            ));
        }
    }
    if let Some((p, span)) = options.precision {
        let p_lit = spanned_literal(Literal::u8_unsuffixed(p), span);
        let with_precision = quote_spanned!(span=> .with_precision(#p_lit));
        checks.push(quote_spanned!(span=> const _: ::canyon_sql::core::SqlType = #column_type::SQL #with_precision;));
        sql = quote! { #sql #with_precision };
        if p > limits.precision {
            checks.push(error(
                span,
                &format!(
                    "`precision` is limited to {} on {}",
                    limits.precision,
                    limits.precision_backends()
                ),
            ));
        }
    }

    let mut out = quote! { .column(#column, #sql, #nullable) };
    if options.unique.is_some() {
        out.extend(quote! { .unique() });
        // SQL Server takes one NULL in a UNIQUE column, PG and MySQL many
        checks.push(quote_spanned! {ty_span=>
            const _: () = ::core::assert!(!#column_type::NULLABLE, "`unique` can't be on an `Option` field yet");
        });
    }

    let is_key =
        options.primary_key.is_some() || options.foreign_key.is_some() || options.unique.is_some();
    if is_key {
        match options.length {
            None if limits.text_key_needs_length => {
                let message = format!(
                    "a text key needs #[canyon_column(length = n)] on {}",
                    limits.text_key_backends()
                );
                checks.push(quote_spanned! {ty_span=>
                    const _: () = ::core::assert!(
                        !::core::matches!(#column_type::SQL, ::canyon_sql::core::SqlType::Text { max_len: ::core::option::Option::None }),
                        #message
                    );
                });
            }
            Some((n, span)) if limits.key_length.is_some_and(|k| n > k) => {
                checks.push(error(
                    span,
                    &format!(
                        "text keys are limited to {} characters on {}",
                        limits.key_length.unwrap_or_default(),
                        limits.key_length_backends()
                    ),
                ));
            }
            _ => {}
        }
    }

    if let Some(pk) = &options.primary_key {
        let identity = pk.autoincremental && !composite_key;
        let generated = if identity {
            quote! { ::core::option::Option::Some(::canyon_sql::migrations::Generated::Identity) }
        } else {
            quote! { ::core::option::Option::None }
        };
        out.extend(quote! { .primary_key(#generated) });
        if identity {
            checks.push(quote_spanned! {ty_span=>
                const _: () = ::core::assert!(
                    #column_type::SQL.is_integer(),
                    "`primary_key` with autoincrement needs an integer field; use `primary_key(autoincremental = false)`"
                );
            });
        }
        checks.push(quote_spanned! {ty_span=>
            const _: () = ::core::assert!(!#column_type::NULLABLE, "a primary key can't be `Option`");
        });
    }

    if let Some(fk) = &options.foreign_key {
        let target = self_to_struct(&fk.entity, struct_name);
        let target_field = &fk.field;
        let target_column = target_field.unraw().to_string();
        if !is_valid_ident(&target_column) {
            checks.push(invalid_ident(&target_column, target_field.span()));
        }
        let target_table = quote_spanned!(fk.entity.span()=> <#target as ::canyon_sql::migrations::EntitySchema>::TABLE);
        out.extend(quote! { .foreign_key(#target_table, #target_column) });
        checks.push(quote_spanned! {target_field.span()=>
            const _: fn(&#target) = |e| { let _ = &e.#target_field; };
        });
    }
    out
}

fn spanned_literal(mut literal: Literal, span: Span) -> Literal {
    literal.set_span(span);
    literal
}

/// `Self::id` means the entity itself; the checks live outside its `impl`, where `Self`
/// isn't defined.
fn self_to_struct(path: &syn::Path, struct_name: &syn::Ident) -> syn::Path {
    let mut path = path.clone();
    if path.leading_colon.is_none()
        && let Some(first) = path.segments.first_mut()
        && first.ident == "Self"
    {
        first.ident = syn::Ident::new(&struct_name.to_string(), first.ident.span());
    }
    path
}

/// A deprecation warning at each old `#[primary_key]` / `#[foreign_key]` (a proc macro
/// can't warn on stable: the use of a deprecated const does). The struct's own
/// `#[allow(..)]` attributes apply to them too, and `deprecated` moves from the struct's
/// `#[expect(..)]` to them: the warnings are where the expectation is fulfilled.
pub fn legacy_warnings(entity: &mut CanyonEntity) -> TokenStream {
    let count = entity
        .fields
        .iter()
        .map(|f| f.options.legacy.len())
        .sum::<usize>();
    if count == 0 {
        return TokenStream::new();
    }
    let mut lint_attrs: Vec<Attribute> = entity
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("allow"))
        .cloned()
        .collect();
    lint_attrs.extend(take_expect_deprecated(&mut entity.attrs));
    entity
        .fields
        .iter()
        .flat_map(|f| &f.options.legacy)
        .map(|legacy| {
            let note = format!("use {}; {} is removed in 0.8.0", legacy.new, legacy.old);
            let use_it = quote_spanned!(legacy.span=> let () = canyon_legacy_attribute;);
            quote! {
                #(#lint_attrs)*
                const _: () = {
                    #[deprecated(note = #note)]
                    #[allow(non_upper_case_globals)]
                    const canyon_legacy_attribute: () = ();
                    #use_it
                };
            }
        })
        .collect()
}

/// Removes `deprecated` from the `#[expect(..)]` attributes in `attrs` and returns an
/// `#[expect(deprecated)]` (with the first `reason`) when there was one. An attribute
/// left with no lint is dropped.
fn take_expect_deprecated(attrs: &mut Vec<Attribute>) -> Option<Attribute> {
    let mut found = false;
    let mut reason = None;
    let mut kept = Vec::with_capacity(attrs.len());
    for attr in attrs.drain(..) {
        if !attr.path().is_ident("expect") {
            kept.push(attr);
            continue;
        }
        let Ok(items) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        else {
            kept.push(attr);
            continue;
        };
        let (deprecated, rest): (Vec<Meta>, Vec<Meta>) = items
            .into_iter()
            .partition(|m| m.path().is_ident("deprecated"));
        if deprecated.is_empty() {
            kept.push(attr);
            continue;
        }
        found = true;
        let (reasons, lints): (Vec<Meta>, Vec<Meta>) =
            rest.into_iter().partition(|m| m.path().is_ident("reason"));
        if reason.is_none() {
            reason = reasons.first().cloned();
        }
        if !lints.is_empty() {
            let span = attr.span();
            kept.push(syn::parse_quote_spanned!(span=> #[expect(#(#lints,)* #(#reasons),*)]));
        }
    }
    *attrs = kept;
    found.then(|| match reason {
        Some(reason) => syn::parse_quote!(#[expect(deprecated, #reason)]),
        None => syn::parse_quote!(#[expect(deprecated)]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    fn entity(item: syn::ItemStruct) -> CanyonEntity {
        syn::parse2(quote::quote!(#item)).unwrap()
    }

    /// Whitespace-free, so the expected text can be written readably.
    fn squash(tokens: impl ToString) -> String {
        tokens
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    fn render(item: syn::ItemStruct, table: &str, schema: Option<&str>) -> String {
        let limits = BackendLimits::from_enabled(true, false, false);
        squash(schema_tokens(
            &entity(item),
            (table, Span::call_site()),
            schema.map(|s| (s, Span::call_site())),
            &limits,
        ))
    }

    #[test]
    fn valid_idents() {
        for ok in ["a", "_x", "player", "Player2", "a_b_c", &"x".repeat(63)] {
            assert!(is_valid_ident(ok), "{ok}");
        }
    }

    #[test]
    fn invalid_idents() {
        for bad in [
            "",
            "1abc",
            "a-b",
            "a b",
            "a\"b",
            "a]b",
            "a`b",
            "ñ",
            &"x".repeat(64),
        ] {
            assert!(!is_valid_ident(bad), "{bad}");
        }
    }

    #[test]
    fn limits_postgres_only() {
        let l = BackendLimits::from_enabled(true, false, false);
        assert_eq!(l.length, 10_485_760);
        assert_eq!(l.precision, 6);
        assert!(!l.text_key_needs_length);
        assert_eq!(l.key_length, None);
        assert_eq!(l.backends, ["PostgreSQL"]);
    }

    #[test]
    fn limits_mssql_only() {
        let l = BackendLimits::from_enabled(false, true, false);
        assert_eq!(l.length, 4000);
        assert_eq!(l.precision, 7);
        assert!(l.text_key_needs_length);
        assert_eq!(l.key_length, Some(450));
        assert_eq!(l.backends, ["SQL Server"]);
    }

    #[test]
    fn limits_all_three_take_the_smallest() {
        let l = BackendLimits::from_enabled(true, true, true);
        assert_eq!(l.length, 4000);
        assert_eq!(l.precision, 6);
        assert!(l.text_key_needs_length);
        assert_eq!(l.key_length, Some(450));
        assert_eq!(l.backends, ["PostgreSQL", "SQL Server", "MySQL"]);
        assert_eq!(l.text_key_backends(), "SQL Server and MySQL");
        assert_eq!(l.key_length_backends(), "SQL Server");
        assert_eq!(l.length_backends(), "SQL Server");
        assert_eq!(l.precision_backends(), "PostgreSQL and MySQL");
    }

    #[test]
    fn limits_mysql_and_postgres() {
        let l = BackendLimits::from_enabled(true, false, true);
        assert_eq!(l.length, 16_383);
        assert_eq!(l.key_length, Some(768));
        assert_eq!(l.text_key_backends(), "MySQL");
        assert_eq!(l.precision_backends(), "PostgreSQL and MySQL");
    }

    const PLAYER_IMPL: &str = r#"
        impl ::canyon_sql::migrations::EntitySchema for Player {
            const TABLE: &'static str = "players";
            const PATH: &'static str = ::core::concat!(::core::module_path!(), "::", "Player");
            fn table() -> ::core::result::Result<::canyon_sql::migrations::TableDef, ::canyon_sql::migrations::ModelError> {
                ::canyon_sql::migrations::TableDef::builder("Player", "players")
                    .column("id", <i32 as ::canyon_sql::core::ColumnType>::SQL, <i32 as ::canyon_sql::core::ColumnType>::NULLABLE)
                    .primary_key(::core::option::Option::Some(::canyon_sql::migrations::Generated::Identity))
                    .column("name", <String as ::canyon_sql::core::ColumnType>::SQL.with_length(100), <String as ::canyon_sql::core::ColumnType>::NULLABLE)
                    .column("league", <Option<i32> as ::canyon_sql::core::ColumnType>::SQL, <Option<i32> as ::canyon_sql::core::ColumnType>::NULLABLE)
                    .foreign_key(<League as ::canyon_sql::migrations::EntitySchema>::TABLE, "id")
                    .build()
            }
        }
        ::canyon_sql::migrations::inventory::submit! {
            ::canyon_sql::migrations::EntityRegistration::of::<Player>()
        }
    "#;

    fn player() -> syn::ItemStruct {
        parse_quote! {
            pub struct Player {
                #[canyon_column(primary_key)] id: i32,
                #[canyon_column(length = 100)] name: String,
                #[canyon_column(foreign_key(references = League::id))] league: Option<i32>,
            }
        }
    }

    #[test]
    fn player_schema() {
        let out = render(player(), "players", None);
        assert!(out.starts_with(&squash(PLAYER_IMPL)), "{out}");
        // the checks follow
        let checks = &out[squash(PLAYER_IMPL).len()..];
        for check in [
            r#"const _: () = ::core::assert!(<i32 as ::canyon_sql::core::ColumnType>::SQL.is_integer(), "`primary_key` with autoincrement needs an integer field; use `primary_key(autoincremental = false)`");"#,
            r#"const _: () = ::core::assert!(!<i32 as ::canyon_sql::core::ColumnType>::NULLABLE, "a primary key can't be `Option`");"#,
            r#"const _: ::canyon_sql::core::SqlType = <String as ::canyon_sql::core::ColumnType>::SQL.with_length(100);"#,
            r#"const _: fn(&League) = |e| { let _ = &e.id; };"#,
        ] {
            assert!(
                checks.contains(&squash(check)),
                "missing {check}\nin {checks}"
            );
        }
        // Postgres only: no text-key rule
        assert!(!checks.contains("max_len"), "{checks}");
    }

    #[test]
    fn schema_qualified() {
        let out = render(player(), "players", Some("s"));
        assert!(
            out.contains(&squash(r#"const TABLE: &'static str = "s.players";"#)),
            "{out}"
        );
        assert!(
            out.contains(&squash(
                r#"TableDef::builder("Player", "players").schema("s").column("id""#
            )),
            "{out}"
        );
    }

    #[test]
    fn raw_identifiers_lose_the_prefix() {
        let out = render(
            parse_quote! {
                struct Item {
                    r#type: String,
                    #[canyon_column(foreign_key(references = Kind::r#type))] kind: String,
                    order: i32,
                }
            },
            "item",
            None,
        );
        assert!(out.contains(&squash(r#".column("type","#)), "{out}");
        assert!(out.contains(&squash(r#".column("order","#)), "{out}");
        assert!(
            out.contains(&squash(
                r#".foreign_key(<Kind as ::canyon_sql::migrations::EntitySchema>::TABLE, "type")"#
            )),
            "{out}"
        );
        assert!(out.contains(&squash("let _ = &e.r#type;")), "{out}");
    }

    #[test]
    fn foreign_key_to_self_names_the_struct() {
        let out = render(
            parse_quote! {
                struct Node {
                    #[canyon_column(primary_key)] id: i32,
                    #[canyon_column(foreign_key(references = Self::id))] parent: Option<i32>,
                }
            },
            "node",
            None,
        );
        assert!(
            out.contains(&squash(
                r#".foreign_key(<Node as ::canyon_sql::migrations::EntitySchema>::TABLE, "id")"#
            )),
            "{out}"
        );
        assert!(out.contains(&squash("const _: fn(&Node)")), "{out}");
    }

    #[test]
    fn no_key_no_key_checks() {
        let out = render(
            parse_quote! { struct Player { id: i32, name: String } },
            "player",
            None,
        );
        assert!(!out.contains("primary_key"), "{out}");
        assert!(!out.contains("assert"), "{out}");
    }

    #[test]
    fn manual_key_has_no_identity() {
        let out = render(
            parse_quote! {
                struct Code { #[canyon_column(primary_key(autoincremental = false), length = 10)] code: String }
            },
            "code",
            None,
        );
        assert!(out.contains(&squash(".primary_key(::core::option::Option::None)")));
        assert!(!out.contains("is_integer"), "{out}");
    }

    #[test]
    fn composite_key() {
        let manual = render(
            parse_quote! {
                struct Pair {
                    #[canyon_column(primary_key(autoincremental = false))] a: i32,
                    #[canyon_column(primary_key(autoincremental = false))] b: i32,
                }
            },
            "pair",
            None,
        );
        assert_eq!(
            manual
                .matches(".primary_key(::core::option::Option::None)")
                .count(),
            2
        );
        assert!(!manual.contains("compile_error"), "{manual}");

        let auto = render(
            parse_quote! {
                struct Pair {
                    #[canyon_column(primary_key)] a: i32,
                    #[canyon_column(primary_key(autoincremental = false))] b: i32,
                }
            },
            "pair",
            None,
        );
        assert!(
            auto.contains(&squash(
                "a composite primary key can't be autoincremental: use `primary_key(autoincremental = false)` on each of its fields"
            )),
            "{auto}"
        );
    }

    #[test]
    fn text_keys_on_mssql() {
        let limits = BackendLimits::from_enabled(true, true, false);
        let item = |attr: TokenStream| -> CanyonEntity {
            entity(parse_quote! { struct K { #attr id: String } })
        };
        let out = |attr| {
            squash(schema_tokens(
                &item(attr),
                ("k", Span::call_site()),
                None,
                &limits,
            ))
        };
        let no_length = out(quote::quote!(#[canyon_column(primary_key(autoincremental = false))]));
        assert!(
            no_length.contains(&squash(
                r#"::core::assert!(!::core::matches!(<String as ::canyon_sql::core::ColumnType>::SQL, ::canyon_sql::core::SqlType::Text { max_len: ::core::option::Option::None }), "a text key needs #[canyon_column(length = n)] on SQL Server");"#
            )),
            "{no_length}"
        );
        let long = out(
            quote::quote!(#[canyon_column(primary_key(autoincremental = false), length = 451)]),
        );
        assert!(
            long.contains(&squash(
                "text keys are limited to 450 characters on SQL Server"
            )),
            "{long}"
        );
        let fine = out(
            quote::quote!(#[canyon_column(primary_key(autoincremental = false), length = 450)]),
        );
        assert!(
            !fine.contains("compile_error") && !fine.contains("max_len"),
            "{fine}"
        );
        let fk = out(quote::quote!(#[canyon_column(foreign_key(references = Other::code))]));
        assert!(fk.contains("atextkeyneeds"), "{fk}");
    }

    #[test]
    fn unique_field() {
        let out = render(
            parse_quote! {
                struct Player {
                    #[canyon_column(primary_key)] id: i32,
                    #[canyon_column(length = 100, unique)] slug: String,
                    #[canyon_column(unique, foreign_key(references = League::code))] league: i64,
                }
            },
            "player",
            None,
        );
        assert!(
            out.contains(&squash(
                r#".column("slug", <String as ::canyon_sql::core::ColumnType>::SQL.with_length(100), <String as ::canyon_sql::core::ColumnType>::NULLABLE)
                .unique()
                .column("league", "#
            )),
            "{out}"
        );
        assert!(
            out.contains(&squash(
                r#"<i64 as ::canyon_sql::core::ColumnType>::NULLABLE)
                .unique()
                .foreign_key(<League as ::canyon_sql::migrations::EntitySchema>::TABLE, "code")"#
            )),
            "{out}"
        );
        assert_eq!(out.matches(".unique()").count(), 2, "{out}");
        assert!(
            out.contains(&squash(
                r#"const _: () = ::core::assert!(!<String as ::canyon_sql::core::ColumnType>::NULLABLE, "`unique` can't be on an `Option` field yet");"#
            )),
            "{out}"
        );
        // No unique, no `.unique()` and no check
        let plain = render(player(), "players", None);
        assert!(!plain.contains("unique"), "{plain}");
    }

    #[test]
    fn unique_text_keys_on_mssql() {
        let limits = BackendLimits::from_enabled(true, true, false);
        let out = |attr: TokenStream| {
            squash(schema_tokens(
                &entity(parse_quote! { struct K { #attr code: String } }),
                ("k", Span::call_site()),
                None,
                &limits,
            ))
        };
        let no_length = out(quote::quote!(#[canyon_column(unique)]));
        assert!(no_length.contains("atextkeyneeds"), "{no_length}");
        let long = out(quote::quote!(#[canyon_column(unique, length = 451)]));
        assert!(
            long.contains(&squash(
                "text keys are limited to 450 characters on SQL Server"
            )),
            "{long}"
        );
        let fine = out(quote::quote!(#[canyon_column(unique, length = 450)]));
        assert!(
            !fine.contains("compile_error") && !fine.contains("max_len"),
            "{fine}"
        );
    }

    #[test]
    fn limits_are_compile_errors() {
        let limits = BackendLimits::from_enabled(true, true, false);
        let out = squash(schema_tokens(
            &entity(parse_quote! {
                struct T {
                    #[canyon_column(length = 4001)] a: String,
                    #[canyon_column(precision = 7)] b: NaiveTime,
                }
            }),
            ("t", Span::call_site()),
            None,
            &limits,
        ));
        assert!(
            out.contains(&squash(
                "`length` is limited to 4000 on SQL Server; use String without length"
            )),
            "{out}"
        );
        assert!(
            out.contains(&squash("`precision` is limited to 6 on PostgreSQL")),
            "{out}"
        );
        assert!(out.contains(&squash("with_precision(7)")), "{out}");
    }

    #[test]
    fn invalid_names_are_compile_errors() {
        let out = render(
            parse_quote! { struct T { a: i32 } },
            "bad-table",
            Some("1schema"),
        );
        assert!(
            out.contains(&squash("`bad-table` is not a valid name")),
            "{out}"
        );
        assert!(
            out.contains(&squash("`1schema` is not a valid name")),
            "{out}"
        );
        let long = "x".repeat(64);
        let out = render(parse_quote! { struct T { a: i32 } }, &long, None);
        assert!(out.contains("isnotavalidname"), "{out}");
    }

    #[test]
    fn legacy_attributes_warn() {
        let e = entity(parse_quote! {
            struct T {
                #[primary_key] id: i32,
                #[foreign_key(references = L::id)] l: i32,
                #[canyon_column(primary_key)] other: i32,
            }
        });
        let out = squash(legacy_warnings(&mut e.clone()));
        assert_eq!(out.matches("#[deprecated").count(), 2, "{out}");
        assert!(
            out.contains(&squash(
                r#"#[deprecated(note = "use #[canyon_column(primary_key)]; #[primary_key] is removed in 0.8.0")]"#
            )),
            "{out}"
        );
        assert!(
            out.contains(&squash(
                r#"#[deprecated(note = "use #[canyon_column(foreign_key(references = …))]; #[foreign_key] is removed in 0.8.0")]"#
            )),
            "{out}"
        );
        assert!(out.contains("let()=canyon_legacy_attribute;"), "{out}");
        let none = entity(parse_quote! { struct T { #[canyon_column(primary_key)] id: i32 } });
        assert!(legacy_warnings(&mut none.clone()).is_empty());
    }

    #[test]
    fn struct_allow_attributes_reach_the_warnings() {
        let e = entity(parse_quote! {
            #[allow(deprecated)]
            #[derive(Debug)]
            struct T { #[primary_key] id: i32 }
        });
        let out = squash(legacy_warnings(&mut e.clone()));
        assert!(out.starts_with("#[allow(deprecated)]const_"), "{out}");
        assert!(!out.contains("derive"), "{out}");
    }

    #[test]
    fn expect_deprecated_moves_to_the_warnings() {
        let mut e = entity(parse_quote! {
            #[expect(dead_code, deprecated, reason = "old form")]
            #[expect(deprecated)]
            struct T { #[primary_key] id: i32, #[foreign_key(references = L::id)] l: i32 }
        });
        let out = squash(legacy_warnings(&mut e));
        assert_eq!(
            out.matches(r#"#[expect(deprecated,reason="oldform")]const_"#)
                .count(),
            2,
            "{out}"
        );
        let left: Vec<String> = e.attrs.iter().map(|a| squash(quote::quote!(#a))).collect();
        assert_eq!(left, [r#"#[expect(dead_code,reason="oldform")]"#]);

        // without legacy attributes the struct keeps its expectation (and rustc reports it)
        let mut e = entity(parse_quote! { #[expect(deprecated)] struct T { id: i32 } });
        assert!(legacy_warnings(&mut e).is_empty());
        assert_eq!(e.attrs.len(), 1);
    }
}
