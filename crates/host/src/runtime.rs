//! 单进程运行时接线（T70d）：AES67 UDP 收包线程 → SPSC → 块引擎 → ALSA 输出。
//!
//! 把三块已经就位的组件接成一条可跑的通路：
//!
//! 收包线程（std::net::UdpSocket）      SPSC（ring::channel，无锁）        RT / 块线程
//! recv() → RTP datagram + 到达时刻 → push → [已分配 PacketSlot 槽位] → pop → feed_packet_at()
//!                                                                  fill_block()
//!                                                                  SlotEngine::run_block()
//!                                                                  safety 安全静音
//!                                                                  AlsaOutputBackend::playout()
//!
//! # 到达时刻（T312）
//!
//! 收包线程在 `PacketSource::recv` 返回后立刻用 [`MonotonicNsClock`] 打一个 ns 时刻，
//! 随 `PacketSlot` 一起过无锁 SPSC；块线程把同一份时刻原样交给
//! `Aes67Input::feed_packet_at`，自适应轮询也用这个钟取 `now_ns`。
//! 该时钟是进程内 [`std::time::Instant`]（Linux CLOCK_MONOTONIC / Windows QPC）：跨线程
//! 可比较、不分配、不加锁。**禁止**用块序号/块时长合成到达时刻（那会把网络抖动抹平）。
//!
//! # 输入缺失不是故障（D-048/D-049，2026-12-13 产品口径）
//!
//! 现场口径（用户原话）：卡就卡了……真没接到、缓冲区也没有了，就补零就行了。因此：
//!
//! - **消费侧这一块没凑满数据 ≠ 输入源出故障**：抖动缓冲预填/重锚/预热本来就会短暂
//!   让 `filled_streams == 0`。旧实现把「连续几块没数据」当欠载锁存，于是 6 ms 的网络
//!   抖动被放大成约 5 s 的整机 fail-closed 静音（N150 实测）；T52 把阈值放宽到 250 ms
//!   只是过渡，判据仍然错位——水位/重锚与故障判定会抢同一个判断权。
//! - **块路径只补零**：本块没凑满时 `fill_block` 已经把缺口写成数字 0，图继续前进、
//!   引擎状态保持 running，输出就是「补零后的节目」；**不再**因输入缺失硬静音整机。
//! - **收包侧看门狗只做状态上报**：[InputSourceWatch] 在收包线程记录每路「最近一次成功
//!   收包的到达时刻」（Relaxed 原子量），控制面 [Runtime::input_source_status] 给出
//!   `source_absent` / `absent_ms` / `reason`。它不是故障：不改 `state`、不设
//!   `fault_latched`、不触发静音（D-049）。
//! - **冷启动同理**：还没有任何包时输出只能是静音（补零），收到包就出声，不「快速锁存」。
//! - **fail-closed 只留给真正的安全风险**（D-047）：输出设备丢失、DSP/图故障、坏系数
//!   仍锁存静音；「输入没数据」不属于这一类——那一刻输出本来就没有内容，补零即可。
//! - **自适应控制器仍是水位唯一 owner**：饥饿/重锚事件照旧反馈给 `Aes67Input` 的自适应
//!   控制器（提升目标水位）；安全层不碰目标水位。
//!
//! 判据阈值 [STREAM_ABSENT_MS] 放在收包侧而不是消费侧，是为了让「源真的不发了」与
//! 「源还在发、只是缓冲没凑满」在状态上可区分；块线程不需要为此做任何决定。
//!
//! # 线程与职责
//!
//! | 线程 | 入口 | 允许做的事 |
//! | --- | --- | --- |
//! | 收包线程 | Aes67Receiver | socket 收包、把整包拷进 SPSC（不解析、不分配、不碰 RT 状态） |
//! | 块线程（RT） | Runtime::run_block | 从 SPSC 取包（含到达时刻）→ Aes67Input::feed_packet_at / fill_block → SlotEngine::run_block → 写后端 |
//! | 控制线程 | Runtime::poll_device / Runtime::status / Runtime::prepare_plan / Runtime::commit_plan | 设备生命周期、状态快照、方案解码/准入/编译（允许 IO 与堆分配） |
//!
//! # 收包排空与两层丢弃（T322）
//!
//! 收包线程一次 `recv` 成功后继续取，直到 socket 空（内层 burst 上限 [RECV_DRAIN_BURST]）；
//! 块线程每个块把 SPSC 抽干（`while let Some(..)`）。两层都不"每块只取一个包"——
//! 否则一次调度延迟就会把内核缓冲填满（N150 实测 UdpRcvbufErrors = 48536 是 `lost`
//! 的主要来源）。内核层缓冲用 SO_RCVBUFFORCE/SO_RCVBUF 放大（请求值可配、状态回显
//! 回读值），内核层丢弃读 /proc/net/snmp 回显，应用侧 SPSC 满单独计 `queue_full_drops`：
//! **两层丢弃要分开看，不能相加成一个数**。
//!
//! # 为什么 SPSC 里搬的是原始 RTP 包，而不是解码后的块
//!
//! Aes67Input 是单所有者对象（feed_packet(&mut self) / fill_block(&mut self)），
//! 且两个方法都保证零分配、零锁、无 IO——收包与取块必须在同一个线程上下文里调用。
//! Runtime 持有 Aes67Input（任务要求），因此块线程负责 feed_packet + fill_block；
//! 收包线程只做网络 → 无锁环的搬运。
//!
//! 这样做的代价是 RT 线程要解析 RTP/L24；收益是不需要块级队列：音频时钟仍然是唯一的
//! 拉取者（块节奏由设备周期决定），不会出现收包线程按媒体速率产块、与设备时钟漂移导致的
//! 队列深度漂移。RT 线程每个块最多处理的包数被 SPSC 容量静态限定，因此解码工作量有界。
//!
//! # 实时约束
//!
//! Runtime::run_block 路径（含收包环出队、feed/fill、图处理、输出写）零分配、零锁、
//! 无日志、不 panic；所有缓冲（输入块、输出块、包缓冲、SPSC 槽位、S24_3LE 字节缓冲）都在
//! 构造期分配。错误经返回值/计数上报，不在 RT 路径构造带 String 的错误（后端故障的
//! BackendError::Fault(String) 是 alsa_backend 已声明的唯一分配例外，只发生在设备错误路径）。
//!
//! 控制面方法（Runtime::poll_device、Runtime::status、方案加载）不是 RT 安全：
//! DeviceSupervisor::poll 会做系统调用/外部命令，安全监督器构造故障文本会分配。调用方必须
//! 把它们放在控制上下文（独立线程或块循环之外），不要放进 RT 回调。
//!
//! # 设备掉线/缺失：fail-closed，不退出
//!
//! 声卡被拔掉/重新枚举（ALSA 写返回 `alsa pcm disconnected` 等）或启动时设备不在位时，
//! 生产宿主不应退出：Runtime 提供一条控制路径的生命周期：
//!
//! - 用 [`Runtime::new_deferred`] / [`Runtime::with_source_deferred`] 构造（**不**打开设备，
//!   收包线程/引擎/缓冲照常就位）；
//! - 设备未打开期间 [`Runtime::run_block`] 直接返回 [`BackendError::NotStarted`]：
//!   不推进输入/图状态、不写设备（fail-closed，进程保持运行）；
//! - 控制路径按退避调用 [`Runtime::open_device`] 重开；成功后**重建输入抖动缓冲**（抽干收包环
//!   里断线期间积压的旧包、重新分配 Aes67Input，预填从零开始），当前方案图/版本保持不动
//!   （不需要重新 apply_plan，version/graph_id 语义不变）；
//! - [`Runtime::clear_device_loss_fault`] 显式清除"设备丢失"造成的安全故障；处理器/欠载/
//!   换图等其它故障仍锁存（fail-closed 语义不变）；
//! - [`Runtime::close_device`] 释放旧句柄（设备已掉线时调用不会 panic）。
//!
//! 设备缺失永不导致退出；退避、日志限频与状态文件由宿主（rt-host）的监督循环负责。
//! 只有配置/方案准入类错误与无法恢复的内部错误才由宿主决定退出。
//!
//! # 未实现 / 边界（如实声明）
//!
//! - PTP / 媒体时钟：Aes67Input 的边界就是不碰 PTP；本模块同样不做首块延迟与时钟锚定。
//! - SO_RCVBUF：std::net::UdpSocket 没有 setsockopt。Linux 上用平台 FFI 设置（先
//!   `SO_RCVBUFFORCE`，没有 CAP_NET_ADMIN 时回落 `SO_RCVBUF`，后者会被
//!   `net.core.rmem_max` 截断），其它平台不设置；不为此引入新依赖。请求值优先级：
//!   配置显式值 > `KHAEN_RCVBUF_BYTES` > [DEFAULT_RCVBUF_BYTES]（8 MiB）；**实际生效值**
//!   用 `getsockopt(SO_RCVBUF)` 回读，经 `ReceiverStats::socket_rcvbuf_bytes` 如实回显
//!   （内核会把 SO_RCVBUF 请求翻倍并可能按 rmem_max 截断，只有回读值是真的）。
//! - 内核 socket 层丢包：`ReceiverStats::socket_drops` 读 Linux `/proc/net/snmp` 的
//!   Udp `RcvbufErrors`（**命名空间级累计值**，不是本 socket 专属；同进程只有一路收包
//!   socket 时近似等于它，多 socket/多进程时只能当上界）。读不到给 null + 稳定原因码，
//!   绝不编 0。
//! - 设备监督器的流控制：生产装配里 DeviceSupervisor 的 StreamControl 是 NullStream
//!   （只验证状态机与速率，不真正开关音频流）；ALSA PCM 由 Runtime::new 在构造期打开，
//!   设备缺失/掉线场景用 Runtime::new_deferred + Runtime::open_device 由宿主重试
//!   （见"设备掉线/缺失"一节）。把 Streaming 状态与后端 start/stop 联动留给 daemon 层
//!   （需要共享后端所有权，超出本任务）。
//! - 冗余流 / 丢包补偿 / RTCP：单流、无重传（与 aes67_input 的边界一致）。

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use khaen_core::plan::{Plan, PlanError};

use crate::admission::{Admission, AdmissionLimits};
use crate::aes67_bus::{Aes67InputBus, Aes67InputBusStats};
use crate::aes67_input::{
    AdaptiveSnapshot, AdaptiveSnapshotCell, Aes67Input, Aes67InputConfig, Aes67InputStats,
    FeedOutcome, InputError, L24_SAMPLE_BYTES,
};
use crate::alsa_backend::{AlsaOutputBackend, AlsaStats, PcmOutput};
use crate::backend::{AudioBackend, BackendError, DeviceConfig};
use crate::capture::{
    CaptureConfig, CaptureError, CaptureFillStatus, CaptureInput, CaptureStats, PcmCapture,
};
use crate::engine::{
    EngineConfig, EngineError, GraphInfo, MuteReceipt, Passthrough, Processor, Silent, SlotEngine,
};
use crate::graph::{CompileError, KernelChoice, PlanGraph};
use crate::output_stage::{MasterVolumeReceipt, OutputStage, OutputStageStatus};
use crate::ring::{self, Consumer, Producer};
use crate::safety::{
    FaultReason, FaultRecord, FaultScope, Recoverability, RecoveryAction, RuntimeState,
    SafetyPolicy, SafetySupervisor,
};
use crate::supervisor::{
    ClockSource, CommandRateControl, DeviceProbe, DeviceSupervisor, LifecycleState, MonotonicClock,
    NullStream, RateControl, StreamControl, SupervisorPolicy, SupervisorStatus, SysfsProbe,
};

// ===========================================================================
// 常量与稳定错误码
// ===========================================================================

/// 收包 SPSC 的默认容量（包槽数）。
pub const DEFAULT_PENDING_PACKETS: usize = 64;
/// 单个 UDP 载荷槽的默认字节数（覆盖 AES67 常见包长：8ch × 48 帧 = 1164B + 12B 头）。
pub const DEFAULT_PACKET_BYTES: usize = 2048;
/// 默认 socket 读超时（毫秒）；决定 Aes67Receiver::stop() 的最坏 join 延迟。
pub const DEFAULT_RECV_TIMEOUT_MS: u64 = 100;
/// 单个 UDP 载荷槽的编译期上限（槽位是定长数组，避免 RT 路径分配/回收堆内存）。
pub const MAX_PACKET_BYTES: usize = 2048;
/// 收包 SPSC 容量上限（防止配置把内存撑爆）。
pub const MAX_PENDING_PACKETS: usize = 1024;
/// RTP 基础头字节数（校验一个载荷至少能装一帧时使用）。
pub const RTP_HEADER_BYTES: usize = 12;

/// 运行时稳定错误码（固定字符串；状态/日志/协议里直接引用，不随实现变化）。
pub mod codes {
    /// 运行时配置自相矛盾（块长/速率/通道/收包参数）。
    pub const CONFIG: &str = "ERR_RUNTIME_CONFIG";
    /// 块引擎错误。
    pub const ENGINE: &str = "ERR_RUNTIME_ENGINE";
    /// 输出后端错误。
    pub const BACKEND: &str = "ERR_RUNTIME_BACKEND";
    /// 输入缺口：本块的输入没填满（块内已按「补零」处理，图继续前进）。
    ///
    /// 2026-12-13（D-048/D-049）起**不再决定故障**：连续无数据只累计饥饿计数并让
    /// 自适应控制器加水深；块路径不 `note_fault`、不锁存、不硬静音。源是否真的缺席
    /// 由收包侧看门狗另行上报（`Runtime::input_source_status` 的 `source_absent`）。
    /// 保留这个错误码只为「最近一次错误」语义与既有读方兼容。
    pub const UNDERRUN: &str = "ERR_RUNTIME_INPUT_UNDERRUN";
    /// 输入连续溢出达到安全阈值。
    pub const OVERRUN: &str = "ERR_RUNTIME_INPUT_OVERRUN";
    /// 多流输入总线配置错误。
    pub const INPUT_BUS: &str = "ERR_RUNTIME_INPUT_BUS";
    /// ALSA 采集输入错误。
    pub const CAPTURE: &str = "ERR_RUNTIME_CAPTURE";
    /// 其它内部故障。
    pub const INTERNAL: &str = "ERR_RUNTIME_INTERNAL";
    /// UDP socket 绑定失败。
    pub const RECEIVER_BIND: &str = "ERR_AES67_RECEIVER_BIND";
    /// 组播 join 失败。
    pub const RECEIVER_JOIN: &str = "ERR_AES67_RECEIVER_JOIN";
    /// socket 配置（读超时等）失败。
    pub const RECEIVER_SOCKET: &str = "ERR_AES67_RECEIVER_SOCKET";
    /// 收包线程创建失败。
    pub const RECEIVER_THREAD_SPAWN: &str = "ERR_AES67_RECEIVER_THREAD_SPAWN";
    /// 收包线程 panic（join 失败）。
    pub const RECEIVER_THREAD_PANIC: &str = "ERR_AES67_RECEIVER_THREAD_PANIC";
    /// 热重配被拒绝：目标配置非法（未触碰任何句柄）。
    pub const RECONFIGURE_CONFIG: &str = "ERR_RECONFIGURE_CONFIG";
    /// 热重配失败：收包侧重建失败（socket bind/join/线程）。
    pub const RECONFIGURE_RECEIVER: &str = "ERR_RECONFIGURE_RECEIVER";
    /// 热重配失败：新输出设备打不开。
    pub const RECONFIGURE_DEVICE: &str = "ERR_RECONFIGURE_DEVICE";
    /// 热重配失败：新 hw params 回读与目标不一致（或读不到）。
    pub const RECONFIGURE_VERIFY: &str = "ERR_RECONFIGURE_HW_VERIFY";
    /// 热重配失败且旧配置也恢复不了（设备/收包至少一项没回到旧状态）。
    pub const RECONFIGURE_ROLLBACK: &str = "ERR_RECONFIGURE_ROLLBACK";
}

/// 一路输入源被判定为「源无信号」的阈值（毫秒，**收包侧**判据）。
///
/// 为什么是 200 ms（每条都有实测依据，不是拍的）：
/// - **≥ 10× 实测到达间隔**：两路 RTP 的最大到达间隔是 6 ms / 3 ms（N150 上 tcpdump
///   60 s，无 100 ms 以上空洞）；200 ms ≈ 33× 最坏间隔，突发排空/调度抖动不会误报；
/// - **> 一次重锚 + 预热的代价**：一次时间线重锚实测 10–32 ms（4–12 个 Warmup 块，
///   见 HANDOFF/20261213-khaen-input-reanchor-diagnosis/REPORT.md），200 ms ≈ 6×；
///   而且这个看门狗看的是「包有没有到」——重锚/预热期间包照常到达，所以这条只是余量；
/// - **足够小**：源真的断了，状态在 0.2 s 内就能说清（输出不受影响，仍在补零跑）；
/// - **不与 T52 的 250 ms 打架**：旧容忍阈值只剩统计/兼容用途，新判据比它更早给出
///   明确原因。
pub const STREAM_ABSENT_MS: u64 = 200;

/// 输入源状态的原因字符串（稳定名字；状态/日志直接引用，不随实现变化）。
pub mod source_absence {
    /// 本次输入会话还没有收到过任何包（冷启动 / 刚恢复输入）。
    pub const NO_PACKET_YET: &str = "no_packet_yet";
    /// 距最近一次收包已超过 [`super::STREAM_ABSENT_MS`]。
    pub const SOURCE_SILENT: &str = "source_silent";
    /// 该路收包线程没在跑（被停掉/已经退出），无法判断源状态。
    pub const RECEIVER_STOPPED: &str = "receiver_stopped";
    /// 输入被控制面暂停（校准期间）：不是源缺席，只是我们没在收。
    pub const INPUT_PAUSED: &str = "input_paused";
}

/// 一路输入源的收包侧状态（控制面快照；**不是故障**）。
///
/// 语义（D-049）：`source_absent` 只回答问题「这一路最近还有没有包到达」，不改变
/// `RuntimeState`、不设 `fault_latched`、不触发静音。输入缺失时块路径补零、图继续跑；
/// 恢复收包后本字段下一拍就变 false，没有 188 块的自动恢复窗口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputSourceStatus {
    /// 流下标（0 = 主流；与 `RuntimeConfig` 流表同序）。
    pub stream: usize,
    /// 该路当前是否无信号（超过 [`STREAM_ABSENT_MS`] 没包，或本次会话一个包都没到）。
    pub source_absent: bool,
    /// 距最近一次收包的时长（毫秒）；None = 本次输入会话还没有过包（冷启动/刚恢复）。
    pub absent_ms: Option<u64>,
    /// `source_absent` 的原因（[`source_absence`] 里的稳定字符串；有信号时 None）。
    pub reason: Option<&'static str>,
}

/// 收包侧输入源看门狗：每路「最近一次成功收包的到达时刻」（单调钟 ns；0 = 从未收到）。
///
/// 为什么放在收包线程：判断「源还在不在」的权威事实是「有没有包到达」，而不是「消费侧
/// 这几块凑没凑满」——缓冲区预填/重锚/预热本来就会短暂让消费侧没数据（D-048）。
///
/// 实时约束：收包线程每成功收一个包做一次 Relaxed 原子写（无锁、不分配、不阻塞），
/// 控制面读。块路径不读它：输入缺失已经不需要块线程做任何故障决定。
#[derive(Debug)]
pub struct InputSourceWatch {
    /// 每路最近一次到达时刻（ns；0 = 本会话还没有包）。
    last_arrival_ns: Vec<AtomicU64>,
    /// 本输入会话的起点（ns）：一个包都没收到时，用它判断"已经静默多久"。
    ///
    /// 没有它的话，"从未收到包"会永远停在 `no_packet_yet`，无法在持续无包后升级成
    /// `source_silent`（两路里有一路从开机就没接上，状态必须能说清。
    started_ns: AtomicU64,
}

impl InputSourceWatch {
    /// 按流数分配（构造期一次；之后零分配）。`started_ns` 是本次输入会话的起点
    /// （与收包到达时刻同一个单调钟）。
    pub fn new(streams: usize, started_ns: u64) -> Self {
        Self {
            last_arrival_ns: (0..streams).map(|_| AtomicU64::new(0)).collect(),
            started_ns: AtomicU64::new(started_ns),
        }
    }

    /// 收包线程：记录一路的最近到达时刻（Relaxed 原子写；RT 安全）。
    #[inline]
    pub fn note_arrival(&self, stream: usize, arrival_ns: u64) {
        if let Some(slot) = self.last_arrival_ns.get(stream) {
            slot.store(arrival_ns, Ordering::Relaxed);
        }
    }

    /// 最近一次到达时刻（0 = 本会话还没有包）。
    pub fn last_arrival_ns(&self, stream: usize) -> u64 {
        self.last_arrival_ns
            .get(stream)
            .map_or(0, |slot| slot.load(Ordering::Relaxed))
    }

    /// 新输入会话（暂停恢复/重绑收包后）：把会话起点挪到 `now_ns` 并清掉旧时刻，
    /// 避免把上一会话的包算成本会话的。
    pub fn reset(&self, now_ns: u64) {
        self.started_ns.store(now_ns, Ordering::Relaxed);
        for slot in &self.last_arrival_ns {
            slot.store(0, Ordering::Relaxed);
        }
    }

    /// 一路状态快照（控制面；纯读，无分配）。
    ///
    /// `receiver_running == false` 且没有任何包时两者都说明「看不到源」，用原因区分：
    /// 收包线程停了是我们自己的事，不能冒充「源不发包」。
    pub fn status(&self, stream: usize, now_ns: u64, receiver_running: bool) -> InputSourceStatus {
        let last = self.last_arrival_ns(stream);
        if !receiver_running {
            return InputSourceStatus {
                stream,
                source_absent: true,
                absent_ms: (last != 0).then(|| now_ns.saturating_sub(last) / 1_000_000),
                reason: Some(source_absence::RECEIVER_STOPPED),
            };
        }
        if last == 0 {
            // 一个包都没收到：会话刚开始时是 no_packet_yet（冷启动）；持续超过阈值后
            // 升级成 source_silent（本来就该接上的那一路一直没接上）。
            let since_start_ms =
                now_ns.saturating_sub(self.started_ns.load(Ordering::Relaxed)) / 1_000_000;
            return if since_start_ms >= STREAM_ABSENT_MS {
                InputSourceStatus {
                    stream,
                    source_absent: true,
                    absent_ms: Some(since_start_ms),
                    reason: Some(source_absence::SOURCE_SILENT),
                }
            } else {
                InputSourceStatus {
                    stream,
                    source_absent: true,
                    absent_ms: None,
                    reason: Some(source_absence::NO_PACKET_YET),
                }
            };
        }
        let absent_ms = now_ns.saturating_sub(last) / 1_000_000;
        if absent_ms >= STREAM_ABSENT_MS {
            InputSourceStatus {
                stream,
                source_absent: true,
                absent_ms: Some(absent_ms),
                reason: Some(source_absence::SOURCE_SILENT),
            }
        } else {
            InputSourceStatus {
                stream,
                source_absent: false,
                absent_ms: Some(absent_ms),
                reason: None,
            }
        }
    }
}

// ===========================================================================
// 错误
// ===========================================================================

/// 收包侧错误：稳定错误码 + 人看的说明（构造于非实时路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverError {
    /// 稳定错误码（见 codes）。
    pub code: &'static str,
    /// 具体说明。
    pub message: String,
}

impl ReceiverError {
    /// 新建。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ReceiverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ReceiverError {}

/// 运行时错误（构造/块路径/方案加载共用）。
///
/// code() 给稳定错误码；Display 给人看。RT 路径只会返回 Engine 或 Backend 变体
/// （且仅在后端已声明可分配的故障路径），正常块不产生错误对象。
#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeError {
    /// 运行时配置非法或三段配置互相矛盾。
    Config(&'static str),
    /// AES67 输入配置/新建失败。
    Input(InputError),
    /// 多流 AES67 输入总线配置错误。
    Bus(crate::aes67_bus::BusError),
    /// ALSA 采集输入错误（配置/打开/线程/设备故障）。
    Capture(CaptureError),
    /// 块引擎错误。
    Engine(EngineError),
    /// 输出后端错误。
    Backend(BackendError),
    /// 收包 socket/线程错误。
    Receiver(ReceiverError),
    /// 方案文件解码失败（ABI v3 fail-closed）。
    Plan(PlanError),
    /// 方案图编译失败（准入拒绝单独展开，见 Admission 变体）。
    Compile(CompileError),
    /// 准入拒绝（单独展开，便于控制面原样上报 admission_rejected）。
    Admission(Admission),
    /// 方案草稿与当前执行器版本不匹配（过期草稿）。
    DraftInvalid(&'static str),
}

impl RuntimeError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            RuntimeError::Config(_) => codes::CONFIG,
            RuntimeError::Input(err) => err.name(),
            RuntimeError::Bus(_) => codes::INPUT_BUS,
            RuntimeError::Capture(err) => match err {
                CaptureError::BadConfig(_) => codes::CONFIG,
                _ => codes::CAPTURE,
            },
            RuntimeError::Engine(_) => codes::ENGINE,
            RuntimeError::Backend(_) => codes::BACKEND,
            RuntimeError::Receiver(err) => err.code,
            RuntimeError::Plan(_) => "ERR_RUNTIME_PLAN",
            RuntimeError::Compile(_) => "ERR_RUNTIME_PLAN_COMPILE",
            RuntimeError::Admission(_) => "admission_rejected",
            RuntimeError::DraftInvalid(_) => "engine_token_invalid",
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::Config(message) => write!(f, "runtime config: {message}"),
            RuntimeError::Input(err) => write!(f, "aes67 input: {err}"),
            RuntimeError::Bus(err) => write!(f, "aes67 input bus: {err}"),
            RuntimeError::Capture(err) => write!(f, "alsa capture: {err}"),
            RuntimeError::Engine(err) => write!(f, "engine: {err}"),
            RuntimeError::Backend(err) => write!(f, "backend: {err}"),
            RuntimeError::Receiver(err) => write!(f, "receiver: {err}"),
            RuntimeError::Plan(err) => write!(f, "plan decode: {err}"),
            RuntimeError::Compile(err) => write!(f, "plan compile: {err}"),
            RuntimeError::Admission(admission) => {
                write!(f, "admission rejected: {}", admission.summary())
            }
            RuntimeError::DraftInvalid(message) => write!(f, "plan draft: {message}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<ReceiverError> for RuntimeError {
    fn from(value: ReceiverError) -> Self {
        RuntimeError::Receiver(value)
    }
}

// ===========================================================================
// 收包配置 / 包源
// ===========================================================================

/// 收包侧配置（构造期固定）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverConfig {
    /// SPSC 容量（包槽数，向上取整到 2 的幂）；收包过快时满队列丢包并计数。
    pub pending_packets: usize,
    /// 单包最大字节数（≤ MAX_PACKET_BYTES）；超过的 datagram 会被截断（RTP 解析计 malformed）。
    pub packet_bytes: usize,
    /// socket 读超时（毫秒，≥1）。决定 stop() 的最坏 join 延迟。
    pub recv_timeout_ms: u64,
    /// 组播 join 的接口地址；None = INADDR_ANY（由系统选默认接口）。
    pub interface: Option<Ipv4Addr>,
    /// 请求的 SO_RCVBUF 字节数（best-effort：Linux 平台 FFI 设置，其它平台不生效）。
    ///
    /// `None` = 没有显式指定：按环境变量 `KHAEN_RCVBUF_BYTES` 解析，仍未给出时用
    /// [DEFAULT_RCVBUF_BYTES]。想「完全不设置、用内核默认」请给 `KHAEN_RCVBUF_BYTES=0`
    /// （`0`/`off`/`none` 都表示不设置）；`Some(n)` 是显式值，优先于环境变量。
    pub rcvbuf_bytes: Option<usize>,
}

/// 设置 SO_RCVBUF 请求值的环境变量名（字节；`0`/`off`/`none` = 不设置）。
pub const RCVBUF_ENV: &str = "KHAEN_RCVBUF_BYTES";

/// 默认请求的 socket 收包缓冲（8 MiB，请求值；不是回读的实际值）。
///
/// 为什么不用系统默认（约 208 KiB）：AES67 是 1000 pps 的突发流，收包线程一旦被调度延迟
/// 几十毫秒，默认缓冲就会溢出；而内核丢弃发生在 socket 层，应用只能通过 Udp 的
/// RcvbufErrors 间接看到，很容易被误判成网络丢包（2026-12-01 实测：同一窗口普通 socket
/// 收满 10,223 包、rt-host 只计到 9,182，而 rcvbuf_bytes 默认是 None，SO_RCVBUF 根本
/// 没设上）。
///
/// 8 MiB 的量化依据（1000 pps 是最坏包率、按包长算最容易看懂的换算）：
/// - 典型 AES67 包：8ch × 48 帧 × 3 B（L24）+ 12 B RTP = 1164 B，加 UDP/IP 头 1192 B；
/// - 以太网 MTU 内最大 UDP 载荷 1472 B 是上界：1000 pps × 1472 B = 1.472 MB/s；
/// - 请求 8 MiB ≈ **5.7 s** 的字节余量；内核把 SO_RCVBUF 请求翻倍记账（sk_rcvbuf =
///   2 × 请求），成功时实际约 16 MiB ≈ **11 s**；
/// - 若被 `net.core.rmem_max`（默认 208 KiB）截断，实际只剩 2 × 208 KiB = 425,984 B
///   ≈ **0.29 s**（≈ 145 个 1472 B 包）——所以要么用 SO_RCVBUFFORCE（需要 CAP_NET_ADMIN），
///   要么把设备上的 rmem_max 调大；状态里回显的是**回读值**，两种情况能直接区分。
/// - 更细的记账：内核按 skb truesize（约 1.5–2.5 KB/包）占用 sk_rcvbuf，因此 16 MiB
///   实际约能存 6.7k–11k 个包（6.7–11 s @1000 pps），量级与上面的字节换算一致。
pub const DEFAULT_RCVBUF_BYTES: usize = 8 << 20;

/// SO_RCVBUF 请求值上限（256 MiB）：配置写错时不至于把内存吃光（内核仍会按 rmem_max 截断）。
pub const MAX_RCVBUF_BYTES: usize = 256 << 20;

impl Default for ReceiverConfig {
    fn default() -> Self {
        Self {
            pending_packets: DEFAULT_PENDING_PACKETS,
            packet_bytes: DEFAULT_PACKET_BYTES,
            recv_timeout_ms: DEFAULT_RECV_TIMEOUT_MS,
            interface: None,
            // None = 未显式指定：绑定 socket 时按 KHAEN_RCVBUF_BYTES 解析，再退默认值。
            rcvbuf_bytes: None,
        }
    }
}

impl ReceiverConfig {
    /// 校验收包配置；错误信息点名字段（由调用方映射成稳定错误码）。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.pending_packets == 0 || self.pending_packets > MAX_PENDING_PACKETS {
            return Err("receiver.pending_packets must be in 1..=MAX_PENDING_PACKETS");
        }
        if self.packet_bytes <= RTP_HEADER_BYTES || self.packet_bytes > MAX_PACKET_BYTES {
            return Err("receiver.packet_bytes must be in (RTP_HEADER_BYTES, MAX_PACKET_BYTES]");
        }
        if self.recv_timeout_ms == 0 || self.recv_timeout_ms > 60_000 {
            return Err("receiver.recv_timeout_ms must be in 1..=60000");
        }
        Ok(())
    }

    /// 实际要请求的 SO_RCVBUF 字节数（`None` = 不设置，用内核默认）。
    ///
    /// 优先级：显式 `rcvbuf_bytes` > `KHAEN_RCVBUF_BYTES` > [DEFAULT_RCVBUF_BYTES]。
    /// 读环境变量会分配 `String`，因此只允许在**构造/绑定 socket** 时调用（不是 RT 路径；
    /// 绑定发生在启动或热重配，哪一次读 env 就按哪一次生效）。
    pub fn effective_rcvbuf_bytes(&self) -> Option<usize> {
        self.rcvbuf_bytes.or_else(rcvbuf_bytes_from_env)
    }
}

/// 解析 `KHAEN_RCVBUF_BYTES`：未设置 → [DEFAULT_RCVBUF_BYTES]；非法值 → 默认值 + 一条警告。
///
/// 为什么非法值不报错退出：收包能力比不上线更重要——配置写错不该让 daemon 起不来，
/// 但必须留痕（stderr 一行），且状态里回显的是**回读的实际值**，读的人不需要信任配置。
pub fn rcvbuf_bytes_from_env() -> Option<usize> {
    match std::env::var(RCVBUF_ENV) {
        Ok(raw) => match parse_rcvbuf_env_value(&raw) {
            Ok(bytes) => bytes,
            Err(reason) => {
                eprintln!(
                    "khaen-recv: {RCVBUF_ENV}={raw:?} {reason}; falling back to {DEFAULT_RCVBUF_BYTES} bytes"
                );
                Some(DEFAULT_RCVBUF_BYTES)
            }
        },
        // 变量不存在（或不是 UTF-8）：按默认值处理。
        Err(_) => Some(DEFAULT_RCVBUF_BYTES),
    }
}

/// `KHAEN_RCVBUF_BYTES` 的纯解析（不读环境变量，便于离线测试）。
///
/// 返回 `Ok(None)` = 显式要求不设置（`0`/`off`/`none`/`false`/`no`，大小写不敏感）；
/// `Ok(Some(n))` = 请求 n 字节（≤ [MAX_RCVBUF_BYTES]）；`Err(reason)` = 非法值。
/// 允许下划线与前后空白（`8_388_608`、`" 1048576 "`），方便写在部署脚本里。
pub fn parse_rcvbuf_env_value(raw: &str) -> Result<Option<usize>, &'static str> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("is empty");
    }
    let lowered = text.to_ascii_lowercase();
    if matches!(lowered.as_str(), "0" | "off" | "none" | "false" | "no") {
        return Ok(None);
    }
    let digits: String = text.chars().filter(|ch| *ch != '_').collect();
    match digits.parse::<usize>() {
        Ok(0) => Ok(None),
        Ok(bytes) if bytes <= MAX_RCVBUF_BYTES => Ok(Some(bytes)),
        Ok(_) => Err("exceeds the 256 MiB limit"),
        Err(_) => Err("is not a byte count"),
    }
}

/// socket 层丢弃的两份口径（都来自 Linux `SO_RXQ_OVFL` cmsg）。
///
/// 为什么给两份：`lost_socket` 是我们**本地按增量累加**出来的（每个报文都带"此刻本 socket
/// 累计丢弃"，相邻两个的差就是这期间丢的个数），`socket_rxq_ovfl` 是**内核亲口说的累计值**。
/// 两者在 u32 未回绕时必须相等——不等说明本地累加/读取漏了一拍，这是唯一能自证的口径。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketDropCounters {
    /// 本地累加：lost 里属于 socket 层的那部分。
    pub lost_socket: u64,
    /// 内核累计（cmsg 原始值，u32 会回绕）。
    pub socket_rxq_ovfl: u64,
}

/// 一个可注入的 UDP 包源。
///
/// 契约：
/// - recv 返回一个完整 datagram（RTP 包）的字节数，写入 buf[..n]；
/// - 空闲时必须在有限时间内返回 WouldBlock/TimedOut（收包线程靠这个检查停止标志，
///   永远阻塞的实现在 stop() 时无法 join）；
/// - 实现方在接收线程上运行，允许加锁/分配（不是 RT 路径）。
pub trait PacketSource: Send {
    /// 收一个 datagram；Ok(0) 表示一个空 datagram（不是无数据）。
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize>;

    /// 本端地址（诊断用；未知返回 None）。
    fn local_addr(&self) -> Option<SocketAddr> {
        None
    }

    /// SO_RCVBUF 是否真的设置成功（best-effort；默认 false）。
    fn rcvbuf_applied(&self) -> bool {
        false
    }

    /// **实际生效**的 SO_RCVBUF 字节数（`getsockopt` 回读；None = 未设置/平台不支持/读不到）。
    ///
    /// 为什么不是请求值：内核会把 SO_RCVBUF 请求翻倍，并按 `net.core.rmem_max` 截断
    /// （`SO_RCVBUFFORCE` 才绕过它），所以只有回读值能回答"到底缓冲了多少"。
    fn rcvbuf_bytes(&self) -> Option<usize> {
        None
    }

    /// socket 层丢弃（Linux `SO_RXQ_OVFL`）。
    ///
    /// `Err(reason)` = 本平台/本 socket 拿不到（状态里给 null + 稳定原因码，不编 0）。
    /// 这是 cmsg 的缓存值，读它零系统调用，因此收包线程每轮排空后读一次。
    fn socket_drops(&self) -> Result<SocketDropCounters, &'static str> {
        Err(socket_drop_codes::RXQ_OVFL_UNSUPPORTED)
    }
}

/// 采集模式下替代 UDP 的惰性包源：不占端口，按固定节拍返回 WouldBlock。
///
/// 采集模式不复用 AES67 收包路径，但 Runtime 的 receiver 字段仍是单所有者结构；
/// 用惰性源保持"收包线程可停止/统计可读"的形状，避免让接收器变成 Option 后
/// 在热重配/设备重开的每条路径上都多一层分支（采集模式的热重配本身 fail-closed）。
struct IdlePacketSource;

impl PacketSource for IdlePacketSource {
    fn recv(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        thread::sleep(Duration::from_millis(20));
        Err(io::Error::from(io::ErrorKind::WouldBlock))
    }
}

/// 真实 UDP 收包源：绑定端口 → join 组播组 → 设置读超时 →（可选）SO_RCVBUF → 批量收包。
///
/// 组播路径（Linux）：**绑组地址** + SO_REUSEADDR + `IP_MULTICAST_ALL=0`，且 `SO_RCVBUF`
/// 在 bind 之前设置（见 [bind_multicast_socket]）。收包用 `recvmmsg` 一次搬一批
/// （见 [batch_ffi]），并读 `SO_RXQ_OVFL` 把 socket 层丢弃单独计出来。
#[derive(Debug)]
pub struct UdpPacketSource {
    socket: UdpSocket,
    rcvbuf_applied: bool,
    /// 请求的 SO_RCVBUF 字节数（None = 不设置）。
    rcvbuf_requested: Option<usize>,
    /// 回读的实际 SO_RCVBUF 字节数（None = 未设置/平台不支持/读不到）。
    rcvbuf_bytes: Option<usize>,
    /// 批量收包暂存（仅 64 位 Linux；None = 回落单包 `recv`）。
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    batch: Option<batch_ffi::RecvBatch>,
    /// `SO_RXQ_OVFL` 不可用的原因（None = 已启用）。
    rxq_overflow_reason: Option<&'static str>,
}

impl UdpPacketSource {
    /// 按输入配置绑定端口并 join 组播组。
    ///
    /// 错误映射：bind → codes::RECEIVER_BIND，join → codes::RECEIVER_JOIN，
    /// set_read_timeout → codes::RECEIVER_SOCKET。错误码稳定，消息带 OS 原始错误。
    pub fn bind(
        input: &Aes67InputConfig,
        receiver: &ReceiverConfig,
    ) -> Result<Self, ReceiverError> {
        // **立即 bind，绝不按需**：发送端是常驻发流（静音也发 RTP），一旦延后 bind，
        // 我们就会落在一条已经跑了几十万包的流中间——第一个序号跳变其实来自"没监听的
        // 窗口"，会把 lost 归因污染成网络丢包。bind 生命周期 = 进程/流配置生命周期。
        //
        // 组播 → 绑组地址（不是 INADDR_ANY）+ join 组；单播 → bind 本端目的地址，不 join。
        let multicast = input.multicast_addr.is_multicast();
        let local = SocketAddrV4::new(input.multicast_addr, input.port);
        let rcvbuf_requested = receiver.effective_rcvbuf_bytes();
        let mut rcvbuf_applied = false;
        let mut rcvbuf_bytes = None;
        let socket = if multicast {
            #[cfg(target_os = "linux")]
            {
                let (socket, applied, actual) =
                    bind_multicast_socket(input.multicast_addr, input.port, rcvbuf_requested)?;
                rcvbuf_applied = applied;
                rcvbuf_bytes = actual;
                socket
            }
            #[cfg(not(target_os = "linux"))]
            {
                // 非 Linux：保持 INADDR_ANY + 端口（Windows 的地址冲突语义与 Linux 不同，
                // 且没有 IP_MULTICAST_ALL；组过滤靠 join + 内核默认行为）。
                // 该平台的 SO_RCVBUF 函数是 no-op，下面会如实上报 false/None。
                let any = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, input.port);
                UdpSocket::bind(any).map_err(|err| {
                    ReceiverError::new(
                        codes::RECEIVER_BIND,
                        format!("bind udp {any} failed: {err}"),
                    )
                })?
            }
        } else {
            UdpSocket::bind(local).map_err(|err| {
                ReceiverError::new(
                    codes::RECEIVER_BIND,
                    format!("bind udp {local} failed: {err}"),
                )
            })?
        };
        let timeout = Duration::from_millis(receiver.recv_timeout_ms.max(1));
        socket.set_read_timeout(Some(timeout)).map_err(|err| {
            ReceiverError::new(
                codes::RECEIVER_SOCKET,
                format!("set udp read timeout {timeout:?} failed: {err}"),
            )
        })?;
        if multicast {
            let interface = receiver.interface.unwrap_or(Ipv4Addr::UNSPECIFIED);
            socket
                .join_multicast_v4(&input.multicast_addr, &interface)
                .map_err(|err| {
                    ReceiverError::new(
                        codes::RECEIVER_JOIN,
                        format!(
                            "join multicast group {} on interface {interface} failed: {err}",
                            input.multicast_addr
                        ),
                    )
                })?;
        }
        // SO_RCVBUF：组播路径已在 bind 之前设置（见 bind_multicast_socket）；其它路径在这里
        // best-effort 补一次（单播/非 Linux）。最后**不管成功与否都回读实际值**——状态出口只信
        // 回读值，不信请求值。
        if rcvbuf_requested.is_some_and(|bytes| !rcvbuf_applied && apply_rcvbuf(&socket, bytes)) {
            rcvbuf_applied = true;
        }
        if rcvbuf_applied {
            rcvbuf_bytes = read_rcvbuf(&socket);
        }
        // 批量收包（recvmmsg）与 SO_RXQ_OVFL：仅 64 位 Linux；其它平台回落单包 recv。
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let (batch, rxq_overflow_reason) = {
            use std::os::fd::AsRawFd;
            let enabled = batch_ffi::enable_rxq_overflow(socket.as_raw_fd());
            let batch = batch_ffi::RecvBatch::new(receiver.packet_bytes.min(MAX_PACKET_BYTES));
            (
                Some(batch),
                if enabled {
                    None
                } else {
                    Some(socket_drop_codes::RXQ_OVFL_NOT_ENABLED)
                },
            )
        };
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let rxq_overflow_reason: Option<&'static str> =
            Some(socket_drop_codes::RXQ_OVFL_UNSUPPORTED);
        Ok(Self {
            socket,
            rcvbuf_applied,
            rcvbuf_requested,
            rcvbuf_bytes,
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            batch,
            rxq_overflow_reason,
        })
    }

    /// 本端 socket 地址。
    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// 请求的 SO_RCVBUF 字节数（None = 不设置）。
    ///
    /// 与 [Self::rcvbuf_bytes] 配对：请求值与回读值的差说明内核做了什么
    /// （SO_RCVBUF 翻倍记账、被 `net.core.rmem_max` 截断）。
    pub fn rcvbuf_requested_bytes(&self) -> Option<usize> {
        self.rcvbuf_requested
    }

    /// **实际生效**的 SO_RCVBUF 字节数（`getsockopt` 回读；非 Linux 恒 None）。
    pub fn rcvbuf_bytes(&self) -> Option<usize> {
        self.rcvbuf_bytes
    }
}

impl PacketSource for UdpPacketSource {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // 批量路径：先从 recvmmsg 的批里搬；批空了再收一批。
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        if self.batch.is_some() {
            if let Some(len) = self.batch.as_mut().and_then(|batch| batch.next_packet(buf)) {
                return Ok(len);
            }
            let refill = {
                use std::os::fd::AsRawFd;
                let fd = self.socket.as_raw_fd();
                self.batch.as_mut().expect("batch checked above").refill(fd)
            };
            match refill {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Ok(_) => {
                    return self
                        .batch
                        .as_mut()
                        .and_then(|batch| batch.next_packet(buf))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock));
                }
                Err(err) => {
                    if batch_ffi::is_unsupported(&err) {
                        // 老内核没有 recvmmsg：永久回落单包 recv，并如实记原因。
                        self.batch = None;
                        self.rxq_overflow_reason = Some(socket_drop_codes::RXQ_OVFL_UNSUPPORTED);
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        self.socket.recv(buf)
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        UdpSocket::local_addr(&self.socket).ok()
    }

    fn rcvbuf_applied(&self) -> bool {
        self.rcvbuf_applied
    }

    fn rcvbuf_bytes(&self) -> Option<usize> {
        self.rcvbuf_bytes
    }

    fn socket_drops(&self) -> Result<SocketDropCounters, &'static str> {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        if let Some(batch) = self.batch.as_ref() {
            if let Some(kernel) = batch.last_drops() {
                return Ok(SocketDropCounters {
                    lost_socket: batch.lost_socket(),
                    socket_rxq_ovfl: u64::from(kernel),
                });
            }
        }
        match self.rxq_overflow_reason {
            Some(reason) => Err(reason),
            None => Err(socket_drop_codes::RXQ_OVFL_NO_SAMPLE),
        }
    }
}

/// Linux 组播收包 socket：绑**组地址** + SO_REUSEADDR + `IP_MULTICAST_ALL=0`。
///
/// 三件事都必须做，缺一件就会收到不属于本流的包（这就是 foreign_payloads 约占 50% 的原因）：
///
/// 1. `SO_REUSEADDR`：NSP 两路流用同一端口（16.150/16.151:5004），没有它第二个 socket
///    bind 直接失败；
/// 2. **bind 组地址**（不是 `INADDR_ANY`）：内核据此只把该组（+ 该端口的单播）投给本 socket。
///    绑不上（容器/内核限制）时回落 `INADDR_ANY` 并打一行 stderr——回落时只能靠第 3 条过滤；
/// 3. `IP_MULTICAST_ALL=0`：Linux 默认会把**本机加入的所有组**在该端口上的流量投给每个
///    同端口 socket（同端口单播也算），不置 0 就必然收到别的流的包。
///
/// 另外 `SO_RCVBUF/SO_RCVBUFFORCE` 必须在 **bind 之前**设置：bind 之后到 join 之间的窗口里
/// 内核已经可能把包排进这个 socket，缓冲那时还是系统默认（约 208 KiB）。
/// 只影响组播路径；单播/非 Linux 仍走 std bind。
#[cfg(target_os = "linux")]
fn bind_multicast_socket(
    group: Ipv4Addr,
    port: u16,
    rcvbuf_request: Option<usize>,
) -> Result<(UdpSocket, bool, Option<usize>), ReceiverError> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::os::fd::AsRawFd;

    let group_addr = SocketAddrV4::new(group, port);
    let any_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|err| {
        ReceiverError::new(
            codes::RECEIVER_BIND,
            format!("create udp socket for {group_addr} failed: {err}"),
        )
    })?;
    socket.set_reuse_address(true).map_err(|err| {
        ReceiverError::new(
            codes::RECEIVER_SOCKET,
            format!("set SO_REUSEADDR for {group_addr} failed: {err}"),
        )
    })?;
    // bind 之前放大接收缓冲：bind 之后的窗口里内核就可能开始排包。
    let rcvbuf_applied =
        rcvbuf_request.is_some_and(|bytes| apply_rcvbuf_fd(socket.as_raw_fd(), bytes));
    let rcvbuf_bytes = if rcvbuf_applied {
        read_rcvbuf_fd(socket.as_raw_fd())
    } else {
        None
    };
    // 先绑组地址；失败再退回 INADDR_ANY（+ 依赖 IP_MULTICAST_ALL=0 过滤）。
    let group_target: SocketAddr = group_addr.into();
    if let Err(group_error) = socket.bind(&group_target.into()) {
        eprintln!(
            "khaen-aes67-rx: bind {group_addr} failed ({group_error}); falling back to {any_addr} with IP_MULTICAST_ALL=0"
        );
        let any_target: SocketAddr = any_addr.into();
        socket.bind(&any_target.into()).map_err(|err| {
            ReceiverError::new(
                codes::RECEIVER_BIND,
                format!("bind udp {any_addr} failed: {err} (group bind {group_addr} also failed: {group_error})"),
            )
        })?;
    }
    // 每个流的 socket 只接受自己显式 join 的组；否则同端口两个 socket 会互相收到对方组。
    socket.set_multicast_all_v4(false).map_err(|err| {
        ReceiverError::new(
            codes::RECEIVER_SOCKET,
            format!("set IP_MULTICAST_ALL=0 for {group_addr} failed: {err}"),
        )
    })?;
    Ok((socket.into(), rcvbuf_applied, rcvbuf_bytes))
}

/// Linux `<sys/socket.h>` 里的常量（std 不导出；只在本文件的 FFI 里使用）。
#[cfg(target_os = "linux")]
mod sockopt {
    /// `SOL_SOCKET`（asm-generic/socket.h）。
    pub(super) const SOL_SOCKET: i32 = 1;
    /// `SO_RCVBUF`：受 `net.core.rmem_max` 截断，内核把请求值翻倍记账。
    pub(super) const SO_RCVBUF: i32 = 8;
    /// `SO_RCVBUFFORCE`：绕过 `net.core.rmem_max`，需要 CAP_NET_ADMIN。
    pub(super) const SO_RCVBUFFORCE: i32 = 33;
    /// `SO_RXQ_OVFL`：启用后每个 `recvmsg` 带一条 cmsg，给出**本 socket** 累计丢弃数。
    pub(super) const SO_RXQ_OVFL: i32 = 40;

    extern "C" {
        pub(super) fn setsockopt(
            socket: i32,
            level: i32,
            option_name: i32,
            option_value: *const std::ffi::c_void,
            option_len: u32,
        ) -> i32;
        pub(super) fn getsockopt(
            socket: i32,
            level: i32,
            option_name: i32,
            option_value: *mut std::ffi::c_void,
            option_len: *mut u32,
        ) -> i32;
    }
}

/// best-effort 设置 SO_RCVBUF：先 `SO_RCVBUFFORCE`，失败回落 `SO_RCVBUF`；其它平台不生效。
///
/// 为什么优先 FORCE：普通 `SO_RCVBUF` 被 `net.core.rmem_max`（常见默认 208 KiB）截断，
/// 8 MiB 的请求在那里只剩 2 × 208 KiB ≈ 0.29 s 的余量（1000 pps × 1472 B），等于没设；
/// FORCE 需要 CAP_NET_ADMIN，因此**必须**保留回落路径（普通用户跑 daemon 时照样能用）。
/// 返回是否至少有一个 setsockopt 成功；实际生效值另由 [read_rcvbuf_fd] 回读。
///
/// 接受裸 fd（不只是 `&UdpSocket`）：组播路径要在 socket2 里**bind 之前**设置。
#[cfg(target_os = "linux")]
fn apply_rcvbuf_fd(fd: std::os::fd::RawFd, bytes: usize) -> bool {
    let value = i32::try_from(bytes).unwrap_or(i32::MAX);
    let apply = |option_name: i32| {
        // SAFETY: fd 由调用方保证存活；option_value 指向一个存活的 i32，
        // option_len 是 Linux socklen_t（u32）下的 sizeof(i32)，与 setsockopt 的 C 约定一致。
        unsafe {
            sockopt::setsockopt(
                fd,
                sockopt::SOL_SOCKET,
                option_name,
                (&value as *const i32).cast(),
                core::mem::size_of::<i32>() as u32,
            ) == 0
        }
    };
    apply(sockopt::SO_RCVBUFFORCE) || apply(sockopt::SO_RCVBUF)
}

#[cfg(target_os = "linux")]
fn apply_rcvbuf(socket: &UdpSocket, bytes: usize) -> bool {
    use std::os::fd::AsRawFd;
    apply_rcvbuf_fd(socket.as_raw_fd(), bytes)
}

#[cfg(not(target_os = "linux"))]
fn apply_rcvbuf(_socket: &UdpSocket, _bytes: usize) -> bool {
    false
}

/// 回读实际生效的 SO_RCVBUF（Linux `getsockopt`；其它平台恒 None）。
///
/// 内核会把 `SO_RCVBUF` 请求翻倍记账，所以回读值通常是请求值的 2 倍；被 rmem_max 截断
/// 时回读值会明显小于请求值——这正是状态里要能看出来的事实。
#[cfg(target_os = "linux")]
fn read_rcvbuf_fd(fd: std::os::fd::RawFd) -> Option<usize> {
    let mut value: i32 = 0;
    let mut len = core::mem::size_of::<i32>() as u32;
    // SAFETY: option_value 指向一个存活的 i32，option_len 指向存活的 u32；
    // 成功后 getsockopt 只写这两个局部变量（不超过 sizeof(i32) 字节）。
    let ok = unsafe {
        sockopt::getsockopt(
            fd,
            sockopt::SOL_SOCKET,
            sockopt::SO_RCVBUF,
            (&mut value as *mut i32).cast(),
            &mut len,
        ) == 0
    };
    if ok && value > 0 {
        usize::try_from(value).ok()
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn read_rcvbuf(socket: &UdpSocket) -> Option<usize> {
    use std::os::fd::AsRawFd;
    read_rcvbuf_fd(socket.as_raw_fd())
}

#[cfg(not(target_os = "linux"))]
fn read_rcvbuf(_socket: &UdpSocket) -> Option<usize> {
    None
}

/// `recvmmsg` 批量收包 + `SO_RXQ_OVFL` 丢弃计数（64 位 Linux）。
///
/// 为什么要批量：AES67 是 1000 pps 的定速流，一次调度延迟/一次中断合并就会在 socket 里攒下
/// 几十个包。每个包一次 `recvfrom` 意味着每个包一次系统调用 + 一次调度点；`recvmmsg` 把一批
/// （这里 32 个）包在一次系统调用里搬进用户态，收包线程只做「搬包 + 塞无锁环」。
///
/// 为什么同时读 `SO_RXQ_OVFL`：`/proc/net/snmp` 的 Udp RcvbufErrors 是**命名空间级**累计量，
/// 多 socket/多进程时无法归因；`SO_RXQ_OVFL` 的 cmsg 给的是**本 socket** 自创建以来的
/// 累计丢弃数（u32），这才能把 `lost` 拆成 socket 层与序号层两部分。
///
/// 只编译在 64 位 Linux 上：`struct msghdr` 在 32 位上布局不同（这里手写 C ABI，必须布局
/// 精确），32 位/其它平台照旧走单包 `recv`（下面 `UdpPacketSource::recv` 有回落）。
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod batch_ffi {
    use std::ffi::c_void;
    use std::io;
    use std::os::fd::RawFd;

    /// 一批最多几个包（选 32：一次延迟攒下的典型突发量，且 32 × 2 KiB = 64 KiB 的暂存可接受）。
    pub(super) const BATCH: usize = 32;
    /// 每个报文的辅助数据缓冲（`CMSG_SPACE(4)` 是 24 B，留 64 B 给未来的 cmsg）。
    const CONTROL_BYTES: usize = 64;
    /// 控制缓冲用 u64 分配，保证 8 字节对齐（cmsghdr 要求 8 对齐）。
    const CONTROL_WORDS: usize = CONTROL_BYTES / core::mem::size_of::<u64>();
    /// `MSG_WAITFORONE`：有 1 个包就返回，不等到凑满 32 个（否则空闲时会白等）。
    const MSG_WAITFORONE: i32 = 0x1_0000;
    /// `struct cmsghdr` 的头部长度（64 位：usize + i32 + i32）。
    const CMSG_HDR_LEN: usize = 16;
    /// ENOSYS：内核不支持 recvmmsg 时回落单包收（不 panic、不静默停收）。
    const ENOSYS: i32 = 38;

    #[repr(C)]
    #[derive(Debug)]
    struct Iovec {
        iov_base: *mut c_void,
        iov_len: usize,
    }

    /// 与 Linux 64 位 `struct msghdr` 逐字段对应（不可加字段/改顺序）。
    #[repr(C)]
    #[derive(Debug)]
    struct Msghdr {
        msg_name: *mut c_void,
        msg_namelen: u32,
        msg_iov: *mut Iovec,
        msg_iovlen: usize,
        msg_control: *mut c_void,
        msg_controllen: usize,
        msg_flags: i32,
    }

    // SAFETY（T334）：三个 C 布局结构里的裸指针只指向 RecvBatch 自己持有的堆缓冲
    // （slab / control / iovecs），不指向线程栈、不跨线程共享；接收线程创建、使用、释放
    // 全在同一个线程里，跨线程移动 RecvBatch 时堆地址不变，因此实现 Send 是安全的。
    // 不加这段，Linux 上 UdpPacketSource 无法 move 进接收线程（CI clippy 报 E0277）。
    // 注意：这三行必须在 #[repr(C)] 之前，否则属性会挂到 impl 块上（T334 第一次 CI 就栽在这）。
    unsafe impl Send for Iovec {}
    unsafe impl Send for Msghdr {}
    unsafe impl Send for Mmsghdr {}

    /// 与 Linux 64 位 `struct mmsghdr` 对应（msghdr + u32 msg_len + 尾部对齐）。
    #[repr(C)]
    #[derive(Debug)]
    struct Mmsghdr {
        msg_hdr: Msghdr,
        msg_len: u32,
    }

    #[repr(C)]
    struct Cmsghdr {
        cmsg_len: usize,
        cmsg_level: i32,
        cmsg_type: i32,
    }

    extern "C" {
        fn recvmmsg(
            fd: i32,
            msgvec: *mut Mmsghdr,
            vlen: u32,
            flags: i32,
            timeout: *mut c_void,
        ) -> i32;
    }

    // 布局是手写的 C ABI：编译期把它钉死（CI 在 Linux 上编译即校验），错一字节就编不过。
    const _: () = {
        assert!(core::mem::size_of::<Msghdr>() == 56);
        assert!(core::mem::align_of::<Msghdr>() == 8);
        assert!(core::mem::size_of::<Mmsghdr>() == 64);
        assert!(core::mem::align_of::<Mmsghdr>() == 8);
        assert!(core::mem::size_of::<Cmsghdr>() == CMSG_HDR_LEN);
    };

    /// 一批接收的暂存区（构造期一次分配；之后 refill/next 零分配）。
    pub(super) struct RecvBatch {
        /// 平铺的包缓冲（BATCH × slot_bytes）。
        slab: Vec<u8>,
        /// 每个报文的控制缓冲（u64 数组，保证 8 对齐）。
        control: Vec<u64>,
        iovecs: Vec<Iovec>,
        msgs: Vec<Mmsghdr>,
        lens: Vec<usize>,
        slot_bytes: usize,
        count: usize,
        head: usize,
        /// 最近一次 cmsg 里的 SO_RXQ_OVFL（本 socket 累计丢弃，u32 会回绕）。
        last_drops: Option<u32>,
        /// 本地按相邻 cmsg 增量累加的 socket 层丢包数（应与 last_drops 相等）。
        lost_socket: u64,
    }

    // SAFETY（T334）：同 Iovec/Msghdr/Mmsghdr——指针全部指向自己的堆缓冲，接收线程独占，
    // 跨线程移动不改变堆地址。手动实现 Debug（而不是 derive）：Vec<Iovec> 里的裸指针
    // 打出来没有诊断价值，只看件数与游标就够。
    unsafe impl Send for RecvBatch {}

    impl core::fmt::Debug for RecvBatch {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("RecvBatch")
                .field("slot_bytes", &self.slot_bytes)
                .field("count", &self.count)
                .field("head", &self.head)
                .field("last_drops", &self.last_drops)
                .field("lost_socket", &self.lost_socket)
                .finish_non_exhaustive()
        }
    }

    impl RecvBatch {
        /// 构造：`slot_bytes` 是单包最大字节数（= ReceiverConfig::packet_bytes）。
        pub(super) fn new(slot_bytes: usize) -> Self {
            let slot_bytes = slot_bytes.max(1);
            Self {
                slab: vec![0u8; slot_bytes * BATCH],
                control: vec![0u64; CONTROL_WORDS * BATCH],
                iovecs: (0..BATCH)
                    .map(|_| Iovec {
                        iov_base: std::ptr::null_mut(),
                        iov_len: 0,
                    })
                    .collect(),
                msgs: (0..BATCH)
                    .map(|_| Mmsghdr {
                        msg_hdr: Msghdr {
                            msg_name: std::ptr::null_mut(),
                            msg_namelen: 0,
                            msg_iov: std::ptr::null_mut(),
                            msg_iovlen: 0,
                            msg_control: std::ptr::null_mut(),
                            msg_controllen: 0,
                            msg_flags: 0,
                        },
                        msg_len: 0,
                    })
                    .collect(),
                lens: vec![0usize; BATCH],
                slot_bytes,
                count: 0,
                head: 0,
                last_drops: None,
                lost_socket: 0,
            }
        }

        /// 一次 `recvmmsg`：把当前可用的包（≤ [BATCH]）搬进 slab，返回收到的个数。
        ///
        /// `MSG_WAITFORONE` + socket 的 SO_RCVTIMEO：空闲时按读超时返回 EAGAIN
        /// （与单包 recv 的契约一致，收包线程靠它检查停止标志）；内核不支持时返回 ENOSYS。
        pub(super) fn refill(&mut self, fd: RawFd) -> io::Result<usize> {
            self.count = 0;
            self.head = 0;
            let slab = self.slab.as_mut_ptr();
            let control = self.control.as_mut_ptr();
            for index in 0..BATCH {
                // SAFETY: index < BATCH，slab 至少 BATCH × slot_bytes，control 至少 BATCH 组。
                let base = unsafe { slab.add(index * self.slot_bytes) };
                self.iovecs[index] = Iovec {
                    iov_base: base.cast(),
                    iov_len: self.slot_bytes,
                };
                // SAFETY: iovecs 长度固定为 BATCH，index < BATCH。
                let iovec = unsafe { self.iovecs.as_mut_ptr().add(index) };
                // SAFETY: control 至少 BATCH × CONTROL_WORDS 个 u64。
                let control =
                    unsafe { control.add(index * CONTROL_WORDS) }.cast::<std::ffi::c_void>();
                let header = &mut self.msgs[index].msg_hdr;
                header.msg_name = std::ptr::null_mut();
                header.msg_namelen = 0;
                header.msg_iov = iovec;
                header.msg_iovlen = 1;
                header.msg_control = control;
                header.msg_controllen = CONTROL_BYTES;
                header.msg_flags = 0;
                self.msgs[index].msg_len = 0;
            }
            // SAFETY: msgs 是 BATCH 个布局精确的 mmsghdr；timeout = NULL 表示用 socket 的
            // SO_RCVTIMEO；flags 只有 MSG_WAITFORONE。返回值 < 0 时 errno 由 last_os_error 读。
            let received = unsafe {
                recvmmsg(
                    fd,
                    self.msgs.as_mut_ptr(),
                    BATCH as u32,
                    MSG_WAITFORONE,
                    std::ptr::null_mut(),
                )
            };
            if received < 0 {
                return Err(io::Error::last_os_error());
            }
            let received = usize::try_from(received).unwrap_or(0).min(BATCH);
            for index in 0..received {
                let len = self.msgs[index].msg_len as usize;
                self.lens[index] = len.min(self.slot_bytes);
                // SAFETY: msg_control/msg_controllen 由内核填写，指向上面那块 u64 控制缓冲。
                if let Some(drops) = unsafe {
                    read_rxq_overflow(
                        self.msgs[index]
                            .msg_hdr
                            .msg_control
                            .cast_const()
                            .cast::<u8>(),
                        self.msgs[index].msg_hdr.msg_controllen,
                    )
                } {
                    // 本地累加：cmsg 给的是"收到这个包那一刻本 socket 的累计丢弃"，
                    // 相邻两个报文的差就是这期间丢掉的个数（u32 回绕用 wrapping_sub），
                    // 第一个样本的绝对值也要算进 lost_socket（从 socket 创建起就丢的）。
                    self.lost_socket = match self.last_drops {
                        Some(previous) => self
                            .lost_socket
                            .saturating_add(u64::from(drops.wrapping_sub(previous))),
                        None => u64::from(drops),
                    };
                    self.last_drops = Some(drops);
                }
            }
            self.count = received;
            Ok(received)
        }

        /// 取下一包到调用方缓冲；批内取空返回 None。
        pub(super) fn next_packet(&mut self, buf: &mut [u8]) -> Option<usize> {
            if self.head >= self.count {
                return None;
            }
            let index = self.head;
            self.head += 1;
            let len = self.lens[index].min(buf.len());
            // SAFETY: index < count ≤ BATCH，源区间 [index*slot_bytes, +len) 在 slab 内，
            // 与 buf（len 字节）不重叠（不同分配）。
            unsafe {
                core::ptr::copy_nonoverlapping(
                    self.slab.as_ptr().add(index * self.slot_bytes),
                    buf.as_mut_ptr(),
                    len,
                );
            }
            Some(len)
        }

        /// 最近的 SO_RXQ_OVFL 值（本 socket 累计丢弃，内核口径）。
        pub(super) fn last_drops(&self) -> Option<u32> {
            self.last_drops
        }

        /// 本地累加的 socket 层丢包数（应与 [Self::last_drops] 相等）。
        pub(super) fn lost_socket(&self) -> u64 {
            self.lost_socket
        }
    }

    /// 启用 `SO_RXQ_OVFL`：之后每个报文带一条 cmsg 给出本 socket 累计丢弃。
    pub(super) fn enable_rxq_overflow(fd: RawFd) -> bool {
        let enable: i32 = 1;
        // SAFETY: fd 由调用方保证存活；option_value 指向存活的 i32，长度 4 = sizeof(i32)。
        unsafe {
            super::sockopt::setsockopt(
                fd,
                super::sockopt::SOL_SOCKET,
                super::sockopt::SO_RXQ_OVFL,
                (&enable as *const i32).cast(),
                core::mem::size_of::<i32>() as u32,
            ) == 0
        }
    }

    /// 从控制缓冲里取 SO_RXQ_OVFL 的 u32（没有这条 cmsg 返回 None）。
    ///
    /// cmsg 遍历：`cmsg_len` 含头部，头部 16 B，按 8 字节对齐前进（CMSG_ALIGN）。
    /// 全部用 `read_unaligned`：控制缓冲虽然是 8 对齐分配的，但内核写的是 C 结构，
    /// 用 unaligned 读不依赖任何假设。
    unsafe fn read_rxq_overflow(control: *const u8, controllen: usize) -> Option<u32> {
        if control.is_null() {
            return None;
        }
        let mut offset = 0usize;
        while offset + CMSG_HDR_LEN <= controllen {
            // SAFETY: offset + CMSG_HDR_LEN <= controllen，读的是内核写好的头部。
            let header =
                unsafe { core::ptr::read_unaligned(control.add(offset).cast::<Cmsghdr>()) };
            if header.cmsg_len < CMSG_HDR_LEN || header.cmsg_len > controllen - offset {
                return None;
            }
            if header.cmsg_level == super::sockopt::SOL_SOCKET
                && header.cmsg_type == super::sockopt::SO_RXQ_OVFL
                && header.cmsg_len >= CMSG_HDR_LEN + core::mem::size_of::<u32>()
            {
                // SAFETY: cmsg_len 至少覆盖头部 + 4 B，offset + 16 在缓冲内。
                return Some(unsafe {
                    core::ptr::read_unaligned(control.add(offset + CMSG_HDR_LEN).cast::<u32>())
                });
            }
            let next = (header.cmsg_len + 7) & !7usize;
            if next < CMSG_HDR_LEN {
                return None;
            }
            offset += next;
        }
        None
    }

    /// 内核不支持 recvmmsg（ENOSYS）：调用方应回落到单包 recv。
    pub(super) fn is_unsupported(error: &io::Error) -> bool {
        error.raw_os_error() == Some(ENOSYS)
    }
}

// ===========================================================================
// 收包线程
// ===========================================================================

/// 收包线程累计统计（原子快照，不阻塞音频线程）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    /// 成功推进 SPSC 的 datagram 数（空 datagram 也计）。
    pub packets_received: u64,
    /// 累计字节数。
    pub bytes_received: u64,
    /// SPSC 满导致的丢包数（收包过快/块线程停顿）。
    pub queue_full_drops: u64,
    /// recv 的系统错误数（不含正常的 WouldBlock/TimedOut）。
    pub recv_errors: u64,
    /// SO_RCVBUF 的请求值（配置显式值 > `KHAEN_RCVBUF_BYTES` > 默认 8 MiB；None = 不设置）。
    pub rcvbuf_requested_bytes: Option<usize>,
    /// SO_RCVBUF 是否设置成功（best-effort；非 Linux 恒为 false）。
    pub rcvbuf_applied: bool,
    /// **实际生效**的 SO_RCVBUF 字节数（`getsockopt` 回读；None = 未设置/平台不支持/读不到）。
    ///
    /// 与 `rcvbuf_requested_bytes` 的差就是内核干的活：SO_RCVBUF 会翻倍记账，并可能被
    /// `net.core.rmem_max` 截断（这时回读值远小于请求值）。态状读方只看这个值。
    pub socket_rcvbuf_bytes: Option<usize>,
    /// 内核 socket 层累计丢弃（Linux `/proc/net/snmp` Udp `RcvbufErrors`，**命名空间级**）。
    ///
    /// 只有 [Runtime::status] 采样（读 /proc 是控制路径 IO，不在收包线程/RT 路径做）；
    /// [Aes67Receiver::stats] 直接读时恒为 None。None 时看 `socket_drops_reason`。
    pub socket_drops: Option<u64>,
    /// `socket_drops` 为 None 时的稳定原因码（有真值时恒为 None）。
    pub socket_drops_reason: Option<&'static str>,
    /// **本地累加**的 socket 层丢包数（`lost` 里属于 socket 的那部分；来自 SO_RXQ_OVFL 增量）。
    pub lost_socket: Option<u64>,
    /// 内核 `SO_RXQ_OVFL` cmsg 给出的**累计**丢弃数（"内核亲口说的"那一份）。
    ///
    /// 未回绕时 `lost_socket` 必须等于它；不等说明本地累加或 cmsg 读取漏了一拍。
    pub socket_rxq_ovfl: Option<u64>,
    /// `lost_socket` / `socket_rxq_ovfl` 为 None 时的稳定原因码（有真值时恒为 None）。
    pub lost_socket_reason: Option<&'static str>,
    /// 收包线程是否在跑（stop() 之后为 false）。
    pub running: bool,
}

/// `socket_drops` 读不到时的稳定原因码（状态里回显这些常量，不编数值）。
pub mod socket_drop_codes {
    /// 非 Linux 目标：没有 `/proc/net/snmp`。
    pub const NOT_LINUX: &str = "ERR_SOCKET_DROPS_LINUX_ONLY";
    /// Linux 存在但 `/proc/net/snmp` 读失败（受限容器/命名空间）。
    pub const PROC_UNAVAILABLE: &str = "ERR_SOCKET_DROPS_PROC_UNAVAILABLE";
    /// 读到了但 Udp 表里没有 `RcvbufErrors` 列（内核版本差异）。
    pub const FIELD_MISSING: &str = "ERR_SOCKET_DROPS_FIELD_MISSING";
    /// 本平台/本目标不支持 `SO_RXQ_OVFL`（非 Linux，或 32 位 Linux 的批量路径未编译）。
    pub const RXQ_OVFL_UNSUPPORTED: &str = "ERR_SOCKET_DROPS_RXQ_OVFL_UNSUPPORTED";
    /// `setsockopt(SO_RXQ_OVFL)` 失败（权限/内核差异）。
    pub const RXQ_OVFL_NOT_ENABLED: &str = "ERR_SOCKET_DROPS_RXQ_OVFL_NOT_ENABLED";
    /// 已启用但还没收到带 cmsg 的包（新 socket，尚无样本）。
    pub const RXQ_OVFL_NO_SAMPLE: &str = "ERR_SOCKET_DROPS_RXQ_OVFL_NO_SAMPLE";
}

/// 从 `/proc/net/snmp` 文本里取 Udp 的 `RcvbufErrors`（纯函数，便于离线测试）。
///
/// 为什么要**按列名**而不是列序：内核会随版本增删 Udp 列（`MemErrors`、`IgnoredMulti`…），
/// 按列序读会在别的内核上悄悄读成别的字段（例如 `InErrors`），把"网络错包"当成"缓冲溢出"。
/// 缺列时返回 None（调用方填原因码），绝不猜 0。
pub fn parse_udp_rcvbuf_errors(snmp: &str) -> Option<u64> {
    let mut index: Option<usize> = None;
    for line in snmp.lines() {
        let Some(rest) = line.strip_prefix("Udp:") else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        match index {
            // 第一行 Udp 是列名（后续那一行才是数值）。
            None => {
                index = Some(fields.iter().position(|name| *name == "RcvbufErrors")?);
            }
            Some(position) => return fields.get(position)?.parse::<u64>().ok(),
        }
    }
    None
}

/// 读内核 Udp `RcvbufErrors`（socket 层因接收缓冲满而丢弃的 datagram 数）。
///
/// 语义边界（如实说明，别当成本 socket 的精确值）：这是**命名空间级累计量**，
/// 统计该网络命名空间里所有 UDP socket 的 rcvbuf 溢出；本进程通常只有一路 AES67 收包
/// socket，所以它近似等于本 socket 的丢弃数，多 socket/多进程并存时只能当上界。
/// 与 `ReceiverStats::queue_full_drops`（应用侧 SPSC 满）是**两层不同的丢包**，不能相加。
#[cfg(target_os = "linux")]
pub fn read_udp_rcvbuf_errors() -> Result<u64, &'static str> {
    let text = std::fs::read_to_string("/proc/net/snmp")
        .map_err(|_| socket_drop_codes::PROC_UNAVAILABLE)?;
    parse_udp_rcvbuf_errors(&text).ok_or(socket_drop_codes::FIELD_MISSING)
}

/// 非 Linux：没有 `/proc/net/snmp`，如实返回原因码（不假装 0 丢包）。
#[cfg(not(target_os = "linux"))]
pub fn read_udp_rcvbuf_errors() -> Result<u64, &'static str> {
    Err(socket_drop_codes::NOT_LINUX)
}

/// SPSC 槽位：定长字节数组 + 长度 + **到达时刻**。
///
/// 定长是为了让 push/pop 只做值移动：收包线程 push 不分配，块线程 pop 不释放。
/// 槽位上限 MAX_PACKET_BYTES，由配置校验保证。
///
/// `arrival_ns` 在 `PacketSource::recv` 返回后立刻用 [MonotonicNsClock] 取（真正从 socket
/// 收到包的那一行之后），随槽位一起过无锁环，块线程原样交给 `feed_packet_at`。
/// **不得**用块计数/块时长合成：合成序列会让自适应控制器把假抖动当真抖动。
struct PacketSlot {
    len: u16,
    arrival_ns: u64,
    bytes: [u8; MAX_PACKET_BYTES],
}

impl PacketSlot {
    fn new() -> Self {
        Self {
            len: 0,
            arrival_ns: 0,
            bytes: [0u8; MAX_PACKET_BYTES],
        }
    }
}

/// 进程内单调时钟（纳秒）：收包线程与 RT 块线程共用的**同一个钟、同一单位**。
///
/// 为什么不用墙钟/PTP：这里要的是"两次收包之间过了多久"，墙钟会被 NTP 跳变污染；
/// 为什么不用块时长累计：块时长是媒体时间，会掩盖真实到达抖动（任务明确禁止合成）。
/// 底层是 [`std::time::Instant`]（Linux CLOCK_MONOTONIC / vDSO；Windows QPC）：进程内单调、
/// 跨线程可直接比较、不分配、不加锁。`now_ns` 只做一次 `elapsed()`，可放在块路径。
#[derive(Clone, Copy, Debug)]
pub struct MonotonicNsClock {
    origin: Instant,
}

impl MonotonicNsClock {
    /// 以当前时刻为原点（构造期一次；之后每次 `now_ns` 都是纯读）。
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    /// 自原点以来的纳秒数（单调；最小返回 1，0 保留给"没有到达时刻"的哨兵）。
    #[inline]
    pub fn now_ns(&self) -> u64 {
        // 0 在 feed_packet_at 里是"没有时刻"；进程刚启动的极短窗口里 elapsed 可能真是 0，
        // 这里抬成 1，保证收包线程打的时刻永远不会被当成"没时间戳"。
        u64::try_from(self.origin.elapsed().as_nanos())
            .unwrap_or(u64::MAX)
            .max(1)
    }
}

impl Default for MonotonicNsClock {
    fn default() -> Self {
        Self::new()
    }
}

/// 收包线程计数器。
#[derive(Debug, Default)]
struct ReceiverCounters {
    packets_received: AtomicU64,
    bytes_received: AtomicU64,
    queue_full_drops: AtomicU64,
    recv_errors: AtomicU64,
    /// 本地累加的 socket 层丢包（SO_RXQ_OVFL 增量）。
    lost_socket: AtomicU64,
    /// 内核累计的 socket 层丢弃（SO_RXQ_OVFL 原始值）。
    socket_rxq_ovfl: AtomicU64,
    /// 是否已经拿到过至少一个 SO_RXQ_OVFL 样本。
    socket_rxq_ovfl_seen: AtomicBool,
}

/// AES67 UDP 收包线程：socket → SPSC。
///
/// 生命周期：Aes67Receiver::spawn 启动线程，Aes67Receiver::stop 置停止标志并 join；
/// Drop 时会自动 stop（析构不 panic）。线程只把完整 datagram 拷进 SPSC 槽位，不解析 RTP、
/// 不分配内存、不碰 Aes67Input（单所有者留在调用方/RT 侧）。
pub struct Aes67Receiver {
    stop: Arc<AtomicBool>,
    counters: Arc<ReceiverCounters>,
    consumer: Consumer<PacketSlot>,
    handle: Option<JoinHandle<()>>,
    local_addr: Option<SocketAddr>,
    rcvbuf_applied: bool,
    /// SO_RCVBUF 请求值（来自 [ReceiverConfig::effective_rcvbuf_bytes]，状态里回显）。
    rcvbuf_requested: Option<usize>,
    /// 回读的实际 SO_RCVBUF（来自 `PacketSource::rcvbuf_bytes`）。
    rcvbuf_bytes: Option<usize>,
    /// spawn 时 `socket_drops` 不可用的原因码（None = 可用或只是还没有样本）。
    socket_drops_spawn_reason: Option<&'static str>,
}

impl Aes67Receiver {
    /// 启动收包线程，返回接收器（SPSC 消费端在它内部，用 next_packet 取包）。
    ///
    /// source 必须满足 PacketSource 的空闲时有限时间返回契约，否则 stop() 无法 join。
    /// 收包线程给每个 datagram 打一个到达时刻，默认用自己新建的 [MonotonicNsClock]
    /// （同一进程内所有 `Instant` 都可比较；Runtime 装配时会让所有路共用同一个钟，见
    /// `Aes67Receiver::spawn_with_clock`）。
    pub fn spawn<S: PacketSource + 'static>(
        source: S,
        config: &ReceiverConfig,
    ) -> Result<Self, RuntimeError> {
        Self::spawn_with_clock(source, config, MonotonicNsClock::new())
    }

    /// 同 [Self::spawn]，但收包线程用调用方给的单调钟（Runtime 内所有路共用同一个钟，
    /// 因此各路的到达时刻可以互相比较）。
    pub(crate) fn spawn_with_clock<S: PacketSource + 'static>(
        source: S,
        config: &ReceiverConfig,
        clock: MonotonicNsClock,
    ) -> Result<Self, RuntimeError> {
        Self::spawn_with_clock_and_watch(source, config, clock, None)
    }

    /// 同 [Self::spawn_with_clock]，但把每次成功收包的时刻也记到输入源看门狗
    /// （[InputSourceWatch]；`stream` 是该收包线程对应的总线流下标）。
    ///
    /// 看门狗记录发生在 `recv` 成功的同一位置（**与是否推进 SPSC 无关**）：判断「源还在
    /// 不在发」不能依赖消费侧有没有把包取走/凑满块。
    pub(crate) fn spawn_with_clock_and_watch<S: PacketSource + 'static>(
        source: S,
        config: &ReceiverConfig,
        clock: MonotonicNsClock,
        watch: Option<(Arc<InputSourceWatch>, usize)>,
    ) -> Result<Self, RuntimeError> {
        config.validate().map_err(RuntimeError::Config)?;
        let (producer, consumer) = ring::channel::<PacketSlot>(config.pending_packets);
        let local_addr = source.local_addr();
        let rcvbuf_applied = source.rcvbuf_applied();
        let rcvbuf_requested = config.effective_rcvbuf_bytes();
        let rcvbuf_bytes = source.rcvbuf_bytes();
        // spawn 时先探一次 socket_drops：拿到就说明这个 socket 能报 socket 层丢包；
        // NO_SAMPLE 只是"还没有 packet"，不能算不可用。
        let socket_drops_spawn_reason = match source.socket_drops() {
            Ok(_) => None,
            Err(socket_drop_codes::RXQ_OVFL_NO_SAMPLE) => None,
            Err(reason) => Some(reason),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(ReceiverCounters::default());
        let thread_stop = Arc::clone(&stop);
        let thread_counters = Arc::clone(&counters);
        let packet_bytes = config.packet_bytes;
        let handle = thread::Builder::new()
            .name(String::from("khaen-aes67-rx"))
            .spawn(move || {
                // 收包线程 RT 优先级（opt-in）：显式环境变量优先；否则比块线程（DSP）高一档。
                match rx_rt_priority().and_then(|priority| match priority {
                    Some(priority) => khaen_core::realtime::set_current_thread_realtime(priority)
                        .map(|()| Some(priority)),
                    None => Ok(None),
                }) {
                    Ok(Some(priority)) => eprintln!(
                        "khaen-aes67-rx: SCHED_FIFO priority {priority} requested (read thread outranks the block thread)"
                    ),
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("khaen-aes67-rx: realtime scheduling not applied: {error}")
                    }
                }
                receiver_loop(
                    source,
                    producer,
                    thread_stop,
                    thread_counters,
                    packet_bytes,
                    clock,
                    watch,
                )
            })
            .map_err(|err| {
                RuntimeError::Receiver(ReceiverError::new(
                    codes::RECEIVER_THREAD_SPAWN,
                    format!("spawn AES67 receiver thread failed: {err}"),
                ))
            })?;
        Ok(Self {
            stop,
            counters,
            consumer,
            handle: Some(handle),
            local_addr,
            rcvbuf_applied,
            rcvbuf_requested,
            rcvbuf_bytes,
            socket_drops_spawn_reason,
        })
    }

    /// 块线程（RT 安全）取一个包到调用方预分配缓冲，并带上它的**到达时刻**（ns）。
    ///
    /// 零分配、无锁、不阻塞：最多把槽位里的字节拷进 buf。buf 小于包长时截断
    /// （RTP 解析会按 malformed 计数，不会 panic）。到达时刻来自收包线程在 `recv`
    /// 返回后立刻取的单调钟，原样透传给 `feed_packet_at`，不做任何合成/插值。
    pub fn next_packet_at(&mut self, buf: &mut [u8]) -> Option<(usize, u64)> {
        let slot = self.consumer.pop()?;
        let len = usize::from(slot.len).min(buf.len());
        buf[..len].copy_from_slice(&slot.bytes[..len]);
        Some((len, slot.arrival_ns))
    }

    /// 同 [Self::next_packet_at]，但丢弃到达时刻（只关心"有包"的调用方，例如暂停/恢复时抽干环）。
    pub fn next_packet(&mut self, buf: &mut [u8]) -> Option<usize> {
        self.next_packet_at(buf).map(|(len, _)| len)
    }

    /// 统计快照。
    pub fn stats(&self) -> ReceiverStats {
        // SO_RXQ_OVFL 是否已经拿到过样本（收包线程第一次读到 cmsg 就置位）。
        let seen = self.counters.socket_rxq_ovfl_seen.load(Ordering::Relaxed);
        ReceiverStats {
            packets_received: self.counters.packets_received.load(Ordering::Relaxed),
            bytes_received: self.counters.bytes_received.load(Ordering::Relaxed),
            queue_full_drops: self.counters.queue_full_drops.load(Ordering::Relaxed),
            recv_errors: self.counters.recv_errors.load(Ordering::Relaxed),
            rcvbuf_requested_bytes: self.rcvbuf_requested,
            rcvbuf_applied: self.rcvbuf_applied,
            socket_rcvbuf_bytes: self.rcvbuf_bytes,
            // 内核丢弃计数是 /proc 级 IO：只有 Runtime::status（控制路径）采样，这里不读。
            socket_drops: None,
            socket_drops_reason: None,
            // socket 层丢弃（SO_RXQ_OVFL）是收包线程缓存的 cmsg 值：这里只是读原子量。
            lost_socket: seen.then(|| self.counters.lost_socket.load(Ordering::Relaxed)),
            socket_rxq_ovfl: seen.then(|| self.counters.socket_rxq_ovfl.load(Ordering::Relaxed)),
            lost_socket_reason: if seen {
                None
            } else {
                Some(
                    self.socket_drops_spawn_reason
                        .unwrap_or(socket_drop_codes::RXQ_OVFL_NO_SAMPLE),
                )
            },
            running: self.handle.is_some() && !self.stop.load(Ordering::Acquire),
        }
    }

    /// 收包线程是否在跑。
    pub fn is_running(&self) -> bool {
        self.stats().running
    }

    /// 本端地址（未知为 None）。
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// 停止收包线程并 join；幂等。返回停止后的统计快照。
    ///
    /// 最坏阻塞时间 ≈ 一次 recv 超时（ReceiverConfig::recv_timeout_ms）。
    pub fn stop(&mut self) -> Result<ReceiverStats, RuntimeError> {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.join().map_err(|_| {
                RuntimeError::Receiver(ReceiverError::new(
                    codes::RECEIVER_THREAD_PANIC,
                    "AES67 receiver thread panicked",
                ))
            })?;
        }
        Ok(self.stats())
    }
}

impl Drop for Aes67Receiver {
    fn drop(&mut self) {
        // 析构不 panic：join 失败只意味着线程已经 panic，这里没有可上报的通道。
        let _ = self.stop();
    }
}

// ===========================================================================
// 收包源工厂（热重配用）：重建收包线程需要有"如何再造一个同款 PacketSource"的能力
// ===========================================================================

/// 收包源工厂类型：给新的 `Aes67InputConfig` + `ReceiverConfig` 造一个新的包源。
///
/// 生产装配（[`Runtime::new`] / [`Runtime::new_deferred`]）用真实 UDP 绑定；测试注入
/// 的假包源没有"克隆自己"的能力，因此它们用 [`Runtime::with_source`] 构造（工厂为
/// `None`，热重配若需要重绑收包会如实拒绝，不假装重建）。
pub type SourceFactory = Box<
    dyn Fn(
            &Aes67InputConfig,
            &ReceiverConfig,
        ) -> Result<Box<dyn PacketSource + Send>, ReceiverError>
        + Send,
>;

/// 把 `Box<dyn PacketSource>` 适配成可交给 [`Aes67Receiver::spawn`] 的具体类型。
struct BoxedSource(Box<dyn PacketSource + Send>);

impl PacketSource for BoxedSource {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.recv(buf)
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.0.local_addr()
    }

    fn rcvbuf_applied(&self) -> bool {
        self.0.rcvbuf_applied()
    }

    fn rcvbuf_bytes(&self) -> Option<usize> {
        self.0.rcvbuf_bytes()
    }

    fn socket_drops(&self) -> Result<SocketDropCounters, &'static str> {
        self.0.socket_drops()
    }
}

/// 启动装配：采集模式用惰性包源占位（不占 UDP 端口），否则按每路 AES67 流绑定 UDP。
fn startup_sources(
    config: &RuntimeConfig,
) -> Result<Vec<Box<dyn PacketSource + Send>>, RuntimeError> {
    if config.capture.is_some() {
        return Ok(vec![Box::new(IdlePacketSource)]);
    }
    let mut sources: Vec<Box<dyn PacketSource + Send>> = Vec::new();
    for input in std::iter::once(&config.input).chain(config.additional_inputs.iter()) {
        sources.push(Box::new(UdpPacketSource::bind(input, &config.receiver)?));
    }
    Ok(sources)
}

/// 打开真实 ALSA 采集源并启动采集线程（仅 Linux；其它平台 fail-closed）。
#[cfg(target_os = "linux")]
fn open_capture(config: &CaptureConfig) -> Result<CaptureInput, RuntimeError> {
    let source = crate::capture::AlsaCapture::open(config).map_err(RuntimeError::Capture)?;
    CaptureInput::spawn_boxed(Box::new(source), config.clone()).map_err(RuntimeError::Capture)
}

/// 非 Linux：没有真实 ALSA 采集路径，如实 fail-closed（测试用 with_capture_source 注入）。
#[cfg(not(target_os = "linux"))]
fn open_capture(_config: &CaptureConfig) -> Result<CaptureInput, RuntimeError> {
    Err(RuntimeError::Capture(CaptureError::Open(String::from(
        "ALSA capture input is only supported on Linux; inject a capture source in tests",
    ))))
}

/// 生产收包源工厂：真实 UDP 绑定（bind + join 组播 + 读超时）。
fn udp_source_factory() -> SourceFactory {
    Box::new(|input: &Aes67InputConfig, receiver: &ReceiverConfig| {
        let source = UdpPacketSource::bind(input, receiver)?;
        Ok(Box::new(source) as Box<dyn PacketSource + Send>)
    })
}

/// 收包线程的 RT 优先级：显式 `KHAEN_RX_RT_PRIORITY` 优先，否则取块线程优先级 + 1。
///
/// 为什么必须是"高于块线程"：收包线程的唯一职责是尽快把 socket 排空进 SPSC；它一旦被块线程
/// 抢占，包就积在内核缓冲里，而 socket 缓冲再大也只是把丢包推迟（N150 实测 >>>）。
/// 块线程优先级来自 rt-host 的 `KHAEN_RT_PRIORITY`；读线程没设 `KHAEN_RX_RT_PRIORITY` 时
/// 自动取 `min(DSP+1, 99)`，避免部署时只设了一个变量就退化成同优先级。
/// 两个都没设 → 不设置（opt-in 行为不变；测试/Windows 上不碰调度策略）。
fn rx_rt_priority() -> Result<Option<i32>, String> {
    if let Ok(raw) = std::env::var("KHAEN_RX_RT_PRIORITY") {
        return khaen_core::realtime::parse_priority(Some(&raw));
    }
    let dsp = std::env::var("KHAEN_RT_PRIORITY").ok();
    match khaen_core::realtime::parse_priority(dsp.as_deref())? {
        Some(priority) => Ok(Some(
            priority
                .saturating_add(1)
                .min(khaen_core::realtime::MAX_PRIORITY),
        )),
        None => Ok(None),
    }
}

/// 收包内层一次排空的 burst 上限（包）。
///
/// 为什么需要"排空"：一次调度延迟/中断合并会让 socket 里一次排好几个包，若每轮外层循环
/// 只 recv 一次，剩下的包要等下一轮，等于给内核缓冲多留一个周期的溢出窗口；正确做法是
/// 一次 recv 成功就接着取，直到 WouldBlock/TimedOut（socket 空）。上限只为让停止标志与
/// 错误处理有机会运行：64 = SPSC 默认容量的 2 倍，够吃掉一次几十毫秒停顿的突发。
const RECV_DRAIN_BURST: usize = 64;

/// 收包线程主循环：**连续排空** socket（每次 recv 成功后再取，直到空）→ 打到达时刻 →
/// 拷进 SPSC 槽位 → 满则计数丢弃。
///
/// 时刻在这里取（`source.recv` 返回后的第一件事）：这是整条链上"真正收到包"的位置。
/// 取的是单调钟，不是"当前块序号 × 块时长"——后者会把网络抖动抹平成 0。
///
/// 排空语义（T322）：内层循环把**这次已经可用**的包一次吃光（上限 [RECV_DRAIN_BURST]），
/// 而不是一圈只取一个。外层循环保留停止标志检查与 5 s 诊断输出。
#[allow(clippy::too_many_arguments)]
fn receiver_loop<S: PacketSource>(
    mut source: S,
    producer: Producer<PacketSlot>,
    stop: Arc<AtomicBool>,
    counters: Arc<ReceiverCounters>,
    packet_bytes: usize,
    clock: MonotonicNsClock,
    watch: Option<(Arc<InputSourceWatch>, usize)>,
) {
    let recv_len = packet_bytes.min(MAX_PACKET_BYTES);
    // 诊断开关：KHAEN_RECV_TRACE=1 时每 5 s 打一次收包计数，用于定位「内核说收到、
    // 应用说少收」这类差额（默认关闭，零成本：只在循环里做整数自增）。
    let trace = std::env::var("KHAEN_RECV_TRACE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let mut trace_loops: u64 = 0;
    let mut trace_ok: u64 = 0;
    let mut trace_err: u64 = 0;
    let mut trace_push_fail: u64 = 0;
    let mut trace_drain_max: usize = 0;
    let mut trace_last = std::time::Instant::now();
    while !stop.load(Ordering::Acquire) {
        trace_loops = trace_loops.saturating_add(1);
        // 内层排空：recv 成功就继续取（不管 SPSC 是否推得进去，读出来就要么入队要么计数丢弃，
        // 不能把包留在内核缓冲里）。任何 WouldBlock/TimedOut/Interrupted 或错误都退出内层。
        let mut drained: usize = 0;
        loop {
            let mut slot = PacketSlot::new();
            match source.recv(&mut slot.bytes[..recv_len]) {
                Ok(len) => {
                    let len = len.min(recv_len);
                    slot.len = len as u16;
                    // 到达时刻：紧贴 recv 返回，早于任何拷贝/RTP 解析/入队。
                    slot.arrival_ns = clock.now_ns();
                    // 收包侧看门狗：**包一到就记**，与是否推进 SPSC 无关。一次 Relaxed
                    // 原子写（RT 安全）：判据是「源还在发」，不是「消费侧凑满块」。
                    if let Some((watch, stream)) = &watch {
                        watch.note_arrival(*stream, slot.arrival_ns);
                    }
                    trace_ok = trace_ok.saturating_add(1);
                    if producer.push(slot) {
                        // 先 push 再计数：块线程/测试看到计数时槽位已经可见。
                        counters.packets_received.fetch_add(1, Ordering::Relaxed);
                        counters
                            .bytes_received
                            .fetch_add(u64::try_from(len).unwrap_or(0), Ordering::Relaxed);
                    } else {
                        trace_push_fail = trace_push_fail.saturating_add(1);
                        counters.queue_full_drops.fetch_add(1, Ordering::Relaxed);
                    }
                    drained = drained.saturating_add(1);
                    if drained >= RECV_DRAIN_BURST || stop.load(Ordering::Acquire) {
                        break;
                    }
                }
                Err(err) => {
                    match err.kind() {
                        io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted => {}
                        _ => {
                            trace_err = trace_err.saturating_add(1);
                            counters.recv_errors.fetch_add(1, Ordering::Relaxed);
                            // 持续错误（网卡消失等）时不要忙等烧 CPU；停止标志在下一轮检查。
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                    // socket 已空（或出错）：结束本次排空，回到外层检查停止标志/打诊断。
                    break;
                }
            }
        }
        trace_drain_max = trace_drain_max.max(drained);
        // socket 层丢弃：每轮排空后读一次（源里缓存的是 cmsg 值，零系统调用）。
        // 这是 `lost` 里"内核帮我丢掉的那部分"，与序号缺口估算分开上报。
        if let Ok(drops) = source.socket_drops() {
            counters
                .lost_socket
                .store(drops.lost_socket, Ordering::Relaxed);
            counters
                .socket_rxq_ovfl
                .store(drops.socket_rxq_ovfl, Ordering::Relaxed);
            counters.socket_rxq_ovfl_seen.store(true, Ordering::Relaxed);
        }
        if trace && trace_last.elapsed() >= std::time::Duration::from_secs(5) {
            // drain_max = 本窗口内单次排空吃到的最大包数：>1 说明确实按可用包数排空了。
            eprintln!(
                "khaen-recv-trace: loops={} ok={} err={} push_fail={} drain_max={} recv_len={}",
                trace_loops, trace_ok, trace_err, trace_push_fail, trace_drain_max, recv_len
            );
            trace_loops = 0;
            trace_ok = 0;
            trace_err = 0;
            trace_push_fail = 0;
            trace_drain_max = 0;
            trace_last = std::time::Instant::now();
        }
    }
}

// ===========================================================================
// 运行时配置
// ===========================================================================

/// 未加载方案时的初始处理链策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnloadedPolicy {
    /// 直通（默认）：还没有方案时输出 = 输入，便于联调设备链路。
    #[default]
    Passthrough,
    /// 静音：还没有方案时输出整块静音（fail-closed 部署用）。
    Silence,
}

/// 生产设备监督器的装配参数。
///
/// 默认 enabled = false：没有配置速率控制命令时不去猜能控制什么设备（能力上报真实）。
/// 打开后 Runtime::new 装配 SysfsProbe + CommandRateControl + NullStream + MonotonicClock。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SupervisorOptions {
    /// 是否装配真实设备监督器（false 时用 NoDeviceDriver，状态恒为 Absent）。
    pub enabled: bool,
    /// 方案速率；0 = 取 engine.sample_rate（推荐，避免两处配置漂移）。
    pub plan_rate: u32,
    /// 状态机策略（重试/退避/稳定回读次数）。
    pub policy: SupervisorPolicy,
    /// sysfs 卡名匹配串（None = 用 DeviceConfig::device 名字面量）。
    pub card_match: Option<String>,
    /// 控制通道拉起命令（等价 v1 的 motu-net-up）；None = 只读检查 ALSA 控制节点。
    pub control_argv: Option<Vec<String>>,
    /// 读设备速率的命令 argv（必须打印一个整数）。
    pub rate_read_argv: Vec<String>,
    /// 写设备速率的命令 argv（{rate} 占位符；缺省时速率作为最后一个参数追加）。
    pub rate_assert_argv: Vec<String>,
}

/// 单进程运行时配置（构造期固定；运行期不改）。
///
/// block_frames 由三段配置共同表达：engine.block_frames 是唯一来源，
/// input.block_frames / device.block_frames 必须与它一致（RuntimeConfig::validate 检查），
/// 这样不存在块长三处各说各话的可能。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// 主 AES67 输入配置（组播地址/端口/通道映射/块长）。
    pub input: Aes67InputConfig,
    /// 额外 AES67 流（多流稀疏混入同一条输入总线；空 = 单流旧行为）。
    pub additional_inputs: Vec<Aes67InputConfig>,
    /// ALSA 采集输入（Some = 用本机 PCM 采集替代 AES67 收包；IO I4）。
    /// 与 `additional_inputs` 互斥；宽度/块长/速率必须与 engine 一致。
    pub capture: Option<CaptureConfig>,
    /// 块引擎配置（块长/速率/通道）。
    pub engine: EngineConfig,
    /// 输出设备配置（设备名/速率/块长/通道）。
    pub device: DeviceConfig,
    /// 安全策略（连续欠载/溢出阈值）。
    pub safety: SafetyPolicy,
    /// 收包配置（SPSC 容量/包长/读超时/接口）。
    pub receiver: ReceiverConfig,
    /// 设备监督器装配参数。
    pub supervisor: SupervisorOptions,
    /// 未加载方案时的初始处理链策略。
    pub unloaded_policy: UnloadedPolicy,
}

impl RuntimeConfig {
    /// 校验配置：三段块长/速率/通道必须一致，收包槽位必须装得下一帧 L24。
    pub fn validate(&self) -> Result<(), RuntimeError> {
        self.input.validate().map_err(RuntimeError::Input)?;
        self.engine.validate().map_err(RuntimeError::Engine)?;
        if self.additional_inputs.len() > crate::aes67_bus::MAX_BUS_STREAMS - 1 {
            return Err(RuntimeError::Config(
                "additional_inputs exceeds the input bus stream limit",
            ));
        }
        for stream in &self.additional_inputs {
            stream.validate().map_err(RuntimeError::Input)?;
            if stream.output_channels != self.input.output_channels
                || stream.block_frames != self.input.block_frames
                || stream.sample_rate != self.input.sample_rate
            {
                return Err(RuntimeError::Config(
                    "additional_inputs must match the primary input's output_channels/block_frames/sample_rate",
                ));
            }
        }
        if let Some(capture) = &self.capture {
            capture.validate().map_err(RuntimeError::Capture)?;
            if !self.additional_inputs.is_empty() {
                return Err(RuntimeError::Config(
                    "capture input and additional AES67 streams are mutually exclusive",
                ));
            }
            if capture.input_channels != self.engine.input_channels
                || capture.block_frames != self.engine.block_frames
                || capture.sample_rate != self.engine.sample_rate
            {
                return Err(RuntimeError::Config(
                    "capture input width/block/rate must match engine input_channels/block_frames/sample_rate",
                ));
            }
        }
        self.receiver.validate().map_err(RuntimeError::Config)?;
        if self.device.device.as_str().is_empty() {
            return Err(RuntimeError::Config("device name must not be empty"));
        }
        if self.input.block_frames != self.engine.block_frames
            || self.device.block_frames != self.engine.block_frames
        {
            return Err(RuntimeError::Config(
                "block_frames must match across input, engine and device config",
            ));
        }
        if self.input.sample_rate != self.engine.sample_rate
            || self.device.sample_rate != self.engine.sample_rate
        {
            return Err(RuntimeError::Config(
                "sample_rate must match across input, engine and device config",
            ));
        }
        if self.input.output_channels != self.engine.input_channels
            || self.device.input_channels != self.engine.input_channels
        {
            return Err(RuntimeError::Config(
                "input.output_channels, device.input_channels and engine.input_channels must match",
            ));
        }
        if self.device.output_channels != self.engine.output_channels {
            return Err(RuntimeError::Config(
                "device.output_channels must match engine.output_channels",
            ));
        }
        let one_frame_bytes = self
            .input
            .channels
            .checked_mul(L24_SAMPLE_BYTES)
            .and_then(|bytes| bytes.checked_add(RTP_HEADER_BYTES))
            .ok_or(RuntimeError::Config("input channels overflow packet size"))?;
        if self.receiver.packet_bytes < one_frame_bytes {
            return Err(RuntimeError::Config(
                "receiver.packet_bytes cannot hold one AES67 L24 frame",
            ));
        }
        if self.supervisor.enabled
            && (self.supervisor.rate_read_argv.is_empty()
                || self.supervisor.rate_assert_argv.is_empty())
        {
            return Err(RuntimeError::Config(
                "enabled device supervisor requires rate_read_argv and rate_assert_argv",
            ));
        }
        let plan_rate = self.effective_plan_rate();
        if plan_rate == 0 {
            return Err(RuntimeError::Config("plan rate must be positive"));
        }
        Ok(())
    }

    /// 生效方案速率：显式 supervisor.plan_rate，或回落到 engine.sample_rate。
    pub fn effective_plan_rate(&self) -> u32 {
        if self.supervisor.plan_rate == 0 {
            self.engine.sample_rate
        } else {
            self.supervisor.plan_rate
        }
    }
}

// ===========================================================================
// 设备监督器接线
// ===========================================================================

/// 设备生命周期驱动接口：把 DeviceSupervisor 的类型参数从 Runtime 里擦掉。
///
/// 生产装配用 DeviceSupervisor（SysfsProbe + CommandRateControl）；测试用假
/// probe/rate/stream 实现同一状态机后装箱注入。
pub trait DeviceDriver: Send {
    /// 推进一步状态机，并把设备故障上报给安全监督器。
    fn poll(&mut self, safety: &mut SafetySupervisor) -> SupervisorStatus;

    /// 当前快照（不推进状态机；可能克隆错误文本）。
    fn status(&self) -> SupervisorStatus;

    /// 显式请求重试（清除锁存/退避）。
    fn request_retry(&mut self) {}
}

impl<P, R, S, C> DeviceDriver for DeviceSupervisor<P, R, S, C>
where
    P: DeviceProbe + Send,
    R: RateControl + Send,
    S: StreamControl + Send,
    C: ClockSource + Send,
{
    fn poll(&mut self, safety: &mut SafetySupervisor) -> SupervisorStatus {
        DeviceSupervisor::poll(self, safety)
    }

    fn status(&self) -> SupervisorStatus {
        DeviceSupervisor::status(self)
    }

    fn request_retry(&mut self) {
        DeviceSupervisor::request_retry(self)
    }
}

/// 未接设备监督器时的驱动：状态恒为 Absent，poll 不改变安全状态。
///
/// 用于 supervisor.enabled = false 的装配（例如只跑块通路的联调/测试）。
/// 如实上报设备监督未接线，不假装 Streaming。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoDeviceDriver {
    plan_rate: u32,
}

impl NoDeviceDriver {
    /// 新建；plan_rate 只用于状态字段（应为生效方案速率）。
    pub fn new(plan_rate: u32) -> Self {
        Self { plan_rate }
    }
}

impl DeviceDriver for NoDeviceDriver {
    fn poll(&mut self, _safety: &mut SafetySupervisor) -> SupervisorStatus {
        self.status()
    }

    fn status(&self) -> SupervisorStatus {
        SupervisorStatus {
            state: LifecycleState::Absent,
            plan_rate: self.plan_rate,
            device_rate: None,
            rate_asserted: false,
            last_error: None,
            attempts: 0,
            since_ms: 0,
        }
    }
}

/// 未加载方案时的初始处理链（热重配/构造共用；返回 Send 的处理链）。
fn unloaded_processor(policy: UnloadedPolicy) -> Box<dyn Processor + Send> {
    match policy {
        UnloadedPolicy::Passthrough => Box::new(Passthrough),
        UnloadedPolicy::Silence => Box::new(Silent),
    }
}

/// 按配置装配生产设备监督器。
fn build_device_driver(config: &RuntimeConfig) -> Result<Box<dyn DeviceDriver>, RuntimeError> {
    let plan_rate = config.effective_plan_rate();
    if !config.supervisor.enabled {
        return Ok(Box::new(NoDeviceDriver::new(plan_rate)));
    }
    let mut probe = SysfsProbe::new(config.device.device.as_str());
    if let Some(card_match) = &config.supervisor.card_match {
        probe = probe.with_card_match(card_match.clone());
    }
    if let Some(control_argv) = &config.supervisor.control_argv {
        probe = probe.with_control_command(control_argv.clone());
    }
    let rate = CommandRateControl::new(
        config.supervisor.rate_read_argv.clone(),
        config.supervisor.rate_assert_argv.clone(),
    );
    let supervisor = DeviceSupervisor::with_components(
        plan_rate,
        config.supervisor.policy.clone(),
        probe,
        rate,
        NullStream,
        MonotonicClock::new(),
    );
    Ok(Box::new(supervisor))
}

// ===========================================================================
// 方案草稿
// ===========================================================================

/// prepare_plan 产出的方案草稿：已解码、已准入、已编译成可执行图。
///
/// 只存在于控制线程：commit_plan 把图移交给 SlotEngine（下一块边界生效），
/// 直接丢弃等价于 abort（不改变正在跑的音频）。
pub struct PlanDraft {
    version: u64,
    graph_id: String,
    latency_samples: u64,
    processor: Box<dyn Processor + Send>,
}

impl PlanDraft {
    /// 方案版本号（commit 生效后成为 actual_version）。
    pub fn version(&self) -> u64 {
        self.version
    }

    /// 方案 graph_id（ABI v3 的 sha256 十六进制串）。
    pub fn graph_id(&self) -> &str {
        &self.graph_id
    }

    /// 图估算的 matrix 段延迟（全采样率样本；与 PlanGraph::estimated_latency_samples 一致）。
    pub fn latency_samples(&self) -> u64 {
        self.latency_samples
    }

    /// 拆出草稿部件（版本号、graph_id、处理链）。
    ///
    /// 跨进程控制通道用：控制线程编译草稿，块线程把处理链交给自己的 SlotEngine
    /// （见 Runtime::stage_plan_draft）。普通单进程路径用 Runtime::commit_plan，
    /// 它会额外校验草稿版本，不需要拆件。
    pub fn into_parts(self) -> (u64, String, Box<dyn Processor + Send>) {
        (self.version, self.graph_id, self.processor)
    }
}

/// 在控制线程编译一份方案草稿（不持有 Runtime、不碰执行器）：准入 + 图编译。
///
/// 这是跨进程控制通道（rt-host）的 prepare 基元：调用方已读文件、校验 sha256 并用
/// Plan::decode 解码出方案，这里只做准入与图编译；版本号由控制面单调分配后传入。
/// 错误映射与 Runtime::prepare_plan 一致：准入拒绝是 RuntimeError::Admission，
/// 结构非法/与运行时格式不匹配是 RuntimeError::Compile。不改变任何正在跑的音频。
pub fn compile_plan_draft(
    plan: &Plan,
    engine_config: &EngineConfig,
    limits: &AdmissionLimits,
    version: u64,
) -> Result<PlanDraft, RuntimeError> {
    compile_plan_draft_with_workers(plan, engine_config, limits, version, 0, None)
}

/// 同 [`compile_plan_draft`]，但显式指定 content worker 数（0 = 原单线程；1 = opt-in helper）。
///
/// 只在控制线程调用；worker 线程在 `PlanGraph::compile` 里创建、随图 `Drop` join。
/// 默认生产路径仍走 `compile_plan_draft`（0），本入口供 rt-host 的 opt-in 开关/测试使用。
pub fn compile_plan_draft_with_workers(
    plan: &Plan,
    engine_config: &EngineConfig,
    limits: &AdmissionLimits,
    version: u64,
    content_workers: usize,
    content_worker_cpu: Option<u32>,
) -> Result<PlanDraft, RuntimeError> {
    let graph = match PlanGraph::compile_with_kernel_and_workers(
        plan,
        engine_config,
        limits,
        KernelChoice::Auto,
        content_workers,
        content_worker_cpu,
    ) {
        Ok(graph) => graph,
        Err(CompileError::AdmissionRejected(admission)) => {
            return Err(RuntimeError::Admission(admission));
        }
        Err(err) => return Err(RuntimeError::Compile(err)),
    };
    Ok(PlanDraft {
        version,
        graph_id: plan.graph_id_hex(),
        latency_samples: graph.estimated_latency_samples(),
        processor: Box::new(graph),
    })
}

impl fmt::Debug for PlanDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlanDraft")
            .field("version", &self.version)
            .field("graph_id", &self.graph_id)
            .field("latency_samples", &self.latency_samples)
            .finish_non_exhaustive()
    }
}

// ===========================================================================
// 状态快照
// ===========================================================================

/// 运行时链路的**配置型**延迟组成（除 `sample_rate_hz` 外单位均为帧）。
///
/// 全部取自运行时已构造的配置/对象：AES67 输入配置（抖动环目标、ASRC 目标水位）、
/// ASRC 构造参数（重采样器输出群延迟）、引擎块长、输出设备**请求**的缓冲参数。
/// **不是测量值**，也不含当前方案图/滤波器/自适应控制引入的动态延迟。
/// rt-host 在 status JSON 顶层 `latency` 对象中原样暴露，供 daemon 计算
/// `runtime_stage_delays_ms`；字段为 `None` 表示该项不适用或无法取得（原因见 `reasons`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LatencyComposition {
    /// 媒体采样率（Hz；`engine.sample_rate`，validate 已要求输入/引擎/设备三段一致）。
    pub sample_rate_hz: u32,
    /// 参与 `input_jitter_target_frames` 取最大值的 AES67 输入流数（采集模式为 0）。
    pub input_streams_considered: usize,
    /// AES67 输入抖动环目标预填（帧）：各输入流 `Aes67InputConfig::jitter_target_frames`
    /// 的最大值；采集模式或无输入流时为 `None`。
    pub input_jitter_target_frames: Option<usize>,
    /// 启用 ASRC 的输入流的目标水位（帧）最大值：`Aes67Input::asrc_target_fill_frames`；
    /// 没有任何流有效启用 ASRC 时为 `None`。
    pub asrc_target_fill_frames: Option<usize>,
    /// 启用 ASRC 的输入流的输出群延迟（帧）最大值：`Aes67Input::asrc_output_delay_frames`
    /// （来自重采样器构造参数，非实测）；没有任何流有效启用 ASRC 时为 `None`。
    pub asrc_output_delay_frames: Option<usize>,
    /// 运行时块长（帧；`engine.block_frames`）。
    pub block_frames: Option<usize>,
    /// 输出设备**请求**的缓冲帧数：`requested_buffer_periods() * device.block_frames`。
    /// 这是配置请求值，不是 ALSA hw_params 回读的实际缓冲（后端只保证实际 `>=` 请求，
    /// 不通过当前接口暴露实际值）；输出后端未启动（无生效 `DeviceConfig`）时为 `None`。
    pub device_buffer_frames: Option<usize>,
    /// 字段说明：`Some` 字段的来源/口径补充，或 `None` 字段缺值的原因（固定顺序）。
    pub reasons: Vec<(&'static str, String)>,
}

/// 运行时状态快照（给 daemon status 用；只在非实时路径构造）。
///
/// state 是安全监督器状态（Idle/Running/Muted/Faulted）；device 是设备监督器完整快照；
/// device_rate / plan_rate / rate_asserted 是 device 里同名字段的镜像（方便上层直接读）。
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeStatus {
    /// 安全监督器状态（是否需要静音以它为准）。
    pub state: RuntimeState,
    /// 当前**锁存中**的安全故障（原因/作用域/恢复策略/块号/说明）；没有锁存故障时为 None。
    ///
    /// 只暴露活动故障：清除后不能让上层把旧记录当成“现在仍然 faulted”。历史原因可看
    /// `last_error`/日志；这里不重复提供已恢复的旧故障。
    pub fault: Option<FaultRecord>,
    /// 已处理的块数（含欠载/安全静音块）。
    pub blocks: u64,
    /// 主流 AES67 输入统计快照（含 jitter 水位/SSRC；多流时等价于 input_streams[0]）。
    pub input: Aes67InputStats,
    /// 每路 AES67 输入统计快照（第一项主流；单流时长度 1；顺序与 RuntimeConfig 流表一致）。
    pub input_streams: Vec<Aes67InputStats>,
    /// 每路输入源的**收包侧**状态（与 `input_streams` 同序；采集模式为空）。
    ///
    /// D-049：`source_absent` 只是状态，不是故障——`state` 仍可为 running、
    /// `fault_latched` 不受影响、输出是补零（不是 hard_mute）。判据在收包线程，
    /// 因此"缓冲/重锚/预热让消费侧没凑满"不会被误报成源缺席。
    pub input_sources: Vec<InputSourceStatus>,
    /// 输入模式：`"aes67"` 或 `"alsa_capture"`。
    pub input_mode: &'static str,
    /// ALSA 采集统计快照（采集模式为 Some；AES67 模式为 None）。
    pub capture: Option<CaptureStats>,
    /// ALSA 输出统计快照。
    pub output: AlsaStats,
    /// 收包线程统计快照。
    pub receiver: ReceiverStats,
    /// 设备监督器完整快照。
    pub device: SupervisorStatus,
    /// 设备最近回读速率（镜像 device.device_rate）。
    pub device_rate: Option<u32>,
    /// 方案速率（镜像 device.plan_rate）。
    pub plan_rate: u32,
    /// 速率是否已断言并回读一致（镜像 device.rate_asserted）。
    pub rate_asserted: bool,
    /// 输出后端写失败（xrun 之外的终态故障）累计次数。
    pub output_errors: u64,
    /// 输出后端是否已打开（构造期打开，正常为 true）。
    pub output_started: bool,
    /// 当前生效图快照（未加载方案时各字段为 None）。
    pub graph: GraphInfo,
    /// 是否有已 stage、尚未在块边界生效的图切换。
    pub switch_pending: bool,
    /// 节目输出是否被软件静音（块边界后的值；校准旁路期间为 false）。
    pub muted: bool,
    /// 输出级完整状态：用户静音/校准旁路/硬静音计数/淡入进度。
    pub output_stage: OutputStageStatus,
    /// AES67/采集输入是否被暂停（校准期间自动停输入；暂停时块路径写静音且不计欠载）。
    pub input_paused: bool,
    /// 最近一次错误码：优先数据面（块路径）错误，否则设备监督器最近失败码；没有则 None。
    ///
    /// 数据面错误码见 codes；设备错误码见 SupervisorErrorCode::as_str
    /// （如 device_absent）。成功块不清数据面错误（最近一次错误语义）。
    pub last_error: Option<&'static str>,
    /// 故障是否仍锁存（`state == faulted`）。
    ///
    /// 与 `fault` 的区别：`fault` 只在**当前**处于 Faulted 时有值（现役故障），
    /// `fault_latched` 明确回答"输出是否仍被安全静音锁着"。输入域故障在连续正常块后
    /// 会自动解除（见 SafetyPolicy::auto_clear_clean_blocks），此时两者同时变 false，
    /// 但历史故障记录仍可由 status 的 fault 字段之外的渠道查看。
    pub fault_latched: bool,
    /// 自动恢复还差多少个正常块（0 = 不适用：未锁存，或该故障不可自动恢复）。
    pub fault_auto_clear_blocks_left: u32,
    /// 运行时链路的配置型延迟组成（非实测；供 rt-host `latency` 对象与 daemon 延迟预算）。
    pub latency: LatencyComposition,
}

// ===========================================================================
// 运行时
// ===========================================================================

/// 块路径只记录 Copy 的待上报故障；控制路径再补充作用域/恢复策略并转给安全监督器。
///
/// 不在块路径分配 String；`block` 让控制路径能补出“第几块发生”的可读记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingFault {
    reason: FaultReason,
    block: u64,
}

/// 单进程运行时：AES67 收包线程 → SPSC → Aes67Input → SlotEngine → AlsaOutputBackend。
///
/// # 线程
///
/// - 收包线程由 Aes67Receiver 持有，Runtime 析构时自动 stop + join；
/// - run_block 由块线程（设备周期）调用；
/// - poll_device / status / 方案加载由控制线程调用（非 RT 安全）。
///
/// 泛型 P 是平台无关的 PCM 设备（Linux 用 AlsaPcm，测试用假设备），因此本模块在
/// Windows 上也能编译并用假设备跑完整测试。
pub struct Runtime<P: PcmOutput> {
    config: RuntimeConfig,
    input: Aes67InputBus,
    engine: SlotEngine,
    backend: AlsaOutputBackend<P>,
    safety: SafetySupervisor,
    driver: Box<dyn DeviceDriver>,
    receiver: Aes67Receiver,
    /// 额外流的收包线程（与 `config.additional_inputs` 同序；空 = 单流）。
    additional_receivers: Vec<Aes67Receiver>,
    /// ALSA 采集输入（Some = 采集模式；AES67 收包路径不参与输入）。
    capture: Option<CaptureInput>,
    /// 输入块（block_frames × output_channels），构造期分配。
    block: Vec<f32>,
    /// 输出块（block_frames × channels），构造期分配；含安全静音后的最终写设备内容。
    out_block: Vec<f32>,
    /// 单包缓冲（receiver.packet_bytes），构造期分配；块线程复用它接收 SPSC 包。
    packet_buf: Vec<u8>,
    /// 进程内单调钟：所有收包线程与块线程共用（到达时刻与自适应轮询时刻同一基准）。
    clock: MonotonicNsClock,
    blocks: u64,
    output_errors: u64,
    consecutive_underruns: u32,
    consecutive_overruns: u32,
    /// 收包侧输入源看门狗（收包线程 Relaxed 写、控制面读；块路径不读）。
    ///
    /// 判据在收包侧：消费侧"这一块没凑满"可能只是缓冲预填/重锚/预热，不能当源故障
    /// （D-048）。它只服务状态上报（`Runtime::input_source_status`），不参与锁存/静音。
    source_watch: Arc<InputSourceWatch>,
    /// 待上报给安全监督器的故障（RT 路径只写这个 Copy 记录，不构造 String）。
    pending_fault: Option<PendingFault>,
    /// 最近一次故障原因（留到控制路径清除，供"已恢复的欠载"判定；只写 Copy 枚举）。
    last_fault_reason: Option<FaultReason>,
    /// 设备丢失标记：块路径的 backend 写失败把它置位，控制路径恢复设备后显式清除
    /// （避免把欠载/处理器等其它锁存故障一起清掉）。
    device_fault: bool,
    last_error: Option<&'static str>,
    /// 进行中的校准播放（T70f-c；None = 播放模式）。
    calibration: Option<ActiveCalibration>,
    /// 收包源工厂（热重配/输入暂停恢复重建收包线程用；测试注入的假包源为 None）。
    source_factory: Option<SourceFactory>,
    /// 输入暂停标记：true 时块路径不抽包、不填输入、不计欠载，输出硬静音。
    input_paused: bool,
    /// 输出级：DSP 之后的软件静音/校准旁路/安全硬静音唯一真值源。
    output_stage: OutputStage,
}

impl<P: PcmOutput> fmt::Debug for Runtime<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runtime")
            .field("config", &self.config)
            .field("blocks", &self.blocks)
            .field("output_errors", &self.output_errors)
            .field("pending_fault", &self.pending_fault)
            .field("device_started", &self.backend.is_started())
            .field("device_fault", &self.device_fault)
            .field("last_error", &self.last_error)
            .field("receiver", &self.receiver.stats())
            .field("capture", &self.capture.as_ref().map(CaptureInput::stats))
            .field("graph", &self.engine.graph_info())
            .finish_non_exhaustive()
    }
}

impl<P: PcmOutput> Runtime<P> {
    /// 构造并启动运行时：校验配置 → 打开输出设备 → 绑定组播并启动收包线程。
    ///
    /// 构造期完成全部堆分配与设备 IO；之后的 run_block 不再分配。
    /// 失败时已启动的资源由 Drop 释放（收包线程若已启动会被 join）。
    pub fn new(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        config.validate()?;
        let sources = startup_sources(&config)?;
        let driver = build_device_driver(&config)?;
        Self::build_validated(
            config,
            sources,
            driver,
            true,
            Some(udp_source_factory()),
            None,
        )
    }

    /// 构造运行时但**不打开输出设备**：设备缺失/掉线由控制路径 [`Runtime::open_device`] 重试。
    ///
    /// 与 [`Runtime::new`] 的唯一区别是构造期不做 `backend.start`：收包线程、引擎与缓冲照常
    /// 就位，[`Runtime::run_block`] 在设备打开前 fail-closed 返回 NotStarted（不推进输入/图状态、
    /// 不写设备）。用于"声卡不在位也要保持进程运行"的宿主（rt-host）。
    pub fn new_deferred(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        config.validate()?;
        let sources = startup_sources(&config)?;
        let driver = build_device_driver(&config)?;
        Self::build_validated(
            config,
            sources,
            driver,
            false,
            Some(udp_source_factory()),
            None,
        )
    }

    /// 用注入的多个包源构造运行时（测试/嵌入式接线用）：第一个是主流，其余与
    /// `config.additional_inputs` 同序；数量必须等于 1 + additional_inputs.len()。
    pub fn with_sources(
        config: RuntimeConfig,
        sources: Vec<Box<dyn PacketSource + Send>>,
    ) -> Result<Self, RuntimeError> {
        config.validate()?;
        if config.capture.is_some() {
            return Err(RuntimeError::Config(
                "with_sources cannot be used with capture input; use Runtime::with_capture_source",
            ));
        }
        let expected = 1 + config.additional_inputs.len();
        if sources.len() != expected {
            return Err(RuntimeError::Config(
                "with_sources needs one packet source per input stream (primary + additional_inputs)",
            ));
        }
        let driver = build_device_driver(&config)?;
        Self::build_validated(config, sources, driver, true, None, None)
    }

    /// 用注入的 PacketSource（假包源/其它 socket 实现）构造运行时。
    pub fn with_source<S: PacketSource + 'static>(
        config: RuntimeConfig,
        source: S,
    ) -> Result<Self, RuntimeError> {
        Self::build_validated_one(config, Box::new(source), true, None)
    }

    /// 注入假包源 + 收包源工厂（热重配测试用）：工厂负责按新 input/收包配置再造一个
    /// 假包源；`source` 是启动时的那一个。
    pub fn with_source_factory<S, F>(
        config: RuntimeConfig,
        source: S,
        factory: F,
    ) -> Result<Self, RuntimeError>
    where
        S: PacketSource + 'static,
        F: Fn(
                &Aes67InputConfig,
                &ReceiverConfig,
            ) -> Result<Box<dyn PacketSource + Send>, ReceiverError>
            + Send
            + 'static,
    {
        Self::build_validated_one(config, Box::new(source), true, Some(Box::new(factory)))
    }

    /// [`with_source_factory`] 的"设备延迟打开"版本（热重配 + 设备缺失测试用）。
    pub fn with_source_deferred_factory<S, F>(
        config: RuntimeConfig,
        source: S,
        factory: F,
    ) -> Result<Self, RuntimeError>
    where
        S: PacketSource + 'static,
        F: Fn(
                &Aes67InputConfig,
                &ReceiverConfig,
            ) -> Result<Box<dyn PacketSource + Send>, ReceiverError>
            + Send
            + 'static,
    {
        Self::build_validated_one(config, Box::new(source), false, Some(Box::new(factory)))
    }

    /// [`Runtime::with_source`] 的"设备延迟打开"版本：构造期不碰设备（设备缺失模拟/重开测试用）。
    pub fn with_source_deferred<S: PacketSource + 'static>(
        config: RuntimeConfig,
        source: S,
    ) -> Result<Self, RuntimeError> {
        Self::build_validated_one(config, Box::new(source), false, None)
    }

    /// 用注入的包源 + 设备驱动构造运行时（测试/daemon 注入用）。
    pub fn with_source_and_driver<S: PacketSource + 'static>(
        config: RuntimeConfig,
        source: S,
        driver: Box<dyn DeviceDriver>,
    ) -> Result<Self, RuntimeError> {
        let mut runtime = Self::build_validated_one(config, Box::new(source), true, None)?;
        runtime.driver = driver;
        Ok(runtime)
    }

    /// 用注入的采集源构造运行时（测试/嵌入式接线用；`config.capture` 必须为 Some）。
    ///
    /// 生产装配走 [`Runtime::new`]/[`Runtime::new_deferred`]：Linux 上打开真实 ALSA capture；
    /// 测试在本机注入假采集源，验证块路径/统计/停止语义。
    pub fn with_capture_source(
        config: RuntimeConfig,
        source: Box<dyn PcmCapture>,
    ) -> Result<Self, RuntimeError> {
        if config.capture.is_none() {
            return Err(RuntimeError::Config(
                "with_capture_source requires config.capture",
            ));
        }
        config.validate()?;
        let driver = build_device_driver(&config)?;
        Self::build_validated(
            config,
            vec![Box::new(IdlePacketSource)],
            driver,
            true,
            None,
            Some(source),
        )
    }

    /// 单包源注入的统一入口：`additional_inputs` 必须为空（注入构造函数只能给主流一个源）。
    fn build_validated_one(
        config: RuntimeConfig,
        source: Box<dyn PacketSource + Send>,
        open_device: bool,
        source_factory: Option<SourceFactory>,
    ) -> Result<Self, RuntimeError> {
        config.validate()?;
        if !config.additional_inputs.is_empty() {
            return Err(RuntimeError::Config(
                "injected-source constructors cannot supply additional AES67 streams; use Runtime::new or Runtime::with_sources",
            ));
        }
        if config.capture.is_some() {
            return Err(RuntimeError::Config(
                "injected AES67 sources cannot be combined with capture input; use Runtime::with_capture_source",
            ));
        }
        let driver = build_device_driver(&config)?;
        Self::build_validated(
            config,
            vec![source],
            driver,
            open_device,
            source_factory,
            None,
        )
    }

    fn build_validated(
        config: RuntimeConfig,
        mut sources: Vec<Box<dyn PacketSource + Send>>,
        driver: Box<dyn DeviceDriver>,
        open_device: bool,
        source_factory: Option<SourceFactory>,
        injected_capture: Option<Box<dyn PcmCapture>>,
    ) -> Result<Self, RuntimeError> {
        let expected = 1 + config.additional_inputs.len();
        if sources.len() != expected {
            return Err(RuntimeError::Config(
                "one packet source is required per input stream (primary + additional_inputs)",
            ));
        }
        let streams: Vec<Aes67InputConfig> = std::iter::once(config.input.clone())
            .chain(config.additional_inputs.iter().cloned())
            .collect();
        let input = Aes67InputBus::new(streams).map_err(RuntimeError::Bus)?;
        let initial = unloaded_processor(config.unloaded_policy);
        let engine =
            SlotEngine::new(config.engine.clone(), initial).map_err(RuntimeError::Engine)?;
        let mut backend: AlsaOutputBackend<P> = AlsaOutputBackend::new();
        if open_device {
            backend
                .start(&config.device)
                .map_err(RuntimeError::Backend)?;
        }
        let safety = SafetySupervisor::new(config.safety.clone());
        // 一个 Runtime 一个钟：主流/额外流的收包线程与块线程都从这里取时刻，
        // 因此到达时刻与 poll_adaptive_at 的 now_ns 同基准、可互相比较。
        let clock = MonotonicNsClock::new();
        // 收包侧看门狗：每路一个原子量，构造期分配一次；收包线程只做 Relaxed 写。
        let stream_count = sources.len();
        let source_watch = Arc::new(InputSourceWatch::new(stream_count, clock.now_ns()));
        let receiver = Aes67Receiver::spawn_with_clock_and_watch(
            BoxedSource(sources.remove(0)),
            &config.receiver,
            clock,
            Some((Arc::clone(&source_watch), 0)),
        )?;
        let mut additional_receivers = Vec::with_capacity(sources.len());
        for (index, source) in sources.into_iter().enumerate() {
            additional_receivers.push(Aes67Receiver::spawn_with_clock_and_watch(
                BoxedSource(source),
                &config.receiver,
                clock,
                Some((Arc::clone(&source_watch), index + 1)),
            )?);
        }
        let capture = match (&config.capture, injected_capture) {
            (Some(capture_config), Some(source)) => Some(
                CaptureInput::spawn_boxed(source, capture_config.clone())
                    .map_err(RuntimeError::Capture)?,
            ),
            (Some(capture_config), None) => Some(open_capture(capture_config)?),
            (None, Some(_)) => {
                return Err(RuntimeError::Config(
                    "injected capture source requires config.capture",
                ));
            }
            (None, None) => None,
        };
        let block = vec![0.0f32; input.samples_per_block()];
        let out_block = vec![0.0f32; engine.output_samples_per_block()];
        // Runtime 保持既有“块边界立即切换”的逐位合同：不引入淡入淡出；
        // OutputStage 仍保留可配置淡入能力，供将来显式启用。
        let output_stage =
            OutputStage::new(config.engine.sample_rate, config.engine.output_channels, 0);
        let packet_buf = vec![0u8; config.receiver.packet_bytes];
        Ok(Self {
            config,
            input,
            engine,
            backend,
            safety,
            driver,
            receiver,
            additional_receivers,
            capture,
            block,
            out_block,
            packet_buf,
            clock,
            blocks: 0,
            output_errors: 0,
            consecutive_underruns: 0,
            consecutive_overruns: 0,
            source_watch,
            pending_fault: None,
            last_fault_reason: None,
            device_fault: false,
            last_error: None,
            calibration: None,
            source_factory,
            input_paused: false,
            output_stage,
        })
    }

    /// 配置视图。
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// 主流输入视图（诊断/测试用；RT 线程之外不要并发访问）。
    pub fn input(&self) -> &Aes67Input {
        self.input
            .stream_input(0)
            .expect("runtime input bus always has a primary stream")
    }

    /// 多流输入总线视图（诊断/测试用；RT 线程之外不要并发访问）。
    pub fn input_bus(&self) -> &Aes67InputBus {
        &self.input
    }

    /// 多流输入总线累计统计（控制面快照；会分配每路统计）。
    pub fn input_bus_stats(&self) -> Aes67InputBusStats {
        self.input.stats()
    }

    /// 每路输入的到达形态 / 环低水位 / 星期快照（T341；控制面用，会分配一个 Vec）。
    ///
    /// 顺序与 [Self::input_bus_stats] 的 `streams` 一致（0 = 主流）；没开到达时刻的路全 0。
    pub fn rx_gap_stats(&self) -> Vec<crate::aes67_input::RxGapStats> {
        (0..self.input.stream_count())
            .map(|index| {
                self.input
                    .stream_input(index)
                    .map(Aes67Input::rx_gap_stats)
                    .unwrap_or_default()
            })
            .collect()
    }

    /// 输入路（0 = 主流，1.. = additional_inputs）的自适应非 RT 快照。
    ///
    /// **不分配、不加锁、不阻塞块线程**；越界返回 `None`。状态出口/rt-host 用这个
    /// 拿探针累计窗口、最近 ≤16 次调整（before/after/reason/at_ns）与
    /// `underruns_after_decrease`。
    pub fn input_adaptive_snapshot(&self, stream: usize) -> Option<AdaptiveSnapshot> {
        self.input.adaptive_snapshot(stream)
    }

    /// 输入路的自适应快照单元（可 clone 给状态线程：RT 只写原子量，读侧不加锁）。
    ///
    /// 典型用法：块线程启动时 `let cell = runtime.input_adaptive_snapshot_cell(0)?;`
    /// 交给统计/状态线程，之后它只读 `cell.snapshot()`，完全不碰 `&mut Runtime`。
    pub fn input_adaptive_snapshot_cell(&self, stream: usize) -> Option<Arc<AdaptiveSnapshotCell>> {
        self.input.adaptive_snapshot_cell(stream).cloned()
    }

    /// 块引擎视图。
    pub fn engine(&self) -> &SlotEngine {
        &self.engine
    }

    /// 当前生效图快照。
    pub fn graph_info(&self) -> GraphInfo {
        self.engine.graph_info()
    }

    /// 输出后端视图（测试里读假设备捕获的字节）。
    pub fn backend(&self) -> &AlsaOutputBackend<P> {
        &self.backend
    }

    /// 收包器视图。
    pub fn receiver(&self) -> &Aes67Receiver {
        &self.receiver
    }

    /// 安全监督器视图。
    pub fn safety(&self) -> &SafetySupervisor {
        &self.safety
    }

    /// 当前配置下 250 ms 折算成的块数（**只用于统计/证据口径**，不再决定锁存）。
    ///
    /// 2026-12-13（D-048/D-049）起输入缺失不锁存：块路径每块只补零 + 计饥饿，故障判据
    /// 在收包侧（[STREAM_ABSENT_MS]）。保留这个换算是为了让状态/证据继续能用
    /// "250 ms 折多少块"的旧口径和现场历史数字对齐，不参与任何决策。
    pub fn input_hole_tolerance_blocks(&self) -> u32 {
        SafetyPolicy::input_hole_tolerance_blocks(
            self.config.engine.sample_rate,
            self.config.engine.block_frames,
        )
    }

    /// 收包侧输入源状态（控制面；每路一项，顺序与流表一致；采集模式返回空）。
    ///
    /// **不是故障**（D-049）：`source_absent` 只回答"这一路最近还有没有包到达"，
    /// 不改 `state`、不设 `fault_latched`、不触发静音。判据在**收包线程**：缓冲预填/
    /// 重锚/预热造成的"这一块没凑满"不算源缺席（那属于水位问题，归自适应控制器）。
    ///
    /// 会分配一个 Vec（每路一项），只在控制路径调用；不在 RT 路径。
    pub fn input_source_status(&self) -> Vec<InputSourceStatus> {
        if self.capture.is_some() {
            // 采集模式的"源"是本地 ALSA 采集，没有 UDP 收包线程可看：如实返回空，
            // 不拿 AES67 判据冒充（status 里 input_mode 已经说明是 alsa_capture）。
            return Vec::new();
        }
        let now_ns = self.clock.now_ns();
        (0..self.input.stream_count())
            .map(|stream| {
                if self.input_paused {
                    // 控制面主动停输入（校准）：不是源缺席，只是我们没在收。
                    return InputSourceStatus {
                        stream,
                        source_absent: false,
                        absent_ms: None,
                        reason: Some(source_absence::INPUT_PAUSED),
                    };
                }
                let running = self
                    .receiver_stats(stream)
                    .is_some_and(|stats| stats.running);
                self.source_watch.status(stream, now_ns, running)
            })
            .collect()
    }

    /// 已处理块数。
    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    /// 停止所有收包线程并 join；幂等。返回主流的收包统计。
    pub fn stop_receiver(&mut self) -> Result<ReceiverStats, RuntimeError> {
        let stats = self.receiver.stop();
        for receiver in &mut self.additional_receivers {
            let _ = receiver.stop();
        }
        stats
    }

    /// 某一路收包线程的统计快照（0 = 主流，1.. = additional_inputs；越界为 None）。
    pub fn receiver_stats(&self, stream: usize) -> Option<ReceiverStats> {
        if stream == 0 {
            Some(self.receiver.stats())
        } else {
            self.additional_receivers
                .get(stream - 1)
                .map(Aes67Receiver::stats)
        }
    }

    /// 主流收包线程是否在跑。
    pub fn receiver_running(&self) -> bool {
        self.receiver.is_running()
    }

    /// 所有流的收包线程是否都在跑（单流时等价于 [`Runtime::receiver_running`]）。
    pub fn receivers_running(&self) -> bool {
        self.receiver.is_running()
            && self
                .additional_receivers
                .iter()
                .all(Aes67Receiver::is_running)
    }

    /// 输入是否处于暂停状态（校准自动停输入）。
    pub fn input_paused(&self) -> bool {
        self.input_paused
    }

    /// 控制路径：暂停输入（停止/join 所有 AES67 收包线程并清空抖动缓冲；采集模式清采集队列）。
    ///
    /// 暂停后 `run_block` 写静音、**不**累计输入欠载、**不**触发安全故障；这是校准期间
    /// “不依赖外部发送端停止/iptables 也能安全测量”的入口。恢复走 [`Runtime::resume_input`]。
    ///
    /// AES67 模式需要构造时提供收包源工厂（生产 `new/new_deferred` 都有；注入假源通常没有，
    /// 此时暂停可以成功，恢复会如实返回配置错误，不假装重建）。
    pub fn pause_input(&mut self) -> Result<(), RuntimeError> {
        if self.input_paused {
            return Ok(());
        }
        // 先构造新输入总线（配置已校验，失败概率只可能是内部错误），再停线程，避免停完才发现分配失败。
        let fresh_input = if self.capture.is_some() {
            None
        } else {
            Some(Aes67InputBus::new(self.input_configs()).map_err(RuntimeError::Bus)?)
        };
        let mut first_error = None;
        if let Some(capture) = self.capture.as_mut() {
            capture.flush();
        } else {
            if let Err(err) = self.receiver.stop() {
                first_error = Some(err);
            }
            for receiver in &mut self.additional_receivers {
                if let Err(err) = receiver.stop() {
                    first_error.get_or_insert(err);
                }
            }
            while self.receiver.next_packet(&mut self.packet_buf).is_some() {}
            for receiver in &mut self.additional_receivers {
                while receiver.next_packet(&mut self.packet_buf).is_some() {}
            }
            if let Some(fresh) = fresh_input {
                self.input = fresh;
            }
        }
        self.input_paused = true;
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        // 暂停期间 status 用 source 原因 input_paused 说明"我们在按设计不听"，
        // resume 时才把看门狗清零（新输入会话）。
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 控制路径：恢复输入（AES67 模式按当前配置重新绑定组播并发包线程；采集模式清队列）。
    ///
    /// 新抖动缓冲从零预填（Warmup 静音块），恢复后不会把暂停期间旧包/断流混进节目。
    /// 失败时保持暂停状态并返回错误（fail-closed）；已构造的临时接收器由 Drop 停止。
    pub fn resume_input(&mut self) -> Result<(), RuntimeError> {
        if !self.input_paused {
            return Ok(());
        }
        if let Some(capture) = self.capture.as_mut() {
            capture.flush();
            self.input_paused = false;
            self.consecutive_underruns = 0;
            self.consecutive_overruns = 0;
            return Ok(());
        }
        let Some(factory) = self.source_factory.as_ref() else {
            return Err(RuntimeError::Config(
                "input source factory unavailable; cannot resume AES67 input",
            ));
        };
        let streams = self.input_configs();
        let mut sources = Vec::with_capacity(streams.len());
        for input in &streams {
            sources.push(factory(input, &self.config.receiver)?);
        }
        let fresh_input = Aes67InputBus::new(streams).map_err(RuntimeError::Bus)?;
        // 新的输入会话：旧会话的到达时刻不属于它（暂停期间收包线程已停）。
        self.source_watch.reset(self.clock.now_ns());
        let primary = Aes67Receiver::spawn_with_clock_and_watch(
            BoxedSource(sources.remove(0)),
            &self.config.receiver,
            self.clock,
            Some((Arc::clone(&self.source_watch), 0)),
        )?;
        let mut additional = Vec::with_capacity(sources.len());
        for (index, source) in sources.into_iter().enumerate() {
            additional.push(Aes67Receiver::spawn_with_clock_and_watch(
                BoxedSource(source),
                &self.config.receiver,
                self.clock,
                Some((Arc::clone(&self.source_watch), index + 1)),
            )?);
        }
        self.receiver = primary;
        self.additional_receivers = additional;
        self.input = fresh_input;
        self.input_paused = false;
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        Ok(())
    }

    /// 当前配置对应的输入流表（主流 + additional_inputs；控制路径分配）。
    fn input_configs(&self) -> Vec<Aes67InputConfig> {
        std::iter::once(self.config.input.clone())
            .chain(self.config.additional_inputs.iter().cloned())
            .collect()
    }

    /// 输出设备是否已打开（PCM 句柄在手；设备掉线/尚未打开时为 false）。
    pub fn device_started(&self) -> bool {
        self.backend.is_started()
    }

    /// 控制路径：打开输出设备（设备缺失/打不开时返回后端错误，运行时保持可用、不退出）。
    ///
    /// 打开成功后**重建输入抖动缓冲**：先抽干收包环里断线期间积压的旧包，再换一个全新的
    /// [`Aes67Input`]（预填从零重新开始，Warmup 静音块之后才恢复出声）；当前方案图与版本
    /// 保持不动（不需要重新 apply_plan，version/graph_id 语义不变）。块缓冲/收包线程不重建：
    /// 它们与设备生命周期无关。
    ///
    /// 不是 RT 安全（设备 IO/堆分配），只允许控制线程调用。
    pub fn open_device(&mut self) -> Result<(), RuntimeError> {
        if self.backend.is_started() {
            return Ok(());
        }
        // 先分配新的抖动缓冲再碰设备：配置已校验，分配失败只会是内部错误；失败时不改变旧状态。
        let streams: Vec<Aes67InputConfig> = std::iter::once(self.config.input.clone())
            .chain(self.config.additional_inputs.iter().cloned())
            .collect();
        let fresh_input = Aes67InputBus::new(streams).map_err(RuntimeError::Bus)?;
        self.backend
            .start(&self.config.device)
            .map_err(RuntimeError::Backend)?;
        // 设备打开后才丢弃断线期间的旧包：它们不属于恢复后的新抖动缓冲。
        while self.receiver.next_packet(&mut self.packet_buf).is_some() {
            // 收包统计仍在 receiver 侧累计；这里只把旧载荷从 SPSC 里抽走。
        }
        for receiver in &mut self.additional_receivers {
            while receiver.next_packet(&mut self.packet_buf).is_some() {}
        }
        if let Some(capture) = self.capture.as_mut() {
            capture.flush();
        }
        self.input = fresh_input;
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        // 收包线程没停过：看门狗保持连续（设备重开不改变"源还在不在发"）。
        Ok(())
    }

    /// 控制路径：关闭输出设备并释放句柄（幂等；设备已掉线时调用也不会 panic）。
    pub fn close_device(&mut self) -> Result<(), RuntimeError> {
        self.backend.stop().map_err(RuntimeError::Backend)
    }

    /// 控制路径：显式上报"输出设备不在位"故障（启动时设备缺失/重开失败用）。
    ///
    /// 与块路径写失败等价：`last_error=BACKEND`、`device_fault=true`、安全监督器立即 faulted
    /// （fail-closed：输出静音、状态 `safe=true`）。恢复后由 [`Runtime::clear_device_loss_fault`]
    /// 显式清除；其它锁存故障不受影响。
    pub fn report_device_loss(&mut self, message: impl Into<String>) {
        self.last_error = Some(codes::BACKEND);
        self.device_fault = true;
        self.last_fault_reason = Some(FaultReason::Internal);
        if self
            .pending_fault
            .is_some_and(|pending| pending.reason == FaultReason::Internal)
        {
            self.pending_fault = None;
        }
        self.safety.note_fault(
            FaultReason::Internal,
            FaultScope::Device,
            Recoverability::ControlPlane,
            RecoveryAction::RetryDevice,
            message,
            self.blocks,
        );
    }

    /// 控制路径：设备恢复后清除"设备丢失"造成的安全故障。
    ///
    /// 只清块路径因 backend 写失败记录的 Internal 故障（`device_fault`）；处理器/欠载/换图等
    /// 其它故障仍保持锁存（fail-closed 语义不变）。恢复必须显式调用（与 `clear_fault` 一致）。
    /// 返回是否真的清掉了安全故障。
    pub fn clear_device_loss_fault(&mut self) -> bool {
        if !self.device_fault {
            return false;
        }
        self.device_fault = false;
        if self
            .pending_fault
            .is_some_and(|pending| pending.reason == FaultReason::Internal)
        {
            self.pending_fault = None;
        }
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        // 只清"设备丢失"这一类锁存：安全故障若是别的来源（欠载/处理器等），保持 fail-closed。
        if self.last_fault_reason != Some(FaultReason::Internal) {
            return false;
        }
        self.last_fault_reason = None;
        if self.safety.state() == RuntimeState::Faulted {
            return self.safety.clear_fault().is_ok();
        }
        true
    }

    /// 块循环一步：取包 → 取一块输入 → 图处理 → 安全静音 → 写输出设备，返回最终输出块。
    ///
    /// 设备未打开（缺失/掉线）时直接返回 [`BackendError::NotStarted`]：不抽包、不推进输入/图
    /// 状态、不写设备，进程保持运行等控制路径重开（fail-closed）。
    ///
    /// 顺序与实时约束：
    /// 1. 从 SPSC 抽干待处理 RTP 包并 feed_packet（零分配/无锁；每个块最多处理 SPSC 容量个包，
    ///    因此解码工作量有界）；
    /// 2. fill_block 取一块输入；没凑满时块内先放实际可用媒体、其余补零（T343：媒体游标只
    ///    前进实际可用帧，不烧还没到达的媒体）；预热时整块静音；
    /// 3. SlotEngine::run_block（块边界换图/静音语义都在引擎内）；
    /// 4. 安全监督器要求静音、或有待上报故障时，把输出块整块清零（图状态继续前进，
    ///    恢复时不带旧数据）；输入缺失**不**参与硬静音——缺口在第 2 步已经补成数字 0；
    /// 5. playout 写设备。
    ///
    /// 输入缺失语义（D-048/D-049，2026-12-13 产品口径，详见模块文档与 safety 模块文档）：
    /// - 本块没凑满：只补零 + 计饥饿（`input.underruns`、`last_error=UNDERRUN`），
    ///   **不** note_fault、**不**锁存、**不** hard_mute，`state` 保持 running；
    /// - 冷启动还没有任何包：同理只输出静音，收到包就出声，没有「快速 fail-closed」；
    /// - 源是否真的缺席由收包侧看门狗上报（[`Runtime::input_source_status`]），那是状态不是故障。
    ///
    /// 正常路径零分配、零锁、无日志、不 panic；错误经返回值上报并计数。
    pub fn run_block(&mut self) -> Result<&[f32], RuntimeError> {
        if !self.backend.is_started() {
            // 设备不在位：fail-closed 直接返回，不抽包、不推进输入/图状态、不写设备。
            // 控制路径用 open_device 重开成功后再恢复块循环（进程本身不退出）。
            return Err(RuntimeError::Backend(BackendError::NotStarted));
        }
        // 1) 输入：暂停期间不抽包、不填抖动环、不计欠载；校准控制路径会显式 pause/resume。
        //    非暂停时：采集模式从采集块队列拉一块；AES67 模式先抽干收包 SPSC 再填抖动环。
        //    两条路径的 fill 都是声明的实时安全操作（零分配/无锁/无 IO）。
        let input_paused = self.input_paused;
        let input_filled = if input_paused {
            self.block.fill(0.0);
            false
        } else if let Some(capture) = self.capture.as_mut() {
            let outcome = capture.fill_block(&mut self.block);
            outcome.status == CaptureFillStatus::Filled
        } else {
            // 到达时刻（收包线程在 recv 返回后取的单调钟）随包一起出队，原样交给
            // feed_packet_at：探针因此真的采样，自适应控制器才有窗口可用。
            while let Some((len, arrival_ns)) = self.receiver.next_packet_at(&mut self.packet_buf) {
                if let Ok(FeedOutcome::Overflow { .. }) =
                    self.input
                        .feed_packet_at(0, &self.packet_buf[..len], arrival_ns)
                {
                    self.consecutive_overruns = self.consecutive_overruns.saturating_add(1);
                    if self.consecutive_overruns >= self.config.safety.max_consecutive_overruns {
                        self.note_fault(FaultReason::Overrun);
                    }
                }
            }
            for index in 0..self.additional_receivers.len() {
                while let Some((len, arrival_ns)) =
                    self.additional_receivers[index].next_packet_at(&mut self.packet_buf)
                {
                    if let Ok(FeedOutcome::Overflow { .. }) =
                        self.input
                            .feed_packet_at(index + 1, &self.packet_buf[..len], arrival_ns)
                    {
                        self.consecutive_overruns = self.consecutive_overruns.saturating_add(1);
                        if self.consecutive_overruns >= self.config.safety.max_consecutive_overruns
                        {
                            self.note_fault(FaultReason::Overrun);
                        }
                    }
                }
            }
            // 1b) 自适应延迟：每块推进一次。**默认全关**——没有一路启用时连时钟都不读；
            //     启用时时钟与收包到达时刻同一个钟（MonotonicNsClock，ns），控制器用真实时间
            //     做预热/冷却，调整记录的 at_ns 与探针样本可直接对时。
            //
            // T319：输入事件探针同理——**只在开启时**读一次时钟；关闭时这里只多一次
            // bool 读，与引入探针之前逐块等价（不读 Instant、不分配、不写事件）。
            let adaptive_on = self.input.adaptive_enabled();
            let probe_on = self.input.probe_enabled();
            let now_ns = if adaptive_on || probe_on {
                self.clock.now_ns()
            } else {
                0
            };
            if adaptive_on {
                let rate = self.config.engine.sample_rate.max(1) as u64;
                let block_ns = (self.config.engine.block_frames as u64) * 1_000_000_000 / rate;
                let _adjusted = self.input.poll_adaptive_at(block_ns, now_ns);
            }
            // 2) 取一块输入；至少一路有数据即视为已填（断流流按 0 贡献，不 gate 其它流）。
            match self.input.fill_block_at(&mut self.block, now_ns) {
                Ok(outcome) => outcome.filled_streams > 0,
                Err(_) => {
                    self.last_error = Some(codes::CONFIG);
                    self.note_fault(FaultReason::Underrun);
                    return Err(RuntimeError::Input(InputError::config(
                        "input bus fill_block rejected its own preallocated block",
                    )));
                }
            }
        };
        if input_paused {
            // 暂停是控制面主动状态：不累计输入欠载，不触发安全故障。
        } else if input_filled {
            self.consecutive_underruns = 0;
            self.consecutive_overruns = 0;
        } else {
            // 消费侧这一块没凑满数据 ≠ 输入源出故障：缓冲预填/重锚/预热本来就会短暂让
            // `filled_streams == 0`，那是水位问题（自适应控制器加水深），不是源消失
            // （D-048/D-049，2026-12-13 用户口径：补零就行）。
            //
            // 这里只做三件事：计数（饥饿可见性）、补零（fill_block 已把缺口写成 0）、
            // 标"最近一次错误"（既有读方兼容）。**不 note_fault、不锁存、不硬静音**：
            // 源是否真的缺席由收包侧看门狗（`input_source_status`）另行上报。
            self.consecutive_underruns = self.consecutive_underruns.saturating_add(1);
            if self.last_error.is_none_or(|code| code == codes::UNDERRUN) {
                self.last_error = Some(codes::UNDERRUN);
            }
        }

        // 3) 块引擎（块边界换图/静音都在里面）。
        let processed = match self.engine.run_block(&self.block) {
            Ok(processed) => processed,
            Err(err) => {
                self.last_error = Some(codes::ENGINE);
                self.note_fault(FaultReason::ProcessorFault);
                return Err(RuntimeError::Engine(err));
            }
        };
        self.out_block.copy_from_slice(processed);

        // 4) 输出级：安全故障立即硬清零；用户静音/校准旁路/淡入都在这里统一处理。
        //    图已处理过本块（状态保持前进），不会因为静音回退 DSP 状态。
        //
        //    输入没数据**不**参与硬静音：缺口在 fill_block 里已经补成数字 0，图继续前进，
        //    输出就是"补零后的节目"（D-048/D-049）。硬静音只留给真正的安全风险。
        let hard_mute =
            input_paused || self.safety.fault_requires_mute() || self.pending_fault.is_some();
        self.output_stage.apply(&mut self.out_block, hard_mute);

        // 5) 写输出后端。
        self.blocks = self.blocks.saturating_add(1);
        if let Err(err) = self.backend.playout(&self.out_block) {
            self.output_errors = self.output_errors.saturating_add(1);
            self.last_error = Some(codes::BACKEND);
            // 设备丢失标记：控制路径恢复设备后只清这一类故障（clear_device_loss_fault）。
            self.device_fault = true;
            self.note_fault(FaultReason::Internal);
            return Err(RuntimeError::Backend(err));
        }
        // 输入没数据不再是"脏块"：块照常处理（缺口补零），已处理块计数与自动恢复进度
        // 照常推进。`auto_clear` 只服务于历史上锁存的旧路径与其它 Automatic 故障，
        // 输入路径已经不再产生锁存，不存在"输入没回来就假恢复"的窗口。
        self.safety.note_block_ok();
        Ok(&self.out_block)
    }

    /// 控制路径：把数据面故障交给安全监督器，并推进设备生命周期状态机一步。
    ///
    /// 不是 RT 安全（DeviceSupervisor::poll 会做系统调用/外部命令，安全监督器构造
    /// 故障文本会分配）；由控制线程按固定节拍调用，每次最多推进一步。
    pub fn poll_device(&mut self) -> SupervisorStatus {
        if let Some(pending) = self.pending_fault.take() {
            let (scope, recoverability, action) = pending.reason.default_policy();
            self.safety.note_fault(
                pending.reason,
                scope,
                recoverability,
                action,
                fault_message(pending.reason),
                pending.block,
            );
        }
        self.driver.poll(&mut self.safety)
    }

    /// 块线程可用的廉价钱版本：只把块路径的待报故障升级到安全监督器，**不做设备探测**。
    ///
    /// 2026-12-01 N150 实测：`poll_device` 里的 `driver.poll` 单次 ≈29.6 ms（跑外部探测命令），
    /// 而输出缓冲只有 512 帧（10.7 ms）——放进块线程就必然周期性 overrun + 重锚。
    /// 设备丢失/重开由 `run_block` 的错误路径和 absent 分支处理，它们仍调用完整的 `poll_device`。
    /// 返回是否有待报故障被升级。
    pub fn drain_pending_fault(&mut self) -> bool {
        let Some(pending) = self.pending_fault.take() else {
            return false;
        };
        let (scope, recoverability, action) = pending.reason.default_policy();
        self.safety.note_fault(
            pending.reason,
            scope,
            recoverability,
            action,
            fault_message(pending.reason),
            pending.block,
        );
        true
    }

    /// 请求设备监督器立即重试（清除锁存/退避）。
    pub fn request_device_retry(&mut self) {
        self.driver.request_retry();
    }

    /// 是否有待上报给安全监督器的故障（RT 路径只置位，控制路径 poll）。
    pub fn has_pending_fault(&self) -> bool {
        self.pending_fault.is_some()
    }

    /// 控制路径：清掉「输入欠载已恢复」的**历史**安全故障。
    ///
    /// 只处理 `FaultReason::Underrun` 且当前已无连续欠载的情况。2026-12-13（D-048/D-049）起
    /// 块路径不再因输入缺失产生这种锁存（输入缺失只补零、不故障），因此本方法只是历史锁存
    /// 与外部/旧路径的兼容入口；处理器/后端/换图故障仍不会自动清除，要求人工确认（fail-closed）。
    /// 返回是否真的从 Faulted 恢复。
    pub fn clear_recovered_underrun_fault(&mut self) -> bool {
        if self.safety.state() != RuntimeState::Faulted {
            return false;
        }
        if self.last_fault_reason != Some(FaultReason::Underrun) || self.consecutive_underruns != 0
        {
            return false;
        }
        if self.safety.clear_fault().is_ok() {
            self.last_fault_reason = None;
            true
        } else {
            false
        }
    }

    /// 控制路径：为进入校准模式清除“仅输入域”的安全故障。
    ///
    /// 只允许输入 underrun/overrun 这类可校准绕过的锁存故障；先暂停输入（不再产生欠载），
    /// 再清安全锁存。输出/处理器/方案/设备故障一律拒绝，仍保持 fail-closed。
    ///
    /// 失败时保持原状态；调用方（cal_enter）不应继续进入校准模式。
    pub fn clear_input_fault_for_calibration(&mut self) -> Result<(), RuntimeError> {
        // 历史上块线程会因输入空洞置 pending 的 Underrun；现在输入缺失不再故障，但
        // 其它输入域待报故障（例如连续溢出）仍可能只在 pending_fault 里，必须一并能清，
        // 否则 CalEnter 之后下一次 poll 会把它重新升级成锁存故障。
        if let Some(pending) = self.pending_fault {
            let (scope, _, _) = pending.reason.default_policy();
            if scope != FaultScope::Input {
                return Err(RuntimeError::Config(
                    "cannot enter calibration with a pending non-input fault",
                ));
            }
        }
        if self.safety.state() == RuntimeState::Faulted {
            let fault = self.safety.status().last_fault.ok_or(RuntimeError::Config(
                "safety is faulted without a fault record",
            ))?;
            if !fault.calibration_bypassable() {
                return Err(RuntimeError::Config(
                    "cannot enter calibration with a non-input/non-bypassable safety fault",
                ));
            }
        }
        if !self.backend.is_started() {
            return Err(RuntimeError::Config(
                "cannot enter calibration while the output device is not started",
            ));
        }
        // 先停输入，避免清锁存后到 cal_enter 之间又累计欠载。
        self.pause_input()?;
        self.pending_fault = None;
        if self.safety.state() == RuntimeState::Faulted {
            self.safety
                .clear_fault()
                .map_err(|_| RuntimeError::Config("clear input fault: safety was not faulted"))?;
        }
        self.last_fault_reason = None;
        Ok(())
    }

    /// 用户静音请求：块边界生效（回执里的 applied_block 是生效块号）。
    ///
    /// 与安全静音相互独立：用户解除静音不会清除安全故障，锁存期间 run_block 仍然整块清零
    /// （fail-closed）。这里同时把请求写进安全监督器的 user_mute，状态与引擎保持一致。
    pub fn request_mute(&mut self, mute: bool) -> MuteReceipt {
        let receipt = self.output_stage.request_program_mute(mute);
        self.safety.set_user_mute(mute);
        receipt
    }

    /// 软件总音量请求：块边界生效（D-030：范围 −60…0 dB，−60 及以下 = 静音）。
    ///
    /// 在输出级里生效：保护/DSP 之后、静音之前，与每通道增益相乘；0 dB 不碰样本（bit-exact）。
    /// 控制面负责拒绝越界请求；这里再钳一次作为最后防线，任何路径都不会产生 >0 dB 增益。
    pub fn request_master_volume(&mut self, db: f32) -> MasterVolumeReceipt {
        self.output_stage.request_master_volume(db)
    }

    /// 当前已生效的软件总音量（dB）。
    pub fn master_volume_db(&self) -> f32 {
        self.output_stage.master_volume_db()
    }

    /// 用户静音请求（与安全静音独立的用户意图；热重配前后原样恢复用）。
    pub fn user_mute_requested(&self) -> bool {
        self.output_stage.program_mute_requested()
    }

    /// 输出级当前实际静音状态（块边界后的值；校准旁路时即使请求了静音也为 false）。
    pub fn muted(&self) -> bool {
        self.output_stage.muffled()
    }

    /// 输出级视图（测试/控制面诊断）。
    pub fn output_stage(&self) -> &OutputStage {
        &self.output_stage
    }

    /// 控制路径：设置/清除校准旁路。
    ///
    /// 旁路为 true 时 program mute 不再清零输出（扫频可闻），但安全故障仍优先；
    /// cal_enter/cal_leave 负责与输入暂停、原静音状态一起成对使用。
    pub fn set_calibration_bypass(&mut self, on: bool) {
        self.output_stage.set_calibration_bypass(on);
    }

    /// 当前校准旁路是否开启。
    pub fn calibration_bypass(&self) -> bool {
        self.output_stage.calibration_bypass()
    }

    /// 收包统计快照，并补上内核 socket 层丢弃（控制路径专享）。
    ///
    /// 为什么在这里读：`/proc/net/snmp` 是 IO + 分配，既不能放进收包线程（会拖慢排空），
    /// 也不能放进 RT 块路径。状态快照本来就在控制线程上，是唯一合适的采样点。
    fn receiver_status(&self) -> ReceiverStats {
        let mut stats = self.receiver.stats();
        match read_udp_rcvbuf_errors() {
            Ok(drops) => {
                stats.socket_drops = Some(drops);
                stats.socket_drops_reason = None;
            }
            Err(reason) => {
                stats.socket_drops = None;
                stats.socket_drops_reason = Some(reason);
            }
        }
        stats
    }

    /// 状态快照（非实时路径；会克隆设备监督器的错误文本）。
    pub fn status(&self) -> RuntimeStatus {
        let device = self.driver.status();
        let safety = self.safety.status();
        let device_error = device.last_error.as_ref().map(|err| err.code.as_str());
        RuntimeStatus {
            state: self.safety.state(),
            fault: if self.safety.state() == RuntimeState::Faulted {
                self.safety.status().last_fault
            } else {
                None
            },
            blocks: self.blocks,
            input: self
                .input
                .stream_input(0)
                .map(Aes67Input::stats)
                .unwrap_or_default(),
            input_streams: self.input_bus_stats().streams,
            input_sources: self.input_source_status(),
            input_mode: if self.capture.is_some() {
                "alsa_capture"
            } else {
                "aes67"
            },
            capture: self.capture.as_ref().map(CaptureInput::stats),
            output: self.backend.stats(),
            receiver: self.receiver_status(),
            device_rate: device.device_rate,
            plan_rate: device.plan_rate,
            rate_asserted: device.rate_asserted,
            output_errors: self.output_errors,
            output_started: self.backend.is_started(),
            graph: self.engine.graph_info(),
            switch_pending: self.engine.switch_pending(),
            muted: self.output_stage.muffled(),
            output_stage: self.output_stage.status(),
            input_paused: self.input_paused,
            last_error: self.last_error.or(device_error),
            fault_latched: safety.fault_latched,
            fault_auto_clear_blocks_left: safety.auto_clear_blocks_left,
            latency: self.latency_composition(),
            device,
        }
    }

    /// 当前运行时链路的**配置型**延迟组成（非实时路径；不读统计/测量值，不加锁、不分配
    /// RT 结构）。取自已构造的 `Aes67Input`、`RuntimeConfig` 与输出后端生效配置；
    /// 多输入流按字段取最大值。只在 `status()` / 控制路径调用。
    pub fn latency_composition(&self) -> LatencyComposition {
        let block_frames = self.config.engine.block_frames;
        let mut out = LatencyComposition {
            sample_rate_hz: self.config.engine.sample_rate,
            block_frames: Some(block_frames),
            ..LatencyComposition::default()
        };
        if self.capture.is_some() {
            // 采集模式下没有 AES67 输入流；不把 (可能是占位/未使用的) Aes67Input 配置当数据。
            for field in [
                "input_jitter_target_frames",
                "asrc_target_fill_frames",
                "asrc_output_delay_frames",
            ] {
                out.reasons.push((
                    field,
                    "input_mode is alsa_capture: no AES67 input stream".to_string(),
                ));
            }
        } else {
            let streams: Vec<&Aes67Input> = (0..self.input.stream_count())
                .filter_map(|index| self.input.stream_input(index))
                .collect();
            out.input_streams_considered = streams.len();
            if streams.is_empty() {
                out.reasons.push((
                    "input_jitter_target_frames",
                    "no AES67 input stream is constructed".to_string(),
                ));
            } else {
                out.input_jitter_target_frames = streams
                    .iter()
                    .map(|stream| stream.config().jitter_target_frames)
                    .max();
            }
            let asrc_streams: Vec<&Aes67Input> = streams
                .iter()
                .copied()
                .filter(|stream| stream.asrc_enabled())
                .collect();
            if asrc_streams.is_empty() {
                let reason = if streams.is_empty() {
                    "no AES67 input stream is constructed"
                } else {
                    "ASRC is not enabled on any AES67 input stream (KHAEN_ASRC=off or bypassed)"
                };
                out.reasons
                    .push(("asrc_target_fill_frames", reason.to_string()));
                out.reasons
                    .push(("asrc_output_delay_frames", reason.to_string()));
            } else {
                out.asrc_target_fill_frames = asrc_streams
                    .iter()
                    .filter_map(|stream| stream.asrc_target_fill_frames())
                    .max();
                out.asrc_output_delay_frames = asrc_streams
                    .iter()
                    .filter_map(|stream| stream.asrc_output_delay_frames())
                    .max();
                if out.asrc_target_fill_frames.is_none() {
                    out.reasons.push((
                        "asrc_target_fill_frames",
                        "enabled ASRC stream reported no target fill frames".to_string(),
                    ));
                }
                if out.asrc_output_delay_frames.is_none() {
                    out.reasons.push((
                        "asrc_output_delay_frames",
                        "enabled ASRC stream reported no output delay frames".to_string(),
                    ));
                }
            }
        }
        // 输出设备缓冲：输出后端只保存生效的 DeviceConfig；ALSA 实际 hw_params 缓冲大小
        // 不回传（后端校验实际 >= 请求），所以这里如实给“请求值”并在 reasons 标注口径。
        match self.backend.config() {
            Some(device) => {
                let periods = crate::alsa_backend::requested_buffer_periods();
                match device.block_frames.checked_mul(periods) {
                    Some(frames) => {
                        out.device_buffer_frames = Some(frames);
                        out.reasons.push((
                            "device_buffer_frames",
                            format!(
                                "configured request only: {periods} periods x {} block_frames; \
                                 actual ALSA hw_params buffer size is not exposed (configured, not measured)",
                                device.block_frames
                            ),
                        ));
                    }
                    None => out.reasons.push((
                        "device_buffer_frames",
                        format!(
                            "requested buffer frames overflowed usize ({periods} periods x {} block_frames)",
                            device.block_frames
                        ),
                    )),
                }
            }
            None => out.reasons.push((
                "device_buffer_frames",
                "output backend is not started (no active device config)".to_string(),
            )),
        }
        out
    }

    /// 下一个方案的版本号（还没有任何图生效时为 1）。
    pub fn pending_plan_version(&self) -> u64 {
        match self.engine.graph_info().version {
            Some(version) => version.saturating_add(1),
            None => 1,
        }
    }

    /// 方案加载第一步（控制路径）：解码 ABI v3 → 准入/编译成图 → 返回草稿。
    ///
    /// 校验全部复用既有实现（Plan::decode / PlanGraph::compile，后者内部调用 admit），
    /// 这里不重复实现任何校验。不改变正在跑的音频；commit_plan 才在下一块边界换图。
    pub fn prepare_plan(
        &mut self,
        bytes: &[u8],
        limits: &AdmissionLimits,
    ) -> Result<PlanDraft, RuntimeError> {
        self.prepare_plan_with_workers(bytes, limits, 0, None)
    }

    /// 同 [`Self::prepare_plan`]，但显式指定 content worker 数与绑核目标。
    ///
    /// 启动期 `KHAEN_PLAN` 与 rt-host 控制面必须用同一种编译方式：控制面走
    /// [`compile_plan_draft_with_workers`]，这里给它同样的入口；0/None 保持原单线程。
    pub fn prepare_plan_with_workers(
        &mut self,
        bytes: &[u8],
        limits: &AdmissionLimits,
        content_workers: usize,
        content_worker_cpu: Option<u32>,
    ) -> Result<PlanDraft, RuntimeError> {
        let plan = Plan::decode(bytes).map_err(RuntimeError::Plan)?;
        let version = self.pending_plan_version();
        compile_plan_draft_with_workers(
            &plan,
            self.engine.config(),
            limits,
            version,
            content_workers,
            content_worker_cpu,
        )
    }

    /// 方案加载第二步：把草稿排入 SlotEngine 的下一块边界，返回将生效的块号。
    ///
    /// 过期草稿（版本号不是当前下一个版本）被拒绝，不改变执行器（engine_token_invalid）。
    /// 与 SlotEngine::stage_processor 语义一致：连续 stage 以最后一次为准，不打断当前块。
    pub fn commit_plan(&mut self, draft: PlanDraft) -> Result<u64, RuntimeError> {
        let expected = self.pending_plan_version();
        if draft.version != expected {
            return Err(RuntimeError::DraftInvalid(
                "stale plan draft: version is not the next version; prepare again",
            ));
        }
        Ok(self
            .engine
            .stage_processor(draft.processor, draft.version, draft.graph_id))
    }

    /// 控制通道：把控制线程编译好的草稿排入下一块边界（版本由控制面分配，这里不重复校验）。
    ///
    /// 与 Runtime::commit_plan 的区别：后者校验"草稿版本 == 下一个版本"（单 owner 控制面用），
    /// 跨进程控制通道的版本由控制核心单调分配，因此直接交给执行器。返回新图将生效的块号
    /// （与 SlotEngine::stage_processor 一致）。
    pub fn stage_plan_draft(&mut self, draft: PlanDraft) -> u64 {
        let (version, graph_id, processor) = draft.into_parts();
        self.engine.stage_processor(processor, version, graph_id)
    }
    // -----------------------------------------------------------------------
    // 热重配（M3b）：控制路径换采样率/通道/AES67 输入/输出设备，失败按旧配置回滚
    // -----------------------------------------------------------------------

    /// 控制路径热重配（M3b）：不退出进程，换输入/引擎/设备配置。
    ///
    /// 调用者约束：必须在块循环的块边界调用（此时没有块在跑），并且已经静音。
    /// 本方法自己做"关旧设备/收包 → 建新对象 → 开新设备 → 回读校验"，任何一步失败都
    /// 按旧配置恢复（best-effort），返回 [`ReconfigureFailure`] 说明回滚后的真实状态。
    ///
    /// 语义：
    /// - `target` 必须是完整的新 [`RuntimeConfig`]（调用方从当前配置派生，`config.validate` 先跑）；
    /// - 引擎格式（rate/block/channels）变化才重建 [`SlotEngine`]，旧图随旧引擎丢弃
    ///   （`graph_dropped=true`）；`plan` 是控制线程按 `target.engine` 预编译的草稿，给了就
    ///   在新引擎上 stage（下一块边界生效）；
    /// - 收包 socket 只在 port/multicast/收包参数变化时重绑（需要构造时注入的收包源工厂）；
    /// - 设备必须能按新 DeviceConfig 打开，且 `verify` 回读的 hw rate/channels 必须与目标一致，
    ///   否则关新句柄、按旧配置重开；
    /// - 块计数（`blocks`）连续、安全监督器与用户静音保持；ALSA 统计与输入统计会从新句柄/
    ///   新抖动环重新计数（`alsa_stats_reset`/`input_stats_reset` 如实上报）。
    ///
    /// 不是 RT 路径（控制线程调用；设备 IO/分配都在这里），`run_block` 热路径一行不改。
    pub fn reconfigure(
        &mut self,
        target: RuntimeConfig,
        plan: Option<PlanDraft>,
        verify: impl FnOnce() -> Result<HwReadback, String>,
    ) -> Result<ReconfigureOutcome, ReconfigureFailure> {
        let old = self.config.clone();
        let old_device_was_started = self.backend.is_started();
        let old_receiver_was_running = self.receiver.is_running();
        // 采集输入的热重配（换设备/通道/映射）尚未实现：fail-closed，不静默换源。
        if old.capture.is_some() || target.capture.is_some() {
            return Err(ReconfigureFailure {
                code: codes::RECONFIGURE_CONFIG,
                stage: "capture",
                message: "ALSA capture input hot reconfiguration is not implemented yet; restart the runtime with the new capture config instead (fail-closed, no source is silently swapped)".to_string(),
                rolled_back: true,
                device_started: old_device_was_started,
                receiver_running: old_receiver_was_running,
            });
        }
        // 多流输入的热重配（重绑/重建每路收包线程）尚未实现：fail-closed，不静默丢流。
        if !old.additional_inputs.is_empty() || !target.additional_inputs.is_empty() {
            return Err(ReconfigureFailure {
                code: codes::RECONFIGURE_CONFIG,
                stage: "multi_input",
                message: "multi-stream AES67 input hot reconfiguration is not implemented yet; restart the runtime with the new input list instead (fail-closed, no stream is silently dropped)".to_string(),
                rolled_back: true,
                device_started: old_device_was_started,
                receiver_running: old_receiver_was_running,
            });
        }
        // 1) 校验目标配置：失败时什么都没碰。
        if let Err(err) = target.validate() {
            return Err(ReconfigureFailure {
                code: codes::RECONFIGURE_CONFIG,
                stage: "validate",
                message: err.to_string(),
                rolled_back: true,
                device_started: old_device_was_started,
                receiver_running: old_receiver_was_running,
            });
        }
        // 2) 先把新对象全部分配好（分配失败时也什么都没碰）。
        let new_input = match Aes67InputBus::new(vec![target.input.clone()]) {
            Ok(input) => input,
            Err(err) => {
                return Err(ReconfigureFailure {
                    code: codes::RECONFIGURE_CONFIG,
                    stage: "input",
                    message: err.to_string(),
                    rolled_back: true,
                    device_started: old_device_was_started,
                    receiver_running: old_receiver_was_running,
                });
            }
        };
        let engine_changed = target.engine != old.engine;
        let new_engine = if engine_changed {
            match SlotEngine::new(
                target.engine.clone(),
                unloaded_processor(target.unloaded_policy),
            ) {
                Ok(engine) => Some(engine),
                Err(err) => {
                    return Err(ReconfigureFailure {
                        code: codes::RECONFIGURE_CONFIG,
                        stage: "engine",
                        message: err.to_string(),
                        rolled_back: true,
                        device_started: old_device_was_started,
                        receiver_running: old_receiver_was_running,
                    });
                }
            }
        } else {
            None
        };
        let new_driver = match build_device_driver(&target) {
            Ok(driver) => driver,
            Err(err) => {
                return Err(ReconfigureFailure {
                    code: codes::RECONFIGURE_CONFIG,
                    stage: "driver",
                    message: err.to_string(),
                    rolled_back: true,
                    device_started: old_device_was_started,
                    receiver_running: old_receiver_was_running,
                });
            }
        };
        let new_block = vec![0.0f32; new_input.samples_per_block()];
        let new_out_block = if engine_changed {
            Some(vec![0.0f32; target.engine.output_samples_per_block()])
        } else {
            None
        };
        // 3) 收包：只有 port/组播地址/收包参数变化才需要重绑 socket。
        let needs_rebind = target.input.port != old.input.port
            || target.input.multicast_addr != old.input.multicast_addr
            || target.receiver != old.receiver;
        if needs_rebind && self.source_factory.is_none() {
            return Err(ReconfigureFailure {
                code: codes::RECONFIGURE_RECEIVER,
                stage: "receiver_source",
                message: "this runtime was built with an injected packet source and no source factory; rebinding the AES67 receiver (port/multicast/interface change) is unavailable, so the configuration was not changed (fail-closed)".to_string(),
                rolled_back: true,
                device_started: old_device_was_started,
                receiver_running: old_receiver_was_running,
            });
        }
        let mut new_receiver: Option<Aes67Receiver> = None;
        if needs_rebind {
            // 同端口不能叠两个 socket：先停旧收包线程（最坏一次 recv 超时的 join）。
            let _ = self.receiver.stop();
            match self.spawn_receiver(&target) {
                Ok(receiver) => new_receiver = Some(receiver),
                Err(err) => {
                    let receiver_running = self.restore_receiver(&old);
                    return Err(ReconfigureFailure {
                        code: codes::RECONFIGURE_RECEIVER,
                        stage: "receiver_spawn",
                        message: err.to_string(),
                        rolled_back: receiver_running,
                        device_started: old_device_was_started,
                        receiver_running,
                    });
                }
            }
        }
        // 4) 设备：先关旧 PCM，再按新配置打开；失败/回读不符就按旧配置恢复。
        if let Err(err) = self.backend.stop() {
            // stop 目前不会失败；真失败了也按"新设备还没开"处理，回滚收包。
            drop(new_receiver);
            let receiver_running = self.restore_receiver_if_stopped(&old, needs_rebind);
            return Err(ReconfigureFailure {
                code: codes::RECONFIGURE_DEVICE,
                stage: "device_close",
                message: format!("close output device failed: {err}"),
                rolled_back: receiver_running,
                device_started: false,
                receiver_running,
            });
        }
        if let Err(err) = self.backend.start(&target.device) {
            drop(new_receiver);
            let (device_started, receiver_running) =
                self.rollback_reconfigure(&old, needs_rebind, old_device_was_started);
            let mut message = format!("open new output device failed: {err}");
            if !device_started && old_device_was_started {
                message.push_str("; the previous output device could not be reopened either (device absent, fail-closed)");
            }
            return Err(ReconfigureFailure {
                code: codes::RECONFIGURE_DEVICE,
                stage: "device_open",
                message,
                rolled_back: device_started == old_device_was_started && receiver_running,
                device_started,
                receiver_running,
            });
        }
        // 5) 回读校验：必须是真实 hw params（rate/channels 都要读到，且与目标一致）。
        let readback = match verify() {
            Ok(readback) => readback,
            Err(message) => {
                return Err(self.fail_after_verify(
                    &old,
                    needs_rebind,
                    old_device_was_started,
                    format!("hw params readback failed: {message}"),
                ));
            }
        };
        let target_channels = u32::try_from(target.device.output_channels).ok();
        let mismatch = if readback.sample_rate.is_none() || readback.channels.is_none() {
            Some(format!(
                "hw params readback unavailable (rate {:?}, channels {:?}); hot reconfiguration is fail-closed without a real readback",
                readback.sample_rate, readback.channels
            ))
        } else if readback.sample_rate != Some(target.device.sample_rate) {
            Some(format!(
                "hw rate readback {:?} Hz != target {} Hz",
                readback.sample_rate, target.device.sample_rate
            ))
        } else if readback.channels != target_channels {
            Some(format!(
                "hw channels readback {:?} != target {:?}",
                readback.channels, target_channels
            ))
        } else {
            None
        };
        if let Some(message) = mismatch {
            return Err(self.fail_after_verify(
                &old,
                needs_rebind,
                old_device_was_started,
                message,
            ));
        }
        // 6) 全部校验通过：提交新状态（块计数/安全状态/用户静音保持）。
        let graph_dropped = engine_changed && plan.is_none();
        if needs_rebind {
            self.receiver = new_receiver.take().expect("receiver spawned above");
        }
        self.config = target;
        self.input = new_input;
        self.block = new_block;
        if let Some(engine) = new_engine {
            self.engine = engine;
        }
        if let Some(out_block) = new_out_block {
            self.out_block = out_block;
        }
        self.driver = new_driver;
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        if self.receiver.is_running() {
            // 重绑过收包 = 新输入会话：旧 socket 的到达时刻不能算到新会话头上。
            self.source_watch.reset(self.clock.now_ns());
        }
        if !old_device_was_started {
            // 设备此前 absent：重配成功即恢复，清掉"设备丢失"锁存故障（其它锁存故障保持）。
            self.clear_device_loss_fault();
        }
        if let Some(draft) = plan {
            self.stage_plan_draft(draft);
        }
        Ok(ReconfigureOutcome {
            format: self.config.engine.clone(),
            receiver_rebound: needs_rebind,
            engine_rebuilt: engine_changed,
            graph_dropped,
            device_was_absent: !old_device_was_started,
            hw: readback,
            blocks: self.blocks,
            alsa_stats_reset: old_device_was_started,
            input_stats_reset: true,
        })
    }

    /// 热重配收尾失败（新设备已打开但回读校验不符）：关新设备、按旧配置恢复。
    fn fail_after_verify(
        &mut self,
        old: &RuntimeConfig,
        needs_rebind: bool,
        old_device_was_started: bool,
        message: String,
    ) -> ReconfigureFailure {
        let (device_started, receiver_running) =
            self.rollback_reconfigure(old, needs_rebind, old_device_was_started);
        ReconfigureFailure {
            code: codes::RECONFIGURE_VERIFY,
            stage: "hw_verify",
            message,
            rolled_back: device_started == old_device_was_started && receiver_running,
            device_started,
            receiver_running,
        }
    }

    /// 失败回滚：关掉新设备（如果开过）、按旧配置重开旧设备与旧收包线程。
    ///
    /// 返回（回滚后设备是否打开, 回滚后收包是否在跑）。旧设备本来就没打开时"恢复"=
    /// 保持关闭（设备 absent 的 fail-closed 语义），不算失败。
    fn rollback_reconfigure(
        &mut self,
        old: &RuntimeConfig,
        needs_rebind: bool,
        old_device_was_started: bool,
    ) -> (bool, bool) {
        let _ = self.backend.stop();
        let device_started = if old_device_was_started {
            match self.backend.start(&old.device) {
                Ok(()) => true,
                Err(err) => {
                    // 旧设备也打不开：进入 fail-closed（不退出进程，由宿主按退避重开）。
                    self.report_device_loss(format!(
                        "hot reconfiguration rolled back but the previous output device could not be reopened: {err}",
                    ));
                    false
                }
            }
        } else {
            false
        };
        let receiver_running = self.restore_receiver_if_stopped(old, needs_rebind);
        (device_started, receiver_running)
    }

    /// 收包线程被停掉后按给定配置重建；没停过则原样返回当前状态。
    fn restore_receiver_if_stopped(&mut self, old: &RuntimeConfig, stopped: bool) -> bool {
        if stopped && !self.receiver.is_running() {
            self.restore_receiver(old)
        } else {
            self.receiver.is_running()
        }
    }

    /// 按给定配置重建收包线程（热重配回滚用；需要构造时注入的收包源工厂）。
    fn restore_receiver(&mut self, config: &RuntimeConfig) -> bool {
        match self.spawn_receiver(config) {
            Ok(receiver) => {
                self.receiver = receiver;
                self.receiver.is_running()
            }
            Err(_) => false,
        }
    }

    /// 用收包源工厂按配置造一个新收包线程（不装配到 self）。
    fn spawn_receiver(&self, config: &RuntimeConfig) -> Result<Aes67Receiver, RuntimeError> {
        let Some(factory) = self.source_factory.as_ref() else {
            return Err(RuntimeError::Receiver(ReceiverError::new(
                codes::RECONFIGURE_RECEIVER,
                "this runtime has no source factory (injected packet source); the AES67 receiver cannot be rebuilt",
            )));
        };
        let source = factory(&config.input, &config.receiver)?;
        // 热重配目前只支持单流（多流会 fail-closed），因此只挂主流 0 的看门狗槽位。
        Aes67Receiver::spawn_with_clock_and_watch(
            BoxedSource(source),
            &config.receiver,
            self.clock,
            Some((Arc::clone(&self.source_watch), 0)),
        )
    }

    // -----------------------------------------------------------------------
    // 校准播放（T70f-c）：控制线程预渲染，块线程逐块写设备
    // -----------------------------------------------------------------------

    /// 控制路径：开始一段校准播放（预渲染数据在此一次性移交给 Runtime）。
    ///
    /// 只登记，不写设备；块循环看到 [Runtime::calibration_playback_active] 后改用
    /// [Runtime::run_calibration_block] 写设备。返回总块数。已在校准播放时返回配置错误
    /// （同一时刻只允许一段；由控制面串行化）。不是 RT 路径。
    pub fn begin_calibration_playback(
        &mut self,
        playback: CalibrationPlayback,
    ) -> Result<u64, RuntimeError> {
        if self.calibration.is_some() {
            return Err(RuntimeError::Config(
                "calibration playback already active (single session at a time)",
            ));
        }
        if playback.block_frames() != self.config.engine.block_frames {
            return Err(RuntimeError::Config(
                "calibration playback block_frames does not match the runtime engine block size",
            ));
        }
        if playback.channels() != self.config.engine.output_channels {
            return Err(RuntimeError::Config(
                "calibration playback channels do not match the runtime engine channels",
            ));
        }
        let total = playback.total_blocks();
        self.calibration = Some(ActiveCalibration {
            playback,
            next_block: 0,
        });
        Ok(total)
    }

    /// 控制路径：结束校准播放（回到播放模式）。返回此前是否有校准播放。
    pub fn end_calibration_playback(&mut self) -> bool {
        self.calibration.take().is_some()
    }

    /// 是否有进行中的校准播放。
    pub fn calibration_playback_active(&self) -> bool {
        self.calibration.is_some()
    }

    /// 校准播放进度（已写块数, 总块数）；没有校准播放时为 None。
    pub fn calibration_playback_progress(&self) -> Option<(u64, u64)> {
        self.calibration.as_ref().map(|active| {
            (
                active.next_block.min(active.playback.total_blocks()),
                active.playback.total_blocks(),
            )
        })
    }

    /// 块循环一步（校准模式）：把预渲染块写到设备；扫频写完后输出收尾静音。
    ///
    /// RT 约束：只用预分配缓冲做定长 memcpy/fill（无分配、无锁、无 IO），真实设备 IO
    /// 仍走 backend.playout（与 run_block 同一条后端路径、同样的 xrun 恢复）。
    /// 安全静音照旧：安全监督器要求静音或已有待上报故障时整块清零（fail-closed）。
    /// 不推进输入抖动缓冲、不跑方案图、不改图版本。
    pub fn run_calibration_block(&mut self) -> Result<&[f32], RuntimeError> {
        if !self.backend.is_started() {
            return Err(RuntimeError::Backend(BackendError::NotStarted));
        }
        let Some(active) = self.calibration.as_mut() else {
            return Err(RuntimeError::Config("no calibration playback is active"));
        };
        let block_samples = active.playback.block_frames * active.playback.channels;
        if active.next_block < active.playback.total_blocks {
            let offset = (active.next_block as usize) * block_samples;
            self.out_block
                .copy_from_slice(&active.playback.data[offset..offset + block_samples]);
            active.next_block += 1;
        } else {
            // 扫频数据已播完：收尾静音，直到控制线程显式 end（不要让节目混进采集尾巴）。
            self.out_block.fill(0.0);
        }
        let done = active.next_block.min(active.playback.total_blocks);
        let total = active.playback.total_blocks;
        active
            .playback
            .progress
            .blocks_done
            .store(done, Ordering::Release);
        active
            .playback
            .progress
            .started
            .store(true, Ordering::Release);
        if done >= total {
            active
                .playback
                .progress
                .finished
                .store(true, Ordering::Release);
        }
        // 校准播放同样经过输出级：安全故障硬清零；program mute 在 calibration_bypass
        // 为 true 时放行，保证扫频不被用户静音状态吞掉。输入暂停不参与校准播放。
        let hard_mute = self.safety.fault_requires_mute() || self.pending_fault.is_some();
        self.output_stage.apply(&mut self.out_block, hard_mute);
        self.blocks = self.blocks.saturating_add(1);
        if let Err(err) = self.backend.playout(&self.out_block) {
            self.output_errors = self.output_errors.saturating_add(1);
            self.last_error = Some(codes::BACKEND);
            self.device_fault = true;
            self.note_fault(FaultReason::Internal);
            return Err(RuntimeError::Backend(err));
        }
        self.safety.note_block_ok();
        Ok(&self.out_block)
    }

    /// 一步完成 prepare + commit（控制面简单路径）；返回将生效的块号。
    pub fn apply_plan(
        &mut self,
        bytes: &[u8],
        limits: &AdmissionLimits,
    ) -> Result<u64, RuntimeError> {
        self.apply_plan_with_workers(bytes, limits, 0, None)
    }

    /// 同 [`Self::apply_plan`]，但显式指定 content worker 数与绑核目标。
    pub fn apply_plan_with_workers(
        &mut self,
        bytes: &[u8],
        limits: &AdmissionLimits,
        content_workers: usize,
        content_worker_cpu: Option<u32>,
    ) -> Result<u64, RuntimeError> {
        let draft =
            self.prepare_plan_with_workers(bytes, limits, content_workers, content_worker_cpu)?;
        self.commit_plan(draft)
    }

    /// RT 路径把连续故障升级成待上报故障（只写 Copy 记录，不分配）。
    fn note_fault(&mut self, reason: FaultReason) {
        if self.pending_fault.is_none() {
            self.pending_fault = Some(PendingFault {
                reason,
                block: self.blocks,
            });
        }
        if self.last_fault_reason.is_none() {
            self.last_fault_reason = Some(reason);
        }
        if self.last_error.is_none() {
            let code = match reason {
                FaultReason::Underrun => codes::UNDERRUN,
                FaultReason::Overrun => codes::OVERRUN,
                FaultReason::ProcessorFault => codes::ENGINE,
                FaultReason::CommitFailed => codes::ENGINE,
                FaultReason::Internal => codes::INTERNAL,
            };
            self.last_error = Some(code);
        }
    }
}

/// 故障原因 → 安全监督器消息（非实时路径调用，允许分配）。
fn fault_message(reason: FaultReason) -> &'static str {
    match reason {
        FaultReason::Underrun => "runtime: consecutive input underruns",
        FaultReason::Overrun => "runtime: consecutive input overruns",
        FaultReason::ProcessorFault => "runtime: processor fault",
        FaultReason::CommitFailed => "runtime: plan commit failed",
        FaultReason::Internal => "runtime: output device fault",
    }
}

// ===========================================================================
// 校准播放 seam（T70f-c）：控制线程预渲染整段 sweep，块线程逐块写设备
// ===========================================================================
//
// 校准模式（旧 cal_control 设计回迁）里音频线程要"播放一段由非实时线程生成的扫频"：
// 控制线程把 T61 时间轴完整渲染成帧交错 f32（时长 10~30 s，内存几 MB），交给块线程；
// 块线程每块只做一次 memcpy（+ 安全静音判断）就写设备，**不跑方案图**——这样既不会
// 因为未加载方案时的 fail-closed 静音策略把扫频吞掉，也不会把校准信号混进节目链。
//
// RT 约束：run_calibration_block 只做定长 memcpy/fill、原子计数、后端写；无分配、无锁、
// 无 IO（backend.playout 与 run_block 同一条后端路径），不推进输入抖动缓冲与图状态。
// 数据在 begin_calibration_playback（控制路径）一次性交给 Runtime，之后块线程只读。

/// 校准播放进度（块线程写、控制线程/校准引擎读；原子量，无锁）。
#[derive(Debug)]
pub struct CalibrationProgress {
    total_blocks: AtomicU64,
    blocks_done: AtomicU64,
    started: AtomicBool,
    finished: AtomicBool,
}

impl CalibrationProgress {
    /// 新建（总块数 = 播放时长 / 块长）。
    pub fn new(total_blocks: u64) -> Self {
        Self {
            total_blocks: AtomicU64::new(total_blocks),
            blocks_done: AtomicU64::new(0),
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        }
    }

    /// 总块数。
    pub fn total_blocks(&self) -> u64 {
        self.total_blocks.load(Ordering::Acquire)
    }

    /// 已写出的块数（含收尾静音块）。
    pub fn blocks_done(&self) -> u64 {
        self.blocks_done.load(Ordering::Acquire)
    }

    /// 扫频数据是否已经全部写出（之后块线程输出收尾静音，直到 end）。
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// 块线程是否已经开始播放（第一次 run_calibration_block）。
    pub fn started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }
}

/// 一段预渲染好的校准播放数据（帧交错 f32，长度 = 总块数 x 块长 x 通道数）。
pub struct CalibrationPlayback {
    data: Arc<[f32]>,
    block_frames: usize,
    channels: usize,
    total_blocks: u64,
    progress: Arc<CalibrationProgress>,
}

impl core::fmt::Debug for CalibrationPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CalibrationPlayback")
            .field("block_frames", &self.block_frames)
            .field("channels", &self.channels)
            .field("total_blocks", &self.total_blocks)
            .field("frames", &(self.data.len() / self.channels.max(1)))
            .finish_non_exhaustive()
    }
}

impl CalibrationPlayback {
    /// 用帧交错 f32 构造；长度必须是 块长 x 通道数 的整数倍，数据不能为空。
    pub fn new(
        interleaved: Vec<f32>,
        block_frames: usize,
        channels: usize,
        progress: Arc<CalibrationProgress>,
    ) -> Result<Self, RuntimeError> {
        if block_frames == 0 || channels == 0 {
            return Err(RuntimeError::Config(
                "calibration playback: zero block/channels",
            ));
        }
        let block_samples = block_frames
            .checked_mul(channels)
            .ok_or(RuntimeError::Config(
                "calibration playback: block size overflow",
            ))?;
        if interleaved.is_empty() || !interleaved.len().is_multiple_of(block_samples) {
            return Err(RuntimeError::Config(
                "calibration playback: data length is not a multiple of block_frames*channels",
            ));
        }
        let total_blocks = (interleaved.len() / block_samples) as u64;
        if total_blocks == 0 {
            return Err(RuntimeError::Config("calibration playback: empty data"));
        }
        // 进度对象与数据一起移交：调用方按同一总块数构造 CalibrationProgress。
        if progress.total_blocks() != total_blocks {
            return Err(RuntimeError::Config(
                "calibration playback: progress total_blocks does not match data",
            ));
        }
        Ok(Self {
            data: Arc::from(interleaved),
            block_frames,
            channels,
            total_blocks,
            progress,
        })
    }

    /// 总块数。
    pub fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    /// 每块帧数。
    pub fn block_frames(&self) -> usize {
        self.block_frames
    }

    /// 通道数（= 数据帧内样本数）。
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// 进度共享句柄（校准引擎轮询用）。
    pub fn progress(&self) -> Arc<CalibrationProgress> {
        Arc::clone(&self.progress)
    }
}

/// Runtime 内正在进行的校准播放。
struct ActiveCalibration {
    playback: CalibrationPlayback,
    /// 下一块要写出的数据块号；>= total_blocks 之后写出收尾静音。
    next_block: u64,
}

// ===========================================================================
// 热重配 seam（M3b）：控制路径换配置的机械结果/失败信息
// ===========================================================================

/// 新设备打开后从 hw params 回读到的真实值（None = 该字段读不到）。
///
/// 回读校验由宿主注入（rt-host 读 /proc/asound 的 hw_params；测试注入假值）：
/// Runtime 只做"rate/channels 必须都读到且等于目标"的判定，不猜设备能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HwReadback {
    /// hw params 回读的速率（Hz）。
    pub sample_rate: Option<u32>,
    /// hw params 回读的通道数。
    pub channels: Option<u32>,
}

/// 热重配成功的机械结果（rt-host 控制面在此基础上上报 gap/代际/回滚）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconfigureOutcome {
    /// 生效后的执行器格式。
    pub format: EngineConfig,
    /// 收包线程是否重绑（false = socket 没动，只换了输入抖动环/映射）。
    pub receiver_rebound: bool,
    /// 块引擎是否重建（格式变化才重建）。
    pub engine_rebuilt: bool,
    /// 旧图是否随旧引擎被丢弃（格式变了且没有预编译草稿可 stage）。
    pub graph_dropped: bool,
    /// 重配前输出设备是否处于未打开（absent/掉线）状态。
    pub device_was_absent: bool,
    /// 回读校验过的真实 hw params。
    pub hw: HwReadback,
    /// 块计数（热重配不重置累计块数，保持音频时间连续）。
    pub blocks: u64,
    /// ALSA 统计是否因重开设备被清零（AlsaOutputBackend::start 重置统计）。
    pub alsa_stats_reset: bool,
    /// 输入抖动环/输入统计是否重建（热重配总重建输入，预热静音随后重新开始）。
    pub input_stats_reset: bool,
}

/// 热重配失败（已尽力按旧配置回滚；字段说明回滚后的真实状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconfigureFailure {
    /// 稳定错误码（见 codes::RECONFIGURE_*）。
    pub code: &'static str,
    /// 失败阶段（validate/input/engine/driver/receiver_source/receiver_spawn/device_close/
    /// device_open/hw_verify）。
    pub stage: &'static str,
    /// 人读原因。
    pub message: String,
    /// 是否已按旧配置恢复（false = 设备/收包至少一项没回到旧状态）。
    pub rolled_back: bool,
    /// 回滚后输出设备是否已打开。
    pub device_started: bool,
    /// 回滚后收包线程是否在跑。
    pub receiver_running: bool,
}
/// Linux 上可直接出声的运行时（真实 ALSA PCM）。
#[cfg(target_os = "linux")]
pub type LinuxRuntime = Runtime<crate::alsa_backend::AlsaPcm>;

#[cfg(all(test, target_os = "linux"))]
mod linux_multicast_tests {
    use super::*;

    #[test]
    fn same_port_multicast_sockets_bind_with_reuse() {
        // 两路流同端口（16.150/16.151:5004 的现场形态）：第二个 socket 必须能 bind 上。
        // 这里直接走生产路径 bind_multicast_socket（组地址 + SO_REUSEADDR + 缓冲），
        // 而不是另写一个测试版的 bind——测试用的绑定路径和生产不一致，测出来的结论没意义。
        let group = Ipv4Addr::new(239, 69, 67, 1);
        let (first, _, _) = bind_multicast_socket(group, 0, None).expect("first multicast socket");
        let port = first.local_addr().expect("first local addr").port();
        assert_ne!(port, 0, "绑定端口 0 之后必须拿到内核分配的真实端口");
        let (second, _, _) = bind_multicast_socket(group, port, None)
            .expect("second socket on the same port（缺 SO_REUSEADDR 时这里会 EADDRINUSE）");
        assert_eq!(second.local_addr().expect("second local addr").port(), port);
    }
}
