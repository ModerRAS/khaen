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

/// KHAEN_JITTER_MIN_FRAMES：自适应目标下限。初始目标低于下限时，构造即被夹到下限；
/// 之后控制器永远不会把目标降到下限以下（这里只验构造口径，稳定期下调由 input_latency 单测覆盖）。
#[test]
fn adaptive_min_frames_clamps_initial_target_up_to_the_floor() {
    let mut cfg = config(true);
    cfg.jitter_target_frames = 128; // 初始低于下限
    cfg.adaptive_min_frames = 384;
    let snapshot = Aes67Input::new(cfg).expect("input").adaptive_snapshot();
    assert_eq!(snapshot.target_frames, 384, "初始目标必须被夹到下限");
    assert_eq!(snapshot.max_frames, 512, "环上限不变（1024 环 - 4 块）");
}

/// 下限超过环上限时由 bounds() 收敛到 max_frames，不 panic、不越界。
#[test]
fn adaptive_min_frames_above_ring_ceiling_converges_to_max() {
    let mut cfg = config(true);
    cfg.adaptive_min_frames = 1536;
    let snapshot = Aes67Input::new(cfg).expect("input").adaptive_snapshot();
    assert_eq!(snapshot.target_frames, 512, "夹到环上限");
    assert_eq!(snapshot.max_frames, 512);
}
