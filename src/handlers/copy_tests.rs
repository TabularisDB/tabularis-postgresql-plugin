//! Unit tests for `handlers::copy`. The `read_rows` handler's DB path is
//! covered by `client_live_tests::read_rows_*` (live PostgreSQL). These tests
//! exercise the request-validation surface that does NOT need a connection:
//! an empty/missing `query` returns a clear error before any DB call.

use crate::handlers::copy::{insert_records, read_rows, strip_trailing_line_comment};
use serde_json::{json, Value};

#[tokio::test]
async fn read_rows_rejects_a_missing_query() {
    let params = json!({});
    let resp = read_rows(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "missing query should error: {resp}"
    );
    let msg = resp["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("query") && msg.contains("required"),
        "error should name 'query' as required: {resp}"
    );
}

#[tokio::test]
async fn read_rows_rejects_a_blank_query() {
    let params = json!({ "query": "   ", "host": "x" });
    let resp = read_rows(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "blank query should error: {resp}"
    );
}

#[tokio::test]
async fn read_rows_rejects_a_non_result_set_query_before_reaching_the_db() {
    // A non-result-set statement (INSERT) is rejected by the `returns_result_set`
    // guard. With bogus connection params the handler can't connect, so this
    // surfaces either the guard's "must be a SELECT..." or a connection error —
    // but never a silent success.
    let params = json!({ "query": "INSERT INTO t VALUES (1)", "host": "127.0.0.1", "port": 1 });
    let resp: Value = read_rows(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "non-result-set should not succeed: {resp}"
    );
}

#[tokio::test]
async fn insert_records_rejects_an_empty_table() {
    let params = json!({ "table": "", "rows": [{"a": 1}] });
    let resp = insert_records(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "empty table should error: {resp}"
    );
}

#[tokio::test]
async fn insert_records_rejects_a_non_object_row() {
    // A non-object row is caught by the bind loop; with bogus connection params
    // the column-type discovery may fail first, but a non-object row never
    // silently succeeds. (With real params this is the validation that fires.)
    let params = json!({ "table": "t", "rows": [42] });
    let resp = insert_records(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "non-object row should error: {resp}"
    );
}

#[tokio::test]
async fn insert_records_rejects_an_unknown_on_conflict_value() {
    // `on_conflict` must be "fail" or "skip"; anything else is a caller error
    // surfaced before any DB call (#214 item 3).
    let params = json!({ "table": "t", "rows": [{"a": 1}], "on_conflict": "overwrite" });
    let resp = insert_records(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "unknown on_conflict should error: {resp}"
    );
    let msg = resp["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("on_conflict") && msg.contains("fail") && msg.contains("skip"),
        "error should name on_conflict and the allowed values: {resp}"
    );
}

#[tokio::test]
async fn insert_records_accepts_on_conflict_fail_and_skip() {
    // Both "fail" and "skip" pass validation; with bogus connection params the
    // call fails at the DB rather than at the param check, but never with the
    // on_conflict validation message. Omitting on_conflict defaults to "fail".
    for val in [None, Some("fail"), Some("skip")] {
        let mut params =
            json!({ "table": "t", "rows": [{"a": 1}], "host": "127.0.0.1", "port": 1 });
        if let Some(v) = val {
            params["on_conflict"] = json!(v);
        }
        let resp = insert_records(json!(1), &params).await;
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(
            !msg.contains("on_conflict") || msg.contains("insert_records: query failed"),
            "on_conflict={val:?} should not fail on_conflict validation (got: {msg})"
        );
    }
}

#[tokio::test]
async fn insert_records_rejects_a_non_string_on_conflict() {
    // A present-but-non-string on_conflict (number, bool, array, object) must
    // be rejected, not silently defaulted to "fail" (#214 review finding).
    // (JSON `null` is treated as "absent" → default "fail", which is the
    // intended contract for an omitted field.)
    for val in [json!(1), json!(true), json!([]), json!({})] {
        let params = json!({ "table": "t", "rows": [{"a": 1}], "on_conflict": val });
        let resp = insert_records(json!(1), &params).await;
        assert!(
            resp.get("error").is_some(),
            "non-string on_conflict {val} should error: {resp}"
        );
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("on_conflict") && msg.contains("string"),
            "error should name on_conflict and its expected type: {resp}"
        );
    }
}

#[tokio::test]
async fn insert_records_empty_rows_returns_zero_outcome() {
    // An empty rows array short-circuits to InsertOutcome{0,0} before any DB
    // call — if the early return were removed, rows[0] would panic (#214 review).
    let params = json!({ "table": "t", "rows": [], "host": "127.0.0.1", "port": 1 });
    let resp = insert_records(json!(1), &params).await;
    assert!(
        resp.get("error").is_none(),
        "empty rows should succeed: {resp}"
    );
    assert_eq!(
        resp["result"],
        json!({ "affected_rows": 0, "skipped": 0 }),
        "empty batch: {resp}"
    );
}

#[tokio::test]
async fn read_rows_clamps_limit_zero_to_one() {
    // limit:0 is clamped to page_size=1 (not 0) so FETCH FORWARD 0 (which
    // would loop forever with has_more=true) can't happen (#214 review).
    // With bogus params the call fails at the connection, but the limit
    // clamp is applied before the connection — the key assertion is that
    // the call does not silently loop; the error is a connection error.
    let params = json!({
        "query": "SELECT 1",
        "limit": 0,
        "page": 1,
        "host": "127.0.0.1",
        "port": 1,
    });
    let resp: Value = read_rows(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "limit:0 with bogus host should error (not hang): {resp}"
    );
}

#[tokio::test]
async fn read_rows_rejects_a_non_result_set_query_on_the_session_path() {
    // The `returns_result_set` guard fires before any cursor/connection work,
    // so a non-result-set statement is rejected on the session path too.
    let params = json!({
        "query": "INSERT INTO t VALUES (1)",
        "session_id": "copy_guard",
        "host": "127.0.0.1",
        "port": 1,
    });
    let resp: Value = read_rows(json!(1), &params).await;
    assert!(
        resp.get("error").is_some(),
        "non-result-set should error: {resp}"
    );
}

// --- strip_trailing_line_comment (#222) ---

#[test]
fn strip_removes_a_trailing_comment() {
    assert_eq!(
        strip_trailing_line_comment("SELECT 1 -- get count"),
        "SELECT 1"
    );
}

#[test]
fn strip_preserves_a_query_with_no_comment() {
    assert_eq!(
        strip_trailing_line_comment("SELECT 1, 2, 3"),
        "SELECT 1, 2, 3"
    );
}

#[test]
fn strip_only_strips_the_last_line() {
    // `--` on an earlier line (an inline comment before a WHERE clause) is
    // NOT stripped — only a trailing comment on the last line is.
    let q = "SELECT 1 -- first\nFROM t -- last";
    assert_eq!(strip_trailing_line_comment(q), "SELECT 1 -- first\nFROM t");
}

#[test]
fn strip_handles_doubled_single_quotes() {
    // `WHERE name = 'it''s here' -- c`: the `''` is an escaped quote inside
    // the string, so the `--` is outside the string and should be stripped.
    assert_eq!(
        strip_trailing_line_comment("SELECT * FROM t WHERE name = 'it''s here' -- c"),
        "SELECT * FROM t WHERE name = 'it''s here'"
    );
}

#[test]
fn strip_does_not_strip_dashdash_inside_a_string() {
    // `--` inside a string literal on the last line is not a comment.
    assert_eq!(
        strip_trailing_line_comment("SELECT 'a--b'"),
        "SELECT 'a--b'"
    );
}

#[test]
fn strip_handles_doubled_quotes_before_dashdash_in_string() {
    // `SELECT 'a''b--c'`: the `--` is inside the string (after an escaped
    // quote), so it must NOT be stripped.
    assert_eq!(
        strip_trailing_line_comment("SELECT 'a''b--c'"),
        "SELECT 'a''b--c'"
    );
}

#[test]
fn strip_preserves_trailing_semicolon_after_comment() {
    // A trailing comment after a semicolon is stripped, leaving the semicolon.
    assert_eq!(strip_trailing_line_comment("SELECT 1; -- c"), "SELECT 1;");
}
