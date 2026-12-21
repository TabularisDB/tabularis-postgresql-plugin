//! Unit tests for `query.rs`'s pure statement-classification functions.
//! Sibling test file per repo convention (`.rules/rust.md` #4/#5) — loaded
//! via `#[cfg(test)] #[path = "query_tests.rs"] mod query_tests;`.
//!
//! `exec_query_on_client` itself takes a live `deadpool_postgres::Object`,
//! which can only be constructed against a real connection — that
//! end-to-end path (including the actual #70 repro, `SHOW search_path`
//! with a `limit` param) is covered by
//! `tests/live_db.rs::show_command_with_a_limit_param_does_not_error`.
//! These tests exercise the pure classification logic that decides whether
//! pagination is applied to a statement.

use super::{
    build_search_path_sql, error_aborts_open_txn_inner, in_transaction_after_outcome,
    manual_commit_without_session, raw_explain_output, reads_only, returns_result_set,
    sets_session_local_state, should_resolve_origins, should_short_circuit_on_prepare_err,
    starts_manual_transaction, strip_leading_sql_comments, supports_trailing_limit_clause,
    transaction_effect, travels_with_search_path, OpenTransaction, TabSession, TransactionEffect,
    PREPEND_SEARCH_PATH_SQL,
};
use crate::models::ConnectionParams;

#[test]
fn strip_leading_sql_comments_skips_line_comments() {
    assert_eq!(
        strip_leading_sql_comments("-- a comment\nSELECT 1"),
        "SELECT 1"
    );
}

#[test]
fn strip_leading_sql_comments_skips_block_comments() {
    assert_eq!(
        strip_leading_sql_comments("/* a comment */ SELECT 1"),
        "SELECT 1"
    );
}

#[test]
fn strip_leading_sql_comments_skips_multiple_mixed_comments() {
    assert_eq!(
        strip_leading_sql_comments("-- one\n/* two */\n-- three\nSELECT 1"),
        "SELECT 1"
    );
}

#[test]
fn strip_leading_sql_comments_leaves_uncommented_query_untouched() {
    assert_eq!(strip_leading_sql_comments("SELECT 1"), "SELECT 1");
}

#[test]
fn strip_leading_sql_comments_returns_empty_for_an_unterminated_comment() {
    assert_eq!(strip_leading_sql_comments("-- no newline"), "");
    assert_eq!(strip_leading_sql_comments("/* no close"), "");
}

#[test]
fn returns_result_set_recognizes_every_row_producing_statement_type() {
    for stmt in [
        "SELECT 1",
        "WITH t AS (SELECT 1) SELECT * FROM t",
        "SHOW search_path",
        "EXPLAIN SELECT 1",
        "DESCRIBE foo",
        "VALUES (1)",
        "TABLE foo",
        "PRAGMA foo",
        "CALL foo()",
    ] {
        assert!(
            returns_result_set(stmt),
            "expected {stmt:?} to return a result set"
        );
    }
}

#[test]
fn returns_result_set_rejects_mutation_statements() {
    for stmt in [
        "INSERT INTO t VALUES (1)",
        "UPDATE t SET x = 1",
        "DELETE FROM t",
    ] {
        assert!(
            !returns_result_set(stmt),
            "expected {stmt:?} to not return a result set"
        );
    }
}

#[test]
fn returns_result_set_sees_through_leading_comments() {
    // #70's underlying gap: before this fix, a comment-headed row-producing
    // statement was misclassified as non-result-set-bearing (since the raw
    // trim_start() left "-- ..." at the front), routing it through
    // `execute()` and silently discarding the actual row data.
    assert!(returns_result_set("-- note\nSELECT 1"));
    assert!(returns_result_set("-- note\nSHOW search_path"));
}

#[test]
fn supports_trailing_limit_clause_accepts_statements_verified_against_live_postgres() {
    // Verified directly against a live PostgreSQL instance: these statement
    // types all accept a trailing `LIMIT`/`OFFSET` clause.
    for stmt in [
        "SELECT 1",
        "select 1",
        "-- note\nSELECT 1",
        "WITH t AS (SELECT 1) SELECT * FROM t",
        "VALUES (1)",
        "TABLE foo",
        "EXPLAIN SELECT 1",
    ] {
        assert!(
            supports_trailing_limit_clause(stmt),
            "expected {stmt:?} to accept a trailing LIMIT clause"
        );
    }
}

#[test]
fn supports_trailing_limit_clause_rejects_statements_verified_against_live_postgres() {
    // The core of #70: SHOW and CALL return a result set
    // (returns_result_set == true) but PostgreSQL rejects a trailing LIMIT
    // after either with "syntax error at or near LIMIT" — verified directly
    // against a live instance. Only these two should skip SQL pagination
    // and fall back to capping rows client-side instead.
    for stmt in ["SHOW search_path", "CALL foo()"] {
        assert!(
            !supports_trailing_limit_clause(stmt),
            "expected {stmt:?} to reject a trailing LIMIT clause"
        );
    }
}

#[test]
fn supports_trailing_limit_clause_does_not_silently_disable_cte_pagination() {
    // Regression guard: an earlier version of this fix matched the builtin
    // driver's narrower `is_select_query` (literal SELECT prefix only),
    // which routed WITH/VALUES/TABLE/EXPLAIN through client-side capping
    // instead of real SQL pagination — silently breaking page 2+ for a
    // paginated CTE even though `WITH ... SELECT ... LIMIT n OFFSET m` is
    // valid PostgreSQL syntax. This must stay true.
    assert!(supports_trailing_limit_clause(
        "WITH t AS (SELECT 1) SELECT * FROM t"
    ));
}

#[test]
fn only_read_only_ctes_support_sql_pagination() {
    for sql in [
        "WITH RECURSIVE seq(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM seq WHERE n<3) TABLE seq",
        r#"WITH "update" AS NOT MATERIALIZED (SELECT $q$), UPDATE ($q$), b AS (TABLE "update") SELECT * FROM b"#,
        "WITH a AS (WITH b AS (SELECT ((1))) TABLE b) /* /*nested*/ ) */ VALUES ('DELETE')",
        "WITH a AS (SELECT 1) -- INSERT\n SELECT * FROM a;",
        "/* outer /* inner */ SELECT */ WITH a$b AS ((SELECT 1)) TABLE a$b",
        r"WITH a AS (SELECT E'can\'t ) DELETE') TABLE a",
    ] {
        assert!(supports_trailing_limit_clause(sql), "{sql}");
    }
    for sql in [
        "WITH a AS (VALUES (1)) INSERT INTO t SELECT * FROM a ON CONFLICT DO NOTHING RETURNING id",
        "WITH a AS (VALUES (1)), b AS (UPDATE t SET n=n+1 RETURNING n) TABLE b",
        "WITH a AS (DELETE FROM t RETURNING id) SELECT * FROM a",
        "WITH a AS (SELECT 1) MERGE INTO t USING a ON false WHEN NOT MATCHED THEN DO NOTHING",
        "WITH a AS (SELECT 1) SELECT * INTO new_table FROM a",
        "WITH a AS (SELECT (1) SELECT * FROM a",
        "WITH a AS (unknown command) SELECT * FROM a",
        "WITH RECURSIVE a(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM a WHERE n<3) SEARCH DEPTH FIRST BY n SET ord TABLE a",
        "WITH a AS (SELECT 1) SELECT 'unterminated",
        r"WITH a AS (SELECT 'ambiguous\') TABLE a",
        "WITH a AS (SELECT 1) TABLE a /* unterminated",
        "WITH a AS (WITH b AS (DELETE FROM t RETURNING id) TABLE b) SELECT * FROM a",
        "WITH a AS (SELECT 1) TABLE a; DELETE FROM t",
    ] {
        assert!(!supports_trailing_limit_clause(sql), "{sql}");
    }
}

#[test]
fn raw_explain_output_matches_the_host_adapters_raw_shape() {
    // #89: the host's plugin adapter (tabularis plugins/driver.rs) only
    // classifies a response as ExplainQueryOutput::Raw when it finds
    // engine/format/payload as strings via .as_str() — anything else
    // (including the bare EXPLAIN JSON this plugin used to return) falls
    // through to the parsed-plan path instead.
    let plan = serde_json::json!([{"Plan": {"Node Type": "Seq Scan"}}]);
    let wire = raw_explain_output(&plan, "SELECT 1");

    let obj = wire.as_object().expect("must be a JSON object");
    assert_eq!(
        obj.get("engine").and_then(serde_json::Value::as_str),
        Some("postgres")
    );
    assert_eq!(
        obj.get("format").and_then(serde_json::Value::as_str),
        Some("postgres-json")
    );
    assert_eq!(
        obj.get("original_query")
            .and_then(serde_json::Value::as_str),
        Some("SELECT 1")
    );

    // payload must be the JSON *stringified*, not the live JSON value — the
    // host adapter reads it with object.get("payload")?.as_str(), which
    // returns None (not an error) for a JSON object/array, silently
    // dropping this plugin's output into the Plan fallback path instead.
    let payload = obj
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .expect("payload must be a JSON string, not a nested object/array");
    let reparsed: serde_json::Value =
        serde_json::from_str(payload).expect("payload must be valid JSON once parsed");
    assert_eq!(reparsed, plan);
}

#[test]
fn raw_explain_output_payload_is_not_the_live_json_value() {
    let plan = serde_json::json!({"Node Type": "Index Scan"});
    let wire = raw_explain_output(&plan, "SELECT * FROM t WHERE id = 1");
    let payload_value = wire.get("payload").unwrap();
    assert!(
        payload_value.is_string(),
        "payload must be Value::String, got {payload_value:?}"
    );
}

#[test]
fn transaction_effect_detects_opening_statements() {
    for query in [
        "BEGIN",
        "begin;",
        "BEGIN TRANSACTION",
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
        "START TRANSACTION",
        "start transaction read write",
    ] {
        assert_eq!(
            transaction_effect(query),
            TransactionEffect::Opens,
            "{query} should open a transaction"
        );
    }
}

#[test]
fn transaction_effect_detects_closing_statements() {
    for query in ["COMMIT", "commit;", "ROLLBACK", "END", "END TRANSACTION"] {
        assert_eq!(
            transaction_effect(query),
            TransactionEffect::Closes,
            "{query} should close the transaction"
        );
    }
}

#[test]
fn transaction_effect_ignores_savepoint_rollback() {
    // Unwinding to a savepoint leaves the transaction open, so the
    // connection must stay pinned to the session.
    assert_eq!(
        transaction_effect("ROLLBACK TO SAVEPOINT before_update"),
        TransactionEffect::None
    );
    assert_eq!(
        transaction_effect("ROLLBACK TO before_update"),
        TransactionEffect::None
    );
}

#[test]
fn transaction_effect_detects_chained_and_two_phase_statements() {
    for query in [
        "COMMIT AND CHAIN",
        "commit work and chain",
        "ROLLBACK AND CHAIN",
        "ABORT AND CHAIN",
    ] {
        assert_eq!(
            transaction_effect(query),
            TransactionEffect::Chains,
            "{query}"
        );
    }
    for query in ["COMMIT AND NO CHAIN", "ABORT", "PREPARE TRANSACTION 'tx1'"] {
        assert_eq!(
            transaction_effect(query),
            TransactionEffect::Closes,
            "{query}"
        );
    }
    // Two-phase commit runs outside a transaction block and never touches the session's.
    for query in ["COMMIT PREPARED 'tx1'", "ROLLBACK PREPARED 'tx1'"] {
        assert_eq!(
            transaction_effect(query),
            TransactionEffect::None,
            "{query}"
        );
    }
}

#[test]
fn in_transaction_after_treats_a_failed_commit_as_closing() {
    use TransactionEffect::*;
    // A COMMIT failing on a deferred constraint has already ended the transaction server-side.
    assert!(!Closes.in_transaction_after(false, true));
    assert!(!Chains.in_transaction_after(false, true));
    assert!(Chains.in_transaction_after(true, true));
    assert!(Chains.in_transaction_after(true, false));
    assert!(Opens.in_transaction_after(true, false));
    // A failed BEGIN or ordinary statement leaves the state as it was.
    assert!(!Opens.in_transaction_after(false, false));
    assert!(None.in_transaction_after(false, true));
    assert!(!None.in_transaction_after(true, false));
}

#[test]
fn should_short_circuit_on_prepare_err_gates_on_in_transaction() {
    // #170: a failed pre-resolve `prepare` short-circuits only when it ran
    // inside an open transaction (the swallow would otherwise cascade into a
    // 25P02). Outside a transaction the swallow is preserved — a 42P05 on a
    // real PgBouncer bare batch is recoverable because `query_typed`'s
    // unnamed protocol can still succeed (#174's `session_state_set` path).
    assert!(
        should_short_circuit_on_prepare_err(true),
        "inside an open transaction → short-circuit (ROLLBACK + surface the real error)"
    );
    assert!(
        !should_short_circuit_on_prepare_err(false),
        "outside a transaction → preserve the recoverable swallow"
    );
}

#[test]
fn in_transaction_after_outcome_forces_false_when_txn_aborted() {
    use TransactionEffect::*;
    // #170: when the handler short-circuited (ROLLBACK'd the aborted
    // transaction), force `in_transaction=false` regardless of the statement's
    // `transaction_effect` or prior state — the connection must not be
    // re-pinned as if its (now-dead) transaction were still open.
    for effect in [Opens, Closes, Chains, None] {
        for succeeded in [true, false] {
            for before in [true, false] {
                assert!(
                    !in_transaction_after_outcome(effect, succeeded, before, true),
                    "txn_aborted=true forces false: effect={effect:?}, succeeded={succeeded}, before={before}"
                );
            }
        }
    }
    // Without the abort signal, defer to the normal state machine (proven by
    // `in_transaction_after_treats_a_failed_commit_as_closing` above); spot-
    // check a couple of representative cases here.
    assert!(
        in_transaction_after_outcome(Opens, true, false, false),
        "a successful BEGIN opens a transaction"
    );
    assert!(
        !in_transaction_after_outcome(Closes, false, true, false),
        "a failed COMMIT still closes"
    );
    assert!(
        in_transaction_after_outcome(None, false, true, false),
        "a failed ordinary statement keeps the prior open state (the pre-#170 behavior)"
    );
}

#[test]
fn error_aborts_open_txn_inner_truth_table() {
    // #181: the pure inner classification. A server DbError (any ERROR-class
    // response — WARNING/NOTICE never arrive as a query `Error`, they're
    // out-of-band `AsyncMessage::Notice`) always aborts an open transaction
    // block. A non-DbError (transport/timeout) conservatively assumes aborted
    // when `in_transaction` (server verdict unknown — prefer ending the txn
    // over poisoning the pool). When not `in_transaction`, nothing to abort.
    assert!(
        error_aborts_open_txn_inner(/* is_db_error */ true, /* in_transaction */ true),
        "a server DbError inside an open txn aborts it"
    );
    assert!(
        !error_aborts_open_txn_inner(true, false),
        "a server DbError outside a transaction has nothing to abort"
    );
    assert!(
        error_aborts_open_txn_inner(false, true),
        "a non-DbError (transport/timeout) inside an open txn conservatively aborts"
    );
    assert!(
        !error_aborts_open_txn_inner(false, false),
        "a non-DbError outside a transaction has nothing to abort"
    );
}

#[test]
fn error_aborted_open_txn_timeout_error_conservative() {
    // #181: exercise the real `error_aborted_open_txn` on a constructible
    // non-DbError (`__private_api_timeout` is the one public constructor for a
    // tokio_postgres::Error that doesn't carry a DbError). This confirms the
    // outer fn delegates to the inner and that the conservative `true` for
    // non-DbError fires inside a transaction, `false` outside.
    let timeout_err = tokio_postgres::Error::__private_api_timeout();
    assert!(
        super::error_aborted_open_txn(&timeout_err, true),
        "a timeout error inside an open txn is conservatively treated as aborting it"
    );
    assert!(
        !super::error_aborted_open_txn(&timeout_err, false),
        "a timeout error outside a transaction has nothing to abort"
    );
    // The error must NOT carry a DbError (that's the whole point of using
    // __private_api_timeout as the test fixture — it's a non-DbError).
    assert!(
        timeout_err.as_db_error().is_none(),
        "the timeout test fixture must be a non-DbError (else the test isn't exercising the conservative path)"
    );
}

#[test]
fn transaction_effect_reads_optional_noise_words_and_inner_comments() {
    for (query, effect) in [
        ("ROLLBACK WORK TO SAVEPOINT sp1", TransactionEffect::None),
        (
            "ROLLBACK TRANSACTION TO SAVEPOINT sp1",
            TransactionEffect::None,
        ),
        ("COMMIT WORK", TransactionEffect::Closes),
        (
            "COMMIT -- and chain later if needed",
            TransactionEffect::Closes,
        ),
        ("COMMIT /* and chain */", TransactionEffect::Closes),
        ("START /* explicit */ TRANSACTION", TransactionEffect::Opens),
        (
            "COMMIT /* outer /* nested */ still comment */ AND CHAIN",
            TransactionEffect::Chains,
        ),
        (
            "ROLLBACK TRANSACTION AND NO CHAIN",
            TransactionEffect::Closes,
        ),
        ("PREPARE TRANSACTION 'and chain'", TransactionEffect::Closes),
    ] {
        assert_eq!(transaction_effect(query), effect, "{query}");
    }
}

#[test]
fn transaction_effect_ignores_ordinary_statements() {
    for query in [
        "SELECT 1",
        "UPDATE t SET a = 1",
        "SAVEPOINT before_update",
        // `BEGIN` appearing as data, not as the leading keyword.
        "SELECT 'BEGIN' AS word",
        "INSERT INTO log (msg) VALUES ('COMMIT')",
    ] {
        assert_eq!(
            transaction_effect(query),
            TransactionEffect::None,
            "{query} should not change the transaction state"
        );
    }
}

#[test]
fn transaction_effect_sees_through_leading_comments() {
    assert_eq!(
        transaction_effect("-- start the transaction\nBEGIN"),
        TransactionEffect::Opens
    );
    assert_eq!(
        transaction_effect("/* done */ COMMIT"),
        TransactionEffect::Closes
    );
}

#[test]
fn transaction_effect_handles_empty_input() {
    assert_eq!(transaction_effect(""), TransactionEffect::None);
    assert_eq!(transaction_effect("   \n"), TransactionEffect::None);
    assert_eq!(
        transaction_effect("-- only a comment"),
        TransactionEffect::None
    );
}

#[test]
fn transaction_effect_does_not_match_plpgsql_block_bodies() {
    // A PL/pgSQL `BEGIN … END` arrives inside a DO or CREATE FUNCTION
    // statement, whose leading keyword is neither, so the block body cannot
    // be mistaken for transaction control.
    assert_eq!(
        transaction_effect("DO $$ BEGIN RAISE NOTICE 'hi'; END $$"),
        TransactionEffect::None
    );
}

#[test]
fn build_search_path_sql_prepends_onto_existing_path() {
    // The selected schema resolves first; the connection's real path is kept
    // as fallback so queries against other schemas still resolve (#51).
    assert_eq!(
        build_search_path_sql("analyst", "\"$user\", public", false),
        "SET search_path TO \"analyst\", \"$user\", public"
    );
}

#[test]
fn build_search_path_sql_emits_only_schema_when_current_is_empty() {
    assert_eq!(
        build_search_path_sql("analyst", "", false),
        "SET search_path TO \"analyst\""
    );
}

#[test]
fn build_search_path_sql_emits_only_schema_when_current_is_whitespace() {
    assert_eq!(
        build_search_path_sql("analyst", "   ", false),
        "SET search_path TO \"analyst\""
    );
}

#[test]
fn build_search_path_sql_preserves_user_placeholder_verbatim() {
    // `current_setting('search_path')` returns `"$user"` double-quoted, and
    // PostgreSQL accepts that form back as the placeholder (probed against a
    // live database). The helper must not unquote it — unquoted `$user` is a
    // syntax error in `SET search_path TO`.
    assert_eq!(
        build_search_path_sql("analyst", "\"$user\", public", false),
        "SET search_path TO \"analyst\", \"$user\", public"
    );
}

#[test]
fn build_search_path_sql_quotes_schema_with_special_characters() {
    // A schema name needing quoting is escaped via `quote_identifier`, not
    // emitted raw.
    assert_eq!(
        build_search_path_sql("a\"b", "public", false),
        "SET search_path TO \"a\"\"b\", public"
    );
}

// `local: true` selects `SET LOCAL` (transaction-scoped) over `SET`
// (session-scoped). The pinned one-shot transaction path (#160/#163) uses
// `SET LOCAL` so the change can't leak across pooler reassignment. These
// mirror the `SET` cases above so the local branch is exercised for every
// shape the shared cached path covers — a unit-test analog of
// `apply_search_path_local`, which is otherwise only reachable through the
// live pinned-path test (and only when a `schema` param is sent).
#[test]
fn build_search_path_sql_local_prepends_onto_existing_path() {
    assert_eq!(
        build_search_path_sql("analyst", "\"$user\", public", true),
        "SET LOCAL search_path TO \"analyst\", \"$user\", public"
    );
}

#[test]
fn build_search_path_sql_local_emits_only_schema_when_current_is_empty() {
    assert_eq!(
        build_search_path_sql("analyst", "", true),
        "SET LOCAL search_path TO \"analyst\""
    );
}

#[test]
fn build_search_path_sql_local_emits_only_schema_when_current_is_whitespace() {
    assert_eq!(
        build_search_path_sql("analyst", "   ", true),
        "SET LOCAL search_path TO \"analyst\""
    );
}

#[test]
fn build_search_path_sql_local_preserves_user_placeholder_verbatim() {
    assert_eq!(
        build_search_path_sql("analyst", "\"$user\", public", true),
        "SET LOCAL search_path TO \"analyst\", \"$user\", public"
    );
}

#[test]
fn build_search_path_sql_local_quotes_schema_with_special_characters() {
    assert_eq!(
        build_search_path_sql("a\"b", "public", true),
        "SET LOCAL search_path TO \"a\"\"b\", public"
    );
}

// --- sets_session_local_state (#173) -----------------------------------------
//
// A bare batch (no `session_id`, no `BEGIN`) on a `pooler_mode = "transaction"`
// connection runs its result-set `SELECT` on the shared batch client when an
// earlier statement set session-local state, instead of the #172 one-shot
// path (a fresh connection that never saw the `SET` / temp table). This
// classifier decides which earlier statements flip that routing. See
// `run_batch_in_session`'s routing comment and the `sets_session_local_state`
// doc comment for why transaction-scoped forms are excluded (the
// `in_transaction` branch already keeps those on the shared client).

#[test]
fn sets_session_local_state_detects_session_set() {
    // A `SET` without `LOCAL` persists for the session on the held connection,
    // so a later `SELECT` on the same connection sees it. The GUC name and
    // `=`/`TO` forms both count.
    for query in [
        "SET extra_float_digits = 3",
        "SET search_path TO analytics",
        "SET statement_timeout = 5000",
        "SET timezone TO 'UTC'",
    ] {
        assert!(
            sets_session_local_state(query),
            "{query} should count as session-local state"
        );
    }
}

#[test]
fn sets_session_local_state_detects_set_role_and_session_authorization() {
    // `SET ROLE` / `SET SESSION AUTHORIZATION` change session identity —
    // session-scoped, visible to a later statement on the same connection.
    for query in [
        "SET ROLE analyst",
        "SET SESSION AUTHORIZATION postgres",
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
    ] {
        assert!(
            sets_session_local_state(query),
            "{query} should count as session-local state"
        );
    }
}

#[test]
fn sets_session_local_state_detects_create_temp_table() {
    // Both `TEMP` and `TEMPORARY`; a temp table created outside a transaction
    // lives for the session and is visible only on the same connection.
    for query in [
        "CREATE TEMP TABLE t (id int)",
        "CREATE TEMPORARY TABLE t AS SELECT 1 AS id",
        "CREATE TEMP TABLE t (id int) ON COMMIT DROP",
    ] {
        assert!(
            sets_session_local_state(query),
            "{query} should count as session-local state"
        );
    }
}

#[test]
fn sets_session_local_state_excludes_set_local() {
    // `SET LOCAL` is transaction-scoped: it dies at transaction end, so on the
    // one-shot path (which wraps its own `BEGIN`/`COMMIT`) it is correctly
    // scoped and the `in_transaction` branch handles it when there is an open
    // transaction. Either way it is not state a *bare-batch* SELECT on a fresh
    // one-shot connection would have seen, so excluding it keeps the routing
    // on the (cheaper, pooler-safe) one-shot path. `SET TRANSACTION` /
    // `SET CONSTRAINTS` are likewise transaction-control verbs, not GUCs —
    // outside a `BEGIN` they set no session state a later SELECT depends on.
    for query in [
        "SET LOCAL statement_timeout = 5000",
        "SET LOCAL search_path TO analytics",
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET CONSTRAINTS ALL IMMEDIATE",
    ] {
        assert!(
            !sets_session_local_state(query),
            "{query} is transaction-scoped, not session-local"
        );
    }
}

#[test]
fn sets_session_local_state_detects_global_local_temp_table() {
    // PostgreSQL accepts an optional deprecated `GLOBAL`/`LOCAL` qualifier
    // before `TEMP`/`TEMPORARY` (both still create a session-scoped temp table
    // — verified against a live database). Without the 4-keyword lookahead
    // the classifier would miss these and a later `SELECT * FROM t` would hit
    // the exact #173 `relation does not exist` regression.
    for query in [
        "CREATE LOCAL TEMP TABLE t (id int)",
        "CREATE LOCAL TEMPORARY TABLE t AS SELECT 1 AS id",
        "CREATE GLOBAL TEMP TABLE t (id int)",
        "CREATE GLOBAL TEMPORARY TABLE t (id int)",
    ] {
        assert!(
            sets_session_local_state(query),
            "{query} should count as session-local state (the GLOBAL/LOCAL \
             qualifier is deprecated noise before TEMP)"
        );
    }
}

#[test]
fn sets_session_local_state_excludes_permanent_create_and_other_ddl() {
    // A permanent `CREATE TABLE` (or `CREATE TYPE`/`CREATE INDEX`) is visible to
    // any connection, so the one-shot path sees it — routing to the shared
    // client is unnecessary. Only *temp* tables are connection-scoped.
    for query in [
        "CREATE TABLE t (id int)",
        "CREATE TYPE mood AS ENUM ('happy', 'sad')",
        "CREATE INDEX ON t (id)",
        "CREATE SCHEMA s",
        "CREATE OR REPLACE VIEW v AS SELECT 1",
    ] {
        assert!(
            !sets_session_local_state(query),
            "{query} is not session-local state"
        );
    }
}

#[test]
fn sets_session_local_state_excludes_result_set_and_other_statements() {
    // A `SELECT`/`UPDATE`/transaction-control verb sets no session state a
    // later statement depends on; routing them to shared is unnecessary.
    for query in [
        "SELECT 1.0/3.0",
        "SELECT * FROM t",
        "UPDATE t SET x = 1",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "INSERT INTO t VALUES (1)",
        "DELETE FROM t",
    ] {
        assert!(
            !sets_session_local_state(query),
            "{query} sets no session-local state"
        );
    }
}

#[test]
fn sets_session_local_state_sees_through_leading_comments() {
    // `leading_keywords` strips `--`/`/* */` comments, so a comment-headed
    // session `SET` is still classified — matching `transaction_effect`'s
    // comment handling (a comment-headed `BEGIN` still opens a transaction).
    assert!(sets_session_local_state(
        "-- tune precision\nSET extra_float_digits = 3"
    ));
    assert!(sets_session_local_state(
        "/* temp scratch */ CREATE TEMP TABLE t (id int)"
    ));
}

#[test]
fn sets_session_local_state_handles_empty_and_comment_only_input() {
    assert!(!sets_session_local_state(""));
    assert!(!sets_session_local_state("   \n"));
    assert!(!sets_session_local_state("-- only a comment"));
    assert!(!sets_session_local_state("/* block only */"));
}

#[test]
fn sets_session_local_state_ignores_set_inside_string_literal() {
    // `leading_keywords` stops at a string/quoted identifier/dollar quote, so
    // a `SET` that is data (e.g. inside a `SELECT 'SET x = 1'`) is not read as
    // a keyword — matching `transaction_effect`'s string-handling.
    assert!(!sets_session_local_state(
        "SELECT 'SET extra_float_digits = 3'"
    ));
}

#[test]
fn reads_only_accepts_statements_that_read() {
    for sql in [
        "SELECT * FROM \"public\".\"items\" LIMIT 501 OFFSET 0",
        "  -- note\nselect 1",
        "/* c */ WITH x AS (SELECT 1) SELECT * FROM x",
        "TABLE items",
        "VALUES (1), (2)",
        "SHOW search_path",
    ] {
        assert!(reads_only(sql), "{sql}");
    }
}

#[test]
fn reads_only_refuses_statements_that_write() {
    for sql in [
        "INSERT INTO t VALUES (1) RETURNING *",
        "UPDATE t SET a = 1",
        "DELETE FROM t",
        "CREATE TABLE t (id int)",
        "CALL refill()",
        "EXPLAIN ANALYZE DELETE FROM t",
        "BEGIN",
        "",
    ] {
        assert!(!reads_only(sql), "{sql}");
    }
}

#[test]
fn reads_only_refuses_a_read_that_carries_a_write() {
    for sql in [
        "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
        "WITH put AS (insert into t values (1) returning *) SELECT * FROM put",
        "SELECT * INTO copy_of_t FROM t",
        "SELECT * FROM t FOR UPDATE",
        "WITH m AS (MERGE INTO t USING s ON true WHEN MATCHED THEN DO NOTHING RETURNING *) SELECT 1",
    ] {
        assert!(!reads_only(sql), "{sql}");
    }
}

#[test]
fn reads_only_refuses_a_write_keyword_it_cannot_place() {
    // A string or a comment that names a write is not one, but telling them
    // apart is not worth being wrong: the statement waits for its path.
    assert!(!reads_only("SELECT 'delete' AS word"));
    assert!(!reads_only("SELECT 1 /* update later */"));
}

#[test]
fn reads_only_takes_a_longer_word_for_what_it_is() {
    assert!(reads_only("SELECT updated_at, deleted, inserted_by FROM t"));
}

fn params_with_pooler_mode(mode: Option<&str>) -> ConnectionParams {
    ConnectionParams::from_value(&serde_json::json!({
        "host": "localhost",
        "port": 5432,
        "username": "postgres",
        "database": "db",
        "pooler_mode": mode,
    }))
}

#[test]
fn a_read_on_a_direct_connection_travels_with_its_search_path() {
    assert!(travels_with_search_path(
        &params_with_pooler_mode(None),
        "SELECT 1"
    ));
}

#[test]
fn a_write_waits_for_its_search_path() {
    assert!(!travels_with_search_path(
        &params_with_pooler_mode(None),
        "DELETE FROM t"
    ));
}

#[test]
fn nothing_travels_with_its_search_path_through_a_transaction_pooler() {
    assert!(!travels_with_search_path(
        &params_with_pooler_mode(Some("transaction")),
        "SELECT 1"
    ));
}

#[test]
fn prepend_search_path_statement_binds_the_schema_and_the_base_setting() {
    // Two parameters: the schema, quoted by the server, and the GUC that
    // holds the base path. A schema spliced into the text would need quoting
    // here instead.
    assert!(PREPEND_SEARCH_PATH_SQL.contains("quote_ident($1)"));
    assert!(PREPEND_SEARCH_PATH_SQL.contains("current_setting($2, true)"));
    assert!(!PREPEND_SEARCH_PATH_SQL.contains("$3"));
}

// #248: the two-argument `current_setting` arrived in PostgreSQL 9.6, and an
// older server rejects the whole statement over it.
#[test]
fn the_search_path_statements_use_current_setting_only_as_the_server_has_it() {
    use super::{prepend_search_path_sql, read_search_path_sql, BaseSearchPath};
    for version in [90_600, 160_004] {
        for stored in [true, false] {
            let base = BaseSearchPath::new(version, stored);
            assert_eq!(base, BaseSearchPath::SnapshotOrLive);
            assert_eq!(prepend_search_path_sql(base), PREPEND_SEARCH_PATH_SQL);
            assert_eq!(
                read_search_path_sql(base),
                "SELECT current_setting($1, true), current_setting('search_path')"
            );
        }
    }
    for version in [90_525, 90_599] {
        assert_eq!(BaseSearchPath::new(version, true), BaseSearchPath::Snapshot);
        assert_eq!(BaseSearchPath::new(version, false), BaseSearchPath::Live);
    }
    for base in [BaseSearchPath::Snapshot, BaseSearchPath::Live] {
        assert!(!prepend_search_path_sql(base).contains(", true)"));
        assert!(!read_search_path_sql(base).contains(", true)"));
        assert!(prepend_search_path_sql(base).contains("quote_ident($1)"));
    }
    assert!(prepend_search_path_sql(BaseSearchPath::Snapshot).contains("current_setting($2)"));
    // Behind a pooler the backend may never have stored the snapshot, which a
    // pre-9.6 server fails to read: the live path is read instead.
    assert!(!prepend_search_path_sql(BaseSearchPath::Live).contains("$2"));
    assert!(!read_search_path_sql(BaseSearchPath::Live).contains("current_setting($1"));
}

// PostgreSQL ends a `--` comment at `\n` *or* `\r`. A reader that only knows
// `\n` classifies a different first keyword than the server runs (#202).
#[test]
fn a_carriage_return_ends_a_line_comment_for_the_keyword_reader() {
    use super::leading_keywords;
    assert_eq!(leading_keywords("-- x\rSELECT 1", 1), vec!["SELECT"]);
    assert_eq!(leading_keywords("-- x\r\nSELECT 1", 1), vec!["SELECT"]);
    assert_eq!(leading_keywords("/* a */-- x\rSELECT 1", 1), vec!["SELECT"]);
}

#[test]
fn transaction_control_after_a_carriage_return_comment_is_still_transaction_control() {
    for sql in [
        "-- x\rCOMMIT\nWORK",
        "-- x\rEND",
        "-- x\rROLLBACK",
        "--\rABORT",
        "-- x\rPREPARE\nTRANSACTION 'x'",
        "-- x\rBEGIN",
    ] {
        assert_ne!(transaction_effect(sql), TransactionEffect::None, "{sql:?}");
    }
}

#[test]
fn a_form_feed_or_vertical_tab_does_not_end_a_line_comment() {
    use super::leading_keywords;
    // The server keeps reading the comment through these, so the next word is
    // still comment text.
    assert_eq!(
        leading_keywords("-- x\x0cCOMMIT\nSELECT 1", 1),
        vec!["SELECT"]
    );
    assert_eq!(
        leading_keywords("-- x\x0bCOMMIT\nSELECT 1", 1),
        vec!["SELECT"]
    );
}

#[test]
fn strip_leading_sql_comments_ends_a_line_comment_at_a_carriage_return() {
    assert_eq!(strip_leading_sql_comments("-- x\rSELECT 1"), "SELECT 1");
    assert_eq!(strip_leading_sql_comments("-- x\r\nSELECT 1"), "SELECT 1");
    assert!(returns_result_set("-- x\rSELECT 1"));
}

#[test]
fn a_manual_commit_run_starts_the_transaction_only_when_none_is_open() {
    let update = "UPDATE t SET a = 1";
    assert!(starts_manual_transaction(true, false, update));
    assert!(
        !starts_manual_transaction(true, true, update),
        "the pinned transaction continues"
    );
    assert!(
        !starts_manual_transaction(false, false, update),
        "auto-commit is unchanged"
    );
}

#[test]
fn a_typed_begin_opens_the_manual_commit_transaction_itself() {
    // Starting one first would turn this BEGIN into a no-op and lose its isolation level.
    assert!(!starts_manual_transaction(
        true,
        false,
        "BEGIN ISOLATION LEVEL SERIALIZABLE"
    ));
    assert!(starts_manual_transaction(true, false, "COMMIT"));
}

#[test]
fn manual_commit_needs_a_session() {
    assert!(manual_commit_without_session(
        &serde_json::json!({"query": "UPDATE t SET a = 1", "manual_commit": true})
    ));
    assert!(!manual_commit_without_session(
        &serde_json::json!({"session_id": "tab", "manual_commit": true})
    ));
    assert!(!manual_commit_without_session(
        &serde_json::json!({"query": "SELECT 1"})
    ));
}

#[test]
fn tab_session_reads_the_manual_commit_flag() {
    let params = serde_json::json!({"session_id": "tab", "manual_commit": true});
    assert_eq!(
        TabSession::from_params(&params),
        Some(TabSession {
            id: "tab",
            manual_commit: true
        })
    );
    // Hosts without the capability send no flag: auto-commit.
    let params = serde_json::json!({"session_id": "tab"});
    assert_eq!(
        TabSession::from_params(&params).map(|s| s.manual_commit),
        Some(false)
    );
    assert_eq!(TabSession::from_params(&serde_json::json!({})), None);
}

#[test]
fn origins_are_resolved_for_plain_reads_outside_the_callers_transaction() {
    for query in [
        "SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id",
        "WITH recent AS (SELECT * FROM orders) SELECT * FROM recent",
        "-- note\nSELECT 1",
    ] {
        assert!(
            should_resolve_origins(query, OpenTransaction::None),
            "{query}"
        );
        // The plugin's own read-only transaction is fine: a failed lookup only
        // aborts a transaction that holds no write.
        assert!(
            should_resolve_origins(query, OpenTransaction::EndedByCaller),
            "{query}"
        );
    }
}

#[test]
fn origins_are_not_resolved_inside_the_callers_own_transaction() {
    assert!(!should_resolve_origins(
        "SELECT * FROM orders",
        OpenTransaction::Open
    ));
}

#[test]
fn origins_are_not_resolved_for_statements_that_write() {
    for query in [
        "UPDATE orders SET total = 0 RETURNING id",
        "INSERT INTO orders (id) VALUES (1) RETURNING id",
        "WITH gone AS (DELETE FROM orders RETURNING id) SELECT id FROM gone",
        "SELECT id INTO TEMP copy FROM orders",
        "CREATE TABLE t AS SELECT 1",
    ] {
        assert!(
            !should_resolve_origins(query, OpenTransaction::None),
            "{query}"
        );
    }
}
