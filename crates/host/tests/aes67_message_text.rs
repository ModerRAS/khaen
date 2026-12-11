//! AES67 输入侧配置错误的**完整文案**（界面原样显示，必须带具体数字）。
//!
//! 与 `aes67_error_messages.rs` 的分工：那个文件只断言"消息里出现某个数字"，
//! 这里断言**整条字符串**——措辞、数字、合法区间、规则说明一起钉死，
//! 防止以后有人"顺手精简"成没有数字的模糊文案。
//!
//! 覆盖：AES67 输入配置（槽位越界 / 长度不符 / 重复槽位）、
//! 输入总线（带 stream index 的防御分支）、设置文件（映射、跨流槽位、模式、延迟、自动拼接）。

use khaen_host::aes67_bus::{Aes67InputBus, BusError, MAX_BUS_STREAMS};
use khaen_host::aes67_input::{Aes67InputConfig, InputError};
use khaen_host::aes67_settings::InputSettings;

fn config(
    channels: usize,
    output_channels: usize,
    map: Vec<u16>,
    block_frames: usize,
) -> Aes67InputConfig {
    Aes67InputConfig {
        channels,
        channels_map: map,
        output_channels,
        block_frames,
        ..Aes67InputConfig::default()
    }
}

fn settings_json(streams: &str) -> String {
    format!(r#"{{"schema":"khaen-aes67-input/v1","streams":[{streams}]}}"#)
}

fn build(text: &str, output_channels: usize) -> Result<(), String> {
    InputSettings::from_json(text)
        .map_err(|error| error.to_string())
        .and_then(|settings| {
            settings
                .build_runtime(48_000, 128, output_channels, 192)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
}

// ---------- AES67 输入配置（InputError） ----------

/// 槽位越界：必须同时给出「填的槽位 / 总线宽度 / 合法区间」。
#[test]
fn input_slot_out_of_range_prints_slot_width_and_valid_range() {
    let error = config(1, 22, vec![36], 128)
        .validate()
        .expect_err("slot 36 is outside a 22-wide bus");
    assert_eq!(
        error.to_string(),
        "bad config: channels_map slot 36 must be < output_channels 22 (the AES67 input bus is 22 channels wide; valid slots are 0..=21)"
    );
}

/// 长度不符：必须同时给出「实际槽位数 / 声道数」。
#[test]
fn input_map_length_mismatch_prints_both_numbers() {
    let error = config(8, 22, vec![0, 1], 128)
        .validate()
        .expect_err("2 slots cannot serve 8 channels");
    assert_eq!(
        error.to_string(),
        "bad config: channels_map has 2 slots but channels is 8 (one slot per RTP channel is required)"
    );
}

/// 重复槽位：必须点名重复的那个槽位值。
#[test]
fn input_duplicate_slot_prints_the_slot() {
    let error = config(2, 22, vec![5, 5], 128)
        .validate()
        .expect_err("slot 5 is used twice");
    assert_eq!(
        error.to_string(),
        "bad config: channels_map uses slot 5 more than once (each output slot may carry at most one RTP channel)"
    );
}

// ---------- 输入总线（BusError；防御分支一律带 stream index + 数字） ----------

/// 总线把「第几条流 + 内层配置错误的完整文案」一起报出来（不是只打印错误名）。
#[test]
fn bus_stream_error_prefixes_the_index() {
    let error = BusError::Stream {
        index: 1,
        error: InputError::ChannelsMapSlotOutOfRange {
            slot: 36,
            output_channels: 22,
        },
    };
    assert_eq!(
        error.to_string(),
        "input bus stream 1: bad config: channels_map slot 36 must be < output_channels 22 (the AES67 input bus is 22 channels wide; valid slots are 0..=21)"
    );
}

#[test]
fn bus_width_mismatch_prints_index_and_both_widths() {
    let streams = vec![config(1, 22, vec![0], 128), config(1, 8, vec![0], 128)];
    let error = Aes67InputBus::new_with_asrc(streams, None).expect_err("widths differ");
    assert_eq!(
        error.to_string(),
        "input bus stream 1 declares output_channels 8, but the bus is 22 channels wide"
    );
}

#[test]
fn bus_block_frames_mismatch_prints_index_and_both_lengths() {
    let streams = vec![config(1, 22, vec![0], 128), config(1, 22, vec![0], 64)];
    let error = Aes67InputBus::new_with_asrc(streams, None).expect_err("block frames differ");
    assert_eq!(
        error.to_string(),
        "input bus stream 1 declares block_frames 64, but the bus uses 128"
    );
}

#[test]
fn bus_too_many_streams_prints_count_and_limit() {
    let streams: Vec<Aes67InputConfig> = (0..=MAX_BUS_STREAMS)
        .map(|_| config(1, 22, vec![0], 128))
        .collect();
    let error = Aes67InputBus::new_with_asrc(streams, None).expect_err("too many streams");
    assert_eq!(
        error.to_string(),
        format!(
            "input bus has {} streams, limit {MAX_BUS_STREAMS}",
            MAX_BUS_STREAMS + 1
        )
    );
}

#[test]
fn bus_buffer_length_prints_both_lengths() {
    let mut bus =
        Aes67InputBus::new_with_asrc(vec![config(1, 22, vec![0], 128)], None).expect("bus");
    let error = bus.fill_block(&mut [0.0f32; 7]).expect_err("short buffer");
    assert_eq!(
        error.to_string(),
        "output buffer has 7 samples, expected 2816 (block_frames * output_channels)"
    );
}

#[test]
fn bus_stream_out_of_range_prints_index_and_count() {
    let mut bus =
        Aes67InputBus::new_with_asrc(vec![config(1, 22, vec![0], 128)], None).expect("bus");
    let error = bus
        .feed_packet(2, &[])
        .expect_err("stream 2 does not exist");
    assert_eq!(
        error.to_string(),
        "input bus stream index 2 is out of range (1 streams)"
    );
}

// ---------- 设置文件（InputSettings / SettingsError） ----------

#[test]
fn settings_map_length_prints_stream_index_and_both_numbers() {
    let text = settings_json(
        r#"{"group":"239.69.67.1","port":5004,"payload_type":96,"channels":8,"map":[0,1]}"#,
    );
    let error = build(&text, 22).expect_err("2 entries cannot serve 8 channels");
    assert_eq!(error, "streams[0].map has 2 entries but channels is 8");
}

#[test]
fn settings_cross_stream_slot_prints_both_streams_and_channels() {
    let text = settings_json(concat!(
        r#"{"group":"239.69.67.1","port":5004,"payload_type":96,"channels":4,"map":[0,1,2,3],"name":"A"}"#,
        ",",
        r#"{"group":"239.69.0.1","port":5004,"payload_type":96,"channels":2,"map":[3,4],"name":"B"}"#
    ));
    let error = build(&text, 22).expect_err("slot 3 is taken by stream 0");
    assert_eq!(
        error,
        "streams[1] (B 239.69.0.1:5004) channel 0 maps to input slot 3, which streams[0] (A 239.69.67.1:5004) channel 3 already uses; slots must not be shared between streams"
    );
}

#[test]
fn settings_auto_slots_over_width_prints_needed_and_available() {
    let text = settings_json(concat!(
        r#"{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":8}"#,
        ",",
        r#"{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":8}"#
    ));
    let error = build(&text, 10).expect_err("16 slots do not fit a 10-wide bus");
    assert_eq!(
        error,
        "auto slot assignment needs 16 input bus slots (streams[0]=8ch + streams[1]=8ch) but the input bus is only 10 wide; widen KHAEN_INPUT_CHANNELS or set map explicitly"
    );
}

#[test]
fn settings_mixing_auto_and_explicit_prints_counts_and_which_streams() {
    let text = settings_json(concat!(
        r#"{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2}"#,
        ",",
        r#"{"group":"239.69.16.151","port":5004,"payload_type":96,"channels":2,"map":[2,3]}"#
    ));
    let error = build(&text, 22).expect_err("mixed assignment is ambiguous");
    assert_eq!(
        error,
        "only 1 of 2 streams set map (streams[1]); either every stream sets map or none does; mixing auto and explicit slot assignment is ambiguous"
    );
}

#[test]
fn settings_unknown_mode_prints_the_value() {
    let text = settings_json(
        r#"{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],"mode":"borked"}"#,
    );
    let error = build(&text, 22).expect_err("unknown mode");
    assert_eq!(
        error,
        "streams[0].mode must be \"fixed\" or \"adaptive\", got borked"
    );
}

#[test]
fn settings_latency_out_of_range_prints_the_value() {
    let text = settings_json(
        r#"{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":2,"map":[0,1],"latency_ms":60.0}"#,
    );
    let error = build(&text, 22).expect_err("60 ms is out of range");
    assert_eq!(
        error,
        "streams[0].latency_ms must be within 1..=50 ms, got 60"
    );
}
