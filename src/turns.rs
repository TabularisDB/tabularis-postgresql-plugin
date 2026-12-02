//! Calls of one session run in the order the plugin received them.
//!
//! The general lane serves requests from several workers, so two calls of
//! one session read in order could otherwise reach the session lock in the
//! other order: a `release_session` sent after a query could run before it,
//! and the query would then pin a connection nobody releases. The reader
//! gives each call carrying a `session_id` a turn when it reads it, and the
//! worker waits for that turn before handling the call.
//!
//! Turns are issued in the order calls enter the general lane's FIFO queue,
//! so the call holding the current turn is always taken by a worker before
//! the calls waiting behind it: waiting cannot deadlock the pool.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};
use tokio::sync::Notify;

/// One session's turns: the next one to run, and those that already ran out
/// of order (a call that never waited).
#[derive(Default)]
struct Queue {
    issued: u64,
    next: u64,
    finished: BTreeSet<u64>,
}

fn queues() -> &'static Mutex<HashMap<String, Queue>> {
    static QUEUES: OnceLock<Mutex<HashMap<String, Queue>>> = OnceLock::new();
    QUEUES.get_or_init(Default::default)
}

fn advanced() -> &'static Notify {
    static ADVANCED: OnceLock<Notify> = OnceLock::new();
    ADVANCED.get_or_init(Notify::new)
}

/// A call's place in its session's order. Dropping it lets the next call of
/// the session run.
pub struct Turn {
    session_id: String,
    number: u64,
}

/// Issue the next turn of `session_id`, in the order calls are read.
pub fn issue(session_id: &str) -> Turn {
    let mut queues = queues().lock().unwrap_or_else(|e| e.into_inner());
    let queue = queues.entry(session_id.to_string()).or_default();
    let number = queue.issued;
    queue.issued += 1;
    Turn {
        session_id: session_id.to_string(),
        number,
    }
}

impl Turn {
    /// Wait until every call of the session read before this one finished.
    pub async fn wait(&self) {
        loop {
            let notified = advanced().notified();
            tokio::pin!(notified);
            // Registered before the check, so an advance in between wakes it.
            notified.as_mut().enable();
            if self.is_current() {
                return;
            }
            notified.await;
        }
    }

    fn is_current(&self) -> bool {
        let queues = queues().lock().unwrap_or_else(|e| e.into_inner());
        queues
            .get(&self.session_id)
            .is_none_or(|queue| queue.next == self.number)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut queues = queues().lock().unwrap_or_else(|e| e.into_inner());
        let Some(queue) = queues.get_mut(&self.session_id) else {
            return;
        };
        queue.finished.insert(self.number);
        while queue.finished.remove(&queue.next) {
            queue.next += 1;
        }
        if queue.next == queue.issued {
            queues.remove(&self.session_id);
        }
        drop(queues);
        advanced().notify_waiters();
    }
}

#[cfg(test)]
#[path = "turns_tests.rs"]
mod tests;
