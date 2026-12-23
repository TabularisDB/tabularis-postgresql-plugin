//! Server session inspection, cancellation, termination, and blocking-chain
//! wait reporting for PostgreSQL (`list_server_sessions`,
//! `cancel_server_session`, `terminate_server_session`, and
//! `list_server_session_waits`).

use std::collections::{BTreeSet, HashSet};

use serde_json::{json, Value};
use tokio_postgres::types::Type;

use crate::client;
use crate::models::{
    inner_params, BlockingWaitsStatus, ConnectionParams, ServerSession, ServerSessionWait,
    ServerSessionWaitsResult,
};
use crate::rpc::{error_response, ok_response};

/// Active session listing for PostgreSQL 10+ (includes `backend_type` and wait events).
pub(crate) const PG_SESSIONS_SQL: &str = r#"
SELECT
    pid::text AS id,
    COALESCE(usename::text, '') AS user_name,
    CASE
        WHEN client_addr IS NOT NULL AND client_port IS NOT NULL
            THEN host(client_addr) || ':' || client_port::text
        WHEN client_addr IS NOT NULL
            THEN host(client_addr)
        WHEN client_hostname IS NOT NULL
            THEN client_hostname
        ELSE NULL
    END AS host,
    datname::text AS database_name,
    NULLIF(backend_type::text, '') AS command,
    state::text AS state,
    wait_event_type::text AS wait_event_type,
    wait_event::text AS wait_event,
    CASE
        WHEN state = 'active' AND query_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - query_start)) * 1000))::bigint
        WHEN state LIKE 'idle in transaction%' AND xact_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - xact_start)) * 1000))::bigint
        WHEN state_change IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - state_change)) * 1000))::bigint
        ELSE NULL
    END AS duration_ms,
    query::text AS query
FROM pg_stat_activity
WHERE pid <> pg_backend_pid()
  AND (
    backend_type = 'client backend'
    -- A background backend that blocks a lock waiter (#262), such as an
    -- autovacuum worker, so the blocking chain ends at a listed session.
    OR pid IN (
        SELECT unnest(pg_blocking_pids(w.pid))
        FROM pg_stat_activity AS w
        WHERE w.wait_event_type = 'Lock'
    )
  )
ORDER BY duration_ms DESC NULLS LAST, pid ASC
"#;

/// Session listing for PostgreSQL 9.6, which has the wait-event columns but
/// no `backend_type` (#263). `command` is what PostgreSQL 10+ would report:
/// `pg_stat_activity` here holds client backends and autovacuum workers, which
/// only their query text tells apart (#262), so the Command column means the
/// same thing on every version.
pub(crate) const PG_96_SESSIONS_SQL: &str = r#"
SELECT
    pid::text AS id,
    COALESCE(usename::text, '') AS user_name,
    CASE
        WHEN client_addr IS NOT NULL AND client_port IS NOT NULL
            THEN host(client_addr) || ':' || client_port::text
        WHEN client_addr IS NOT NULL
            THEN host(client_addr)
        WHEN client_hostname IS NOT NULL
            THEN client_hostname
        ELSE NULL
    END AS host,
    datname::text AS database_name,
    CASE WHEN query LIKE 'autovacuum:%' THEN 'autovacuum worker' ELSE 'client backend' END::text
        AS command,
    state::text AS state,
    wait_event_type::text AS wait_event_type,
    wait_event::text AS wait_event,
    CASE
        WHEN state = 'active' AND query_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - query_start)) * 1000))::bigint
        WHEN state LIKE 'idle in transaction%' AND xact_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - xact_start)) * 1000))::bigint
        WHEN state_change IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - state_change)) * 1000))::bigint
        ELSE NULL
    END AS duration_ms,
    query::text AS query
FROM pg_stat_activity
WHERE pid <> pg_backend_pid()
ORDER BY duration_ms DESC NULLS LAST, pid ASC
"#;

/// Session listing for PostgreSQL 9.5, which has neither the wait-event
/// columns nor `backend_type`, only a `waiting` flag that is true while the
/// backend waits for a lock. A waiting backend reports `Lock` as its wait
/// event type, so its state still reads `active (Lock)`. `command` as in
/// [`PG_96_SESSIONS_SQL`].
pub(crate) const PG_95_SESSIONS_SQL: &str = r#"
SELECT
    pid::text AS id,
    COALESCE(usename::text, '') AS user_name,
    CASE
        WHEN client_addr IS NOT NULL AND client_port IS NOT NULL
            THEN host(client_addr) || ':' || client_port::text
        WHEN client_addr IS NOT NULL
            THEN host(client_addr)
        WHEN client_hostname IS NOT NULL
            THEN client_hostname
        ELSE NULL
    END AS host,
    datname::text AS database_name,
    CASE WHEN query LIKE 'autovacuum:%' THEN 'autovacuum worker' ELSE 'client backend' END::text
        AS command,
    state::text AS state,
    CASE WHEN waiting THEN 'Lock' END::text AS wait_event_type,
    NULL::text AS wait_event,
    CASE
        WHEN state = 'active' AND query_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - query_start)) * 1000))::bigint
        WHEN state LIKE 'idle in transaction%' AND xact_start IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - xact_start)) * 1000))::bigint
        WHEN state_change IS NOT NULL
            THEN GREATEST(0, FLOOR(EXTRACT(EPOCH FROM (clock_timestamp() - state_change)) * 1000))::bigint
        ELSE NULL
    END AS duration_ms,
    query::text AS query
FROM pg_stat_activity
WHERE pid <> pg_backend_pid()
ORDER BY duration_ms DESC NULLS LAST, pid ASC
"#;

/// The session queries to try, newest first. A server that lacks a column
/// the newer query needs fails it with `42703`, and the next one runs.
pub(crate) const SESSIONS_SQL_BY_VERSION: [&str; 3] =
    [PG_SESSIONS_SQL, PG_96_SESSIONS_SQL, PG_95_SESSIONS_SQL];

/// Lock-wait edges via `pg_blocking_pids(pid)` (PostgreSQL 9.6+).
/// Filters to `wait_event_type = 'Lock'` first so `pg_blocking_pids` does not
/// take lock-manager partition locks for every idle backend on busy servers.
pub(crate) const PG_BLOCKING_WAITS_SQL: &str = r#"
SELECT
    a.pid::text AS waiting_session_id,
    blocker_pid::text AS blocking_session_id
FROM pg_stat_activity AS a
CROSS JOIN LATERAL unnest(pg_blocking_pids(a.pid)) AS blocker_pid
WHERE a.pid <> pg_backend_pid()
  AND a.wait_event_type = 'Lock'
  AND blocker_pid <> pg_backend_pid()
ORDER BY a.pid ASC, blocker_pid ASC
"#;

/// Validate a PostgreSQL backend PID string strictly (positive ASCII integer fitting in `i32`).
pub(crate) fn parse_pg_pid(session_id: &str) -> Result<i32, String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid PostgreSQL session ID: '{session_id}'"));
    }
    let pid = trimmed
        .parse::<i32>()
        .map_err(|_| format!("Invalid PostgreSQL session ID: '{session_id}'"))?;
    if pid <= 0 {
        return Err(format!("Invalid PostgreSQL session ID: '{session_id}'"));
    }
    Ok(pid)
}

pub(crate) fn non_empty_opt(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Normalize `pg_stat_activity.query`, dropping empty strings and PostgreSQL's
/// `"<insufficient privilege>"` placeholder returned for other users' sessions
/// when the caller is not a superuser or member of `pg_read_all_stats`.
pub(crate) fn normalize_pg_query(value: Option<String>) -> Option<String> {
    non_empty_opt(value).filter(|q| q != "<insufficient privilege>")
}

/// Format session state with optional wait event context (e.g. `active (Lock:transactionid)`).
pub(crate) fn format_session_state(
    state: Option<String>,
    wait_event_type: Option<String>,
    wait_event: Option<String>,
) -> Option<String> {
    let state = non_empty_opt(state);
    let wait_type = non_empty_opt(wait_event_type);
    let wait_name = non_empty_opt(wait_event);

    let wait_detail = match (wait_type, wait_name) {
        (Some(wt), Some(wn)) => Some(format!("{wt}:{wn}")),
        (Some(wt), None) => Some(wt),
        (None, Some(wn)) => Some(wn),
        (None, None) => None,
    };

    match (state, wait_detail) {
        (Some(st), Some(wd)) => Some(format!("{st} ({wd})")),
        (Some(st), None) => Some(st),
        (None, Some(wd)) => Some(wd),
        (None, None) => None,
    }
}

/// Normalize reported wait pairs: validate positive PIDs, drop self-edges,
/// deduplicate, and sort deterministically by `(waiting_pid, blocking_pid)`.
/// Also counts entries where `pg_blocking_pids` reported PID `0` (a prepared
/// transaction with no active backend session) so callers can attach a hint.
pub(crate) fn finalize_waits(pairs: Vec<(String, String)>) -> (Vec<ServerSessionWait>, usize) {
    let mut unique: BTreeSet<(i32, i32)> = BTreeSet::new();
    let mut prepared_waiters: BTreeSet<i32> = BTreeSet::new();
    for (waiting_raw, blocking_raw) in pairs {
        let Ok(waiting) = parse_pg_pid(&waiting_raw) else {
            continue;
        };
        if blocking_raw.trim() == "0" {
            prepared_waiters.insert(waiting);
            continue;
        }
        let Ok(blocking) = parse_pg_pid(&blocking_raw) else {
            continue;
        };
        if waiting == blocking {
            continue;
        }
        unique.insert((waiting, blocking));
    }
    let waits = unique
        .into_iter()
        .map(|(waiting, blocking)| ServerSessionWait {
            waiting_session_id: waiting.to_string(),
            blocking_session_id: blocking.to_string(),
        })
        .collect();
    (waits, prepared_waiters.len())
}

pub(crate) fn waits_result_from_pairs(pairs: Vec<(String, String)>) -> ServerSessionWaitsResult {
    let (waits, prepared_count) = finalize_waits(pairs);
    let mut result = ServerSessionWaitsResult::available(waits);
    if prepared_count > 0 {
        result.message = Some(if prepared_count == 1 {
            "1 session is blocked by a prepared transaction (no active backend session)."
                .to_string()
        } else {
            format!(
                "{prepared_count} sessions are blocked by prepared transactions (no active backend session)."
            )
        });
    }
    result
}

/// Classify a PostgreSQL server SQLSTATE from the wait query into a structured
/// `BlockingWaitsStatus`. Only called for real server errors (`sql_state: Some`);
/// transport/pool/connect failures (`sql_state: None`) are surfaced as JSON-RPC
/// errors instead.
pub(crate) fn classify_pg_wait_error(sql_state: &str, message: &str) -> BlockingWaitsStatus {
    if sql_state == "42501" {
        return BlockingWaitsStatus::InsufficientPrivileges;
    }
    if matches!(sql_state, "42883" | "42P01" | "42703") {
        return BlockingWaitsStatus::Unavailable;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("permission denied")
        || lower.contains("must be superuser")
        || lower.contains("insufficient privilege")
    {
        BlockingWaitsStatus::InsufficientPrivileges
    } else {
        BlockingWaitsStatus::Unavailable
    }
}

fn parse_conn_params(params: &Value) -> Result<ConnectionParams, String> {
    let raw = inner_params(params);
    if !raw.is_object() {
        return Err("Invalid connection params: expected JSON object".to_string());
    }
    Ok(ConnectionParams::from_value(raw))
}

/// Map raw PostgreSQL `pg_stat_activity` columns into a `ServerSession`.
///
/// For plain `idle` sessions, `command` is normalized to `"idle"` and `query`
/// is cleared to `None` so the host's "Active only" filter does not treat idle
/// connections as active or display their previous statement as current.
/// `idle in transaction` sessions keep their last statement so blockers stay
/// inspectable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_server_session(
    id: String,
    user: String,
    host: Option<String>,
    database: Option<String>,
    command_raw: Option<String>,
    state_raw: Option<String>,
    wait_event_type: Option<String>,
    wait_event: Option<String>,
    duration_ms: Option<u64>,
    query_raw: Option<String>,
    own_pids: &HashSet<i32>,
) -> ServerSession {
    let is_idle = state_raw
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("idle"));

    let (command, query) = if is_idle {
        (Some("idle".to_string()), None)
    } else {
        (non_empty_opt(command_raw), normalize_pg_query(query_raw))
    };

    let is_current = parse_pg_pid(&id).is_ok_and(|pid| own_pids.contains(&pid));

    ServerSession {
        id,
        user,
        host: non_empty_opt(host),
        database: non_empty_opt(database),
        command,
        duration_ms,
        state: format_session_state(state_raw, wait_event_type, wait_event),
        query,
        is_current,
    }
}

fn map_session_rows(rows: Vec<tokio_postgres::Row>, own_pids: &HashSet<i32>) -> Vec<ServerSession> {
    rows.into_iter()
        .map(|row| {
            let id: String = row.try_get(0).unwrap_or_default();
            let user: String = row.try_get(1).unwrap_or_default();
            let host: Option<String> = row.try_get(2).ok().flatten();
            let database: Option<String> = row.try_get(3).ok().flatten();
            let command_raw: Option<String> = row.try_get(4).ok().flatten();
            let state_raw: Option<String> = row.try_get(5).ok().flatten();
            let wait_event_type: Option<String> = row.try_get(6).ok().flatten();
            let wait_event: Option<String> = row.try_get(7).ok().flatten();
            let duration_ms: Option<u64> = row
                .try_get::<_, Option<i64>>(8)
                .ok()
                .flatten()
                .and_then(|v| u64::try_from(v).ok());
            let query_raw: Option<String> = row.try_get(9).ok().flatten();

            build_server_session(
                id,
                user,
                host,
                database,
                command_raw,
                state_raw,
                wait_event_type,
                wait_event,
                duration_ms,
                query_raw,
                own_pids,
            )
        })
        .collect()
}

pub async fn list_server_sessions(id: Value, params: &Value) -> Value {
    let conn_params = match parse_conn_params(params) {
        Ok(p) => p,
        Err(e) => return error_response(id, -32602, &e),
    };

    // Newest query first; a missing column (`42703`) means an older server,
    // so fall back to the next. Any other error is the answer.
    let mut rows = None;
    for (n, sql) in SESSIONS_SQL_BY_VERSION.iter().enumerate() {
        match client::oneshot_query_rows_with_sqlstate(&conn_params, sql, &[]).await {
            Ok(found) => {
                rows = Some(found);
                break;
            }
            Err((Some(ref state), _))
                if state == "42703" && n + 1 < SESSIONS_SQL_BY_VERSION.len() => {}
            Err((_, msg)) => return error_response(id, -32000, &msg),
        }
    }
    let Some(rows) = rows else {
        return error_response(id, -32000, "No session query matched this server");
    };

    let own_pids = client::own_backend_pids(&conn_params);
    let sessions = map_session_rows(rows, &own_pids);
    match serde_json::to_value(sessions) {
        Ok(v) => ok_response(id, v),
        Err(e) => error_response(id, -32000, &format!("Failed to serialize sessions: {e}")),
    }
}

pub async fn list_server_session_waits(id: Value, params: &Value) -> Value {
    let conn_params = match parse_conn_params(params) {
        Ok(p) => p,
        Err(e) => return error_response(id, -32602, &e),
    };

    let result =
        match client::oneshot_query_rows_with_sqlstate(&conn_params, PG_BLOCKING_WAITS_SQL, &[])
            .await
        {
            Ok(rows) => {
                let pairs = rows
                    .into_iter()
                    .filter_map(|row| {
                        let waiting: String = row.try_get(0).ok()?;
                        let blocking: String = row.try_get(1).ok()?;
                        Some((waiting, blocking))
                    })
                    .collect();
                waits_result_from_pairs(pairs)
            }
            Err((None, msg)) => return error_response(id, -32000, &msg),
            Err((Some(sql_state), msg)) => match classify_pg_wait_error(&sql_state, &msg) {
                BlockingWaitsStatus::InsufficientPrivileges => {
                    ServerSessionWaitsResult::insufficient_privileges(Some(msg))
                }
                _ => ServerSessionWaitsResult::unavailable(Some(msg)),
            },
        };

    match serde_json::to_value(result) {
        Ok(v) => ok_response(id, v),
        Err(e) => error_response(
            id,
            -32000,
            &format!("Failed to serialize session waits: {e}"),
        ),
    }
}

async fn signal_backend(id: Value, params: &Value, pg_fn: &str, action_verb: &str) -> Value {
    let conn_params = match parse_conn_params(params) {
        Ok(p) => p,
        Err(e) => return error_response(id, -32602, &e),
    };
    let Some(session_id) = params.get("session_id").and_then(Value::as_str) else {
        return error_response(id, -32602, "Missing required string parameter 'session_id'");
    };
    let pid = match parse_pg_pid(session_id) {
        Ok(pid) => pid,
        Err(e) => return error_response(id, -32602, &e),
    };

    let sql = format!("SELECT {pg_fn}($1)");
    let rows =
        match client::oneshot_query_rows_with_sqlstate(&conn_params, &sql, &[(&pid, Type::INT4)])
            .await
        {
            Ok(rows) => rows,
            Err((_, msg)) => return error_response(id, -32000, &msg),
        };

    match rows.first().map(|r| r.try_get::<_, bool>(0)) {
        Some(Ok(true)) => ok_response(id, json!(null)),
        Some(Ok(false)) => error_response(
            id,
            -32000,
            &format!(
                "Failed to {action_verb} session {pid}: session may have ended or requires higher privileges"
            ),
        ),
        Some(Err(e)) => error_response(
            id,
            -32000,
            &format!("Failed to decode {pg_fn}({pid}) result: {e}"),
        ),
        None => error_response(
            id,
            -32000,
            &format!("Unexpected empty result from {pg_fn}({pid})"),
        ),
    }
}

pub async fn cancel_server_session(id: Value, params: &Value) -> Value {
    signal_backend(id, params, "pg_cancel_backend", "cancel").await
}

pub async fn terminate_server_session(id: Value, params: &Value) -> Value {
    signal_backend(id, params, "pg_terminate_backend", "terminate").await
}

#[cfg(test)]
#[path = "sessions_tests.rs"]
mod tests;
