//! PostgreSQL connection pool management via deadpool-postgres.
//!
//! Provides pool construction with optional TLS (via rustls), a process-wide
//! cache keyed by connection identity, and query helpers for common patterns
//! (single-column string queries, parameterized queries).
//!
//! # Unnamed statements / pooler safety
//!
//! Every query helper here uses the **unnamed-statement protocol** (tokio-postgres's
//! inherent `query_typed`/`execute_typed`/`query_typed_one`, which send `Parse("")` +
//! `Bind` + `Describe` + `Execute` in a *single* flushed message followed by one
//! `Sync`). This is pooler-safe under transaction-mode connection poolers like
//! PgBouncer (`pool_mode = transaction`) — the original named `query`/`query_one`/
//! `execute` path mints a named statement `s{N}` and splits it across *two* Syncs
//! (Parse+Describe, then later Bind+Execute), so a transaction-mode pooler can
//! reassign the server connection between them and the Bind lands on a backend where
//! the statement was never created: `ERROR: prepared statement "s42" does not exist`
//! (tabularis#1097). The unnamed statement has no name to go missing and lives only
//! for the single extended-query sequence, so no reassignment can orphan it. The
//! tradeoff is a Parse per call (no client-side prepared-statement reuse), which is
//! the correct tradeoff for a connection browser that almost never re-runs the same
//! statement twice within a pooled session — and matches psql/psql-derived clients,
//! which use the unnamed statement by default for exactly this reason.
//!
//! # Pool caching
//!
//! Every RPC call originally built a brand-new `Pool` (connect, run one
//! query, discard) — noted as a Sprint 1 TODO ("Pool caching by connection
//! key will be added in Sprint 2") that was never followed up. Besides being
//! wasteful, a fresh TCP connect on every single call has no retry margin: a
//! transient connection hiccup on one call (e.g. a setup step in a test) is
//! silently swallowed by the caller and never retried, unlike a persistent
//! pool where a single connection failure doesn't affect already-established
//! connections. Caching by `host:port:database:user:startup_script` plus
//! every TLS param and the password (matches the builtin's
//! `build_connection_key` pattern in `src-tauri/src/pool_manager.rs`, minus
//! the per-connection_id refinement that plugin doesn't need yet) closes that
//! gap.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use deadpool_postgres::{Config, ManagerConfig, Pool, RecyclingMethod, Runtime, SslMode};
use sha2::{Digest, Sha256};
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{NoTls, Row};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::models::ConnectionParams;

static POOLS: LazyLock<Mutex<HashMap<String, Pool>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// `server_version_num` per pool key, read once so a query that depends on the
/// server version costs no extra round trip after the first (#248).
static SERVER_VERSIONS: LazyLock<Mutex<HashMap<String, i32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Backend PIDs (`pg_backend_pid()`) created by each cached pool, used by
/// `list_server_sessions` to mark Tabularis's own sessions (`is_current: true`).
/// Not populated for transaction-mode poolers where the backend PID is not stable.
static POOL_BACKEND_PIDS: LazyLock<Mutex<HashMap<String, HashSet<i32>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn forget_pool_backend_pids(key: &str) {
    if let Ok(mut pids) = POOL_BACKEND_PIDS.lock() {
        pids.remove(key);
    }
}

/// Return the known backend PIDs belonging to this plugin's cached pool for
/// `params`. Returns an empty set behind a transaction-mode pooler because
/// backend PIDs are reassigned across transactions.
pub(crate) fn own_backend_pids(params: &ConnectionParams) -> HashSet<i32> {
    if params.is_transaction_pooler() {
        return HashSet::new();
    }
    let key = connection_key(params);
    POOL_BACKEND_PIDS
        .lock()
        .ok()
        .and_then(|map| map.get(&key).cloned())
        .unwrap_or_default()
}

/// Format a `tokio_postgres::Error` the way the built-in driver does: for a
/// server-side `DbError` (syntax errors, constraint violations, etc.) surface
/// the real severity/message instead of the generic `Kind::Db` "db error"
/// string that `tokio_postgres::Error`'s own `Display` impl produces.
///
/// Only the `severity: message` line is kept — not the full `Error { kind: Db,
/// cause: Some(DbError { .. }) }` `Debug` dump, which Tabularis showed verbatim
/// in its password prompt (#132). The first line is enough for a user to see
/// what went wrong; the dump is noise for humans and a parity suite never
/// compares error strings byte-for-byte (`parity.rs`: "error messages may
/// differ between drivers").
pub(crate) fn format_pg_error(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        format!("{}: {}", db.severity(), db.message())
    } else {
        e.to_string()
    }
}

/// Format a `tokio_postgres::Error` from a query path, rewriting
/// prepared-statement errors (SQLSTATE 26000 / 42P05) with actionable
/// pooler guidance. The rewrite is unconditional on these SQLSTATEs;
/// `is_transaction_pooler` only selects the phrasing (definitive when the
/// host declared a transaction pooler, conditional when it didn't).
///
/// Under PgBouncer `pool_mode = transaction`, tokio-postgres's internal
/// `typeinfo_statement` (fired during `Row` deserialization for non-builtin
/// column types — custom enums, composites, extension types) splits across
/// two Syncs and can be orphaned by pooler reassignment, producing
/// `ERROR: prepared statement "typeinfo_statement" does not exist`. The fix
/// is pooler-side: `max_prepared_statements > 0` in pgbouncer.ini makes
/// PgBouncer track prepared statements across reassignments. This rewrites
/// the cryptic error into that guidance so the user knows what to configure
/// (#157, tabularis#1097).
///
/// When `is_transaction_pooler` is already true, the guidance is definitive.
/// When it's false/unknown (the host did not send `pooler_mode`), the same
/// SQLSTATEs still suggest a transaction pooler the host didn't declare — so
/// guidance is phrased conditionally ("if this connection goes through a
/// transaction-mode pooler…") rather than suppressed. Suppressing it would
/// hide the only actionable hint from users on older hosts that can't send
/// `pooler_mode` yet (#160, #163).
/// The lead sentence of the pooler guidance [`format_query_error`] prepends
/// to a 26000/42P05 message. Extracted as a pure function so the conditional
/// phrasing — definitive when the host declared a transaction pooler,
/// conditional ("If this connection goes through…") when it didn't (#160,
/// #163) — is unit-testable without a live `tokio_postgres::Error` (whose
/// `DbError`/SQLSTATE can't be constructed without a real server response).
pub(crate) fn pooler_error_lead(is_transaction_pooler: bool) -> &'static str {
    if is_transaction_pooler {
        "This error occurs under transaction-mode poolers (e.g. PgBouncer) \
         when a named prepared statement is lost to connection reassignment."
    } else {
        "If this connection goes through a transaction-mode pooler \
         (e.g. PgBouncer or Supabase/Supavisor), this error occurs when a \
         named prepared statement is lost to connection reassignment."
    }
}

pub(crate) fn format_query_error(e: &tokio_postgres::Error, is_transaction_pooler: bool) -> String {
    if let Some(code) = e.code() {
        if *code == tokio_postgres::error::SqlState::INVALID_SQL_STATEMENT_NAME
            || *code == tokio_postgres::error::SqlState::DUPLICATE_PSTATEMENT
        {
            let lead = pooler_error_lead(is_transaction_pooler);
            return format!(
                "{msg}\n\n\
                 {lead} For queries returning custom types (enums, composites, extension \
                 types), set `max_prepared_statements > 0` in pgbouncer.ini (or the \
                 equivalent prepared-statement setting on your pooler) — this enables \
                 server-side prepared statement caching so named statements survive \
                 reassignment. In Tabularis, also mark the connection's Pooler Mode as \
                 \"Transaction\" so the plugin uses its transaction-pooler-safe query \
                 path. See: https://www.pgbouncer.org/config.html#max_prepared_statements",
                msg = format_pg_error(e),
            );
        }
    }
    format_pg_error(e)
}

/// Format a `pool.get()` failure. The pool's own connection-establishment
/// handshake (bad database name, bad password, ...) surfaces as a
/// `tokio_postgres::Error` wrapped in `PoolError::Backend` — the exact same
/// `Kind::Db`/"db error" pitfall `format_pg_error` exists to avoid, just one
/// layer deeper. `PostCreateHook` wraps the same shape via `HookError`.
pub(crate) fn format_pool_error(e: &deadpool_postgres::PoolError) -> String {
    use deadpool_postgres::HookError;
    match e {
        deadpool_postgres::PoolError::Backend(pg_err) => format_pg_error(pg_err),
        deadpool_postgres::PoolError::PostCreateHook(HookError::Backend(pg_err)) => {
            format_pg_error(pg_err)
        }
        other => other.to_string(),
    }
}

/// Build a connection pool from the given params and verify connectivity
/// by acquiring one client and running `SELECT 1`.
///
/// Uses the unnamed-statement protocol (`query_typed_one`) rather than the
/// named `query_one` so the `SELECT 1` is pooler-safe under transaction-mode
/// poolers (PgBouncer) — see the module-level note on unnamed statements
/// (tabularis#1097).
pub async fn test_connection(params: &ConnectionParams) -> Result<(), String> {
    let client = get_pool_client(params).await?;
    client
        .query_typed_one("SELECT 1", &[])
        .await
        .map_err(|e| format_pg_error(&e))?;
    Ok(())
}

/// The server's `server_version_num` (e.g. `90525`, `160004`), for catalog
/// queries that differ between server versions (#248). Read on a pooled
/// connection the first time and cached per pool key after that.
pub(crate) async fn server_version_num(params: &ConnectionParams) -> Result<i32, String> {
    if let Some(version) = cached_server_version(&connection_key(params)) {
        return Ok(version);
    }
    let client = get_pool_client(params).await?;
    server_version_num_on(params, &client).await
}

/// Same as [`server_version_num`], but reads on `client`, a connection the
/// caller already holds. Taking a second one from the pool could wait forever
/// on a pool of one, and the one-shot paths hold a client from no pool at all.
pub(crate) async fn server_version_num_on(
    params: &ConnectionParams,
    client: &tokio_postgres::Client,
) -> Result<i32, String> {
    let key = connection_key(params);
    if let Some(version) = cached_server_version(&key) {
        return Ok(version);
    }
    let version: i32 = client
        .query_typed_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .map_err(|e| format_pg_error(&e))?
        .try_get(0)
        .map_err(|e| format_pg_error(&e))?;
    if let Ok(mut versions) = SERVER_VERSIONS.lock() {
        versions.insert(key, version);
    }
    Ok(version)
}

fn cached_server_version(key: &str) -> Option<i32> {
    SERVER_VERSIONS.lock().ok()?.get(key).copied()
}

/// Drop `key`'s cached version along with its pool, so a rebuilt pool reads
/// the version again (a server restarted on an upgrade, say).
fn forget_server_version(key: &str) {
    if let Ok(mut versions) = SERVER_VERSIONS.lock() {
        versions.remove(key);
    }
}

/// Run a query and extract a single text column from each row.
/// Used for schema discovery methods that return `Vec<String>`.
///
/// Uses the unnamed-statement protocol (`query_typed`) rather than the named
/// `query` so the statement is pooler-safe under transaction-mode poolers
/// (PgBouncer) — see the module-level note (tabularis#1097). Parameters are
/// bound as `TEXT` (every caller passes string params to these catalog
/// queries); the server implicitly casts `TEXT` params to the actual column
/// type at bind time, the same outcome the named path produces.
pub async fn query_strings(
    params: &ConnectionParams,
    query: &str,
    query_params: &[&(dyn ToSql + Sync)],
    column: &str,
) -> Result<Vec<String>, String> {
    let client = get_pool_client(params).await?;
    let typed_params = with_text_types(query_params);
    let rows = client
        .query_typed(query, &typed_params)
        .await
        .map_err(|e| format_pg_error(&e))?;

    let results = rows
        .iter()
        .map(|r| r.try_get::<_, String>(column).unwrap_or_default())
        .collect();
    Ok(results)
}

/// Run a query and return the raw rows for caller-side mapping.
///
/// Uses the unnamed-statement protocol (`query_typed`) rather than the named
/// `query` so the statement is pooler-safe under transaction-mode poolers
/// (PgBouncer) — see the module-level note (tabularis#1097). Same `TEXT`
/// param binding rationale as `query_strings`.
pub async fn query_rows(
    params: &ConnectionParams,
    query: &str,
    query_params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, String> {
    let client = get_pool_client(params).await?;
    let typed_params = with_text_types(query_params);
    client
        .query_typed(query, &typed_params)
        .await
        .map_err(|e| format_pg_error(&e))
}

/// Run a query on a dedicated one-shot connection with explicit wire types and
/// preserve the PostgreSQL SQLSTATE alongside the formatted error message.
/// Used by server-session RPCs so a saturated connection pool cannot block
/// inspecting or terminating wedged sessions.
pub(crate) async fn oneshot_query_rows_with_sqlstate(
    params: &ConnectionParams,
    query: &str,
    typed_params: &[(&(dyn ToSql + Sync), Type)],
) -> Result<Vec<Row>, (Option<String>, String)> {
    let client = oneshot_pool_client(params).await.map_err(|e| (None, e))?;
    client.query_typed(query, typed_params).await.map_err(|e| {
        let sql_state = e.as_db_error().map(|db| db.code().code().to_string());
        (sql_state, format_pg_error(&e))
    })
}

/// Execute a statement with explicit per-placeholder wire types. Required
/// for `CAST($N AS X)`-style placeholders where letting the server infer the
/// type from query context would reject the bind before PostgreSQL's own
/// parser sees the value. Returns affected rows.
///
/// Uses tokio-postgres's inherent `Client::execute_typed` (the unnamed
/// `parse("")` single-Sync protocol) rather than the named `prepare_typed` +
/// `execute(&stmt)` pair, so the statement is pooler-safe under
/// transaction-mode poolers (PgBouncer) — see the module-level note
/// (tabularis#1097). The two are otherwise equivalent: both pin the wire
/// types via an explicit parameter-OID list in the Parse message.
pub async fn execute_typed(
    params: &ConnectionParams,
    query: &str,
    typed_params: &[(&(dyn ToSql + Sync), Type)],
) -> Result<u64, String> {
    let client = get_pool_client(params).await?;
    client
        .execute_typed(query, typed_params)
        .await
        .map_err(|e| format_pg_error(&e))
}

/// Run a SELECT with explicit per-placeholder wire types (same rationale as
/// `execute_typed`) and return the resulting rows.
///
/// Uses tokio-postgres's inherent `Client::query_typed` (the unnamed
/// `parse("")` single-Sync protocol) rather than the named `prepare_typed` +
/// `query(&stmt)` pair, so the statement is pooler-safe under
/// transaction-mode poolers (PgBouncer) — see the module-level note
/// (tabularis#1097).
pub async fn query_typed(
    params: &ConnectionParams,
    query: &str,
    typed_params: &[(&(dyn ToSql + Sync), Type)],
) -> Result<Vec<Row>, String> {
    let client = get_pool_client(params).await?;
    client
        .query_typed(query, typed_params)
        .await
        .map_err(|e| format_pg_error(&e))
}

/// Per-column type info returned by [`get_column_types_map`]: the resolved
/// type name (same value the old `HashMap<String, String>` carried) plus the
/// `character_maximum_length` for fixed-length character/bit types, needed
/// to construct the correct `bit(n)` CAST in binding (#222).
#[derive(Clone, Debug, Default)]
pub struct ColumnTypeInfo {
    pub type_name: String,
    pub char_max_len: Option<i64>,
    /// Schema-qualified, quoted type name without a typmod (e.g.
    /// `pg_catalog._int4`, `public.point2d`), from `format('%I.%I')` so it is
    /// safe to splice into `CAST($N AS …)`. Binding's last resort for a type
    /// with no text→type assignment cast (#225).
    pub qualified_type: Option<String>,
}

/// Fetch data types for every column in a table as a name -> type map.
/// Used by insert to resolve type-aware binding for all columns in one query.
/// Also fetches `character_maximum_length` (needed for `bit(n)` CAST in
/// binding -- #222); the length is `None` for columns without a fixed
/// character length.
pub async fn get_column_types_map(
    params: &ConnectionParams,
    table: &str,
    schema: &str,
) -> Result<std::collections::HashMap<String, ColumnTypeInfo>, String> {
    let query = r#"
        SELECT
            column_name,
            CASE
                WHEN data_type = 'USER-DEFINED' THEN udt_name
                WHEN data_type = 'ARRAY' THEN udt_name
                ELSE data_type
            END AS resolved_type,
            character_maximum_length,
            format('%I.%I', udt_schema, udt_name) AS qualified_type
        FROM information_schema.columns
        WHERE table_schema = $1 AND table_name = $2
    "#;
    let rows = query_rows(params, query, &[&schema, &table]).await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let name: String = r.try_get("column_name").ok()?;
            let ty: String = r.try_get("resolved_type").ok()?;
            let char_max_len: Option<i64> = r
                .try_get::<_, Option<i32>>("character_maximum_length")
                .ok()
                .flatten()
                .map(|v| v as i64);
            let qualified_type: Option<String> = r.try_get("qualified_type").ok();
            Some((
                name,
                ColumnTypeInfo {
                    type_name: ty,
                    char_max_len,
                    qualified_type,
                },
            ))
        })
        .collect())
}

/// Fetch the schema-qualified, quoted enum type name for every enum column
/// in a table (e.g. `current_mood -> "test_schema"."mood"`). Columns not
/// backed by an enum type are absent from the map.
pub async fn get_enum_column_types(
    params: &ConnectionParams,
    schema: &str,
    table: &str,
) -> Result<std::collections::HashMap<String, String>, String> {
    let query = "SELECT a.attname::text AS column_name, \
        tn.nspname::text AS type_schema, t.typname::text AS type_name \
        FROM pg_attribute a \
        JOIN pg_class c ON c.oid = a.attrelid \
        JOIN pg_namespace n ON n.oid = c.relnamespace \
        JOIN pg_type t ON t.oid = a.atttypid \
        JOIN pg_namespace tn ON tn.oid = t.typnamespace \
        WHERE n.nspname = $1 AND c.relname = $2 \
        AND a.attnum > 0 AND NOT a.attisdropped AND t.typtype = 'e'";

    let rows = query_rows(params, query, &[&schema, &table]).await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let col: String = r.try_get("column_name").ok()?;
            let type_schema: String = r.try_get("type_schema").ok()?;
            let type_name: String = r.try_get("type_name").ok()?;
            Some((col, quote_qualified_type(&type_schema, &type_name)))
        })
        .collect())
}

/// Resolves the real OID of the `hstore` type for a specific column,
/// confirming in the same query that the column actually is hstore. hstore
/// is an extension type (not a well-known Postgres OID), so its OID varies
/// per installation and — unlike `information_schema.columns.data_type`,
/// which reports it only as the generic "USER-DEFINED" — the concrete type
/// name has to come from the catalog directly. `None` means either the
/// extension isn't installed or the column isn't hstore. Ported from
/// `tabularis#427`'s `get_hstore_oid_for_column`.
pub async fn get_hstore_oid_for_column(
    params: &ConnectionParams,
    schema: &str,
    table: &str,
    col_name: &str,
) -> Result<Option<u32>, String> {
    let query = "SELECT a.atttypid::oid \
        FROM pg_attribute a \
        JOIN pg_class c ON c.oid = a.attrelid \
        JOIN pg_namespace n ON n.oid = c.relnamespace \
        JOIN pg_type t ON t.oid = a.atttypid \
        WHERE n.nspname = $1 AND c.relname = $2 AND a.attname = $3 AND t.typname = 'hstore' \
        LIMIT 1";

    let rows = query_rows(params, query, &[&schema, &table, &col_name]).await?;
    Ok(rows.first().and_then(|row| row.try_get::<_, u32>(0).ok()))
}

/// Quote a schema-qualified type name (e.g. `"public"."mood"`) so it can be
/// spliced into a `CAST($N AS ...)` without becoming an injection vector.
fn quote_qualified_type(type_schema: &str, type_name: &str) -> String {
    format!(
        "\"{}\".\"{}\"",
        type_schema.replace('"', "\"\""),
        type_name.replace('"', "\"\""),
    )
}

/// Lift untyped `&[&(dyn ToSql + Sync)]` params into the `(value, Type)`
/// pairs the unnamed-statement protocol needs, binding each as `TEXT`.
///
/// Every caller of `query_rows`/`query_strings` passes string params to
/// catalog queries (schema names, table names, routine names, …). Binding
/// those as `TEXT` (OID 25) is safe: PostgreSQL implicitly casts a `TEXT`
/// param to the actual column type at bind time — `$1` against a `name`
/// column casts `text → name` — which is the same resolution the named
/// `query` path arrived at by letting the server infer the type from the
/// prepared statement's parameter description. Non-string params would need
/// their own `Type` (callers with non-text params already use `execute_typed`
/// /`query_typed` with explicit types), so this helper is string-only by
/// design; a non-text value bound as `TEXT` fails `to_sql_checked`'s
/// `accepts` check at bind time (rather than silently mis-encoding), though
/// the surfaced error is the generic `"error serializing parameter N"` —
/// `format_pg_error` falls to `e.to_string()` which doesn't walk the
/// `source()` chain where `WrongType`'s type-mismatch detail lives.
fn with_text_types<'a>(
    params: &'a [&'a (dyn ToSql + Sync)],
) -> Vec<(&'a (dyn ToSql + Sync), Type)> {
    params.iter().map(|p| (*p, Type::TEXT)).collect()
}

/// Get the cached pool for these connection params, creating and caching one
/// on first use. Public for tests that build a lazy pool without a live
/// database; production callers use `get_pool_client` instead (it adds
/// eviction-on-failure, see #132).
pub async fn build_pool_pub(params: &ConnectionParams) -> Result<Pool, String> {
    get_or_create_pool(params).await
}

/// The session statement a read-only connection runs on every new pooled
/// connection, before it is handed out: from then on a write fails in the
/// database even on a path that forgets to open a read-only transaction
/// (metadata, connection tests, `execute_query`).
///
/// A statement rather than a `-c default_transaction_read_only=on` startup
/// option, because PgBouncer (in every pool mode) rejects that option in the
/// startup packet ("unsupported startup parameter in options"), which made a
/// read-only connection to any PgBouncer impossible to open.
///
/// `None` behind a transaction pooler: a session-level `SET` would land on a
/// backend other clients share. There each protected call's own
/// `BEGIN READ ONLY` is the protection.
pub(crate) fn read_only_session_sql(params: &ConnectionParams) -> Option<&'static str> {
    (params.read_only && !params.is_transaction_pooler())
        .then_some("SET default_transaction_read_only = on")
}

/// Build the `post_create` hook that makes a new connection read-only. A
/// failure rejects the connection: a read-only pool must never hand out a
/// session that failed to become read-only.
fn read_only_hook(sql: &'static str) -> deadpool_postgres::Hook {
    deadpool_postgres::Hook::async_fn(move |client, _metrics| {
        Box::pin(async move {
            client.batch_execute(sql).await.map_err(|e| {
                deadpool_postgres::HookError::message(format!(
                    "Read-only protection could not be enabled: {}",
                    format_pg_error(&e)
                ))
            })?;
            Ok(())
        })
    })
}

/// SHA-256 hash of `bytes` as a lowercase hex string. Used for the password
/// and connection_string cache-key segments — never stores plaintext.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Identifies a connection target for pool-cache purposes.
/// Matches on the endpoint (`socket:{path}` for a Unix socket, or
/// `host:port` for TCP) plus database:user:startup_script and every TLS
/// param (ssl_mode/ssl_ca/ssl_cert/ssl_key) — otherwise two connections
/// differing only in TLS configuration, or in transport (socket vs TCP to
/// the same database), would incorrectly share a pool. Matches the builtin's
/// `build_connection_key` TLS-param keying in
/// `src-tauri/src/pool_manager.rs`, minus the per-connection_id refinement
/// that plugin doesn't need yet.
///
/// The password is folded in as a SHA-256 hex digest (never plaintext) so a
/// connection built with a wrong password can't be reused for a later request
/// carrying the correct one, and a rotated password gets its own pool instead
/// of sharing the stale one (#132). Mirrors how the builtin folds the startup
/// script via `Sha256::digest` (`pool_manager.rs`). Absent or empty password →
/// no digest segment, keeping keys stable for passwordless/trust connections.
/// The raw (untrimmed) password is hashed — matching `build_pool`'s
/// `params.password.clone()` verbatim — so two passwords differing only in
/// surrounding whitespace get distinct keys, not a silent collision.
///
/// When `connection_string` is set, `build_pool` parses host/port/db/user/
/// password from the string (ignoring the discrete host/port/db/user/password
/// fields) but **still reads** `ssl_mode`/`ssl_ca`/`ssl_cert`/`ssl_key` and
/// `startup_script` from the discrete fields unconditionally (these are used
/// outside the connection_string match block, at the TLS/startup-script
/// config that runs for every pool). The key mirrors that: the connection
/// string hash **replaces** the host/port/db/user base, but the TLS params
/// and startup_script remain in the key so two calls with the same string but
/// different TLS or startup-script settings get distinct pools (#134). Absent
/// or empty/whitespace connection_string → falls back to the full
/// discrete-field + password key.
///
/// A read-only connection (`read_only`) is keyed apart from a writable one of
/// the same target with a `read_only:` prefix (`read_only+pooler:` behind a
/// transaction pooler, whose pool is built without the session statement), and
/// its `startup_script` is not part of the key because it never runs for it.
fn connection_key(params: &ConnectionParams) -> String {
    let key = connection_key_inner(params);
    // A protected connection must never borrow a writable session, and a
    // writable one must never receive a protected session. Behind a
    // transaction pooler the pool is built without the session statement (see
    // `read_only_session_sql`), so it must not be shared with a pool of the
    // same target that has it, or the other way round, when only
    // `pooler_mode` was edited.
    if params.read_only && params.is_transaction_pooler() {
        format!("read_only+pooler:{key}")
    } else if params.read_only {
        format!("read_only:{key}")
    } else {
        key
    }
}

fn connection_key_inner(params: &ConnectionParams) -> String {
    // The TLS params and startup_script are always part of the key — build_pool
    // reads them from the discrete fields unconditionally, even when
    // connection_string is set (it only ignores the discrete host/port/db/
    // user/password). Folding them here once avoids duplicating them in both
    // branches below. The startup_script is trimmed to match build_pool's own
    // `.map(str::trim)` (now `startup_script_to_run`) — so two scripts differing only in
    // surrounding whitespace produce the same key (matching build_pool's
    // identical pool behavior), not duplicate pools.
    let tls_and_script = format!(
        "{}:{}:{}:{}:{}",
        params.startup_script_to_run().unwrap_or(""),
        params.ssl_mode.as_deref().unwrap_or(""),
        params.ssl_ca.as_deref().unwrap_or(""),
        params.ssl_cert.as_deref().unwrap_or(""),
        params.ssl_key.as_deref().unwrap_or(""),
    );

    // A Unix socket takes precedence over both the discrete host/port and the
    // connection_string — matching `build_pool_impl`'s order (the socket
    // branch returns before the connection_string match). Keying the socket
    // here too keeps the key and the pool builder in agreement: a socket
    // connection's key includes `socket:{path}`, so two requests sharing a
    // connection_string but differing in socket path get distinct pools
    // (preventing pool-cache collision — the #198 review's top finding).
    if let Some(socket) = params.local_socket_path() {
        let socket_endpoint = format!("socket:{socket}");
        let base = format!(
            "{}:{}:{}:{}",
            socket_endpoint,
            params.database.as_deref().unwrap_or(""),
            params.username.as_deref().unwrap_or(""),
            tls_and_script,
        );
        return match params.password.as_deref().filter(|s| !s.is_empty()) {
            Some(pw) => {
                let hex = sha256_hex(pw.as_bytes());
                format!("{base}:pw:{hex}")
            }
            None => base,
        };
    }

    // No socket — connection_string takes precedence over the discrete
    // host/port/db/user fields (matching build_pool_impl's order). The key
    // mirrors that: the connection string hash replaces the host/port/db/user
    // base, TLS params and startup_script remain. The raw (untrimmed) string
    // is hashed — matching build_pool's `from_str` input verbatim — so two
    // strings differing only in surrounding whitespace get distinct keys
    // (same pattern as the password fix in #132). Empty/whitespace strings are
    // treated as absent (matching build_pool's own filter).
    if let Some(cs) = params
        .connection_string
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let hex = sha256_hex(cs.as_bytes());
        return format!("cs:{hex}:{tls_and_script}");
    }

    // No socket, no connection_string — key on the discrete host/port plus
    // database/user, plus the TLS params and startup_script (already in
    // tls_and_script). Matches the builtin's `build_connection_key` endpoint
    // (`pool_manager.rs:194-201`).
    let endpoint = format!(
        "{}:{}",
        params.host.as_deref().unwrap_or(""),
        params.port.unwrap_or(5432)
    );
    let base = format!(
        "{}:{}:{}:{}",
        endpoint,
        params.database.as_deref().unwrap_or(""),
        params.username.as_deref().unwrap_or(""),
        tls_and_script,
    );
    // Hash the raw password exactly as build_pool sends it (no trimming) —
    // trimming here would collapse two distinct passwords that differ only in
    // whitespace into one cache key while build_pool connects with different
    // credentials, silently serving B's request on A's authenticated pool.
    // Only an empty string is treated as "no password" (omits the segment).
    match params.password.as_deref().filter(|s| !s.is_empty()) {
        Some(pw) => {
            let hex = sha256_hex(pw.as_bytes());
            format!("{base}:pw:{hex}")
        }
        None => base,
    }
}

/// Return the cached pool for this connection's identity, or build and cache
/// a new one if this is the first request for that identity.
async fn get_or_create_pool(params: &ConnectionParams) -> Result<Pool, String> {
    let key = connection_key(params);
    get_or_create_pool_with_key(params, &key).await
}

/// Same as `get_or_create_pool` but accepts a precomputed cache key, so
/// `get_pool_client` (which already computes the key for eviction) doesn't
/// pay for a second `connection_key` call on the hot path.
async fn get_or_create_pool_with_key(params: &ConnectionParams, key: &str) -> Result<Pool, String> {
    {
        let pools = POOLS
            .lock()
            .map_err(|_| "pool cache lock poisoned".to_string())?;
        if let Some(pool) = pools.get(key) {
            return Ok(pool.clone());
        }
    }

    let pool = build_pool(params).await?;
    let mut pools = POOLS
        .lock()
        .map_err(|_| "pool cache lock poisoned".to_string())?;
    // Another call may have raced us to create this pool between the read
    // above and this write — keep whichever is already cached.
    Ok(pools.entry(key.to_string()).or_insert(pool).clone())
}

/// Acquire a pooled client, evicting the cache entry if the connection
/// attempt fails.
///
/// deadpool-postgres connects lazily, so `get_or_create_pool` caches a `Pool`
/// before any connection is actually established. If the credentials are wrong
/// (or the host is unreachable), that cached pool is poisoned: it's keyed by
/// everything *except* the live handshake result, so the next request finds it
/// and fails the same way — until the 600s idle sweep finally drops it (#132).
///
/// This closes the gap: on a `pool.get()` failure we remove the cache entry,
/// so the next request rebuilds a fresh pool.
///
/// Concurrency note: there is a narrow TOCTOU window between `pool.get()`
/// resolving with `Err` and `POOLS.lock()` acquiring. A concurrent caller that
/// evicts the failed pool and inserts a *different* working pool under the same
/// key in that window would have its working pool removed by our `pools.remove`.
/// `Pool` has no `Eq` and exposes no identity comparison (`inner` is private to
/// deadpool), so we can't guard with `Arc::ptr_eq`. The impact is
/// performance-only — the working pool is rebuilt on the next request; no data
/// loss, no wrong connection served (existing checked-out `Object`s still work,
/// they just can't return to the pool). The window contains no `await` points,
/// so on an uncontended lock the eviction runs synchronously with no
/// interleaving. This is strictly better than the pre-fix behavior (a poisoned
/// pool lingering for 600s), so the benign race is accepted.
pub(crate) async fn get_pool_client(
    params: &ConnectionParams,
) -> Result<deadpool_postgres::Object, String> {
    let key = connection_key(params);
    let pool = get_or_create_pool_with_key(params, &key).await?;

    match pool.get().await {
        Ok(client) => Ok(client),
        Err(e) => {
            // Evict the poisoned pool so the next request rebuilds a fresh one.
            // See the concurrency note above: a narrow TOCTOU window exists but
            // is performance-only in impact.
            if let Ok(mut pools) = POOLS.lock() {
                pools.remove(&key);
            }
            forget_server_version(&key);
            forget_pool_backend_pids(&key);
            Err(format!("Connection failed: {}", format_pool_error(&e)))
        }
    }
}

/// Acquire a one-shot client from a **transient** pool that is never inserted
/// into the global `POOLS` cache. The `pool` local is dropped at the end of
/// this function (only the `Object` is returned), so the underlying connection
/// (TCP or Unix socket — see `build_pool`'s `unix_socket_path` override)
/// simply closes when the caller later drops the `Object`: `Object`'s `Drop`
/// upgrades a `WeakPool`; when the pool itself is already gone the upgrade
/// fails and the inner connection is dropped, never returned to any pool.
///
/// This exists for the transaction-pooler result-set path (#160 / #163): it
/// runs `DEALLOCATE ALL`, which clears server-side prepared statements but
/// cannot clear tokio-postgres's private cached `typeinfo_statement` handle
/// on the `InnerClient`. Reusing that same `Client` afterward would leave
/// its private cache pointing at a now-deallocated statement name. A
/// one-shot client guarantees no stale client-side type cache is ever reused
/// — the connection (and its caches) die when the operation ends.
///
/// Builds via [`build_oneshot_pool`] (same as the cached path's
/// [`build_pool`] but without the startup-script preflight — the `post_create`
/// hook already validates the script on the real connection with the same
/// error shape, so the preflight would just open a second throwaway
/// connection per query). TLS, startup script, and `search_path` snapshot
/// hooks are otherwise identical to the cached path.
pub(crate) async fn oneshot_pool_client(
    params: &ConnectionParams,
) -> Result<deadpool_postgres::Object, String> {
    oneshot_pool_client_with_code(params)
        .await
        .map_err(|e| e.message)
}

/// A failure to get a connection, with the SQLSTATE the server sent, if any.
///
/// The message is what [`oneshot_pool_client`] returns. The code lets a
/// caller tell "this database does not exist" (3D000) or "no CONNECT
/// privilege" (42501) apart from a bad password or an unreachable host, which
/// [`crate::maintenance`] needs to decide whether another database is worth
/// trying.
#[derive(Debug)]
pub(crate) struct ConnectError {
    pub message: String,
    pub code: Option<tokio_postgres::error::SqlState>,
}

/// The SQLSTATE of a `pool.get()` failure, when the server sent one. Same
/// two shapes as [`format_pool_error`].
fn pool_error_code(e: &deadpool_postgres::PoolError) -> Option<tokio_postgres::error::SqlState> {
    use deadpool_postgres::HookError;
    match e {
        deadpool_postgres::PoolError::Backend(pg_err)
        | deadpool_postgres::PoolError::PostCreateHook(HookError::Backend(pg_err)) => {
            pg_err.code().cloned()
        }
        _ => None,
    }
}

/// [`oneshot_pool_client`], keeping the SQLSTATE of a failed connection.
pub(crate) async fn oneshot_pool_client_with_code(
    params: &ConnectionParams,
) -> Result<deadpool_postgres::Object, ConnectError> {
    let pool = build_oneshot_pool(params)
        .await
        .map_err(|message| ConnectError {
            message,
            code: None,
        })?;
    pool.get().await.map_err(|e| ConnectError {
        message: format!("Connection failed: {}", format_pool_error(&e)),
        code: pool_error_code(&e),
    })
}

/// Drop pools that currently have no checked-out connections. Called
/// periodically so long-idle sessions don't linger for the plugin's
/// lifetime — matches the sqlserver/dynamodb sibling plugins' pattern.
pub fn cleanup_idle_pools() {
    if let Ok(mut pools) = POOLS.lock() {
        pools.retain(|_, pool| {
            let status = pool.status();
            status.size > status.available
        });
        // A server upgraded in place reports its new version once its pool
        // has gone idle.
        if let Ok(mut versions) = SERVER_VERSIONS.lock() {
            versions.retain(|key, _| pools.contains_key(key));
        }
        if let Ok(mut pids) = POOL_BACKEND_PIDS.lock() {
            pids.retain(|key, _| pools.contains_key(key));
        }
    }
}

/// Build the same TLS `MakeTlsConnect` the pool uses, for a one-off
/// connection that must match the original's TLS mode — specifically the
/// cancel-token path (#126), which opens a fresh connection to send
/// `CancelToken::cancel_query`. Reuses `build_tls_connector` so the
/// verifier/client-auth/TLS-version logic is identical to the pool's.
///
/// Only builds the TLS connector — it does *not* decide whether TLS is
/// needed at all. Callers must check [`uses_tls`] first and use the plaintext
/// `NoTls` connector directly when it's `false` (only `disable`, matching
/// the pool's own two-branch `if uses_tls(params) { .. } else { .. }` shape in
/// `build_pool` below); `build_tls_connector` returns a usable rustls
/// `ClientConfig` for every mode `uses_tls` lets through (it can `Err` on a
/// misconfigured `verify-ca` without `ssl_ca`, but that connection would have
/// failed at pool creation before a `CancelToken` existed to cancel), so
/// wiring it up for `disable` would make the cancel connection attempt a TLS
/// handshake the pool itself made in plaintext.
pub(crate) fn make_tls_connect(params: &ConnectionParams) -> Result<MakeRustlsConnect, String> {
    let tls_config = build_tls_connector(params)?;
    Ok(MakeRustlsConnect::new(tls_config))
}

/// Build a deadpool-postgres pool for the given connection parameters.
///
/// When `unix_socket_path` is set (and no tunnel is active — the host strips
/// it to `None` at every tunnel activation site), the socket takes precedence
/// over both the discrete host/port fields and `connection_string`, dialing
/// the socket with TLS forced off (#197). Otherwise, when `connection_string`
/// is set, it takes precedence over the discrete host/port/database/username/
/// password fields — matching the README's documented behavior ("as an
/// alternative to the discrete fields above").
///
/// Pool max size comes from the `poolMaxSize` setting received in the
/// `initialize` RPC (default 10 — the built-in `postgres` driver's pin,
/// *not* deadpool's `get_default_pool_max_size()`/cpu×2). Matches the
/// built-in's configurable pool size in `pool_manager.rs` (tabularis#681):
/// applied via the builder's `.max_size()`, which overwrites the
/// `PoolConfig` default unconditionally. See `src/settings.rs`.
///
/// `skip_preflight` omits the startup-script preflight (the throwaway
/// connection that validates the script's syntax before the pool is built).
/// The cached path runs the preflight once at pool-creation so a bad script
/// fails fast; the one-shot path ([`oneshot_pool_client`]) skips it because
/// `build_pool` runs *per query* there, and the `post_create` hook already
/// validates the script on the real connection with the same error shape
/// (`format_pool_error` unwrapping `PostCreateHook(Backend)`) — running the
/// preflight too would open a second connection per query for nothing.
async fn build_pool(params: &ConnectionParams) -> Result<Pool, String> {
    build_pool_impl(params, false).await
}

/// Like [`build_pool`] but skips the startup-script preflight. See
/// [`build_pool`]'s `skip_preflight` note for why the one-shot path uses this.
async fn build_oneshot_pool(params: &ConnectionParams) -> Result<Pool, String> {
    build_pool_impl(params, true).await
}

/// Split a user-entered PostgreSQL socket path into what tokio_postgres
/// wants: the *directory* holding the socket plus the port that names it.
/// Users point at the socket file (`/var/run/postgresql/.s.PGSQL.5432`),
/// matching the SSH forward field; a path whose last component is not
/// `.s.PGSQL.<port>` is taken as the directory itself, paired with
/// `default_port`. Ports the builtin's `split_postgres_socket_path`
/// (`tabularis`'s `pool_manager.rs` at `012cd844^`, line 667-680) verbatim.
pub(crate) fn split_postgres_socket_path(path: &str, default_port: u16) -> (String, u16) {
    if let Some((dir, file)) = path.rsplit_once('/') {
        if let Some(port) = file
            .strip_prefix(".s.PGSQL.")
            .and_then(|p| p.parse::<u16>().ok())
        {
            let dir = if dir.is_empty() { "/" } else { dir };
            return (dir.to_string(), port);
        }
    }
    (path.to_string(), default_port)
}

async fn build_pool_impl(params: &ConnectionParams, skip_preflight: bool) -> Result<Pool, String> {
    // A local Unix socket overrides host/port entirely — TLS cannot run over
    // a socket, so this branch always wires NoTls and forces ssl_mode Disable.
    // The host strips `unix_socket_path` to `None` at every tunnel activation
    // site (SSH/K8s/SSM), so a present non-empty value here means "no tunnel is
    // active, dial this socket locally." Matches the builtin's
    // `build_postgres_configurations` socket branch (`pool_manager.rs` at
    // `012cd844^`, line 692-711). See #197.
    #[cfg(unix)]
    if let Some(socket) = params.local_socket_path() {
        return build_socket_pool(params, socket, skip_preflight).await;
    }
    #[cfg(not(unix))]
    if params.local_socket_path().is_some() {
        return Err("Unix socket connections are not supported on Windows. \
             Connect with host and port instead."
            .to_string());
    }

    let mut cfg = Config::new();

    match params
        .connection_string
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        Some(conn_str) => {
            let parsed = tokio_postgres::Config::from_str(conn_str)
                .map_err(|e| format!("Invalid connection string: {e}"))?;
            let host = parsed.get_hosts().first().and_then(|h| match h {
                tokio_postgres::config::Host::Tcp(host) => Some(host.clone()),
                #[cfg(unix)]
                tokio_postgres::config::Host::Unix(_) => None,
            });
            cfg.host = host;
            cfg.port = parsed.get_ports().first().copied();
            cfg.dbname = parsed.get_dbname().map(str::to_string);
            cfg.user = parsed.get_user().map(str::to_string);
            cfg.password = parsed
                .get_password()
                .map(|p| String::from_utf8_lossy(p).into_owned());
        }
        None => {
            cfg.host = params.host.clone();
            cfg.port = params.port;
            cfg.dbname = params.database.clone();
            cfg.user = params.username.clone();
            cfg.password = params.password.clone();
        }
    }

    cfg.manager = Some(ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    });
    cfg.ssl_mode = resolve_ssl_mode(params.ssl_mode.as_deref());
    let script = params.startup_script_to_run();
    let read_only_sql = read_only_session_sql(params);
    let pid_track_key =
        (!skip_preflight && !params.is_transaction_pooler()).then(|| connection_key(params));

    if uses_tls(params) {
        let tls_config = build_tls_connector(params)?;
        let tls = MakeRustlsConnect::new(tls_config);
        if !skip_preflight {
            if let Some(script) = script {
                preflight_startup_script(&cfg, tls.clone(), script).await?;
            }
        }
        let mut builder = cfg
            .builder(tls)
            .map_err(|e| format!("Pool creation failed (TLS): {e}"))?
            .runtime(Runtime::Tokio1)
            .max_size(crate::settings::pool_max_size());
        if let Some(sql) = read_only_sql {
            builder = builder.post_create(read_only_hook(sql));
        }
        if let Some(script) = script {
            builder = builder.post_create(startup_script_hook(script));
        }
        // Snapshot the base search_path AFTER any startup script so the
        // prepend in `apply_search_path` has a stable base to build on (#51).
        // Always installed — even with no startup script the role/database
        // default must be captured, not the live (possibly modified) value.
        builder = builder.post_create(base_search_path_hook());
        if let Some(key) = pid_track_key {
            builder = builder.post_create(record_backend_pid_hook(key));
        }
        builder
            .build()
            .map_err(|e| format!("Pool creation failed (TLS): {e}"))
    } else {
        // `disable` is the only plaintext path: `uses_tls` is false solely for
        // it, so `NoTls` here matches tokio_postgres's `SslMode::Disable`
        // (set by `resolve_ssl_mode`), which `connect_tls` short-circuits to a
        // raw plaintext stream before any connector runs. The builtin driver
        // achieves the same plaintext result differently — it still builds a
        // rustls `NoCertVerifier` connector but sets `cfg.ssl_mode(Disable)`,
        // and lets tokio_postgres's `connect_tls` skip the handshake; this
        // plugin swaps the connector type to `NoTls` instead. Either way the
        // wire behavior is identical: no SSLRequest sent.
        if !skip_preflight {
            if let Some(script) = script {
                preflight_startup_script(&cfg, NoTls, script).await?;
            }
        }
        let mut builder = cfg
            .builder(NoTls)
            .map_err(|e| format!("Pool creation failed: {e}"))?
            .runtime(Runtime::Tokio1)
            .max_size(crate::settings::pool_max_size());
        if let Some(sql) = read_only_sql {
            builder = builder.post_create(read_only_hook(sql));
        }
        if let Some(script) = script {
            builder = builder.post_create(startup_script_hook(script));
        }
        // See the TLS branch: snapshot the base search_path after any startup
        // script so `apply_search_path` prepends onto a stable base (#51).
        builder = builder.post_create(base_search_path_hook());
        if let Some(key) = pid_track_key {
            builder = builder.post_create(record_backend_pid_hook(key));
        }
        builder
            .build()
            .map_err(|e| format!("Pool creation failed: {e}"))
    }
}

/// Build the `tokio_postgres::Config` for a Unix-socket connection. Extracted
/// from [`build_socket_pool`] so a unit test can assert the config dials a
/// `Host::Unix` path (not a TCP `host`) and forces `SslMode::Disable` — the
/// load-bearing socket-dialing decisions that would otherwise only be
/// exercised by the `#[ignore]`d live test (#198 review). `#[cfg(unix)]`-only.
#[cfg(unix)]
pub(crate) fn build_socket_pg_config(
    params: &ConnectionParams,
    socket: &str,
) -> tokio_postgres::Config {
    let (dir, port) = split_postgres_socket_path(socket, params.port.unwrap_or(5432));
    let mut pg_config = tokio_postgres::Config::new();
    pg_config
        .user(params.username.as_deref().unwrap_or_default())
        .password(params.password.as_deref().unwrap_or_default())
        .dbname(params.database.as_deref().unwrap_or_default())
        .host_path(&dir)
        .port(port)
        // TLS cannot be negotiated over a Unix socket, and the traffic never
        // leaves the machine: force it off so `prefer`-style defaults don't
        // stall the handshake. Matches the builtin's socket branch.
        .ssl_mode(tokio_postgres::config::SslMode::Disable);
    pg_config
}

/// Build a deadpool pool that dials a Unix socket instead of TCP. Deadpool's
/// `Config` struct has no `host_path` field (its `get_pg_config` only calls
/// `cfg.host(host_str)` for TCP), so for the socket case we build a
/// `tokio_postgres::Config` directly with `.host_path(dir)` (via
/// [`build_socket_pg_config`]) and construct the pool via
/// `Manager::from_config` — exactly what `Config::builder(NoTls)` does
/// internally (`deadpool-postgres` `config.rs:187-191`), just with our own
/// `pg_config`. TLS is forced off (a socket peer cannot negotiate it). Runs
/// the same preflight + `post_create` hooks (startup_script +
/// base_search_path) as the NoTls branch. `#[cfg(unix)]`-only; the
/// `#[cfg(not(unix))]` case is rejected in `build_pool_impl` before reaching
/// here. See #197.
#[cfg(unix)]
async fn build_socket_pool(
    params: &ConnectionParams,
    socket: &str,
    skip_preflight: bool,
) -> Result<Pool, String> {
    let pg_config = build_socket_pg_config(params, socket);

    let script = params.startup_script_to_run();

    if !skip_preflight {
        if let Some(script) = script {
            let timeout = Duration::from_millis(STARTUP_SCRIPT_TIMEOUT_MS);
            tokio::time::timeout(
                timeout,
                run_startup_script_preflight(pg_config.clone(), NoTls, script),
            )
            .await
            .map_err(|_| {
                format!(
                    "Timed out running PostgreSQL startup script after {} ms",
                    timeout.as_millis()
                )
            })??;
        }
    }

    let manager = deadpool_postgres::Manager::from_config(
        pg_config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    let mut builder = Pool::builder(manager)
        .runtime(Runtime::Tokio1)
        .max_size(crate::settings::pool_max_size());
    if let Some(sql) = read_only_session_sql(params) {
        builder = builder.post_create(read_only_hook(sql));
    }
    if let Some(script) = script {
        builder = builder.post_create(startup_script_hook(script));
    }
    // See the NoTls branch: snapshot the base search_path after any startup
    // script so `apply_search_path` prepends onto a stable base (#51).
    builder = builder.post_create(base_search_path_hook());
    if !skip_preflight && !params.is_transaction_pooler() {
        builder = builder.post_create(record_backend_pid_hook(connection_key(params)));
    }
    builder
        .build()
        .map_err(|e| format!("Pool creation failed (socket): {e}"))
}

/// Format a startup-script execution failure so the surfaced error clearly
/// names the startup script as the cause, instead of reading like a bad host
/// or wrong credentials. Uses `format_pg_error` so a `DbError` (the common
/// case — a typo in the script) surfaces its real message instead of the
/// generic "db error" fallback.
fn startup_script_error(err: tokio_postgres::Error) -> String {
    format!("Startup script failed: {}", format_pg_error(&err))
}

/// The startup-script preflight opens a real network connection, so bound
/// it: a broken script or a stalled host must never wedge pool creation
/// indefinitely. Matches the builtin driver's
/// `POSTGRES_STARTUP_SCRIPT_TIMEOUT_MS` (`src-tauri/src/pool_manager.rs`).
const STARTUP_SCRIPT_TIMEOUT_MS: u64 = 30_000;

/// Build the `post_create` hook that runs the startup script on every new
/// pooled connection (matches the builtin driver's `post_create` hook — see
/// `src-tauri/src/pool_manager.rs`).
fn startup_script_hook(script: &str) -> deadpool_postgres::Hook {
    let script = script.to_string();
    deadpool_postgres::Hook::async_fn(move |client, _metrics| {
        let script = script.clone();
        Box::pin(async move {
            client
                .batch_execute(&script)
                .await
                .map_err(|e| deadpool_postgres::HookError::message(startup_script_error(e)))?;
            Ok(())
        })
    })
}

/// Name of the custom GUC that stores each connection's *base* `search_path`
/// — the value as configured at session start (default, `ALTER ROLE`/`ALTER
/// DATABASE`, or the `startup_script`). Captured once per connection by
/// [`base_search_path_hook`] so [`apply_search_path`](crate::handlers::query)
/// can prepend the selected schema onto a stable base instead of the live
/// (possibly already-modified) `current_setting('search_path')`, which would
/// accumulate across recycled pooled connections (#51).
///
/// The `app.*` namespace is free-form in PostgreSQL 9.2+ — no registration
/// needed. The value is a verbatim `current_setting('search_path')` string,
/// which is itself valid as the right-hand side of `SET search_path TO`.
pub(crate) const BASE_SEARCH_PATH_GUC: &str = "app.tabularis_base_search_path";

/// Build the `post_create` hook that snapshots the connection's base
/// `search_path` into [`BASE_SEARCH_PATH_GUC`]. Runs after any
/// [`startup_script_hook`] (deadpool executes `post_create` hooks in
/// insertion order), so the snapshot captures whatever the startup script
/// left behind — the connection's configured environment. With no startup
/// script, the snapshot captures the role/database default.
///
/// A failure to snapshot is non-fatal: the hook logs and continues, and
/// [`apply_search_path`](crate::handlers::query) falls back to the live
/// `current_setting('search_path')` when the GUC is unset.
fn base_search_path_hook() -> deadpool_postgres::Hook {
    deadpool_postgres::Hook::async_fn(move |client, _metrics| {
        Box::pin(async move {
            // set_config(name, value, is_local=false) persists for the session.
            let sql = format!(
                "SELECT set_config('{}', current_setting('search_path'), false)",
                BASE_SEARCH_PATH_GUC
            );
            // A snapshot failure is non-fatal: returning Err here would make
            // deadpool reject the connection entirely (PoolError::PostCreateHook),
            // which would exhaust the pool on a persistent failure (e.g. a
            // managed Postgres restricting custom GUCs). Instead, log to stderr
            // (never stdout — that corrupts the JSON-RPC stream) and let the
            // connection enter the pool with the GUC unset. apply_search_path
            // then falls back to the live current_setting('search_path'), so
            // the connection works, just without accumulation protection.
            if let Err(e) = client.batch_execute(&sql).await {
                eprintln!(
                    "warning: failed to snapshot base search_path, falling back to live \
                     current_setting per-query: {}",
                    format_pg_error(&e)
                );
            }
            Ok(())
        })
    })
}

/// Record the PostgreSQL backend PID for each newly created pooled connection
/// so `list_server_sessions` can flag Tabularis's own sessions with
/// `is_current: true`. Non-fatal on failure so pool creation is never blocked.
fn record_backend_pid_hook(key: String) -> deadpool_postgres::Hook {
    deadpool_postgres::Hook::async_fn(move |client, _metrics| {
        let key = key.clone();
        Box::pin(async move {
            if let Ok(row) = client.query_typed_one("SELECT pg_backend_pid()", &[]).await {
                if let Ok(pid) = row.try_get::<_, i32>(0) {
                    if pid > 0 {
                        if let Ok(mut pids) = POOL_BACKEND_PIDS.lock() {
                            pids.entry(key).or_default().insert(pid);
                        }
                    }
                }
            }
            Ok(())
        })
    })
}

/// fails fast with a clearly attributed error, **without** applying its side
/// effects (the script runs inside a transaction that is rolled back). This
/// preflight exists only for early, well-labelled failures — the per-pool
/// `post_create` hook is the single place the script actually takes effect.
/// Matches the builtin driver's `run_postgres_startup_script` preflight.
///
/// Bounded by [`STARTUP_SCRIPT_TIMEOUT_MS`]: this opens a real network
/// connection and runs caller-supplied SQL, so a broken script or a stalled
/// host must never wedge pool creation (and therefore every RPC that needs
/// a pool) indefinitely.
async fn preflight_startup_script<T>(cfg: &Config, tls: T, script: &str) -> Result<(), String>
where
    T: tokio_postgres::tls::MakeTlsConnect<tokio_postgres::Socket> + Clone + Sync + Send + 'static,
    T::Stream: Sync + Send,
    T::TlsConnect: Sync + Send,
    <T::TlsConnect as tokio_postgres::tls::TlsConnect<tokio_postgres::Socket>>::Future: Send,
{
    let pg_config = cfg
        .get_pg_config()
        .map_err(|e| format!("Pool creation failed: {e}"))?;
    let timeout = Duration::from_millis(STARTUP_SCRIPT_TIMEOUT_MS);
    tokio::time::timeout(
        timeout,
        run_startup_script_preflight(pg_config, tls, script),
    )
    .await
    .map_err(|_| {
        format!(
            "Timed out running PostgreSQL startup script after {} ms",
            timeout.as_millis()
        )
    })?
}

async fn run_startup_script_preflight<T>(
    pg_config: tokio_postgres::Config,
    tls: T,
    script: &str,
) -> Result<(), String>
where
    T: tokio_postgres::tls::MakeTlsConnect<tokio_postgres::Socket> + Clone + Sync + Send + 'static,
    T::Stream: Sync + Send,
    T::TlsConnect: Sync + Send,
    <T::TlsConnect as tokio_postgres::tls::TlsConnect<tokio_postgres::Socket>>::Future: Send,
{
    let (mut client, connection) = pg_config
        .connect(tls)
        .await
        .map_err(|e| format!("Connection failed: {}", format_pg_error(&e)))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let outcome: Result<(), tokio_postgres::Error> = async {
        let tx = client.transaction().await?;
        tx.batch_execute(script).await?;
        tx.rollback().await
    }
    .await;
    drop(client);
    driver.abort();
    outcome.map_err(startup_script_error)
}

/// Normalize an `ssl_mode` string the way the builtin driver does
/// (`pool_manager.rs::normalized_ssl_mode`): trim, then ASCII-lowercase.
/// Used by [`uses_tls`] and [`build_tls_connector`] so that `ssl_mode`
/// values from the host are matched case- and whitespace-insensitively,
/// matching the builtin's `normalized_ssl_mode` + `non_empty_ssl_mode`
/// (`pool_manager.rs:130-137`). A trimmed-empty string (e.g. `"   "`) is
/// treated as unset (`None`), matching the builtin's `non_empty_ssl_mode`.
fn normalize_ssl_mode(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

/// Whether the connection uses TLS at all. Only `disable` connects in
/// plaintext; every other mode — including `prefer`/`allow` and unset
/// (which the builtin treats as `prefer`) — wires a TLS-capable connector so
/// tokio_postgres can at least *attempt* the `SSLRequest` handshake and fall
/// back to plaintext only when the server genuinely offers no TLS.
///
/// The comparison is case- and whitespace-insensitive (via
/// [`normalize_ssl_mode`]) so `"DISABLE"` / `" disable "` route to plaintext
/// just like `"disable"`, matching the builtin's `normalized_ssl_mode`.
///
/// Returning `false` for `prefer` was the #192 bug: the pool handed
/// tokio_postgres `SslMode::Prefer` together with the `NoTls` connector, and
/// since `NoTls::can_connect` is always `false`, tokio_postgres's
/// `connect_tls` took its `Prefer if !tls.can_connect` arm and skipped the
/// SSL request entirely — pure plaintext, never even asking the server for
/// TLS. Servers whose `pg_hba.conf` requires SSL (`hostssl`/cloud-managed
/// Postgres/k8s port-forwards) reject that with `no pg_hba.conf entry for
/// host ... no encryption`. The builtin driver avoids this by always building
/// a rustls `MakeRustlsConnect` (never `NoTls`) for non-`disable` modes.
///
/// `pub(crate)` so `cancel::run_cancel` (#126) picks the same `NoTls`-vs-TLS
/// branch as `build_pool` does — `CancelToken` carries the pool's `ssl_mode`
/// into `cancel_query`, so the cancel path has the same `Prefer + NoTls →
/// plaintext` failure mode and must branch identically.
pub(crate) fn uses_tls(params: &ConnectionParams) -> bool {
    // A Unix socket (`local_socket_path()` is `Some`) forces `SslMode::Disable`
    // in `build_pool_impl` — TLS cannot run over a socket — so the cancel path
    // must match or it would try to build a TLS connector for a mode like
    // `verify-ca` and fail, silently dropping the cancel (#198 review). Mirrors
    // the builtin's `build_postgres_tls_connector`.
    if params.local_socket_path().is_some() {
        return false;
    }
    params
        .ssl_mode
        .as_deref()
        .map(normalize_ssl_mode)
        .filter(|s| !s.is_empty())
        .as_deref()
        != Some("disable")
}

/// Map this plugin's `ssl_mode` strings to `deadpool_postgres::SslMode`,
/// so `require`/`verify-ca`/`verify-full` actually force TLS at the protocol
/// level instead of leaving `tokio_postgres`'s own default (`SslMode::Prefer`)
/// in effect, which silently accepts a plaintext connection when the server
/// doesn't offer TLS. Matches the builtin driver's `ssl_mode` mapping in
/// `build_postgres_configurations` (`src-tauri/src/pool_manager.rs`) exactly.
/// Certificate/hostname verification is unaffected — that's handled
/// separately by `build_tls_connector`.
fn resolve_ssl_mode(ssl_mode: Option<&str>) -> Option<SslMode> {
    // Normalize (trim + lowercase, treating trimmed-empty as unset) so the
    // named-arm matches are case- and whitespace-insensitive, matching the
    // builtin's `normalized_ssl_mode` + `non_empty_ssl_mode`.
    let normalized: Option<String> = ssl_mode.map(normalize_ssl_mode).filter(|s| !s.is_empty());
    match normalized.as_deref() {
        Some("disable") => Some(SslMode::Disable),
        Some("allow" | "prefer") => Some(SslMode::Prefer),
        Some("require" | "verify-ca" | "verify-full") => Some(SslMode::Require),
        _ => None,
    }
}

/// Install the process-wide default `CryptoProvider` exactly once, before
/// any code path builds a `rustls::ClientConfig`. In rustls 0.23, enabling
/// the `aws_lc_rs` feature does NOT auto-install a default provider — the first
/// call to `ClientConfig::builder()` (or `WebPkiServerVerifier::builder()`,
/// or `with_platform_verifier()`) panics with "no process-level
/// CryptoProvider available" unless something installed one first.
/// `NoCertVerifier::new()`/`VerifyCaCertVerifier::new()` below install it
/// lazily as a side effect. After #192, `prefer`/`allow`/unset reach
/// `build_tls_connector` (and thus `NoCertVerifier::new()`) too; only
/// `disable` never reaches `build_tls_connector` at all (`uses_tls` is
/// false, so the pool wires `NoTls` directly). The `verify-full` branches
/// build a `ClientConfig`/`WebPkiServerVerifier` directly, with no such
/// side effect, so calling this unconditionally at the top of
/// `build_tls_connector` makes provider installation independent of which
/// branch runs first. Matches the builtin driver's
/// `ensure_rustls_crypto_provider` (`src-tauri/src/pool_manager.rs`).
fn ensure_rustls_crypto_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    use std::sync::Once;
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
    rustls::crypto::CryptoProvider::get_default()
        .expect("installed above")
        .clone()
}

/// A `ClientConfig` builder with `provider` and rustls's default protocol
/// versions (TLS 1.2 and 1.3). This is exactly what `ClientConfig::builder()`
/// did; rustls 0.23.49 deprecates it for not naming the provider.
fn client_config_builder(
    provider: &std::sync::Arc<rustls::crypto::CryptoProvider>,
) -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>, String> {
    rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("Failed to configure TLS protocol versions: {e}"))
}

/// Build a rustls ClientConfig. `verify-ca`/`verify-full` validate the
/// server's certificate chain — against a caller-supplied CA bundle
/// (`ssl_ca`) when present, or the platform trust store otherwise.
/// `verify-ca` deliberately skips hostname verification (that's the entire
/// distinction from `verify-full` — matches libpq `sslmode=verify-ca`
/// semantics, see `VerifyCaCertVerifier` below). `require`/`prefer`/
/// `allow`/unset force or attempt TLS without any certificate validation
/// at all (matches the builtin driver's `NoCertVerifier` for all of these
/// modes — see `src-tauri/src/pool_manager.rs::build_postgres_tls_connector`).
/// When `ssl_cert`/`ssl_key` are both supplied, presents them as a client
/// certificate for servers requiring mTLS (e.g. Google Cloud SQL) —
/// matches the builtin driver's `build_postgres_tls_connector` client-auth
/// handling. Unrecognized `ssl_mode` values are rejected with a clear
/// error (matching the builtin's `parse_postgres_ssl_mode`), rather than
/// silently falling through to platform cert validation.
fn build_tls_connector(params: &ConnectionParams) -> Result<rustls::ClientConfig, String> {
    let provider = ensure_rustls_crypto_provider();
    use rustls_platform_verifier::BuilderVerifierExt;

    // Normalize once: trim + lowercase + treat trimmed-empty as unset, so all
    // subsequent mode comparisons are case/whitespace-insensitive (matching the
    // builtin's `normalized_ssl_mode` + `non_empty_ssl_mode`,
    // `pool_manager.rs:130-137`).
    let normalized = params
        .ssl_mode
        .as_deref()
        .map(normalize_ssl_mode)
        .filter(|s| !s.is_empty());
    let ssl_mode: Option<&str> = normalized.as_deref();

    let user_ca = params.ssl_ca.as_deref().filter(|s| !s.trim().is_empty());
    let user_cert = params.ssl_cert.as_deref().filter(|s| !s.trim().is_empty());
    let user_key = params.ssl_key.as_deref().filter(|s| !s.trim().is_empty());

    let client_auth = match (user_cert, user_key) {
        (Some(cert), Some(key)) => Some(load_client_cert_from_pem(cert, key)?),
        (Some(_), None) => {
            return Err(
                "Client certificate provided (ssl_cert) without a client private key (ssl_key)"
                    .to_string(),
            );
        }
        (None, Some(_)) => {
            return Err(
                "Client private key provided (ssl_key) without a client certificate (ssl_cert)"
                    .to_string(),
            );
        }
        (None, None) => None,
    };

    if ssl_mode == Some("verify-ca") && user_ca.is_none() {
        return Err(
            "verify-ca mode requires an explicit CA file via ssl_ca. Platform \
             root certificates are not used for this mode — for automatic \
             platform trust, use verify-full instead."
                .to_string(),
        );
    }

    match ssl_mode {
        Some("verify-ca") => {
            let ca_path = user_ca.expect("checked above: verify-ca requires ssl_ca");
            let roots = load_roots_from_pem(ca_path)?;
            let verifier = VerifyCaCertVerifier::new(roots)?;
            let builder = client_config_builder(&provider)?
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(verifier));
            match client_auth {
                Some((certs, key)) => builder
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| format!("Failed to configure client certificate: {e}")),
                None => Ok(builder.with_no_client_auth()),
            }
        }
        Some("verify-full") => {
            // With an explicit CA: validate chain+hostname against it.
            // Without: use the platform trust store (full validation).
            let builder = if let Some(ca_path) = user_ca {
                let roots = load_roots_from_pem(ca_path)?;
                let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
                    std::sync::Arc::new(roots),
                    provider.clone(),
                )
                .build()
                .map_err(|e| format!("Failed to build certificate verifier: {e}"))?;
                client_config_builder(&provider)?
                    .dangerous()
                    .with_custom_certificate_verifier(verifier)
            } else {
                client_config_builder(&provider)?
                    .with_platform_verifier()
                    .map_err(|e| format!("Failed to build platform TLS verifier: {e}"))?
            };
            match client_auth {
                Some((certs, key)) => builder
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| format!("Failed to configure client certificate: {e}")),
                None => Ok(builder.with_no_client_auth()),
            }
        }
        // `require`/`prefer`/`allow`/unset: TLS without any certificate
        // validation — `NoCertVerifier`, matching the builtin driver's
        // `build_postgres_tls_connector`. `prefer`/`allow` attempt TLS and
        // fall back to plaintext only if the server offers no TLS;
        // `require` forces TLS. Before #192, `prefer`/`allow`/unset fell
        // through to `with_platform_verifier()` (full cert validation), a
        // silent parity divergence that rejected self-signed/local-CA servers
        // the builtin accepts.
        None | Some("require" | "prefer" | "allow") => {
            let verifier = NoCertVerifier::new();
            let builder = client_config_builder(&provider)?
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(verifier));
            match client_auth {
                Some((certs, key)) => builder
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| format!("Failed to configure client certificate: {e}")),
                None => Ok(builder.with_no_client_auth()),
            }
        }
        // An unrecognized `ssl_mode` (e.g. a typo like "reqire") is a config
        // error, not a silent fallback. The builtin's `parse_postgres_ssl_mode`
        // rejects unknown values with `unknown_ssl_mode_message`
        // (`pool_manager.rs:123-128`); match that. Before this guard, an
        // unrecognized value fell through to `with_platform_verifier()`,
        // silently applying verify-full cert validation to a typo — breaking
        // self-signed-cert connections with a misleading cert error instead
        // of naming the bad `ssl_mode`.
        Some(other) => Err(format!(
            "Unknown SSL mode \"{other}\". Accepted values: \
             disable, allow, prefer, require, verify-ca, verify-full."
        )),
    }
}

/// Validates the certificate chain against a custom root store but skips
/// hostname verification — matches libpq `sslmode=verify-ca` behavior (the
/// builtin driver's `src-tauri/src/pool_manager.rs::VerifyCaCertVerifier`).
///
/// Uses `verify_server_cert_signed_by_trust_anchor` directly rather than
/// wrapping `rustls::client::WebPkiServerVerifier` — the latter's
/// `verify_server_cert` unconditionally checks the hostname via
/// `verify_server_name`, with no way to opt out, which would make
/// `verify-ca` behave identically to `verify-full` (see issue #38).
#[derive(Debug)]
struct VerifyCaCertVerifier {
    roots: std::sync::Arc<rustls::RootCertStore>,
    supported: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl VerifyCaCertVerifier {
    fn new(roots: rustls::RootCertStore) -> Result<Self, String> {
        let provider = match rustls::crypto::CryptoProvider::get_default() {
            Some(provider) => provider.clone(),
            None => {
                let provider = rustls::crypto::aws_lc_rs::default_provider();
                let supported = provider.signature_verification_algorithms;
                // Ignore the error from losing an install race — another
                // caller's install still leaves a usable default installed.
                let _ = provider.install_default();
                return Ok(Self {
                    roots: std::sync::Arc::new(roots),
                    supported,
                });
            }
        };
        Ok(Self {
            roots: std::sync::Arc::new(roots),
            supported: provider.signature_verification_algorithms,
        })
    }
}

impl rustls::client::danger::ServerCertVerifier for VerifyCaCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let cert = rustls::server::ParsedCertificate::try_from(end_entity)?;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            self.supported.all,
        )?;
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Accepts any server certificate unconditionally — no chain validation,
/// no hostname check, not even TLS 1.2/1.3 signature verification. Used
/// for `require` mode, which forces TLS (encryption) without validating
/// who's on the other end — the standard use case is self-signed certs or
/// private CAs the user hasn't configured `ssl_ca` for. Matches the
/// builtin driver's `src-tauri/src/pool_manager.rs::NoCertVerifier`
/// exactly, including its signature-check bypass (more permissive than
/// `VerifyCaCertVerifier` above, which still validates the chain) — this
/// is the builtin's own deliberate choice for this mode, not something to
/// improve on silently.
#[derive(Debug)]
struct NoCertVerifier {
    supported: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl NoCertVerifier {
    fn new() -> Self {
        let provider = match rustls::crypto::CryptoProvider::get_default() {
            Some(provider) => provider.clone(),
            None => {
                let provider = rustls::crypto::aws_lc_rs::default_provider();
                let supported = provider.signature_verification_algorithms;
                // Ignore the error from losing an install race — another
                // caller's install still leaves a usable default installed.
                let _ = provider.install_default();
                return Self { supported };
            }
        };
        Self {
            supported: provider.signature_verification_algorithms,
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Load root certificates from a PEM file (used for `ssl_ca`-pinned
/// `verify-ca`/`verify-full` connections).
fn load_roots_from_pem(path: &str) -> Result<rustls::RootCertStore, String> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};

    let pem =
        std::fs::read(path).map_err(|e| format!("Failed to read ssl_ca file '{path}': {e}"))?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(&pem) {
        let cert = cert.map_err(|e| format!("Failed to parse ssl_ca '{path}': {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("Failed to add ssl_ca cert from '{path}': {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!(
            "ssl_ca '{path}' contained no PEM CERTIFICATE blocks"
        ));
    }
    Ok(roots)
}

/// Load a client certificate chain and private key from PEM files, for
/// mTLS-required servers (e.g. Google Cloud SQL). Uses the same
/// `pki_types::pem::PemObject` machinery as `load_roots_from_pem` rather than
/// `rustls_pemfile` — deliberately avoided as a dependency here after it was
/// removed for being unmaintained (RUSTSEC-2025-0134); `PrivateKeyDer`
/// supports PKCS1/SEC1/PKCS8 via the same trait.
fn load_client_cert_from_pem(
    cert_path: &str,
    key_path: &str,
) -> Result<
    (
        Vec<rustls::pki_types::CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ),
    String,
> {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

    let cert_pem = std::fs::read(cert_path)
        .map_err(|e| format!("Failed to read ssl_cert file '{cert_path}': {e}"))?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed to parse ssl_cert '{cert_path}': {e}"))?;
    if certs.is_empty() {
        return Err(format!(
            "ssl_cert '{cert_path}' contained no PEM CERTIFICATE blocks"
        ));
    }

    let key_pem = std::fs::read(key_path)
        .map_err(|e| format!("Failed to read ssl_key file '{key_path}': {e}"))?;
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|e| format!("Failed to parse ssl_key '{key_path}': {e}"))?;

    Ok((certs, key))
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;

#[cfg(test)]
#[path = "client_live_tests.rs"]
mod client_live_tests;

/// Evict the target pool before DROP DATABASE; never terminate other clients.
pub(crate) fn close_database_pool(params: &ConnectionParams) -> Result<(), String> {
    let key = connection_key(params);
    let mut pools = POOLS.lock().map_err(|e| e.to_string())?;
    if let Some(pool) = pools.remove(&key) {
        pool.close();
    }
    forget_server_version(&key);
    forget_pool_backend_pids(&key);
    Ok(())
}
