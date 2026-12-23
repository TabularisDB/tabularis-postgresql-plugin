//! Unit tests for `stream.rs`. Sibling test file per repo convention
//! (`.rules/rust.md` #4/#5). `Row` can only come from a live connection, so
//! the framing is tested through `RowChunks`' generic item type, and the
//! deferral slot through `scope`/`enable`/`defer` with an empty row set.

use serde_json::{json, Value};

use super::{defer, defer_items, enable, fill, scope, split, RowChunks, CHUNK_BYTES};

/// Concatenates every chunk `RowChunks` yields.
fn streamed(items: Vec<Value>) -> Vec<u8> {
    RowChunks::new(items, |v: &Value| v.clone())
        .flatten()
        .collect()
}

/// The streamed array must be byte-identical to serializing the same rows
/// as one `Value::Array`, for every shape a cell can take.
#[test]
fn streamed_rows_match_the_tree_serialization() {
    let rows = vec![
        json!([1, null, "x\"y\\z é ☃", 1.5, -9_007_199_254_740_993_i64]),
        json!([2, {"a": [1, {"b": null}], "c": "q\"t"}, "", 0.0, true]),
        json!([3, [1, null, 3], "2024-02-29 12:34:56", "1.10", false]),
    ];
    assert_eq!(
        streamed(rows.clone()),
        serde_json::to_vec(&Value::Array(rows)).unwrap()
    );
}

#[test]
fn an_empty_row_set_streams_as_an_empty_array() {
    assert_eq!(streamed(Vec::new()), b"[]");
}

/// Large enough to need many chunks: still byte-identical, and every chunk
/// but the last reaches the target size, so the writer isn't handed a
/// stream of tiny writes.
#[test]
fn a_large_row_set_streams_in_bounded_chunks_with_the_same_bytes() {
    let rows: Vec<Value> = (0..20_000)
        .map(|n| json!([n, format!("row-{n}"), n % 7 == 0]))
        .collect();
    let chunks: Vec<Vec<u8>> = RowChunks::new(rows.clone(), |v: &Value| v.clone()).collect();
    assert!(
        chunks.len() > 3,
        "expected several chunks, got {}",
        chunks.len()
    );
    for chunk in &chunks[..chunks.len() - 1] {
        assert!(chunk.len() >= CHUNK_BYTES, "short chunk: {}", chunk.len());
        assert!(
            chunk.len() < CHUNK_BYTES + 1024,
            "chunk overshot: {}",
            chunk.len()
        );
    }
    assert_eq!(
        chunks.concat(),
        serde_json::to_vec(&Value::Array(rows)).unwrap()
    );
}

/// Outside a `scope`, or inside one the handler didn't `enable`, rows are
/// handed back to be encoded into the tree.
#[tokio::test]
async fn rows_only_defer_inside_an_enabled_scope() {
    assert!(defer_items(Vec::new(), 0).is_err(), "no scope");

    let (refused, pending) = scope(async { defer_items(Vec::new(), 0).is_err() }).await;
    assert!(refused, "scope without enable");
    assert!(pending.is_none());

    let (placeholder, pending) = scope(async {
        enable();
        defer_items(Vec::new(), 0).expect("enabled scope defers")
    })
    .await;
    assert!(placeholder.is_string());
    assert!(pending.is_some(), "the scope hands the deferred rows back");
}

/// A result below the streaming minimum stays in the tree, so it can go out
/// as an ordinary line.
#[tokio::test]
async fn a_small_result_is_not_deferred() {
    let (refused, pending) = scope(async {
        enable();
        defer(Vec::new()).is_err()
    })
    .await;
    assert!(refused);
    assert!(pending.is_none());
}

/// One request defers at most one result; a second is encoded now.
#[tokio::test]
async fn only_the_first_result_in_a_request_defers() {
    let ((first, second), pending) = scope(async {
        enable();
        (
            defer_items(Vec::new(), 0).is_ok(),
            defer_items(Vec::new(), 0).is_ok(),
        )
    })
    .await;
    assert!(first);
    assert!(!second);
    assert!(pending.is_some());
}

/// Each request's slot is its own: a scope never returns rows another one
/// deferred, even when both run at once.
#[tokio::test]
async fn concurrent_scopes_keep_their_own_rows() {
    let a = scope(async {
        enable();
        let placeholder = defer_items(Vec::new(), 0).unwrap();
        tokio::task::yield_now().await;
        placeholder
    });
    let b = scope(async { defer_items(Vec::new(), 0).is_err() });
    let ((placeholder, a_pending), (b_refused, b_pending)) = tokio::join!(a, b);
    assert!(b_refused, "b never enabled, so it must not see a's state");
    assert!(b_pending.is_none());
    let a_pending = a_pending.expect("a deferred");
    let line = serde_json::to_string(&json!({ "rows": placeholder })).unwrap();
    assert!(
        split(line, a_pending).is_ok(),
        "a's rows belong to a's reply"
    );
}

/// The reply is split right where the placeholder was, so head + streamed
/// rows + tail is the same line as the tree path's.
#[tokio::test]
async fn split_puts_the_rows_where_the_placeholder_was() {
    let (placeholder, pending) = scope(async {
        enable();
        defer_items(Vec::new(), 0).unwrap()
    })
    .await;
    let reply = json!({
        "id": 7,
        "jsonrpc": "2.0",
        "result": {
            "affected_rows": 0,
            "columns": ["id"],
            "pagination": null,
            "rows": placeholder,
            "truncated": false,
        },
    });
    let line = serde_json::to_string(&reply).unwrap();
    let parts = split(line, pending.unwrap())
        .ok()
        .expect("placeholder found once");
    let mut streamed_line = parts.head.into_bytes();
    streamed_line.extend(streamed(Vec::new()));
    streamed_line.extend(parts.tail.into_bytes());

    let mut expected = reply;
    expected["result"]["rows"] = json!([]);
    assert_eq!(streamed_line, serde_json::to_vec(&expected).unwrap());
}

/// A reply that dropped the result (an error, say) has no placeholder, so it
/// can't be split, and must still go out whole.
#[tokio::test]
async fn a_reply_without_the_placeholder_is_not_split() {
    let (_placeholder, pending) = scope(async {
        enable();
        defer_items(Vec::new(), 0).unwrap()
    })
    .await;
    let line = r#"{"error":"boom","in_transaction":false}"#.to_string();
    let (line, _pending) = split(line, pending.unwrap())
        .err()
        .expect("nothing to split");
    assert_eq!(line, r#"{"error":"boom","in_transaction":false}"#);
}

/// `fill` turns the placeholder back into an ordinary array, wherever in
/// the reply it ended up.
#[tokio::test]
async fn fill_replaces_the_placeholder_in_place() {
    let (placeholder, pending) = scope(async {
        enable();
        defer_items(Vec::new(), 0).unwrap()
    })
    .await;
    let mut reply = json!({ "result": { "result": { "rows": placeholder } } });
    fill(&mut reply, pending.unwrap());
    assert_eq!(reply, json!({ "result": { "result": { "rows": [] } } }));
}

mod writer {
    use tokio::sync::mpsc;

    use super::super::{run_writer, Piece, Reply};

    /// A streamed reply whose pieces are all ready, ending properly.
    fn streamed(pieces: &[&str]) -> Reply {
        let (tx, rx) = mpsc::channel(pieces.len() + 1);
        for piece in pieces {
            tx.try_send(Piece::Bytes(piece.as_bytes().to_vec()))
                .unwrap();
        }
        tx.try_send(Piece::End).unwrap();
        Reply::Streamed(rx)
    }

    async fn written(replies: Vec<Reply>) -> String {
        let (tx, rx) = mpsc::unbounded_channel();
        for reply in replies {
            tx.send(reply).unwrap();
        }
        drop(tx);
        let mut out = Vec::new();
        run_writer(rx, &mut out).await;
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn each_reply_is_one_line_and_a_stream_is_written_whole() {
        let out = written(vec![
            Reply::Line("a".into()),
            streamed(&["{\"rows\":", "[1,2]", "}"]),
        ])
        .await;
        assert_eq!(out, "a\n{\"rows\":[1,2]}\n");
    }

    /// Finished lines queued behind a stream that hasn't started go first;
    /// streams keep their own order.
    #[tokio::test]
    async fn queued_lines_go_before_streams_that_have_not_started() {
        let out = written(vec![
            streamed(&["big1"]),
            Reply::Line("ping".into()),
            streamed(&["big2"]),
            Reply::Line("small".into()),
        ])
        .await;
        assert_eq!(out, "ping\nsmall\nbig1\nbig2\n");
    }

    /// A line that arrives while a stream is mid-line waits for it to end,
    /// so it is never spliced into the middle.
    #[tokio::test]
    async fn a_line_never_lands_inside_a_stream() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (pieces_tx, pieces_rx) = mpsc::channel(4);
        tx.send(Reply::Streamed(pieces_rx)).unwrap();
        let mut out = Vec::new();
        let writer = run_writer(rx, &mut out);
        let feed = async {
            pieces_tx.send(Piece::Bytes(b"[1,".to_vec())).await.unwrap();
            tokio::task::yield_now().await;
            tx.send(Reply::Line("ping".into())).unwrap();
            tokio::task::yield_now().await;
            pieces_tx.send(Piece::Bytes(b"2]".to_vec())).await.unwrap();
            pieces_tx.send(Piece::End).await.unwrap();
            drop(tx);
        };
        tokio::join!(writer, feed);
        assert_eq!(String::from_utf8(out).unwrap(), "[1,2]\nping\n");
    }

    /// A stream cut off before `End` (its worker aborted at shutdown) gets
    /// no newline, and nothing is written after it on the same line.
    #[tokio::test]
    async fn a_stream_cut_short_ends_the_output_without_a_newline() {
        let (cut_tx, cut_rx) = mpsc::channel(2);
        cut_tx
            .try_send(Piece::Bytes(b"{\"rows\":[1".to_vec()))
            .unwrap();
        drop(cut_tx);
        let out = written(vec![Reply::Streamed(cut_rx), streamed(&["after"])]).await;
        assert_eq!(out, "{\"rows\":[1");
    }
}
