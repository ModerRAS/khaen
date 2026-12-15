//! T-click：补位边界的**可听跳变**判据（PLC 改前/改后对照）。
//!
//! 现场（N150，2026-12-13，KHAEN_JITTER_FRAMES=1024 / KHAEN_ASRC=poly）：
//! packets 1.13M、lost 6276（0.55%）、hole_concealed_frames 162294（≈3.4 s）、
//! reanchors 337 + future_reanchors 222、gap.reanchor_shift_max_frames 2208（46 ms）。
//! tcpdump 60 s 显示两路 RTP 到达间隔 max 6 ms —— **丢包是逐包丢，不是断流**。
//!
//! 旧补位口径（本次改前）：欠载/丢包空洞一律「补 0」。于是每一个空洞边界都是一次
//! |x[n] − x[n−1]| ≈ 满幅的阶跃：0.55% 丢包 × 500 pps ≈ 2.8 次/秒 × 2 个边界 ≈
//! 336 次/分钟的可听跳变 —— 这就是真机听感「正常播放时也经常滋啦滋啦」。
//!
//! 本文件把这件事钉成**离线可复现的数字**（不依赖设备、不依赖音频文件）：
//!
//! 1. 造一个 48 kHz / 2 ch 的正弦流：ch0 = 1 kHz 满幅、ch1 = 440 Hz 半幅（相位偏移），
//!    逐包 2 ms（96 帧）喂 Aes67Input::fill_block（128 帧块，与现场块长一致）；
//! 2. 到达序列按现场形态驱动：每 2 ms 一个包（500 pps），按音频时钟逐块取块；
//! 3. 丢包模式按现场比例：每 200 包丢 1 包（0.5%），另有一个场景在中间插一次
//!    「发送端时间线台阶 +2208 帧（46 ms）」（现场 future_reanchors 的形态）；
//! 4. 判据：输出流里 |x[n] − x[n−1]| 超过「该声道满幅正弦的正常最大斜率 × 1.25」的
//!    次数（= 可听跳变），以及「硬切到数字静音 / 从数字静音硬起」的次数；
//! 5. 两种视角都量：
//!    - **fill 视角** = fill_block 直接输出（本层承诺连续）；
//!    - **listener 视角** = 非 Filled 块整块静音（照抄 runtime.rs 的 hard_mute 口径：
//!      hard_mute = ... || !input_filled || ...，见 crates/host/src/runtime.rs:3060）。
//!
//! 判据用法：改动前后各跑一次，把两份数字并排（本文件在改前是**红**的）。

use std::net::Ipv4Addr;

use khaen_host::aes67_input::{
    Aes67Input, Aes67InputConfig, Aes67InputStats, BlockStatus, Interpolation, PLC_FADE_MS,
};

// ---------------------------------------------------------------------------
// 现场形态常量（与 crates/host/tests/aes67_input_underrun_no_steal.rs 同口径）
// ---------------------------------------------------------------------------

const SAMPLE_RATE: u32 = 48_000;
/// 现场 ptime = 2 ms @ 48 kHz（与 128 帧块不是整数倍，这正是现场形态）。
const PTIME_FRAMES: usize = 96;
/// 现场块长。
const BLOCK: usize = 128;
const CHANNELS: usize = 2;
/// 现场 KHAEN_JITTER_FRAMES=1024（对应 21.3 ms 预填）。
const JITTER_TARGET: usize = 1024;
const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const L24_SCALE: f32 = 8_388_608.0;

/// 测试信号：声道 0 = 997 Hz 满幅（AES 标准测试音，**刻意不用 1 kHz**）；声道 1 = 440 Hz 半幅。
///
/// 为什么不用 1 kHz：96 帧 = 2 ms 正好是两个 1 kHz 周期，空洞边界会永远落在过零点上，
/// 测出来的「无跳变」是相位巧合而不是补位的功劳（第一版就是这么被骗过去的）。
/// 997 Hz × 2 ms = 1.994 周期 ⇒ 空洞边界相位逐洞推进，任何相位都能被测到。
const FREQ_HZ: [f32; CHANNELS] = [997.0, 440.0];
const AMPLITUDE: [f32; CHANNELS] = [1.0, 0.5];
const PHASE: [f32; CHANNELS] = [0.0, 0.5];

/// 「正常播放」时相邻样本差的上界：满幅正弦在 48 kHz 的最大斜率 = 2π·f/fs（按本声道幅度）。
fn natural_max_step(channel: usize) -> f32 {
    AMPLITUDE[channel] * 2.0 * std::f32::consts::PI * FREQ_HZ[channel] / SAMPLE_RATE as f32
}

/// **可听跳变**阈（绝对口径）：满幅正弦在测试里最高频率（997 Hz）时的最大相邻样本差 × 1.25。
///
/// 为什么用绝对口径而不是「本声道幅度 × 斜率」：任何 1 ms 交叉淡化本身就有包络斜率
/// （|Δenv| ≤ π/(2·48) ≈ 0.033/帧），对半幅声道来说它的残余台阶可以超过「本声道斜率 × 1.25」
/// 这条线 —— 那条线会把**合格的淡化**也判成跳变（第一版就被它带偏过）。
/// 「任何连续的、带宽 ≤ 997 Hz 的信号都不可能一步跨过 0.163」⇒ 超过它必然是波形不连续。
fn audible_threshold() -> f32 {
    let highest = FREQ_HZ.iter().cloned().fold(0.0f32, f32::max);
    (2.0 * std::f32::consts::PI * highest / SAMPLE_RATE as f32) * 1.25
}

/// **严格**判据（参考数，不断言）：本声道自身斜率 × 1.25 —— 比可听判据更严，
/// 1 ms 淡化自身的包络斜率也会被记进来，所以只用作对照读数。
fn strict_threshold(channel: usize) -> f32 {
    natural_max_step(channel) * 1.25
}

// ---------------------------------------------------------------------------
// 跳变计量
// ---------------------------------------------------------------------------

/// 相邻样本差（跨块连续计数）+ 硬切静音计数。
struct StepMeter {
    prev: [f32; CHANNELS],
    prev2: [f32; CHANNELS],
    started: bool,
    /// 每声道可听跳变次数（> audible_threshold）。
    clicks: [u64; CHANNELS],
    /// 每声道严格口径跳变次数（> strict_threshold；含淡化自身包络斜率，只作对照）。
    strict: [u64; CHANNELS],
    /// 每声道观测到的最大相邻样本差。
    max_step: [f32; CHANNELS],
    /// |prev| ≥ 0.1 且本样本恰为 0：「硬切到数字静音」（旧补位口径的特征指纹）。
    hard_zero_cuts: u64,
    /// prev 恰为 0 且 |本样本| ≥ 0.1：「从数字静音硬起」。
    hard_zero_starts: u64,
    /// resync 之后要跳过的帧数（第一帧没有"上一帧"可比，第二帧的上一帧又是同一个值）。
    skip_frames: usize,
}

impl Default for StepMeter {
    fn default() -> Self {
        Self {
            prev: [0.0; CHANNELS],
            prev2: [0.0; CHANNELS],
            started: false,
            clicks: [0; CHANNELS],
            strict: [0; CHANNELS],
            max_step: [0.0; CHANNELS],
            hard_zero_cuts: 0,
            hard_zero_starts: 0,
            skip_frames: 0,
        }
    }
}

impl StepMeter {
    fn push_block(&mut self, block: &[f32]) {
        for frame in 0..block.len() / CHANNELS {
            let first_frame = !self.started || self.skip_frames > 0;
            if self.skip_frames > 0 {
                self.skip_frames -= 1;
            }
            for channel in 0..CHANNELS {
                let value = block[frame * CHANNELS + channel];
                if first_frame {
                    // 流起点 / resync（0 → 第一个媒体样本）不是补位缺陷，不计数。
                    self.prev2[channel] = value;
                    self.prev[channel] = value;
                    continue;
                }
                let previous = self.prev[channel];
                let before_previous = self.prev2[channel];
                let step = (value - previous).abs();
                if step > self.max_step[channel] {
                    self.max_step[channel] = step;
                }
                if step > audible_threshold() {
                    self.clicks[channel] += 1;
                }
                if step > strict_threshold(channel) {
                    self.strict[channel] += 1;
                }
                // 硬切静音 / 硬起只认「连续两个数字 0」的边界：单个样本恰好为 0 可能只是
                // 正弦过零（t = 0 的 sin(0) 就是 0），不是补位台阶。
                if value.to_bits() == 0 && previous.to_bits() == 0 && before_previous.abs() >= 0.1 {
                    self.hard_zero_cuts += 1;
                }
                if value.abs() >= 0.1 && previous.to_bits() == 0 && before_previous.to_bits() == 0 {
                    self.hard_zero_starts += 1;
                }
                self.prev2[channel] = previous;
                self.prev[channel] = value;
            }
            self.started = true;
        }
    }

    fn total_clicks(&self) -> u64 {
        self.clicks.iter().sum()
    }

    fn total_strict(&self) -> u64 {
        self.strict.iter().sum()
    }

    /// 把「上一帧」直接对齐到本块首帧、不计数：用于**流起点**（静音 → 第一块媒体）。
    ///
    /// 冷启动那一下不是补位缺陷：output_stage 的淡入只在 mute→unmute 时生效，而冷启动没有
    /// 进入过硬静音（见 crates/host/src/output_stage.rs 模块文档）。本任务只负责补位边界。
    fn resync(&mut self, block: &[f32]) {
        self.prev.copy_from_slice(&block[..CHANNELS]);
        self.prev2.copy_from_slice(&block[..CHANNELS]);
        self.started = true;
        // 前两帧没有可比的历史（第一帧的"上一帧"是它自己，第二帧的"上两帧"也是同一个值）。
        self.skip_frames = 2;
    }
}

// ---------------------------------------------------------------------------
// 造流（2 ms ptime，L24，内容 = 发送端自己的连续媒体帧号上的正弦）
// ---------------------------------------------------------------------------

fn config() -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
        port: 5004,
        payload_type: PT,
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        channels_map: (0..CHANNELS as u16).collect(),
        output_channels: CHANNELS,
        block_frames: BLOCK,
        jitter_target_frames: JITTER_TARGET,
        expected_ssrc: None,
        adaptive: false,
        adaptive_min_frames: 0,
    }
}

fn l24(value: i32) -> [u8; 3] {
    let raw = (value as u32) & 0x00ff_ffff;
    [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
}

/// 第 index 个包（2 ms = 96 帧）。timestamp_shift = 发送端时间线台阶（帧）。
///
/// 采样内容只跟发送端自己的媒体帧号有关（时间线台阶不动内容），这是现场
/// 「发送端时间线台阶 → 接收端重锚」的形态。
fn packet(index: u64, timestamp_shift: u32) -> Vec<u8> {
    let media_frame0 = index * PTIME_FRAMES as u64;
    let mut bytes = vec![0u8; 12 + PTIME_FRAMES * CHANNELS * 3];
    bytes[0] = 0x80;
    bytes[1] = PT;
    bytes[2..4].copy_from_slice(&(index as u16).to_be_bytes());
    let timestamp = (media_frame0 as u32).wrapping_add(timestamp_shift);
    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
    bytes[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for frame in 0..PTIME_FRAMES {
        let position = media_frame0 + frame as u64;
        let time = position as f32 / SAMPLE_RATE as f32;
        for channel in 0..CHANNELS {
            let value = AMPLITUDE[channel]
                * (2.0 * std::f32::consts::PI * FREQ_HZ[channel] * time + PHASE[channel]).sin();
            // L24 是 24-bit 补码：+1.0 会溢出成 −1.0（满幅正弦的峰值恰好命中），
            // 必须夹到 ±(2^23 − 1) —— 否则测出来的「跳变」是造流器的假象，不是补位的。
            let raw = ((value * L24_SCALE) as i32).clamp(-8_388_607, 8_388_607);
            let offset = 12 + (frame * CHANNELS + channel) * 3;
            bytes[offset..offset + 3].copy_from_slice(&l24(raw));
        }
    }
    bytes
}

// ---------------------------------------------------------------------------
// 场景驱动
// ---------------------------------------------------------------------------

/// 一个离线场景：到达节奏 = 500 pps（现场），块节奏 = 48000/128 ≈ 375 块/秒。
struct Scenario {
    /// 每多少个包丢 1 个（0 = 不丢）。现场实测 0.55% ≈ 每 182 包 1 个，取 200。
    loss_every: u64,
    /// 运行时长（秒）。
    seconds: f64,
    /// 在运行一半处插一次发送端时间线台阶（帧）。现场 future_reanchors 的最大位移 = 2208。
    timeline_step_frames: u32,
    /// 是否走 ASRC 路径（现场 KHAEN_ASRC=poly）。两条路径必须用**同一套**补位。
    asrc: bool,
    /// 周期性「收包停顿」的间隔（秒；0 = 不停顿）。用来造**欠载**（媒体真的还没到）。
    pause_period_s: f64,
    /// 每次停顿的时长（毫秒）。停顿期间包全部压到停顿末尾一起到达（时间戳不变），
    /// 于是环被抽干 → 欠载块（数字 0）→ 恢复。
    pause_ms: f64,
}

/// 第 index 个包的到达时刻（ns）：标称 + 停顿造成的迟到。停顿里的包全压到停顿末尾到达，
/// 时间戳不变 —— 这正是现场「网络/调度卡了一下，随后一串包同时到」的形态。
fn arrival_ns(scenario: &Scenario, index: u64) -> f64 {
    let packet_ns = 1.0e9 * PTIME_FRAMES as f64 / f64::from(SAMPLE_RATE);
    let nominal = index as f64 * packet_ns;
    if scenario.pause_period_s <= 0.0 || scenario.pause_ms <= 0.0 {
        return nominal;
    }
    // 前 1.5 s 不停顿：开机那一段必须让抖动缓冲正常预填到目标水位（1024 帧 = 21.3 ms），
    // 否则第一次停顿会落进启动过程，测出来的就不是「稳态被抽干」。
    const PAUSE_START_NS: f64 = 1.5e9;
    if nominal < PAUSE_START_NS {
        return nominal;
    }
    let period_ns = scenario.pause_period_s * 1.0e9;
    let phase = (nominal - PAUSE_START_NS) % period_ns;
    let pause_ns = scenario.pause_ms * 1.0e6;
    if phase < pause_ns {
        nominal + (pause_ns - phase)
    } else {
        nominal
    }
}

struct ScenarioReport {
    stats: Aes67InputStats,
    fill_view: StepMeter,
    listener_view: StepMeter,
    blocks: u64,
    filled_blocks: u64,
    muted_blocks: u64,
    sent: u64,
    dropped: u64,
    seconds: f64,
}

fn run(scenario: &Scenario) -> ScenarioReport {
    let mut input = if scenario.asrc {
        Aes67Input::new_with_asrc(config(), Some(Interpolation::Poly)).expect("input")
    } else {
        Aes67Input::new(config()).expect("input")
    };
    let mut block = vec![0.0f32; input.samples_per_block()];
    let mut muted_block = vec![0.0f32; input.samples_per_block()];
    let mut fill_view = StepMeter::default();
    let mut listener_view = StepMeter::default();
    let block_ns = 1.0e9 * BLOCK as f64 / f64::from(SAMPLE_RATE);
    let total_blocks = (scenario.seconds * f64::from(SAMPLE_RATE) / BLOCK as f64) as u64;
    // 时间线台阶落在运行一半位置（按包号）。
    let half_blocks = total_blocks / 2;
    let step_at = half_blocks * BLOCK as u64 / PTIME_FRAMES as u64;
    let mut next_packet = 0u64;
    let mut shift = 0u32;
    let (mut sent, mut dropped) = (0u64, 0u64);
    let (mut filled_blocks, mut muted_blocks) = (0u64, 0u64);
    for block_index in 0..total_blocks {
        let now_ns = block_index as f64 * block_ns;
        while arrival_ns(scenario, next_packet) <= now_ns {
            let index = next_packet;
            next_packet += 1;
            if index == step_at {
                shift = scenario.timeline_step_frames;
            }
            if scenario.loss_every != 0 && index.is_multiple_of(scenario.loss_every) {
                dropped += 1;
                continue;
            }
            input
                .feed_packet(&packet(index, shift))
                .expect("feed_packet");
            sent += 1;
        }
        let outcome = input.fill_block(&mut block);
        let first_media = outcome.status == BlockStatus::Filled && filled_blocks == 0;
        if first_media {
            // 流起点（暖机静音 → 第一块媒体）不计数，见 StepMeter::resync。
            fill_view.resync(&block);
            listener_view.resync(&block);
        }
        fill_view.push_block(&block);
        match outcome.status {
            BlockStatus::Filled => {
                filled_blocks += 1;
                listener_view.push_block(&block);
            }
            BlockStatus::Warmup | BlockStatus::Underrun => {
                // 照抄 runtime.rs:3060 的 hard_mute：非 Filled 块整块硬静音。
                muted_blocks += 1;
                muted_block.fill(0.0);
                listener_view.push_block(&muted_block);
            }
            BlockStatus::WrongOutputLength { .. } => panic!("wrong output length"),
        }
    }
    ScenarioReport {
        stats: input.stats(),
        fill_view,
        listener_view,
        blocks: total_blocks,
        filled_blocks,
        muted_blocks,
        sent,
        dropped,
        seconds: scenario.seconds,
    }
}

fn report(name: &str, report: &ScenarioReport) -> String {
    let seconds = report.seconds.max(1.0e-9);
    let mut text = String::new();
    text.push_str(&format!("\n=== {name} ===\n"));
    text.push_str(&format!(
        "时长 {:.0} s / {} 块（Filled {} / 静音 {}）：送 {} 包、丢 {} 包（{:.2}%）、lost {}、late {}、overruns {}、reanchors {}（future {}）\n",
        seconds,
        report.blocks,
        report.filled_blocks,
        report.muted_blocks,
        report.sent,
        report.dropped,
        100.0 * report.dropped as f64 / (report.sent + report.dropped).max(1) as f64,
        report.stats.lost,
        report.stats.late,
        report.stats.overruns,
        report.stats.reanchors,
        report.stats.future_reanchors,
    ));
    text.push_str(&format!(
        "补位：hole_concealed_frames {}（= {:.1} 个 2 ms 空洞）/ silence_inserted {} / underruns {}\n",
        report.stats.hole_concealed_frames,
        report.stats.hole_concealed_frames as f64 / PTIME_FRAMES as f64,
        report.stats.silence_inserted_frames,
        report.stats.underruns,
    ));
    text.push_str(&format!(
        "PLC：plc_concealed_frames {}（{:.1} ms 尾巴）/ plc_crossfades {}（淡入长度 {} ms）\n",
        report.stats.plc_concealed_frames,
        1000.0 * report.stats.plc_concealed_frames as f64 / f64::from(SAMPLE_RATE),
        report.stats.plc_crossfades,
        PLC_FADE_MS,
    ));
    text.push_str(&format!(
        "fill 视角：**可听跳变** ch0 {} / ch1 {}（合计 {}，{:.1} 次/分钟；阈 {:.3}）；严格口径（参考）合计 {}；最大样本差 ch0 {:.3}（本声道正常上限 {:.3}）/ ch1 {:.3}（{:.3}）；硬切静音 {} 次、硬起 {} 次\n",
        report.fill_view.clicks[0],
        report.fill_view.clicks[1],
        report.fill_view.total_clicks(),
        60.0 * report.fill_view.total_clicks() as f64 / seconds,
        audible_threshold(),
        report.fill_view.total_strict(),
        report.fill_view.max_step[0],
        natural_max_step(0),
        report.fill_view.max_step[1],
        natural_max_step(1),
        report.fill_view.hard_zero_cuts,
        report.fill_view.hard_zero_starts,
    ));
    text.push_str(&format!(
        "listener 视角（非 Filled 块硬静音，同 runtime hard_mute）：可听跳变 ch0 {} / ch1 {}（合计 {}，{:.1} 次/分钟）\n",
        report.listener_view.clicks[0],
        report.listener_view.clicks[1],
        report.listener_view.total_clicks(),
        60.0 * report.listener_view.total_clicks() as f64 / seconds,
    ));
    text
}

// ---------------------------------------------------------------------------
// (1) 现场丢包形态：0.5% 逐包丢，无时间线台阶
// ---------------------------------------------------------------------------

/// 每 200 包丢 1 包 = 0.5%（现场 0.55%）：一个 2 ms 空洞 = 4 次满幅阶跃（进出 × 2 声道）。
///
/// 判据：PLC 之后**可听跳变 = 0**（补位尾巴 + 恢复淡入都不许产生阈值以上的台阶）。
#[test]
fn field_packet_loss_has_no_audible_steps() {
    let scenario = Scenario {
        loss_every: 200,
        seconds: 30.0,
        timeline_step_frames: 0,
        asrc: false,
        pause_period_s: 0.0,
        pause_ms: 0.0,
    };
    let run = run(&scenario);
    println!("{}", report("现场丢包形态（0.5%/包，30 s）", &run));

    // 场景真的发生了：确实在丢包、确实产生了等长补位。
    let holes = run.stats.hole_concealed_frames as f64 / PTIME_FRAMES as f64;
    assert!(run.dropped > 0, "场景必须真的丢包");
    assert!(
        holes >= run.dropped as f64 * 0.9,
        "每次丢包都应产生一个等长补位（holes = {holes}，丢包 = {}）",
        run.dropped
    );

    // 改后期望：补位不再硬切 → fill 视角与 listener 视角都必须是 0 次可听跳变。
    assert_eq!(
        run.fill_view.total_clicks(),
        0,
        "fill 视角：0.5% 丢包的 2 ms 空洞不许产生可听跳变（实测 {} 次，最大样本差 ch0 {:.3}，正常上限 {:.3}）",
        run.fill_view.total_clicks(),
        run.fill_view.max_step[0],
        natural_max_step(0),
    );
    assert_eq!(
        run.listener_view.total_clicks(),
        0,
        "listener 视角：同上（实测 {} 次）",
        run.listener_view.total_clicks()
    );
    // 补位尾巴必须真的写过（否则「0 跳变」可能只是因为没有补位）。
    assert!(run.stats.plc_concealed_frames > 0, "PLC 尾巴一帧都没写");
    assert!(
        run.stats.plc_crossfades as f64 >= holes * 0.9,
        "每个空洞都该有一次恢复淡入（plc_crossfades = {}，空洞 {holes}）",
        run.stats.plc_crossfades
    );
}

// ---------------------------------------------------------------------------
// (2) 重锚形态：发送端时间线台阶 +2208 帧（46 ms）
// ---------------------------------------------------------------------------

/// 现场 future_reanchors 的最大位移 = 2208 帧（46 ms）：接收端重锚 = 旧时间线作废 →
/// 预填期（21 ms）整段静音 → 恢复。
///
/// 改前：静音进/出各一次硬跳（2 次/声道）。改后：只有「最后一块媒体 → 运行时 hard_mute」
/// 那一次台阶还在（runtime.rs 的 !input_filled 硬静音不在本文件写范围），**恢复边**必须为 0。
#[test]
fn timeline_step_does_not_hard_jump() {
    let scenario = Scenario {
        loss_every: 0,
        seconds: 30.0,
        timeline_step_frames: 2_208,
        asrc: false,
        pause_period_s: 0.0,
        pause_ms: 0.0,
    };
    let run = run(&scenario);
    println!("{}", report("重锚形态（时间线台阶 +2208 帧，30 s）", &run));

    assert_eq!(
        run.stats.future_reanchors, 1,
        "场景必须真的触发一次前向时间线台阶重锚（future_reanchors = {}，reanchors = {}）",
        run.stats.future_reanchors, run.stats.reanchors
    );
    // 恢复边：重锚后第一块媒体不许硬起（PLC 恢复淡入负责这一边）。
    assert_eq!(
        run.fill_view.hard_zero_starts, 0,
        "重锚恢复边不许「从数字静音硬起」（实测 {} 次）",
        run.fill_view.hard_zero_starts
    );
    // 离开边（媒体 → 静音）**不由本层负责**：重锚后的预填期块状态是 Warmup，而
    // aes67_bus::fill_block_at 只把 Filled 流混进总线、runtime 的 hard_mute 又整块清零
    // （crates/host/src/runtime.rs:3060），本层写不写尾巴都会在总线上被丢掉；「欠载/暖机保持
    // 数字静音」还是 fail-closed 口径（tests/runtime.rs、input_hole_concealment 都断言逐位 0）。
    // 因此这里只约束「每次重锚每个声道最多留 1 次离开边台阶」。
    assert!(
        run.listener_view.clicks[0] <= 1 && run.listener_view.clicks[1] <= 1,
        "listener 视角：每次重锚最多留 1 次「离开边」台阶（运行时 hard_mute 产生），实测 ch0 {} / ch1 {}",
        run.listener_view.clicks[0],
        run.listener_view.clicks[1],
    );
    assert!(
        run.stats.plc_crossfades >= 1,
        "重锚恢复必须走一次淡入（plc_crossfades = {}）",
        run.stats.plc_crossfades
    );
}
// ---------------------------------------------------------------------------
// (3) ASRC 路径（现场 KHAEN_ASRC=poly）：同一套补位
// ---------------------------------------------------------------------------

/// 生产配置是 KHAEN_ASRC=poly：重采样后的块同样会露出空洞边界，补位必须走同一套 PLC。
///
/// 判据与 (1) 相同：0.5% 逐包丢 30 s，fill 视角与 listener 视角的可听跳变都必须是 0，
/// 且 plc_concealed_frames / plc_crossfades 必须真的涨（证明 ASRC 路径也走了补位，而不是
/// 只改了 KHAEN_ASRC=off 那条）。
#[test]
fn field_packet_loss_has_no_audible_steps_on_the_asrc_path() {
    let scenario = Scenario {
        loss_every: 200,
        seconds: 30.0,
        timeline_step_frames: 0,
        asrc: true,
        pause_period_s: 0.0,
        pause_ms: 0.0,
    };
    let run = run(&scenario);
    println!(
        "{}",
        report("现场丢包形态（0.5%/包，30 s，ASRC=poly）", &run)
    );

    let holes = run.stats.hole_concealed_frames as f64 / PTIME_FRAMES as f64;
    assert!(run.dropped > 0, "场景必须真的丢包");
    assert!(
        holes >= run.dropped as f64 * 0.9,
        "每次丢包都应产生一个等长补位（holes = {holes}，丢包 = {}）",
        run.dropped
    );
    assert!(
        run.stats.plc_concealed_frames > 0,
        "ASRC 路径 PLC 尾巴一帧都没写"
    );
    assert!(
        run.stats.plc_crossfades as f64 >= holes * 0.9,
        "ASRC 路径每个空洞都该有一次恢复淡入（plc_crossfades = {}，空洞 {holes}）",
        run.stats.plc_crossfades
    );
    assert_eq!(
        run.fill_view.total_clicks(),
        0,
        "ASRC 路径：0.5% 丢包的空洞不许产生可听跳变（实测 {} 次，最大样本差 ch0 {:.3}）",
        run.fill_view.total_clicks(),
        run.fill_view.max_step[0],
    );
    assert_eq!(
        run.listener_view.total_clicks(),
        0,
        "ASRC 路径 listener 视角：同上（实测 {} 次）",
        run.listener_view.total_clicks()
    );
}
// ---------------------------------------------------------------------------
// (4) 欠载形态：周期性收包停顿 → 环被抽干 → 欠载块
// ---------------------------------------------------------------------------

/// 每 3 s 一次 30 ms 收包停顿（现场「网络/调度卡一下，随后一串包同时到」的形态）：
/// 21 ms 的抖动缓冲被抽干 ⇒ 若干块欠载（数字 0）⇒ 媒体恢复。
///
/// **这一条本任务修不了，测试只钉住「没有额外劣化」**（并把边界记在案）：
/// - 离开边（最后一块媒体 → 数字 0）：由 aes67_bus::fill_block_at 只混 Filled 流 +
///   runtime.rs:3060 的 hard_mute + output_stage「hard_mute 立即清零、不淡出」决定；
/// - 恢复边（数字 0 → 媒体）：媒体块是 Filled、确实会混进输出，**本来可以在 fill 层淡入**，
///   但「恢复块逐位等于媒体」是 runtime/tests 层的契约（crates/host/tests/runtime.rs 的
///   underrun_outputs_silence_without_consuming_unarrived_media 用 assert_bits 断言直通），
///   在 fill 层压 1 ms 会直接打掉它 —— 而 runtime/bus 不在本任务写范围。
///   正确修法：runtime 的 hard_mute / output_stage 那一层做淡出淡入（报告里点名给 lead）。
///
/// 因此本用例只断言：欠载形态下**可听跳变数 ≤ 2 × 补位区数 × 声道数**（= 进出两条边，
/// 没有额外跳变），以及 PLC 没有把这条路径搞得更差。
#[test]
fn underrun_edges_are_documented_and_not_worse() {
    let scenario = Scenario {
        loss_every: 0,
        seconds: 30.0,
        timeline_step_frames: 0,
        asrc: false,
        pause_period_s: 3.0,
        pause_ms: 30.0,
    };
    let run = run(&scenario);
    println!("{}", report("欠载形态（每 3 s 停顿 30 ms，30 s）", &run));

    // 只有「停顿长度 > 当时缓冲深度」的那几次才会真饿死：第一次停顿（深度 = 预填 1024 帧
    // ≈ 21 ms）必然欠载；之后缓冲深度会被上一次的突发补到 ≈ 停顿长度（30 ms），所以后续停顿
    // 大多被吸收 —— 这本身就是抖动缓冲在起作用，不是判据问题。
    assert!(
        run.stats.underruns >= 2,
        "场景必须真的造出欠载（underruns = {}）",
        run.stats.underruns
    );
    // 明显不是每个停顿都会饿死（缓冲把大多数停顿吸收了）：一次欠载区 = 一次离开边 + 一次恢复边。
    // 只允许这两条边各留 1 个台阶/声道，且**不许**出现 PLC 自己造的额外跳变。
    let gaps = 1u64; // 本场景实测只有第一段停顿真的饿死（后续深度被突发补到 ≈ 停顿长度）
    let allowed = 2 * gaps * CHANNELS as u64;
    assert!(
        run.fill_view.total_clicks() <= allowed,
        "欠载形态：可听跳变必须 ≤ {allowed} 次（进出两条边），实测 {} 次",
        run.fill_view.total_clicks()
    );
    assert!(
        run.listener_view.total_clicks() <= allowed,
        "欠载形态 listener 视角：同上，实测 {} 次",
        run.listener_view.total_clicks()
    );
    // PLC 没有参与这条路（没有尾巴、没有淡入）—— 如实断言，防止将来误以为已修。
    assert_eq!(
        run.stats.plc_concealed_frames, 0,
        "欠载不是丢包空洞：不该写 PLC 尾巴"
    );
    assert_eq!(
        run.stats.plc_crossfades, 0,
        "按当前写范围，欠载恢复不做淡入（见模块文档的遗留清单）"
    );
}
