//! Unit tests for `binding.rs`. Sibling test file per repo convention
//! (`.rules/rust.md` #4/#5) — loaded via `#[cfg(test)] mod binding_tests;`.

use crate::binding::{bind_pg_value, bind_pk_value, build_pk_map_predicate, BindOptions};
use serde_json::{json, Value};
use std::collections::HashMap;

mod bind_pg_value_tests {
    use super::*;

    #[test]
    fn number_binds_as_bigint_cast() {
        let bound = bind_pg_value(json!(42), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bigint)");
        assert!(bound.param.is_some());
    }

    #[test]
    fn float_number_binds_as_double_precision_cast() {
        let bound = bind_pg_value(json!(1.5), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS double precision)");
    }

    #[test]
    fn bool_binds_natively_without_cast() {
        let bound = bind_pg_value(json!(true), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    #[test]
    fn null_binds_as_inline_keyword_with_no_parameter() {
        let bound = bind_pg_value(json!(null), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "NULL");
        assert!(bound.param.is_none());
    }

    #[test]
    fn array_binds_as_inline_literal_with_no_parameter() {
        let bound = bind_pg_value(json!([1, 2, 3]), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
        assert!(bound.param.is_none());
    }

    #[test]
    fn nested_array_binds_recursively() {
        let bound = bind_pg_value(json!([[1, 2], [3, 4]]), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY[ARRAY[1, 2], ARRAY[3, 4]]");
    }

    #[test]
    fn empty_array_binds_as_quoted_empty_literal_not_array_constructor() {
        // ARRAY[] (an ARRAY constructor with no elements) is only accepted
        // when the target column type is unambiguous -- in many contexts
        // (e.g. plain INSERT ... VALUES) it's a syntax/type error. '{}' is
        // the canonical PostgreSQL empty-array literal the server always
        // accepts. See #86.
        let bound = bind_pg_value(json!([]), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "'{}'");
        assert!(bound.param.is_none());
    }

    #[test]
    fn nested_empty_array_binds_as_quoted_empty_literal_at_every_level() {
        let bound = bind_pg_value(json!([[]]), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY['{}']");
    }

    #[test]
    fn string_array_escapes_single_quotes() {
        let bound = bind_pg_value(json!(["it's", "ok"]), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY['it''s', 'ok']");
    }

    #[test]
    fn object_without_json_column_type_is_rejected() {
        let err = bind_pg_value(json!({"a": 1}), 1, &BindOptions::default()).unwrap_err();
        assert!(err.contains("Cannot bind a JSON object"));
    }

    #[test]
    fn object_with_jsonb_column_type_binds_natively() {
        let options = BindOptions {
            column_type: Some("jsonb"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!({"a": 1}), 1, &options).unwrap();
        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    #[test]
    fn json_string_value_binds_with_jsonb_cast() {
        // A JSON *string* (not object/array) falls through the native JSON
        // binding gate (which only handles non-string values) into the string
        // cascade, where the JSON/JSONB step wraps it in CAST($N AS jsonb)
        // so PostgreSQL parses it as jsonb instead of storing the literal
        // text.  (#220 item 4)
        let options = BindOptions {
            column_type: Some("jsonb"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("{\"a\":1}"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS jsonb)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn json_string_value_binds_with_json_cast_for_json_column() {
        // Same path for a `json` column (not jsonb).
        let options = BindOptions {
            column_type: Some("json"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("\"hello\""), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS json)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn default_sentinel_only_honored_when_allow_default_is_true() {
        let options = BindOptions {
            column_type: None,
            enum_type: None,
            allow_default: true,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("__USE_DEFAULT__"), 1, &options).unwrap();
        assert_eq!(bound.sql, "DEFAULT");
        assert!(bound.param.is_none());
    }

    #[test]
    fn default_sentinel_ignored_on_insert_allow_default_false() {
        let options = BindOptions {
            column_type: None,
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("__USE_DEFAULT__"), 1, &options).unwrap();
        // Falls through to the plain TEXT fallback, not treated as DEFAULT.
        assert_eq!(bound.sql, "$1");
    }

    #[test]
    fn blob_wire_format_decodes_to_bytea_before_other_heuristics() {
        // "yv66vg==" is base64 for [0xCA, 0xFE, 0xBA, 0xBE].
        let bound = bind_pg_value(
            json!("BLOB:4:application/octet-stream:yv66vg=="),
            1,
            &BindOptions::default(),
        )
        .unwrap();
        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    #[test]
    fn enum_column_binds_with_qualified_cast() {
        let options = BindOptions {
            column_type: None,
            enum_type: Some("\"test_schema\".\"mood\""),
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("sad"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS \"test_schema\".\"mood\")");
        assert!(bound.param.is_some());
    }

    #[test]
    fn enum_column_takes_precedence_over_uuid_shape() {
        // A value that happens to look like a UUID must still bind through
        // the enum CAST if the column is an enum — the enum step runs before
        // the UUID-shape heuristic in the cascade.
        let options = BindOptions {
            column_type: None,
            enum_type: Some("\"public\".\"status\""),
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound =
            bind_pg_value(json!("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS \"public\".\"status\")");
    }

    #[test]
    fn boolean_column_accepts_common_truthy_strings() {
        let options = BindOptions {
            column_type: Some("boolean"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        for truthy in ["true", "t", "yes", "y", "on", "1", "TRUE"] {
            let bound = bind_pg_value(json!(truthy), 1, &options).unwrap();
            assert_eq!(bound.sql, "$1", "input: {truthy}");
        }
    }

    #[test]
    fn boolean_column_rejects_invalid_string() {
        let options = BindOptions {
            column_type: Some("boolean"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let err = bind_pg_value(json!("maybe"), 1, &options).unwrap_err();
        assert!(err.contains("boolean"));
    }

    #[test]
    fn integer_column_string_binds_as_bigint_cast() {
        let options = BindOptions {
            column_type: Some("integer"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("42"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bigint)");
    }

    #[test]
    fn integer_column_rejects_non_numeric_string() {
        let options = BindOptions {
            column_type: Some("integer"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let err = bind_pg_value(json!("not-a-number"), 1, &options).unwrap_err();
        assert!(err.contains("integer"));
    }

    #[test]
    fn numeric_column_string_binds_as_numeric_cast() {
        let options = BindOptions {
            column_type: Some("numeric"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("12345.67"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS numeric)");
    }

    /// A 38-digit numeric value that `rust_decimal::Decimal` cannot hold (the
    /// old `s.parse::<Decimal>()` path rejected it) must still bind for the
    /// table-copy write side (#214 item 1). The TEXT+CAST path has no such
    /// ceiling — PostgreSQL parses the full-precision decimal text.
    #[test]
    fn numeric_column_binds_a_38_digit_string_via_text_cast() {
        let options = BindOptions {
            column_type: Some("numeric"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let wide = "12345678901234567890123456789012345678.1234567890";
        let bound = bind_pg_value(json!(wide), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS numeric)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    /// `NaN` (which `Decimal` cannot represent) binds through the TEXT+CAST
    /// path; `CAST('NaN' AS numeric)` is the round-trip pair of `read_rows`'
    /// `numeric::text` `NaN` output.
    #[test]
    fn numeric_column_binds_nan_string() {
        let options = BindOptions {
            column_type: Some("numeric"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("NaN"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS numeric)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    /// `DECIMAL` is an alias for `NUMERIC` and takes the same TEXT+CAST path.
    #[test]
    fn decimal_column_binds_a_wide_string_via_text_cast() {
        let options = BindOptions {
            column_type: Some("decimal"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound =
            bind_pg_value(json!("99999999999999999999999999999999999999"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS numeric)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    /// `looks_like_numeric_literal` must reject non-numeric garbage for a
    /// NUMERIC column (the guard's whole purpose — keeps the PK-path's
    /// client-side rejection) (#214 review finding: this was untested).
    #[test]
    fn numeric_column_rejects_non_numeric_garbage() {
        let options = BindOptions {
            column_type: Some("numeric"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        assert!(bind_pg_value(json!("abc"), 1, &options).is_err());
        assert!(bind_pg_value(json!("1.2.3"), 1, &options).is_err());
        assert!(bind_pg_value(json!("1e"), 1, &options).is_err());
    }

    /// `looks_like_numeric_literal` edge forms that ARE valid numeric
    /// literals and must bind (not be rejected) (#214 review finding).
    #[test]
    fn numeric_column_accepts_edge_form_numeric_literals() {
        let options = BindOptions {
            column_type: Some("numeric"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        // Exponent form.
        assert!(bind_pg_value(json!("1e10"), 1, &options).is_ok());
        assert!(bind_pg_value(json!("1.5e-3"), 1, &options).is_ok());
        // Leading + sign.
        assert!(bind_pg_value(json!("+5"), 1, &options).is_ok());
        // Fraction-only, no integer digits (.5 → valid PostgreSQL numeric).
        assert!(bind_pg_value(json!(".5"), 1, &options).is_ok());
    }

    #[test]
    fn timestamp_column_string_binds_with_timestamp_cast() {
        let options = BindOptions {
            column_type: Some("timestamp"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("2026-01-15 14:30:00"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS timestamp)");
    }

    #[test]
    fn timestamptz_column_string_binds_with_timestamptz_cast() {
        let options = BindOptions {
            column_type: Some("timestamptz"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("2026-01-15 14:30:00+00"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS timestamptz)");
    }

    #[test]
    fn uuid_shaped_string_binds_with_uuid_cast_regardless_of_column_type() {
        let bound = bind_pg_value(
            json!("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            1,
            &BindOptions::default(),
        )
        .unwrap();
        assert_eq!(bound.sql, "CAST($1 AS uuid)");
    }

    #[test]
    fn array_literal_embedded_in_string_is_parsed_as_pg_array() {
        let bound = bind_pg_value(json!("[1,2,3]"), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
        assert!(bound.param.is_none());
    }

    #[test]
    fn empty_array_literal_embedded_in_string_binds_as_quoted_empty_literal() {
        // Same #86 guard, reached via bind_pg_string's inline array-literal
        // parse ("[]") rather than a native JSON array value.
        let bound = bind_pg_value(json!("[]"), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "'{}'");
        assert!(bound.param.is_none());
    }

    #[test]
    fn plain_string_falls_through_to_text_binding() {
        let bound = bind_pg_value(json!("hello world"), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    #[test]
    fn hstore_object_bound_as_value_with_correct_type_name() {
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: Some(16_500),
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!({"key": "value", "other": "thing"}), 1, &options).unwrap();

        assert_eq!(bound.sql, "$1");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type.name(), "hstore");
        assert_eq!(pg_type.oid(), 16_500);
    }

    #[test]
    fn hstore_object_with_null_value_bound_correctly() {
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: Some(16_500),
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!({"key": null}), 1, &options).unwrap();

        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    #[test]
    fn hstore_null_value_stays_sql_null() {
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: Some(16_500),
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(Value::Null, 1, &options).unwrap();

        assert_eq!(bound.sql, "NULL");
        assert!(bound.param.is_none());
    }

    #[test]
    fn hstore_json_encoded_string_is_accepted_as_a_fallback() {
        // The plain-text cell editor doesn't distinguish hstore from other
        // types, so it may round-trip a value as a JSON-encoded string.
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: Some(16_500),
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("{\"key\": \"value\"}"), 1, &options).unwrap();

        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    #[test]
    fn hstore_non_string_value_in_object_returns_clear_error() {
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: Some(16_500),
            char_max_len: None,
            cast_type: None,
        };
        let err = bind_pg_value(json!({"key": 42}), 1, &options).unwrap_err();

        assert!(err.contains("key"));
        assert!(err.contains("string or null"));
    }

    #[test]
    fn hstore_non_object_value_returns_clear_error() {
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: Some(16_500),
            char_max_len: None,
            cast_type: None,
        };
        let err = bind_pg_value(json!(42), 1, &options).unwrap_err();

        assert!(err.contains("JSON object"));
    }

    #[test]
    fn hstore_object_without_resolved_oid_returns_clear_error() {
        let options = BindOptions {
            column_type: Some("hstore"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let err = bind_pg_value(json!({"key": "value"}), 1, &options).unwrap_err();

        assert!(err.contains("hstore"));
    }

    #[test]
    fn vector_column_binds_as_inline_cast_not_array_literal() {
        let options = BindOptions {
            column_type: Some("vector"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("[1,2,3]"), 1, &options).unwrap();

        assert_eq!(bound.sql, "'[1,2,3]'::vector");
        assert!(bound.param.is_none());
    }

    #[test]
    fn halfvec_column_binds_as_inline_cast() {
        let options = BindOptions {
            column_type: Some("halfvec"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("[1,2,3]"), 1, &options).unwrap();

        assert_eq!(bound.sql, "'[1,2,3]'::halfvec");
    }

    #[test]
    fn sparsevec_column_binds_as_inline_cast() {
        let options = BindOptions {
            column_type: Some("sparsevec"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let bound = bind_pg_value(json!("{1:1,3:2}/5"), 1, &options).unwrap();

        assert_eq!(bound.sql, "'{1:1,3:2}/5'::sparsevec");
    }

    #[test]
    fn vector_column_rejects_non_numeric_literal() {
        let options = BindOptions {
            column_type: Some("vector"),
            enum_type: None,
            allow_default: false,
            hstore_oid: None,
            char_max_len: None,
            cast_type: None,
        };
        let err = bind_pg_value(json!("'; DROP TABLE users; --"), 1, &options).unwrap_err();

        assert!(err.contains("Invalid vector value"));
    }

    #[test]
    fn non_vector_column_with_bracket_string_still_binds_as_array_literal() {
        let bound = bind_pg_value(json!("[1,2,3]"), 1, &BindOptions::default()).unwrap();

        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
    }

    #[test]
    fn raw_st_function_call_is_inlined_verbatim_with_no_parameter() {
        let bound = bind_pg_value(
            json!("ST_GeomFromText('POINT(1 2)', 4326)"),
            1,
            &BindOptions::default(),
        )
        .unwrap();

        assert_eq!(bound.sql, "ST_GeomFromText('POINT(1 2)', 4326)");
        assert!(bound.param.is_none());
    }

    #[test]
    fn legacy_geomfromtext_call_is_inlined_verbatim() {
        let bound = bind_pg_value(
            json!("GeomFromText('POINT(1 2)', 4326)"),
            1,
            &BindOptions::default(),
        )
        .unwrap();

        assert_eq!(bound.sql, "GeomFromText('POINT(1 2)', 4326)");
        assert!(bound.param.is_none());
    }

    #[test]
    fn wkt_point_literal_binds_via_st_geomfromtext() {
        let bound = bind_pg_value(json!("POINT(1 2)"), 1, &BindOptions::default()).unwrap();

        assert_eq!(bound.sql, "ST_GeomFromText($1)");
        assert!(bound.param.is_some());
    }

    #[test]
    fn wkt_polygon_literal_binds_via_st_geomfromtext() {
        let bound = bind_pg_value(
            json!("POLYGON((0 0, 1 0, 1 1, 0 1, 0 0))"),
            1,
            &BindOptions::default(),
        )
        .unwrap();

        assert_eq!(bound.sql, "ST_GeomFromText($1)");
    }

    #[test]
    fn plain_text_matching_neither_vector_nor_wkt_falls_through_to_text() {
        let bound = bind_pg_value(json!("hello world"), 1, &BindOptions::default()).unwrap();

        assert_eq!(bound.sql, "$1");
        assert!(bound.param.is_some());
    }

    // -- #220 item 4: explicit CAST for types with no text→type assignment cast --

    #[test]
    fn inet_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("inet"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("192.168.1.1"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS inet)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn cidr_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("cidr"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("10.0.0.0/8"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS cidr)");
    }

    #[test]
    fn xml_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("xml"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("<doc/>"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS xml)");
    }

    #[test]
    fn macaddr_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("macaddr"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("08:00:2b:01:02:03"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS macaddr)");
    }

    #[test]
    fn tsvector_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("tsvector"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("fat cat"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS tsvector)");
    }

    #[test]
    fn range_types_bind_with_explicit_cast() {
        for (ty, cast) in [
            ("int4range", "int4range"),
            ("int8range", "int8range"),
            ("numrange", "numrange"),
            ("tsrange", "tsrange"),
            ("tstzrange", "tstzrange"),
            ("daterange", "daterange"),
        ] {
            let options = BindOptions {
                column_type: Some(ty),
                ..Default::default()
            };
            let bound = bind_pg_value(json!("[1,10)"), 1, &options).unwrap();
            assert_eq!(bound.sql, format!("CAST($1 AS {cast})"), "type: {ty}");
        }
    }

    #[test]
    fn geometric_types_bind_with_explicit_cast() {
        for (ty, cast) in [
            ("point", "point"),
            ("path", "path"),
            ("lseg", "lseg"),
            ("box", "box"),
            ("polygon", "polygon"),
            ("circle", "circle"),
            ("line", "line"),
        ] {
            let options = BindOptions {
                column_type: Some(ty),
                ..Default::default()
            };
            let bound = bind_pg_value(json!("(1,2)"), 1, &options).unwrap();
            assert_eq!(bound.sql, format!("CAST($1 AS {cast})"), "type: {ty}");
        }
    }

    #[test]
    fn bit_types_bind_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("bit"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("10101"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bit)");
    }

    #[test]
    fn varbit_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("varbit"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("10101"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS varbit)");
    }

    // -- Array types needing explicit CAST (udt_name with leading `_`) --

    #[test]
    fn inet_array_column_binds_with_explicit_cast() {
        // After get_column_types_map returns udt_name for arrays, an inet[]
        // column has base_type "_INET" — type_needing_explicit_cast maps the
        // _inet element to "inet", then array_cast_type appends "[]".
        let options = BindOptions {
            column_type: Some("_inet"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("{192.168.1.1,10.0.0.1}"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS inet[])");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn tstzrange_array_column_binds_with_explicit_cast() {
        let options = BindOptions {
            column_type: Some("_tstzrange"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!(r#"{"[2020-01-01,2020-12-31)"}"#), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS tstzrange[])");
    }

    // -- #220 item 4: BLOB decoder guard --

    #[test]
    fn blob_wire_format_not_decoded_for_text_column() {
        // A string matching the BLOB wire format targeting a text column must
        // be treated as a literal text value, not decoded as bytea.
        let options = BindOptions {
            column_type: Some("text"),
            ..Default::default()
        };
        let bound = bind_pg_value(
            json!("BLOB:4:application/octet-stream:yv66vg=="),
            1,
            &options,
        )
        .unwrap();
        // Falls through to the plain TEXT fallback — not decoded as bytea.
        assert_eq!(bound.sql, "$1");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn blob_wire_format_still_decoded_for_bytea_column() {
        // The guard must still allow bytea columns to decode blob wire format.
        let options = BindOptions {
            column_type: Some("bytea"),
            ..Default::default()
        };
        let bound = bind_pg_value(
            json!("BLOB:4:application/octet-stream:yv66vg=="),
            1,
            &options,
        )
        .unwrap();
        assert_eq!(bound.sql, "$1");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::BYTEA);
    }

    #[test]
    fn blob_wire_format_still_decoded_when_column_type_unknown() {
        // Unknown column type (None) still allows blob decoding.
        let bound = bind_pg_value(
            json!("BLOB:4:application/octet-stream:yv66vg=="),
            1,
            &BindOptions::default(),
        )
        .unwrap();
        assert_eq!(bound.sql, "$1");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::BYTEA);
    }

    // -- #220 item 7a: error messages must not contain the bound value --

    #[test]
    fn boolean_error_message_does_not_leak_value() {
        let options = BindOptions {
            column_type: Some("boolean"),
            ..Default::default()
        };
        let err = bind_pg_value(json!("secret_value"), 1, &options).unwrap_err();
        assert!(!err.contains("secret_value"));
        assert!(err.contains("boolean"));
    }

    #[test]
    fn integer_error_message_does_not_leak_value() {
        let options = BindOptions {
            column_type: Some("integer"),
            ..Default::default()
        };
        let err = bind_pg_value(json!("secret_value"), 1, &options).unwrap_err();
        assert!(!err.contains("secret_value"));
        assert!(err.contains("integer"));
    }

    #[test]
    fn numeric_error_message_does_not_leak_value() {
        let options = BindOptions {
            column_type: Some("numeric"),
            ..Default::default()
        };
        let err = bind_pg_value(json!("secret_value"), 1, &options).unwrap_err();
        assert!(!err.contains("secret_value"));
        assert!(err.contains("numeric"));
    }

    #[test]
    fn float_error_message_does_not_leak_value() {
        let options = BindOptions {
            column_type: Some("double precision"),
            ..Default::default()
        };
        let err = bind_pg_value(json!("secret_value"), 1, &options).unwrap_err();
        assert!(!err.contains("secret_value"));
        assert!(err.contains("float"));
    }

    // -- #222: Value::Array wrapped in CAST for known array column types --

    #[test]
    fn array_value_wraps_in_cast_when_column_type_is_timestamptz_array() {
        let options = BindOptions {
            column_type: Some("_timestamptz"),
            ..Default::default()
        };
        let bound = bind_pg_value(
            json!(["2026-01-15 14:30:00+00", "2026-01-16 08:00:00+00"]),
            1,
            &options,
        )
        .unwrap();
        assert_eq!(
            bound.sql,
            "CAST(ARRAY['2026-01-15 14:30:00+00', '2026-01-16 08:00:00+00'] AS timestamptz[])"
        );
        assert!(bound.param.is_none());
    }

    #[test]
    fn array_value_wraps_in_cast_when_column_type_is_uuid_array() {
        let options = BindOptions {
            column_type: Some("_uuid"),
            ..Default::default()
        };
        let bound =
            bind_pg_value(json!(["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"]), 1, &options).unwrap();
        assert_eq!(
            bound.sql,
            "CAST(ARRAY['a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'] AS uuid[])"
        );
    }

    #[test]
    fn array_value_wraps_in_cast_when_column_type_is_numeric_array() {
        let options = BindOptions {
            column_type: Some("_numeric"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!([1, 2, 3]), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST(ARRAY[1, 2, 3] AS numeric[])");
    }

    #[test]
    fn array_value_wraps_in_cast_when_column_type_is_int4_array() {
        let options = BindOptions {
            column_type: Some("_int4"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!([1, 2, 3]), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST(ARRAY[1, 2, 3] AS int4[])");
    }

    #[test]
    fn array_value_wraps_in_cast_when_column_type_is_text_array() {
        let options = BindOptions {
            column_type: Some("_text"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!(["a", "b"]), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST(ARRAY['a', 'b'] AS text[])");
    }

    #[test]
    fn array_value_no_cast_when_column_type_is_unknown() {
        let bound = bind_pg_value(json!([1, 2, 3]), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
        assert!(bound.param.is_none());
    }

    #[test]
    fn array_value_no_cast_when_column_type_is_not_an_array() {
        let options = BindOptions {
            column_type: Some("text"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!([1, 2, 3]), 1, &options).unwrap();
        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
    }

    #[test]
    fn empty_array_value_wraps_in_cast_when_column_type_is_known() {
        let options = BindOptions {
            column_type: Some("_timestamptz"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!([]), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST('{}' AS timestamptz[])");
    }

    #[test]
    fn nested_array_value_wraps_in_cast_when_column_type_is_known() {
        let options = BindOptions {
            column_type: Some("_int4"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!([[1, 2], [3, 4]]), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST(ARRAY[ARRAY[1, 2], ARRAY[3, 4]] AS int4[])");
    }

    // -- #222: bit(n) CAST includes the length from char_max_len --

    #[test]
    fn bit_column_with_char_max_len_casts_with_length() {
        let options = BindOptions {
            column_type: Some("bit"),
            char_max_len: Some(5),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("10101"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bit(5))");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn varbit_column_with_char_max_len_casts_with_length() {
        let options = BindOptions {
            column_type: Some("varbit"),
            char_max_len: Some(8),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("10101"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS varbit(8))");
    }

    #[test]
    fn bit_column_without_char_max_len_falls_back_to_bare_cast() {
        let options = BindOptions {
            column_type: Some("bit"),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("1"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bit)");
    }

    #[test]
    fn bit_column_with_zero_char_max_len_falls_back_to_bare_cast() {
        let options = BindOptions {
            column_type: Some("bit"),
            char_max_len: Some(0),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("1"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bit)");
    }

    #[test]
    fn bit_varying_column_with_char_max_len_casts_with_length() {
        let options = BindOptions {
            column_type: Some("bit varying"),
            char_max_len: Some(4),
            ..Default::default()
        };
        let bound = bind_pg_value(json!("1010"), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS varbit(4))");
    }
}

mod bind_pk_value_tests {
    use super::*;

    #[test]
    fn real_aliases_cast_integer_and_fractional_row_identities_to_real() {
        for column_type in ["real", "FLOAT4", " REAL "] {
            for (value, cast) in [
                (json!(1), "bigint"),
                (json!(89.9), "double precision"),
                (json!("89.9"), "double precision"),
            ] {
                let bound = bind_pk_value(&value, 2, Some(column_type)).unwrap();
                assert_eq!(bound.sql, format!("CAST(CAST($2 AS {cast}) AS real)"));
            }
        }
        let bound = bind_pk_value(&json!("89.9"), 2, Some("double precision")).unwrap();
        assert_eq!(bound.sql, "CAST($2 AS double precision)");
    }

    #[test]
    fn integer_pk_binds_as_bigint_cast() {
        let bound = bind_pk_value(&json!(42), 1, None).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bigint)");
    }

    #[test]
    fn uuid_string_pk_binds_natively_when_column_type_confirmed_uuid() {
        let bound = bind_pk_value(
            &json!("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            1,
            Some("uuid"),
        )
        .unwrap();
        assert_eq!(bound.sql, "$1");
    }

    #[test]
    fn uuid_shaped_string_pk_binds_as_text_when_column_type_is_not_uuid() {
        // Stricter than the general bind_pg_value cascade: a uuid-*shaped*
        // string targeting a confirmed non-uuid column must bind as TEXT.
        let bound = bind_pk_value(
            &json!("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            1,
            Some("varchar"),
        )
        .unwrap();
        assert_eq!(bound.sql, "$1");
        // (still bound as TEXT — no CAST — since the column type is known
        // and confirmed not to be uuid)
    }

    #[test]
    fn integer_shaped_string_pk_binds_as_bigint_when_column_type_confirmed_integer() {
        let bound = bind_pk_value(&json!("42"), 1, Some("integer")).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bigint)");
    }

    // A PK value's column type is `None` for two reasons: a genuinely
    // unknown/unresolvable column, or (on a keyless table) a text column
    // whose value merely looks numeric. Small integer strings round-trip
    // fine as plain JSON numbers, so treating a small integer-*shaped*
    // string as evidence of an integer column — regardless of type — risks
    // casting a `"42"` in a text/varchar PK to bigint, which trips
    // SQLSTATE 42883 ("operator does not exist: character varying =
    // bigint") against the real column. Only bind through the bigint cast
    // when the string is outside JavaScript's safe-integer range (where a
    // large bigint necessarily arrived as a JSON string in the first
    // place, since a plain JSON number would have lost precision).
    // Mirrors the builtin driver's `build_pk_predicate`, which gates this
    // branch on `parse_unsafe_bigint_string` (#80).

    #[test]
    fn small_integer_shaped_string_pk_binds_as_text_when_column_type_unknown() {
        let bound = bind_pk_value(&json!("42"), 1, None).unwrap();
        assert_eq!(
            bound.sql, "$1",
            "a small int-shaped string with an unresolved column type must \
             bind as TEXT, not be coerced to bigint — it may target a text \
             column holding a numeric-looking value"
        );
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn unsafe_range_integer_string_pk_still_casts_to_bigint_when_column_type_unknown() {
        // 2^53, one past JS_MAX_SAFE_INTEGER (2^53 - 1) — genuinely a
        // large bigint that arrived as a string to preserve precision.
        let unsafe_range_value = "9007199254740992";
        let bound = bind_pk_value(&json!(unsafe_range_value), 1, None).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS bigint)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::INT8);
    }

    #[test]
    fn plain_string_pk_falls_back_to_text() {
        let bound = bind_pk_value(&json!("abc"), 1, None).unwrap();
        assert_eq!(bound.sql, "$1");
    }

    #[test]
    fn object_pk_is_rejected() {
        let err = bind_pk_value(&json!({"a": 1}), 1, None).unwrap_err();
        assert!(err.contains("Unsupported PK type"));
    }

    // Keyless tables identify rows by every column, so the WHERE predicate
    // can target numeric/temporal columns whose values arrive as JSON
    // strings (numeric serializes as string to preserve arbitrary
    // precision). Ported from the builtin driver's parity fix
    // (TabularisDB/tabularis#618): a plain TEXT bind trips SQLSTATE 42883,
    // "operator does not exist: numeric = text". These mirror #618's own
    // test cases for `build_pk_predicate`, adapted to `bind_pk_value`'s
    // signature.

    #[test]
    fn numeric_column_string_value_casts_to_numeric() {
        // After the always-TEXT+CAST fix (#214 review), small numerics bind the
        // exact string as Type::TEXT (not Type::NUMERIC via Decimal) — avoiding
        // Decimal's silent rounding on high-scale values. The SQL is the same.
        let bound = bind_pk_value(&json!("1500.00"), 2, Some("numeric")).unwrap();
        assert_eq!(bound.sql, "CAST($2 AS numeric)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn double_precision_column_string_value_casts_to_double() {
        let bound = bind_pk_value(&json!("1.5"), 1, Some("double precision")).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS double precision)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::FLOAT8);
    }

    #[test]
    fn numeric_column_unparsable_string_is_rejected() {
        assert!(bind_pk_value(&json!("abc"), 1, Some("numeric")).is_err());
    }

    #[test]
    fn timestamp_column_string_value_casts_through_text() {
        let bound = bind_pk_value(
            &json!("2024-05-01 10:30:00"),
            3,
            Some("timestamp without time zone"),
        )
        .unwrap();
        assert_eq!(bound.sql, "CAST($3 AS timestamp)");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::TEXT);
    }

    // Keyless tables identify rows by every column, so a `pk_map` entry can
    // legitimately be `null` (a column whose value is NULL). `= NULL` never
    // matches in SQL — the predicate must be `IS NULL`, and no parameter is
    // bound so the placeholder index is not consumed. Mirrors the builtin
    // driver's `build_pk_predicate` `Null` arm
    // (`TabularisDB/tabularis` `binding.rs`).

    #[test]
    fn null_pk_binds_as_is_null() {
        let bound = bind_pk_value(&Value::Null, 1, None).unwrap();
        assert_eq!(bound.sql, "IS NULL");
        assert!(
            bound.param.is_none(),
            "IS NULL must bind no parameter so the placeholder index is not consumed"
        );
    }

    // A boolean PK value (a table keyed by a boolean column) must bind
    // natively as BOOL, not fall through to the "Unsupported PK type" error.
    // Mirrors the builtin driver's `build_pk_predicate` `Bool` arm
    // (`TabularisDB/tabularis` `binding.rs`).

    #[test]
    fn bool_pk_binds_natively_as_bool() {
        let bound = bind_pk_value(&json!(true), 1, None).unwrap();
        assert_eq!(bound.sql, "$1");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::BOOL);
    }

    #[test]
    fn false_pk_binds_natively_as_bool() {
        let bound = bind_pk_value(&json!(false), 3, None).unwrap();
        assert_eq!(bound.sql, "$3");
        let (_, pg_type) = bound.param.unwrap();
        assert_eq!(pg_type, tokio_postgres::types::Type::BOOL);
    }
}

mod build_pk_map_predicate_tests {
    use super::*;

    fn empty_types() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn null_pk_entry_emits_is_null_predicate_without_consuming_placeholder() {
        // A keyless-table row with a NULL column: `{"a": 1, "b": null}` must
        // produce `"a" = CAST($1 AS bigint) AND "b" IS NULL` with exactly one
        // parameter. The builtin builds this; the plugin previously errored
        // with "Unsupported PK type" (#78).
        let mut pk_map = serde_json::Map::new();
        pk_map.insert("a".to_string(), json!(1));
        pk_map.insert("b".to_string(), Value::Null);
        let types = empty_types();

        let (predicate, params) = build_pk_map_predicate(&pk_map, &types, 1).unwrap();

        // Keys are sorted alphabetically: "a" before "b". The number binds as
        // a bigint cast (one param); the null binds as `IS NULL` (no param).
        assert_eq!(predicate, r#""a" = CAST($1 AS bigint) AND "b" IS NULL"#);
        assert_eq!(params.len(), 1, "IS NULL must not consume a placeholder");
    }

    #[test]
    fn null_pk_entry_alone_emits_is_null_with_no_parameters() {
        let mut pk_map = serde_json::Map::new();
        pk_map.insert("nullable_col".to_string(), Value::Null);

        let (predicate, params) = build_pk_map_predicate(&pk_map, &empty_types(), 1).unwrap();

        assert_eq!(predicate, r#""nullable_col" IS NULL"#);
        assert!(params.is_empty(), "IS NULL binds no parameters");
    }

    #[test]
    fn bool_pk_entry_emits_native_bool_equality() {
        // A table keyed by a boolean column: `{"flag": true}` must produce
        // `"flag" = $1` bound as BOOL, not error with "Unsupported PK type"
        // (#79).
        let mut pk_map = serde_json::Map::new();
        pk_map.insert("flag".to_string(), json!(true));

        let (predicate, params) = build_pk_map_predicate(&pk_map, &empty_types(), 1).unwrap();

        assert_eq!(predicate, r#""flag" = $1"#);
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].1, tokio_postgres::types::Type::BOOL);
    }

    #[test]
    fn empty_pk_map_is_rejected_instead_of_building_malformed_sql() {
        // Without this guard, an empty pk_map produces an empty predicate
        // string ("", []), which callers splice into "... WHERE " — a
        // trailing WHERE with nothing after it. The builtin rejects this
        // explicitly rather than letting a malformed query reach the server
        // (#81).
        let pk_map = serde_json::Map::new();

        let err = build_pk_map_predicate(&pk_map, &empty_types(), 1).unwrap_err();

        assert_eq!(err, "pk_map must not be empty");
    }
}

// --- #225: last-resort CAST to the column's own type, jsonb[] objects ---
mod cast_type_fallback_tests {
    use super::*;

    fn opts<'a>(column_type: &'a str, cast_type: &'a str) -> BindOptions<'a> {
        BindOptions {
            column_type: Some(column_type),
            cast_type: Some(cast_type),
            ..BindOptions::default()
        }
    }

    #[test]
    fn composite_text_casts_to_the_composite_type() {
        // read_rows returns a composite as its `::text`; binding it as TEXT
        // would fail (no assignment cast), so it goes through the type.
        let bound =
            bind_pg_value(json!("(1,2)"), 3, &opts("point2d", r#"public.point2d"#)).unwrap();
        assert_eq!(bound.sql, "CAST($3 AS public.point2d)");
        assert_eq!(bound.param.unwrap().1, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn array_text_with_lower_bounds_casts_to_the_array_type() {
        let bound =
            bind_pg_value(json!("[2:3]={1,2}"), 1, &opts("_int4", "pg_catalog._int4")).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS pg_catalog._int4)");
    }

    #[test]
    fn text_family_columns_still_bind_plain_text() {
        for ty in ["text", "character varying", "character", "citext"] {
            let bound = bind_pg_value(json!("(1,2)"), 1, &opts(ty, "pg_catalog.text")).unwrap();
            assert_eq!(bound.sql, "$1", "{ty}");
        }
    }

    #[test]
    fn json_array_shaped_text_into_a_text_column_is_stored_as_is() {
        // A text cell holding `[1,2,3]` must not be rewritten to the array
        // literal `{1,2,3}` on its way into a text column (#225 retest).
        for ty in ["text", "character varying", "character", "citext"] {
            for s in ["[1,2,3]", "[]", r#"["a","b"]"#, "[1, 2]"] {
                let bound = bind_pg_value(json!(s), 1, &opts(ty, "pg_catalog.text")).unwrap();
                assert_eq!(bound.sql, "$1", "{ty} {s}");
            }
        }
    }

    #[test]
    fn json_array_shaped_text_still_becomes_an_array_for_array_or_unknown_columns() {
        let bound = bind_pg_value(json!("[1,2,3]"), 1, &opts("_int4", "pg_catalog._int4")).unwrap();
        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
        let bound = bind_pg_value(json!("[1,2,3]"), 1, &BindOptions::default()).unwrap();
        assert_eq!(bound.sql, "ARRAY[1, 2, 3]");
    }

    #[test]
    fn shape_guesses_do_not_apply_to_text_columns() {
        // An md5 hash is not a uuid, `POINT(1 2)` is not WKT and `ST_Pete (x)`
        // is not SQL in a text column: each is stored as is (#225 review).
        for s in [
            "5d41402abc4b2a76b9719d911017c592",
            "POINT(1 2)",
            "ST_Petersburg (Russia)",
        ] {
            let bound = bind_pg_value(json!(s), 1, &opts("text", "pg_catalog.text")).unwrap();
            assert_eq!(bound.sql, "$1", "{s}");
        }
    }

    #[test]
    fn shape_guesses_still_apply_to_unknown_column_types() {
        let none = BindOptions::default();
        let uuid = bind_pg_value(json!("5d41402abc4b2a76b9719d911017c592"), 1, &none).unwrap();
        assert_eq!(uuid.sql, "CAST($1 AS uuid)");
        let wkt = bind_pg_value(json!("POINT(1 2)"), 1, &none).unwrap();
        assert_eq!(wkt.sql, "ST_GeomFromText($1)");
    }

    #[test]
    fn a_user_defined_range_with_array_shaped_text_casts_to_the_range() {
        // `[1.5,2.5]` parses as JSON, but it is a range's text, not an array.
        let bound = bind_pg_value(
            json!("[1.5,2.5]"),
            1,
            &opts("floatrange", "public.floatrange"),
        )
        .unwrap();
        assert_eq!(bound.sql, "CAST($1 AS public.floatrange)");
    }

    #[test]
    fn a_bytea_column_rejects_strings_that_are_not_the_blob_wire_format() {
        // Cast to bytea, these would store the string's own bytes (#225 review).
        for s in [
            "BLOB_FILE_REF:10:application/octet-stream:/tmp/x.bin",
            "BLOB:3:application/octet-stream:@@@notbase64@@@",
            "plain text",
        ] {
            let err = bind_pg_value(json!(s), 1, &opts("bytea", "pg_catalog.bytea")).unwrap_err();
            assert!(err.contains("bytea column"), "{s}: {err}");
        }
        let ok = bind_pg_value(
            json!("BLOB:3:application/octet-stream:AAEC"),
            1,
            &opts("bytea", "pg_catalog.bytea"),
        )
        .unwrap();
        assert_eq!(ok.param.unwrap().1, tokio_postgres::types::Type::BYTEA);
    }

    #[test]
    fn hstore_text_casts_to_the_hstore_type() {
        let options = BindOptions {
            column_type: Some("hstore"),
            cast_type: Some("public.hstore"),
            hstore_oid: Some(16_500),
            ..BindOptions::default()
        };
        let bound = bind_pg_value(json!(r#""a"=>"1", "b"=>NULL"#), 1, &options).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS public.hstore)");
        assert_eq!(bound.param.unwrap().1, tokio_postgres::types::Type::TEXT);
    }

    #[test]
    fn earlier_cascade_steps_win_over_the_fallback() {
        // A typed step that already handles the column type is unchanged.
        let bound = bind_pg_value(json!("10.0.0.1"), 1, &opts("inet", "pg_catalog.inet")).unwrap();
        assert_eq!(bound.sql, "CAST($1 AS inet)");
        let bound = bind_pg_value(
            json!("1 year 2 mons"),
            1,
            &opts("interval", r#"pg_catalog."interval""#),
        )
        .unwrap();
        assert_eq!(bound.sql, "CAST($1 AS interval)");
    }

    #[test]
    fn without_a_cast_type_the_text_fallback_is_unchanged() {
        let options = BindOptions {
            column_type: Some("point2d"),
            ..BindOptions::default()
        };
        let bound = bind_pg_value(json!("(1,2)"), 1, &options).unwrap();
        assert_eq!(bound.sql, "$1");
    }

    #[test]
    fn jsonb_array_of_objects_binds_each_object_as_json_text() {
        let bound = bind_pg_value(
            json!([{"a": 1}, {"b": "it's"}]),
            1,
            &opts("_jsonb", "pg_catalog._jsonb"),
        )
        .unwrap();
        assert_eq!(
            bound.sql,
            r#"CAST(ARRAY['{"a":1}', '{"b":"it''s"}'] AS jsonb[])"#
        );
        assert!(bound.param.is_none());
    }
}
