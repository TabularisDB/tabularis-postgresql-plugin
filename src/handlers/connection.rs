//! Connection lifecycle handlers: initialize, ping, test_connection, shutdown.

use serde_json::Value;

use crate::client;
use crate::maintenance;
use crate::models::{inner_params, ConnectionParams};
use crate::rpc::{error_response, ok_response};
use crate::settings;

/// Receive plugin settings from the host. The host sends
/// `json!({ "settings": settings })` (a `HashMap<String, Value>` built from
/// this plugin's `.tabularium` setting definitions — see `RpcDriver::new` in
/// `tabularis/src-tauri/src/plugins/driver.rs`) and silently ignores any
/// error or non-response, so this must never panic. Currently the only
/// setting is `poolMaxSize`; an absent/invalid value falls back to the
/// built-in's default (10) inside the parser.
pub async fn initialize(id: Value, params: &Value) -> Value {
    let settings_value = params.get("settings").cloned().unwrap_or(Value::Null);
    settings::set_pool_max_size(&settings_value);
    ok_response(id, Value::Null)
}

/// Lightweight health check — verify we can reach the database.
pub async fn ping(id: Value, params: &Value) -> Value {
    match check_connection(&ConnectionParams::from_value(inner_params(params))).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, -32603, &e),
    }
}

/// Full connection test with error reporting.
pub async fn test_connection(id: Value, params: &Value) -> Value {
    match check_connection(&ConnectionParams::from_value(inner_params(params))).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(e) => error_response(id, -32603, &e),
    }
}

/// Connect and run `SELECT 1`. A connection that names `postgres` gets a
/// one-shot maintenance connection that may fall back to `template1` (see
/// [`maintenance::test_may_fall_back`]), so "All databases" connections work
/// on clusters with no `postgres` database. Any other database is tested on
/// its own pool, as before.
async fn check_connection(conn_params: &ConnectionParams) -> Result<(), String> {
    if !maintenance::test_may_fall_back(conn_params.database.as_deref()) {
        return client::test_connection(conn_params).await;
    }
    let client = maintenance::open(conn_params, &maintenance::default_candidates()).await?;
    client
        .query_typed_one("SELECT 1", &[])
        .await
        .map_err(|e| client::format_pg_error(&e))?;
    Ok(())
}

/// Graceful shutdown — drain pools and exit.
pub async fn shutdown(id: Value, _params: &Value) -> Value {
    // Any session still holding a connection has an open transaction. The
    // pool recycles without resetting, so roll them back rather than let
    // the server keep them open until it times the backend out.
    crate::session::release_all().await;
    ok_response(id, Value::Null)
}
