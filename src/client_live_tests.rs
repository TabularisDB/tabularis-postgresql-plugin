//! Live-database integration tests for `client.rs`'s pool-cache eviction and
//! error formatting (#132).
//!
//! These need a reachable PostgreSQL and are `#[ignore]` by default — run with
//! `cargo test -- --include-ignored client_live_tests`. They target the
//! `tabularis-postgres-demo` podman container (postgres:16-alpine on
//! 127.0.0.1:54320, user `postgres`, password `password`, db `testdb`), but any
//! Postgres reachable via the `PG_PLUGIN_TEST_*` env vars works. Set
//! `PG_PLUGIN_TEST_HOST` to opt in; if it's unset the whole module is skipped
//! (not failed) so CI's ordinary `cargo test` stays green without a DB.
//!
//! What these prove that the unit tests in `client_tests.rs` can't: that a
//! failed `test_connection` (wrong password) does not poison the pool cache for
//! a subsequent `test_connection` with the correct password, that no stale
//! cache entry is left behind after a failure, and that the surfaced error no
//! longer carries the full `tokio_postgres::Error` `Debug` dump.

use super::{connection_key, test_connection, POOLS};

#[path = "manual_commit_live_tests.rs"]
mod manual_commit;
use crate::models::ConnectionParams;
use tokio::sync::Mutex;

// Same rationale as `client_tests::POOLS_TEST_LOCK`: `POOLS` is a process-wide
// static and `cleanup_idle_pools` / other concurrent tests sweep every entry,
// not just their own key. Serializes only the live tests below.
static POOLS_TEST_LOCK: Mutex<()> = Mutex::const_new(());

/// Live test DB connection params. Reads `PG_PLUGIN_TEST_*` env vars, falling
/// back to the local podman demo container. Returns `None` when no host is
/// configured so the test harness skips (not fails) these tests in CI.
fn live_params(password: &str) -> Option<ConnectionParams> {
    let host = std::env::var("PG_PLUGIN_TEST_HOST").ok()?;
    let port: u16 = std::env::var("PG_PLUGIN_TEST_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(54320);
    let user = std::env::var("PG_PLUGIN_TEST_USER").unwrap_or_else(|_| "postgres".to_string());
    let database = std::env::var("PG_PLUGIN_TEST_DB").unwrap_or_else(|_| "testdb".to_string());
    Some(ConnectionParams {
        driver: Some("postgresql".to_string()),
        host: Some(host),
        port: Some(port),
        database: Some(database),
        username: Some(user),
        password: Some(password.to_string()),
        ssl_mode: None,
        ssl_ca: None,
        ssl_cert: None,
        ssl_key: None,
        connection_string: None,
        startup_script: None,
        unix_socket_path: None,
        pooler_mode: None,
        read_only: false,
    })
}

/// The correct password for the live test DB (env override or default
/// `password` for the podman demo container).
fn correct_password() -> String {
    std::env::var("PG_PLUGIN_TEST_PASSWORD").unwrap_or_else(|_| "password".to_string())
}

/// The headline #132 regression: a failed connection attempt (wrong password)
/// must not poison the pool cache for a subsequent attempt with the correct
/// password. This test exercises Fix 2 (password-keying) — the wrong and
/// correct passwords produce distinct cache keys, so the correct-password call
/// builds a fresh pool regardless of eviction. The eviction branch (Fix 1) is
/// exercised by `failed_auth_leaves_no_cached_pool` below and by the
/// CI-runnable `get_pool_client_evicts_on_connection_failure` in
/// `client_tests.rs` (which doesn't need a live DB).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn failed_auth_then_correct_auth_succeeds() {
    let _guard = POOLS_TEST_LOCK.lock().await;

    let wrong = live_params("this-is-not-the-password")
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");
    let correct = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");

    // First attempt: wrong password must fail.
    let first = test_connection(&wrong).await;
    assert!(first.is_err(), "wrong password must fail; got {:?}", first);

    // Second attempt: correct password must succeed. This is the regression —
    // before the fix it reused the poisoned pool and failed.
    let second = test_connection(&correct).await;
    assert!(
        second.is_ok(),
        "correct password must succeed after a wrong-password failure; got: {:?}",
        second.err()
    );

    // Clean up the entry the successful call left behind.
    let key = connection_key(&correct);
    POOLS.lock().unwrap().remove(&key);
}

/// After a failed `test_connection` (wrong password), the pool cache must
/// hold no entry for that connection's key — the poisoned pool is evicted
/// (Fix 1), not left to be reused or to linger until the 600s idle sweep.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn failed_auth_leaves_no_cached_pool() {
    let _guard = POOLS_TEST_LOCK.lock().await;

    let wrong = live_params("also-not-the-password").expect("PG_PLUGIN_TEST_HOST not set");
    let key = connection_key(&wrong);

    // Ensure we start clean for this key.
    POOLS.lock().unwrap().remove(&key);

    let result = test_connection(&wrong).await;
    assert!(result.is_err(), "wrong password must fail");

    assert!(
        !POOLS.lock().unwrap().contains_key(&key),
        "a failed connection must not leave a poisoned pool in the cache (#132): \
         key {key} is still present"
    );
}

/// The surfaced error for a failed auth must contain the server's
/// `password authentication failed` message and must NOT carry the full
/// `tokio_postgres::Error` `Debug` dump (`Error { kind: Db, ... }`) that
/// Tabularis shows verbatim in its password prompt (#132 secondary).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn wrong_password_error_message_has_no_debug_dump() {
    let _guard = POOLS_TEST_LOCK.lock().await;

    let wrong = live_params("definitely-wrong").expect("PG_PLUGIN_TEST_HOST not set");

    let err = test_connection(&wrong)
        .await
        .expect_err("wrong password must fail");
    assert!(
        err.contains("password authentication failed"),
        "error should name the auth failure; got: {err}"
    );
    assert!(
        !err.contains("Error { kind:") && !err.contains("DbError"),
        "error must not include the tokio_postgres Debug dump; got: {err}"
    );

    // Clean up any entry (shouldn't be one, but defensive).
    let key = connection_key(&wrong);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #160 / #163: a query against a table with a
/// non-builtin column type (a custom `enum` here) must return rows, not
/// hang. The failure mode under a transaction-mode pooler (#160/#163) is
/// tokio-postgres's internal cached named `typeinfo_statement` — fired for
/// non-builtin result column OIDs — colliding with stale server-side
/// prepared statements across pooler backend reassignment, or hanging on
/// Supavisor.
///
/// This test runs against a *direct* Postgres (no pooler), so it validates
/// the happy path and that the enum type still decodes correctly through the
/// unnamed `query_typed` binary path. It does NOT reproduce the pooler
/// failure — that needs a transaction-mode pooler fixture (see
/// `pooled_txn_enum_column_returns_rows` below for the pinned-path coverage,
/// and the manual PgBouncer matrix documented in the PR body).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn query_with_nonbuiltin_enum_column_returns_rows() {
    use crate::client;
    use crate::handlers::query::execute_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // Unique names so repeated runs (and concurrent test DB users) don't
    // collide. `DROP ... IF EXISTS` is idempotent on both setup and teardown.
    let type_name = "plugin_test_160_color";
    let table_name = "plugin_test_160_enum_table";

    // Setup: create a custom enum type and a table with an enum column, then
    // insert a row. `execute_typed` uses the unnamed protocol with no result
    // columns, so setup itself can't hang on the type-resolution interleave.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('red', 'green', 'blue')"),
        format!("CREATE TABLE {table_name} (id int, color {type_name})"),
        format!("INSERT INTO {table_name} (id, color) VALUES (1, 'red')"),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // The actual regression check: SELECT * from the enum-typed table through
    // the full `execute_query` handler path. Build the JSON params object the
    // host would send (connection fields at the top level; `inner_params`
    // falls back to the value itself when there's no nested `params` key).
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "query": format!("SELECT * FROM {table_name}"),
        "limit": 100,
        "page": 1,
    });

    // Fail fast instead of hanging: the bug manifests as a stall past 120s,
    // so a 30s ceiling catches a regression well before the host-style
    // timeout would, while leaving headroom for a slow podman container.
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query(json!(1), &request_params),
    )
    .await
    .expect(
        "execute_query on an enum-typed table hung past 30s — the #160/#163 regression is present",
    );

    // Success: `result.rows` is a non-empty array.
    assert!(
        response.get("error").is_none(),
        "execute_query should succeed for an enum-typed table; got: {response}"
    );
    let result = response
        .get("result")
        .expect("ok_response carries a `result` object");
    let rows = result
        .get("rows")
        .and_then(|r| r.as_array())
        .expect("`result.rows` is an array");
    assert!(
        !rows.is_empty(),
        "the enum-typed table has one row; got empty rows: {result}"
    );

    // Teardown: drop the test objects, then evict the pool entry this test
    // populated so it doesn't linger for the idle sweep or leak into other
    // tests' cache assertions.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// End-to-end check that the custom wire-decode temporal types
/// (`PgDate`/`PgTime`/`PgTimestamp`/`PgTimestampTz`) extract DATE/TIME/
/// TIMESTAMP/TIMESTAMPTZ columns byte-identically to the `chrono` path they
/// replaced (RUSTSEC-2026-0543, issue #200 — chrono removed, jiff's i16
/// year-range and `%Y` padding divergences fixed by decoding raw wire bytes
/// directly with chrono-matching output). Inserts known temporal values into
/// a scratch table and reads them back through the full `execute_query`
/// handler, then asserts the exact JSON strings the host contract expects:
/// `%Y-%m-%d`, `%H:%M:%S`, `%Y-%m-%d %H:%M:%S` (TIMESTAMPTZ formatted without
/// a zone suffix). The unit-level wire-format proofs live in `extract_tests`
/// (the `date_decodes_*`/`timestamp_decodes_*`/`timestamptz_decodes_*`/
/// `time_decodes_*` tests); this guards the live round-trip.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn temporal_columns_round_trip_through_execute_query() {
    use crate::client;
    use crate::handlers::query::execute_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table_name = format!("plugin_test_200_temporal_{}", uuid::Uuid::new_v4().simple());

    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!(
            "CREATE TABLE {table_name} (\
                d date, t time, ts timestamp, tstz timestamptz\
            )"
        ),
        format!(
            "INSERT INTO {table_name} (d, t, ts, tstz) VALUES \
             ('2026-11-29', '13:45:30', '2026-11-29 13:45:30', '2026-11-29 13:45:30+00')"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "query": format!("SELECT d, t, ts, tstz FROM {table_name}"),
        "limit": 100,
        "page": 1,
    });

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query(json!(1), &request_params),
    )
    .await
    .expect("execute_query on a temporal-typed table hung past 30s");

    assert!(
        response.get("error").is_none(),
        "execute_query should succeed for a temporal-typed table; got: {response}"
    );
    let rows = response
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("`result.rows` is an array");
    assert_eq!(rows.len(), 1, "one inserted row; got: {rows:?}");
    // `execute_query` returns rows as positional arrays in column order
    // (d, t, ts, tstz) — see `query_with_nonbuiltin_enum_column_returns_rows`.
    let row = rows[0].as_array().expect("row is a positional array");
    assert_eq!(row[0], json!("2026-11-29"), "DATE column: {row:?}");
    assert_eq!(row[1], json!("13:45:30"), "TIME column: {row:?}");
    assert_eq!(
        row[2],
        json!("2026-11-29 13:45:30"),
        "TIMESTAMP column: {row:?}"
    );
    assert_eq!(
        row[3],
        json!("2026-11-29 13:45:30"),
        "TIMESTAMPTZ column (UTC, no zone suffix): {row:?}"
    );

    let _ =
        client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table_name}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// End-to-end check that `read_rows` (the lossless table-copy read path, #207)
/// returns full-precision values where `execute_query` truncates: `timestamp(6)`
/// keeps fractional seconds, `timestamptz` keeps the `+00:00` offset, `bytea`
/// >10 KB is returned in full (not the 10 KB preview), and `numeric`/`int8`/
/// `float8`/`bool`/`text`/`uuid` round-trip exactly. Also asserts the response
/// carries the PostgreSQL type name + OID per column.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_returns_lossless_values_for_table_copy() {
    use crate::client;
    use crate::handlers::copy::read_rows;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_207_copy_{}", uuid::Uuid::new_v4().simple());
    // A >10 KB bytea: repeat('AB', 11000) = 11000 hex chars = 11000 bytes
    // (over the 10_240-byte preview cap, so the lossless path differs from
    // execute_query's truncated preview).
    let big_blob = "decode(repeat('AB', 11000), 'hex')".to_string();

    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!(
            "CREATE TABLE {table} (\
                id int8 primary key, ts6 timestamp(6), tstz timestamptz, \
                blob bytea, n numeric(38,10), wide numeric(48,10), nan numeric, \
                f float8, b bool, t text, u uuid\
            )"
        ),
        format!(
            "INSERT INTO {table} (id, ts6, tstz, blob, n, wide, nan, f, b, t, u) VALUES \
             (1, '2026-11-29 13:45:30.345678', '2026-11-29 13:45:30.345678+00', \
             {big_blob}, 12345678901234567890.1234567890, \
             12345678901234567890123456789012345678.1234567890, 'NaN', 2.5, true, \
             'hello', '550e8400-e29b-41d4-a716-446655440000')"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "query": format!("SELECT id, ts6, tstz, blob, n, wide, nan, f, b, t, u FROM {table}"),
        "limit": 100, "page": 1,
    });
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        read_rows(json!(1), &req),
    )
    .await
    .expect("read_rows hung past 30s");
    assert!(
        resp.get("error").is_none(),
        "read_rows should succeed; got: {resp}"
    );

    let result = resp.get("result").expect("ok carries result");
    let columns = result
        .get("columns")
        .and_then(|c| c.as_array())
        .expect("columns array");
    // Column type metadata: name + type + oid per column.
    let col_types: std::collections::HashMap<&str, &str> = columns
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap()))
        .collect();
    assert_eq!(col_types["ts6"], "timestamp");
    assert_eq!(col_types["tstz"], "timestamptz");
    assert_eq!(col_types["blob"], "bytea");
    assert_eq!(col_types["n"], "numeric");
    assert_eq!(col_types["wide"], "numeric");
    assert_eq!(col_types["nan"], "numeric");

    let rows = result
        .get("rows")
        .and_then(|r| r.as_array())
        .expect("rows array");
    assert_eq!(rows.len(), 1, "one row; got: {rows:?}");
    let row = rows[0].as_array().expect("positional array");
    // id (int8) — exact.
    assert_eq!(row[0], json!(1), "int8: {row:?}");
    // timestamp(6) — fractional seconds preserved (execute_query would drop them).
    assert_eq!(
        row[1],
        json!("2026-11-29 13:45:30.345678"),
        "timestamp(6): {row:?}"
    );
    // timestamptz — the server's own text: fractional seconds and the
    // session-TimeZone offset (#225: read as `::text`, not hand-formatted).
    assert_eq!(
        row[2],
        json!("2026-11-29 13:45:30.345678+00"),
        "timestamptz: {row:?}"
    );
    // bytea >10 KB — full base64 (not the 10 KB preview). The BLOB header's
    // <size> is the true untruncated length (11000 bytes).
    let blob_str = row[3].as_str().expect("bytea is a BLOB: string");
    assert!(
        blob_str.starts_with("BLOB:11000:"),
        "bytea size header: {blob_str}"
    );
    // The base64 of 11000 bytes is ~14668 chars; the 10 KB preview would be
    // ~13656 chars. Assert the payload is the full size, not truncated.
    let payload_len = blob_str.split(':').nth(3).unwrap().len();
    assert!(
        payload_len > 14_000,
        "bytea payload should be full (>10KB), got {payload_len} chars"
    );
    // numeric(38,10) — exact decimal string, full scale (the server's numeric_out keeps the
    // trailing scale-10 zero that the old rust_decimal path trimmed).
    assert_eq!(
        row[4],
        json!("12345678901234567890.1234567890"),
        "numeric(38,10): {row:?}"
    );
    // numeric(48,10) with 38 integer digits — beyond rust_decimal's 96-bit
    // mantissa; the old lossless path returned Null here. `::text` keeps the
    // full-precision string (#214 item 1).
    assert_eq!(
        row[5],
        json!("12345678901234567890123456789012345678.1234567890"),
        "numeric(48,10) wide: {row:?}"
    );
    // numeric NaN — rust_decimal cannot represent it (the old path returned
    // Null); `::text` returns the "NaN" string (#214 item 1).
    assert_eq!(row[6], json!("NaN"), "numeric NaN: {row:?}");
    // float8 — native number.
    assert_eq!(row[7], json!(2.5), "float8: {row:?}");
    // bool.
    assert_eq!(row[8], json!(true), "bool: {row:?}");
    // text.
    assert_eq!(row[9], json!("hello"), "text: {row:?}");
    // uuid.
    assert_eq!(
        row[10],
        json!("550e8400-e29b-41d4-a716-446655440000"),
        "uuid: {row:?}"
    );

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// #225: every value `read_rows` doesn't decode natively must be exactly the
/// server's own `col::text`, on both the one-shot and the session path — the
/// shapes #220/#222/#225 found hand-written decoders getting wrong. Then
/// `insert_records` must write that text back so the copy is identical, and an
/// empty source must still report `columns`.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_returns_the_servers_text_for_every_non_native_type() {
    use crate::client;
    use crate::handlers::copy::{insert_records, read_rows};
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let (src, dst, ty) = (
        format!("plugin_test_225_src_{tag}"),
        format!("plugin_test_225_dst_{tag}"),
        format!("plugin_test_225_pt_{tag}"),
    );
    let cols = "id int primary key, md int[], lb int[], jbig jsonb, jnum jsonb, jdup json, \
                tz tstzrange, iv14 interval, iv48 interval, comp {ty}, ja jsonb[], m money, \
                bc date, y10k timestamp, tsbc timestamptz, n numeric, f8 float8, by bytea";
    for stmt in [
        format!("DROP TABLE IF EXISTS {src}"),
        format!("DROP TABLE IF EXISTS {dst}"),
        format!("DROP TYPE IF EXISTS {ty}"),
        format!("CREATE TYPE {ty} AS (x int, y text)"),
        format!("CREATE TABLE {src} ({})", cols.replace("{ty}", &ty)),
        format!("CREATE TABLE {dst} ({})", cols.replace("{ty}", &ty)),
        format!(
            "INSERT INTO {src} VALUES (1, '{{{{1,2}},{{3,4}}}}', '[2:3]={{1,2}}', '1e400', \
             '{{\"a\": 12345678901234567890123.5}}', '{{\"a\":1,\"a\":2}}', \
             '[\"2024-01-01 00:00:00+05\",\"2024-02-01 00:00:00+00\")', '14 months', \
             '48 hours', '(1,\"it''s\")', ARRAY['{{\"k\": 1e400}}'::jsonb, 'null'], 123.45, \
             '0044-03-15 BC', '10000-01-01 00:00:00', '0050-03-15 12:30:45+00 BC', \
             '123456789012345678901234567890.123456789', 'NaN', '\\x00ff')"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let names = [
        "md", "lb", "jbig", "jnum", "jdup", "tz", "iv14", "iv48", "comp", "ja", "bc", "y10k",
        "tsbc", "n",
    ];
    // The server's own text for each, in a session with the same settings.
    let expect_sql = format!(
        "SELECT {} FROM {src}",
        names.map(|c| format!("{c}::text")).join(", ")
    );
    let expected = client::query_rows(&params, &expect_sql, &[]).await.unwrap();
    let expected: Vec<String> = (0..names.len()).map(|i| expected[0].get(i)).collect();

    let conn = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
    });
    let mut req = conn.clone();
    // A trailing comment plus newline, the way a pasted statement ends (#225).
    req["query"] = json!(format!("SELECT * FROM {src} -- copy\n"));
    let mut session_req = req.clone();
    session_req["session_id"] = json!(format!("copy225_{tag}"));

    for (label, r) in [("one-shot", &req), ("session", &session_req)] {
        let resp = read_rows(json!(1), r).await;
        let result = resp
            .get("result")
            .unwrap_or_else(|| panic!("{label}: read_rows failed: {resp}"));
        let columns = result["columns"].as_array().unwrap();
        let row = result["rows"][0].as_array().unwrap();
        let at = |name: &str| {
            let i = columns.iter().position(|c| c["name"] == name).unwrap();
            (&columns[i], &row[i])
        };
        for (name, want) in names.iter().zip(&expected) {
            let (_, got) = at(name);
            assert_eq!(got, &json!(want), "{label}: {name}");
        }
        // Metadata is the source type, not the `text` the value was read as.
        assert_eq!(at("md").0["type"], "_int4", "{label}");
        assert_eq!(at("tz").0["type"], "tstzrange", "{label}");
        // Natives and the special encodings are unchanged.
        assert_eq!(*at("id").1, json!(1), "{label}");
        assert_eq!(*at("m").1, json!("123.45"), "{label}");
        assert_eq!(*at("f8").1, json!("NaN"), "{label}");
        assert_eq!(
            *at("by").1,
            json!("BLOB:2:application/octet-stream:AP8="),
            "{label}"
        );
    }
    release_session(
        json!(2),
        &json!({"session_id": format!("copy225_{tag}"), "params": conn}),
    )
    .await;

    // Round trip: write the read values to `dst`, then compare as text.
    let resp = read_rows(json!(3), &req).await;
    let result = &resp["result"];
    let columns: Vec<&str> = result["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    let row = result["rows"][0].as_array().unwrap();
    let obj: serde_json::Map<String, serde_json::Value> = columns
        .iter()
        .zip(row)
        .map(|(c, v)| (c.to_string(), v.clone()))
        .collect();
    let mut ins = conn.clone();
    ins["table"] = json!(dst);
    ins["schema"] = json!("public");
    ins["rows"] = json!([obj]);
    let resp = insert_records(json!(4), &ins).await;
    assert!(resp.get("error").is_none(), "insert_records: {resp}");
    let diff = client::query_rows(
        &params,
        &format!(
            "SELECT count(*) FROM ((SELECT t::text FROM {src} t) EXCEPT (SELECT t::text FROM {dst} t)) d"
        ),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        diff[0].get::<_, i64>(0),
        0,
        "copied row differs from source"
    );

    // An empty source still reports its columns.
    let mut empty = conn.clone();
    empty["query"] = json!(format!("SELECT id, md FROM {src} WHERE false"));
    let resp = read_rows(json!(5), &empty).await;
    assert_eq!(
        resp["result"]["columns"],
        json!([{"name": "id", "type": "int4", "oid": 23}, {"name": "md", "type": "_int4", "oid": 1007}]),
        "{resp}"
    );

    for stmt in [
        format!("DROP TABLE IF EXISTS {src}"),
        format!("DROP TABLE IF EXISTS {dst}"),
        format!("DROP TYPE IF EXISTS {ty}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    POOLS.lock().unwrap().remove(&connection_key(&params));
}

/// #225: a one-shot `read_rows` that sets a session-level GUC must not leak it
/// to the next borrower of the pooled connection — the read transaction always
/// ROLLBACKs — while a GUC from the connection's startup script survives.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_one_shot_does_not_leak_session_gucs() {
    use crate::handlers::copy::read_rows;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let mut params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");
    params.startup_script = Some("SET application_name = 'startup_225'".into());
    POOLS.lock().unwrap().remove(&connection_key(&params));
    let req = |query: &str| {
        json!({
            "driver": "postgresql", "host": params.host, "port": params.port,
            "database": params.database, "username": params.username,
            "password": params.password, "startup_script": params.startup_script,
            "query": query,
        })
    };
    let first = |resp: serde_json::Value| resp["result"]["rows"][0].clone();

    let set = first(
        read_rows(
            json!(1),
            &req("SELECT set_config('probe.leak', 'yes', false), pg_backend_pid()"),
        )
        .await,
    );
    let pid = set[1].clone();
    for _ in 0..5 {
        let row = first(
            read_rows(
                json!(2),
                &req(
                    "SELECT coalesce(current_setting('probe.leak', true), '<unset>'), \
                      current_setting('application_name'), pg_backend_pid()",
                ),
            )
            .await,
        );
        assert_eq!(row[2], pid, "expected the same pooled backend");
        // After a rollback PostgreSQL keeps the custom GUC's placeholder with
        // an empty value; what must not survive is the value the query set.
        assert_ne!(row[0], json!("yes"), "session GUC leaked: {row}");
        assert_eq!(
            row[1],
            json!("startup_225"),
            "startup script GUC lost: {row}"
        );
    }
    POOLS.lock().unwrap().remove(&connection_key(&params));
}

/// A `read_rows` with a `session_id` pages through a server-side cursor inside
/// a `REPEATABLE READ` snapshot (#214 item 4): page 1 DECLAREs the cursor and
/// FETCHes the first page; page 2 FETCHes the next page from the same cursor
/// (linear, one stable order — no `LIMIT/OFFSET` re-read). A row inserted
/// between page 1 and page 2 is NOT visible to page 2 (the snapshot was taken
/// at page 1's BEGIN), so rows are not skipped or repeated when the source
/// changes mid-copy.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_session_holds_a_repeatable_read_snapshot_across_pages() {
    use crate::client;
    use crate::handlers::copy::read_rows;
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_207_snap_{}", uuid::Uuid::new_v4().simple());
    let session = format!("copy_{}", uuid::Uuid::new_v4().simple());

    // Seed 3 rows; page 1 (limit 2) reads rows 1-2, then a 4th row is inserted
    // outside the snapshot before page 2 reads row 3 — proving page 2 advances
    // the cursor (not re-reads from page 1) AND the snapshot hides row 4.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id int primary key, val int)"),
        format!("INSERT INTO {table} (id, val) VALUES (1, 10), (2, 20), (3, 30)"),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let base_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
    });

    // Page 1: DECLARE the cursor (page 1) and FETCH the first 2 rows. The
    // snapshot is taken at this BEGIN.
    let req1 = {
        let mut r = base_req.clone();
        r["query"] = json!(format!("SELECT id, val FROM {table} ORDER BY id"));
        r["limit"] = json!(2);
        r["page"] = json!(1);
        r
    };
    let resp1 = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        read_rows(json!(1), &req1),
    )
    .await
    .expect("read_rows page 1 hung");
    assert!(resp1.get("error").is_none(), "page 1: {resp1}");
    let rows1 = resp1["result"]["rows"].as_array().unwrap();
    assert_eq!(rows1.len(), 2, "page 1 sees 2 rows: {rows1:?}");
    assert_eq!(rows1[0][0], json!(1), "page 1 first row is id 1: {rows1:?}");
    assert_eq!(
        rows1[1][0],
        json!(2),
        "page 1 second row is id 2: {rows1:?}"
    );
    assert_eq!(
        resp1["result"]["has_more"],
        json!(true),
        "page 1 is full (2/2) so has_more is true: {resp1}"
    );

    // Insert a 4th row OUTSIDE the snapshot.
    client::execute_typed(
        &params,
        &format!("INSERT INTO {table} (id, val) VALUES (4, 40)"),
        &[],
    )
    .await
    .unwrap();

    // Page 2: same session_id → FETCHes the next page from the same cursor
    // (page 2 advances past rows 1-2). Row 3 IS visible (it was in the table
    // before page 1's BEGIN); row 4 is NOT (inserted after the snapshot). A
    // non-snapshot read would see row 4.
    let req2 = {
        let mut r = base_req.clone();
        r["query"] = json!(format!("SELECT id, val FROM {table} ORDER BY id"));
        r["limit"] = json!(2);
        r["page"] = json!(2);
        r
    };
    let resp2 = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        read_rows(json!(2), &req2),
    )
    .await
    .expect("read_rows page 2 hung");
    assert!(resp2.get("error").is_none(), "page 2: {resp2}");
    let rows2 = resp2["result"]["rows"].as_array().unwrap();
    assert_eq!(
        rows2.len(),
        1,
        "snapshot: page 2 sees 1 row (row 3; row 4 not visible): {rows2:?}"
    );
    assert_eq!(rows2[0][0], json!(3), "page 2's row is id 3: {rows2:?}");
    assert_eq!(
        resp2["result"]["has_more"],
        json!(false),
        "page 2 is short (1 < 2) so the cursor is exhausted: {resp2}"
    );

    // Release the session (ROLLBACK ends the snapshot and drops the cursor).
    let release_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
    });
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        release_session(json!(3), &release_req),
    )
    .await;

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Full table-copy round-trip (#207): read a source table via `read_rows`
/// (lossless), write the rows to a fresh target via `insert_records` (batch
/// typed insert), read the target back via `read_rows`, and assert every value
/// is identical. This proves the PG→PG copy contract end-to-end — the
/// `BLOB:...:base64` format from `read_rows` round-trips through
/// `bind_pg_value`'s `decode_blob_wire_format`, and the full-precision
/// temporals bind back losslessly.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_then_insert_records_copies_a_table_losslessly() {
    use crate::client;
    use crate::handlers::copy::{insert_records, read_rows};
    use serde_json::{json, Value};

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let src = format!("plugin_test_207_src_{}", uuid::Uuid::new_v4().simple());
    let dst = format!("plugin_test_207_dst_{}", uuid::Uuid::new_v4().simple());
    let big_blob = "decode(repeat('AB', 11000), 'hex')".to_string();

    let conn = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
    });

    for stmt in [
        format!("DROP TABLE IF EXISTS {src}"),
        format!("DROP TABLE IF EXISTS {dst}"),
        format!(
            "CREATE TABLE {src} (\
                id int8 primary key, ts6 timestamp(6), tstz timestamptz, \
                blob bytea, n numeric(38,10), wide numeric(48,10), nan numeric, \
                f float8, b bool, t text, u uuid\
            )"
        ),
        // The destination has the same shape (a real copy preserves the schema).
        format!(
            "CREATE TABLE {dst} (\
                id int8 primary key, ts6 timestamp(6), tstz timestamptz, \
                blob bytea, n numeric(38,10), wide numeric(48,10), nan numeric, \
                f float8, b bool, t text, u uuid\
            )"
        ),
        format!(
            "INSERT INTO {src} (id, ts6, tstz, blob, n, wide, nan, f, b, t, u) VALUES \
             (1, '2026-11-29 13:45:30.345678', '2026-11-29 13:45:30.345678+00', \
             {big_blob}, 12345678901234567890.1234567890, \
             12345678901234567890123456789012345678.1234567890, 'NaN', 2.5, true, \
             'hello', '550e8400-e29b-41d4-a716-446655440000'), \
             (2, '2000-01-01 00:00:00', '2000-01-01 00:00:00+00', \
             decode(repeat('CD', 100), 'hex'), 0, 0, NULL, 0, false, '', \
             '00000000-0000-0000-0000-000000000000')"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    // Step 1: read the source via read_rows (lossless, no snapshot needed).
    let read_req = {
        let mut r = conn.clone();
        r["query"] = json!(format!(
            "SELECT id, ts6, tstz, blob, n, wide, nan, f, b, t, u FROM {src} ORDER BY id"
        ));
        r["limit"] = json!(100);
        r["page"] = json!(1);
        r
    };
    let read_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        read_rows(json!(1), &read_req),
    )
    .await
    .expect("read_rows hung");
    assert!(read_resp.get("error").is_none(), "read_rows: {read_resp}");
    let src_rows = read_resp["result"]["rows"].as_array().unwrap().clone();
    assert_eq!(src_rows.len(), 2, "source has 2 rows: {src_rows:?}");

    // Step 2: write the rows to the destination via insert_records. Each row
    // is a positional array from read_rows; convert to the {col: val} objects
    // insert_records expects, using the column order read_rows reported.
    let columns = read_resp["result"]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    let row_objs: Vec<Value> = src_rows
        .iter()
        .map(|row| {
            let arr = row.as_array().unwrap();
            let obj: serde_json::Map<String, Value> = columns
                .iter()
                .zip(arr.iter())
                .map(|(col, val)| (col.clone(), val.clone()))
                .collect();
            Value::Object(obj)
        })
        .collect();
    let insert_req = {
        let mut r = conn.clone();
        r["table"] = json!(dst.clone());
        r["rows"] = json!(row_objs);
        r
    };
    let insert_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        insert_records(json!(2), &insert_req),
    )
    .await
    .expect("insert_records hung");
    assert!(
        insert_resp.get("error").is_none(),
        "insert_records: {insert_resp}"
    );
    assert_eq!(
        insert_resp["result"],
        json!({ "affected_rows": 2, "skipped": 0 }),
        "inserted 2 rows, skipped 0: {insert_resp}"
    );

    // Step 3: read the destination back and assert every value matches the
    // source byte-for-byte.
    let verify_req = {
        let mut r = conn.clone();
        r["query"] = json!(format!(
            "SELECT id, ts6, tstz, blob, n, wide, nan, f, b, t, u FROM {dst} ORDER BY id"
        ));
        r["limit"] = json!(100);
        r["page"] = json!(1);
        r
    };
    let verify_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        read_rows(json!(3), &verify_req),
    )
    .await
    .expect("verify read_rows hung");
    assert!(
        verify_resp.get("error").is_none(),
        "verify read_rows: {verify_resp}"
    );
    let dst_rows = verify_resp["result"]["rows"].as_array().unwrap();
    assert_eq!(dst_rows.len(), 2, "destination has 2 rows: {dst_rows:?}");
    assert_eq!(
        dst_rows, &src_rows,
        "PG→PG copy: every value must match the source"
    );

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {src}"), &[]).await;
    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {dst}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// A session-pinned `read_rows` pages a large table through the server-side
/// cursor linearly (#214 item 4): every row appears exactly once across pages,
/// in stable order, with no `LIMIT/OFFSET` re-read. 2500 rows paged 1000 at a
/// time → 3 pages (1000, 1000, 500) + a confirming empty 4th page.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_session_cursor_pages_a_large_table_linearly() {
    use crate::client;
    use crate::handlers::copy::read_rows;
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_214_cursor_{}", uuid::Uuid::new_v4().simple());
    let session = format!("copy_{}", uuid::Uuid::new_v4().simple());

    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id int primary key, val int)"),
        // 2500 rows (NOT a multiple of the 1000-row page size, so the last page
        // is short — exercising the has_more=false cursor-exhaustion rule).
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }
    // Bulk-insert 2500 rows in one statement.
    let values: Vec<String> = (1..=2500).map(|i| format!("({i}, {i})")).collect();
    client::execute_typed(
        &params,
        &format!("INSERT INTO {table} (id, val) VALUES {}", values.join(", ")),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("bulk insert failed: {e}"));

    let base_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
        "query": format!("SELECT id, val FROM {table} ORDER BY id"),
        "limit": 1000,
    });

    // Page through 4 pages: 1000 + 1000 + 500 + 0. Collect every id and assert
    // the full 1..=2500 range appears exactly once (no skips, no repeats).
    let mut seen: Vec<i64> = Vec::new();
    let mut page = 1u64;
    loop {
        let mut req = base_req.clone();
        req["page"] = json!(page);
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            read_rows(json!(page), &req),
        )
        .await
        .unwrap_or_else(|_| panic!("read_rows page {page} hung"));
        assert!(resp.get("error").is_none(), "page {page}: {resp}");
        let rows = resp["result"]["rows"].as_array().unwrap();
        let has_more = resp["result"]["has_more"].as_bool().unwrap();
        for row in rows {
            let arr = row.as_array().unwrap();
            seen.push(arr[0].as_i64().unwrap());
        }
        if !has_more {
            // The last non-empty page says has_more=true (full 1000 or the 500
            // short page says false). A short page ends the loop.
            break;
        }
        page += 1;
        // Guard against a runaway loop if has_more is stuck true.
        if page > 10 {
            panic!("cursor paging did not terminate; seen {} rows", seen.len());
        }
    }

    // Every row exactly once, in order — the cursor's stable forward order.
    assert_eq!(seen.len(), 2500, "saw 2500 rows total: {seen:?}");
    assert_eq!(seen[0], 1, "first row is 1");
    assert_eq!(seen[2499], 2500, "last row is 2500");
    for (i, &id) in seen.iter().enumerate() {
        assert_eq!(
            id,
            (i + 1) as i64,
            "row {} is id {} (expected {}): out of order",
            i,
            id,
            i + 1
        );
    }

    // Release the session (ROLLBACK drops the cursor).
    let release_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
    });
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        release_session(json!(99), &release_req),
    )
    .await;

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// A session-pinned `read_rows` bounds the response by bytes, not just rows
/// (#215): a table with large `bytea` values is paged so no single response
/// exceeds the byte budget. The `MOVE BACKWARD` rewind is load-bearing — a
/// missing rewind would drop rows. Asserts every row appears exactly once
/// across pages (no skips, no repeats), and that a single row larger than the
/// budget still goes out as one row (always-at-least-one).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_session_cursor_bounds_response_by_bytes_for_large_bytea() {
    use crate::client;
    use crate::handlers::copy::read_rows;
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_215_blob_{}", uuid::Uuid::new_v4().simple());
    let session = format!("copy_{}", uuid::Uuid::new_v4().simple());

    // 10 rows of ~5 MB bytea each. The 16 MB budget fits ~3 rows per page.
    // (5 MB → ~6.7 MB base64; 3 rows ≈ 20 MB JSON > 16 MB budget → page 1
    // returns 2 rows, not 3. The exact split depends on JSON overhead; the
    // test asserts the *total* is 10 with no skips/repeats, not the per-page
    // count.)
    let blob_5mb = "decode(repeat('AB', 5000000), 'hex')".to_string();
    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id int primary key, data bytea)"),
        format!(
            "INSERT INTO {table} (id, data) VALUES \
             (1, {blob_5mb}), (2, {blob_5mb}), (3, {blob_5mb}), (4, {blob_5mb}), (5, {blob_5mb}), \
             (6, {blob_5mb}), (7, {blob_5mb}), (8, {blob_5mb}), (9, {blob_5mb}), (10, {blob_5mb})"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let base_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
        "query": format!("SELECT id, data FROM {table} ORDER BY id"),
        // Large limit so the byte budget (not the row count) drives paging.
        "limit": 1000,
    });

    // Page through, collecting every id. The byte budget caps each page at
    // ~2-3 rows; MOVE BACKWARD rewinds the unreturned rows so the next page
    // picks them up. Assert all 10 ids appear exactly once, in order.
    let mut seen: Vec<i64> = Vec::new();
    let mut page = 1u64;
    let mut saw_short_page = false;
    loop {
        let mut req = base_req.clone();
        req["page"] = json!(page);
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            read_rows(json!(page), &req),
        )
        .await
        .unwrap_or_else(|_| panic!("read_rows page {page} hung"));
        assert!(resp.get("error").is_none(), "page {page}: {resp}");
        let rows = resp["result"]["rows"].as_array().unwrap();
        let has_more = resp["result"]["has_more"].as_bool().unwrap();

        // Every page must have at least one row (always-at-least-one rule).
        assert!(
            !rows.is_empty() || !has_more,
            "page {page}: empty page with has_more=true would loop forever"
        );

        // The byte budget (not the row count) drives paging here: with 10
        // rows of ~6.7 MB JSON each and a 16 MB budget, each page holds ~2
        // rows — well under the 1000-row limit. If no page is short, the
        // budget threshold is not actually firing (e.g. MAX_RESPONSE_BYTES
        // is usize::MAX).
        if has_more && rows.len() < 1000 {
            saw_short_page = true;
        }

        for row in rows {
            let arr = row.as_array().unwrap();
            seen.push(arr[0].as_i64().unwrap());
            // The bytea value should be a BLOB string with the full 5 MB size.
            let blob_str = arr[1].as_str().expect("bytea is a BLOB string");
            assert!(
                blob_str.starts_with("BLOB:5000000:"),
                "page {page}: bytea size header: {blob_str}"
            );
        }

        if !has_more {
            break;
        }
        page += 1;
        if page > 20 {
            panic!(
                "byte-budget paging did not terminate; seen {} rows",
                seen.len()
            );
        }
    }

    // The byte budget must actually fire — at least one page was short
    // (fewer rows than the 1000-row limit) with has_more=true.
    assert!(
        saw_short_page,
        "byte budget should cap at least one page below the 1000-row limit"
    );

    // Every row exactly once, in order — MOVE BACKWARD rewound unreturned rows
    // so none were skipped, and the cursor's stable order means no repeats.
    assert_eq!(seen.len(), 10, "saw 10 rows total: {seen:?}");
    for (i, &id) in seen.iter().enumerate() {
        assert_eq!(
            id,
            (i + 1) as i64,
            "row {} is id {} (expected {}): out of order",
            i,
            id,
            i + 1
        );
    }

    // Release the session (ROLLBACK drops the cursor).
    let release_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
    });
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        release_session(json!(99), &release_req),
    )
    .await;

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// A single row larger than the byte budget still goes out as one response
/// (always-at-least-one rule, #215): a ~17.3 MB bytea in a 16 MB budget returns
/// as one row on its own page, has_more=false. The row's JSON (13 MB bytea →
/// ~17.3 MB base64 + BLOB prefix) exceeds MAX_RESPONSE_BYTES (16 MB), so the
/// budget check fires — but the `!result_rows.is_empty()` guard ensures the
/// first row is always included regardless of size.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_session_cursor_returns_one_oversized_row_alone() {
    use crate::client;
    use crate::handlers::copy::read_rows;
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!(
        "plugin_test_215_oversized_{}",
        uuid::Uuid::new_v4().simple()
    );
    let session = format!("copy_{}", uuid::Uuid::new_v4().simple());

    // 13 MB bytea → ~17.3 MB base64 JSON, exceeding the 16 MB budget. This
    // exercises the always-at-least-one rule: the first row exceeds the budget
    // but is still returned (the budget check skips the first row).
    let blob_oversized = "decode(repeat('CD', 13000000), 'hex')".to_string();
    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id int primary key, data bytea)"),
        format!("INSERT INTO {table} (id, data) VALUES (1, {blob_oversized})"),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
        "query": format!("SELECT id, data FROM {table} ORDER BY id"),
        "limit": 1000,
        "page": 1,
    });
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        read_rows(json!(1), &req),
    )
    .await
    .expect("read_rows hung");
    assert!(resp.get("error").is_none(), "oversized row: {resp}");
    let rows = resp["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "one oversized row on its own page: {rows:?}");
    let has_more = resp["result"]["has_more"].as_bool().unwrap();
    assert!(
        !has_more,
        "single row exhausted the cursor: has_more should be false"
    );
    let blob_str = rows[0].as_array().unwrap()[1]
        .as_str()
        .expect("bytea BLOB string");
    assert!(
        blob_str.starts_with("BLOB:13000000:"),
        "bytea size header (13 MB = 13000000 bytes): {blob_str}"
    );

    let release_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
    });
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        release_session(json!(99), &release_req),
    )
    .await;

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// A full-batch byte-budget cut does not over-rewind (#220 item 1): with
/// `limit=3` and 10 rows of ~5 MB bytea, the batch `FETCH FORWARD 3` returns
/// a full 3 rows, the budget hits mid-batch, and `MOVE BACKWARD` must rewind
/// exactly the unreturned rows — no `+1` over-rewind that would duplicate a
/// row. Asserts every id appears exactly once across all pages, in order,
/// with no repeats.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_session_cursor_full_batch_budget_cut_no_dupes() {
    use crate::client;
    use crate::handlers::copy::read_rows;
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_220_rewind_{}", uuid::Uuid::new_v4().simple());
    let session = format!("copy_{}", uuid::Uuid::new_v4().simple());

    // 10 rows of ~5 MB bytea. limit=3 → each FETCH returns a full 3-row
    // batch; the 16 MB budget fits ~2 rows, so the budget hits on the 3rd
    // row of every page. The rewind must not over-rewind (the +1 is only
    // correct when the FETCH ran past the cursor end — here it's a full
    // batch, so no +1).
    let blob_5mb = "decode(repeat('AB', 5000000), 'hex')".to_string();
    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id int primary key, data bytea)"),
        format!(
            "INSERT INTO {table} (id, data) VALUES \
             (1, {blob_5mb}), (2, {blob_5mb}), (3, {blob_5mb}), (4, {blob_5mb}), (5, {blob_5mb}), \
             (6, {blob_5mb}), (7, {blob_5mb}), (8, {blob_5mb}), (9, {blob_5mb}), (10, {blob_5mb})"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let base_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
        "query": format!("SELECT id, data FROM {table} ORDER BY id"),
        // limit=3 → full-batch FETCH; the budget (not the row count) drives paging.
        "limit": 3,
    });

    let mut seen: Vec<i64> = Vec::new();
    let mut page = 1u64;
    loop {
        let mut req = base_req.clone();
        req["page"] = json!(page);
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            read_rows(json!(page), &req),
        )
        .await
        .unwrap_or_else(|_| panic!("read_rows page {page} hung"));
        assert!(resp.get("error").is_none(), "page {page}: {resp}");
        let rows = resp["result"]["rows"].as_array().unwrap();
        let has_more = resp["result"]["has_more"].as_bool().unwrap();

        assert!(
            !rows.is_empty() || !has_more,
            "page {page}: empty page with has_more=true would loop forever"
        );

        for row in rows {
            let arr = row.as_array().unwrap();
            seen.push(arr[0].as_i64().unwrap());
        }

        if !has_more {
            break;
        }
        page += 1;
        if page > 20 {
            panic!(
                "paging did not terminate; seen {} rows: {seen:?}",
                seen.len()
            );
        }
    }

    // Every row exactly once, in order — no over-rewind duplicates.
    assert_eq!(seen.len(), 10, "saw 10 rows total (no dupes): {seen:?}");
    for (i, &id) in seen.iter().enumerate() {
        assert_eq!(
            id,
            (i + 1) as i64,
            "row {} is id {} (expected {}): out of order or duplicated",
            i,
            id,
            i + 1
        );
    }

    let release_req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        "session_id": session,
    });
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        release_session(json!(99), &release_req),
    )
    .await;

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// A JSON-array-shaped string copied into a text-family column is stored as
/// is, not rewritten to the array literal `{1,2,3}` (#225 retest).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn insert_records_keeps_json_array_shaped_text_in_text_columns() {
    use crate::client;
    use crate::handlers::copy::insert_records;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_225_arrtext_{}", uuid::Uuid::new_v4().simple());
    client::execute_typed(
        &params,
        &format!(
            "CREATE TABLE {table} (id int primary key, t text, v varchar(20), c char(9), a int[])"
        ),
        &[],
    )
    .await
    .unwrap();

    let values = ["[1,2,3]", "[]", r#"["a","b"]"#, "[1, 2]"];
    let rows: Vec<_> = values
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"id": i, "t": s, "v": s, "c": s, "a": "[1,2,3]"}))
        .collect();
    let mut req = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
    });
    req["table"] = json!(table.clone());
    req["rows"] = json!(rows);
    let resp = insert_records(json!(1), &req).await;
    assert!(resp.get("error").is_none(), "{resp}");

    let got = client::query_rows(
        &params,
        &format!("SELECT t, v, rtrim(c), a::text FROM {table} ORDER BY id"),
        &[],
    )
    .await
    .unwrap();
    for (row, s) in got.iter().zip(values) {
        for col in 0..3 {
            assert_eq!(row.get::<_, String>(col), s, "column {col}");
        }
        // An array column still takes the JSON array form.
        assert_eq!(row.get::<_, String>(3), "{1,2,3}");
    }
    let _ = client::execute_typed(&params, &format!("DROP TABLE {table}"), &[]).await;
}

/// The session path keeps reporting `columns` on every page, including for an
/// empty result, accepts a statement ending in `;`, and recovers after a first
/// page that fails (#225 review).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_rows_session_reports_columns_on_every_page_and_recovers_from_errors() {
    use crate::handlers::copy::read_rows;
    use crate::handlers::query::release_session;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");
    let conn = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
    });
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let want = json!([{"name": "g", "type": "int4", "oid": 23}, {"name": "d", "type": "date", "oid": 1082}]);
    let read = |sid: String, query: &str, page: u64| {
        let mut r = conn.clone();
        r["query"] = json!(query);
        r["session_id"] = json!(sid);
        r["page"] = json!(page);
        r["limit"] = json!(2);
        async move { read_rows(json!(1), &r).await }
    };
    let release = |sid: String| {
        let conn = conn.clone();
        async move { release_session(json!(2), &json!({"session_id": sid, "params": conn})).await }
    };

    // Three pages; the statement ends in `;` and a comment.
    let sid = format!("cols225_{tag}");
    let q = "SELECT g, date '2024-01-01' + g AS d FROM generate_series(1, 5) g; -- end";
    for page in 1..=3 {
        let resp = read(sid.clone(), q, page).await;
        assert_eq!(resp["result"]["columns"], want, "page {page}: {resp}");
    }
    release(sid.clone()).await;

    // Empty result.
    let sid = format!("empty225_{tag}");
    let empty = "SELECT g, date '2024-01-01' + g AS d FROM generate_series(1, 5) g WHERE false";
    for page in 1..=2 {
        let resp = read(sid.clone(), empty, page).await;
        assert_eq!(resp["result"]["columns"], want, "empty page {page}: {resp}");
        assert_eq!(resp["result"]["rows"], json!([]), "{resp}");
    }
    release(sid.clone()).await;

    // A first page that fails leaves nothing pinned: the same session id then
    // starts cleanly instead of finding an aborted transaction (25P02).
    let sid = format!("fail225_{tag}");
    let resp = read(
        sid.clone(),
        "SELECT * FROM plugin_test_225_missing_table",
        1,
    )
    .await;
    assert!(resp.get("error").is_some(), "{resp}");
    let resp = read(sid.clone(), q, 1).await;
    assert_eq!(
        resp["result"]["columns"], want,
        "after a failed first page: {resp}"
    );
    release(sid).await;
    POOLS.lock().unwrap().remove(&connection_key(&params));
}

/// Fixes from the #225 review, on the paths the host reaches: a bytea cell
/// edit with an unresolved `BLOB_FILE_REF:` errors instead of storing the
/// reference text, a hash-shaped string stays as is in a text column, hstore
/// and a user-defined range round-trip through `read_rows` → `insert_records`,
/// and the read ignores a startup script's `bytea_output`/`TimeZone`.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn copy_review_fixes_hold_on_a_live_server() {
    use crate::client;
    use crate::handlers::copy::{insert_records, read_rows};
    use crate::handlers::crud::insert_record;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let (src, dst, rng) = (
        format!("plugin_test_225r_src_{tag}"),
        format!("plugin_test_225r_dst_{tag}"),
        format!("plugin_test_225r_fr_{tag}"),
    );
    let comp = format!("plugin_test_225r_pt_{tag}");
    let cols = format!(
        "id int primary key, t text, h hstore, r {rng}, by bytea, ba bytea[], tz timestamptz, \
         d date, iv interval, c {comp}"
    );
    for stmt in [
        "CREATE EXTENSION IF NOT EXISTS hstore".to_string(),
        format!("CREATE TYPE {rng} AS RANGE (subtype = float8)"),
        format!("CREATE TYPE {comp} AS (x int, y text)"),
        format!("CREATE TABLE {src} ({cols})"),
        format!("CREATE TABLE {dst} ({cols})"),
        format!(
            "INSERT INTO {src} VALUES (1, '5d41402abc4b2a76b9719d911017c592', \
             'a=>1, b=>NULL', '[1.5,2.5]', '\\x00ff', ARRAY['\\x01ff'::bytea], \
             '2024-06-01 12:00:00+00', '2024-06-01', '14 months', '(1,a)')"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }
    let conn = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
        // Not the read's own settings: the read must not depend on them.
        "startup_script": "SET bytea_output = 'escape'; SET TimeZone = 'America/New_York'; \
                           SET DateStyle = 'German, DMY'; SET IntervalStyle = 'sql_standard'",
    });

    let mut req = conn.clone();
    req["query"] = json!(format!("SELECT * FROM {src}"));
    let resp = read_rows(json!(1), &req).await;
    let result = resp
        .get("result")
        .unwrap_or_else(|| panic!("read_rows: {resp}"));
    let names: Vec<&str> = result["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    let row = result["rows"][0].as_array().unwrap();
    let at = |n: &str| &row[names.iter().position(|c| *c == n).unwrap()];
    assert_eq!(
        *at("ba"),
        json!("{\"\\\\x01ff\"}"),
        "bytea_output is pinned to hex"
    );
    assert_eq!(
        *at("tz"),
        json!("2024-06-01 12:00:00+00"),
        "TimeZone is pinned to UTC"
    );
    assert_eq!(*at("d"), json!("2024-06-01"), "DateStyle is pinned to ISO");
    assert_eq!(
        *at("iv"),
        json!("1 year 2 mons"),
        "IntervalStyle is pinned to postgres"
    );

    let obj: serde_json::Map<String, serde_json::Value> = names
        .iter()
        .zip(row)
        .map(|(c, v)| (c.to_string(), v.clone()))
        .collect();
    let mut ins = conn.clone();
    ins["table"] = json!(dst);
    ins["schema"] = json!("public");
    ins["rows"] = json!([obj]);
    let resp = insert_records(json!(2), &ins).await;
    assert!(resp.get("error").is_none(), "insert_records: {resp}");
    let diff = client::query_rows(
        &params,
        &format!(
            "SELECT count(*) FROM ((SELECT t::text FROM {src} t) EXCEPT (SELECT t::text FROM {dst} t)) d"
        ),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        diff[0].get::<_, i64>(0),
        0,
        "copied row differs from source"
    );

    // A file reference the plugin can't resolve is an error, not stored text.
    let mut edit = conn.clone();
    edit["table"] = json!(dst);
    edit["schema"] = json!("public");
    edit["data"] = json!({"id": 2, "by": "BLOB_FILE_REF:10:application/octet-stream:/tmp/x.bin"});
    let resp = insert_record(json!(3), &edit).await;
    assert!(
        resp.get("error").is_some(),
        "BLOB_FILE_REF was accepted: {resp}"
    );
    let stored = client::query_rows(
        &params,
        &format!("SELECT count(*) FROM {dst} WHERE id = 2"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(stored[0].get::<_, i64>(0), 0);

    // Row editing passes the column's type too: a composite cell's text is
    // cast to it instead of failing as text.
    edit["data"] = json!({"id": 3, "c": "(2,b)"});
    let resp = insert_record(json!(4), &edit).await;
    assert!(
        resp.get("error").is_none(),
        "insert_record composite: {resp}"
    );

    for stmt in [
        format!("DROP TABLE IF EXISTS {src}"),
        format!("DROP TABLE IF EXISTS {dst}"),
        format!("DROP TYPE IF EXISTS {rng}"),
        format!("DROP TYPE IF EXISTS {comp}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    POOLS.lock().unwrap().clear();
}

/// `insert_records` with `on_conflict: "skip"` appends `ON CONFLICT DO
/// NOTHING`: rows that conflict with an existing PK are skipped (not errored),
/// and the response reports `affected_rows` (inserted) and `skipped` (#214
/// item 3). A `fail`-mode insert into the same conflicting state errors.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn insert_records_on_conflict_skip_reports_inserted_and_skipped() {
    use crate::client;
    use crate::handlers::copy::insert_records;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table = format!("plugin_test_214_skip_{}", uuid::Uuid::new_v4().simple());
    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id int primary key, val int)"),
        // Row id=1 already exists — the copy's id=1 will conflict.
        format!("INSERT INTO {table} (id, val) VALUES (1, 100)"),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup failed ({stmt}): {e}"));
    }

    let conn = json!({
        "driver": "postgresql",
        "host": params.host, "port": params.port,
        "database": params.database, "username": params.username, "password": params.password,
    });
    // Two rows: id=1 conflicts (skipped), id=2 inserts (affected).
    let req = {
        let mut r = conn.clone();
        r["table"] = json!(table.clone());
        r["rows"] = json!([{"id": 1, "val": 10}, {"id": 2, "val": 20}]);
        r["on_conflict"] = json!("skip");
        r
    };
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        insert_records(json!(1), &req),
    )
    .await
    .expect("insert_records hung");
    assert!(resp.get("error").is_none(), "skip mode: {resp}");
    assert_eq!(
        resp["result"],
        json!({ "affected_rows": 1, "skipped": 1 }),
        "1 inserted (id=2), 1 skipped (id=1 conflicts): {resp}"
    );

    // The existing row 1 was NOT overwritten (val stays 100); row 2 was inserted.
    let rows = client::query_rows(
        &params,
        &format!("SELECT id, val FROM {table} ORDER BY id"),
        &[],
    )
    .await
    .unwrap();
    let r1: (i32, i32) = (rows[0].try_get(0).unwrap(), rows[0].try_get(1).unwrap());
    let r2: (i32, i32) = (rows[1].try_get(0).unwrap(), rows[1].try_get(1).unwrap());
    assert_eq!(
        r1,
        (1, 100),
        "row 1 untouched (skip, not overwrite): {r1:?}"
    );
    assert_eq!(r2, (2, 20), "row 2 inserted: {r2:?}");

    // fail mode into the same conflicting state errors (SQLSTATE 23505).
    let fail_req = {
        let mut r = conn.clone();
        r["table"] = json!(table.clone());
        r["rows"] = json!([{"id": 1, "val": 999}]);
        // omit on_conflict → defaults to "fail"
        r
    };
    let fail_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        insert_records(json!(2), &fail_req),
    )
    .await
    .expect("insert_records fail hung");
    assert!(
        fail_resp.get("error").is_some(),
        "fail mode should error on conflict: {fail_resp}"
    );

    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Exercises the transaction-pooler pinned path (`exec_query_pooled_txn`)
/// against a *direct* Postgres. Setting `pooler_mode: "transaction"` routes
/// result-set queries through `BEGIN; DEALLOCATE ALL; prepare; query_typed;
/// DEALLOCATE ALL; COMMIT` on a one-shot client. On a direct connection this
/// must still succeed — the sequence is valid SQL and the enum column must
/// decode correctly — proving the pinned path doesn't break the happy path.
///
/// The actual pooler hang (#160/#163) needs a transaction-mode pooler
/// fixture; this test covers the direct-Postgres correctness of the new
/// path. The manual PgBouncer matrix in the PR body covers the pooler case.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn pooled_txn_enum_column_returns_rows() {
    use crate::client;
    use crate::handlers::query::execute_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let type_name = "plugin_test_160b_color";
    let table_name = "plugin_test_160b_enum_table";

    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('red', 'green', 'blue')"),
        format!("CREATE TABLE {table_name} (id int, color {type_name})"),
        format!("INSERT INTO {table_name} (id, color) VALUES (1, 'red')"),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // `pooler_mode: "transaction"` routes the result-set query through the
    // pinned one-shot transaction path even against a direct Postgres.
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "query": format!("SELECT * FROM {table_name}"),
        "limit": 100,
        "page": 1,
    });

    // Run twice. This proves the pinned path is repeatable on a direct
    // connection — no client-side state (a leaked BEGIN, an uncleared
    // DEALLOCATE, a cached typeinfo handle pointing at a dropped statement)
    // from run 1 breaks run 2. It does NOT prove the one-shot client's
    // *discard* prevents the stale-`typeinfo_statement` collision: that
    // collision is pooler-only (it needs a backend reassignment between the
    // prepare and a later reuse), and on direct PG reusing the client would
    // also succeed. The discard property itself is covered by the manual
    // PgBouncer matrix in the PR body, not by this test. A regression in the
    // direct-Postgres repeatable path would surface here as a 26000/42P05
    // or a hang.
    for run in 1..=2 {
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            execute_query(json!(run), &request_params),
        )
        .await
        .expect("pooled-txn enum query hung past 30s on direct Postgres");

        assert!(
            response.get("error").is_none(),
            "pooled-txn run {run} should succeed; got: {response}"
        );
        let result = response
            .get("result")
            .expect("ok_response carries a `result` object");
        let rows = result
            .get("rows")
            .and_then(|r| r.as_array())
            .expect("`result.rows` is an array");
        assert!(
            !rows.is_empty(),
            "pooled-txn run {run}: expected one row; got empty: {result}"
        );
        // The enum value must decode correctly through the binary path.
        assert_eq!(
            rows[0].as_array().unwrap()[1],
            json!("red"),
            "pooled-txn run {run}: enum column should decode to \"red\"; got: {result}"
        );
    }

    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for the routing decision at `exec_query` (#160/#163):
/// a *non-result-set* statement (DDL) on a `pooler_mode: "transaction"`
/// connection must stay on the shared cached-client path, NOT take the
/// pinned one-shot path. The guard is `is_transaction_pooler() &&
/// returns_result_set(query)`; if the `returns_result_set` half were dropped,
/// this DDL would route to `exec_query_pooled_txn` → `run_pinned_body` →
/// `prepare("CREATE TABLE ...")`, which fails (DDL has no prepared-statement
/// form) — so a successful CREATE here proves the guard's FALSE side holds.
///
/// `execute_query` returns a `result` with `affected_rows` for non-result-set
/// statements (the `execute_typed` branch of `exec_query_on_client`), never
/// rows. Run against direct Postgres so the assertion is about routing, not
/// pooler behavior.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn pooled_txn_ddl_stays_off_the_pinned_path() {
    use crate::client;
    use crate::handlers::query::execute_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let table_name = "plugin_test_160c_ddl_table";
    // Idempotent setup: drop first so a leftover from a prior run doesn't
    // make the CREATE a no-op. The DROP uses execute_typed directly, not the
    // path under test, so it can't mask a routing regression.
    let _ =
        client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table_name}"), &[]).await;

    // `pooler_mode: "transaction"` + a DDL query. If the routing guard's
    // `returns_result_set` half is intact, this stays on the shared cached
    // client and the CREATE succeeds. If it were removed, this would take
    // the pinned path and fail at `prepare("CREATE TABLE ...")`.
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "query": format!("CREATE TABLE {table_name} (id int)"),
        "limit": 100,
        "page": 1,
    });

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query(json!(1), &request_params),
    )
    .await
    .expect("pooled-txn DDL query hung past 30s on direct Postgres");

    assert!(
        response.get("error").is_none(),
        "DDL on a transaction-pooler connection should succeed (routing guard keeps it off the \
         pinned path); got: {response}"
    );
    let result = response
        .get("result")
        .expect("ok_response carries a `result` object");
    // Non-result-set statements return rows: [] and affected_rows (0 for
    // CREATE TABLE, which reports no affected rows in PostgreSQL). The key
    // assertion is no error; assert the shape, not the count.
    assert!(
        result.get("rows").and_then(|r| r.as_array()).is_some(),
        "non-result-set statements return a rows array: {result}"
    );

    // Teardown.
    let _ =
        client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table_name}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #166: a `SELECT *` on a table with a custom `enum`
/// column **and wide rows** (enough total bytes to fill tokio-postgres's
/// bounded `responses` channel + the socket buffer) must return rows on a
/// *direct* connection (no pooler, Pooler Mode not set), not hang.
///
/// The failure mode (#166, the rc.11 gap): tokio-postgres's `query_typed`
/// resolves non-builtin column types (`get_type` → the internal named
/// `typeinfo_statement`) *inside* its `RowDescription` loop, mid-stream over
/// the same channel delivering the query's `DataRow`s. The typeinfo reply is
/// queued behind the pending rows, but `query_typed` won't drain the rows
/// until `get_type` returns → a deadlock once the row data fills the buffer
/// (hence the size threshold — a single tiny row passes on the broken path,
/// which is why `query_with_nonbuiltin_enum_column_returns_rows` above didn't
/// catch the rc.11 regression). The fix pre-resolves column types via a
/// `prepare` on the shared cached client before the data fetch, so the
/// `query_typed`'s `get_type` is a cache hit and never fires
/// `typeinfo_statement` mid-drain.
///
/// This test is the wide-variant: 600 rows × a 500-byte `pad` column + the
/// enum column, fetched at `limit` 50 (≈25 KB, enough to fill the buffer).
/// rc.11 hangs past 120s on this; the fix returns within 30s.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn wide_enum_table_returns_rows_on_direct_connection() {
    use crate::client;
    use crate::handlers::query::execute_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let type_name = "plugin_test_166_wide_mood";
    let table_name = "plugin_test_166_wide_enum_table";

    // Setup: a custom enum type + a *wide* table (600 rows × 500-byte pad +
    // the enum column). The width is the load-bearing part — it's what makes
    // the response large enough to fill the channel buffer and trigger the
    // mid-stream `get_type` deadlock. A narrow enum table (the existing
    // test) passes on the broken path and can't catch this regression.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('happy', 'sad')"),
        format!(
            "CREATE TABLE {table_name} AS SELECT g AS id, 'happy'::{type_name} AS m, \
             repeat('x', 500) AS pad FROM generate_series(1, 600) g"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // Direct connection (no `pooler_mode`) + `limit` 50 (≈25 KB — the
    // hanging case on rc.11). The fix pre-resolves column types via
    // `prepare` on the shared cached client so `query_typed`'s `get_type` is
    // a cache hit; without the fix this hangs past 120s.
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "query": format!("SELECT * FROM {table_name}"),
        "limit": 50,
        "page": 1,
    });

    // Fail fast instead of hanging: the bug manifests as a stall past 120s,
    // so a 30s ceiling catches a regression well before the host-style
    // timeout would, with headroom for a slow podman container.
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query(json!(1), &request_params),
    )
    .await
    .expect(
        "execute_query on a wide enum-typed table hung past 30s on a direct connection — \
         the #166 regression is present (the prepare pre-resolve is missing or broken)",
    );

    assert!(
        response.get("error").is_none(),
        "execute_query should succeed for a wide enum-typed table on a direct connection; \
         got: {response}"
    );
    let result = response
        .get("result")
        .expect("ok_response carries a `result` object");
    let rows = result
        .get("rows")
        .and_then(|r| r.as_array())
        .expect("`result.rows` is an array");
    assert!(
        !rows.is_empty(),
        "the wide enum-typed table has 600 rows; got empty rows: {result}"
    );
    // The enum value must decode correctly through the binary path.
    assert_eq!(
        rows[0].as_array().unwrap()[1],
        json!("happy"),
        "enum column should decode to \"happy\"; got: {result}"
    );

    // Teardown.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #166 via the **batch** path: `execute_query_batch`
/// routes through `run_batch_in_session` → `exec_query_on_client` (bypassing
/// `exec_query`), so a wide enum result on a direct connection must return rows
/// through the batch path too, not hang. The single-query test above covers
/// `exec_query` → `exec_query_on_client`; this one covers the batch caller,
/// which is a distinct path with its own connection handling. If the
/// pre-resolve were removed from the batch path specifically (e.g.
/// `run_batch_in_session` started passing `is_transaction_pooler = true` to
/// skip it), this test would hang past 30s.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn wide_enum_table_returns_rows_via_batch_on_direct_connection() {
    use crate::client;
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let type_name = "plugin_test_166b_wide_mood";
    let table_name = "plugin_test_166b_wide_enum_table";

    // Same wide-table setup as the single-query test: 600 rows × 500-byte
    // pad + the enum column — enough to fill the channel buffer and trigger
    // the mid-stream `get_type` deadlock without the pre-resolve.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('happy', 'sad')"),
        format!(
            "CREATE TABLE {table_name} AS SELECT g AS id, 'happy'::{type_name} AS m, \
             repeat('x', 500) AS pad FROM generate_series(1, 600) g"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // `execute_query_batch` with no `session_id` routes through
    // `run_batch_in_session` → `exec_query_on_client` (the batch caller),
    // returning a bare `results` array (not the session-aware shape). The
    // batch contains the wide enum `SELECT` at limit 50 — the hanging case
    // on rc.11.
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "queries": [format!("SELECT * FROM {table_name}")],
        "limit": 50,
        "page": 1,
    });

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &request_params),
    )
    .await
    .expect(
        "execute_query_batch on a wide enum-typed table hung past 30s on a direct connection — \
         the #166 regression is present on the batch path (the pre-resolve is missing or broken)",
    );

    assert!(
        response.get("error").is_none(),
        "execute_query_batch should succeed for a wide enum-typed table; got: {response}"
    );
    // Non-session batch: `ok_response(id, json!(results))` puts the bare
    // results array under the JSON-RPC `result` field (one entry per query).
    let results = response
        .get("result")
        .and_then(|r| r.as_array())
        .expect("non-session batch returns a bare `result` array");
    assert_eq!(results.len(), 1, "one query in the batch; got {response}");
    let first = &results[0];
    assert!(
        first.get("error").and_then(|e| e.as_str()).is_none(),
        "the batch query should not error; got: {first}"
    );
    let rows = first
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("the query's result.rows is an array");
    assert!(
        !rows.is_empty(),
        "the wide enum-typed table has 600 rows; got empty rows: {first}"
    );
    assert_eq!(
        rows[0].as_array().unwrap()[1],
        json!("happy"),
        "enum column should decode to \"happy\"; got: {first}"
    );

    // Teardown.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #169: an interactive transaction **session** on a
/// transaction-mode pooler (`pooler_mode: "transaction"` + `session_id` set)
/// must not hang on a table with a non-builtin column type and a large
/// result. The #166 fix (#168) only pre-resolves for non-session single
/// queries; the #164 pinned one-shot path only covers non-session single
/// queries. The batch/session path (`run_batch_in_session`) bypassed both,
/// so a `SELECT *` on a wide enum table inside an open session transaction
/// still deadlocked.
///
/// This test reproduces the reporter's actual scenario: a two-batch session
/// (`BEGIN` in batch 1, `SELECT *` in batch 2) on a `pooler_mode:
/// "transaction"` connection, so the SELECT runs on the reused/pinned
/// connection. The wide-enum table (600 rows × 500-byte pad + the enum
/// column) triggers the mid-stream `typeinfo_statement` deadlock without
/// the pre-resolve. rc.11/#168 hangs past 120s on this; the fix pre-resolves
/// via `prepare` inside the user's open transaction (the backend is pinned,
/// so the named statement can't be orphaned) → returns cleanly.
///
/// Run against direct Postgres with `pooler_mode: "transaction"` (the
/// `pooler_mode` flag routes through the pooler code paths even without a
/// real pooler; the deadlock is a tokio-postgres interleave, not
/// pooler-specific, so direct PG reproduces it).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn wide_enum_table_returns_rows_via_session_pinned_batch_on_pooler() {
    use crate::client;
    use crate::handlers::query::{execute_query_batch, release_session};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let type_name = "plugin_test_169_session_mood";
    let table_name = "plugin_test_169_session_enum_table";
    let session_id = "test-169-session-pinned";

    // Setup: same wide-table fixture as the #166 tests (600 rows × 500-byte
    // pad + the enum column — enough to fill the channel buffer and trigger
    // the mid-stream get_type deadlock without the pre-resolve).
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('happy', 'sad')"),
        format!(
            "CREATE TABLE {table_name} AS SELECT g AS id, 'happy'::{type_name} AS m, \
             repeat('x', 500) AS pad FROM generate_series(1, 600) g"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // Batch 1: BEGIN (opens a transaction, pins the connection to the session).
    let begin_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["BEGIN"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let begin_resp = execute_query_batch(json!(1), &begin_params).await;
    assert!(
        begin_resp.get("error").is_none(),
        "BEGIN batch should succeed; got: {begin_resp}"
    );

    // Batch 2: SELECT * on the wide enum table, same session (reused/pinned
    // connection). This is the hanging case on rc.11/#168: the batch path
    // passes is_transaction_pooler=true to exec_query_on_client, skipping the
    // pre-resolve → query_typed fires typeinfo_statement mid-stream on the
    // wide result → deadlock. With the fix, in_transaction=true → the
    // pre-resolve prepare fires inside the user's open transaction (backend
    // pinned) → no mid-stream typeinfo_statement → returns cleanly.
    let select_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [format!("SELECT * FROM {table_name}")],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let select_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(2), &select_params),
    )
    .await
    .expect(
        "session-pinned SELECT on a wide enum table hung past 30s on a pooler-mode connection — \
         the #169 regression is present (the session-pinned pre-resolve is missing or broken)",
    );

    assert!(
        select_resp.get("error").is_none(),
        "session-pinned SELECT batch should succeed; got: {select_resp}"
    );
    // Session-aware batch returns {results, in_transaction}.
    let results = select_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("session-aware batch returns result.results");
    assert_eq!(
        results.len(),
        1,
        "one query in the batch; got {select_resp}"
    );
    let first = &results[0];
    assert!(
        first.get("error").and_then(|e| e.as_str()).is_none(),
        "the SELECT should not error; got: {first}"
    );
    let rows = first
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("the query's result.rows is an array");
    assert!(
        !rows.is_empty(),
        "the wide enum-typed table has 600 rows; got empty rows: {first}"
    );
    assert_eq!(
        rows[0].as_array().unwrap()[1],
        json!("happy"),
        "enum column should decode to \"happy\"; got: {first}"
    );

    // Batch 3: ROLLBACK (ends the transaction, releases the pin).
    let rollback_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["ROLLBACK"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let _ = execute_query_batch(json!(3), &rollback_params).await;

    // Release the session (frees the pinned connection).
    let _ = release_session(json!(4), &json!({"session_id": session_id})).await;

    // Teardown.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #169 (non-session sub-case): a non-session batch
/// (`session_id` absent) on a transaction-mode pooler must route result-set
/// queries to the one-shot pinned path (`exec_query_pooled_txn`), not the
/// shared cached client (where a plain `prepare` would collide across
/// backend reassignment). This is the batch-path equivalent of the existing
/// `pooled_txn_enum_column_returns_rows` test (which covers the single-query
/// `exec_query` routing).
///
/// Without the fix, a non-session pooler batch's result-set query would run
/// `query_typed` on the shared cached client with no pre-resolve → the same
/// mid-stream `typeinfo_statement` deadlock on wide non-builtin results. With
/// the fix, `in_transaction=false` + `is_transaction_pooler()` +
/// `returns_result_set` routes to `exec_query_pooled_txn` (one-shot client,
/// BEGIN/prepare/query_typed/COMMIT) → returns cleanly.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn wide_enum_table_returns_rows_via_non_session_batch_on_pooler() {
    use crate::client;
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let type_name = "plugin_test_169_nosession_mood";
    let table_name = "plugin_test_169_nosession_enum_table";

    // Setup: same wide-table fixture (600 rows × 500-byte pad + enum column).
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('happy', 'sad')"),
        format!(
            "CREATE TABLE {table_name} AS SELECT g AS id, 'happy'::{type_name} AS m, \
             repeat('x', 500) AS pad FROM generate_series(1, 600) g"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // Non-session batch (no `session_id`): `in_transaction=false` +
    // `is_transaction_pooler()` + `returns_result_set` → routes to
    // `exec_query_pooled_txn` (one-shot client + BEGIN/prepare/query_typed/
    // COMMIT). The wide enum table at limit 50 is the hanging case without
    // the routing.
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [format!("SELECT * FROM {table_name}")],
        "limit": 50,
        "page": 1,
    });

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &request_params),
    )
    .await
    .expect(
        "non-session batch SELECT on a wide enum table hung past 30s on a pooler-mode connection — \
         the #169 regression is present (the non-session batch routing is missing or broken)",
    );

    assert!(
        response.get("error").is_none(),
        "non-session batch should succeed; got: {response}"
    );
    // Non-session batch: `ok_response(id, json!(results))` puts the bare
    // results array under the JSON-RPC `result` field.
    let results = response
        .get("result")
        .and_then(|r| r.as_array())
        .expect("non-session batch returns a bare `result` array");
    assert_eq!(results.len(), 1, "one query in the batch; got {response}");
    let first = &results[0];
    assert!(
        first.get("error").and_then(|e| e.as_str()).is_none(),
        "the batch query should not error; got: {first}"
    );
    let rows = first
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("the query's result.rows is an array");
    assert!(
        !rows.is_empty(),
        "the wide enum-typed table has 600 rows; got empty rows: {first}"
    );
    assert_eq!(
        rows[0].as_array().unwrap()[1],
        json!("happy"),
        "enum column should decode to \"happy\"; got: {first}"
    );

    // Teardown.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for the empty-rows column-discovery branch on the #169
/// session-pinned pooler batch path. `exec_query_on_client`'s empty-rows
/// block falls back to `prepare` for column discovery when
/// `pre_resolve_types` is true (query.rs:849) — a path that became reachable
/// for session-pinned pooler batches only after #169 passed
/// `pre_resolve_types=true` on the `in_transaction` branch. Before #169 a
/// pooler (`is_transaction_pooler=true`) always skipped `prepare`, so an
/// empty result returned `columns: []`; after #169 it returns the real
/// column names. Neither #169 test exercises this (both use 600-row tables),
/// so this test guards the branch: a `SELECT ... WHERE 1=0` in a
/// session-pinned transaction on a `pooler_mode: "transaction"` connection
/// must return the table's column names, not `[]`.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn empty_result_returns_columns_via_session_pinned_batch_on_pooler() {
    use crate::client;
    use crate::handlers::query::{execute_query_batch, release_session};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    let type_name = "plugin_test_169_empty_mood";
    let table_name = "plugin_test_169_empty_enum_table";
    let session_id = "test-169-empty-columns";

    // Setup: the same enum-typed table, but the query below selects zero rows.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
        format!("CREATE TYPE {type_name} AS ENUM ('happy', 'sad')"),
        format!(
            "CREATE TABLE {table_name} AS SELECT g AS id, 'happy'::{type_name} AS m, \
             repeat('x', 500) AS pad FROM generate_series(1, 600) g"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    // Batch 1: BEGIN (pins the connection; sets in_transaction=true for the
    // next batch, so the SELECT routes to the pre-resolve-on-shared-client
    // path with pre_resolve_types=true).
    let begin_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["BEGIN"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let begin_resp = execute_query_batch(json!(1), &begin_params).await;
    assert!(
        begin_resp.get("error").is_none(),
        "BEGIN batch should succeed; got: {begin_resp}"
    );

    // Batch 2: a SELECT that returns ZERO rows. With the #169 fix this runs
    // pre_resolve_types=true on the shared (session-pinned) client, so
    // `prepare` succeeds and the empty-rows branch reuses `.columns()` →
    // real column names. If the empty-rows fallback condition is reverted to
    // `!is_transaction_pooler` (or the pre-resolve is skipped), this returns
    // `columns: []` and the assertion fails.
    let select_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [format!("SELECT id, m, pad FROM {table_name} WHERE 1 = 0")],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let select_resp = execute_query_batch(json!(2), &select_params).await;
    assert!(
        select_resp.get("error").is_none(),
        "empty SELECT batch should succeed; got: {select_resp}"
    );
    let results = select_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("session-aware batch returns result.results");
    let first = &results[0];
    assert!(
        first.get("error").and_then(|e| e.as_str()).is_none(),
        "the SELECT should not error; got: {first}"
    );
    let columns = first
        .get("result")
        .and_then(|r| r.get("columns"))
        .and_then(|r| r.as_array())
        .expect("the query's result.columns is an array");
    assert_eq!(
        columns,
        &["id", "m", "pad"]
            .iter()
            .map(|s| json!(s))
            .collect::<Vec<_>>(),
        "an empty result on a session-pinned pooler batch must return the \
         real column names (the pre-resolve ran); got `columns: {columns:?}` — \
         if this is `[]`, the empty-rows column-discovery fallback regressed",
    );

    // Batch 3: ROLLBACK (ends the transaction, releases the pin).
    let rollback_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["ROLLBACK"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let _ = execute_query_batch(json!(3), &rollback_params).await;
    let _ = release_session(json!(4), &json!({"session_id": session_id})).await;

    // Teardown.
    for stmt in [
        format!("DROP TABLE IF EXISTS {table_name}"),
        format!("DROP TYPE IF EXISTS {type_name}"),
    ] {
        let _ = client::execute_typed(&params, &stmt, &[]).await;
    }
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #173 (temp-table case): a bare non-session batch on
/// a `pooler_mode: "transaction"` connection that creates a temp table in an
/// earlier statement then selects from it must keep the `SELECT` on the
/// shared batch connection — not the #172 one-shot path, which runs the
/// `SELECT` on a fresh connection that never saw the temp table.
///
/// On rc.11+#172 this errors `ERROR: relation "t" does not exist` (the
/// `SELECT` runs on a one-shot connection where `CREATE TEMP TABLE` never
/// ran). The #173 fix detects the `CREATE TEMP TABLE` as session-local state
/// and routes the `SELECT` to the shared client with a column-type
/// pre-resolve, where the temp table is visible.
///
/// Run against direct Postgres with `pooler_mode: "transaction"` (the
/// clearest regression config — one TCP connection = one backend, held —
/// where `main` preserved within-batch state and #172 broke it). A real
/// PgBouncer reassigns the backend per autocommit transaction, so the
/// temp-table-in-a-bare-batch case needs `BEGIN`/`COMMIT` there regardless;
/// that path is covered by `wide_enum_table_returns_rows_via_session_pinned_
/// batch_on_pooler`.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn temp_table_visible_in_bare_batch_on_pooler() {
    use crate::client;
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // A unique temp-table name so a leftover from a prior run can't mask the
    // assertion. Temp tables are connection-scoped and dropped at session end,
    // but the bare batch uses a cached pool client that may survive the test.
    let table_name = "plugin_test_173_temp_tbl";

    // Ensure no permanent leftover (defensive — temp tables don't persist, but
    // a prior crashed run could have left a permanent table of the same name).
    let _ =
        client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table_name}"), &[]).await;

    // Bare non-session batch (no `session_id`): `CREATE TEMP TABLE` (a
    // non-result-set statement → `else` branch on the shared client, sets
    // `session_state_set`) then `SELECT * FROM t` (result-set → with the fix,
    // `!in_transaction` + `session_state_set` routes to the shared client,
    // not the one-shot). On rc.11+#172 the SELECT takes the one-shot path and
    // errors `relation "t" does not exist`.
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [
            format!("CREATE TEMP TABLE {table_name} AS SELECT 1 AS id"),
            format!("SELECT * FROM {table_name}"),
        ],
        "limit": 100,
        "page": 1,
    });

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &request_params),
    )
    .await
    .expect(
        "bare [CREATE TEMP TABLE, SELECT] batch hung past 30s on a pooler-mode connection — \
         the #173 regression is present (the temp-table SELECT misroutes to the one-shot path)",
    );

    assert!(
        response.get("error").is_none(),
        "bare batch should succeed; got: {response}"
    );
    // Non-session batch returns a bare `result` array.
    let results = response
        .get("result")
        .and_then(|r| r.as_array())
        .expect("non-session batch returns a bare `result` array");
    assert_eq!(results.len(), 2, "two queries in the batch; got {response}");

    // The CREATE TEMP TABLE statement (non-result-set) returns affected_rows,
    // no error.
    let create_result = &results[0];
    assert!(
        create_result
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "CREATE TEMP TABLE should not error; got: {create_result}"
    );

    // The SELECT must succeed and see the temp table on the shared
    // connection. On rc.11+#172 this is the failing statement (one-shot path
    // → `relation "t" does not exist`).
    let select_result = &results[1];
    assert!(
        select_result
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "SELECT after CREATE TEMP TABLE should see the temp table (not error \
         `relation \"t\" does not exist`); got: {select_result}"
    );
    let rows = select_result
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("the SELECT's result.rows is an array");
    assert_eq!(
        rows.len(),
        1,
        "the temp table has one row; got empty: {select_result}"
    );
    assert_eq!(
        rows[0].as_array().unwrap()[0],
        json!(1),
        "the temp table's id column is 1; got: {select_result}"
    );

    // Teardown. The temp table is connection-scoped; the cached pool client
    // holds it, so drop it explicitly before clearing the pool entry (a
    // recycled connection would otherwise carry the temp table to the next
    // borrower on direct PG). Then evict the pool so no state leaks to other
    // tests.
    let _ =
        client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table_name}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #173 (session-SET case): a bare non-session batch on
/// a `pooler_mode: "transaction"` connection that sets a session GUC in an
/// earlier statement then reads it back must keep the `SELECT` on the shared
/// batch connection so it sees the `SET`.
///
/// `SET extra_float_digits = 3` (default is `1`) is read back via
/// `SELECT current_setting('extra_float_digits')`, which returns the GUC's
/// *current* value as `text`. On rc.11+#172 the `SELECT` runs on a one-shot
/// connection that never saw the `SET`, so it returns the default `"1"`
/// (the SET is lost). The #173 fix detects the `SET` as session-local state
/// and routes the `SELECT` to the shared client where the GUC took effect,
/// returning `"3"`. The probe is a direct `current_setting` read (not a
/// value whose rendering the GUC influences), so the assertion is independent
/// of how the plugin decodes/formats `float8`/`numeric` — it proves the
/// SELECT ran on the connection that saw the SET, unambiguously.
///
/// Run against direct Postgres with `pooler_mode: "transaction"` (the
/// clearest regression config). A real PgBouncer loses the GUC to backend
/// reassignment between autocommit statements regardless (pre-existing on
/// `main`), so the GUC case is not asserted on a real pooler — only the
/// direct+flag config where `main` preserved it.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn session_set_visible_in_bare_batch_on_pooler() {
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // Bare non-session batch: `SET extra_float_digits = 3` (non-result-set →
    // shared client, sets `session_state_set`) then
    // `SELECT current_setting('extra_float_digits')` (result-set → with the
    // fix, routes to the shared client, not the one-shot). On rc.11+#172 the
    // SELECT takes the one-shot path, loses the SET, and returns the default
    // "1" instead of "3".
    let request_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [
            "SET extra_float_digits = 3",
            "SELECT current_setting('extra_float_digits') AS digits",
        ],
        "limit": 100,
        "page": 1,
    });

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &request_params),
    )
    .await
    .expect(
        "bare [SET, SELECT] batch hung past 30s on a pooler-mode connection — \
         the #173 regression is present",
    );

    assert!(
        response.get("error").is_none(),
        "bare batch should succeed; got: {response}"
    );
    let results = response
        .get("result")
        .and_then(|r| r.as_array())
        .expect("non-session batch returns a bare `result` array");
    assert_eq!(results.len(), 2, "two queries in the batch; got {response}");

    let set_result = &results[0];
    assert!(
        set_result.get("error").and_then(|e| e.as_str()).is_none(),
        "SET should not error; got: {set_result}"
    );

    let select_result = &results[1];
    assert!(
        select_result
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "SELECT after SET should not error; got: {select_result}"
    );
    let rows = select_result
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("the SELECT's result.rows is an array");
    assert_eq!(rows.len(), 1, "one row; got: {select_result}");

    // `current_setting('extra_float_digits')` returns the GUC's current value
    // as text: "3" if the SELECT ran on the connection that saw the SET, "1"
    // (the default) if it ran on a one-shot that lost the SET. Decoded as a
    // JSON string (text column).
    let val = &rows[0].as_array().unwrap()[0];
    assert_eq!(
        val,
        &json!("3"),
        "current_setting('extra_float_digits') should be \"3\" (the SET took \
         effect on the SELECT's connection); got: {val} — if this is \"1\", the \
         SELECT ran on a one-shot connection that lost the SET (#173 regression)"
    );

    // Teardown: evict the pool entry so the SET GUC doesn't leak to other
    // tests on the cached direct-PG connection.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression test for #170 (the 25P02 transaction-abort cascade, the second
/// consequence of the `.ok()` prepare swallow found during #172's review).
///
/// On a transaction-mode pooler, a session-pinned batch inside an open
/// transaction (`in_transaction=true`) pre-resolves column types via
/// `prepare` (PR #172). If the user's query has a Parse-time error (e.g.
/// `SELECT * FROM nonexistent_table` → SQLSTATE 42P01), the swallowed `prepare`
/// *aborts the transaction server-side*, then `query_typed` fails with 25P02
/// ("current transaction is aborted") instead of the real 42P01. Worse:
/// `transaction_effect("SELECT")=None` keeps `in_transaction=true`, the
/// aborted connection is re-pinned, and the *next* batch also 25P02s until an
/// explicit ROLLBACK — a confusing cascade that hides the root cause.
///
/// The fix (#170): when `prepare` fails *inside an open transaction*,
/// short-circuit — ROLLBACK and surface the real prepare error (42P01),
/// never running `query_typed` into the guaranteed 25P02. The caller then
/// treats the transaction as closed, so the connection is not re-pinned in
/// aborted state. Batch 3 (`SELECT 1`) proves that: it must succeed, not
/// 25P02.
///
/// Outside an open transaction (`in_transaction=false`) the swallow is
/// preserved — a 42P05 on a real PgBouncer bare batch is recoverable because
/// `query_typed` (unnamed) can still succeed. This test only covers the
/// `in_transaction=true` case; the recoverable-swallow case is exercised by
/// the #174 `temp_table`/`session_set` tests.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn prepare_error_in_open_transaction_surfaces_real_sqlstate_not_25p02() {
    use crate::handlers::query::{execute_query_batch, release_session};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");
    let session_id = "test-170-25p02-cascade";

    // Batch 1: BEGIN (opens a transaction, pins the connection to the session,
    // sets in_transaction=true for the next batch so the SELECT routes to the
    // pre-resolve-on-shared-client path with pre_resolve_types=true).
    let begin_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["BEGIN"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let begin_resp = execute_query_batch(json!(1), &begin_params).await;
    assert!(
        begin_resp.get("error").is_none(),
        "BEGIN batch should succeed; got: {begin_resp}"
    );

    // Batch 2: a SELECT against a nonexistent table inside the open
    // transaction. The prepare (Parse+Describe+Sync) fails with 42P01
    // ("relation \"...\" does not exist"). On current code the `.ok()` swallow
    // discards that error, the transaction is now aborted server-side, and
    // `query_typed` fails with 25P02 — the user sees "current transaction is
    // aborted", not the real "does not exist". With the fix, the prepare's
    // 42P01 is surfaced directly.
    let select_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["SELECT * FROM plugin_test_170_nonexistent_table"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let select_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(2), &select_params),
    )
    .await
    .expect("the 42P01 batch hung past 30s — unexpected; got: ?");
    assert!(
        select_resp.get("error").is_none(),
        "batch should not top-level error; got: {select_resp}"
    );
    let results = select_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("session-aware batch returns result.results");
    assert_eq!(
        results.len(),
        1,
        "one query in the batch; got: {select_resp}"
    );
    let first = &results[0];
    let err_msg = first
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the SELECT should error (nonexistent table); got: {first}");

    // The headline assertion: the real 42P01 surfaces, NOT the 25P02 cascade.
    assert!(
        err_msg.contains("does not exist"),
        "the error should be the real 42P01 (\"does not exist\"), not the 25P02 \
         transaction-abort cascade; got: {err_msg:?}"
    );
    assert!(
        !err_msg.contains("current transaction is aborted"),
        "the error must not be the 25P02 cascade (\"current transaction is \
         aborted\"); got: {err_msg:?}"
    );
    // The fix ROLLBACKs the aborted transaction and must tell the user so the
    // state change isn't silent (the user's earlier writes in the transaction
    // were discarded). Without this, a multi-statement batch's user wouldn't
    // know the transaction was ended.
    assert!(
        err_msg.contains("rolled back"),
        "the error should tell the user the transaction was rolled back; got: {err_msg:?}"
    );

    // Batch 3: a plain `SELECT 1` on the same session. On current code the
    // aborted connection was re-pinned (in_transaction stayed true), so this
    // also 25P02s — the cascade. With the fix, the transaction was closed by
    // the short-circuit's ROLLBACK and in_transaction was forced false, so
    // this SELECT runs cleanly.
    let followup_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["SELECT 1 AS one"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let followup_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(3), &followup_params),
    )
    .await
    .expect("the follow-up SELECT hung past 30s — the connection was likely re-pinned in aborted state (#170 cascade)");
    assert!(
        followup_resp.get("error").is_none(),
        "follow-up batch should not top-level error; got: {followup_resp}"
    );
    let followup_results = followup_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("follow-up batch returns result.results");
    let followup_first = &followup_results[0];
    assert!(
        followup_first
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "the follow-up SELECT must succeed (the connection was NOT re-pinned in \
         aborted state); got: {followup_first}"
    );
    let followup_rows = followup_first
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("follow-up result.rows is an array");
    assert_eq!(
        followup_rows[0].as_array().unwrap()[0],
        json!(1),
        "follow-up SELECT 1 returns 1; got: {followup_first}"
    );

    // Release the session (frees the pinned connection). The fix already
    // ROLLBACK'd the aborted transaction, so release's own ROLLBACK is a
    // harmless no-op.
    let _ = release_session(json!(4), &json!({"session_id": session_id})).await;

    // Teardown: evict the pool entry so no state leaks to other tests.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression test for #170 hole 2: the empty-rows column-discovery branch's
/// second `prepare` (the second swallow at `exec_query_on_client`) must be
/// bounded by `POOLED_TXN_TIMEOUT` when the *first* pre-resolve `prepare`
/// failed, so a cold type cache can't hang the worker past the host's 120s.
///
/// This reproduces a bare batch (`session_state_set`, no open transaction) on
/// a transaction-mode pooler where the SELECT must stay on the shared client
/// (to see a prior `SET`/temp table) but targets a nonexistent table: the
/// first `prepare` 42P01s, the swallow preserves it (the recoverable case —
/// `in_transaction=false`), and `query_typed` runs. Because the table doesn't
/// exist `query_typed` also 42P01s (returning rows fails), so we land in the
/// empty-rows branch's column-discovery `else if pre_resolve_types` arm where
/// the *second* `prepare` runs — now bounded by the timeout per #170, so a
/// wedged pooler can't pin the worker. The assertion is simply that this
/// completes well within the 30s fail-fast ceiling (no hang) and surfaces the
/// real 42P01 (not a 25P02 cascade — there's no open transaction to abort).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn empty_result_column_discovery_after_prepare_failure_does_not_hang() {
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // A bare batch (no `session_id`, so no open transaction) on a
    // transaction-mode pooler. The `SET` makes `session_state_set=true`, so
    // the SELECT stays on the shared client (`in_transaction=false`,
    // `pre_resolve_types=true`) — the recoverable-swallow path. The SELECT
    // targets a nonexistent table, so both prepares 42P01.
    let batch_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [
            "SET extra_float_digits = 3",
            "SELECT * FROM plugin_test_170_hole2_nonexistent_table",
        ],
        "limit": 50,
        "page": 1,
    });
    // The headline assertion: this completes within 30s (no hang). On the
    // unfixed code the second prepare is unbounded; on a wedged pooler it
    // could pin the worker to the host's 120s. Against the live direct-PG
    // container the prepare fails fast (42P01), so this is a guard that the
    // bounded path stays bounded and surfaces the real error, not a
    // 25P02 (there's no open transaction to abort).
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &batch_params),
    )
    .await
    .expect("the bare-batch SELECT against a nonexistent table hung past 30s — the #170 hole-2 bound is missing");

    // A bare batch returns a bare `result` array (no session wrapper).
    let results = resp
        .get("result")
        .and_then(|r| r.as_array())
        .expect("bare batch returns a result array");
    // The SET succeeds; the SELECT fails with 42P01.
    let select_outcome = &results[1];
    let err_msg = select_outcome
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the SELECT should error (nonexistent table); got: {select_outcome}");
    assert!(
        err_msg.contains("does not exist"),
        "the error should be the real 42P01 (\"does not exist\"); got: {err_msg:?}"
    );
    assert!(
        !err_msg.contains("current transaction is aborted"),
        "no open transaction here — must not be a 25P02 cascade; got: {err_msg:?}"
    );

    // Teardown: evict the pool entry.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression test for #170 on the **direct-connection** batch path inside an
/// open transaction (the pre-existing surface from #168 the plan said was "also
/// fixed" but the test-coverage review found untested at the callsite level).
///
/// The headline `prepare_error_in_open_transaction_surfaces_real_sqlstate_not_25p02`
/// test uses `pooler_mode: "transaction"`, which routes through `run_batch_in_session`'s
/// `if shared_client` arm (`query.rs:244`). A *direct* connection (no `pooler_mode`)
/// inside a user's `BEGIN` routes through the `else` arm (`query.rs:293`) with
/// `pre_resolve_types = !is_transaction_pooler() = true` and `in_transaction`
/// threaded from the batch loop. A prepare failure there aborts the transaction
/// the same way — this test proves the short-circuit fires on that callsite too,
/// surfacing the real 42P01 (not 25P02) and not re-pinning the aborted connection.
///
/// Uses a bare batch (no `session_id`) so `run_batch_in_session` releases the
/// connection at batch end (`in_transaction=false` after the short-circuit),
/// rather than re-pinning it. The follow-up `SELECT 1` would 25P02 on a re-pinned
/// aborted connection; on a fresh pool connection (the released path) it succeeds.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn prepare_error_in_open_transaction_on_direct_connection_surfaces_real_sqlstate() {
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // Bare batch (no `session_id`, no `pooler_mode` → direct connection) with a
    // `BEGIN` followed by a SELECT against a nonexistent table. The BEGIN opens
    // a transaction on the shared direct client, so the SELECT routes to the
    // `else` arm of `run_batch_in_session` with `in_transaction=true` and
    // `pre_resolve_types=true`. The prepare 42P01s; without the fix the swallow
    // would cascade to 25P02.
    let batch_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        // No `pooler_mode` → direct connection, NOT a transaction pooler.
        "queries": [
            "BEGIN",
            "SELECT * FROM plugin_test_170_direct_nonexistent_table",
        ],
        "limit": 50,
        "page": 1,
    });
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &batch_params),
    )
    .await
    .expect("the bare direct-connection batch hung past 30s — unexpected");
    assert!(
        resp.get("error").is_none(),
        "batch should not top-level error; got: {resp}"
    );
    // A bare batch returns a bare `result` array (no session wrapper).
    let results = resp
        .get("result")
        .and_then(|r| r.as_array())
        .expect("bare batch returns a result array");
    assert_eq!(results.len(), 2, "two queries in the batch; got: {resp}");

    // Statement 1: BEGIN succeeds.
    let begin_outcome = &results[0];
    assert!(
        begin_outcome
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "BEGIN should succeed; got: {begin_outcome}"
    );

    // Statement 2: the SELECT against a nonexistent table. The short-circuit
    // must fire (in_transaction=true, prepare 42P01) and surface the real 42P01,
    // not the 25P02 cascade.
    let select_outcome = &results[1];
    let err_msg = select_outcome
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the SELECT should error (nonexistent table); got: {select_outcome}");
    assert!(
        err_msg.contains("does not exist"),
        "the error should be the real 42P01 (\"does not exist\"), not the 25P02 \
         transaction-abort cascade; got: {err_msg:?}"
    );
    assert!(
        !err_msg.contains("current transaction is aborted"),
        "the error must not be the 25P02 cascade (\"current transaction is \
         aborted\"); got: {err_msg:?}"
    );
    // The fix ROLLBACKs the aborted transaction and must tell the user so the
    // state change isn't silent (the user's earlier writes in the transaction
    // were discarded). Without this, a multi-statement batch's user wouldn't
    // know the transaction was ended.
    assert!(
        err_msg.contains("rolled back"),
        "the error should tell the user the transaction was rolled back; got: {err_msg:?}"
    );

    // Teardown: evict the pool entry so the aborted-then-ROLLBACK'd connection's
    // state doesn't leak to other tests on the cached direct-PG connection.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression test for #181 — the 25P02 cascade from a `query_typed` *runtime*
/// error inside an open transaction (the path #170 deliberately left
/// unchanged; the same cascade class from a different source).
///
/// #170 closed the cascade for the **prepare-failure** path: a prepare
/// Parse-error inside an open transaction aborts it, and #170's short-circuit
/// surfaces the real error + ROLLBACKs. But a **runtime** error at execute
/// time (division by zero, a constraint violation surfacing at fetch, a 42P01
/// on a relation dropped between prepare and fetch) also aborts the
/// transaction — and #170's `txn_aborted: false` on the `query_typed` error
/// arm means the caller keeps `in_transaction=true` and re-pins the aborted
/// connection. The next batch's first statement 25P02s.
///
/// This test uses `SELECT 1/0` — syntactically valid, so the pre-resolve
/// `prepare` *succeeds* (warm cache, `prepare_err=None`), and the 22012
/// division-by-zero fires at `query_typed` execute. On current code (pre-#181)
/// the follow-up `SELECT 1` 25P02-cascades; with #181 it succeeds.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn query_typed_runtime_error_in_open_transaction_does_not_cascade() {
    use crate::handlers::query::{execute_query_batch, release_session};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");
    let session_id = "test-181-runtime-cascade";

    // Batch 1: BEGIN (opens a transaction, pins the connection, sets
    // in_transaction=true for the next batch).
    let begin_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["BEGIN"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let begin_resp = execute_query_batch(json!(1), &begin_params).await;
    assert!(
        begin_resp.get("error").is_none(),
        "BEGIN batch should succeed; got: {begin_resp}"
    );

    // Batch 2: SELECT 1/0. The prepare succeeds (syntactically valid →
    // prepare_err=None → the `else` branch of the `if prepare_err.is_some()`
    // block in `exec_query_on_client`); the 22012
    // division-by-zero is a runtime error at execute. Inside the open
    // transaction, this aborts it server-side. On current code the error
    // surfaces (the real 22012 — no 25P02 masks it on the *failing*
    // statement), but `txn_aborted: false` means the connection is re-pinned
    // in the aborted state. With #181, `txn_aborted: true` forces
    // in_transaction=false and the connection is released + ROLLBACK'd.
    let select_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["SELECT 1/0 AS zero"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let select_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(2), &select_params),
    )
    .await
    .expect("the division-by-zero batch hung past 30s — unexpected");
    assert!(
        select_resp.get("error").is_none(),
        "batch should not top-level error; got: {select_resp}"
    );
    let results = select_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("session-aware batch returns result.results");
    assert_eq!(
        results.len(),
        1,
        "one query in the batch; got: {select_resp}"
    );
    let first = &results[0];
    let err_msg = first
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the SELECT 1/0 should error (division by zero); got: {first}");

    // The failing statement surfaces the real 22012 (no 25P02 masks it on
    // this statement — the cascade is only on the *next* statement).
    assert!(
        err_msg.contains("division by zero"),
        "the error should be the real 22012 (\"division by zero\"); got: {err_msg:?}"
    );

    // Batch 3: a plain `SELECT 1` on the same session. On current code the
    // aborted connection was re-pinned (in_transaction stayed true), so this
    // 25P02-cascades — the user sees "current transaction is aborted" instead
    // of `1`. With #181, the transaction was closed and the connection
    // released, so this runs cleanly.
    let followup_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["SELECT 1 AS one"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let followup_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(3), &followup_params),
    )
    .await
    .expect("the follow-up SELECT hung past 30s — the connection was likely re-pinned in aborted state (#181 cascade)");
    assert!(
        followup_resp.get("error").is_none(),
        "follow-up batch should not top-level error; got: {followup_resp}"
    );
    let followup_results = followup_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("follow-up batch returns result.results");
    let followup_first = &followup_results[0];
    let followup_err = followup_first.get("error").and_then(|e| e.as_str());
    assert!(
        followup_err.is_none(),
        "the follow-up SELECT must succeed (the connection was NOT re-pinned in \
         aborted state — the #181 cascade); got: {followup_err:?}"
    );
    let followup_rows = followup_first
        .get("result")
        .and_then(|r| r.get("rows"))
        .and_then(|r| r.as_array())
        .expect("follow-up result.rows is an array");
    assert_eq!(
        followup_rows[0].as_array().unwrap()[0],
        json!(1),
        "follow-up SELECT 1 returns 1; got: {followup_first}"
    );

    // Release the session (frees the pinned connection). #181 already
    // ROLLBACK'd the aborted transaction.
    let _ = release_session(json!(4), &json!({"session_id": session_id})).await;

    // Teardown: evict the pool entry so no state leaks to other tests.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression test for #181 on the `execute_typed` (non-result-set) path —
/// the second of the two error arms #170 left as `txn_aborted: false`. A
/// failed DDL/write inside an open transaction aborts it server-side; #181
/// ROLLBACKs and surfaces the real error so the follow-up statement doesn't
/// 25P02-cascade.
///
/// Uses `INSERT INTO ...nonexistent_table` — a non-result-set statement that
/// 42P01s at execute (the `execute_typed` arm — the `if !returns_result_set`
/// early-return in `exec_query_on_client`), distinct
/// from the headline test's `SELECT 1/0` which is a result-set statement
/// (the `query_typed` arm). Together the two tests cover both #181 arms.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn execute_typed_failure_in_open_transaction_does_not_cascade() {
    use crate::handlers::query::{execute_query_batch, release_session};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");
    let session_id = "test-181-execute-typed-cascade";

    // Batch 1: BEGIN.
    let begin_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["BEGIN"],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let begin_resp = execute_query_batch(json!(1), &begin_params).await;
    assert!(
        begin_resp.get("error").is_none(),
        "BEGIN batch should succeed; got: {begin_resp}"
    );

    // Batch 2: INSERT into a nonexistent table — a non-result-set statement
    // that 42P01s at execute (the `execute_typed` arm, not `query_typed`).
    // Inside the open transaction this aborts it; #181 ROLLBACKs + surfaces
    // the real 42P01.
    let insert_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["INSERT INTO plugin_test_181_nonexistent_table VALUES (1)"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let insert_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(2), &insert_params),
    )
    .await
    .expect("the INSERT batch hung past 30s — unexpected");
    assert!(
        insert_resp.get("error").is_none(),
        "batch should not top-level error; got: {insert_resp}"
    );
    let results = insert_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("session-aware batch returns result.results");
    assert_eq!(
        results.len(),
        1,
        "one query in the batch; got: {insert_resp}"
    );
    let first = &results[0];
    let err_msg = first
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the INSERT should error (nonexistent table); got: {first}");
    assert!(
        err_msg.contains("does not exist"),
        "the error should be the real 42P01 (\"does not exist\"); got: {err_msg:?}"
    );
    assert!(
        !err_msg.contains("current transaction is aborted"),
        "the error must not be the 25P02 cascade; got: {err_msg:?}"
    );
    assert!(
        err_msg.contains("rolled back"),
        "the error should tell the user the transaction was rolled back; got: {err_msg:?}"
    );

    // Batch 3: SELECT 1 — must succeed (no 25P02 cascade).
    let followup_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["SELECT 1 AS one"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let followup_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(3), &followup_params),
    )
    .await
    .expect("the follow-up SELECT hung past 30s — the #181 cascade on the execute_typed path");
    assert!(
        followup_resp.get("error").is_none(),
        "follow-up batch should not top-level error; got: {followup_resp}"
    );
    let followup_results = followup_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("follow-up batch returns result.results");
    let followup_first = &followup_results[0];
    assert!(
        followup_first
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "the follow-up SELECT must succeed (the connection was NOT re-pinned in \
         aborted state — the #181 cascade); got: {followup_first}"
    );

    let _ = release_session(json!(4), &json!({"session_id": session_id})).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression test for #181 on the **direct-connection** batch path inside an
/// open transaction (mirroring #170's direct-connection variant). The
/// headline test uses `pooler_mode: "transaction"`; this one has no
/// `pooler_mode` (direct connection) but still opens a transaction via a
/// bare-batch `BEGIN`, exercising the `else` arm of `run_batch_in_session`
/// with `in_transaction=true` and `pre_resolve_types=true`. A runtime error
/// (`SELECT 1/0`) must short-circuit the cascade here too.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn query_typed_runtime_error_on_direct_connection_in_txn_does_not_cascade() {
    use crate::handlers::query::execute_query_batch;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // Bare batch (no `session_id`, no `pooler_mode` → direct connection) with
    // BEGIN then SELECT 1/0. The BEGIN opens a transaction on the shared
    // direct client, so the SELECT routes to the `else` arm with
    // `in_transaction=true` and `pre_resolve_types=true`. The 22012
    // division-by-zero fires at execute; #181 ROLLBACKs + forces
    // `in_transaction=false`, so the connection is released (not re-pinned
    // aborted) and a follow-up `SELECT 1` succeeds.
    let batch_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        // No `pooler_mode` → direct connection.
        "queries": ["BEGIN", "SELECT 1/0 AS zero"],
        "limit": 50,
        "page": 1,
    });
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &batch_params),
    )
    .await
    .expect("the bare direct-connection batch hung past 30s — unexpected");
    assert!(
        resp.get("error").is_none(),
        "batch should not top-level error; got: {resp}"
    );
    let results = resp
        .get("result")
        .and_then(|r| r.as_array())
        .expect("bare batch returns a result array");
    assert_eq!(results.len(), 2, "two queries in the batch; got: {resp}");

    // Statement 1: BEGIN succeeds.
    let begin_outcome = &results[0];
    assert!(
        begin_outcome
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "BEGIN should succeed; got: {begin_outcome}"
    );

    // Statement 2: SELECT 1/0 — the real 22012 surfaces, the transaction is
    // rolled back.
    let select_outcome = &results[1];
    let err_msg = select_outcome
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the SELECT 1/0 should error (division by zero); got: {select_outcome}");
    assert!(
        err_msg.contains("division by zero"),
        "the error should be the real 22012 (\"division by zero\"); got: {err_msg:?}"
    );
    assert!(
        err_msg.contains("rolled back"),
        "the error should tell the user the transaction was rolled back; got: {err_msg:?}"
    );

    // Follow-up batch: SELECT 1 on the same (now-released) connection. Must
    // succeed — the aborted transaction was ROLLBACK'd, not re-pinned.
    let followup_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "queries": ["SELECT 1 AS one"],
        "limit": 50,
        "page": 1,
    });
    let followup_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(2), &followup_params),
    )
    .await
    .expect("the follow-up SELECT hung past 30s — the #181 cascade on the direct path");
    let followup_results = followup_resp
        .get("result")
        .and_then(|r| r.as_array())
        .expect("bare batch returns a result array");
    let followup_first = &followup_results[0];
    assert!(
        followup_first
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "the follow-up SELECT must succeed (no 25P02 cascade); got: {followup_first}"
    );

    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for the `Closes`/`Chains` gate on #181's two error arms
/// (`execute_typed` and `query_typed` in `exec_query_on_client`). The gate's
/// *negative* behavior — a failed `COMMIT`/`ROLLBACK`/`END`/`COMMIT AND CHAIN`
/// issued via the **batch** path while `in_transaction=true` must NOT receive
/// the spurious ROLLBACK + "rolled back" notice — is uncovered by any other
/// test. The existing `commit_that_fails_on_a_deferred_constraint_releases_
/// the_session` test in `tests/live_db.rs` uses the single-statement
/// `execute_query` RPC, which passes `in_transaction=false` to
/// `exec_query_on_client` — so the `Closes`/`Chains` gate is never evaluated
/// there, and its assertion (`commit["error"].is_string()` only) would still
/// pass if #181 wrongly appended "rolled back" to a failed COMMIT's error.
///
/// This test exercises the gate via the batch path: `["BEGIN", "INSERT
/// (violating)", "COMMIT"]` as a session-pinned batch on a transaction
/// pooler, so the COMMIT fails with the deferred-FK violation while
/// `in_transaction=true` (the `BEGIN` set it). The gate must keep
/// `txn_aborted=false` for the failed `COMMIT` (a `Closes` verb — already
/// excluded), so:
///   - the COMMIT's error carries the real SQLSTATE (foreign key violation),
///     NOT "current transaction is aborted" (no 25P02 cascade — the `Closes`
///     path in `in_transaction_after_outcome` already forces
///     `in_transaction=false`), AND
///   - the COMMIT's error does NOT contain "rolled back" (the gate excluded
///     `Closes`, so no spurious ROLLBACK + notice fires for a transaction
///     the server already rolled back), AND
///   - the follow-up `SELECT 1` succeeds (the connection was released, not
///     re-pinned aborted).
///
/// If someone deleted the `&& !matches!(transaction_effect(query), Closes |
/// Chains)` conjunct from either arm, the COMMIT's error here would gain a
/// spurious "rolled back" suffix and the `!contains("rolled back")` assertion
/// would fail — catching the regression.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn failed_commit_in_batch_does_not_get_spurious_rolled_back_notice() {
    use crate::client;
    use crate::handlers::query::{execute_query_batch, release_session};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let params = live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 (and optionally PG_PLUGIN_TEST_PORT/USER/DB) to run live tests");

    // Setup: a table with a DEFERRABLE INITIALLY DEFERRED self-FK so the
    // INSERT succeeds but COMMIT fails (the FK check fires at commit).
    let table = "plugin_test_181_gate_deferred_fk";
    for stmt in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!(
            "CREATE TABLE {table} (id INT PRIMARY KEY, other_id INT \
             REFERENCES {table}(id) DEFERRABLE INITIALLY DEFERRED)"
        ),
    ] {
        client::execute_typed(&params, &stmt, &[])
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    let session_id = "test-181-closes-gate";

    // The batch: BEGIN opens a transaction (sets in_transaction=true for the
    // subsequent statements in this session-pinned batch), the INSERT
    // succeeds (FK is deferred), then COMMIT fails with the FK violation.
    // The COMMIT is a `Closes`-effect statement, so the Closes/Chains gate
    // must keep `txn_aborted=false` for it — no spurious ROLLBACK, no
    // "rolled back" suffix. The `Closes` path in `in_transaction_after_
    // outcome` already forces `in_transaction=false` (the server ended the
    // transaction when COMMIT failed), so there's no 25P02 cascade either.
    let batch_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": [
            "BEGIN",
            format!("INSERT INTO {table} VALUES (1, 999)"),
            "COMMIT",
        ],
        "session_id": session_id,
        "limit": 100,
        "page": 1,
    });
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(1), &batch_params),
    )
    .await
    .expect("the BEGIN/INSERT/COMMIT batch hung past 30s — unexpected");
    assert!(
        resp.get("error").is_none(),
        "batch should not top-level error; got: {resp}"
    );
    let results = resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("session-aware batch returns result.results");
    assert_eq!(results.len(), 3, "three queries in the batch; got: {resp}");

    // Statement 1 (BEGIN) and 2 (INSERT) succeed.
    assert!(
        results[0].get("error").and_then(|e| e.as_str()).is_none(),
        "BEGIN should succeed; got: {}",
        results[0]
    );
    assert!(
        results[1].get("error").and_then(|e| e.as_str()).is_none(),
        "the deferred-FK INSERT should succeed (FK check fires at COMMIT); got: {}",
        results[1]
    );

    // Statement 3 (COMMIT) fails with the real FK violation — the gate's
    // negative behavior is what we're guarding.
    let commit_outcome = &results[2];
    let err_msg = commit_outcome
        .get("error")
        .and_then(|e| e.as_str())
        .expect("the COMMIT should error (deferred FK violation); got: {commit_outcome}");

    // The COMMIT's error surfaces the real SQLSTATE (foreign key violation),
    // NOT a 25P02 cascade ("current transaction is aborted"). The `Closes`
    // path in `in_transaction_after_outcome` already forces
    // `in_transaction=false`, so the failed COMMIT's reply reports
    // `in_transaction: false` and the connection is released — no re-pin of
    // an aborted connection.
    assert!(
        err_msg.contains("foreign key") || err_msg.contains("violates"),
        "the error should be the real FK violation (\"foreign key\" / \"violates\"), \
         not a 25P02 cascade; got: {err_msg:?}"
    );
    assert!(
        !err_msg.contains("current transaction is aborted"),
        "the error must not be the 25P02 cascade; got: {err_msg:?}"
    );

    // The load-bearing negative assertion: the failed COMMIT's error must
    // NOT contain "rolled back". The Closes/Chains gate excludes `COMMIT`
    // (a `Closes` verb), so #181's spurious ROLLBACK + "rolled back" notice
    // must NOT fire — the server already rolled back the transaction when
    // COMMIT failed; our ROLLBACK would be a no-op and our notice would be
    // factually wrong (the failing statement WAS the commit, not "a statement
    // in it"). If the gate's `Closes` conjunct is removed, this assertion
    // fails.
    assert!(
        !err_msg.contains("rolled back"),
        "the failed COMMIT must NOT get the 'rolled back' notice (the Closes/Chains \
         gate excludes it — the server already rolled back); got: {err_msg:?}"
    );

    // Follow-up batch on the same session: SELECT 1 must succeed (the
    // connection was released, not re-pinned aborted). The `Closes` path set
    // `in_transaction=false`, so the session slot is empty and a fresh
    // connection runs the follow-up.
    let followup_params = json!({
        "driver": "postgresql",
        "host": params.host,
        "port": params.port,
        "database": params.database,
        "username": params.username,
        "password": params.password,
        "pooler_mode": "transaction",
        "queries": ["SELECT 1 AS one"],
        "session_id": session_id,
        "limit": 50,
        "page": 1,
    });
    let followup_resp = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        execute_query_batch(json!(2), &followup_params),
    )
    .await
    .expect("the follow-up SELECT hung past 30s — the connection was re-pinned in aborted state");
    assert!(
        followup_resp.get("error").is_none(),
        "follow-up batch should not top-level error; got: {followup_resp}"
    );
    let followup_results = followup_resp
        .get("result")
        .and_then(|r| r.get("results"))
        .and_then(|r| r.as_array())
        .expect("follow-up batch returns result.results");
    let followup_first = &followup_results[0];
    assert!(
        followup_first
            .get("error")
            .and_then(|e| e.as_str())
            .is_none(),
        "the follow-up SELECT must succeed (no 25P02 cascade — the Closes path \
         released the connection); got: {followup_first}"
    );

    // Release the session and teardown.
    let _ = release_session(json!(3), &json!({"session_id": session_id})).await;
    let _ = client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[]).await;
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #197: when `unix_socket_path` is set, the plugin must
/// dial the Unix socket (not TCP). This is the load-bearing test — it fails on
/// rc.14, which ignores `unix_socket_path` and dials `host`/`port` (TCP).
///
/// Sets `unix_socket_path` to the socket dir/file and `host`/`port` to a
/// bogus endpoint (`ignored.invalid:1`). If the plugin honors the socket,
/// `test_connection` succeeds despite the unreachable TCP endpoint. If it
/// dials TCP, it fails to connect to `ignored.invalid:1`.
///
/// The host strips `unix_socket_path` to `None` at every tunnel activation
/// site, so a present value here means "no tunnel is active, dial locally."
///
/// Run against a local PostgreSQL with a reachable socket. Expose the
/// container's socket or use a local install:
///   # Expose the demo container's socket:
///   podman run --rm -d --name pg-socket-test -e POSTGRES_PASSWORD=password \
///     -e POSTGRES_DB=testdb -v /tmp/pgsock:/var/run/postgresql \
///     docker.io/library/postgres:16
///   PG_PLUGIN_TEST_UNIX_SOCKET=/tmp/pgsock/.s.PGSQL.5432 \
///   POSTGRES_PLUGIN_BIN=target/release/postgresql-plugin \
///   cargo test --lib -- --include-ignored unix_socket_dials_socket_not_tcp
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs a local PostgreSQL socket (PG_PLUGIN_TEST_UNIX_SOCKET=/path/to/.s.PGSQL.5432 or socket dir)"]
async fn unix_socket_dials_socket_not_tcp() {
    let _guard = POOLS_TEST_LOCK.lock().await;

    let socket_path = std::env::var("PG_PLUGIN_TEST_UNIX_SOCKET")
        .expect("PG_PLUGIN_TEST_UNIX_SOCKET not set — point it at the socket file or dir");
    let user = std::env::var("PG_PLUGIN_TEST_USER").unwrap_or_else(|_| "postgres".to_string());
    let password =
        std::env::var("PG_PLUGIN_TEST_PASSWORD").unwrap_or_else(|_| "password".to_string());
    let database = std::env::var("PG_PLUGIN_TEST_DB").unwrap_or_else(|_| "testdb".to_string());

    // unix_socket_path set + bogus host:port. If the plugin honors the
    // socket, test_connection succeeds; if it dials TCP, it fails to reach
    // ignored.invalid:1 — the exact #197 reproduction.
    let params = ConnectionParams {
        driver: Some("postgresql".to_string()),
        host: Some("ignored.invalid".to_string()),
        port: Some(1),
        database: Some(database),
        username: Some(user),
        password: Some(password),
        ssl_mode: Some("disable".to_string()),
        ssl_ca: None,
        ssl_cert: None,
        ssl_key: None,
        connection_string: None,
        startup_script: None,
        unix_socket_path: Some(socket_path),
        pooler_mode: None,
        read_only: false,
    };

    test_connection(&params).await.expect(
        "test_connection must succeed via the Unix socket, not TCP — \
                 if this fails, the plugin is ignoring unix_socket_path (#197)",
    );

    // Clean up the pool entry the connection left behind.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

/// Regression guard for #192: a connection with `ssl_mode` unset (which the
/// builtin treats as `prefer`) must actually negotiate TLS — not connect in
/// plaintext — against an SSL-capable server. This is the load-bearing test
/// the #195 ensemble review flagged as missing: the unit tests prove the
/// `uses_tls` predicate and `build_tls_connector` branch selection, but only a
/// live connection proves the downstream behavior — that the `SSLRequest` is
/// sent and TLS is negotiated, not skipped.
///
/// Asserts via `pg_stat_ssl`: the `ssl` column is `t` for a TLS connection
/// and `f` for plaintext. Before the #192 fix, `uses_tls` was `needs_tls`
/// (false for unset), so the pool wired `NoTls` and the connection was
/// plaintext (`ssl = f`). After the fix, the pool wires a rustls connector and
/// the connection negotiates TLS (`ssl = t`).
///
/// Run against the SSL test container (postgres:16 with `ssl = on`, self-signed
/// cert, port 55432). Requires `PG_PLUGIN_TEST_SSL_HOST` to opt in (separate
/// from `PG_PLUGIN_TEST_HOST` so the plain :54320 container's tests still run
/// without it); if unset, the test is skipped, not failed.
#[tokio::test]
#[ignore = "needs a live SSL-capable PostgreSQL (PG_PLUGIN_TEST_SSL_HOST=127.0.0.1 ... podman 55432)"]
async fn prefer_unset_negotiates_tls_not_plaintext() {
    use crate::client;

    let _guard = POOLS_TEST_LOCK.lock().await;

    let host = std::env::var("PG_PLUGIN_TEST_SSL_HOST").expect(
        "PG_PLUGIN_TEST_SSL_HOST not set — set to the SSL test container's host to run this test",
    );
    let port: u16 = std::env::var("PG_PLUGIN_TEST_SSL_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(55432);
    let user = std::env::var("PG_PLUGIN_TEST_USER").unwrap_or_else(|_| "postgres".to_string());
    let password =
        std::env::var("PG_PLUGIN_TEST_PASSWORD").unwrap_or_else(|_| "password".to_string());
    let database = std::env::var("PG_PLUGIN_TEST_DB").unwrap_or_else(|_| "testdb".to_string());

    // ssl_mode unset — the #192 regression case (builtin treats unset as
    // `prefer`: attempt TLS, fall back to plaintext only if the server offers
    // none). Against an SSL-capable server this must negotiate TLS.
    let params = ConnectionParams {
        driver: Some("postgresql".to_string()),
        host: Some(host),
        port: Some(port),
        database: Some(database),
        username: Some(user),
        password: Some(password),
        ssl_mode: None,
        ssl_ca: None,
        ssl_cert: None,
        ssl_key: None,
        connection_string: None,
        startup_script: None,
        unix_socket_path: None,
        pooler_mode: None,
        read_only: false,
    };

    // Verify connectivity first — a failure here is a server/config issue,
    // not the regression.
    test_connection(&params)
        .await
        .expect("test_connection must succeed against the SSL test container");

    // Query pg_stat_ssl: `ssl = t` means TLS was negotiated. Before #192,
    // the NoTls connector made this `f` (plaintext).
    let rows = client::query_typed(
        &params,
        "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        &[],
    )
    .await
    .expect("pg_stat_ssl query must succeed");
    let ssl: bool = rows
        .first()
        .and_then(|r| r.try_get::<usize, bool>(0).ok())
        .expect("pg_stat_ssl must return one row with a boolean ssl column");
    assert!(
        ssl,
        "unset ssl_mode must negotiate TLS against an SSL-capable server (pg_stat_ssl.ssl = true); \
         if this is false, the #192 fix regressed — the pool is wiring NoTls instead of a TLS connector"
    );

    // Clean up the pool entry the connection left behind.
    let key = connection_key(&params);
    POOLS.lock().unwrap().remove(&key);
}

// --- import_database_sql: guards that must be exercised by CI -------------
//
// CI's TCP step runs this module with `--ignored`. These drive
// `import_on_client` and its helpers directly against a real backend, so
// removing a guard fails here even where CI has no PgBouncer.

fn import_live_params() -> ConnectionParams {
    live_params(&correct_password())
        .expect("PG_PLUGIN_TEST_HOST not set — set PG_PLUGIN_TEST_HOST=127.0.0.1 to run live tests")
}

/// Feed `sql` through the real splitter into `import_on_client` on `client`.
async fn run_import(
    client: &deadpool_postgres::Object,
    sql: &str,
    cancel_guard: &crate::cancel::CancelGuard,
) -> Result<usize, String> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    let mut splitter = crate::utils::sql_split::StatementSplitter::new(std::io::Cursor::new(
        sql.as_bytes().to_vec(),
    ));
    loop {
        let item = splitter.next_statement();
        let last = !matches!(item, Ok(Some(_)));
        tx.send(item).await.unwrap();
        if last {
            break;
        }
    }
    crate::handlers::database_import::import_on_client(client, "public", &mut rx, cancel_guard)
        .await
}

fn no_cancel() -> crate::cancel::CancelGuard {
    crate::cancel::CancelGuard::reserve(None)
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_runs_exactly_one_command_per_statement() {
    use crate::handlers::database_import::{describe_statement_failure, run_statement};
    let client = crate::client::oneshot_pool_client(&import_live_params())
        .await
        .unwrap();
    let t = format!("imp_onecmd_{}", uuid::Uuid::new_v4().simple());
    client
        .batch_execute(&format!("CREATE TABLE {t} (id int)"))
        .await
        .unwrap();
    client.batch_execute("BEGIN").await.unwrap();

    let text = format!("INSERT INTO {t} VALUES (1); COMMIT; INSERT INTO {t} VALUES (2)");
    let err = run_statement(&client, &text).await.unwrap_err();
    assert_eq!(err.code().map(|c| c.code()), Some("42601"), "{err}");

    let message = describe_statement_failure(7, 3, &err, &text);
    assert!(
        message.starts_with("Error at statement 7 (line 3):"),
        "{message}"
    );
    assert!(message.contains("could not be split"), "{message}");

    // Had any part of the text run, the embedded COMMIT would have made the
    // first INSERT durable and this ROLLBACK could not remove it.
    client.batch_execute("ROLLBACK").await.unwrap();
    let count: i64 = client
        .query_one(&format!("SELECT count(*) FROM {t}"), &[])
        .await
        .unwrap()
        .get(0);
    let _ = client.batch_execute(&format!("DROP TABLE {t}")).await;
    assert_eq!(count, 0, "part of the multi-command text ran");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_resets_session_state_before_commit_on_the_same_connection() {
    let params = import_live_params();
    let role = format!("imp_cl_role_{}", uuid::Uuid::new_v4().simple());
    crate::client::execute_typed(&params, &format!("CREATE ROLE \"{role}\" NOLOGIN"), &[])
        .await
        .unwrap();

    let client = crate::client::oneshot_pool_client(&params).await.unwrap();
    let result = run_import(
        &client,
        &format!(
            "SELECT pg_catalog.set_config('application_name', 'leaked', false);\n\
             SET work_mem = '77MB';\nSET ROLE \"{role}\";\nSET check_function_bodies = off;\n"
        ),
        &no_cancel(),
    )
    .await;
    let row = client
        .query_one(
            "SELECT current_setting('application_name'), current_setting('work_mem'), \
             current_user::text, current_setting('check_function_bodies')",
            &[],
        )
        .await;
    drop(client);
    crate::client::execute_typed(&params, &format!("DROP ROLE \"{role}\""), &[])
        .await
        .unwrap();

    assert_eq!(result, Ok(4));
    let row = row.unwrap();
    let (app, work_mem, user, bodies): (String, String, String, String) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    assert_ne!(app, "leaked", "set_config(..., false) survived the import");
    assert_ne!(work_mem, "77MB", "SET survived the import");
    assert_ne!(user, role, "SET ROLE survived the import");
    assert_eq!(bodies, "on", "SET survived the import");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_counts_only_executed_statements_and_numbers_errors_by_file_position() {
    let client = crate::client::oneshot_pool_client(&import_live_params())
        .await
        .unwrap();
    assert_eq!(
        run_import(&client, "BEGIN;\nSELECT 1;\nCOMMIT;\n", &no_cancel()).await,
        Ok(1)
    );
    let err = run_import(
        &client,
        "BEGIN;\nSELECT 1;\nCOMMIT;\nSELECT * FROM imp_cl_missing;\n",
        &no_cancel(),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("Error at statement 4 (line 4):"), "{err}");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_notices_a_cancel_that_landed_while_the_backend_was_idle() {
    let client = crate::client::oneshot_pool_client(&import_live_params())
        .await
        .unwrap();

    // Cancelled before the first statement is read.
    let guard = crate::cancel::CancelGuard::reserve(Some(7_000_001));
    crate::cancel::cancel(7_000_001).await;
    let err = run_import(&client, "SELECT 1;\nSELECT 2;\n", &guard)
        .await
        .unwrap_err();
    assert!(err.contains("cancelled before statement 1"), "{err}");

    // Cancelled with every statement already run: only the check before
    // COMMIT can see it.
    let guard = crate::cancel::CancelGuard::reserve(Some(7_000_002));
    crate::cancel::cancel(7_000_002).await;
    let err = run_import(&client, "", &guard).await.unwrap_err();
    assert!(err.contains("cancelled before COMMIT"), "{err}");
    assert!(err.contains("nothing was imported"), "{err}");

    // The connection is clean afterwards: the transaction was rolled back.
    let in_txn: bool = client
        .query_one("SELECT pg_current_xact_id_if_assigned() IS NOT NULL", &[])
        .await
        .unwrap()
        .get(0);
    assert!(!in_txn);
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_runs_deferred_checks_under_the_files_own_session_state() {
    let params = import_live_params();
    let client = crate::client::oneshot_pool_client(&params).await.unwrap();
    let s = uuid::Uuid::new_v4().simple().to_string();
    let (t, log, f) = (
        format!("imp_dt_{s}"),
        format!("imp_dtlog_{s}"),
        format!("imp_dtf_{s}"),
    );
    let sql = format!(
        "CREATE TABLE {t} (id int);\nCREATE TABLE {log} (v text);\n\
         CREATE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         INSERT INTO {log} VALUES (current_setting('application_name')); RETURN NULL; END $$;\n\
         CREATE CONSTRAINT TRIGGER trg AFTER INSERT ON {t} DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION {f}();\n\
         SELECT pg_catalog.set_config('application_name', 'file_state', false);\n\
         INSERT INTO {t} VALUES (1);\n"
    );
    let result = run_import(&client, &sql, &no_cancel()).await;
    let seen = client
        .query_one(&format!("SELECT v FROM {log}"), &[])
        .await
        .map(|r| r.get::<_, String>(0));
    for cleanup in [
        format!("DROP TABLE IF EXISTS {t}, {log} CASCADE"),
        format!("DROP FUNCTION IF EXISTS {f}()"),
    ] {
        let _ = client.batch_execute(&cleanup).await;
    }
    assert_eq!(result, Ok(6));
    assert_eq!(
        seen.unwrap(),
        "file_state",
        "the deferred trigger ran after the session reset and lost the file's state"
    );
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_accepts_a_set_transaction_as_the_files_first_statement() {
    let client = crate::client::oneshot_pool_client(&import_live_params())
        .await
        .unwrap();
    let s = uuid::Uuid::new_v4().simple().to_string();
    let t = format!("imp_iso_{s}");
    let result = run_import(
        &client,
        &format!(
            "BEGIN;\nSET TRANSACTION ISOLATION LEVEL SERIALIZABLE;\n\
             CREATE TABLE {t} (lvl text);\n\
             INSERT INTO {t} VALUES (current_setting('transaction_isolation'));\nCOMMIT;\n"
        ),
        &no_cancel(),
    )
    .await;
    let level = client
        .query_one(&format!("SELECT lvl FROM {t}"), &[])
        .await
        .map(|r| r.get::<_, String>(0));
    let _ = client
        .batch_execute(&format!("DROP TABLE IF EXISTS {t}"))
        .await;
    assert_eq!(result, Ok(3));
    assert_eq!(level.unwrap(), "serializable");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn import_failure_messages_tell_a_server_rejection_from_an_unknown_outcome() {
    use crate::handlers::database_import::describe_commit_failure;
    let client = crate::client::oneshot_pool_client(&import_live_params())
        .await
        .unwrap();
    let server_error = client.batch_execute("SELECT 1/0").await.unwrap_err();
    assert!(server_error.as_db_error().is_some());
    let message = describe_commit_failure(12, &server_error);
    assert!(
        message.starts_with("COMMIT failed, nothing was imported"),
        "{message}"
    );
    assert!(
        message.contains("12 statements") && message.contains("division by zero"),
        "{message}"
    );

    // A connection that dies mid-COMMIT carries no server verdict.
    let victim = crate::client::oneshot_pool_client(&import_live_params())
        .await
        .unwrap();
    let pid: i32 = victim
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    client
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .await
        .unwrap();
    let mut transport_error = None;
    for _ in 0..50 {
        match victim.batch_execute("SELECT 1").await {
            Err(e) if e.as_db_error().is_none() => {
                transport_error = Some(e);
                break;
            }
            Err(_) | Ok(()) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
    let message = describe_commit_failure(3, &transport_error.expect("a transport error"));
    assert!(message.contains("outcome is unknown"), "{message}");
    assert!(!message.contains("nothing was imported"), "{message}");
}

// --- read-only mode (#202) -------------------------------------------------
//
// These run in CI's `--ignored` TCP step. Each drives `execute_read_only_query`
// and the pool against a real backend: a write must fail in the database, and
// a protected call must never leave its protection on a pooled connection.

/// `read_only` is the connection's saved policy. A protected call on a
/// connection with the policy OFF (what the host sends for MCP reads) shares
/// the writable pool, so the per-call transaction is the only protection there.
fn ro_request(params: &ConnectionParams, query: &str, read_only: bool) -> serde_json::Value {
    serde_json::json!({
        "params": {
            "host": params.host, "port": params.port, "database": params.database,
            "username": params.username, "password": params.password, "read_only": read_only,
        },
        "query": query,
    })
}

/// A protected call on a connection whose Read-only mode is off.
async fn run_ro(params: &ConnectionParams, query: &str) -> Result<serde_json::Value, String> {
    run_ro_with(params, query, false).await
}

async fn run_ro_with(
    params: &ConnectionParams,
    query: &str,
    read_only: bool,
) -> Result<serde_json::Value, String> {
    let response = crate::handlers::read_only::execute_read_only_query(
        serde_json::json!(1),
        &ro_request(params, query, read_only),
    )
    .await;
    match response.get("error") {
        Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
        None => Ok(response["result"].clone()),
    }
}

async fn run_ro_with_id(
    params: &ConnectionParams,
    query: &str,
    request_id: u64,
) -> Result<serde_json::Value, String> {
    let response = crate::handlers::read_only::execute_read_only_query(
        serde_json::json!(request_id),
        &ro_request(params, query, false),
    )
    .await;
    match response.get("error") {
        Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
        None => Ok(response["result"].clone()),
    }
}

/// A writable pool connection for the same target, for checking side effects.
async fn writable(params: &ConnectionParams) -> deadpool_postgres::Object {
    crate::client::get_pool_client(params).await.unwrap()
}

/// A pool of one connection for the shared import target, so that every call
/// borrows the same backend. Holds the process-wide pool-size lock, and on drop
/// (also when a test panics) evicts the pools it built and restores the size,
/// so a failure here cannot leave `poolMaxSize = 1` or a one-connection pool
/// behind for the tests that follow.
struct SmallPool {
    _size_lock: tokio::sync::MutexGuard<'static, ()>,
}

impl SmallPool {
    /// Every cached pool is dropped on the way in and out, not only the ones for
    /// the default test parameters: a test that connects with other parameters
    /// (a pooler port, TLS) must not inherit a pool built at the wrong size.
    async fn new() -> Self {
        let size_lock = crate::settings::test_support::POOL_MAX_SIZE_TEST_LOCK
            .lock()
            .await;
        crate::settings::set_pool_max_size(&serde_json::json!({"poolMaxSize": 1}));
        POOLS.lock().unwrap().clear();
        Self {
            _size_lock: size_lock,
        }
    }
}

impl Drop for SmallPool {
    fn drop(&mut self) {
        if let Ok(mut pools) = POOLS.lock() {
            pools.clear();
        }
        crate::settings::set_pool_max_size(&serde_json::Value::Null);
    }
}

async fn backend_pid(c: &deadpool_postgres::Object) -> i32 {
    c.query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
}

/// A second session that `LISTEN`s on a channel and records what arrives.
/// `NOTIFY` is allowed in a read-only transaction but is only delivered when
/// the transaction commits, so a notification reaching this session proves a
/// protected call committed instead of rolling back, even on a connection that
/// is closed right afterwards.
struct Listener {
    channel: String,
    received: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    client: tokio_postgres::Client,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    async fn start() -> Self {
        let params = import_live_params();
        let (client, mut connection) = tokio_postgres::Config::new()
            .host(params.host.as_deref().unwrap())
            .port(params.port.unwrap())
            .user(params.username.as_deref().unwrap())
            .password(params.password.as_deref().unwrap())
            .dbname(params.database.as_deref().unwrap())
            .connect(tokio_postgres::NoTls)
            .await
            .unwrap();
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = received.clone();
        let task = tokio::spawn(async move {
            while let Some(Ok(message)) =
                std::future::poll_fn(|cx| connection.poll_message(cx)).await
            {
                if let tokio_postgres::AsyncMessage::Notification(n) = message {
                    sink.lock().unwrap().push(n.payload().to_string());
                }
            }
        });
        let channel = format!("ro_chan_{}", uuid::Uuid::new_v4().simple());
        client
            .batch_execute(&format!("LISTEN {channel}"))
            .await
            .unwrap();
        Self {
            channel,
            received,
            client,
            task,
        }
    }

    fn notify_sql(&self, payload: &str) -> String {
        format!("SELECT pg_notify('{}', '{payload}')", self.channel)
    }

    /// Everything delivered so far, after giving the server time to deliver it.
    async fn delivered(&self) -> Vec<String> {
        self.client.simple_query("SELECT 1").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        self.client.simple_query("SELECT 1").await.unwrap();
        self.received.lock().unwrap().clone()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct RoFixture {
    table: String,
    func: String,
    params: ConnectionParams,
}

/// Runs `sql` on a connection of its own when dropped, so a test that fails
/// before its own cleanup still removes what it created. A destructor cannot
/// `.await`, so the work runs on a thread with a runtime of its own.
struct CleanupOnDrop {
    params: ConnectionParams,
    sql: String,
}

impl Drop for CleanupOnDrop {
    fn drop(&mut self) {
        let (params, sql) = (self.params.clone(), self.sql.clone());
        let _ = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut writable = params;
                writable.read_only = false;
                if let Ok(c) = crate::client::oneshot_pool_client(&writable).await {
                    let _ = c.batch_execute(&sql).await;
                }
            });
        })
        .join();
    }
}

impl Drop for RoFixture {
    /// Removes the fixture's objects even when a test panics before its own
    /// `cleanup`.
    fn drop(&mut self) {
        drop(CleanupOnDrop {
            params: self.params.clone(),
            sql: self.cleanup_sql(),
        });
    }
}

impl RoFixture {
    async fn new(label: &str) -> Self {
        let params = import_live_params();
        let s = uuid::Uuid::new_v4().simple().to_string();
        let f = Self {
            table: format!("ro_{label}_{s}"),
            func: format!("ro_{label}_f_{s}"),
            params,
        };
        let c = writable(&f.params).await;
        c.batch_execute(&format!(
            "CREATE TABLE {t} (id int); INSERT INTO {t} VALUES (1), (2), (3);
             CREATE FUNCTION {f}() RETURNS int LANGUAGE plpgsql AS $$ BEGIN
               INSERT INTO {t} VALUES (99); RETURN 1; END $$;",
            t = f.table,
            f = f.func
        ))
        .await
        .unwrap();
        f
    }

    async fn count(&self) -> i64 {
        writable(&self.params)
            .await
            .query_one(&format!("SELECT count(*) FROM {}", self.table), &[])
            .await
            .unwrap()
            .get(0)
    }

    fn cleanup_sql(&self) -> String {
        format!(
            "DROP FUNCTION IF EXISTS {f}(); DROP FUNCTION IF EXISTS {f}_flip();
             DROP PROCEDURE IF EXISTS {f}_flip_p();
             DROP TABLE IF EXISTS {t}_new, {t}_copy, {t} CASCADE",
            f = self.func,
            t = self.table
        )
    }

    /// Kept for the tests that call it at the end; `Drop` does the same work
    /// when they do not get that far.
    async fn cleanup(&self) {
        let c = writable(&self.params).await;
        let _ = c.batch_execute(&self.cleanup_sql()).await;
    }
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_only_query_refuses_every_kind_of_write_and_changes_nothing() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("writes").await;
    let t = &f.table;
    let cases = [
        format!("INSERT INTO {t} VALUES (4)"),
        format!("UPDATE {t} SET id = id + 1"),
        format!("DELETE FROM {t}"),
        format!("TRUNCATE {t}"),
        format!("CREATE TABLE {t}_new (a int)"),
        format!("ALTER TABLE {t} ADD COLUMN b int"),
        format!("DROP TABLE {t}"),
        format!("SELECT {}()", f.func),
        format!("WITH w AS (INSERT INTO {t} VALUES (5) RETURNING id) SELECT * FROM w"),
        format!("SELECT * INTO {t}_copy FROM {t}"),
        "SELECT nextval('pg_class_oid_index')".to_string(),
    ];
    for sql in &cases {
        let err = run_ro(&f.params, sql).await.expect_err(sql);
        assert!(
            err.contains("read-only transaction")
                || err.contains("does not exist")
                || err.contains("is not a sequence"),
            "{sql}: unexpected error: {err}"
        );
    }
    assert_eq!(f.count().await, 3, "a protected call changed the data");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_only_query_runs_reads_and_honors_paging() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("reads").await;
    let mut req = ro_request(
        &f.params,
        &format!("SELECT id FROM {} ORDER BY id", f.table),
        false,
    );
    req["limit"] = serde_json::json!(2);
    req["page"] = serde_json::json!(2);
    let response =
        crate::handlers::read_only::execute_read_only_query(serde_json::json!(7), &req).await;
    let result = &response["result"];
    assert_eq!(result["rows"], serde_json::json!([[3]]), "{response}");
    assert_eq!(result["columns"], serde_json::json!(["id"]));
    assert_eq!(result["pagination"]["page"], 2);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_never_leaves_protection_on_a_pooled_connection() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    // A pool of one forces every call, protected or not, onto the same backend.
    let _small = SmallPool::new().await;
    let f = RoFixture::new("leak").await;
    let before = backend_pid(&writable(&f.params).await).await;

    // Protected success, protected failure, then a writable call on the pool.
    run_ro(&f.params, "SELECT 1").await.unwrap();
    run_ro(&f.params, &format!("INSERT INTO {} VALUES (7)", f.table))
        .await
        .unwrap_err();
    run_ro(&f.params, "SELECT 1/0").await.unwrap_err();
    // End on a success: a failing call is rolled back by the query path itself,
    // which would hide a success path that forgot to end its transaction.
    run_ro(&f.params, "SELECT 1").await.unwrap();

    let c = writable(&f.params).await;
    let pid = backend_pid(&c).await;
    c.batch_execute(&format!("INSERT INTO {} VALUES (8)", f.table))
        .await
        .expect("the next writable call on the same pool must be able to write");
    let ro: String = c
        .query_one("SELECT current_setting('transaction_read_only')", &[])
        .await
        .unwrap()
        .get(0);
    drop(c);
    assert_eq!(pid, before, "the test must have reused the same backend");
    assert_eq!(ro, "off");
    assert_eq!(f.count().await, 4);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_cancelled_protected_call_does_not_hand_its_transaction_to_the_next_caller() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let _small = SmallPool::new().await;
    let f = RoFixture::new("cancel").await;

    // Drop the call while the statement is still running, as a host timeout does.
    let slow = run_ro(&f.params, "SELECT pg_sleep(30)");
    let outcome = tokio::time::timeout(std::time::Duration::from_millis(500), slow).await;
    assert!(outcome.is_err(), "the sleep must still be running");

    // The next caller gets a clean, writable, idle connection (the abandoned
    // backend was closed, not returned mid-transaction).
    let c = tokio::time::timeout(std::time::Duration::from_secs(10), writable(&params))
        .await
        .expect("the pool must not be stuck behind the abandoned call");
    let state: (String, String) = {
        let row = c
            .query_one(
                "SELECT current_setting('transaction_read_only'), \
                 (SELECT state FROM pg_stat_activity WHERE pid = pg_backend_pid())",
                &[],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1))
    };
    c.batch_execute(&format!("INSERT INTO {} VALUES (9)", f.table))
        .await
        .expect("the next writable call must be able to write");
    drop(c);
    assert_eq!(state.0, "off");
    assert_eq!(state.1, "active");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_is_rolled_back_so_its_session_settings_do_not_persist() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let _small = SmallPool::new().await;
    let before = backend_pid(&writable(&params).await).await;

    // A plain `SET` made inside a transaction survives COMMIT but not ROLLBACK.
    run_ro(&params, "SET ro_leak.marker = 'leaked'")
        .await
        .unwrap();

    let c = writable(&params).await;
    let row = c
        .query_one(
            "SELECT pg_backend_pid(), current_setting('ro_leak.marker', true)",
            &[],
        )
        .await
        .unwrap();
    let (pid, marker): (i32, Option<String>) = (row.get(0), row.get(1));
    drop(c);
    assert_eq!(pid, before, "the test must have reused the same backend");
    assert!(
        marker.as_deref().unwrap_or("").is_empty(),
        "a protected call must end with ROLLBACK, not COMMIT: {marker:?}"
    );
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn protection_is_confirmed_by_reading_the_transaction_state_back() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let c = writable(&params).await;

    let err = crate::handlers::read_only::begin_protected_with(&c, "BEGIN")
        .await
        .expect_err("a transaction that is not read-only must be rejected");
    assert!(err.contains("could not be enabled"), "{err}");
    c.batch_execute("ROLLBACK").await.unwrap();

    crate::handlers::read_only::begin_protected(&c)
        .await
        .expect("BEGIN READ ONLY is confirmed");
    c.batch_execute("ROLLBACK").await.unwrap();
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn an_abandoned_protected_call_stops_its_statement_on_the_server() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let marker = format!("ro_abandoned_{}", uuid::Uuid::new_v4().simple());

    let sql = format!("SELECT pg_sleep(60), '{marker}'");
    let slow = run_ro(&params, &sql);
    let outcome = tokio::time::timeout(std::time::Duration::from_millis(500), slow).await;
    assert!(outcome.is_err(), "the sleep must still be running");

    // Closing the socket alone does not stop a running statement; the plugin
    // must ask the server to cancel it.
    let probe = writable(&params).await;
    let sql = format!(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE query LIKE '%{marker}%' AND pid <> pg_backend_pid() AND state = 'active'"
    );
    let mut running = 1_i64;
    for _ in 0..50 {
        running = probe.query_one(&sql, &[]).await.unwrap().get(0);
        if running == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(running, 0, "the abandoned statement is still running");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_whose_rollback_fails_discards_the_connection() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let _small = SmallPool::new().await;
    let before = backend_pid(&writable(&params).await).await;

    // An ending statement that fails leaves the read-only transaction open.
    let req =
        crate::handlers::read_only::parse_request(&ro_request(&params, "SELECT 1", false)).unwrap();
    crate::handlers::read_only::exec_on_shared_pool_with(
        &req,
        &serde_json::json!(1),
        crate::handlers::read_only::BEGIN_READ_ONLY,
        "SELECT 1/0",
    )
    .await
    .unwrap();

    let c = writable(&params).await;
    let row = c
        .query_one(
            "SELECT pg_backend_pid(), current_setting('transaction_read_only')",
            &[],
        )
        .await
        .unwrap();
    let (pid, ro): (i32, String) = (row.get(0), row.get(1));
    drop(c);
    assert_ne!(pid, before, "the connection was returned mid-transaction");
    assert_eq!(ro, "off");
}

/// The `\r` that ends a `--` comment in PostgreSQL's lexer once hid a COMMIT
/// from the transaction-control check (the plugin read the rest of the line as
/// comment). Each statement must be refused before it reaches the server.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn transaction_control_hidden_behind_a_carriage_return_comment_is_refused() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("cr").await;
    for sql in [
        "-- x\rCOMMIT\nWORK",
        "-- x\rEND",
        "--\rROLLBACK",
        "-- x\rPREPARE\nTRANSACTION 'x'",
        "/* a */-- x\rCOMMIT",
    ] {
        let err = run_ro(&f.params, sql).await.expect_err(sql);
        assert!(
            err.contains("Transaction control is not allowed"),
            "{sql:?}: {err}"
        );
    }
    // The same text with `\n` is an ordinary read, so the refusal is about the
    // keyword and not about the comment.
    run_ro(&f.params, "-- x\r\nSELECT 1").await.unwrap();
    assert_eq!(f.count().await, 3);
    f.cleanup().await;
}

/// `PREPARE` survives `ROLLBACK`, so a protected call used to leave a prepared
/// statement on a pooled connection for the next caller (a name clash, or a
/// statement the next caller never made).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_cannot_leave_a_prepared_statement_for_the_next_caller() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let params = import_live_params();
    let name = format!("ro_prep_{}", uuid::Uuid::new_v4().simple());

    for sql in [
        format!("PREPARE {name} AS SELECT 1"),
        format!("DEALLOCATE {name}"),
        "DEALLOCATE ALL".to_string(),
    ] {
        let err = run_ro(&params, &sql).await.expect_err(&sql);
        assert!(err.contains("not allowed"), "{sql}: {err}");
    }

    // Dynamic SQL gets past a keyword check, so the connection is inspected
    // after the call and closed when it kept the statement.
    let before = backend_pid(&writable(&params).await).await;
    run_ro(
        &params,
        &format!("DO $$ BEGIN EXECUTE 'PREPARE {name} AS SELECT 1'; END $$"),
    )
    .await
    .unwrap();
    let c = writable(&params).await;
    let row = c
        .query_one(
            "SELECT pg_backend_pid(), \
             (SELECT count(*) FROM pg_prepared_statements WHERE name = $1)",
            &[&name],
        )
        .await
        .unwrap();
    let (pid, left): (i32, i64) = (row.get(0), row.get(1));
    assert_eq!(left, 0, "the next caller inherited the prepared statement");
    assert_ne!(pid, before, "the dirty connection must have been closed");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_cannot_leave_a_session_advisory_lock_for_the_next_caller() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let params = import_live_params();
    let key = 7_202_001_i64;

    let before = backend_pid(&writable(&params).await).await;
    run_ro(&params, &format!("SELECT pg_advisory_lock({key})"))
        .await
        .unwrap();
    let c = writable(&params).await;
    let row = c
        .query_one(
            "SELECT pg_backend_pid(), (SELECT count(*) FROM pg_locks \
             WHERE locktype = 'advisory' AND pid = pg_backend_pid())",
            &[],
        )
        .await
        .unwrap();
    let (pid, held): (i32, i64) = (row.get(0), row.get(1));
    assert_eq!(held, 0, "the next caller inherited the advisory lock");
    assert_ne!(pid, before, "the dirty connection must have been closed");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_clean_protected_call_keeps_its_connection_in_the_pool() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let params = import_live_params();
    let before = backend_pid(&writable(&params).await).await;
    for _ in 0..3 {
        run_ro(&params, "SELECT 1").await.unwrap();
        run_ro(&params, "SELECT 1/0").await.unwrap_err();
    }
    assert_eq!(
        backend_pid(&writable(&params).await).await,
        before,
        "a clean call must not cost a reconnect"
    );
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn commands_that_act_outside_the_transaction_are_refused_before_they_run() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("outside").await;
    let file = format!("/tmp/{}.copy", f.table);
    for sql in [
        format!("COPY (SELECT 1) TO '{file}'"),
        "COPY (SELECT 1) TO PROGRAM 'true'".to_string(),
        format!("ANALYZE {}", f.table),
        "CHECKPOINT".to_string(),
        "LOAD 'auto_explain'".to_string(),
    ] {
        let err = run_ro(&f.params, &sql).await.expect_err(&sql);
        assert!(err.contains("not allowed"), "{sql}: {err}");
    }
    let c = writable(&f.params).await;
    let exists: bool = c
        .query_one("SELECT pg_stat_file($1, true) IS NOT NULL", &[&file])
        .await
        .unwrap()
        .get(0);
    assert!(!exists, "COPY ... TO wrote a server-side file");
    f.cleanup().await;
}

/// Page and limit are clamped to `u32::MAX`; both used to overflow the
/// pagination arithmetic and kill the worker without a reply.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn the_largest_limit_and_page_return_a_result_instead_of_overflowing() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("huge").await;
    let query = format!("SELECT id FROM {} ORDER BY id", f.table);
    for (limit, page, expected) in [
        (
            10_000_000_000_u64,
            1_u64,
            serde_json::json!([[1], [2], [3]]),
        ),
        (u64::from(u32::MAX), 1, serde_json::json!([[1], [2], [3]])),
        (2, 3_000_000_000, serde_json::json!([])),
        (100_000, 100_000, serde_json::json!([])),
        (
            u64::from(u32::MAX),
            u64::from(u32::MAX),
            serde_json::json!([]),
        ),
    ] {
        let mut req = ro_request(&f.params, &query, false);
        req["limit"] = serde_json::json!(limit);
        req["page"] = serde_json::json!(page);
        let response =
            crate::handlers::read_only::execute_read_only_query(serde_json::json!(3), &req).await;
        assert!(
            response.get("error").is_none(),
            "{limit}/{page}: {response}"
        );
        assert_eq!(response["result"]["rows"], expected, "{limit}/{page}");
    }
    f.cleanup().await;
}

/// A protected call that names a schema runs with it on the search path, for
/// that transaction only.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_applies_the_schema_for_its_own_transaction_only() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let params = import_live_params();
    let mut req = ro_request(&params, "SELECT (current_schemas(false))[1]", false);
    req["schema"] = serde_json::json!("pg_catalog");
    let first =
        crate::handlers::read_only::execute_read_only_query(serde_json::json!(4), &req).await;
    assert_eq!(
        first["result"]["rows"],
        serde_json::json!([["pg_catalog"]]),
        "{first}"
    );

    let after = run_ro(&params, "SELECT (current_schemas(false))[1]")
        .await
        .unwrap();
    assert_ne!(
        after["rows"],
        serde_json::json!([["pg_catalog"]]),
        "the schema leaked past its transaction"
    );
}

/// A failing protected statement reports the database's error, not a notice
/// about a transaction the user never opened.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_failing_protected_statement_does_not_claim_a_user_transaction_was_rolled_back() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let err = run_ro(&params, "SELECT 1/0").await.unwrap_err();
    assert!(err.contains("division by zero"), "{err}");
    assert!(!err.contains("rolled back"), "{err}");
}

/// Issue #204: a query ending in a `--` comment used to get its paging clause
/// appended inside the comment, so every page returned the same first rows and
/// `has_more` never turned false. Driven through `execute_query` as the host's
/// export loop does: follow `has_more` and collect every row.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn pages_of_a_query_with_a_trailing_comment_walk_the_whole_result() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    for query in [
        "SELECT g AS id FROM generate_series(1,25) g ORDER BY g -- export",
        "SELECT g AS id FROM generate_series(1,25) g ORDER BY g\n-- export",
        "SELECT g AS id FROM generate_series(1,25) g ORDER BY g /* export */",
        "SELECT g AS id FROM generate_series(1,25) g ORDER BY g LIMIT 20 -- cap",
        "SELECT g AS id FROM generate_series(1,25) g ORDER BY g -- sorted \nLIMIT 20",
        "SELECT g AS id FROM generate_series(1,25) g ORDER BY g LIMIT +20",
    ] {
        let mut ids = Vec::new();
        for page in 1..=10_u64 {
            let response = crate::handlers::query::execute_query(
                serde_json::json!(1),
                &serde_json::json!({
                    "host": params.host, "port": params.port, "database": params.database,
                    "username": params.username, "password": params.password,
                    "query": query, "limit": 10, "page": page,
                }),
            )
            .await;
            assert!(response.get("error").is_none(), "{query}: {response}");
            let result = &response["result"];
            ids.extend(
                result["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r[0].as_i64().unwrap()),
            );
            if !result["pagination"]["has_more"].as_bool().unwrap() {
                break;
            }
        }
        let expected: Vec<i64> = (1
            ..=if query.contains("LIMIT 20") || query.contains("LIMIT +20") {
                20
            } else {
                25
            })
            .collect();
        assert_eq!(ids, expected, "{query}");
    }
}

/// PostgreSQL discards a cancel that reaches an idle backend, and a protected
/// call has idle gaps (waiting for a connection, between its own BEGIN and the
/// query). A cancel that lands in one has to stop the call before the query
/// runs. The cancel here arrives while the call waits for the pool's only
/// connection, which is the one place it is deterministic.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_cancel_that_arrives_before_the_query_stops_the_call() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let params = import_live_params();
    let request_id = 8_202_001_u64;

    let held = writable(&params).await;
    let call = run_ro_with_id(&params, "SELECT pg_sleep(20)", request_id);
    let cancel_then_free = async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        crate::cancel::cancel(request_id).await;
        drop(held);
    };
    let started = std::time::Instant::now();
    let (outcome, ()) = tokio::join!(call, cancel_then_free);
    let err = outcome.expect_err("a cancelled call must not run its query");
    assert!(err.contains("canceling statement"), "{err}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the query ran to completion after the cancel"
    );
}

/// A transaction that is not read-only must stop the call before its query.
/// After a clean protected call its connection is back in the pool, so a
/// `cancel` for that request id must find nothing registered: it would
/// otherwise cancel whatever statement the next borrower is running on it.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_late_cancel_cannot_reach_the_next_borrower_of_a_released_connection() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let params = import_live_params();
    let request_id = 8_202_002_u64;

    run_ro_with_id(&params, "SELECT 1", request_id)
        .await
        .unwrap();

    let c = writable(&params).await;
    let long = c.batch_execute("SELECT pg_sleep(1.5)");
    let late_cancel = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        crate::cancel::cancel(request_id).await;
    };
    let (outcome, ()) = tokio::join!(long, late_cancel);
    outcome.expect("a cancel for a finished call cancelled the next borrower's statement");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_call_whose_transaction_is_not_read_only_never_runs_its_query() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("noprot").await;
    let req = crate::handlers::read_only::parse_request(&ro_request(
        &f.params,
        &format!("INSERT INTO {} VALUES (50)", f.table),
        false,
    ))
    .unwrap();
    let err = crate::handlers::read_only::exec_on_shared_pool_with(
        &req,
        &serde_json::json!(1),
        "BEGIN",
        "ROLLBACK",
    )
    .await
    .expect_err("a writable transaction must be refused");
    assert!(err.contains("could not be enabled"), "{err}");
    assert_eq!(f.count().await, 3, "the query ran without protection");
    f.cleanup().await;
}

/// `pooler_mode = "transaction"` alone selects the pooler code path, so it can
/// be exercised against a direct server in CI. Its protection is the call's own
/// `BEGIN READ ONLY` on a one-shot connection.
fn pooler_request(params: &ConnectionParams, query: &str) -> serde_json::Value {
    let mut req = ro_request(params, query, false);
    req["params"]["pooler_mode"] = serde_json::json!("transaction");
    req
}

async fn run_pooler(params: &ConnectionParams, query: &str) -> Result<serde_json::Value, String> {
    let response = crate::handlers::read_only::execute_read_only_query(
        serde_json::json!(1),
        &pooler_request(params, query),
    )
    .await;
    match response.get("error") {
        Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
        None => Ok(response["result"].clone()),
    }
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn the_transaction_pooler_path_refuses_writes_reads_and_pages() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("poolpath").await;
    let t = &f.table;
    for sql in [
        format!("WITH w AS (INSERT INTO {t} VALUES (5) RETURNING id) SELECT * FROM w"),
        format!("SELECT {}()", f.func),
        format!("DELETE FROM {t} RETURNING id"),
        format!("UPDATE {t} SET id = id + 1 RETURNING id"),
    ] {
        let err = run_pooler(&f.params, &sql).await.expect_err(&sql);
        assert!(err.contains("read-only transaction"), "{sql}: {err}");
        assert!(!err.contains("rolled back"), "{sql}: {err}");
    }
    assert_eq!(f.count().await, 3, "the pooler path let a write through");

    let mut req = pooler_request(&f.params, &format!("SELECT id FROM {t} ORDER BY id"));
    req["limit"] = serde_json::json!(2);
    req["page"] = serde_json::json!(2);
    let paged =
        crate::handlers::read_only::execute_read_only_query(serde_json::json!(2), &req).await;
    assert_eq!(paged["result"]["rows"], serde_json::json!([[3]]), "{paged}");

    let mut req = pooler_request(&f.params, "SELECT (current_schemas(false))[1]");
    req["schema"] = serde_json::json!("pg_catalog");
    let scoped =
        crate::handlers::read_only::execute_read_only_query(serde_json::json!(3), &req).await;
    assert_eq!(
        scoped["result"]["rows"],
        serde_json::json!([["pg_catalog"]]),
        "{scoped}"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn the_transaction_pooler_path_failure_message_is_the_databases_alone() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let err = run_pooler(&params, "SELECT 1/0").await.unwrap_err();
    assert!(err.contains("division by zero"), "{err}");
    assert!(!err.contains("rolled back"), "{err}");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_never_commits_on_either_path() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let listener = Listener::start().await;

    // Control: a plain autocommitted NOTIFY is delivered, so the listener works.
    writable(&params)
        .await
        .batch_execute(&listener.notify_sql("control"))
        .await
        .unwrap();
    assert_eq!(listener.delivered().await, vec!["control"]);

    run_ro(&params, &listener.notify_sql("shared-pool"))
        .await
        .unwrap();
    run_pooler(&params, &listener.notify_sql("pooler-path"))
        .await
        .unwrap();
    assert_eq!(
        listener.delivered().await,
        vec!["control"],
        "a protected call committed: its NOTIFY was delivered"
    );
}

/// A saved read-only connection sends `read_only = true` with every protected
/// call; that call uses the read-only pool and must behave the same, including
/// returning its clean connection to that pool.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_protected_call_on_a_read_only_connection_reads_refuses_writes_and_reuses_its_pool() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let f = RoFixture::new("ropool").await;
    let query = format!("SELECT id FROM {} ORDER BY id", f.table);
    let rows = run_ro_with(&f.params, &query, true).await.unwrap();
    assert_eq!(rows["rows"], serde_json::json!([[1], [2], [3]]));
    for sql in [
        format!("INSERT INTO {} VALUES (4)", f.table),
        format!("SELECT {}()", f.func),
    ] {
        let err = run_ro_with(&f.params, &sql, true).await.expect_err(&sql);
        assert!(err.contains("read-only transaction"), "{sql}: {err}");
    }
    let mut ro = f.params.clone();
    ro.read_only = true;
    let first = backend_pid(&crate::client::get_pool_client(&ro).await.unwrap()).await;
    run_ro_with(&f.params, "SELECT 1", true).await.unwrap();
    let second = backend_pid(&crate::client::get_pool_client(&ro).await.unwrap()).await;
    assert_eq!(
        first, second,
        "a clean call must return to the read-only pool"
    );
    // And it never touched the writable pool's connection.
    assert_ne!(first, backend_pid(&writable(&f.params).await).await);
    assert_eq!(f.count().await, 3);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn read_only_query_refuses_transaction_control_without_touching_the_database() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("txn").await;
    for sql in [
        "COMMIT",
        "BEGIN READ WRITE",
        "ROLLBACK",
        "END",
        "START TRANSACTION",
    ] {
        let err = run_ro(&f.params, sql).await.expect_err(sql);
        assert!(
            err.contains("Transaction control is not allowed"),
            "{sql}: {err}"
        );
    }
    // A statement that tries to leave the read-only state gets the server's refusal.
    for sql in [
        "SET TRANSACTION READ WRITE",
        "SET LOCAL transaction_read_only = off",
        "SELECT set_config('transaction_read_only', 'off', true)",
    ] {
        run_ro(&f.params, sql).await.expect_err(sql);
    }
    assert_eq!(f.count().await, 3);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_function_cannot_flip_the_transaction_back_to_writable() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("flip").await;
    let c = writable(&f.params).await;
    let flip = format!("{}_flip", f.func);
    c.batch_execute(&format!(
        "CREATE FUNCTION {flip}() RETURNS int LANGUAGE plpgsql AS $$ BEGIN
           SET TRANSACTION READ WRITE; INSERT INTO {t} VALUES (98); RETURN 1; END $$;
         CREATE PROCEDURE {flip}_p() LANGUAGE plpgsql AS $$ BEGIN
           PERFORM set_config('transaction_read_only','off',true);
           INSERT INTO {t} VALUES (97); END $$;",
        t = f.table
    ))
    .await
    .unwrap();
    drop(c);
    for sql in [
        format!("SELECT {flip}()"),
        format!("CALL {flip}_p()"),
        format!(
            "DO $$ BEGIN SET TRANSACTION READ WRITE; INSERT INTO {} VALUES (96); END $$",
            f.table
        ),
    ] {
        run_ro(&f.params, &sql).await.expect_err(&sql);
    }
    assert_eq!(
        f.count().await,
        3,
        "a function flipped the protected transaction writable"
    );
    let c = writable(&f.params).await;
    let _ = c
        .batch_execute(&format!(
            "DROP FUNCTION {flip}(); DROP PROCEDURE {flip}_p()"
        ))
        .await;
    drop(c);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_read_only_connection_pool_cannot_write_and_a_writable_one_still_can() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("pool").await;
    let mut ro = f.params.clone();
    ro.read_only = true;

    let c = crate::client::get_pool_client(&ro).await.unwrap();
    let setting: String = c
        .query_one(
            "SELECT current_setting('default_transaction_read_only')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(setting, "on");
    let err = c
        .batch_execute(&format!("INSERT INTO {} VALUES (5)", f.table))
        .await
        .unwrap_err();
    assert!(crate::client::format_pg_error(&err).contains("read-only transaction"));
    drop(c);

    // The writable pool for the same target is a different pool and still writes.
    let w = writable(&f.params).await;
    w.batch_execute(&format!("INSERT INTO {} VALUES (6)", f.table))
        .await
        .unwrap();
    drop(w);
    assert_eq!(f.count().await, 4);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_read_only_connection_never_runs_its_startup_script() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let mut ro = import_live_params();
    ro.read_only = true;
    ro.startup_script = Some("SET application_name = 'startup_script_ran'".into());
    let c = crate::client::get_pool_client(&ro).await.unwrap();
    let app: String = c
        .query_one("SELECT current_setting('application_name')", &[])
        .await
        .unwrap()
        .get(0);
    assert_ne!(app, "startup_script_ran");
    drop(c);

    let mut w = import_live_params();
    w.startup_script = Some("SET application_name = 'startup_script_ran'".into());
    let c = crate::client::get_pool_client(&w).await.unwrap();
    let app: String = c
        .query_one("SELECT current_setting('application_name')", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        app, "startup_script_ran",
        "a writable connection still runs it"
    );
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_read_only_connection_opens_and_lists_schemas_and_tables() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = RoFixture::new("meta").await;
    let mut ro = f.params.clone();
    ro.read_only = true;
    crate::client::test_connection(&ro).await.unwrap();
    let req = serde_json::json!({"params": {
        "host": ro.host, "port": ro.port, "database": ro.database,
        "username": ro.username, "password": ro.password, "read_only": true,
    }});
    let schemas = crate::handlers::metadata::get_schemas(serde_json::json!(1), &req).await;
    assert!(schemas.get("error").is_none(), "{schemas}");
    let mut with_schema = req.clone();
    with_schema["schema"] = serde_json::json!("public");
    let tables = crate::handlers::metadata::get_tables(serde_json::json!(2), &with_schema).await;
    assert!(tables.get("error").is_none(), "{tables}");
    assert!(
        tables["result"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == f.table),
        "{tables}"
    );
    f.cleanup().await;
}

/// The guards exist for the test that fails: a panic must not leave
/// `poolMaxSize = 1`, a one-connection pool, or the fixture's objects behind.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_failing_test_leaves_no_pool_size_pool_or_fixture_behind() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let key = connection_key(&params);
    let table = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

    let seen = table.clone();
    let failed = tokio::spawn(async move {
        let _small = SmallPool::new().await;
        let f = RoFixture::new("panic").await;
        *seen.lock().unwrap() = f.table.clone();
        let _ = writable(&f.params).await;
        panic!("a test failing midway");
    })
    .await;
    assert!(failed.is_err(), "the inner test must have panicked");

    assert_eq!(crate::settings::pool_max_size(), 10, "poolMaxSize leaked");
    assert!(
        !POOLS.lock().unwrap().contains_key(&key),
        "the one-connection pool stayed cached"
    );
    let name = table.lock().unwrap().clone();
    let c = writable(&params).await;
    let left: i64 = c
        .query_one("SELECT count(*) FROM pg_class WHERE relname = $1", &[&name])
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0, "the fixture table {name} was left behind");
}

/// A pool of read-only connections must never hand out a session that failed to
/// become read-only: a statement that fails in the hook rejects the connection.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_session_that_cannot_be_made_read_only_is_never_handed_out() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = import_live_params();
    let mut pg_config = tokio_postgres::Config::new();
    pg_config
        .host(params.host.as_deref().unwrap())
        .port(params.port.unwrap())
        .user(params.username.as_deref().unwrap())
        .password(params.password.as_deref().unwrap())
        .dbname(params.database.as_deref().unwrap());
    let manager = deadpool_postgres::Manager::from_config(
        pg_config,
        tokio_postgres::NoTls,
        deadpool_postgres::ManagerConfig {
            recycling_method: deadpool_postgres::RecyclingMethod::Fast,
        },
    );
    let failing = deadpool_postgres::Pool::builder(manager)
        .runtime(deadpool_postgres::Runtime::Tokio1)
        .post_create(super::read_only_hook("SELECT 1/0"))
        .build()
        .unwrap();
    let err = failing
        .get()
        .await
        .map(|_| ())
        .expect_err("the connection must be rejected");
    let message = super::format_pool_error(&err);
    assert!(
        message.contains("Read-only protection could not be enabled"),
        "{message}"
    );
    assert!(message.contains("division by zero"), "{message}");
}

// --- read-only mode across transports and poolers (#202) -------------------
//
// Not run in CI: each needs a server CI does not start. `tests/podman/env.sh up`
// starts all of them and prints the variables; every test is `#[ignore]`d and
// names the one it needs.

fn env_var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} not set - run `tests/podman/env.sh up` and export what it prints")
    })
}

/// A read-only-capable connection description for the transport under test.
#[derive(Clone)]
struct Transport {
    label: &'static str,
    params: ConnectionParams,
}

fn base_params() -> ConnectionParams {
    let mut p = import_live_params();
    p.ssl_mode = Some("disable".into());
    p
}

fn tls_transport(ssl_mode: &str, mtls: bool) -> Transport {
    let certs = env_var("PG_PLUGIN_TEST_TLS_CERTS");
    let mut p = base_params();
    p.host = Some("localhost".into());
    p.port = Some(env_var("PG_PLUGIN_TEST_TLS_PORT").parse().unwrap());
    p.ssl_mode = Some(ssl_mode.into());
    if ssl_mode == "verify-ca" || ssl_mode == "verify-full" {
        p.ssl_ca = Some(format!("{certs}/ca.crt"));
    }
    if mtls {
        p.username = Some("mtls_user".into());
        p.password = None;
        p.ssl_cert = Some(format!("{certs}/client.crt"));
        p.ssl_key = Some(format!("{certs}/client.pk8.key"));
    }
    Transport {
        label: Box::leak(format!("tls {ssl_mode} mtls={mtls}").into_boxed_str()),
        params: p,
    }
}

fn socket_transport() -> Transport {
    let mut p = base_params();
    p.host = Some("ignored.invalid".into());
    p.port = Some(1);
    p.unix_socket_path = Some(env_var("PG_PLUGIN_TEST_UNIX_SOCKET"));
    Transport {
        label: "unix socket",
        params: p,
    }
}

fn connection_string_transport() -> Transport {
    let mut p = base_params();
    // The discrete fields are wrong on purpose: only the string may be used.
    p.host = Some("ignored.invalid".into());
    p.port = Some(1);
    p.connection_string = Some(format!(
        "postgres://postgres:password@127.0.0.1:{}/testdb",
        env_var("PG_PLUGIN_TEST_PORT")
    ));
    Transport {
        label: "connection_string",
        params: p,
    }
}

fn request_for(params: &ConnectionParams, query: &str, read_only: bool) -> serde_json::Value {
    let mut raw = serde_json::json!({
        "host": params.host, "port": params.port, "database": params.database,
        "username": params.username, "password": params.password,
        "ssl_mode": params.ssl_mode, "ssl_ca": params.ssl_ca, "ssl_cert": params.ssl_cert,
        "ssl_key": params.ssl_key, "unix_socket_path": params.unix_socket_path,
        "connection_string": params.connection_string, "pooler_mode": params.pooler_mode,
        "read_only": read_only,
    });
    raw.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    serde_json::json!({ "params": raw, "query": query })
}

async fn run_on(t: &Transport, query: &str, read_only: bool) -> Result<serde_json::Value, String> {
    let response = crate::handlers::read_only::execute_read_only_query(
        serde_json::json!(1),
        &request_for(&t.params, query, read_only),
    )
    .await;
    match response.get("error") {
        Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
        None => Ok(response["result"].clone()),
    }
}

/// What every transport must do for a protected call. `query_one` answers
/// whether the transport is the one under test (a TLS transport reports `ssl`).
async fn exercise_transport(t: &Transport, expect_tls: Option<bool>) {
    let who = t.label;
    let evict = |read_only: bool| {
        let mut p = t.params.clone();
        p.read_only = read_only;
        POOLS.lock().unwrap().remove(&connection_key(&p));
    };
    evict(false);
    evict(true);

    // The transport really is the one it claims to be.
    if let Some(tls) = expect_tls {
        let r = run_on(
            t,
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("{who}: {e}"));
        assert_eq!(
            r["rows"],
            serde_json::json!([[tls]]),
            "{who}: negotiated TLS"
        );
    }

    // A table to write to, made over the same transport with a writable call.
    let table = format!("ro_tr_{}", uuid::Uuid::new_v4().simple());
    let mut writable_params = t.params.clone();
    writable_params.read_only = false;
    let _cleanup = CleanupOnDrop {
        params: writable_params.clone(),
        sql: format!("DROP TABLE IF EXISTS {table}_x, {table} CASCADE"),
    };
    let setup = crate::client::get_pool_client(&writable_params)
        .await
        .unwrap_or_else(|e| panic!("{who}: a writable connection must open: {e}"));
    setup
        .batch_execute(&format!(
            "CREATE TABLE {table} (id int); INSERT INTO {table} VALUES (1),(2),(3)"
        ))
        .await
        .unwrap();
    drop(setup);

    for read_only in [false, true] {
        let mode = if read_only {
            "read-only pool"
        } else {
            "writable pool"
        };
        let rows = run_on(t, &format!("SELECT id FROM {table} ORDER BY id"), read_only)
            .await
            .unwrap_or_else(|e| panic!("{who} / {mode}: {e}"));
        assert_eq!(
            rows["rows"],
            serde_json::json!([[1], [2], [3]]),
            "{who} / {mode}"
        );
        for sql in [
            format!("INSERT INTO {table} VALUES (4)"),
            format!("DELETE FROM {table}"),
            format!("CREATE TABLE {table}_x (a int)"),
        ] {
            let err = run_on(t, &sql, read_only)
                .await
                .expect_err(&format!("{who} / {mode}: {sql}"));
            assert!(
                err.contains("read-only transaction"),
                "{who} / {mode}: {sql}: {err}"
            );
        }
        // Nothing the protected call refused to commit may have become visible.
        let err = run_on(t, "-- x\rCOMMIT", read_only).await.unwrap_err();
        assert!(err.contains("Transaction control"), "{who} / {mode}: {err}");
    }

    // The saved read-only connection itself cannot write on any path, and its
    // test connection and metadata calls work.
    let mut ro = t.params.clone();
    ro.read_only = true;
    crate::client::test_connection(&ro)
        .await
        .unwrap_or_else(|e| panic!("{who}: test_connection on a read-only connection: {e}"));
    let c = crate::client::get_pool_client(&ro).await.unwrap();
    let err = c
        .batch_execute(&format!("INSERT INTO {table} VALUES (5)"))
        .await
        .expect_err(&format!("{who}: a read-only connection wrote"));
    assert!(
        crate::client::format_pg_error(&err).contains("read-only transaction"),
        "{who}: {err:?}"
    );
    drop(c);

    // The writable pool of the same target still writes, and nothing leaked.
    let w = crate::client::get_pool_client(&writable_params)
        .await
        .unwrap();
    w.batch_execute(&format!("INSERT INTO {table} VALUES (6)"))
        .await
        .unwrap_or_else(|e| panic!("{who}: the writable pool lost its ability to write: {e}"));
    let count: i64 = w
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 4, "{who}: a refused write changed the table");
    w.batch_execute(&format!("DROP TABLE {table}"))
        .await
        .unwrap();
    drop(w);
    evict(false);
    evict(true);
}

#[tokio::test]
#[ignore = "needs PG_PLUGIN_TEST_PORT (the CI-style server)"]
async fn protected_calls_work_over_a_connection_string() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let t = connection_string_transport();
    exercise_transport(&t, None).await;
}

/// Behind a transaction pooler a closed client connection does not close the
/// server backend, so a session-level advisory lock or a `PREPARE` taken by a
/// protected call stays on a backend shared with other clients. The call must
/// undo it itself, in the same message as its `ROLLBACK`.
async fn pooler_leaves_nothing_behind(transport: &Transport, label: &str) {
    let key = 7_202_900_i64 + i64::from(std::process::id() % 50);
    let name = format!("ro_pl_{}", uuid::Uuid::new_v4().simple());
    let probe = format!(
        "SELECT (SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()), \
         (SELECT count(*) FROM pg_prepared_statements WHERE name = '{name}')"
    );
    for (what, taker) in [
        ("a result-set query", format!("SELECT pg_advisory_lock({key})")),
        (
            "dynamic SQL",
            format!(
                "DO $$ BEGIN PERFORM pg_advisory_lock({key}); EXECUTE 'PREPARE {name} AS SELECT 1'; END $$"
            ),
        ),
        (
            "a statement that fails after locking",
            format!("SELECT pg_advisory_lock({key}), 1/(random()*0)::int"),
        ),
    ] {
        let _ = run_on(transport, &taker, false).await;
        // A different client of the same backend, as the pooler would hand it out.
        let seen = run_on(transport, &probe, false).await;
        // The probe itself runs through the protected path; ask the plain way too.
        let mut writable_params = transport.params.clone();
        writable_params.read_only = false;
        let c = crate::client::get_pool_client(&writable_params).await.unwrap();
        let row = c.query_one(&probe, &[]).await.unwrap();
        let (locks, prepared): (i64, i64) = (row.get(0), row.get(1));
        drop(c);
        assert_eq!(locks, 0, "{label}: {what} left an advisory lock on the shared backend ({seen:?})");
        assert_eq!(prepared, 0, "{label}: {what} left a prepared statement on the shared backend");
    }
}

fn pooler_transport(port: u16) -> Transport {
    let mut p = base_params();
    p.port = Some(port);
    p.pooler_mode = Some("transaction".into());
    Transport {
        label: "transaction pooler",
        params: p,
    }
}

// --- column_sources (#254) ---------------------------------------------------
//
// `execute_query_reports_where_each_result_column_comes_from` in
// `tests/live_db.rs` covers what the field says. These cover when the lookup
// runs: after the statement's transaction, on a connection it may cost.

/// Two tables, a function that writes, and one whose write fails at `COMMIT`.
struct SourcesFixture {
    params: ConnectionParams,
    id: String,
    _cleanup: CleanupOnDrop,
}

impl SourcesFixture {
    async fn new() -> Self {
        let params = import_live_params();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let cleanup = CleanupOnDrop {
            params: params.clone(),
            sql: format!(
                "DROP FUNCTION IF EXISTS cs_write_{id}(), cs_orphan_{id}(); \
                 DROP TABLE IF EXISTS cs_log_{id}, cs_child_{id}, cs_b_{id}, cs_a_{id}"
            ),
        };
        crate::client::oneshot_pool_client(&params)
            .await
            .unwrap()
            .batch_execute(&format!(
                "CREATE TABLE cs_a_{id} (id int PRIMARY KEY); INSERT INTO cs_a_{id} VALUES (1);
                 CREATE TABLE cs_b_{id} (name text); INSERT INTO cs_b_{id} VALUES ('ann');
                 CREATE TABLE cs_log_{id} (n int);
                 CREATE TABLE cs_child_{id}
                   (a_id int REFERENCES cs_a_{id} DEFERRABLE INITIALLY DEFERRED);
                 CREATE FUNCTION cs_write_{id}() RETURNS int LANGUAGE sql AS
                   $$ INSERT INTO cs_log_{id} VALUES (1) RETURNING n $$;
                 CREATE FUNCTION cs_orphan_{id}() RETURNS int LANGUAGE sql AS
                   $$ INSERT INTO cs_child_{id} VALUES (999) RETURNING a_id $$;"
            ))
            .await
            .unwrap();
        Self {
            params,
            id,
            _cleanup: cleanup,
        }
    }

    /// The request for `extra` on a direct connection, or with `pooler_mode`
    /// set, which selects the transaction pooler path on any server.
    fn request(&self, pooler: bool, extra: serde_json::Value) -> serde_json::Value {
        let mut request = if pooler {
            pooler_request(&self.params, "")
        } else {
            ro_request(&self.params, "", false)
        };
        let fields = extra.as_object().unwrap().clone();
        request.as_object_mut().unwrap().extend(fields);
        request
    }

    fn source(&self, table: &str, column: &str) -> serde_json::Value {
        serde_json::json!({
            "schema": "public", "table": format!("{table}_{}", self.id), "column": column,
        })
    }

    /// A read that sleeps long enough for [`stall_lookups`] to step in.
    fn slow_read(&self, columns: &str) -> String {
        format!(
            "SELECT id, {columns} pg_sleep(1) IS NULL AS slept FROM cs_a_{}",
            self.id
        )
    }

    async fn writes(&self) -> i64 {
        crate::client::oneshot_pool_client(&self.params)
            .await
            .unwrap()
            .query_typed_one(&format!("SELECT count(*) FROM cs_log_{}", self.id), &[])
            .await
            .unwrap()
            .get(0)
    }
}

/// Waits until the fixture's [`SourcesFixture::slow_read`] is asleep, so it is
/// past everything it needs the catalog for, then locks a catalog the lookup
/// reads. The lock lasts until the returned connection is dropped.
async fn stall_lookups(params: ConnectionParams, id: String) -> deadpool_postgres::Object {
    let c = crate::client::oneshot_pool_client(&params).await.unwrap();
    let asleep = format!(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE wait_event = 'PgSleep' AND query LIKE '%cs_a_{id}%'"
    );
    for _ in 0..500 {
        let n: i64 = c.query_typed_one(&asleep, &[]).await.unwrap().get(0);
        if n > 0 {
            c.batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_namespace IN ACCESS EXCLUSIVE MODE")
                .await
                .unwrap();
            return c;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the slow read was never seen running");
}

/// Whether a lookup is still running on the server, asked over the connection
/// that holds the lock. Gives a cancel five seconds to arrive.
async fn a_lookup_keeps_running(locker: &deadpool_postgres::Object) -> bool {
    for _ in 0..50 {
        locker
            .batch_execute("SELECT pg_stat_clear_snapshot()")
            .await
            .unwrap();
        let running: i64 = locker
            .query_typed_one(
                "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
                 AND pid <> pg_backend_pid() AND query LIKE '%JOIN pg_catalog.pg_attribute a ON%'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if running == 0 {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    true
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn every_path_reports_column_sources_with_and_without_a_transaction_pooler() {
    use crate::handlers::query::{execute_query, execute_query_batch};
    use crate::handlers::read_only::execute_read_only_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = SourcesFixture::new().await;
    let id = &f.id;
    let join =
        format!("SELECT a.id AS a_id, b.name, a.id + 1 AS next FROM cs_a_{id} a, cs_b_{id} b");
    let joined = json!([f.source("cs_a", "id"), f.source("cs_b", "name"), null]);

    for pooler in [false, true] {
        let request = f.request(pooler, json!({ "query": join }));
        let single = execute_query(json!(1), &request).await;
        assert_eq!(
            single["result"]["column_sources"], joined,
            "execute_query, pooler={pooler}: {single}"
        );
        let protected = execute_read_only_query(json!(1), &request).await;
        assert_eq!(
            protected["result"]["column_sources"], joined,
            "execute_read_only_query, pooler={pooler}: {protected}"
        );

        // Each statement keeps its own sources, whatever its neighbours do. The
        // SELECT after the SET stays on the batch's shared connection.
        let queries = json!([
            format!("SELECT id FROM cs_a_{id}"),
            "SELECT 1/0",
            format!("SELECT name FROM cs_b_{id}"),
            "SELECT 1 AS one",
            "SET extra_float_digits = 3",
            join,
        ]);
        let expected = [
            json!([f.source("cs_a", "id")]),
            json!(null),
            json!([f.source("cs_b", "name")]),
            json!(null),
            json!(null),
            joined.clone(),
        ];
        let batch =
            execute_query_batch(json!(1), &f.request(pooler, json!({ "queries": queries }))).await;
        let results = batch["result"].as_array().unwrap();
        assert_eq!(results.len(), expected.len(), "{batch}");
        for (i, (statement, expected)) in results.iter().zip(&expected).enumerate() {
            assert_eq!(
                &statement["result"]["column_sources"], expected,
                "statement {i}, pooler={pooler}: {statement}"
            );
        }

        // Inside the caller's transaction, and in a call that leaves one open,
        // nothing is looked up.
        for queries in [
            json!(["BEGIN", join, "COMMIT"]),
            json!([join, "BEGIN", "SELECT 1"]),
        ] {
            let request = f.request(pooler, json!({ "queries": queries }));
            let batch = execute_query_batch(json!(1), &request).await;
            for statement in batch["result"].as_array().unwrap() {
                assert_eq!(statement["error"], json!(null), "{batch}");
                assert!(
                    statement["result"].get("column_sources").is_none(),
                    "{batch}"
                );
            }
        }
    }
}

/// Behind a transaction pooler the plugin commits what a read's functions
/// wrote. A lookup that fails afterwards must not undo that, nor turn the
/// result into an error that invites a second run.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_failed_or_stalled_lookup_keeps_the_committed_result_behind_a_pooler() {
    use crate::handlers::query::{execute_query, execute_query_batch};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    // Without a lock timeout the lookup stalls, with one it fails at once. A
    // batch looks its columns up on another connection, which the setting does
    // not reach. It goes last: a real pooler hands its backend to the next client.
    let lock_timeout = "set_config('lock_timeout', '100ms', false),";
    for (batch, setup) in [(true, ""), (false, ""), (false, lock_timeout)] {
        let f = SourcesFixture::new().await;
        let sql = f.slow_read(&format!("{setup} cs_write_{}(),", f.id));
        let locker = tokio::spawn(stall_lookups(f.params.clone(), f.id.clone()));
        let started = std::time::Instant::now();
        let result = if batch {
            let request = f.request(true, json!({ "queries": [sql] }));
            execute_query_batch(json!(1), &request).await["result"][0].clone()
        } else {
            execute_query(json!(1), &f.request(true, json!({ "query": sql }))).await
        };
        let stalled = started.elapsed().as_secs() >= 5;
        // Release the lock before asserting: the fixture's cleanup needs it.
        let locker = locker.await.unwrap();
        let keeps_running = a_lookup_keeps_running(&locker).await;
        drop(locker);
        let writes = f.writes().await;

        let label = format!("batch={batch} setup={setup:?}: {result}");
        assert_eq!(result["result"]["rows"][0][0], json!(1), "{label}");
        assert!(
            result["result"].get("column_sources").is_none(),
            "the lookup was meant to fail, {label}"
        );
        assert_eq!(stalled, setup.is_empty(), "{label}");
        assert!(!keeps_running, "{label}");
        assert_eq!(writes, 1, "{label}");
    }
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_failed_commit_behind_a_pooler_is_reported_despite_column_sources() {
    use crate::handlers::query::{execute_query, execute_query_batch};
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let f = SourcesFixture::new().await;
    let id = &f.id;
    let orphan = format!("SELECT id, cs_orphan_{id}() FROM cs_a_{id}");

    let single = execute_query(json!(1), &f.request(true, json!({ "query": orphan }))).await;
    let error = single["error"]["message"].as_str().unwrap_or_default();
    assert!(error.contains("COMMIT failed"), "{single}");

    let queries = json!([orphan, format!("SELECT id FROM cs_a_{id}")]);
    let request = f.request(true, json!({ "queries": queries }));
    let batch = execute_query_batch(json!(1), &request).await;
    let error = batch["result"][0]["error"].as_str().unwrap_or_default();
    assert!(error.contains("COMMIT failed"), "{batch}");
    assert_eq!(
        batch["result"][1]["result"]["column_sources"],
        json!([f.source("cs_a", "id")]),
        "{batch}"
    );
}

/// A lookup that times out is cancelled on the server, and its connection is
/// closed: the next borrower must neither wait behind it nor meet its cancel.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_stalled_lookup_is_cancelled_and_its_connection_is_not_reused() {
    use crate::handlers::query::{execute_query, execute_query_batch};
    use crate::handlers::read_only::execute_read_only_query;
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let f = SourcesFixture::new().await;
    for path in ["single", "batch", "protected"] {
        let before = backend_pid(&writable(&f.params).await).await;
        let sql = f.slow_read("");
        let locker = tokio::spawn(stall_lookups(f.params.clone(), f.id.clone()));
        let started = std::time::Instant::now();
        let call = async {
            match path {
                "single" => {
                    execute_query(json!(1), &f.request(false, json!({ "query": sql }))).await
                }
                "batch" => {
                    let request = f.request(false, json!({ "queries": ["SELECT 1", sql] }));
                    execute_query_batch(json!(1), &request).await["result"][1].clone()
                }
                _ => {
                    let request = f.request(false, json!({ "query": sql }));
                    execute_read_only_query(json!(1), &request).await
                }
            }
        };
        let response = tokio::time::timeout(std::time::Duration::from_secs(20), call).await;
        let elapsed = started.elapsed();
        // Release the lock before asserting: the fixture's cleanup needs it.
        let locker = locker.await.unwrap();
        let keeps_running = a_lookup_keeps_running(&locker).await;
        drop(locker);
        let after = backend_pid(&writable(&f.params).await).await;

        let response = response
            .unwrap_or_else(|_| panic!("{path}: the call waits behind its abandoned lookup"));
        let result = &response["result"];
        assert_eq!(result["rows"], json!([[1, false]]), "{path}: {response}");
        assert!(result.get("column_sources").is_none(), "{path}: {response}");
        assert!(elapsed.as_secs() >= 5, "{path}: it never stalled");
        assert!(!keeps_running, "{path}: the lookup was not cancelled");
        assert_ne!(
            after, before,
            "{path}: the connection went back to the pool"
        );
    }
}

/// When the first `prepare` fails outside a transaction, the columns of an
/// empty result come from a second one, and so must their sources. The first
/// is made to fail the way it does behind a pooler: its statement name is
/// already taken on the backend (42P05).
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn an_empty_result_keeps_its_column_sources_when_the_first_prepare_fails() {
    use serde_json::json;

    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let f = SourcesFixture::new().await;

    // The client library numbers its statements `s0`, `s1`, ...
    async fn newest_statement(c: &deadpool_postgres::Object) -> i32 {
        let _held = c.prepare("SELECT 1").await.unwrap();
        c.query_typed_one(
            "SELECT max(substr(name, 2)::int) FROM pg_prepared_statements WHERE NOT from_sql",
            &[],
        )
        .await
        .unwrap()
        .get(0)
    }
    let c = writable(&f.params).await;
    let n = newest_statement(&c).await;
    c.batch_execute(&format!("PREPARE s{} AS SELECT 1", n + 1))
        .await
        .unwrap();
    drop(c);

    let query = format!("SELECT id FROM cs_a_{} WHERE false", f.id);
    let request = f.request(false, json!({ "query": query }));
    let response = crate::handlers::query::execute_query(json!(1), &request).await;
    assert_eq!(
        newest_statement(&writable(&f.params).await).await,
        n + 3,
        "the query was meant to prepare twice"
    );
    let result = &response["result"];
    assert_eq!(result["rows"], json!([]), "{response}");
    assert_eq!(result["columns"], json!(["id"]), "{response}");
    assert_eq!(
        result["column_sources"],
        json!([f.source("cs_a", "id")]),
        "{response}"
    );
}

/// `pooler_mode = "transaction"` selects the pooler code path against a direct
/// server, so the shared-pool half of this runs in CI.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn the_transaction_pooler_path_undoes_session_state_a_protected_call_created() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let _small = SmallPool::new().await;
    let t = pooler_transport(env_var("PG_PLUGIN_TEST_PORT").parse().unwrap());
    // A result-set query runs on a one-shot connection that the server closes,
    // which releases the lock by itself; only the dynamic SQL cases can fail here.
    let key = 7_202_950_i64;
    let name = format!("ro_pl_{}", uuid::Uuid::new_v4().simple());
    run_on(
        &t,
        &format!("DO $$ BEGIN PERFORM pg_advisory_lock({key}); EXECUTE 'PREPARE {name} AS SELECT 1'; END $$"),
        false,
    )
    .await
    .unwrap();
    let mut w = t.params.clone();
    w.pooler_mode = None;
    let c = crate::client::get_pool_client(&w).await.unwrap();
    let row = c
        .query_one(
            &format!(
                "SELECT (SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()), \
                 (SELECT count(*) FROM pg_prepared_statements WHERE name = '{name}')"
            ),
            &[],
        )
        .await
        .unwrap();
    let (locks, prepared): (i64, i64) = (row.get(0), row.get(1));
    assert_eq!(locks, 0, "an advisory lock stayed on the connection");
    assert_eq!(prepared, 0, "a prepared statement stayed on the connection");
}

/// A protected call dropped mid-statement asks the server to cancel it over a
/// connection of its own, which has to use the same transport as the pool: TLS
/// with the pool's CA and client certificate, or the Unix socket. A cancel that
/// cannot connect leaves the statement running on the server.
async fn an_abandoned_call_stops_its_statement_over(t: &Transport) {
    let who = t.label;
    let marker = format!("ro_abandon_{}", uuid::Uuid::new_v4().simple());
    let sql = format!("SELECT pg_sleep(60), '{marker}'");
    let call = run_on(t, &sql, false);
    let outcome = tokio::time::timeout(std::time::Duration::from_millis(700), call).await;
    assert!(outcome.is_err(), "{who}: the sleep must still be running");

    let mut watcher = t.params.clone();
    watcher.read_only = false;
    let probe = crate::client::get_pool_client(&watcher).await.unwrap();
    let count_sql = format!(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE query LIKE '%{marker}%' AND pid <> pg_backend_pid() AND state = 'active'"
    );
    let mut running = 1_i64;
    for _ in 0..50 {
        running = probe.query_one(&count_sql, &[]).await.unwrap().get(0);
        if running == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        running, 0,
        "{who}: the abandoned statement is still running"
    );
}

/// A saved read-only connection reaches the plugin through every method, not only
/// `execute_read_only_query`. The discovery methods must work on it, and each
/// method that changes something must be refused by the database and change
/// nothing, because the session itself is read-only.
async fn call_rpc(
    method: &str,
    t: &Transport,
    extra: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut req = request_for(&t.params, "", true);
    req.as_object_mut().unwrap().remove("query");
    for (k, v) in extra.as_object().unwrap() {
        req[k] = v.clone();
    }
    let line = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": req});
    let response = crate::rpc::handle_line(&line.to_string())
        .await
        .expect("a request gets a response");
    match response.get("error") {
        Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
        None => Ok(response["result"].clone()),
    }
}

async fn every_method_respects_a_read_only_connection(t: &Transport) {
    let who = t.label;
    let table = format!("ro_sweep_{}", uuid::Uuid::new_v4().simple());
    let mut writable_params = t.params.clone();
    writable_params.read_only = false;
    let _cleanup = CleanupOnDrop {
        params: writable_params.clone(),
        sql: format!(
            "DROP TABLE IF EXISTS {table} CASCADE; DROP FUNCTION IF EXISTS {table}_f() CASCADE"
        ),
    };
    let w = crate::client::get_pool_client(&writable_params)
        .await
        .unwrap();
    w.batch_execute(&format!(
        "CREATE TABLE {table} (id int PRIMARY KEY, name text); INSERT INTO {table} VALUES (1, 'a');
         CREATE VIEW {table}_v AS SELECT * FROM {table};
         CREATE MATERIALIZED VIEW {table}_mv AS SELECT * FROM {table};
         CREATE FUNCTION {table}_f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER {table}_t BEFORE INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION {table}_f();"
    ))
    .await
    .unwrap();
    let state = |sql: String| {
        let w = &w;
        async move { w.query_one(&sql, &[]).await.unwrap().get::<_, i64>(0) }
    };
    let before = state(format!(
        "SELECT (SELECT count(*) FROM {table}) + (SELECT count(*) FROM pg_trigger WHERE tgname = '{table}_t') \
         + (SELECT count(*) FROM pg_class WHERE relname LIKE '{table}%')"
    ))
    .await;

    // Discovery works.
    for (method, extra) in [
        ("test_connection", serde_json::json!({})),
        ("ping", serde_json::json!({})),
        ("get_databases", serde_json::json!({})),
        ("get_schemas", serde_json::json!({})),
        ("get_tables", serde_json::json!({"schema": "public"})),
        (
            "get_columns",
            serde_json::json!({"table": table, "schema": "public"}),
        ),
        (
            "get_indexes",
            serde_json::json!({"table": table, "schema": "public"}),
        ),
        (
            "get_foreign_keys",
            serde_json::json!({"table": table, "schema": "public"}),
        ),
        ("get_views", serde_json::json!({"schema": "public"})),
        (
            "get_materialized_views",
            serde_json::json!({"schema": "public"}),
        ),
        ("get_routines", serde_json::json!({"schema": "public"})),
        ("get_triggers", serde_json::json!({"schema": "public"})),
        (
            "get_table_ddl",
            serde_json::json!({"table": table, "schema": "public"}),
        ),
        (
            "get_schema_snapshot",
            serde_json::json!({"schema": "public"}),
        ),
    ] {
        call_rpc(method, t, extra)
            .await
            .unwrap_or_else(|e| panic!("{who}: {method} on a read-only connection: {e}"));
    }
    let tables = call_rpc("get_tables", t, serde_json::json!({"schema": "public"}))
        .await
        .unwrap();
    assert!(
        tables
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == table.as_str()),
        "{who}: a read-only connection must list the table"
    );

    // Everything that changes something is refused by the database.
    for (method, extra) in [
        (
            "insert_record",
            serde_json::json!({"table": table, "schema": "public", "data": {"id": 2, "name": "b"}}),
        ),
        (
            "update_record",
            serde_json::json!({"table": table, "schema": "public", "pk_map": {"id": 1}, "col_name": "name", "new_val": "z"}),
        ),
        (
            "delete_record",
            serde_json::json!({"table": table, "schema": "public", "pk_map": {"id": 1}}),
        ),
        (
            "create_view",
            serde_json::json!({"view_name": format!("{table}_v2"), "definition": "SELECT 1", "schema": "public"}),
        ),
        (
            "alter_view",
            serde_json::json!({"view_name": format!("{table}_v"), "definition": "SELECT 1 AS id", "schema": "public"}),
        ),
        (
            "drop_view",
            serde_json::json!({"view_name": format!("{table}_v"), "schema": "public"}),
        ),
        (
            "refresh_materialized_view",
            serde_json::json!({"view_name": format!("{table}_mv"), "schema": "public"}),
        ),
        (
            "drop_trigger",
            serde_json::json!({"trigger_name": format!("{table}_t"), "table_name": table, "schema": "public"}),
        ),
        (
            "create_trigger",
            serde_json::json!({"trigger_sql": format!("CREATE TRIGGER {table}_t2 BEFORE INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION {table}_f()")}),
        ),
        (
            "drop_index",
            serde_json::json!({"index_name": format!("{table}_pkey"), "schema": "public"}),
        ),
        (
            "drop_foreign_key",
            serde_json::json!({"table": table, "fk_name": format!("{table}_pkey"), "schema": "public"}),
        ),
    ] {
        let outcome = call_rpc(method, t, extra).await;
        let err = outcome.expect_err(&format!(
            "{who}: {method} succeeded on a read-only connection"
        ));
        assert!(
            err.contains("read-only transaction"),
            "{who}: {method}: refused for some other reason: {err}"
        );
    }
    let after = state(format!(
        "SELECT (SELECT count(*) FROM {table}) + (SELECT count(*) FROM pg_trigger WHERE tgname = '{table}_t') \
         + (SELECT count(*) FROM pg_class WHERE relname LIKE '{table}%')"
    ))
    .await;
    assert_eq!(
        before, after,
        "{who}: a method changed the database through a read-only connection"
    );

    let _ = w
        .batch_execute(&format!(
            "DROP TABLE {table} CASCADE; DROP FUNCTION IF EXISTS {table}_f() CASCADE"
        ))
        .await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn every_method_respects_a_read_only_connection_over_tcp() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let t = Transport {
        label: "tcp",
        params: base_params(),
    };
    every_method_respects_a_read_only_connection(&t).await;
}

/// #224: `GENERATED BY DEFAULT AS IDENTITY` columns (`attidentity = 'd'`)
/// accept an explicit value, so they must NOT be reported as `is_generated`.
/// #223 wrongly included `'d'` alongside `'a'` (ALWAYS identity), which
/// blocked table copy for the common case of a BY-DEFAULT identity primary
/// key. Only `ALWAYS` identity (`'a'`) and stored generated columns
/// (`attgenerated <> ''`) reject supplied values.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn get_columns_by_default_identity_is_not_generated() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");

    let table = format!("plugin_test_224_identity_{}", uuid::Uuid::new_v4().simple());

    crate::client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[])
        .await
        .unwrap_or_else(|e| panic!("drop failed: {e}"));
    crate::client::execute_typed(
        &params,
        &format!(
            "CREATE TABLE {table} (\
                id bigint generated by default as identity primary key, \
                a  int    generated always as identity, \
                s  int    generated always as (1) stored, \
                n  int\
            )"
        ),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("create table failed: {e}"));

    let mut req = request_for(&params, "", false);
    req.as_object_mut().unwrap().remove("query");
    req["table"] = serde_json::json!(table);
    req["schema"] = serde_json::json!("public");
    let line =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "get_columns", "params": req});
    let response = crate::rpc::handle_line(&line.to_string())
        .await
        .expect("a request gets a response");
    assert!(
        response.get("error").is_none(),
        "get_columns should succeed; got: {response}"
    );

    let columns = response["result"].as_array().expect("result is an array");
    // `is_generated` is only present when true (the handler omits the key
    // for false). Build a map of column name -> is_generated-present.
    let is_gen: std::collections::HashMap<&str, bool> = columns
        .iter()
        .map(|c| {
            let name = c["name"].as_str().expect("column has a name");
            let gen = c.get("is_generated").is_some();
            (name, gen)
        })
        .collect();

    // BY DEFAULT identity: accepts explicit values → NOT generated.
    assert!(
        !is_gen["id"],
        "BY DEFAULT identity column 'id' must NOT be is_generated (#224)"
    );
    // ALWAYS identity: rejects supplied values → generated.
    assert!(
        is_gen["a"],
        "ALWAYS identity column 'a' must be is_generated"
    );
    // Stored generated column: rejects supplied values → generated.
    assert!(
        is_gen["s"],
        "stored generated column 's' must be is_generated"
    );
    // Plain column: not generated.
    assert!(!is_gen["n"], "plain column 'n' must NOT be is_generated");

    // Cleanup.
    crate::client::execute_typed(&params, &format!("DROP TABLE {table}"), &[])
        .await
        .ok();
}

/// #224: `get_schema_snapshot` calls `fetch_all_columns` (line 1404) which has
/// its own copy of the `is_generated` SQL. This test verifies the BY DEFAULT
/// identity fix reaches that path too — a base table with the same four
/// identity/generated shapes must produce the same `is_generated` flags
/// through `get_schema_snapshot` as through `get_columns`.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn get_schema_snapshot_by_default_identity_is_not_generated() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");

    let table = format!("plugin_test_224_snap_{}", uuid::Uuid::new_v4().simple());

    crate::client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[])
        .await
        .unwrap_or_else(|e| panic!("drop failed: {e}"));
    crate::client::execute_typed(
        &params,
        &format!(
            "CREATE TABLE {table} (\
                id bigint generated by default as identity primary key, \
                a  int    generated always as identity, \
                s  int    generated always as (1) stored, \
                n  int\
            )"
        ),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("create table failed: {e}"));

    let mut req = request_for(&params, "", false);
    req.as_object_mut().unwrap().remove("query");
    req["schema"] = serde_json::json!("public");
    let line = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "get_schema_snapshot", "params": req});
    let response = crate::rpc::handle_line(&line.to_string())
        .await
        .expect("a request gets a response");
    assert!(
        response.get("error").is_none(),
        "get_schema_snapshot should succeed; got: {response}"
    );

    // `get_schema_snapshot` returns a JSON array of {name, columns, foreign_keys}
    // objects — one per table in the schema. Find our table in the snapshot.
    let tables = response["result"]
        .as_array()
        .expect("result is an array of table objects");
    let our_table = tables
        .iter()
        .find(|t| t["name"].as_str() == Some(table.as_str()))
        .unwrap_or_else(|| panic!("table {table} not found in snapshot: {response}"));
    let columns = our_table["columns"]
        .as_array()
        .expect("columns is an array");
    let is_gen: std::collections::HashMap<&str, bool> = columns
        .iter()
        .map(|c| {
            let name = c["name"].as_str().expect("column has a name");
            let gen = c.get("is_generated").is_some();
            (name, gen)
        })
        .collect();

    assert!(
        !is_gen["id"],
        "BY DEFAULT identity column 'id' must NOT be is_generated (#224 snapshot)"
    );
    assert!(
        is_gen["a"],
        "ALWAYS identity column 'a' must be is_generated (snapshot)"
    );
    assert!(
        is_gen["s"],
        "stored generated column 's' must be is_generated (snapshot)"
    );
    assert!(
        !is_gen["n"],
        "plain column 'n' must NOT be is_generated (snapshot)"
    );

    crate::client::execute_typed(&params, &format!("DROP TABLE {table}"), &[])
        .await
        .ok();
}

/// #224: `get_view_columns` (line 772) has its own copy of the `is_generated`
/// SQL with a COALESCE wrapper for the LEFT JOIN to `pg_attribute`. Views can't
/// have identity or generated columns, so `is_generated` should always be
/// absent (false) for every column in a view. This test verifies the COALESCE
/// path correctly returns false — no column in a plain view should be marked
/// generated.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn get_view_columns_never_reports_is_generated() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");

    let table = format!("plugin_test_224_vw_src_{}", uuid::Uuid::new_v4().simple());
    let view = format!("plugin_test_224_vw_{}", uuid::Uuid::new_v4().simple());

    crate::client::execute_typed(&params, &format!("DROP VIEW IF EXISTS {view}"), &[])
        .await
        .unwrap_or_else(|e| panic!("drop view failed: {e}"));
    crate::client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[])
        .await
        .unwrap_or_else(|e| panic!("drop table failed: {e}"));
    crate::client::execute_typed(
        &params,
        &format!("CREATE TABLE {table} (id int PRIMARY KEY, name text)"),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("create table failed: {e}"));
    crate::client::execute_typed(
        &params,
        &format!("CREATE VIEW {view} AS SELECT id, name FROM {table}"),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("create view failed: {e}"));

    let mut req = request_for(&params, "", false);
    req.as_object_mut().unwrap().remove("query");
    req["view_name"] = serde_json::json!(view);
    req["schema"] = serde_json::json!("public");
    let line =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "get_view_columns", "params": req});
    let response = crate::rpc::handle_line(&line.to_string())
        .await
        .expect("a request gets a response");
    assert!(
        response.get("error").is_none(),
        "get_view_columns should succeed; got: {response}"
    );

    let columns = response["result"].as_array().expect("result is an array");
    // Views can't have identity or generated columns, so no column should
    // have is_generated present.
    for col in columns {
        let name = col["name"].as_str().unwrap_or("?");
        assert!(
            col.get("is_generated").is_none(),
            "view column '{name}' must NOT be is_generated (views can't have generated columns)"
        );
    }

    crate::client::execute_typed(&params, &format!("DROP VIEW IF EXISTS {view}"), &[])
        .await
        .ok();
    crate::client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[])
        .await
        .ok();
}

/// #224: `get_materialized_view_columns` (line 241) has its own copy of the
/// `is_generated` SQL. Materialized views can't have identity or generated
/// columns, so `is_generated` should always be absent (false). This test
/// verifies that path too.
#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn get_materialized_view_columns_never_reports_is_generated() {
    let _guard = POOLS_TEST_LOCK.lock().await;
    let params = live_params(&correct_password()).expect("PG_PLUGIN_TEST_HOST not set");

    let table = format!("plugin_test_224_mv_src_{}", uuid::Uuid::new_v4().simple());
    let matview = format!("plugin_test_224_mv_{}", uuid::Uuid::new_v4().simple());

    crate::client::execute_typed(
        &params,
        &format!("DROP MATERIALIZED VIEW IF EXISTS {matview}"),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("drop matview failed: {e}"));
    crate::client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[])
        .await
        .unwrap_or_else(|e| panic!("drop table failed: {e}"));
    crate::client::execute_typed(
        &params,
        &format!("CREATE TABLE {table} (id int PRIMARY KEY, name text)"),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("create table failed: {e}"));
    crate::client::execute_typed(
        &params,
        &format!("CREATE MATERIALIZED VIEW {matview} AS SELECT id, name FROM {table}"),
        &[],
    )
    .await
    .unwrap_or_else(|e| panic!("create matview failed: {e}"));

    let mut req = request_for(&params, "", false);
    req.as_object_mut().unwrap().remove("query");
    req["view_name"] = serde_json::json!(matview);
    req["schema"] = serde_json::json!("public");
    let line = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "get_materialized_view_columns", "params": req});
    let response = crate::rpc::handle_line(&line.to_string())
        .await
        .expect("a request gets a response");
    assert!(
        response.get("error").is_none(),
        "get_materialized_view_columns should succeed; got: {response}"
    );

    let columns = response["result"].as_array().expect("result is an array");
    for col in columns {
        let name = col["name"].as_str().unwrap_or("?");
        assert!(
            col.get("is_generated").is_none(),
            "matview column '{name}' must NOT be is_generated (matviews can't have generated columns)"
        );
    }

    crate::client::execute_typed(
        &params,
        &format!("DROP MATERIALIZED VIEW IF EXISTS {matview}"),
        &[],
    )
    .await
    .ok();
    crate::client::execute_typed(&params, &format!("DROP TABLE IF EXISTS {table}"), &[])
        .await
        .ok();
}

/// Tests that need the servers `tests/podman/env.sh up` starts (TLS, mutual TLS,
/// PgBouncer in both modes, a native Unix socket). They live in one module so CI,
/// which has only the plain server, skips them with a single
/// `--skip client_live_tests::podman::`.
mod podman {
    use super::*;

    #[tokio::test]
    #[ignore = "needs the podman TLS server (tests/podman/env.sh up: PG_PLUGIN_TEST_TLS_PORT/CERTS)"]
    async fn protected_calls_work_over_tls_in_every_mode() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        for mode in ["require", "verify-ca", "verify-full"] {
            let t = tls_transport(mode, false);
            exercise_transport(&t, Some(true)).await;
        }
    }

    /// #237: a server that accepts only the post-quantum `X25519MLKEM768` key
    /// exchange (as AWS RDS can) failed every TLS mode with "error performing
    /// TLS handshake" while the plugin used ring, which has no such group.
    #[tokio::test]
    #[ignore = "needs the podman post-quantum TLS server (tests/podman/env.sh up: PG_PLUGIN_TEST_PQ_TLS_PORT)"]
    async fn tls_connects_to_a_server_that_only_accepts_post_quantum_key_exchange() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        for mode in ["require", "verify-ca", "verify-full"] {
            let mut t = tls_transport(mode, false);
            t.params.port = Some(env_var("PG_PLUGIN_TEST_PQ_TLS_PORT").parse().unwrap());
            POOLS.lock().unwrap().remove(&connection_key(&t.params));
            crate::client::test_connection(&t.params)
                .await
                .unwrap_or_else(|e| panic!("{mode}: {e}"));
        }
    }

    #[tokio::test]
    #[ignore = "needs the podman TLS server (tests/podman/env.sh up: PG_PLUGIN_TEST_TLS_PORT/CERTS)"]
    async fn protected_calls_work_with_a_client_certificate() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = tls_transport("verify-full", true);
        exercise_transport(&t, Some(true)).await;
    }

    #[tokio::test]
    #[ignore = "needs the podman TLS server (tests/podman/env.sh up: PG_PLUGIN_TEST_TLS_PORT/CERTS)"]
    async fn a_read_only_connection_to_a_tls_server_that_demands_a_certificate_fails_cleanly_without_one(
    ) {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let mut t = tls_transport("verify-full", true);
        t.params.ssl_cert = None;
        t.params.ssl_key = None;
        let mut ro = t.params.clone();
        ro.read_only = true;
        POOLS.lock().unwrap().remove(&connection_key(&ro));
        let err = crate::client::test_connection(&ro).await.unwrap_err();
        assert!(!err.is_empty());
        assert!(
            POOLS.lock().unwrap().get(&connection_key(&ro)).is_none(),
            "a failed read-only connection must not stay cached"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs a native PostgreSQL socket (tests/podman/env.sh up: PG_PLUGIN_TEST_UNIX_SOCKET)"]
    async fn protected_calls_work_over_a_unix_socket() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = socket_transport();
        exercise_transport(&t, None).await;
    }

    /// `read_rows` prepares the query to describe its columns. Behind a
    /// transaction pooler another client may have left statements with the
    /// same `s{N}` names on the backend; the read must not collide with them
    /// (`42P05`, #225 review). Pool size 1, so the read lands on that backend.
    #[tokio::test]
    #[ignore = "needs the podman PgBouncers (tests/podman/env.sh up: PG_PLUGIN_TEST_POOLER_PORT)"]
    async fn behind_a_real_transaction_pgbouncer_read_rows_ignores_stale_statement_names() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = pooler_transport(env_var("PG_PLUGIN_TEST_POOLER_PORT").parse().unwrap());
        let mut raw = t.params.clone();
        raw.pooler_mode = None;
        let other = crate::client::oneshot_pool_client(&raw).await.unwrap();
        other
            .batch_execute(
                "DEALLOCATE ALL; DO $$ BEGIN FOR i IN 0..50000 LOOP \
                 EXECUTE 'PREPARE s' || i || ' AS SELECT 1'; END LOOP; END $$",
            )
            .await
            .unwrap();
        let p = &t.params;
        let mut conn = serde_json::json!({
            "driver": "postgresql", "host": p.host, "port": p.port, "database": p.database,
            "username": p.username, "password": p.password, "ssl_mode": p.ssl_mode,
            "pooler_mode": "transaction",
        });
        conn["query"] = serde_json::json!("SELECT 1 AS a, now() AS b");
        let mut session = conn.clone();
        session["session_id"] = serde_json::json!(format!("pgb225_{}", std::process::id()));
        for (label, req) in [("one-shot", &conn), ("session", &session)] {
            let resp = crate::handlers::copy::read_rows(serde_json::json!(1), req).await;
            assert!(resp.get("error").is_none(), "{label}: {resp}");
        }
        crate::handlers::query::release_session(
            serde_json::json!(2),
            &serde_json::json!({"session_id": session["session_id"], "params": conn}),
        )
        .await;
        let _ = other.batch_execute("DEALLOCATE ALL").await;
    }

    #[tokio::test]
    #[ignore = "needs the podman PgBouncers (tests/podman/env.sh up: PG_PLUGIN_TEST_POOLER_PORT)"]
    async fn behind_a_real_transaction_pgbouncer_a_protected_call_leaves_nothing_on_the_backend() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = pooler_transport(env_var("PG_PLUGIN_TEST_POOLER_PORT").parse().unwrap());
        pooler_leaves_nothing_behind(&t, "transaction PgBouncer").await;
    }

    /// A statement that fails after taking a session lock aborts the protected
    /// transaction. The call must end it itself, in the one message that also
    /// releases the lock: when the statement's own error handling rolls back
    /// first, the pooler is free to serve the cleanup from another backend and
    /// the lock stays on the one that took it. Four backends, so it would.
    #[tokio::test]
    #[ignore = "needs the podman PgBouncers (tests/podman/env.sh up: PG_PLUGIN_TEST_MULTI_POOLER_PORT)"]
    async fn behind_a_multi_backend_pgbouncer_a_failing_statement_cannot_strand_a_lock() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = pooler_transport(env_var("PG_PLUGIN_TEST_MULTI_POOLER_PORT").parse().unwrap());
        // A failure at run time, after the lock: `1/0` alone is folded away when planned.
        let fail = "1/(random()*0)::int";
        let direct = crate::client::get_pool_client(&{
            let mut p = base_params();
            p.pooler_mode = None;
            p
        })
        .await
        .unwrap();
        // Other clients keep three of the four backends busy, so the one a call
        // frees is quickly taken by somebody else and the pooler has to pick a
        // backend for whatever the call sends next.
        let mut traffic = Vec::new();
        for _ in 0..3 {
            let mut p = base_params();
            p.port = t.params.port;
            p.pooler_mode = None;
            traffic.push(tokio::spawn(async move {
                let c = crate::client::oneshot_pool_client(&p).await.unwrap();
                loop {
                    let _ = c.simple_query("SELECT pg_sleep(0.005)").await;
                }
            }));
        }
        for (i, what) in ["a result-set query", "a statement that is not a result set"]
            .iter()
            .enumerate()
        {
            for round in 0..40_i64 {
                let key = 7_300_000_i64
                    + i64::from(std::process::id() % 1000) * 100
                    + (i as i64) * 50
                    + round;
                let sql = if i == 0 {
                    format!("SELECT pg_advisory_lock({key}), {fail}")
                } else {
                    format!("DO $$ BEGIN PERFORM pg_advisory_lock({key}); PERFORM {fail}; END $$")
                };
                let err = run_on(&t, &sql, false).await.unwrap_err();
                assert!(err.contains("division by zero"), "{what}: {err}");
                assert!(
                    !err.contains("rolled back"),
                    "{what}: the notice about a rolled-back user transaction leaked: {err}"
                );
                let held: i64 = direct
                    .query_one(
                        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND objid = $1::int AND classid = 0",
                        &[&(key as i32)],
                    )
                    .await
                    .unwrap()
                    .get(0);
                assert_eq!(
                    held, 0,
                    "{what} (round {round}) stranded advisory lock {key} on a backend"
                );
            }
        }
        for task in traffic {
            task.abort();
        }
    }

    /// The one-shot connection a result-set query uses behind a pooler has the
    /// same idle gaps as the shared pool's: PgBouncer queues the call's `BEGIN`
    /// until a backend is free, and a `cancel` that arrives there reaches no
    /// statement. The call must still stop before its query runs.
    #[tokio::test]
    #[ignore = "needs the podman PgBouncers (tests/podman/env.sh up: PG_PLUGIN_TEST_POOLER_PORT)"]
    async fn behind_a_pgbouncer_a_cancel_that_arrives_before_the_query_stops_the_call() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = pooler_transport(env_var("PG_PLUGIN_TEST_POOLER_PORT").parse().unwrap());
        let request_id = 8_202_101_u64;

        // The pooler has one backend: hold it so the call queues behind this.
        let holder = crate::client::oneshot_pool_client(&t.params).await.unwrap();
        holder.batch_execute("BEGIN").await.unwrap();
        holder.batch_execute("SELECT 1").await.unwrap();

        let call = async {
            let response = crate::handlers::read_only::execute_read_only_query(
                serde_json::json!(request_id),
                &request_for(&t.params, "SELECT pg_sleep(20)", false),
            )
            .await;
            response["error"]["message"].as_str().map(str::to_string)
        };
        let cancel_then_free = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            crate::cancel::cancel(request_id).await;
            holder.batch_execute("ROLLBACK").await.unwrap();
        };
        let started = std::time::Instant::now();
        let (outcome, ()) = tokio::join!(call, cancel_then_free);
        let err = outcome.expect("a cancelled call must not run its query");
        assert!(err.contains("canceling statement"), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the query ran to completion after the cancel"
        );
    }

    /// Behind a pooler a statement that is not a result set (here `DO`) runs on the
    /// shared pool, not on a one-shot connection. It still must not leave state on
    /// the backend the pooler keeps.
    #[tokio::test]
    #[ignore = "needs the podman PgBouncers (tests/podman/env.sh up: PG_PLUGIN_TEST_POOLER_PORT)"]
    async fn behind_a_real_pgbouncer_a_statement_that_is_not_a_result_set_leaves_nothing_either() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = pooler_transport(env_var("PG_PLUGIN_TEST_POOLER_PORT").parse().unwrap());
        let key = 7_202_960_i64;
        run_on(
            &t,
            &format!("DO $$ BEGIN PERFORM pg_advisory_lock({key}); END $$"),
            false,
        )
        .await
        .unwrap();
        let mut direct = base_params();
        direct.pooler_mode = None;
        let c = crate::client::get_pool_client(&direct).await.unwrap();
        let held: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND objid = $1::int8::oid",
                &[&key],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            held, 0,
            "a DO block left an advisory lock behind the pooler"
        );
    }

    #[tokio::test]
    #[ignore = "needs the podman TLS server (tests/podman/env.sh up: PG_PLUGIN_TEST_TLS_PORT/CERTS)"]
    async fn an_abandoned_call_is_cancelled_over_tls_and_mutual_tls() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        for t in [
            tls_transport("verify-full", false),
            tls_transport("verify-full", true),
        ] {
            an_abandoned_call_stops_its_statement_over(&t).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs a native PostgreSQL socket (tests/podman/env.sh up: PG_PLUGIN_TEST_UNIX_SOCKET)"]
    async fn an_abandoned_call_is_cancelled_over_a_unix_socket() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        an_abandoned_call_stops_its_statement_over(&socket_transport()).await;
    }

    #[tokio::test]
    #[ignore = "needs the podman PgBouncers (tests/podman/env.sh up: PG_PLUGIN_TEST_POOLER_PORT)"]
    async fn a_cancel_reaches_a_statement_running_behind_a_transaction_pgbouncer() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let t = pooler_transport(env_var("PG_PLUGIN_TEST_POOLER_PORT").parse().unwrap());
        let request_id = 8_202_100_u64;
        let call = {
            let req = request_for(&t.params, "SELECT pg_sleep(30)", false);
            async move {
                crate::handlers::read_only::execute_read_only_query(
                    serde_json::json!(request_id),
                    &req,
                )
                .await
            }
        };
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            crate::cancel::cancel(request_id).await;
        };
        let started = std::time::Instant::now();
        let (response, ()) = tokio::join!(call, cancel);
        assert!(
            response.get("error").is_some(),
            "a cancelled statement must answer with an error: {response}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the cancel did not reach the statement behind the pooler"
        );
    }

    #[tokio::test]
    #[ignore = "needs the podman TLS server (tests/podman/env.sh up: PG_PLUGIN_TEST_TLS_PORT/CERTS)"]
    async fn every_method_respects_a_read_only_connection_over_mutual_tls() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        every_method_respects_a_read_only_connection(&tls_transport("verify-full", true)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs a native PostgreSQL socket (tests/podman/env.sh up: PG_PLUGIN_TEST_UNIX_SOCKET)"]
    async fn every_method_respects_a_read_only_connection_over_a_unix_socket() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        every_method_respects_a_read_only_connection(&socket_transport()).await;
    }

    /// Needs a PgBouncer in transaction mode in front of the same database:
    /// `PG_PLUGIN_TEST_POOLER_PORT=<port>`. Not run in CI.
    #[tokio::test]
    #[ignore = "needs a transaction-mode PgBouncer (PG_PLUGIN_TEST_POOLER_PORT)"]
    async fn protected_calls_work_behind_a_transaction_pooler_and_leak_nothing() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let port: u16 = std::env::var("PG_PLUGIN_TEST_POOLER_PORT")
            .expect("PG_PLUGIN_TEST_POOLER_PORT")
            .parse()
            .unwrap();
        let f = RoFixture::new("pooler").await;
        let mut pooled = f.params.clone();
        pooled.port = Some(port);
        pooled.pooler_mode = Some("transaction".into());
        let request = |query: &str, read_only: bool| {
            let mut req = ro_request(&pooled, query, read_only);
            req["params"]["pooler_mode"] = serde_json::json!("transaction");
            req
        };
        let run = |query: String, read_only: bool| {
            let req = request(&query, read_only);
            async move {
                let response =
                    crate::handlers::read_only::execute_read_only_query(serde_json::json!(1), &req)
                        .await;
                match response.get("error") {
                    Some(e) => Err(e["message"].as_str().unwrap_or("").to_string()),
                    None => Ok(response["result"].clone()),
                }
            }
        };

        for read_only in [false, true] {
            let rows = run(format!("SELECT id FROM {} ORDER BY id", f.table), read_only)
                .await
                .unwrap();
            assert_eq!(rows["rows"], serde_json::json!([[1], [2], [3]]));
            for sql in [
                format!("INSERT INTO {} VALUES (4)", f.table),
                format!("SELECT {}()", f.func),
                format!("DELETE FROM {} RETURNING id", f.table),
            ] {
                let err = run(sql.clone(), read_only).await.expect_err(&sql);
                assert!(err.contains("read-only transaction"), "{sql}: {err}");
            }
        }
        assert_eq!(f.count().await, 3);

        // Whatever backend the pooler hands out next must still be writable.
        let c = writable(&pooled).await;
        for _ in 0..4 {
            c.batch_execute(&format!("INSERT INTO {} VALUES (8)", f.table))
                .await
                .expect("a writable call behind the pooler must still write");
        }
        drop(c);
        assert_eq!(f.count().await, 7);
        f.cleanup().await;
    }

    /// Needs a PgBouncer in **session** mode in front of the same database:
    /// `PG_PLUGIN_TEST_SESSION_POOLER_PORT=<port>`. Not run in CI. PgBouncer rejects
    /// `-c default_transaction_read_only=on` in the startup packet in every pool
    /// mode, which once made a read-only connection to it impossible to open.
    #[tokio::test]
    #[ignore = "needs a session-mode PgBouncer (PG_PLUGIN_TEST_SESSION_POOLER_PORT)"]
    async fn a_read_only_connection_opens_through_a_session_mode_pooler() {
        let _guard = POOLS_TEST_LOCK.lock().await;
        let port: u16 = std::env::var("PG_PLUGIN_TEST_SESSION_POOLER_PORT")
            .expect("PG_PLUGIN_TEST_SESSION_POOLER_PORT")
            .parse()
            .unwrap();
        let f = RoFixture::new("sesspool").await;
        for mode in [None, Some("session")] {
            let mut ro = f.params.clone();
            ro.port = Some(port);
            ro.read_only = true;
            ro.pooler_mode = mode.map(str::to_string);
            crate::client::test_connection(&ro).await.unwrap();
            let c = crate::client::get_pool_client(&ro).await.unwrap();
            let err = c
                .batch_execute(&format!("INSERT INTO {} VALUES (6)", f.table))
                .await
                .unwrap_err();
            assert!(
                crate::client::format_pg_error(&err).contains("read-only transaction"),
                "{mode:?}"
            );
        }
        assert_eq!(f.count().await, 3);
        f.cleanup().await;
    }
}
