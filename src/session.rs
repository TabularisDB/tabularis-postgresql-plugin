//! Connections pinned to a host session (an editor tab).
//!
//! `execute_query_batch` already runs every statement of one batch on a
//! single pooled connection, so `BEGIN … COMMIT` inside a script works.
//! What did not work is the workflow the transaction exists for: run
//! `BEGIN`, inspect, run the changes, verify them, and only then `COMMIT`,
//! each as its own run. Between runs the connection went back to the pool,
//! so the next run could land on a different one and the transaction was
//! stranded.
//!
//! When the host sends a `session_id`, a batch that leaves a transaction
//! open keeps its connection here until the session commits, rolls back,
//! closes, or goes idle. The pool recycles with `RecyclingMethod::Fast`,
//! which resets nothing, so a pinned connection is always rolled back
//! before it goes back to the pool — otherwise the next borrower would
//! inherit the transaction and its locks.
//!
//! Each session has its own lock, held for a whole run, so two overlapping
//! calls for one session run one after the other on the same connection
//! instead of each taking a fresh one.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use deadpool_postgres::Client;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// A pooled client held between batches because the session that owns it
/// left an explicit transaction open.
struct PinnedSession {
    client: Client,
    last_used: Instant,
}

/// A session's pinned connection, if any. Holding the guard serializes runs.
#[derive(Default)]
pub struct Slot(Option<PinnedSession>);

/// A slot dropped while still holding a connection closes it rather than
/// returning it to the pool, where the next borrower would inherit its transaction.
impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(pinned) = self.0.take() {
            drop(Client::take(pinned.client));
        }
    }
}

impl Slot {
    /// Take the pinned connection; the caller must [`Slot::pin`] it again or end its transaction.
    pub fn take(&mut self) -> Option<Client> {
        self.0.take().map(|s| s.client)
    }

    /// Pin `client` until the session ends its transaction.
    pub fn pin(&mut self, client: Client) {
        self.0 = Some(PinnedSession {
            client,
            last_used: Instant::now(),
        });
    }
}

/// A pinned connection holds its transaction's locks until the session ends
/// it. An abandoned session would hold them indefinitely, so one untouched
/// for this long is rolled back and released by the periodic
/// [`sweep_idle`].
const MAX_IDLE: Duration = Duration::from_secs(30 * 60);

type SessionMap = HashMap<String, Arc<Mutex<Slot>>>;

fn sessions() -> &'static Mutex<SessionMap> {
    static SESSIONS: OnceLock<Mutex<SessionMap>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// End the transaction before the client goes back to the pool.
///
/// A failing `ROLLBACK` is only logged: the connection is already unusable
/// and the pool will discard it.
pub async fn rollback_and_release(client: Client) {
    if let Err(e) = client.batch_execute("ROLLBACK").await {
        log::warn!("ROLLBACK while releasing a pinned session failed: {e}");
    }
}

/// Lock `session_id`'s slot, waiting for any run already holding it.
pub async fn lock(session_id: &str) -> OwnedMutexGuard<Slot> {
    let slot = sessions()
        .lock()
        .await
        .entry(session_id.to_string())
        .or_default()
        .clone();
    slot.lock_owned().await
}

/// Roll back and release every session idle past [`MAX_IDLE`], and forget
/// slots nothing holds. A slot in use by a run is skipped.
pub async fn sweep_idle() {
    let mut expired = Vec::new();
    let mut expired_session_ids = Vec::new();
    {
        let now = Instant::now();
        let mut map = sessions().lock().await;
        map.retain(|key, slot| {
            let Ok(mut guard) = slot.try_lock() else {
                return true;
            };
            if guard
                .0
                .as_ref()
                .is_some_and(|s| now.duration_since(s.last_used) > MAX_IDLE)
            {
                expired.extend(guard.take());
                expired_session_ids.push(key.clone());
            }
            // Only the map holds it and nothing is pinned, so nobody can be waiting on it.
            guard.0.is_some() || Arc::strong_count(slot) > 1
        });
    }

    if expired.is_empty() {
        return;
    }
    log::info!(
        "Releasing {} pinned session(s) idle for over {} minutes",
        expired.len(),
        MAX_IDLE.as_secs() / 60
    );
    for client in expired {
        rollback_and_release(client).await;
    }
    // Clear the copy-session query tracker for each swept session (#220 item 5).
    for sid in &expired_session_ids {
        crate::handlers::copy::clear_copy_session_query(sid);
    }
}

/// End the transaction pinned to `session_id` with `statement` (`COMMIT` or
/// `ROLLBACK`), after any run still in flight for it finishes, and release
/// the connection. A session with nothing pinned has no transaction to end.
///
/// A connection whose `COMMIT` or `ROLLBACK` failed is closed rather than
/// returned to the pool. PostgreSQL has ended the transaction anyway (a
/// failed `COMMIT` rolls it back), so the session has none left either way.
pub async fn end_transaction(session_id: &str, statement: &str) -> Result<(), String> {
    let Some(client) = lock(session_id).await.take() else {
        return Ok(());
    };
    match client.batch_execute(statement).await {
        Ok(()) => Ok(()),
        Err(e) => {
            drop(Client::take(client));
            Err(crate::client::format_pg_error(&e))
        }
    }
}

/// Whether `session_id` holds a transaction. A connection is only pinned
/// while its transaction is open, so this is the session's real state once
/// any run in flight has finished.
pub async fn in_transaction(session_id: &str) -> bool {
    // Read without creating a slot for an id the plugin never saw.
    let slot = sessions().lock().await.get(session_id).cloned();
    match slot {
        Some(slot) => slot.lock_owned().await.0.is_some(),
        None => false,
    }
}

/// Roll back and release the connection pinned to `session_id`, if any,
/// after any run still in flight for it finishes.
pub async fn release(session_id: &str) {
    let client = lock(session_id).await.take();
    if let Some(client) = client {
        log::info!("Releasing pinned session {session_id}");
        rollback_and_release(client).await;
    }
}

/// Roll back and release every pinned connection, so shutdown leaves no
/// transaction open on the server. A session a run still holds is skipped
/// rather than waited for; its connection closes with the process.
pub async fn release_all() {
    let mut clients: Vec<Client> = Vec::new();
    let mut session_ids: Vec<String> = Vec::new();
    // A busy slot stays in the map, so the run holding it can still pin into a tracked slot.
    sessions()
        .lock()
        .await
        .retain(|key, slot| match slot.try_lock() {
            Ok(mut guard) => {
                clients.extend(guard.take());
                session_ids.push(key.clone());
                false
            }
            Err(_) => true,
        });

    // Clear the copy-session query tracker for each released session (#220 item 5).
    for sid in &session_ids {
        crate::handlers::copy::clear_copy_session_query(sid);
    }

    if clients.is_empty() {
        return;
    }
    log::info!("Releasing {} pinned session(s)", clients.len());
    for client in clients {
        rollback_and_release(client).await;
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod session_tests;
