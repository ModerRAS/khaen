//! AES67 输入后端（T70b）：把 RTP/L24 收包接成引擎的定长块输入。
//!
//! 承担原第三方 daemon + Merging LKM 中"协议 + 缓冲"的角色：RTP 头解析、L24 解码、
//! 抖动环形缓冲、SSRC 切换重置、定长帧交错块输出。**不做** socket/组播 join/收包线程/
//! 网络设备管理，也不做 PTP 时钟（见文末"未实现与 API 边界"）。
//!
//! # 数据流
//!
//! ~~~text
//! UDP 包 ──feed_packet()──► RTP 头解析 ──► L24 解码 ──► 按 RTP 时间戳写入
//!                                                      预分配抖动环（绝对帧号索引）
//!                                                           │
//! fill_block(out: &mut [f32]) ◄── 按 channels_map 映射 ◄────┘
//!      （帧交错 f32，长度 = block_frames × output_channels；丢包空洞按 PLC 衰减尾巴
//!        补位、欠载填 0 —— 见下文「丢包补位：PLC」）
//! ~~~
//!
//! # 实时约束
//!
//! - [Aes67Input::feed_packet] 与 [Aes67Input::fill_block] 都只在构造期预分配的缓冲上
//!   工作：不分配、不加锁、不做 IO、不打印、不 panic；所有错误经返回值/统计上报。
//! - 抖动环样本区、帧有效位图、声道映射表都在 [Aes67Input::new] 一次分配完毕。
//! - 当前是单所有者（&mut self）对象，刻意不引入任何锁：socket 线程与 RT 线程分离所需
//!   的 SPSC 拆分不属于本任务（见文末 TODO），接线时不要把 Mutex 带进 RT 线程。
//!
//! # 时间语义
//!
//! RTP 时间戳以会话内第一包锚定为媒体帧 0（RTP 时间戳单位 = 每声道样本数；AES67 媒体面
//! 为 48 kHz）。后续包按 timestamp - ts0 的绝对帧号写入环形缓冲，因此乱序包按时间戳
//! 就位、不按到达顺序播放。fill_block 是拉取式接口：块节奏由调用方的音频时钟决定；
//! 首块输出前按 jitter_target_frames 水位预填（0 = 不预填，凑够一块就出）。
//!
//! # 欠载：媒体时间轴与输出时间轴解耦（T343）
//!
//! fill_block **永远输出 block_frames 帧**（输出时间轴 = 调用方音频时钟，不会半块、不会少块），
//! 但**媒体游标只前进"真的到了的帧"**：
//!
//! - 环里连续可用帧 `available < block_frames` 时，只把 `available` 帧媒体写进块首，其余样本
//!   保持 0（静音补齐，计入 [Aes67InputStats::silence_inserted_frames]）；
//! - `read_frame` 只前进 `available`，**绝不**因为"块必须满"而跨过还没到达的媒体，也**不**
//!   把 `written_upto` 拖到读游标。旧实现（`advance_read(block)`）每次欠载都永久烧掉最多
//!   一块媒体、并把媒体时间轴推前 `block − available` 帧：随后正常到达的包全部落在新游标
//!   之前被判 `late`，连续 4 个 late 触发一次重锚清环 → 环水位又变低 → 更多欠载（现场
//!   12 late/min、约 1 次重锚/2 s 的自持回路正是它）；
//! - 媒体**确实丢失**时（空洞之后已经又到了一整块媒体：`written_max − read_frame ≥
//!   block_frames`），按**等长补位**补（丢多少补多少，计入
//!   [Aes67InputStats::hole_concealed_frames]）：媒体时间轴跟着输出时钟一起走过这段，
//!   缓冲水位与延迟都不变。补位的**内容**不是数字 0 而是 PLC 衰减尾巴（见下文
//!   「丢包补位：PLC」），否则每个空洞边界都是一次可听阶跃。既不能"跳过洞口"（白送延迟，丢包一多缓冲就被抽干：5 分钟现场
//!   形态仿真里正是这条把 underruns 从 0 推到 ~100/min），也不能不处理（连续水位会永久
//!   冻结 → 2026-12-01 的"边界包 → 水位冻结 → 连锁溢出 → 重锚清环"链）；
//! - 欠载块仍然计入 [Aes67InputStats::underruns]（**按块**计数，语义不变），
//!   [Aes67InputStats::media_credit_frames] 给出"输出时间轴领先媒体时间轴"的净帧数。
//!
//! ASRC 路径（T347 起）用**同一套口径**（见下文 ASRC 一节）：它仍按 `input_frames_next()`
//! 固定输入块喂重采样器、仍由 fill 控制器吸收漂移，但这一块输入是**拼**出来的 ——
//! 真实可用媒体 + 丢包空洞的等长补位静音 + 「真的还没到」的补 0，媒体游标只前进前两者。
//! 旧的「缺帧补 0 之后照样 `advance_read(need)`」等于把没到达的媒体一起烧掉：ASRC 打开后
//! underruns 又回到 ~110 次/分钟（T343 只修了原路径，而生产配置是 `KHAEN_ASRC=poly`）。
//!
//! # 丢包补位：PLC（禁止硬跳，2026-12-13）
//!
//! 现场听感「正常播放时也经常滋啦滋啦」的根因就是上面这条「等长静音补位」的**内容**：
//! 补的是数字 0，于是每个空洞的进/出各是一次满幅阶跃（|Δx| ≈ 1，而 1 kHz 满幅正弦在
//! 48 kHz 的正常最大斜率只有 0.131）。现场 0.55% 丢包 × 500 pps ≈ 2.8 个洞/秒 ⇒
//! 约 336 次/分钟的可听跳变。离线判据（crates/host/tests/click_plc.rs，0.5% 逐包丢 30 s）
//! 改前实测 **538 次/分钟**跳变、最大样本差 0.984；改后 **0 次**、最大 0.146（≈ 自然斜率）。
//!
//! 现在的补位口径（时间轴完全不变：仍然「丢多少补多少」，hole_concealed_frames 语义不变）：
//!
//! - **空洞里写衰减尾巴**：尾巴 = 「进洞前最后一个实际样本 × 半汉宁包络」，长度
//!   [PLC_FADE_MS]（1 ms = 48 帧 @48k，为什么是这个长度的对照表在常量上）。进洞第一帧
//!   逐位等于上一帧的样本 ⇒ 没有台阶；包络走到 0 之后剩下的补位帧才是数字 0；
//! - **出洞交叉淡化**：空洞之后的真实媒体用同一条包络的反向（1 → 0 的互补权）从残留值
//!   淡入，第一帧逐位等于尾巴的最后一个样本 ⇒ 出洞也没有台阶；
//! - **重锚/换流也淡入**：新时间线的第一段媒体与旧时间线最后一个样本没有相位关系，
//!   所以 feed_packet 里发生时间线重建（late 连击 / 前向台阶 / SSRC 变化 / 时间戳大跳变）
//!   且已经出声时置 fade_pending，恢复的第一段媒体同样做 1 ms 淡入；
//! - **欠载/暖机不写尾巴**（保持数字 0）：那是 fail-closed 口径，而且 runtime 对非 Filled
//!   的块整块 hard_mute（crates/host/src/runtime.rs:3060、crates/host/src/output_stage.rs
//!   的「hard_mute 立即清零、不淡出」），写在里面也只会被丢掉。
//!
//! **遗留（本层修不了，报告里点名给 lead）**：欠载/重锚的
//!   1. **离开边**（最后一块媒体 → 数字 0）：由 aes67_bus::fill_block_at 只混 Filled 流 +
//!      runtime 的 hard_mute + output_stage「立即清零」决定，不在本模块；
//!   2. **欠载之后的恢复边**（数字 0 → 媒体）：这一条本来可以在本层做 1 ms 淡入，但
//!      「恢复块逐位等于媒体」是 runtime/tests 层的契约（crates/host/tests/runtime.rs 的
//!      `underrun_outputs_silence_without_consuming_unarrived_media` 用 assert_bits 断言），
//!      在这一层压 1 ms 会直接打掉它，而 runtime/bus 不在本模块写范围 —— 因此**没做**；
//!      要做的正确路径是 runtime 的 hard_mute/output_stage 那一层加淡出淡入。
//!
//! 实现方式：fill 路径（原路径与 ASRC 路径都算）只负责**标出**本块哪些输出帧是真实媒体、
//! 哪些是已确认丢失的空洞（两块构造期分配的位图），块尾由 finish_block 统一
//! 按 PlcState 的状态机逐帧改写成连续信号。所有淡化都从「上一帧实际写出的样本」出发，
//! 因此跨块天然连续，不需要回头改已经交出去的上一块。
//!
//! 计数出口（Aes67InputStats，纯加法）：[Aes67InputStats::plc_concealed_frames]（写了尾巴
//! 的帧数，≤ hole_concealed_frames）、[Aes67InputStats::plc_crossfades]（恢复淡入次数，
//! 正常播放时 ≈ 丢包次数）。改前这两个字段恒 0 —— 现场看到「丢包在涨、plc_crossfades 不涨」
//! 就是补位又回到硬切了。

//! # 与引擎的接线
//!
//! fill_block 的输出块（帧交错 f32）就是 BlockEngine 输入块的形状：EngineConfig::channels
//! 必须等于 Aes67InputConfig::output_channels（未映射的输出声道恒 0）；块序由调用方音频时钟
//! 驱动，把 fill_block 写好的切片喂给 BlockEngine::run_block 的 input 即可。
//!
//! # ASRC（T41：`KHAEN_ASRC=off|poly|sinc`，默认 off）
//!
//! 可选地在抖动环与引擎块之间插入异步重采样（crate `khaen-asrc`）：抖动环仍以媒体帧
//! 写入（RTP 时间戳域），但消费端不再"每块硬取 block_frames 帧"，而是按重采样器需要的
//! `input_frames_next()` 取帧、固定输出 block_frames 帧；[Aes67InputStats::jitter_fill]
//! 作为漂移控制器的反馈量，把水位稳定在目标值（默认 2 × block_frames，且 ≤ 环容量一半）。
//!
//! - `KHAEN_ASRC=off`（默认）：原路径逐字节不变；
//! - `poly`：rubato Async + Cubic 多项式插值（默认推荐，±500 ppm 近 1:1 足够）；
//! - `sinc`：rubato Async + sinc 抗混叠插值（更高成本/延迟的备用）；
//! - 非法值按配置错误处理（不静默回退）；
//! - 播放游标明显超前（连续 late，例如欠载后游标继续前进或发送端时间线台阶）时，按
//!   当前包重建时间线并累计 [Aes67InputStats::reanchors]；小范围乱序仍按 late 丢弃。
//! - ASRC 处理失败时本块自动回退到原输入路径并累计 [Aes67InputStats::asrc_bypasses]，
//!   fail-closed 语义不变（失败时游标/计数一帧都不提交，回退拿到的环状态与失败前一致）；
//!   换流（SSRC/时间戳跳变）会 reset 重采样器与控制环路并重新尝试启用；
//! - **T347：输入块拼装（不偷媒体 + 等长补位）**。重采样器每块要 `input_frames_next()` 帧
//!   输入，这一块按「真实可用媒体 → 丢包空洞的等长补位（丢多少补多少）→ 剩余补 0」拼成，
//!   媒体游标只前进前两者。因此 `silence_inserted_frames` / `hole_concealed_frames` /
//!   `hole_skipped_frames` / `media_credit_frames` 在 ASRC 开启时同样真实更新（按**喂进
//!   重采样器的帧**计：输出块恒为 block_frames，输入帧数随比率变化，两者只差 ppm 级）；
//!   比率环与 `target_fill_frames` 语义**未改动**，变的只是「喂进去的样本从哪来」。
//!
//! 启用且未 bypass 时 [Aes67InputStats::asrc] 暴露 `input.asrc` 快照（enabled/ratio_ppm/
//! ppm_estimate/fill_frames/last_error）；rt-host 的 status 写盘函数负责把它序列化。
//!
//! # 到达时刻与自适应延迟（T312）
//!
//! `feed_packet_at(pkt, now_ns)` 的 `now_ns` 必须是**收包处取的单调钟时刻**（见
//! `runtime::MonotonicNsClock`，单位 ns），不得用块计数/块时长合成：合成序列会把网络抖动
//! 抹平，让自适应控制器对着假数据做决策。fixed 模式下到达时刻照常采样（只写原子量，
//! 不改变音频输出）；adaptive 模式的控制器窗口因此才非空。
//! `poll_adaptive_at(.., now_ns)` 的 `now_ns` 必须与到达时刻同一个钟：预热/冷却与调整记录
//! 的 `at_ns` 才能与探针样本对时。
//!
//! 非 RT 快照（不分配、不加锁、可给状态线程并发读）：[Aes67Input::adaptive_snapshot]、
//! [Aes67Input::peek_probe_window]（不消费窗口）、[Aes67Input::recent_adjustments]；
//! 也可以把 [Aes67Input::adaptive_snapshot_cell] 的 `Arc` clone 出去长期持有。
//! 本环没有 NotDue/跳块语义，因此不提供 `not_due`/`skips` 计数（见
//! [NOT_DUE_ABSENT_REASON] / [SKIPS_ABSENT_REASON]），不伪造数值。
//!
//! # 待与 aoip crate 统一
//!
//! host 目前不依赖 khaen-aoip-aes67（Cargo.toml 不在本任务写范围），因此本模块内的
//! RTP 最小解析与 L24 解码是**临时实现**：数值公式、错误分类刻意与
//! khaen-aoip-aes67::rtp（RFC 3550 基础头 + CSRC/扩展/padding 跳过；L24 = 24-bit 大端
//! 线性；归一化 i32/2^31 = 24bit/2^23）保持一致。接线后应改为复用 aoip crate 的
//! rtp/jitter 实现，避免两份协议代码漂移（TODO: 待与 aoip crate 统一）。
//!
//! # 未实现与 API 边界（TODO）
//!
//! - UDP socket/收包线程/SO_RCVBUF/IGMP：本任务不实现；[Aes67InputConfig] 的
//!   multicast_addr/port 只保存给接线层使用（组播 join 或单播 bind 由 runtime 的
//!   `UdpPacketSource` 决定）。
//! - 收包线程 → RT 线程的无锁 SPSC 环：当前 [Aes67Input] 是单所有者对象，真实集成需
//!   拆成 writer/reader 两半（参考 khaen-aoip-aes67::jitter 的原子游标 + 有效位图），
//!   或在接线层用无锁环搬运解码后的帧。
//! - PTP/媒体时钟锚定（首块播放时刻 = origin_ns + latency）：拉取式 fill_block 只负责
//!   数据；时钟策略与首块延迟由上层（T70c 设备监督器/主机时钟）决定。
//! - 冗余流（AES67 双流热备）与丢包补偿/重传：只做单流，双流选择留待后续。
//! - 多流混入同一条输入总线：见 [crate::aes67_bus]（I3a 原语；尚未接到 Runtime/rt-host）。

use core::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

pub use khaen_asrc::Interpolation;
use khaen_asrc::{Asrc, AsrcConfig, AsrcError, AsrcStatus};

use crate::input_latency::{
    AdaptiveCause, AdaptiveConfig, AdaptiveDecision, AdaptiveLatency, AdaptiveStatus,
};
use crate::input_probe::{
    ArrivalGapHistogram, ArrivalGapSnapshot, InputProbeRing, InputProbeSnapshot, LatencyProbe,
    ProbeEvent, ProbeWindow, ReanchorTrigger,
};
use khaen_aoip_aes67::latency::Reason;

use crate::engine::MAX_BLOCK_FRAMES;

/// RTP 版本号（RFC 3550 v=2）。
pub const RTP_VERSION: u8 = 2;
/// RTP 基础头字节数（无 CSRC/扩展）。
pub const RTP_HEADER_LEN: usize = 12;
/// L24（24-bit 线性、大端 3 字节）每样本字节数。
pub const L24_SAMPLE_BYTES: usize = 3;
/// L24 满量程归一化：满量程 i32 / 2^31（与 khaen-aoip-aes67::rtp 同式，保证接线后数值一致）。
pub const FULL_SCALE_DIVISOR: f32 = 2_147_483_648.0;
/// 单条 AES67 媒体流最大通道数（AES67 profile 每流 ≤ 8）。
pub const MAX_RTP_CHANNELS: usize = 8;
/// 输出帧交错声道数上限（配置防御边界；设备 DAC 数远小于此）。
pub const MAX_OUTPUT_CHANNELS: usize = 64;
/// 时间戳跳变阈值（秒）：与上一包时间戳偏离超过该值视为新流并重置。
pub const TS_JUMP_RESET_SEC: u32 = 10;
/// 连续 late 的播放游标超前阈值（块数）：超过该值才重建时间线。
///
/// 正常乱序/单包迟到不应触发重锚；只有播放游标已经跑过 RTP 时间戳一截（例如欠载后
/// 继续前进、或发送端时间线台阶）才值得清环重来。4 块在 48k/128 帧下约 10.7 ms。
const LATE_REANCHOR_BLOCK_FRAMES: u64 = 4;
/// 连续 late 包数达到该值才重锚；防止单个重复/迟到的旧包把时间线拉回去。
const LATE_REANCHOR_STREAK: u32 = 4;

/// 连续「超前」包达到这个数量就丢弃环内旧数据、按最新时间戳重锚。
///
/// 为什么需要它：发送端一次前向时间戳跳变（重开流、HAL 重启、seek、上层重配）会让生产者的
/// 媒体时间轴整体前移；此后生产者与播放游标以同样速率前进、差值恒定，落在窗口外的包永远进不来，
/// 只能永久 overrun（实测 2026-11-30 21:42 后 100 % overrun、每块欠载、fail-closed 静音，
/// 重启进程才恢复）。实时接收端不该等：抖动只有毫秒级，超出环窗口就是时间轴错了，
/// 直接跟到最新时间（丢旧数据、不猜）才是正确行为。
const FUTURE_REANCHOR_STREAK: u32 = 2;

/// 空洞收尾时判定「同一批到达」的窗口（ns）：相邻到达间隔不超过它就属于同一次补齐突发。
///
/// 现场证据（N150 2026-12-12）：一次空洞结束后 4 个包在同一个墙钟毫秒里到达；1 ms 窗口把
/// 「空洞造成的连锁」（一批包同时涌入、前面的被判 late）与「稳态逐包到达」分开计。
const GAP_BURST_NS: u64 = 1_000_000;
/// 重锚后的「稳定窗」（ns）：这段内到达的包若序号后退，计入「重锚后」而非「稳态」。
///
/// 为什么需要分开：重锚会把 `last_seq` 重新锚到触发包的序号，紧随其后的旧包（在途/延迟）
/// 会得到一个等于**重锚位移**的后退深度；把它与链路真实后退混在一个 sticky max 里，
/// 外部无法判断 42-44 ms 是链路现象还是我们自己的游标位移。
const REANCHOR_SETTLE_NS: u64 = 100_000_000;

/// 丢包补位（PLC）交叉淡化 / 衰减尾巴的长度（毫秒）。
///
/// 为什么是 1 ms（数字来自 crates/host/tests/click_plc.rs 的离线判据；同一 30 s 场景、
/// 0.5% 逐包丢、48 kHz / 128 帧块，只改这个长度）：
///
/// | 淡化长度 | 可听跳变/30 s | 最大样本差 ch0（正常上限 0.131） |
/// |----------|---------------|--------------------------------|
/// | 8 帧（0.17 ms） | 360 | 0.481 |
/// | 24 帧（0.5 ms） | 141 | 0.152 |
/// | **48 帧（1 ms）** | **0** | 0.146 |
/// | 96 帧（2 ms） | 0 | 0.141 |
///
/// - **下限**由判据定：0.5 ms 时残余台阶仍然过阈值（141 次/30 s ≈ 282 次/分钟），
///   听感上就是「砂纸」；再短（0.17 ms）等于没做。
/// - **上限**由现场 ptime 定：2 ms 空洞（96 帧）是现场丢包的最小单位，淡出 + 淡入各 1 ms
///   正好把它吃完；2 ms 淡化没有额外收益（跳变同为 0），却把衰减区拉成 4 ms，稳态音上
///   会听成周期性音量呼吸 —— 现场 0.55% 丢包 ≈ 2.8 次/秒。
pub const PLC_FADE_MS: u32 = 1;

/// ASRC 开关环境变量：`off`（默认）|`poly`|`sinc`，大小写不敏感。
pub const ASRC_ENV: &str = "KHAEN_ASRC";
/// feed/fill 诊断开关环境变量：`1` 打开。**构造期读一次**存 bool，RT 路径不再查 env。
pub const FEED_TRACE_ENV: &str = "KHAEN_FEED_TRACE";
/// ASRC 默认目标水位（块数）：2 块 ≈ 5.3 ms @128 帧；host 实际取 min(该值, 环容量/2)。
const ASRC_TARGET_BLOCKS: usize = 2;

/// 抖动环容量下限（帧）。
const MIN_CAPACITY_FRAMES: usize = 512;
/// 抖动环容量上限（帧）：65536 帧 ≈ 1.365 s @48k，防止配置失控。
const MAX_CAPACITY_FRAMES: usize = 65_536;
/// 序号缺口跟踪窗口（包）：乱序补齐时回退 lost 估算。
const MISSING_TRACK_PACKETS: usize = 64;

/// AES67 输入配置（构造期固定，运行期不改）。
///
/// 校验见 [Aes67InputConfig::validate]；[Aes67Input::new] 会先校验再分配。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aes67InputConfig {
    /// 目的地址：组播组（如 239.69.0.1）或单播本端地址（如 192.0.2.222）。
    /// 本字段只保存，socket 接线时决定 join 组播还是 bind 单播本端地址。
    pub multicast_addr: Ipv4Addr,
    /// 目的端口（RTP 端口，通常 5004）。
    pub port: u16,
    /// 期望的 RTP 动态 payload type（AES67 使用 96..=127）；不匹配的包计为 foreign 并忽略。
    pub payload_type: u8,
    /// 媒体采样率（Hz）。必须与方案速率一致（不重采样）；只要求非 0，常见为 48000。
    pub sample_rate: u32,
    /// RTP 声道数（每帧样本数；AES67 profile 每流 ≤ 8）。
    pub channels: usize,
    /// RTP 声道 → 输出帧交错声道位置；长度必须等于 channels，目标位置必须互不重复。
    pub channels_map: Vec<u16>,
    /// 输出帧交错声道数（≥ 映射用到的位置；未映射的位置在块输出里恒为 0）。
    pub output_channels: usize,
    /// 定长块帧数（与 EngineConfig::block_frames / DeviceConfig::block_frames 一致）。
    pub block_frames: usize,
    /// 期望的 RTP SSRC（`None` = 不校验，沿用换流即重锚的现有行为）。
    ///
    /// 只在**同一组播组+端口承载多路流**时必须给：内核按组投递，无法区分发送端，
    /// 只能按 SSRC 在用户态分流。SSRC 不符的包计 `foreign_payloads`（+ `foreign_ssrc`）并丢弃，
    /// 绝不重锚——重锚是「同一个发送端换了流」，不是「别人发来的包」。
    pub expected_ssrc: Option<u32>,
    /// 该流是否启用自适应缓冲（`mode: adaptive`）。
    ///
    /// 默认 `false`：固定水位、每路自锚，**逐样本与不引入该字段之前一致**。
    /// 为 `true` 时控制器才被构造，`poll_adaptive` 才会真正做决策。
    pub adaptive: bool,
    /// 目标抖动深度（媒体帧 = 每声道样本数）：首块输出前预填到该水位，0 = 不预填。
    ///
    /// 例：4 ms @48k = 192 帧。该值只决定"首块预填水位"与抖动环容量，不引入额外时钟延迟；
    /// 真实播放延迟由上层媒体时钟策略决定。
    pub jitter_target_frames: usize,
    /// 自适应目标下限（媒体帧；`0` = 未设置，沿用默认「一块」）。
    ///
    /// 只影响 adaptive 控制器：目标不会被下调到该值以下；初始目标低于它时会被夹到它。
    /// 该值会夹到 `[block_frames, max_frames]`（`max_frames` 由环容量推导，见
    /// [`crate::input_latency::AdaptiveConfig::for_ring`]）。
    /// rt-host 用 `KHAEN_JITTER_MIN_FRAMES` 设置它；缺省 0 与旧行为逐字节一致。
    pub adaptive_min_frames: u64,
}

impl Default for Aes67InputConfig {
    fn default() -> Self {
        Self {
            multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            payload_type: 96,
            sample_rate: 48_000,
            channels: 2,
            channels_map: vec![0, 1],
            expected_ssrc: None,
            output_channels: 2,
            block_frames: crate::engine::DEFAULT_BLOCK_FRAMES,
            adaptive: false,
            jitter_target_frames: 0,
            adaptive_min_frames: 0,
        }
    }
}

impl Aes67InputConfig {
    /// 校验配置；不合法时返回点名原因（fail-closed）。
    ///
    /// 文案**必须带具体数字**（实际填的值 / 合法区间 / 上限常量值）：这条消息在界面/日志里
    /// 原样显示，用户要能自己看出「我填了什么、错在哪、合法范围是多少」。
    /// 措辞与采集侧（`CaptureConfig::validate`）保持一致，同一类错误两处读起来是一样的。
    pub fn validate(&self) -> Result<(), InputError> {
        if self.multicast_addr.is_unspecified() {
            return Err(InputError::config(format!(
                "multicast_addr {} is not a concrete destination (use a multicast group such as 239.69.0.1 or a unicast local address; 0.0.0.0 means INADDR_ANY)",
                self.multicast_addr
            )));
        }
        if self.port == 0 {
            return Err(InputError::config(format!(
                "port {} must be in 1..={} (0 is not a valid RTP port)",
                self.port,
                u16::MAX
            )));
        }
        if !(96..=127).contains(&self.payload_type) {
            return Err(InputError::config(format!(
                "payload_type {} must be a dynamic RTP type in 96..=127",
                self.payload_type
            )));
        }
        if self.sample_rate == 0 {
            return Err(InputError::config(format!(
                "sample_rate {} must be positive",
                self.sample_rate
            )));
        }
        if self.channels == 0 || self.channels > MAX_RTP_CHANNELS {
            return Err(InputError::config(format!(
                "channels {} must be in 1..={MAX_RTP_CHANNELS}",
                self.channels
            )));
        }
        if self.channels_map.len() != self.channels {
            return Err(InputError::ChannelsMapLengthMismatch {
                slots: self.channels_map.len() as u16,
                channels: self.channels as u16,
            });
        }
        if self.output_channels == 0 || self.output_channels > MAX_OUTPUT_CHANNELS {
            return Err(InputError::config(format!(
                "output_channels {} must be in 1..={MAX_OUTPUT_CHANNELS}",
                self.output_channels
            )));
        }
        let mut used_slots = 0u64;
        for &raw_slot in &self.channels_map {
            let slot = usize::from(raw_slot);
            if slot >= self.output_channels {
                return Err(InputError::ChannelsMapSlotOutOfRange {
                    slot: raw_slot,
                    output_channels: self.output_channels as u16,
                });
            }
            let bit = 1u64 << slot;
            if used_slots & bit != 0 {
                return Err(InputError::ChannelsMapDuplicateSlot { slot: raw_slot });
            }
            used_slots |= bit;
        }
        if self.block_frames == 0 || self.block_frames > MAX_BLOCK_FRAMES {
            return Err(InputError::config(format!(
                "block_frames {} must be in 1..={MAX_BLOCK_FRAMES}",
                self.block_frames
            )));
        }
        if self.jitter_target_frames > MAX_CAPACITY_FRAMES {
            return Err(InputError::config(format!(
                "jitter_target_frames {} exceeds the jitter ring limit {MAX_CAPACITY_FRAMES}",
                self.jitter_target_frames
            )));
        }
        // 容量按目标深度 + 一块余量推导；超上限即拒绝（不允许静默截断预填目标）。
        let _ = self.capacity_frames()?;
        Ok(())
    }

    /// 由配置推导抖动环容量（帧，2 的幂）。
    ///
    /// max(4 × block_frames, jitter_target_frames + 4 × block_frames, MIN_CAPACITY_FRAMES)
    /// 向上取到 2 的幂；超过上限返回 BadConfig。
    ///
    /// 为什么预填目标之外还要留 4 块余量：容量只影响内存、不影响延迟（延迟由预填目标决定），
    /// 但余量太小会让正常抖动同时触发 overrun 与 underrun（2026-11-30 N150 实测：目标 1024、
    /// 容量 1152 时 ~44 包/s overrun，且 jitter_fill 在 816–1008 抖动时每块欠载）。
    fn capacity_frames(&self) -> Result<usize, InputError> {
        let wanted = self
            .block_frames
            .saturating_mul(4)
            .max(
                self.jitter_target_frames
                    .saturating_add(self.block_frames.saturating_mul(4)),
            )
            .max(MIN_CAPACITY_FRAMES);
        if wanted > MAX_CAPACITY_FRAMES {
            return Err(InputError::config(format!(
                "jitter_target_frames {} with block_frames {} needs a jitter ring of {wanted} frames, above the limit {MAX_CAPACITY_FRAMES}",
                self.jitter_target_frames, self.block_frames
            )));
        }
        Ok(wanted.next_power_of_two())
    }
}

/// AES67 输入错误（稳定错误名供日志/证据使用；**不是** `Copy`：配置原因携带 `String`）。
///
/// 失去 `Copy` 的连锁影响（T320c）：`aes67_bus::BusError` 持有本类型，它的 `Copy` 也跟着去掉。
/// 改本类型的 payload 前先扫一遍所有持有它的类型，否则会在别的模块里静默炸掉编译。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputError {
    /// 配置非法（见 [Aes67InputConfig::validate]）。
    ///
    /// 携带 `String`（不是 `&'static str`）：通道数/块长/端口/采样率这类原因必须能带
    /// **具体数字**，静态文案给不出来；构造请走 [`InputError::config`]。
    BadConfig(String),
    /// `channels_map` 里有槽位越界。**带数字**：用户要能自己看出合法范围。
    ChannelsMapSlotOutOfRange {
        /// 越界的槽位值（RTP 第几个通道映射到的输出槽）。
        slot: u16,
        /// 输出总线宽度。
        output_channels: u16,
    },
    /// `channels_map` 长度与声道数不符（带两个数字）。
    ChannelsMapLengthMismatch {
        /// 实际给的槽位个数。
        slots: u16,
        /// 该流的 RTP 声道数。
        channels: u16,
    },
    /// `channels_map` 里同一槽位被用了两次（带具体槽位）。
    ChannelsMapDuplicateSlot {
        /// 重复的槽位值。
        slot: u16,
    },
    /// UDP 包短于 12 字节 RTP 基础头。
    PacketTooShort,
    /// RTP 版本不是 2。
    BadVersion,
    /// CSRC 列表越界。
    CsrcOverflow,
    /// header extension 越界。
    ExtensionOverflow,
    /// padding 长度非法。
    BadPadding,
    /// payload 空或不是整帧（长度不能被 channels × 3 整除）。
    BadPayload,
}

impl InputError {
    /// 配置错误（构造期；允许 `format!` 带上具体数字）。
    ///
    /// 为什么是 `String` 而不是 `&'static str`（T320c，与 `CaptureError` 同一套写法）：
    /// 用户在界面上需要看到「填的值 / 合法区间」，静态文案只能写常量名
    /// （例如 `channels must be in 1..=MAX_RTP_CHANNELS`），看不出具体数值。
    /// 只有配置改错/构造期才会分配，实时路径不构造 `InputError`。
    pub fn config(reason: impl Into<String>) -> Self {
        InputError::BadConfig(reason.into())
    }

    /// 稳定错误名（证据/JSON/日志用，不参与 RT 决策）。
    ///
    /// 接 `&self` 而不是 `self`：`BadConfig` 携带 `String`，本类型不再是 `Copy`，
    /// 按值取会从借用里移出去（调用方大量是 `&InputError`）。
    pub fn name(&self) -> &'static str {
        match self {
            InputError::BadConfig(_)
            | InputError::ChannelsMapSlotOutOfRange { .. }
            | InputError::ChannelsMapLengthMismatch { .. }
            | InputError::ChannelsMapDuplicateSlot { .. } => "ERR_AES67_INPUT_CONFIG",
            InputError::PacketTooShort => "ERR_AES67_INPUT_RTP_TOO_SHORT",
            InputError::BadVersion => "ERR_AES67_INPUT_RTP_BAD_VERSION",
            InputError::CsrcOverflow => "ERR_AES67_INPUT_RTP_CSRC_OVERFLOW",
            InputError::ExtensionOverflow => "ERR_AES67_INPUT_RTP_EXTENSION_OVERFLOW",
            InputError::BadPadding => "ERR_AES67_INPUT_RTP_BAD_PADDING",
            InputError::BadPayload => "ERR_AES67_INPUT_RTP_BAD_PAYLOAD",
        }
    }
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputError::BadConfig(message) => write!(f, "bad config: {message}"),
            InputError::ChannelsMapSlotOutOfRange {
                slot,
                output_channels,
            } => write!(
                f,
                "bad config: channels_map slot {slot} must be < output_channels {output_channels} (the AES67 input bus is {output_channels} channels wide; valid slots are 0..={})",
                output_channels.saturating_sub(1)
            ),
            InputError::ChannelsMapLengthMismatch { slots, channels } => write!(
                f,
                "bad config: channels_map has {slots} slots but channels is {channels} (one slot per RTP channel is required)"
            ),
            InputError::ChannelsMapDuplicateSlot { slot } => write!(
                f,
                "bad config: channels_map uses slot {slot} more than once (each output slot may carry at most one RTP channel)"
            ),
            other => f.write_str(other.name()),
        }
    }
}

impl std::error::Error for InputError {}

/// 一包喂入结果（Copy；热路径返回，不分配）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedOutcome {
    /// 已按 RTP 时间戳写入抖动环。
    Accepted {
        /// 本包帧数。
        frames: usize,
    },
    /// SSRC 变化：已重置抖动环/锚点（旧流数据丢弃），本包已按新流锚定写入。
    Restarted {
        /// 本包帧数。
        frames: usize,
    },
    /// 时间戳大跳变（超过 TS_JUMP_RESET_SEC 秒）：按新流重置后写入。
    TimestampJump {
        /// 本包帧数。
        frames: usize,
    },
    /// 播放游标已远离 RTP 时间戳：按本包重建时间线后写入（连续 late 的自愈）。
    Reanchored {
        /// 本包帧数。
        frames: usize,
    },
    /// 重复包（与最近序号相同），丢弃。
    Duplicate,
    /// 过期包（帧号已低于播放游标，或早于锚点），丢弃。
    Late {
        /// 丢弃帧数。
        frames: usize,
    },
    /// 帧号超出抖动环窗口（收包过快/消费者停顿），丢弃。
    Overflow {
        /// 丢弃帧数。
        frames: usize,
    },
    /// payload type 不是本流（其他流/杂包），忽略。
    ForeignPayload,
    /// payload type 相符但 SSRC 不是本流期望值：属于**别的发送端**（同组同端口多流场景），
    /// 计为 foreign 并丢弃；不重锚、不进抖动环。
    ForeignSsrc,
}

impl FeedOutcome {
    /// 稳定结果名（证据/日志用）。
    pub const fn name(self) -> &'static str {
        match self {
            FeedOutcome::Accepted { .. } => "accepted",
            FeedOutcome::Restarted { .. } => "restarted",
            FeedOutcome::TimestampJump { .. } => "timestamp_jump",
            FeedOutcome::Reanchored { .. } => "reanchored",
            FeedOutcome::Duplicate => "duplicate",
            FeedOutcome::Late { .. } => "late",
            FeedOutcome::Overflow { .. } => "overflow",
            FeedOutcome::ForeignPayload => "foreign_payload",
            FeedOutcome::ForeignSsrc => "foreign_ssrc",
        }
    }
}

/// 一次 fill_block 的结果状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockStatus {
    /// 输出一整块（帧交错；映射后的 RTP 声道有值，其余声道为 0）。
    Filled,
    /// 尚未锚定/未达到预填水位：整块静音，播放游标不前进。
    Warmup,
    /// 已开始播放但数据不足：块内**实际可用媒体 + 静音补齐**，媒体游标只前进实际可用帧。
    ///
    /// 输出时间轴照常前进一块（调用方按声卡时钟取块），缺失部分为静音；媒体时间轴不会被
    /// 推前（旧语义是「整块静音 + 游标前进一整块」，会把还没到达的媒体永久烧掉）。见模块
    /// 文档「欠载：媒体时间轴与输出时间轴解耦」。
    Underrun,
    /// 输出缓冲长度不是 block_frames × output_channels：写入整块静音，不 panic。
    WrongOutputLength {
        /// 期望样本数。
        expected: usize,
        /// 实际样本数。
        actual: usize,
    },
}

impl BlockStatus {
    /// 稳定状态名（证据/日志用）。
    pub const fn name(self) -> &'static str {
        match self {
            BlockStatus::Filled => "filled",
            BlockStatus::Warmup => "warmup",
            BlockStatus::Underrun => "underrun",
            BlockStatus::WrongOutputLength { .. } => "wrong_output_length",
        }
    }
}

/// 一次 fill_block 的返回值：状态 + 块内有效帧数 + 累积统计快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockOutcome {
    /// 本块状态。
    pub status: BlockStatus,
    /// 本块写出的**媒体**帧数（Filled = block_frames；Warmup = 0；Underrun = 实际可用帧，
    /// 其余被静音补齐）。
    ///
    /// 口径：`frames + silence_frames = block_frames`（Warmup 除外，它整块静音且不算欠载）。
    /// **ASRC 路径（T347）例外**：那一块输出恒为 block_frames 帧、输入为 `input_frames_next()`
    /// 帧，这三项按**喂进重采样器的媒体帧域**报，所以和是 `input_frames_next()`（与
    /// block_frames 只差重采样比率的 ppm 级）。
    pub frames: usize,
    /// 本块用静音输出的帧数（Warmup = block_frames；Filled/Underrun = block_frames − 媒体帧）。
    ///
    /// 其中一部分是「已确认丢失空洞的等长补位」（见 `concealed_frames`），其余是欠载补齐
    /// （真的没到）。ASRC 路径按喂进重采样器的帧计（见 `frames`）。
    pub silence_frames: usize,
    /// 本块静音里属于**已确认丢失空洞**的帧数（0 = 没有丢包空洞经过本块）。
    ///
    /// 口径：`concealed_frames <= silence_frames`。丢多少补多少 ⇒ 时间轴对齐、缓冲水位不变；
    /// 累计值见 [Aes67InputStats::hole_concealed_frames]，不改变
    /// [Aes67InputStats::media_credit_frames]。ASRC 路径（T347）同口径，按喂进重采样器的帧计。
    pub concealed_frames: usize,
    /// 累积统计快照（含 jitter_fill 当前水位；Copy，不分配）。
    pub stats: Aes67InputStats,
}

/// ASRC 状态快照（Copy/Eq；ppm 取整到 i32，方便作为立即数进 JSON/日志）。
///
/// 与 `khaen_asrc::AsrcStatus` 一一对应，但用整数 ppm 保持 [Aes67InputStats] 的 `Eq`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AsrcInputStats {
    /// ASRC 是否有效启用（配置启用且未被 bypass）。
    pub enabled: bool,
    /// 当前施加的比率修正（ppm，整数化）。
    pub ratio_ppm: i32,
    /// 估计的稳态时钟偏差修正（ppm，= 控制器积分项，整数化）。
    pub ppm_estimate: i32,
    /// 抖动环 fill 快照（帧）。
    pub fill_frames: usize,
    /// 最近一次失败的错误名（无失败为 None）。
    pub last_error: Option<&'static str>,
}

impl From<AsrcStatus> for AsrcInputStats {
    fn from(status: AsrcStatus) -> Self {
        Self {
            enabled: status.enabled,
            ratio_ppm: status.ratio_ppm.round() as i32,
            ppm_estimate: status.ppm_estimate.round() as i32,
            fill_frames: status.fill_frames,
            last_error: status.last_error,
        }
    }
}

/// 自适应缓冲状态快照（进 status JSON 的 `input_buffers`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaptiveInputStats {
    /// `fixed` | `adaptive`
    pub mode: &'static str,
    /// `default` | `config`
    pub mode_source: &'static str,
    /// 当前目标延迟（帧）；fixed 时即构造期固定值。
    pub target_frames: u64,
    /// 是否仍在启动预热。
    pub starting: bool,
    /// 实际生效过的调整次数。
    pub adjustments: u64,
}

impl Default for AdaptiveInputStats {
    fn default() -> Self {
        Self {
            mode: "fixed",
            mode_source: "default",
            target_frames: 0,
            starting: false,
            adjustments: 0,
        }
    }
}

/// 最近调整记录的保存条数（[AdjustmentLogSnapshot] 最多给出这么多条）。
pub const ADJUSTMENT_HISTORY: usize = 16;

/// 本环没有 `not_due` 计数的原因（状态出口给 null + 这句话，不伪造数值）。
pub const NOT_DUE_ABSENT_REASON: &str =
    "the host production ring has no NotDue status: an adaptive setpoint change is absorbed by the ASRC ratio loop and never withholds a whole block, so a not_due counter has no data source on this path";

/// 本环没有 `skips` 计数的原因（状态出口给 null + 这句话，不伪造数值）。
pub const SKIPS_ABSENT_REASON: &str =
    "the host production ring never skips whole blocks: samples land at their absolute RTP frame index and the read cursor advances monotonically, so a skip counter has no data source on this path";

/// 一次自适应调整的可观测记录（Copy；RT 只写、任意线程只读）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdjustmentRecord {
    /// 调整前的目标延迟（帧）。
    pub before_frames: u64,
    /// 调整后的目标延迟（帧）。
    pub after_frames: u64,
    /// 三分类原因（[Reason]：Startup / Raise / Lower；rt-host 状态契约用它）。
    pub reason: Reason,
    /// 四分类原因（[AdaptiveCause]：underrun_raise / deficit_raise / drain_after_stable /
    /// floor_guard）；回答「为什么是这个目标值」。floor_guard 只出现在 last_decision
    /// （被拒绝的下调不是一次调整），其余三种都可能出现在记录里。
    pub cause: AdaptiveCause,
    /// 本次决策依据的缺口估计（帧）：抬升 = 迟到峰值推出的 needed；下调 = 最近窗口的 needed。
    pub deficit_frames: u64,
    /// 本次决策时的失败记忆（帧；0 = 还没有欠载证据）。
    pub floor_frames: u64,
    /// 决策发生的时刻（ns；与收包到达时刻同一个单调钟）。
    pub at_ns: u64,
}

/// 空槽占位（快照里未使用的尾部；Reader 只按 `len` 解释，不会把它当记录给出）。
const EMPTY_ADJUSTMENT: AdjustmentRecord = AdjustmentRecord {
    before_frames: 0,
    after_frames: 0,
    reason: Reason::Startup,
    cause: AdaptiveCause::from_code(0),
    deficit_frames: 0,
    floor_frames: 0,
    at_ns: 0,
};

/// 最近 ≤[ADJUSTMENT_HISTORY] 次调整的快照（Copy：不分配、不加锁；旧 → 新）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdjustmentLogSnapshot {
    entries: [AdjustmentRecord; ADJUSTMENT_HISTORY],
    len: usize,
}

impl AdjustmentLogSnapshot {
    /// 记录条数（0 = 一次调整都还没有）。
    pub fn len(&self) -> usize {
        self.len
    }

    /// 是否没有任何调整记录。
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 按时间顺序（旧 → 新）遍历。
    pub fn iter(&self) -> impl Iterator<Item = &AdjustmentRecord> {
        self.entries[..self.len].iter()
    }

    /// 按时间顺序（旧 → 新）的切片。
    pub fn as_slice(&self) -> &[AdjustmentRecord] {
        &self.entries[..self.len]
    }
}

/// 到达偏差探针的非消费快照（给状态出口用；**不消费窗口**）。
///
/// 语义：`min_ms/max_ms/samples` 是**自上次时间线重建**（换流/重锚）以来累计的到达偏差样本。
/// 为什么不按"当前窗口"：adaptive 模式下窗口每块都被控制器取走（`take_probe_window` 是
/// swap 语义），若这里也跟着清零，10 Hz 的状态出口几乎只能看到 1–2 个包；累计值对
/// "这条流抖了多少"仍然是事实，且读它不改变控制器的任何状态。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeWindowPeek {
    /// 窗口内最小偏差（毫秒；负 = 早到）。
    pub min_ms: f64,
    /// 窗口内最大偏差（毫秒；正 = 迟到）。
    pub max_ms: f64,
    /// 样本数（包数）。
    pub samples: u64,
}

/// 自适应缓冲的非 RT 快照（Copy：不分配、不加锁、不阻塞块线程）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdaptiveSnapshot {
    /// `fixed` | `adaptive`。
    pub mode: &'static str,
    /// `default` | `config`。
    pub mode_source: &'static str,
    /// 当前目标延迟（帧）；fixed 时即构造期固定值。
    pub target_frames: u64,
    /// 是否仍在启动预热（false = 控制器已进入 Running/Steady）。
    pub starting: bool,
    /// 已经生效的调整次数（一次调整 = 一次可听事件）。
    pub adjustments: u64,
    /// 到达偏差探针的累计快照；没有样本为 `None`（不是 0）。
    pub probe: Option<ProbeWindowPeek>,
    /// 最近 ≤16 次调整（旧 → 新）。
    pub recent_adjustments: AdjustmentLogSnapshot,
    /// "最近一次调整是下调"期间发生的欠载块数（fixed 恒 0；本环真实数据来源）。
    ///
    /// 归因规则：一次 `Lower` 决策把标记置位，下一次任意决策把它清掉；期间每个欠载块
    /// 计数 +1。它不是"下调导致的欠载"的因果证明（本环里 setpoint 经 ASRC 比率环平滑，
    /// 不会直接丢块），只是"下调之后确实欠载了"这一可观测事实。
    pub underruns_after_decrease: u64,
    /// 失败记忆（帧）：允许下调的安全线下限 = 最近一次欠载证据时的目标 + 一块余量；
    /// 0 = 还没有欠载证据（下调只受"目标明显高于最近需求"约束）。
    pub floor_frames: u64,
    /// 最近一次欠载证据的时刻（ns；0 = 没有欠载，或调用方不给时钟）。
    pub last_underrun_at_ns: u64,
    /// 最近一次**决策**的原因（含被拒绝/被截住的；见 [AdaptiveDecision]）：
    /// "underrun_raise" / "deficit_raise" / "drain_after_stable" / "floor_guard" /
    /// "dwell_hold" / "stable_hold" / "needed_met" / "no_window" / "warming_up" /
    /// "capped_at_max" / "none"。回答「为什么现在是这个目标」。
    pub last_decision: &'static str,
    /// 缺口是否曾超过上限（停在上限，不静默）。
    pub capped: bool,
    /// 生效上限（帧）；fixed 模式为 0（无控制器）。
    pub max_frames: u64,
    /// 输入事件探针快照（T319）：关闭时 enabled == false 且 events 为空（不占体积）。
    pub input_probe: InputProbeSnapshot,
}

/// 单条调整记录的 seqlock 槽：`seq` 偶数 = 已写完（值 = 2 × (记录序号 + 1)），奇数 = 写入中。
#[derive(Debug)]
struct AdjustmentSlot {
    seq: AtomicU64,
    before_frames: AtomicU64,
    after_frames: AtomicU64,
    at_ns: AtomicU64,
    reason: AtomicU8,
    /// 四分类原因（[AdaptiveCause] 的 code）。
    cause: AtomicU8,
    /// 决策依据的缺口估计（帧）。
    deficit_frames: AtomicU64,
    /// 决策时的失败记忆（帧）。
    floor_frames: AtomicU64,
}

impl AdjustmentSlot {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            before_frames: AtomicU64::new(0),
            after_frames: AtomicU64::new(0),
            at_ns: AtomicU64::new(0),
            reason: AtomicU8::new(0),
            cause: AtomicU8::new(0),
            deficit_frames: AtomicU64::new(0),
            floor_frames: AtomicU64::new(0),
        }
    }
}

/// 最近 16 次调整的定长环（RT 唯一写；任意线程读；无锁、无分配）。
#[derive(Debug)]
struct AdjustmentRing {
    slots: [AdjustmentSlot; ADJUSTMENT_HISTORY],
    count: AtomicU64,
}

impl AdjustmentRing {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AdjustmentSlot::new()),
            count: AtomicU64::new(0),
        }
    }

    /// RT：发布一条记录（5 次 relaxed 写 + 1 次 release 写；无 CAS 循环）。
    fn record(&self, record: AdjustmentRecord) {
        let index = self.count.fetch_add(1, Ordering::Relaxed);
        let slot = &self.slots[(index % ADJUSTMENT_HISTORY as u64) as usize];
        let seq = index.wrapping_add(1).wrapping_mul(2);
        slot.seq.store(seq.wrapping_sub(1), Ordering::Relaxed);
        slot.before_frames
            .store(record.before_frames, Ordering::Relaxed);
        slot.after_frames
            .store(record.after_frames, Ordering::Relaxed);
        slot.at_ns.store(record.at_ns, Ordering::Relaxed);
        slot.reason
            .store(reason_code(record.reason), Ordering::Relaxed);
        slot.cause.store(record.cause.code(), Ordering::Relaxed);
        slot.deficit_frames
            .store(record.deficit_frames, Ordering::Relaxed);
        slot.floor_frames
            .store(record.floor_frames, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Release);
    }

    /// 任意线程：读最近 ≤16 条（旧 → 新）。正在被覆盖的那条会被跳过，不给出撕裂数值。
    ///
    /// `total` 由调用方先读一次再传进来：同一次快照里"累计次数"与"最近记录"必须来自
    /// 同一个总数，否则并发写会让记录条数短暂大于总次数（读侧看到不自洽的组合）。
    fn snapshot(&self, total: u64) -> AdjustmentLogSnapshot {
        let start = total.saturating_sub(ADJUSTMENT_HISTORY as u64);
        let mut entries = [EMPTY_ADJUSTMENT; ADJUSTMENT_HISTORY];
        let mut len = 0usize;
        for index in start..total {
            let position = (index % ADJUSTMENT_HISTORY as u64) as usize;
            let slot = &self.slots[position];
            let seq = slot.seq.load(Ordering::Acquire);
            // 空槽（0）/ 写入中（奇数）/ 已被更新的记录覆盖（seq 对不上）都跳过。
            if seq == 0 || !seq.is_multiple_of(2) || seq / 2 != index.wrapping_add(1) {
                continue;
            }
            let record = AdjustmentRecord {
                before_frames: slot.before_frames.load(Ordering::Relaxed),
                after_frames: slot.after_frames.load(Ordering::Relaxed),
                reason: reason_from_code(slot.reason.load(Ordering::Relaxed)),
                cause: AdaptiveCause::from_code(slot.cause.load(Ordering::Relaxed)),
                deficit_frames: slot.deficit_frames.load(Ordering::Relaxed),
                floor_frames: slot.floor_frames.load(Ordering::Relaxed),
                at_ns: slot.at_ns.load(Ordering::Relaxed),
            };
            if slot.seq.load(Ordering::Acquire) != seq {
                continue;
            }
            entries[len] = record;
            len += 1;
        }
        AdjustmentLogSnapshot { entries, len }
    }
}

/// 调整原因 → 单字节（0 = 无效；写者只会写 1..=3）。
fn reason_code(reason: Reason) -> u8 {
    match reason {
        Reason::Startup => 1,
        Reason::Raise => 2,
        Reason::Lower => 3,
    }
}

/// 单字节 → 调整原因（0/未知按 Startup 兜底，只可能出现在撕裂读里，正常路径不会命中）。
fn reason_from_code(code: u8) -> Reason {
    match code {
        2 => Reason::Raise,
        3 => Reason::Lower,
        _ => Reason::Startup,
    }
}

/// 自适应状态的无锁共享单元：RT 只写原子量，任意线程只读。
///
/// 为什么单独抽出来：rt-host 的块线程是 `Runtime`/`Aes67Input` 的唯一 owner，状态出口
/// 拿不到 `&mut Aes67Input`，也不允许阻塞块线程。这里全部是原子量 + **构造期预分配**的
/// 定长数组：首块之后不再分配；[AdaptiveSnapshotCell::snapshot] 是纯读，不分配、不加锁，
/// 可以与 `feed_packet_at` / `poll_adaptive_at` 并发调用。
///
/// 写者只有一个（持有 `Aes67Input` 的块线程），所以没有 CAS 循环；每条调整记录自带
/// seqlock，单次快照在写入过程中最多少给一条，不会给出撕裂的数值组合。
#[derive(Debug)]
pub struct AdaptiveSnapshotCell {
    /// `fixed` | `adaptive`（构造期固定，不可变）。
    mode: &'static str,
    /// `default` | `config`（构造期固定，不可变）。
    mode_source: &'static str,
    target_frames: AtomicU64,
    starting: AtomicBool,
    probe_min_ns: AtomicI64,
    probe_max_ns: AtomicI64,
    probe_samples: AtomicU64,
    adjustments: AdjustmentRing,
    underruns_after_decrease: AtomicU64,
    decrease_pending: AtomicBool,
    /// 失败记忆（帧；0 = 没有欠载证据）。
    floor_frames: AtomicU64,
    /// 最近一次欠载证据时刻（ns）。
    last_underrun_at_ns: AtomicU64,
    /// 最近一次决策（[AdaptiveDecision] 的单字节编码）。
    last_decision: AtomicU8,
    /// 缺口是否曾超过上限。
    capped: AtomicBool,
    /// 生效上限（帧；构造期写入，fixed 模式为 0）。
    max_frames: AtomicU64,
    /// 输入事件探针环（T319；`KHAEN_INPUT_PROBE=1` 才有，关闭时 None = 零分配）。
    ///
    /// 为什么放在这个单元里而不是 `Aes67Input` 里：状态文件由独立写盘线程渲染，拿不到
    /// `&mut Aes67Input`（块线程是唯一 owner）；这里全是原子量，可以在块线程写入的同时
    /// 被任意线程读快照，且在**构造期**一次分配。
    probe: Option<Box<InputProbeRing>>,
    /// `AsrcState` 事件的 1 s 限速：最近一次记录时刻（ns）；0 = 还没记过。
    probe_asrc_at_ns: AtomicU64,
}

impl AdaptiveSnapshotCell {
    /// 构造空快照单元（构造期一次；热路径不调用）。
    ///
    /// 探针关闭：不分配事件环（`probe = None`），热路径连原子操作都没有。
    pub fn new(
        mode: &'static str,
        mode_source: &'static str,
        target_frames: u64,
        starting: bool,
    ) -> Self {
        Self::new_with_probe(mode, mode_source, target_frames, starting, false)
    }

    /// 同 [Self::new]，但按开关决定是否**构造期一次**分配事件环（`probe = true` 才有）。
    pub fn new_with_probe(
        mode: &'static str,
        mode_source: &'static str,
        target_frames: u64,
        starting: bool,
        probe: bool,
    ) -> Self {
        Self {
            mode,
            mode_source,
            target_frames: AtomicU64::new(target_frames),
            starting: AtomicBool::new(starting),
            probe_min_ns: AtomicI64::new(i64::MAX),
            probe_max_ns: AtomicI64::new(i64::MIN),
            probe_samples: AtomicU64::new(0),
            adjustments: AdjustmentRing::new(),
            underruns_after_decrease: AtomicU64::new(0),
            decrease_pending: AtomicBool::new(false),
            floor_frames: AtomicU64::new(0),
            last_underrun_at_ns: AtomicU64::new(0),
            last_decision: AtomicU8::new(AdaptiveDecision::None.code()),
            capped: AtomicBool::new(false),
            max_frames: AtomicU64::new(0),
            probe: probe.then(|| Box::new(InputProbeRing::new())),
            probe_asrc_at_ns: AtomicU64::new(0),
        }
    }

    /// RT 热路径：记一个到达偏差样本（3 次原子操作，无分配、无锁）。
    #[inline]
    pub(crate) fn record_arrival(&self, deviation_ns: i64) {
        let ordering = Ordering::Relaxed;
        self.probe_min_ns.fetch_min(deviation_ns, ordering);
        self.probe_max_ns.fetch_max(deviation_ns, ordering);
        self.probe_samples.fetch_add(1, ordering);
    }

    /// 时间线重建（换流/重锚）：跨重建的到达偏差没有可比性，累计值清零。
    pub(crate) fn clear_probe(&self) {
        let ordering = Ordering::Relaxed;
        self.probe_min_ns.store(i64::MAX, ordering);
        self.probe_max_ns.store(i64::MIN, ordering);
        self.probe_samples.store(0, ordering);
    }

    /// 发布控制器的完整状态（每次自适应轮询后调用；7 次 relaxed 原子写，无锁无分配）。
    ///
    /// 为什么每次轮询都发：状态文件是 10 Hz 独立线程写的，它只读原子量；发布晚一拍就会
    /// 让人看到「目标已变、floor/原因还是旧的」的自相矛盾组合。
    pub(crate) fn publish_status(&self, status: &AdaptiveStatus) {
        let ordering = Ordering::Relaxed;
        self.target_frames.store(status.target_frames, ordering);
        self.starting.store(status.starting, ordering);
        self.floor_frames.store(status.floor_frames, ordering);
        self.last_underrun_at_ns
            .store(status.last_underrun_at_ns, ordering);
        self.last_decision
            .store(status.last_decision.code(), ordering);
        self.capped.store(status.capped, ordering);
        self.max_frames.store(status.max_frames, ordering);
    }

    /// 构造期写入生效上限（fixed 模式 0 = 无控制器）。
    pub(crate) fn set_max_frames(&self, max_frames: u64) {
        self.max_frames.store(max_frames, Ordering::Relaxed);
    }

    /// RT：记一次真正生效的调整（seqlock 写一条；同时维护"下调之后欠载"归因标记）。
    pub(crate) fn record_adjustment(&self, record: AdjustmentRecord) {
        self.adjustments.record(record);
        let pending = record.reason == Reason::Lower;
        self.decrease_pending.store(pending, Ordering::Relaxed);
    }

    /// RT：一个欠载块。只有"最近一次调整是下调"时才计入 `underruns_after_decrease`。
    #[inline]
    pub(crate) fn note_underrun(&self) {
        if self.decrease_pending.load(Ordering::Relaxed) {
            self.underruns_after_decrease
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 任意线程：读完整快照（纯读、不分配、不加锁）。
    pub fn snapshot(&self) -> AdaptiveSnapshot {
        // 计数只读一次：累计次数与最近记录必须同源，否则并发写会让两者短暂不自洽。
        let total = self.adjustments.count.load(Ordering::Relaxed);
        AdaptiveSnapshot {
            mode: self.mode,
            mode_source: self.mode_source,
            target_frames: self.target_frames.load(Ordering::Relaxed),
            starting: self.starting.load(Ordering::Relaxed),
            adjustments: total,
            probe: self.peek_probe(),
            recent_adjustments: self.adjustments.snapshot(total),
            underruns_after_decrease: self.underruns_after_decrease.load(Ordering::Relaxed),
            floor_frames: self.floor_frames.load(Ordering::Relaxed),
            last_underrun_at_ns: self.last_underrun_at_ns.load(Ordering::Relaxed),
            last_decision: AdaptiveDecision::from_code(self.last_decision.load(Ordering::Relaxed))
                .as_str(),
            capped: self.capped.load(Ordering::Relaxed),
            max_frames: self.max_frames.load(Ordering::Relaxed),
            input_probe: self.probe_snapshot(),
        }
    }

    /// 任意线程：探针累计快照（不消费窗口；没有样本返回 `None`）。
    pub fn peek_probe(&self) -> Option<ProbeWindowPeek> {
        let samples = self.probe_samples.load(Ordering::Relaxed);
        let min_ns = self.probe_min_ns.load(Ordering::Relaxed);
        let max_ns = self.probe_max_ns.load(Ordering::Relaxed);
        if samples == 0 || min_ns == i64::MAX || max_ns == i64::MIN {
            return None;
        }
        Some(ProbeWindowPeek {
            min_ms: min_ns as f64 / 1_000_000.0,
            max_ms: max_ns as f64 / 1_000_000.0,
            samples,
        })
    }

    /// 任意线程：自上次时间线重建以来的**累计最大迟到**（ns；None = 还没有样本）。
    ///
    /// 控制器抬升用它兜住「偶尔出现一次、单轮询窗口里只出现一瞬」的迟到尖峰：
    /// 设备实测最大迟到 7.374 ms 约 8 分钟一次，而块级轮询窗口只覆盖几毫秒。
    /// 它只读探针的累计 max（时间线重建时由 clear_probe 清零），不改控制器任何状态。
    pub fn probe_peak_ns(&self) -> Option<i64> {
        if self.probe_samples.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let peak = self.probe_max_ns.load(Ordering::Relaxed);
        if peak == i64::MIN {
            None
        } else {
            Some(peak)
        }
    }

    /// 任意线程：已经生效的调整次数。
    pub fn adjustments(&self) -> u64 {
        self.adjustments.count.load(Ordering::Relaxed)
    }

    /// 任意线程：最近 ≤16 次调整（旧 → 新）。
    pub fn recent_adjustments(&self) -> AdjustmentLogSnapshot {
        let total = self.adjustments.count.load(Ordering::Relaxed);
        self.adjustments.snapshot(total)
    }

    /// 任意线程："最近一次下调"期间发生的欠载块数。
    pub fn underruns_after_decrease(&self) -> u64 {
        self.underruns_after_decrease.load(Ordering::Relaxed)
    }

    /// 输入事件探针是否开启（构造期固定）。
    pub fn probe_enabled(&self) -> bool {
        self.probe.is_some()
    }

    /// RT 热路径：发布一条探针记录（一次 seqlock 发布；关闭时什么都不做）。
    ///
    /// 调用方通常已用 `Aes67Input::input_probe`（普通 bool）挡过一次分支，这里再兜一次是
    /// 为了让"关闭时零写入"成为结构保证而不是调用点约定。
    #[inline]
    pub(crate) fn record_probe(&self, event: ProbeEvent) {
        if let Some(ring) = self.probe.as_ref() {
            ring.record(event);
        }
    }

    /// RT：`AsrcState` 事件限速（每秒最多一条）。`at_ns == 0`（没有时钟）不记。
    #[inline]
    pub(crate) fn probe_asrc_due(&self, at_ns: u64) -> bool {
        if at_ns == 0 || self.probe.is_none() {
            return false;
        }
        let last = self.probe_asrc_at_ns.load(Ordering::Relaxed);
        if last != 0 && at_ns.saturating_sub(last) < 1_000_000_000 {
            return false;
        }
        self.probe_asrc_at_ns.store(at_ns, Ordering::Relaxed);
        true
    }

    /// 任意线程：探针快照（关闭时 enabled == false、events 为空；纯读、不分配、不加锁）。
    pub fn probe_snapshot(&self) -> InputProbeSnapshot {
        match self.probe.as_ref() {
            Some(ring) => InputProbeSnapshot {
                enabled: true,
                dropped: ring.dropped(),
                events: ring.snapshot(),
            },
            None => InputProbeSnapshot::default(),
        }
    }
}

impl Default for AdaptiveSnapshotCell {
    fn default() -> Self {
        Self::new("fixed", "default", 0, false)
    }
}

/// 抖动环工作模式（状态出口字段）。
///
/// 为什么先立字段：将来若做「检测到深度重排就临时放大环」，延迟会随之变大；外部对时间点
/// 必须能看出这中间发生过模式切换与放大倍数，否则会把"环变大"误判成"延迟变了"。
/// 本任务**不实现**放大（不拿延迟换指标），所以恒为 [RingMode::Normal] / 100%。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RingMode {
    /// 正常：容量 = 配置推导值（倍数 100%）。
    #[default]
    Normal,
    /// 重排放大：容量按倍数放大（**未实现**，仅保留枚举与状态字段）。
    ReorderBoost,
}

impl RingMode {
    /// 稳定名字（JSON/证据用）。
    pub const fn name(self) -> &'static str {
        match self {
            RingMode::Normal => "normal",
            RingMode::ReorderBoost => "reorder_boost",
        }
    }
}

/// AES67 输入累积统计（Copy 快照；jitter_fill/ssrc/asrc 是快照值，其余为累计值）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Aes67InputStats {
    /// 收到并通过 RTP 头解析的包数（含 foreign/duplicate/late/overflow；不含解析失败）。
    pub packets: u64,
    /// 写入抖动环的媒体帧数。
    pub frames_received: u64,
    /// 通过 fill_block 输出的**媒体**帧数（不含静音补位；欠载块里实际输出的那部分也计入）。
    ///
    /// 帧守恒：`frames_filled + jitter_fill == frames_received`（没有 late/overflow 丢帧时）。
    pub frames_filled: u64,
    /// 按序号缺口估算的丢包数（乱序补齐时回退；超过跟踪窗口的缺口只增不减）。
    pub lost: u64,
    /// 过期丢弃的包数。
    pub late: u64,
    /// 播放游标超前触发的时间线重锚次数（连续 late 的自愈；不是丢包）。
    pub reanchors: u64,
    /// 前向时间戳跳变触发的「跟到最新时间」重锚次数（丢弃环内旧数据，不丢后续流）。
    pub future_reanchors: u64,
    /// 「写游标之前、但仍在环内且未被读消费」的包被接受写入的次数（T322 重排吸收）。
    ///
    /// 与 `late` 互斥：这类包的数据还在环里、播放游标也没读过，补写只是填洞，
    /// 不重建时间线、不增加延迟；真正的 late（已被消费）照旧丢弃并计入 `late`。
    pub write_behind_accepted: u64,
    /// 观测到的最大「序号后退深度」（**包数** = 当前最高序号 − 本包序号；0 = 从未后退）。
    ///
    /// 只有包数不好跨配置比较（ptime 可能变）；媒体时间口径见 `reorder_depth_max_ms`。
    /// 这只影响观测，不参与任何判定（判定只看帧区间是否在环内且未被消费）。
    pub reorder_depth_max_pkts: u64,
    /// 观测到的最大后退深度的**媒体时间**（毫秒 = 后退帧数 × 1000 / sample_rate）。
    ///
    /// 为什么用帧数换算：包数与 ptime 两层都可能变（ptime、声道数），只有帧 → 毫秒
    /// 是配置无关的。N150 实测一次后退 43 包 × 2 ms = 86 ms。
    pub reorder_depth_max_ms: u64,
    /// 「写回吸收窗口」**上限**（毫秒）= min(环剩余容量, 读游标滞后) × 1000 / sample_rate。
    ///
    /// 口径（与发送端对齐）：
    /// - 只有**还没被读游标消费的帧**能写回，上限是读游标滞后 (written_upto − read_frame)；
    /// - 写回还需要环里有剩余余量 (capacity − 滞后)：满环时窗口为 0。
    ///
    /// 这个值是**上限**，只随环容量/播放延迟变化——两者都要用户点头才允许改，本任务不调。
    pub write_behind_window_ms: u64,
    /// 当前播放延迟（毫秒）= 读游标滞后 = (written_upto − read_frame) × 1000 / sample_rate。
    ///
    /// 这是**已经付掉的延迟成本**；要和 `reorder_absorbed_ms` 一起读才知道"值不值"
    /// （付 20 ms 吸收 20 ms = 理想，付 20 ms 只吸收 5 ms = 实现只吃到四分之一）。
    pub read_cursor_lag_ms: u64,
    /// 累计实际吸收的乱序量（毫秒）：每个被写回接受的重排包按「写游标 − 包起点」帧数累加。
    pub reorder_absorbed_ms: u64,
    /// 抖动环工作模式（当前恒 `normal`；`reorder_boost` 为将来的自适应放大预留）。
    pub ring_mode: RingMode,
    /// 抖动环容量的放大倍数（百分数；100 = 未放大）——外部对时间点必须能看出"环被放大了"。
    pub ring_capacity_factor_percent: u32,
    /// 按序号缺口估算的丢包数（**序号层**口径；与 socket 层的 `lost_socket` 分开）。
    ///
    /// 与 `lost` 同值：`lost` 保留是为了不破坏既有读方，新读方用这个显式名字。
    pub lost_sequence: u64,
    /// 会话序号：每次**时间线重建**（换 SSRC / 时间戳跳变 / 重锚）+1，首包锚定为 0。
    ///
    /// 为什么要它：累计计数（packets/lost/reanchors…）跨会话不可当连续值读——上游发送端
    /// 的 packets/bursts 在会话重建时归零，我们这边同理。消费方按 `session_index` 切分窗口，
    /// 或在 `session_started_unix_ms` 变化时丢弃跨会话增量。
    pub session_index: u32,
    /// 本会话起点（Unix 毫秒墙钟；0 = 还没有首包/未知）。与事件里的 `at_unix_ms` 同基准。
    pub session_started_unix_ms: u64,
    /// 欠载块数（每次 fill_block 环内连续可用帧不足一块即 +1；**按块**计数，语义不变）。
    ///
    /// T343 之后欠载块不再整块静音：块内先放实际可用媒体、其余静音补齐。ASRC 路径（T347）
    /// 同口径：只有「重采样器要的 `input_frames_next()` 帧里真有没到的帧」才计一次。
    pub underruns: u64,
    /// 输出里**没有真实媒体**的帧数（累计；预填暖机块不计）：欠载补齐 + 丢包空洞的等长补位。
    ///
    /// 注意（T-PLC）：丢包空洞那部分现在由 [Aes67InputStats::plc_concealed_frames] 的衰减尾巴
    /// 填（不是数字 0），但**计数口径一个字没改** —— 它数的始终是「本块没有真实媒体的帧」，
    /// 所以下面那条差式、以及与 hole_concealed_frames 的减法都照旧。
    ///
    /// 口径：`silence_inserted_frames = Σ(块长 − 本块媒体帧)`。它与
    /// [Aes67InputStats::hole_concealed_frames] 的差 = **真的没到**（欠载）造成的静音；
    /// 现场两者一起读就能分开「网络丢包（该补）」与「缓冲不够（该加延迟）」。
    /// ASRC 路径（T347）按**喂进重采样器的帧**计（块长 = `input_frames_next()`）——输出块恒为
    /// block_frames，两者只差重采样比率的 ppm 级，因此这条差式在两条路径上同一个读法。
    pub silence_inserted_frames: u64,
    /// 已确认丢失空洞的**等长补位**帧数（累计；属于 `silence_inserted_frames` 的一部分）。
    ///
    /// 判定：空洞之后已写入的媒体 ≥ 一块（`written_max − read_frame >= block_frames`），才认为
    /// 卡住的不是「还在路上」而是「真的丢了」；洞长由「下一个有效帧 − 游标」精确给出。
    /// 丢多少补多少 ⇒ 媒体时间轴与输出时间轴一起走过这段，缓冲水位/延迟不变、也不产生 late。
    /// 补位的**内容**自 T-PLC 起不再是数字 0，而是 PLC 衰减尾巴 + 出洞交叉淡化（见模块文档
    /// 「丢包补位：PLC」）；本字段只数**帧数**，与内容无关。
    pub hole_concealed_frames: u64,
    /// 预填阶段跨过的已确认丢失空洞帧数（累计；此时还没有输出，所以不产生静音）。
    ///
    /// 只在**开始出声之前**发生：不跨过的话连续水位会冻结在空洞处，预填门永远等不到干净的
    /// 一块媒体（启动即哑）。出声之后一律改用等长补位（内容 = PLC 衰减尾巴），不再跳过。
    pub hole_skipped_frames: u64,
    /// PLC 写入的**衰减尾巴**帧数（累计；只发生在已确认丢失的空洞上）。
    ///
    /// 与 [Aes67InputStats::hole_concealed_frames] 的关系：后者是「时间轴口径」的补位帧数
    /// （丢多少补多少），本字段是其中**真的被 PLC 衰减尾巴覆盖**的那部分（每个空洞
    /// ≤ [PLC_FADE_MS] 毫秒）。尾巴走完之后剩下的补位帧仍是数字 0（长空洞中间就是静音），
    /// 所以本字段 ≤ [Aes67InputStats::hole_concealed_frames]。
    pub plc_concealed_frames: u64,
    /// PLC 恢复淡入次数（累计）：每次从「补位区 / 静音区」回到媒体时 +1（重锚恢复也算一次）。
    ///
    /// 现场判据：它 ≈ 「被消掉的可听跳变边界数」。正常播放时应 ≈ 丢包次数（每个洞一次），
    /// 它不涨而丢包在涨，说明补位仍在硬切（改前就是这个状态：本字段恒 0）。
    pub plc_crossfades: u64,
    /// 媒体时间轴欠账（帧，**带符号快照**）：本会话内「输出时间轴已输出、媒体游标还没走到」
    /// 的净帧数。
    ///
    /// 口径：`media_credit_frames = Σ欠载补齐静音 − Σ环满滑动丢掉的帧`（本会话）。
    /// 等长补位（[Aes67InputStats::hole_concealed_frames]）**不**计入：补位让两条时间轴一起走，
    /// 相对位置不变。ASRC 路径（T347）同口径：只有「补 0 且没推进媒体游标」的帧算欠账。
    /// - `> 0` = 输出时间轴领先媒体时间轴（缺的媒体后来到了，环里多攒了同样多 = 多出的延迟）；
    /// - `= 0` = 两条时间轴对齐；
    /// - `< 0` = 媒体游标反而领先（丢了还没播的媒体，例如环满滑动）。
    ///
    /// 时间线重建（换流/重锚）会归零：`silence_inserted_frames`/`hole_*` 是累计事实
    /// （跨会话保留），本字段是**本会话净欠账**。
    pub media_credit_frames: i64,
    /// 抖动环窗口溢出丢弃的包数。
    pub overruns: u64,
    /// 重复序号包数。
    pub duplicates: u64,
    /// 乱序（旧序号）包数。
    pub out_of_order: u64,
    /// 畸形包数（RTP 解析失败或 payload 非整帧）。
    pub malformed: u64,
    /// payload type 不匹配而忽略的包数（含 SSRC 不符，见 `foreign_ssrc`）。
    pub foreign_payloads: u64,
    /// 其中 SSRC 不符（同组同端口上别的发送端）的包数。
    pub foreign_ssrc: u64,
    /// 快照：配置里期望的 SSRC（`None` = 不校验，`ssrc` 由首包学得）。
    pub expected_ssrc: Option<u32>,
    /// 时间戳大跳变触发的流重置次数。
    pub timestamp_jumps: u64,
    /// SSRC 变化触发的流重置次数。
    pub ssrc_changes: u64,
    /// 快照：当前抖动环内连续可播放帧数（水位 − 播放游标）。
    pub jitter_fill: usize,
    /// 快照：当前流 SSRC（尚未锚定时为 None）。
    pub ssrc: Option<u32>,
    /// 快照：ASRC 状态（未启用 ASRC 时为 None）。
    pub asrc: Option<AsrcInputStats>,
    /// ASRC 因失败自动 bypass 的次数（每次失败当块回退到原输入路径；fail-closed）。
    pub asrc_bypasses: u64,
    /// 快照：自适应缓冲状态（fixed 模式下 mode="fixed"）。
    pub adaptive: AdaptiveInputStats,
}

impl Aes67InputStats {
    /// SSRC 来源：配置钉住 `config`，否则是首包学来的 `learned`（未锚定时也是 learned）。
    pub const fn ssrc_source(&self) -> &'static str {
        match self.expected_ssrc {
            Some(_) => "config",
            None => "learned",
        }
    }
}

/// 到达形态 / 环低水位 / 星期 的可观测快照（T341；Copy，不分配）。
///
/// **为什么单独一个类型而不是往 [Aes67InputStats] 里加字段**：`Aes67InputStats` 被
/// `tests/aes67_input_arrival_probe.rs` 用作「带/不带到达时刻逐位一致」的判据（整结构比较），
/// 而这套指标按定义只在**给了到达时刻**的路径上有值；把它塞进同一个结构会让那条
/// 「不改行为」的守卫测试失去意义。状态出口（rt-host）单独取本快照即可。
///
/// 口径全部是**累计事实**：没有样本就是 0（`arrival_gap_samples == 0` 时不要读百分位），
/// 不知道墙钟就是 0（不编造时刻）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxGapStats {
    /// 到达间隔 p50 的保守上界（毫秒；见 [ArrivalGapSnapshot]）。
    pub arrival_gap_p50_ms: u64,
    /// 到达间隔 p95 的保守上界（毫秒）。
    pub arrival_gap_p95_ms: u64,
    /// 到达间隔 p99 的保守上界（毫秒）——判定「到达空洞是否远大于环容量」用它。
    pub arrival_gap_p99_ms: u64,
    /// 到达间隔的精确最大值（毫秒，向上取整）。
    pub arrival_gap_max_ms: u64,
    /// 到达间隔样本数（0 = 还没有样本）。
    pub arrival_gap_samples: u64,
    /// 抖动环占用的低水位（帧）：每次 fill_block 入口取**时间轴剩余帧**
    /// （`written_max - read_frame`，含已确认丢失、将由等长静音补上的空洞）的最小值。
    ///
    /// T343 起不再用「连续可用帧」：丢包留下的洞会被等长静音补上，不影响还能连续产出多少块；
    /// 只有 `written_max == read_frame`（时间轴上什么都没有）才是真的断粮。
    /// 0 = 某次取块时环里一帧都没有；初值 = 环容量（还没有任何采样，不是「一直满」）。
    pub ring_low_water_frames: u64,
    /// 星星期数：一次星期 = 环里**时间轴上没有任何帧**（`written_max == read_frame`）→
    /// 下一个包被接受。丢包留下的空洞不算星期（它会被等长静音补上）。
    pub starvation_windows: u64,
    /// 单次星期最长时长（毫秒）。
    pub starvation_max_ms: u64,
    /// 累计星期时长（毫秒）。
    pub starvation_total_ms: u64,
    /// 最近一次（已结束的）星期时长（毫秒）。
    pub starvation_last_ms: u64,
    /// 最近一次星期的起点（Unix 毫秒墙钟；0 = 探针/诊断关闭时没取时钟，未知）。
    pub gap_last_started_unix_ms: u64,
    /// 最近一次星期收尾突发里的包数（空洞结束后连续到达的包数，1 ms 窗口）。
    pub packets_after_gap: u32,
    /// 观测到的最大收尾突发包数。
    pub packets_after_gap_max: u32,
    /// 星期打开期间（含收尾突发）被判 late 的包数：一次空洞造成的连锁规模。
    pub late_drops_in_gap: u64,
    /// 一次游标前进的最大帧数（原路径 = 块长或「本块媒体 + 跨过的丢包空洞」；ASRC 路径 =
    /// 「本块媒体 + 跨过的丢包空洞」≤ `input_frames_next()`；环满滑动只记滑动量）。
    pub read_advance_max_frames: u64,
    /// 最近一次读游标前进的帧数。
    pub read_advance_last_frames: u64,
    /// 稳态（非重锚稳定窗内）观测到的最大序号后退深度（包数）= 真链路后退口径。
    pub reorder_depth_max_steady_pkts: u64,
    /// 重锚稳定窗（[REANCHOR_SETTLE_NS]）内观测到的最大序号后退深度（包数）。
    pub reorder_depth_max_after_reanchor_pkts: u64,
    /// 最近一次重锚把媒体时间轴挪动的帧数（绝对值；换流式重锚为 0）。
    pub reanchor_shift_last_frames: u64,
    /// 观测到的最大重锚位移（帧）。与 `reorder_depth_max_ms` 对照即可判定后者是不是伪影。
    pub reanchor_shift_max_frames: u64,
}

/// host 侧 ASRC 运行状态（构造期固定配置，运行期只更新内部状态）。
#[derive(Debug)]
struct AsrcState {
    /// 重采样器 + 控制器（crate khaen-asrc）。
    asrc: Asrc,
    /// 抖动环目标水位（帧）：prefill 门槛与控制器目标一致（构造期确定）。
    target_fill_frames: usize,
}

/// 星期（一次空洞 = 环里时间轴上一帧都没有 → 下一个包到达）的累计观测（T341）。
///
/// T343 起判据用 `written_max == read_frame`（见 [Aes67Input::note_ring_occupancy]）：
/// 一次丢包留下的空洞会被等长静音补上，不是饥饿。
///
/// 为什么要单独记账而不只靠事件环：事件环只有 32 条出口（且被每秒一条的 asrc_state 占掉），
/// 现场一次空洞会连带 underrun/block_stall/late_drop 若干条，几秒就把历史冲掉；这里是
/// **累计计数器**，不会因为事件环覆盖而丢失。所有字段都是纯数字，RT 侧只做加法。
#[derive(Clone, Copy, Debug, Default)]
struct StarvationTracker {
    /// 环空观测次数（= 星期数）。
    windows: u64,
    /// 当前是否有未结束的星期。
    open: bool,
    /// 当前星期打开的单调时刻（ns）。
    open_ns: u64,
    /// 当前星期打开时的墙钟毫秒（0 = 探针/诊断关闭时没取时钟，未知）。
    open_unix_ms: u64,
    /// 累计 / 最大 / 最近一次星期时长（ns）。
    total_ns: u64,
    max_ns: u64,
    last_ns: u64,
    /// 最近一次星期的起点墙钟毫秒（0 = 未知）。
    last_started_unix_ms: u64,
    /// 收尾突发记账：是否在记 / 已记包数 / 上一包到达时刻。
    burst_active: bool,
    burst_packets: u32,
    burst_last_ns: u64,
    /// 上一次收尾突发的包数 / 观测到的最大突发包数。
    last_burst_packets: u32,
    burst_max_packets: u32,
    /// 星期打开期间（含收尾突发）被判 late 的包数。
    late_in_gap: u64,
}

impl StarvationTracker {
    const fn new() -> Self {
        Self {
            windows: 0,
            open: false,
            open_ns: 0,
            open_unix_ms: 0,
            total_ns: 0,
            max_ns: 0,
            last_ns: 0,
            last_started_unix_ms: 0,
            burst_active: false,
            burst_packets: 0,
            burst_last_ns: 0,
            last_burst_packets: 0,
            burst_max_packets: 0,
            late_in_gap: 0,
        }
    }

    /// 环空：打开一个（已在计时就不重复开）。
    fn open_at(&mut self, now_ns: u64, open_unix_ms: u64) {
        self.finish_burst();
        if self.open {
            return;
        }
        self.open = true;
        self.open_ns = now_ns;
        self.open_unix_ms = open_unix_ms;
        self.windows = self.windows.saturating_add(1);
    }

    /// 空洞收尾：第一个被接受的包到达。开始记收尾突发的第 1 个包。
    fn close_at(&mut self, now_ns: u64) {
        if !self.open {
            return;
        }
        let elapsed = now_ns.saturating_sub(self.open_ns);
        self.open = false;
        self.last_ns = elapsed;
        self.last_started_unix_ms = self.open_unix_ms;
        self.total_ns = self.total_ns.saturating_add(elapsed);
        if elapsed > self.max_ns {
            self.max_ns = elapsed;
        }
        self.burst_active = true;
        self.burst_packets = 1;
        self.burst_last_ns = now_ns;
    }

    /// 收尾突发里的后续包：与上一包间隔 <= [GAP_BURST_NS] 才算同一批。
    fn note_burst_packet(&mut self, now_ns: u64) {
        if !self.burst_active {
            return;
        }
        if now_ns.saturating_sub(self.burst_last_ns) <= GAP_BURST_NS {
            self.burst_packets = self.burst_packets.saturating_add(1);
            self.burst_last_ns = now_ns;
        } else {
            self.finish_burst();
        }
    }

    /// 结束当前收尾突发并更新最大值。
    fn finish_burst(&mut self) {
        if !self.burst_active {
            return;
        }
        self.burst_active = false;
        self.last_burst_packets = self.burst_packets;
        if self.burst_packets > self.burst_max_packets {
            self.burst_max_packets = self.burst_packets;
        }
        self.burst_packets = 0;
    }

    /// 星期内/收尾突发内被判 late 的包数（一次空洞造成的连锁规模）。
    fn note_late(&mut self) {
        if self.open || self.burst_active {
            self.late_in_gap = self.late_in_gap.saturating_add(1);
        }
    }
}
// ---------------------------------------------------------------------------
// 丢包补位（PLC）：禁止硬跳
// ---------------------------------------------------------------------------

/// 一个输出帧的 PLC 处理方式（与声道无关：状态机每帧只推一次，各声道分别套用）。
#[derive(Clone, Copy, Debug)]
enum PlcFrame {
    /// 真实媒体且不在淡化窗内：原样通过。
    Media,
    /// 恢复淡入窗内的真实媒体：out = media·(1 − env) + last·env（env 从 1 降到 0）。
    Resume { env: f32 },
    /// 丢包空洞的衰减尾巴：out = base·env（env 从 1 降到 0，走完就是数字 0）。
    Conceal { env: f32 },
    /// 媒体真的还没到（欠载/暖机）：保持数字 0（fail-closed 口径），只更新连续性基准。
    Starved,
}

/// 丢包补位的状态机（构造期分配，运行期零分配）。
///
/// 设计取舍（为什么不是「零保持」「补静音」「直接跨过」）：
/// - **补 0**（改前口径）：空洞进出各一次 |Δx| ≈ 满幅的阶跃。现场 0.55% 丢包 ≈ 2.8 次/秒，
///   每次两个边界 ⇒ 可听跳变 ≈ 336 次/分钟 —— 正是「正常播放也滋啦滋啦」；
/// - **跨过洞口**（跳过缺失帧接着播）：等于白送洞长延迟，5 分钟仿真里 0.129% 丢包就把
///   环抽干（underruns 0 → 478），已否掉（见 T343）；
/// - **本方案**：空洞里写「空洞起点样本 × 半汉宁衰减」（不是 0，所以进洞没有台阶），
///   洞尾与恢复的媒体做同长度交叉淡化（出洞也没有台阶）。衰减尾巴长度 = [PLC_FADE_MS]。
///
/// 为什么尾巴的幅度基准是**进洞前的最后一个样本**（零阶保持）而不是线性外推/正弦外推：
/// 外推在 2 ms 洞上要么越界（满幅 1 kHz 的斜率 × 48 帧 ≈ 6 倍满幅，得再夹紧，夹紧本身
/// 又是新的非线性台阶），要么要估计频率（多一层数值风险与不稳定）；零阶保持 + 1 ms 衰减
/// 的残余能量落在 1 kHz 以内，判据（crates/host/tests/click_plc.rs）实测跳变 0 次。
///
/// 欠载/暖机（媒体真的还没到）**不写尾巴**：那是 fail-closed 口径，且 runtime 对非 Filled
/// 块整块 hard_mute（crates/host/src/runtime.rs:3060），写在里面也只会被丢掉；这里只维护
/// 连续性基准，并在**重锚**（[PlcState::fade_pending]）之后给恢复的媒体做淡入。
struct PlcState {
    /// 半汉宁包络表：env[k] = 0.5 + 0.5·cos(π·k/fade)，k ∈ [0, fade]（env[0] = 1，env[fade] = 0）。
    env: Vec<f32>,
    /// 每声道「最后实际写出的样本」= 下一个补位/恢复帧的连续性基准。
    last: Vec<f32>,
    /// 每声道「补位区起点冻结的样本」= 衰减尾巴的幅度基准（进补位区时从 last 冻结）。
    base: Vec<f32>,
    /// 是否正在补位区/静音区（下一帧非媒体即延续，媒体即结束）。
    in_gap: bool,
    /// 补位区内的帧序号（走到 fade 即停，此后 env = 0）。
    gap_pos: usize,
    /// 本次补位区里是否真的写过衰减尾巴（决定出洞是否要淡入）。
    gap_had_tail: bool,
    /// 恢复淡入的帧序号（Some = 正在从补位区/重锚淡入媒体）。
    resume_pos: Option<usize>,
    /// 恢复淡入的**淡出侧样本**：恢复开始那一刻的 last（冻结整段淡化，不跟着更新）。
    ///
    /// 为什么冻结而不是逐帧递归：递归写法 out = media·(1−env) + last·env 的一阶差分是
    /// (1−env)·(media − last)，在淡化前段（env≈1）反而给出**更大**的台阶；冻结后就是标准
    /// 交叉淡化，一阶差分 = Δmedia·(1−env) − Δenv·(冻结值 − media)，两项都被 1 ms 包络压住。
    resume_from: Vec<f32>,
    /// 重锚/换流之后的第一段媒体无条件淡入（此时中间可能没有任何补位帧）。
    fade_pending: bool,
    /// 累计：写入衰减尾巴的帧数（[Aes67InputStats::plc_concealed_frames]）。
    concealed_frames: u64,
    /// 累计：恢复淡入次数（[Aes67InputStats::plc_crossfades]）。
    crossfades: u64,
}

impl PlcState {
    /// 构造期一次算好包络表；channels = 每声道状态向量长度（取 RTP/输出声道的较大者）。
    fn new(sample_rate: u32, channels: usize) -> Self {
        let fade = fade_frames_for(sample_rate);
        let mut env = Vec::with_capacity(fade + 1);
        for index in 0..=fade {
            let phase = core::f32::consts::PI * (index as f32) / (fade as f32);
            env.push(0.5 + 0.5 * phase.cos());
        }
        Self {
            env,
            last: vec![0.0; channels],
            base: vec![0.0; channels],
            in_gap: false,
            gap_pos: 0,
            gap_had_tail: false,
            resume_pos: None,
            resume_from: vec![0.0; channels],
            fade_pending: false,
            concealed_frames: 0,
            crossfades: 0,
        }
    }

    /// 淡化长度（帧）= 包络表末项下标。
    fn fade_len(&self) -> usize {
        self.env.len().saturating_sub(1)
    }

    /// 开始一段恢复淡入：冻结淡出侧样本 = 上一帧实际写出的值（保证第一帧连续），计数 +1。
    fn begin_resume(&mut self) {
        self.resume_pos = Some(0);
        self.resume_from.copy_from_slice(&self.last);
        self.crossfades = self.crossfades.saturating_add(1);
    }

    /// 状态机推进一步。
    ///
    /// is_media = 这一帧是真实媒体（本块位图给出）；is_hole = 这一帧是**已确认丢失**的空洞
    /// （应当写衰减尾巴；欠载/暖机的静音帧不算）。
    fn step(&mut self, is_media: bool, is_hole: bool) -> PlcFrame {
        if is_media {
            if self.in_gap {
                self.in_gap = false;
                // 补位区 → 媒体的两种情况要淡入：
                //   1. 洞里写过尾巴（丢包空洞：从尾巴残留值淡入）；
                //   2. 刚刚重锚/换流（时间线断过：从旧时间线最后样本淡入）。
                // **欠载/暖机之后的恢复不在这层淡入**：恢复块必须逐位等于媒体是 runtime/tests
                // 层的契约（crates/host/tests/runtime.rs 用 assert_bits 断言逐位直通），在这一层
                // 压 1 ms 会把那条契约打掉；而 runtime/aes67_bus 不在本模块写范围（见模块文档
                // 「丢包补位：PLC」末尾的遗留清单）。
                if self.gap_had_tail || self.fade_pending {
                    self.begin_resume();
                }
            } else if self.fade_pending && self.resume_pos.is_none() {
                // 重锚之后预填门立刻达标（中间没有补位块）：第一段媒体也要淡入。
                self.begin_resume();
            }
            self.fade_pending = false;
            if let Some(position) = self.resume_pos {
                let fade_len = self.fade_len();
                let env = self.env[position.min(fade_len)];
                self.resume_pos = if position >= fade_len {
                    None
                } else {
                    Some(position + 1)
                };
                return PlcFrame::Resume { env };
            }
            return PlcFrame::Media;
        }
        // ---- 非媒体帧：进入/延续补位区（或数字静音区）----
        self.resume_pos = None;
        if !self.in_gap {
            self.in_gap = true;
            self.gap_pos = 0;
            self.gap_had_tail = false;
            // 尾巴的幅度基准 = 进洞前最后一个实际样本（零阶保持，见结构体文档）。
            self.base.copy_from_slice(&self.last);
        }
        let fade_len = self.fade_len();
        let env = self.env[self.gap_pos.min(fade_len)];
        if self.gap_pos < fade_len {
            self.gap_pos += 1;
        }
        if is_hole {
            self.gap_had_tail = true;
            PlcFrame::Conceal { env }
        } else {
            PlcFrame::Starved
        }
    }
}

/// PLC 淡化长度（帧）：[PLC_FADE_MS] 毫秒 @ sample_rate（至少 1 帧）。
fn fade_frames_for(sample_rate: u32) -> usize {
    let frames = u64::from(sample_rate.max(1)) * u64::from(PLC_FADE_MS) / 1_000;
    usize::try_from(frames).unwrap_or(usize::MAX).max(1)
}

/// 把位图 [from, from + count) 置 1（越界按位图长度截断）。
fn mark_bits(mask: &mut [u64], from: usize, count: usize) {
    let end = from.saturating_add(count).min(mask.len() * 64);
    for index in from..end {
        mask[index >> 6] |= 1u64 << (index & 63);
    }
}

/// ASRC 输入帧位置 → 输出帧位置（重采样比率是 ±500 ppm 级，取整误差远小于 1 ms 淡化窗）。
fn asrc_out_frame(position: usize, need: usize, block: usize) -> usize {
    if need == 0 {
        return 0;
    }
    position.saturating_mul(block) / need
}

/// AES67 定长块输入：RTP/L24 → 抖动环 → 按声道映射输出帧交错 f32 块。
///
/// 构造期一次性分配全部缓冲；运行期（[feed_packet](Self::feed_packet) /
/// [fill_block](Self::fill_block)）不分配、不加锁、不做 IO、不 panic。
pub struct Aes67Input {
    config: Aes67InputConfig,
    /// 抖动环容量（帧，2 的幂）。
    capacity: usize,
    /// 帧号取模掩码 = capacity - 1。
    mask: usize,
    /// 环样本区（帧交错，RTP 声道顺序；长度 = capacity × channels）。
    samples: Vec<f32>,
    /// 帧有效位图（word = frame/64；有效帧 = 已写入且播放游标未越过）。
    valid: Vec<u64>,
    /// 下一个待播放的绝对媒体帧号。
    read_frame: u64,
    /// 已连续写入的水位（绝对帧号；[read_frame, written_upto) 可整块播放）。
    written_upto: u64,
    /// 首块预填是否已完成（预填只做一次；欠载后不二次预填）。
    prefill_done: bool,
    /// 当前流 SSRC（None = 尚未收到任何包）。
    ssrc: Option<u32>,
    /// 锚点 RTP 时间戳（= 媒体帧 0）。
    ts0: u32,
    /// 上一包时间戳（跳变检测用；换流后为 None）。
    last_ts: Option<u32>,
    /// 到达偏差探针（RT 侧只写；窗口由非 RT 线程取走）。
    probe: LatencyProbe,
    /// 上一包的（到达时刻, RTP 时间戳），用于算相邻包的时间轴偏差。
    probe_last: Option<(u64, u32)>,
    /// 自适应延迟（**默认 disabled**；关闭时不取窗口、不决策、不写 setpoint）。
    adaptive: AdaptiveLatency,
    /// 自适应控制器的累计时间（ns）。无时钟调用方的兼容路径按块时长自己累计；
    /// 生产块路径用 [Self::poll_adaptive_at] 传入与收包到达时刻同一个单调钟的时刻。
    adaptive_elapsed_ns: u64,
    /// 自适应状态的无锁快照单元（RT 只写原子量，状态线程只读；构造期一次分配）。
    snapshot: Arc<AdaptiveSnapshotCell>,
    /// 本窗口内发生过流重启（reanchor）：跨重启的窗口必须作废，否则会造出假的巨大偏差。
    probe_restarted: bool,
    /// 最近接收序号（单调，用于丢包估算）。
    last_seq: Option<u16>,
    /// 序号缺口跟踪表（固定容量，乱序补齐时回退 lost）。
    missing: [u16; MISSING_TRACK_PACKETS],
    /// 缺口表当前条目数。
    missing_len: usize,
    /// 连续被判 late 的包数（连续 late 自愈用；接受/换流时清零）。
    late_streak: u32,
    /// 连续超前到窗口外的包数（前向时间戳跳变自愈用；接受/换流时清零）。
    future_streak: u32,
    /// 观测到的最大后退深度（**帧**）：`stats` 里换算成毫秒给状态出口。
    reorder_depth_max_frames: u64,
    /// 累计写回吸收的媒体量（**帧**）：`stats` 里换算成毫秒给状态出口。
    reorder_absorbed_frames: u64,
    /// 是否已经锚定过首包（区分"首包锚定"与"会话重建"，决定 session_index 是否 +1）。
    session_anchored: bool,
    /// 累积统计（jitter_fill/ssrc/asrc 在快照时填）。
    stats: Aes67InputStats,
    /// 可选 ASRC：None = KHAEN_ASRC=off；Some 时 fill_block 走重采样路径。
    asrc: Option<AsrcState>,
    /// 诊断开关（`KHAEN_FEED_TRACE=1`）：**构造期读一次**存 bool。
    ///
    /// 为什么不在 `feed_packet_at` / `fill_block` 里惰性查 env：那是 RT 路径，
    /// `std::env::var` 会分配 `String`，让"首次调用"分配（`tests/aes67_bus.rs` 与
    /// `tests/aes67_input.rs` 的零分配门禁会抓到）。代价：改环境变量要重建输入/重启进程。
    trace: bool,
    /// 输入事件探针开关（T319，`KHAEN_INPUT_PROBE=1`）：**构造期读一次**存 bool。
    ///
    /// 关闭时（默认）热路径只多这一次可预测的 bool 判断：零分配、零原子、零格式化。
    /// 开启时记录写进构造期已分配好的环（在 `snapshot` 单元里），不阻塞、不影响音频数据、
    /// 不影响 RT 时间预算（环满只 `dropped += 1`）。
    input_probe: bool,
    /// 探针开启时的“连续无数据块数”（只用于 `BlockStall` 事件；关闭时不更新）。
    probe_stall_blocks: u32,
    /// 到达间隔直方图（RT 只写原子；时间线重建时清空）。
    arrival_gaps: ArrivalGapHistogram,
    /// 星期（环空 → 下一个包被接受）的累计观测与收尾突发记账。
    starvation: StarvationTracker,
    /// 抖动环占用低水位（帧）：每次 fill_block 入口取 min（初值 = 环容量）。
    ring_low_water_frames: u64,
    /// 最近一次 fill 让读游标前进的帧数 / 观测到的最大值（含跨过的丢包空洞帧数）。
    read_advance_last_frames: u64,
    read_advance_max_frames: u64,
    /// 已写入的最高绝对媒体帧号（末帧 + 1；0 = 还没写过）。
    ///
    /// 为什么需要它：`written_upto` 是**连续**水位，遇到空洞就冻结；判断「卡住的是还没到
    /// 的包还是真丢了的洞」需要知道空洞之后有没有东西到过，所以单独记最高写入位置。
    written_max: u64,
    /// 本会话净媒体欠账（帧，带符号；见 [Aes67InputStats::media_credit_frames]）。
    media_credit_frames: i64,
    /// 最近一次时间线重建的单调时刻（ns；0 = 还没有重建过）。
    last_restart_ns: u64,
    /// 稳态 / 重锚稳定窗内的最大序号后退深度（包数）。
    reorder_depth_steady_pkts: u64,
    reorder_depth_after_reanchor_pkts: u64,
    /// 最近/最大重锚位移（帧，绝对值）。
    reanchor_shift_last_frames: u64,
    reanchor_shift_max_frames: u64,
    /// 丢包补位（PLC）状态机：让「媒体 ⇄ 补位」交界处不产生样本台阶（见模块文档与
    /// [PlcState]）。构造期分配，运行期只查表、乘加。
    plc: PlcState,
    /// 本块「输出帧是真实媒体」位图（PLC 用；长度 = ceil(block_frames / 64)，逐块清零）。
    plc_media: Vec<u64>,
    /// 本块「输出帧是已确认丢失空洞」位图（PLC 尾巴只写这些帧）。
    plc_hole: Vec<u64>,
    /// 测试用：下一次 fill_block 强制 ASRC 失败（验证自动 bypass 路径）。
    #[cfg(test)]
    asrc_fail_next: bool,
}

impl fmt::Debug for Aes67Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aes67Input")
            .field("config", &self.config)
            .field("capacity_frames", &self.capacity)
            .field("ssrc", &self.ssrc)
            .field("read_frame", &self.read_frame)
            .field("written_upto", &self.written_upto)
            .field("prefill_done", &self.prefill_done)
            .field("asrc", &self.asrc)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl Aes67Input {
    /// 新建输入：读 `KHAEN_ASRC=off|poly|sinc`（默认 off），校验配置并一次性分配
    /// 抖动环/位图/ASRC 缓冲（之后运行期不再分配）。
    pub fn new(config: Aes67InputConfig) -> Result<Self, InputError> {
        Self::new_with_asrc(config, asrc_interp_from_env()?)
    }

    /// 显式指定插值方式的新建（测试与需要绕过环境变量的接线用）。
    ///
    /// `interp = None` 等价于 `KHAEN_ASRC=off`（原路径，逐字节不变）。
    /// 探针开关按 `KHAEN_INPUT_PROBE` 读一次；要确定性开关用
    /// [`Self::new_with_asrc_and_probe`]（测试不碰进程环境变量）。
    pub fn new_with_asrc(
        config: Aes67InputConfig,
        interp: Option<Interpolation>,
    ) -> Result<Self, InputError> {
        Self::new_with_asrc_and_probe(config, interp, probe_enabled_from_env()?)
    }

    /// 默认 ASRC 策略 + 显式探针开关（总线用：一遍 env 读出开关，再逐流构造）。
    pub fn new_with_probe(config: Aes67InputConfig, probe: bool) -> Result<Self, InputError> {
        Self::new_with_asrc_and_probe(config, asrc_interp_from_env()?, probe)
    }

    /// 显式指定插值方式 + 探针开关的新建（测试/需要确定性行为的接线用）。
    ///
    /// `probe = false` 时**不分配**事件环，热路径零额外开销；`probe = true` 时构造期一次
    /// 分配 256 条记录的环，热路径只写预分配槽位。
    pub fn new_with_asrc_and_probe(
        config: Aes67InputConfig,
        interp: Option<Interpolation>,
        probe: bool,
    ) -> Result<Self, InputError> {
        config.validate()?;
        let capacity = config.capacity_frames()?;
        let asrc = match interp {
            None => None,
            Some(interp) => {
                let target_fill_frames = asrc_target_fill(&config, capacity);
                let mut asrc_config =
                    AsrcConfig::new(config.channels, config.block_frames, config.sample_rate);
                asrc_config.interp = interp;
                asrc_config.target_fill_frames = target_fill_frames;
                let asrc = Asrc::new(asrc_config).map_err(map_asrc_error)?;
                Some(AsrcState {
                    asrc,
                    target_fill_frames,
                })
            }
        };
        let channels = config.channels;
        let samples = vec![0.0f32; capacity * channels];
        let valid = vec![0u64; capacity / 64];
        // PLC：每声道状态向量的长度取「RTP 声道」与「输出声道」的较大者（原路径按输出声道
        // 索引、ASRC 恢复淡入在校准后的输出帧域，两者共用同一份状态长度）。
        let plc_channels = channels.max(config.output_channels);
        let plc = PlcState::new(config.sample_rate, plc_channels);
        let plc_mask_words = config.block_frames.div_ceil(64).max(1);
        // 自适应控制器在 `config` 被移进结构体之前构造好（否则借用已移走的值）。
        //
        // T340：驻留/300 s 下调/缺口一次到位/floor 记忆的判据全在
        // `crate::input_latency`（写范围是 host；aoip crate 的控制器不再参与生产环）。
        let adaptive_config = config.adaptive.then(|| {
            let mut adaptive =
                AdaptiveConfig::for_ring(config.block_frames as u64, capacity as u64);
            if config.adaptive_min_frames > 0 {
                // 下限至少一块、至多环上限的上限（超了由 bounds() 收敛到 max，不 panic）。
                let block = (config.block_frames as u64).max(1);
                adaptive.min_frames = config
                    .adaptive_min_frames
                    .max(block)
                    .min(adaptive.max_frames);
            }
            adaptive
        });
        let adaptive_ctl = match adaptive_config {
            Some(adaptive_config) => {
                AdaptiveLatency::enabled(adaptive_config, config.jitter_target_frames as u64)
            }
            None => AdaptiveLatency::disabled(),
        };
        // 快照单元在配置被移进结构体之前构造：状态出口（rt-host）拿到的 mode/target 初值
        // 就与 stats() 完全一致。
        let adaptive_status = adaptive_ctl.status(config.jitter_target_frames as u64);
        let snapshot = Arc::new(AdaptiveSnapshotCell::new_with_probe(
            adaptive_status.mode,
            adaptive_status.mode_source,
            adaptive_status.target_frames,
            adaptive_status.starting,
            probe,
        ));
        // 生效上限（fixed 模式 0 = 无控制器）：状态出口要能解释「为什么停在 512 而不是 1536」。
        snapshot.set_max_frames(adaptive_config.map_or(0, |config| config.max_frames));
        Ok(Self {
            config,
            capacity,
            mask: capacity - 1,
            samples,
            valid,
            read_frame: 0,
            written_upto: 0,
            prefill_done: false,
            ssrc: None,
            ts0: 0,
            last_ts: None,
            probe: LatencyProbe::new(),
            probe_last: None,
            adaptive: adaptive_ctl,
            adaptive_elapsed_ns: 0,
            snapshot,
            probe_restarted: false,
            last_seq: None,
            missing: [0u16; MISSING_TRACK_PACKETS],
            missing_len: 0,
            late_streak: 0,
            future_streak: 0,
            reorder_depth_max_frames: 0,
            reorder_absorbed_frames: 0,
            session_anchored: false,
            stats: Aes67InputStats::default(),
            asrc,
            // 诊断开关构造期读一次（RT 路径里不查 env、不分配）。
            trace: std::env::var(FEED_TRACE_ENV)
                .map(|value| value == "1")
                .unwrap_or(false),
            input_probe: probe,
            probe_stall_blocks: 0,
            arrival_gaps: ArrivalGapHistogram::new(),
            starvation: StarvationTracker::new(),
            ring_low_water_frames: capacity as u64,
            read_advance_last_frames: 0,
            read_advance_max_frames: 0,
            written_max: 0,
            media_credit_frames: 0,
            last_restart_ns: 0,
            reorder_depth_steady_pkts: 0,
            reorder_depth_after_reanchor_pkts: 0,
            reanchor_shift_last_frames: 0,
            reanchor_shift_max_frames: 0,
            plc,
            plc_media: vec![0u64; plc_mask_words],
            plc_hole: vec![0u64; plc_mask_words],
            #[cfg(test)]
            asrc_fail_next: false,
        })
    }

    /// 输入事件探针是否开启（构造期固定；块路径据此决定要不要读时钟）。
    pub fn probe_enabled(&self) -> bool {
        self.input_probe
    }

    /// 当前是否有效启用 ASRC（已构造且未被 bypass）。
    pub fn asrc_enabled(&self) -> bool {
        self.asrc
            .as_ref()
            .is_some_and(|state| !state.asrc.is_bypassed())
    }

    /// 诊断：内部游标快照（read_frame, written_upto, prefill_done）。
    pub fn cursor_state(&self) -> (u64, u64, bool) {
        (self.read_frame, self.written_upto, self.prefill_done)
    }

    /// ASRC 目标水位（帧）；未启用 ASRC 时为 None。
    pub fn asrc_target_fill_frames(&self) -> Option<usize> {
        self.asrc.as_ref().map(|state| state.target_fill_frames)
    }

    /// ASRC 重采样器的**配置型**输出群延迟（输出帧）。
    ///
    /// 只在 ASRC 当前有效启用（已构造且未被 bypass）时返回 `Some`；`KHAEN_ASRC=off`、
    /// 构造失败回退原路径、或运行期失败转 bypass 时返回 `None`。数值来自重采样器
    /// 构造参数（`Asrc::output_delay`），不是实测值；rt-host status 的 `latency` 对象
    /// 与 daemon 的延迟预算据此计算，不得当成测量结果。
    pub fn asrc_output_delay_frames(&self) -> Option<usize> {
        self.asrc
            .as_ref()
            .filter(|state| !state.asrc.is_bypassed())
            .map(|state| state.asrc.output_delay())
    }

    /// ASRC 的插值方式；未启用 ASRC 时为 None。
    pub fn asrc_interpolation(&self) -> Option<Interpolation> {
        self.asrc.as_ref().map(|state| state.asrc.config().interp)
    }

    /// ASRC 状态快照（未启用时为 None）。
    pub fn asrc_status(&self) -> Option<AsrcStatus> {
        self.asrc
            .as_ref()
            .map(|state| state.asrc.status(self.jitter_fill()))
    }

    /// 配置视图。
    pub fn config(&self) -> &Aes67InputConfig {
        &self.config
    }

    /// 抖动环容量（帧，2 的幂；诊断用）。
    pub fn capacity_frames(&self) -> usize {
        self.capacity
    }

    /// 每块样本数 = block_frames × output_channels（fill_block 的入参长度）。
    pub fn samples_per_block(&self) -> usize {
        self.config.block_frames * self.config.output_channels
    }

    /// 运行期改抖动环目标水位（帧）。**仅自适应路径调用；关闭时无人调用。**
    ///
    /// 语义边界：把 setpoint 交给 ASRC 的 PI 环，由它用变比平滑吃过去——
    /// 因此这条路径**不丢块、不跳帧**，与 `aoip::jitter` 的块边界调整完全不同。
    /// 调用方负责限速（每次 ≤1 ptime、间隔 ≥1 s、不叠加）。
    ///
    /// 没有 ASRC 的配置（`asrc` 为 None）时什么都不做：那种配置下水位由 prefill 决定。
    pub fn set_target_fill_frames(&mut self, frames: usize) {
        let block = self.config.block_frames;
        if let Some(state) = self.asrc.as_mut() {
            let max = self.capacity.saturating_sub(4 * block).max(block);
            let clamped = frames.clamp(block, max);
            state.target_fill_frames = clamped;
            state.asrc.set_target_fill_frames(clamped);
        }
    }

    /// 当前目标水位（帧）；没有 ASRC 时返回 `None`。自适应关闭时即构造期固定值。
    pub fn current_target_fill_frames(&self) -> Option<usize> {
        self.asrc.as_ref().map(|state| state.target_fill_frames)
    }

    /// 自适应延迟一次轮询：取窗口 → 限速决策 → 写 setpoint。
    ///
    /// **默认关闭时零成本**：先看 `is_enabled()`，关闭时连窗口都不取（窗口留给状态出口），
    /// 因此默认路径与今天逐样本一致。
    ///
    /// 时间基准：本方法用 `adaptive_elapsed_ns`（按 `block_ns` 累计）当"现在"，只适合
    /// 没有时钟的调用方（测试/离线）。生产块路径必须用 [Self::poll_adaptive_at]：它传入
    /// **与收包到达时刻同一个单调钟**的 ns，预热/冷却与调整记录的 `at_ns` 才是真实时间。
    pub fn poll_adaptive(&mut self, block_frames: u64, block_ns: u64) -> bool {
        self.adaptive_elapsed_ns = self.adaptive_elapsed_ns.saturating_add(block_ns);
        let now_ns = self.adaptive_elapsed_ns;
        self.poll_adaptive_inner(block_frames, block_ns, now_ns)
    }

    /// 带单调时钟时刻的轮询（**生产块路径用**）。
    ///
    /// `now_ns` 与 [Self::feed_packet_at] 的到达时刻必须是同一个钟、同一单位（ns）：
    /// 收包线程在 socket 收到包时取一次，块线程在轮询时取一次，两者可以互相比较。
    /// `now_ns == 0` 时退回 [Self::poll_adaptive] 的按块累计（无时钟调用方的兼容路径）。
    pub fn poll_adaptive_at(&mut self, block_frames: u64, block_ns: u64, now_ns: u64) -> bool {
        self.adaptive_elapsed_ns = self.adaptive_elapsed_ns.saturating_add(block_ns);
        let now_ns = if now_ns == 0 {
            self.adaptive_elapsed_ns
        } else {
            now_ns
        };
        self.poll_adaptive_inner(block_frames, block_ns, now_ns)
    }

    /// 轮询主体：一分两路，`poll_adaptive` 与 `poll_adaptive_at` 共用同一段决策代码。
    fn poll_adaptive_inner(&mut self, block_frames: u64, block_ns: u64, now_ns: u64) -> bool {
        if !self.adaptive.is_enabled() {
            return false;
        }
        // 走 take_probe_window 以继承「跨重启窗口作废」的保护。
        let window = self.take_probe_window();
        // 累计最大迟到（自上次时间线重建；时间线重建会 clear_probe）：抬升用它兜住
        // "单轮询窗口里只出现一瞬"的迟到尖峰。
        let cumulative_peak_ns = self.snapshot.probe_peak_ns();
        match self
            .adaptive
            .poll(window, cumulative_peak_ns, now_ns, block_frames, block_ns)
        {
            Some(decision) => {
                self.set_target_fill_frames(decision.target_frames as usize);
                self.snapshot.record_adjustment(AdjustmentRecord {
                    before_frames: decision.before_frames,
                    after_frames: decision.target_frames,
                    reason: decision.reason,
                    cause: decision.cause,
                    deficit_frames: decision.deficit_frames,
                    floor_frames: decision.floor_frames,
                    at_ns: decision.at_ns,
                });
                self.publish_adaptive_state();
                true
            }
            None => {
                // 预热结束/被拒绝的下调/被上限截住也要发布：状态出口必须如实反映
                // target/floor/last_decision，而不是只发布"目标变过"的那一拍。
                self.publish_adaptive_state();
                false
            }
        }
    }

    /// 把控制器的当前目标/预热状态发布到快照单元（fixed 模式下恒为构造期值）。
    fn publish_adaptive_state(&self) {
        let status = self
            .adaptive
            .status(self.config.jitter_target_frames as u64);
        self.snapshot.publish_status(&status);
    }

    /// 取走本窗口的到达偏差统计（**非 RT 线程**调用；热路径只写）。
    ///
    /// 偏差 = (本次到达 - 上次到达) - 按 RTP 时间戳差推算的理想时长：
    /// 正 = 迟到、负 = 早到。换流后的第一包不采样。
    pub fn take_probe_window(&mut self) -> Option<ProbeWindow> {
        if self.probe_restarted {
            // 跨流重启的窗口作废：重启会清环 + 重置锚点，把它当抖动会让控制器
            // 一路把 setpoint 抬到上限，而抬上去对重启毫无帮助。
            // 设备实测 92 分钟内 reanchor 134 次（≈41 s 一次），这条必须挡住。
            self.probe_restarted = false;
            let _ = self.probe.take_window(); // 清掉，避免残留到下一个窗口
            return None;
        }
        self.probe.take_window()
    }

    /// 时间轴上还剩多少帧（含已确认丢失、将由等长静音补上的空洞）= `written_max − read_frame`。
    ///
    /// 与 [Self::jitter_fill] 的区别：`jitter_fill` 是**连续可用媒体**（ASRC 控制器与状态出口
    /// 用它），本函数回答的是「还能按声卡时钟连续产出多少块」——丢包留下的洞不会让它变小，
    /// 因为洞会被等长静音补上。**现场判断「缓冲还剩多少」应该看这个数**（T343 起
    /// `ring_low_water_frames` 也用它）。
    pub fn timeline_fill(&self) -> u64 {
        self.written_max
            .saturating_sub(self.read_frame)
            .min(self.capacity as u64)
    }

    /// 当前抖动环内连续可播放帧数（水位 − 播放游标）。
    pub fn jitter_fill(&self) -> usize {
        self.written_upto
            .saturating_sub(self.read_frame)
            .min(self.capacity as u64) as usize
    }

    /// 累积统计快照（含当前 jitter_fill/ssrc/asrc；不分配、不阻塞）。
    pub fn stats(&self) -> Aes67InputStats {
        let mut stats = self.stats;
        let fill = self.jitter_fill();
        stats.jitter_fill = fill;
        // 帧 → 毫秒：只能用帧数与采样率（packet 数 × ptime 是两层近似，ptime/声道数一变就错）。
        let rate = u64::from(self.config.sample_rate.max(1));
        stats.reorder_depth_max_ms = self.reorder_depth_max_frames.saturating_mul(1_000) / rate;
        // 读游标滞后（帧 → ms）= 已付的播放延迟；写回吸收窗口 = min(环剩余容量, 滞后)。
        let lag_frames = u64::try_from(fill).unwrap_or(0);
        let free_frames = (self.capacity as u64).saturating_sub(lag_frames);
        stats.read_cursor_lag_ms = lag_frames.saturating_mul(1_000) / rate;
        stats.write_behind_window_ms = free_frames.min(lag_frames).saturating_mul(1_000) / rate;
        stats.reorder_absorbed_ms = self.reorder_absorbed_frames.saturating_mul(1_000) / rate;
        // 序号层丢弃显式命名（`lost` 保留兼容）。
        stats.lost_sequence = stats.lost;
        // T343：媒体/输出两条时间轴的解耦状态（累计量在 stats 里已经随 fill 累加，这里只需
        // 把本会话净欠账填进快照）。
        stats.media_credit_frames = self.media_credit_frames;
        // PLC（丢包补位）：尾巴帧数与恢复淡入次数（累计；改前恒 0 = 补位仍在硬切）。
        stats.plc_concealed_frames = self.plc.concealed_frames;
        stats.plc_crossfades = self.plc.crossfades;
        // 环模式：本版本不做自适应放大（不拿延迟换指标），恒 normal / 100%。
        stats.ring_mode = RingMode::Normal;
        stats.ring_capacity_factor_percent = 100;
        stats.ssrc = self.ssrc;
        stats.expected_ssrc = self.config.expected_ssrc;
        stats.asrc = self
            .asrc
            .as_ref()
            .map(|state| AsrcInputStats::from(state.asrc.status(fill)));
        let adaptive = self
            .adaptive
            .status(self.config.jitter_target_frames as u64);
        stats.adaptive = AdaptiveInputStats {
            mode: adaptive.mode,
            mode_source: adaptive.mode_source,
            target_frames: adaptive.target_frames,
            starting: adaptive.starting,
            adjustments: self.snapshot.adjustments(),
        };
        stats
    }

    /// 到达形态 / 环低水位 / 星期的累计快照（T341；`&self`，不分配、不加锁）。
    ///
    /// 与 [Self::stats] 分开的原因见 [RxGapStats]：这套指标只在给了到达时刻的路径上有值，
    /// 不能混进「带/不带到达时刻逐位一致」的那组统计里。
    pub fn rx_gap_stats(&self) -> RxGapStats {
        let gaps = self.arrival_gaps.snapshot();
        RxGapStats {
            arrival_gap_p50_ms: ArrivalGapSnapshot::us_to_ms_ceil(gaps.p50_us),
            arrival_gap_p95_ms: ArrivalGapSnapshot::us_to_ms_ceil(gaps.p95_us),
            arrival_gap_p99_ms: ArrivalGapSnapshot::us_to_ms_ceil(gaps.p99_us),
            arrival_gap_max_ms: ArrivalGapSnapshot::us_to_ms_ceil(gaps.max_us),
            arrival_gap_samples: gaps.samples,
            ring_low_water_frames: self.ring_low_water_frames.min(self.capacity as u64),
            starvation_windows: self.starvation.windows,
            starvation_max_ms: ns_to_ms_ceil(self.starvation.max_ns),
            starvation_total_ms: ns_to_ms_ceil(self.starvation.total_ns),
            starvation_last_ms: ns_to_ms_ceil(self.starvation.last_ns),
            gap_last_started_unix_ms: self.starvation.last_started_unix_ms,
            packets_after_gap: self.starvation.last_burst_packets,
            packets_after_gap_max: self.starvation.burst_max_packets,
            late_drops_in_gap: self.starvation.late_in_gap,
            read_advance_max_frames: self.read_advance_max_frames,
            read_advance_last_frames: self.read_advance_last_frames,
            reorder_depth_max_steady_pkts: self.reorder_depth_steady_pkts,
            reorder_depth_max_after_reanchor_pkts: self.reorder_depth_after_reanchor_pkts,
            reanchor_shift_last_frames: self.reanchor_shift_last_frames,
            reanchor_shift_max_frames: self.reanchor_shift_max_frames,
        }
    }

    // -----------------------------------------------------------------------
    // 非 RT 快照 API（给 rt-host / 状态出口用）
    // -----------------------------------------------------------------------

    /// 自适应缓冲的非 RT 快照：**不分配、不加锁、不阻塞块线程**。
    ///
    /// 与 [Self::stats] 的区别：这里额外给出探针累计窗口、最近 ≤16 次调整（含
    /// before/after/reason/at_ns）与"下调之后欠载"计数——都是 [Self::stats] 的
    /// `AdaptiveInputStats` 装不下的可观测事实。`&self` 即可调用，不需要 `&mut`。
    pub fn adaptive_snapshot(&self) -> AdaptiveSnapshot {
        self.snapshot.snapshot()
    }

    /// 共享快照单元（构造后 clone 给状态线程；RT 只写原子量，读侧不阻塞 RT）。
    ///
    /// rt-host 的块线程是 `Aes67Input` 的唯一 owner，状态线程拿不到 `&mut`；把
    /// `Arc<AdaptiveSnapshotCell>` clone 出去后，两边并发读/写不需要任何锁。
    pub fn adaptive_snapshot_cell(&self) -> &Arc<AdaptiveSnapshotCell> {
        &self.snapshot
    }

    /// 到达偏差探针的累计快照（**不消费窗口**；还没有样本返回 `None`）。
    pub fn peek_probe_window(&self) -> Option<ProbeWindowPeek> {
        self.snapshot.peek_probe()
    }

    /// 最近 ≤16 次调整（旧 → 新；不消费、不分配）。
    pub fn recent_adjustments(&self) -> AdjustmentLogSnapshot {
        self.snapshot.recent_adjustments()
    }

    /// "最近一次调整为下调"期间发生的欠载块数（fixed 模式恒 0）。
    pub fn underruns_after_decrease(&self) -> u64 {
        self.snapshot.underruns_after_decrease()
    }

    /// 当前是否启用了自适应（关闭时块路径连时钟都不读）。
    pub fn adaptive_enabled(&self) -> bool {
        self.adaptive.is_enabled()
    }

    /// 喂一个 UDP 载荷（完整 RTP 包）到抖动环。
    ///
    /// 按 RTP 时间戳（相对锚点）落到绝对媒体帧号；乱序包按时间戳就位。SSRC 变化/时间戳
    /// 大跳变会重置抖动环（旧流数据丢弃）并计数，绝不把旧流样本混进新流输出。
    ///
    /// 实时约束：不分配、不加锁、不做 IO、不 panic；错误经 Err/计数上报。
    pub fn feed_packet(&mut self, pkt: &[u8]) -> Result<FeedOutcome, InputError> {
        self.feed_packet_at(pkt, 0)
    }

    /// 同上，但带上**到达时刻**（`now_ns`，来自媒体时钟），用于测量到达偏差。
    ///
    /// `now_ns == 0` 时等价于 [`Self::feed_packet`]（不采样、不改变任何行为）。
    /// 偏差定义：`(本次到达 - 上次到达) - 按 RTP 时间戳差推算的理想时长`，
    /// 正 = 迟到、负 = 早到。换流后的第一包不采样（时间轴不连续）。
    pub fn feed_packet_at(&mut self, pkt: &[u8], now_ns: u64) -> Result<FeedOutcome, InputError> {
        let parsed = match parse_rtp(pkt) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.stats.malformed = self.stats.malformed.saturating_add(1);
                return Err(error);
            }
        };
        self.stats.packets = self.stats.packets.saturating_add(1);

        let header = parsed.header;
        if header.payload_type != self.config.payload_type {
            self.stats.foreign_payloads = self.stats.foreign_payloads.saturating_add(1);
            return Ok(FeedOutcome::ForeignPayload);
        }
        // 同组同端口多流：按 SSRC 分流。未知 SSRC 的包是别人的，不能触发重锚。
        if let Some(expected) = self.config.expected_ssrc {
            if header.ssrc != expected {
                self.stats.foreign_payloads = self.stats.foreign_payloads.saturating_add(1);
                self.stats.foreign_ssrc = self.stats.foreign_ssrc.saturating_add(1);
                return Ok(FeedOutcome::ForeignSsrc);
            }
        }
        let frames = match frames_in_payload(parsed.payload_len, self.config.channels) {
            Ok(frames) => frames,
            Err(error) => {
                self.stats.malformed = self.stats.malformed.saturating_add(1);
                return Err(error);
            }
        };

        // 到达偏差探针：只在调用方给了到达时刻、且仍是同一路流时采样。
        if now_ns != 0 && self.ssrc == Some(header.ssrc) {
            if let Some((last_now, last_ts)) = self.probe_last {
                let arrival_ns = now_ns.saturating_sub(last_now) as i128;
                let ts_step = header.timestamp.wrapping_sub(last_ts) as i32 as i128;
                let rate = i128::from(self.config.sample_rate);
                let ideal_ns = (ts_step * 1_000_000_000i128) / rate;
                let deviation = arrival_ns - ideal_ns;
                let deviation = deviation.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                self.probe.record(deviation);
                // T341：同一份到达时刻再落一次到达间隔直方图（每包一次原子自增）。
                self.arrival_gaps
                    .record_gap_ns(now_ns.saturating_sub(last_now));
                // 同一份样本再镜像到无锁快照单元：状态出口（rt-host）只能读它，
                // 读它不会消费控制器的窗口。
                self.snapshot.record_arrival(deviation);
            }
            self.probe_last = Some((now_ns, header.timestamp));
        }

        // 流选择：首包锚定；SSRC 变化/时间戳大跳变按新流重置（不把旧流样本混入）。
        //
        // prev_seq/prev_ts 是**本包处理前**的序号/时间戳：restart_stream 会把它们清掉，
        // 而重锚 trace（KHAEN_FEED_TRACE）必须能同时看到"换之前/换之后"两边的值。
        let prev_seq = self.last_seq;
        let prev_ts = self.last_ts;
        let mut restart = None;
        if let Some(current_ssrc) = self.ssrc {
            if current_ssrc != header.ssrc {
                self.stats.ssrc_changes = self.stats.ssrc_changes.saturating_add(1);
                self.trace_reanchor("ssrc_change", &header, None, prev_seq, prev_ts);
                self.restart_stream(header.ssrc, header.timestamp, now_ns);
                restart = Some(RestartKind::Ssrc);
            } else if let Some(last_ts) = self.last_ts {
                let step = Self::timestamp_step(last_ts, header.timestamp);
                let threshold = i64::from(self.config.sample_rate) * i64::from(TS_JUMP_RESET_SEC);
                if step.abs() > threshold {
                    self.stats.timestamp_jumps = self.stats.timestamp_jumps.saturating_add(1);
                    self.trace_reanchor("timestamp_jump", &header, None, prev_seq, prev_ts);
                    self.restart_stream(header.ssrc, header.timestamp, now_ns);
                    restart = Some(RestartKind::Timestamp);
                }
            }
        } else {
            self.restart_stream(header.ssrc, header.timestamp, now_ns);
        }

        // 重复序号先于连续 late 判定处理：重复旧包不能触发时间线重锚。
        if self.last_seq == Some(header.sequence) {
            self.stats.duplicates = self.stats.duplicates.saturating_add(1);
            return Ok(FeedOutcome::Duplicate);
        }

        // 连续 late 的自愈：播放游标已经明显跑过 RTP 时间戳时，继续丢包只会永久 late；
        // 连续 4 个这样的包后按本包重建时间线并接受它。小范围乱序（lead 不超过 4 块）
        // 仍按原 late 语义丢弃；单个重复/迟到的旧包不会把时间线拉回去。
        //
        // T322（重排吸收）：**写游标之前、但整包仍在环内且未被播放游标消费**的包不算 late，
        // 它们是"补洞"的包（见 [Self::is_write_behind]）——这类包不参与重锚连击，
        // 否则一次深度重排就会把还完好、还没被读过的数据连时间线一起扔掉。
        let offset_before = i64::from(header.timestamp.wrapping_sub(self.ts0) as i32);
        let frames_u64 = frames as u64;
        let write_behind = self.is_write_behind(offset_before, frames_u64);
        let threshold = self.late_reanchor_threshold();
        let late_lead = i128::from(self.read_frame) - i128::from(offset_before);
        if !write_behind && self.read_frame > threshold && late_lead > i128::from(threshold) {
            self.late_streak = self.late_streak.saturating_add(1);
            if self.late_streak >= LATE_REANCHOR_STREAK {
                self.trace_reanchor("late", &header, Some(offset_before), prev_seq, prev_ts);
                // 位移 = 播放游标跑在包前面多远（正 = 游标领先媒体时间轴）。
                self.note_reanchor_shift(
                    i64::try_from(self.read_frame).unwrap_or(i64::MAX) - offset_before,
                );
                if self.input_probe {
                    // 记录“为什么重锚”：游标超出了这个包多远、当时环里还有多少数据。
                    self.probe_event(ProbeEvent::Reanchor {
                        at_ns: now_ns,
                        trigger: ReanchorTrigger::Late,
                        seq: header.sequence,
                        frame_start: offset_before,
                        read: self.read_frame,
                        written: self.written_upto,
                        distance_to_write_cursor: self.distance_to_write_cursor(offset_before),
                        capacity: self.capacity as u64,
                        prev_seq,
                    });
                }
                self.stats.reanchors = self.stats.reanchors.saturating_add(1);
                self.restart_stream(header.ssrc, header.timestamp, now_ns);
                restart = Some(RestartKind::Late);
            }
        }
        self.last_ts = Some(header.timestamp);

        // 序号缺口估算：前向跳变登记缺口（lost += gap）；乱序补齐时回退 lost。
        match self.last_seq {
            None => self.last_seq = Some(header.sequence),
            Some(last_seq) => {
                let gap = i32::from(header.sequence.wrapping_sub(last_seq) as i16);
                if gap == 0 {
                    self.stats.duplicates = self.stats.duplicates.saturating_add(1);
                    return Ok(FeedOutcome::Duplicate);
                }
                if gap > 0 {
                    // 相邻序号 gap = 1 表示没有缺口；缺口数 = gap - 1。
                    self.note_missing(last_seq.wrapping_add(1), (gap - 1) as usize);
                    self.last_seq = Some(header.sequence);
                } else {
                    self.stats.out_of_order = self.stats.out_of_order.saturating_add(1);
                    // 后退深度：包数（当前最高序号 − 本包序号）与本包帧数换算出的媒体时间。
                    // 两者都记：包数方便和抓包对齐，帧数才能跨 ptime 换算成毫秒
                    // （N150 实测一次后退 43 包 × 2 ms ptime = 86 ms）。
                    let depth = u64::from(gap.unsigned_abs());
                    self.stats.reorder_depth_max_pkts =
                        self.stats.reorder_depth_max_pkts.max(depth);
                    self.reorder_depth_max_frames = self
                        .reorder_depth_max_frames
                        .max(depth.saturating_mul(frames_u64));
                    // T341：把「链路真实后退」与「重锚把 last_seq 重新锚定后被放大的后退」分开。
                    // 重锚后的跟随旧包，深度可以等于重锚位移（42-44 ms 的伪影来源）；
                    // 稳态深度才是抗乱序能力的口径。
                    if self.inside_reanchor_settle(now_ns) {
                        self.reorder_depth_after_reanchor_pkts =
                            self.reorder_depth_after_reanchor_pkts.max(depth);
                    } else {
                        self.reorder_depth_steady_pkts = self.reorder_depth_steady_pkts.max(depth);
                    }
                    let found = self.missing[..self.missing_len]
                        .iter()
                        .position(|&sequence| sequence == header.sequence);
                    if let Some(index) = found {
                        self.missing.copy_within(index + 1..self.missing_len, index);
                        self.missing_len -= 1;
                        self.stats.lost = self.stats.lost.saturating_sub(1);
                    }
                }
            }
        }

        // RTP 时间戳 → 绝对媒体帧号（负偏移 = 早于锚点的旧包）。
        let offset = i64::from(header.timestamp.wrapping_sub(self.ts0) as i32);
        if offset < 0 {
            self.stats.late = self.stats.late.saturating_add(1);
            self.note_late_drop();
            if self.input_probe {
                self.probe_event(ProbeEvent::LateDrop {
                    at_ns: now_ns,
                    seq: header.sequence,
                    frames: u32::try_from(frames).unwrap_or(u32::MAX),
                });
            }
            return Ok(FeedOutcome::Late { frames });
        }
        let mut frame_start = offset as u64;
        let read_frame = self.read_frame;
        let mut window_end = read_frame.saturating_add(self.capacity as u64);
        if frame_start < read_frame {
            // 整包过期：不写半包（避免覆盖已消费帧），与 aoip crate 的 late 语义一致。
            //
            // T322 边界（**解释性决定，需 lead 复核**）：跨播放游标的包（前半段已消费、
            // 后半段还没读）在这里仍按整包 late 丢弃 —— 只写"未消费尾巴"能多收回 1 个包，
            // 但要把滑环/窗口判定改成按尾巴计算，风险大于收益（1 包 = 48 帧 ≈ 1 ms）。
            // 本任务接受的写回只有一种：整包都落在 [read_frame, read_frame+capacity)。
            self.stats.late = self.stats.late.saturating_add(1);
            self.note_late_drop();
            if self.input_probe {
                self.probe_event(ProbeEvent::LateDrop {
                    at_ns: now_ns,
                    seq: header.sequence,
                    frames: u32::try_from(frames).unwrap_or(u32::MAX),
                });
            }
            return Ok(FeedOutcome::Late { frames });
        }
        // 环滑动：整包位置仍在窗口内、只是“尾部放不下”时，丢最旧帧让位（跟最新时间），
        // 绝不整包丢弃 —— 整包丢弃会冻结连续水位（written_upto），后续每个包都比它更远，
        // 于是连锁溢出，直到一次重锚把整环清空（2026-12-01 实测：184~639 次溢出/12 s）。
        if frame_start < window_end && frame_start.saturating_add(frames_u64) > window_end {
            let need = frame_start
                .saturating_add(frames_u64)
                .saturating_sub(window_end);
            if need <= frames_u64 && frame_start >= read_frame.saturating_add(need) {
                self.advance_read(need);
                self.note_read_advance(need);
                // 滑动丢掉的是「还没播的媒体」：媒体游标前进、输出没有前进 → 净欠账减少。
                self.media_credit_frames = self
                    .media_credit_frames
                    .saturating_sub(i64::try_from(need).unwrap_or(i64::MAX));
                // 滑动本身是数据损失，必须如实计数（overrun = 因环满而丢掉的帧所属的包），
                // 否则会掩盖漂移问题（对照测试要求：关闭 ASRC 且发送端偏快时必须能观测到损失）。
                self.stats.overruns = self.stats.overruns.saturating_add(1);
                if self.trace {
                    // 探针字段统一成"相对写游标的距离"，滑动丢掉的帧数只在这条 trace 里；
                    // 现场要算"这次滑了多少"就看这里（KHAEN_FEED_TRACE=1）。
                    eprintln!(
                        "khaen-overrun: kind=slide seq={} frame_start={} read={} written={} slide_frames={} capacity={}",
                        header.sequence, frame_start, read_frame, self.written_upto, need, self.capacity
                    );
                }
                if self.input_probe {
                    self.probe_event(ProbeEvent::Overrun {
                        at_ns: now_ns,
                        seq: header.sequence,
                        frame_start,
                        read: read_frame,
                        written: self.written_upto,
                        // 滑动丢掉的帧数 = need，但探针字段统一成"本包相对写游标的位置"
                        // （见 input_probe::ProbeEvent 的字段定义）；丢帧数由同一记录的
                        // frame_start/read/capacity 与 KHAEN_FEED_TRACE 的 overrun 行核对。
                        distance_to_write_cursor: self.distance_to_write_cursor(frame_start as i64),
                        capacity: self.capacity as u64,
                    });
                }
                window_end = self.read_frame.saturating_add(self.capacity as u64);
            }
        }

        if frame_start >= window_end || frame_start.saturating_add(frames_u64) > window_end {
            // 前向跳变的自愈（与 late_streak 对称）：包落在窗口之外且超出一个整环容量，
            // 就不是「环暂时满」，而是生产者时间轴跑到了前面 —— 只丢包不可能自愈
            // （生产者与游标同速前进，差值恒定）。连续 FUTURE_REANCHOR_STREAK 个这样的包后，
            // 丢掉环内旧数据、按本包时间戳重建时间线，并按新时间线接受这个包。
            // 只有「环里一帧都没有、而生产者时间轴跑到窗口外」才是时间轴跳变（真 wedge）。
            // 环里还有未消费数据时提前重锚会毁掉预填进度（预填门 = jitter 目标，环容量只比它
            // 多一个块）：连续流会在预填完成前把窗口写满，此时必须按"环满"丢弃、让预填走完。
            // 判据：新包位置与「已连续写入位置」之间出现一个容量以上的空洞 = 时间轴跳变
            // （中间那些帧永远没人补，继续丢包只会永久卡死）。环只是暂时满（包紧挨着
            // 已写入末尾）时按原「环满」语义丢弃，不影响预填/正常抖动。
            let gap = frame_start.saturating_sub(self.written_upto);
            if gap > self.capacity as u64 {
                self.future_streak = self.future_streak.saturating_add(1);
            } else {
                self.future_streak = 0;
            }
            if self.trace {
                eprintln!(
                    "khaen-feed-trace: seq={} frame_start={} read={} written={} cap={} ahead={} gap={} frames={}",
                    header.sequence,
                    frame_start,
                    read_frame,
                    self.written_upto,
                    self.capacity,
                    frame_start.saturating_sub(read_frame),
                    frame_start.saturating_sub(self.written_upto),
                    frames
                );
            }
            if self.future_streak <= 3 && self.trace {
                eprintln!(
                    "khaen-cycle: streak={} seq={} frame_start={} read={} written={} gap={} available={}",
                    self.future_streak,
                    header.sequence,
                    frame_start,
                    read_frame,
                    self.written_upto,
                    gap,
                    self.written_upto.saturating_sub(read_frame)
                );
            }
            if self.future_streak >= FUTURE_REANCHOR_STREAK {
                self.trace_reanchor(
                    "future",
                    &header,
                    Some(frame_start as i64),
                    prev_seq,
                    prev_ts,
                );
                // 位移 = 生产者时间轴跑到连续写游标前面多远。
                self.note_reanchor_shift(
                    i64::try_from(frame_start).unwrap_or(i64::MAX)
                        - i64::try_from(self.written_upto).unwrap_or(i64::MAX),
                );
                if self.input_probe {
                    self.probe_event(ProbeEvent::Reanchor {
                        at_ns: now_ns,
                        trigger: ReanchorTrigger::Future,
                        seq: header.sequence,
                        frame_start: frame_start as i64,
                        read: read_frame,
                        written: self.written_upto,
                        distance_to_write_cursor: self.distance_to_write_cursor(frame_start as i64),
                        capacity: self.capacity as u64,
                        prev_seq,
                    });
                }
                self.stats.future_reanchors = self.stats.future_reanchors.saturating_add(1);
                self.stats.reanchors = self.stats.reanchors.saturating_add(1);
                self.restart_stream(header.ssrc, header.timestamp, now_ns);
                restart = Some(RestartKind::Future);
                frame_start = 0;
            } else {
                self.stats.overruns = self.stats.overruns.saturating_add(1);
                if self.input_probe {
                    self.probe_event(ProbeEvent::Overrun {
                        at_ns: now_ns,
                        seq: header.sequence,
                        frame_start,
                        read: read_frame,
                        written: self.written_upto,
                        distance_to_write_cursor: self.distance_to_write_cursor(frame_start as i64),
                        capacity: self.capacity as u64,
                    });
                }
                return Ok(FeedOutcome::Overflow { frames });
            }
        }

        // 重排吸收计数（T322）：整包落在未消费区间、但在写游标之前 —— 只补洞，不重建时间线。
        // 走到这里的包要么 frame_start ≥ read_frame（未消费），要么已按 late 提前返回；
        // 所以 `frame_start < written_upto` 正好就是"写游标之前但未消费"这一类。
        if frame_start < self.written_upto {
            self.stats.write_behind_accepted = self.stats.write_behind_accepted.saturating_add(1);
            // 吸收量 = 这个包落在写游标之后的深度（媒体帧）：它本来会被当乱序丢掉。
            self.reorder_absorbed_frames = self
                .reorder_absorbed_frames
                .saturating_add(self.written_upto.saturating_sub(frame_start));
        }
        let payload = &pkt[parsed.payload_offset..parsed.payload_offset + parsed.payload_len];
        let channels = self.config.channels;
        let mask = self.mask;
        for frame in 0..frames {
            let absolute = frame_start + frame as u64;
            let position = (absolute & mask as u64) as usize;
            let destination = position * channels;
            let source = frame * channels * L24_SAMPLE_BYTES;
            for channel in 0..channels {
                let byte = source + channel * L24_SAMPLE_BYTES;
                self.samples[destination + channel] = decode_l24_sample(payload, byte);
            }
            self.set_valid(absolute);
        }
        self.stats.frames_received = self.stats.frames_received.saturating_add(frames_u64);
        // 最高写入位置（与连续水位不同：空洞之后的包也会推它）。
        let written_end = frame_start.saturating_add(frames_u64);
        if written_end > self.written_max {
            self.written_max = written_end;
        }
        self.late_streak = 0;
        self.future_streak = 0;
        self.advance_watermark();

        // T341：包真的进了环（写样本 + 推水位之后）——结束星期 / 推进收尾突发。
        self.note_packet_accepted(now_ns);

        Ok(match restart {
            Some(RestartKind::Ssrc) => FeedOutcome::Restarted { frames },
            Some(RestartKind::Timestamp) => FeedOutcome::TimestampJump { frames },
            Some(RestartKind::Late | RestartKind::Future) => FeedOutcome::Reanchored { frames },
            None => FeedOutcome::Accepted { frames },
        })
    }

    /// 输出一块帧交错 f32（长度 = block_frames × output_channels）。
    ///
    /// PLC：丢包空洞按 1 ms 衰减尾巴补位、出洞/重锚做交叉淡化，因此输出块在补位边界上没有
    /// 样本台阶（见模块文档「丢包补位：PLC」；计数见 plc_concealed_frames / plc_crossfades）。
    ///
    /// 按 channels_map 把 RTP 声道放到输出位置，未映射位置写 0。**输出恒为 block_frames 帧**：
    /// 欠载时先用实际可用媒体、其余静音补齐（T343：媒体游标只前进实际可用帧，不再因为
    /// 「块必须满」烧掉还没到达的媒体，见模块文档「欠载：媒体时间轴与输出时间轴解耦」）。
    ///
    /// 启用 ASRC 时走重采样路径（固定输出 block_frames 帧、输入帧数随比率变化）；T347 起这条
    /// 路径的输入块同样按「媒体 + 等长补位 + 补 0」拼装，媒体游标不越过还没到达的媒体。
    /// ASRC 处理失败时本块自动回退原路径并累计 asrc_bypasses（fail-closed 语义不变）。
    ///
    /// 实时约束：不分配、不加锁、不做 IO、不 panic。
    pub fn fill_block(&mut self, out: &mut [f32]) -> BlockOutcome {
        self.fill_block_at(out, 0, 0)
    }

    /// 同 [Self::fill_block]，但带上**块时刻**（`now_ns`，单调钟 ns）与**流下标**（`stream`）。
    ///
    /// 这两个参数只服务输入事件探针（T319）：探针关闭时它们不被读取，路径与
    /// [Self::fill_block] 等价（只多两次赋值）。`now_ns == 0` = 调用方没有时钟
    /// （事件记 `at_ns = 0`，不伪造时刻）；生产块路径由 `runtime` 在**探针开启时**
    /// 才读一次时钟，关闭时连 `Instant::now()` 都不调用。
    pub fn fill_block_at(&mut self, out: &mut [f32], now_ns: u64, stream: u16) -> BlockOutcome {
        let expected = self.samples_per_block();
        if out.len() != expected {
            out.fill(0.0);
            return BlockOutcome {
                status: BlockStatus::WrongOutputLength {
                    expected,
                    actual: out.len(),
                },
                frames: 0,
                silence_frames: 0,
                concealed_frames: 0,
                stats: self.stats(),
            };
        }
        out.fill(0.0);
        // 本块位图清零：下面每条出口都要标注哪些输出帧是真实媒体、哪些是已确认丢失的空洞，
        // 然后统一经 [Self::finish_block] 做 PLC 收尾（暖机/欠载的早退也不例外——那两类块
        // 里没有媒体，收尾只维护「上一帧实际样本」这个连续性基准）。
        self.plc_begin_block();
        if self.ssrc.is_none() {
            // 还没有收到任何 RTP 包（ssrc 未知）= 暖机，不是欠载：不计 underrun。
            // 2026-12-01 N150 实测：每次启动这段会记 ~500 次假欠载，和预填阶段一起把判据淹没。
            let outcome = BlockOutcome {
                status: BlockStatus::Warmup,
                frames: 0,
                silence_frames: self.config.block_frames,
                concealed_frames: 0,
                stats: self.stats(),
            };
            if self.input_probe {
                self.probe_fill_outcome(now_ns, stream, &outcome);
            }
            return self.finish_block(outcome, out);
        }
        let block = self.config.block_frames as u64;
        // T343：预填阶段如果游标卡在**已确认丢失**的空洞上，先跨过去（丢包不是要等的东西）；
        // 没有这一步，一次启动期的丢包就会让连续水位冻结、预填门永远等不到干净的一块媒体。
        // 预填完成后不再「跨过」：空洞按**等长静音**补上，媒体时间轴跟着输出一起走
        // （见 fill_block_legacy / fill_block_asrc），这样缓冲水位/延迟都不会被丢包偷走。
        if !self.prefill_done {
            self.skip_hole_during_prefill();
        }
        let available = self.written_upto.saturating_sub(self.read_frame);
        // T341：环占用低水位 + 环空判据。
        //
        // 口径（T343 更新）：环占用 = **时间轴上还剩多少帧** = written_max − read_frame
        // （含已确认丢失、将由等长静音补上的空洞）。只算连续可用帧会把「一次丢包留下的洞」
        // 报成「环空」，而它根本不影响还能连续产出多少块。
        self.note_ring_occupancy(self.timeline_fill(), now_ns);
        // ASRC 启用时预填到它自己的目标水位（控制器目标），否则沿用原 jitter_target 语义。
        let gate = match &self.asrc {
            Some(state) => state.target_fill_frames as u64,
            None => block.max(self.config.jitter_target_frames as u64),
        };
        block_trace(
            self.trace,
            available,
            gate,
            self.prefill_done,
            self.read_frame,
            self.written_upto,
            self.asrc.is_some(),
        );
        if !self.prefill_done {
            if available < gate {
                // 预填暖机阶段（环里还没攒够 gate 帧）**不计 underrun**：这是设计行为，
                // 不是故障。2026-12-01 N150 实测：每次启动都会因此记 ~775 次假 underrun，
                // 把「underrun ≈ 0」的判据完全淹没（真欠载发生在 prefill_done 之后）。
                let outcome = BlockOutcome {
                    status: BlockStatus::Warmup,
                    frames: 0,
                    silence_frames: self.config.block_frames,
                    concealed_frames: 0,
                    stats: self.stats(),
                };
                if self.input_probe {
                    self.probe_fill_outcome(now_ns, stream, &outcome);
                }
                return self.finish_block(outcome, out);
            }
            self.prefill_done = true;
            if self.input_probe {
                // 首次预填达标 = 真正开始出声的时刻：后续欠载/重锚都相对它才有意义。
                self.probe_event(ProbeEvent::PrefillDone {
                    at_ns: now_ns,
                    fill_frames: available,
                });
            }
        }
        if let Some(mut state) = self.asrc.take() {
            if !state.asrc.is_bypassed() {
                if self.asrc_injected_failure() {
                    self.stats.asrc_bypasses = self.stats.asrc_bypasses.saturating_add(1);
                    state
                        .asrc
                        .note_bypass(AsrcError::Process("injected failure"));
                } else {
                    match self.fill_block_asrc(&mut state, out, now_ns) {
                        Ok(mut outcome) => {
                            self.asrc = Some(state);
                            // fill_block_asrc 期间 asrc 被 take 出 self，这里补上含 asrc 的快照。
                            outcome.stats = self.stats();
                            if self.input_probe {
                                self.probe_fill_outcome(now_ns, stream, &outcome);
                            }
                            return self.finish_block(outcome, out);
                        }
                        Err(error) => {
                            self.stats.asrc_bypasses = self.stats.asrc_bypasses.saturating_add(1);
                            state.asrc.note_bypass(error);
                        }
                    }
                }
            }
            self.asrc = Some(state);
        }
        let outcome = self.fill_block_legacy(out, now_ns);
        if self.input_probe {
            self.probe_fill_outcome(now_ns, stream, &outcome);
        }
        self.finish_block(outcome, out)
    }

    /// ASRC 路径：把 `input_frames_next()` 帧输入**拼**成「真实媒体 + 等长补位 + 补 0」，
    /// 固定输出一块（T347：与 legacy 同口径，媒体游标不越过还没到达的媒体）。
    ///
    /// 拼块顺序就是优先级：
    /// 1. 环里连续可用的媒体（`written_upto − read_frame`）：真的喂给重采样器，游标前进同样的帧数；
    /// 2. 游标卡在**已确认丢失**的空洞上（[Self::hole_len_at]）：喂等长补位并推进游标，计入
    ///    [Aes67InputStats::hole_concealed_frames]（丢多少补多少，媒体时间轴跟着输出时钟走，
    ///    与 legacy 完全同一口径）；
    /// 3. 两者都不够 `input_frames_next()`：剩下的帧补 0 但**不推进游标**（媒体还没到，不能偷），
    ///    计入 [Aes67InputStats::silence_inserted_frames] 与
    ///    [Aes67InputStats::media_credit_frames]（输出时间轴领先媒体时间轴）。
    ///
    /// 为什么必须这样拼：rubato `Async`（FixedAsync::Output）按 `input_frames_next()` 吃固定
    /// 输入块、固定输出 `block_frames` 帧，本层没有「喂半块」的 API。旧实现把缺的帧补 0 之后
    /// 照样 `advance_read(need)`，等于连同没到达的媒体一起烧掉 —— 随后正常到达的包全被判
    /// `late`、连续 late 触发重锚清环，形成「欠载 → late → 重锚 → 水位更低 → 更多欠载」的
    /// 自持回路（现场 110 次/分钟；T343 只修了原路径，而生产配置是 `KHAEN_ASRC=poly`）。
    ///
    /// 比率环与目标水位（[AsrcState::target_fill_frames]、`update_fill`）**一个字都没改**：
    /// 控制器看到的仍是「消费后的连续水位」，变的只是喂进重采样器的样本从哪来。
    ///
    /// 返回 Err 表示 ASRC 自身失败（调用方回退原路径）。**失败时一帧都不提交**：游标与计数都在
    /// `process()` / `update_fill()` 成功之后才落地，回退路径拿到的环状态与失败前一致。
    fn fill_block_asrc(
        &mut self,
        state: &mut AsrcState,
        out: &mut [f32],
        now_ns: u64,
    ) -> Result<BlockOutcome, AsrcError> {
        let need = state.asrc.input_frames_next();
        let capacity = self.capacity as u64;
        if need > self.capacity {
            return Err(AsrcError::Process("input chunk exceeds jitter ring"));
        }
        let channels = self.config.channels;
        let mask = self.mask;
        let block_frames = self.config.block_frames;
        let read_before = self.read_frame;
        // 本块位图清零：ASRC 这一轮标注的是**输出帧域**（按 input_frames_next 缩放），
        // 与 legacy 的标注口径一致（PLC 收尾只看输出帧域）。
        self.plc_begin_block();
        // 本地游标（**不改 self**）：ASRC 失败要能整块回退，重采样器没成功就不许消耗媒体。
        let mut cursor = read_before;
        let mut watermark = self.written_upto;
        let mut position = 0usize;
        let mut media = 0usize;
        let mut concealed = 0usize;
        {
            let input = state.asrc.input_mut();
            while position < need {
                let available = watermark.saturating_sub(cursor).min(capacity) as usize;
                let take = available.min(need - position);
                if take > 0 {
                    for frame in 0..take {
                        let slot = ((cursor + frame as u64) & mask as u64) as usize;
                        let source = slot * channels;
                        let destination = position + frame;
                        for channel in 0..channels {
                            input.channel_mut(channel)[destination] =
                                self.samples[source + channel];
                        }
                    }
                    // PLC：这一段的输入帧是真实媒体 → 换成输出帧位置标进媒体位图。
                    let from = asrc_out_frame(position, need, block_frames);
                    let to = asrc_out_frame(position + take, need, block_frames)
                        .max(from.saturating_add(1))
                        .min(block_frames);
                    self.plc_mark_media(from, to.saturating_sub(from));
                    cursor += take as u64;
                    position += take;
                    media += take;
                }
                if position == need {
                    break;
                }
                // 连续可用媒体用完了：先看游标是不是卡在「已确认丢失」的空洞上（丢多少补多少
                // 静音、时间轴照常走），不是的话说明媒体真的还没到 → 补 0、游标不动。
                let Some(hole) = self.hole_len_at(cursor, self.written_max) else {
                    break;
                };
                let patch = (hole as usize).min(need - position);
                for channel in 0..channels {
                    input.clear_range(channel, position, position + patch);
                }
                // PLC：这一段是已确认丢失的空洞 → 标进空洞位图（输出侧写衰减尾巴）。
                let from = asrc_out_frame(position, need, block_frames);
                let to = asrc_out_frame(position + patch, need, block_frames)
                    .max(from.saturating_add(1))
                    .min(block_frames);
                self.plc_mark_hole(from, to.saturating_sub(from));
                cursor += patch as u64;
                position += patch;
                concealed += patch;
                // 洞后面那一帧是有效的：连续水位必须立刻跟上，否则下一块会把「游标处有效、
                // 水位 == 游标」看成假欠载（与 legacy 的 advance_watermark 同一处理）。
                self.scan_watermark(cursor, &mut watermark);
            }
            if position < need {
                // 媒体真的还没到：剩下的补 0，**游标不动**（不偷还没到达的媒体）。
                for channel in 0..channels {
                    input.clear_range(channel, position, need);
                }
            }
        }
        let pad = need - position;
        let outcome = state.asrc.process()?;
        if outcome.output_frames != self.config.block_frames {
            return Err(AsrcError::Process("resampler output size mismatch"));
        }
        // 控制器反馈量：**消费后**的连续水位（与旧实现同值：旧实现也是 advance 之后取
        // jitter_fill()）。这里用本地游标算，好在 update_fill 失败时还没提交任何状态。
        let fill = watermark.saturating_sub(cursor).min(capacity) as usize;
        state.asrc.update_fill(fill)?;
        // ---- 到这里 ASRC 已经成功：提交游标与记账（失败路径一帧都没动）----
        if cursor > read_before {
            self.advance_read(cursor - read_before);
            self.advance_watermark();
        }
        self.note_read_advance(self.read_frame.saturating_sub(read_before));
        if concealed > 0 {
            self.note_hole_concealed(u64::try_from(concealed).unwrap_or(u64::MAX));
        }
        if pad > 0 {
            let pad_frames = u64::try_from(pad).unwrap_or(u64::MAX);
            self.stats.silence_inserted_frames = self
                .stats
                .silence_inserted_frames
                .saturating_add(pad_frames);
            self.media_credit_frames = self
                .media_credit_frames
                .saturating_add(i64::try_from(pad).unwrap_or(i64::MAX));
        }
        self.stats.frames_filled = self
            .stats
            .frames_filled
            .saturating_add(u64::try_from(media).unwrap_or(u64::MAX));
        // T319：ASRC 运行状态（每秒最多一条；没有时钟就不记，不伪造时刻）。
        if self.input_probe && !state.asrc.is_bypassed() && self.snapshot.probe_asrc_due(now_ns) {
            let status = state.asrc.status(fill);
            self.snapshot.record_probe(ProbeEvent::AsrcState {
                at_ns: now_ns,
                ratio_ppm: status.ratio_ppm.round() as i32,
                ppm_estimate: status.ppm_estimate.round() as i32,
                fill_frames: fill as u64,
            });
        }
        // 真的没到（不是丢包）：按块计一次欠载（与原路径同口径）。重采样器输出照常给出
        // （媒体部分是真的），调用方按 status 决定是否整块硬静音；媒体游标**不**往前
        // 走 pad 帧 —— 那些帧还没到，等它们到了下一块再取。
        if pad > 0 {
            self.stats.underruns = self.stats.underruns.saturating_add(1);
            self.snapshot.note_underrun();
            // 自适应控制器的失败记忆/欠载抬升证据（关闭时零成本）。
            self.adaptive.note_underrun(now_ns);
        }
        let output = state.asrc.output();
        let out_channels = self.config.output_channels;
        for frame in 0..self.config.block_frames {
            let destination = frame * out_channels;
            for (rtp_channel, &slot) in self.config.channels_map.iter().enumerate() {
                out[destination + usize::from(slot)] = output.channel(rtp_channel)[frame];
            }
        }
        // 输出块恒为 block_frames 帧（输出时间轴）；下面三项按**喂进重采样器的帧**（媒体帧域）
        // 报：frames + silence_frames = input_frames_next()，与 block_frames 只差比率 ppm。
        // 媒体→静音的交界由插值器平滑，所以这里不假装能量出「第几帧开始是纯静音」。
        Ok(BlockOutcome {
            status: if pad > 0 {
                BlockStatus::Underrun
            } else {
                BlockStatus::Filled
            },
            frames: media,
            silence_frames: need - media,
            concealed_frames: concealed,
            stats: self.stats(),
        })
    }

    /// 原路径（无 ASRC / ASRC 失败回退）：一块 = 实际可用媒体 + 等长补位（空洞 → PLC 尾巴）。
    ///
    /// 语义见模块文档「欠载：媒体时间轴与输出时间轴解耦」：
    ///
    /// - 连续可用帧够一块：正常输出一块媒体，媒体游标前进一块；
    /// - 游标卡在**已确认丢失**的空洞上（[Self::hole_len_at_cursor] 给出精确长度）：按**等长
    ///   静音**补位并推进游标。丢多少补多少 ⇒ 媒体时间轴跟着输出时钟走，缓冲水位/延迟不变
    ///   （跳过洞口会白送 2 ms 延迟，丢包一多缓冲就被抽干 —— 5 分钟现场形态仿真验证）；
    /// - 媒体**真的还没到**（环里没有可播的时间轴内容）：只输出实际可用媒体，其余静音补齐，
    ///   媒体游标只前进实际可用帧 —— 不为「块必须满」跨过还没到达的媒体；
    /// - 输出帧数恒为 `block_frames`：`frames + silence_frames = block`。
    fn fill_block_legacy(&mut self, out: &mut [f32], now_ns: u64) -> BlockOutcome {
        let block = self.config.block_frames as u64;
        let read_before = self.read_frame;
        // 本块位图清零（ASRC 失败回退时，ASRC 那一轮标的位也必须作废）。
        self.plc_begin_block();
        // filled = 本块已占用的输出帧位置（媒体 + 等长静音补位）；media = 其中真实媒体帧数。
        let mut filled = 0u64;
        let mut media = 0u64;
        let mut concealed = 0u64;
        loop {
            let available = self.written_upto.saturating_sub(self.read_frame);
            let take = available.min(block - filled);
            if take > 0 {
                // 按当前输出位置写（块内可能先有等长补位静音，媒体不一定从 0 帧开始）。
                self.copy_frames(out, filled, take);
                self.advance_read(take);
                filled += take;
                media += take;
            }
            if filled == block {
                break;
            }
            // 连续可用帧用完了：先看是不是「已确认丢失的空洞」（丢多少补多少静音，时间轴
            // 照常走），不是就说明媒体真的还没到（欠载，静音补齐、游标不动）。
            // 先刷新一次连续水位：任何 advance_read 之后水位都可能是旧值（只差一次扫描）。
            self.advance_watermark();
            let Some(hole) = self.hole_len_at_cursor() else {
                break;
            };
            let patch = hole.min(block - filled);
            // 这段输出位置由 PLC 写「空洞起点样本 × 半汉宁衰减」（不再留硬切 0），
            // 先按空洞位图标出来；尾巴走完之后剩下的补位帧仍然是数字 0。
            self.plc_mark_hole(
                usize::try_from(filled).unwrap_or(usize::MAX),
                usize::try_from(patch).unwrap_or(usize::MAX),
            );
            self.advance_read(patch);
            filled += patch;
            concealed = concealed.saturating_add(patch);
            self.note_hole_concealed(patch);
            // 补完洞之后立刻让连续水位重新接上：洞后面那一帧是有效的，水位必须跟上，
            // 否则下一块会看到「游标处有效但水位==游标」，既不算缺口也不能出数据（假欠载）。
            self.advance_watermark();
            if filled == block {
                break;
            }
        }
        self.note_read_advance(self.read_frame.saturating_sub(read_before));
        let silence = block - media;
        self.stats.frames_filled = self.stats.frames_filled.saturating_add(media);
        if filled == block {
            // 整块都填满了（媒体 + 等长补位静音）：不是欠载，丢包丢多少补多少。
            return BlockOutcome {
                status: BlockStatus::Filled,
                frames: usize::try_from(media).unwrap_or(usize::MAX),
                silence_frames: usize::try_from(silence).unwrap_or(usize::MAX),
                concealed_frames: usize::try_from(concealed).unwrap_or(usize::MAX),
                stats: self.stats(),
            };
        }
        // ---- 欠载：真的没到（不是丢包）。静音补齐，媒体游标不动 ----
        self.stats.underruns = self.stats.underruns.saturating_add(1);
        self.snapshot.note_underrun();
        // 自适应控制器的失败记忆/欠载抬升证据（关闭时零成本）。
        self.adaptive.note_underrun(now_ns);
        // 只有「真的没到」这部分算净欠账：等长补位（concealed）已经在 note_hole_concealed
        // 里记过静音，而且不改变两条时间轴的相对位置。
        let starved = silence.saturating_sub(concealed);
        self.stats.silence_inserted_frames =
            self.stats.silence_inserted_frames.saturating_add(starved);
        self.media_credit_frames = self
            .media_credit_frames
            .saturating_add(i64::try_from(starved).unwrap_or(i64::MAX));
        BlockOutcome {
            status: BlockStatus::Underrun,
            frames: usize::try_from(media).unwrap_or(usize::MAX),
            silence_frames: usize::try_from(silence).unwrap_or(usize::MAX),
            concealed_frames: usize::try_from(concealed).unwrap_or(usize::MAX),
            stats: self.stats(),
        }
    }

    // -----------------------------------------------------------------------
    // 丢包补位（PLC）：本块位图 + 收尾（禁止硬跳）
    // -----------------------------------------------------------------------

    /// 一块开始：清空本块的媒体/空洞位图（暖机/欠载早退也要清，否则残留上一块的位）。
    #[inline]
    fn plc_begin_block(&mut self) {
        self.plc_media.fill(0);
        self.plc_hole.fill(0);
    }

    /// 标记 [from, from + count) 输出帧是真实媒体。
    #[inline]
    fn plc_mark_media(&mut self, from: usize, count: usize) {
        mark_bits(&mut self.plc_media, from, count);
    }

    /// 标记 [from, from + count) 输出帧是**已确认丢失**的空洞（PLC 写衰减尾巴的地方）。
    #[inline]
    fn plc_mark_hole(&mut self, from: usize, count: usize) {
        mark_bits(&mut self.plc_hole, from, count);
    }

    /// 第 frame 个输出帧是不是真实媒体。
    #[inline]
    fn plc_media_at(&self, frame: usize) -> bool {
        let word = frame >> 6;
        word < self.plc_media.len() && self.plc_media[word] & (1u64 << (frame & 63)) != 0
    }

    /// 第 frame 个输出帧是不是已确认丢失的空洞。
    #[inline]
    fn plc_hole_at(&self, frame: usize) -> bool {
        let word = frame >> 6;
        word < self.plc_hole.len() && self.plc_hole[word] & (1u64 << (frame & 63)) != 0
    }

    /// 块收尾：按本块位图把输出变成「无台阶」的连续信号，并刷新统计快照。
    ///
    /// 逐帧决定（见 [PlcState::step]）：媒体原样通过（恢复窗内做交叉淡化）；已确认丢失的空洞
    /// 写「空洞起点样本 × 半汉宁衰减」；媒体还没到的帧保持数字 0。**所有淡化都从上一帧实际
    /// 写出的样本出发**，所以跨块也连续（不需要回头改上一块）。
    ///
    /// 实时约束：零分配（包络表/位图/每声道状态都是构造期分配的），无锁、无 IO、不 panic。
    fn plc_finish(&mut self, out: &mut [f32]) {
        let out_channels = self.config.output_channels;
        let block = self.config.block_frames;
        if out_channels == 0 || block == 0 || out.len() < block * out_channels {
            return;
        }
        for frame in 0..block {
            let is_media = self.plc_media_at(frame);
            let is_hole = self.plc_hole_at(frame);
            let decision = self.plc.step(is_media, is_hole);
            let start = frame * out_channels;
            match decision {
                PlcFrame::Media | PlcFrame::Starved => {
                    // 原样通过（静音帧本来就是 0）：只把「最后实际写出的样本」记下来。
                    self.plc.last[..out_channels]
                        .copy_from_slice(&out[start..start + out_channels]);
                }
                PlcFrame::Resume { env } => {
                    for channel in 0..out_channels {
                        let previous = self.plc.resume_from[channel];
                        let value = out[start + channel] * (1.0 - env) + previous * env;
                        out[start + channel] = value;
                        self.plc.last[channel] = value;
                    }
                }
                PlcFrame::Conceal { env } => {
                    for channel in 0..out_channels {
                        let value = self.plc.base[channel] * env;
                        out[start + channel] = value;
                        self.plc.last[channel] = value;
                    }
                    // 只统计**真的在衰减**的帧（env > 0）：长空洞尾巴走完之后剩下的补位帧
                    // 仍是数字 0，不算「被 PLC 尾巴覆盖」。
                    if env > 0.0 {
                        self.plc.concealed_frames = self.plc.concealed_frames.saturating_add(1);
                    }
                }
            }
        }
    }

    /// 填充路径的统一出口：先跑 PLC 收尾，再把统计快照换成「含 PLC 计数」的那一份。
    fn finish_block(&mut self, mut outcome: BlockOutcome, out: &mut [f32]) -> BlockOutcome {
        self.plc_finish(out);
        outcome.stats = self.stats();
        outcome
    }

    /// 把环里自 `read_frame` 起的 `frames` 帧（调用方保证已连续有效）按 `channels_map`
    /// 拷到 `out` 的第 `out_frame` 帧起（帧交错）。**不**推进游标（由调用方 advance_read）。
    fn copy_frames(&mut self, out: &mut [f32], out_frame: u64, frames: u64) {
        if frames == 0 {
            return;
        }
        let channels = self.config.channels;
        let out_channels = self.config.output_channels;
        let mask = self.mask;
        let read_frame = self.read_frame;
        // PLC：这块媒体在输出块里的位置（媒体位图；补位尾巴只写在空洞位图上）。
        self.plc_mark_media(
            usize::try_from(out_frame).unwrap_or(usize::MAX),
            usize::try_from(frames).unwrap_or(usize::MAX),
        );
        for frame in 0..frames {
            let position = ((read_frame + frame) & mask as u64) as usize;
            let source = position * channels;
            let destination = ((out_frame + frame) as usize) * out_channels;
            for (rtp_channel, &slot) in self.config.channels_map.iter().enumerate() {
                out[destination + usize::from(slot)] = self.samples[source + rtp_channel];
            }
        }
    }

    /// 游标正卡在一个**已确认丢失**的空洞上时，返回这段空洞的帧数（[None] = 不是空洞）。
    ///
    /// 判据：
    /// 1. 洞之后已经写过 ≥ 一块媒体（`written_max − cursor >= block_frames`）：连一整块
    ///    都到了，说明卡住的是**确实丢了**的帧，而不是还在路上的包（晚到/重排）；
    /// 2. 从 `cursor` 起找下一个有效帧：找到 ⇒ 空洞长度就是这段无效帧数（**精确值，不猜**）。
    ///
    /// 为什么需要它：`written_upto` 是**连续**水位，一次真丢包就会让它在空洞处永久冻结。
    /// 丢了 96 帧就补 96 帧静音（时间轴照常走），否则要么水位冻结退化成永久静音，要么
    /// 跳过这 96 帧（= 把延迟白送 2 ms，缓冲会被一点点抽干）。2026-12-01 现场链
    /// （边界包 → 水位冻结 → 连锁溢出 → 重锚清环）与本次 5 分钟仿真都指向这一条。
    ///
    /// 为什么带 `cursor` 参数：ASRC 路径（T347）拼块时游标是**本地**变量（ASRC 失败要能整块
    /// 回退，一帧都不提交），判据本身与读写 `self.read_frame` 的原路径完全一致。
    fn hole_len_at(&self, cursor: u64, written_max: u64) -> Option<u64> {
        let block = self.config.block_frames as u64;
        let beyond = written_max.saturating_sub(cursor);
        if beyond < block {
            return None;
        }
        // 只在环窗口内找（跨过一个整环的空洞没有可比长度：那说明时间轴本身错了，交给重锚路径）。
        let limit = beyond.min(self.capacity as u64);
        let mut hole = 0u64;
        while hole < limit && !self.valid_bit(cursor + hole) {
            hole += 1;
        }
        if hole == 0 || hole >= limit {
            return None;
        }
        Some(hole)
    }

    /// 播放游标处是不是**已确认丢失**的空洞；是则返回洞长（[Self::hole_len_at] 的游标版）。
    fn hole_len_at_cursor(&self) -> Option<u64> {
        self.hole_len_at(self.read_frame, self.written_max)
    }

    /// [Self::advance_watermark] 的**本地游标**版本：从 `*watermark` 起扫连续有效帧。
    ///
    /// ASRC 路径（T347）拼块阶段不许改 `self`（ASRC 失败要能整块回退），但跨过空洞之后连续
    /// 水位必须立刻接上：否则下一块会把「游标处有效、水位 == 游标」看成假欠载。
    fn scan_watermark(&self, cursor: u64, watermark: &mut u64) {
        if *watermark < cursor {
            *watermark = cursor;
        }
        let limit = cursor.saturating_add(self.capacity as u64);
        while *watermark < limit && self.valid_bit(*watermark) {
            *watermark += 1;
        }
    }

    /// 预填阶段：游标卡在**已确认丢失**的空洞上时就跨过去（返回跨过的帧数；0 = 没有洞）。
    ///
    /// 为什么只在预填阶段用「跨过」而不是「静音补齐」：预填阶段还没有开始输出，没有帧可以
    /// 用来补静音；不跨过的话连续水位冻结，预填门永远等不到一块干净的媒体（启动即哑）。
    /// 跨过的帧记 [Aes67InputStats::hole_skipped_frames]，**不动**净欠账（还没有输出时间轴）。
    fn skip_hole_during_prefill(&mut self) -> u64 {
        let Some(hole) = self.hole_len_at_cursor() else {
            return 0;
        };
        let read_before = self.read_frame;
        self.advance_read(hole);
        self.advance_watermark();
        self.stats.hole_skipped_frames = self.stats.hole_skipped_frames.saturating_add(hole);
        self.note_read_advance(self.read_frame.saturating_sub(read_before));
        if self.trace {
            eprintln!(
                "khaen-hole-skip(prefill): read={} skipped={} written_upto={} written_max={} capacity={}",
                read_before, hole, self.written_upto, self.written_max, self.capacity
            );
        }
        hole
    }

    /// 一次「已确认丢失空洞的静音补位」记账（不推进游标：调用方按补位帧数 advance_read）。
    ///
    /// 口径：这些帧属于 [Aes67InputStats::silence_inserted_frames]（输出里确实是静音），
    /// 但**不**改变 [Aes67InputStats::media_credit_frames]：媒体时间轴跟着输出一起过了这段
    /// 洞（补了等长补位帧），两条时间轴仍然对齐、缓冲水位不变。
    fn note_hole_concealed(&mut self, frames: u64) {
        if frames == 0 {
            return;
        }
        self.stats.hole_concealed_frames = self.stats.hole_concealed_frames.saturating_add(frames);
        self.stats.silence_inserted_frames =
            self.stats.silence_inserted_frames.saturating_add(frames);
        if self.trace {
            eprintln!(
                "khaen-hole-conceal: read={} frames={} written_upto={} written_max={} capacity={}",
                self.read_frame, frames, self.written_upto, self.written_max, self.capacity
            );
        }
    }

    /// RT：发布一条探针记录（关闭时一次可预测的 bool 判断直接返回）。
    #[inline]
    fn probe_event(&mut self, event: ProbeEvent) {
        if self.input_probe {
            self.snapshot.record_probe(event);
        }
    }

    /// RT：块结果的探针记账（`Underrun` 每次一条；`BlockStall` 每段 1/2/4/8/… 块一条）。
    ///
    /// `BlockStall` 按 2 的幂记：既看得到“还在卡、卡了多久”，写入量又有界
    /// （1 小时断流也只有约 30 条事件，不会淹掉环形缓冲）。
    ///
    /// 欠载事件带上本块的媒体/静音/等长补位拆分：现场判断「这次欠载是真饿死了还是只缺几帧」
    /// 靠这三个数，不是靠猜。
    fn probe_fill_outcome(&mut self, at_ns: u64, stream: u16, outcome: &BlockOutcome) {
        match outcome.status {
            BlockStatus::Filled => self.probe_stall_blocks = 0,
            BlockStatus::Underrun => {
                let (read, written) = (self.read_frame, self.written_upto);
                self.probe_event(ProbeEvent::Underrun {
                    at_ns,
                    stream,
                    read,
                    written,
                });
                self.probe_stall(at_ns, stream);
            }
            BlockStatus::Warmup => self.probe_stall(at_ns, stream),
            // 输出长度不对是配置/程序错误，不是“没有数据”，不记成断流。
            BlockStatus::WrongOutputLength { .. } => {}
        }
    }

    /// RT：连续无数据块计数（每段第 1/2/4/8/… 块记一条）。
    fn probe_stall(&mut self, at_ns: u64, stream: u16) {
        self.probe_stall_blocks = self.probe_stall_blocks.saturating_add(1);
        let blocks = self.probe_stall_blocks;
        if blocks == 1 || blocks.is_power_of_two() {
            self.probe_event(ProbeEvent::BlockStall {
                at_ns,
                stream,
                blocks,
            });
        }
    }

    /// 测试专用：本次 fill_block 是否强制 ASRC 失败（生产构建恒为 false）。
    #[cfg(test)]
    fn asrc_injected_failure(&mut self) -> bool {
        std::mem::take(&mut self.asrc_fail_next)
    }

    /// 生产构建：没有失败注入。
    #[cfg(not(test))]
    fn asrc_injected_failure(&mut self) -> bool {
        false
    }
    // -----------------------------------------------------------------------
    // T341：到达间隔 / 环低水位 / 星期 的 RT 记账（全部纯数字，不分配、不锁、不打日志）
    // -----------------------------------------------------------------------

    /// 每次 fill_block 入口：记环占用低水位；环里**时间轴上没有任何帧**且已过预填就打开一个星期。
    ///
    /// 判据（T343 更新）：占用 = `written_max − read_frame`（见 [Self::timeline_fill]），不是
    /// 连续可用帧。一次丢包会在连续水位上留一个洞，但洞会被等长静音补上、媒体时间轴照样
    /// 按声卡时钟走完，所以它不是「饥饿」；只有时间轴上**一帧都没有**（包真的没到）才是。
    /// 预填阶段环本来就是空的，不算星期。
    #[inline]
    fn note_ring_occupancy(&mut self, available: u64, now_ns: u64) {
        let frames = available.min(self.capacity as u64);
        if frames < self.ring_low_water_frames {
            self.ring_low_water_frames = frames;
        }
        if frames == 0 && self.prefill_done {
            // 墙钟只在诊断路径上取一次（探针/feed trace 开启时）：RT 每块一次 clock_gettime
            // 也不做，0 = 未知比编造好。
            let wall_ms = if self.input_probe || self.trace {
                crate::input_probe::unix_ms_now()
            } else {
                0
            };
            self.starvation.open_at(now_ns, wall_ms);
        }
    }

    /// 一个包被接受进环：结束当前星期（若有），否则推进收尾突发计数。
    #[inline]
    fn note_packet_accepted(&mut self, now_ns: u64) {
        if self.starvation.open {
            self.starvation.close_at(now_ns);
        } else {
            self.starvation.note_burst_packet(now_ns);
        }
    }

    /// 一个包被判 late：星期内/收尾突发内才计进连锁规模（稳态 late 不算）。
    #[inline]
    fn note_late_drop(&mut self) {
        self.starvation.note_late();
    }

    /// 记一次重锚把时间轴挪动的帧数（绝对值）。
    ///
    /// 与 `reorder_depth_max_frames` 对照：若后者约等于这个数，那 42-44 ms 的深度是**重锚
    /// 位移**而不是链路后退（重锚把 `last_seq` 重新锚到触发包，紧随的旧包深度 = 位移）。
    fn note_reanchor_shift(&mut self, shift_frames: i64) {
        let magnitude = shift_frames.unsigned_abs();
        self.reanchor_shift_last_frames = magnitude;
        if magnitude > self.reanchor_shift_max_frames {
            self.reanchor_shift_max_frames = magnitude;
        }
    }

    /// 本包是否落在重锚后的稳定窗内（窗内的序号后退归因于重锚重新锚定）。
    fn inside_reanchor_settle(&self, now_ns: u64) -> bool {
        self.last_restart_ns != 0
            && now_ns.saturating_sub(self.last_restart_ns) <= REANCHOR_SETTLE_NS
    }
    /// 重置为新流：清空抖动环与锚点，统计计数保持累计（调用方自行计 ssrc_changes）。
    ///
    /// **会话边界**：首包锚定算会话 0，之后每次重建（换 SSRC / 时间戳跳变 / 重锚）都是新会话
    /// （session_index +1、session_started_unix_ms 刷新）。累计计数不在这里归零——归零会毁掉
    /// reanchor/收敛的历史归因（现场证据与既有测试都依赖累计值）；消费方按会话号切分。
    fn restart_stream(&mut self, ssrc: u32, timestamp: u32, now_ns: u64) {
        // 出声之后的时间线重建（重锚/换流）是一次**内容上的硬跳变**：新时间线的第一段媒体
        // 与旧时间线最后一个样本没有相位关系。这里只置一个标志，让 PLC 在媒体恢复时做
        // 1 ms 淡入（禁止硬跳）；「离开边」由调用方/runtime 决定（非 Filled 块会被整块静音）。
        if self.prefill_done {
            self.plc.fade_pending = true;
        }
        // 时间线重建：到达间隔跨重建不可比（从此重新计），重锚后稳定窗从现在开始。
        self.arrival_gaps.clear();
        self.last_restart_ns = now_ns.max(1);
        if self.session_anchored {
            self.stats.session_index = self.stats.session_index.saturating_add(1);
        }
        self.session_anchored = true;
        self.stats.session_started_unix_ms = crate::input_probe::unix_ms_now();
        self.ssrc = Some(ssrc);
        self.ts0 = timestamp;
        self.last_ts = None;
        self.probe_last = None;
        self.probe_restarted = true;
        // 跨时间线重建的到达偏差没有可比性：累计探针快照一并清零（控制器窗口由
        // probe_restarted 在同一轮取窗口时作废）。
        self.snapshot.clear_probe();
        self.last_seq = None;
        self.missing_len = 0;
        self.read_frame = 0;
        self.written_upto = 0;
        self.written_max = 0;
        // 新时间线 = 新的欠账口径（累计的 silence/hole_skipped 不归零，它们是历史事实）。
        self.media_credit_frames = 0;
        self.prefill_done = false;
        self.late_streak = 0;
        self.future_streak = 0;
        // 换流后 ASRC 复位（清重采样器状态/控制器积分/bypass 标记），新流重新尝试启用。
        if let Some(state) = &mut self.asrc {
            state.asrc.reset();
        }
        // 样本区不清零：有效位图已清，新流写入前不会被读到（避免换流时 O(capacity) memset，
        // 也保证不会把旧流样本当新流输出）。
        self.valid.fill(0);
    }

    /// 登记 count 个缺失序号（从 first 起，回绕）；缺口表满后只累计 lost 不再跟踪。
    fn note_missing(&mut self, first: u16, count: usize) {
        for index in 0..count {
            if self.missing_len >= MISSING_TRACK_PACKETS {
                break;
            }
            self.missing[self.missing_len] = first.wrapping_add(index as u16);
            self.missing_len += 1;
        }
        self.stats.lost = self.stats.lost.saturating_add(count as u64);
    }

    /// 写入帧的有效位。
    #[inline]
    fn set_valid(&mut self, frame: u64) {
        let position = (frame & self.mask as u64) as usize;
        self.valid[position >> 6] |= 1u64 << (position & 63);
    }

    /// 推进连续水位（从 written_upto 起，直到碰到未写或已消费的帧）。
    fn advance_watermark(&mut self) {
        let limit = self.read_frame.saturating_add(self.capacity as u64);
        while self.written_upto < limit && self.valid_bit(self.written_upto) {
            self.written_upto += 1;
        }
    }

    /// 帧是否有效。
    #[inline]
    fn valid_bit(&self, frame: u64) -> bool {
        let position = (frame & self.mask as u64) as usize;
        self.valid[position >> 6] & (1u64 << (position & 63)) != 0
    }

    /// 清掉 [from, from + count) 的有效位。
    fn clear_valid(&mut self, from: u64, count: u64) {
        let end = from.saturating_add(count);
        for frame in from..end {
            let position = (frame & self.mask as u64) as usize;
            self.valid[position >> 6] &= !(1u64 << (position & 63));
        }
    }

    /// 播放游标前进 frames 帧：清有效位、推进游标；连续水位不低于游标（不变量）。
    ///
    /// T343 之后本函数**不再**承担「欠载把水位拖到游标」的职责：正常消费与欠载只消费
    /// 已经连续写入的帧，水位不动；只有「声明这段帧永久不再等」时水位才跟上游标：
    /// 预填阶段跨过的丢包空洞、环满滑动。ASRC 路径（T347）也只前进「真的喂进重采样器的
    /// 媒体 + 跨过的空洞」，不再按 `input_frames_next()` 抢跑。
    fn advance_read(&mut self, frames: u64) {
        let end = self.read_frame.saturating_add(frames);
        self.clear_valid(self.read_frame, frames);
        self.read_frame = end;
        if self.written_upto < end {
            self.written_upto = end;
        }
    }

    /// 记录一次游标前进量（T341 诊断：一次 fill 让读游标前进多少帧）。
    ///
    /// 与 [Self::advance_read] 分开：一次 fill 里游标可能分几段前进（媒体 + 等长静音补位），
    /// 诊断要的是**一次 fill 的总量**，不是最后一段。
    fn note_read_advance(&mut self, frames: u64) {
        self.read_advance_last_frames = frames;
        if frames > self.read_advance_max_frames {
            self.read_advance_max_frames = frames;
        }
    }

    /// 本包能否作为「写游标之前、但仍在环内且未被读消费」的包写回环里（T322 重排吸收）。
    ///
    /// 三个条件（全成立才算）：
    /// 1. 未被读消费：`frame_start >= read_frame`（包起点还在未消费区；跨游标的半包不算）；
    /// 2. 整包放得下：`frame_start + frames <= read_frame + capacity`（不越窗口 → 不用滑环）；
    /// 3. 在写游标之前、且槽位没被覆盖：`frame_start < written_upto` 且
    ///    `written_upto - frame_start <= capacity`（超过一个整环说明那段槽位已被更新的包写过）。
    ///
    /// 为什么是"环内 + 未消费"而不是"在写游标之前"：`written_upto` 之前的帧可能**已经播过**
    /// （那类包必须按 late 丢弃，否则会用旧数据覆盖正在播的区域）；只有还没被读过的那部分
    /// 是可安全补写的空洞。补写不动播放游标、不动环容量，因此不增加延迟。
    fn is_write_behind(&self, frame_start: i64, frames: u64) -> bool {
        let Ok(start) = u64::try_from(frame_start) else {
            // 负偏移 = 早于当前锚点的旧时间线（换流前/before anchor），按 late 处理。
            return false;
        };
        let capacity = self.capacity as u64;
        let window_end = self.read_frame.saturating_add(capacity);
        start >= self.read_frame
            && start.saturating_add(frames) <= window_end
            && start < self.written_upto
            && self.written_upto.saturating_sub(start) <= capacity
    }

    /// 包的起始帧相对**连续写入水位**的距离（帧，带符号）：负 = 包在写游标之前，正 = 空洞。
    ///
    /// 探针事件（Reanchor / Overrun）统一用这一个定义；旧字段 `gap` 同名不同义
    /// （Reanchor Late 存"游标超出该包的距离"、Future 存"空洞"），读的人没法比较。
    fn distance_to_write_cursor(&self, frame_start: i64) -> i64 {
        let written = i64::try_from(self.written_upto).unwrap_or(i64::MAX);
        frame_start.saturating_sub(written)
    }

    /// 重锚 trace（只在构造期打开的 `KHAEN_FEED_TRACE=1` 下输出；重锚本身是罕见事件，
    /// 不在每包热路径上）。现场只能靠这一行判断"是网络重排、还是发送端换了流/时间戳"。
    ///
    /// - `trigger`：`late`（连续 late 自愈）/ `future`（前向时间戳跳变）/
    ///   `ssrc_change` / `timestamp_jump`；
    /// - `prev_seq`/`prev_ts`：本包处理前的上一包序号/时间戳；`-1` = 之前没有包
    ///   （首包或刚重启过），不是合法值 0；
    /// - `seq`/`ts`/`ssrc`：触发重锚的包；
    /// - `written_upto`/`read_frame`：重锚**前**的连续写入水位 / 播放游标（帧）；
    /// - `consumable_frames`：重锚前环内**可消费**帧数 = `written_upto − read_frame`
    ///   （已连续写入、尚未播放）。重锚会清掉 valid 位图，这就是本次重锚牺牲掉的可播数据量；
    /// - `distance_to_write_cursor`：本包起始帧 − `written_upto`（帧，带符号；负 = 在写游标之前）；
    /// - `frame_start`：本包在（旧）时间线上的起始帧；SSRC/时间戳跳变时没有可比位置，两个值都记 `-1`；
    /// - `capacity`：抖动环容量（帧）。
    fn trace_reanchor(
        &self,
        trigger: &str,
        header: &RtpHeader,
        frame_start: Option<i64>,
        prev_seq: Option<u16>,
        prev_ts: Option<u32>,
    ) {
        if !self.trace {
            return;
        }
        let (frame_start, distance) = match frame_start {
            Some(start) => (start, self.distance_to_write_cursor(start)),
            None => (-1, -1),
        };
        let prev_seq = prev_seq.map_or(-1i64, i64::from);
        let prev_ts = prev_ts.map_or(-1i64, i64::from);
        let read = self.read_frame;
        let written = self.written_upto;
        eprintln!(
            "khaen-reanchor: trigger={trigger} prev_seq={prev_seq} prev_ts={prev_ts} seq={} ts={} ssrc={} written_upto={written} read_frame={read} consumable_frames={} distance_to_write_cursor={distance} frame_start={frame_start} capacity={}",
            header.sequence,
            header.timestamp,
            header.ssrc,
            written.saturating_sub(read),
            self.capacity,
        );
    }

    /// 连续 late 时触发时间线重锚的阈值（帧）。
    fn late_reanchor_threshold(&self) -> u64 {
        (self.config.block_frames as u64)
            .saturating_mul(LATE_REANCHOR_BLOCK_FRAMES)
            .max(1)
    }

    /// 时间戳跳变判定的有符号差（wrap 安全）。
    fn timestamp_step(previous: u32, current: u32) -> i64 {
        i64::from(current.wrapping_sub(previous) as i32)
    }
}

/// 换流原因（内部）。
#[derive(Clone, Copy)]
enum RestartKind {
    /// SSRC 变化。
    Ssrc,
    /// 时间戳大跳变。
    Timestamp,
    /// 播放游标超前（连续 late 自愈）。
    Late,
    /// 生产者时间轴超前到窗口外（前向跳变自愈：丢旧数据、跟到最新时间）。
    Future,
}

/// 解析后的 RTP 头（本模块最小实现；字段只保留输入后端用到的部分）。
struct RtpHeader {
    payload_type: u8,
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
}

/// 解析后的 RTP 包视图（payload 在原始缓冲区内的偏移/长度）。
struct ParsedRtp {
    header: RtpHeader,
    payload_offset: usize,
    payload_len: usize,
}

/// 解析 RTP 头（RFC 3550 基础头 + CSRC + 单个 header extension + padding 跳过）。
///
/// 与 khaen-aoip-aes67::rtp::Header::parse 行为一致；只支持 v=2、单扩展（按长度跳过，
/// 不解释内容），不实现 RTCP/SRTP/冗余。待与 aoip crate 统一（见模块文档）。
fn parse_rtp(buf: &[u8]) -> Result<ParsedRtp, InputError> {
    if buf.len() < RTP_HEADER_LEN {
        return Err(InputError::PacketTooShort);
    }
    let version = buf[0] >> 6;
    if version != RTP_VERSION {
        return Err(InputError::BadVersion);
    }
    let padding = buf[0] & 0x20 != 0;
    let extension = buf[0] & 0x10 != 0;
    let csrc_count = buf[0] & 0x0f;
    let payload_type = buf[1] & 0x7f;
    let sequence = u16::from_be_bytes([buf[2], buf[3]]);
    let timestamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let ssrc = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);

    let mut offset = RTP_HEADER_LEN + usize::from(csrc_count) * 4;
    if buf.len() < offset {
        return Err(InputError::CsrcOverflow);
    }
    if extension {
        if buf.len() < offset + 4 {
            return Err(InputError::ExtensionOverflow);
        }
        let words = usize::from(u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]));
        offset += 4 + words * 4;
        if buf.len() < offset {
            return Err(InputError::ExtensionOverflow);
        }
    }
    let mut payload_len = buf.len() - offset;
    if padding {
        if payload_len == 0 {
            return Err(InputError::BadPadding);
        }
        let padding_len = usize::from(buf[buf.len() - 1]);
        if padding_len == 0 || padding_len > payload_len {
            return Err(InputError::BadPadding);
        }
        payload_len -= padding_len;
    }
    Ok(ParsedRtp {
        header: RtpHeader {
            payload_type,
            sequence,
            timestamp,
            ssrc,
        },
        payload_offset: offset,
        payload_len,
    })
}

/// 由 payload 长度与 RTP 声道数求帧数（必须整除）。
#[allow(clippy::manual_is_multiple_of)]
fn frames_in_payload(payload_len: usize, channels: usize) -> Result<usize, InputError> {
    if channels == 0 {
        return Err(InputError::BadPayload);
    }
    let frame_bytes = channels * L24_SAMPLE_BYTES;
    if payload_len == 0 || payload_len % frame_bytes != 0 {
        return Err(InputError::BadPayload);
    }
    Ok(payload_len / frame_bytes)
}

/// 解码一个 L24 样本（大端 3 字节，24-bit 线性）为 f32。
///
/// 公式与 khaen-aoip-aes67::rtp 一致：24-bit 符号扩展后左移 8 位得到满量程 i32
/// （i32 / 2^31），数值上等于 24bit / 2^23。offset 为样本在 payload 内的字节偏移，
/// 调用方保证 offset + 3 <= payload.len()。
#[inline]
fn decode_l24_sample(payload: &[u8], offset: usize) -> f32 {
    let raw = (i32::from(payload[offset]) << 16)
        | (i32::from(payload[offset + 1]) << 8)
        | i32::from(payload[offset + 2]);
    (raw << 8) as f32 / FULL_SCALE_DIVISOR
}
/// 解析 `KHAEN_ASRC` 取值（`off`|`poly`|`sinc`，大小写不敏感/允许首尾空白）。
///
/// None（未设置）与 off 都返回 None；其它值返回 BadConfig（不静默回退）。
/// 纳秒 → 毫秒（向上取整：0.3 ms 不能被报成 0 ms）。
fn ns_to_ms_ceil(ns: u64) -> u64 {
    ns.saturating_add(999_999) / 1_000_000
}

fn parse_asrc_interp(value: Option<&str>) -> Result<Option<Interpolation>, InputError> {
    match value {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("off") {
                return Ok(None);
            }
            match Interpolation::parse(trimmed) {
                Some(interp) => Ok(Some(interp)),
                None => Err(InputError::config(format!(
                    "KHAEN_ASRC value {trimmed:?} must be off|poly|sinc"
                ))),
            }
        }
    }
}

/// 读环境变量 `KHAEN_ASRC`（未设置 = off；非 Unicode/非法值 = 配置错误）。
fn asrc_interp_from_env() -> Result<Option<Interpolation>, InputError> {
    match std::env::var(ASRC_ENV) {
        Ok(value) => parse_asrc_interp(Some(&value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(raw)) => Err(InputError::config(format!(
            "KHAEN_ASRC value is not valid UTF-8 ({} bytes)",
            raw.len()
        ))),
    }
}

/// 读环境变量 `KHAEN_INPUT_PROBE`（未设置 = 关；非 Unicode/非法值 = 配置错误）。
///
/// 只在**构造期**调用：热路径不查 env（`std::env::var` 会分配 `String`，会让首块分配）。
/// 非法值不静默回退：诊断开关拼错了就会有人以为“打开了却没数据”。
pub fn probe_enabled_from_env() -> Result<bool, InputError> {
    crate::input_probe::probe_enabled_from_env().map_err(InputError::config)
}

/// 由输入配置与抖动环容量推导 ASRC 目标水位（帧）。
///
/// - `jitter_target_frames > 0` 时尊重用户配置，否则默认 `2 × block_frames`；
/// - 上限 `capacity / 2`：给"写到读游标 + 容量"之前的突发包留 headroom，避免 ASRC
///   把 fill 稳在环的悬崖边；
/// - 下限 `block_frames`：至少留一块可消费数据（capacity ≥ 4 × block 时成立）。
fn asrc_target_fill(config: &Aes67InputConfig, capacity_frames: usize) -> usize {
    let desired = if config.jitter_target_frames > 0 {
        config.jitter_target_frames
    } else {
        ASRC_TARGET_BLOCKS * config.block_frames
    };
    desired.min(capacity_frames / 2).max(config.block_frames)
}

/// ASRC 构造错误 → 输入配置错误（保留点名原因；其余带上 ASRC 错误名，便于对着日志定位）。
fn map_asrc_error(error: AsrcError) -> InputError {
    match error {
        AsrcError::BadConfig(reason) => InputError::config(reason),
        other => InputError::config(format!("ASRC construction failed: {}", other.name())),
    }
}

#[cfg(test)]
mod asrc_unit_tests {
    use super::*;

    fn config() -> Aes67InputConfig {
        Aes67InputConfig {
            multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            payload_type: 96,
            sample_rate: 48_000,
            channels: 2,
            channels_map: vec![0, 1],
            expected_ssrc: None,
            output_channels: 2,
            block_frames: crate::engine::DEFAULT_BLOCK_FRAMES,
            jitter_target_frames: 0,
            adaptive: false,
            adaptive_min_frames: 0,
        }
    }

    #[test]
    fn asrc_env_parsing_is_strict() {
        assert_eq!(parse_asrc_interp(None), Ok(None));
        assert_eq!(parse_asrc_interp(Some("off")), Ok(None));
        assert_eq!(parse_asrc_interp(Some("OFF")), Ok(None));
        assert_eq!(parse_asrc_interp(Some(" off ")), Ok(None));
        assert_eq!(
            parse_asrc_interp(Some("poly")),
            Ok(Some(Interpolation::Poly))
        );
        assert_eq!(
            parse_asrc_interp(Some("Sinc")),
            Ok(Some(Interpolation::Sinc))
        );
        // T320c：非法值必须把**实际填的值**回显出来，否则用户不知道是哪个取值被拒。
        let error = parse_asrc_interp(Some("bogus")).expect_err("bogus is not off|poly|sinc");
        assert_eq!(
            error.to_string(),
            "bad config: KHAEN_ASRC value \"bogus\" must be off|poly|sinc"
        );
        assert_eq!(error.name(), "ERR_AES67_INPUT_CONFIG");
        let empty = parse_asrc_interp(Some("")).expect_err("empty value is rejected");
        assert_eq!(
            empty.to_string(),
            "bad config: KHAEN_ASRC value \"\" must be off|poly|sinc"
        );
    }

    /// ASRC 构造失败也必须点名到 ASRC 错误码（原来只有一句 "ASRC construction failed"）。
    #[test]
    fn asrc_construction_error_names_the_asrc_code() {
        assert_eq!(
            map_asrc_error(AsrcError::Construction("rubato rejected its parameters")).to_string(),
            "bad config: ASRC construction failed: ERR_ASRC_CONSTRUCTION"
        );
        // BadConfig 原因原样透传（原因由 asrc crate 给出，本层不重写）。
        assert_eq!(
            map_asrc_error(AsrcError::BadConfig("chunk_size must be >= 1")).to_string(),
            "bad config: chunk_size must be >= 1"
        );
    }

    #[test]
    fn set_target_fill_frames_clamps_and_default_stays_construction_value() {
        let mut input =
            Aes67Input::new_with_asrc(config(), Some(Interpolation::Poly)).expect("input");
        // 默认路径从不调用 setter ⇒ 与构造期一致。
        let constructed = input.asrc_target_fill_frames().expect("asrc");
        assert_eq!(input.current_target_fill_frames(), Some(constructed));

        // 想设成 0/超大值都会被夹进 [block, capacity-4*block]。
        input.set_target_fill_frames(0);
        assert!(input.current_target_fill_frames().expect("asrc") >= 1);
        input.set_target_fill_frames(usize::MAX);
        let high = input.current_target_fill_frames().expect("asrc");
        assert!(high > 0 && high < usize::MAX);

        // 设一个正常值：内部 ASRC 控制器同步收到（具体值受 clamp 影响，只断言范围内）。
        input.set_target_fill_frames(512);
        let set = input.current_target_fill_frames().expect("asrc");
        assert!(set > 0 && set <= high, "set={set} high={high}");
    }

    #[test]
    fn asrc_target_fill_respects_ring_headroom() {
        let config = config();
        let capacity = config.capacity_frames().expect("capacity");
        let target = asrc_target_fill(&config, capacity);
        assert_eq!(target, 2 * config.block_frames);
        assert!(target <= capacity / 2);
        // jitter_target 大于容量一半时被夹住（不让 fill 稳在悬崖边）。
        let mut large = config;
        large.jitter_target_frames = 4096;
        let capacity = large.capacity_frames().expect("capacity");
        assert_eq!(asrc_target_fill(&large, capacity), capacity / 2);
    }

    #[test]
    fn new_with_asrc_exposes_status_and_interpolation() {
        let input = Aes67Input::new_with_asrc(config(), Some(Interpolation::Sinc)).expect("input");
        assert!(input.asrc_enabled());
        assert_eq!(input.asrc_interpolation(), Some(Interpolation::Sinc));
        let target = input.asrc_target_fill_frames().expect("target");
        let status = input.asrc_status().expect("status");
        assert!(status.enabled);
        assert_eq!(status.fill_frames, 0);
        assert_eq!(status.ratio_ppm, 0.0);
        assert!(status.last_error.is_none());
        assert!(target > 0);
        // off = 完全走原路径。
        let plain = Aes67Input::new_with_asrc(config(), None).expect("input");
        assert!(!plain.asrc_enabled());
        assert!(plain.asrc_status().is_none());
        assert!(plain.stats().asrc.is_none());
        assert_eq!(plain.stats().asrc_bypasses, 0);
    }

    /// 配置型延迟组成（rt-host `latency`）：ASRC 输出群延迟只在有效启用时给出。
    #[test]
    fn asrc_output_delay_frames_only_when_enabled_and_not_bypassed() {
        // off：没有 ASRC，不报延迟。
        let plain = Aes67Input::new_with_asrc(config(), None).expect("input");
        assert_eq!(plain.asrc_output_delay_frames(), None);

        // poly 启用：重采样器群延迟必须为正，且与 asrc_enabled 同口径。
        let mut input =
            Aes67Input::new_with_asrc(config(), Some(Interpolation::Poly)).expect("input");
        let poly_delay = input
            .asrc_output_delay_frames()
            .expect("poly ASRC must report a delay");
        assert!(
            poly_delay > 0,
            "poly output delay must be positive: {poly_delay}"
        );
        assert!(input.asrc_enabled());

        // sinc 同样走同一个访问器并给出正延迟（两种插值都覆盖）。
        let sinc = Aes67Input::new_with_asrc(config(), Some(Interpolation::Sinc)).expect("input");
        assert!(sinc
            .asrc_output_delay_frames()
            .is_some_and(|delay| delay > 0));

        // 运行期 ASRC 失败被 bypass 后：不再算启用，延迟也不再上报。
        let target = input.asrc_target_fill_frames().expect("target");
        let packet_frames = 128usize;
        let samples = vec![0i32; packet_frames * input.config().channels];
        let packets = (target + 256).div_ceil(packet_frames);
        for index in 0..packets {
            let timestamp = (index * packet_frames) as u32;
            let packet = tests_packet(index as u16, timestamp, &samples);
            input.feed_packet(&packet).expect("feed");
        }
        let mut out = vec![0.0f32; input.samples_per_block()];
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
        input.asrc_fail_next = true;
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
        assert!(!input.asrc_enabled(), "bypass must clear asrc_enabled");
        assert_eq!(
            input.asrc_status().map(|status| status.enabled),
            Some(false)
        );
        assert_eq!(input.asrc_output_delay_frames(), None);
    }

    #[test]
    fn asrc_failure_bypasses_and_counts() {
        let mut input =
            Aes67Input::new_with_asrc(config(), Some(Interpolation::Poly)).expect("input");
        // 喂若干 128 帧静音包（每包都在抖动环窗口内），让预填水位达标。
        let target = input.asrc_target_fill_frames().expect("target");
        let packet_frames = 128usize;
        let samples = vec![0i32; packet_frames * input.config().channels];
        let packets = (target + 256).div_ceil(packet_frames);
        for index in 0..packets {
            let timestamp = (index * packet_frames) as u32;
            let packet = tests_packet(index as u16, timestamp, &samples);
            input.feed_packet(&packet).expect("feed");
        }
        let mut out = vec![0.0f32; input.samples_per_block()];
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
        assert_eq!(input.stats().asrc_bypasses, 0);
        // 注入一次失败：本块回退原路径，计数 +1、bypass 置位。
        input.asrc_fail_next = true;
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
        let stats = input.stats();
        assert_eq!(stats.asrc_bypasses, 1);
        assert!(!input.asrc_enabled());
        let report = stats.asrc.expect("asrc report");
        assert!(!report.enabled);
        assert_eq!(report.last_error, Some("ERR_ASRC_PROCESS"));
        // bypass 后继续按原路径输出，不再重复计数。
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
        assert_eq!(input.stats().asrc_bypasses, 1);
    }

    /// T347：ASRC 路径欠载**不再把 read_frame 推前**（旧行为是 advance_read(need)），
    /// 因此欠载之后接着媒体时间轴喂的包不会被判 late，也不会触发重锚清环。
    ///
    /// 旧测试（asrc_underrun_still_late_reanchors）锁定的是被本任务推翻的语义，
    /// 现在按新语义重写：欠载 = 媒体游标不动 + 记账真实更新。
    #[test]
    fn asrc_underrun_does_not_advance_the_media_cursor() {
        let mut input =
            Aes67Input::new_with_asrc(config(), Some(Interpolation::Poly)).expect("input");
        let packet_frames = input.config().block_frames;
        let samples = vec![0i32; packet_frames * input.config().channels];

        // 先喂 4 包 = 512 帧（= 环容量），满足 ASRC 的预填目标（2 x block_frames）。
        for index in 0..4u16 {
            let timestamp = u32::from(index) * packet_frames as u32;
            let packet = tests_packet(index, timestamp, &samples);
            assert!(matches!(
                input.feed_packet(&packet),
                Ok(FeedOutcome::Accepted { .. })
            ));
        }
        let mut out = vec![0.0f32; input.samples_per_block()];
        // 把 512 帧媒体真的播完：一块块取，第一次真欠载就停。
        let mut drained = 0u64;
        loop {
            let outcome = input.fill_block(&mut out);
            if outcome.status == BlockStatus::Underrun {
                break;
            }
            assert_eq!(outcome.status, BlockStatus::Filled, "{outcome:?}");
            drained += 1;
            assert!(drained < 16, "512 帧媒体应该在 4~5 块内播完");
        }
        assert_eq!(
            input.cursor_state().0,
            4 * packet_frames as u64,
            "媒体一帧不丢：游标停在收到的媒体末尾"
        );
        let (read_before, written_before) = (input.read_frame, input.written_upto);
        let underruns_before = input.stats().underruns;

        // 不再喂包：连续 6 次欠载，媒体游标一帧都不许动。
        for underrun in 0..6 {
            let outcome = input.fill_block(&mut out);
            assert_eq!(outcome.status, BlockStatus::Underrun, "underrun {underrun}");
            assert_eq!(
                outcome.frames, 0,
                "环里没有媒体：本块一帧真实媒体都没喂进去"
            );
            assert!(
                outcome.silence_frames > 0,
                "ASRC 块的静音帧按喂进重采样器的帧报：{outcome:?}"
            );
            assert_eq!(outcome.concealed_frames, 0, "这里没有丢包空洞");
        }
        assert_eq!(
            (input.read_frame, input.written_upto),
            (read_before, written_before),
            "T347：欠载不推进媒体游标（旧行为 = 每块 +input_frames_next()）"
        );
        let stats = input.stats();
        assert_eq!(stats.underruns, underruns_before + 6);
        let starved = stats
            .silence_inserted_frames
            .saturating_sub(stats.hole_concealed_frames);
        assert!(starved > 0, "欠载补齐静音必须真的记到账上");
        assert_eq!(
            stats.media_credit_frames,
            i64::try_from(starved).unwrap_or(i64::MAX),
            "净欠账 = 欠载补齐静音（ASRC 路径也要真实更新，不许恒 0）"
        );
        assert_eq!(stats.hole_concealed_frames, 0, "这里没有丢包空洞");
        assert_eq!(stats.late, 0, "欠载本身不产生 late");
        assert_eq!(stats.reanchors, 0);
        assert_eq!(stats.session_index, 0, "没有 late 连击就不该重锚清环");

        // 恢复：接着**媒体时间轴**（512 起）喂 4 包，必须全部 Accepted（旧行为：全 late）。
        for index in 4..8u16 {
            let timestamp = u32::from(index) * packet_frames as u32;
            let packet = tests_packet(index, timestamp, &samples);
            assert!(
                matches!(input.feed_packet(&packet), Ok(FeedOutcome::Accepted { .. })),
                "T347：欠载后恢复包不许因为游标被推前而判 late（seq={index}）"
            );
        }
        assert_eq!(input.stats().late, 0);
        assert_eq!(input.stats().asrc_bypasses, 0);
        assert!(input.asrc_enabled());
        assert!(input.asrc_status().is_some());
        // 媒体回来了：下一块必须重新是 Filled（欠载不改变时间线，环里立即有整整一块）。
        assert_eq!(input.fill_block(&mut out).status, BlockStatus::Filled);
    }

    #[test]
    fn low_latency_target_keeps_ring_capacity_bounded() {
        let mut config = config();
        config.jitter_target_frames = 192;
        let capacity = config.capacity_frames().expect("capacity");
        // 低延迟仍然有界：容量只买余量（内存），延迟由预填目标 192 帧决定。
        // 计算：max(4×block=512, target 192 + 4×block 512 = 704, MIN 512) → 2 的幂 1024。
        assert_eq!(capacity, 1024);
        assert!(
            capacity <= MAX_CAPACITY_FRAMES && capacity >= config.jitter_target_frames,
            "capacity {capacity} must stay bounded and above the prefill target"
        );
        assert_eq!(asrc_target_fill(&config, capacity), 192);
    }

    /// 组一个最小 RTP 包（测试用；与 integration test 的构造保持同一格式）。
    fn tests_packet(sequence: u16, timestamp: u32, samples: &[i32]) -> Vec<u8> {
        let mut bytes = vec![0u8; RTP_HEADER_LEN + samples.len() * L24_SAMPLE_BYTES];
        bytes[0] = 0x80;
        bytes[1] = 96;
        bytes[2..4].copy_from_slice(&sequence.to_be_bytes());
        bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
        bytes[8..12].copy_from_slice(&0x0bad_cafeu32.to_be_bytes());
        for (index, &sample) in samples.iter().enumerate() {
            let raw = (sample as u32) & 0x00ff_ffff;
            let offset = RTP_HEADER_LEN + index * L24_SAMPLE_BYTES;
            bytes[offset] = (raw >> 16) as u8;
            bytes[offset + 1] = (raw >> 8) as u8;
            bytes[offset + 2] = raw as u8;
        }
        bytes
    }
}

/// 预填/取块诊断（`KHAEN_FEED_TRACE=1`，构造期已读进 `Aes67Input::trace`）：
/// 每 500 次调用打印一行。**不查 env、不分配、不加锁**（`trace == false` 时一次 bool 判断返回）。
#[allow(clippy::items_after_test_module)]
fn block_trace(
    trace: bool,
    available: u64,
    gate: u64,
    prefill_done: bool,
    read_frame: u64,
    written: u64,
    has_asrc: bool,
) {
    if !trace {
        return;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    if !n.is_multiple_of(500) {
        return;
    }
    eprintln!(
        "khaen-fill-trace: n={} available={} gate={} prefill_done={} read={} written={} asrc={}",
        n, available, gate, prefill_done, read_frame, written, has_asrc
    );
}
