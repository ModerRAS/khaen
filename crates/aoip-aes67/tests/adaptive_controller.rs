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
//!   采样时钟（同时避开块边界上 ±1 帧的 floor 抖动）。节拍只依赖 `latency0`，**不随
//!   控制器改目标而移动**——这正是「调小就追帧」的物理来源（真实 capture 时钟不会为
//!   一次调整停一拍）。
//! - 每块读之前：推入所有已到达的包 → 取探测窗口 → 控制器决策 → 应用到播放偏移。
//!
//! 因此每次 `resync_blocks` / `not_due` 计数都可归因到某一条决策。

use khaen_aoip_aes67::clock::frames_to_ns;
use khaen_aoip_aes67::group::{same_group, stream_group, StreamClock, UngroupedReason};
use khaen_aoip_aes67::jitter::{self, BlockStatus, JitterConfig, JitterReader, JitterWriter};
use khaen_aoip_aes67::latency::{Adjustment, Controller, ControllerConfig, Reason};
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
    /// 每个 `Ok` 块实际输出的首帧号（绝对帧号）：跳帧会在序列里留下 2 块的跃变，
    /// NotDue/欠载只留下「这一块不作数」。
    ok_first_frames: Vec<u64>,
    /// 所有窗口里出现过的最大偏差（ns）：用来证明「探针到底看得见多大的迟到」。
    window_max_ns: i64,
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
            ok_first_frames: Vec::new(),
            window_max_ns: i64::MIN,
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

        let window = self.reader.take_probe_window();
        if let Some(report) = window {
            self.window_max_ns = self.window_max_ns.max(report.max_ns);
        }
        if let Some(adj) = self
            .controller
            .observe(window, now - ORIGIN_NS, BLOCK, BLOCK_NS)
        {
            // 生产链在块边界应用；这里等价地在这一块读之前落下。
            self.writer.set_target_latency_frames(adj.target_frames);
            self.decisions.push(adj);
        }

        let read = self
            .reader
            .read_block(now, &mut self.out)
            .expect("read_block");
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

    fn lowers(&self) -> Vec<Adjustment> {
        self.decisions
            .iter()
            .copied()
            .filter(|d| d.reason == Reason::Lower)
            .collect()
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
}

/// 稳态：合成流完全准时 ⇒ 控制器不该动，jitter 侧一次跳帧/NotDue/欠载都没有。
#[test]
fn steady_synthetic_stream_never_skips_or_stalls() {
    let mut s = Stream::new(4_000, controller_config());
    s.run(2_000, |_| 0);

    let stats = s.reader.stats();
    let reasons: Vec<Reason> = s.decisions.iter().map(|d| d.reason).collect();
    assert_eq!(reasons, vec![Reason::Startup], "稳态只允许一条启动决策");
    assert_eq!(
        s.decisions[0].target_frames, s.latency0,
        "启动决策不许改数值"
    );
    assert_eq!(stats.resync_blocks, 0, "稳态不得跳帧");
    assert_eq!(stats.not_due, 0, "稳态不得 NotDue");
    assert_eq!(stats.underruns, 0, "稳态不得欠载");
    assert!(
        s.frame_gaps().is_empty(),
        "稳态输出必须逐块连续，got {:?}",
        s.frame_gaps()
    );
    for (index, frame) in s.ok_first_frames.iter().enumerate() {
        assert_eq!(*frame, index as u64 * BLOCK, "block {index} 首帧错位");
    }
}

/// 下调一次（1 块）⇒ jitter 侧恰好跳 1 块；跳帧块数与下调次数 1:1。
#[test]
fn each_lower_step_skips_exactly_one_block() {
    let mut s = Stream::new(16_000, controller_config());
    s.run(20_000, |_| 0);

    let stats = s.reader.stats();
    let lowers = s.lowers();
    assert!(!lowers.is_empty(), "16 ms 起步、全程准时，必须发生下调");
    let mut previous = s.latency0;
    for adj in &lowers {
        assert_eq!(
            previous - adj.target_frames,
            BLOCK,
            "下调必须恰好一块：{previous} -> {}",
            adj.target_frames
        );
        previous = adj.target_frames;
    }
    assert_eq!(
        stats.resync_blocks as usize,
        lowers.len(),
        "跳帧块数必须与下调次数 1:1（resync={}, lowers={}）",
        stats.resync_blocks,
        lowers.len()
    );
    assert_eq!(stats.not_due, 0, "下调不产生 NotDue");
    assert_eq!(stats.underruns, 0, "下调 1 块不该饿到数据");

    let gaps = s.frame_gaps();
    assert_eq!(gaps.len(), lowers.len(), "每次跳帧对应一次输出跃变");
    for (before, after) in gaps {
        assert_eq!(after - before, 2 * BLOCK, "跃变必须恰好一块（跳过 1 块）");
    }
}

/// 跳帧块数 = 下调块数（绕过控制器直接改目标，验证 jitter 侧的量纲）。
#[test]
fn a_three_block_lower_skips_exactly_three_blocks() {
    let mut s = Stream::new(16_000, controller_config());
    s.run(200, |_| 0);
    let from = s.reader.latency_frames();
    let to = s.writer.set_target_latency_frames(from - 3 * BLOCK);
    assert_eq!(to, from - 3 * BLOCK, "该值必须还在 clamp 范围内");
    let resync_before = s.reader.stats().resync_blocks;
    let blocks_before = s.blocks;

    s.run(1, |_| 0);
    let stats = s.reader.stats();
    assert_eq!(
        stats.resync_blocks - resync_before,
        3,
        "下调 3 块 = 跳 3 块"
    );
    let gap = s
        .frame_gaps()
        .into_iter()
        .find(|(before, _)| *before >= blocks_before.saturating_sub(1) * BLOCK)
        .expect("必须有一次跃变");
    assert_eq!(gap.1 - gap.0, 4 * BLOCK, "跃变 = 3 块下调 + 1 块输出");
}

/// 上调永不跳帧：target 退回游标之前 ⇒ 若干块 NotDue（静音、不丢数据、不跳帧）。
#[test]
fn a_raise_never_skips_it_stalls_not_due() {
    let mut s = Stream::new(4_000, controller_config());
    s.run(200, |_| 0);
    let from = s.reader.latency_frames();
    let to = s.writer.set_target_latency_frames(from + 5 * BLOCK);
    assert_eq!(to, from + 5 * BLOCK);
    let resync_before = s.reader.stats().resync_blocks;
    let not_due_before = s.reader.stats().not_due;

    s.run(20, |_| 0);
    let stats = s.reader.stats();
    assert_eq!(stats.resync_blocks, resync_before, "上调永远不跳帧");
    assert_eq!(stats.not_due - not_due_before, 5, "上调 5 块 = 5 块 NotDue");
    // NotDue 不推进游标：停 5 块之后从原位置继续，一帧都不丢。
    assert!(
        s.frame_gaps().is_empty(),
        "上调不许在输出里留下跃变，got {:?}",
        s.frame_gaps()
    );
    let last = *s.ok_first_frames.last().expect("last block");
    assert_eq!(
        last,
        (s.ok_first_frames.len() - 1) as u64 * BLOCK,
        "输出帧号必须连续"
    );
}

/// 迟到的**可见带**：只比当前目标晚一点点（还在窗口内）时，控制器看得到并抬价。
///
/// 4 ms 缓冲（2 块）时，6.5 ms 迟到（3 块）仍能在读取之前到达 → 无损抬价到 512 帧。
#[test]
fn late_within_one_block_beyond_target_still_raises() {
    let mut s = Stream::new(4_000, controller_config());
    s.run(1_200, |_| 0);
    let underruns_before = s.reader.stats().underruns;
    let late_before = s.reader.stats().late_packets;
    s.run(600, |packet| if packet >= 1_200 { 6_500_000 } else { 0 });

    let stats = s.reader.stats();
    let raise = s
        .decisions
        .iter()
        .find(|d| d.reason == Reason::Raise)
        .copied()
        .expect("窗口里看得见的迟到必须抬价");
    assert_eq!(raise.target_frames, 512, "3 块迟到 + 死区 1 块");
    assert_eq!(
        s.window_max_ns, 6_500_000,
        "探针看到的偏差必须正好是合成迟到"
    );
    assert_eq!(stats.underruns, underruns_before, "这条迟到仍在窗口内");
    assert_eq!(stats.late_packets, late_before, "没有包被判 Late");
}

/// NOTE(legacy-defect): **迟到到掉包的包根本进不了探针**。
///
/// `JitterWriter::accept` 在 `frame_start < read_frame` 时返回 `Late` 并提前 return，
/// 探针的 `record` 只对**被接纳**的包调用。于是「已经越过播放游标」的那部分迟到在窗口里
/// 完全不存在：控制器看到的 `max_ns` 恒 ≈ 0，判定「完全准时」，`Reason::Raise` 永远不触发。
///
/// 后果：`Raise` 只能覆盖「还塞得进当前窗口」的迟到，幅度被**当前目标 + 最多 1 块**
/// 封顶（本夹具实测：4 ms 目标下 6.5 ms 可见、8 ms 不可见）。超过它的迟到先欠载、
/// 再被丢弃，控制器对此一无所知——这一条是「控制器能不能兜住抖动」的分水岭。
#[test]
fn legacy_late_beyond_one_block_is_invisible_to_the_probe() {
    let mut s = Stream::new(4_000, controller_config());
    s.run(1_200, |_| 0);
    let underruns_before = s.reader.stats().underruns;
    let late_before = s.reader.stats().late_packets;
    s.run(600, |packet| if packet >= 1_200 { 10_000_000 } else { 0 });

    let stats = s.reader.stats();
    let underruns = stats.underruns - underruns_before;
    let dropped = stats.late_packets - late_before;
    assert!(underruns > 500, "10 ms 迟到 + 4 ms 缓冲必须大面积欠载");
    assert!(dropped > 500, "越窗的包必须被判 Late 丢弃");
    assert!(
        !s.decisions.iter().any(|d| d.reason == Reason::Raise),
        "探针看不见这些包，因此不会有 Raise：{:?}",
        s.decisions
    );
    assert!(
        s.window_max_ns < 1_000_000,
        "探针窗口里的最大偏差只有 {} ns，而真实迟到是 10 ms",
        s.window_max_ns
    );
    assert_eq!(
        s.controller.target_frames(),
        s.latency0,
        "目标纹丝不动，缓冲也不会为下一次突发变大"
    );
}

/// NOTE(legacy-defect): **常数偏移对探针不可见**（偏差以首包为锚，整条路径平移后 dev 恒 0）。
///
/// 这正是 jitter 模块文档写明的「origin_ns 会把整条偏差曲线整体平移」，但后果比文档说的
/// 更硬：**恒定迟到的流与完全准时的流，控制器看到的是同一份输入**。所以「给定抖动下压到
/// 最小延迟」这个目标函数在不做锚点校正时无法区分「路径变长了」和「完全准时」——
/// 后者会让它一路下调到下限（每一次下调都是一次 2.67 ms 不连续）。
#[test]
fn legacy_constant_offset_is_invisible_to_the_probe() {
    let cfg = JitterConfig::new(1, RATE, BLOCK as usize, CAPACITY_FRAMES, 4_000).expect("config");

    // A：整条流恒定迟到 20 ms（首包也迟到 ⇒ 锚点跟着平移）。
    let (writer_a, reader_a) = jitter::channel(cfg).expect("a");
    for packet in 0..100u64 {
        let now = ORIGIN_NS + frames_to_ns(packet * BLOCK, RATE) + 20_000_000;
        let samples = [packet as i32; BLOCK as usize];
        let _ = writer_a.push_interleaved(
            now,
            &header(packet as u16, packet as u32 * BLOCK as u32),
            &samples,
        );
    }
    let shifted = reader_a.take_probe_window().expect("window");
    assert_eq!(shifted.max_ns, 0, "整条流平移 20 ms，偏差仍为 0");

    // B：只有首包准时、其余迟到 20 ms —— 同样的物理迟到，这一次看得见。
    let (writer_b, reader_b) = jitter::channel(cfg).expect("b");
    for packet in 0..100u64 {
        let extra = if packet == 0 { 0 } else { 20_000_000 };
        let now = ORIGIN_NS + frames_to_ns(packet * BLOCK, RATE) + extra;
        let samples = [packet as i32; BLOCK as usize];
        let _ = writer_b.push_interleaved(
            now,
            &header(packet as u16, packet as u32 * BLOCK as u32),
            &samples,
        );
    }
    let anchored = reader_b.take_probe_window().expect("window");
    assert_eq!(anchored.max_ns, 20_000_000, "首包准时，其余迟到必须看得见");
}

/// 每流状态独立 + 分组判据：邻居抖动不改本流的决策轨迹；跨组不许共用一次切换。
#[test]
fn stream_decisions_are_per_stream_and_group_guard_rejects_a_foreign_stream() {
    // 基准：同一条平静流单独跑一遍。
    let mut solo = Stream::new(16_000, controller_config());
    solo.run(8_000, |_| 0);

    // 同样的流，旁边放一条一直在抖的邻居，交替推进。
    let mut quiet = Stream::new(16_000, controller_config());
    let mut jittered = Stream::new(16_000, controller_config());
    for _ in 0..8_000u64 {
        quiet.step(&|_| 0);
        jittered.step(&|packet| if packet % 2 == 0 { 0 } else { 6_000_000 });
    }

    assert_eq!(
        quiet.decisions, solo.decisions,
        "邻居的抖动不许改动本流的决策轨迹"
    );
    assert_eq!(
        quiet.reader.stats().resync_blocks,
        solo.reader.stats().resync_blocks,
        "跳帧计数也只归自己"
    );
    assert_ne!(
        quiet.controller.target_frames(),
        jittered.controller.target_frames(),
        "两条流的观测不同，目标必须不同（否则就是混流）"
    );
    assert!(
        jittered.controller.target_frames() > quiet.controller.target_frames(),
        "抖的那条目标必须更高"
    );

    // 分组判据（纯逻辑）：不同 grandmaster 的两路不能算同一组，因此不许共用一次切换。
    let a = stream_group(&clock([0x02, 0x4E, 0x53, 0x50, 0, 0, 0, 1]), true).expect("stream a");
    let b = stream_group(&clock([0x02, 0x4E, 0x53, 0x50, 0, 0, 0, 2]), true).expect("stream b");
    assert_eq!(same_group(a, b), Err(UngroupedReason::GmidMismatch));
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
