//! Live tests of the Manual commit contract (`capabilities.manual_commit`,
//! tabularis#1745), end to end through the JSON-RPC dispatcher.
//!
//! Part of `client_live_tests`, so CI runs them against its PostgreSQL
//! service. Like the rest of that module they are `#[ignore]` by default: set
//! `PG_PLUGIN_TEST_HOST` (and optionally `PG_PLUGIN_TEST_PORT`, `_USER`,
//! `_PASSWORD`, `_DB`) and run
//! `cargo test --lib client_live_tests::manual_commit -- --ignored --test-threads=1`.

use serde_json::{json, Value};

/// Connection params as the host sends them.
fn connection() -> Value {
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
    json!({
        "driver": "postgresql",
        "host": std::env::var("PG_PLUGIN_TEST_HOST").expect("PG_PLUGIN_TEST_HOST not set"),
        "port": env("PG_PLUGIN_TEST_PORT", "54320").parse::<u16>().unwrap(),
        "username": env("PG_PLUGIN_TEST_USER", "postgres"),
        "password": env("PG_PLUGIN_TEST_PASSWORD", "password"),
        "database": env("PG_PLUGIN_TEST_DB", "testdb"),
    })
}

async fn call(method: &str, params: Value) -> Result<Value, String> {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let response = crate::rpc::handle_line(&line.to_string()).await.unwrap();
    match response.get("error") {
        Some(error) => Err(error["message"].as_str().unwrap_or_default().to_string()),
        None => Ok(response["result"].clone()),
    }
}

/// Runs `query` in the Manual commit session `session`. Returns the result
/// (or the statement's error) and the transaction state the plugin reports.
async fn run_manual(session: &str, query: &str) -> (Result<Value, String>, bool) {
    let request = json!({
        "params": connection(),
        "query": query,
        "session_id": session,
        "manual_commit": true,
    });
    let reply = call("execute_query", request).await.unwrap();
    let in_transaction = reply["in_transaction"].as_bool().unwrap();
    match reply.get("error").and_then(Value::as_str) {
        Some(error) => (Err(error.to_string()), in_transaction),
        None => (Ok(reply["result"].clone()), in_transaction),
    }
}

/// Sets `v` in the session's transaction, which must then be open.
async fn update(session: &str, table: &Scratch, value: i32) {
    let query = format!("UPDATE {} SET v = {value}", table.0);
    let (updated, in_transaction) = run_manual(session, &query).await;
    updated.unwrap();
    assert!(in_transaction);
}

/// Runs `query` outside any session, as another tab would.
async fn run_elsewhere(query: &str) -> Value {
    call(
        "execute_query",
        json!({"params": connection(), "query": query}),
    )
    .await
    .unwrap()
}

fn first_value(result: &Value) -> Value {
    result["rows"][0][0].clone()
}

async fn session_state(session: &str) -> bool {
    call("get_session_state", json!({"session_id": session}))
        .await
        .unwrap()["in_transaction"]
        .as_bool()
        .unwrap()
}

/// A table holding one row (`id` 1, `v` 0), dropped afterwards.
struct Scratch(String);

impl Scratch {
    async fn new() -> Self {
        let table = format!("manual_commit_{}", uuid::Uuid::new_v4().simple());
        run_elsewhere(&format!("CREATE TABLE {table} (id int PRIMARY KEY, v int)")).await;
        run_elsewhere(&format!("INSERT INTO {table} VALUES (1, 0)")).await;
        Self(table)
    }

    async fn value_seen_elsewhere(&self) -> Value {
        first_value(&run_elsewhere(&format!("SELECT v FROM {} WHERE id = 1", self.0)).await)
    }

    async fn drop_table(self) {
        run_elsewhere(&format!("DROP TABLE {}", self.0)).await;
    }
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn an_update_and_a_later_select_share_the_transaction_and_rollback_undoes_it() {
    let table = Scratch::new().await;
    let session = "manual-commit-rollback";

    let (_, in_transaction) = run_manual(session, &format!("UPDATE {} SET v = 1", table.0)).await;
    assert!(in_transaction, "the UPDATE started the transaction");
    let (seen, _) = run_manual(session, &format!("SELECT v FROM {} WHERE id = 1", table.0)).await;
    assert_eq!(
        first_value(&seen.unwrap()),
        json!(1),
        "the tab sees its change"
    );
    assert_eq!(
        table.value_seen_elsewhere().await,
        json!(0),
        "nobody else does"
    );

    let ended = call("rollback_session", json!({"session_id": session})).await;
    assert_eq!(ended.unwrap(), json!({"in_transaction": false}));
    assert!(!session_state(session).await);
    assert_eq!(table.value_seen_elsewhere().await, json!(0), "rolled back");
    table.drop_table().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn commit_session_makes_the_change_permanent() {
    let table = Scratch::new().await;
    let session = "manual-commit-commit";

    update(session, &table, 2).await;
    call("commit_session", json!({"session_id": session}))
        .await
        .unwrap();

    assert!(!session_state(session).await);
    assert_eq!(table.value_seen_elsewhere().await, json!(2));
    table.drop_table().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn a_typed_commit_ends_the_transaction_and_the_next_statement_starts_one() {
    let table = Scratch::new().await;
    let session = "manual-commit-typed";

    update(session, &table, 3).await;
    let (_, in_transaction) = run_manual(session, "COMMIT").await;
    assert!(!in_transaction, "the editor learns the transaction ended");
    assert_eq!(table.value_seen_elsewhere().await, json!(3));

    let (_, in_transaction) = run_manual(session, "SELECT 1").await;
    assert!(in_transaction, "the next statement opens a new transaction");
    call("rollback_session", json!({"session_id": session}))
        .await
        .unwrap();
    table.drop_table().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn a_statement_that_aborts_the_transaction_reports_it_ended() {
    let table = Scratch::new().await;
    let session = "manual-commit-error";

    update(session, &table, 4).await;
    let (failed, in_transaction) = run_manual(session, "SELECT 1 / 0").await;
    assert!(failed.is_err());
    assert!(!in_transaction, "PostgreSQL aborted the transaction");
    assert!(!session_state(session).await);
    assert_eq!(table.value_seen_elsewhere().await, json!(0));
    table.drop_table().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn ending_a_session_without_a_transaction_does_nothing() {
    for method in ["commit_session", "rollback_session"] {
        let ended = call(method, json!({"session_id": "manual-commit-idle"})).await;
        assert_eq!(ended.unwrap(), json!({"in_transaction": false}));
    }
}

/// Runs `queries` as one Manual commit batch of `session`. Returns each
/// statement's error, if any, and the transaction state the plugin reports.
async fn run_manual_batch(session: &str, queries: &[String]) -> (Vec<Option<String>>, bool) {
    let request = json!({
        "params": connection(),
        "queries": queries,
        "session_id": session,
        "manual_commit": true,
    });
    let reply = call("execute_query_batch", request).await.unwrap();
    let errors = reply["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|statement| statement["error"].as_str().map(String::from))
        .collect();
    (errors, reply["in_transaction"].as_bool().unwrap())
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn a_statement_after_a_failure_in_a_batch_is_not_committed() {
    let table = Scratch::new().await;
    let session = "manual-commit-batch-error";
    let batch = [
        format!("UPDATE {} SET v = 5", table.0),
        "SELECT 1 / 0".to_string(),
        format!("UPDATE {} SET v = 6", table.0),
    ];

    let (errors, in_transaction) = run_manual_batch(session, &batch).await;

    assert!(errors[1].is_some(), "the division fails");
    assert!(in_transaction, "the last UPDATE runs in a new transaction");
    assert_eq!(
        table.value_seen_elsewhere().await,
        json!(0),
        "nothing after the failure was committed"
    );
    call("rollback_session", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(table.value_seen_elsewhere().await, json!(0));
    table.drop_table().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn a_statement_after_a_typed_commit_in_a_batch_waits_for_the_next_commit() {
    let table = Scratch::new().await;
    let session = "manual-commit-batch-commit";
    let batch = [
        format!("UPDATE {} SET v = 7", table.0),
        "COMMIT".to_string(),
        format!("UPDATE {} SET v = 8", table.0),
    ];

    let (_, in_transaction) = run_manual_batch(session, &batch).await;

    assert!(in_transaction);
    assert_eq!(table.value_seen_elsewhere().await, json!(7));
    call("rollback_session", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(table.value_seen_elsewhere().await, json!(7));
    table.drop_table().await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn a_failed_commit_reports_the_error_and_ends_the_transaction() {
    let table = format!("manual_commit_{}", uuid::Uuid::new_v4().simple());
    run_elsewhere(&format!(
        "CREATE TABLE {table} (id int, CONSTRAINT one_id UNIQUE (id) DEFERRABLE INITIALLY DEFERRED)"
    ))
    .await;
    let session = "manual-commit-deferred";
    // The duplicate is only checked at COMMIT.
    let (inserted, _) = run_manual(session, &format!("INSERT INTO {table} VALUES (1), (1)")).await;
    inserted.unwrap();

    let committed = call("commit_session", json!({"session_id": session})).await;

    assert!(committed.unwrap_err().contains("one_id"));
    assert!(!session_state(session).await, "PostgreSQL rolled it back");
    let count = run_elsewhere(&format!("SELECT count(*)::int FROM {table}")).await;
    assert_eq!(first_value(&count), json!(0));
    run_elsewhere(&format!("DROP TABLE {table}")).await;
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn manual_commit_without_a_session_is_refused() {
    let request = json!({
        "params": connection(),
        "query": "SELECT 1",
        "manual_commit": true,
    });
    let refused = call("execute_query", request).await.unwrap_err();
    assert!(refused.contains("session_id"), "{refused}");
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST)"]
async fn a_commit_sent_during_a_run_waits_for_it_and_commits_its_change() {
    let table = Scratch::new().await;
    let session = "manual-commit-in-flight";
    let slow_update = format!(
        "UPDATE {} SET v = 9 FROM (SELECT pg_sleep(1)) AS pause",
        table.0
    );

    let run = tokio::spawn(async move { run_manual(session, &slow_update).await });
    // Sent while the UPDATE still sleeps.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let committed = call("commit_session", json!({"session_id": session})).await;

    let (updated, _) = run.await.unwrap();
    updated.unwrap();
    assert_eq!(committed.unwrap(), json!({"in_transaction": false}));
    assert!(!session_state(session).await);
    assert_eq!(
        table.value_seen_elsewhere().await,
        json!(9),
        "the commit queued behind the run and committed its change"
    );
    table.drop_table().await;
}
