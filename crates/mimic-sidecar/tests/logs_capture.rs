//! The log capture of the tests itself (#1043). This file has one test, so that no other capture
//! of the process hides the trap.

mod common;

fn logs_once() {
    tracing::info!("a callsite of its own");
}

#[tokio::test]
async fn a_thread_without_a_capture_does_not_disable_a_callsite_for_the_captured_one() {
    let logs = common::capture_logs();
    // The first use of the callsite, on a thread that did not call `capture_logs`: a test that
    // forgot it, in parallel.
    std::thread::spawn(logs_once).join().unwrap();
    logs_once();
    assert_eq!(logs.messages("a callsite of its own").await.len(), 1);
}
