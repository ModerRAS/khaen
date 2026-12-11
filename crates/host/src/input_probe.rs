//! 输入侧探针（RT 侧只写原子/预分配槽位；非 RT 线程读快照）。本模块装两套互不依赖的探针：
//!
//! 1. [LatencyProbe]：到达偏差的**窗口统计**（每个样本 3 次原子操作、无分支、零分配）。
//!    与 khaen-aoip-aes67::jitter 的同名探针语义一致（那条属于独立接收器工具，
//!    不是 rt-host 的生产链）。本模块服务生产链 crate::aes67_input。
//!
//!    偏差 = (到达时刻 − 锚点) − 按 RTP 时间戳推算的理想时长。**早到为负**，
//!    所以用符号翻位编码后仍可用 fetch_min / fetch_max，保持 3 次原子操作、零 CAS、零分配。
//!    「衰减」不在这里做：take_window 是 swap 语义，调用频率即窗口长度。
//!
//! 2. [InputProbeRing]（T319）：**启动期开关**的**事件环形缓冲**，用来回答“实际工作流程是不是
//!    符合需求”（时间线重锚 / 环满溢出 / 乱序丢弃 / 预填完成 / ASRC 状态 / 欠载 / 连续无数据块），
//!    每条都带单调时刻 ns 与当时的游标数字，不再靠 grep 裸日志。
//!
//!    为什么用固定长度记录 + 环形缓冲：这是 RT 路径，不能 String、不能分配、不能锁。
//!    记录是 Copy 枚举（数字字段），槽位是构造期一次分配好的 AtomicU64 数组，
//!    写入 = 一次 seqlock 发布（无 CAS 循环）；读侧一次只取最近 [PROBE_STATUS_EVENTS] 条。
//!
//!    **关闭（默认）时**：构造期不分配环（Option<Box<..>> 为 None），热路径只多一次
//!    布尔判断；没有任何原子操作、格式化或分配。开关由 [INPUT_PROBE_ENV] 在构造期读一次。

use std::sync::atomic::{AtomicU64, Ordering};

/// 一个窗口内的到达偏差统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeWindow {
    /// 窗口内最小偏差（ns，负 = 早到）。
    pub min_ns: i64,
    /// 窗口内最大偏差（ns，正 = 迟到）。
    pub max_ns: i64,
    /// 窗口内样本数（包数）。
    pub samples: u64,
}

/// 到达偏差探针。
#[derive(Debug)]
pub struct LatencyProbe {
    min_ns: AtomicU64,
    max_ns: AtomicU64,
    samples: AtomicU64,
}

impl Default for LatencyProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyProbe {
    /// 构造空探针（启动期一次；热路径不调用）。
    pub fn new() -> Self {
        Self {
            min_ns: AtomicU64::new(u64::MAX),
            max_ns: AtomicU64::new(0),
            samples: AtomicU64::new(0),
        }
    }

    /// 有符号 -> 无符号的保序编码（i64::MIN -> 0，i64::MAX -> u64::MAX）。
    #[inline]
    fn encode(dev_ns: i64) -> u64 {
        (dev_ns as u64) ^ (1u64 << 63)
    }

    #[inline]
    fn decode(raw: u64) -> i64 {
        (raw ^ (1u64 << 63)) as i64
    }

    /// RT 热路径：记一个样本（3 次原子操作，无分支、无分配）。
    #[inline]
    pub fn record(&self, dev_ns: i64) {
        use Ordering::Relaxed;
        let encoded = Self::encode(dev_ns);
        self.min_ns.fetch_min(encoded, Relaxed);
        self.max_ns.fetch_max(encoded, Relaxed);
        self.samples.fetch_add(1, Relaxed);
    }

    /// 非 RT 线程：取走本窗口统计并清零（无样本返回 None）。
    ///
    /// 先取最值再取计数：落在两次 swap 之间的包只会进下一个窗口，不会丢失、不会重复。
    pub fn take_window(&self) -> Option<ProbeWindow> {
        use Ordering::Relaxed;
        let min_raw = self.min_ns.swap(u64::MAX, Relaxed);
        let max_raw = self.max_ns.swap(0, Relaxed);
        let samples = self.samples.swap(0, Relaxed);
        if samples == 0 || min_raw == u64::MAX || max_raw == 0 {
            return None;
        }
        Some(ProbeWindow {
            min_ns: Self::decode(min_raw),
            max_ns: Self::decode(max_raw),
            samples,
        })
    }
}

// ==============================================================================================================
// T319：输入事件探针（启动期开关；关闭时零分配、零原子、零格式化）
// ==============================================================================================================

// ---------------------------------------------------------------------------
// 到达间隔直方图（T341）：每包一次 relaxed 自增，非 RT 线程读快照
// ---------------------------------------------------------------------------

/// 到达间隔直方图的分桶上界（微秒；严格递增）。
///
/// 为什么用桶：p50/p95/p99 要回答的是「到达空洞是不是远大于缓冲容量」，微秒级误差在
/// 2 ms ptime 上没有意义；固定桶表 = 零分配、无锁、每包只多一次原子自增（与既有
/// [LatencyProbe] 的 3 次原子操作同量级）。读侧给的百分位是**保守上界**：
/// 「至少 p% 的间隔不超过该值」，不会小于真实值。
const ARRIVAL_GAP_EDGES_US: [u64; 27] = [
    250, 500, 750, 1_000, 1_500, 2_000, 2_500, 3_000, 3_500, 4_000, 4_500, 5_000, 6_000, 7_000,
    8_000, 10_000, 12_500, 15_000, 20_000, 30_000, 50_000, 75_000, 100_000, 250_000, 500_000,
    1_000_000, 2_000_000,
];

/// 桶数 = 上界个数 + 1（最后一桶 = 超过最大上界；真实值仍由精确 max 给出）。
const ARRIVAL_GAP_BUCKETS: usize = ARRIVAL_GAP_EDGES_US.len() + 1;

/// 到达间隔累计快照（Copy；不分配）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArrivalGapSnapshot {
    /// 样本数（相邻两包到达时刻之差的个数）。
    pub samples: u64,
    /// p50 的保守上界（微秒）：至少 50% 的间隔不超过它。
    pub p50_us: u64,
    /// p95 的保守上界（微秒）。
    pub p95_us: u64,
    /// p99 的保守上界（微秒）。
    pub p99_us: u64,
    /// 精确最大间隔（微秒；0 = 还没有样本）。
    pub max_us: u64,
}

impl ArrivalGapSnapshot {
    /// 微秒换算成毫秒（向上取整：0.3 ms 不能被报成 0 ms）。
    pub const fn us_to_ms_ceil(us: u64) -> u64 {
        us.div_ceil(1_000)
    }
}

/// 到达间隔直方图（RT 侧只写原子；任意线程读快照）。
///
/// 写法：桶 fetch_add + 精确最大值 fetch_max + 样本数 fetch_add，全 relaxed、无 CAS、
/// 无分配。时间线重建时由 [ArrivalGapHistogram::clear] 清零（跨重建的间隔不可比）。
#[derive(Debug)]
pub struct ArrivalGapHistogram {
    buckets: [AtomicU64; ARRIVAL_GAP_BUCKETS],
    max_us: AtomicU64,
    samples: AtomicU64,
}

impl Default for ArrivalGapHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl ArrivalGapHistogram {
    /// 构造空直方图（构造期一次；热路径不调用）。
    pub fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            max_us: AtomicU64::new(0),
            samples: AtomicU64::new(0),
        }
    }

    /// RT 热路径：记一个到达间隔（ns）。
    ///
    /// 间隔向上取整到微秒再落桶：宁可把 2.9996 ms 记成 3 ms，也不把它记到 3 ms 以下
    /// （偏小会低估空洞）；最大值单独存精确值。
    #[inline]
    pub fn record_gap_ns(&self, gap_ns: u64) {
        use Ordering::Relaxed;
        let us = gap_ns.div_ceil(1_000);
        self.buckets[Self::bucket_for(us)].fetch_add(1, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
        self.samples.fetch_add(1, Relaxed);
    }

    /// 间隔（微秒）到桶下标：第一个满足 us <= 上界 的桶；超过全部上界落最后一桶。
    fn bucket_for(us: u64) -> usize {
        for (index, &edge) in ARRIVAL_GAP_EDGES_US.iter().enumerate() {
            if us <= edge {
                return index;
            }
        }
        ARRIVAL_GAP_BUCKETS - 1
    }

    /// 任意线程：读累计快照（不清零）。
    ///
    /// 百分位口径 = 保守上界：返回最小的上界 E，使累计样本数 >= 向上取整(p% * 样本数)；
    /// 因此 p99_us 只会 >= 真实 p99，不会小于它。
    pub fn snapshot(&self) -> ArrivalGapSnapshot {
        use Ordering::Relaxed;
        let samples = self.samples.load(Relaxed);
        let thresholds = [
            quantile_samples(samples, 50),
            quantile_samples(samples, 95),
            quantile_samples(samples, 99),
        ];
        let mut marks = [0u64; 3];
        let mut cumulative = 0u64;
        for (index, bucket) in self.buckets.iter().enumerate() {
            cumulative = cumulative.saturating_add(bucket.load(Relaxed));
            let edge = ARRIVAL_GAP_EDGES_US.get(index).copied().unwrap_or(u64::MAX);
            for (slot, &threshold) in thresholds.iter().enumerate() {
                if marks[slot] == 0 && cumulative >= threshold {
                    marks[slot] = edge;
                }
            }
        }
        ArrivalGapSnapshot {
            samples,
            p50_us: marks[0],
            p95_us: marks[1],
            p99_us: marks[2],
            max_us: self.max_us.load(Relaxed),
        }
    }

    /// 任意线程：清空（时间线重建后调用：跨重建的到达间隔没有可比性）。
    pub fn clear(&self) {
        use Ordering::Relaxed;
        for bucket in &self.buckets {
            bucket.store(0, Relaxed);
        }
        self.max_us.store(0, Relaxed);
        self.samples.store(0, Relaxed);
    }
}

/// 百分位对应的累计样本数阈值（向上取整；样本数 0 时返回 0）。
const fn quantile_samples(samples: u64, percent: u64) -> u64 {
    if samples == 0 {
        return 0;
    }
    samples.saturating_mul(percent).saturating_add(99) / 100
}

/// 输入事件探针开关环境变量：1/true/on/yes 打开；未设置/0/false/off/no 关闭。
///
/// **构造期读一次**存 bool：热路径不查 env（std::env::var 会分配 String）。
/// 代价：改开关必须重建输入/重启进程——诊断开关本来就该在启动配置期定下来。
pub const INPUT_PROBE_ENV: &str = "KHAEN_INPUT_PROBE";

/// 墙钟毫秒（Unix epoch），**只在探针记录的写入路径上调用**（探针开启才有这条路径）。
///
/// 为什么单独一个函数而不是放进 ProbeEvent：事件是 Copy 的热路径记录，多一个字段就要多一次
/// 编码写入；墙钟只在"记一条事件"时取一次（事件本来就是慢路径，且关掉探针时一次都不取），
/// 每包热路径上没有任何一次 `clock_gettime`。
/// 取不到系统时间（时钟早于 epoch）时给 0 = 未知，绝不编造时刻。
pub fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 环形缓冲容量（条）：开启时构造期一次分配；写满后覆盖最旧，覆盖次数记进 dropped。
///
/// 为什么 256：现场一次重锚周期（5–9 s）× 每周期事件数（个位数）≈ 几十条，
/// 256 条足够覆盖数分钟的历史；单流开销 256 × 72 B ≈ 18 KB（只在开启时占）。
pub const PROBE_RING_CAPACITY: usize = 256;

/// 状态出口一次给出的最多事件条数（最近这些条，装不下就只给最新的 32 条）。
pub const PROBE_STATUS_EVENTS: usize = 32;

/// reanchor 的触发方向：播放游标落后（Late，连续 late 自愈）或生产者时间轴跑到前面（Future）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReanchorTrigger {
    /// 播放游标已明显跑过 RTP 时间戳：连续 late 的自愈重锚。
    Late,
    /// 包落在环窗口之外且出现一个容量以上的空洞：前向时间戳跳变的自愈重锚。
    Future,
}

impl ReanchorTrigger {
    /// 稳定名字（JSON/证据用）。
    pub const fn name(self) -> &'static str {
        match self {
            ReanchorTrigger::Late => "late",
            ReanchorTrigger::Future => "future",
        }
    }
}

/// 一条固定长度的探针记录（Copy；**不含 String**，字段全是数字）。
///
/// 字段语义（都是“记录那一刻”的原始数字，不做推断）：
///
/// - at_ns：单调时刻（ns）。**0 = 调用方没给时钟**（只有直接调 fill_block / feed_packet
///   的测试路径会这样；生产的收包路径与块路径都带真实时刻）。
/// - seq：RTP 序号；frame_start：本包在媒体时间轴上的起始帧（负数 = 早于锚点）。
/// - read / written：播放游标 / 连续写入水位（帧）。
/// - distance_to_write_cursor：（帧，**带符号**）本包起始帧 − 连续写入水位（written）：
///   负 = 包落在写游标**之前**（写回/补洞），正 = 包与写游标之间的空洞（前向越界）。
///   Reanchor 与 Overrun 共用这一个定义——旧字段 `gap` 同名不同义（Reanchor Late 存的是
///   "播放游标超出该包的距离"、Future 存的是"空洞"），两个方向的值根本不可比。
/// - capacity：抖动环容量（帧）。
/// - stream：流下标（总线里第几路，0 = 主流）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeEvent {
    /// 时间线重建（重锚）：清环、按本包时间戳重新锚定。
    Reanchor {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 触发方向（late / future）。
        trigger: ReanchorTrigger,
        /// 触发本事件的 RTP 序号。
        seq: u16,
        /// 本包在（旧）媒体时间轴上的起始帧。
        frame_start: i64,
        /// 记录时刻的播放游标（帧）。
        read: u64,
        /// 记录时刻的连续写入水位（帧）。
        written: u64,
        /// 本包起始帧相对连续写入水位的距离（帧，带符号；负 = 包在写游标之前）。
        distance_to_write_cursor: i64,
        /// 抖动环容量（帧）。
        capacity: u64,
        /// 重锚前的上一包序号（None = 之前没有包：首包/刚重启）。
        ///
        /// 和 `seq` 一起读就能三分现场事故：差 1~2 = 跟随发送端突发（接收侧游标问题）、
        /// 差很多 = 换流/时间轴跳变、配合 `at_unix_ms` 还能对到 `lost_socket` 或网络事件。
        prev_seq: Option<u16>,
    },
    /// 环满：为跟最新时间丢掉最旧帧（滑动）或整包丢弃（溢出）。
    Overrun {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 本包 RTP 序号。
        seq: u16,
        /// 本包在媒体时间轴上的起始帧。
        frame_start: u64,
        /// 记录时刻的播放游标（帧）。
        read: u64,
        /// 记录时刻的连续写入水位（帧）。
        written: u64,
        /// 本包起始帧相对连续写入水位的距离（帧，带符号；正 = 包与写游标之间的空洞）。
        ///
        /// 注意：环滑动丢掉的帧数不在这里（旧 `gap` 把两种含义挤在一个 u64 里）。
        /// 要核对滑动丢了多少帧，用同一记录的 frame_start/read/capacity 与
        /// `KHAEN_FEED_TRACE=1` 的 overrun 行。
        distance_to_write_cursor: i64,
        /// 抖动环容量（帧）。
        capacity: u64,
    },
    /// 乱序/过期丢弃（整包按 late 语义丢弃，不写半包）。
    LateDrop {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 本包 RTP 序号。
        seq: u16,
        /// 本包帧数。
        frames: u32,
    },
    /// 首次预填达到 gate 的时刻（之后才开始真正出声）。
    PrefillDone {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 达标时的水位（帧）。
        fill_frames: u64,
    },
    /// ASRC 运行状态（每秒最多一条；at_ns == 0 不记，避免伪造时刻）。
    AsrcState {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 当前施加的比率修正（ppm，整数化）。
        ratio_ppm: i32,
        /// 估计的稳态时钟偏差修正（ppm，整数化）。
        ppm_estimate: i32,
        /// 抖动环 fill（帧）。
        fill_frames: u64,
    },
    /// 一次欠载块（T343：块内先放实际可用媒体、其余静音补齐；媒体游标只前进实际可用帧，
    /// 不再把还没到达的媒体烧掉）。
    ///
    /// 块内的媒体/静音拆分在 [crate::aes67_input::BlockOutcome] 里
    /// （`frames`/`silence_frames`/`concealed_frames`），累计口径在
    /// [crate::aes67_input::Aes67InputStats] 里；事件本身只保留既有字段（改字段会破坏 rt-host 的
    /// 显式解构，留给持有该 crate 的任务统一升级）。
    Underrun {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 流下标。
        stream: u16,
        /// 检测后的媒体游标（帧；只前进实际可用媒体）。
        read: u64,
        /// 检测后的连续写入水位（帧）。
        written: u64,
    },
    /// 连续多少块没有数据（每段第 1/2/4/8/… 块记一条，增长可读且写入有界）。
    BlockStall {
        /// 单调时刻（ns）。
        at_ns: u64,
        /// 流下标。
        stream: u16,
        /// 截至记录时刻的连续无数据块数。
        blocks: u32,
    },
}

impl ProbeEvent {
    /// 稳定事件名（JSON kind 字段与证据用）。
    pub const fn kind(self) -> &'static str {
        match self {
            ProbeEvent::Reanchor { .. } => "reanchor",
            ProbeEvent::Overrun { .. } => "overrun",
            ProbeEvent::LateDrop { .. } => "late_drop",
            ProbeEvent::PrefillDone { .. } => "prefill_done",
            ProbeEvent::AsrcState { .. } => "asrc_state",
            ProbeEvent::Underrun { .. } => "underrun",
            ProbeEvent::BlockStall { .. } => "block_stall",
        }
    }

    /// 记录时刻（ns；0 = 调用方没给时钟）。
    pub const fn at_ns(self) -> u64 {
        match self {
            ProbeEvent::Reanchor { at_ns, .. }
            | ProbeEvent::Overrun { at_ns, .. }
            | ProbeEvent::LateDrop { at_ns, .. }
            | ProbeEvent::PrefillDone { at_ns, .. }
            | ProbeEvent::AsrcState { at_ns, .. }
            | ProbeEvent::Underrun { at_ns, .. }
            | ProbeEvent::BlockStall { at_ns, .. } => at_ns,
        }
    }
}

/// 空槽占位（快照里未使用的尾部；读侧只按 len 解释，不会把它当记录给出）。
pub const EMPTY_PROBE_EVENT: ProbeEvent = ProbeEvent::PrefillDone {
    at_ns: 0,
    fill_frames: 0,
};

/// 最近 ≤[PROBE_STATUS_EVENTS] 条探针记录的快照（Copy：不分配、不加锁；旧 → 新）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeLog {
    entries: [ProbeEvent; PROBE_STATUS_EVENTS],
    /// 每条记录写入时的墙钟毫秒（Unix epoch；0 = 未知/手工构造）。
    unix_ms: [u64; PROBE_STATUS_EVENTS],
    len: usize,
}

impl Default for ProbeLog {
    fn default() -> Self {
        Self {
            entries: [EMPTY_PROBE_EVENT; PROBE_STATUS_EVENTS],
            unix_ms: [0u64; PROBE_STATUS_EVENTS],
            len: 0,
        }
    }
}

impl ProbeLog {
    /// 记录条数（0 = 一条都还没有）。
    pub fn len(&self) -> usize {
        self.len
    }

    /// 是否没有任何记录。
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 按时间顺序（旧 → 新）遍历。
    pub fn iter(&self) -> impl Iterator<Item = &ProbeEvent> {
        self.entries[..self.len].iter()
    }

    /// 按时间顺序（旧 → 新）的切片。
    pub fn as_slice(&self) -> &[ProbeEvent] {
        &self.entries[..self.len]
    }

    /// 与 [Self::as_slice] 同序的墙钟毫秒（Unix epoch；0 = 未知/手工构造）。
    ///
    /// 为什么与事件分开存：事件是 Copy 热路径记录，墙钟只在"记一条事件"时取一次；
    /// 这样关闭探针时一次 `clock_gettime` 都不会发生，而开启后每条事件仍能对到秒级墙钟。
    pub fn wall_ms(&self) -> &[u64] {
        &self.unix_ms[..self.len]
    }

    /// 构造/测试用：从给定记录造一份快照（超过容量则只保留最新部分）。
    pub fn from_events(events: &[ProbeEvent]) -> Self {
        let start = events.len().saturating_sub(PROBE_STATUS_EVENTS);
        let mut log = Self::default();
        for (index, event) in events[start..].iter().enumerate() {
            log.entries[index] = *event;
            log.unix_ms[index] = 0;
        }
        log.len = events.len() - start;
        log
    }
}

/// 输入事件探针快照（Copy；**关闭时** enabled == false 且 events 为空、dropped == 0）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputProbeSnapshot {
    /// 探针是否开启（构造期开关）。
    pub enabled: bool,
    /// 环形缓冲写满后被覆盖、来不及被读走的旧记录数（**不是音频丢帧**）。
    pub dropped: u64,
    /// 最近 ≤32 条记录（旧 → 新）。
    pub events: ProbeLog,
}

// ---- 槽位编码：一条记录 = 1 个标记字 + 1 个时刻字 + 最多 6 个载荷字 ----

const TAG_REANCHOR: u64 = 1;
const TAG_OVERRUN: u64 = 2;
const TAG_LATE_DROP: u64 = 3;
const TAG_PREFILL_DONE: u64 = 4;
const TAG_ASRC_STATE: u64 = 5;
const TAG_UNDERRUN: u64 = 6;
const TAG_BLOCK_STALL: u64 = 7;

/// 槽位字数量：[0] = 标记（低 8 位种类，高 8 位方向），[1] = at_ns，[2..9] = 载荷。
///
/// 第 9 个字（index 8）留给 `prev_seq`：现场要靠「seq / prev_seq 差多少」把 reanchor
/// 分成「接收侧游标问题」与「发送端换流/网络事件」。
const PROBE_WORDS: usize = 9;

/// 一条记录 → 定长字数组（纯整数搬运，无分配）。
fn encode_event(event: ProbeEvent) -> [u64; PROBE_WORDS] {
    let mut words = [0u64; PROBE_WORDS];
    match event {
        ProbeEvent::Reanchor {
            at_ns,
            trigger,
            seq,
            frame_start,
            read,
            written,
            distance_to_write_cursor,
            capacity,
            prev_seq,
        } => {
            words[0] = TAG_REANCHOR | ((trigger as u64) << 8);
            words[1] = at_ns;
            words[2] = u64::from(seq);
            words[3] = frame_start as u64;
            words[4] = read;
            words[5] = written;
            // 带符号值按位转 u64 存（解码时 as i64 还原）：两条补码路径都是无歧义的。
            words[6] = distance_to_write_cursor as u64;
            words[7] = capacity;
            // 0 = 没有上一包（u16 全值域合法，所以整体 +1 存）。
            words[8] = u64::from(prev_seq.map_or(0, |value| value.saturating_add(1)));
        }
        ProbeEvent::Overrun {
            at_ns,
            seq,
            frame_start,
            read,
            written,
            distance_to_write_cursor,
            capacity,
        } => {
            words[0] = TAG_OVERRUN;
            words[1] = at_ns;
            words[2] = u64::from(seq);
            words[3] = frame_start;
            words[4] = read;
            words[5] = written;
            words[6] = distance_to_write_cursor as u64;
            words[7] = capacity;
        }
        ProbeEvent::LateDrop { at_ns, seq, frames } => {
            words[0] = TAG_LATE_DROP;
            words[1] = at_ns;
            words[2] = u64::from(seq);
            words[3] = u64::from(frames);
        }
        ProbeEvent::PrefillDone { at_ns, fill_frames } => {
            words[0] = TAG_PREFILL_DONE;
            words[1] = at_ns;
            words[2] = fill_frames;
        }
        ProbeEvent::AsrcState {
            at_ns,
            ratio_ppm,
            ppm_estimate,
            fill_frames,
        } => {
            words[0] = TAG_ASRC_STATE;
            words[1] = at_ns;
            words[2] = ratio_ppm as u64;
            words[3] = ppm_estimate as u64;
            words[4] = fill_frames;
        }
        ProbeEvent::Underrun {
            at_ns,
            stream,
            read,
            written,
        } => {
            words[0] = TAG_UNDERRUN;
            words[1] = at_ns;
            words[2] = u64::from(stream);
            words[3] = read;
            words[4] = written;
        }
        ProbeEvent::BlockStall {
            at_ns,
            stream,
            blocks,
        } => {
            words[0] = TAG_BLOCK_STALL;
            words[1] = at_ns;
            words[2] = u64::from(stream);
            words[3] = u64::from(blocks);
        }
    }
    words
}

/// 定长字数组 → 一条记录（未知标记按 LateDrop{0,0,0} 兜底，只可能出现在撕裂读里）。
fn decode_event(words: [u64; PROBE_WORDS]) -> ProbeEvent {
    let at_ns = words[1];
    match words[0] & 0xff {
        TAG_REANCHOR => ProbeEvent::Reanchor {
            at_ns,
            trigger: if (words[0] >> 8) & 0xff == 0 {
                ReanchorTrigger::Late
            } else {
                ReanchorTrigger::Future
            },
            seq: words[2] as u16,
            frame_start: words[3] as i64,
            read: words[4],
            written: words[5],
            distance_to_write_cursor: words[6] as i64,
            capacity: words[7],
            prev_seq: match words[8] {
                0 => None,
                encoded => u16::try_from(encoded - 1).ok(),
            },
        },
        TAG_OVERRUN => ProbeEvent::Overrun {
            at_ns,
            seq: words[2] as u16,
            frame_start: words[3],
            read: words[4],
            written: words[5],
            distance_to_write_cursor: words[6] as i64,
            capacity: words[7],
        },
        TAG_LATE_DROP => ProbeEvent::LateDrop {
            at_ns,
            seq: words[2] as u16,
            frames: words[3] as u32,
        },
        TAG_PREFILL_DONE => ProbeEvent::PrefillDone {
            at_ns,
            fill_frames: words[2],
        },
        TAG_ASRC_STATE => ProbeEvent::AsrcState {
            at_ns,
            ratio_ppm: words[2] as i32,
            ppm_estimate: words[3] as i32,
            fill_frames: words[4],
        },
        TAG_UNDERRUN => ProbeEvent::Underrun {
            at_ns,
            stream: words[2] as u16,
            read: words[3],
            written: words[4],
        },
        TAG_BLOCK_STALL => ProbeEvent::BlockStall {
            at_ns,
            stream: words[2] as u16,
            blocks: words[3] as u32,
        },
        _ => ProbeEvent::LateDrop {
            at_ns,
            seq: 0,
            frames: 0,
        },
    }
}

/// 单条记录的 seqlock 槽：seq 偶数 = 已写完（值 = 2 × (记录序号 + 1)），奇数 = 写入中。
#[derive(Debug)]
struct ProbeSlot {
    seq: AtomicU64,
    words: [AtomicU64; PROBE_WORDS],
    /// 写入这条记录时的墙钟毫秒（Unix epoch；0 = 未知）。只在探针开启的慢路径上取。
    unix_ms: AtomicU64,
}

impl ProbeSlot {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            words: std::array::from_fn(|_| AtomicU64::new(0)),
            unix_ms: AtomicU64::new(0),
        }
    }
}

/// 输入事件环形缓冲（RT 唯一写；任意线程读；无锁、无分配、不阻塞）。
///
/// 只在 KHAEN_INPUT_PROBE=1 时由构造函数 Box 起来：关闭时整条路径连这个盒子都不存在，
/// 因此“关闭 = 零分配、零原子、零格式化”是结构上的保证，不是靠运行时判断。
#[derive(Debug)]
pub struct InputProbeRing {
    slots: [ProbeSlot; PROBE_RING_CAPACITY],
    /// 累计发布条数（含已被覆盖的）。
    count: AtomicU64,
    /// 因环满而被覆盖的旧记录数。
    dropped: AtomicU64,
}

impl Default for InputProbeRing {
    fn default() -> Self {
        Self::new()
    }
}

impl InputProbeRing {
    /// 构造空环（启动期一次；热路径不调用）。分配 256 个槽位 ≈ 18 KB。
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| ProbeSlot::new()),
            count: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// RT 热路径：发布一条记录（1 次计数自增 + 9 次 relaxed 写 + 1 次 release 写；无 CAS、无分配）。
    ///
    /// 环满时覆盖最旧记录并只给 dropped += 1：**不阻塞、不影响音频数据、不影响 RT 时间预算**。
    #[inline]
    pub fn record(&self, event: ProbeEvent) {
        let index = self.count.fetch_add(1, Ordering::Relaxed);
        if index >= PROBE_RING_CAPACITY as u64 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        let slot = &self.slots[(index % PROBE_RING_CAPACITY as u64) as usize];
        let seq = index.wrapping_add(1).wrapping_mul(2);
        slot.seq.store(seq.wrapping_sub(1), Ordering::Relaxed);
        // 墙钟：在这条慢路径上取一次（探针关闭时这条路径根本不存在）。
        slot.unix_ms.store(unix_ms_now(), Ordering::Relaxed);
        for (word, value) in slot.words.iter().zip(encode_event(event)) {
            word.store(value, Ordering::Relaxed);
        }
        slot.seq.store(seq, Ordering::Release);
    }

    /// 任意线程：读最近 ≤[PROBE_STATUS_EVENTS] 条（旧 → 新）。
    ///
    /// 正在被覆盖的那条会被跳过，不给出撕裂数值；因此并发写入时最多短暂少 1 条。
    pub fn snapshot(&self) -> ProbeLog {
        let total = self.count.load(Ordering::Relaxed);
        let start = total.saturating_sub(PROBE_STATUS_EVENTS as u64);
        let mut entries = [EMPTY_PROBE_EVENT; PROBE_STATUS_EVENTS];
        let mut unix_ms = [0u64; PROBE_STATUS_EVENTS];
        let mut len = 0usize;
        for index in start..total {
            let slot = &self.slots[(index % PROBE_RING_CAPACITY as u64) as usize];
            let seq = slot.seq.load(Ordering::Acquire);
            // 空槽（0）/ 写入中（奇数）/ 已被更新的记录覆盖（seq 对不上）都跳过。
            if seq == 0 || !seq.is_multiple_of(2) || seq / 2 != index.wrapping_add(1) {
                continue;
            }
            let mut words = [0u64; PROBE_WORDS];
            for (word, atom) in words.iter_mut().zip(slot.words.iter()) {
                *word = atom.load(Ordering::Relaxed);
            }
            if slot.seq.load(Ordering::Acquire) != seq {
                continue;
            }
            entries[len] = decode_event(words);
            unix_ms[len] = slot.unix_ms.load(Ordering::Relaxed);
            len += 1;
        }
        ProbeLog {
            entries,
            unix_ms,
            len,
        }
    }

    /// 累计发布条数（含已被覆盖的）。
    pub fn total(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// 因环满而被覆盖的旧记录数。
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// 读环境变量 KHAEN_INPUT_PROBE（未设置 = 关；非 Unicode/非法值 = 点名原因）。
///
/// 只在**构造期**调用：热路径不查 env（std::env::var 会分配 String，会让首块分配）。
pub fn probe_enabled_from_env() -> Result<bool, &'static str> {
    match std::env::var(INPUT_PROBE_ENV) {
        Ok(value) => parse_probe_enabled(Some(&value)),
        Err(std::env::VarError::NotPresent) => Ok(false),
        Err(std::env::VarError::NotUnicode(_)) => Err("KHAEN_INPUT_PROBE must be valid UTF-8"),
    }
}

/// 解析 KHAEN_INPUT_PROBE 取值（大小写不敏感、允许首尾空白）。
///
/// 未设置/0/false/off/no/空串 = 关闭；1/true/on/yes = 开启；
/// 其它值返回点名原因（不静默回退成关闭或开启）。
pub fn parse_probe_enabled(value: Option<&str>) -> Result<bool, &'static str> {
    match value {
        None => Ok(false),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "off" | "no" => Ok(false),
            "1" | "true" | "on" | "yes" => Ok(true),
            _ => Err("KHAEN_INPUT_PROBE must be 0|1 (unset/0 = off)"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_is_order_preserving() {
        for value in [i64::MIN, -1_000_000, -1, 0, 1, 1_000_000, i64::MAX] {
            assert_eq!(LatencyProbe::decode(LatencyProbe::encode(value)), value);
        }
        assert!(LatencyProbe::encode(-5) < LatencyProbe::encode(0));
        assert!(LatencyProbe::encode(0) < LatencyProbe::encode(5));
    }

    #[test]
    fn window_reports_signed_min_and_max_and_then_clears() {
        let probe = LatencyProbe::new();
        assert!(probe.take_window().is_none());
        probe.record(0);
        probe.record(-250_000);
        probe.record(1_500_000);
        let window = probe.take_window().expect("window");
        assert_eq!(window.min_ns, -250_000);
        assert_eq!(window.max_ns, 1_500_000);
        assert_eq!(window.samples, 3);
        assert!(
            probe.take_window().is_none(),
            "window is cleared after take"
        );
    }

    #[test]
    fn successive_windows_are_independent() {
        let probe = LatencyProbe::new();
        probe.record(7);
        assert_eq!(probe.take_window().expect("first").samples, 1);
        probe.record(-9);
        let second = probe.take_window().expect("second");
        assert_eq!(second.samples, 1);
        assert_eq!(second.min_ns, -9);
        assert_eq!(second.max_ns, -9);
    }

    // ==== T319：事件探针 ====

    #[test]
    fn probe_switch_parsing_is_strict_and_defaults_off() {
        for off in [
            None,
            Some(""),
            Some("0"),
            Some(" off "),
            Some("FALSE"),
            Some("no"),
        ] {
            assert_eq!(parse_probe_enabled(off), Ok(false), "input {off:?}");
        }
        for on in [Some("1"), Some(" true "), Some("ON"), Some("Yes")] {
            assert_eq!(parse_probe_enabled(on), Ok(true), "input {on:?}");
        }
        for bad in [Some("2"), Some("verbose"), Some("enabled")] {
            assert!(parse_probe_enabled(bad).is_err(), "input {bad:?}");
        }
    }

    /// 每种事件编码 → 解码后逐字段相同（含负 ppm、负帧号、u16/u32 边界）。
    #[test]
    fn every_event_round_trips_through_the_slot_encoding() {
        let events = [
            ProbeEvent::Reanchor {
                at_ns: 1_700_000_000_123,
                trigger: ReanchorTrigger::Late,
                seq: 65_535,
                frame_start: -1_152,
                read: 12_345,
                written: 13_000,
                distance_to_write_cursor: 1_200,
                capacity: 1_152,
                prev_seq: Some(65_534),
            },
            ProbeEvent::Reanchor {
                at_ns: 42,
                trigger: ReanchorTrigger::Future,
                seq: 16_419,
                frame_start: 1200,
                read: 0,
                written: 48,
                distance_to_write_cursor: 1152,
                capacity: 1152,
                prev_seq: None,
            },
            ProbeEvent::Overrun {
                at_ns: 7,
                seq: 3,
                frame_start: 4_000,
                read: 3_000,
                written: 3_500,
                distance_to_write_cursor: 47,
                capacity: 1_152,
            },
            ProbeEvent::LateDrop {
                at_ns: 9,
                seq: 12,
                frames: 256,
            },
            ProbeEvent::PrefillDone {
                at_ns: 11,
                fill_frames: 192,
            },
            ProbeEvent::AsrcState {
                at_ns: 13,
                ratio_ppm: -1000,
                ppm_estimate: 1_000_000,
                fill_frames: 384,
            },
            ProbeEvent::Underrun {
                at_ns: 15,
                stream: 1,
                read: 99,
                written: 99,
            },
            ProbeEvent::BlockStall {
                at_ns: 17,
                stream: 2,
                blocks: 8,
            },
        ];
        for event in events {
            let decoded = decode_event(encode_event(event));
            assert_eq!(decoded, event, "{event:?}");
            assert_eq!(decoded.kind(), event.kind());
            assert_eq!(decoded.at_ns(), event.at_ns());
        }
    }

    /// 环形缓冲：写满后覆盖最旧、dropped 只加 1；快照只给最近 32 条且顺序是旧 → 新。
    #[test]
    fn ring_keeps_newest_events_and_counts_evictions() {
        let ring = InputProbeRing::new();
        assert!(ring.snapshot().is_empty());
        assert_eq!(ring.dropped(), 0);
        let total = PROBE_RING_CAPACITY + 40;
        for index in 0..total {
            ring.record(ProbeEvent::LateDrop {
                at_ns: index as u64,
                seq: index as u16,
                frames: 1,
            });
        }
        let log = ring.snapshot();
        assert_eq!(log.len(), PROBE_STATUS_EVENTS);
        let first = log.as_slice().first().copied().expect("first");
        assert_eq!(first.at_ns(), (total - PROBE_STATUS_EVENTS) as u64);
        let last = log.as_slice().last().copied().expect("last");
        assert_eq!(last.at_ns(), (total - 1) as u64);
        assert_eq!(ring.total(), total as u64);
        assert_eq!(ring.dropped(), (total - PROBE_RING_CAPACITY) as u64);
    }

    /// 快照长度随实际写入增长（不是永远 32 条），且尾部不被当作记录给出。
    #[test]
    fn ring_snapshot_length_tracks_written_events() {
        let ring = InputProbeRing::new();
        for index in 0..3u64 {
            ring.record(ProbeEvent::PrefillDone {
                at_ns: index + 1,
                fill_frames: 192,
            });
        }
        let log = ring.snapshot();
        assert_eq!(log.len(), 3);
        assert_eq!(log.as_slice()[2].at_ns(), 3);
    }

    #[test]
    fn probe_log_from_events_keeps_the_newest_part() {
        let events: Vec<ProbeEvent> = (0..(PROBE_STATUS_EVENTS + 5) as u64)
            .map(|index| ProbeEvent::BlockStall {
                at_ns: index,
                stream: 0,
                blocks: 1,
            })
            .collect();
        let log = ProbeLog::from_events(&events);
        assert_eq!(log.len(), PROBE_STATUS_EVENTS);
        assert_eq!(log.as_slice()[0].at_ns(), 5);
    }

    #[test]
    fn closed_probe_snapshot_is_off_with_no_events() {
        let snapshot = InputProbeSnapshot::default();
        assert!(!snapshot.enabled);
        assert_eq!(snapshot.dropped, 0);
        assert!(snapshot.events.is_empty());
    }
}
