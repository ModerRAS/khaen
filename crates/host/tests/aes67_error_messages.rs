//! AES67 输入配置错误的**可读性**测试。
//!
//! 用户在手机端看到的原话是 `channels_map slot must be < output_channels`，
//! 没有任何数字——不知道合法范围，也不知道自己填了什么。
//! 这里把「消息必须带具体数字」钉死，防止以后退回到模糊文案。

use khaen_host::aes67_bus::{Aes67InputBus, BusError, MAX_BUS_STREAMS};
use khaen_host::aes67_input::{Aes67InputConfig, InputError};

fn config(channels: usize, output_channels: usize, map: Vec<u16>) -> Aes67InputConfig {
    Aes67InputConfig {
        channels,
        channels_map: map,
        output_channels,
        block_frames: 128,
        ..Aes67InputConfig::default()
    }
}

#[test]
fn slot_out_of_range_names_the_slot_and_the_bus_width() {
    // 现场：22 声道总线，前端把 map 推到 36。
    let error = config(1, 22, vec![36]).validate().expect_err("must reject");
    let text = error.to_string();
    assert!(text.contains("36"), "必须写明越界槽位，实际: {text}");
    assert!(text.contains("22"), "必须写明总线宽度，实际: {text}");
    assert!(text.contains("0..=21"), "必须写明合法范围，实际: {text}");
}

#[test]
fn map_length_mismatch_names_both_numbers() {
    let error = config(8, 22, vec![0, 1])
        .validate()
        .expect_err("must reject");
    let text = error.to_string();
    assert!(text.contains("2"), "必须写明实际槽位数，实际: {text}");
    assert!(text.contains("8"), "必须写明声道数，实际: {text}");
}

#[test]
fn duplicate_slot_names_the_slot() {
    let error = config(2, 22, vec![5, 5])
        .validate()
        .expect_err("must reject");
    let text = error.to_string();
    assert!(text.contains("slot 5"), "必须点名重复的槽位，实际: {text}");
}

#[test]
fn bus_stream_error_keeps_the_index_and_the_numbers() {
    // 总线把「第几条流 + 具体数字」一起报出来；曾经这里只打印错误名（没有数字）。
    let error = BusError::Stream {
        index: 1,
        error: InputError::ChannelsMapSlotOutOfRange {
            slot: 36,
            output_channels: 22,
        },
    };
    let text = error.to_string();
    assert!(text.contains("stream 1"), "必须写明流下标，实际: {text}");
    assert!(text.contains("36"), "必须写明槽位，实际: {text}");
    assert!(text.contains("22"), "必须写明总线宽度，实际: {text}");
}

#[test]
fn bus_width_mismatch_names_index_and_both_widths() {
    let streams = vec![config(1, 22, vec![0]), config(1, 8, vec![0])];
    let error = Aes67InputBus::new_with_asrc(streams, None).expect_err("must reject");
    let text = error.to_string();
    assert!(text.contains("stream 1"), "必须写明流下标，实际: {text}");
    assert!(
        text.contains("22") && text.contains("8"),
        "必须写明两个宽度，实际: {text}"
    );
}

#[test]
fn bus_too_many_streams_names_the_limit() {
    let streams: Vec<Aes67InputConfig> = (0..=MAX_BUS_STREAMS)
        .map(|_| config(1, 22, vec![0]))
        .collect();
    let error = Aes67InputBus::new_with_asrc(streams, None).expect_err("must reject");
    let text = error.to_string();
    assert!(
        text.contains(&(MAX_BUS_STREAMS + 1).to_string()),
        "实际: {text}"
    );
    assert!(
        text.contains(&MAX_BUS_STREAMS.to_string()),
        "必须写明上限，实际: {text}"
    );
}

#[test]
fn bus_buffer_length_names_both_lengths() {
    let mut bus = Aes67InputBus::new_with_asrc(vec![config(1, 22, vec![0])], None).expect("bus");
    let mut out = vec![0.0f32; 7];
    let error = bus.fill_block(&mut out).expect_err("must reject");
    let text = error.to_string();
    assert!(text.contains("7"), "必须写明实际长度，实际: {text}");
    assert!(
        text.contains("2816"),
        "必须写明期望长度 128*22，实际: {text}"
    );
}
