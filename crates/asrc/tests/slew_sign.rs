//! T1（算法会话编号）：比率修正的**符号**单测。
//!
//! 这是后面所有 slew/级联工作的地基：如果比率符号写反，fill 会朝反方向跑，
//! 任何“补回一块”“回到 ±5 ppm”的结论都不成立。所以先把它钉死。
//!
//! 物理模型（见 controller.rs 模块注释）：本地固定块消费、发送端按 1 ms 包突发到达，
//!
//! ~~~text
//! d(fill)/dt = fs·(d + ppm)
//! ~~~
//!
//! 本测试让**发送端无偏差**（d = 0）且**比率固定**为 ppm，于是 fill 必须按 ppm 的符号
//! 单调变化：+1000 ppm → 10 s 内涨 ≈ 480 帧；−1000 ppm → 落 ≈ 480 帧。
//! 这里刻意绕开控制器（直接 set_ratio_ppm），只验证「比率 → 水位」这一段的方向。
mod support;

use std::collections::VecDeque;

use khaen_asrc::{AsrcConfig, AsyncResampler, Interpolation, PlanarBuffers};
use support::{ring_frames, SenderClock, SimConfig, SAMPLE_RATE};

/// 固定施加的比率修正（ppm）。
const PPM: f64 = 1_000.0;
/// 仿真时长（秒）：10 s × 1000 ppm × 48 kHz = 480 帧。
const SECONDS: f64 = 10.0;
/// 起始预填水位（帧）：留足 10 s × 1000 ppm ≈ 480 帧的行程，避免跑到欠载饱和。
const TARGET_FILL: usize = 2_048;
/// 允许的水位变化误差（帧）：包粒度（48 帧）锯齿 + 重采样器插值余量。
const TOLERANCE_FRAMES: usize = 24;

/// 用固定 ppm 跑 SECONDS 秒，返回每个整秒结束时的 ring fill（帧）。
fn run_fixed_ppm(ppm: f64) -> Vec<usize> {
    let sim = SimConfig {
        run_seconds: SECONDS,
        warmup_seconds: 0.0,
        collect_seconds: 0.0,
        ..SimConfig::default()
    };
    let mut config = AsrcConfig::new(sim.channels, sim.block_frames, sim.sample_rate);
    config.interp = Interpolation::Poly;
    config.target_fill_frames = TARGET_FILL;
    config.enable = true;

    let mut resampler = AsyncResampler::new(&config).expect("construct resampler");
    resampler.set_ratio_ppm(ppm).expect("set ratio");

    let mut ring: VecDeque<f32> = VecDeque::new();
    // 发送端无偏差（d = 0）：fill 的变化只可能来自施加的 ppm。
    let mut clock = SenderClock::new(0.0, &sim);
    let mut prefill_sim = sim;
    prefill_sim.block_frames = sim.packet_frames;
    while ring_frames(&ring, sim.channels) < TARGET_FILL {
        let _ = clock.advance(&prefill_sim, &mut ring);
    }

    let blocks_per_second = (f64::from(sim.sample_rate) / sim.block_frames as f64).round() as usize;
    let total_blocks = blocks_per_second * SECONDS as usize;
    let mut per_second = Vec::with_capacity(SECONDS as usize);
    for block in 0..total_blocks {
        let _ = clock.advance(&sim, &mut ring);
        let available = ring_frames(&ring, sim.channels);
        let need = resampler.input_frames_next();
        let take = available.min(need);
        {
            let input: &mut PlanarBuffers = resampler.input_mut();
            for frame in 0..take {
                for channel in 0..sim.channels {
                    let value = ring.pop_front().expect("ring has frame");
                    input.channel_mut(channel)[frame] = value;
                }
            }
            // 欠载：补 0 继续跑（不允许 panic，也不允许把 0 当成「水位正常」）。
            for frame in take..need {
                for channel in 0..sim.channels {
                    input.channel_mut(channel)[frame] = 0.0;
                }
            }
        }
        resampler.process().expect("resampler process");
        if (block + 1) % blocks_per_second == 0 {
            per_second.push(ring_frames(&ring, sim.channels));
        }
    }
    per_second
}

/// ppm = +1000 恒定 10 s：fill 必须**单调增长**。
#[test]
fn positive_ppm_raises_fill_monotonically() {
    let samples = run_fixed_ppm(PPM);
    assert_eq!(samples.len(), SECONDS as usize, "每秒一个采样点");
    assert!(
        samples.windows(2).all(|pair| pair[0] < pair[1]),
        "+1000 ppm 下 fill 必须秒秒递增，实际 {samples:?}"
    );
    // 采样点是「每整秒末」的快照：10 个点之间只跨 9 秒。
    let span = (samples.len() - 1) as f64;
    let expected = (f64::from(SAMPLE_RATE) * span * PPM / 1e6).round() as usize;
    let grown = samples[samples.len() - 1] - samples[0];
    assert!(
        grown.abs_diff(expected) <= TOLERANCE_FRAMES,
        "+1000 ppm 10 s 应涨约 {expected} 帧（±{TOLERANCE_FRAMES}），实际涨 {grown} 帧"
    );
}

/// ppm = −1000 恒定 10 s：fill 必须**单调下降**。
#[test]
fn negative_ppm_lowers_fill_monotonically() {
    let samples = run_fixed_ppm(-PPM);
    assert_eq!(samples.len(), SECONDS as usize, "每秒一个采样点");
    assert!(
        samples.windows(2).all(|pair| pair[0] > pair[1]),
        "−1000 ppm 下 fill 必须秒秒递减，实际 {samples:?}"
    );
    let span = (samples.len() - 1) as f64;
    let expected = (f64::from(SAMPLE_RATE) * span * PPM / 1e6).round() as usize;
    let shrunk = samples[0] - samples[samples.len() - 1];
    assert!(
        shrunk.abs_diff(expected) <= TOLERANCE_FRAMES,
        "−1000 ppm 10 s 应落约 {expected} 帧（±{TOLERANCE_FRAMES}），实际落 {shrunk} 帧"
    );
}
