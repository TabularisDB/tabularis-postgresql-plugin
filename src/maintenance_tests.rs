//! Unit tests for `maintenance.rs`. `connect_first` is driven with a fake
//! `connect` closure, so the retry loop is tested without a live server;
//! `maintenance_live_tests.rs` checks the SQLSTATEs a real server sends.

use std::cell::RefCell;

use serde_json::json;
use tokio_postgres::error::SqlState;

use super::{
    connect_first, default_candidates, maintenance_candidates, test_may_fall_back,
    try_next_database,
};
use crate::client::ConnectError;
use crate::models::ConnectionParams;

fn params(database: Option<&str>) -> ConnectionParams {
    let mut params = ConnectionParams::from_value(&json!({
        "driver": "postgres",
        "host": "db.example.com",
        "username": "doadmin",
    }));
    params.database = database.map(str::to_string);
    params
}

fn failure(database: &str, code: Option<SqlState>) -> ConnectError {
    ConnectError {
        message: format!("Connection failed: {database} refused"),
        code,
    }
}

fn names(candidates: &[&str]) -> Vec<String> {
    candidates.iter().map(|c| c.to_string()).collect()
}

#[test]
fn maintenance_candidates_try_postgres_then_the_configured_database_then_template1() {
    assert_eq!(
        maintenance_candidates(Some("defaultdb")),
        ["postgres", "defaultdb", "template1"]
    );
}

#[test]
fn maintenance_candidates_skip_an_empty_or_duplicate_configured_database() {
    for configured in [
        None,
        Some(""),
        Some("  "),
        Some("postgres"),
        Some("template1"),
    ] {
        assert_eq!(
            maintenance_candidates(configured),
            ["postgres", "template1"],
            "configured database {configured:?}"
        );
    }
}

#[test]
fn connection_test_falls_back_only_from_the_host_default_database() {
    assert!(test_may_fall_back(Some("postgres")));
    // A database the user chose must fail if it is missing, not quietly
    // succeed on template1.
    for requested in [
        Some("defaultdb"),
        Some("Postgres"),
        Some(" postgres"),
        Some(""),
        None,
    ] {
        assert!(!test_may_fall_back(requested), "{requested:?}");
    }
    assert_eq!(default_candidates(), ["postgres", "template1"]);
}

#[test]
fn only_a_missing_database_or_no_connect_privilege_tries_the_next_database() {
    assert!(try_next_database(Some(&SqlState::INVALID_CATALOG_NAME)));
    assert!(try_next_database(Some(&SqlState::INSUFFICIENT_PRIVILEGE)));
    assert!(!try_next_database(Some(&SqlState::INVALID_PASSWORD)));
    assert!(!try_next_database(Some(
        &SqlState::INVALID_AUTHORIZATION_SPECIFICATION
    )));
    assert!(
        !try_next_database(None),
        "no SQLSTATE: host unreachable, TLS, ..."
    );
}

#[tokio::test]
async fn connect_first_moves_past_a_missing_postgres_database() {
    let tried = RefCell::new(Vec::new());
    let result = connect_first(
        &params(Some("postgres")),
        &names(&["postgres", "template1"]),
        |attempt| {
            let database = attempt.database.clone().unwrap();
            tried.borrow_mut().push(database.clone());
            async move {
                match database.as_str() {
                    "postgres" => Err(failure("postgres", Some(SqlState::INVALID_CATALOG_NAME))),
                    other => Ok(other.to_string()),
                }
            }
        },
    )
    .await;

    assert_eq!(result.as_deref(), Ok("template1"));
    assert_eq!(*tried.borrow(), ["postgres", "template1"]);
}

#[tokio::test]
async fn connect_first_moves_past_a_database_without_connect_privilege() {
    let tried = RefCell::new(Vec::new());
    let result = connect_first(
        &params(Some("postgres")),
        &names(&["postgres", "defaultdb", "template1"]),
        |attempt| {
            let database = attempt.database.clone().unwrap();
            tried.borrow_mut().push(database.clone());
            async move {
                match database.as_str() {
                    "postgres" => Err(failure("postgres", Some(SqlState::INSUFFICIENT_PRIVILEGE))),
                    other => Ok(other.to_string()),
                }
            }
        },
    )
    .await;

    assert_eq!(result.as_deref(), Ok("defaultdb"));
    assert_eq!(
        *tried.borrow(),
        ["postgres", "defaultdb"],
        "stops at the first success"
    );
}

#[tokio::test]
async fn connect_first_does_not_retry_a_wrong_password() {
    let tried = RefCell::new(Vec::new());
    let result: Result<String, String> = connect_first(
        &params(Some("postgres")),
        &names(&["postgres", "template1"]),
        |attempt| {
            let database = attempt.database.clone().unwrap();
            tried.borrow_mut().push(database.clone());
            async move { Err(failure(&database, Some(SqlState::INVALID_PASSWORD))) }
        },
    )
    .await;

    assert_eq!(
        result,
        Err("Connection failed: postgres refused".to_string())
    );
    assert_eq!(
        *tried.borrow(),
        ["postgres"],
        "every database would fail the same way"
    );
}

#[tokio::test]
async fn connect_first_reports_the_first_error_when_every_database_fails() {
    let result: Result<String, String> = connect_first(
        &params(Some("postgres")),
        &names(&["postgres", "template1"]),
        |attempt| {
            let database = attempt.database.clone().unwrap();
            async move {
                let code = if database == "postgres" {
                    SqlState::INVALID_CATALOG_NAME
                } else {
                    SqlState::INSUFFICIENT_PRIVILEGE
                };
                Err(failure(&database, Some(code)))
            }
        },
    )
    .await;

    assert_eq!(
        result,
        Err("Connection failed: postgres refused".to_string()),
        "the error for postgres, not the one for template1"
    );
}

#[tokio::test]
async fn connect_first_keeps_every_other_connection_parameter() {
    let seen = RefCell::new(Vec::new());
    let _ = connect_first(
        &params(Some("postgres")),
        &names(&["postgres", "template1"]),
        |attempt| {
            seen.borrow_mut().push(attempt.clone());
            async move { Err::<(), _>(failure("any", Some(SqlState::INVALID_CATALOG_NAME))) }
        },
    )
    .await;

    let seen = seen.borrow();
    assert_eq!(seen.len(), 2);
    for attempt in seen.iter() {
        assert_eq!(attempt.host.as_deref(), Some("db.example.com"));
        assert_eq!(attempt.username.as_deref(), Some("doadmin"));
    }
    assert_eq!(seen[1].database.as_deref(), Some("template1"));
}
