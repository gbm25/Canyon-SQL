//! Derive and attribute macros exposed by Canyon-SQL.

#![deny(missing_docs)]

extern crate proc_macro;

mod canyon_entity_macro;

mod canyon_mapper_macro;
mod canyon_tokio_test;
mod query_operations;
mod utils;

use proc_macro::TokenStream as CompilerTokenStream;
use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::{DeriveInput, Error, parse_macro_input};

use crate::{
    canyon_entity_macro::{CanyonEntityAttributeArgs, generate_canyon_entity_tokens},
    canyon_mapper_macro::canyon_mapper_tokens,
    canyon_tokio_test::generate_canyon_tokio_test_tokens,
    query_operations::{
        impl_crud_operations_trait_for_struct, impl_delete_operations_trait_for_struct,
        impl_entity_crud_traits_for_struct, impl_entity_delete_trait_for_struct,
        impl_entity_insert_trait_for_struct, impl_entity_update_trait_for_struct,
        impl_insert_operations_trait_for_struct, impl_read_operations_trait_for_struct,
        impl_update_operations_trait_for_struct,
    },
    utils::{function_parser::FunctionParser, helpers, macro_tokens::MacroTokens},
};

use canyon_entities::{
    entity::CanyonEntity,
    manager_builder::{
        generate_enum_with_fields, generate_enum_with_fields_values,
        generated_enum_type_for_struct_data,
    },
};

type MacroResult = syn::Result<TokenStream>;

type DeriveGenerator = for<'a> fn(&MacroTokens<'a>, &str) -> MacroResult;

fn derive_operations(
    input: CompilerTokenStream,
    generator: DeriveGenerator,
) -> CompilerTokenStream {
    derive_operations_tokens(input, generator)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn derive_operations_tokens(input: CompilerTokenStream, generator: DeriveGenerator) -> MacroResult {
    let ast = syn::parse::<DeriveInput>(input)?;
    let macro_data = MacroTokens::new(&ast)?;

    let table_schema_data = helpers::table_schema_parser(&macro_data).map_err(|tokens| {
        Error::new_spanned(tokens, "failed to parse Canyon table and schema metadata")
    })?;

    generator(&macro_data, &table_schema_data.sql())
}

/// Canyon's application entry point.
///
/// Starts Canyon inside its Tokio runtime, then runs the user's `main` body. With the
/// `migrations` feature, it first migrates the datasources with `at_startup` to the
/// `#[canyon_entity]` structs of this crate. If starting or migrating fails, it prints
/// the error and exits with code 1. When the migrations apply something or have a
/// warning, it prints the summary to stderr. An up to date start prints nothing.
///
/// With `migrations`, a flag on the command line runs the migrations on demand instead of
/// the body. Canyon does the step on every datasource with migrations enabled (with
/// `at_startup` or not), prints what it did and exits. The body never runs, so the
/// program's own argument parsing never sees the flag.
///
/// - `--canyon-plan`: prints the plan and changes nothing. Exit code 0, also with
///   conflicts. Exit code 1 when Canyon can't start, the entities are wrong or a database
///   can't be read.
/// - `--canyon-run`: applies the changes. Exit code 0, or 1 when the migrations stop.
/// - `--canyon-interactive`: asks the open questions on the terminal (renames, changes
///   that lose data), then applies. Exit code 0, or 1 when the migrations stop. The
///   answers can come from a pipe, and a closed input stops it.
///
/// Any other argument starting with `--canyon-`, or two different flags, exits with code
/// 2 before Canyon starts. Arguments after `--` are left to the program.
///
/// ```text
/// cargo run -- --canyon-plan
/// ./my_app --canyon-interactive
/// ```
///
/// The body can use `.await`:
///
/// ```ignore
/// use canyon_sql::crud::Read;
///
/// #[canyon_sql::main]
/// fn main() {
///     let teams = Team::find_all().await.unwrap();
///     println!("{} teams", teams.len());
/// }
/// ```
#[proc_macro_attribute]
pub fn main(_meta: CompilerTokenStream, input: CompilerTokenStream) -> CompilerTokenStream {
    let function = parse_macro_input!(input as FunctionParser);

    if function.sig.ident != "main" {
        return Error::new(
            function.sig.ident.span(),
            "the #[canyon::main] attribute can only be applied to `fn main()`",
        )
        .into_compile_error()
        .into();
    }

    let signature = function.sig;
    let visibility = function.vis;
    let attributes = function.attrs;
    let body = function.block.stmts;

    // A `--canyon-*` flag runs its step and exits, so the body never sees the flag
    let (flag_tokens, migrations_tokens) = if cfg!(feature = "migrations") {
        let flag = quote_spanned! { Span::mixed_site() =>
            let __canyon_on_demand =
                match ::canyon_sql::migrations::__on_demand_flag(::std::env::args_os().skip(1)) {
                    ::core::result::Result::Ok(__canyon_step) => __canyon_step,
                    ::core::result::Result::Err(__canyon_text) => ::canyon_sql::__bad_flag(&__canyon_text),
                };
        };
        // The same span as `flag`, because it reads `__canyon_on_demand`
        let migrations = quote_spanned! { Span::mixed_site() =>
            match __canyon_on_demand {
                ::core::option::Option::Some(__canyon_step) => ::canyon_sql::__on_demand_done(
                    ::canyon_sql::migrations::__on_demand(::core::env!("CARGO_CRATE_NAME"), __canyon_step)
                        .await,
                ),
                ::core::option::Option::None => {
                    if let ::core::result::Result::Err(__canyon_error) =
                        ::canyon_sql::migrations::__startup(::core::env!("CARGO_CRATE_NAME"))
                            .await
                    {
                        ::canyon_sql::__migrations_failed(&__canyon_error);
                    }
                }
            }
        };
        (flag, migrations)
    } else {
        (quote! {}, quote! {})
    };

    // `tests/fixtures/startup_traced.rs` copies these steps by hand (init, then the `None`
    // arm of `migrations` above), so change it too when these change.
    // Mixed-site, so the body can't see these locals. The binding names have a prefix,
    // because hygiene doesn't stop a `const` with the same name from turning them into
    // patterns
    let init_tokens = quote_spanned! { Span::mixed_site() =>
        if let ::core::result::Result::Err(__canyon_error) =
            ::canyon_sql::core::Canyon::init().await
        {
            ::canyon_sql::__init_failed(&__canyon_error);
        }
    };

    // The flag is read before the runtime starts, so a bad one exits with 2 before Canyon starts
    quote! {
        #(#attributes)*
        #visibility #signature {
            #flag_tokens
            canyon_sql::runtime::get_canyon_tokio_runtime()
                .handle()
                .block_on(async {
                    #init_tokens
                    #migrations_tokens
                    #(#body)*
                })
        }
    }
    .into()
}

/// Runs a test function inside Canyon's Tokio runtime.
#[proc_macro_attribute]
pub fn canyon_tokio_test(
    _meta: CompilerTokenStream,
    input: CompilerTokenStream,
) -> CompilerTokenStream {
    generate_canyon_tokio_test_tokens(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Maps a struct to a database table.
///
/// Arguments, each at most once:
///
/// - `table_name = "..."`: the table. Default: the struct name in snake case
///   (`TeamPlayer` → `team_player`).
/// - `schema = "..."`: the schema. Default: the database's default schema. On MySQL a
///   schema is a database, so the migrations create it with `CREATE DATABASE`.
///
/// Field attributes:
///
/// - `#[primary_key]`: the field that identifies a row, one per entity. The database
///   generates the key (autoincrement) and `insert` writes it back to the struct. If
///   the application sets the key, use `#[primary_key(autoincremental = false)]`.
/// - `#[foreign_key(references = Entity::field)]`: the field points to a row of
///   another entity. For a `Player` with `#[foreign_key(references = Team::id)]`,
///   `Read` gives `player.find_team()` and `Player::find_all_by_team(&team)`.
/// - `#[canyon_column(...)]`, for the migrations:
///   - `length = n`: the maximum length of a `String` column.
///   - `precision = p`: the digits for the fractions of a second of a `NaiveTime` or
///     `NaiveDateTime` column, 6 by default.
///   - `unique`: a UNIQUE constraint on this one column. Not on an `Option` field or
///     the primary key.
///
/// A field can have a key attribute and `#[canyon_column]` together. Put the derives
/// before `#[canyon_entity]`, because the other order is an error when a field has one of
/// these attributes.
///
/// With the `migrations` feature:
///
/// - Every `#[canyon_entity]` is a table to migrate. A struct without it isn't, and
///   neither is one with `#[canyon_crud(maps_to = ...)]`.
///   `#[canyon_sql::main]` migrates the entities of its own crate.
/// - Each field type needs `ColumnType` (`canyon_sql::core::ColumnType`): `bool`,
///   `i16`, `i32`, `i64`, `String`, `NaiveDate`, `NaiveTime`, `NaiveDateTime` and
///   `Option` of them.
/// - An autoincrement primary key must be an integer, and a primary key can't be
///   `Option`.
/// - A foreign key creates the constraint in the database. It must point to the other
///   entity's primary key, a field with `unique`, or a column with a UNIQUE constraint in
///   the database. The other struct must be a `#[canyon_entity]`.
/// - With SQL Server or MySQL enabled, a `String` primary key, foreign key or `unique`
///   field needs `length`: at most 450 with SQL Server and 768 with MySQL.
/// - `table_name` and `schema` must be valid identifiers, and a generic struct needs
///   `#[canyon_crud(maps_to = ...)]`.
///
/// ```ignore
/// use canyon_sql::date_time::NaiveDateTime;
/// use canyon_sql::macros::{CanyonMapper, Crud, Fields, canyon_entity};
///
/// #[derive(Debug, Fields, Crud, CanyonMapper)]
/// #[canyon_entity(table_name = "teams")]
/// pub struct Team {
///     #[primary_key]
///     id: i32,
///     #[canyon_column(length = 100, unique)]
///     name: String,
/// }
///
/// #[derive(Debug, Fields, Crud, CanyonMapper)]
/// #[canyon_entity(table_name = "players")]
/// pub struct Player {
///     #[primary_key(autoincremental = false)]
///     #[canyon_column(length = 20)]
///     code: String,
///     #[foreign_key(references = Team::id)]
///     team_id: i32,
///     #[canyon_column(precision = 3)]
///     joined_at: NaiveDateTime,
/// }
/// ```
#[proc_macro_attribute]
pub fn canyon_entity(meta: CompilerTokenStream, input: CompilerTokenStream) -> CompilerTokenStream {
    let attributes = parse_macro_input!(
        meta with CanyonEntityAttributeArgs::parse_terminated
    );

    generate_canyon_entity_tokens(attributes, input).into()
}

/// Derives Canyon's complete static CRUD API.
///
/// This convenience derive generates the read, insert, update and delete
/// implementations for the annotated type.
#[proc_macro_derive(Crud, attributes(canyon_crud))]
pub fn crud(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_crud_operations_trait_for_struct)
}

/// Derives read operations for the annotated type.
///
/// This includes operations such as `find_all`, `find_by_pk`, `count` and
/// `select_query`. Fields annotated with `foreign_key` also receive inherent
/// relationship lookup methods; no generated trait needs to be imported.
#[proc_macro_derive(Read, attributes(canyon_crud))]
pub fn read(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_read_operations_trait_for_struct)
}

/// Derives insert operations for instances of the annotated type.
#[proc_macro_derive(Insert, attributes(canyon_crud))]
pub fn insert(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_insert_operations_trait_for_struct)
}

/// Derives update operations for instances of the annotated type.
#[proc_macro_derive(Update, attributes(canyon_crud))]
pub fn update(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_update_operations_trait_for_struct)
}

/// Derives delete operations for instances of the annotated type.
#[proc_macro_derive(Delete, attributes(canyon_crud))]
pub fn delete(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_delete_operations_trait_for_struct)
}

/// Derives the separate runtime entity CRUD API.
///
/// This is intended for repository adapters whose generated operations receive
/// the entity to persist as an argument instead of operating on `self`.
#[proc_macro_derive(EntityCrud, attributes(canyon_crud))]
pub fn entity_crud(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_entity_crud_traits_for_struct)
}

/// Derives runtime insertion for an entity supplied to a repository adapter.
#[proc_macro_derive(EntityInsert, attributes(canyon_crud))]
pub fn entity_insert(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_entity_insert_trait_for_struct)
}

/// Derives runtime updates for an entity supplied to a repository adapter.
#[proc_macro_derive(EntityUpdate, attributes(canyon_crud))]
pub fn entity_update(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_entity_update_trait_for_struct)
}

/// Derives runtime deletion for an entity supplied to a repository adapter.
#[proc_macro_derive(EntityDelete, attributes(canyon_crud))]
pub fn entity_delete(input: CompilerTokenStream) -> CompilerTokenStream {
    derive_operations(input, impl_entity_delete_trait_for_struct)
}

/// Derives database-row deserialization for the annotated type.
#[proc_macro_derive(CanyonMapper)]
pub fn implement_row_mapper_for_type(input: CompilerTokenStream) -> CompilerTokenStream {
    canyon_mapper_tokens(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Generates the field identifiers used by Canyon's typed query builder.
#[proc_macro_derive(Fields)]
pub fn querybuilder_fields(input: CompilerTokenStream) -> CompilerTokenStream {
    querybuilder_fields_tokens(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn querybuilder_fields_tokens(input: CompilerTokenStream) -> MacroResult {
    let entity = syn::parse::<CanyonEntity>(input)?;

    let struct_metadata = generated_enum_type_for_struct_data(&entity);
    let fields = generate_enum_with_fields(&entity);
    let field_values = generate_enum_with_fields_values(&entity);

    Ok(quote! {
        use canyon_sql::query::bounds::EntityTable as _;
        use canyon_sql::query::bounds::FieldIdentifier as _;

        #struct_metadata
        #fields
        #field_values
    })
}
