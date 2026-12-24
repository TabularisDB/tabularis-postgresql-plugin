//! Live-database tests for `maintenance.rs`: that a real server's "database
//! does not exist" reaches `connect_first` as SQLSTATE 3D000 (so the next
//! database is tried), that a wrong password does not, and that a
//! maintenance connection on `template1` is closed once it is dropped, so it
//! cannot block `CREATE DATABASE`.
//!
//! Like `client_live_tests.rs`, these are `#[ignore]` by default and read the
//! `PG_PLUGIN_TEST_*` env vars — run with
//! `PG_PLUGIN_TEST_HOST=127.0.0.1 cargo test -- --include-ignored maintenance_live_tests`.
//! They create and drop nothing.

use std::time::Duration;

use super::open;
use crate::models::ConnectionParams;

const MISSING_DATABASE: &str = "tabularis_maintenance_test_no_such_database";

fn live_params(password: Option<&str>) -> ConnectionParams {
    let host = std::env::var("PG_PLUGIN_TEST_HOST")
        .expect("PG_PLUGIN_TEST_HOST not set — set it (and optionally PG_PLUGIN_TEST_PORT/USER/DB/PASSWORD) to run live tests");
    let port: u16 = std::env::var("PG_PLUGIN_TEST_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(54320);
    let user = std::env::var("PG_PLUGIN_TEST_USER").unwrap_or_else(|_| "postgres".to_string());
    let password = password.map(str::to_string).unwrap_or_else(|| {
        std::env::var("PG_PLUGIN_TEST_PASSWORD").unwrap_or_else(|_| "password".to_string())
    });
    let mut params = ConnectionParams::from_value(&serde_json::json!({}));
    params.driver = Some("postgresql".to_string());
    params.host = Some(host);
    params.port = Some(port);
    params.username = Some(user);
    params.password = Some(password);
    params
}

fn live_database() -> String {
    std::env::var("PG_PLUGIN_TEST_DB").unwrap_or_else(|_| "testdb".to_string())
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_missing_database_falls_through_to_the_next_one() {
    let database = live_database();
    let candidates = [MISSING_DATABASE.to_string(), database.clone()];
    let client = open(&live_params(None), &candidates)
        .await
        .expect("the second database exists");

    let connected: String = client
        .query_typed_one("SELECT current_database()::text", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(connected, database);
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_wrong_password_is_reported_without_trying_the_next_database() {
    let candidates = [live_database(), MISSING_DATABASE.to_string()];
    let error = open(
        &live_params(Some("maintenance-test-wrong-password")),
        &candidates,
    )
    .await
    .expect_err("wrong password must fail");

    assert!(
        error.contains("password authentication failed"),
        "the wrong-password error, not a later one about {MISSING_DATABASE}: {error}"
    );
}

#[tokio::test]
#[ignore = "needs a live PostgreSQL (PG_PLUGIN_TEST_HOST=127.0.0.1 ... podman 54320)"]
async fn a_maintenance_connection_on_template1_is_closed_when_dropped() {
    let params = live_params(None);
    let candidates = [MISSING_DATABASE.to_string(), "template1".to_string()];
    let client = open(&params, &candidates).await.expect("template1 exists");
    let pid: i32 = client
        .query_typed_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    drop(client);

    // Watch from the live test database whether that backend is gone.
    let mut watcher_params = params.clone();
    watcher_params.database = Some(live_database());
    let watcher = crate::client::oneshot_pool_client(&watcher_params)
        .await
        .expect("live test database");
    for _ in 0..50 {
        let open: i64 = watcher
            .query_typed_one(
                "SELECT count(*) FROM pg_stat_activity WHERE pid = $1",
                &[(&pid, tokio_postgres::types::Type::INT4)],
            )
            .await
            .unwrap()
            .get(0);
        if open == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the template1 maintenance connection (pid {pid}) is still open");
}
