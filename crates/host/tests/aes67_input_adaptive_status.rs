//! `Aes67InputStats.adaptive` 状态出口：fixed 与 adaptive 两种模式的可观测差异。

use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig};

fn config(adaptive: bool) -> Aes67InputConfig {
    Aes67InputConfig {
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: 128,
        jitter_target_frames: 192,
        adaptive,
        ..Aes67InputConfig::default()
    }
}

#[test]
fn default_config_reports_fixed_mode_and_keeps_latency() {
    let input = Aes67Input::new(config(false)).expect("input");
    let stats = input.stats();
    assert_eq!(stats.adaptive.mode, "fixed", "默认必须是 fixed");
    assert_eq!(stats.adaptive.mode_source, "default");
    assert_eq!(stats.adaptive.target_frames, 192, "默认仍是 4 ms");
    assert_eq!(stats.adaptive.adjustments, 0);
    assert!(!stats.adaptive.starting);
}

#[test]
fn adaptive_config_reports_adaptive_mode() {
    let input = Aes67Input::new(config(true)).expect("input");
    let stats = input.stats();
    assert_eq!(stats.adaptive.mode, "adaptive", "配置开关必须体现在状态里");
    assert_eq!(stats.adaptive.mode_source, "config");
    assert_eq!(stats.adaptive.target_frames, 192, "初始目标仍是配置值");
}

#[test]
fn disabled_mode_never_counts_adjustments() {
    let mut input = Aes67Input::new(config(false)).expect("input");
    for _ in 0..1000 {
        assert!(!input.poll_adaptive(128, 2_666_666), "关闭时不允许产生决策");
    }
    assert_eq!(input.stats().adaptive.adjustments, 0);
}
