//! T340：自适应延迟控制器的收敛判据（2026-12-12 N150 现场缺陷的回归测试）。
//!
//! 现场缺陷：adaptive 之后目标约 1 s 一次在 256/384 之间来回震荡，2 分钟 116 次调整，
//! 最终仍是 256 帧（5.33 ms），而探针实测最多晚 6 ms；underruns 从 81 次/分钟涨到 644 次/分钟。
//!
//! 本文件按用户提的五条硬要求逐条覆盖：
//! 1. 两次调整之间至少 30 s 驻留，抬升后的驻留期内禁止下调；
//! 2. 下调只在「自上次抬升以来 0 欠载且持续 >= 300 s」+「目标明显高于最近需求」时发生，
//!    每次 <= 1 块，且永不低于 floor（最近一次欠载证据时的目标 + 一块余量）；
//! 3. 抬升按实测缺口一步到位（探针迟到峰值 / 累计峰值），没有证据不许乱加；
//! 4. 状态可解释：调整记录带 cause（underrun_raise / deficit_raise / drain_after_stable），
//!    last_decision 给出 floor_guard / capped_at_max 等解释字段；
//! 5. 上限沿用 max_frames（绝对 1536，生产环另受抖动环余量约束），到顶停住并报 capped。
//!
//! 现场实测分布的参考值（发送端给，48 kHz、128 帧块）：
//! p50 312 us、p90 775 us、max 7374 us（约 8 分钟一次），跨构建 p99 约 10.2 ms。
//! 按缺口公式 ceil(late / 2.667 ms) + 1 块：7374 us => 4 块 = 512 帧 = 10.67 ms。

use khaen_aoip_aes67::latency::Reason;
use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig, BlockStatus};
use khaen_host::input_latency::{AdaptiveCause, AdaptiveConfig, AdaptiveLatency};
use khaen_host::input_probe::ProbeWindow;

const BLOCK: u64 = 128;
const BLOCK_NS: u64 = 2_666_666;
const MS: u64 = 1_000_000;
/// 用户要求的最小驻留：30 s。
const DWELL_NS: u64 = 30_000_000_000;
/// 下调需要的干净状态：10 个驻留 = 300 s。
const STABLE_NS: u64 = 300_000_000_000;

/// 生产配置同式：128 帧块 + 1024 帧环 => 目标上限 512 帧（10.67 ms）。
fn production() -> AdaptiveConfig {
    AdaptiveConfig::for_ring(BLOCK, 1024)
}

/// 零迟到（负 = 早到，不构成缺口）。
fn calm() -> ProbeWindow {
    ProbeWindow {
        min_ns: -500_000,
        max_ns: 0,
        samples: 64,
    }
}

/// 有迟到峰值的窗口（max_ns = 窗口内最大迟到，ns）。
fn late(max_ns: i64) -> ProbeWindow {
    ProbeWindow {
        min_ns: -100_000,
        max_ns,
        samples: 64,
    }
}

#[test]
fn deficit_raise_is_one_shot_at_the_field_spike_size() {
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    let decision = adaptive
        .poll(Some(late(7_374_000)), None, 4_000 * MS, BLOCK, BLOCK_NS)
        .expect("现场 7.374 ms 的迟到尖峰必须触发一次抬升");
    assert_eq!(decision.before_frames, 192);
    assert_eq!(
        decision.target_frames, 512,
        "ceil(7.374/2.667)=3 块 + 1 块余量 = 4 块 = 512 帧（10.67 ms），落在 480-576 建议区间"
    );
    assert_eq!(decision.cause, AdaptiveCause::DeficitRaise);
    assert_eq!(decision.reason, Reason::Raise);
    assert_eq!(decision.deficit_frames, 512);
    assert_eq!(decision.floor_frames, 0, "没有欠载证据时没有 floor");
    assert_eq!(adaptive.status(192).max_frames, 512);
}

#[test]
fn cumulative_probe_peak_raises_even_when_the_window_is_calm() {
    // 单轮询窗口只覆盖几毫秒，偶尔一次的迟到尖峰可能整段落在两次轮询之间；
    // 累计峰值（自上次时间线重建）必须也能作为证据。
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    let decision = adaptive
        .poll(Some(calm()), Some(7_374_000), 4_000 * MS, BLOCK, BLOCK_NS)
        .expect("累计峰值有缺口就必须抬");
    assert_eq!(decision.target_frames, 512);
    assert_eq!(decision.cause, AdaptiveCause::DeficitRaise);
}

#[test]
fn no_evidence_no_raise_but_one_slow_lower_after_ten_dwells() {
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    let mut decisions = Vec::new();
    for step in 0..900u64 {
        let now_ns = (step + 1) * 1_000 * MS;
        if let Some(decision) = adaptive.poll(Some(calm()), None, now_ns, BLOCK, BLOCK_NS) {
            decisions.push((now_ns, decision));
        }
    }
    assert!(
        decisions.iter().all(|(_, d)| d.reason != Reason::Raise),
        "没有迟到/欠载证据时一次抬升都不许发生"
    );
    assert_eq!(
        decisions.len(),
        1,
        "15 分钟里只允许 300 s 之后的那一次一块下调"
    );
    assert!(decisions[0].0 >= STABLE_NS, "下调最早在 300 s 干净窗口之后");
    assert_eq!(decisions[0].1.target_frames, 128);
    assert_eq!(decisions[0].1.cause, AdaptiveCause::DrainAfterStable);
}

#[test]
fn dwell_holds_second_raise_for_thirty_seconds() {
    let config = AdaptiveConfig {
        min_frames: 128,
        ..AdaptiveConfig::default()
    };
    let mut adaptive = AdaptiveLatency::enabled(config, 192);
    let first = adaptive
        .poll(Some(late(7_374_000)), None, 4_000 * MS, BLOCK, BLOCK_NS)
        .expect("第一次抬升");
    assert_eq!(first.target_frames, 512);
    // 抬升后 1 s：缺口更大也不许动（旧实现正是这里开始 1 s 震荡）。
    assert!(adaptive
        .poll(Some(late(10_200_000)), None, 5_000 * MS, BLOCK, BLOCK_NS)
        .is_none());
    assert_eq!(
        adaptive.status(192).last_decision.as_str(),
        "dwell_hold",
        "驻留期内必须给出 dwell_hold，而不是静默"
    );
    // 抬升后 30 s：驻留到期，缺口 5 块 = 640 帧，一步到位。
    let second = adaptive
        .poll(Some(late(10_200_000)), None, 34_000 * MS, BLOCK, BLOCK_NS)
        .expect("驻留到期后允许第二次抬升");
    assert_eq!(second.before_frames, 512);
    assert_eq!(second.target_frames, 640);
    assert!(
        second.at_ns - first.at_ns >= DWELL_NS,
        "两次调整间隔必须 >= 30 s"
    );
}

#[test]
fn lower_needs_three_hundred_seconds_and_moves_one_block_at_a_time() {
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    let raise = adaptive
        .poll(Some(late(7_374_000)), None, 4_000 * MS, BLOCK, BLOCK_NS)
        .expect("抬升到 512");
    assert_eq!(raise.target_frames, 512);
    // 100 s：驻留早过，但干净窗口不足 300 s。
    assert!(adaptive
        .poll(Some(calm()), None, 100_000 * MS, BLOCK, BLOCK_NS)
        .is_none());
    assert_eq!(adaptive.status(192).last_decision.as_str(), "stable_hold");
    // 303 s：仍差 1 s（起点 4 s）。
    assert!(adaptive
        .poll(Some(calm()), None, 303_000 * MS, BLOCK, BLOCK_NS)
        .is_none());
    // 304 s：300 s 干净窗口到，只降一块。
    let first_lower = adaptive
        .poll(Some(calm()), None, 304_000 * MS, BLOCK, BLOCK_NS)
        .expect("300 s 无欠载后降一块");
    assert_eq!(first_lower.before_frames, 512);
    assert_eq!(first_lower.target_frames, 384);
    assert_eq!(first_lower.cause, AdaptiveCause::DrainAfterStable);
    // 305 s：驻留重新计时，不许连着降。
    assert!(adaptive
        .poll(Some(calm()), None, 305_000 * MS, BLOCK, BLOCK_NS)
        .is_none());
    // 605 s：又积满 300 s 干净窗口，再降一块。
    let second_lower = adaptive
        .poll(Some(calm()), None, 605_000 * MS, BLOCK, BLOCK_NS)
        .expect("再积满 300 s 后降第二块");
    assert_eq!(second_lower.before_frames, 384);
    assert_eq!(second_lower.target_frames, 256);
    let gaps = [second_lower.at_ns - first_lower.at_ns];
    assert!(gaps[0] >= STABLE_NS, "两次下调之间必须隔 300 s 干净窗口");
}

#[test]
fn floor_guard_never_lowers_below_last_underrun_target_plus_margin() {
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    // 192 帧时真欠载：抬到 384（192 + 1 块余量，按块对齐），floor = 192 + 128 = 320。
    adaptive.note_underrun(4_100 * MS);
    let raise = adaptive
        .poll(Some(calm()), None, 4_200 * MS, BLOCK, BLOCK_NS)
        .expect("欠载证据必须抬升");
    assert_eq!(raise.target_frames, 384);
    assert_eq!(raise.cause, AdaptiveCause::UnderrunRaise);
    assert_eq!(raise.floor_frames, 320);
    // 300 s 后想从 384 降到 256：低于 floor 320，必须被 floor_guard 挡住。
    assert!(adaptive
        .poll(Some(calm()), None, 304_300 * MS, BLOCK, BLOCK_NS)
        .is_none());
    assert_eq!(adaptive.target_frames(), Some(384));
    let status = adaptive.status(192);
    assert_eq!(status.floor_frames, 320);
    assert_eq!(status.last_underrun_at_ns, 4_100 * MS);
    assert_eq!(status.last_decision.as_str(), "floor_guard");
    // 再过 300 s 也一样：失败记忆不按时间衰减（不做周期盲探）。
    assert!(adaptive
        .poll(Some(calm()), None, 700_000 * MS, BLOCK, BLOCK_NS)
        .is_none());
    assert_eq!(adaptive.target_frames(), Some(384));
}

#[test]
fn underrun_escalation_is_immediate_but_not_a_ratchet() {
    let config = AdaptiveConfig {
        min_frames: 128,
        ..AdaptiveConfig::default()
    };
    let mut adaptive = AdaptiveLatency::enabled(config, 192);
    let first = adaptive
        .poll(Some(late(7_374_000)), None, 4_000 * MS, BLOCK, BLOCK_NS)
        .expect("抬升到 512");
    assert_eq!(first.target_frames, 512);
    // 0.5 s 后真欠载，而且实测缺口（10.2 ms）比当前目标还大：最高级别证据，
    // 立即一步到缺口（不受驻留限制；抬升是单调的，不会震荡）。
    adaptive.note_underrun(4_500 * MS);
    let escalated = adaptive
        .poll(Some(late(10_200_000)), None, 4_600 * MS, BLOCK, BLOCK_NS)
        .expect("真欠载 + 更大缺口必须立即抬");
    assert_eq!(escalated.before_frames, 512);
    assert_eq!(escalated.target_frames, 640);
    assert_eq!(escalated.cause, AdaptiveCause::UnderrunRaise);
    assert_eq!(escalated.floor_frames, 640, "floor = 欠载时目标 512 + 128");
    // 再来一次欠载但缺口没变大：ASRC 还在爬升，按驻留限速，防止按块连涨到上限。
    adaptive.note_underrun(4_900 * MS);
    assert!(adaptive
        .poll(Some(calm()), None, 5_000 * MS, BLOCK, BLOCK_NS)
        .is_none());
    assert_eq!(adaptive.target_frames(), Some(640));
    assert_eq!(adaptive.status(192).last_decision.as_str(), "dwell_hold");
    // 驻留期满后又欠载一次：缺口 768 = 640 + 128，涨一块。
    adaptive.note_underrun(34_900 * MS);
    let second = adaptive
        .poll(Some(calm()), None, 35_000 * MS, BLOCK, BLOCK_NS)
        .expect("驻留期满的欠载抬升");
    assert_eq!(second.target_frames, 768);
    assert_eq!(second.cause, AdaptiveCause::UnderrunRaise);
}

#[test]
fn capped_at_max_is_reported_in_the_status() {
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    let decision = adaptive
        .poll(Some(late(200_000_000)), None, 4_000 * MS, BLOCK, BLOCK_NS)
        .expect("缺口再大也要抬到上限");
    assert_eq!(decision.target_frames, 512, "停在生产环允许的最大目标");
    let status = adaptive.status(192);
    assert!(status.capped, "被上限截住必须暴露 capped");
    assert_eq!(status.max_frames, 512);
    assert_eq!(status.last_decision.as_str(), "capped_at_max");
}

#[test]
fn oscillating_evidence_never_adjusts_faster_than_dwell() {
    // 模拟 20 分钟：迟到峰值在 1 ms 与 7.4 ms 之间来回跳（就是现场那种"一好一坏"的探针序列）。
    // 每次调整之间必须 >= 30 s；不允许再出现秒级震荡。
    let mut adaptive = AdaptiveLatency::enabled(production(), 192);
    let mut times = Vec::new();
    for step in 0..1_200u64 {
        let now_ns = 4_000 * MS + step * 1_000 * MS;
        let window = if step.is_multiple_of(2) {
            late(1_000_000)
        } else {
            late(7_374_000)
        };
        if adaptive
            .poll(Some(window), None, now_ns, BLOCK, BLOCK_NS)
            .is_some()
        {
            times.push(now_ns);
        }
    }
    assert!(
        times.len() >= 2,
        "交替证据下至少要有两次调整，实际 {}",
        times.len()
    );
    for pair in times.windows(2) {
        assert!(
            pair[1] - pair[0] >= DWELL_NS,
            "两次调整间隔 {} ns < 30 s 驻留",
            pair[1] - pair[0]
        );
    }
    assert!(
        times.len() <= 12,
        "20 分钟最多十几次调整（现场 2 分钟 116 次），实际 {}",
        times.len()
    );
    let target = adaptive.target_frames().expect("目标是真值");
    assert!(
        (192..=512).contains(&target),
        "目标必须落在 [配置值, 环上限] 内，实际 {target}"
    );
}

// ---------------------------------------------------------------------------
// 生产链接线：真欠载事件 -> 控制器证据 -> 快照出口
// ---------------------------------------------------------------------------

const PT: u8 = 96;
const SSRC: u32 = 0x0bad_cafe;

fn packet(sequence: u16, timestamp: u32) -> Vec<u8> {
    let samples = 128 * 2;
    let mut out = vec![0u8; 12 + samples * 3];
    out[0] = 0x80;
    out[1] = PT;
    out[2..4].copy_from_slice(&sequence.to_be_bytes());
    out[4..8].copy_from_slice(&timestamp.to_be_bytes());
    out[8..12].copy_from_slice(&SSRC.to_be_bytes());
    out
}

fn input_config() -> Aes67InputConfig {
    Aes67InputConfig {
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: 128,
        sample_rate: 48_000,
        payload_type: PT,
        jitter_target_frames: 192,
        adaptive: true,
        ..Aes67InputConfig::default()
    }
}

#[test]
fn real_underrun_feeds_the_production_snapshot() {
    let mut input = Aes67Input::new_with_asrc(input_config(), None).expect("input");
    // 预填：无 ASRC 时 gate = max(block, jitter_target) = 512 帧 = 4 包。
    for index in 0..4u16 {
        input
            .feed_packet(&packet(index, u32::from(index) * 128))
            .expect("feed");
    }
    let mut block = vec![0.0f32; 128 * 2];
    let mut now = 4_000 * MS;
    assert_eq!(
        input.fill_block_at(&mut block, now, 0).status,
        BlockStatus::Filled
    );
    // 不再喂包：水位耗尽后必然欠载（带真实时刻）。
    let mut underrun_at = None;
    for _ in 0..16 {
        now += BLOCK_NS;
        if input.fill_block_at(&mut block, now, 0).status == BlockStatus::Underrun {
            underrun_at = Some(now);
            break;
        }
    }
    let underrun_at = underrun_at.expect("水位耗尽后必须出现欠载块");
    // 下一拍轮询消费欠载证据：192 + 1 块余量 = 384 帧，floor = 192 + 128 = 320。
    assert!(input.poll_adaptive_at(BLOCK, BLOCK_NS, underrun_at + BLOCK_NS));
    let snapshot = input.adaptive_snapshot();
    assert_eq!(snapshot.adjustments, 1);
    assert_eq!(snapshot.target_frames, 384);
    assert_eq!(snapshot.floor_frames, 320);
    assert_eq!(snapshot.last_underrun_at_ns, underrun_at);
    assert_eq!(snapshot.last_decision, "underrun_raise");
    assert!(!snapshot.capped);
    assert_eq!(input.stats().adaptive.target_frames, 384);
    let recent = snapshot.recent_adjustments;
    assert_eq!(recent.len(), 1);
    let record = recent.as_slice()[0];
    assert_eq!(record.before_frames, 192);
    assert_eq!(record.after_frames, 384);
    assert_eq!(record.reason, Reason::Raise);
    assert_eq!(record.cause, AdaptiveCause::UnderrunRaise);
    assert_eq!(record.floor_frames, 320);
    assert_eq!(record.at_ns, underrun_at + BLOCK_NS);
    // 反复欠载也只能等驻留：生产环 512 上限下第二拍不再有调整空间。
    assert!(!input.poll_adaptive_at(BLOCK, BLOCK_NS, underrun_at + 2 * BLOCK_NS));
}
