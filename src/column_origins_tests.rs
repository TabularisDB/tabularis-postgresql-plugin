//! Unit tests for [`crate::column_origins`]. The catalog lookup itself is
//! covered by `tests/live_db.rs`.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::column_origins::{
    build_column_sources, insert_column_sources, lookup_keys, lookup_sql, ResolvedOrigin,
};

fn resolved() -> HashMap<(u32, i16), ResolvedOrigin> {
    let origin = |table: &str, column: &str| ResolvedOrigin {
        schema: "public".into(),
        table: table.into(),
        column: column.into(),
    };
    HashMap::from([
        ((16384, 1), origin("orders", "id")),
        ((16390, 2), origin("customers", "name")),
    ])
}

#[test]
fn lookup_keys_skips_expressions_and_system_columns_and_dedupes() {
    let origins = vec![
        (Some(16384), Some(1)),
        (Some(16384), Some(1)),
        (Some(0), Some(0)),
        (None, None),
        (Some(16384), Some(-1)),
        (Some(16384), Some(0)),
        (Some(16390), Some(2)),
    ];
    assert_eq!(lookup_keys(&origins), vec![(16384, 1), (16390, 2)]);
}

#[test]
fn lookup_sql_lists_every_key_as_a_typed_literal() {
    let sql = lookup_sql(&[(16384, 1), (16390, 2)]);
    assert!(
        sql.contains("(VALUES (16384::oid, 1::int2), (16390::oid, 2::int2)) AS k(oid, attnum)"),
        "{sql}"
    );
    assert!(sql.contains("NOT a.attisdropped"));
    assert!(
        !sql.contains('$'),
        "no placeholders: the unnamed-statement path sends no typed parameters"
    );
}

#[test]
fn join_columns_map_to_their_tables_and_expressions_to_null() {
    let origins = vec![
        (Some(16384), Some(1)),
        (Some(16390), Some(2)),
        (Some(0), Some(0)),
    ];
    let sources = build_column_sources(&origins, &resolved()).expect("resolved");
    assert_eq!(
        serde_json::Value::Array(sources),
        json!([
            {"schema": "public", "table": "orders", "column": "id"},
            {"schema": "public", "table": "customers", "column": "name"},
            null
        ])
    );
}

#[test]
fn the_original_column_name_is_reported_not_the_label() {
    // `SELECT id AS order_id` has the same origin as `SELECT id`.
    let sources = build_column_sources(&[(Some(16384), Some(1))], &resolved()).unwrap();
    assert_eq!(sources[0]["column"], "id");
}

#[test]
fn an_unresolved_origin_is_null_and_nothing_resolved_leaves_the_field_out() {
    let partly = build_column_sources(
        &[(Some(16384), Some(1)), (Some(99999), Some(1))],
        &resolved(),
    )
    .unwrap();
    assert_eq!(partly[1], json!(null));
    assert!(build_column_sources(&[(Some(99999), Some(1))], &resolved()).is_none());
    assert!(build_column_sources(&[(Some(0), Some(0))], &resolved()).is_none());
    assert!(build_column_sources(&[], &resolved()).is_none());
}

/// The rows can be the whole of a large result, so the field is added to the
/// object that holds them rather than to a copy (#252).
#[test]
fn the_field_is_added_without_copying_the_rows() {
    let rows = |result: &Value| result["rows"].as_array().unwrap().as_ptr();
    let mut result = json!({ "columns": ["id"], "rows": [[1], [2]] });
    let before = rows(&result);
    insert_column_sources(&mut result, &[(Some(16384), Some(1))], &resolved());
    assert_eq!(rows(&result), before);
    assert_eq!(
        result["column_sources"],
        json!([{"schema": "public", "table": "orders", "column": "id"}])
    );

    // Nothing to report: the field stays away.
    let mut literal = json!({ "columns": ["one"], "rows": [[1]] });
    insert_column_sources(&mut literal, &[(None, None)], &resolved());
    assert!(literal.get("column_sources").is_none(), "{literal}");
}
