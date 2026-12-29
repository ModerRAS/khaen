//! M1-09：操作意图日志的幂等/CAS/未决阻塞与磁盘可复核性（纯持久层，不碰设备）。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use khaen_daemon::calibration::operations::{
    begin, find_intent, list_project, load, record_failure, record_success, transition, Operation,
};

fn temp_state(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "khaen-operation-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn begin_ok(
    state: &std::path::Path,
    intent: &str,
    expected: Option<u64>,
    current: u64,
) -> Operation {
    begin(
        state, "demo", "apply", "job-0001", intent, expected, current,
    )
    .expect("begin operation")
}

#[test]
fn same_project_same_intent_returns_the_same_persisted_operation_without_new_write() {
    let state = temp_state("idempotent");
    let first = begin_ok(&state, "intent-refresh-001", Some(24), 24);
    assert_eq!(first.status, "prepared");
    assert_eq!(first.base_model_version, 24);
    assert_eq!(first.expected_model_version, Some(24));
    let disk = load(&state, "demo", &first.operation_id).expect("operation on disk");
    assert_eq!(disk, first);
    assert_eq!(disk.project, "demo");
    let second = begin_ok(&state, "intent-refresh-001", Some(24), 24);
    assert_eq!(
        second.operation_id, first.operation_id,
        "same intent must return same op"
    );
    assert_eq!(
        list_project(&state, "demo").len(),
        1,
        "no duplicate operation file"
    );
    assert_eq!(
        find_intent(&state, "demo", "intent-refresh-001")
            .expect("intent lookup")
            .operation_id,
        first.operation_id
    );
    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn expected_model_version_mismatch_is_rejected_before_any_operation_is_written() {
    let state = temp_state("cas");
    let error = begin(
        &state,
        "demo",
        "apply",
        "job-0001",
        "intent-stale-001",
        Some(23),
        24,
    )
    .expect_err("stale expected_model_version must conflict");
    assert_eq!(error.0, 409);
    assert_eq!(error.1, "model_version_conflict");
    let details = error.3.expect("conflict facts");
    assert_eq!(details["expected_model_version"], 23);
    assert_eq!(details["current_model_version"], 24);
    assert!(
        list_project(&state, "demo").is_empty(),
        "CAS refusal has zero side effects"
    );
    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn another_intent_cannot_overlap_an_unfinished_or_unreconciled_operation() {
    let state = temp_state("busy");
    let mut first = begin_ok(&state, "intent-first", Some(24), 24);
    let error = begin(
        &state,
        "demo",
        "apply",
        "job-0002",
        "intent-second",
        Some(24),
        24,
    )
    .expect_err("prepared op must block another intent");
    assert_eq!(error.0, 409);
    assert_eq!(error.1, "operation_in_progress");
    assert_eq!(error.3.expect("facts")["operation_id"], first.operation_id);

    transition(&state, &mut first, "committing", None, None).expect("committing persisted");
    assert_eq!(
        load(&state, "demo", &first.operation_id).unwrap().status,
        "committing"
    );
    transition(
        &state,
        &mut first,
        "applied_unverified",
        Some(25),
        Some("abc".to_string()),
    )
    .expect("unverified persisted");
    let after_commit = load(&state, "demo", &first.operation_id).unwrap();
    assert_eq!(after_commit.status, "applied_unverified");
    assert_eq!(after_commit.new_model_version, Some(25));
    assert!(begin(
        &state,
        "demo",
        "apply",
        "job-0002",
        "intent-second",
        None,
        25
    )
    .is_err());

    // Even an unverified mismatch/unknown requires explicit reconciliation: never silently overwrite.
    transition(&state, &mut first, "needs_reconcile", None, None)
        .expect("uncertain state persisted");
    record_failure(
        &state,
        &mut first,
        "applied_unverified",
        "readback unavailable",
    );
    assert!(begin(
        &state,
        "demo",
        "apply",
        "job-0002",
        "intent-second",
        None,
        25
    )
    .is_err());

    // Only after recorded success can another intent start.
    record_success(
        &state,
        &mut first,
        serde_json::json!({"ok": true, "status": "readback-confirmed"}),
    )
    .expect("success persisted");
    let stored = load(&state, "demo", &first.operation_id).unwrap();
    assert_eq!(stored.status, "succeeded");
    assert_eq!(stored.original_response.as_ref().unwrap()["ok"], true);
    let next = begin(
        &state,
        "demo",
        "apply",
        "job-0002",
        "intent-second",
        Some(25),
        25,
    )
    .expect("terminal op releases next intent");
    assert_ne!(next.operation_id, first.operation_id);
    let _ = std::fs::remove_dir_all(&state);
}
