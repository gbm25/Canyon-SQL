use std::path::PathBuf;
use std::process::{Command, Output};

const COMMON: &str = "postgres,migrations";

/// `features: None` is the fixture crate's default (`postgres`). Every set shares one target dir:
/// Cargo keeps a variant of each dependency per feature set side by side.
fn check_fixture_with(binary: &str, features: Option<&str>) -> Output {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_dir = manifest_dir.parent().unwrap();

    let mut command = Command::new(env!("CARGO"));
    command.args([
        "check",
        "--quiet",
        "--manifest-path",
        "ui/Cargo.toml",
        "--bin",
        binary,
    ]);
    if let Some(features) = features {
        command.args(["--no-default-features", "--features", features]);
    }
    command
        .current_dir(&manifest_dir)
        .env(
            "CARGO_TARGET_DIR",
            workspace_dir.join("target/compile-tests"),
        )
        .output()
        .expect("failed to invoke Cargo for a compile-test fixture")
}

fn check_fixture(binary: &str) -> Output {
    check_fixture_with(binary, None)
}

fn assert_compiles_with(binary: &str, features: &str) {
    assert_output_compiles(binary, check_fixture_with(binary, Some(features)));
}

fn assert_compiles(binary: &str) {
    assert_output_compiles(binary, check_fixture(binary));
}

fn assert_output_compiles(binary: &str, output: Output) {
    assert!(
        output.status.success(),
        "fixture `{binary}` failed to compile:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_compile_error_with(binary: &str, features: &str, expected_diagnostics: &[&str]) {
    assert_output_error(
        binary,
        check_fixture_with(binary, Some(features)),
        expected_diagnostics,
    );
}

fn assert_compile_error(binary: &str, expected_diagnostics: &[&str]) {
    assert_output_error(binary, check_fixture(binary), expected_diagnostics);
}

fn assert_output_error(binary: &str, output: Output, expected_diagnostics: &[&str]) {
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "fixture `{binary}` unexpectedly compiled:\n{stderr}"
    );
    for diagnostic in expected_diagnostics {
        assert!(
            stderr.contains(diagnostic),
            "fixture `{binary}` did not emit `{diagnostic}`:\n{stderr}"
        );
    }
}

#[test]
fn generated_relationship_methods_are_inherent() {
    assert_compiles("inherent_relationship_methods");
}

#[test]
fn multiple_fields_derives_can_share_a_module() {
    assert_compiles("multiple_fields_same_module");
}

#[test]
fn entity_above_the_derives_is_rejected() {
    assert_compile_error(
        "entity_above_derive",
        &["put `#[derive(...)]` above `#[canyon_entity]`"],
    );
}

#[test]
fn doc_comments_on_entity_fields_are_kept() {
    assert_compiles("documented_fields");
}

#[test]
fn runtime_entity_operations_can_be_derived_selectively() {
    assert_compiles("selective_entity_operations");
}

#[test]
fn runtime_entity_operations_reject_the_wrong_entity_type() {
    assert_compile_error(
        "runtime_entity_type_mismatch",
        &[
            "mismatched types",
            "expected `&mut User`",
            "found `&mut Team`",
        ],
    );
}

#[test]
fn derives_reject_unnamed_entities_with_a_clear_diagnostic() {
    assert_compile_error(
        "unnamed_entity",
        &["Canyon derives require a struct with named fields"],
    );
}

#[test]
fn relationships_reject_missing_referenced_fields() {
    assert_compile_error(
        "invalid_foreign_field",
        &["no field `missing` on type `&Team`"],
    );
}

#[test]
fn relationships_do_not_ignore_malformed_annotations() {
    assert_compile_error(
        "malformed_foreign_key",
        &["Expected a typed foreign-key reference such as `Team::id`"],
    );
    let stderr =
        String::from_utf8_lossy(&check_fixture("malformed_foreign_key").stderr).into_owned();
    assert_eq!(
        stderr
            .matches("Expected a typed foreign-key reference such as `Team::id`")
            .count(),
        1,
        "one error per mistake:\n{stderr}"
    );
}

// Entity checks. `migrations` generates them; the backend features set the limits.

#[test]
fn unsupported_field_types_are_rejected() {
    assert_compile_error_with(
        "unsupported_type",
        COMMON,
        &[
            "`u64` can't be the type of a Canyon entity field",
            "u64 has no column type",
            "src/bin/unsupported_type.rs:8:",
        ],
    );
}

#[test]
fn autoincrement_needs_an_integer_key() {
    assert_compile_error_with(
        "autoincrement_on_string",
        COMMON,
        &[
            "`primary_key` with autoincrement needs an integer field",
            "src/bin/autoincrement_on_string.rs:7:",
        ],
    );
}

#[test]
fn length_only_applies_to_text() {
    assert_compile_error_with(
        "length_on_int",
        COMMON,
        &[
            "`length` only applies to text fields",
            "src/bin/length_on_int.rs:8:",
        ],
    );
}

#[test]
fn precision_only_applies_to_time_types() {
    assert_compile_error_with(
        "precision_on_string",
        COMMON,
        &[
            "`precision` only applies to time and timestamp fields",
            "src/bin/precision_on_string.rs:8:",
        ],
    );
}

#[test]
fn table_names_must_be_valid_identifiers() {
    assert_compile_error_with(
        "bad_identifier",
        COMMON,
        &["`a-b` is not a valid name", "src/bin/bad_identifier.rs:4:"],
    );
}

#[test]
fn schema_names_must_be_valid_identifiers() {
    assert_compile_error_with(
        "bad_schema",
        COMMON,
        &[
            "`my-schema` is not a valid name",
            "src/bin/bad_schema.rs:4:",
        ],
    );
}

#[test]
fn entity_keys_cannot_be_repeated() {
    assert_compile_error_with(
        "duplicate_table_name_key",
        COMMON,
        &[
            "`table_name` is declared twice",
            "src/bin/duplicate_table_name_key.rs:4:",
        ],
    );
}

#[test]
fn unknown_column_options_suggest_the_closest() {
    assert_compile_error_with(
        "unknown_option",
        COMMON,
        &[
            "unknown `canyon_column` option `lenght`, did you mean `length`?",
            "src/bin/unknown_option.rs:8:",
        ],
    );
}

#[test]
fn keys_are_their_own_attributes() {
    assert_compile_error_with(
        "key_in_canyon_column",
        COMMON,
        &[
            "keys aren't `canyon_column` options: use `#[primary_key]`",
            "src/bin/key_in_canyon_column.rs:6:",
        ],
    );
}

#[test]
fn foreign_keys_must_point_at_an_entity() {
    assert_compile_error_with(
        "fk_to_non_entity",
        COMMON,
        &[
            "`NotAnEntity` isn't a Canyon table",
            "only `#[canyon_entity]` structs without `#[canyon_crud(maps_to = …)]` are tables",
            "src/bin/fk_to_non_entity.rs:13:",
        ],
    );
}

#[test]
fn foreign_keys_must_point_at_an_existing_field() {
    assert_compile_error_with(
        "fk_missing_field",
        COMMON,
        &[
            "no field `missing` on type `&Team`",
            "src/bin/fk_missing_field.rs:15:",
        ],
    );
}

#[test]
fn primary_keys_cannot_be_optional() {
    assert_compile_error_with(
        "option_primary_key",
        COMMON,
        &[
            "a primary key can't be `Option`",
            "src/bin/option_primary_key.rs:7:",
        ],
    );
}

#[test]
fn one_primary_key_field_per_entity() {
    assert_compile_error_with(
        "two_primary_keys",
        COMMON,
        &[
            "Canyon supports one primary key field per entity",
            "src/bin/two_primary_keys.rs:8:",
        ],
    );
    assert_compile_error(
        "two_primary_keys",
        &[
            "Canyon supports one primary key field per entity",
            "src/bin/two_primary_keys.rs:8:",
        ],
    );
}

#[test]
fn tables_cannot_be_generic() {
    assert_compile_error_with(
        "generic_entity",
        COMMON,
        &[
            "a table can't be generic: add `#[canyon_crud(maps_to = …)]`",
            "src/bin/generic_entity.rs:5:",
        ],
    );
}

#[test]
fn key_attributes_mix_with_column_options() {
    assert_compiles_with("key_attributes", COMMON);
    assert_compiles("key_attributes");
}

#[test]
fn documented_fields_pass_the_entity_checks() {
    assert_compiles_with("documented_fields", COMMON);
}

#[test]
fn adapters_with_maps_to_pass_the_entity_checks() {
    assert_compiles_with("selective_entity_operations", COMMON);
}

#[test]
fn text_keys_need_a_length_where_the_backend_requires_it() {
    assert_compiles_with("text_key_without_length", COMMON);
    assert_compile_error_with(
        "text_key_without_length",
        "mssql,migrations",
        &[
            "a text key needs #[canyon_column(length = n)] on SQL Server",
            "src/bin/text_key_without_length.rs:7:",
        ],
    );
}

#[test]
fn precision_is_limited_per_backend() {
    assert_compile_error_with(
        "precision_7",
        COMMON,
        &[
            "`precision` is limited to 6 on PostgreSQL",
            "src/bin/precision_7.rs:8:",
        ],
    );
    assert_compiles_with("precision_7", "mssql,migrations");
}

#[test]
fn text_key_length_has_the_smallest_limit_of_the_enabled_backends() {
    assert_compile_error_with(
        "key_length_500",
        "postgres,mssql,mysql,migrations",
        &[
            "text keys are limited to 450 characters on SQL Server",
            "src/bin/key_length_500.rs:7:",
        ],
    );
}

#[test]
fn length_has_the_smallest_limit_of_the_enabled_backends() {
    assert_compile_error_with(
        "length_5000",
        "postgres,mssql,mysql,migrations",
        &[
            "`length` is limited to 4000 on SQL Server; use String without length",
            "src/bin/length_5000.rs:8:",
        ],
    );
    // MySQL alone takes it (16383)
    assert_compiles_with("length_5000", "mysql,migrations");
}

#[test]
fn entity_sets_compile_with_and_without_migrations() {
    assert_compiles_with("entities_set", "postgres");
    assert_compiles_with("entities_set", COMMON);
}

#[test]
fn entity_sets_reject_unknown_types_in_both_modes() {
    for features in ["postgres", COMMON] {
        assert_compile_error_with(
            "entities_typo",
            features,
            &[
                "cannot find type `Usr` in this scope",
                "src/bin/entities_typo.rs:10:",
            ],
        );
    }
}

#[test]
fn entity_sets_reject_adapters() {
    assert_compile_error_with(
        "entities_adapter",
        COMMON,
        &[
            "`InsertUser` isn't a Canyon table",
            "src/bin/entities_adapter.rs:21:",
        ],
    );
    assert_compiles_with("entities_adapter", "postgres");
}

#[test]
fn unique_takes_no_value() {
    for features in ["postgres", COMMON] {
        assert_compile_error_with(
            "unique_with_value",
            features,
            &[
                "`unique` takes no value: use `unique`",
                "src/bin/unique_with_value.rs:8:",
            ],
        );
    }
}

#[test]
fn unique_is_refused_on_a_primary_key() {
    assert_compile_error_with(
        "unique_on_primary_key",
        COMMON,
        &[
            "a primary key is already unique: remove `unique`",
            "src/bin/unique_on_primary_key.rs:7:",
        ],
    );
}

#[test]
fn unique_text_columns_need_a_length_where_the_backend_requires_it() {
    assert_compiles_with("unique_text_without_length", COMMON);
    assert_compile_error_with(
        "unique_text_without_length",
        "mssql,migrations",
        &[
            "a text key needs #[canyon_column(length = n)] on SQL Server",
            "src/bin/unique_text_without_length.rs:9:",
        ],
    );
}

#[test]
fn unique_cannot_be_optional() {
    for features in [COMMON, "mssql,migrations"] {
        assert_compile_error_with(
            "unique_on_option",
            features,
            &[
                "`unique` can't be on an `Option` field yet",
                "src/bin/unique_on_option.rs:9:",
            ],
        );
    }
}

#[test]
fn crud_derives_on_entities_with_a_schema() {
    assert_compiles("crud_with_schema");
    for features in [
        COMMON,
        "mssql",
        "mysql",
        "mssql,migrations",
        "mysql,migrations",
    ] {
        assert_compiles_with("crud_with_schema", features);
    }
}
