use super::*;
use std::time::Duration;

async fn waits(turn: &Turn) -> bool {
    tokio::time::timeout(Duration::from_millis(50), turn.wait())
        .await
        .is_err()
}

#[tokio::test]
async fn a_call_waits_for_the_calls_of_its_session_read_before_it() {
    let query = issue("turns-order");
    let release = issue("turns-order");

    assert!(!waits(&query).await, "the first call runs at once");
    assert!(waits(&release).await, "the release waits for the query");

    drop(query);
    assert!(!waits(&release).await);
}

#[tokio::test]
async fn sessions_do_not_wait_for_each_other() {
    let _busy = issue("turns-busy");
    let other = issue("turns-other");
    assert!(!waits(&other).await);
}

#[tokio::test]
async fn a_later_call_that_finished_first_does_not_block_the_order() {
    let first = issue("turns-skip");
    let second = issue("turns-skip");
    let third = issue("turns-skip");

    // The second call ended without running (a request that failed early).
    drop(second);
    assert!(waits(&third).await, "the first call still runs first");
    drop(first);
    assert!(!waits(&third).await);
}

#[tokio::test]
async fn a_session_whose_calls_all_finished_is_forgotten() {
    drop(issue("turns-forget"));
    assert!(!queues().lock().unwrap().contains_key("turns-forget"));
}
