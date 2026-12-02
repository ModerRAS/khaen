//! 故障隔离测试：last-good 保留、安全静音、欠载/溢出阈值、显式恢复。

use khaen_host::safety::{
    FaultReason, RecoveryError, RuntimeState, SafetyPolicy, SafetySupervisor,
};

fn supervisor() -> SafetySupervisor {
    let mut supervisor = SafetySupervisor::new(SafetyPolicy::default());
    supervisor.start();
    supervisor
}

#[test]
fn successful_commit_advances_last_good() {
    let mut supervisor = supervisor();
    supervisor.note_commit_applied(7);
    let status = supervisor.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert_eq!(status.active_version, Some(7));
    assert_eq!(status.last_good_version, Some(7));
    assert!(!supervisor.requires_mute());
}

#[test]
fn failed_commit_keeps_last_good_and_safe_mutes() {
    let mut supervisor = supervisor();
    supervisor.note_commit_applied(7);
    supervisor.note_commit_failed("version 8 admission rejected");
    let status = supervisor.status();
    assert_eq!(status.state, RuntimeState::Faulted);
    assert!(supervisor.requires_mute());
    assert_eq!(status.active_version, Some(7), "失败版本不得变成现役");
    assert_eq!(status.last_good_version, Some(7));
    assert_eq!(
        status.last_fault.as_ref().unwrap().reason,
        FaultReason::CommitFailed
    );
    assert_eq!(status.total_faults, 1);
}

#[test]
fn consecutive_underruns_trigger_safe_mute() {
    let mut supervisor = supervisor();
    assert!(!supervisor.note_underrun());
    assert!(!supervisor.note_underrun());
    assert!(!supervisor.requires_mute(), "偶发欠载不该静音");
    assert!(supervisor.note_underrun(), "第 3 次连续欠载必须进安全静音");
    assert_eq!(supervisor.state(), RuntimeState::Faulted);
    assert!(supervisor.requires_mute());
    let status = supervisor.status();
    assert_eq!(status.consecutive_underruns, 3);
    let fault = status.last_fault.as_ref().unwrap();
    assert_eq!(fault.reason, FaultReason::Underrun);
    assert_eq!(fault.scope, khaen_host::safety::FaultScope::Input);
    assert_eq!(
        fault.recoverability,
        khaen_host::safety::Recoverability::Automatic
    );
    assert_eq!(
        fault.action,
        khaen_host::safety::RecoveryAction::EnterCalibrationOrResumeInput
    );
    assert!(fault.calibration_bypassable());
}

#[test]
fn a_good_block_resets_the_underrun_counter() {
    let mut supervisor = supervisor();
    assert!(!supervisor.note_underrun());
    assert!(!supervisor.note_underrun());
    supervisor.note_block_ok();
    assert!(!supervisor.note_underrun(), "计数清零后重新计数");
    assert_eq!(supervisor.status().consecutive_underruns, 1);
    assert_eq!(supervisor.state(), RuntimeState::Running);
}

#[test]
fn consecutive_overruns_trigger_safe_mute() {
    let mut supervisor = supervisor();
    assert!(!supervisor.note_overrun());
    assert!(!supervisor.note_overrun());
    assert!(supervisor.note_overrun());
    assert_eq!(supervisor.state(), RuntimeState::Faulted);
    assert_eq!(
        supervisor.status().last_fault.as_ref().unwrap().reason,
        FaultReason::Overrun
    );
}

#[test]
fn processor_fault_is_immediate() {
    let mut supervisor = supervisor();
    supervisor.note_processor_fault("stage returned error");
    assert_eq!(supervisor.state(), RuntimeState::Faulted);
    assert!(supervisor.requires_mute());
    assert_eq!(
        supervisor.status().last_fault.as_ref().unwrap().message,
        "stage returned error"
    );
}

#[test]
fn recovery_must_be_explicit() {
    let mut supervisor = supervisor();
    assert_eq!(supervisor.clear_fault(), Err(RecoveryError::NotFaulted));
    supervisor.note_processor_fault("boom");
    supervisor.clear_fault().expect("clear");
    assert_eq!(supervisor.state(), RuntimeState::Running);
    assert!(!supervisor.requires_mute());
    assert_eq!(supervisor.status().total_faults, 1, "历史故障数不清零");
}

#[test]
fn user_mute_is_independent_of_fault_state() {
    let mut supervisor = supervisor();
    supervisor.set_user_mute(true);
    assert_eq!(supervisor.state(), RuntimeState::Muted);
    assert!(supervisor.requires_mute());

    supervisor.clear_fault().expect_err("muted is not faulted");

    supervisor.note_processor_fault("boom");
    supervisor.clear_fault().expect("clear");
    assert_eq!(
        supervisor.state(),
        RuntimeState::Muted,
        "用户静音仍然生效，恢复后回到 muted"
    );

    supervisor.set_user_mute(false);
    assert_eq!(supervisor.state(), RuntimeState::Running);
    assert!(!supervisor.requires_mute());
}

// ---- 输入域故障自愈（v0.1.88）---------------------------------------------
//
// 背景：AES67 源偶发一连串欠载会进 Faulted（fail-closed），而 daemon 没有清除端点，
// 输入恢复后状态仍旧锁死，用户只能重启 rt-host。这里验证：只有 Recoverability::Automatic
// 的故障会在连续正常块后自动解除，处理器/切图故障仍然必须显式恢复。

#[test]
fn automatic_input_fault_clears_after_clean_blocks() {
    let policy = SafetyPolicy {
        auto_clear_clean_blocks: 4,
        ..SafetyPolicy::default()
    };
    let mut supervisor = SafetySupervisor::new(policy);
    supervisor.start();
    for _ in 0..3 {
        supervisor.note_underrun();
    }
    assert_eq!(supervisor.status().state, RuntimeState::Faulted);
    assert!(supervisor.status().fault_latched);
    for _ in 0..3 {
        supervisor.note_block_ok();
    }
    let status = supervisor.status();
    assert_eq!(status.state, RuntimeState::Faulted, "未到阈值不得恢复");
    assert_eq!(status.auto_clear_blocks_left, 1);
    supervisor.note_block_ok();
    let status = supervisor.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(!status.fault_latched);
    assert!(!supervisor.fault_requires_mute());
    // 故障记录与累计计数保留：界面仍能显示"曾发生过，已自动恢复"。
    assert_eq!(status.total_faults, 1);
    assert_eq!(
        status.last_fault.map(|fault| fault.reason),
        Some(FaultReason::Underrun)
    );
}

#[test]
fn automatic_clear_restores_user_mute_state() {
    let policy = SafetyPolicy {
        auto_clear_clean_blocks: 2,
        ..SafetyPolicy::default()
    };
    let mut supervisor = SafetySupervisor::new(policy);
    supervisor.start();
    supervisor.set_user_mute(true);
    assert_eq!(supervisor.status().state, RuntimeState::Muted);
    for _ in 0..3 {
        supervisor.note_underrun();
    }
    assert_eq!(supervisor.status().state, RuntimeState::Faulted);
    for _ in 0..2 {
        supervisor.note_block_ok();
    }
    // 自动恢复不能顺手把用户静音解掉。
    assert_eq!(supervisor.status().state, RuntimeState::Muted);
    assert!(supervisor.requires_mute());
    assert!(supervisor.user_mute_requested());
}

#[test]
fn non_automatic_fault_never_auto_clears() {
    let policy = SafetyPolicy {
        auto_clear_clean_blocks: 2,
        ..SafetyPolicy::default()
    };
    let mut supervisor = SafetySupervisor::new(policy);
    supervisor.start();
    supervisor.note_processor_fault("graph execution failed");
    assert_eq!(supervisor.status().state, RuntimeState::Faulted);
    for _ in 0..64 {
        supervisor.note_block_ok();
    }
    assert_eq!(
        supervisor.status().state,
        RuntimeState::Faulted,
        "处理器故障必须显式恢复"
    );
    assert_eq!(supervisor.status().auto_clear_blocks_left, 0);
    supervisor
        .clear_fault()
        .expect("explicit clear still works");
    assert_eq!(supervisor.status().state, RuntimeState::Running);
}

#[test]
fn new_fault_resets_auto_clear_progress() {
    let policy = SafetyPolicy {
        auto_clear_clean_blocks: 4,
        ..SafetyPolicy::default()
    };
    let mut supervisor = SafetySupervisor::new(policy);
    supervisor.start();
    for _ in 0..3 {
        supervisor.note_underrun();
    }
    for _ in 0..3 {
        supervisor.note_block_ok();
    }
    assert_eq!(supervisor.status().auto_clear_blocks_left, 1);
    // 又掉一次：倒计时从头开始，不允许半途累积成"已恢复"。
    for _ in 0..3 {
        supervisor.note_underrun();
    }
    assert_eq!(supervisor.status().state, RuntimeState::Faulted);
    assert_eq!(supervisor.status().auto_clear_blocks_left, 4);
}
