use canyon_entities::entity::CanyonEntity;
use canyon_entities::manager_builder::generate_user_struct;
use proc_macro::TokenStream as CompilerTokenStream;
use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::punctuated::Punctuated;
use syn::{Expr, Lit, LitStr, Meta, Token};

pub type CanyonEntityAttributeArgs = Punctuated<Meta, Token![,]>;

pub fn generate_canyon_entity_tokens(
    attrs: CanyonEntityAttributeArgs,
    input: CompilerTokenStream,
) -> TokenStream {
    let parsed_attrs = parse_canyon_entity_proc_macro_attr(attrs);

    let entity = match syn::parse::<CanyonEntity>(input) {
        Ok(entity) => entity,
        Err(error) => return error.into_compile_error(),
    };

    if let Some(error) = derive_below_entity_error(&entity) {
        return error.into_compile_error();
    }

    let generated_user_struct = generate_user_struct(&entity);
    let key_errors = extra_primary_keys(&entity);

    if let Some(error) = parsed_attrs.error {
        // no schema: a bad `table_name` would cascade into more errors
        quote! {
            #error
            #key_errors
            #generated_user_struct
        }
    } else {
        let schema = entity_schema(&entity, &parsed_attrs);
        quote! {
            #key_errors
            #generated_user_struct
            #schema
        }
    }
}

/// The entity's desired table, with `migrations` only. A struct that maps another entity
/// (`#[canyon_crud(maps_to = …)]`) isn't a table.
#[cfg(feature = "migrations")]
fn entity_schema(entity: &CanyonEntity, attrs: &ParsedCanyonEntityAttrs) -> TokenStream {
    use canyon_entities::helpers::default_database_table_name_from_entity_name;
    use canyon_entities::schema_codegen::{BackendLimits, schema_tokens};

    if entity
        .attrs
        .iter()
        .any(|a| a.path().is_ident("canyon_crud"))
    {
        return TokenStream::new();
    }
    if !entity.generics.params.is_empty() {
        return syn::Error::new_spanned(
            &entity.generics,
            "a table can't be generic: add `#[canyon_crud(maps_to = …)]`",
        )
        .into_compile_error();
    }
    let (table, table_span) = match &attrs.table_name {
        Some(lit) => (lit.value(), lit.span()),
        None => (
            default_database_table_name_from_entity_name(&entity.struct_name.to_string()),
            entity.struct_name.span(),
        ),
    };
    let schema = attrs.schema.as_ref().map(|lit| (lit.value(), lit.span()));
    let limits = BackendLimits::from_enabled(
        cfg!(feature = "postgres"),
        cfg!(feature = "mssql"),
        cfg!(feature = "mysql"),
    );
    schema_tokens(
        entity,
        (&table, table_span),
        schema.as_ref().map(|(s, span)| (s.as_str(), *span)),
        &limits,
    )
}

#[cfg(not(feature = "migrations"))]
fn entity_schema(_: &CanyonEntity, _: &ParsedCanyonEntityAttrs) -> TokenStream {
    TokenStream::new()
}

const CANYON_DERIVES: [&str; 11] = [
    "Crud",
    "Read",
    "Insert",
    "Update",
    "Delete",
    "EntityCrud",
    "EntityInsert",
    "EntityUpdate",
    "EntityDelete",
    "CanyonMapper",
    "Fields",
];

/// The derives read the field attributes, which this macro removes: a Canyon
/// derive below `#[canyon_entity]` would silently lose them.
fn derive_below_entity_error(entity: &CanyonEntity) -> Option<syn::Error> {
    let options_set = |o: &canyon_entities::column_options::ColumnOptions| {
        o.primary_key.is_some()
            || o.foreign_key.is_some()
            || o.length.is_some()
            || o.precision.is_some()
            || o.unique.is_some()
    };
    if !entity.fields.iter().any(|f| options_set(&f.options)) {
        return None;
    }

    entity
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("derive"))
        .find_map(|attr| {
            let mut found = false;
            let _ = attr.parse_nested_meta(|meta| {
                found |= meta
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| CANYON_DERIVES.iter().any(|d| s.ident == d));
                Ok(())
            });
            found.then(|| {
                syn::Error::new_spanned(
                    attr,
                    "put `#[derive(...)]` above `#[canyon_entity]`: the derives must see the field attributes",
                )
            })
        })
}

/// An error at each `#[primary_key]` after the first: CRUD (`find_by_pk`, update,
/// delete) uses one key field, so no composite keys until it handles them. With or
/// without `migrations`.
fn extra_primary_keys(entity: &CanyonEntity) -> TokenStream {
    entity
        .fields
        .iter()
        .filter_map(|f| f.options.primary_key.as_ref())
        .skip(1)
        .map(|pk| {
            syn::Error::new(
                pk.span,
                "Canyon supports one primary key field per entity: remove `#[primary_key]` from all but one field",
            )
            .to_compile_error()
        })
        .collect()
}

#[derive(Default)]
struct ParsedCanyonEntityAttrs {
    error: Option<TokenStream>,
    table_name: Option<LitStr>,
    schema: Option<LitStr>,
}

fn parse_canyon_entity_proc_macro_attr(
    attrs: CanyonEntityAttributeArgs,
) -> ParsedCanyonEntityAttrs {
    let mut parsed = ParsedCanyonEntityAttrs::default();

    let mut errors: Option<syn::Error> = None;
    let mut push = |error: syn::Error| match &mut errors {
        Some(all) => all.combine(error),
        None => errors = Some(error),
    };
    for meta in attrs {
        match parse_canyon_entity_meta(meta) {
            Ok((key, value)) => {
                let slot = if key == "table_name" {
                    &mut parsed.table_name
                } else {
                    &mut parsed.schema
                };
                if slot.replace(value).is_some() {
                    push(syn::Error::new_spanned(
                        &key,
                        format!("`{key}` is declared twice"),
                    ));
                }
            }
            Err(error) => push(error),
        }
    }
    parsed.error = errors.map(syn::Error::into_compile_error);

    parsed
}

/// One `key = "value"`; the key is `table_name` or `schema`.
fn parse_canyon_entity_meta(meta: Meta) -> syn::Result<(syn::Ident, LitStr)> {
    let Meta::NameValue(name_value) = meta else {
        return Err(syn::Error::new(
            Span::call_site(),
            "Only argument identifiers with a value after an `=` sign are allowed on the `canyon_macros::canyon_entity` proc macro",
        ));
    };

    let ident = name_value.path.get_ident().ok_or_else(|| {
        syn::Error::new_spanned(
            &name_value.path,
            "Only simple identifiers are valid keys for `canyon_entity` attribute arguments",
        )
    })?;

    let value = parse_string_literal(&name_value.value)?;

    match ident.to_string().as_str() {
        "table_name" | "schema" => Ok((ident.clone(), value)),
        _ => Err(syn::Error::new_spanned(
            ident,
            format!("Argument `{ident}` is not allowed in the `canyon_entity` macro attribute"),
        )),
    }
}

fn parse_string_literal(expr: &Expr) -> syn::Result<LitStr> {
    match expr {
        Expr::Lit(expr_lit) => match &expr_lit.lit {
            Lit::Str(value) => Ok(value.clone()),
            _ => Err(syn::Error::new_spanned(
                expr,
                "Only string literals are valid values for the attributes",
            )),
        },
        _ => Err(syn::Error::new_spanned(
            expr,
            "Only literal expressions are valid values for the attributes",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse::Parser;

    fn error_of(args: &str) -> Option<String> {
        let attrs = CanyonEntityAttributeArgs::parse_terminated
            .parse_str(args)
            .unwrap();
        parse_canyon_entity_proc_macro_attr(attrs)
            .error
            .map(|e| e.to_string())
    }

    #[test]
    fn a_key_twice_is_an_error() {
        let e = error_of(r#"table_name = "a", table_name = "b""#).unwrap();
        assert!(e.contains("`table_name` is declared twice"), "{e}");
        let e = error_of(r#"schema = "a", table_name = "t", schema = "b""#).unwrap();
        assert!(e.contains("`schema` is declared twice"), "{e}");
        assert_eq!(error_of(r#"table_name = "t", schema = "s""#), None);
    }

    #[test]
    fn every_mistake_is_reported() {
        let e = error_of(r#"foo = "x", table_name = "a", table_name = "b""#).unwrap();
        assert!(e.contains("Argument `foo` is not allowed"), "{e}");
        assert!(e.contains("declared twice"), "{e}");
    }

    #[test]
    fn one_primary_key_field() {
        let entity: CanyonEntity = syn::parse_str(
            "struct Pair {
                #[primary_key(autoincremental = false)] a: i32,
                #[primary_key(autoincremental = false)] b: i32,
                #[primary_key] c: i32,
            }",
        )
        .unwrap();
        let out = extra_primary_keys(&entity).to_string();
        assert_eq!(
            out.matches("Canyon supports one primary key field per entity")
                .count(),
            2,
            "{out}"
        );
        let one: CanyonEntity = syn::parse_str("struct One { #[primary_key] id: i32 }").unwrap();
        assert!(extra_primary_keys(&one).is_empty());
    }
}
