# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Year format is defined as: `YYYY-m-d`

## [Unreleased]

### Added

- `#[canyon_column(...)]` on entity fields, with `length`, `precision` and `unique`. Keys are still declared with `#[primary_key]` and `#[foreign_key(references = ...)]`, and a field can have both: `#[primary_key(autoincremental = false)] #[canyon_column(length = 100)]`
- `#[canyon_column(unique)]`: migrations create a UNIQUE constraint on that column (named `<table>_<column>_ukey`), and drop it when the attribute goes. Canyon owns every UNIQUE whose name ends in `_ukey`: one made by hand with that suffix is dropped too when no field declares it. Any other UNIQUE made by hand is adopted and kept, unless its column is dropped. `unique` on an `Option` field, on a primary key or with a value is a compile error
- `ColumnType` and `SqlType` in `canyon_sql::core`: the column type each Rust field type maps to
- `QueryParameter` for `Option<i16>` and `Option<bool>`
- `migrations` table in `canyon.toml` for a datasource, with `enabled`, `at_startup`, `allow_destructive`, `rebuild_confirm_rows` and `lock_timeout_secs`. `migrations = 'enabled'` keeps working; an unknown key in the table is an error. `at_startup = false` skips the migrations when the application starts
- `canyon_migration_history` table: one row per migration statement. When a statement fails, `error` keeps Canyon's message and the database's error code (SQLSTATE on PostgreSQL, error number on SQL Server and MySQL), never the database's own text
- Migrations on MySQL
- Table and column renames without annotations. A table is matched by its struct first (module path and name), then by its table name, then by shared columns. Two structs that swap their `table_name` stop with a conflict instead of trading rows, and so does a new struct taking a table name another struct gives up, until you say which struct the table belongs to. Moving a struct to another module (or renaming the crate) and changing its `table_name` in the same run is only found by shared columns: do it in two runs. If too few columns are shared, the old table is still in the database and a new entity table that isn't there yet shares a column with it besides the key, the migrations stop before any change instead of creating the new table empty and leaving the rows in the old one: do it in two runs. Removing an entity and adding one that shares no column with it just works. Share entities between programs through a library crate, so each program sees the same path
- Migrations handle entities with `schema = "…"`: the schema is created if missing, and changing it moves the table
- Migrations can change a table that has foreign keys from other schemas or from tables that aren't entities. They drop and add those keys back around the change. When a key has options Canyon doesn't model (`ON DELETE CASCADE`, for example) and would be lost, the migrations stop with a conflict before anything runs. On SQL Server and MySQL Canyon only sees the foreign keys of tables its login has a right on (`SELECT` is enough), so give it at least that on every table with a foreign key to the application's tables
- On MySQL the migrations also read `information_schema.INNODB_FOREIGN` when the login may (any login on 8.0.16, `PROCESS` on newer servers). A foreign key of a table the login has no right on that the plan would break stops the plan with a conflict before anything runs; the message says to drop that key by hand around the run, or how to let Canyon see and handle it. Without `PROCESS` (or on a server without that table) the run goes on as before, and when the plan changes something such a key could block, the plan report gets a warning that those keys weren't checked and what lets Canyon check them: `SELECT` on the tables with those keys, or another login with `PROCESS` for the migrations (only `SELECT` on a server without that table). Any other error reading it stops the run
- When a run fails on MySQL, Canyon adds back every foreign key it dropped in that run before returning the error, also the ones the plan drops for good (the next run drops those again), unless every step of the plan ran and only Canyon's own write after them failed. A key the plan drops for good that has options Canyon doesn't write (`ON DELETE CASCADE`) isn't added back. Each key added back gets a row in `canyon_migration_history`, and the error lists the keys that came back and, for each one that didn't, why: the next run adds it back, it has to be added by hand (with the SQL), or its table or column is gone
- Run the migrations on demand with a flag on the program built with `#[canyon_sql::main]`: `--canyon-plan` prints what would change, `--canyon-run` applies it, `--canyon-interactive` asks the open questions (renames, changes that lose data) on the terminal and applies. Canyon does the step on every datasource with migrations enabled, `at_startup` or not, and exits before the body of `main` runs. For example `cargo run -- --canyon-plan`. Exit codes: `--canyon-plan` 0, also with conflicts, and 1 when Canyon can't start, the entities are wrong or a database can't be read; `--canyon-run` and `--canyon-interactive` 0 when done, 1 when the migrations stop. Every argument starting with `--canyon-` is Canyon's: an unknown one exits with code 2, with the flag it's close to (``Did you mean `--canyon-plan`?``) or the list of flags. When the migrations stop on a question, the message says to run the app with `--canyon-interactive`; with a conflict `--canyon-plan` prints `Plan for datasource …: 1 conflict to solve before running.` and the list; aborting `--canyon-interactive` (`a`, or a closed input) prints `Aborted: nothing was applied.`

### Changed

- **Breaking:** Migrations run when the program starts, against the real database, not when it's built. Building doesn't need a database anymore
- **Breaking:** With `migrations`, an entity field must have a supported column type: `bool`, `i16`, `i32`, `i64`, `String`, `NaiveDate`, `NaiveTime`, `NaiveDateTime` and `Option` of them. It's a compile error otherwise: use `i64` instead of an unsigned integer
- **Breaking:** With `migrations`, a primary key with autoincrement must be an integer field. A `String` key needs `#[primary_key(autoincremental = false)]`. A primary key can't be `Option`
- **Breaking:** An entity can have only one `#[primary_key]` field, with or without `migrations`: the CRUD operations use one key. Two of them used to compile, and CRUD took the first
- **Breaking:** With `migrations` and SQL Server or MySQL enabled, a `String` primary key, foreign key or `unique` column needs `#[canyon_column(length = n)]`
- **Breaking:** With `migrations`, a `foreign_key` must reference the other entity's primary key, a field marked `#[canyon_column(unique)]`, or a column with a UNIQUE constraint in the database. On MySQL any unique index counts; on PostgreSQL and SQL Server only a constraint does, so make a `CREATE UNIQUE INDEX` a constraint. Otherwise the migrations stop with a conflict and nothing is applied
- **Breaking:** With `migrations`, an entity with a foreign key to a table that isn't a Canyon entity is a compile error
- **Breaking:** With `migrations`, a `foreign_key` field must have the same type (and `length`) as the column it references, `i64` to an `i64` key for example. Otherwise the migrations stop with a conflict that names both types as Canyon writes them for that database (`integer`, `nvarchar(50)`, `tinyint(1)`), with their Rust types, and what to change (``Change `team_id` to `i64`.``, with the `length` or `precision` the other column needs); nothing is applied
- **Breaking:** `#[canyon_entity]` above `#[derive(...)]` is an error when a field has `#[canyon_column]`, `#[primary_key]` or `#[foreign_key]`: put the derives first
- **Breaking:** `table_name` or `schema` declared twice in `#[canyon_entity]` is an error
- **Breaking:** With `migrations`, `table_name` and `schema` must be valid identifiers, and a generic struct can't be an entity unless it has `#[canyon_crud(maps_to = ...)]`
- **Breaking:** `i16` columns that older Canyon versions created as `integer` (PostgreSQL) or `INT` (SQL Server) are changed to `smallint` on the first run, because the drivers can't read or write an `i16` from a wider column. If a value doesn't fit, the migrations stop with a conflict
- **Breaking:** SQL Server `time` and `datetime2` columns are created with precision 6. Existing ones with precision 7 are kept
- **Breaking:** Renames are found from the last applied schema, not from file paths. `canyon_memory` is replaced by `canyon_schema_snapshot`: the old table is read once and left as it is
- `canyon_core::column::NativeColumnType` is `#[non_exhaustive]` (its variants depend on the enabled features): a `match` needs a `_` arm
- `canyon_core::connection::datasources::Migrations` is now `Simple(MigrationsSwitch)` or `Full(MigrationsConfig)`: `Migrations::Enabled` is `Migrations::Simple(MigrationsSwitch::Enabled)`
- With `migrations`, `#[canyon_sql::main]` migrates the datasources with `at_startup` (the default) to the `#[canyon_entity]` structs of its own crate, before the body of `main`. Entities of other crates aren't migrated there. With no entities the migrations stop with an error. The migration lock is only taken when a database isn't up to date, so instances that start at once don't wait for each other
- A warning for a `#[canyon_entity]` that isn't migrated goes to stderr when the application has no `tracing` subscriber
- When the startup migrations changed something or have a warning, `#[canyon_sql::main]` prints their summary to stderr: it migrates before `main`'s body, so a `tracing` subscriber set there isn't there yet. An up to date start prints nothing
- `#[canyon_sql::main]` prints the error and exits with code 1 when Canyon can't start or the migrations fail, instead of panicking
- An error in `canyon.toml` keeps its line and column, but no longer prints the quoted line or the value it read, which can hold a password. Its `Debug` output doesn't print the file either
- More than one `#[canyon_entity]` per file is allowed. Two entities can't share a table, and entities declared inside functions can't share a path
- The entities' constraints are checked when the crate compiles, with the limits of every enabled backend: the smallest `length`, key length and `precision` of them apply
- A key of more than one column that can be longer than the database's index entry stops the migrations with a conflict before anything runs: 3072 bytes on MySQL (4 per character), 900 for a primary key and 1700 for a UNIQUE on SQL Server (2 per character). Entities only declare one-column keys, so this is about keys made in the database

### Deprecated

- `canyon_core::column::ColumnType`: renamed to `NativeColumnType`, so `ColumnType` is only the field type trait. Variant imports (`use ...::ColumnType::*`) need the new name
- `canyon_core::column::ColType`: unused, will be removed

### Removed

- The old migrations engine: `canyon_sql::migrations::{handler, processor}`, `canyon_migrations::migrations`, `QUERIES_TO_EXECUTE`, `CM_QUERIES_TO_EXECUTE`, `save_migrations_query_to_execute`, `canyon_entities::CANYON_REGISTER_ENTITIES` and `canyon_entities::register_types`
- `canyon_macros` doesn't depend on `canyon_core` or `canyon_migrations` anymore; its backend features are plain flags
- `canyon_entities::entity_fields::EntityField::attributes`: the field's Canyon attributes are in `options` (`ColumnOptions`). `EntityField::get_field_type_as_string` is gone too

### Fixed

- `#[primary_key(autoincremental = false)]`, the form the README shows, compiles. The string form (`"false"`) still works. A `#[primary_key]` with arguments Canyon can't read is an error instead of an autoincremental key
- Doc comments on the fields of an entity compile, and they stay on the generated struct. The variants of the generated `Field`, `FieldValue` and `<Entity>Table` enums get a short doc, so `#![deny(missing_docs)]` passes
- `cargo test` on a library with public entities no longer fails on the example in the docs of the generated `<Entity>Table` enum
- A field with a raw name (`r#type`) is the column `type` everywhere: in the migrations, the CRUD queries, the field enums and the row mapping
- `count` and `count_with` from `#[derive(Crud)]` compile on an entity with `schema = "..."` again (broken since the CRUD refactor, never released)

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
