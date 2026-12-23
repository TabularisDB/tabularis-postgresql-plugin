//! Query execution handlers.

use deadpool_postgres::Object as PgClient;
use serde_json::{json, Value};
use std::time::Instant;
use tokio_postgres::types::{ToSql, Type};

use crate::cancel;
use crate::client;
use crate::column_origins::{self, ColumnOrigin};
use crate::handlers::read_only::Discard;
use crate::models::{inner_params, ConnectionParams};
use crate::rpc::{error_response, object, ok_response};
use crate::session;
use crate::utils::identifiers::quote_identifier;

pub async fn execute_query(id: Value, params: &Value) -> Value {
    // This reply carries one result, so its rows may stream (#259).
    crate::stream::enable();
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let page = params.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
    let schema = params.get("schema").and_then(Value::as_str);
    if manual_commit_without_session(params) {
        return error_response(id, -32602, MANUAL_COMMIT_NEEDS_SESSION);
    }
    let session = TabSession::from_params(params);

    // One statement at a time is how a transaction is actually driven -
    // BEGIN, the changes, a verifying SELECT, COMMIT - so this path needs
    // the same pinning as a batch. Implemented as a one-statement batch so
    // there is a single session code path.
    if session.is_some() {
        let queries = [query.to_string()];
        return match run_batch_in_session(&conn_params, &queries, limit, page, schema, session, &id)
            .await
        {
            Ok((mut results, in_transaction)) => {
                let mut statement = results.pop().unwrap_or(Value::Null);
                match statement.get("error").and_then(Value::as_str) {
                    // Still a reply, not an RPC error, so the host learns the state a failed COMMIT left.
                    Some(error) => ok_response(
                        id,
                        json!({ "error": error, "in_transaction": in_transaction }),
                    ),
                    None => {
                        // Moved out, not cloned: this is the whole row set (#252).
                        let result = statement
                            .get_mut("result")
                            .map(Value::take)
                            .unwrap_or(Value::Null);
                        ok_response(
                            id,
                            object([
                                ("result", result),
                                ("in_transaction", in_transaction.into()),
                            ]),
                        )
                    }
                }
            }
            Err(e) => error_response(id, -32603, &e),
        };
    }

    match exec_query(&conn_params, query, limit, page, schema, &id).await {
        Ok(result) => ok_response(id, result),
        Err(e) => error_response(id, -32603, &e),
    }
}

pub async fn execute_query_batch(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let queries: Vec<String> = params
        .get("queries")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let page = params.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
    let schema = params.get("schema").and_then(Value::as_str);
    // The host sends the editor tab's id. A batch that leaves a transaction
    // open keeps its connection under this key so the next batch from the
    // same tab continues that transaction.
    if manual_commit_without_session(params) {
        return error_response(id, -32602, MANUAL_COMMIT_NEEDS_SESSION);
    }
    let session = TabSession::from_params(params);

    match run_batch_in_session(&conn_params, &queries, limit, page, schema, session, &id).await {
        // Only a session-aware call gets the richer shape; a host that did
        // not send a session_id still receives the bare array it expects.
        Ok((results, in_transaction)) => match session {
            Some(_) => ok_response(
                id,
                object([
                    ("results", Value::Array(results)),
                    ("in_transaction", in_transaction.into()),
                ]),
            ),
            None => ok_response(id, Value::Array(results)),
        },
        Err(e) => error_response(id, -32603, &e),
    }
}

/// Run `queries` on one connection, reusing the session's pinned one when
/// it left a transaction open and re-pinning it if one is still open after.
///
/// Returns one per-statement result object per query — the same shape
/// `execute_query_batch` replies with — plus whether the session is still
/// inside a transaction. Shared with `execute_query` so a single statement
/// and a batch take the same session path.
///
/// A batch that leaves a transaction open with no session to pin it to is
/// rolled back: the pool recycles with `RecyclingMethod::Fast`, so the next
/// borrower would otherwise inherit the transaction and its locks.
async fn run_batch_in_session(
    conn_params: &ConnectionParams,
    queries: &[String],
    limit: Option<u32>,
    page: u32,
    schema: Option<&str>,
    session: Option<TabSession<'_>>,
    request_id: &Value,
) -> Result<(Vec<Value>, bool), String> {
    // Held for the whole run, so an overlapping call for the same session waits its turn.
    let mut slot = match session {
        Some(tab) => Some(session::lock(tab.id).await),
        None => None,
    };
    let pinned = slot.as_mut().and_then(|s| s.take());
    // A pinned connection only exists because its transaction is still open.
    let mut in_transaction = pinned.is_some();
    let reused = pinned.is_some();
    // Whether any earlier non-result-set statement in this batch set
    // session-local state (a session `SET`, a `CREATE TEMP TABLE`) that a
    // later result-set `SELECT` would see only on this shared connection —
    // not on a fresh one-shot connection (#173). Sticky for the rest of the
    // batch: once set, a later `SELECT` that needs to see it stays on the
    // shared client. See the routing comment below.
    let mut session_state_set = false;

    // Acquire ONE connection for the entire batch (session state must survive)
    let pg_client = match pinned {
        Some(client) => client,
        None => client::get_pool_client(conn_params).await?,
    };

    // Register a cancel handle for this in-flight batch, keyed by the request
    // id (#126). The guard deregisters on drop — at every return path below,
    // Ok or Err — so the map can't leak a finished query and a late cancel
    // for a reused id can't target a later one. The cancel only needs the
    // token (captured into the action) and the connection params, never the
    // borrowed client.
    // Held across the whole batch so a host `cancel(request_id)` can stop the
    // in-flight shared-client query. Re-armed after each one-shot routing
    // below (the `!in_transaction` branch) — see there for why it can't be a
    // single guard.
    let mut cancel_guard = Some(cancel::CancelGuard::register(
        request_id.as_u64(),
        &pg_client,
        conn_params.clone(),
    ));

    // Applying search_path to a reused connection would run inside the open
    // transaction and change what the rest of it sees. Otherwise it is set
    // ahead of the first statement, or with it (see `with_search_path`).
    let mut pending_search_path = schema.filter(|_| !reused);
    // Which SQL sets the path depends on the server version. Read only when a
    // path is set, so a reused connection's open transaction sees no query.
    let base = match pending_search_path {
        Some(_) => base_search_path(conn_params, &pg_client).await?,
        None => BaseSearchPath::SnapshotOrLive,
    };

    // Manual commit: every statement joins the session's transaction, so one
    // starts before any statement that finds none open. That is checked per
    // statement: a failing statement or a typed COMMIT ends the transaction
    // mid-batch, and the statements after it must not run in autocommit.
    let manual_commit = session.is_some_and(|tab| tab.manual_commit);

    let mut results: Vec<Value> = Vec::new();
    // The origins of each result's columns, aligned with `results`. They are
    // looked up together after the last statement: a lookup that times out
    // costs the connection, and until then later statements may need the
    // session state on it (a `SET`, a temp table).
    let mut origins: Vec<Vec<ColumnOrigin>> = Vec::new();
    for query in queries {
        if starts_manual_transaction(manual_commit, in_transaction, query) {
            begin_manual_transaction(&pg_client, conn_params, pending_search_path.take(), base)
                .await?;
            in_transaction = true;
        }
        let start = Instant::now();

        let search_path_with_query = match pending_search_path.take() {
            Some(s) if travels_with_search_path(conn_params, query) => Some(s),
            Some(s) => {
                apply_search_path(&pg_client, s, base).await?;
                None
            }
            None => None,
        };

        // On a transaction-mode pooler, a result-set query with non-builtin
        // column types needs its column types pre-resolved before the data
        // fetch, or `query_typed`'s internal `typeinfo_statement` fires
        // mid-stream and deadlocks on large results (#169, same root as
        // #166/#168). `exec_query` routes single queries to the one-shot
        // pinned path (`exec_query_pooled_txn`) for this; the batch path
        // bypasses `exec_query`, so it makes the same routing decision here.
        // The routing keys on whether the SELECT must run on this shared
        // connection, with three cases (plus the cancel-guard note):
        //
        // * `in_transaction` (the user's `BEGIN` has pinned the backend on
        //   this shared connection — either a session-pinned batch reusing a
        //   prior `BEGIN`, or a bare batch whose earlier statement was
        //   `BEGIN`): a plain `prepare` inside that transaction is safe (no
        //   reassignment can orphan the named statement) and keeps the
        //   SELECT on the same connection where transaction-local state
        //   (temp tables, SET variables) is visible. Run
        //   `exec_query_on_client` with `pre_resolve_types = true`.
        // * `session_state_set` (a prior non-result-set statement in this
        //   bare batch set session-local state — a session `SET` or a
        //   `CREATE TEMP TABLE` outside a transaction — #173): the SELECT
        //   must stay on this shared connection to see that state. A fresh
        //   one-shot connection never saw the `SET`/temp table (the one-shot
        //   applies only the host's `schema` via `SET LOCAL`), so routing it
        //   there would silently lose the state — wrong float precision, or
        //   `ERROR: relation "t" does not exist`. Keep it on the shared
        //   client with `pre_resolve_types = true` (the same path as the
        //   `in_transaction` case). On a real PgBouncer a session `SET`
        //   between autocommit statements is already lost to backend
        //   reassignment (pre-existing on `main`), so this primarily
        //   restores the direct-PostgreSQL + `pooler_mode=transaction`
        //   config (one TCP connection = one backend, held) and the
        //   temp-table case; see `sets_session_local_state` for the
        //   classifier and why transaction-scoped forms are excluded.
        // * Otherwise (no open transaction, no prior session state): route
        //   to the one-shot pinned path (`exec_query_pooled_txn`) — the
        //   proven #164 mechanism. The one-shot client dies with its stale
        //   client-side type cache; the shared batch client sits idle for
        //   that one query (acceptable: when there's no transaction and no
        //   session state there's nothing to lose by using a different
        //   connection). A plain `prepare` here could collide across
        //   reassignment (the `s0`→`s1` shift that killed the removed
        //   pre-warm, ca33b98), so the one-shot is the safe choice.
        //
        // Non-result-set statements (DDL, writes) and direct connections
        // stay on the shared cached client — the unnamed protocol is
        // pooler-safe and needs no pinning (#149, #168).
        let shared_client = in_transaction || session_state_set;
        // Both arms of the pooler-result-set branch converge on `QueryOutcome`;
        // the one-shot path wraps its `Result` with `txn_aborted=false` (it
        // runs inside its *own* BEGIN/COMMIT and ROLLBACKs internally on error,
        // so it never leaves the *user's* transaction aborted — #164).
        let outcome: QueryOutcome =
            if conn_params.is_transaction_pooler() && returns_result_set(query) {
                if shared_client {
                    // Run on this shared connection (the user's open transaction
                    // pins it, or a prior statement set session-local state the
                    // SELECT must see — #173). Pre-resolve column types via
                    // `prepare` (safe — the backend is pinned by an open
                    // transaction, or there's no pooler reassignment to collide
                    // with on the direct+`pooler_mode=transaction` config) so
                    // `query_typed`'s `get_type` is a cache hit (no mid-stream
                    // `typeinfo_statement`, no deadlock). Keeps the SELECT on
                    // the shared connection where the session/transaction-local
                    // state is visible. `cancel_guard` stays registered for
                    // this shared client. `in_transaction` is threaded so a
                    // prepare failure inside the open transaction short-circuits
                    // (#170) rather than cascading into 25P02.
                    exec_query_on_client(
                        &pg_client,
                        query,
                        limit,
                        page,
                        conn_params.is_transaction_pooler(),
                        /* pre_resolve_types = */ true,
                        OpenTransaction::from_open(in_transaction),
                    )
                    .await
                } else {
                    // No open transaction pins the backend and no prior statement
                    // set session state. Route to the one-shot pinned path. The
                    // one-shot client acquired inside `exec_query_pooled_txn` is
                    // its own connection (never returned to a pool, so no stale
                    // client-side type cache hazard — #164's core property).
                    //
                    // Cancel-guard coexistence: `exec_query_pooled_txn` registers
                    // its own `CancelGuard` under the SAME `request_id` we hold
                    // below. `cancel::insert_action` is a `HashMap::insert`
                    // (overwrite), and the one-shot's guard `Drop` removes the
                    // key entirely — so if we kept a single guard across the whole
                    // batch, the one-shot would evict it and every subsequent
                    // shared-client query would lose cancel coverage (#126's
                    // "a late cancel is never a no-op for an in-flight query"
                    // guarantee). Take+drop our guard so the one-shot owns the
                    // map entry while it runs, then re-register for the shared
                    // client before the next iteration.
                    drop(cancel_guard.take());
                    // The one-shot client is dropped right here: the columns
                    // are named on the shared one, with the rest of the batch.
                    let ran = pooled_txn(
                        conn_params,
                        query,
                        limit,
                        page,
                        schema,
                        request_id,
                        /* read_only = */ false,
                    )
                    .await
                    .map(|(_, _, found)| found);
                    cancel_guard = Some(cancel::CancelGuard::register(
                        request_id.as_u64(),
                        &pg_client,
                        conn_params.clone(),
                    ));
                    let (result, origins) = match ran {
                        Ok((result, origins)) => (Ok(result), origins),
                        Err(e) => (Err(e), Vec::new()),
                    };
                    QueryOutcome {
                        result,
                        txn_aborted: false,
                        origins,
                    }
                }
            } else {
                // Non-result-set (DDL, writes) or direct connection — the
                // unnamed protocol is pooler-safe and needs no pre-resolve.
                // `cancel_guard` stays registered for this shared client.
                // `in_transaction` is threaded for the direct-connection batch
                // path inside a user's `BEGIN` (pre-existing from #168): a
                // prepare failure there aborts the txn the same way (#170).
                let run = exec_query_on_client(
                    &pg_client,
                    query,
                    limit,
                    page,
                    conn_params.is_transaction_pooler(),
                    !conn_params.is_transaction_pooler(),
                    OpenTransaction::from_open(in_transaction),
                );
                // Only a direct connection gets here with a path to send
                // along: `travels_with_search_path` refuses a pooler.
                match search_path_with_query {
                    Some(s) => with_search_path(&pg_client, s, base, run).await?,
                    None => run.await,
                }
            };
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

        // A result read inside the caller's own transaction goes without
        // `column_sources`: it may show tables no other session can see yet.
        origins.push(if in_transaction {
            Vec::new()
        } else {
            outcome.origins
        });

        in_transaction = in_transaction_after_outcome(
            transaction_effect(query),
            outcome.result.is_ok(),
            in_transaction,
            outcome.txn_aborted,
        );
        // Track session-local state set by a non-result-set statement so a
        // later result-set SELECT in this bare batch routes to the shared
        // client above instead of the one-shot (#173). A `SET`/`CREATE TEMP
        // TABLE` here flips the flag; result-set statements and transaction
        // verbs don't, and `SET LOCAL` deliberately doesn't (transaction-
        // scoped, not session-local). Sticky once set. Gated on success, like
        // `in_transaction` above: a `SET`/`CREATE TEMP TABLE` the server
        // rejected established no session state, so it must not steer a later
        // SELECT onto the shared client (which, outside a transaction on a
        // real pooler, runs an unpinned `prepare`).
        if outcome.result.is_ok() && sets_session_local_state(query) {
            session_state_set = true;
        }

        match outcome.result {
            Ok(result) => results.push(object([
                ("result", result),
                ("error", Value::Null),
                ("execution_time_ms", elapsed_ms.into()),
            ])),
            Err(e) => results.push(json!({
                "result": null,
                "error": e,
                "execution_time_ms": elapsed_ms,
            })),
        }
    }
    // Every arm deregisters the cancel handle before the connection is
    // re-pinned or released, so a cancel racing the end of the batch can't
    // target a query that's already done.
    if in_transaction {
        // The transaction is the caller's, so nothing is looked up on this
        // connection, also not for the results read before it was opened.
        drop(cancel_guard);
        match slot.as_mut() {
            Some(slot) => slot.pin(pg_client),
            None => session::rollback_and_release(pg_client).await,
        }
    } else if let Some(guard) = cancel_guard {
        let held = Discard::new(pg_client, conn_params.clone());
        let mut found: Vec<_> = results
            .iter_mut()
            .zip(origins)
            .map(|(statement, origins)| (&mut statement["result"], origins))
            .collect();
        name_columns(held, guard, &mut found).await;
    }

    Ok((results, in_transaction))
}

/// The editor tab a run belongs to (`session_id`), and whether it runs in
/// Manual commit (`manual_commit`), where every statement joins the
/// session's transaction until the host commits or rolls it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabSession<'a> {
    pub(crate) id: &'a str,
    pub(crate) manual_commit: bool,
}

impl<'a> TabSession<'a> {
    fn from_params(params: &'a Value) -> Option<Self> {
        let id = params.get("session_id").and_then(Value::as_str)?;
        let manual_commit = params
            .get("manual_commit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Some(Self { id, manual_commit })
    }
}

/// Whether a Manual commit run must start the session's transaction before
/// `query`: none is open, and `query` does not open one itself, which keeps a
/// typed `BEGIN ISOLATION LEVEL SERIALIZABLE` in effect.
fn starts_manual_transaction(manual_commit: bool, in_transaction: bool, query: &str) -> bool {
    manual_commit && !in_transaction && transaction_effect(query) != TransactionEffect::Opens
}

/// Start a Manual commit transaction, with the run's `search_path` if it has
/// not been applied yet. On a direct connection the path is a session
/// setting set before `BEGIN`; on a transaction-mode pooler a statement
/// outside the transaction may reach another backend, so it is set inside it
/// with `SET LOCAL`.
async fn begin_manual_transaction(
    pg_client: &PgClient,
    conn_params: &ConnectionParams,
    search_path: Option<&str>,
    base: BaseSearchPath,
) -> Result<(), String> {
    let pooler = conn_params.is_transaction_pooler();
    if let Some(schema) = search_path.filter(|_| !pooler) {
        apply_search_path(pg_client, schema, base).await?;
    }
    pg_client.batch_execute("BEGIN").await.map_err(|e| {
        format!(
            "Failed to start the transaction: {}",
            client::format_pg_error(&e)
        )
    })?;
    if let Some(schema) = search_path.filter(|_| pooler) {
        apply_search_path_local(pg_client, schema, base).await?;
    }
    Ok(())
}

/// A Manual commit request without a `session_id` would run in autocommit
/// while the editor offers Rollback: refused instead.
fn manual_commit_without_session(params: &Value) -> bool {
    params.get("manual_commit").and_then(Value::as_bool) == Some(true)
        && params.get("session_id").and_then(Value::as_str).is_none()
}

const MANUAL_COMMIT_NEEDS_SESSION: &str = "manual_commit requires a session_id";

/// Commit the session's transaction and release its connection, for the
/// editor's Commit button (`manual_commit`).
pub async fn commit_session(id: Value, params: &Value) -> Value {
    end_session_transaction(id, params, "COMMIT").await
}

/// Roll back the session's transaction and release its connection, for the
/// editor's Rollback button (`manual_commit`).
pub async fn rollback_session(id: Value, params: &Value) -> Value {
    end_session_transaction(id, params, "ROLLBACK").await
}

async fn end_session_transaction(id: Value, params: &Value, statement: &str) -> Value {
    let Some(session_id) = params.get("session_id").and_then(Value::as_str) else {
        return error_response(id, -32602, "session_id is required");
    };
    match session::end_transaction(session_id, statement).await {
        Ok(()) => ok_response(id, json!({ "in_transaction": false })),
        Err(e) => error_response(id, -32603, &e),
    }
}

/// The session's real transaction state, read by the host after a failed or
/// cancelled run and after a failed commit.
pub async fn get_session_state(id: Value, params: &Value) -> Value {
    let Some(session_id) = params.get("session_id").and_then(Value::as_str) else {
        return error_response(id, -32602, "session_id is required");
    };
    let in_transaction = session::in_transaction(session_id).await;
    ok_response(id, json!({ "in_transaction": in_transaction }))
}

/// Roll back and release the connection pinned to a session. Called when
/// the owning editor tab closes.
pub async fn release_session(id: Value, params: &Value) -> Value {
    match params.get("session_id").and_then(Value::as_str) {
        Some(session_id) => {
            session::release(session_id).await;
            // Clear the stored copy-session query so a future `read_rows` with
            // the same session_id DECLAREs a fresh cursor (#220 item 5).
            crate::handlers::copy::clear_copy_session_query(session_id);
            ok_response(id, json!({ "released": true }))
        }
        None => error_response(id, -32602, "session_id is required"),
    }
}

/// Cancel the in-flight query for a request id (#126). The host sends this
/// as a fire-and-forget JSON-RPC *notification* when its plugin-call timeout
/// fires, so the orphaned statement stops server-side instead of running
/// on holding its locks. `params.id` is the original (timed-out) request's
/// id. An unknown id (already finished, or arrived after cleanup) is a
/// no-op — never an error — so a late/duplicate cancel can't disrupt a
/// later query that reused the id.
///
/// This handler returns `Value::Null` only when invoked as a regular
/// request; the no-response behavior for a true notification (no top-level
/// `id` field) is handled in `rpc::handle_line`/`main.rs`'s worker, which
/// skips the stdout write entirely.
pub async fn cancel(id: Value, params: &Value) -> Value {
    let Some(target_id) = params.get("id").and_then(Value::as_u64) else {
        return error_response(id, -32602, "id (a u64) is required");
    };
    cancel::cancel(target_id).await;
    ok_response(id, Value::Null)
}

pub async fn explain_query(id: Value, params: &Value) -> Value {
    let conn_params = ConnectionParams::from_value(inner_params(params));
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    let analyze = params
        .get("analyze")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let schema = params.get("schema").and_then(Value::as_str);

    let explain_sql = if analyze {
        format!("EXPLAIN (FORMAT JSON, ANALYZE, BUFFERS) {}", query)
    } else {
        format!("EXPLAIN (FORMAT JSON) {}", query)
    };

    match exec_query(&conn_params, &explain_sql, None, 1, schema, &id).await {
        Ok(result) => {
            let plan_json = result
                .get("rows")
                .and_then(Value::as_array)
                .and_then(|rows| rows.first())
                .and_then(Value::as_array)
                .and_then(|first_row| first_row.first());
            match plan_json {
                Some(plan_json) => ok_response(id, raw_explain_output(plan_json, query)),
                None => ok_response(id, result),
            }
        }
        Err(e) => error_response(id, -32603, &e),
    }
}

/// Wrap an EXPLAIN plan value in the `Raw { engine, format, payload,
/// original_query }` shape the host's plugin adapter recognizes
/// (`tabularis` `plugins/driver.rs::explain_query`, which reads
/// `engine`/`format`/`payload` as strings via `.as_str()` before
/// classifying the result as `ExplainQueryOutput::Raw`; any other shape
/// falls through to the parsed-plan path instead). `payload` must be the
/// JSON **stringified**, not the live JSON value itself, to match the
/// builtin driver's `RawExplainOutput` contract exactly.
fn raw_explain_output(plan_json: &Value, original_query: &str) -> Value {
    json!({
        "engine": "postgres",
        "format": "postgres-json",
        "payload": plan_json.to_string(),
        "original_query": original_query,
    })
}

/// Execute a SQL query and return a QueryResult-shaped JSON value.
async fn exec_query(
    conn_params: &ConnectionParams,
    query: &str,
    limit: Option<u32>,
    page: u32,
    schema: Option<&str>,
    request_id: &Value,
) -> Result<Value, String> {
    // Transaction-pooler result-set queries take a pinned one-shot path
    // (#160 / #163): tokio-postgres's internal cached named `typeinfo_statement`
    // — fired for non-builtin result column types (custom enums, composites,
    // extension types like `citext`/Supabase `auth.uid`) — can deadlock when
    // it's fired mid-stream during `Row` deserialization (the typeinfo reply is
    // queued behind the query's `DataRow`s, but `query_typed` won't drain them
    // until `get_type` returns → deadlock once the row data fills the channel
    // buffer). On a transaction-mode pooler the same interleave additionally
    // orphans the statement across backend reassignment (`42P05` on PgBouncer,
    // or a hang on Supavisor). Pinning the backend with an explicit
    // transaction, clearing stale statements, pre-resolving column types, then
    // running the #149-unnamed data fetch on a connection that is *not*
    // returned to the pool closes the pooler case. See `exec_query_pooled_txn`.
    //
    // Direct (non-pooler) result-set queries have the same interleave but no
    // reassignment hazard, so they pre-resolve column types via a plain
    // `prepare` on the shared cached client inside `exec_query_on_client`
    // (#166) — cheaper than the one-shot path (preserves pool reuse) and safe
    // (no backend reassignment to collide with).
    //
    // Non-result-set statements (DDL, writes) stay on the shared cached
    // client — `execute_typed` is unnamed and needs no pinning. The batch
    // path (`run_batch_in_session`) mirrors this routing for its own queries
    // rather than calling here: a pooler result-set query with no open
    // transaction routes to `exec_query_pooled_txn`, *unless* a prior
    // statement in the batch set session-local state (`session_state_set`,
    // #173), in which case it pre-resolves on the shared client (see
    // `run_batch_in_session`); one inside an open transaction likewise
    // pre-resolves on the shared client.
    if conn_params.is_transaction_pooler() && returns_result_set(query) {
        return exec_query_pooled_txn(
            conn_params,
            query,
            limit,
            page,
            schema,
            request_id,
            /* read_only = */ false,
        )
        .await;
    }

    let pg_client = client::get_pool_client(conn_params).await?;

    // Register a cancel handle for this in-flight query (#126). The guard
    // deregisters on drop — at every return path below, Ok or Err — so a
    // late cancel for a reused id can't target a later query.
    let cancel_guard =
        cancel::CancelGuard::register(request_id.as_u64(), &pg_client, conn_params.clone());

    // Set search_path if schema is specified, in the statement's own round
    // trip where that is safe (see `with_search_path`).
    let base = match schema {
        Some(_) => base_search_path(conn_params, &pg_client).await?,
        None => BaseSearchPath::SnapshotOrLive,
    };
    let run = exec_query_on_client(
        &pg_client,
        query,
        limit,
        page,
        conn_params.is_transaction_pooler(),
        !conn_params.is_transaction_pooler(),
        OpenTransaction::None, // single-query path has no session, never an open txn
    );
    let outcome = match schema {
        Some(s) if travels_with_search_path(conn_params, query) => {
            with_search_path(&pg_client, s, base, run).await?
        }
        Some(s) => {
            apply_search_path(&pg_client, s, base).await?;
            run.await
        }
        None => run.await,
    };
    // `txn_aborted` can only be true inside an open transaction, which this
    // single-query path never has. Unwrap to the inner `Result`.
    debug_assert!(
        !outcome.txn_aborted,
        "single-query path is never in a transaction; txn_aborted must be false"
    );
    let (mut result, origins) = outcome.into_result()?;
    let held = Discard::new(pg_client, conn_params.clone());
    name_columns(held, cancel_guard, &mut [(&mut result, origins)]).await;
    Ok(result)
}

/// Adds `column_sources` to each result in `found`, with one catalog query for
/// all of them, and hands the connection back.
///
/// Runs after the statements' own transactions have ended, so it can only cost
/// a result its `column_sources`, never the result. A lookup that times out is
/// cancelled on the server and its connection closed (see [`Discard`]), so
/// neither the lookup nor a late cancel can reach the next borrower.
async fn name_columns(
    mut held: Discard,
    cancel_guard: cancel::CancelGuard,
    found: &mut [(&mut Value, Vec<ColumnOrigin>)],
) {
    let origins: Vec<ColumnOrigin> = found.iter().flat_map(|(_, o)| o).copied().collect();
    let keys = column_origins::lookup_keys(&origins);
    let Some(names) = column_origins::lookup(held.client(), &keys).await else {
        return;
    };
    held.release(cancel_guard);
    for (result, origins) in found {
        column_origins::insert_column_sources(result, origins, &names);
    }
}

/// Bounded lifetime of the transaction-pooler pinned path *and* the
/// `query_typed`/column-discovery paths in `exec_query_on_client` when the
/// pre-resolve `prepare` failed (#170). Kept below the host's plugin-call
/// timeout (120s) so a wedged pooler connection surfaces as an actionable
/// error here instead of the opaque "timed out after 120s" the host would
/// otherwise emit. Long enough that a legitimately slow query on a healthy
/// pooler isn't cut short, short enough that a Supavisor-style stall never
/// reaches the host timeout (#160 / #163).
const POOLED_TXN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// Appended to an error when the statement that failed also aborted the
/// caller's open transaction and the handler rolled it back.
pub(crate) const TXN_ROLLED_BACK_NOTICE: &str =
    "\n\nThe transaction was rolled back (a statement in it \
     failed with an error that aborted the transaction).";

/// Whether `exec_query_on_client` runs inside an open transaction, and who ends
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenTransaction {
    /// No transaction is open.
    None,
    /// The caller's own `BEGIN` is open. A statement that aborts it is rolled
    /// back here, with a notice, so the caller does not re-pin a dead session.
    Open,
    /// A transaction the caller opened and will end itself (a protected
    /// read-only call). A statement that aborts it is reported as
    /// `txn_aborted` but not rolled back here, so the caller's own ending (which
    /// may also undo session state, on the same pooled backend) is the only
    /// `ROLLBACK`, and no notice about a rolled-back transaction is added.
    EndedByCaller,
}

impl OpenTransaction {
    pub(crate) fn from_open(open: bool) -> Self {
        if open {
            Self::Open
        } else {
            Self::None
        }
    }

    fn is_open(self) -> bool {
        self != Self::None
    }

    fn ended_by_caller(self) -> bool {
        self == Self::EndedByCaller
    }
}

/// The outcome of `exec_query_on_client`, carrying a flag the batch caller needs
/// to decide whether the transaction it was tracking is still open (#170 + #181).
///
/// `txn_aborted` is `true` in two cases (both inside an open transaction, both
/// after the handler ROLLBACK'd the aborted transaction server-side):
///
/// 1. **#170 — prepare-failure short-circuit:** the pre-resolve `prepare` failed
///    inside an open transaction (a Parse-time error: 42P01, 42501, syntax
///    error, …). The handler short-circuits — ROLLBACK + surface the prepare's
///    real error instead of running `query_typed` into a guaranteed 25P02
///    ("current transaction is aborted").
/// 2. **#181 — runtime-error classification:** `query_typed`/`execute_typed`
///    failed at execute time inside an open transaction (a runtime error:
///    division by zero, a constraint violation at fetch, a failed DDL/write).
///    A server `DbError` (any ERROR-class response — WARNING/NOTICE never
///    arrive as a query `Error`, they're out-of-band `AsyncMessage::Notice`)
///    always aborts an open transaction; non-`DbError` errors (transport/
///    timeout) are conservatively assumed to have aborted it. The handler
///    ROLLBACKs + surfaces the real error + signals `txn_aborted=true`.
///
/// In both cases the caller (`run_batch_in_session`) treats `txn_aborted=true`
/// as `Closes`-equivalent: force `in_transaction=false` so the (now-healthy)
/// connection is not re-pinned as if its transaction were still open (which
/// would 25P02-cascade the next batch's first statement). Gated on
/// `transaction_effect(query)` being neither `Closes` nor `Chains` so a failed
/// `COMMIT`/`ROLLBACK`/`END`/`COMMIT AND CHAIN` — which already ended the
/// transaction server-side and is handled by the existing `Closes`/`Chains`
/// path in `in_transaction_after_outcome` — does NOT get a spurious ROLLBACK +
/// "rolled back" notice.
///
/// `txn_aborted` is `false` on every other path: success; a prepare failure
/// *outside* a transaction (the recoverable swallow — a 42P05 on a real
/// PgBouncer bare batch where `query_typed` may still succeed); a
/// `query_typed`/`execute_typed` error *outside* a transaction (nothing to
/// abort); or a timeout fired outside a transaction.
///
/// **Note on the one-shot path:** `run_pinned_body` calls
/// `exec_query_on_client` with `in_transaction=true` (it runs inside
/// `pin_pooled_txn`'s own BEGIN/COMMIT), so a runtime error there CAN set
/// `txn_aborted=true`. But `run_pinned_body` intentionally ignores the flag
/// (returns only the result and its origins) — `pin_pooled_txn` owns the
/// one-shot client's transaction lifecycle and ROLLBACKs on `Err` regardless. So
/// `txn_aborted=true` on that path does not flow to a batch caller.
pub(crate) struct QueryOutcome {
    pub(crate) result: Result<Value, String>,
    pub(crate) txn_aborted: bool,
    /// Where the result's columns come from, for the caller to look up once
    /// the statement's transaction is over. Empty when there is nothing to
    /// look up: an error, no statement description at hand, or a statement
    /// [`reads_only`] does not accept.
    pub(crate) origins: Vec<ColumnOrigin>,
}

impl QueryOutcome {
    /// The result with its column origins, for a caller that tracks the
    /// transaction itself.
    pub(crate) fn into_result(self) -> Result<(Value, Vec<ColumnOrigin>), String> {
        let origins = self.origins;
        self.result.map(|result| (result, origins))
    }
}

/// Whether a failed pre-resolve `prepare` should short-circuit (ROLLBACK +
/// surface the real error) instead of swallowing and running `query_typed`
/// (#170). Extracted as a pure helper so the decision is unit-testable without
/// a live database.
///
/// The swallow is *not always wrong*: outside an open transaction a prepare
/// failure can be recoverable — e.g. a 42P05 on a real PgBouncer bare batch
/// where `query_typed`'s unnamed protocol sidesteps the lost named statement
/// and still succeeds (#174's `session_state_set` path). Inside an open
/// transaction, a prepare Parse-time error (42P01, 42501, …) aborts the
/// transaction server-side, so `query_typed` is guaranteed to fail with 25P02
/// instead of the real error — the cascade #170 fixes. The `in_transaction`
/// gate is what separates those two cases.
fn should_short_circuit_on_prepare_err(in_transaction: bool) -> bool {
    in_transaction
}

/// Pure inner: classify whether an error aborted the open transaction, given
/// whether the error is a server `DbError` and whether a transaction is open.
/// Extracted so the classification is unit-testable without a live
/// `tokio_postgres::Error` (whose `DbError` can't be constructed without a
/// real server response — same constraint that drove `pooler_error_lead`'s
/// extraction in `client.rs`).
///
/// Companion to `should_short_circuit_on_prepare_err` (#170): that helper
/// decides whether to short-circuit *before* `query_typed` runs (a prepare
/// failure); this one classifies *after* a `query_typed`/`execute_typed`
/// runtime error (the #181 path). Together they are the two faces of the 25P02
/// cascade — #170 (prepare) + #181 (runtime).
fn error_aborts_open_txn_inner(is_db_error: bool, in_transaction: bool) -> bool {
    if !in_transaction {
        return false;
    }
    // A `DbError` is a server ERROR-class response — every one puts an open
    // transaction block into the 'E'/failed state (WARNING/NOTICE never arrive
    // as a query `Error`; they're delivered out-of-band as `AsyncMessage::Notice`,
    // so every `Error` carrying a `DbError` is ERROR-class). A non-`DbError`
    // error is transport/timeout/client-side — the server's verdict is unknown,
    // so conservatively assume aborted (the rare `FromSql` over-fire, where
    // the txn is actually untouched, is documented in `error_aborted_open_txn`).
    //
    // `is_db_error || true` collapses to `true` (so `is_db_error` is a no-op
    // here): both the DbError and the conservative non-DbError cases return
    // `true`. The `is_db_error` parameter is kept *deliberately* so the
    // `error_aborts_open_txn_inner_truth_table` unit test can assert the
    // intent for all 4 `(is_db_error, in_transaction)` cases — documenting
    // that both error classes abort when `in_transaction`, not just one.
    // This reads as a tautology (clippy's `overly_complex_bool_expr` notes
    // it under `-W clippy::pedantic`, but the default `-D warnings` is clean);
    // it is NOT a typo for `&&`/`!`. The outer `error_aborted_open_txn` still
    // threads `e.as_db_error().is_some()` so the discriminator is exercised
    // end-to-end, even though the inner collapses it.
    is_db_error || true
}

/// Whether a `query_typed`/`execute_typed` error inside an open transaction
/// aborted the transaction server-side (#181). See
/// `error_aborts_open_txn_inner` for the pure logic.
///
/// A server `DbError` (any ERROR-class response) always aborts an open
/// transaction. Non-`DbError` errors (transport/timeout) are conservatively
/// assumed to have aborted it — the server's verdict is unknown and leaving a
/// possibly-aborted transaction on a pooled connection would poison the pool
/// for the next borrower.
///
/// Residual: `Kind::FromSql` (a client-side row-decode failure) fires *after*
/// the server returned rows successfully, so the transaction is NOT aborted
/// by it — but `Kind` is private in tokio-postgres (only `is_closed()` leaks
/// one variant), so `FromSql` is indistinguishable from `Timeout`/`Closed`/
/// `Io` via the public API. The conservative `true` over-fires `FromSql`,
/// issuing a spurious ROLLBACK on a still-valid transaction. This is rare (a
/// bug in our type conversion, not normal operation) and recoverable (the
/// user re-issues `BEGIN`); it's the accepted cost of not poisoning the pool
/// on the more common `Timeout`/`Closed`/`Io` cases. The plugin's query/execute
/// paths pass `&[]` (no params), so `Kind::ToSql` never fires here at all.
///
/// Returns `false` when not `in_transaction` (nothing to abort).
fn error_aborted_open_txn(e: &tokio_postgres::Error, in_transaction: bool) -> bool {
    error_aborts_open_txn_inner(e.as_db_error().is_some(), in_transaction)
}

/// Recompute `in_transaction` after a batch statement, honoring the
/// `txn_aborted` signal from `exec_query_on_client` (#170 prepare-failure
/// short-circuit + #181 runtime-error classification). Extracted as a
/// pure helper so the recompute logic is unit-testable without a live
/// database.
///
/// When `txn_aborted=true`, the handler already ROLLBACK'd the aborted
/// transaction — force `false` regardless of the statement's
/// `transaction_effect`, so the connection is released rather than re-pinned
/// as if its (now-dead) transaction were still open. Otherwise defer to the
/// normal state machine: a failed `COMMIT` still closes (`Closes` arm), a
/// failed ordinary statement keeps the prior state (`None` arm).
fn in_transaction_after_outcome(
    effect: TransactionEffect,
    succeeded: bool,
    before: bool,
    txn_aborted: bool,
) -> bool {
    if txn_aborted {
        return false;
    }
    effect.in_transaction_after(succeeded, before)
}

/// Run a result-set query on a transaction-mode pooler through an explicit
/// pinned transaction on a one-shot client (#160 / #163).
///
/// On a transaction-mode pooler, `BEGIN` pins the client to one server backend
/// for the whole sequence. While pinned:
///
/// 1. `DEALLOCATE ALL` clears stale server-side prepared statements on that
///    backend (left behind by a previous assignment's `typeinfo_statement`).
/// 2. `search_path` is set locally (inside the transaction) if a schema was
///    selected.
/// 3. `prepare(&query)` (the original user query, before pagination) resolves
///    every result column's type via tokio's `typeinfo_statement` — *while the
///    backend is pinned*, so the named statement can't be orphaned
///    mid-resolution, and *before* the data fetch drains the response stream,
///    so tokio never interleaves a fresh named prepare+query into a mid-drain
///    unnamed batch (the Supavisor hang mechanism). Pagination's appended
///    `LIMIT`/`OFFSET` does not change result column types, so the warmed
///    cache applies to the paginated data fetch too.
/// 4. `query_typed(&final_query, &[])` runs the data fetch using the
///    unnamed protocol — #149's pooler-safe path is preserved (#1097 stays
///    fixed), and binary `Row` decoding / `extract_value` is unchanged.
/// 5. A final `DEALLOCATE ALL` clears the statements `prepare` created.
/// 6. `COMMIT` ends the pin (a protected call, `read_only`, opens it with
///    `BEGIN READ ONLY` plus a read-back and ends it with `ROLLBACK` instead,
///    so nothing is ever committed).
///
/// The client comes from [`client::oneshot_pool_client`] — a transient pool
/// not inserted into the global cache. Both the client and its pool drop at
/// the end, so the connection (and tokio-postgres's private cached
/// `typeinfo_statement` handle, which `DEALLOCATE ALL` can't clear) dies with
/// it. No stale client-side type cache is ever returned to the pool.
///
/// The whole sequence is bounded by [`POOLED_TXN_TIMEOUT`]; a stall is an
/// actionable error, not a 120s host timeout. On any error after `BEGIN` we
/// best-effort `ROLLBACK` (the one-shot client drop closes the connection
/// regardless).
///
/// `read_only` makes this a protected call (`execute_read_only_query`).
///
/// The result's columns are named after the transaction has ended and outside
/// its timeout: by then the statement may have committed a write, and an error
/// would invite the caller to run it again.
pub(crate) async fn exec_query_pooled_txn(
    conn_params: &ConnectionParams,
    query: &str,
    limit: Option<u32>,
    page: u32,
    schema: Option<&str>,
    request_id: &Value,
    read_only: bool,
) -> Result<Value, String> {
    let (pg_client, cancel_guard, (mut result, origins)) = pooled_txn(
        conn_params,
        query,
        limit,
        page,
        schema,
        request_id,
        read_only,
    )
    .await?;
    let held = Discard::new(pg_client, conn_params.clone());
    name_columns(held, cancel_guard, &mut [(&mut result, origins)]).await;
    Ok(result)
}

/// [`exec_query_pooled_txn`] up to the end of the transaction. Answers the
/// result, the origins of its columns, and the idle one-shot client with its
/// cancel guard.
async fn pooled_txn(
    conn_params: &ConnectionParams,
    query: &str,
    limit: Option<u32>,
    page: u32,
    schema: Option<&str>,
    request_id: &Value,
    read_only: bool,
) -> Result<(PgClient, cancel::CancelGuard, (Value, Vec<ColumnOrigin>)), String> {
    // Claimed before the connection exists, so a `cancel` that arrives while it
    // is still being opened is remembered instead of dropped.
    let cancel_guard = cancel::CancelGuard::reserve(request_id.as_u64());

    // One-shot client: not returned to any pool, so its caches die with it.
    let pg_client = client::oneshot_pool_client(conn_params).await?;

    // Point the cancel handle for this in-flight query at the connection
    // (#126). The guard deregisters on drop — at every return path below.
    cancel_guard.attach(&pg_client, conn_params.clone());

    // Wrap the pinned work in a plugin-owned timeout so a Supavisor-style
    // stall surfaces here instead of at the host's 120s call timeout. A
    // timeout means the pooler wedged; the one-shot client drops and its
    // connection (and stale caches) dies regardless of the COMMIT/ROLLBACK
    // below.
    match tokio::time::timeout(POOLED_TXN_TIMEOUT, async {
        // Read before the pinned transaction opens, so it adds no statement to it.
        let schema = match schema {
            Some(s) => Some((s, base_search_path(conn_params, &pg_client).await?)),
            None => None,
        };
        pin_pooled_txn(
            &pg_client,
            query,
            limit,
            page,
            schema,
            read_only.then_some(&cancel_guard),
        )
        .await
    })
    .await
    {
        Ok(inner) => inner.map(|found| (pg_client, cancel_guard, found)),
        Err(_elapsed) => Err(format!(
            "Query timed out after {}s on a transaction-mode pooler. \
             This is the known #160/#163 failure mode when the pooler can't \
             track prepared statements for non-builtin result column types \
             (custom enums, composites, extension types). For PgBouncer, set \
             `max_prepared_statements > 0` in pgbouncer.ini; for poolers \
             without that setting, use a direct/session connection or the \
             pooler's session mode. See: \
             https://www.pgbouncer.org/config.html#max_prepared_statements",
            POOLED_TXN_TIMEOUT.as_secs()
        )),
    }
}

/// The pinned-transaction body, split out so [`exec_query_pooled_txn`] can
/// wrap it in a timeout without holding the one-shot client's lifetime in a
/// `Future`. `pg_client` must already be acquired.
///
/// Every error path after `BEGIN` except a `COMMIT` failure best-effort
/// rolls back before returning. A failed `COMMIT` doesn't need it: PostgreSQL
/// itself rolls the transaction back when `COMMIT` fails (e.g. on a deferred
/// constraint). In all cases the one-shot client drops on return and the
/// server aborts any leftover transaction when the connection closes, so the
/// explicit rollback is belt-and-suspenders — but explicit is cheaper than
/// relying on that.
///
/// `schema` comes with its [`BaseSearchPath`], for [`apply_search_path_local`].
async fn pin_pooled_txn(
    pg_client: &PgClient,
    query: &str,
    limit: Option<u32>,
    page: u32,
    schema: Option<(&str, BaseSearchPath)>,
    protected_call: Option<&cancel::CancelGuard>,
) -> Result<(Value, Vec<ColumnOrigin>), String> {
    let read_only = protected_call.is_some();
    // Pin the backend for the whole sequence. A protected call opens the
    // transaction read-only and always ends it with ROLLBACK, so the server
    // refuses any write the statement attempts and nothing is ever committed.
    let baseline = if read_only {
        match crate::handlers::read_only::begin_protected(pg_client).await {
            Ok(baseline) => Some(baseline),
            Err(e) => {
                // May be mid-transaction; the one-shot client closes right after.
                let _ = pg_client.batch_execute("ROLLBACK").await;
                return Err(e);
            }
        }
    } else if let Err(e) = pg_client.batch_execute("BEGIN").await {
        return Err(client::format_pg_error(&e));
    } else {
        None
    };

    // PostgreSQL discards a cancel that arrives while the backend is idle
    // between statements, and the BEGIN and read-back above are such statements:
    // a cancel landing there must stop the call here.
    let result = if protected_call.is_some_and(cancel::CancelGuard::is_cancelled) {
        Err(crate::handlers::read_only::CANCELLED_MESSAGE.to_string())
    } else {
        run_pinned_body(pg_client, query, limit, page, schema, read_only).await
    };

    // The one-shot client closes right after, but behind a pooler that does not
    // close the backend: end the call and undo the session state it created in
    // one message, so both happen on the backend that ran it.
    let end_protected_call = || async {
        match &baseline {
            Some(baseline) => {
                let sql = crate::handlers::read_only::rollback_and_clean_sql("ROLLBACK", baseline);
                if let Err(e) = pg_client.batch_execute(&sql).await {
                    log::warn!(
                        "PostgreSQL: ending a protected call behind a pooler failed: {}",
                        client::format_pg_error(&e)
                    );
                }
            }
            None => {
                let _ = pg_client.batch_execute("ROLLBACK").await;
            }
        }
    };

    match result {
        Ok(value) if read_only => {
            end_protected_call().await;
            Ok(value)
        }
        Ok(value) => {
            if let Err(e) = pg_client.batch_execute("COMMIT").await {
                return Err(format!("COMMIT failed: {}", client::format_pg_error(&e)));
            }
            Ok(value)
        }
        Err(e) => {
            // best-effort rollback; the one-shot client drops and closes
            // regardless, so the server aborts the txn even if this fails.
            end_protected_call().await;
            Err(e)
        }
    }
}

/// The pinned-transaction steps between `BEGIN` and `COMMIT`/`ROLLBACK`:
/// clear stale statements, set search_path, pre-resolve column types, run
/// the unnamed data fetch, clear statements again. Any error propagates up
/// to [`pin_pooled_txn`]'s rollback branch.
async fn run_pinned_body(
    pg_client: &PgClient,
    query: &str,
    limit: Option<u32>,
    page: u32,
    schema: Option<(&str, BaseSearchPath)>,
    read_only: bool,
) -> Result<(Value, Vec<ColumnOrigin>), String> {
    // Clear stale server-side prepared statements left by a previous
    // assignment's typeinfo query (or the connection's prior use).
    pg_client
        .batch_execute("DEALLOCATE ALL")
        .await
        .map_err(|e| format!("DEALLOCATE ALL failed: {}", client::format_pg_error(&e)))?;

    // Apply search_path inside the pinned transaction. `SET LOCAL` keeps the
    // change scoped to this transaction so it can't leak across pooler
    // reassignment — and since the backend is pinned for the transaction,
    // the `SET LOCAL` is guaranteed to land on the same backend that runs
    // the query.
    if let Some((s, base)) = schema {
        apply_search_path_local(pg_client, s, base).await?;
    }

    // Pre-resolve result column types while the backend is pinned. This is
    // the core of the fix: `prepare`'s internal `get_type`/`typeinfo_statement`
    // round-trip runs inside the pin, before the data fetch drains anything.
    // A 26000 here (the pooler couldn't track the statement even while
    // pinned — only possible if it rejects named statements outright) is
    // surfaced via `format_query_error` so the user sees the actionable
    // `max_prepared_statements` guidance.
    let is_transaction_pooler = true;
    if let Err(e) = pg_client.prepare(query).await {
        return Err(client::format_query_error(&e, is_transaction_pooler));
    }

    // Data fetch: unnamed protocol (#149's pooler-safe path). Binary Row
    // Decoding + extract_value unchanged. `pre_resolve_types = false` because
    // `run_pinned_body` already pre-resolved via its own `prepare` above.
    // `in_transaction = true` because this runs inside `pin_pooled_txn`'s own
    // BEGIN/COMMIT wrapper. `pre_resolve_types = false` means no pre-resolve
    // `prepare` runs in `exec_query_on_client` here, so the #170 prepare-failure
    // short-circuit can't fire (`prepare_err` is `None`).
    //
    // #181's runtime-error classification CAN fire here: `run_pinned_body`'s own
    // `prepare` above (line ~788) succeeds for a syntactically-valid query like
    // `SELECT 1/0`, then `query_typed` 22012s at execute → `error_aborted_open_txn`
    // returns `true` → `txn_aborted = true`, and `exec_query_on_client` issues a
    // best-effort ROLLBACK. This is *redundant but harmless*: `pin_pooled_txn`
    // (line ~744-748) already ROLLBACKs on `run_pinned_body`'s `Err` and the
    // one-shot client drops (closing the connection) regardless. The
    // `txn_aborted` signal itself is intentionally ignored on this path —
    // `run_pinned_body` returns only the result and its origins, and `pin_pinned_txn`
    // owns the transaction lifecycle (BEGIN/COMMIT/ROLLBACK) for the one-shot
    // client. So `txn_aborted=true` here does NOT flow to a batch caller's
    // `in_transaction_after_outcome` (there is no batch caller — this is the
    // single-query `exec_query_pooled_txn` path).
    //
    // (`run_pinned_body`'s own `prepare` above already surfaced a *prepare-time*
    // error directly at line ~788-790, before `exec_query_on_client` runs; only
    // a *runtime* error at `query_typed` reaches #181's classification here.)
    let outcome = exec_query_on_client(
        pg_client,
        query,
        limit,
        page,
        is_transaction_pooler,
        /* pre_resolve_types = */ false,
        if read_only {
            OpenTransaction::EndedByCaller
        } else {
            OpenTransaction::Open
        },
    )
    .await;

    // Clear the statements `prepare` created before COMMIT. Errors here are
    // non-fatal — the one-shot client drops and closes regardless. Log and
    // continue to the result.
    if let Err(e) = pg_client.batch_execute("DEALLOCATE ALL").await {
        log::debug!(
            "pooled-txn trailing DEALLOCATE failed: {}",
            client::format_pg_error(&e)
        );
    }

    // `txn_aborted` may be `true` here (a #181 runtime-error classification on
    // the `query_typed` path), but it's intentionally ignored — `pin_pooled_txn`
    // owns the one-shot client's transaction lifecycle and ROLLBACKs on this
    // function's `Err` regardless. The column origins go up with the result:
    // looking them up here could abort the transaction before its `COMMIT`.
    outcome.into_result()
}

/// Read the connection's base `search_path` and set it locally (`SET LOCAL`)
/// for the current pinned transaction. Same base-snapshot logic as
/// [`apply_search_path`], but the `SET LOCAL` (rather than `SET`) keeps the
/// change scoped to this transaction so it can't leak across pooler
/// reassignment — and since the backend is pinned for the transaction, the
/// `SET LOCAL` is guaranteed to land on the same backend that runs the query.
pub(crate) async fn apply_search_path_local(
    pg_client: &PgClient,
    schema: &str,
    base: BaseSearchPath,
) -> Result<(), String> {
    let set_path = search_path_local_sql(pg_client, schema, base).await?;
    pg_client
        .batch_execute(&set_path)
        .await
        .map_err(|e| format!("Failed to set search_path: {}", client::format_pg_error(&e)))
}

/// The `SET LOCAL search_path` statement [`apply_search_path_local`] runs,
/// without running it. Reading the base path is a query, which takes the
/// transaction's snapshot; a caller that must still accept a later
/// `SET TRANSACTION ISOLATION LEVEL` reads it before `BEGIN` and runs the
/// returned statement (a plain `SET`, which takes no snapshot) afterwards.
pub(crate) async fn search_path_local_sql(
    pg_client: &PgClient,
    schema: &str,
    base: BaseSearchPath,
) -> Result<String, String> {
    let read = pg_client
        .query_typed_one(
            read_search_path_sql(base),
            &[(
                &client::BASE_SEARCH_PATH_GUC as &(dyn ToSql + Sync),
                Type::TEXT,
            )],
        )
        .await
        .map_err(|e| {
            format!(
                "Failed to read search_path: {}",
                client::format_pg_error(&e)
            )
        })?;
    let snapshot: Option<String> = read.try_get(0).map_err(|e| {
        format!(
            "Failed to read search_path: {}",
            client::format_pg_error(&e)
        )
    })?;
    let live: String = read.try_get(1).map_err(|e| {
        format!(
            "Failed to read search_path: {}",
            client::format_pg_error(&e)
        )
    })?;
    let current = snapshot.unwrap_or(live);
    Ok(build_search_path_sql(schema, &current, true))
}

/// `current_setting(name, true)`, which returns NULL for a setting that was
/// never set instead of failing, arrived in PostgreSQL 9.6 (#248).
const MISSING_OK_CURRENT_SETTING_VERSION: i32 = 90_600;

/// Where a call reads the connection's base `search_path` from (#248).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BaseSearchPath {
    /// 9.6 and later: the snapshot the connection stored, or the live path
    /// where it stored none.
    SnapshotOrLive,
    /// Before 9.6, where reading a setting that was never set fails and no
    /// statement can test for one: the snapshot, which the connection's own
    /// `post_create` hook stored.
    Snapshot,
    /// Before 9.6 where the backend may not be the one whose hook stored the
    /// snapshot (behind a transaction pooler, which hands each transaction to
    /// any backend): the live path, as 9.6 falls back to on such a backend.
    Live,
}

impl BaseSearchPath {
    /// `snapshot_stored` says whether every statement of the call reaches the
    /// backend whose hook stored the snapshot.
    pub(crate) fn new(server_version: i32, snapshot_stored: bool) -> Self {
        if server_version >= MISSING_OK_CURRENT_SETTING_VERSION {
            Self::SnapshotOrLive
        } else if snapshot_stored {
            Self::Snapshot
        } else {
            Self::Live
        }
    }
}

/// The [`BaseSearchPath`] for a call on `pg_client`, a connection the caller
/// already holds.
pub(crate) async fn base_search_path(
    conn_params: &ConnectionParams,
    pg_client: &PgClient,
) -> Result<BaseSearchPath, String> {
    let server_version = client::server_version_num_on(conn_params, pg_client).await?;
    Ok(BaseSearchPath::new(
        server_version,
        !conn_params.is_transaction_pooler(),
    ))
}

/// Reads the base `search_path` snapshot (`$1` names its GUC) and the live
/// one. [`BaseSearchPath::Live`] leaves `$1` unread and the snapshot NULL.
fn read_search_path_sql(base: BaseSearchPath) -> &'static str {
    match base {
        BaseSearchPath::SnapshotOrLive => {
            "SELECT current_setting($1, true), current_setting('search_path')"
        }
        BaseSearchPath::Snapshot => "SELECT current_setting($1), current_setting('search_path')",
        BaseSearchPath::Live => "SELECT NULL::text, current_setting('search_path')",
    }
}

/// Build a `SET [LOCAL] search_path TO` statement that prepends `schema` onto
/// the connection's existing `search_path` rather than replacing it (#51), so
/// queries against objects in a different schema still resolve. `current`
/// is the verbatim value of `current_setting('search_path')`, emitted
/// unchanged — PostgreSQL accepts its own display form back as the right-hand
/// side of `SET search_path TO`, including the `"$user"` placeholder (probed
/// against a live database: `"$user"` set back verbatim still resolves to the
/// user's schema; unquoting it is a syntax error).
///
/// `local` selects `SET LOCAL` (scoped to the current transaction) over `SET`
/// (session-scoped). The pinned one-shot transaction path uses `SET LOCAL` so
/// the change can't leak across pooler reassignment; the shared cached path
/// uses `SET`.
fn build_search_path_sql(schema: &str, current: &str, local: bool) -> String {
    let kw = if local {
        "SET LOCAL search_path TO"
    } else {
        "SET search_path TO"
    };
    if current.trim().is_empty() {
        format!("{kw} {}", quote_identifier(schema))
    } else {
        format!("{kw} {}, {}", quote_identifier(schema), current)
    }
}

/// Prepend `schema` onto the connection's *base* `search_path` (#51). The
/// base is the value captured at connection creation by the `post_create`
/// hook in `client.rs` (after any startup script) — stored in the custom GUC
/// `app.tabularis_base_search_path`. Reading the base rather than the live
/// `current_setting('search_path')` is what makes the prepend idempotent
/// across recycled pooled connections (`RecyclingMethod::Fast` resets
/// nothing): without it, a recycled connection would report an
/// already-prepended path and each call would stack another schema, leaking
/// a previous selection into object resolution.
///
/// If the snapshot GUC is unset (e.g. the connection predates the snapshot
/// hook, or the hook failed at creation), the live
/// `current_setting('search_path')` is used — degrading to the pre-fix
/// behavior rather than erroring, so an older pool isn't broken by the new
/// code.
async fn apply_search_path(
    pg_client: &PgClient,
    schema: &str,
    base: BaseSearchPath,
) -> Result<(), String> {
    // One statement, so the path costs one round trip and can go out with the
    // statement it is for (see `with_search_path`). The unnamed-statement
    // protocol keeps it pooler-safe under transaction-mode poolers
    // (PgBouncer) — see `client`'s module note (tabularis#1097).
    pg_client
        .execute_typed(
            prepend_search_path_sql(base),
            &[
                (&schema as &(dyn ToSql + Sync), Type::TEXT),
                (
                    &client::BASE_SEARCH_PATH_GUC as &(dyn ToSql + Sync),
                    Type::TEXT,
                ),
            ],
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to set search_path: {}", client::format_pg_error(&e)))
}

/// Prepends the schema named `$1` onto the connection's base `search_path`,
/// for the session. `$2` names the GUC holding the base path.
///
/// The server does what `build_search_path_sql(schema, current, false)`
/// spells out for the two-step form: it reads the base snapshot, falls back
/// to the live path where the snapshot is unset (`current_setting(name, true)`
/// is NULL then), and leaves the schema alone on an empty path. A path set
/// from text is parsed like the list `SET search_path TO` takes, `"$user"`
/// included. `quote_ident` quotes the schema only where it has to, which is
/// how `SET` itself writes a name back, so `SHOW search_path` reads the same
/// either way.
const PREPEND_SEARCH_PATH_SQL: &str = "SELECT set_config('search_path', \
     CASE WHEN btrim(base.path) = '' THEN quote_ident($1) \
     ELSE quote_ident($1) || ', ' || base.path END, false) \
     FROM (SELECT COALESCE(current_setting($2, true), current_setting('search_path')) AS path) base";

/// [`PREPEND_SEARCH_PATH_SQL`] for [`BaseSearchPath::Snapshot`].
const PREPEND_SEARCH_PATH_SQL_PRE_96: &str = "SELECT set_config('search_path', \
     CASE WHEN btrim(base.path) = '' THEN quote_ident($1) \
     ELSE quote_ident($1) || ', ' || base.path END, false) \
     FROM (SELECT current_setting($2) AS path) base";

/// [`PREPEND_SEARCH_PATH_SQL`] for [`BaseSearchPath::Live`], leaving `$2`
/// unread.
const PREPEND_SEARCH_PATH_SQL_LIVE: &str = "SELECT set_config('search_path', \
     CASE WHEN btrim(base.path) = '' THEN quote_ident($1) \
     ELSE quote_ident($1) || ', ' || base.path END, false) \
     FROM (SELECT current_setting('search_path') AS path) base";

fn prepend_search_path_sql(base: BaseSearchPath) -> &'static str {
    match base {
        BaseSearchPath::SnapshotOrLive => PREPEND_SEARCH_PATH_SQL,
        BaseSearchPath::Snapshot => PREPEND_SEARCH_PATH_SQL_PRE_96,
        BaseSearchPath::Live => PREPEND_SEARCH_PATH_SQL_LIVE,
    }
}

/// Sets `schema` first on the `search_path` and runs `run`, in one round
/// trip: tokio-postgres sends a request when its future is first polled, the
/// first poll reaches both in this order, and the server takes them one after
/// the other. `base` is resolved by the caller beforehand: reading the server
/// version here would send that query first and let `run` overtake the path.
///
/// `run` is not held back when the path fails to apply, so only a statement
/// that `travels_with_search_path` may come here: the failure is reported and
/// what `run` read is dropped.
async fn with_search_path<T>(
    pg_client: &PgClient,
    schema: &str,
    base: BaseSearchPath,
    run: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    let (applied, outcome) = tokio::join!(apply_search_path(pg_client, schema, base), run);
    applied?;
    Ok(outcome)
}

/// Whether `query` may be sent together with the statement that sets its
/// `search_path`, instead of after that one has answered.
///
/// Sent together, the query runs even when the path failed to apply. That is
/// harmless for a statement that only reads, and not for one that writes. A
/// transaction-mode pooler is left out: it may hand each statement to a
/// different backend, and its result-set queries set the path their own way.
fn travels_with_search_path(conn_params: &ConnectionParams, query: &str) -> bool {
    !conn_params.is_transaction_pooler() && reads_only(query)
}

/// Whether `query` reads and does nothing else, as far as its text tells: it
/// opens with `SELECT`, `WITH`, `TABLE`, `VALUES` or `SHOW`, and names no
/// command that writes anywhere, so a data-modifying `WITH`, `SELECT INTO`
/// and `SELECT ... FOR UPDATE` are all refused. A name inside a string or a
/// comment refuses the statement as well. A function the statement calls can
/// still write, and `FOR SHARE` and `FOR KEY SHARE` can acquire row locks.
/// These effects can occur even if the pipelined search_path change fails.
fn reads_only(query: &str) -> bool {
    const READS: &[&str] = &["SELECT", "WITH", "TABLE", "VALUES", "SHOW"];
    const WRITES: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE", "INTO"];
    let opens_with_a_read = leading_keywords(query, 1)
        .first()
        .is_some_and(|word| READS.contains(&word.as_str()));
    opens_with_a_read
        && !query
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| WRITES.iter().any(|w| word.eq_ignore_ascii_case(w)))
}

/// Execute a query on an existing client (used by single and batch execution,
/// and by protected read-only queries inside their own transaction).
///
/// `transaction` says whether the call runs inside an open transaction and
/// who ends it (see [`OpenTransaction`]).
///
/// `is_transaction_pooler` selects error-message phrasing (definitive when
/// the host declared a transaction pooler, conditional when it didn't).
/// `pre_resolve_types` controls whether column types are pre-resolved via
/// `prepare` before the `query_typed` data fetch (#166/#168). `in_transaction`
/// is whether this query is running inside an *open* transaction (a
/// session-pinned batch reusing a prior `BEGIN`, or a bare batch whose earlier
/// statement was `BEGIN`) — it gates both the #170 prepare-failure short-
/// circuit AND the #181 runtime-error classification: a failed `prepare`
/// (#170) or a `query_typed`/`execute_typed` runtime error (#181) inside an
/// open transaction aborts it server-side, so the handler ROLLBACKs + surfaces
/// the real error + signals `txn_aborted=true` (see `QueryOutcome` and
/// `error_aborted_open_txn`).
/// The two flags are independent: a session-pinned pooler connection passes
/// `is_transaction_pooler = true` (for correct error phrasing) AND
/// `pre_resolve_types = true` (because the backend is pinned by the user's
/// open transaction, so the `prepare` is safe) — see `run_batch_in_session`.
pub(crate) async fn exec_query_on_client(
    pg_client: &PgClient,
    query: &str,
    limit: Option<u32>,
    page: u32,
    is_transaction_pooler: bool,
    pre_resolve_types: bool,
    transaction: OpenTransaction,
) -> QueryOutcome {
    let in_transaction = transaction.is_open();
    let caller_ends_transaction = transaction.ended_by_caller();
    // Only a statement that reads is worth naming columns for. The lookup itself
    // is the caller's, once the transaction this runs in is over.
    let wants_origins = reads_only(query);
    // Check if the statement returns a result set
    if !returns_result_set(query) {
        // Unnamed-statement protocol (`execute_typed`) — pooler-safe under
        // transaction-mode poolers (PgBouncer); see `client`'s module note
        // (tabularis#1097). No params for this branch.
        let affected = pg_client.execute_typed(query, &[]).await;
        // #181: a runtime error (a failed DDL/write, a constraint violation)
        // inside an open transaction aborts it server-side. Classify on the
        // raw `tokio_postgres::Error` before formatting, so the caller can
        // force `in_transaction=false` and the aborted connection isn't
        // re-pinned (which would 25P02-cascade the next batch's first
        // statement). Gate on `transaction_effect(query)` being neither `Closes`
        // nor `Chains` so a failed `COMMIT`/`ROLLBACK`/`END` (`Closes`) AND a
        // failed `COMMIT AND CHAIN`/`ROLLBACK AND CHAIN`/`ABORT AND CHAIN`
        // (`Chains` — a failed `Chains` ends the transaction server-side just
        // like a failed `Closes`, per `in_transaction_after`'s `(Chains, false)
        // => false` arm) are NOT given a spurious ROLLBACK + "rolled back"
        // notice. Those verbs already ended the transaction server-side and
        // are handled by the existing `Closes`/`Chains` path in
        // `in_transaction_after_outcome`.
        let txn_aborted = match &affected {
            Ok(_) => false,
            Err(e) => {
                error_aborted_open_txn(e, in_transaction)
                    && !matches!(
                        transaction_effect(query),
                        TransactionEffect::Closes | TransactionEffect::Chains
                    )
            }
        };
        let rolled_back = txn_aborted && !caller_ends_transaction;
        if rolled_back {
            // Best-effort ROLLBACK; the transaction is aborted, so ROLLBACK is
            // the one command PostgreSQL still accepts in this state. A
            // failure here is logged, not fatal — the connection still drops
            // back to the pool and `RecyclingMethod::Fast` will surface a
            // stale-state issue on reuse if it ever matters.
            if let Err(rollback_err) = pg_client.batch_execute("ROLLBACK").await {
                log::warn!(
                    "ROLLBACK after an execute_typed error aborted a transaction failed: {rollback_err}"
                );
            }
        }
        let result = affected
            .map(|affected| {
                json!({
                    "columns": [],
                    "rows": [],
                    "affected_rows": affected,
                    "truncated": false,
                    "pagination": null,
                })
            })
            .map_err(|e| {
                let msg = client::format_pg_error(&e);
                if rolled_back {
                    // Tell the user the transaction was rolled back so the
                    // state change isn't implicit — a multi-statement batch's
                    // user needs to know earlier writes were discarded.
                    format!("{msg}{TXN_ROLLED_BACK_NOTICE}")
                } else {
                    msg
                }
            });
        return QueryOutcome {
            result,
            txn_aborted,
            origins: Vec::new(),
        };
    }

    // Only statements whose PostgreSQL syntax actually accepts a trailing
    // LIMIT/OFFSET get one appended (#70: `SHOW search_path` with a `limit`
    // param produced "syntax error at or near LIMIT" — SHOW and CALL, unlike
    // SELECT/WITH/VALUES/TABLE/EXPLAIN, don't accept that clause). Statements
    // that don't get real SQL pagination still respect `limit` by capping
    // rows client-side below (`manual_limit`).
    let is_paginated = limit.is_some() && supports_trailing_limit_clause(query);
    let (final_query, page_size) = if is_paginated {
        let lim = limit.unwrap();
        (
            crate::utils::pagination::build_paginated_query(query, lim, page),
            lim,
        )
    } else {
        (query.to_string(), 0u32)
    };
    let manual_limit = if is_paginated { None } else { limit };

    // Pre-resolve result column types before the data fetch (#166 for direct
    // connections, #169 for session-pinned pooler connections inside an open
    // transaction). tokio-postgres's `query_typed` resolves non-builtin column
    // types (`get_type` → the internal named `typeinfo_statement`) *inside*
    // its `RowDescription` loop, mid-stream, over the same channel delivering
    // the query's `DataRow`s. The typeinfo reply is queued behind the pending
    // rows, but `query_typed` won't read the rows until `get_type` returns →
    // a deadlock once the row data fills the bounded `responses` channel +
    // socket buffer (hence the size threshold — small results pass, large
    // ones hang). This is not pooler-specific; it deadlocks on any
    // connection.
    //
    // `prepare` runs Parse+Describe+Sync with no Execute/no DataRows, so its
    // `get_type` interleave has an empty channel and completes cleanly,
    // warming `CachedTypeInfo.types` on the shared `InnerClient`. The
    // subsequent `query_typed` then hits that cache (`get_type`'s
    // `client.type_(oid)` returns early) → no `typeinfo_statement` mid-drain
    // → no deadlock, regardless of result size. This is equivalent to rc.8's
    // behavior (rc.8 used the named `query()` path which resolved types in
    // its prepare's Describe phase; this uses a separate `prepare` + the
    // unnamed `query_typed`, but the outcome — types resolved before the
    // data fetch, no mid-stream interleave — is the same), which worked.
    //
    // Gated on `pre_resolve_types`, set by the caller for the cases where a
    // plain `prepare` is safe:
    //  * Direct connections (`!is_transaction_pooler`, the #166 path): no
    //    backend reassignment to collide with, so a named statement is fine.
    //  * Session-pinned pooler connections inside an open transaction (the
    //    #169 batch path, `in_transaction`): the user's `BEGIN` pins the
    //    backend, so a named statement can't be orphaned by reassignment.
    //  * A transaction-pooler bare batch whose earlier statement set
    //    session-local state (the #173 batch path, `session_state_set`, no
    //    open transaction): the SELECT must stay on the shared client to see
    //    the `SET`/temp table. This re-runs the `prepare` pattern the removed
    //    pre-warm (ca33b98) used, so on a *real* PgBouncer it can 42P05 if the
    //    pooler reassigns the backend during the prepare's typeinfo round-trip
    //    — but the prepare is non-fatal (swallowed below), and on the
    //    direct+`pooler_mode=transaction` config the PR targets there's no
    //    reassignment, so it's safe there. The remaining no-open-transaction
    //    pooler case with NO prior session state still routes to the #164
    //    one-shot pinned path (see `run_batch_in_session`), not here.
    //
    // The pre-resolve's failure handling is gated on `in_transaction` (#170):
    //
    //  * Inside an open transaction (`in_transaction=true`): a prepare
    //    Parse-time error (42P01 relation does not exist, 42501 permission
    //    denied, syntax error, …) *aborts the transaction server-side*. Running
    //    `query_typed` next would fail with 25P02 ("current transaction is
    //    aborted") instead of the real, actionable error — a confusing cascade
    //    that, because `transaction_effect("SELECT")=None` keeps the batch
    //    caller's `in_transaction=true`, also re-pins the aborted connection
    //    and 25P02s every subsequent batch until an explicit ROLLBACK. So a
    //    prepare failure here short-circuits: best-effort ROLLBACK, surface the
    //    prepare's real error via `format_query_error`, and signal
    //    `txn_aborted=true` so the caller forces `in_transaction=false` and
    //    releases the connection instead of re-pinning it.
    //
    //  * Outside an open transaction (`in_transaction=false`): a prepare
    //    failure is *recoverable*. The canonical case is a 42P05 on a real
    //    PgBouncer bare batch (the `session_state_set` #173 path) where the
    //    pooler reassigned the backend during the prepare's `typeinfo_statement`
    //    round-trip — `query_typed`'s unnamed protocol sidesteps the lost named
    //    statement and can still succeed. So the swallow is preserved here:
    //    `query_typed` runs anyway, and for builtin types `get_type` is always
    //    a `Type::from_oid` cache hit (no `typeinfo_statement`, no hang). A
    //    prepare failure on a valid result-set query is rare, and when it does
    //    happen outside a transaction the worst case is the real error
    //    surfacing from `query_typed` rather than a 25P02 cascade.
    //
    // `query_typed` is bounded by `POOLED_TXN_TIMEOUT` *only when the
    // pre-resolve failed* — that's the path that can hang (cold type cache →
    // `get_type` fires `typeinfo_statement` mid-stream → the #160/#163
    // deadlock). When the prepare succeeded (cache warm) or was skipped,
    // `query_typed` is unbounded-safe, matching the pooler-pinned path's
    // contract and today's behavior. This bounds the hang (consequence A of
    // #170) without tightening the direct path for the common case.
    //
    // The `Statement` is kept alive (not dropped immediately) so its
    // `.columns()` can be reused by the empty-rows branch below instead of
    // preparing a second time. (The warmed type cache persists on the shared
    // `InnerClient` regardless of the `Statement`'s lifetime — `Statement::Drop`
    // sends a server `Close` but does not clear `CachedTypeInfo.types` — so
    // holding it alive is for `.columns()` reuse, not cache persistence.)
    //
    // The prepare and the data fetch go out together and the client waits on
    // both at once, so the pre-resolve costs no round trip of its own:
    // tokio-postgres sends a request when its future is first polled, the
    // prepare is polled first, and the server takes the two in that order.
    // The fetch no longer depends on the prepare for its types: the vendored
    // `query_typed` receives its rows before it looks up a type it has not
    // met (see vendor/tokio-postgres/README.tabularis.md), so a cold type
    // cache cannot stall it whichever of the two is answered first. The
    // prepare still decides everything it decided before: its failure inside
    // an open transaction short-circuits below, where the fetch, sent behind
    // it, met the transaction already aborted and ran nothing.
    let fetch = pg_client.query_typed(&final_query, &[]);
    tokio::pin!(fetch);
    // The fetch's answer, when it came in while the prepare was awaited.
    let mut fetched: Option<Result<Vec<tokio_postgres::Row>, tokio_postgres::Error>> = None;
    let mut prepared: Option<tokio_postgres::Statement> = None;
    let prepare_err: Option<tokio_postgres::Error> = if pre_resolve_types {
        let prepare = pg_client.prepare(&final_query);
        tokio::pin!(prepare);
        let outcome = loop {
            tokio::select! {
                biased;
                outcome = &mut prepare => break outcome,
                rows = &mut fetch, if fetched.is_none() => fetched = Some(rows),
            }
        };
        match outcome {
            Ok(stmt) => {
                prepared = Some(stmt);
                None
            }
            Err(e) => Some(e),
        }
    } else {
        None
    };

    // #170: short-circuit on a prepare failure *inside an open transaction*.
    //
    // The prepare already aborted the transaction server-side (any hard ERROR
    // during Parse/Describe/Sync puts the txn block into `inError`/`INFAILED`).
    // Running `query_typed` next would fail with 25P02 ("current transaction is
    // aborted") and hide the real, actionable error — and because
    // `transaction_effect("SELECT")=None` keeps the batch caller's
    // `in_transaction=true`, the aborted connection would be re-pinned and
    // every subsequent batch 25P02s until an explicit ROLLBACK (the cascade).
    //
    // The ROLLBACK here is deliberate and not a regression of psql semantics.
    // The transaction is *already dead* — the pending writes in it are
    // discardable either way (psql would discard them when the user issues the
    // ROLLBACK the aborted state forces; we discard them now). Ending the
    // transaction lets the remaining statements in the batch run cleanly
    // (autocommit) instead of 25P02ing, and surfaces the real error. We tell
    // the user the transaction was rolled back in the error message so the
    // state change isn't silent.
    //
    // A SAVEPOINT can't help here: the prepare aborted the *outer* transaction,
    // not a savepoint, so there's nothing to roll back *to* that would leave the
    // earlier writes intact. The alternative — keeping `in_transaction=true`
    // and letting the user ROLLBACK explicitly — is the 25P02 cascade this fix
    // exists to close.
    if let Some(e) = prepare_err.as_ref() {
        if should_short_circuit_on_prepare_err(in_transaction) {
            // Best-effort ROLLBACK; the transaction is aborted, so ROLLBACK is
            // the one command PostgreSQL still accepts in this state. A
            // failure here is logged, not fatal — the connection still drops
            // back to the pool and `RecyclingMethod::Fast` will surface a
            // stale-state issue on reuse if it ever matters.
            if !caller_ends_transaction {
                if let Err(rollback_err) = pg_client.batch_execute("ROLLBACK").await {
                    log::warn!(
                        "ROLLBACK after a prepare failure aborted a transaction failed: {rollback_err}"
                    );
                }
            }
            // Surface the prepare's real SQLSTATE (e.g. 42P01) and tell the
            // user the transaction was rolled back, so the state change isn't
            // implicit — a multi-statement batch's user needs to know earlier
            // writes were discarded.
            return QueryOutcome {
                result: Err(format!(
                    "{}{}",
                    client::format_query_error(e, is_transaction_pooler),
                    if caller_ends_transaction {
                        ""
                    } else {
                        TXN_ROLLED_BACK_NOTICE
                    },
                )),
                txn_aborted: true,
                origins: Vec::new(),
            };
        }
        // else: outside a transaction — preserve the recoverable swallow
        // (42P05 on a real PgBouncer bare batch). Fall through to
        // `query_typed`, bounded below.
    }

    // Execute query
    // Unnamed-statement protocol (`query_typed`) — pooler-safe under
    // transaction-mode poolers (PgBouncer); see `client`'s module note
    // (tabularis#1097). No params for user-issued queries.
    //
    // On a transaction-mode pooler, a prepared-statement error (26000/42P05)
    // from tokio-postgres's internal `typeinfo_statement` (fired by
    // non-builtin column types) is rewritten with actionable guidance via
    // `format_query_error` (#157).
    //
    // Bounded by `POOLED_TXN_TIMEOUT` only when the pre-resolve `prepare`
    // failed (cold type cache → mid-stream `typeinfo_statement` hang risk,
    // #160/#163/#170). When the prepare succeeded (cache warm) or was skipped,
    // `query_typed` is unbounded-safe.
    // #181: keep the raw `tokio_postgres::Error` here (defer `map_err` to the
    // single outer error arm below) so we can classify it with
    // `error_aborted_open_txn` before formatting — a runtime error inside an
    // open transaction aborted the txn and the caller must not re-pin the
    // aborted connection. The timed branch's `Ok(Err(e))` arm is only reached
    // when `!in_transaction` (the short-circuit above returned when
    // `in_transaction`), so classification there returns `false` (the
    // `!in_transaction` guard) and the outer arm's behavior is unchanged for
    // that sub-path.
    // The fetch from where it stands: its answer when that already came in,
    // else the rest of it.
    let rest_of_fetch = async {
        match fetched {
            Some(rows) => rows,
            None => fetch.await,
        }
    };
    let rows: Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> = if prepare_err.is_some() {
        match tokio::time::timeout(POOLED_TXN_TIMEOUT, rest_of_fetch).await {
            Ok(Ok(rows)) => Ok(rows),
            Ok(Err(e)) => Err(e),
            Err(_elapsed) => {
                // The `in_transaction=true` + `prepare_err.is_some()` case was
                // intercepted by the short-circuit above (which already
                // ROLLBACK'd and returned), so this arm is only reached with
                // `in_transaction=false`. There's no open transaction to
                // roll back; `txn_aborted` is `false`. The dropped inner
                // `query_typed` future is reclaimed by tokio-postgres's
                // connection task paging through the abandoned response to
                // `ReadyForQuery`, so the connection returns to idle and the
                // pool reclaims it normally.
                debug_assert!(
                    !in_transaction,
                    "the short-circuit above returns when in_transaction; \
                     this timeout arm is only reached with in_transaction=false"
                );
                return QueryOutcome {
                    result: Err(format!(
                        "Query timed out after {}s. The pre-resolve `prepare` failed and the \
                         subsequent data fetch did not complete within the plugin's bound; the \
                         connection has been released. Re-run the query, or if it reproduces, \
                         check whether the result column types (enums, composites, extension \
                         types) are resolvable on this connection.",
                        POOLED_TXN_TIMEOUT.as_secs()
                    )),
                    txn_aborted: false,
                    origins: Vec::new(),
                };
            }
        }
    } else {
        rest_of_fetch.await
    };
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            // #181: a `query_typed` runtime error (division by zero, a
            // constraint violation at fetch, a 42P01 on a relation dropped
            // between prepare and fetch) inside an open transaction aborts
            // it server-side. Classify on the raw error before formatting,
            // ROLLBACK the now-dead transaction, and signal `txn_aborted`
            // so the caller forces `in_transaction=false` and the aborted
            // connection isn't re-pinned (which would 25P02-cascade the next
            // batch's first statement). Gate on `transaction_effect(query)`
            // being neither `Closes` nor `Chains` so a failed
            // `COMMIT`/`ROLLBACK`/`END`/`COMMIT AND CHAIN` (already handled by
            // the `Closes`/`Chains` path in `in_transaction_after_outcome`)
            // doesn't get a spurious ROLLBACK + "rolled back" notice. (Result-
            // set queries reaching this arm are never transaction-control
            // verbs, so the gate is always-true here — kept for parity with
            // the `execute_typed` arm and to document the intent.)
            let txn_aborted = error_aborted_open_txn(&e, in_transaction)
                && !matches!(
                    transaction_effect(query),
                    TransactionEffect::Closes | TransactionEffect::Chains
                );
            let rolled_back = txn_aborted && !caller_ends_transaction;
            if rolled_back {
                if let Err(rollback_err) = pg_client.batch_execute("ROLLBACK").await {
                    log::warn!(
                        "ROLLBACK after a query_typed error aborted a transaction failed: {rollback_err}"
                    );
                }
            }
            let msg = client::format_query_error(&e, is_transaction_pooler);
            return QueryOutcome {
                result: Err(if rolled_back {
                    format!("{msg}{TXN_ROLLED_BACK_NOTICE}")
                } else {
                    msg
                }),
                txn_aborted,
                origins: Vec::new(),
            };
        }
    };

    if rows.is_empty() {
        // Get columns from the statement if possible. When the pre-resolve
        // ran and succeeded, reuse its `.columns()` instead of preparing a
        // second time. When the pre-resolve didn't run (or failed), try once
        // more for column discovery only if `prepare` is safe here (direct
        // connections, or session-pinned pooler connections where the backend
        // is pinned). On a transaction-mode pooler where `prepare` is unsafe
        // (the one-shot path handles its own pre-resolve), return `columns:
        // []` — the host handles empty columns gracefully (#157,
        // tabularis#1097).
        //
        // #170: when the pre-resolve `prepare` failed (`prepare_err.is_some()`),
        // the type cache may still be cold; bound this column-discovery prepare
        // with the same `POOLED_TXN_TIMEOUT` so a wedged pooler can't pin the
        // worker past the host's 120s. (This path is only reached when
        // `in_transaction=false` — the `in_transaction=true` prepare-failure
        // case short-circuited above — so a timeout here does not abort an
        // open transaction; `txn_aborted` stays `false`.) A timeout is treated
        // as "columns unavailable" (`vec![]`), matching the existing failure
        // shape.
        let described = if prepared.is_none() && pre_resolve_types {
            // Pre-resolve was attempted but failed; try once more for column
            // discovery (the pre-#166 behavior for direct empty result sets).
            if prepare_err.is_some() {
                tokio::time::timeout(POOLED_TXN_TIMEOUT, pg_client.prepare(&final_query))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
            } else {
                pg_client.prepare(&final_query).await.ok()
            }
        } else {
            prepared
        };
        // Names and origins come from the same description, whichever of the
        // two prepares provided it.
        let described_columns = described
            .as_ref()
            .map(|stmt| stmt.columns())
            .unwrap_or_default();
        let columns: Vec<String> = described_columns
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        let origins = if wants_origins {
            column_origins::origins_of(described_columns)
        } else {
            Vec::new()
        };

        let pagination = if is_paginated {
            Some(json!({
                "page": page,
                "page_size": page_size,
                "total_rows": null,
                "has_more": false,
            }))
        } else {
            None
        };

        return QueryOutcome {
            result: Ok(result_set(
                columns,
                Value::Array(Vec::new()),
                false,
                pagination,
            )),
            txn_aborted: false,
            origins,
        };
    }

    // Extract columns from first row
    let columns: Vec<String> = rows[0]
        .columns()
        .iter()
        .map(|c| c.name().to_string())
        .collect();

    // Determine has_more/truncate — via the paginated page size for a real
    // SELECT, or by capping to the raw limit client-side otherwise.
    let cap = if is_paginated {
        Some(page_size as usize)
    } else {
        manual_limit.map(|l| l as usize)
    };
    let truncated = cap.is_some_and(|c| rows.len() > c);
    let result_rows = match cap {
        Some(c) if truncated => &rows[..c],
        _ => &rows[..],
    };

    let origins = if wants_origins {
        column_origins::origins_of(rows[0].columns())
    } else {
        Vec::new()
    };

    // A result with no limit keeps its decoded rows for the worker to encode
    // as it writes the reply, instead of building them into the tree here
    // (#259). Paged and capped results encode now: they're small, and
    // truncating needs the slice above. With no limit, `cap` is `None`, so
    // `result_rows` is all of `rows`.
    let json_rows = if limit.is_none() {
        match crate::stream::defer(rows) {
            Ok(placeholder) => placeholder,
            Err(rows) => Value::Array(rows.iter().map(crate::stream::row_value).collect()),
        }
    } else {
        Value::Array(result_rows.iter().map(crate::stream::row_value).collect())
    };

    let pagination = if is_paginated {
        Some(json!({
            "page": page,
            "page_size": page_size,
            "total_rows": null,
            "has_more": truncated,
        }))
    } else {
        None
    };

    QueryOutcome {
        result: Ok(result_set(columns, json_rows, truncated, pagination)),
        txn_aborted: false,
        origins,
    }
}

/// A result-set reply, built by moving `rows` in rather than letting
/// `json!` copy it (#252). `rows` is the rows array, or the placeholder a
/// deferred result streams in place of (see [`crate::stream`]).
fn result_set(
    columns: Vec<String>,
    rows: Value,
    truncated: bool,
    pagination: Option<Value>,
) -> Value {
    object([
        ("columns", columns.into()),
        ("rows", rows),
        ("affected_rows", 0.into()),
        ("truncated", truncated.into()),
        ("pagination", pagination.unwrap_or(Value::Null)),
    ])
}

/// What a statement does to the surrounding transaction.
///
/// Decides whether the connection a batch ran on must be kept for the next
/// batch of the same session (an explicit transaction is still open) or may
/// go back to the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionEffect {
    /// Opens an explicit transaction (`BEGIN`, `START TRANSACTION`).
    Opens,
    /// Closes the current transaction (`COMMIT`, `ROLLBACK`, `END`).
    ///
    /// `ROLLBACK TO SAVEPOINT` does not close it and is classified as
    /// [`TransactionEffect::None`].
    Closes,
    /// Ends the current transaction and opens a new one (`COMMIT AND CHAIN`).
    Chains,
    /// Leaves the transaction state as it was.
    None,
}

impl TransactionEffect {
    /// Whether a transaction is open after a statement with this effect ran.
    pub fn in_transaction_after(self, succeeded: bool, before: bool) -> bool {
        match (self, succeeded) {
            (TransactionEffect::Opens | TransactionEffect::Chains, true) => true,
            // PostgreSQL ends the transaction even when COMMIT itself fails, e.g. on a deferred constraint.
            (TransactionEffect::Closes, _) | (TransactionEffect::Chains, false) => false,
            _ => before,
        }
    }
}

/// Classify a statement's effect on the transaction state.
///
/// Only the leading keywords are inspected, so a `BEGIN` inside a string
/// literal or a later clause cannot be mistaken for transaction control. A
/// PL/pgSQL `BEGIN … END` body is not a concern: it arrives inside a `DO`
/// or `CREATE FUNCTION` statement, whose leading keyword is neither.
pub fn transaction_effect(query: &str) -> TransactionEffect {
    // Six cover the longest form, `ROLLBACK TRANSACTION AND NO CHAIN`.
    let mut words = leading_keywords(query, 6).into_iter();
    let Some(first) = words.next() else {
        return TransactionEffect::None;
    };
    let mut rest: Vec<String> = words.collect();
    // `WORK` / `TRANSACTION` after a transaction-control verb is optional noise.
    if matches!(first.as_str(), "COMMIT" | "END" | "ROLLBACK" | "ABORT")
        && matches!(
            rest.first().map(String::as_str),
            Some("WORK" | "TRANSACTION")
        )
    {
        rest.remove(0);
    }
    let second = rest.first().map(String::as_str);
    let chains = rest.windows(2).any(|p| p[0] == "AND" && p[1] == "CHAIN");

    match first.as_str() {
        // `BEGIN` alone, `BEGIN TRANSACTION`, `BEGIN ISOLATION LEVEL …`.
        "BEGIN" => TransactionEffect::Opens,
        "START" if second == Some("TRANSACTION") => TransactionEffect::Opens,
        // Two-phase commit acts on a prepared transaction, not this session's.
        "COMMIT" | "ROLLBACK" if second == Some("PREPARED") => TransactionEffect::None,
        // `ROLLBACK [WORK] TO [SAVEPOINT] x` unwinds to a savepoint and leaves the transaction open.
        "ROLLBACK" if second == Some("TO") => TransactionEffect::None,
        "COMMIT" | "END" | "ROLLBACK" | "ABORT" if chains => TransactionEffect::Chains,
        "COMMIT" | "END" | "ROLLBACK" | "ABORT" => TransactionEffect::Closes,
        // `PREPARE TRANSACTION` dissociates the transaction from the session.
        "PREPARE" if second == Some("TRANSACTION") => TransactionEffect::Closes,
        _ => TransactionEffect::None,
    }
}

/// The first `n` keywords of `query`, uppercased. Every `--` and (nested)
/// `/* */` comment is skipped, wherever it appears, and reading stops at a
/// string literal, dollar quote or `;`, so no data is read as a keyword.
pub(crate) fn leading_keywords(query: &str, n: usize) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = query.chars().peekable();
    let mut comment_depth = 0usize;
    while let Some(c) = chars.next() {
        if comment_depth > 0 {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                comment_depth -= 1;
            } else if c == '/' && chars.peek() == Some(&'*') {
                chars.next();
                comment_depth += 1;
            }
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c.to_ascii_uppercase());
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
            if words.len() == n {
                return words;
            }
        }
        match (c, chars.peek()) {
            ('-', Some('-')) => {
                // PostgreSQL ends a `--` comment at `\n` or `\r`; stopping only
                // at `\n` would read a keyword the server treats as code as
                // part of the comment.
                for c in chars.by_ref() {
                    if c == '\n' || c == '\r' {
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                comment_depth = 1;
            }
            ('\'' | '"' | '$' | ';', _) => return words,
            _ => {}
        }
    }
    if !word.is_empty() && words.len() < n {
        words.push(word);
    }
    words
}

/// Strip leading SQL comments (`-- …` line comments and `/* … */` block
/// comments) and whitespace so the first statement keyword is at position 0.
/// Matches the builtin driver's `drivers/common/query.rs::strip_leading_sql_comments`
/// — `returns_result_set`/`is_select_query` must agree on where a statement
/// "really" starts, or a comment-headed query gets misclassified.
fn strip_leading_sql_comments(query: &str) -> &str {
    let mut s = query;
    loop {
        s = s.trim_start();
        if s.starts_with("--") {
            // `\n` or `\r` ends the comment, as in PostgreSQL's lexer.
            match s.find(['\n', '\r']) {
                Some(pos) => s = &s[pos + 1..],
                None => return "",
            }
        } else if let Some(mut comment) = s.strip_prefix("/*") {
            let mut depth = 1;
            while depth > 0 {
                let Some(pos) = comment.find(['/', '*']) else {
                    return "";
                };
                comment = &comment[pos..];
                if let Some(rest) = comment.strip_prefix("*/") {
                    depth -= 1;
                    comment = rest;
                } else if let Some(rest) = comment.strip_prefix("/*") {
                    depth += 1;
                    comment = rest;
                } else {
                    comment = &comment[1..];
                }
            }
            s = comment;
        } else {
            break;
        }
    }
    s
}

/// Check if a SQL statement returns a result set (SELECT, WITH, SHOW, etc.)
pub(crate) fn returns_result_set(query: &str) -> bool {
    let upper = strip_leading_sql_comments(query).to_uppercase();
    upper.starts_with("SELECT")
        || upper.starts_with("WITH")
        || upper.starts_with("SHOW")
        || upper.starts_with("EXPLAIN")
        || upper.starts_with("DESCRIBE")
        || upper.starts_with("VALUES")
        || upper.starts_with("TABLE")
        || upper.starts_with("PRAGMA")
        || upper.starts_with("CALL")
}

/// Whether `query` sets session-local state — a session `SET` (without
/// `LOCAL`) or a `CREATE TEMP[ORARY] TABLE` outside a transaction — that a
/// later statement in the same bare batch would see only on the *same*
/// connection (#173).
///
/// `run_batch_in_session` uses this to keep a result-set `SELECT` on the
/// shared batch client (with a column-type pre-resolve) instead of the #172
/// one-shot path when routing to a fresh connection would lose the state:
/// the one-shot applies only the host's `schema` via `SET LOCAL` and never
/// replays the user's prior `SET`/temp table. On `main` (rc.11, before
/// #172) every statement of a batch ran on one shared `pg_client`, so
/// `["SET extra_float_digits = 3", "SELECT 1.0/3.0"]` (or `["CREATE TEMP
/// TABLE t ...", "SELECT * FROM t"]`) reliably shared state; #172's
/// `!in_transaction` routing to the one-shot broke that for transaction
/// poolers.
///
/// Transaction-scoped forms are deliberately **excluded**:
/// - `SET LOCAL ...` dies at transaction end. With no open transaction the
///   one-shot path wraps its own `BEGIN`/`COMMIT`, so a `SET LOCAL` is
///   correctly scoped there; with an open transaction the `in_transaction`
///   branch already keeps the SELECT on the shared client. Either way a
///   bare-batch SELECT on a fresh one-shot connection would never have seen
///   it, so excluding it keeps the cheaper, pooler-safe one-shot path.
/// - `SET TRANSACTION ...` / `SET CONSTRAINTS ...` are transaction-control
///   verbs (not GUCs): outside a `BEGIN` they're a no-op or set only the
///   next transaction's characteristics, not session state a later SELECT
///   depends on. Excluding them avoids a false positive that would route a
///   later SELECT to the shared client unnecessarily.
/// - `CREATE TEMP TABLE` *inside* a `BEGIN` is likewise covered by the
///   `in_transaction` branch; this classifier only decides the
///   `!in_transaction` case.
///
/// A permanent `CREATE TABLE`/`CREATE TYPE`/etc. is visible to any
/// connection, so the one-shot sees it — not session-local, excluded.
///
/// Soundness over completeness: uncommon session-state forms
/// (`SELECT set_config(..., false)`, `RESET`) may be missed and degrade
/// gracefully to the one-shot (the current, pre-fix behavior) — a false
/// negative is never a *new* regression. A false positive routes to the
/// shared client with a pre-resolve, the same safe path the
/// `in_transaction` branch uses, so it is not dangerous, only occasionally
/// suboptimal. (`SET SESSION AUTHORIZATION` is *not* missed — it starts
/// with `SET` and its second keyword is `SESSION`, not `LOCAL`, so it is
/// caught.)
///
/// Shares [`leading_keywords`] with [`transaction_effect`], so comment
/// stripping and string-literal handling match (a comment-headed `SET` still
/// counts; a `SET` inside a string literal does not).
pub fn sets_session_local_state(query: &str) -> bool {
    // Four keywords cover the longest form: `CREATE [GLOBAL|LOCAL] TEMP TABLE`
    // (`GLOBAL`/`LOCAL` are optional deprecated noise words before TEMP, both
    // still accepted by PostgreSQL and still create a session-scoped temp
    // table — verified live).
    let mut words = leading_keywords(query, 4).into_iter();
    let Some(first) = words.next() else {
        return false;
    };
    let second = words.next();
    let third = words.next();
    let fourth = words.next();
    match first.as_str() {
        // Any `SET` that is neither `SET LOCAL` nor a transaction-control verb
        // is session-scoped (`SET <guc>`, `SET ROLE`, `SET SESSION ...`).
        "SET" => !matches!(
            second.as_deref(),
            Some("LOCAL") | Some("TRANSACTION") | Some("CONSTRAINTS")
        ),
        // `CREATE [GLOBAL|LOCAL] TEMP[ORARY] TABLE` lives for the session and
        // is connection-scoped; the optional `GLOBAL`/`LOCAL` qualifier (both
        // deprecated, both accepted) is skipped. Permanent `CREATE TABLE` /
        // `CREATE UNLOGGED TABLE` / `CREATE TYPE` are visible everywhere, so
        // they don't pin the SELECT to the shared connection.
        "CREATE" => match second.as_deref() {
            Some("TEMP") | Some("TEMPORARY") => third.as_deref() == Some("TABLE"),
            Some("GLOBAL") | Some("LOCAL") => {
                matches!(third.as_deref(), Some("TEMP") | Some("TEMPORARY"))
                    && fourth.as_deref() == Some("TABLE")
            }
            _ => false,
        },
        _ => false,
    }
}

/// Check if a result-set-bearing statement's syntax actually accepts a
/// trailing `LIMIT`/`OFFSET` clause — narrower than `returns_result_set`.
/// Data-modifying CTEs also skip SQL pagination: fetching another page
/// would repeat their writes even when the outer SELECT accepts LIMIT.
fn supports_trailing_limit_clause(query: &str) -> bool {
    let upper = strip_leading_sql_comments(query).to_uppercase();
    upper.starts_with("SELECT")
        || (upper.starts_with("WITH") && crate::utils::pagination::can_page_cte(query))
        || upper.starts_with("VALUES")
        || upper.starts_with("TABLE")
        || upper.starts_with("EXPLAIN")
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod query_tests;
