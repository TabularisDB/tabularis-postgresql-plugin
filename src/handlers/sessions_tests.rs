use crate::models::{BlockingWaitsStatus, ServerSessionWait};

use super::{
    classify_pg_wait_error, finalize_waits, format_session_state, non_empty_opt,
    normalize_pg_query, parse_pg_pid, PG_BLOCKING_WAITS_SQL, PG_LEGACY_SESSIONS_SQL,
    PG_SESSIONS_SQL,
};

#[test]
fn parses_valid_postgres_pids() {
    assert_eq!(parse_pg_pid("42").unwrap(), 42);
    assert_eq!(parse_pg_pid("  12345 ").unwrap(), 12345);
    assert_eq!(parse_pg_pid("2147483647").unwrap(), i32::MAX);
}

#[test]
fn rejects_invalid_or_injected_postgres_pids() {
    for bad in [
        "",
        "   ",
        "0",
        "-1",
        "12; DROP TABLE users",
        "abc",
        "2147483648",
    ] {
        assert!(parse_pg_pid(bad).is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn formats_session_state_with_optional_wait_events() {
    assert_eq!(
        format_session_state(
            Some("active".into()),
            Some("Lock".into()),
            Some("transactionid".into()),
        ),
        Some("active (Lock:transactionid)".into())
    );
    assert_eq!(
        format_session_state(Some("idle".into()), None, None),
        Some("idle".into())
    );
    assert_eq!(
        format_session_state(Some("  ".into()), Some("IO".into()), None),
        Some("IO".into())
    );
    assert_eq!(format_session_state(None, None, None), None);
}

#[test]
fn drops_empty_optional_strings() {
    assert_eq!(non_empty_opt(None), None);
    assert_eq!(non_empty_opt(Some("   ".into())), None);
    assert_eq!(non_empty_opt(Some(" app ".into())), Some("app".into()));
}

#[test]
fn strips_insufficient_privilege_query_placeholder() {
    assert_eq!(
        normalize_pg_query(Some("<insufficient privilege>".into())),
        None
    );
    assert_eq!(
        normalize_pg_query(Some("  <insufficient privilege>  ".into())),
        None
    );
    assert_eq!(normalize_pg_query(Some("   ".into())), None);
    assert_eq!(normalize_pg_query(None), None);
    assert_eq!(
        normalize_pg_query(Some("SELECT 1".into())),
        Some("SELECT 1".into())
    );
}

#[test]
fn finalize_waits_deduplicates_filters_self_and_invalid_and_sorts_numerically() {
    let raw = vec![
        ("100".into(), "20".into()),
        ("20".into(), "5".into()),
        ("100".into(), "20".into()), // duplicate
        ("20".into(), "20".into()),  // self-edge
        ("bad".into(), "5".into()),  // invalid pid
        ("0".into(), "5".into()),    // non-positive pid
        ("100".into(), "9".into()),  // second blocker for 100
    ];
    assert_eq!(
        finalize_waits(raw),
        vec![
            ServerSessionWait {
                waiting_session_id: "20".into(),
                blocking_session_id: "5".into(),
            },
            ServerSessionWait {
                waiting_session_id: "100".into(),
                blocking_session_id: "9".into(),
            },
            ServerSessionWait {
                waiting_session_id: "100".into(),
                blocking_session_id: "20".into(),
            },
        ]
    );
}

#[test]
fn classifies_postgres_wait_errors_by_sqlstate_and_message() {
    assert_eq!(
        classify_pg_wait_error(Some("42501"), "permission denied for view pg_stat_activity"),
        BlockingWaitsStatus::InsufficientPrivileges
    );
    assert_eq!(
        classify_pg_wait_error(
            Some("42883"),
            "function pg_blocking_pids(integer) does not exist"
        ),
        BlockingWaitsStatus::Unavailable
    );
    assert_eq!(
        classify_pg_wait_error(Some("42P01"), "relation pg_stat_activity does not exist"),
        BlockingWaitsStatus::Unavailable
    );
    assert_eq!(
        classify_pg_wait_error(None, "ERROR: must be superuser to inspect all sessions"),
        BlockingWaitsStatus::InsufficientPrivileges
    );
    assert_eq!(
        classify_pg_wait_error(
            Some("57014"),
            "canceling statement due to statement timeout"
        ),
        BlockingWaitsStatus::Unavailable
    );
}

#[test]
fn session_and_wait_queries_exclude_observer_backend() {
    assert!(PG_SESSIONS_SQL.contains("pid <> pg_backend_pid()"));
    assert!(PG_SESSIONS_SQL.contains("backend_type = 'client backend'"));
    assert!(PG_LEGACY_SESSIONS_SQL.contains("pid <> pg_backend_pid()"));
    assert!(PG_BLOCKING_WAITS_SQL.contains("a.pid <> pg_backend_pid()"));
    assert!(PG_BLOCKING_WAITS_SQL.contains("blocker_pid <> pg_backend_pid()"));
}
