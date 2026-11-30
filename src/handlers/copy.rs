//! Table-copy read path: a lossless, optionally-snapshot `read_rows` RPC for
//! host-driven table-to-table copy (issue #207). Unlike `execute_query`, which
//! formats values for display (truncates `BYTEA` to a 10 KB preview, drops
//! fractional seconds and the timezone offset on timestamps), `read_rows`
//! extracts full-precision values via [`extract::extract_value_lossless`] and
//! returns the PostgreSQL type name + OID per column so the host can plan the
//! conversion.
//!
//! With a `session_id`, the first call opens a `REPEATABLE READ READ ONLY`
//! transaction on a pinned connection; subsequent pages reuse that connection
//! and its snapshot, so rows are not skipped or repeated when the table changes
//! between pages. Release with the existing `release_session` RPC (ROLLBACK).

use serde_json::{json, Value};

use crate::client;
use crate::extract::extract_value_lossless;
use crate::handlers::query::{apply_search_path_local, returns_result_set};
use crate::models::{inner_params, ConnectionParams};
use crate::session;
use crate::utils::pagination::build_paginated_query;

use deadpool_postgres::Object as PgClient;

/// `BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY` — the snapshot the first
/// page of a session-pinned copy opens. `READ ONLY` lets PostgreSQL apply the
/// snapshot cheaply and refuses any write the host might accidentally send.
const BEGIN_SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Default page size when the host omits `limit`. Capped to keep a single
/// response bounded; the host pages for more.
const DEFAULT_PAGE_SIZE: u32 = 1000;

/// `read_rows` — lossless, optionally-snapshot read for table-to-table copy.
///
/// Request params: `query` (str), `limit` (u32, optional), `page` (u64,
/// default 1), `session_id` (str, optional), `schema` (str, optional), plus
/// connection params via `inner_params`.
///
/// Response: `{ columns: [{ name, type, oid }], rows: [[...]], has_more,
/// page, page_size }`. With `session_id`, the connection is pinned to the
/// session across pages (one `REPEATABLE READ READ ONLY` snapshot); release
/// with `release_session`.
pub async fn read_rows(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));

    let query = match params.get("query").and_then(Value::as_str) {
        Some(q) if !q.trim().is_empty() => q.to_string(),
        _ => return crate::rpc::error_response(id, -32602, "read_rows: 'query' is required"),
    };

    let page: u64 = params
        .get("page")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let page_size: u32 = params
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(DEFAULT_PAGE_SIZE);
    let schema = params
        .get("schema")
        .and_then(Value::as_str)
        .map(str::to_string);
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);

    match run_read_rows(
        &conn_params,
        &query,
        page,
        page_size,
        schema,
        session_id,
        &id,
    )
    .await
    {
        Ok(result) => crate::rpc::ok_response(id, result),
        Err(e) => crate::rpc::error_response(id, -32603, &e),
    }
}

async fn run_read_rows(
    conn_params: &ConnectionParams,
    query: &str,
    page: u64,
    page_size: u32,
    schema: Option<String>,
    session_id: Option<String>,
    id: &Value,
) -> Result<Value, String> {
    // A copy reads a result set; a non-result-set statement is a caller error
    // (the host builds `SELECT ... FROM table`, but guard anyway).
    if !returns_result_set(query) {
        return Err(
            "read_rows: query must be a SELECT/WITH/VALUES/TABLE result-set statement".into(),
        );
    }

    let final_query =
        build_paginated_query(query, page_size, u32::try_from(page).unwrap_or(u32::MAX));

    match session_id {
        Some(sid) => {
            run_snapshot(conn_params, &final_query, page, page_size, schema, sid, id).await
        }
        None => run_one_shot(conn_params, &final_query, page, page_size, schema, id).await,
    }
}

/// One-shot lossless read (no `session_id`): borrow a connection, run the
/// query, return the connection to the pool. No snapshot — rows may shift if
/// the table changes between pages. The host uses `session_id` when it needs
/// a stable snapshot.
async fn run_one_shot(
    conn_params: &ConnectionParams,
    final_query: &str,
    page: u64,
    page_size: u32,
    schema: Option<String>,
    id: &Value,
) -> Result<Value, String> {
    let cancel_guard = crate::cancel::CancelGuard::reserve(id.as_u64());
    let pg_client = client::get_pool_client(conn_params).await?;
    cancel_guard.attach(&pg_client, conn_params.clone());

    if let Some(schema) = &schema {
        apply_search_path_local(&pg_client, schema).await?;
    }

    let result = fetch_lossless(&pg_client, final_query, page, page_size).await;
    drop(cancel_guard);
    result
}

/// Session-pinned snapshot read: the first call opens a `REPEATABLE READ READ
/// ONLY` transaction on a pinned connection; subsequent pages reuse that
/// connection and its snapshot. The connection stays pinned until
/// `release_session` (ROLLBACK) or the idle sweep (30 min).
async fn run_snapshot(
    conn_params: &ConnectionParams,
    final_query: &str,
    page: u64,
    page_size: u32,
    schema: Option<String>,
    session_id: String,
    id: &Value,
) -> Result<Value, String> {
    let mut slot = session::lock(&session_id).await;
    let pinned = slot.take();

    let cancel_guard = crate::cancel::CancelGuard::reserve(id.as_u64());

    // First page: open a fresh connection and BEGIN the snapshot. Subsequent
    // pages: reuse the pinned connection (its transaction is already open).
    let (pg_client, opened_txn) = match pinned {
        Some(client) => {
            cancel_guard.attach(&client, conn_params.clone());
            (client, false)
        }
        None => {
            let client = client::get_pool_client(conn_params).await?;
            cancel_guard.attach(&client, conn_params.clone());
            client.batch_execute(BEGIN_SNAPSHOT).await.map_err(|e| {
                // The connection is not yet pinned; on error it returns to the
                // pool. (BEGIN failure is rare: server-side misconfig.)
                format!(
                    "read_rows: BEGIN snapshot failed: {}",
                    client::format_pg_error(&e)
                )
            })?;
            (client, true)
        }
    };

    if let Some(schema) = &schema {
        // `SET LOCAL` inside the transaction, scoped to the snapshot.
        if let Err(e) = apply_search_path_local(&pg_client, schema).await {
            // A failed SET LOCAL aborts the transaction if one is open.
            cleanup_on_error(&pg_client, opened_txn).await;
            return Err(e);
        }
    }

    match fetch_lossless(&pg_client, final_query, page, page_size).await {
        Ok(result) => {
            // Keep the connection pinned for the next page. `DROP` of the
            // `CancelGuard` detaches the cancel registration.
            drop(cancel_guard);
            slot.pin(pg_client);
            Ok(result)
        }
        Err(e) => {
            cleanup_on_error(&pg_client, opened_txn).await;
            drop(cancel_guard);
            Err(e)
        }
    }
}

/// On any error after BEGIN: ROLLBACK so the connection returns to the pool
/// clean (the caller owns the `PgClient` and drops it on the `Err` path, which
/// returns the `deadpool::Object` to the pool). Do NOT re-pin — a failed
/// statement leaves the transaction aborted, and re-pinning would strand the
/// 25P02 cascade for the next page.
async fn cleanup_on_error(pg_client: &PgClient, opened_txn: bool) {
    if opened_txn {
        // ROLLBACK is the one command the server still accepts in an aborted
        // transaction. Ignore failure — the `Object` drop discards a broken
        // connection anyway.
        let _ = pg_client.batch_execute("ROLLBACK").await;
    }
}

/// Run the paginated query on `pg_client` and extract lossless rows + column
/// type metadata. The `+1` row probe (page_size + 1, set by
/// `build_paginated_query`) determines `has_more`.
async fn fetch_lossless(
    pg_client: &PgClient,
    final_query: &str,
    page: u64,
    page_size: u32,
) -> Result<Value, String> {
    let rows = pg_client
        .query_typed(final_query, &[])
        .await
        .map_err(|e| format!("read_rows: query failed: {}", client::format_pg_error(&e)))?;

    // Column metadata from the first row (or an empty array if no rows).
    // `Row::columns()` borrows the row; collect name/type-name/oid up front.
    let columns: Vec<Value> = if rows.is_empty() {
        Vec::new()
    } else {
        rows[0]
            .columns()
            .iter()
            .map(|c| {
                json!({
                    "name": c.name(),
                    "type": c.type_().name(),
                    "oid": c.type_().oid(),
                })
            })
            .collect()
    };

    let has_more = rows.len() > page_size as usize;
    let result_rows: Vec<Value> = rows
        .iter()
        .take(page_size as usize)
        .map(|row| {
            let values: Vec<Value> = (0..row.columns().len())
                .map(|i| extract_value_lossless(row, i))
                .collect();
            Value::Array(values)
        })
        .collect();

    Ok(json!({
        "columns": columns,
        "rows": result_rows,
        "has_more": has_more,
        "page": page,
        "page_size": page_size,
    }))
}
