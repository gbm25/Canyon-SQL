# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Year format is defined as: `YYYY-m-d`

## [0.7.0 - 2026 - 12 - 24]

_Tested on:_

- PostgreSQL
  - 14 (oldest supported)
  - 18 (newest on 2026-12-23)
- SQL Server, also with a case-sensitive collation
  - 2017 (oldest supported)
  - 2025 (newest on 2026-12-23)
- MySQL
  - 8.0.16 (oldest supported)
  - 26.7 (newest on 2026-12-23), also with `lower_case_table_names` 1 and 2

### Added

- `#[canyon_column(...)]` on entity fields, with `length`, `precision` and `unique`. It can go next to `#[primary_key]` or `#[foreign_key]`
- `#[canyon_column(unique)]`: the migrations create a UNIQUE constraint on the column, and drop it if you remove the attribute
- `ColumnType` and `SqlType` in `canyon_sql::core`. They say which column type each Rust field type maps to
- `QueryParameter` for `Option<i16>` and `Option<bool>`
- A `migrations` table per datasource in `canyon.toml`, with `enabled`, `at_startup`, `allow_destructive`, `allow_inferred_renames`, `inferred_rename_threshold`, `rebuild_confirm_rows` and `lock_timeout_secs`. `migrations = 'enabled'` still works
- `canyon_migration_history` table, with one row for each statement the migrations run
- Migrations work on MySQL. The old engine stopped with a `todo!()` there
- Table and column renames without annotations. If Canyon only guesses a table rename from the columns, it asks first, unless `allow_inferred_renames = true`
- Entities with `schema = "..."` work with the migrations. A missing schema is created, and changing `schema` moves the table
- When the migrations change a table, they drop and add back the foreign keys that point to it from other schemas or from tables that aren't entities
- On MySQL the migrations read `information_schema.INNODB_FOREIGN` to find the foreign keys the login can't see
- When a run fails on MySQL, the error lists what ran and the foreign keys it dropped and didn't add back, each one with its SQL. MySQL can't roll back schema changes, and Canyon doesn't undo them
- `--canyon-plan`, `--canyon-run` and `--canyon-interactive` flags for programs with `#[canyon_sql::main]`, to run the migrations on demand
- A warning when moving or renaming a table loses its grants. On SQL Server this happens on a move, on MySQL on a rename or a move
- A warning when a SQL Server rebuild drops the grants and DENY of the table
- If the name of a new foreign key or UNIQUE is taken, the migrations use the next free number (`<table>_<columns>_2_fkey`, `_3_`, ...) and warn. Canyon's names follow table renames, numbered ones too. On MySQL a numbered foreign key keeps its old name. Column renames change the names on PostgreSQL and SQL Server
- The migrations stop before a SQL Server rebuild of a table with masked columns if the login can't read the real values (no `UNMASK`). If it can, they warn that the rebuild loses the masks
- On MySQL the warnings of the plan show before the first statement, and the error of a failed run repeats them
- On MySQL the migrations stop if a key that becomes autoincrement has a `0`, because MySQL would give that row a new number
- The migrations read how the database compares names (SQL Server collation, MySQL `lower_case_table_names`). Where `Player` and `player` are the same name, changing only the case does nothing. Two fields whose column names only differ in case stop the migrations, like two tables already did
- On MySQL the migrations stop before a type change if the column default doesn't fit the new type. They also stop before a change that would lose a default MySQL 8.0.16 doesn't show (an expression default on `longtext`)
- On MySQL the foreign keys the plan drops and adds back (on a table rename or a type change) go back in one statement per table. MySQL copies the table to add them, so the plan asks first if the table has more rows than `rebuild_confirm_rows`. It also warns if the login has no `REFERENCES` grant on the table the key points to

### Changed

- **Breaking:** Migrations run when the program starts, against the real database, not when it's built. Building doesn't need a database anymore
- **Breaking:** With `migrations`, every entity field needs a supported column type. Otherwise it doesn't compile
- **Breaking:** With `migrations`, an autoincrement primary key must be an integer, and a primary key can't be an `Option`
- **Breaking:** An entity can have only one `#[primary_key]` field, with or without `migrations`
- **Breaking:** With `migrations` and SQL Server or MySQL enabled, a `String` primary key, foreign key or `unique` column needs `#[canyon_column(length = n)]`
- **Breaking:** With `migrations`, a `foreign_key` must point to a primary key or a unique column. Otherwise the migrations stop before applying anything
- **Breaking:** With `migrations`, a foreign key to a table that isn't a Canyon entity doesn't compile
- **Breaking:** With `migrations`, a `foreign_key` field must have the same type (and `length`) as the column it points to. Otherwise the migrations stop before applying anything
- **Breaking:** `#[canyon_entity]` above `#[derive(...)]` is an error if a field has `#[canyon_column]`, `#[primary_key]` or `#[foreign_key]`. Put the derives first
- **Breaking:** Writing `table_name` or `schema` twice in `#[canyon_entity]` is an error
- **Breaking:** With `migrations`, `table_name` and `schema` must be valid identifiers. A generic struct can't be an entity unless it has `#[canyon_crud(maps_to = ...)]`
- **Breaking:** `i16` columns that older versions created as `integer` (PostgreSQL) or `INT` (SQL Server) change to `smallint` on the first run
- **Breaking:** SQL Server `time` and `datetime2` columns are created with precision 6. Existing ones with precision 7 are kept
- **Breaking:** Renames come from the last applied schema (`canyon_schema_snapshot`), not from file paths. The old `canyon_memory` table is read once and left as it is
- `canyon_core::column::NativeColumnType` is `#[non_exhaustive]`, because its variants depend on the enabled features. A `match` needs a `_` arm
- `canyon_core::connection::datasources::Migrations` is now `Simple(MigrationsSwitch)` or `Full(MigrationsConfig)`. `Migrations::Enabled` is now `Migrations::Simple(MigrationsSwitch::Enabled)`
- With `migrations`, `#[canyon_sql::main]` migrates the datasources with `at_startup` (on by default) before the body of `main`. It uses the `#[canyon_entity]` structs of its own crate
- If the application has no `tracing` subscriber, the warning for a `#[canyon_entity]` that isn't migrated goes to stderr
- `#[canyon_sql::main]` prints a summary of the startup migrations to stderr when they changed something or have a warning
- `#[canyon_sql::main]` prints the error and exits with code 1 when Canyon can't start or the migrations fail. It doesn't panic anymore
- An error in `canyon.toml` still shows the line and column, but not the line or the value anymore (it can be a password). Same for its `Debug` output
- More than one `#[canyon_entity]` per file is allowed. Two entities can't share a table, and two entities declared inside functions can't share a path
- Entity constraints are checked at compile time against every enabled backend. The smallest `length`, key length and `precision` among them apply
- The migrations stop before running anything if a key of more than one column, made by hand in the database, can be longer than the database allows for an index entry

### Deprecated

- `canyon_core::column::ColumnType` is renamed to `NativeColumnType`, so `ColumnType` is only the field type trait. Variant imports (`use ...::ColumnType::*`) need the new name
- `canyon_core::column::ColType` isn't used and will be removed

### Removed

- The old migrations engine: `canyon_sql::migrations::{handler, processor}`, `canyon_migrations::migrations`, `QUERIES_TO_EXECUTE`, `CM_QUERIES_TO_EXECUTE`, `save_migrations_query_to_execute`, `canyon_entities::CANYON_REGISTER_ENTITIES` and `canyon_entities::register_types`
- `canyon_macros` doesn't depend on `canyon_core` or `canyon_migrations` anymore. Its backend features are plain flags
- `canyon_entities::entity_fields::EntityField::attributes`. The Canyon attributes of a field are in `options` (`ColumnOptions`). `EntityField::get_field_type_as_string` is gone too

### Fixed

- `#[primary_key(autoincremental = false)]`, the way the README shows it, compiles. The string `"false"` still works. A `#[primary_key]` with arguments Canyon can't read is an error, before it became an autoincrement key
- Doc comments on entity fields compile and stay on the generated struct. The generated `Field`, `FieldValue` and `<Entity>Table` enums have docs, so `#![deny(missing_docs)]` passes
- `cargo test` on a library with public entities doesn't fail anymore on the doc example of the generated `<Entity>Table` enum
- A field with a raw name (`r#type`) is the column `type` everywhere: migrations, CRUD queries, field enums and row mapping
- `count` and `count_with` from `#[derive(Crud)]` compile again on an entity with `schema = "..."`. It broke in the CRUD refactor and was never released
- `<Entity>Table::DbName` (from `#[derive(Fields)]`) uses the `table_name` of an entity written as `#[canyon_sql::macros::canyon_entity(...)]`, like the queries and the migrations do

## [0.5.0 - 2023 - 12 - 10]

### Feature

- Introduced support to work with MySQL Databases

## [0.4.2 - 2023 - 05 - 02]

### Bugfix

Fixed a bug related to migrations that prevented compiling if features were not specified.

## [0.4.1 - 2023 - 04 - 23]

### Feature

-The "Like" operator has been added with 3 options:

    Full: allows a search filtering by the field provided and the value contains the String provided.
    Left: allows you to perform a filtered search by the field provided and the value ends with the String provided.
    Right: allows a search filtering by the provided field and the value starts with the provided String.

The logic of the operators has been changed a bit.

The corresponding tests have been added to validate that the queries with "Like" are generated correctly.


## [0.4.0] - 2023 - 04 - 23

### Feature

- Added the migrations cfg feature. Removed the arguments of the Canyon main macro for enabling 
migrations. Now, the way to enable them is this new cfg feature.

## [0.3.1] - 2023 - 04 - 20

- No changes

## [0.3.0] - 2023 - 04 - 20

### Feature

- Enabled conditional compilation for the database dependencies of the project.
This caused a major rework in the codebase, but none of the client APIs has been affected.
Now, Canyon-SQL comes with two features, ["postgres", "mssql"].
There's no default features enabled for the project.

## [0.2.0] - 2023 - 04 - 13

### Feature [BREAKING CHANGES]

- The configuration file has been reworked, by providing a whole category dedicated
to the authentication against the database server.
- We removed the database type property, since the database type can be inferred by
the new mandatory auth property
- Included support for the `MSSQL` integrated authentication via the cfg feature `mssql-integrated-auth`

## [0.1.2] - 2023 - 03 - 28

### Update

- Implemented bool types for QueryParameters<'_>.
- Minimal performance improvements

## [0.1.1] - 2023 - 03 - 20

### Update

- Adding more types to the supported ones for Tiberius in the row mapper

## [0.1.0] - 2022 - 12 - 25

### Added

- Launched the first release. Published at [crates.io](https://crates.io)
