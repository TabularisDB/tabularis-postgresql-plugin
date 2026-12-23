use std::collections::HashSet;

use crate::models::{BlockingWaitsStatus, ServerSessionWait};

use super::{
    build_server_session, classify_pg_wait_error, finalize_waits, format_session_state,
    non_empty_opt, normalize_pg_query, parse_pg_pid, waits_result_from_pairs, PG_95_SESSIONS_SQL,
    PG_96_SESSIONS_SQL, PG_BLOCKING_WAITS_SQL, PG_SESSIONS_SQL, SESSIONS_SQL_BY_VERSION,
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
    let (waits, prepared_count) = finalize_waits(raw);
    assert_eq!(prepared_count, 0);
    assert_eq!(
        waits,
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
fn waits_result_reports_prepared_transaction_blockers_in_message() {
    let result = waits_result_from_pairs(vec![
        ("101".into(), "0".into()),
        ("102".into(), "55".into()),
    ]);
    assert_eq!(result.status, BlockingWaitsStatus::Available);
    assert_eq!(
        result.waits,
        vec![ServerSessionWait {
            waiting_session_id: "102".into(),
            blocking_session_id: "55".into(),
        }]
    );
    assert!(result
        .message
        .as_deref()
        .is_some_and(|m| m.contains("prepared transaction")));
}

#[test]
fn build_server_session_clears_idle_query_preserves_idle_in_tx_and_marks_own_pids() {
    let own: HashSet<i32> = [200].into_iter().collect();

    // Plain idle session: command -> "idle", query -> None.
    let idle = build_server_session(
        "101".into(),
        "postgres".into(),
        Some("127.0.0.1:50000".into()),
        Some("testdb".into()),
        Some("client backend".into()),
        Some("idle".into()),
        Some("Client".into()),
        Some("ClientRead".into()),
        Some(500),
        Some("SELECT 'idle-last-stmt'".into()),
        &own,
    );
    assert_eq!(idle.command.as_deref(), Some("idle"));
    assert_eq!(idle.query, None);
    assert_eq!(idle.state.as_deref(), Some("idle (Client:ClientRead)"));
    assert!(!idle.is_current);

    // Idle-in-transaction session owned by this plugin: keeps query and marks is_current.
    let idle_in_tx = build_server_session(
        "200".into(),
        "postgres".into(),
        Some("127.0.0.1:50001".into()),
        Some("testdb".into()),
        Some("client backend".into()),
        Some("idle in transaction".into()),
        Some("Client".into()),
        Some("ClientRead".into()),
        Some(1200),
        Some("SELECT id FROM orders WHERE id = 1 FOR UPDATE".into()),
        &own,
    );
    assert_eq!(idle_in_tx.command.as_deref(), Some("client backend"));
    assert_eq!(
        idle_in_tx.query.as_deref(),
        Some("SELECT id FROM orders WHERE id = 1 FOR UPDATE")
    );
    assert!(idle_in_tx.is_current);
}

#[test]
fn classifies_postgres_wait_errors_by_sqlstate_and_message() {
    assert_eq!(
        classify_pg_wait_error("42501", "permission denied for view pg_stat_activity"),
        BlockingWaitsStatus::InsufficientPrivileges
    );
    assert_eq!(
        classify_pg_wait_error("42883", "function pg_blocking_pids(integer) does not exist"),
        BlockingWaitsStatus::Unavailable
    );
    assert_eq!(
        classify_pg_wait_error("42P01", "relation pg_stat_activity does not exist"),
        BlockingWaitsStatus::Unavailable
    );
    assert_eq!(
        classify_pg_wait_error("42703", "column a.wait_event_type does not exist"),
        BlockingWaitsStatus::Unavailable
    );
    assert_eq!(
        classify_pg_wait_error("57014", "canceling statement due to statement timeout"),
        BlockingWaitsStatus::Unavailable
    );
}

#[test]
fn session_and_wait_queries_exclude_observer_backend() {
    assert!(PG_SESSIONS_SQL.contains("pid <> pg_backend_pid()"));
    assert!(PG_SESSIONS_SQL.contains("backend_type = 'client backend'"));
    assert!(PG_SESSIONS_SQL.contains("state_change"));
    for legacy in [PG_96_SESSIONS_SQL, PG_95_SESSIONS_SQL] {
        assert!(legacy.contains("pid <> pg_backend_pid()"));
        assert!(legacy.contains("state_change"));
    }
    assert!(PG_BLOCKING_WAITS_SQL.contains("a.pid <> pg_backend_pid()"));
    assert!(PG_BLOCKING_WAITS_SQL.contains("a.wait_event_type = 'Lock'"));
    assert!(PG_BLOCKING_WAITS_SQL.contains("blocker_pid <> pg_backend_pid()"));
}

/// #263: every version's query must fill the Command column the same way
/// (PostgreSQL 10+'s `backend_type`, or that constant where the column is
/// missing), never with `application_name`.
#[test]
fn every_version_reports_command_the_same_way() {
    assert!(PG_SESSIONS_SQL.contains("NULLIF(backend_type::text, '') AS command"));
    for legacy in [PG_96_SESSIONS_SQL, PG_95_SESSIONS_SQL] {
        assert!(legacy.contains(
            "CASE WHEN query LIKE 'autovacuum:%' THEN 'autovacuum worker' ELSE 'client backend' END::text"
        ));
        assert!(!legacy.contains("application_name"));
    }
}

/// #262: a background backend that blocks a lock waiter is listed, so every
/// edge `list_server_session_waits` reports ends at a listed session. Before
/// 10 every backend `pg_stat_activity` shows is listed already.
#[test]
fn sessions_include_background_blockers() {
    assert!(PG_SESSIONS_SQL.contains(
        "OR pid IN (
        SELECT unnest(pg_blocking_pids(w.pid))
        FROM pg_stat_activity AS w
        WHERE w.wait_event_type = 'Lock'
    )"
    ));
    for legacy in [PG_96_SESSIONS_SQL, PG_95_SESSIONS_SQL] {
        assert!(!legacy.contains("backend_type"));
    }
}

/// #263: 9.6 reads its real wait events; 9.5, which only has `waiting`,
/// reports a waiting backend as `Lock`.
#[test]
fn legacy_queries_report_wait_events() {
    assert!(PG_96_SESSIONS_SQL.contains("wait_event_type::text AS wait_event_type"));
    assert!(PG_96_SESSIONS_SQL.contains("wait_event::text AS wait_event"));
    assert!(
        PG_95_SESSIONS_SQL.contains("CASE WHEN waiting THEN 'Lock' END::text AS wait_event_type")
    );
    assert!(!PG_95_SESSIONS_SQL.contains("wait_event_type::text AS"));
}

/// The fallback runs newest first: a column a newer query needs is missing
/// on an older server, which fails it with `42703`.
#[test]
fn session_queries_fall_back_newest_first() {
    assert_eq!(
        SESSIONS_SQL_BY_VERSION,
        [PG_SESSIONS_SQL, PG_96_SESSIONS_SQL, PG_95_SESSIONS_SQL]
    );
    assert!(PG_SESSIONS_SQL.contains("backend_type"));
    assert!(!PG_96_SESSIONS_SQL.contains("backend_type ="));
    assert!(PG_96_SESSIONS_SQL.contains("wait_event_type"));
    assert!(!PG_95_SESSIONS_SQL.contains(" wait_event_type::text AS"));
}

/// A 9.5 lock wait formats the same way a 10+ one does, minus the event
/// name 9.5 doesn't have.
#[test]
fn a_95_lock_wait_reads_active_lock() {
    assert_eq!(
        format_session_state(Some("active".into()), Some("Lock".into()), None),
        Some("active (Lock)".into())
    );
}
