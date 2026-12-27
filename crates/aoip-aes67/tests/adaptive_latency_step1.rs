//! p2p偏差口径与欠载抬升修订 第 1 步的**对外契约**验收：只用 `khaen_aoip_aes67::latency` 的公开 API，
//! 不碰 crate 内部（host / rt-host 将来接入时看到的就是这一套）。
//!
//! 钉四件事：
//! 1. **p2p 口径**：实测窗口（max = 2.918 ms、min = −1.996 ms）两种口径都得 3 块 = 384 帧，
//!    而「分别取整再相加」那 4 块 = 512 帧是**反例**（禁止的写法，不许撞回来）；
//! 2. **欠载窗口抬升**：`max(target + 1 块, p95 + 1 块)` + 32 ms 硬顶 + `capped`；
//! 3. **估计量如实上报**：`estimator` 只有 `p95_subwindow` / `max` 两个值，无静默切换；
//! 4. **关闭即逐位一致**：`enabled = false` 时目标、决策、状态全部停在改造前。
//!
//! 真机的 p2p / p95 采样与子窗口切分在 jitter 侧（第 2 步），本文件只喂统计值。

// 用到 0.2.12 起标废弃的 jitter::ProbeWindow（旧数据面探针）；本测试是 latency 契约验收，不是新路径。
#![allow(deprecated)]

use khaen_aoip_aes67::jitter::ProbeWindow;
use khaen_aoip_aes67::latency::{
    self, Controller, ControllerConfig, DrainDecision, DrainEvidence, Estimator, Reason,
    MIN_SUBWINDOW_SAMPLES, P95_SUBWINDOWS,
};

/// 48 kHz / 128 帧块 = 2.666667 ms。
const BLOCK_FRAMES: u64 = 128;
const BLOCK_NS: u64 = 2_666_666;

fn window(min_ns: i64, max_ns: i64) -> ProbeWindow {
    ProbeWindow {
        min_ns,
        max_ns,
        samples: 4_800,
    }
}

/// 实测窗口：2026-12-12 抓包，max = +2.918 ms、min = −1.996 ms。
fn measured_window() -> ProbeWindow {
    window(-1_996_000, 2_918_000)
}

fn adaptive_config() -> ControllerConfig {
    ControllerConfig::default()
}

/// 分步取整反例：两种口径都得 3 块 = 384 帧。
#[test]
fn measured_window_needs_three_blocks_in_both_readings() {
    let cfg = adaptive_config();
    let w = measured_window();
    assert_eq!(latency::p2p_ns(&w), 4_914_000);
    assert_eq!(latency::p2p_blocks(&w, BLOCK_NS), 2);
    assert_eq!(cfg.needed_frames(&w, BLOCK_FRAMES, BLOCK_NS), 384);
    // 旧口径（只用 max）今天同值：ceil(2.918/2.6667) = 2 块 + 1 块死区 = 3 块。
    let max_blocks = (2_918_000u64).div_ceil(BLOCK_NS);
    assert_eq!(max_blocks, 2);
    assert_eq!((max_blocks + 1) * BLOCK_FRAMES, 384);
    // 反例：分别取整再相加 = 4 块 = 512 帧（白多留一整块 = +2.67 ms），实现不许这样算。
    let min_blocks = (1_996_000u64).div_ceil(BLOCK_NS);
    assert_eq!(min_blocks, 1);
    assert_eq!((max_blocks + min_blocks + 1) * BLOCK_FRAMES, 512);
    assert_ne!(cfg.needed_frames(&w, BLOCK_FRAMES, BLOCK_NS), 512);
}

/// 目标阶梯验收：目标函数的三条性质（单调、ns 域公式、锚点平移不变）。
#[test]
fn target_formula_properties() {
    let cfg = adaptive_config();
    // ① ns 域公式：target == ceil((p2p + 1 块) / 块) × 块。
    for p2p in [0i64, 500_000, 2_666_666, 4_914_000, 16_000_000, 31_000_000] {
        // 32 ms 硬顶（1536 帧）先于公式生效：31 ms 的 p2p 会被夹住，这是设计要的。
        let expected =
            (((p2p as u64) + BLOCK_NS).div_ceil(BLOCK_NS) * BLOCK_FRAMES).min(cfg.max_frames);
        assert_eq!(
            cfg.needed_frames(&window(0, p2p), BLOCK_FRAMES, BLOCK_NS),
            expected,
            "p2p = {p2p} ns"
        );
    }
    // ② 单调：p2p 增大 ⇒ 目标不减。
    let mut previous = 0;
    for blocks in 0..=12i64 {
        let p2p = blocks * BLOCK_NS as i64 / 2;
        let needed = cfg.needed_frames(&window(-p2p, p2p), BLOCK_FRAMES, BLOCK_NS);
        assert!(needed >= previous, "{blocks} 半块 p2p 时目标不能变小");
        previous = needed;
    }
    // ③ 锚点平移不变：整体平移后目标一模一样（这就是换 p2p 的理由）。
    let base = cfg.needed_frames(&measured_window(), BLOCK_FRAMES, BLOCK_NS);
    for shift in [-12_000_000i64, -500_000, 0, 3_000_000, 12_000_000] {
        let shifted = window(-1_996_000 + shift, 2_918_000 + shift);
        assert_eq!(cfg.needed_frames(&shifted, BLOCK_FRAMES, BLOCK_NS), base);
    }
}

/// p95估计检验 + 抬升统计字段：p95 过滤单点 20 ms 离群，且估计量如实上报。
#[test]
fn p95_filters_a_single_outlier_and_is_reported() {
    let mut sub_max = [2_900_000i64; P95_SUBWINDOWS - 1];
    sub_max[3] = 20_000_000;
    let p95 = latency::p95_subwindow(&sub_max, MIN_SUBWINDOW_SAMPLES).expect("样本充足");
    assert_eq!(p95, 2_900_000);

    let mut c = Controller::new(adaptive_config(), 384);
    // 预热结束后一次欠载：窗口 max 是 20 ms 离群，但 p95 只有 2.9 ms。
    let _ = c.on_underrun_window(
        window(0, 20_000_000),
        None,
        3_000_000_000,
        BLOCK_FRAMES,
        BLOCK_NS,
    );
    // 上面这一下没有 p95 通道 ⇒ 必须报 max，并涨到 9 块（1152 帧）。
    assert_eq!(c.estimator().as_str(), "max");
    assert_eq!(c.target_frames(), 1_152);

    let adjusted = c
        .on_underrun_window(
            window(0, 20_000_000),
            Some(p95),
            4_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS,
        )
        .expect("欠载窗口抬升");
    assert_eq!(adjusted.reason, Reason::Raise);
    assert_eq!(
        c.estimator().as_str(),
        "p95_subwindow",
        "喂了 p95 就必须如实报"
    );
    // max(target + 1 块, p95 + 1 块) = max(1152 + 128, 384) = 1280。
    assert_eq!(c.target_frames(), 1_280);
    // 与「用 max 抬」的对照：同样的窗口若按 max 走会是 9 块，这里只涨 1 块（p95 项更小）。
    assert!(c.target_frames() < 1_152 + 9 * BLOCK_FRAMES);
}

/// 32 ms 硬顶 + capped；到顶后再欠载不产决策（数值没变不是事件）。
#[test]
fn raise_is_capped_at_thirty_two_milliseconds() {
    let mut c = Controller::new(adaptive_config(), 384);
    let adjusted = c
        .on_underrun_window(
            window(0, 100_000_000),
            Some(100_000_000),
            3_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS,
        )
        .expect("一跳到顶");
    assert_eq!(adjusted.target_frames, 1_536);
    assert!(c.capped());
    assert!(c
        .on_underrun_window(
            window(0, 100_000_000),
            Some(100_000_000),
            4_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS,
        )
        .is_none());
}

/// 下调：证据不满足不降；已证不安全档位跳过。
#[test]
fn drain_is_evidence_triggered_and_skips_unsafe_levels() {
    let mut c = Controller::new(
        ControllerConfig {
            startup_ns: 0,
            calm_windows: 0,
            cooldown_ns: 0,
            ..adaptive_config()
        },
        512,
    );
    // 预热：给一个 0 迟到的窗口，结束 Starting 且不改目标。
    assert!(c
        .observe(Some(window(0, 0)), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
        .is_none());
    assert_eq!(c.target_frames(), 512);

    // 没有证据 ⇒ 不降。
    assert_eq!(
        c.consider_drain(
            window(0, 0),
            DrainEvidence::default(),
            2_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS
        ),
        DrainDecision::NoEvidence
    );
    assert_eq!(c.target_frames(), 512);

    // 证明 384 这一档不安全 ⇒ 有证据也不许再试。
    c.record_unsafe_level(384);
    assert_eq!(
        c.consider_drain(
            window(0, 0),
            DrainEvidence {
                p2p_dropped: true,
                ..DrainEvidence::default()
            },
            3_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS
        ),
        DrainDecision::SkipUnsafe
    );
    assert_eq!(c.target_frames(), 512);

    // reanchor：失败记忆清零（新时间线，旧结论作废），这一拍不降。
    assert_eq!(
        c.consider_drain(
            window(0, 0),
            DrainEvidence {
                reanchor: true,
                ..DrainEvidence::default()
            },
            4_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS
        ),
        DrainDecision::NoEvidence
    );
    assert_eq!(c.unsafe_floor(), None);
}

/// 回归护栏 回归护栏（从 crate 外部看）：关闭时目标与状态逐位停在改造前。
#[test]
fn disabled_config_is_a_bit_for_bit_rollback() {
    let disabled = ControllerConfig {
        enabled: false,
        ..ControllerConfig::default()
    };
    // 改造前默认 min_frames = 0 ⇒ 固定模式下 48 帧的既有配置原样保留（不许被 128 抬价）。
    assert_eq!(Controller::new(disabled, 48).target_frames(), 48);
    assert_eq!(Controller::new(disabled, 192).target_frames(), 192);
    assert_eq!(Controller::new(disabled, 4_096).target_frames(), 1_536);

    let mut c = Controller::new(disabled, 192);
    assert!(c
        .observe(
            Some(measured_window()),
            9_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS
        )
        .is_none());
    assert!(c
        .on_underrun_window(
            measured_window(),
            Some(50_000_000),
            9_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS
        )
        .is_none());
    assert_eq!(
        c.consider_drain(
            measured_window(),
            DrainEvidence {
                p2p_dropped: true,
                ..DrainEvidence::default()
            },
            9_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS
        ),
        DrainDecision::NoEvidence
    );
    assert_eq!(c.target_frames(), 192);
    assert_eq!(c.estimator(), Estimator::Max);
    assert!(!c.capped());
}

/// 默认启用与下限约束：默认启用 + 128 帧下限；默认起点 4 ms = 192 帧。
#[test]
fn defaults_are_adaptive_at_four_milliseconds() {
    let cfg = ControllerConfig::default();
    assert!(cfg.enabled);
    assert_eq!(cfg.min_frames, 128);
    assert_eq!(cfg.max_frames, 1_536);
    assert_eq!(Controller::new(cfg, 192).target_frames(), 192);
    // 2 ms（96 帧）落在块网格外 ⇒ 抬到一块。
    assert_eq!(Controller::new(cfg, 96).target_frames(), 128);
}
