# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Year format is defined as: `YYYY-m-d`

## [Unreleased]

### Added

- `#[canyon_column(...)]` on entity fields, with `length`, `precision` and `unique`. It can go next to `#[primary_key]` or `#[foreign_key]`
- `#[canyon_column(unique)]`: migrations create a UNIQUE constraint on that column, and drop it when the attribute goes ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#unique-constraints))
- `ColumnType` and `SqlType` in `canyon_sql::core`: the column type each Rust field type maps to
- `QueryParameter` for `Option<i16>` and `Option<bool>`
- `migrations` table in `canyon.toml` for a datasource, with `enabled`, `at_startup`, `allow_destructive`, `allow_inferred_renames`, `inferred_rename_threshold`, `rebuild_confirm_rows` and `lock_timeout_secs`. `migrations = 'enabled'` keeps working ([book](https://github.com/gbm25/canyon-book/blob/main/src/getting_started/the_configuration_file.md#migrations))
- `canyon_migration_history` table: one row per migration statement ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/safety.md#canyon_migration_history))
- Migrations on MySQL
- Table and column renames without annotations. A table rename Canyon only guesses from shared columns is asked first, unless `allow_inferred_renames = true` ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#guessed-renames))
- Migrations handle entities with `schema = "…"`: the schema is created if missing, and changing it moves the table
- Migrations drop and add back the foreign keys from other schemas or from tables that aren't entities when they change the table those keys point at ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#what-canyon-leaves-alone))
- On MySQL the migrations read `information_schema.INNODB_FOREIGN` to find the foreign keys the login can't see ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#what-canyon-leaves-alone))
- When a run fails on MySQL, the error lists what ran and the foreign keys it dropped and didn't get to add back, each with its SQL. MySQL can't roll back schema changes, and Canyon doesn't undo them ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#mysql-can-stop-halfway))
- `--canyon-plan`, `--canyon-run` and `--canyon-interactive` flags on the program built with `#[canyon_sql::main]`, to run the migrations on demand ([book](https://github.com/gbm25/canyon-book/blob/main/src/the_migrations.md#run-them-on-demand))
- The plan warns when moving or renaming a table loses its grants: moves on SQL Server, renames and moves on MySQL ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#grants-on-a-renamed-or-moved-table))
- The plan warns when a SQL Server rebuild drops the table's grants and DENY ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#sql-server-rebuilds))
- When the name of a new foreign key or UNIQUE is taken, the migrations use the smallest free number (`<table>_<columns>_2_fkey`, `_3_`, …) and warn. Canyon's names, numbered ones too, follow table renames (on MySQL a numbered foreign key keeps its name), and column renames on PostgreSQL and SQL Server ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#constraint-names))
- The migrations stop before a SQL Server rebuild of a table with masked columns when the login can't read the real values (no `UNMASK`), and warn that the rebuild loses the masks when it can ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#sql-server-rebuilds))
- On MySQL the plan's warnings show before the first statement, and the error of a failed run repeats them ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/safety.md#when-a-statement-fails))
- On MySQL the migrations stop when a key that becomes autoincrement holds a `0`, since MySQL would give that row a new number ([book](https://github.com/gbm25/canyon-book/blob/main/src/the_migrations.md#when-they-stop))
- The migrations read how the database compares names (SQL Server collation, MySQL `lower_case_table_names`). Where `Player` and `player` are one name, a name that only changes case plans nothing. Two fields whose column names only differ in case stop the migrations, like two tables already did ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#table-and-column-names-upper-and-lower-case))
- On MySQL the migrations stop before a type change when the column's default doesn't fit the new type, and before a change that would drop a default MySQL 8.0.16 doesn't show (an expression default on `longtext`) ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#mysql-and-column-defaults))
- On MySQL the foreign keys a plan drops and adds back (a table rename, a type change) go back in one statement per table, and the plan asks first when the table has more rows than `rebuild_confirm_rows`: MySQL copies the table to add them. It warns when the server shows no `REFERENCES` grant for the login on the key's target ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/limitations.md#mysql-copies-the-table-to-add-a-foreign-key))

### Changed

- **Breaking:** Migrations run when the program starts, against the real database, not when it's built. Building doesn't need a database anymore
- **Breaking:** With `migrations`, an entity field must have a supported column type. It's a compile error otherwise ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#column-types))
- **Breaking:** With `migrations`, a primary key with autoincrement must be an integer field, and a primary key can't be `Option`
- **Breaking:** An entity can have only one `#[primary_key]` field, with or without `migrations`
- **Breaking:** With `migrations` and SQL Server or MySQL enabled, a `String` primary key, foreign key or `unique` column needs `#[canyon_column(length = n)]`
- **Breaking:** With `migrations`, a `foreign_key` must reference a primary key or a unique column. Otherwise the migrations stop before anything is applied ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#foreign-keys))
- **Breaking:** With `migrations`, an entity with a foreign key to a table that isn't a Canyon entity is a compile error
- **Breaking:** With `migrations`, a `foreign_key` field must have the same type (and `length`) as the column it references. Otherwise the migrations stop before anything is applied ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#foreign-keys))
- **Breaking:** `#[canyon_entity]` above `#[derive(...)]` is an error when a field has `#[canyon_column]`, `#[primary_key]` or `#[foreign_key]`: put the derives first
- **Breaking:** `table_name` or `schema` declared twice in `#[canyon_entity]` is an error
- **Breaking:** With `migrations`, `table_name` and `schema` must be valid identifiers, and a generic struct can't be an entity unless it has `#[canyon_crud(maps_to = ...)]`
- **Breaking:** `i16` columns that older versions created as `integer` (PostgreSQL) or `INT` (SQL Server) are changed to `smallint` on the first run ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/upgrading.md#the-first-run-on-an-older-database))
- **Breaking:** SQL Server `time` and `datetime2` columns are created with precision 6. Existing ones with precision 7 are kept
- **Breaking:** Renames are found from the last applied schema (`canyon_schema_snapshot`), not from file paths. The old `canyon_memory` table is read once and left as it is
- `canyon_core::column::NativeColumnType` is `#[non_exhaustive]` (its variants depend on the enabled features): a `match` needs a `_` arm
- `canyon_core::connection::datasources::Migrations` is now `Simple(MigrationsSwitch)` or `Full(MigrationsConfig)`: `Migrations::Enabled` is `Migrations::Simple(MigrationsSwitch::Enabled)`
- With `migrations`, `#[canyon_sql::main]` migrates the datasources with `at_startup` (the default) to the `#[canyon_entity]` structs of its own crate, before the body of `main` ([book](https://github.com/gbm25/canyon-book/blob/main/src/the_migrations.md#which-entities-and-datasources))
- A warning for a `#[canyon_entity]` that isn't migrated goes to stderr when the application has no `tracing` subscriber
- `#[canyon_sql::main]` prints a summary of the startup migrations to stderr when they changed something or have a warning ([book](https://github.com/gbm25/canyon-book/blob/main/src/the_migrations.md#turn-them-on))
- `#[canyon_sql::main]` prints the error and exits with code 1 when Canyon can't start or the migrations fail, instead of panicking
- An error in `canyon.toml` keeps its line and column, but no longer prints the line or the value it read (it can hold a password), also in its `Debug` output
- More than one `#[canyon_entity]` per file is allowed. Two entities can't share a table, and entities declared inside functions can't share a path
- The entities' constraints are checked when the crate compiles, with the limits of every enabled backend: the smallest `length`, key length and `precision` of them apply
- A key of more than one column made in the database that can be longer than the database's index entry stops the migrations before anything runs ([book](https://github.com/gbm25/canyon-book/blob/main/src/migrations/what_canyon_manages.md#limits))

### Deprecated

- `canyon_core::column::ColumnType`: renamed to `NativeColumnType`, so `ColumnType` is only the field type trait. Variant imports (`use ...::ColumnType::*`) need the new name
- `canyon_core::column::ColType`: unused, will be removed

### Removed

- The old migrations engine: `canyon_sql::migrations::{handler, processor}`, `canyon_migrations::migrations`, `QUERIES_TO_EXECUTE`, `CM_QUERIES_TO_EXECUTE`, `save_migrations_query_to_execute`, `canyon_entities::CANYON_REGISTER_ENTITIES` and `canyon_entities::register_types`
- `canyon_macros` doesn't depend on `canyon_core` or `canyon_migrations` anymore; its backend features are plain flags
- `canyon_entities::entity_fields::EntityField::attributes`: the field's Canyon attributes are in `options` (`ColumnOptions`). `EntityField::get_field_type_as_string` is gone too

### Fixed

- `#[primary_key(autoincremental = false)]`, the form the README shows, compiles (the string form `"false"` still works). A `#[primary_key]` with arguments Canyon can't read is an error instead of an autoincremental key
- Doc comments on the fields of an entity compile and stay on the generated struct. The generated `Field`, `FieldValue` and `<Entity>Table` enums get docs, so `#![deny(missing_docs)]` passes
- `cargo test` on a library with public entities no longer fails on the example in the docs of the generated `<Entity>Table` enum
- A field with a raw name (`r#type`) is the column `type` everywhere: in the migrations, the CRUD queries, the field enums and the row mapping
- `count` and `count_with` from `#[derive(Crud)]` compile on an entity with `schema = "..."` again (broken since the CRUD refactor, never released)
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
