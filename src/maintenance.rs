//! Maintenance connections: a connection to *some* database in the cluster,
//! for work that does not care which one (listing `pg_database`, checking
//! that the server accepts the credentials, `DROP DATABASE`).
//!
//! The `postgres` maintenance database is the usual choice, but nothing
//! guarantees it exists or that the user may connect to it: managed services
//! such as DigitalOcean only create `defaultdb` (#218), and a cluster can
//! revoke `CONNECT` on `postgres` from ordinary roles. So these callers try
//! `postgres` first and then `template1`, as `psql -l` does, moving on only
//! when the server says the database does not exist (3D000) or that the user
//! may not connect to it (42501). Any other failure, such as a wrong password
//! or an unreachable host, would fail the same way on every database, so it
//! is reported straight away instead of being tried again.

use std::future::Future;

use tokio_postgres::error::SqlState;

use crate::client::{self, ConnectError};
use crate::models::ConnectionParams;

/// The database the host sends when the connection names none
/// (`RpcDriver::fallback_database` in tabularis's `plugins/driver.rs`).
pub(crate) const DEFAULT_DATABASE: &str = "postgres";

/// Tried after `postgres`; it exists in every cluster.
pub(crate) const FALLBACK_DATABASE: &str = "template1";

/// Databases to try for a maintenance connection, in order: `postgres`, then
/// the database the connection names (if it is another one), then
/// `template1`.
pub(crate) fn maintenance_candidates(configured: Option<&str>) -> Vec<String> {
    let mut candidates = vec![DEFAULT_DATABASE.to_string()];
    if let Some(database) = configured.map(str::trim).filter(|d| !d.is_empty()) {
        if !candidates.iter().any(|c| c == database) {
            candidates.push(database.to_string());
        }
    }
    if !candidates.iter().any(|c| c == FALLBACK_DATABASE) {
        candidates.push(FALLBACK_DATABASE.to_string());
    }
    candidates
}

/// Whether a connection test may fall back from the requested database.
///
/// When the connection names `postgres`, that is usually the host filling in
/// its default ("All databases" mode), not a database the user chose, so the
/// test may fall back to `template1` like the database list does. Any other
/// database is the one the user wants, and a typo in it must still fail.
pub(crate) fn test_may_fall_back(requested: Option<&str>) -> bool {
    requested == Some(DEFAULT_DATABASE)
}

/// `postgres`, then `template1`: the databases a connection test and the
/// drop's admin connection try, in order.
pub(crate) fn default_candidates() -> [String; 2] {
    [DEFAULT_DATABASE.to_string(), FALLBACK_DATABASE.to_string()]
}

/// Whether a failed connection is worth trying again on the next database.
pub(crate) fn try_next_database(code: Option<&SqlState>) -> bool {
    matches!(
        code,
        Some(c) if *c == SqlState::INVALID_CATALOG_NAME || *c == SqlState::INSUFFICIENT_PRIVILEGE
    )
}

/// Connect with `connect` to each of `candidates` in turn, returning the
/// first connection that succeeds.
///
/// When every database fails, the error reported is the first one: that is
/// the error for `postgres`, the database users expect to be tried, not a
/// confusing one about `template1`.
pub(crate) async fn connect_first<T, F, Fut>(
    params: &ConnectionParams,
    candidates: &[String],
    mut connect: F,
) -> Result<T, String>
where
    F: FnMut(ConnectionParams) -> Fut,
    Fut: Future<Output = Result<T, ConnectError>>,
{
    let mut first_error: Option<String> = None;
    for database in candidates {
        let mut attempt = params.clone();
        attempt.database = (!database.is_empty()).then(|| database.clone());
        match connect(attempt).await {
            Ok(connection) => return Ok(connection),
            Err(error) => {
                let retry = try_next_database(error.code.as_ref());
                first_error.get_or_insert(error.message);
                if !retry {
                    break;
                }
            }
        }
    }
    Err(first_error.unwrap_or_else(|| "No database to connect to".to_string()))
}

/// Open a maintenance connection to the first of `candidates` that accepts
/// it.
///
/// The connection is one-shot (see [`client::oneshot_pool_client`]): it is
/// never pooled and closes when the caller drops it. A pooled connection left
/// idle on `template1` would make every `CREATE DATABASE` in the cluster fail
/// with "source database \"template1\" is being accessed by other users"
/// until the idle pool cleanup ran.
pub(crate) async fn open(
    params: &ConnectionParams,
    candidates: &[String],
) -> Result<deadpool_postgres::Object, String> {
    connect_first(params, candidates, |attempt| async move {
        client::oneshot_pool_client_with_code(&attempt).await
    })
    .await
}

#[cfg(test)]
#[path = "maintenance_tests.rs"]
mod maintenance_tests;

#[cfg(test)]
#[path = "maintenance_live_tests.rs"]
mod maintenance_live_tests;
