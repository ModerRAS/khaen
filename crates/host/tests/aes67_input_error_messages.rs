//! AES67 输入配置错误的**完整文案**：原因里必须出现「实际填的值 / 合法区间 / 上限值」。
//!
//! 现场问题（T320c）：界面上只看到 `channels must be in 1..=MAX_RTP_CHANNELS` 这种
//! **把常量名当文案**的原话——用户既不知道自己填了什么、也不知道合法上限是多少。
//! 这里按**整条字符串**钉死（不是 `contains`），与采集侧 `capture_error_messages.rs`、
//! 输入侧 `aes67_message_text.rs` 同一口径：措辞 + 实际值 + 合法区间一起锁住，
//! 防止以后有人"顺手精简"回没有数字的模糊文案。
//!
//! 覆盖：`Aes67InputConfig::validate` 的 8 条带数字的 `BadConfig` 文案
//! （multicast_addr / port / payload_type / sample_rate / channels / output_channels /
//! block_frames / jitter_target_frames，含容量推导分支），
//! 以及 3 条已有的带数字变体（槽位越界 / 长度不符 / 重复槽位）。
//!
//! `KHAEN_ASRC` 的两条 env 文案由 `aes67_input.rs` 模块内单测覆盖
//! （解析函数 `parse_asrc_interp` 是私有的；且集成测试里改进程环境变量会和并行用例互相干扰）。
//!
//! 数字口径（常量名 → 值，改常量时这里要一起改）：
//! - `MAX_RTP_CHANNELS` = 8
//! - `MAX_OUTPUT_CHANNELS` = 64
//! - `engine::MAX_BLOCK_FRAMES` = 8192
//! - `MAX_CAPACITY_FRAMES`（crate 内私有）= 65536；抖动环上限
//! - `u16::MAX` = 65535（RTP 端口上限）

use khaen_host::aes67_input::{
    Aes67Input, Aes67InputConfig, InputError, MAX_OUTPUT_CHANNELS, MAX_RTP_CHANNELS,
};
use khaen_host::engine::MAX_BLOCK_FRAMES;

/// 抖动环容量上限的**值**（crate 内常量 `MAX_CAPACITY_FRAMES` 是私有的，这里锁定数值）。
const JITTER_RING_LIMIT: usize = 65_536;

fn validate_error(config: &Aes67InputConfig) -> InputError {
    config.validate().expect_err("config must be rejected")
}

/// 断言整条文案，并顺带钉住稳定错误名（错误码/HTTP 映射不得因文案改造而变）。
fn assert_config_text(error: &InputError, expected: &str) {
    assert_eq!(error.to_string(), expected);
    assert_eq!(error.name(), "ERR_AES67_INPUT_CONFIG");
}

// ---------- 带具体数字的 BadConfig 文案 ----------

#[test]
fn channel_count_prints_the_value_and_the_rtp_limit() {
    // 0 声道（下界外）。
    let zero = Aes67InputConfig {
        channels: 0,
        channels_map: Vec::new(),
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&zero),
        &format!("bad config: channels 0 must be in 1..={MAX_RTP_CHANNELS}"),
    );
    // 超过 AES67 profile 每流上限（上界外）：必须回显填的值和上限值。
    let too_many = Aes67InputConfig {
        channels: MAX_RTP_CHANNELS + 1,
        channels_map: Vec::new(),
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&too_many),
        &format!(
            "bad config: channels {} must be in 1..={MAX_RTP_CHANNELS}",
            MAX_RTP_CHANNELS + 1
        ),
    );
}

#[test]
fn output_channel_count_prints_the_value_and_the_bus_limit() {
    let zero = Aes67InputConfig {
        output_channels: 0,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&zero),
        &format!("bad config: output_channels 0 must be in 1..={MAX_OUTPUT_CHANNELS}"),
    );
    let too_many = Aes67InputConfig {
        output_channels: MAX_OUTPUT_CHANNELS + 1,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&too_many),
        &format!(
            "bad config: output_channels {} must be in 1..={MAX_OUTPUT_CHANNELS}",
            MAX_OUTPUT_CHANNELS + 1
        ),
    );
}

#[test]
fn block_frames_prints_the_value_and_the_engine_limit() {
    let zero = Aes67InputConfig {
        block_frames: 0,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&zero),
        &format!("bad config: block_frames 0 must be in 1..={MAX_BLOCK_FRAMES}"),
    );
    let too_many = Aes67InputConfig {
        block_frames: MAX_BLOCK_FRAMES + 1,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&too_many),
        &format!(
            "bad config: block_frames {} must be in 1..={MAX_BLOCK_FRAMES}",
            MAX_BLOCK_FRAMES + 1
        ),
    );
}

#[test]
fn jitter_target_above_the_ring_limit_prints_both_numbers() {
    let config = Aes67InputConfig {
        jitter_target_frames: JITTER_RING_LIMIT + 1,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        &format!(
            "bad config: jitter_target_frames {} exceeds the jitter ring limit {JITTER_RING_LIMIT}",
            JITTER_RING_LIMIT + 1
        ),
    );
}

/// 预填目标没超上限、但「目标 + 4 块余量」推出的环容量超上限：也要给出三个数字。
#[test]
fn jitter_target_and_block_frames_print_the_needed_ring_size() {
    // wanted = max(4×8192, 60000 + 4×8192) = 92768 > 65536。
    let config = Aes67InputConfig {
        block_frames: MAX_BLOCK_FRAMES,
        jitter_target_frames: 60_000,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        &format!(
            "bad config: jitter_target_frames 60000 with block_frames {MAX_BLOCK_FRAMES} needs a jitter ring of 92768 frames, above the limit {JITTER_RING_LIMIT}"
        ),
    );
}

#[test]
fn sample_rate_zero_says_positive() {
    let config = Aes67InputConfig {
        sample_rate: 0,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        "bad config: sample_rate 0 must be positive",
    );
}

#[test]
fn port_zero_prints_the_valid_range() {
    let config = Aes67InputConfig {
        port: 0,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        "bad config: port 0 must be in 1..=65535 (0 is not a valid RTP port)",
    );
}

#[test]
fn payload_type_prints_the_value_and_the_dynamic_range() {
    for &payload_type in &[95u8, 128] {
        let config = Aes67InputConfig {
            payload_type,
            ..Aes67InputConfig::default()
        };
        assert_config_text(
            &validate_error(&config),
            &format!(
                "bad config: payload_type {payload_type} must be a dynamic RTP type in 96..=127"
            ),
        );
    }
}

#[test]
fn unspecified_multicast_address_prints_the_value_and_an_example() {
    let config = Aes67InputConfig {
        multicast_addr: std::net::Ipv4Addr::UNSPECIFIED,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        "bad config: multicast_addr 0.0.0.0 is not a concrete destination (use a multicast group such as 239.69.0.1 or a unicast local address; 0.0.0.0 means INADDR_ANY)",
    );
}

// ---------- 已有的带数字变体（改文案时不得退化） ----------

#[test]
fn map_slot_out_of_range_prints_slot_width_and_valid_range() {
    let config = Aes67InputConfig {
        channels: 1,
        channels_map: vec![36],
        output_channels: 22,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        "bad config: channels_map slot 36 must be < output_channels 22 (the AES67 input bus is 22 channels wide; valid slots are 0..=21)",
    );
}

#[test]
fn map_length_mismatch_prints_both_numbers() {
    let config = Aes67InputConfig {
        channels: 8,
        channels_map: vec![0, 1],
        output_channels: 22,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        "bad config: channels_map has 2 slots but channels is 8 (one slot per RTP channel is required)",
    );
}

#[test]
fn duplicate_map_slot_prints_the_slot() {
    let config = Aes67InputConfig {
        channels: 2,
        channels_map: vec![5, 5],
        output_channels: 22,
        ..Aes67InputConfig::default()
    };
    assert_config_text(
        &validate_error(&config),
        "bad config: channels_map uses slot 5 more than once (each output slot may carry at most one RTP channel)",
    );
}

// ---------- 构造路径：错误码与文案必须一路带到调用方 ----------

#[test]
fn input_construction_surfaces_the_numbered_message() {
    // 走真正构造路径（显式 interp/probe，不读进程环境变量），确认 validate 的消息原样上报。
    let config = Aes67InputConfig {
        channels: 0,
        channels_map: Vec::new(),
        ..Aes67InputConfig::default()
    };
    let error = Aes67Input::new_with_asrc_and_probe(config, None, false)
        .expect_err("0 channels must be rejected at construction");
    assert_config_text(&error, "bad config: channels 0 must be in 1..=8");
}

/// 旧文案把常量名当原因（`channels must be in 1..=MAX_RTP_CHANNELS`）：整改后不得再出现。
#[test]
fn messages_no_longer_leak_raw_constant_names() {
    let config = Aes67InputConfig {
        channels: 0,
        channels_map: Vec::new(),
        ..Aes67InputConfig::default()
    };
    let text = validate_error(&config).to_string();
    assert!(
        !text.contains("MAX_RTP_CHANNELS") && !text.contains("MAX_BLOCK_FRAMES"),
        "文案不得把常量名原样给用户: {text}"
    );
}
