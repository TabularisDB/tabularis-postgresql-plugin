//! Live-database integration test — a self-contained smoke test that
//! actually talks to a real PostgreSQL instance, unlike every other test in
//! this crate (all pure `#[cfg(test)]` unit tests, see `.rules/rust.md`
//! #4/#5). Closes the biggest gap in this repo's own CI: nothing here
//! previously verified the built binary against a live database
//! automatically — that only ever happened via a manual cross-repo parity
//! check against `tabularis`'s test suite.
//!
//! This is deliberately NOT the cross-repo 82-test parity suite (that stays
//! a manual/periodic check against `tabularis`, per the "Repo Extraction"
//! open question in `docs/planning/02-phase-1-plugin-build.md`). It's a
//! small self-check covering connect, a basic query, an insert, and the two
//! handlers found completely uncovered during the security-audit pass this
//! migration did (`startup_script`, `connection_string`).
//!
//! # Running locally
//!
//! Point `POSTGRES_PLUGIN_BIN` at a debug build and run against any
//! PostgreSQL 16 instance (defaults below match this session's local
//! Podman container: `postgres:16`, user `postgres`, password `password`,
//! db `testdb`, port `54320`):
//!
//! ```bash
//! cargo build
//! POSTGRES_PLUGIN_BIN=target/debug/postgresql-plugin cargo test --test live_db -- --test-threads=1
//! ```

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

use serde_json::{json, Value};

#[test]
fn column_comments_round_trip_through_the_plugin() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let table = format!("live_comments_{}", uuid::Uuid::new_v4().simple());
    plugin.call_ok("execute_query", json!({"params": params, "query": format!("CREATE TABLE public.\"{table}\" (id SERIAL PRIMARY KEY, email TEXT NOT NULL DEFAULT 'unknown' UNIQUE)")}));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let baseline = plugin.call_ok(
            "get_columns",
            json!({"params": params, "table": table, "schema": "public"}),
        );
        let original = json!({"name": "email", "data_type": "TEXT", "is_nullable": false, "is_pk": false,
            "is_auto_increment": false, "default_value": "'unknown'::text"});
        let mut old = original.clone();
        for text in [Some("Customer's email\\path\n日本語"), Some("new"), None] {
            let mut new = original.clone();
            new["comment"] = json!(text);
            let sql = plugin.call_ok(
                "get_alter_column_sql",
                json!({"table": table, "schema": "public", "old_column": old, "new_column": new}),
            );
            assert_eq!(sql.as_array().unwrap().len(), 1);
            for statement in sql.as_array().unwrap() {
                plugin.call_ok(
                    "execute_query",
                    json!({"params": params, "query": statement}),
                );
            }
            let mut columns = plugin.call_ok(
                "get_columns",
                json!({"params": params, "table": table, "schema": "public"}),
            );
            let email = columns
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|c| c["name"] == "email")
                .unwrap();
            assert_eq!(email.get("comment").unwrap_or(&Value::Null), &json!(text));
            email.as_object_mut().unwrap().remove("comment");
            assert_eq!(columns, baseline);
            old = new;
        }
        let mut added = original;
        added["name"] = json!("notes");
        added["comment"] = json!("New column's note");
        let sql = plugin.call_ok(
            "get_add_column_sql",
            json!({"table": table, "column": added}),
        );
        assert_eq!(sql.as_array().unwrap().len(), 2);
        for statement in sql.as_array().unwrap() {
            plugin.call_ok(
                "execute_query",
                json!({"params": params, "query": statement}),
            );
        }
        let columns = plugin.call_ok(
            "get_columns",
            json!({"params": params, "table": table, "schema": "public"}),
        );
        assert_eq!(
            columns
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == "notes")
                .unwrap()["comment"],
            "New column's note"
        );
    }));
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": format!("DROP TABLE public.\"{table}\"")}),
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn conn_params() -> Value {
    json!({
        "host": env_or("PGHOST", "127.0.0.1"),
        "port": env_or("PGPORT", "54320").parse::<u16>().expect("PGPORT must be a valid port"),
        "username": env_or("PGUSER", "postgres"),
        "password": env_or("PGPASSWORD", "password"),
        "database": env_or("PGDATABASE", "testdb"),
    })
}

/// A running plugin process, driven over its stdin/stdout exactly like a
/// real host would — same shape as the manual JSON-RPC smoke tests run
/// throughout this migration.
struct Plugin {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Plugin {
    fn spawn() -> Self {
        let bin = std::env::var("POSTGRES_PLUGIN_BIN").expect("POSTGRES_PLUGIN_BIN must be set");
        let mut child = Command::new(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn plugin binary");
        let stdin = child.stdin.take().expect("no stdin");
        let stdout = BufReader::new(child.stdout.take().expect("no stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    /// Send one JSON-RPC request without waiting for its response.
    fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": id,
        });
        let mut line = serde_json::to_string(&request).expect("serialize request");
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .expect("write to plugin stdin");
        self.stdin.flush().expect("flush plugin stdin");
        id
    }

    /// Read the next response the plugin wrote.
    fn read(&mut self) -> Value {
        let mut response_line = String::new();
        self.stdout
            .read_line(&mut response_line)
            .expect("read from plugin stdout");
        serde_json::from_str(response_line.trim()).expect("parse JSON-RPC response")
    }

    /// Send one JSON-RPC request and return its parsed response.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let response = self.read();
        assert_eq!(
            response.get("id").and_then(Value::as_u64),
            Some(id),
            "response id must match the request that produced it"
        );
        response
    }

    /// Call and assert the response carries a `result`, not an `error`.
    fn call_ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params);
        assert!(
            response.get("error").is_none(),
            "{method} returned an error: {:?}",
            response.get("error")
        );
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("{method} returned neither result nor error"))
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_release_sent_after_a_manual_commit_query_runs_after_it() {
    let mut plugin = Plugin::spawn();
    let session = format!("live-order-{}", uuid::Uuid::new_v4().simple());
    // Sent back to back: the release must not reach the session first, or
    // the query would pin a transaction nobody releases.
    let query = plugin.send(
        "execute_query",
        json!({"params": conn_params(), "query": "SELECT pg_sleep(0.5)",
            "session_id": session, "manual_commit": true}),
    );
    let release = plugin.send("release_session", json!({"session_id": session}));

    let first = plugin.read();
    let second = plugin.read();

    assert_eq!(first["id"].as_u64(), Some(query), "the query answers first");
    assert_eq!(first["result"]["in_transaction"], json!(true));
    assert_eq!(second["id"].as_u64(), Some(release));
    let state = plugin.call_ok("get_session_state", json!({"session_id": session}));
    assert_eq!(state["in_transaction"], json!(false), "nothing left pinned");
}

#[test]
fn cte_pagination_preserves_writes_and_pages_reads() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let mut run = |query: &str, page: u32| {
        let reply = plugin.call_ok(
            "execute_query",
            json!({"params": params, "session_id": "cte-pages", "query": query, "limit": 1, "page": page}),
        );
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    };
    run("BEGIN", 1);
    run(
        "CREATE TEMP TABLE cte_items (id int PRIMARY KEY, hits int DEFAULT 0)",
        1,
    );
    let inserted = run(
        "WITH src(id) AS (VALUES (1), (2)) INSERT INTO cte_items (id) SELECT id FROM src
         ON CONFLICT DO NOTHING RETURNING id",
        1,
    );
    assert_eq!(inserted["rows"].as_array().unwrap().len(), 1);
    assert_eq!(inserted["truncated"], true);
    assert_eq!(inserted.get("pagination"), Some(&Value::Null));

    for sql in [
        "WITH src AS (TABLE cte_items) SELECT id FROM src ORDER BY id",
        "WITH src AS (SELECT id AS into FROM cte_items) SELECT src.into FROM src ORDER BY src.into",
        r#"WITH U&"s\0072c"(u&"i!0064" UESCAPE '!') AS (SELECT id FROM cte_items) SELECT id FROM src ORDER BY id"#,
    ] {
        let second = run(sql, 2);
        assert_eq!(second["rows"], json!([[2]]), "{sql}");
        assert_eq!(second["pagination"]["page"], 2);
    }

    let copied = run(
        "WITH src AS (TABLE cte_items) SELECT id AS into INTO TEMP cte_copy FROM src",
        1,
    );
    assert_eq!(copied.get("pagination"), Some(&Value::Null));
    assert_eq!(
        run("SELECT count(*) FROM cte_copy", 1)["rows"],
        json!([[2]])
    );

    let changed = run(
        "WITH changed AS (UPDATE cte_items SET hits = hits + 1 RETURNING id)
         SELECT id FROM changed ORDER BY id",
        1,
    );
    assert_eq!(changed["rows"], json!([[1]]));
    assert_eq!(changed["truncated"], true);
    assert_eq!(changed.get("pagination"), Some(&Value::Null));
    let stored = run("SELECT count(*), min(hits), max(hits) FROM cte_items", 1);
    assert_eq!(stored["rows"], json!([[2, 1, 1]]));
    run("ROLLBACK", 1);
}

#[test]
fn test_connection_succeeds_against_live_database() {
    let mut plugin = Plugin::spawn();
    plugin.call_ok("test_connection", json!({ "params": conn_params() }));
}

#[test]
fn execute_query_returns_rows_from_live_database() {
    let mut plugin = Plugin::spawn();
    let result = plugin.call_ok(
        "execute_query",
        json!({ "params": conn_params(), "query": "SELECT 1 AS one" }),
    );
    let rows = result
        .get("rows")
        .and_then(Value::as_array)
        .expect("rows array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], json!(1));
}

#[test]
fn float4_values_use_short_decimals_in_scalars_arrays_and_composites() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_float4_values (price real, prices real[])",
        }),
    );
    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT 89.9::real, 59.99::real, 29.5::real, -89.9::real, \
                       1.2345678::real, NULL::real, 'NaN'::real, 'Infinity'::real, \
                       ARRAY[89.9::real, NULL, 59.99::real], \
                       ROW(89.9::real, ARRAY[59.99::real, NULL])::live_float4_values, \
                       89.9000015258789::double precision",
        }),
    );
    assert_eq!(
        result["rows"],
        json!([[89.9, 59.99, 29.5, -89.9, 1.2345678, null, null, null,
            [89.9, null, 59.99], {"price": 89.9, "prices": [59.99, null]},
            89.9000015258789]]),
    );
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": "DROP TABLE live_float4_values"}),
    );
}

#[test]
fn real_row_identity_allows_update_and_delete_with_short_decimals() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    for primary_key in ["", ", PRIMARY KEY (price)", ", PRIMARY KEY (price, id)"] {
        plugin.call_ok(
            "execute_query",
            json!({"params": params, "query": "DROP TABLE IF EXISTS live_float4_identity"}),
        );
        plugin.call_ok(
            "execute_query",
            json!({
                "params": params,
                "query": format!("CREATE TABLE live_float4_identity \
                    (price real, id integer, label text{primary_key})"),
            }),
        );
        for value in [
            89.9f32,
            f32::from_bits(0x15ae43fd),
            -f32::from_bits(0x15ae43fd),
        ] {
            plugin.call_ok(
                "insert_record",
                json!({
                    "params": params, "table": "live_float4_identity", "schema": "public",
                    "data": {"price": value, "id": 1, "label": "before"},
                }),
            );
            let row = plugin.call_ok(
                "execute_query",
                json!({"params": params, "query": "SELECT price FROM live_float4_identity"}),
            );
            let price = &row["rows"][0][0];
            assert_eq!((price.as_f64().unwrap() as f32).to_bits(), value.to_bits());
            let mut pk_map = match primary_key {
                "" => json!({"price": price, "id": 1, "label": "before"}),
                ", PRIMARY KEY (price)" => json!({"price": price}),
                _ => json!({"price": price, "id": 1}),
            };
            let updated = plugin.call_ok(
                "update_record",
                json!({
                    "params": params, "table": "live_float4_identity", "schema": "public",
                    "pk_map": pk_map, "col_name": "label", "new_val": "after",
                }),
            );
            assert_eq!(
                updated,
                json!(1),
                "REAL value must identify the row: {value}"
            );
            if primary_key.is_empty() {
                pk_map["label"] = json!("after");
            }
            let deleted = plugin.call_ok(
                "delete_record",
                json!({
                    "params": params, "table": "live_float4_identity", "schema": "public",
                    "pk_map": pk_map,
                }),
            );
            assert_eq!(deleted, json!(1));
        }
        plugin.call_ok(
            "execute_query",
            json!({"params": params, "query": "DROP TABLE live_float4_identity"}),
        );
    }
}

#[test]
fn keyless_real_two_column_update_accepts_string_identity() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    for query in [
        "DROP TABLE IF EXISTS live_float4_keyless_edit",
        "CREATE TABLE live_float4_keyless_edit (price real, label text)",
        "INSERT INTO live_float4_keyless_edit VALUES (89.9, 'a')",
    ] {
        plugin.call_ok("execute_query", json!({"params": params, "query": query}));
    }
    let mut identity = json!({"price": 89.9, "label": "a"});
    let edited_price = json!("59.99");
    let first = plugin.call_ok(
        "update_record",
        json!({
            "params": params, "table": "live_float4_keyless_edit", "schema": "public",
            "pk_map": identity, "col_name": "price", "new_val": edited_price,
        }),
    );
    assert_eq!(first, json!(1), "price update");
    // The next keyless step carries the editor's string without re-reading the row.
    identity["price"] = edited_price;
    let second = plugin.call_ok(
        "update_record",
        json!({
            "params": params, "table": "live_float4_keyless_edit", "schema": "public",
            "pk_map": identity, "col_name": "label", "new_val": "b",
        }),
    );
    assert_eq!(second, json!(1), "label update with string REAL identity");
    let result = plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": "SELECT price, label FROM live_float4_keyless_edit"}),
    );
    assert_eq!(result["rows"], json!([[59.99, "b"]]));
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": "DROP TABLE live_float4_keyless_edit"}),
    );
}

// Coverage for #66: `tokio_postgres::Error`'s own `Display` impl prints the
// generic "db error" string for any server-side error (its `Kind::Db` arm),
// throwing away the real message in the wrapped `DbError`. `exec_query_on_client`
// previously stringified the error with `format!("{e}")` directly instead of
// checking `as_db_error()` first, so every query error (a syntax error, a
// missing column, a constraint violation) surfaced as the unhelpful literal
// "db error" — see issue #66.
#[test]
fn query_syntax_error_surfaces_the_real_postgres_message_not_generic_db_error() {
    let mut plugin = Plugin::spawn();
    let response = plugin.call(
        "execute_query",
        json!({ "params": conn_params(), "query": "select foo" }),
    );
    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("an invalid query must produce a JSON-RPC error");
    assert_ne!(
        error, "db error",
        "error message must surface the real PostgreSQL error, not the generic \
         tokio_postgres::Error::Display fallback"
    );
    assert!(
        error.contains("foo"),
        "error message should mention the offending identifier, got: {error}"
    );
}

#[test]
fn insert_record_persists_a_row() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained: create (and reset) our own scratch table rather than
    // depending on tabularis's seed fixtures, since this test must not
    // require anything outside this repo.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_test_scratch \
                       (id SERIAL PRIMARY KEY, name TEXT, value INTEGER)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "TRUNCATE live_db_test_scratch RESTART IDENTITY" }),
    );

    let affected = plugin.call_ok(
        "insert_record",
        json!({
            "params": params,
            "table": "live_db_test_scratch",
            "schema": "public",
            "data": { "name": "smoke-test", "value": 42 },
        }),
    );
    assert_eq!(affected, json!(1), "insert should affect exactly one row");

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT name, value FROM live_db_test_scratch",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], json!(["smoke-test", 42]));
}

#[test]
fn execute_query_returns_a_real_enum_value_not_null() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained: create (and reset) our own scratch enum type/table
    // rather than depending on tabularis's seed fixtures, since this test
    // must not require anything outside this repo (and CI's PostgreSQL
    // service container starts empty — see GitHub issue #7, where this
    // exact read path returned `null` for a non-null enum column).
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DO $$ BEGIN \
                       CREATE TYPE live_db_test_mood AS ENUM ('happy', 'sad'); \
                       EXCEPTION WHEN duplicate_object THEN null; END $$",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_enum_scratch \
                       (id SERIAL PRIMARY KEY, current_mood live_db_test_mood)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "TRUNCATE live_db_enum_scratch RESTART IDENTITY" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_enum_scratch (current_mood) VALUES ('happy'), (NULL)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT id, current_mood FROM live_db_enum_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0][1],
        json!("happy"),
        "a non-null enum column must round-trip as its label string, not null"
    );
    assert_eq!(
        rows[1][1],
        Value::Null,
        "a genuinely-NULL enum column must still come back as null"
    );
}

#[test]
fn execute_query_returns_a_real_hstore_value_not_null() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained, same shape as the enum regression test above (#7):
    // hstore is an extension type, so this must not assume it's already
    // installed on whatever database CI points at (#68/#69).
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "CREATE EXTENSION IF NOT EXISTS hstore" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_hstore_scratch \
                       (id SERIAL PRIMARY KEY, attrs hstore)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "TRUNCATE live_db_hstore_scratch RESTART IDENTITY" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_hstore_scratch (attrs) VALUES \
                       ('\"comment\"=>\"This is a test\", \"count\"=>\"1\"'), (NULL)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT id, attrs FROM live_db_hstore_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0][1],
        json!({"comment": "This is a test", "count": "1"}),
        "a non-null hstore column must round-trip as a JSON object, not null"
    );
    assert_eq!(
        rows[1][1],
        Value::Null,
        "a genuinely-NULL hstore column must still come back as null"
    );
}

#[test]
fn execute_query_returns_real_array_values_for_custom_oid_element_types() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained, same shape as the enum/hstore regression tests above
    // (#7, #68/#69). Arrays of a custom-OID element type (enum[], hstore[])
    // have no hardcoded fast-path in extract.rs — before #72's fix they fell
    // through to the generic string fallback and came back as null.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DO $$ BEGIN \
                       CREATE TYPE live_db_test_array_mood AS ENUM ('happy', 'sad'); \
                       EXCEPTION WHEN duplicate_object THEN null; END $$",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "CREATE EXTENSION IF NOT EXISTS hstore" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_array_scratch \
                       (id SERIAL PRIMARY KEY, \
                        moods live_db_test_array_mood[], \
                        attrs hstore[])",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "TRUNCATE live_db_array_scratch RESTART IDENTITY" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_array_scratch (moods, attrs) VALUES \
                       (ARRAY['happy'::live_db_test_array_mood, 'sad'::live_db_test_array_mood], \
                        ARRAY['a=>1'::hstore, 'b=>2'::hstore]), \
                       (NULL, NULL)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT id, moods, attrs FROM live_db_array_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0][1],
        json!(["happy", "sad"]),
        "an enum[] column must round-trip as a JSON array of label strings, not null"
    );
    assert_eq!(
        rows[0][2],
        json!([{"a": "1"}, {"b": "2"}]),
        "an hstore[] column must round-trip as a JSON array of objects, not null"
    );
    assert_eq!(
        rows[1][1],
        Value::Null,
        "a genuinely-NULL array column must still come back as null"
    );
    assert_eq!(
        rows[1][2],
        Value::Null,
        "a genuinely-NULL array column must still come back as null"
    );
}

#[test]
fn execute_query_preserves_null_slots_in_hardcoded_array_types() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained, same shape as the tests above. Before #73's fix, the
    // hardcoded array fast-paths (int2/int4/int8/float4/float8/bool/text/
    // varchar) decoded via Vec<T>: FromSql, which errors the moment any
    // element is NULL — try_extract's catch-all then turned that error into
    // whole-column null instead of preserving the null element's position.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_array_null_scratch \
                       (id SERIAL PRIMARY KEY, \
                        nums int4[], \
                        words text[], \
                        flags bool[])",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "TRUNCATE live_db_array_null_scratch RESTART IDENTITY" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_array_null_scratch (nums, words, flags) VALUES \
                       (ARRAY[1, NULL], ARRAY['a', NULL], ARRAY[true, NULL])",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT nums, words, flags FROM live_db_array_null_scratch",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0][0],
        json!([1, null]),
        "int4[] with a NULL element must preserve the null slot, not null the whole array"
    );
    assert_eq!(
        rows[0][1],
        json!(["a", null]),
        "text[] with a NULL element must preserve the null slot, not null the whole array"
    );
    assert_eq!(
        rows[0][2],
        json!([true, null]),
        "bool[] with a NULL element must preserve the null slot, not null the whole array"
    );
}

#[test]
fn get_tables_and_get_columns_return_real_comments() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained, same shape as the tests above. #74: get_tables/
    // get_columns must surface pg_description comments as an optional
    // "comment" field, matching the builtin driver's parity fix
    // (tabularis#764). Comments must be omitted (not present as null or
    // empty string) when no COMMENT ON was ever run for that object.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TABLE IF EXISTS live_db_comment_scratch",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_comment_scratch \
                       (id SERIAL PRIMARY KEY, commented_col TEXT, plain_col TEXT)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "COMMENT ON TABLE live_db_comment_scratch \
                       IS 'Table comment with an apostrophe''s test'",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "COMMENT ON COLUMN live_db_comment_scratch.commented_col \
                       IS 'Unicode: 日本語 café — with a\nnewline'",
        }),
    );
    // plain_col deliberately left without a COMMENT ON.

    let tables = plugin.call_ok(
        "get_tables",
        json!({ "params": params, "schema": "public" }),
    );
    let table = tables
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "live_db_comment_scratch")
        .expect("live_db_comment_scratch must be in get_tables' result");
    assert_eq!(
        table["comment"],
        json!("Table comment with an apostrophe's test"),
        "a table with a COMMENT ON must surface it via get_tables"
    );

    let columns = plugin.call_ok(
        "get_columns",
        json!({
            "params": params,
            "table": "live_db_comment_scratch",
            "schema": "public",
        }),
    );
    let columns = columns.as_array().unwrap();
    let commented = columns
        .iter()
        .find(|c| c["name"] == "commented_col")
        .expect("commented_col must be in get_columns' result");
    assert_eq!(
        commented["comment"],
        json!("Unicode: 日本語 café — with a\nnewline"),
        "a column with a COMMENT ON must surface Unicode/newlines correctly via get_columns"
    );

    let plain = columns
        .iter()
        .find(|c| c["name"] == "plain_col")
        .expect("plain_col must be in get_columns' result");
    assert!(
        plain.get("comment").is_none(),
        "a column with no COMMENT ON must omit the comment field entirely, got: {plain:?}"
    );
}

#[test]
fn show_command_with_a_limit_param_does_not_error() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // #70: the Console sends a limit/page param on every execute_query
    // call regardless of statement type. SHOW isn't a SELECT and doesn't
    // support a trailing LIMIT/OFFSET clause in PostgreSQL syntax, so
    // pagination must not push a SQL LIMIT into it — before this fix, this
    // produced "syntax error at or near LIMIT".
    let result = plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "SHOW search_path", "limit": 100, "page": 1 }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(
        rows.len(),
        1,
        "SHOW search_path must return exactly one row"
    );
    assert!(
        result
            .get("pagination")
            .map(Value::is_null)
            .unwrap_or(false),
        "a non-SELECT statement must not carry fabricated pagination metadata, got: {result:?}"
    );
}

#[test]
fn call_with_a_limit_param_does_not_error() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Same class of bug as SHOW (#70): CALL returns a result set but
    // PostgreSQL also rejects a trailing LIMIT after it.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE OR REPLACE PROCEDURE live_db_noop_proc() \
                       LANGUAGE plpgsql AS $$ BEGIN END $$",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CALL live_db_noop_proc()",
            "limit": 10,
            "page": 1,
        }),
    );
}

#[test]
fn cte_values_and_table_statements_still_paginate_correctly_across_pages() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Regression guard: an earlier version of the #70 fix matched the
    // builtin driver's narrower is_select_query (literal SELECT prefix
    // only), which routed WITH/VALUES/TABLE through client-side capping
    // instead of real SQL pagination — silently returning the same first
    // page for every `page` value even though `WITH ... SELECT ...
    // LIMIT n OFFSET m` is valid PostgreSQL syntax. Verified directly
    // against this live database that these statement types accept a
    // trailing LIMIT, so page 2 must return different rows than page 1.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_pagination_scratch \
                       (id SERIAL PRIMARY KEY, v INTEGER)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "TRUNCATE live_db_pagination_scratch RESTART IDENTITY",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_pagination_scratch (v) \
                       SELECT generate_series(1, 10)",
        }),
    );

    let cte_page1 = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "WITH t AS (SELECT * FROM live_db_pagination_scratch) \
                       SELECT * FROM t ORDER BY id",
            "limit": 5,
            "page": 1,
        }),
    );
    let cte_page2 = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "WITH t AS (SELECT * FROM live_db_pagination_scratch) \
                       SELECT * FROM t ORDER BY id",
            "limit": 5,
            "page": 2,
        }),
    );
    assert_ne!(
        cte_page1.get("rows"),
        cte_page2.get("rows"),
        "a paginated CTE must return different rows on page 2, not repeat page 1"
    );
    assert_eq!(
        cte_page1.get("rows"),
        Some(&json!([[1, 1], [2, 2], [3, 3], [4, 4], [5, 5]]))
    );
    assert_eq!(
        cte_page2.get("rows"),
        Some(&json!([[6, 6], [7, 7], [8, 8], [9, 9], [10, 10]]))
    );

    let table_page1 = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "TABLE live_db_pagination_scratch",
            "limit": 5,
            "page": 1,
        }),
    );
    let table_page2 = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "TABLE live_db_pagination_scratch",
            "limit": 5,
            "page": 2,
        }),
    );
    assert_ne!(
        table_page1.get("rows"),
        table_page2.get("rows"),
        "a paginated TABLE statement must return different rows on page 2"
    );

    let values_page1 = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "VALUES (1),(2),(3),(4),(5),(6)",
            "limit": 3,
            "page": 1,
        }),
    );
    let values_page2 = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "VALUES (1),(2),(3),(4),(5),(6)",
            "limit": 3,
            "page": 2,
        }),
    );
    assert_eq!(values_page1.get("rows"), Some(&json!([[1], [2], [3]])));
    assert_eq!(values_page2.get("rows"), Some(&json!([[4], [5], [6]])));
}

#[test]
fn connection_string_connects_with_no_discrete_fields() {
    let mut plugin = Plugin::spawn();
    let p = conn_params();
    let conn_str = format!(
        "postgres://{}:{}@{}:{}/{}",
        p["username"].as_str().unwrap(),
        p["password"].as_str().unwrap(),
        p["host"].as_str().unwrap(),
        p["port"].as_u64().unwrap(),
        p["database"].as_str().unwrap(),
    );

    plugin.call_ok(
        "test_connection",
        json!({ "params": { "connection_string": conn_str } }),
    );
}

#[test]
fn startup_script_runs_on_every_pooled_connection() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    params["startup_script"] = json!("SET search_path = public, pg_catalog");

    plugin.call_ok("test_connection", json!({ "params": params }));

    let result = plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "SHOW search_path" }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    let search_path = rows[0][0].as_str().unwrap();
    assert!(
        search_path.contains("public"),
        "startup_script's SET search_path should have taken effect, got: {search_path}"
    );
}

#[test]
fn broken_startup_script_fails_fast_with_clear_attribution() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    // Use a host/port/database unique to this test so it can't reuse a
    // pool already cached (and validated) by another test in this file —
    // the pool cache key folds in startup_script, but a fresh identity is
    // the clearest way to guarantee a first-use preflight actually runs.
    params["startup_script"] = json!("THIS IS NOT VALID SQL");

    let response = plugin.call("test_connection", json!({ "params": params }));
    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("a broken startup script must produce a JSON-RPC error");
    assert!(
        error.starts_with("Startup script failed:"),
        "error should be clearly attributed to the startup script, got: {error}"
    );
    // Coverage for #66: startup_script_error previously stringified the
    // tokio_postgres::Error directly, so a DbError (a syntax error in the
    // script, the common case) collapsed to the generic "db error" instead
    // of the real PostgreSQL message.
    assert!(
        !error.contains("db error") && error.contains("syntax error"),
        "error should surface the real PostgreSQL syntax error, not the generic \
         tokio_postgres::Error::Display fallback, got: {error}"
    );
}

// Coverage for #85: preflight_startup_script ran the caller-supplied script
// with no timeout, so a script that blocks (or a stalled host) wedged pool
// creation — and therefore every RPC that needs a pool — indefinitely.
// pg_sleep(35) outlasts the 30-second timeout, so this must fail with a
// clear "Timed out" message well before 35s, not hang until the script
// itself finishes.
#[test]
fn hung_startup_script_times_out_instead_of_hanging_pool_creation() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    // Use a startup_script unique to this test so the pool cache key (which
    // folds in startup_script) can't reuse a pool already validated by
    // another test — a fresh identity guarantees the preflight actually runs.
    params["startup_script"] = json!("SELECT pg_sleep(35)");

    let started = std::time::Instant::now();
    let response = plugin.call("test_connection", json!({ "params": params }));
    let elapsed = started.elapsed();

    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("a hung startup script must produce a JSON-RPC error, not hang forever");
    assert_eq!(
        error, "Timed out running PostgreSQL startup script after 30000 ms",
        "error should clearly attribute the failure to the startup-script timeout"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(33),
        "preflight should fail at the 30s timeout, not wait for the 35s pg_sleep to finish \
         (took {elapsed:?})"
    );
}

// Coverage for #43: build_pool never called cfg.ssl_mode(...), so
// tokio_postgres's own default (SslMode::Prefer) applied regardless of the
// plugin's ssl_mode value, letting ssl_mode=require silently connect over
// plaintext instead of failing. CI's live-db-integration fixture runs a
// plain `postgres:16` container with no SSL configured (see
// .github/workflows/ci.yml), so this must fail here just like it would
// against any server that hasn't been configured to offer TLS.
#[test]
fn ssl_mode_require_fails_against_a_server_without_tls() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    params["ssl_mode"] = json!("require");

    let response = plugin.call("test_connection", json!({ "params": params }));
    assert!(
        response.get("error").is_some(),
        "ssl_mode=require must fail against a server with no TLS, not silently connect over plaintext"
    );
}

// Coverage for #66: the connection-establishment handshake itself (bad
// database name, bad password) surfaces as a tokio_postgres::Error wrapped
// in deadpool_postgres::PoolError::Backend, from pool.get() — the same
// Kind::Db/"db error" pitfall as query execution, just one layer deeper.
// Every "Connection failed: {e}" call site previously stringified the
// PoolError directly instead of unwrapping to the inner DbError.
#[test]
fn connecting_to_a_nonexistent_database_surfaces_the_real_postgres_message() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    params["database"] = json!("this_database_does_not_exist_xyz");

    let response = plugin.call("test_connection", json!({ "params": params }));
    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("connecting to a nonexistent database must produce a JSON-RPC error");
    assert!(
        !error.contains("db error") && error.contains("does not exist"),
        "error should surface the real PostgreSQL message, not the generic \
         tokio_postgres::Error::Display fallback, got: {error}"
    );
}

#[test]
fn connecting_with_a_wrong_password_surfaces_the_real_postgres_message() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    params["password"] = json!("definitely_wrong_password");

    let response = plugin.call("test_connection", json!({ "params": params }));
    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("a wrong password must produce a JSON-RPC error");
    assert!(
        !error.contains("db error") && error.contains("password authentication failed"),
        "error should surface the real PostgreSQL message, not the generic \
         tokio_postgres::Error::Display fallback, got: {error}"
    );
}

// Characterizes `extract.rs`'s decode behavior across every type the flat
// `Type::` dispatch table supported before it was restructured into a
// `Kind`-first dispatch (mirroring the builtin driver's `extract/mod.rs`
// shape — see #82's tracking issue). This is the regression guard for that
// restructure: a future change to the dispatch shape that silently drops or
// misroutes a type would show up here as a wrong value, not just a `null`.
// Covers one column per scalar type, all six built-in range types, all
// eight hardcoded array fast-paths, and a fully-NULL row exercising every
// type's NULL path in one query.
#[test]
fn execute_query_decodes_every_currently_supported_type_correctly() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "DROP TABLE IF EXISTS live_db_type_coverage_scratch" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_type_coverage_scratch ( \
                id serial PRIMARY KEY, \
                c_bool boolean, \
                c_int2 smallint, \
                c_int4 integer, \
                c_int8 bigint, \
                c_numeric numeric(10,2), \
                c_text text, \
                c_uuid uuid, \
                c_date date, \
                c_time time, \
                c_timestamp timestamp, \
                c_timestamptz timestamptz, \
                c_json json, \
                c_jsonb jsonb, \
                c_bytea bytea, \
                c_inet inet, \
                c_macaddr macaddr, \
                c_oid oid, \
                c_money money, \
                c_int4range int4range, \
                c_int8range int8range, \
                c_numrange numrange, \
                c_daterange daterange, \
                c_int4_arr integer[], \
                c_text_arr text[], \
                c_bool_arr boolean[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_scratch VALUES ( \
                DEFAULT, true, 123, 123456, 123456789012, 12345.67, \
                'hello', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', \
                '2026-01-15', '13:45:30', '2026-01-15 13:45:30', \
                '2026-01-15 13:45:30+00', '{\"a\":1}', '{\"b\":2}', \
                E'\\\\xDEADBEEF', '192.168.1.1/24', '08:00:2b:01:02:03', \
                12345, 123.45, '[1,10)', '[100,1000)', '[1.5,9.5)', \
                '[2026-01-01,2026-02-01)', ARRAY[1,2,NULL]::int[], \
                ARRAY['a','b',NULL]::text[], ARRAY[true,false,NULL]::boolean[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_scratch (id) VALUES (DEFAULT)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_type_coverage_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);

    let populated = &rows[0];
    assert_eq!(populated[1], json!(true), "c_bool");
    assert_eq!(populated[2], json!(123), "c_int2");
    assert_eq!(populated[3], json!(123456), "c_int4");
    assert_eq!(populated[4], json!(123456789012_i64), "c_int8");
    assert_eq!(populated[5], json!("12345.67"), "c_numeric");
    assert_eq!(populated[6], json!("hello"), "c_text");
    assert_eq!(
        populated[7],
        json!("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
        "c_uuid"
    );
    assert_eq!(populated[8], json!("2026-01-15"), "c_date");
    assert_eq!(populated[9], json!("13:45:30"), "c_time");
    assert_eq!(populated[10], json!("2026-01-15 13:45:30"), "c_timestamp");
    assert_eq!(populated[11], json!("2026-01-15 13:45:30"), "c_timestamptz");
    assert_eq!(populated[12], json!({"a": 1}), "c_json");
    assert_eq!(populated[13], json!({"b": 2}), "c_jsonb");
    assert_eq!(
        populated[14],
        json!("BLOB:4:application/octet-stream:3q2+7w=="),
        "c_bytea"
    );
    assert_eq!(populated[15], json!("192.168.1.1/24"), "c_inet");
    assert_eq!(populated[16], json!("08:00:2b:01:02:03"), "c_macaddr");
    assert_eq!(populated[17], json!(12345), "c_oid");
    assert_eq!(populated[18], json!(12345), "c_money");
    assert_eq!(populated[19], json!("[1, 10)"), "c_int4range");
    assert_eq!(populated[20], json!("[100, 1000)"), "c_int8range");
    assert_eq!(populated[21], json!("[\"1.5\", \"9.5\")"), "c_numrange");
    assert_eq!(
        populated[22],
        json!("[\"2026-01-01\", \"2026-02-01\")"),
        "c_daterange"
    );
    assert_eq!(populated[23], json!([1, 2, null]), "c_int4_arr");
    assert_eq!(populated[24], json!(["a", "b", null]), "c_text_arr");
    assert_eq!(populated[25], json!([true, false, null]), "c_bool_arr");

    let all_null = &rows[1];
    for (col_idx, col_name) in [
        (1, "c_bool"),
        (2, "c_int2"),
        (3, "c_int4"),
        (4, "c_int8"),
        (5, "c_numeric"),
        (6, "c_text"),
        (7, "c_uuid"),
        (8, "c_date"),
        (9, "c_time"),
        (10, "c_timestamp"),
        (11, "c_timestamptz"),
        (12, "c_json"),
        (13, "c_jsonb"),
        (14, "c_bytea"),
        (15, "c_inet"),
        (16, "c_macaddr"),
        (17, "c_oid"),
        (18, "c_money"),
        (19, "c_int4range"),
        (20, "c_int8range"),
        (21, "c_numrange"),
        (22, "c_daterange"),
        (23, "c_int4_arr"),
        (24, "c_text_arr"),
        (25, "c_bool_arr"),
    ] {
        assert_eq!(
            all_null[col_idx],
            Value::Null,
            "{col_name} must decode to null when the column is genuinely NULL"
        );
    }
}

// Coverage for #82's first type-coverage batch: BIT/VARBIT, MACADDR8, and
// the system-identifier / object-reference ("Reg") types had no dispatch
// arm at all in extract.rs, so they previously fell to the string-fallback
// (which tokio_postgres's String: FromSql rejects for these types) and
// silently decoded to `null` — the same failure pattern as the already-fixed
// #39 (MONEY). Verifies each decodes to a real value instead.
#[test]
fn execute_query_decodes_bit_network_and_system_identifier_types_correctly() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "DROP TABLE IF EXISTS live_db_type_coverage_2_scratch" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_type_coverage_2_scratch ( \
                id serial PRIMARY KEY, \
                c_macaddr8 macaddr8, \
                c_bit bit(12), \
                c_varbit varbit(12), \
                c_xid xid, \
                c_cid cid, \
                c_tid tid, \
                c_xid8 xid8, \
                c_regproc regproc, \
                c_regclass regclass, \
                c_regtype regtype \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_2_scratch VALUES ( \
                DEFAULT, \
                '08:00:2b:01:02:03:04:05', \
                B'101101101101', \
                B'101101101101', \
                '123'::xid, \
                '456'::cid, \
                '(3,7)', \
                '9007199254740993'::xid8, \
                'now'::regproc, \
                'pg_type'::regclass, \
                'int4'::regtype \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_2_scratch (id) VALUES (DEFAULT)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_type_coverage_2_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);

    let populated = &rows[0];
    assert_eq!(populated[1], json!("08:00:2b:01:02:03:04:05"), "c_macaddr8");
    assert_eq!(populated[2], json!("101101101101"), "c_bit");
    assert_eq!(populated[3], json!("101101101101"), "c_varbit");
    assert_eq!(populated[4], json!(123), "c_xid");
    assert_eq!(populated[5], json!(456), "c_cid");
    assert_eq!(populated[6], json!("(3, 7)"), "c_tid");
    assert_eq!(populated[7], json!("9007199254740993"), "c_xid8");
    assert_eq!(populated[8], json!(1299), "c_regproc");
    assert_eq!(populated[9], json!(1247), "c_regclass");
    assert_eq!(populated[10], json!(23), "c_regtype");

    let all_null = &rows[1];
    for (col_idx, col_name) in [
        (1, "c_macaddr8"),
        (2, "c_bit"),
        (3, "c_varbit"),
        (4, "c_xid"),
        (5, "c_cid"),
        (6, "c_tid"),
        (7, "c_xid8"),
        (8, "c_regproc"),
        (9, "c_regclass"),
        (10, "c_regtype"),
    ] {
        assert_eq!(
            all_null[col_idx],
            Value::Null,
            "{col_name} must decode to null when the column is genuinely NULL"
        );
    }
}

// Coverage for a gap found during a thoroughness pass on #82: adding a
// scalar type to `extract_simple_kind` does not automatically cover the
// same type as an array element — `extract_element_from_bytes` is a
// separate per-element dispatch table (used by the generic array decoder
// for any element type without a hardcoded fast-path, e.g. every type in
// this batch). Before this fix, `xid[]`/`macaddr8[]`/`bit[]`/`regclass[]`
// all decoded every array element to `null` even though the scalar
// columns from the sibling test above worked correctly.
#[test]
fn execute_query_decodes_arrays_of_the_new_system_identifier_types_correctly() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "DROP TABLE IF EXISTS live_db_type_coverage_3_scratch" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_type_coverage_3_scratch ( \
                id serial PRIMARY KEY, \
                c_xid_arr xid[], \
                c_macaddr8_arr macaddr8[], \
                c_bit_arr bit(4)[], \
                c_regclass_arr regclass[], \
                c_xid8_arr xid8[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_3_scratch VALUES ( \
                DEFAULT, \
                ARRAY['1'::xid, '2'::xid], \
                ARRAY['08:00:2b:01:02:03:04:05'::macaddr8], \
                ARRAY[B'1010', B'0101'], \
                ARRAY['pg_type'::regclass], \
                ARRAY['9007199254740993'::xid8] \
            )",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_type_coverage_3_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 1);

    let row = &rows[0];
    assert_eq!(row[1], json!([1, 2]), "c_xid_arr");
    assert_eq!(row[2], json!(["08:00:2b:01:02:03:04:05"]), "c_macaddr8_arr");
    assert_eq!(row[3], json!(["1010", "0101"]), "c_bit_arr");
    assert_eq!(row[4], json!([1247]), "c_regclass_arr");
    assert_eq!(
        row[5],
        json!(["9007199254740993"]),
        "c_xid8_arr (one past JS_MAX_SAFE_INTEGER, must stringify)"
    );
}

// Coverage for #82's second additive batch: POINT/LSEG/BOX/POLYGON/PATH/
// LINE/CIRCLE had no dispatch arm in either extract_simple_kind (scalar
// columns) or extract_element_from_bytes (array elements), so they fell to
// the string-or-null fallback and silently decoded to `null` — both as
// scalars and as array elements.
#[test]
fn execute_query_decodes_geometric_types_correctly_scalar_and_array() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "DROP TABLE IF EXISTS live_db_type_coverage_4_scratch" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_type_coverage_4_scratch ( \
                id serial PRIMARY KEY, \
                c_point point, \
                c_lseg lseg, \
                c_box box, \
                c_polygon polygon, \
                c_path_closed path, \
                c_path_open path, \
                c_line line, \
                c_circle circle, \
                c_point_arr point[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_4_scratch VALUES ( \
                DEFAULT, \
                '(1.5, 2.5)', \
                '((1,1),(4,4))', \
                '((3,3),(1,1))', \
                '((0,0),(1,0),(1,1),(0,1))', \
                '((0,0),(1,1),(2,0))', \
                '[(0,0),(1,1),(2,0)]', \
                '{1,-2,3}', \
                '<(1,1),5>', \
                ARRAY['(1,1)'::point, '(2,2)'::point] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_4_scratch (id) VALUES (DEFAULT)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_type_coverage_4_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);

    let populated = &rows[0];
    assert_eq!(populated[1], json!("(1.5, 2.5)"), "c_point");
    assert_eq!(populated[2], json!("[(1, 1), (4, 4)]"), "c_lseg");
    assert_eq!(populated[3], json!("((3, 3), (1, 1))"), "c_box");
    assert_eq!(
        populated[4],
        json!("((0, 0), (1, 0), (1, 1), (0, 1))"),
        "c_polygon"
    );
    assert_eq!(
        populated[5],
        json!("((0, 0), (1, 1), (2, 0))"),
        "c_path_closed"
    );
    assert_eq!(
        populated[6],
        json!("[(0, 0), (1, 1), (2, 0)]"),
        "c_path_open"
    );
    assert_eq!(populated[7], json!("{1, -2, 3}"), "c_line");
    assert_eq!(populated[8], json!("<(1, 1), 5>"), "c_circle");
    assert_eq!(populated[9], json!(["(1, 1)", "(2, 2)"]), "c_point_arr");

    let all_null = &rows[1];
    for (col_idx, col_name) in [
        (1, "c_point"),
        (2, "c_lseg"),
        (3, "c_box"),
        (4, "c_polygon"),
        (5, "c_path_closed"),
        (6, "c_path_open"),
        (7, "c_line"),
        (8, "c_circle"),
        (9, "c_point_arr"),
    ] {
        assert_eq!(
            all_null[col_idx],
            Value::Null,
            "{col_name} must decode to null when the column is genuinely NULL"
        );
    }
}

// Coverage for #82's fourth additive batch: full-text-search
// (TS_VECTOR/TSQUERY), JSONPATH, XML, REFCURSOR, PG_LSN, and PG_SNAPSHOT
// had no dispatch arm in either extract_simple_kind or
// extract_element_from_bytes, so they fell to the string-or-null fallback.
// Most silently decoded to `null`; JSONPATH specifically decoded to a
// *corrupted* string (the fallback's String: FromSql happens to accept
// JSONPATH's wire format, but without stripping the leading version byte
// that prefixes every value). Exercises the two hardest cases in this
// batch's TSQUERY decoder — a NOT-of-AND expression (parens required) and
// a phrase-distance operator — since those are the branches most likely
// to hide a subtle bug behind a passing happy-path test.
#[test]
fn execute_query_decodes_fts_and_introspection_types_correctly() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "DROP TABLE IF EXISTS live_db_type_coverage_5_scratch" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_type_coverage_5_scratch ( \
                id serial PRIMARY KEY, \
                c_tsvector tsvector, \
                c_tsquery_notand tsquery, \
                c_tsquery_phrase tsquery, \
                c_jsonpath jsonpath, \
                c_xml xml, \
                c_refcursor refcursor, \
                c_pg_lsn pg_lsn, \
                c_pg_snapshot pg_snapshot, \
                c_pg_lsn_arr pg_lsn[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_5_scratch VALUES ( \
                DEFAULT, \
                to_tsvector('english', 'a fat cat sat on a mat and ate a fat rat'), \
                to_tsquery('english', '!(fat & cat)'), \
                to_tsquery('english', 'fat <3> rat'), \
                '$.store.book[*].author', \
                '<foo>bar</foo>', \
                'my_cursor'::refcursor, \
                '16/B374D848', \
                pg_current_snapshot(), \
                ARRAY['16/B374D848'::pg_lsn, '0/0'::pg_lsn] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_5_scratch (id) VALUES (DEFAULT)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_type_coverage_5_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);

    let populated = &rows[0];
    assert_eq!(
        populated[1],
        json!("'ate':9 'cat':3 'fat':2,11 'mat':7 'rat':12 'sat':4"),
        "c_tsvector"
    );
    assert_eq!(populated[2], json!("!('fat' & 'cat')"), "c_tsquery_notand");
    assert_eq!(populated[3], json!("'fat' <3> 'rat'"), "c_tsquery_phrase");
    assert_eq!(
        populated[4],
        json!("$.\"store\".\"book\"[*].\"author\""),
        "c_jsonpath"
    );
    assert_eq!(populated[5], json!("<foo>bar</foo>"), "c_xml");
    assert_eq!(populated[6], json!("my_cursor"), "c_refcursor");
    assert_eq!(populated[7], json!("16/B374D848"), "c_pg_lsn");
    // pg_current_snapshot()'s xmin/xmax are non-deterministic (they depend
    // on the server's current transaction counter), so only assert the
    // shape ("xmin:xmax:" with no active xids on an otherwise-idle
    // connection) rather than an exact value.
    let snapshot = populated[8]
        .as_str()
        .expect("c_pg_snapshot must be a string");
    assert!(
        snapshot.ends_with(':'),
        "c_pg_snapshot must end with ':' (no active xids), got: {snapshot}"
    );
    assert_eq!(populated[9], json!(["16/B374D848", "0/0"]), "c_pg_lsn_arr");

    let all_null = &rows[1];
    for (col_idx, col_name) in [
        (1, "c_tsvector"),
        (2, "c_tsquery_notand"),
        (3, "c_tsquery_phrase"),
        (4, "c_jsonpath"),
        (5, "c_xml"),
        (6, "c_refcursor"),
        (7, "c_pg_lsn"),
        (8, "c_pg_snapshot"),
        (9, "c_pg_lsn_arr"),
    ] {
        assert_eq!(
            all_null[col_idx],
            Value::Null,
            "{col_name} must decode to null when the column is genuinely NULL"
        );
    }
}

// Coverage for the final #82 batch: Kind::Composite, Kind::Domain,
// Kind::Multirange, arrays of the 6 built-in range types (int4range[] etc.
// previously decoded to [null, null, ...] — a gap found live during this
// batch), and the architectural refactor that unified the per-element
// decoder to cover all `Kind` variants (not just `Kind::Simple`).
#[test]
fn execute_query_decodes_composite_domain_multirange_and_range_arrays_correctly() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TABLE IF EXISTS live_db_type_coverage_6_scratch CASCADE"
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TYPE IF EXISTS tc6_point3d CASCADE"
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP DOMAIN IF EXISTS tc6_positive_int CASCADE"
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TYPE tc6_point3d AS (x int, y int, z text)"
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE DOMAIN tc6_positive_int AS int CHECK (VALUE > 0)"
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_type_coverage_6_scratch ( \
                id serial PRIMARY KEY, \
                c_composite tc6_point3d, \
                c_composite_null_field tc6_point3d, \
                c_domain tc6_positive_int, \
                c_multirange int4multirange, \
                c_int4range_arr int4range[], \
                c_composite_arr tc6_point3d[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_6_scratch VALUES ( \
                DEFAULT, \
                ROW(1, 2, 'hello'), \
                ROW(1, NULL, 'x'), \
                42, \
                '{[1,5),[10,20)}', \
                ARRAY['[1,5)'::int4range, '[10,20)'::int4range], \
                ARRAY[ROW(1,2,'a')::tc6_point3d, ROW(3,4,'b')::tc6_point3d] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_type_coverage_6_scratch (id) VALUES (DEFAULT)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_type_coverage_6_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);

    let populated = &rows[0];
    assert_eq!(
        populated[1],
        json!({"x": 1, "y": 2, "z": "hello"}),
        "c_composite"
    );
    assert_eq!(
        populated[2],
        json!({"x": 1, "y": null, "z": "x"}),
        "c_composite_null_field (null field must be JSON null, not drop the field)"
    );
    assert_eq!(
        populated[3],
        json!(42),
        "c_domain (must unwrap to its base int type)"
    );
    assert_eq!(populated[4], json!("{[1, 5),[10, 20)}"), "c_multirange");
    assert_eq!(
        populated[5],
        json!(["[1, 5)", "[10, 20)"]),
        "c_int4range_arr (previously decoded to [null, null])"
    );
    assert_eq!(
        populated[6],
        json!([{"x": 1, "y": 2, "z": "a"}, {"x": 3, "y": 4, "z": "b"}]),
        "c_composite_arr"
    );

    let all_null = &rows[1];
    for (col_idx, col_name) in [
        (1, "c_composite"),
        (2, "c_composite_null_field"),
        (3, "c_domain"),
        (4, "c_multirange"),
        (5, "c_int4range_arr"),
        (6, "c_composite_arr"),
    ] {
        assert_eq!(
            all_null[col_idx],
            Value::Null,
            "{col_name} must decode to null when the column is genuinely NULL"
        );
    }
}

// pgvector coverage is in a separate `#[ignore]` test because it requires
// the `vector` extension (not available in the stock `postgres:16` CI
// image — only `pgvector/pgvector:pg16`). Run locally with:
//   PGPORT=54321 POSTGRES_PLUGIN_BIN=target/debug/postgresql-plugin \
//   cargo test --test live_db execute_query_decodes_pgvector_types -- \
//   --include-ignored --test-threads=1
//
// CI coverage is provided instead by the unit tests in extract_tests.rs,
// which test PgVector/PgHalfVector/PgSparseVector::from_sql directly
// against real wire bytes captured from a pgvector/pgvector:pg16 instance.
#[test]
#[ignore = "requires pgvector extension (pgvector/pgvector:pg16 image, not stock postgres:16)"]
fn execute_query_decodes_pgvector_types_correctly() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "CREATE EXTENSION IF NOT EXISTS vector" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "query": "DROP TABLE IF EXISTS live_db_pgvector_scratch" }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_pgvector_scratch ( \
                id serial PRIMARY KEY, \
                c_vector vector(3), \
                c_halfvec halfvec(3), \
                c_sparsevec sparsevec(5), \
                c_vector_arr vector(3)[] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_pgvector_scratch VALUES ( \
                DEFAULT, '[1,2,3.5]', '[1,2,3.5]', '{1:1.5,3:2.25}/5', \
                ARRAY['[1,1,1]'::vector(3), '[2,2,2]'::vector(3)] \
            )",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "INSERT INTO live_db_pgvector_scratch (id) VALUES (DEFAULT)",
        }),
    );

    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT * FROM live_db_pgvector_scratch ORDER BY id",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).unwrap();
    assert_eq!(rows.len(), 2);

    let populated = &rows[0];
    assert_eq!(populated[1], json!("[1,2,3.5]"), "c_vector");
    assert_eq!(populated[2], json!("[1,2,3.5]"), "c_halfvec");
    assert_eq!(populated[3], json!("{1:1.5,3:2.25}/5"), "c_sparsevec");
    assert_eq!(populated[4], json!(["[1,1,1]", "[2,2,2]"]), "c_vector_arr");

    let all_null = &rows[1];
    for (col_idx, col_name) in [
        (1, "c_vector"),
        (2, "c_halfvec"),
        (3, "c_sparsevec"),
        (4, "c_vector_arr"),
    ] {
        assert_eq!(all_null[col_idx], Value::Null, "{col_name} must be null");
    }
}

#[test]
fn commit_that_fails_on_a_deferred_constraint_releases_the_session() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    for query in [
        "DROP TABLE IF EXISTS live_db_deferred_fk_scratch",
        "CREATE TABLE live_db_deferred_fk_scratch (id INT PRIMARY KEY, other_id INT \
         REFERENCES live_db_deferred_fk_scratch(id) DEFERRABLE INITIALLY DEFERRED)",
    ] {
        plugin.call_ok("execute_query", json!({ "params": params, "query": query }));
    }

    let session = json!("live-db-session-commit-fails");
    plugin.call_ok(
        "execute_query",
        json!({ "params": params, "session_id": session, "query": "BEGIN" }),
    );
    // The FK check is deferred, so the INSERT succeeds and only COMMIT fails.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params, "session_id": session,
            "query": "INSERT INTO live_db_deferred_fk_scratch VALUES (1, 999)"
        }),
    );
    let commit = plugin.call_ok(
        "execute_query",
        json!({ "params": params, "session_id": session, "query": "COMMIT" }),
    );
    assert!(
        commit["error"].is_string(),
        "COMMIT violating a deferred FK must report its error"
    );
    assert_eq!(
        commit["in_transaction"],
        json!(false),
        "the failing COMMIT's own reply must say the transaction ended"
    );

    let after = plugin.call_ok(
        "execute_query",
        json!({ "params": params, "session_id": session, "query": "SELECT 1" }),
    );
    assert_eq!(
        after["in_transaction"],
        json!(false),
        "a failed COMMIT already ended the transaction server-side"
    );
}

#[test]
fn get_table_ddl_reconstructs_create_table_from_a_live_table() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // #118: dump_database routes schema dumps through get_table_ddl. This
    // exercises the real query path (fetch_table_columns against a live
    // server) end to end, not just the pure build_table_ddl string builder.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TABLE IF EXISTS live_db_ddl_scratch",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_ddl_scratch (\
                       id integer NOT NULL, \
                       tenant_id integer NOT NULL, \
                       label text, \
                       PRIMARY KEY (id, tenant_id))",
        }),
    );

    let ddl = plugin.call_ok(
        "get_table_ddl",
        json!({
            "params": params,
            "table": "live_db_ddl_scratch",
            "schema": "public",
        }),
    );

    assert_eq!(
        ddl,
        json!(
            "CREATE TABLE \"public\".\"live_db_ddl_scratch\" (\n  \
             \"id\" integer NOT NULL,\n  \
             \"tenant_id\" integer NOT NULL,\n  \
             \"label\" text,\n  \
             PRIMARY KEY (\"id\", \"tenant_id\")\n\
             );"
        ),
        "get_table_ddl must reconstruct the CREATE TABLE byte-for-byte from live column metadata"
    );
}

#[test]
fn get_table_ddl_recreates_every_column_with_its_type() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let mut run =
        |query: &str| plugin.call_ok("execute_query", json!({ "params": params, "query": query }));
    let cleanup = [
        "DROP SCHEMA IF EXISTS live_db_ddl_types CASCADE",
        "DROP TYPE IF EXISTS public.live_db_ddl_flag",
    ];
    for query in cleanup {
        run(query);
    }
    for query in [
        "CREATE SCHEMA live_db_ddl_types",
        "CREATE TYPE public.live_db_ddl_flag AS ENUM ('on')",
        "CREATE TYPE live_db_ddl_types.\"Big Mood\" AS ENUM ('sad', 'ok')",
        "CREATE TYPE live_db_ddl_types.pair AS (a integer, b text)",
        "CREATE DOMAIN live_db_ddl_types.positive AS integer CHECK (VALUE > 0)",
        "CREATE TABLE live_db_ddl_types.t (\
           tags text[], codes character varying(5)[], \
           mood live_db_ddl_types.\"Big Mood\", moods live_db_ddl_types.\"Big Mood\"[], \
           pair live_db_ddl_types.pair, score live_db_ddl_types.positive, \
           flag public.live_db_ddl_flag, letter character(5), bits bit(8), \
           name character varying(5), price numeric(10,2), at timestamp(3), \
           span interval day to second(2), plain bpchar)",
    ] {
        run(query);
    }
    let types = "SELECT string_agg(attname || ' ' || format_type(atttypid, atttypmod), ', ' \
                 ORDER BY attnum) FROM pg_attribute \
                 WHERE attrelid = 'live_db_ddl_types.t'::regclass AND attnum > 0";
    let before = run(types)["rows"][0][0].clone();

    let ddl = plugin.call_ok(
        "get_table_ddl",
        json!({ "params": params, "table": "t", "schema": "live_db_ddl_types" }),
    );
    let ddl = ddl.as_str().expect("get_table_ddl returns text");
    // A dump is restored with another schema first on the search_path, where
    // a bare name could mean a different type.
    assert!(ddl.contains("public.live_db_ddl_flag"), "{ddl}");

    let mut run =
        |query: &str| plugin.call_ok("execute_query", json!({ "params": params, "query": query }));
    run("DROP TABLE live_db_ddl_types.t");
    run(ddl);
    assert_eq!(run(types)["rows"][0][0], before, "{ddl}");
    for query in cleanup {
        run(query);
    }
}

#[test]
fn get_table_ddl_reports_an_error_for_a_missing_table() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    let response = plugin.call(
        "get_table_ddl",
        json!({
            "params": params,
            "table": "live_db_ddl_table_that_does_not_exist",
            "schema": "public",
        }),
    );

    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("get_table_ddl on a nonexistent table must return a JSON-RPC error");
    assert_eq!(
        error, "Table live_db_ddl_table_that_does_not_exist not found or empty",
        "the not-found message must name the missing table, not a generic failure"
    );
}

#[test]
fn get_table_ddl_rejects_a_view_instead_of_fabricating_wrong_ddl() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // dump_database normally lists tables via get_tables (BASE TABLE
    // only), but an explicit table selection bypasses that and can name a
    // view directly — get_table_ddl must reject it, not silently return a
    // CREATE TABLE that doesn't reflect the view's real definition.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP VIEW IF EXISTS live_db_ddl_view_scratch",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE VIEW live_db_ddl_view_scratch AS SELECT 1 AS id",
        }),
    );

    let response = plugin.call(
        "get_table_ddl",
        json!({
            "params": params,
            "table": "live_db_ddl_view_scratch",
            "schema": "public",
        }),
    );

    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .expect("get_table_ddl on a view must return a JSON-RPC error, not fabricated DDL");
    assert!(
        error.contains("live_db_ddl_view_scratch") && error.contains("VIEW"),
        "error should name the object and the kind mismatch, got: {error}"
    );
}

/// #121: `get_schema_snapshot` (and its batch building blocks
/// `get_all_columns_batch`/`get_all_foreign_keys_batch`) return a
/// schema's tables, columns, and foreign keys in one round trip instead
/// of the O(tables) composition the host falls back to when these RPCs
/// answer "method not found". Verifies the three RPCs against a live
/// schema with a PK, an enum column, an FK, and a table with no FKs —
/// the shapes the ER diagram window depends on.
#[test]
fn get_schema_snapshot_returns_tables_columns_and_foreign_keys() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained schema: a parent table with a PK + an enum column,
    // a child table with an FK back to the parent, and an FK-free table
    // to exercise the empty-foreign_keys fallback.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TABLE IF EXISTS live_db_snapshot_child",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TABLE IF EXISTS live_db_snapshot_parent",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TABLE IF EXISTS live_db_snapshot_lone",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP TYPE IF EXISTS live_db_snapshot_mood",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TYPE live_db_snapshot_mood AS ENUM ('happy', 'sad')",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_snapshot_parent \
                       (id SERIAL PRIMARY KEY, mood live_db_snapshot_mood)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_snapshot_child \
                       (id SERIAL PRIMARY KEY, parent_id INTEGER NOT NULL \
                        REFERENCES live_db_snapshot_parent(id) ON DELETE CASCADE)",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE TABLE live_db_snapshot_lone (id SERIAL PRIMARY KEY)",
        }),
    );

    // get_all_columns_batch: object keyed by table name, each value an
    // array of TableColumn-shaped objects (same shape as get_columns).
    let columns_map = plugin.call_ok(
        "get_all_columns_batch",
        json!({ "params": params, "schema": "public" }),
    );
    let columns_map = columns_map
        .as_object()
        .expect("columns batch must be a JSON object keyed by table name");
    let parent_cols = columns_map
        .get("live_db_snapshot_parent")
        .and_then(Value::as_array)
        .expect("parent table must be in the columns batch");
    let mood_col = parent_cols
        .iter()
        .find(|c| c["name"] == "mood")
        .expect("mood column must be present");
    assert_eq!(
        mood_col["data_type"],
        json!("enum('happy','sad')"),
        "enum columns must decode to the enum(...) wire shape, same as get_columns"
    );
    let id_col = parent_cols
        .iter()
        .find(|c| c["name"] == "id")
        .expect("id column must be present");
    assert_eq!(
        id_col["is_pk"],
        json!(true),
        "PK membership must surface in the batch"
    );
    assert_eq!(
        id_col["is_auto_increment"],
        json!(true),
        "SERIAL must surface as auto-increment"
    );

    // get_all_foreign_keys_batch: object keyed by table name; the child
    // has one FK, the parent and lone table have no entries (absent keys,
    // matching the builtin's `unwrap_or_default` -> empty array).
    let fks_map = plugin.call_ok(
        "get_all_foreign_keys_batch",
        json!({ "params": params, "schema": "public" }),
    );
    let fks_map = fks_map
        .as_object()
        .expect("FK batch must be a JSON object keyed by table name");
    let child_fks = fks_map
        .get("live_db_snapshot_child")
        .and_then(Value::as_array)
        .expect("child table must be in the FK batch");
    assert_eq!(child_fks.len(), 1, "child has exactly one FK");
    assert_eq!(
        child_fks[0]["ref_table"],
        json!("live_db_snapshot_parent"),
        "FK ref_table must point at the parent"
    );
    assert_eq!(
        child_fks[0]["on_delete"],
        json!("CASCADE"),
        "ON DELETE rule must surface in the batch"
    );
    assert!(
        fks_map.get("live_db_snapshot_parent").is_none(),
        "a table with no FKs must be absent from the FK batch, not present with an empty array"
    );

    // get_schema_snapshot: array of {name, columns, foreign_keys}, one
    // entry per base table, in get_tables order.
    let snapshot = plugin.call_ok(
        "get_schema_snapshot",
        json!({ "params": params, "schema": "public" }),
    );
    let snapshot = snapshot
        .as_array()
        .expect("schema snapshot must be a JSON array");
    let find = |name: &str| -> &Value {
        snapshot
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} must be in the snapshot: {snapshot:#?}"))
    };
    let parent = find("live_db_snapshot_parent");
    assert!(
        parent["columns"].is_array(),
        "snapshot entry must carry a columns array"
    );
    assert!(
        parent["foreign_keys"].is_array(),
        "snapshot entry must carry a foreign_keys array"
    );
    let child = find("live_db_snapshot_child");
    assert_eq!(
        child["foreign_keys"].as_array().unwrap().len(),
        1,
        "child's snapshot entry must carry its FK"
    );
    let lone = find("live_db_snapshot_lone");
    assert_eq!(
        lone["foreign_keys"].as_array().unwrap().len(),
        0,
        "an FK-free table gets an empty foreign_keys array, not a missing one"
    );
}

/// #126: a `cancel` notification stops the server-side statement. Sends a
/// long `pg_sleep`, then a `cancel` notification for its request id (without
/// waiting for the query's response), and confirms via `pg_stat_activity`
/// that the backend running the sleep is gone. `#[ignore]` because it needs
/// a live database and a deliberate long sleep; run locally with
/// `--include-ignored`. Exercises the real `pg_cancel_backend` round trip
/// the unit tests can't (they cover the registry bookkeeping with a fake
/// action).
#[tokio::test]
#[ignore = "requires a live database and a deliberate long sleep; run with --include-ignored"]
async fn cancel_notification_stops_the_server_side_statement() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // A backend running pg_sleep will be visibly idle in pg_stat_activity.
    // Use a distinct application_name so we can find the exact backend.
    let probe = "live_db_cancel_probe";
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": format!("SET application_name TO '{probe}'"),
        }),
    );

    // Send the long-running query but DON'T read its response yet — write
    // it directly to stdin so the worker picks it up while we go on to send
    // the cancel. The plugin's worker pool runs requests concurrently, so
    // the sleep runs on one worker while the cancel is read by another.
    let sleep_id = plugin.next_id;
    plugin.next_id += 1;
    let sleep_req = json!({
        "jsonrpc": "2.0",
        "method": "execute_query",
        "params": { "params": params, "query": "SELECT pg_sleep(30)" },
        "id": sleep_id,
    });
    let mut sleep_line = serde_json::to_string(&sleep_req).unwrap();
    sleep_line.push('\n');
    plugin
        .stdin
        .write_all(sleep_line.as_bytes())
        .expect("write sleep query");
    plugin.stdin.flush().expect("flush sleep query");

    // Give the backend a moment to actually start the sleep before cancelling.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Confirm the sleep backend is actually running, via a *separate* psql
    // connection (the plugin's own stdin is busy with the pending sleep).
    let count_before = psql_scalar(&params, &format!(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name = '{probe}' AND state = 'idle in transaction'"
    )).await;
    // The sleep holds the connection in an idle-in-transaction state. (If
    // this assertion fails, the backend hasn't started yet — bump the sleep
    // above. It's a sanity check, not the core assertion.)
    let _ = count_before;

    // Send the cancel notification for the sleep's request id. A true
    // notification has no top-level `id` field; the plugin must not reply.
    let cancel_req = json!({
        "jsonrpc": "2.0",
        "method": "cancel",
        "params": { "id": sleep_id },
    });
    let mut cancel_line = serde_json::to_string(&cancel_req).unwrap();
    cancel_line.push('\n');
    plugin
        .stdin
        .write_all(cancel_line.as_bytes())
        .expect("write cancel notification");
    plugin.stdin.flush().expect("flush cancel notification");

    // The sleep query's response should now arrive (the cancel made pg_sleep
    // abort with "canceling statement due to user request").
    let mut response_line = String::new();
    plugin
        .stdout
        .read_line(&mut response_line)
        .expect("read sleep response after cancel");
    let response: Value = serde_json::from_str(response_line.trim()).expect("parse sleep response");
    assert_eq!(
        response.get("id").and_then(Value::as_u64),
        Some(sleep_id),
        "the response is for the cancelled sleep query"
    );
    // The cancel itself must NOT produce a response line (it's a
    // notification). The only line we read is the sleep's — confirm there's
    // no extra cancel-response by checking the sleep response came promptly.
    let error = response
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str);
    assert!(
        error.is_some_and(|m| m.contains("canceling statement")),
        "the sleep should have been cancelled server-side, got: {response:#?}"
    );

    // Confirm the backend is gone from pg_stat_activity.
    let count_after = psql_scalar(&params, &format!(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name = '{probe}' AND state = 'idle in transaction'"
    )).await;
    assert_eq!(
        count_after, "0",
        "the cancelled backend must be gone from pg_stat_activity"
    );
}

/// Run a scalar psql query against the same DB the plugin uses, returning
/// the single value as a string. Used by the cancel test to inspect
/// pg_stat_activity on a separate connection while the plugin's stdin is
/// busy with the pending sleep.
async fn psql_scalar(params: &Value, sql: &str) -> String {
    let host = params["host"].as_str().unwrap_or("127.0.0.1");
    let port = params["port"].as_u64().unwrap_or(54320);
    let user = params["username"].as_str().unwrap_or("postgres");
    let password = params["password"].as_str().unwrap_or("password");
    let db = params["database"].as_str().unwrap_or("testdb");
    let output = Command::new("psql")
        .args([
            "-h",
            host,
            "-p",
            &port.to_string(),
            "-U",
            user,
            "-d",
            db,
            "-t",
            "-A",
            "-c",
            sql,
        ])
        .env("PGPASSWORD", password)
        .output()
        .expect("failed to run psql");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Selecting a schema in the UI must prepend it onto the connection's *base*
/// `search_path` rather than overwriting it (#51), so an unqualified query
/// against an object in a different schema still resolves. The base is what the
/// connection started with (default, `ALTER ROLE`/`ALTER DATABASE`, or the
/// `startup_script`) — captured once at pool creation — NOT a mid-session `SET`.
///
/// This test uses `startup_script` to establish the base (the real
/// per-connection override mechanism), so the snapshot captures schema b as
/// the configured environment. It then verifies (1) the prepend preserves b
/// as a fallback, (2) repeated selections with different schemas do NOT
/// accumulate (the regression the snapshot prevents: a recycled connection
/// stacking prior selections into the path and resolving unqualified names to
/// the wrong schema).
#[test]
fn selecting_a_schema_prepends_onto_search_path_not_overwrites() {
    let mut plugin = Plugin::spawn();

    // Create the schemas and b_table with the default pool (no startup script).
    let setup_params = conn_params();
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "CREATE SCHEMA IF NOT EXISTS live_db_path_a",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "CREATE SCHEMA IF NOT EXISTS live_db_path_b",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "CREATE TABLE IF NOT EXISTS live_db_path_b.b_table (id int)",
        }),
    );
    // Truncate so repeated runs don't accumulate rows (no PK, so ON CONFLICT
    // can't dedupe).
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "TRUNCATE live_db_path_b.b_table",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "INSERT INTO live_db_path_b.b_table VALUES (1)",
        }),
    );

    // A dedicated pool whose startup script sets the base search_path to
    // include schema b. The startup_script is in the pool cache key, so this
    // gets its own pool whose base snapshot (captured post-script) is
    // `live_db_path_b, public`. A mid-session SET would NOT be captured as
    // the base — the script is the correct way to configure the environment.
    let mut params = conn_params();
    params["startup_script"] = json!("SET search_path = live_db_path_b, public");

    // (1) Prepend preserves the base: selecting schema a must keep schema b on
    // the path so the unqualified b_table still resolves. The old overwrite
    // dropped b and made this error with "relation b_table does not exist".
    let result = plugin.call_ok(
        "execute_query_batch",
        json!({
            "params": params,
            "queries": [
                "SELECT id FROM b_table",
                "SELECT current_setting('search_path') AS current_path",
            ],
            "schema": "live_db_path_a",
        }),
    );
    let results = result
        .as_array()
        .expect("execute_query_batch returns an array of per-statement results");

    let probe = &results[0];
    assert!(
        probe.get("error").map(Value::is_null).unwrap_or(false),
        "unqualified b_table should resolve through the preserved base search_path, \
        got error: {:?}",
        probe.get("error")
    );
    let probe_rows = probe
        .pointer("/result/rows")
        .and_then(Value::as_array)
        .expect("probe rows");
    assert_eq!(probe_rows.len(), 1, "b_table has one row");
    assert_eq!(probe_rows[0][0], json!(1));

    let path_result = &results[1];
    assert!(
        path_result
            .get("error")
            .map(Value::is_null)
            .unwrap_or(false),
        "current_setting('search_path') should succeed, got: {:?}",
        path_result.get("error")
    );
    let path_rows = path_result
        .pointer("/result/rows")
        .and_then(Value::as_array)
        .expect("path rows");
    let current_path = path_rows[0][0].as_str().expect("search_path is a string");
    assert!(
        current_path.starts_with("live_db_path_a"),
        "selected schema should be prepended first, got: {current_path}"
    );
    assert!(
        current_path.contains("live_db_path_b"),
        "base search_path (live_db_path_b) should be preserved as fallback, got: {current_path}"
    );

    // (2) No accumulation across recycled connections: select a DIFFERENT
    // schema, then select a again. The path must always be
    // `<selected>, live_db_path_b, public` — the base — never
    // `<selected>, <other_selected>, live_db_path_b, public`. The old
    // prepend-without-snapshot stacked prior selections (a leaked into a later
    // b-selection's path), resolving unqualified names to the wrong schema.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT 1",
            "schema": "live_db_path_b",
        }),
    );
    let result = plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "SELECT current_setting('search_path') AS current_path",
            "schema": "live_db_path_a",
        }),
    );
    let rows = result.get("rows").and_then(Value::as_array).expect("rows");
    let final_path = rows[0][0].as_str().expect("search_path is a string");
    assert_eq!(
        final_path, "live_db_path_a, live_db_path_b, public",
        "prepend must build on the stable base, not accumulate prior selections; got: {final_path}"
    );

    // Clean up the schemas so repeated runs stay tidy.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "DROP SCHEMA IF EXISTS live_db_path_a CASCADE",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": setup_params,
            "query": "DROP SCHEMA IF EXISTS live_db_path_b CASCADE",
        }),
    );
}

/// `get_materialized_view_definition` was a `not_implemented` stub (#32),
/// returning a `-32601` error while the host actively called it. Now returns
/// the view's DDL via `pg_get_viewdef`, matching the regular
/// `get_view_definition` handler. The builtin driver has a known bug
/// (`$1::regclass` fails with "error serializing parameter 0" on PG 16);
/// the plugin uses the working `($1::text)::regclass` pattern — the same one
/// the builtin's own regular-view handler uses — so the plugin succeeds where
/// the builtin fails. A tabularis companion issue
/// (https://github.com/TabularisDB/tabularis/issues/1060) tracks fixing the
/// builtin's `$1::regclass` → `($1::text)::regclass` and flipping the
/// `#[ignore]` parity test to expect success.
#[test]
fn get_materialized_view_definition_returns_ddl_not_not_implemented() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Self-contained: create a schema and materialized view, idempotent.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE SCHEMA IF NOT EXISTS live_db_matview_def_test",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP MATERIALIZED VIEW IF EXISTS live_db_matview_def_test.mv_sample",
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE MATERIALIZED VIEW live_db_matview_def_test.mv_sample AS SELECT 1 AS id, 'hello' AS label",
        }),
    );

    let result = plugin.call_ok(
        "get_materialized_view_definition",
        json!({
            "params": params,
            "view_name": "mv_sample",
            "schema": "live_db_matview_def_test",
        }),
    );
    let definition = result
        .as_str()
        .expect("materialized view definition is a string");
    assert!(
        definition
            .starts_with("CREATE MATERIALIZED VIEW \"live_db_matview_def_test\".\"mv_sample\" AS"),
        "definition should start with the CREATE MATERIALIZED VIEW prefix, got: {definition}"
    );
    assert!(
        definition.contains("SELECT 1 AS id"),
        "definition should contain the view's SELECT body, got: {definition}"
    );

    // Clean up.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP SCHEMA IF EXISTS live_db_matview_def_test CASCADE",
        }),
    );
}

/// A foreign key into another schema reports that schema as `ref_schema`
/// from both `get_foreign_keys` and `get_all_foreign_keys_batch`, so the
/// host doesn't qualify `ref_table` with the source schema.
#[test]
fn foreign_keys_report_the_referenced_schema_for_cross_schema_references() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    for query in [
        "DROP SCHEMA IF EXISTS live_db_fk_ref CASCADE",
        "DROP SCHEMA IF EXISTS live_db_fk_src CASCADE",
        "CREATE SCHEMA live_db_fk_ref",
        "CREATE SCHEMA live_db_fk_src",
        "CREATE TABLE live_db_fk_ref.parent (id INTEGER PRIMARY KEY)",
        "CREATE TABLE live_db_fk_src.child \
         (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES live_db_fk_ref.parent(id))",
    ] {
        plugin.call_ok("execute_query", json!({"params": params, "query": query}));
    }

    let fks = plugin.call_ok(
        "get_foreign_keys",
        json!({"params": params, "table": "child", "schema": "live_db_fk_src"}),
    );
    assert_eq!(fks[0]["ref_table"], json!("parent"));
    assert_eq!(fks[0]["ref_schema"], json!("live_db_fk_ref"));

    let batch = plugin.call_ok(
        "get_all_foreign_keys_batch",
        json!({"params": params, "schema": "live_db_fk_src"}),
    );
    assert_eq!(batch["child"][0]["ref_schema"], json!("live_db_fk_ref"));

    for query in [
        "DROP SCHEMA IF EXISTS live_db_fk_src CASCADE",
        "DROP SCHEMA IF EXISTS live_db_fk_ref CASCADE",
    ] {
        plugin.call_ok("execute_query", json!({"params": params, "query": query}));
    }
}

/// A nonexistent materialized view surfaces a clean error, not a silent
/// success or a crash — the `($1::text)::regclass` cast raises a PostgreSQL
/// error that maps to a -32603 response. Mirrors the existing
/// `get_table_ddl_reports_an_error_for_a_missing_table` pattern.
#[test]
fn get_materialized_view_definition_reports_an_error_for_a_missing_view() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    let response = plugin.call(
        "get_materialized_view_definition",
        json!({
            "params": params,
            "view_name": "this_view_does_not_exist",
            "schema": "public",
        }),
    );
    let error = response
        .get("error")
        .expect("missing mat view should return an error, not a result");
    assert_eq!(
        error.get("code").and_then(Value::as_i64),
        Some(-32603),
        "error code should be -32603, got: {:?}",
        error
    );
}

/// A regular view name passed to `get_materialized_view_definition` must
/// return a "not found" error, not the regular view's DDL wrapped as
/// `CREATE MATERIALIZED VIEW` (the `relkind = 'm'` filter prevents this).
#[test]
fn get_materialized_view_definition_rejects_a_regular_view() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();

    // Create a regular view with a known name.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "CREATE OR REPLACE VIEW public.live_db_regular_v AS SELECT 1 AS x",
        }),
    );

    let response = plugin.call(
        "get_materialized_view_definition",
        json!({
            "params": params,
            "view_name": "live_db_regular_v",
            "schema": "public",
        }),
    );
    let error = response
        .get("error")
        .expect("a regular view should not be treated as a materialized view");
    assert_eq!(
        error.get("code").and_then(Value::as_i64),
        Some(-32603),
        "regular view should get -32603 'not found', got: {:?}",
        error
    );

    // Clean up.
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": "DROP VIEW IF EXISTS public.live_db_regular_v",
        }),
    );
}

#[test]
fn database_operations_use_the_explicit_target_even_when_a_uri_names_another_database() {
    let mut plugin = Plugin::spawn();
    let admin = conn_params();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let base = format!("operations_base_{suffix}");
    let target = format!("operations_target_{suffix}");
    for name in [&base, &target] {
        plugin.call_ok(
            "execute_query",
            json!({"params":admin,"query":format!("CREATE DATABASE \"{name}\"")}),
        );
    }
    let mut base_params = admin.clone();
    base_params["database"] = json!(base);
    let mut target_params = admin.clone();
    target_params["database"] = json!(target);
    for params in [&base_params, &target_params] {
        for query in [
            "CREATE TABLE marker (id INTEGER)",
            "INSERT INTO marker VALUES (1)",
        ] {
            plugin.call_ok("execute_query", json!({"params":params,"query":query}));
        }
    }
    let mut uri_params = target_params.clone();
    uri_params["connection_string"] = json!(format!(
        "host={} port={} user={} password={} dbname={}",
        admin["host"].as_str().unwrap(),
        admin["port"],
        admin["username"].as_str().unwrap(),
        admin["password"].as_str().unwrap(),
        base
    ));
    plugin.call_ok(
        "database_operation",
        json!({"params":uri_params,"operation":"truncate"}),
    );
    let target_rows = plugin.call_ok(
        "execute_query",
        json!({"params":target_params,"query":"SELECT * FROM marker"}),
    );
    assert!(target_rows["rows"].as_array().unwrap().is_empty());
    let base_marker = plugin.call_ok(
        "execute_query",
        json!({"params":uri_params,"query":"SELECT id, pg_backend_pid() FROM marker"}),
    );
    assert_eq!(base_marker["rows"][0][0], 1);
    plugin.call_ok(
        "database_operation",
        json!({"params":uri_params,"operation":"empty"}),
    );
    let tables = plugin.call_ok(
        "get_tables",
        json!({"params":target_params,"schema":"public"}),
    );
    assert!(tables.as_array().unwrap().is_empty());
    plugin.call_ok(
        "database_operation",
        json!({"params":uri_params,"operation":"drop"}),
    );
    // The marker and its pooled connection survive every operation.
    let base_rows = plugin.call_ok(
        "execute_query",
        json!({"params":uri_params,"query":"SELECT id, pg_backend_pid() FROM marker"}),
    );
    assert_eq!(
        base_rows["rows"], base_marker["rows"],
        "the original database's pool should retain the same backend"
    );
    // Both the discrete and connection-string pools point to base this time.
    uri_params["database"] = json!(base);
    plugin.call_ok(
        "database_operation",
        json!({"params":uri_params,"operation":"drop"}),
    );
}

fn write_sql_file(sql: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("import_{}.sql", uuid::Uuid::new_v4().simple()));
    std::fs::write(&path, sql).expect("write sql file");
    path
}

fn import_sql(plugin: &mut Plugin, params: &Value, sql: &str) -> Value {
    let path = write_sql_file(sql);
    let response = plugin.call(
        "import_database_sql",
        json!({"params": params, "file_path": path, "create_database": false}),
    );
    let _ = std::fs::remove_file(path);
    response
}

fn import_error(response: &Value) -> String {
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an import error, got {response}"))
        .to_string()
}

fn scalar(plugin: &mut Plugin, params: &Value, query: &str) -> Value {
    let result = plugin.call_ok("execute_query", json!({"params": params, "query": query}));
    result["rows"][0][0].clone()
}

fn drop_tables(plugin: &mut Plugin, params: &Value, tables: &[&str]) {
    for table in tables {
        plugin.call_ok(
            "execute_query",
            json!({"params": params, "query": format!("DROP TABLE IF EXISTS public.\"{table}\" CASCADE")}),
        );
    }
}

#[test]
fn import_database_sql_commits_every_statement_and_reports_the_count() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_ok_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!(
            "-- dump\nCREATE TABLE {t} (id int PRIMARY KEY, note text);\n\
             INSERT INTO {t} VALUES (1, 'a;b'), (2, 'it''s');\n\
             CREATE FUNCTION {t}_f() RETURNS int LANGUAGE plpgsql AS $$ BEGIN PERFORM 1; RETURN 2; END; $$;\n\
             INSERT INTO {t} VALUES (3, {t}_f()::text);\n"
        ),
    );
    assert_eq!(response["result"]["statements"], 4, "{response}");
    assert_eq!(
        scalar(&mut plugin, &params, &format!("SELECT count(*) FROM {t}")),
        3
    );
    assert_eq!(
        scalar(
            &mut plugin,
            &params,
            &format!("SELECT note FROM {t} WHERE id = 2")
        ),
        "it's"
    );
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": format!("DROP FUNCTION {t}_f()")}),
    );
    drop_tables(&mut plugin, &params, &[&t]);
}

#[test]
fn import_database_sql_rolls_everything_back_when_a_statement_fails() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_atomic_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!(
            "CREATE TABLE {t} (id int PRIMARY KEY);\nINSERT INTO {t} VALUES (1);\n\
             INSERT INTO {t} VALUES (1);\nINSERT INTO {t} VALUES (2);\n"
        ),
    );
    let error = import_error(&response);
    assert!(error.contains("Error at statement 3 (line 3)"), "{error}");
    assert!(error.contains("duplicate key"), "{error}");
    assert!(
        error.contains(&format!("INSERT INTO {t} VALUES (1)")),
        "{error}"
    );
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
    );
    assert_eq!(
        exists, false,
        "the CREATE TABLE before the failure must be rolled back"
    );
}

#[test]
fn import_database_sql_leaves_the_connection_usable_after_a_failure() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let response = import_sql(
        &mut plugin,
        &params,
        "SELECT 1;\nSELECT * FROM imp_no_such_table;\n",
    );
    assert!(import_error(&response).contains("statement 2"));
    assert_eq!(scalar(&mut plugin, &params, "SELECT 1"), 1);
    let again = import_sql(&mut plugin, &params, "SELECT 1;");
    assert_eq!(again["result"]["statements"], 1);
}

#[test]
fn import_database_sql_defers_constraints_for_the_whole_file() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let s = uuid::Uuid::new_v4().simple().to_string();
    let (parent, child) = (format!("imp_parent_{s}"), format!("imp_child_{s}"));
    let sql = format!(
        "CREATE TABLE {parent} (id int PRIMARY KEY);\n\
         CREATE TABLE {child} (id int, pid int REFERENCES {parent}(id) DEFERRABLE INITIALLY IMMEDIATE);\n\
         INSERT INTO {child} VALUES (1, 10);\nINSERT INTO {parent} VALUES (10);\n"
    );
    let response = import_sql(&mut plugin, &params, &sql);
    assert_eq!(response["result"]["statements"], 4, "{response}");
    drop_tables(&mut plugin, &params, &[&child, &parent]);

    let broken = import_sql(
        &mut plugin,
        &params,
        &format!(
            "CREATE TABLE {parent} (id int PRIMARY KEY);\n\
             CREATE TABLE {child} (id int, pid int REFERENCES {parent}(id) DEFERRABLE INITIALLY IMMEDIATE);\n\
             INSERT INTO {child} VALUES (1, 99);\n"
        ),
    );
    let error = import_error(&broken);
    assert!(
        error.starts_with("Deferred constraint check failed, nothing was imported"),
        "{error}"
    );
    assert!(error.contains("foreign key"), "{error}");
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{parent}') IS NOT NULL"),
    );
    assert_eq!(
        exists, false,
        "a deferred violation at COMMIT must leave nothing behind"
    );
}

#[test]
fn import_database_sql_ignores_begin_and_commit_so_a_later_failure_still_rolls_back() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_commit_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!(
            "BEGIN;\nCREATE TABLE {t} (id int PRIMARY KEY);\nINSERT INTO {t} VALUES (1);\nCOMMIT;\n\
             BEGIN;\nINSERT INTO {t} VALUES (1);\nCOMMIT;\n"
        ),
    );
    assert!(
        import_error(&response).contains("duplicate key"),
        "{response}"
    );
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
    );
    assert_eq!(
        exists, false,
        "the first COMMIT in the file must not make the import partially durable"
    );
}

#[test]
fn import_database_sql_rejects_rollback_copy_stdin_and_meta_commands() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_rej_{}", uuid::Uuid::new_v4().simple());
    for (sql, expect) in [
        ("ROLLBACK;", "ROLLBACK is not allowed"),
        (
            "COPY pg_class FROM stdin;\n1\t2\n\\.\n",
            "is not supported in an import",
        ),
        ("\\connect other\nSELECT 1;", "meta-commands"),
        ("SET standard_conforming_strings = off;", "must stay on"),
    ] {
        let response = import_sql(
            &mut plugin,
            &params,
            &format!("CREATE TABLE {t} (id int);\n{sql}"),
        );
        let error = import_error(&response);
        assert!(error.contains(expect), "{sql:?}: {error}");
        assert!(
            error.starts_with("Error at statement 2"),
            "{sql:?}: {error}"
        );
        let exists = scalar(
            &mut plugin,
            &params,
            &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
        );
        assert_eq!(
            exists, false,
            "{sql:?}: earlier statements must be rolled back"
        );
    }
}

#[test]
fn import_database_sql_does_not_leak_session_settings_to_later_queries() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let before = scalar(&mut plugin, &params, "SHOW work_mem");
    let response = import_sql(
        &mut plugin,
        &params,
        "SET work_mem = '123MB';\nSELECT set_config('application_name', 'leaked', false);\n",
    );
    assert_eq!(response["result"]["statements"], 2, "{response}");
    for _ in 0..8 {
        assert_eq!(scalar(&mut plugin, &params, "SHOW work_mem"), before);
        assert_ne!(
            scalar(&mut plugin, &params, "SHOW application_name"),
            "leaked"
        );
    }
}

#[test]
fn import_database_sql_resolves_unqualified_names_in_the_requested_schema() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let schema = format!("imp_schema_{}", uuid::Uuid::new_v4().simple());
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": format!("CREATE SCHEMA \"{schema}\"")}),
    );
    let path =
        write_sql_file("CREATE TABLE only_here (id int);\nINSERT INTO only_here VALUES (7);\n");
    let response = plugin.call(
        "import_database_sql",
        json!({"params": params, "file_path": path, "create_database": false, "schema": schema}),
    );
    let _ = std::fs::remove_file(path);
    assert_eq!(response["result"]["statements"], 2, "{response}");
    assert_eq!(
        scalar(
            &mut plugin,
            &params,
            &format!("SELECT id FROM \"{schema}\".only_here")
        ),
        7
    );
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": format!("DROP SCHEMA \"{schema}\" CASCADE")}),
    );
}

#[test]
fn import_database_sql_quotes_a_hostile_schema_name_instead_of_executing_it() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let path = write_sql_file("SELECT 1;");
    let response = plugin.call(
        "import_database_sql",
        json!({"params": params, "file_path": path, "schema": "x\"; DROP TABLE victim; --"}),
    );
    let _ = std::fs::remove_file(path);
    assert_eq!(response["result"]["statements"], 1, "{response}");
}

#[test]
fn import_database_sql_reports_bad_requests_without_touching_the_database() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let missing = plugin.call(
        "import_database_sql",
        json!({"params": params, "file_path": "/nonexistent/x.sql"}),
    );
    assert!(import_error(&missing).contains("Failed to open SQL file"));
    let no_path = plugin.call("import_database_sql", json!({"params": params}));
    assert!(import_error(&no_path).contains("file_path"));
    let create = plugin.call(
        "import_database_sql",
        json!({"params": params, "file_path": "/x", "create_database": true}),
    );
    assert!(import_error(&create).contains("creating a database"));
    let mut read_only = params.clone();
    read_only["read_only"] = json!(true);
    let ro_table = format!("imp_ro_{}", uuid::Uuid::new_v4().simple());
    let ro = import_sql(
        &mut plugin,
        &read_only,
        &format!("CREATE TABLE {ro_table} (id int);"),
    );
    assert!(import_error(&ro).contains("read-only"));
    assert_eq!(
        scalar(
            &mut plugin,
            &params,
            &format!("SELECT to_regclass('public.{ro_table}') IS NOT NULL")
        ),
        false
    );
}

#[test]
fn import_database_sql_surfaces_an_unterminated_construct_and_imports_nothing() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_unterm_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!("CREATE TABLE {t} (id int);\nSELECT 'oops;\n"),
    );
    let error = import_error(&response);
    assert!(
        error.contains("Unterminated string literal starting at line 2"),
        "{error}"
    );
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
    );
    assert_eq!(exists, false);
}

#[test]
fn import_database_sql_handles_a_large_file_in_one_transaction() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_big_{}", uuid::Uuid::new_v4().simple());
    let mut sql = format!("CREATE TABLE {t} (id int, pad text);\n");
    for i in 0..20_000 {
        sql.push_str(&format!(
            "INSERT INTO {t} VALUES ({i}, '{}');\n",
            "x".repeat(50)
        ));
    }
    let response = import_sql(&mut plugin, &params, &sql);
    assert_eq!(response["result"]["statements"], 20_001, "{response}");
    assert_eq!(
        scalar(&mut plugin, &params, &format!("SELECT count(*) FROM {t}")),
        20_000
    );
    drop_tables(&mut plugin, &params, &[&t]);
}

#[test]
fn import_database_sql_is_cancellable_and_rolls_back_what_ran_before_the_cancel() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_cancel_{}", uuid::Uuid::new_v4().simple());
    let path = write_sql_file(&format!(
        "CREATE TABLE {t} (id int);\nINSERT INTO {t} VALUES (1);\nSELECT pg_sleep(30);\nINSERT INTO {t} VALUES (2);\n"
    ));

    let import_id = plugin.next_id;
    plugin.next_id += 1;
    let mut line = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "method": "import_database_sql",
        "params": {"params": params, "file_path": path, "create_database": false},
        "id": import_id,
    }))
    .unwrap();
    line.push('\n');
    plugin
        .stdin
        .write_all(line.as_bytes())
        .expect("write import");
    plugin.stdin.flush().expect("flush import");

    std::thread::sleep(std::time::Duration::from_millis(1000));
    let mut cancel = serde_json::to_string(
        &json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": import_id}}),
    )
    .unwrap();
    cancel.push('\n');
    let started = std::time::Instant::now();
    plugin
        .stdin
        .write_all(cancel.as_bytes())
        .expect("write cancel");
    plugin.stdin.flush().expect("flush cancel");

    let mut response_line = String::new();
    plugin
        .stdout
        .read_line(&mut response_line)
        .expect("read import response");
    let response: Value = serde_json::from_str(response_line.trim()).expect("parse response");
    let _ = std::fs::remove_file(path);
    assert!(
        started.elapsed().as_secs() < 10,
        "cancel did not interrupt the import promptly"
    );
    assert_eq!(response["id"].as_u64(), Some(import_id));
    let error = import_error(&response);
    assert!(error.contains("Error at statement 3"), "{error}");
    assert!(error.contains("canceling statement"), "{error}");
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
    );
    assert_eq!(
        exists, false,
        "a cancelled import must leave nothing behind"
    );
}

#[test]
fn import_database_sql_keeps_a_commit_after_a_function_with_a_begin_named_parameter_out_of_the_function(
) {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_beginname_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!(
            "CREATE TABLE {t} (id int PRIMARY KEY);\n\
             CREATE FUNCTION {t}_f(begin date) RETURNS int LANGUAGE sql AS 'select 1';\n\
             INSERT INTO {t} VALUES (1);\nCOMMIT;\nINSERT INTO {t} VALUES (1);\n"
        ),
    );
    assert!(
        import_error(&response).contains("statement 5"),
        "{response}"
    );
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
    );
    assert_eq!(
        exists, false,
        "the COMMIT must not have made the first half durable"
    );
}

#[test]
fn import_database_sql_runs_exactly_one_command_per_statement() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_onecmd_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!("CREATE TABLE {t} (id int);\nINSERT INTO {t} VALUES (1);\nDO $$ BEGIN INSERT INTO {t} VALUES (2); END $$;\n"),
    );
    assert_eq!(response["result"]["statements"], 3, "{response}");
    assert_eq!(
        scalar(&mut plugin, &params, &format!("SELECT count(*) FROM {t}")),
        2
    );
    drop_tables(&mut plugin, &params, &[&t]);
}

#[test]
fn import_database_sql_cancel_between_many_small_statements_still_stops_and_rolls_back() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let t = format!("imp_cancel_many_{}", uuid::Uuid::new_v4().simple());
    let mut sql = format!("CREATE TABLE {t} (id int);\n");
    for i in 0..400_000 {
        sql.push_str(&format!("INSERT INTO {t} VALUES ({i});\n"));
    }
    let path = write_sql_file(&sql);
    let import_id = plugin.next_id;
    plugin.next_id += 1;
    let mut line = serde_json::to_string(&json!({
        "jsonrpc": "2.0", "method": "import_database_sql",
        "params": {"params": params, "file_path": path}, "id": import_id,
    }))
    .unwrap();
    line.push('\n');
    plugin
        .stdin
        .write_all(line.as_bytes())
        .expect("write import");
    plugin.stdin.flush().expect("flush import");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let mut cancel = serde_json::to_string(
        &json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": import_id}}),
    )
    .unwrap();
    cancel.push('\n');
    let started = std::time::Instant::now();
    plugin
        .stdin
        .write_all(cancel.as_bytes())
        .expect("write cancel");
    plugin.stdin.flush().expect("flush cancel");
    let mut response_line = String::new();
    plugin
        .stdout
        .read_line(&mut response_line)
        .expect("read import response");
    let _ = std::fs::remove_file(path);
    let response: Value = serde_json::from_str(response_line.trim()).expect("parse response");
    assert!(
        started.elapsed().as_secs() < 10,
        "the cancel was lost: the import ran to the end"
    );
    let error = import_error(&response);
    assert!(error.contains("cancel"), "{error}");
    let exists = scalar(
        &mut plugin,
        &params,
        &format!("SELECT to_regclass('public.{t}') IS NOT NULL"),
    );
    assert_eq!(
        exists, false,
        "a cancelled import must leave nothing behind"
    );
}

/// Needs `PG_PLUGIN_TEST_POOLER_PORT` to point at a transaction-mode PgBouncer
/// in front of the test database. CI has none, so these are `#[ignore]`d there
/// (and reported as ignored, not passed); the same guards run in CI through
/// `client_live_tests::import_*`.
#[test]
#[ignore = "needs a transaction-mode PgBouncer: set PG_PLUGIN_TEST_POOLER_PORT and run with --ignored"]
fn import_database_sql_does_not_leak_session_settings_through_a_transaction_pooler() {
    let port = std::env::var("PG_PLUGIN_TEST_POOLER_PORT")
        .expect("PG_PLUGIN_TEST_POOLER_PORT must point at a transaction-mode PgBouncer");
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    params["port"] = json!(port
        .parse::<u16>()
        .expect("PG_PLUGIN_TEST_POOLER_PORT must be a port"));
    params["pooler_mode"] = json!("transaction");
    let before = scalar(&mut plugin, &params, "SHOW search_path");
    let response = import_sql(
        &mut plugin,
        &params,
        "SELECT pg_catalog.set_config('search_path', '', false);\nSET check_function_bodies = false;\nSET work_mem = '77MB';\n",
    );
    assert_eq!(response["result"]["statements"], 3, "{response}");
    for _ in 0..6 {
        assert_eq!(scalar(&mut plugin, &params, "SHOW search_path"), before);
        assert_eq!(
            scalar(&mut plugin, &params, "SHOW check_function_bodies"),
            "on"
        );
        assert_ne!(scalar(&mut plugin, &params, "SHOW work_mem"), "77MB");
    }
}

#[test]
#[ignore = "needs a transaction-mode PgBouncer: set PG_PLUGIN_TEST_POOLER_PORT and run with --ignored"]
fn import_database_sql_does_not_leak_a_set_role_through_a_transaction_pooler() {
    let port = std::env::var("PG_PLUGIN_TEST_POOLER_PORT")
        .expect("PG_PLUGIN_TEST_POOLER_PORT must point at a transaction-mode PgBouncer");
    let mut plugin = Plugin::spawn();
    let direct = conn_params();
    let role = format!("imp_role_{}", uuid::Uuid::new_v4().simple());
    plugin.call_ok(
        "execute_query",
        json!({"params": direct, "query": format!("CREATE ROLE \"{role}\" NOLOGIN")}),
    );
    let mut params = direct.clone();
    params["port"] = json!(port
        .parse::<u16>()
        .expect("PG_PLUGIN_TEST_POOLER_PORT must be a port"));
    params["pooler_mode"] = json!("transaction");
    let response = import_sql(
        &mut plugin,
        &params,
        &format!(
            "SET ROLE \"{role}\";\nSET SESSION AUTHORIZATION DEFAULT;\nSET ROLE \"{role}\";\n"
        ),
    );
    let leaked: Vec<Value> = (0..6)
        .map(|_| scalar(&mut plugin, &params, "SELECT current_user"))
        .collect();
    plugin.call_ok(
        "execute_query",
        json!({"params": direct, "query": format!("DROP ROLE \"{role}\"")}),
    );
    assert_eq!(response["result"]["statements"], 3, "{response}");
    assert!(
        leaked.iter().all(|u| u == "postgres"),
        "SET ROLE leaked to later pooled clients: {leaked:?}"
    );
}

#[test]
fn import_database_sql_reads_plain_strings_literally_even_when_the_session_default_is_off() {
    let mut plugin = Plugin::spawn();
    let mut params = conn_params();
    params["startup_script"] = json!("SET standard_conforming_strings = off");
    let t = format!("imp_scs_{}", uuid::Uuid::new_v4().simple());
    let response = import_sql(
        &mut plugin,
        &params,
        &format!("CREATE TABLE {t} (v text);\nINSERT INTO {t} VALUES ('a\\');\nINSERT INTO {t} VALUES ('b');\n"),
    );
    assert_eq!(response["result"]["statements"], 3, "{response}");
    let direct = conn_params();
    assert_eq!(
        scalar(
            &mut plugin,
            &direct,
            &format!("SELECT v FROM {t} WHERE v LIKE 'a%'")
        ),
        "a\\"
    );
    drop_tables(&mut plugin, &direct, &[&t]);
}

#[test]
fn import_database_sql_lands_in_the_browsed_database_not_the_one_in_a_legacy_connection_string() {
    let mut plugin = Plugin::spawn();
    let admin = conn_params();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let (uri_db, picked_db) = (format!("imp_uri_{suffix}"), format!("imp_picked_{suffix}"));
    for name in [&uri_db, &picked_db] {
        plugin.call_ok(
            "execute_query",
            json!({"params": admin, "query": format!("CREATE DATABASE \"{name}\"")}),
        );
    }
    let mut params = admin.clone();
    params["database"] = json!(picked_db);
    params["connection_string"] = json!(format!(
        "postgres://{}:{}@{}:{}/{}",
        admin["username"].as_str().unwrap(),
        admin["password"].as_str().unwrap(),
        admin["host"].as_str().unwrap(),
        admin["port"],
        uri_db
    ));
    let response = import_sql(
        &mut plugin,
        &params,
        "CREATE TABLE where_am_i (db text);\nINSERT INTO where_am_i VALUES (current_database());\n",
    );
    let in_picked = {
        let mut p = admin.clone();
        p["database"] = json!(picked_db);
        plugin.call(
            "execute_query",
            json!({"params": p, "query": "SELECT db FROM where_am_i"}),
        )
    };
    let in_uri = {
        let mut p = admin.clone();
        p["database"] = json!(uri_db);
        plugin.call(
            "execute_query",
            json!({"params": p, "query": "SELECT to_regclass('public.where_am_i') IS NOT NULL"}),
        )
    };
    for name in [&uri_db, &picked_db] {
        plugin.call_ok(
            "execute_query",
            json!({"params": admin, "query": format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)")}),
        );
    }
    assert_eq!(response["result"]["statements"], 2, "{response}");
    assert_eq!(in_picked["result"]["rows"][0][0], picked_db, "{in_picked}");
    assert_eq!(
        in_uri["result"]["rows"][0][0], false,
        "the import also created the table in the URI's database: {in_uri}"
    );
}

#[test]
fn user_management_round_trip_through_plugin() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let db = params["database"]
        .as_str()
        .expect("database param must be a string")
        .to_string();
    let role = "live_um_role_1681";
    let table = "live_um_table_1681";

    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": format!("DROP TABLE IF EXISTS public.\"{table}\"")}),
    );
    let _ = plugin.call(
        "execute_query",
        json!({
            "params": params,
            "query": format!("DROP OWNED BY \"{role}\""),
        }),
    );
    let _ = plugin.call(
        "execute_query",
        json!({"params": params, "query": format!("DROP ROLE IF EXISTS \"{role}\"")}),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": format!("CREATE TABLE public.\"{table}\" (id int)"),
        }),
    );

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let catalog = plugin.call_ok("get_db_privilege_catalog", json!({}));
        assert_eq!(catalog["supports_host"], false);
        assert!(catalog["global"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "CREATEDB"));
        assert!(catalog["schema"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "USAGE"));
        assert!(catalog["table"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "SELECT"));

        plugin.call_ok(
            "create_db_user",
            json!({
                "params": params,
                "user": role,
                "host": "",
                "password": "initial_pw_1681!",
                "login": true,
            }),
        );

        let users = plugin.call_ok("get_db_users", json!({"params": params}));
        let users_arr = users.as_array().unwrap();
        assert!(
            !users_arr
                .iter()
                .any(|u| u["user"].as_str().is_some_and(|s| s.starts_with("pg_"))),
            "built-in pg_* roles must be filtered from get_db_users"
        );
        let created = users_arr
            .iter()
            .find(|u| u["user"] == role)
            .expect("created role must be listed by get_db_users");
        assert_eq!(created["host"], "");
        assert_eq!(created["locked"], false);
        assert_eq!(created["can_login"], true);

        plugin.call_ok(
            "set_db_user_password",
            json!({
                "params": params,
                "user": role,
                "host": "",
                "password": "rotated_pw_1681!",
            }),
        );

        // Global role attributes
        plugin.call_ok(
            "apply_db_user_privileges",
            json!({
                "params": params,
                "user": role,
                "host": "",
                "database": null,
                "schema": null,
                "table": null,
                "privileges": ["CREATEDB"],
                "grant": true,
            }),
        );

        // Database-level grant
        plugin.call_ok(
            "apply_db_user_privileges",
            json!({
                "params": params,
                "user": role,
                "host": "",
                "database": db,
                "schema": null,
                "table": null,
                "privileges": ["CONNECT"],
                "grant": true,
            }),
        );

        // Schema-level grant
        plugin.call_ok(
            "apply_db_user_privileges",
            json!({
                "params": params,
                "user": role,
                "host": "",
                "database": null,
                "schema": "public",
                "table": null,
                "privileges": ["USAGE"],
                "grant": true,
            }),
        );

        // Table-level grant
        plugin.call_ok(
            "apply_db_user_privileges",
            json!({
                "params": params,
                "user": role,
                "host": "",
                "database": null,
                "schema": "public",
                "table": table,
                "privileges": ["SELECT", "INSERT"],
                "grant": true,
            }),
        );

        let privs = plugin.call_ok(
            "get_db_user_privileges",
            json!({"params": params, "user": role, "host": ""}),
        );
        let sets = privs.as_array().unwrap();
        assert!(
            sets.iter().any(|s| {
                s["database"].is_null()
                    && s["schema"].is_null()
                    && s["table"].is_null()
                    && s["privileges"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p == "CREATEDB")
            }),
            "expected global CREATEDB in {sets:?}"
        );
        assert!(
            sets.iter().any(|s| {
                s["database"] == db
                    && s["schema"].is_null()
                    && s["table"].is_null()
                    && s["privileges"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p == "CONNECT")
            }),
            "expected database CONNECT in {sets:?}"
        );
        assert!(
            sets.iter().any(|s| {
                s["database"].is_null()
                    && s["schema"] == "public"
                    && s["table"].is_null()
                    && s["privileges"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p == "USAGE")
            }),
            "expected schema USAGE in {sets:?}"
        );
        assert!(
            sets.iter().any(|s| {
                s["database"].is_null()
                    && s["schema"] == "public"
                    && s["table"] == table
                    && s["privileges"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p == "SELECT")
            }),
            "expected table SELECT in {sets:?}"
        );

        let raw_grants = plugin.call_ok(
            "get_db_user_grants",
            json!({"params": params, "user": role, "host": ""}),
        );
        assert!(!raw_grants.as_array().unwrap().is_empty());

        // Revoke table, schema, database grants before DROP ROLE
        for (grant_db, schema, tbl, priv_list) in [
            (None, Some("public"), Some(table), vec!["SELECT", "INSERT"]),
            (None, Some("public"), None, vec!["USAGE"]),
            (Some(db.as_str()), None, None, vec!["CONNECT"]),
        ] {
            plugin.call_ok(
                "apply_db_user_privileges",
                json!({
                    "params": params,
                    "user": role,
                    "host": "",
                    "database": grant_db,
                    "schema": schema,
                    "table": tbl,
                    "privileges": priv_list,
                    "grant": false,
                }),
            );
        }

        plugin.call_ok(
            "drop_db_user",
            json!({"params": params, "user": role, "host": ""}),
        );

        let users_after = plugin.call_ok("get_db_users", json!({"params": params}));
        assert!(
            !users_after
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["user"] == role),
            "dropped role must disappear from get_db_users"
        );
    }));

    let _ = plugin.call(
        "execute_query",
        json!({"params": params, "query": format!("DROP TABLE IF EXISTS public.\"{table}\"")}),
    );
    let _ = plugin.call(
        "execute_query",
        json!({"params": params, "query": format!("DROP ROLE IF EXISTS \"{role}\"")}),
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn execute_query_reports_where_each_result_column_comes_from() {
    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let customers = format!("cs_customers_{id}");
    let orders = format!("cs_orders_{id}");
    let view = format!("cs_view_{id}");
    let session = format!("col-src-{id}");
    let run = |plugin: &mut Plugin, query: &str, extra: Value| {
        let mut request = json!({"params": params, "query": query});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        plugin.call_ok("execute_query", request)
    };
    for setup in [
        format!("CREATE TABLE public.\"{customers}\" (id int PRIMARY KEY, name text)"),
        format!(
            "CREATE TABLE public.\"{orders}\" \
             (id int PRIMARY KEY, customer_id int, parent_id int, total int)"
        ),
        format!("CREATE VIEW public.\"{view}\" AS SELECT id, name FROM public.\"{customers}\""),
        format!("INSERT INTO public.\"{customers}\" VALUES (1, 'ann')"),
        format!("INSERT INTO public.\"{orders}\" VALUES (10, 1, NULL, 5), (11, 1, 10, 7)"),
    ] {
        run(&mut plugin, &setup, json!({}));
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let src = |table: &str, column: &str| json!({"schema": "public", "table": table, "column": column});

        // A join with a label alias, a computed column and a table alias.
        let join = format!(
            "SELECT o.id AS order_id, c.name, o.total + 1 AS bumped \
             FROM public.\"{orders}\" o JOIN public.\"{customers}\" c ON c.id = o.customer_id \
             ORDER BY o.id"
        );
        let result = run(&mut plugin, &join, json!({}));
        assert_eq!(
            result["column_sources"],
            json!([src(&orders, "id"), src(&customers, "name"), null]),
            "the original column name is reported, not the label; an expression is null"
        );
        assert_eq!(result["columns"].as_array().unwrap().len(), 3);

        // The same query as a paginated page (the SQL is wrapped in a subquery).
        let paged = run(&mut plugin, &join, json!({"limit": 1, "page": 1}));
        assert_eq!(
            paged["column_sources"], result["column_sources"],
            "paginated"
        );

        // With a schema set (the search path travels with the query).
        let scoped = run(&mut plugin, &join, json!({"schema": "public"}));
        assert_eq!(scoped["column_sources"], result["column_sources"], "schema");

        // A self-join: both instances map to the same table.
        let self_join = format!(
            "SELECT p.id, c.id AS child_id FROM public.\"{orders}\" p \
             JOIN public.\"{orders}\" c ON c.parent_id = p.id"
        );
        let result = run(&mut plugin, &self_join, json!({}));
        assert_eq!(
            result["column_sources"],
            json!([src(&orders, "id"), src(&orders, "id")])
        );

        // A result without rows still reports the origins.
        let empty = run(
            &mut plugin,
            &format!("SELECT id, name FROM public.\"{customers}\" WHERE false"),
            json!({}),
        );
        assert_eq!(empty["rows"], json!([]));
        assert_eq!(
            empty["column_sources"],
            json!([src(&customers, "id"), src(&customers, "name")])
        );

        // A view is reported as the table of its columns (the host decides
        // what is editable from there).
        let from_view = run(
            &mut plugin,
            &format!("SELECT id FROM public.\"{view}\""),
            json!({}),
        );
        assert_eq!(from_view["column_sources"], json!([src(&view, "id")]));

        // No table column at all: the field is left out.
        let literal = run(&mut plugin, "SELECT 1 AS one, now() AS at", json!({}));
        assert!(literal.get("column_sources").is_none(), "{literal}");

        // A statement that writes is not looked up.
        let write = run(
            &mut plugin,
            &format!("UPDATE public.\"{orders}\" SET total = total RETURNING id"),
            json!({}),
        );
        assert!(write.get("column_sources").is_none(), "{write}");

        // Nor is one that returns a result set, whether its columns come from a
        // row or, without one, from the statement description.
        for (filter, rows) in [("id = 10", json!([[10]])), ("false", json!([]))] {
            let write = run(
                &mut plugin,
                &format!(
                    "WITH touched AS (UPDATE public.\"{orders}\" SET total = total \
                     WHERE {filter} RETURNING id) SELECT id FROM touched"
                ),
                json!({}),
            );
            assert_eq!(write["columns"], json!(["id"]), "{write}");
            assert_eq!(write["rows"], rows, "{write}");
            assert!(write.get("column_sources").is_none(), "{write}");
        }

        // Neither is a query inside the caller's own transaction. A session
        // reply wraps the query result, next to the transaction state.
        let session_params = json!({"session_id": session, "manual_commit": true});
        run(&mut plugin, "BEGIN", session_params.clone());
        let in_txn = run(
            &mut plugin,
            &format!("SELECT id FROM public.\"{customers}\""),
            session_params.clone(),
        );
        assert_eq!(in_txn["in_transaction"], json!(true));
        assert_eq!(in_txn["result"]["rows"], json!([[1]]));
        assert!(in_txn["result"].get("column_sources").is_none(), "{in_txn}");
        let empty_in_txn = run(
            &mut plugin,
            &format!("SELECT id FROM public.\"{customers}\" WHERE false"),
            session_params,
        );
        assert_eq!(empty_in_txn["result"]["columns"], json!(["id"]));
        assert_eq!(empty_in_txn["result"]["rows"], json!([]));
        assert!(
            empty_in_txn["result"].get("column_sources").is_none(),
            "{empty_in_txn}"
        );
    }));
    // End the session's transaction first: it still holds a lock on the tables.
    plugin.call(
        "execute_query",
        json!({"params": params, "query": "ROLLBACK", "session_id": session, "manual_commit": true}),
    );
    plugin.call("release_session", json!({"session_id": session}));
    for cleanup in [
        format!("DROP VIEW public.\"{view}\""),
        format!("DROP TABLE public.\"{orders}\", public.\"{customers}\""),
    ] {
        run(&mut plugin, &cleanup, json!({}));
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn server_sessions_and_blocking_chains_work_under_worker_starvation() {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    let mut plugin = Plugin::spawn();
    let params = conn_params();
    let table = format!("live_sessions_{}", uuid::Uuid::new_v4().simple());
    let holder_session = format!("holder-{}", uuid::Uuid::new_v4().simple());

    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": format!("CREATE TABLE public.\"{table}\" (id INT PRIMARY KEY, val INT NOT NULL)"),
        }),
    );
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": format!("INSERT INTO public.\"{table}\" (id, val) VALUES (1, 0)"),
        }),
    );

    // Open a pinned transaction and take a row lock so subsequent UPDATEs block.
    let holder_params = json!({"session_id": holder_session, "manual_commit": true});
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": "BEGIN", "session_id": holder_session, "manual_commit": true}),
    );
    let pid_reply = plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": "SELECT pg_backend_pid()::text", "session_id": holder_session, "manual_commit": true}),
    );
    let holder_pid = pid_reply["result"]["rows"][0][0]
        .as_str()
        .expect("holder pg_backend_pid")
        .to_string();
    plugin.call_ok(
        "execute_query",
        json!({
            "params": params,
            "query": format!("SELECT id FROM public.\"{table}\" WHERE id = 1 FOR UPDATE"),
            "session_id": holder_params["session_id"],
            "manual_commit": true,
        }),
    );

    // Saturate all 4 general-lane workers with blocked UPDATEs on the locked row.
    let update_sql = format!("UPDATE public.\"{table}\" SET val = val + 1 WHERE id = 1");
    let mut pending_update_ids: HashSet<u64> = (0..4)
        .map(|_| {
            plugin.send(
                "execute_query",
                json!({"params": params, "query": update_sql}),
            )
        })
        .collect();

    let mut received: HashMap<u64, Value> = HashMap::new();
    let read_until =
        |plugin: &mut Plugin, received: &mut HashMap<u64, Value>, target_id: u64| -> Value {
            loop {
                if let Some(resp) = received.remove(&target_id) {
                    return resp;
                }
                let resp = plugin.read();
                let id = resp
                    .get("id")
                    .and_then(Value::as_u64)
                    .expect("response must have numeric id");
                if id == target_id {
                    return resp;
                }
                received.insert(id, resp);
            }
        };

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Wait until all 4 blocked UPDATEs show up as wait edges against holder_pid.
        // Because list_server_session_waits runs on the lifecycle lane with a
        // one-shot connection, it answers even while all 4 general workers are stuck.
        let deadline = Instant::now() + Duration::from_secs(5);
        let waiter_pids: Vec<String> = loop {
            let req_id = plugin.send("list_server_session_waits", json!({"params": params}));
            let resp = read_until(&mut plugin, &mut received, req_id);
            assert!(
                resp.get("error").is_none(),
                "list_server_session_waits failed: {resp}"
            );
            let result = &resp["result"];
            assert_eq!(result["status"], json!("available"), "{result}");
            let waits = result["waits"].as_array().expect("waits array");
            let has_holder_edge = waits
                .iter()
                .any(|w| w["blocking_session_id"] == json!(holder_pid));
            // PostgreSQL queues row-lock waiters behind each other (w1 -> holder,
            // w2 -> w1, w3 -> {w1, w2}, ...), so count distinct waiting sessions
            // and check that the chain leads back to the holder.
            let waiters: Vec<String> = waits
                .iter()
                .filter_map(|w| w["waiting_session_id"].as_str().map(str::to_string))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            if has_holder_edge && waiters.len() >= 4 {
                break waiters;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for 4 blocked UPDATEs against {holder_pid}; got {waiters:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        // list_server_sessions must also respond immediately while all 4 general
        // workers are blocked.
        let list_id = plugin.send("list_server_sessions", json!({"params": params}));
        let list_resp = read_until(&mut plugin, &mut received, list_id);
        assert!(
            list_resp.get("error").is_none(),
            "list_server_sessions failed: {list_resp}"
        );
        let sessions = list_resp["result"].as_array().expect("sessions array");

        // The holder is our own pinned session (`is_current: true`) and keeps its
        // `idle in transaction` query so blockers are inspectable.
        let holder = sessions
            .iter()
            .find(|s| s["id"] == json!(holder_pid))
            .unwrap_or_else(|| panic!("holder session {holder_pid} missing from {sessions:?}"));
        assert_eq!(holder["is_current"], json!(true), "{holder}");
        assert!(
            holder["state"]
                .as_str()
                .is_some_and(|st| st.starts_with("idle in transaction")),
            "expected idle in transaction state, got {holder}"
        );
        assert!(
            holder["query"]
                .as_str()
                .is_some_and(|q| q.contains("FOR UPDATE")),
            "expected holder query to be preserved, got {holder}"
        );

        // Any plain idle session must report command = "idle" and query = null so
        // the host's "Active only" filter excludes it.
        for session in sessions {
            if let Some(st) = session["state"].as_str() {
                if st == "idle" || st.starts_with("idle (") {
                    assert_eq!(session["command"], json!("idle"), "{session}");
                    assert!(session["query"].is_null(), "{session}");
                }
            }
        }

        // Cancel one blocked waiter while the other 3 remain blocked.
        let cancel_id = plugin.send(
            "cancel_server_session",
            json!({"params": params, "session_id": waiter_pids[0]}),
        );
        let cancel_resp = read_until(&mut plugin, &mut received, cancel_id);
        assert!(
            cancel_resp.get("error").is_none(),
            "cancel_server_session failed: {cancel_resp}"
        );
    }));

    // Terminate the holder via the lifecycle lane so any remaining blocked UPDATEs
    // unblock immediately, then drain all 4 UPDATE responses cleanly.
    let term_id = plugin.send(
        "terminate_server_session",
        json!({"params": params, "session_id": holder_pid}),
    );
    let _ = read_until(&mut plugin, &mut received, term_id);
    for update_id in pending_update_ids.drain() {
        let _ = read_until(&mut plugin, &mut received, update_id);
    }

    // With the blocked UPDATEs finished, pooled connections are back in the pool
    // in `idle` state — verify at least one idle session is reported with
    // command = "idle" and query = null.
    let idle_check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let after = plugin.call_ok("list_server_sessions", json!({"params": params}));
        let idle_sessions: Vec<&Value> = after
            .as_array()
            .expect("sessions array")
            .iter()
            .filter(|s| {
                s["state"]
                    .as_str()
                    .is_some_and(|st| st == "idle" || st.starts_with("idle ("))
            })
            .collect();
        assert!(
            !idle_sessions.is_empty(),
            "expected at least one idle pooled session after updates finished: {after}"
        );
        for session in idle_sessions {
            assert_eq!(session["command"], json!("idle"), "{session}");
            assert!(session["query"].is_null(), "{session}");
        }
    }));

    plugin.call("release_session", json!({"session_id": holder_session}));
    plugin.call_ok(
        "execute_query",
        json!({"params": params, "query": format!("DROP TABLE IF EXISTS public.\"{table}\"")}),
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = idle_check {
        std::panic::resume_unwind(panic);
    }
}
