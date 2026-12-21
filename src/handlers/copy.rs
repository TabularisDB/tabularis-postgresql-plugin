//! Table-copy path for host-driven table-to-table copy (issue #207):
//!
//! - `read_rows` — a lossless, optionally-snapshot read. Unlike `execute_query`,
//!   which formats values for display (truncates `BYTEA` to a 10 KB preview,
//!   drops fractional seconds and the timezone offset on timestamps),
//!   `read_rows` returns every value the way PostgreSQL itself prints it
//!   (`col::text`), except types whose JSON form is native (bool, integers,
//!   floats) or that need an encoding (`bytea` → `BLOB:` base64) — see
//!   [`classify_column`]. It also returns the source type name + OID per
//!   column so the host can plan the conversion. With a `session_id`,
//!   the first call opens a `REPEATABLE READ READ ONLY` transaction on a pinned
//!   connection; subsequent pages reuse that connection and its snapshot, so
//!   rows are not skipped or repeated when the table changes between pages.
//!   Release with the existing `release_session` RPC (ROLLBACK).
//!
//! - `insert_records` — a batch typed insert for writing copied rows back to a
//!   PostgreSQL target. Reuses [`binding::bind_pg_value`] (the lossless typed
//!   cascade) with column types discovered once per batch, in one transaction
//!   on a one-shot connection (`BEGIN`/`COMMIT`/`ROLLBACK`), so a batch that
//!   fails writes none of its rows.

use serde_json::{json, Value};
use tokio_postgres::types::{ToSql, Type};

use crate::binding::{bind_pg_value, BindOptions, TypedPgParam};
use crate::client;
use crate::client::ColumnTypeInfo;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::extract::extract_value_lossless;
use crate::handlers::query::{
    apply_search_path_local, base_search_path, returns_result_set, BaseSearchPath,
};
use crate::models::{inner_params, ConnectionParams};
use crate::session;
use crate::utils::pagination::{build_paginated_query, trim_statement_end};

use deadpool_postgres::Object as PgClient;

/// The query and source column metadata each active copy session DECLAREd its
/// cursor for, so a second `read_rows` call with the same `session_id` but a
/// *different* query is rejected instead of silently returning the old
/// cursor's rows (#220 item 5), and later pages report the same `columns`
/// without re-preparing. Cleared on `release_session`.
struct CopySession {
    query: String,
    columns: Vec<Value>,
}

fn copy_session_queries() -> &'static Mutex<HashMap<String, CopySession>> {
    static QUERIES: OnceLock<Mutex<HashMap<String, CopySession>>> = OnceLock::new();
    QUERIES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear the stored query for a copy session. Called by `release_session`
/// when the host releases the session (#220 item 5).
pub fn clear_copy_session_query(session_id: &str) {
    copy_session_queries().lock().unwrap().remove(session_id);
}

/// Pins the server's text output format for the read, so values don't depend
/// on the connection's startup script: ISO dates, `postgres` intervals,
/// shortest-exact floats (PostgreSQL 12+), hex bytea, UTC offsets. `SET LOCAL`
/// — reverted when the read transaction ends. `lc_monetary` is not pinned:
/// scalar `money` is read as `::numeric::text`, but `money[]` and money inside
/// a composite keep the server's locale form.
const TEXT_OUTPUT_SETTINGS: &str = "SET LOCAL DateStyle = 'ISO, MDY'; \
     SET LOCAL IntervalStyle = 'postgres'; \
     SET LOCAL extra_float_digits = 3; \
     SET LOCAL bytea_output = 'hex'; \
     SET LOCAL TimeZone = 'UTC'";

/// The connection a read runs on. Behind a transaction pooler it is a one-shot
/// connection, and the read transaction starts with `DEALLOCATE ALL`
/// ([`clear_pooler_statements`]): `describe_columns` creates a named statement,
/// whose name can collide with one another client left on the pooler's backend
/// (`42P05`, #160/#163). A fresh client also has no cached type-lookup
/// statement for `DEALLOCATE ALL` to invalidate — the same pairing as
/// `query.rs`'s `pin_pooled_txn` (#225).
async fn read_client(conn_params: &ConnectionParams) -> Result<PgClient, String> {
    if conn_params.is_transaction_pooler() {
        client::oneshot_pool_client(conn_params).await
    } else {
        client::get_pool_client(conn_params).await
    }
}

/// `DEALLOCATE ALL` inside the open read transaction behind a transaction
/// pooler (see [`read_client`]); a no-op otherwise.
async fn clear_pooler_statements(
    pg_client: &PgClient,
    conn_params: &ConnectionParams,
) -> Result<(), String> {
    if conn_params.is_transaction_pooler() {
        pg_client
            .batch_execute("DEALLOCATE ALL")
            .await
            .map_err(|e| format!("read_rows: setup failed: {}", client::format_pg_error(&e)))?;
    }
    Ok(())
}

/// How `read_rows` returns one column of the source query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnRead {
    /// Decode the binary value: its JSON form is a native JSON type (bool,
    /// integer, float) or needs an encoding the text form doesn't give (bytea
    /// → `BLOB:` base64), or the text form is the value itself (text, uuid).
    Native,
    /// `col::numeric::text` — money as a plain decimal (`"123.45"`), not the
    /// locale-formatted `$123.45` (#220 item 3).
    MoneyAsNumeric,
    /// `col::text` — PostgreSQL's own output function. Everything else: dates
    /// and times, interval, numeric, json/jsonb, enums, network types, bit,
    /// arrays, ranges, multiranges and composites (#225). Hand-written
    /// decoders for these kept diverging from the server's text (#220, #222).
    Text,
}

pub(crate) fn classify_column(ty: &Type) -> ColumnRead {
    match *ty {
        Type::BOOL
        | Type::INT2
        | Type::INT4
        | Type::INT8
        | Type::OID
        | Type::FLOAT4
        | Type::FLOAT8
        | Type::BYTEA
        | Type::TEXT
        | Type::VARCHAR
        | Type::BPCHAR
        | Type::NAME
        | Type::UUID => ColumnRead::Native,
        Type::MONEY => ColumnRead::MoneyAsNumeric,
        _ => ColumnRead::Text,
    }
}

/// `query` wrapped so every non-native column comes back as server-produced
/// text, or `None` when no column needs it (the query then runs unchanged).
/// The positional alias list (`AS tabularis_q(c1, …)`) makes duplicate or
/// unnamed source columns (`SELECT 1, 1`) addressable. `query` must already be
/// trimmed with [`trim_statement_end`]; it sits on its own lines so a
/// trailing comment can't swallow the closing paren.
pub(crate) fn text_projection(query: &str, reads: &[ColumnRead]) -> Option<String> {
    if reads.iter().all(|r| *r == ColumnRead::Native) {
        return None;
    }
    let select: Vec<String> = reads
        .iter()
        .enumerate()
        .map(|(i, r)| match r {
            ColumnRead::Native => format!("c{}", i + 1),
            ColumnRead::MoneyAsNumeric => format!("c{}::numeric::text", i + 1),
            ColumnRead::Text => format!("c{}::text", i + 1),
        })
        .collect();
    let aliases: Vec<String> = (1..=reads.len()).map(|i| format!("c{i}")).collect();
    Some(format!(
        "SELECT {} FROM (\n{query}\n) AS tabularis_q({})",
        select.join(", "),
        aliases.join(", ")
    ))
}

/// Prepare `query` to learn its source columns: the `columns` metadata the
/// response reports (the source type, not `text`), and how to read each.
/// Works for a zero-row result, unlike reading metadata off the first row.
/// The statement is dropped right away; it's prepared inside the read
/// transaction, so a transaction pooler keeps it on this backend (#160).
async fn describe_columns(
    pg_client: &PgClient,
    query: &str,
) -> Result<(Vec<Value>, Vec<ColumnRead>), String> {
    let stmt = pg_client
        .prepare(query)
        .await
        .map_err(|e| format!("read_rows: query failed: {}", client::format_pg_error(&e)))?;
    let columns = stmt
        .columns()
        .iter()
        .map(|c| json!({ "name": c.name(), "type": c.type_().name(), "oid": c.type_().oid() }))
        .collect();
    let reads = stmt
        .columns()
        .iter()
        .map(|c| classify_column(c.type_()))
        .collect();
    Ok((columns, reads))
}

/// `BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY` — the snapshot the first
/// page of a session-pinned copy opens. `READ ONLY` lets PostgreSQL apply the
/// snapshot cheaply and refuses any write the host might accidentally send.
const BEGIN_SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Default page size when the host omits `limit`. Capped to keep a single
/// response bounded; the host pages for more.
const DEFAULT_PAGE_SIZE: u32 = 1000;

/// Upper bound on the requested `limit`, clamped in `read_rows` before it
/// reaches either path. Prevents a hostile or careless `limit: u32::MAX` from
/// driving the cursor-path FETCH loop into millions of round-trips (the byte
/// budget only caps large rows; small rows sail through), and from
/// materializing an unbounded `Vec<Row>` on the one-shot path (#215).
const MAX_PAGE_SIZE: u32 = 100_000;

/// Maximum approximate JSON-serialized size (bytes) of the `rows` array in a
/// single `read_rows` response on the session/cursor path. Stops adding rows
/// once this budget is exceeded (always returning at least one row), then
/// `MOVE BACKWARD 1`s the single unreturned over-budget row so the next page's
/// `FETCH` picks it up — no data loss, no host change (#215). The one-shot
/// path (no `session_id`) is row-count-capped only (its `LIMIT/OFFSET`
/// arithmetic assumes `page_size` rows per page).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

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
    let page_size = match parse_page_size(params.get("limit")) {
        Ok(n) => n,
        Err(e) => return crate::rpc::error_response(id, -32602, &e),
    };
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

/// Parse `read_rows`'s `limit`. Absent or `null` → [`DEFAULT_PAGE_SIZE`]. A
/// negative or non-integer value is an error rather than a silent default
/// (#225). Otherwise clamped to `1..=MAX_PAGE_SIZE`:
/// - Floor at 1: `FETCH FORWARD 0` returns 0 rows and the cursor
///   `has_more = rows_returned >= page_size` rule would loop forever on empty
///   pages (#214 review finding).
/// - Cap at `MAX_PAGE_SIZE`: the cursor FETCH loop does one round-trip per row
///   when the byte budget is hit (#215 review finding).
pub(crate) fn parse_page_size(limit: Option<&Value>) -> Result<u32, String> {
    let n = match limit {
        None | Some(Value::Null) => return Ok(DEFAULT_PAGE_SIZE),
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("read_rows: 'limit' must be a non-negative integer, got {v}"))?,
    };
    Ok(u32::try_from(n).unwrap_or(u32::MAX).clamp(1, MAX_PAGE_SIZE))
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

    // The session path pages through a server-side cursor (`DECLARE` + `FETCH
    // FORWARD`) on the pinned connection — linear in table size and one stable
    // row order, unlike `LIMIT/OFFSET` (#214 item 4). The cursor DECLAREs from
    // the raw `query` (no pagination clause), so pass it through unwrapped.
    // The one-shot path keeps `LIMIT/OFFSET` (it makes no consistency/order
    // promise), so it still gets the paginated statement.
    match session_id {
        Some(sid) => run_snapshot(conn_params, query, page, page_size, schema, sid, id).await,
        None => run_one_shot(conn_params, query, page, page_size, schema, id).await,
    }
}

/// One-shot lossless read (no `session_id`): borrow a connection, run the
/// query, return the connection to the pool. No snapshot — rows may shift if
/// the table changes between pages. The host uses `session_id` when it needs
/// a stable snapshot.
///
/// The read runs inside a `BEGIN READ ONLY`/`ROLLBACK` wrapper so the optional
/// `schema` filter and the output settings (`SET LOCAL`) take effect — `SET
/// LOCAL` outside a transaction is a no-op.
async fn run_one_shot(
    conn_params: &ConnectionParams,
    query: &str,
    page: u64,
    page_size: u32,
    schema: Option<String>,
    id: &Value,
) -> Result<Value, String> {
    let cancel_guard = crate::cancel::CancelGuard::reserve(id.as_u64());
    let pg_client = read_client(conn_params).await?;
    cancel_guard.attach(&pg_client, conn_params.clone());
    let base = match schema {
        Some(_) => base_search_path(conn_params, &pg_client).await?,
        None => BaseSearchPath::SnapshotOrLive,
    };

    pg_client
        .batch_execute("BEGIN READ ONLY")
        .await
        .map_err(|e| format!("read_rows: BEGIN failed: {}", client::format_pg_error(&e)))?;

    let result = async {
        clear_pooler_statements(&pg_client, conn_params).await?;
        pg_client
            .batch_execute(TEXT_OUTPUT_SETTINGS)
            .await
            .map_err(|e| format!("read_rows: setup failed: {}", client::format_pg_error(&e)))?;
        if let Some(schema) = &schema {
            apply_search_path_local(&pg_client, schema, base).await?;
        }
        let paged =
            build_paginated_query(query, page_size, u32::try_from(page).unwrap_or(u32::MAX));
        let paged = trim_statement_end(&paged);
        let (columns, reads) = describe_columns(&pg_client, paged).await?;
        let final_query = text_projection(paged, &reads);
        fetch_lossless(
            &pg_client,
            final_query.as_deref().unwrap_or(paged),
            columns,
            page,
            page_size,
        )
        .await
    }
    .await;
    // Always ROLLBACK: a read-only transaction has nothing to commit, and
    // ROLLBACK also reverts any session-level GUC the query set inside it
    // (`set_config(.., false)`, plain `SET`), which COMMIT would leak to the
    // next borrower of this pooled connection (#225). GUCs set before BEGIN —
    // the startup script and `app.tabularis_base_search_path` (#51) — are
    // untouched, which is why this is not `RESET ALL`.
    let _ = pg_client.batch_execute("ROLLBACK").await;
    drop(cancel_guard);
    result
}

/// Session-pinned snapshot read: the first call for a session (no connection
/// was already pinned) opens a `REPEATABLE READ READ ONLY` transaction on a
/// pinned connection and `DECLARE`s a `SCROLL` server-side cursor from the
/// host's `query`, then `FETCH FORWARD`s a page at a time (bounded by a byte
/// budget). Subsequent pages — and retried `page=1` calls — reuse the pinned
/// connection and `FETCH FORWARD` from the same cursor. The cursor lives and
/// dies with the pinned transaction, so `release_session` (ROLLBACK) drops it
/// with no explicit `CLOSE`.
///
/// A subsequent call with the same `session_id` but a *different* `query` is
/// rejected — the cursor is already open for the first query, and silently
/// returning its rows with the old columns would be a data-correctness bug
/// (#220 item 5).
///
/// A cursor is linear in the table size (one scan, no `OFFSET` re-read) and
/// gives one stable row order — unlike the `LIMIT/OFFSET` paging the one-shot
/// path uses (#214 item 4).
async fn run_snapshot(
    conn_params: &ConnectionParams,
    query: &str,
    page: u64,
    page_size: u32,
    schema: Option<String>,
    session_id: String,
    id: &Value,
) -> Result<Value, String> {
    let mut slot = session::lock(&session_id).await;
    let pinned = slot.take();
    let pinned_was_none = pinned.is_none();

    let cancel_guard = crate::cancel::CancelGuard::reserve(id.as_u64());

    // First page: open a fresh connection and BEGIN the snapshot. Subsequent
    // pages: reuse the pinned connection (its transaction is already open).
    // The server version is read on the first page only, before `BEGIN`, so it
    // takes no part in the snapshot; later pages never set the path.
    let (pg_client, base) = match pinned {
        Some(client) => {
            cancel_guard.attach(&client, conn_params.clone());
            (client, BaseSearchPath::SnapshotOrLive)
        }
        None => {
            let client = read_client(conn_params).await?;
            cancel_guard.attach(&client, conn_params.clone());
            let base = match schema {
                Some(_) => base_search_path(conn_params, &client).await?,
                None => BaseSearchPath::SnapshotOrLive,
            };
            client.batch_execute(BEGIN_SNAPSHOT).await.map_err(|e| {
                // The connection is not yet pinned; on error it returns to the
                // pool. (BEGIN failure is rare: server-side misconfig.)
                format!(
                    "read_rows: BEGIN snapshot failed: {}",
                    client::format_pg_error(&e)
                )
            })?;
            (client, base)
        }
    };

    // The cursor is declared once, on the first call for this session (when no
    // connection was already pinned). Keying off `pinned.is_none()` — not the
    // client-supplied `page` number — means a retried/duplicate `page=1` call
    // that finds an already-pinned connection reuses the existing cursor via
    // FETCH instead of re-DECLAREing (which would error "cursor already exists"
    // and tear down the live snapshot) (#214 review finding).
    let needs_declare = pinned_was_none;
    // If the cursor is already declared (not the first call), the query must
    // match the one the cursor was declared for. A different query with the
    // same session_id (without a `release_session` in between) would silently
    // return the old cursor's rows with the old cursor's columns — reject it
    // (#220 item 5).
    if !needs_declare {
        let mismatch = copy_session_queries()
            .lock()
            .unwrap()
            .get(&session_id)
            .is_some_and(|stored| stored.query != query);
        if mismatch {
            drop(cancel_guard);
            cleanup_on_error(&pg_client, true).await;
            return Err(format!(
                "read_rows: query mismatch for session '{session_id}': \
                 a cursor is already open for a different query; \
                 call release_session first"
            ));
        }
    }
    // `schema` (SET LOCAL search_path) must run before DECLARE so the query
    // resolves names under it. Skip on later pages — already in effect.
    if needs_declare {
        let declared = async {
            clear_pooler_statements(&pg_client, conn_params).await?;
            pg_client
                .batch_execute(TEXT_OUTPUT_SETTINGS)
                .await
                .map_err(|e| format!("read_rows: setup failed: {}", client::format_pg_error(&e)))?;
            if let Some(schema) = &schema {
                apply_search_path_local(&pg_client, schema, base).await?;
            }
            // The lexer-based trim drops trailing comments, `;` and whitespace
            // (#214, #220 item 7, #222, #225: `select 1 -- c\n`). `describe_columns`
            // prepares it via the extended protocol, so a multi-statement `query`
            // is rejected here the same way the one-shot path rejects it.
            let trimmed = trim_statement_end(query);
            let (columns, reads) = describe_columns(&pg_client, trimmed).await?;
            let cursor_query = text_projection(trimmed, &reads);
            let cursor_query = cursor_query.as_deref().unwrap_or(trimmed);
            // `SCROLL` (not `NO SCROLL`): the byte-budget row loop may `MOVE
            // BACKWARD` to rewind rows it fetched but didn't return (budget hit),
            // which requires a scrollable cursor. Verified cheap: a SCROLL cursor
            // on a 200K-row table with ORDER BY streams in ~40 ms (does not
            // materialize), and MOVE BACKWARD 500 is 0.2 ms. The query sits in
            // parentheses on its own lines so a trailing clause (e.g. `ORDER BY`)
            // binds to the subquery and a comment can't swallow the `)`.
            let declare = format!(
                "DECLARE {} SCROLL CURSOR FOR (\n{cursor_query}\n)",
                cursor_name(&session_id)
            );
            pg_client.query_typed(&declare, &[]).await.map_err(|e| {
                format!(
                    "read_rows: DECLARE cursor failed: {}",
                    client::format_pg_error(&e)
                )
            })?;
            Ok::<_, String>(columns)
        }
        .await;
        match declared {
            // Record the query for this session so a later `read_rows` with a
            // different query is rejected instead of silently returning the old
            // cursor's rows (#220 item 5).
            Ok(columns) => {
                copy_session_queries().lock().unwrap().insert(
                    session_id.clone(),
                    CopySession {
                        query: query.to_string(),
                        columns,
                    },
                );
            }
            Err(e) => {
                // Drop the cancel guard BEFORE cleanup so a re-sent cancel
                // can't interrupt the ROLLBACK itself (the guard's registered
                // action would fire pg_cancel_backend at this connection).
                drop(cancel_guard);
                cleanup_on_error(&pg_client, true).await;
                return Err(e);
            }
        }
    }

    let columns = copy_session_queries()
        .lock()
        .unwrap()
        .get(&session_id)
        .map(|s| s.columns.clone())
        .unwrap_or_default();
    let cursor = cursor_name(&session_id);
    match fetch_cursor(&pg_client, &cursor, columns, page, page_size).await {
        Ok(result) => {
            drop(cancel_guard);
            slot.pin(pg_client);
            Ok(result)
        }
        Err(e) => {
            // Drop the cancel guard BEFORE cleanup so a re-sent cancel can't
            // interrupt the ROLLBACK (#214 review finding).
            drop(cancel_guard);
            cleanup_on_error(&pg_client, true).await;
            Err(e)
        }
    }
}

/// Build a deterministic, identifier-safe cursor name for a copy session, so
/// page 2 reuses the cursor page 1 declared. The session_id is host-generated
/// (not user-controlled), but it is sanitized to `[A-Za-z0-9_]` and length-
/// capped anyway, prefixed with a fixed namespace so it cannot collide with a
/// user-declared cursor. Identifiers in PostgreSQL are at most 63 bytes after
/// truncation; keep well under that.
fn cursor_name(session_id: &str) -> String {
    const MAX: usize = 50;
    let mut name = String::from("tabularis_copy_");
    for c in session_id.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            name.push(c);
        }
        if name.len() >= MAX {
            break;
        }
    }
    name
}

/// `FETCH FORWARD {page_size}` in a batch from the cursor, extract lossless
/// values, and bound the response by [`MAX_RESPONSE_BYTES`]. The cursor is
/// `SCROLL` (declared in [`run_snapshot`]).
///
/// A single batch `FETCH FORWARD {page_size}` (1 round-trip) fetches up to
/// `page_size` rows. Rows are then accumulated one at a time, tracking the
/// JSON-serialized byte size. When the byte budget is hit, the over-budget
/// row and any rows after it (already consumed by the batch FETCH) are
/// rewound with a single `MOVE BACKWARD {rewind_count}` — also via
/// `query_typed` (extended protocol). The `+ 1` compensation for the
/// extended-protocol cursor position (cursor sits *on* the last fetched
/// row, not *after* it, when the FETCH runs past the cursor end) is applied
/// only when `rows.len() < page_size`; on a full batch the cursor sits
/// *after* the last row and `MOVE BACKWARD N` is exact (#215, #220 item 1).
/// The next page's `FETCH` re-fetches them with no data loss.
///
/// This hybrid approach keeps the common case (small rows, budget never hit)
/// at 1 round-trip per page, while the budget-hit case (large `bytea`) costs
/// 1 batch FETCH + 1 MOVE BACKWARD — 2 round-trips, far fewer than the
/// per-row `FETCH FORWARD 1` loop it replaced.
///
/// `has_more` is `true` when the byte budget stopped the page early (there
/// are definitely more rows — the rewound ones), or when the full `page_size`
/// rows were returned. A short page that fit under the budget means the
/// cursor is exhausted → `has_more = false`.
///
/// `page_size` in the response is the *requested* `limit` (not the shortened
/// count) so the host does not treat a short page as the end — it loops on
/// `has_more` only.
///
/// `columns` is the source metadata from [`describe_columns`], so an empty
/// page still reports it.
async fn fetch_cursor(
    pg_client: &PgClient,
    cursor: &str,
    columns: Vec<Value>,
    page: u64,
    page_size: u32,
) -> Result<Value, String> {
    // Single batch FETCH (1 round-trip) for the common case. When the byte
    // budget is hit, the over-budget rows are rewound with MOVE BACKWARD.
    let fetch = format!("FETCH FORWARD {page_size} FROM {cursor}");
    let rows = pg_client
        .query_typed(&fetch, &[])
        .await
        .map_err(|e| format!("read_rows: FETCH failed: {}", client::format_pg_error(&e)))?;

    let mut result_rows: Vec<Value> = Vec::new();
    let mut accumulated_bytes: usize = 0;
    let mut budget_hit = false;

    for row in &rows {
        let values: Vec<Value> = (0..row.columns().len())
            .map(|i| extract_value_lossless(row, i))
            .collect();
        let row_json = Value::Array(values);
        let row_bytes = serde_json::to_string(&row_json)
            .map(|s| s.len())
            .unwrap_or(0);

        // Stop if adding this row would exceed the budget AND we already have
        // at least one row. The first row is always included regardless of size.
        if !result_rows.is_empty() && accumulated_bytes + row_bytes > MAX_RESPONSE_BYTES {
            budget_hit = true;
            break;
        }

        accumulated_bytes += row_bytes;
        result_rows.push(row_json);
    }

    // If the budget was hit, rewind the rows we consumed but didn't return
    // (the over-budget row and any rows after it in the batch). The `+ 1`
    // compensation is only applied when the FETCH ran past the cursor end
    // (`rows.len() < page_size`): in the extended protocol the cursor then
    // sits *on* the last fetched row, not *after* it, so `MOVE BACKWARD N`
    // moves only N-1. On a full batch (`rows.len() == page_size`), the cursor
    // sits *after* the last row and `MOVE BACKWARD N` is exact — no `+ 1`
    // (#215, #220 item 1). Sent via `query_typed` (extended protocol), same
    // as the FETCH.
    if budget_hit {
        // `rewind_count` = rows consumed but not returned. The `+ 1`
        // compensation is only needed when the FETCH ran past the cursor end
        // (returned fewer than `page_size` rows): in the extended protocol
        // the cursor then sits *on* the last fetched row, not *after* it, so
        // `MOVE BACKWARD N` moves only N-1. When the FETCH returned a full
        // batch (`rows.len() == page_size`), the cursor sits *after* the last
        // row and `MOVE BACKWARD N` is exact — the `+ 1` would over-rewind by
        // one, duplicating a row on the next page (#220 item 1).
        let past_end = rows.len() < page_size as usize;
        let rewind_count = rows.len() - result_rows.len() + if past_end { 1 } else { 0 };
        let move_back = format!("MOVE BACKWARD {rewind_count} FROM {cursor}");
        pg_client.query_typed(&move_back, &[]).await.map_err(|e| {
            format!(
                "read_rows: MOVE BACKWARD failed: {}",
                client::format_pg_error(&e)
            )
        })?;
    }

    // has_more: the budget hit means there are more rows (the rewound ones).
    // Otherwise, a full page (page_size rows) may have more behind it; a short
    // page that fit under the budget means the cursor was exhausted.
    let has_more = budget_hit || result_rows.len() >= page_size as usize;

    Ok(json!({
        "columns": columns,
        "rows": result_rows,
        "has_more": has_more,
        "page": page,
        // Report the requested limit, not the shortened count, so the host
        // (which loops on has_more only) does not treat a short page as the end.
        "page_size": page_size,
    }))
}

/// On any error when a transaction is open: ROLLBACK so the connection
/// returns to the pool clean (the caller owns the `PgClient` and drops it on
/// the `Err` path, which returns the `deadpool::Object` to the pool). Do NOT
/// re-pin — a failed statement leaves the transaction aborted, and re-pinning
/// would strand the 25P02 cascade for the next page.
///
/// `txn_is_open` is true both when this call opened the BEGIN (first page) and
/// when the connection was reused with an already-open transaction from a
/// prior page. `RecyclingMethod::Fast` resets nothing, so ROLLBACK is
/// mandatory whenever a transaction is open — otherwise the next borrower
/// inherits an aborted transaction.
async fn cleanup_on_error(pg_client: &PgClient, txn_is_open: bool) {
    if txn_is_open {
        // ROLLBACK is the one command the server still accepts in an aborted
        // transaction. Ignore failure — the `Object` drop discards a broken
        // connection anyway.
        let _ = pg_client.batch_execute("ROLLBACK").await;
    }
}

/// Run the paginated query on `pg_client` and extract lossless rows. The
/// `+1` row probe (page_size + 1, set by `build_paginated_query`) determines
/// `has_more`. `columns` is the source metadata from [`describe_columns`], so
/// an empty result still reports it.
async fn fetch_lossless(
    pg_client: &PgClient,
    final_query: &str,
    columns: Vec<Value>,
    page: u64,
    page_size: u32,
) -> Result<Value, String> {
    let rows = pg_client
        .query_typed(final_query, &[])
        .await
        .map_err(|e| format!("read_rows: query failed: {}", client::format_pg_error(&e)))?;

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

/// Max placeholders per `INSERT` statement. PostgreSQL's extended protocol
/// caps a single message at 65535 bind parameters; stay well under it so a
/// chunk's `columns * rows` never hits the ceiling. A batch exceeding this is
/// split across multiple `INSERT` statements inside the same transaction, so
/// atomicity holds (a failure in any chunk rolls back the whole batch).
const MAX_PLACEHOLDERS_PER_STMT: usize = 32_000;

/// `insert_records` — batch typed insert for the table-copy write side.
///
/// Request params: `table` (str), `schema` (str, default "public"), `rows`
/// (array of objects `{column: value, ...}`), `on_conflict` (str, optional,
/// `"fail"` default or `"skip"` for `ON CONFLICT DO NOTHING`), plus connection
/// params via `inner_params`. The column list is derived from the first row's
/// keys; every row must have the same keys (the host builds them from a
/// `read_rows` result set). A row missing a key present in `rows[0]` is an
/// error, not a silent NULL — a copy must not invent values the source didn't
/// send.
///
/// Response: `{ affected_rows, skipped }` — `affected_rows` is the count of
/// rows actually inserted (with `on_conflict: "skip"`, `ON CONFLICT DO
/// NOTHING` counts only the inserted ones); `skipped` is rows the target
/// already had (only nonzero with `"skip"`). The whole batch runs in one
/// transaction on a one-shot connection: `BEGIN` → one or more chunked
/// `INSERT`s → `COMMIT`, `ROLLBACK` on any error, so a batch that fails writes
/// none of its rows.
pub async fn insert_records(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let table = params.get("table").and_then(Value::as_str).unwrap_or("");
    if table.is_empty() {
        return crate::rpc::error_response(id, -32602, "insert_records: 'table' is required");
    }
    let schema = params
        .get("schema")
        .and_then(Value::as_str)
        .unwrap_or("public");
    let rows = params
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // `on_conflict`: a present-but-non-string value (null, number, bool) must
    // be rejected, not silently defaulted — `as_str()` returns `None` for those
    // just as for an absent key, so distinguish the two (#214 review finding).
    let on_conflict = match params.get("on_conflict") {
        None | Some(Value::Null) => OnConflict::Fail,
        Some(Value::String(s)) => match s.as_str() {
            "fail" => OnConflict::Fail,
            "skip" => OnConflict::Skip,
            other => {
                return crate::rpc::error_response(
                    id,
                    -32602,
                    &format!(
                        "insert_records: 'on_conflict' must be \"fail\" or \"skip\", got {other:?}"
                    ),
                );
            }
        },
        Some(other) => {
            return crate::rpc::error_response(
                id,
                -32602,
                &format!(
                    "insert_records: 'on_conflict' must be a string \"fail\" or \"skip\", got {}",
                    type_of_value(other)
                ),
            );
        }
    };

    match exec_insert_batch(&conn_params, table, &rows, schema, on_conflict).await {
        Ok(outcome) => crate::rpc::ok_response(id, json!(outcome)),
        Err(e) => crate::rpc::error_response(id, -32603, &e),
    }
}

/// One-word JSON type name for a `Value`, used in `on_conflict` validation
/// error messages (#214 review finding).
fn type_of_value(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Conflict policy for `insert_records`. `"fail"` (default) lets a conflicting
/// row raise SQLSTATE 23505 and abort the batch; `"skip"` appends
/// `ON CONFLICT DO NOTHING` so conflicting rows are skipped, and the response
/// reports how many were skipped (#214 item 3). Mirrors the removed built-in
/// driver's `fail`/`skip` table-copy conflict modes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnConflict {
    Fail,
    Skip,
}

/// Outcome of an `insert_records` batch — the host's `rows_written` and
/// `rows_skipped` are derived from these two fields (#214 item 3).
#[derive(serde::Serialize)]
struct InsertOutcome {
    affected_rows: u64,
    skipped: u64,
}

async fn exec_insert_batch(
    conn_params: &ConnectionParams,
    table: &str,
    rows: &[Value],
    schema: &str,
    on_conflict: OnConflict,
) -> Result<InsertOutcome, String> {
    if rows.is_empty() {
        return Ok(InsertOutcome {
            affected_rows: 0,
            skipped: 0,
        });
    }

    // Derive the column list from the first row's keys. The rows must be
    // homogeneous — the host builds them from a `read_rows` result set.
    let columns: Vec<String> = match rows[0].as_object() {
        Some(m) => m.keys().cloned().collect(),
        None => return Err("insert_records: 'rows[0]' must be a JSON object".into()),
    };

    let qualified = format!(
        "\"{}\".\"{}\"",
        schema.replace('"', "\"\""),
        table.replace('"', "\"\"")
    );
    let col_list = columns
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");

    // Discover column types once for the whole batch (the one-row path
    // re-queries per insert; a batch amortizes this).
    let column_types = client::get_column_types_map(conn_params, table, schema)
        .await
        .unwrap_or_default();
    let enum_types = client::get_enum_column_types(conn_params, schema, table)
        .await
        .unwrap_or_default();
    // Resolve hstore OIDs once per hstore column (not per row).
    let mut hstore_oids: std::collections::HashMap<String, Option<u32>> =
        std::collections::HashMap::new();
    for col in &columns {
        if column_types.get(col).map(|i| i.type_name.as_str()) == Some("hstore") {
            let oid = client::get_hstore_oid_for_column(conn_params, schema, table, col)
                .await
                .unwrap_or(None);
            hstore_oids.insert(col.clone(), oid);
        }
    }
    let types = ResolvedTypes {
        columns,
        column_types,
        enum_types,
        hstore_oids,
    };

    // One-shot connection: a mid-batch failure can't leak an aborted transaction
    // into the shared pool (cf. database_import.rs).
    let pg_client = client::oneshot_pool_client(conn_params).await?;
    pg_client.batch_execute("BEGIN").await.map_err(|e| {
        format!(
            "insert_records: BEGIN failed: {}",
            client::format_pg_error(&e)
        )
    })?;

    let outcome =
        build_and_execute_chunks(&pg_client, &qualified, &col_list, rows, &types, on_conflict)
            .await;

    match outcome {
        Ok((affected, skipped)) => {
            pg_client.batch_execute("COMMIT").await.map_err(|e| {
                format!(
                    "insert_records: COMMIT failed: {}",
                    client::format_pg_error(&e)
                )
            })?;
            Ok(InsertOutcome {
                affected_rows: affected,
                skipped,
            })
        }
        Err(e) => {
            // ROLLBACK is the one command the server still accepts in an
            // aborted transaction; ignore its failure (the one-shot client
            // is discarded regardless).
            let _ = pg_client.batch_execute("ROLLBACK").await;
            Err(e)
        }
    }
}

/// Column-type discovery resolved once for the whole batch (the one-row
/// `insert_record` path re-queries per insert; a batch amortizes this).
struct ResolvedTypes {
    columns: Vec<String>,
    column_types: std::collections::HashMap<String, ColumnTypeInfo>,
    enum_types: std::collections::HashMap<String, String>,
    hstore_oids: std::collections::HashMap<String, Option<u32>>,
}

/// Build and execute chunked multi-row `INSERT`s. Each chunk's `columns *
/// rows` placeholders stay under [`MAX_PLACEHOLDERS_PER_STMT`]. All chunks run
/// inside the caller's transaction. With [`OnConflict::Skip`], each `INSERT`
/// appends `ON CONFLICT DO NOTHING`; `execute_typed` then counts only the rows
/// actually inserted, so the returned `skipped` is `chunk rows - inserted`.
async fn build_and_execute_chunks(
    pg_client: &PgClient,
    qualified: &str,
    col_list: &str,
    rows: &[Value],
    types: &ResolvedTypes,
    on_conflict: OnConflict,
) -> Result<(u64, u64), String> {
    let n_cols = types.columns.len();
    if n_cols == 0 {
        return Err("insert_records: column list is empty".into());
    }
    let rows_per_chunk = (MAX_PLACEHOLDERS_PER_STMT / n_cols).max(1);
    let mut affected: u64 = 0;
    let mut skipped: u64 = 0;
    let on_conflict_clause = match on_conflict {
        OnConflict::Fail => "",
        OnConflict::Skip => " ON CONFLICT DO NOTHING",
    };

    for chunk in rows.chunks(rows_per_chunk) {
        // Reset the placeholder index per chunk: each chunk is a standalone
        // INSERT statement whose `$N` placeholders must start at $1 and match
        // the positional bind of `owned_params`. (PostgreSQL's Bind protocol
        // maps params positionally to $1,$2,..., not by absolute $N number.)
        let mut placeholder_idx = 1usize;
        let mut tuples: Vec<String> = Vec::with_capacity(chunk.len());
        let mut owned_params: Vec<TypedPgParam> = Vec::new();

        for row in chunk {
            let row_obj = row
                .as_object()
                .ok_or_else(|| "insert_records: every row must be a JSON object".to_string())?;
            // Reject rows with extra keys not in rows[0] — they would be
            // silently dropped (the column list comes from rows[0] only).
            if row_obj.len() > n_cols {
                let extra: Vec<&str> = row_obj
                    .keys()
                    .filter(|k| !types.columns.iter().any(|c| c == k.as_str()))
                    .map(String::as_str)
                    .collect();
                return Err(format!(
                    "insert_records: row has {} extra column(s) not in rows[0]: {}",
                    extra.len(),
                    extra.join(", ")
                ));
            }
            let mut fragments: Vec<String> = Vec::with_capacity(n_cols);
            for col in &types.columns {
                // A row missing a column present in rows[0] is a schema
                // mismatch — reject it rather than silently binding NULL,
                // which could violate a NOT-NULL constraint or insert wrong
                // data the source didn't send.
                let val = row_obj
                    .get(col)
                    .ok_or_else(|| format!("insert_records: row is missing column '{col}'"))?
                    .clone();
                let column_type = types.column_types.get(col).map(|i| i.type_name.as_str());
                let hstore_oid = types.hstore_oids.get(col).copied().unwrap_or(None);
                let char_max_len = types.column_types.get(col).and_then(|i| i.char_max_len);
                let options = BindOptions {
                    column_type,
                    enum_type: types.enum_types.get(col).map(String::as_str),
                    allow_default: false,
                    hstore_oid,
                    char_max_len,
                    cast_type: types
                        .column_types
                        .get(col)
                        .and_then(|i| i.qualified_type.as_deref()),
                };
                let bound = bind_pg_value(val, placeholder_idx, &options)?;
                fragments.push(bound.sql);
                if let Some(param) = bound.param {
                    owned_params.push(param);
                    placeholder_idx += 1;
                }
            }
            tuples.push(format!("({})", fragments.join(", ")));
        }

        let query = format!(
            "INSERT INTO {} ({}) VALUES {}{}",
            qualified,
            col_list,
            tuples.join(", "),
            on_conflict_clause,
        );
        let typed_params: Vec<(&(dyn ToSql + Sync), Type)> = owned_params
            .iter()
            .map(|(p, t)| (p.as_ref() as &(dyn ToSql + Sync), t.clone()))
            .collect();
        let chunk_inserted = pg_client
            .execute_typed(&query, &typed_params)
            .await
            .map_err(|e| format!("insert_records: {}", client::format_pg_error(&e)))?;
        affected += chunk_inserted;
        // With `ON CONFLICT DO NOTHING`, `execute_typed` counts only the rows
        // actually inserted; the rest of the chunk conflicted and were skipped.
        if on_conflict == OnConflict::Skip {
            skipped += chunk.len() as u64 - chunk_inserted;
        }
    }

    Ok((affected, skipped))
}

#[cfg(test)]
mod cursor_name_tests {
    use super::cursor_name;

    #[test]
    fn strips_non_alphanumeric_characters() {
        // A session_id with SQL-meaningful chars (`;`, space, `"`) must be
        // sanitized to `[A-Za-z0-9_]` so the cursor name is a safe identifier.
        let name = cursor_name("a;b c\"d");
        assert_eq!(name, "tabularis_copy_abcd");
    }

    #[test]
    fn caps_at_max_length() {
        // A very long session_id is truncated to MAX (50) chars.
        let long = "x".repeat(200);
        let name = cursor_name(&long);
        assert!(name.len() <= 50, "cursor name len {} > 50", name.len());
        assert!(name.starts_with("tabularis_copy_"));
    }

    #[test]
    fn all_special_chars_produce_the_bare_prefix() {
        // An all-special session_id sanitizes to the bare prefix — the host
        // is expected to send usable session IDs, but the sanitizer degrades
        // gracefully rather than producing an invalid identifier.
        let name = cursor_name("@@@");
        assert_eq!(name, "tabularis_copy_");
    }
}
