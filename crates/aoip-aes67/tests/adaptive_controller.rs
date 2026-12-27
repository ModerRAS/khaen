//! 缓冲 controller 的**离线**行为验收：合成到达时间序列驱动，无 socket、无线程、无设备。
//!
//! 与 `src/latency.rs` 的单元测试互补：那里测决策本身（稳态/方向/步长/隔离），这里把
//! 决策**应用**到真实的 `jitter` 播放偏移上，用 `resync_blocks` / `not_due` /
//! 输出帧号序列回答「哪些调整会跳帧、跳几块、丢不丢数据」。
//!
//! ## 时间轴模型（与生产链一致）
//! - 包 i 覆盖帧 `[128i, 128(i+1))`，理想到达 = `ORIGIN + frames_to_ns(128i)`；
//!   实际到达 = 理想 + `lateness(i)`（**本文件的合成输入**，不是真实网络）。
//! - capture 侧是**自由运行**的固定节拍：块 k 在
//!   `ORIGIN + frames_to_ns(latency0 + 128k + 64)` 读取。`+64` = 半块，等价于在块中点
//!   采样时钟，避开 floor 边界。节拍只依赖 `latency0`，**不随控制器改目标而移动**——
//!   这正是「调小就追帧」的物理来源（真实 capture 时钟也不会为了一次调整停一拍）。
//! - 每块读之前：推入所有已到达的包 → 取探测窗口 → 控制器决策 → 应用到播放偏移。
//!
//! 因此本文件里 `resync_blocks` / `not_due` 的每一次计数都可归因到某一条决策。
//!
//! ## p2p偏差口径与欠载抬升修订（第 1 步）之后的接线（本文件已按新语义驱动控制器）
//! 抬升**只**由欠载窗口触发（[`Controller::on_underrun_window`]）：上一块读到
//! `BlockStatus::Underrun` 时，这一块的观测就是「欠载窗口」——那时停指针是免费的，
//! 抬目标不额外产生缺口。正常播放期的窗口只喂「证据触发的下调判定」
//! （[`Controller::consider_drain`]），证据由本文件的场景显式给出（`Stream::evidence`）——
//! **真实证据通道（p2p 基线下降 / 10 min 稳定 / reanchor）由第 3 步接**。
//!
//! 因此旧口径里「常数偏移 → 探针 max 直接抬价、零欠载自愈」的账不再成立：
//! 那个自愈发生在**正常播放期**，正是新设计禁止的方向（升延迟只能在欠载窗口免费抬，
//! 正常播放期抬必然多出一次缺口）。本文件现在钉的是「抬价搭在已经发生的欠载上」。
//!
//! ## 到达包与死区修正 修了什么（本文件是验收，修前数字保留在注释里）
//! 1. 被丢弃的迟到包现在也进探针 ⇒ **常数偏移可被看见**。修前 4 ms 目标 + 10 ms
//!    常数偏移：600 块里 598 次欠载、596 包 `Late`、`max_ns` 恒 0、零 Raise。
//! 2. 死区只算一次 ⇒ 稳态落点从 2×死区（5.33 ms）回到 1×死区（2.67 ms），
//!    上调门槛从「迟到 > 目标」（欠载之后）提前到「迟到 > 目标 − 死区」。

// 本测试回归的是 0.2.12 起标废弃的旧数据面（clock/jitter/rtp）：冻结回归，不是新路径。
#![allow(deprecated)]

use khaen_aoip_aes67::clock::frames_to_ns;
use khaen_aoip_aes67::group::{same_group, stream_group, StreamClock, UngroupedReason};
use khaen_aoip_aes67::jitter::{self, BlockStatus, JitterConfig, JitterReader, JitterWriter};
use khaen_aoip_aes67::latency::{
    Adjustment, Controller, ControllerConfig, DrainDecision, DrainEvidence, Reason,
};
use khaen_aoip_aes67::rtp::Header;
use khaen_aoip_aes67::sdp::{MediaClk, PtpRefClk, RefClk};

const RATE: u32 = 48_000;
const BLOCK: u64 = 128;
const BLOCK_NS: u64 = 2_666_666;
const ORIGIN_NS: u64 = 1_000_000_000;
/// 环容量（帧）：与 `JitterConfig::aes67_default` 一致（64 块）。
const CAPACITY_FRAMES: usize = 8_192;

/// 生产链同款配置：1 块下限、死区 1 块（文档要求 max(1 block, 1 ptime)）、
/// 3 块平静 + 1 s 冷却、预热 1 s。
fn controller_config() -> ControllerConfig {
    ControllerConfig {
        enabled: true,
        startup_ns: 1_000_000_000,
        min_frames: BLOCK,
        max_frames: 1_536,
        deadband_frames: BLOCK,
        calm_windows: 3,
        cooldown_ns: 1_000_000_000,
    }
}

fn header(sequence: u16, timestamp: u32) -> Header {
    Header {
        version: 2,
        padding: false,
        extension: false,
        csrc_count: 0,
        marker: false,
        payload_type: 96,
        sequence,
        timestamp,
        ssrc: 0x00c0_ffee,
    }
}

/// 一条合成流：jitter 环 + 播放偏移控制器，时间轴由本结构自己推进。
struct Stream {
    writer: JitterWriter,
    reader: JitterReader,
    controller: Controller,
    /// 自由运行的 capture 节拍基准（构造时的目标延迟，之后不随决策移动）。
    latency0: u64,
    out: Vec<i32>,
    published: u64,
    blocks: u64,
    decisions: Vec<Adjustment>,
    /// 上一块是否欠载：为 `true` 时这次观测就是「欠载窗口」（p2p偏差口径与欠载抬升修订 的抬升触发条件）。
    underrun: bool,
    /// 下调证据（场景显式给出；真实证据通道在第 3 步接）。
    evidence: DrainEvidence,
    /// 每个 `Ok` 块实际输出的首帧号（绝对帧号）：跳帧会在序列里留下整数块跃变，
    /// NotDue/欠载只留下"这一块不作数"。
    ok_first_frames: Vec<u64>,
}

impl Stream {
    fn new(latency_us: u32, config: ControllerConfig) -> Self {
        let jitter_config = JitterConfig::new(1, RATE, BLOCK as usize, CAPACITY_FRAMES, latency_us)
            .expect("jitter config");
        let (writer, reader) = jitter::channel(jitter_config).expect("jitter channel");
        let latency0 = reader.latency_frames();
        Self {
            writer,
            reader,
            controller: Controller::new(config, latency0),
            latency0,
            out: vec![0i32; BLOCK as usize],
            published: 0,
            blocks: 0,
            decisions: Vec::new(),
            underrun: false,
            evidence: DrainEvidence::default(),
            ok_first_frames: Vec::new(),
        }
    }

    /// 块 k 的读取时刻（自由运行节拍，与当前目标无关）。
    fn read_at(&self, block: u64) -> u64 {
        ORIGIN_NS + frames_to_ns(self.latency0 + block * BLOCK + BLOCK / 2, RATE)
    }

    /// 包 i 的到达时刻 = 理想时刻 + 合成迟到。
    fn arrival(&self, packet: u64, lateness: i64) -> u64 {
        (ORIGIN_NS + frames_to_ns(packet * BLOCK, RATE)).saturating_add_signed(lateness)
    }

    fn push_one(&mut self, lateness: i64) {
        let packet = self.published;
        let frame_start = packet * BLOCK;
        let mut samples = [0i32; BLOCK as usize];
        for (offset, sample) in samples.iter_mut().enumerate() {
            // 样本值 = 绝对帧号：输出里能直接把跳帧读出来。
            *sample = (frame_start + offset as u64) as i32;
        }
        let now = self.arrival(packet, lateness);
        let ts = (frame_start % u32::MAX as u64) as u32;
        let _ = self
            .writer
            .push_interleaved(now, &header((packet % 65_536) as u16, ts), &samples);
        self.published += 1;
    }

    /// 跑一块：推包 → 决策 → 应用 → 读块。
    fn step(&mut self, lateness: &dyn Fn(u64) -> i64) {
        let now = self.read_at(self.blocks);
        // 到达时刻随包号单调（本文件的合成输入都满足），按顺序推即可。
        let horizon = self.blocks + (CAPACITY_FRAMES as u64 / BLOCK);
        while self.published < horizon
            && self.arrival(self.published, lateness(self.published)) <= now
        {
            self.push_one(lateness(self.published));
        }

        // p2p偏差口径与欠载抬升修订 的接线：欠载窗口抬目标（免费），其余窗口只做证据触发的下调判定。
        // 生产链在块边界应用；这里等价地在这一块读之前落下。
        let now_ns = now - ORIGIN_NS;
        if let Some(window) = self.reader.take_probe_window() {
            if self.underrun {
                if let Some(adj) = self
                    .controller
                    .on_underrun_window(window, None, now_ns, BLOCK, BLOCK_NS)
                {
                    self.writer.set_target_latency_frames(adj.target_frames);
                    self.decisions.push(adj);
                }
            } else if let DrainDecision::Probe(frames) =
                self.controller
                    .consider_drain(window, self.evidence, now_ns, BLOCK, BLOCK_NS)
            {
                self.writer.set_target_latency_frames(frames);
                self.decisions.push(Adjustment {
                    target_frames: frames,
                    reason: Reason::Lower,
                    at_ns: now_ns,
                });
            }
        }

        let read = self
            .reader
            .read_block(now, &mut self.out)
            .expect("read_block");
        self.underrun = read.status == BlockStatus::Underrun;
        if read.status == BlockStatus::Ok {
            self.ok_first_frames.push(self.out[0] as u64);
        }
        self.blocks += 1;
    }

    fn run(&mut self, blocks: u64, lateness: impl Fn(u64) -> i64) {
        for _ in 0..blocks {
            self.step(&lateness);
        }
    }

    /// 输出里「帧号不连续」的位置：`(前一块首帧, 后一块首帧)`。
    fn frame_gaps(&self) -> Vec<(u64, u64)> {
        let mut gaps = Vec::new();
        for pair in self.ok_first_frames.windows(2) {
            if pair[1] != pair[0] + BLOCK {
                gaps.push((pair[0], pair[1]));
            }
        }
        gaps
    }

    fn count(&self, reason: Reason) -> usize {
        self.decisions.iter().filter(|d| d.reason == reason).count()
    }
}

/// 稳态：合成流完全准时 ⇒ 控制器不该动，jitter 侧一次跳帧/NotDue/欠载都没有。
///
/// 起点必须是**固定点**（零迟到 + 死区 = 1 块 = 128 帧 = 2.67 ms）：从 4 ms 起步时
/// 控制器会合法地下调一次到 2.67 ms（1 次跳帧，不是抖动）。这条测试的是「不吵」。
#[test]
fn steady_synthetic_stream_never_skips_or_stalls() {
    let mut s = Stream::new(2_000, controller_config());
    assert_eq!(s.latency0, BLOCK, "2 ms 向上取整到 1 块");
    s.run(2_000, |_| 0);

    let stats = s.reader.stats();
    assert!(
        s.decisions.is_empty(),
        "稳态（目标已是固定点）一条决策都不许有：实测 {:?}",
        s.decisions
    );
    assert_eq!(
        stats.resync_blocks, 0,
        "稳态不得跳帧：实测 {}，阈值 0",
        stats.resync_blocks
    );
    assert_eq!(
        stats.not_due, 0,
        "稳态不得 NotDue：实测 {}，阈值 0",
        stats.not_due
    );
    assert_eq!(
        stats.underruns, 0,
        "稳态不得欠载：实测 {}，阈值 0",
        stats.underruns
    );
    assert!(
        s.frame_gaps().is_empty(),
        "稳态输出必须逐块连续，实测跃变 {:?}",
        s.frame_gaps()
    );
    for (index, frame) in s.ok_first_frames.iter().enumerate() {
        assert_eq!(*frame, index as u64 * BLOCK, "block {index} 首帧错位");
    }
}

/// 控制器每下调一次（1 块）⇒ jitter 侧恰好跳 1 块，输出出现一次 2 块跃变。
#[test]
fn each_lower_step_skips_exactly_one_block() {
    let mut s = Stream::new(16_000, controller_config());
    // 下调必须有证据（p2p偏差口径与欠载抬升修订：证据触发，不周期盲探）；这里显式注入「p2p 已下降 >= 1 块」。
    s.evidence.p2p_dropped = true;
    s.run(20_000, |_| 0);

    let stats = s.reader.stats();
    let lowers = s.count(Reason::Lower);
    assert!(lowers > 0, "16 ms 起步、全程准时，必须发生下调");

    let mut previous = s.latency0;
    for adj in s.decisions.iter().filter(|d| d.reason == Reason::Lower) {
        assert_eq!(
            previous - adj.target_frames,
            BLOCK,
            "下调必须恰好一块：实测 {} → {}，阈值 1 块",
            previous,
            adj.target_frames
        );
        previous = adj.target_frames;
    }
    assert_eq!(
        stats.resync_blocks as usize, lowers,
        "跳帧块数必须与下调次数 1:1：实测 {} 块 / {} 次，阈值相等",
        stats.resync_blocks, lowers
    );
    assert_eq!(
        stats.not_due, 0,
        "下调不会产生 NotDue：实测 {}，阈值 0",
        stats.not_due
    );
    assert_eq!(
        stats.underruns, 0,
        "下调 1 块不该饿到数据：实测 {}，阈值 0",
        stats.underruns
    );

    let gaps = s.frame_gaps();
    assert_eq!(
        gaps.len(),
        lowers,
        "每次跳帧对应一次输出跃变：实测 {} 次跃变 / {} 次下调",
        gaps.len(),
        lowers
    );
    for (before, after) in gaps {
        assert_eq!(
            after - before,
            2 * BLOCK,
            "跃变必须恰好一块（跳过 1 块）：实测 {} 帧",
            after - before
        );
    }
}

/// 跳帧块数 = 下调块数（绕过控制器直接改 jitter 侧，验证量纲）。
#[test]
fn a_three_block_lower_skips_exactly_three_blocks() {
    let mut s = Stream::new(16_000, controller_config());
    s.run(200, |_| 0);
    let from = s.reader.latency_frames();
    let to = s.writer.set_target_latency_frames(from - 3 * BLOCK);
    assert_eq!(to, from - 3 * BLOCK, "该值必须还在 clamp 范围内");
    let resync_before = s.reader.stats().resync_blocks;
    let last_frame_before = s.ok_first_frames.last().copied().unwrap_or_default();

    s.run(1, |_| 0);
    let stats = s.reader.stats();
    assert_eq!(
        stats.resync_blocks - resync_before,
        3,
        "下调 3 块 = 跳 3 块：实测 {}，阈值 3",
        stats.resync_blocks - resync_before
    );
    let gap = s
        .frame_gaps()
        .into_iter()
        .find(|(before, _)| *before >= last_frame_before)
        .expect("必须有一次跃变");
    assert_eq!(
        gap.1 - gap.0,
        4 * BLOCK,
        "跃变 = 3 块下调 + 1 块输出：实测 {} 帧，阈值 {}",
        gap.1 - gap.0,
        4 * BLOCK
    );
}

/// 上调永不跳帧：它把 target 退回游标之前，表现为若干块 NotDue（静音、不丢数据）。
#[test]
fn a_raise_never_skips_it_stalls_not_due() {
    let mut s = Stream::new(4_000, controller_config());
    s.run(200, |_| 0);
    let from = s.reader.latency_frames();
    let to = s.writer.set_target_latency_frames(from + 5 * BLOCK);
    assert_eq!(to, from + 5 * BLOCK);
    let resync_before = s.reader.stats().resync_blocks;
    let not_due_before = s.reader.stats().not_due;
    let played_before = s.ok_first_frames.len();

    s.run(20, |_| 0);
    let stats = s.reader.stats();
    assert_eq!(
        stats.resync_blocks,
        resync_before,
        "上调永远不跳帧：实测 +{} 块，阈值 0",
        stats.resync_blocks - resync_before
    );
    assert_eq!(
        stats.not_due - not_due_before,
        5,
        "上调 5 块 = 5 块 NotDue：实测 {}，阈值 5",
        stats.not_due - not_due_before
    );
    // NotDue 不推进游标：停 5 块之后从原位置继续，一帧都不丢。
    assert!(
        s.frame_gaps().is_empty(),
        "上调不许在输出里留下跃变，实测 {:?}",
        s.frame_gaps()
    );
    let last = *s.ok_first_frames.last().expect("last block");
    assert_eq!(
        last,
        (s.ok_first_frames.len() - 1) as u64 * BLOCK,
        "输出帧号必须连续：实测末帧 {last}"
    );
    assert!(s.ok_first_frames.len() >= played_before);
}

/// 常数偏移自愈的完整账（三个偏移共用）。
struct OffsetRun {
    /// `Reason::Raise` 的条数（要求恰好 1）。
    raises: usize,
    /// 抬价生效后的目标（帧）。
    target_frames: u64,
    /// 偏移出现后那 600 块里的欠载块数。
    underruns_offset_phase: u64,
    /// 抬价之后再跑 300 块的新增欠载块数（要求 0）。
    underruns_tail: u64,
    /// 过程里的跳帧块数。
    resync_blocks: u64,
}

/// 从固定点（2 ms / 1 块）起步，先稳态 600 块，再从第 600 块起给常数偏移。
fn run_constant_offset(offset_ns: i64) -> OffsetRun {
    const WARM_BLOCKS: u64 = 600;
    let mut s = Stream::new(2_000, controller_config());
    s.run(WARM_BLOCKS, |_| 0);
    assert_eq!(s.reader.stats().underruns, 0, "偏移前必须干净");
    assert!(
        s.decisions.is_empty(),
        "偏移前不该有任何决策（启动数值不变）：实测 {:?}",
        s.decisions
    );

    s.run(
        600,
        move |packet| {
            if packet >= WARM_BLOCKS {
                offset_ns
            } else {
                0
            }
        },
    );
    let offset_phase = s.reader.stats().underruns;
    s.run(300, move |_| offset_ns);
    let tail = s.reader.stats().underruns - offset_phase;

    OffsetRun {
        raises: s.count(Reason::Raise),
        target_frames: s.reader.latency_frames(),
        underruns_offset_phase: offset_phase,
        underruns_tail: tail,
        resync_blocks: s.reader.stats().resync_blocks,
    }
}

/// 断言一条常数偏移的自愈账。`offset_ms` 只用于报错信息。
fn assert_offset_heals(run: &OffsetRun, offset_ms: u64) {
    assert_eq!(
        run.raises, 1,
        "+{offset_ms} ms 常数偏移必须**恰好**一条 Raise：实测 {}，阈值 1",
        run.raises
    );
    assert!(
        frames_to_ns(run.target_frames, RATE) > offset_ms * 1_000_000,
        "+{offset_ms} ms 抬价后的目标必须盖住偏移：实测 {} 帧 = {} ns，阈值 > {} ns",
        run.target_frames,
        frames_to_ns(run.target_frames, RATE),
        offset_ms * 1_000_000
    );
    // 抬价只能等**第一个迟到包真的到达**才发生：观测者是接收侧，包没到就没有证据。
    // 所以欠载块数的上界 = ⌈偏移 / 1 块⌉ + 1（偏移本身那段时间的音频已经过去了，
    // 谁也救不回来），而**不是**突发长度。修前这里是 598（几乎整段）。
    let offset_blocks = (offset_ms * 1_000_000).div_ceil(BLOCK_NS);
    assert!(
        run.underruns_offset_phase <= offset_blocks + 1,
        "+{offset_ms} ms 偏移期欠载 = 反应窗口：实测 {}，阈值 {}（= ⌈偏移/块⌉+1，修前基线 598）",
        run.underruns_offset_phase,
        offset_blocks + 1
    );
    assert_eq!(
        run.underruns_tail, 0,
        "+{offset_ms} ms 抬价 300 块后仍有欠载：实测 {}，阈值 0",
        run.underruns_tail
    );
    assert_eq!(
        run.resync_blocks, 0,
        "+{offset_ms} ms 自愈不许靠跳帧：实测 {}，阈值 0",
        run.resync_blocks
    );
}

/// +8 ms 常数偏移：探针必须看见它，恰好抬一次价，欠载止住（修前：598 次欠载、零 Raise）。
#[test]
fn constant_offset_8ms_raises_once_and_stops_underrunning() {
    assert_offset_heals(&run_constant_offset(8_000_000), 8);
}

/// +10 ms 常数偏移。
#[test]
fn constant_offset_10ms_raises_once_and_stops_underrunning() {
    assert_offset_heals(&run_constant_offset(10_000_000), 10);
}

/// +20 ms 常数偏移：修前这是"整条流 598 块全欠载、目标纹丝不动"的场景。
#[test]
fn constant_offset_20ms_raises_once_and_stops_underrunning() {
    assert_offset_heals(&run_constant_offset(20_000_000), 20);
}

/// 迟到超过一块（整包被丢）仍然要进探针：单次 200 块突发，抬一次价就止住。
#[test]
fn late_burst_is_visible_and_raises_once() {
    const WARM: u64 = 1_500;
    let mut s = Stream::new(2_000, controller_config());
    s.run(WARM, |_| 0);
    assert_eq!(s.reader.stats().underruns, 0, "突发前必须干净");

    s.run(200, |packet| {
        if (WARM..WARM + 200).contains(&packet) {
            10_000_000
        } else {
            0
        }
    });
    let target_after_raise = s.reader.latency_frames();
    let after_burst = s.reader.stats().underruns;
    // 150 块 < 抬价后的 1 s 冷却（375 块），避免"平静太久合法下调"混进来。
    s.run(150, |_| 0);
    let tail = s.reader.stats().underruns - after_burst;

    assert_eq!(
        s.count(Reason::Raise),
        1,
        "突发必须恰好一条 Raise：实测 {}，阈值 1（修前 0）",
        s.count(Reason::Raise)
    );
    let offset_blocks = 10_000_000u64.div_ceil(BLOCK_NS);
    assert!(
        after_burst <= offset_blocks + 1,
        "突发期欠载 = 反应窗口：实测 {after_burst}，阈值 {}（修前基线 598）",
        offset_blocks + 1
    );
    assert_eq!(tail, 0, "突发结束后仍有欠载：实测 {tail}，阈值 0");
    assert!(
        frames_to_ns(target_after_raise, RATE) > 10_000_000,
        "抬价后目标必须盖住 10 ms：实测 {target_after_raise} 帧 = {} ns",
        frames_to_ns(target_after_raise, RATE)
    );
}

/// 慢漂移（时钟偏差，不是阶跃）：每块 +2 µs（≈750 ppm），10.7 s 累计 8 ms。
///
/// **p2p偏差口径与欠载抬升修订 改口径（名字也改了）**：旧测试叫 `slow_drift_heals_without_any_underrun`，
/// 承诺「探针先看到迟到 ⇒ 在第一个包被丢弃之前抬价 ⇒ 零欠载」。那条承诺依赖**正常播放期
/// 也能升延迟**，而新设计明确禁止这个方向（正常播放期升延迟必然多出一次缺口）。
/// 所以现在慢漂移的账变成：**积累 → 一次欠载 → 在缺口里一次抬到 p95 需要值**。
/// 旧数字留在注释里以便追溯：修前实测 `underruns = 0`、`Raise >= 2`。
///
/// 代价是 1 次 2.67 ms 静音，换来「正常播放期永远不动读指针」——这是用户已裁决的口径
/// （设计 §13.1/§13.2：正常播放不动，欠载了停一下、把缓冲扩到位）。
#[test]
fn slow_drift_raises_once_inside_the_underrun_window() {
    let mut s = Stream::new(2_000, controller_config());
    s.run(4_000, |packet| packet as i64 * 2_000);
    let stats = s.reader.stats();
    let raises = s.count(Reason::Raise);
    assert_eq!(
        raises, 1,
        "8 ms 累积漂移只需**一次**欠载窗口抬价：实测 {raises} 条 Raise，阈值 1（旧设计 >=2）"
    );
    assert_eq!(
        stats.underruns, 1,
        "抬价前恰好一次欠载（缺口就是抬价的窗口）：实测 {}，阈值 1（旧设计 0）",
        stats.underruns
    );
    assert_eq!(
        stats.resync_blocks, 0,
        "慢漂移不许靠跳帧：实测 {}，阈值 0",
        stats.resync_blocks
    );
    assert!(
        frames_to_ns(s.reader.latency_frames(), RATE) >= 8_000_000,
        "目标必须追上 8 ms 漂移：实测 {} 帧 = {} ns",
        s.reader.latency_frames(),
        frames_to_ns(s.reader.latency_frames(), RATE)
    );
}

/// 两路各一个控制器：一路的偏移只改自己；跨组（不同 grandmaster）不许共用一个决策。
#[test]
fn stream_decisions_are_per_stream_and_group_guard_rejects_a_foreign_stream() {
    let mut quiet = Stream::new(16_000, controller_config());
    // 平静流要能下调，同样需要证据（注入「p2p 已下降」）。
    quiet.evidence.p2p_dropped = true;
    // 偏移从第 1 个包起（第 0 个包就是时间轴原点，写法上必须准时，否则偏差被整体吃掉）。
    let mut noisy = Stream::new(16_000, controller_config());
    quiet.run(8_000, |_| 0);
    noisy.run(8_000, |packet| if packet == 0 { 0 } else { 20_000_000 });

    assert!(
        quiet.controller.target_frames() < noisy.controller.target_frames(),
        "平静流的目标必须低于迟到流：实测 {} vs {}",
        quiet.controller.target_frames(),
        noisy.controller.target_frames()
    );
    assert_eq!(
        quiet.reader.stats().resync_blocks as usize,
        quiet.count(Reason::Lower),
        "平静流的跳帧只来自它自己的下调"
    );

    // 分组判据（纯逻辑）：不同 grandmaster 的两路不能算同一组，因此不许共用一次切换。
    let a = stream_group(&clock([0x02, 0x4E, 0x53, 0x50, 0, 0, 0, 1]), true).expect("stream a");
    let b = stream_group(&clock([0x02, 0x4E, 0x53, 0x50, 0, 0, 0, 2]), true).expect("stream b");
    assert_eq!(
        same_group(a, b),
        Err(UngroupedReason::GmidMismatch),
        "不同主时钟必须被拒"
    );
    assert_eq!(same_group(a, a), Ok(()));
}

/// 可参与对齐的流（direct mediaclk + ts-refclk:ptp + 带 gmid）。
fn clock(grandmaster: [u8; 8]) -> StreamClock {
    StreamClock {
        refclk: Some(RefClk::Ptp(PtpRefClk {
            domain: 0,
            has_grandmaster: true,
            grandmaster,
        })),
        mediaclk: Some(MediaClk {
            direct: true,
            offset_sec: 0,
        }),
        rate_hz: RATE,
    }
}
