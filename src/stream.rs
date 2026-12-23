//! Streams a large result's rows to stdout as they are encoded, instead of
//! building them as one `serde_json::Value` tree and one `String` first
//! (#259).
//!
//! The rows are still read in full before anything is written, so a query
//! that fails still fails before its reply starts, and the pooler, `25P02`
//! and cancellation paths are unchanged. Only the encoding moves:
//!
//! 1. For a result with no limit, `exec_query_on_client` hands the decoded
//!    `Vec<Row>` to [`defer`], which keeps it and returns a placeholder
//!    string to put where the `rows` array goes. Every layer above carries
//!    the result as a `Value`, as before.
//! 2. The worker serializes the reply, [`split`]s the line at the
//!    placeholder, and writes the head, then the rows in [`CHUNK_BYTES`]
//!    chunks ([`encode_array`], each row freed once encoded), then the tail.
//!
//! A row is encoded as `serde_json::to_writer` of the same `Value::Array`
//! that the tree path builds with `extract_value`, so the bytes on the wire
//! don't change.
//!
//! The worker opens a [`scope`] around every request, but rows only defer
//! once the handler has called [`enable`], which only `execute_query` does,
//! and only once per request. Everything else (`explain_query` reading its
//! own rows back, a batch with several results, `handle_line` called outside
//! the worker) encodes into the tree as before.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

use std::collections::VecDeque;

use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_postgres::Row;

use crate::extract::extract_value;

/// Target size of one streamed chunk: a rounding error next to a large
/// result, but a 100k-row result is still only a few hundred writes.
pub const CHUNK_BYTES: usize = 64 * 1024;

/// Chunks a reply may have queued ahead of the writer, so a streamed reply
/// holds at most about `CHUNK_BYTES` times this encoded at once.
pub const CHUNK_QUEUE: usize = 4;

/// Fewest rows worth streaming. A smaller result stays an ordinary line: it
/// costs little as a tree, and as a line it can go ahead of a large result
/// still waiting to stream, instead of queuing behind it.
pub const MIN_STREAMED_ROWS: usize = 1_000;

tokio::task_local! {
    /// The current request's deferral state. Task-local, so a request on
    /// another worker can never see or take its rows.
    static PENDING: RefCell<Slot>;
}

enum Slot {
    /// The handler hasn't opted in: encode rows into the tree.
    Off,
    /// The handler opted in and nothing has deferred yet.
    Ready,
    Deferred(PendingRows),
}

/// Rows read for a reply but not encoded yet, and the placeholder string
/// that stands in for their array in the reply.
pub struct PendingRows {
    placeholder: String,
    rows: Vec<Row>,
}

/// Runs a request's handler with room to defer one result's rows, and
/// returns them alongside the reply.
pub async fn scope<F: std::future::Future>(fut: F) -> (F::Output, Option<PendingRows>) {
    PENDING
        .scope(RefCell::new(Slot::Off), async move {
            let out = fut.await;
            let pending = PENDING.with(|slot| match slot.replace(Slot::Off) {
                Slot::Deferred(pending) => Some(pending),
                Slot::Off | Slot::Ready => None,
            });
            (out, pending)
        })
        .await
}

/// Lets this request defer one result's rows. A no-op outside [`scope`].
pub fn enable() {
    let _ = PENDING.try_with(|slot| {
        let mut slot = slot.borrow_mut();
        if matches!(*slot, Slot::Off) {
            *slot = Slot::Ready;
        }
    });
}

/// Keeps `rows` for the writer to encode, when there are at least
/// [`MIN_STREAMED_ROWS`], this request has called [`enable`], and nothing in
/// it has deferred yet. Returns the placeholder to put where the rows array
/// goes, or gives `rows` back to be encoded now.
pub fn defer(rows: Vec<Row>) -> Result<Value, Vec<Row>> {
    defer_items(rows, MIN_STREAMED_ROWS)
}

fn defer_items(rows: Vec<Row>, min_rows: usize) -> Result<Value, Vec<Row>> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let ready = PENDING
        .try_with(|slot| matches!(*slot.borrow(), Slot::Ready))
        .unwrap_or(false);
    if !ready || rows.len() < min_rows {
        return Err(rows);
    }
    // PostgreSQL text can't contain NUL, so no column name, value or message
    // in the reply can spell this out; the serial keeps it unique.
    let placeholder = format!(
        "\u{0}pending-rows:{}\u{0}",
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    PENDING.with(|slot| {
        slot.replace(Slot::Deferred(PendingRows {
            placeholder: placeholder.clone(),
            rows,
        }))
    });
    Ok(Value::String(placeholder))
}

/// One row as the tree path encodes it: a `Value::Array` of `extract_value`.
pub fn row_value(row: &Row) -> Value {
    Value::Array(
        (0..row.columns().len())
            .map(|i| extract_value(row, i))
            .collect(),
    )
}

/// A serialized reply split around its pending rows.
pub struct Split {
    pub head: String,
    pub rows: Vec<Row>,
    pub tail: String,
}

/// Splits the serialized reply `line` at `pending`'s placeholder, or hands
/// both back when it isn't there exactly once (an error reply dropped the
/// result, say), so the caller can [`fill`] the reply instead.
pub fn split(line: String, pending: PendingRows) -> Result<Split, (String, PendingRows)> {
    let quoted = serde_json::to_string(&pending.placeholder).expect("a string serializes");
    let mut found = line.match_indices(&quoted);
    let (Some((at, _)), None) = (found.next(), found.next()) else {
        return Err((line, pending));
    };
    let tail = line[at + quoted.len()..].to_string();
    let mut head = line;
    head.truncate(at);
    Ok(Split {
        head,
        rows: pending.rows,
        tail,
    })
}

/// Puts `pending`'s rows into `reply` as an ordinary array, where its
/// placeholder is. The fallback when the reply can't be [`split`].
pub fn fill(reply: &mut Value, pending: PendingRows) {
    fn find<'a>(value: &'a mut Value, placeholder: &str) -> Option<&'a mut Value> {
        match value {
            Value::String(s) if s == placeholder => Some(value),
            Value::Array(items) => items.iter_mut().find_map(|v| find(v, placeholder)),
            Value::Object(map) => map.values_mut().find_map(|v| find(v, placeholder)),
            _ => None,
        }
    }
    if let Some(slot) = find(reply, &pending.placeholder) {
        *slot = Value::Array(pending.rows.iter().map(row_value).collect());
    }
}

/// Encodes items as a JSON array, `[` through `]`, yielding chunks of about
/// [`CHUNK_BYTES`]. Each item is dropped once encoded, so the decoded rows
/// shrink as the reply is written. Generic over the item so the framing is
/// testable without a live `Row`; the worker uses it with [`row_value`].
pub struct RowChunks<T, F> {
    items: std::vec::IntoIter<T>,
    encode: F,
    started: bool,
    done: bool,
}

impl<T, F: FnMut(&T) -> Value> RowChunks<T, F> {
    pub fn new(items: Vec<T>, encode: F) -> Self {
        Self {
            items: items.into_iter(),
            encode,
            started: false,
            done: false,
        }
    }

    fn push(&mut self, buf: &mut Vec<u8>, item: T) {
        serde_json::to_writer(&mut *buf, &(self.encode)(&item)).expect("a Value serializes");
    }
}

impl<T, F: FnMut(&T) -> Value> Iterator for RowChunks<T, F> {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        if self.done {
            return None;
        }
        let mut buf = Vec::with_capacity(CHUNK_BYTES + CHUNK_BYTES / 4);
        if !self.started {
            self.started = true;
            buf.push(b'[');
            if let Some(item) = self.items.next() {
                self.push(&mut buf, item);
            }
        }
        while buf.len() < CHUNK_BYTES {
            let Some(item) = self.items.next() else {
                buf.push(b']');
                self.done = true;
                break;
            };
            buf.push(b',');
            self.push(&mut buf, item);
        }
        Some(buf)
    }
}

/// A reply on its way to the writer.
pub enum Reply {
    /// The whole line, without its newline.
    Line(String),
    /// A line written in pieces, without its newline: the writer writes each
    /// [`Piece::Bytes`] as it arrives, and ends the line at [`Piece::End`].
    Streamed(mpsc::Receiver<Piece>),
}

/// Part of a streamed reply.
pub enum Piece {
    Bytes(Vec<u8>),
    /// The line is complete. A channel that closes without this was cut
    /// short, so the writer must not end the line as if it were whole.
    End,
}

/// A reply ready to send: the line, or a streamed line and the rows still
/// to encode into it.
pub enum Prepared {
    Line(String),
    Streamed(Split),
}

/// Runs one request line, or `None` for a notification.
pub async fn handle(line: &str) -> Option<Prepared> {
    let (response, pending) = scope(crate::rpc::handle_line(line)).await;
    let mut response = response?;
    let Some(pending) = pending else {
        return Some(Prepared::Line(to_line(&response)));
    };
    let unsplit = match serde_json::to_string(&response) {
        Ok(line) => split(line, pending),
        Err(_) => Err((String::new(), pending)),
    };
    match unsplit {
        Ok(parts) => Some(Prepared::Streamed(parts)),
        Err((_, pending)) => {
            fill(&mut response, pending);
            Some(Prepared::Line(to_line(&response)))
        }
    }
}

/// Sends a streamed reply's head, rows and tail through `tx`, encoding the
/// rows chunk by chunk. Runs in the worker that handled the request, so the
/// shutdown drain (#155) bounds and aborts it like the rest of the request.
/// `false` once the writer has gone.
pub async fn send(parts: Split, tx: mpsc::Sender<Piece>) -> bool {
    let Split { head, rows, tail } = parts;
    if tx.send(Piece::Bytes(head.into_bytes())).await.is_err() {
        return false;
    }
    for chunk in RowChunks::new(rows, row_value) {
        if tx.send(Piece::Bytes(chunk)).await.is_err() {
            return false;
        }
    }
    tx.send(Piece::Bytes(tail.into_bytes())).await.is_ok() && tx.send(Piece::End).await.is_ok()
}

/// Writes replies to `out` one at a time, so lines never interleave: a
/// streamed reply is drained to its end before anything else is written.
///
/// Small replies jump the queue: before a streamed reply starts, every
/// finished line already waiting is written first, so a `ping` or a small
/// query doesn't wait behind a large result that was queued ahead of it.
/// Once a streamed reply has started, what arrives meanwhile waits for its
/// line to end; that's bounded by encoding and writing rows already in
/// memory, never by the database. Streamed replies keep their order among
/// themselves.
///
/// A streamed reply whose worker stopped before [`Piece::End`] (aborted by
/// the shutdown drain, #155) leaves a partial line, so the writer stops
/// there instead of writing a newline that would make it look whole, or
/// putting another reply after it on the same line. The host is gone by
/// then: the drain only runs after stdin closes.
pub async fn run_writer<W: AsyncWrite + Unpin>(
    mut replies: mpsc::UnboundedReceiver<Reply>,
    mut out: W,
) {
    // Streamed replies set aside while finished lines go first.
    let mut streams: VecDeque<mpsc::Receiver<Piece>> = VecDeque::new();
    loop {
        // Everything already queued: write the lines, keep the streams.
        while let Ok(reply) = replies.try_recv() {
            match reply {
                Reply::Line(body) => {
                    if !write_line(&mut out, body).await {
                        return;
                    }
                }
                Reply::Streamed(pieces) => streams.push_back(pieces),
            }
        }
        let next = match streams.pop_front() {
            Some(pieces) => Reply::Streamed(pieces),
            None => match replies.recv().await {
                Some(reply) => reply,
                None => return,
            },
        };
        let complete = match next {
            Reply::Line(body) => write_line(&mut out, body).await,
            Reply::Streamed(mut pieces) => loop {
                match pieces.recv().await {
                    Some(Piece::Bytes(bytes)) => {
                        if out.write_all(&bytes).await.is_err() {
                            break false;
                        }
                    }
                    Some(Piece::End) => break out.write_all(b"\n").await.is_ok(),
                    None => break false,
                }
            },
        };
        if !complete {
            return;
        }
        let _ = out.flush().await;
    }
}

async fn write_line<W: AsyncWrite + Unpin>(out: &mut W, mut body: String) -> bool {
    body.push('\n');
    let written = out.write_all(body.as_bytes()).await.is_ok();
    let _ = out.flush().await;
    written
}

/// The response as one line, or a `-32603` line if it can't be serialized.
fn to_line(response: &Value) -> String {
    serde_json::to_string(response).unwrap_or_else(|err| {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"error\":{{\"code\":-32603,\"message\":\"serialization failed: {err}\"}},\"id\":null}}"
        )
    })
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod stream_tests;
