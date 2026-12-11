//! ALSA 采集配置错误的**完整文案**：槽位/长度类原因必须带具体数字。
//!
//! 现场问题：用户在界面上只看到 `channels_map slot must be < input_channels`，
//! 既不知道自己填了哪个槽位、也不知道总线有多宽、能填到几。这里按**整条字符串**
//! 钉死，措辞与 AES67 侧（`InputError`）保持一致，同一类错误两处读起来一样。

use khaen_host::capture::{
    CaptureConfig, MAX_CAPTURE_CHANNELS, MAX_PENDING_BLOCKS, MIN_PENDING_BLOCKS,
};
use khaen_host::engine::MAX_BLOCK_FRAMES;

#[test]
fn slot_out_of_range_prints_slot_width_and_valid_range() {
    let config = CaptureConfig {
        channels: 1,
        channels_map: vec![36],
        input_channels: 22,
        ..CaptureConfig::default()
    };
    let error = config
        .validate()
        .expect_err("slot 36 is outside a 22-wide bus");
    assert_eq!(
        error.to_string(),
        "bad capture config: channels_map slot 36 must be < input_channels 22 (the capture input bus is 22 channels wide; valid slots are 0..=21)"
    );
}

#[test]
fn map_length_mismatch_prints_both_numbers() {
    let config = CaptureConfig {
        channels: 8,
        channels_map: vec![0, 1],
        input_channels: 22,
        ..CaptureConfig::default()
    };
    let error = config
        .validate()
        .expect_err("2 slots cannot serve 8 channels");
    assert_eq!(
        error.to_string(),
        "bad capture config: channels_map has 2 slots but channels is 8 (one slot per capture channel is required)"
    );
}

#[test]
fn duplicate_slot_prints_the_slot() {
    let config = CaptureConfig {
        channels: 2,
        channels_map: vec![5, 5],
        input_channels: 22,
        ..CaptureConfig::default()
    };
    let error = config.validate().expect_err("slot 5 is used twice");
    assert_eq!(
        error.to_string(),
        "bad capture config: channels_map uses slot 5 more than once (each input slot may carry at most one capture channel)"
    );
}

/// 同一条规则的另一个分支（槽位 ≥ 64 时走计数比较）：文案必须和上面完全一致。
#[test]
fn duplicate_slot_above_the_bitmask_range_prints_the_slot() {
    let config = CaptureConfig {
        channels: 2,
        channels_map: vec![100, 100],
        input_channels: 128,
        ..CaptureConfig::default()
    };
    let error = config.validate().expect_err("slot 100 is used twice");
    assert_eq!(
        error.to_string(),
        "bad capture config: channels_map uses slot 100 more than once (each input slot may carry at most one capture channel)"
    );
}

#[test]
fn channel_count_range_prints_the_value_and_the_limit() {
    let config = CaptureConfig {
        channels: 0,
        channels_map: Vec::new(),
        ..CaptureConfig::default()
    };
    let error = config.validate().expect_err("0 channels is invalid");
    assert_eq!(
        error.to_string(),
        format!("bad capture config: channels 0 must be in 1..={MAX_CAPTURE_CHANNELS}")
    );
}

#[test]
fn block_frames_range_prints_the_value_and_the_limit() {
    let config = CaptureConfig {
        block_frames: 0,
        ..CaptureConfig::default()
    };
    let error = config.validate().expect_err("0 frames is invalid");
    assert_eq!(
        error.to_string(),
        format!("bad capture config: block_frames 0 must be in 1..={MAX_BLOCK_FRAMES}")
    );
}

#[test]
fn pending_blocks_range_prints_the_value_and_the_limits() {
    let config = CaptureConfig {
        pending_blocks: 1,
        ..CaptureConfig::default()
    };
    let error = config
        .validate()
        .expect_err("1 pending block is below the minimum");
    assert_eq!(
        error.to_string(),
        format!(
            "bad capture config: pending_blocks 1 must be in {MIN_PENDING_BLOCKS}..={MAX_PENDING_BLOCKS}"
        )
    );
}
