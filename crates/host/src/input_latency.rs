//! 生产链自适应延迟控制器（**默认关闭**；配置 mode: "adaptive" 才构造）。
//!
//! 决策逻辑住在 host 而不是 khaen-aoip-aes67::latency（T340，**与旧注释相反，理由在此**）：
//! 本控制器需要的三样证据只有生产环拿得到 —— ① 逐包到达偏差窗口（input_probe）、
//! ② **真欠载事件**（fill_block_at 的 BlockStatus::Underrun，带真实时刻）、
//! ③ 「欠载发生时目标是多少」的失败记忆。aoip crate 的控制器只有窗口（p2p），没有欠载反馈，
//! 也没有本环的 setpoint 语义（ASRC 慢 slew，不是块边界跳变），两条路的收敛判据不同。
//! 本任务是「修生产环的调整时机与幅度」，写范围限定在 host 侧；aoip crate 的控制器继续服务
//! 它自己的 jitter 接收器，两边不共享状态。**后续若要合并，应以本文件为准**。
//!
//! # 背景：2026-12-12 N150 实测缺陷（T340 的起因）
//!
//! 把 AES67 流 0 切成 adaptive 后，控制器约 1 s 一次来回震荡：raise 256->384、
//! 1.1 s 后 lower 384->256，2 分钟 116 次调整，最终目标仍是 256 帧（5.33 ms），而探针
//! 实测到达最多晚 6 ms；served underruns 从固定模式 81 次/分钟涨到 644 次/分钟（更差 8 倍）。
//! 根因三条：
//! - **没有驻留时间**：旧 cooldown_ns = 1 s 只挡 1 s 内的重复，窗口 p2p 抖一下就会反转；
//! - **下调无证据**：只要「窗口需要 < 当前目标」就 calm 计数，几个窗口后就降；降完再遇到
//!   同一批迟到就再抬 —— 目标在欠载线附近来回横跳；
//! - **抬升不看缺口**：旧路径按 p2p + 死区算 needed，单包尖峰被早到的反弹放大成 p2p，
//!   或者反过来只涨一块；也没有「欠载过就不许再降到这之下」的记忆。
//!
//! # 备选方案与被否掉的理由
//!
//! - **A. 只把 aoip 控制器的 cooldown_ns 调到 30 s**：写范围之外，而且它拿不到欠载证据
//!   （floor 记忆无处落地），下调判据依旧是 p2p 波动 —— 震荡周期会变长，不会消失。
//! - **B. 欠载后直接把目标顶到 max_frames**：用户明确反对「拿延迟换指标」（T320a 已定稿
//!   目标 = 实测峰峰值 + 余量），顶格会让这条流永久多付 20+ ms。
//! - **C. 周期性盲探（每 N 分钟降一块试）**：每次失败探测都是一次可听静音；2026-12-11 的
//!   裁决（证据触发、不做周期盲探）明确否掉。
//! - **D（采用）驻留 + 证据 floor + 按实测缺口一次到位**：抬升有证据（迟到尖峰或真欠载）就
//!   一步到量，下调必须「上次抬升之后 0 欠载且持续 >= 10 个驻留（300 s）」，且永不降到
//!   floor = 最近一次欠载证据时的目标 + 1 块余量 之下。
//!
//! # 收敛判据（本文件的全部规则；每条都有测试）
//!
//! 记号：block_frames = 一块帧数，block_ns = 一块时长，margin = 1 块
//! （沿用 MARGIN_BLOCKS 语义，见 khaen_aoip_aes67::latency 注释，不推翻）。
//!
//! - **缺口估计** deficit(late_ns) = (ceil(late_ns / block_ns) + 1) * block_frames，其中
//!   late = max(本窗口迟到峰值, 自上次时间线重建以来的累计迟到峰值)。
//!   为什么用「最大迟到」而不是 p2p：本环的偏差是**相邻包的到达差值**（不含锚点平移），
//!   而缓冲深度只被「迟到方向」吃掉（早到只会把水位垫高）。p2p 会把「一包晚 + 下一包早」
//!   算成两倍抖动，导致目标白多一块 —— 设备实测那个 3.5 ms 单包尖峰正是这种形状。
//! - **underrun_raise**（有真欠载证据）：needed = max(deficit, align_up(target + margin))，
//!   即「至少再涨一块」，缺口更大就一步到缺口。**不受驻留限制**（真缺口是最高级别证据，
//!   而且抬升是单调的、不会震荡）；但下一次「欠载但缺口不再变大」的抬升要等驻留，防止
//!   ASRC 还在爬升时按块连涨到上限（那正是「拿延迟换指标」）。
//! - **deficit_raise**（没有欠载，只是迟到峰值超过目标）：deficit > target 才抬，抬到
//!   deficit，**受驻留限制**（缓冲还没被击穿，等 30 s 没有代价）。
//! - **drain_after_stable**（下调）：同时满足才降，且**每次只降 1 块**：
//!   ① 距上次任何调整 >= dwell_ns（默认 30 s）；
//!   ② 自上次抬升以来欠载 == 0，且这段干净状态已持续 >= lower_stable_ns（10 × 驻留 = 300 s）；
//!   ③ 最近一个窗口的 deficit 比目标低至少 1 块（「目标明显高于最近需求」）；
//!   ④ 降完仍 >= floor_frames（否则给 floor_guard，目标不动）。
//! - **floor_guard**：floor_frames = 最近一次欠载证据时的目标 + margin。这是失败记忆：
//!   降到这之下等于再赌一次已经证实会欠载的档位。它**不按时间衰减**（用户要的是「不再震荡」，
//!   不是「定时再试」）；只有下一次更高的欠载证据会把它抬得更高。
//! - **上限**：目标永远 <= min(config.max_frames, 1536)；被截住时 capped = true、
//!   last_decision = capped_at_max，**不静默**。生产环的 max_frames 由抖动环余量推导
//!   （见 AdaptiveConfig::for_ring），所以「1536」只是绝对上限，实际可用值可能更小。
//!
//! # 实时约束
//!
//! [AdaptiveLatency::poll] 与 [AdaptiveLatency::note_underrun] 只在构造期分配好的状态上做
//! 整数运算：**零分配、零锁、无 IO、无日志、不 panic**（除零/非法块参数一律返回 None）。
//!
//! # 违背信号（出现下面任何一条就说明实现跑偏了）
//!
//! - 调整次数回到「每秒一次」量级，或同一路流两次调整间隔 < 驻留（欠载升级例外除外）；
//! - 目标长期停在 max_frames（说明在拿延迟换 underrun，而不是「刚好够」）；
//! - 下调发生在 floor_frames 之下；或 300 s 内出现「抬升 -> 下调」；
//! - 状态里 floor_frames 有值、last_underrun_at_ns 却一直是 0（证据丢了）。

use crate::input_probe::ProbeWindow;
use khaen_aoip_aes67::latency::{Reason, MARGIN_BLOCKS};

/// 自适应目标的**绝对**上限（帧）：32 ms @48k = 1536 帧。
///
/// 与 khaen_aoip_aes67::latency::ControllerConfig::default().max_frames 同值（那边是控制器
/// 自己的上限）；生产环还受抖动环余量约束，实际 max_frames 取两者较小值
/// （[AdaptiveConfig::for_ring]）。
pub const ABSOLUTE_MAX_TARGET_FRAMES: u64 = 1_536;

/// 两次调整之间的最小驻留（ns）：30 s。用户要求的「不许秒级震荡」。
pub const DEFAULT_DWELL_NS: u64 = 30_000_000_000;

/// 下调要求「自上次抬升以来 0 欠载」持续多少个驻留：10 个 = 300 s（发送端给的更严判据）。
pub const LOWER_STABLE_DWELLS: u64 = 10;

/// 启动预热（ns）：只测量、不决策（真欠载除外）。与旧生产配置一致（3 s）。
pub const DEFAULT_STARTUP_NS: u64 = 3_000_000_000;

/// 控制器配置（构造期定死，运行期不改）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaptiveConfig {
    /// 预热时长（ns）：窗口内只测量、不决策；真欠载证据会立即结束预热。
    pub startup_ns: u64,
    /// 目标下限（帧）。
    pub min_frames: u64,
    /// 目标上限（帧）：绝对上限另由 [ABSOLUTE_MAX_TARGET_FRAMES] 兜底。
    pub max_frames: u64,
    /// 余量（帧）。按块向上取整且至少 [MARGIN_BLOCKS] 块（沿用 T292 的语义：块分辨率下
    /// 小于一块的余量等于没配）。它只在缺口估计与 floor 里各加一次，不在别处重复加。
    pub deadband_frames: u64,
    /// 两次调整之间的最小驻留（ns）。
    pub dwell_ns: u64,
    /// 下调需要的「自上次抬升以来 0 欠载」持续时长（ns）。
    pub lower_stable_ns: u64,
    /// 单次下调步长（帧）：≤ 1 块（块分辨率下「一档」就是一块）。
    pub lower_step_frames: u64,
    /// 单次上调步长上限（帧）：保证「两步内收敛」到任意可达目标
    /// （默认 8 块 = 1024 帧，两倍于 1536 − 128 的范围）。
    pub raise_step_cap_frames: u64,
}

impl AdaptiveConfig {
    /// 生产环的配置：由块长与抖动环容量推导上下界与步长。
    ///
    /// max_frames 与旧实现**同式**（不推翻既有语义）：环里必须留 4 块余量给「播放延迟之外
    /// 的抖动」（这也是 set_target_fill_frames 的夹取上界），再压到环容量的 3/4；最后与
    /// [ABSOLUTE_MAX_TARGET_FRAMES] 取小。生产配置（128 帧块、4 ms 目标 -> 环 1024）得到的
    /// 上限是 **512 帧 = 10.67 ms**：多一点也没有，再多要用户点头改环/配置。
    pub fn for_ring(block_frames: u64, ring_frames: u64) -> Self {
        let block = block_frames.max(1);
        let ring = ring_frames.max(block);
        let max_frames = ring
            .saturating_sub(4 * block)
            .min(ring * 3 / 4)
            .max(block)
            .min(ABSOLUTE_MAX_TARGET_FRAMES);
        Self {
            startup_ns: DEFAULT_STARTUP_NS,
            min_frames: block,
            max_frames,
            deadband_frames: block,
            dwell_ns: DEFAULT_DWELL_NS,
            lower_stable_ns: DEFAULT_DWELL_NS.saturating_mul(LOWER_STABLE_DWELLS),
            lower_step_frames: block,
            raise_step_cap_frames: block.saturating_mul(8),
        }
    }

    /// 生效的目标上下界（min > max 的坏配置收敛成单点，不 panic、不静默越界）。
    pub fn bounds(&self) -> (u64, u64) {
        if self.min_frames <= self.max_frames {
            (self.min_frames, self.max_frames)
        } else {
            (self.max_frames, self.max_frames)
        }
    }
}

impl Default for AdaptiveConfig {
    /// 与生产配置同量级的默认值（测试/离线用；生产请走 [AdaptiveConfig::for_ring]）。
    fn default() -> Self {
        Self {
            startup_ns: DEFAULT_STARTUP_NS,
            min_frames: 128,
            max_frames: ABSOLUTE_MAX_TARGET_FRAMES,
            deadband_frames: 128,
            dwell_ns: DEFAULT_DWELL_NS,
            lower_stable_ns: DEFAULT_DWELL_NS.saturating_mul(LOWER_STABLE_DWELLS),
            lower_step_frames: 128,
            raise_step_cap_frames: 1_024,
        }
    }
}

/// 一次**已生效**调整的细粒度原因（状态/证据用；机读，别翻译）。
///
/// 与 [Reason] 的分工：Reason 是 aoip crate 的三分类（startup/raise/lower），
/// rt-host 的状态 JSON 已按它成契约；这里是 host 侧的**四分类**，回答「为什么是这个目标值」。
/// floor_guard 不会出现在调整记录里（它表示「这次下调被拒绝、目标没变」，
/// 记录 T292 的「一次调整 = 一次可听事件」不变量，所以只出现在 last_decision 中）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaptiveCause {
    /// 真欠载证据触发的抬升（至少 +1 块；缺口更大时一步到缺口）。
    UnderrunRaise,
    /// 只有迟到峰值证据、没有欠载的抬升（一步到缺口，受驻留限制）。
    DeficitRaise,
    /// 300 s 无欠载 + 目标明显高于最近需求时的缓慢下调（每次 ≤ 1 块）。
    DrainAfterStable,
    /// 下调被失败记忆挡住（candidate < floor_frames），目标保持不变。
    FloorGuard,
}

impl AdaptiveCause {
    /// 稳定名字（状态出口；机读，别翻译）。
    pub const fn as_str(self) -> &'static str {
        match self {
            AdaptiveCause::UnderrunRaise => "underrun_raise",
            AdaptiveCause::DeficitRaise => "deficit_raise",
            AdaptiveCause::DrainAfterStable => "drain_after_stable",
            AdaptiveCause::FloorGuard => "floor_guard",
        }
    }

    /// 单字节编码（快照单元的原子槽位用；0 = 空槽/未知）。
    pub(crate) const fn code(self) -> u8 {
        match self {
            AdaptiveCause::UnderrunRaise => 1,
            AdaptiveCause::DeficitRaise => 2,
            AdaptiveCause::DrainAfterStable => 3,
            AdaptiveCause::FloorGuard => 4,
        }
    }

    /// 单字节解码（未知码按 UnderrunRaise 兜底；只可能出现在撕裂读里）。
    pub(crate) const fn from_code(code: u8) -> Self {
        match code {
            2 => AdaptiveCause::DeficitRaise,
            3 => AdaptiveCause::DrainAfterStable,
            4 => AdaptiveCause::FloorGuard,
            _ => AdaptiveCause::UnderrunRaise,
        }
    }
}

/// 最近一次**决策**（含被拒绝/被截住的决策）的原因：状态里回答「为什么现在是这个目标」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdaptiveDecision {
    /// 还没有决策过（刚构造）。
    None,
    /// 预热窗口内：只测量、不决策。
    WarmingUp,
    /// 本轮没有探针窗口（没有包/窗口刚被时间线重建作废）：不决策。
    NoWindow,
    /// 欠载证据触发的抬升（见 [AdaptiveCause::UnderrunRaise]）。
    UnderrunRaise,
    /// 迟到峰值触发的抬升（见 [AdaptiveCause::DeficitRaise]）。
    DeficitRaise,
    /// 证据充分时的 1 块下调。
    DrainAfterStable,
    /// 下调被 floor 挡住（目标不动）。
    FloorGuard,
    /// 距上次调整不足驻留时间（抬升/下调都算）。
    DwellHold,
    /// 目标已经覆盖需求（不需要调整）。
    NeededMet,
    /// 「自上次抬升以来 0 欠载」还没持续够 lower_stable_ns（300 s）。
    StableHold,
    /// 缺口要求超过 max_frames：停在上限，**不静默**。
    CappedAtMax,
}

impl AdaptiveDecision {
    /// 稳定名字（状态出口；机读，别翻译）。
    pub const fn as_str(self) -> &'static str {
        match self {
            AdaptiveDecision::None => "none",
            AdaptiveDecision::WarmingUp => "warming_up",
            AdaptiveDecision::NoWindow => "no_window",
            AdaptiveDecision::UnderrunRaise => AdaptiveCause::UnderrunRaise.as_str(),
            AdaptiveDecision::DeficitRaise => AdaptiveCause::DeficitRaise.as_str(),
            AdaptiveDecision::DrainAfterStable => AdaptiveCause::DrainAfterStable.as_str(),
            AdaptiveDecision::FloorGuard => AdaptiveCause::FloorGuard.as_str(),
            AdaptiveDecision::DwellHold => "dwell_hold",
            AdaptiveDecision::NeededMet => "needed_met",
            AdaptiveDecision::StableHold => "stable_hold",
            AdaptiveDecision::CappedAtMax => "capped_at_max",
        }
    }

    /// 单字节编码（快照单元的原子槽位用）。
    pub(crate) const fn code(self) -> u8 {
        match self {
            AdaptiveDecision::None => 0,
            AdaptiveDecision::WarmingUp => 1,
            AdaptiveDecision::NoWindow => 2,
            AdaptiveDecision::UnderrunRaise => 3,
            AdaptiveDecision::DeficitRaise => 4,
            AdaptiveDecision::DrainAfterStable => 5,
            AdaptiveDecision::FloorGuard => 6,
            AdaptiveDecision::DwellHold => 7,
            AdaptiveDecision::NeededMet => 8,
            AdaptiveDecision::StableHold => 9,
            AdaptiveDecision::CappedAtMax => 10,
        }
    }

    /// 单字节解码（未知码按 [AdaptiveDecision::None] 兜底；只可能出现在撕裂读里）。
    pub(crate) const fn from_code(code: u8) -> Self {
        match code {
            1 => AdaptiveDecision::WarmingUp,
            2 => AdaptiveDecision::NoWindow,
            3 => AdaptiveDecision::UnderrunRaise,
            4 => AdaptiveDecision::DeficitRaise,
            5 => AdaptiveDecision::DrainAfterStable,
            6 => AdaptiveDecision::FloorGuard,
            7 => AdaptiveDecision::DwellHold,
            8 => AdaptiveDecision::NeededMet,
            9 => AdaptiveDecision::StableHold,
            10 => AdaptiveDecision::CappedAtMax,
            _ => AdaptiveDecision::None,
        }
    }
}

/// 一次决策（**已生效**；不生效的决策不会返回）。记录里带足解释字段：
/// 为什么（reason/cause）、凭多少证据（deficit_frames）、安全线在哪（floor_frames）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Adjustment {
    /// 调整前的目标（帧）。
    pub before_frames: u64,
    /// 调整后的目标（帧）；恒 != before_frames（没变化就不是事件，T292）。
    pub target_frames: u64,
    /// 三分类（rt-host 状态契约用）。
    pub reason: Reason,
    /// 四分类（host 状态/证据用）。
    pub cause: AdaptiveCause,
    /// 决策时刻（ns；与收包到达时刻同一个单调钟）。
    pub at_ns: u64,
    /// 本次决策依据的缺口估计（帧）：抬升 = 迟到峰值推出的 needed；下调 = 最近窗口的 needed。
    pub deficit_frames: u64,
    /// 本次决策时的失败记忆（帧；0 = 还没有欠载证据）。
    pub floor_frames: u64,
}

/// 控制器强度状态（状态出口用，字段名与 input_buffers 契约一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaptiveStatus {
    /// fixed | adaptive
    pub mode: &'static str,
    /// default | config（让用户知道这个值是他设的还是默认的）
    pub mode_source: &'static str,
    /// 当前目标延迟（帧）。关闭时为调用方给的固定值。
    pub target_frames: u64,
    /// 是否仍在启动预热（界面显示「预热中」）。
    pub starting: bool,
    /// 失败记忆（帧）：允许下调的安全线下限；0 = 还没有欠载证据。
    pub floor_frames: u64,
    /// 最近一次欠载证据的时刻（ns）；0 = 没有或调用方不给时钟。
    pub last_underrun_at_ns: u64,
    /// 最近一次决策的原因（含被拒绝/被截住的）：回答「为什么现在是这个目标」。
    pub last_decision: AdaptiveDecision,
    /// 是否被上限截住过（缺口比 max_frames 还大）。
    pub capped: bool,
    /// 生效上限（帧）；fixed 模式为 0（无控制器）。
    pub max_frames: u64,
}

impl AdaptiveStatus {
    fn fixed(fixed_frames: u64) -> Self {
        Self {
            mode: "fixed",
            mode_source: "default",
            target_frames: fixed_frames,
            starting: false,
            floor_frames: 0,
            last_underrun_at_ns: 0,
            last_decision: AdaptiveDecision::None,
            capped: false,
            max_frames: 0,
        }
    }
}

/// 控制阶段：预热只测量，稳态才决策。
#[derive(Clone, Copy, Debug)]
enum Phase {
    /// 预热直到 until_ns。
    Starting { until_ns: u64 },
    /// 稳态。
    Steady,
}

/// 自适应延迟控制器（单流一个实例；不共享、不加锁）。
#[derive(Debug)]
struct Controller {
    config: AdaptiveConfig,
    phase: Phase,
    target_frames: u64,
    /// 第一次轮询的时刻（ns；0 = 还没有过时钟）。下调的 300 s 判据以它为起点兜底。
    started_at_ns: u64,
    /// 最近一次**已生效**调整的时刻（ns；0 = 从未调整）。驻留判据用它。
    last_change_ns: u64,
    /// 最近一次抬升的时刻（ns；0 = 从未抬升）。
    last_raise_ns: u64,
    /// 最近一次下调的时刻（ns；0 = 从未下调）。
    last_lower_ns: u64,
    /// 自上次抬升以来观察到的欠载块数（抬升时清零）。
    underruns_since_raise: u64,
    /// 最近一次欠载证据的时刻（ns；0 = 没有或没有时钟）。
    last_underrun_at_ns: u64,
    /// 失败记忆：最近一次欠载证据时的目标 + margin（帧；0 = 还没有欠载证据）。
    floor_frames: u64,
    /// 缺口是否曾超过 max_frames（到顶后不再增长，状态要能看出 capped）。
    capped: bool,
    /// 最近一次决策的原因（含被拒绝/被截住的）。
    last_decision: AdaptiveDecision,
    /// 尚未被 [Controller::observe] 消费的欠载块数（[AdaptiveLatency::note_underrun] 写入）。
    pending_underruns: u64,
    /// 上述欠载块的最近时刻（ns；0 = 调用方没有时钟）。
    pending_underrun_at_ns: u64,
}

impl Controller {
    fn new(config: AdaptiveConfig, target_frames: u64) -> Self {
        let (low, high) = config.bounds();
        Self {
            config,
            phase: Phase::Starting {
                until_ns: config.startup_ns,
            },
            target_frames: target_frames.clamp(low, high),
            started_at_ns: 0,
            last_change_ns: 0,
            last_raise_ns: 0,
            last_lower_ns: 0,
            underruns_since_raise: 0,
            last_underrun_at_ns: 0,
            floor_frames: 0,
            capped: false,
            last_decision: AdaptiveDecision::None,
            pending_underruns: 0,
            pending_underrun_at_ns: 0,
        }
    }

    fn target_frames(&self) -> u64 {
        self.target_frames
    }

    fn is_starting(&self) -> bool {
        matches!(self.phase, Phase::Starting { .. })
    }

    /// 余量（帧）：deadband_frames 按块向上取整、至少 [MARGIN_BLOCKS] 块（T292 语义）。
    fn margin_frames(&self, block_frames: u64) -> u64 {
        let block = block_frames.max(1);
        self.config
            .deadband_frames
            .div_ceil(block)
            .max(MARGIN_BLOCKS)
            .saturating_mul(block)
    }

    /// 缺口估计的**未夹取**值（帧）：(ceil(late / 块时长) + 1 块余量) × 块帧数。
    ///
    /// 为什么要单独留一份未夹取值：上限截断（capped）只有在这里才看得出来 ——
    /// 夹取之后 needed 永远不会超过 max_frames，状态就再也说不出「缺口比上限还大」。
    fn needed_raw(&self, late_ns: u64, block_frames: u64, block_ns: u64) -> u64 {
        if block_frames == 0 || block_ns == 0 {
            return 0;
        }
        let margin = self.margin_frames(block_frames);
        let late_blocks = late_ns.div_ceil(block_ns);
        let margin_blocks = margin.div_ceil(block_frames).max(MARGIN_BLOCKS);
        late_blocks
            .saturating_add(margin_blocks)
            .saturating_mul(block_frames)
    }

    /// 缺口估计（帧）：needed_raw 夹进 [min, max]。
    fn deficit_frames(&self, late_ns: u64, block_frames: u64, block_ns: u64) -> u64 {
        let (low, high) = self.config.bounds();
        self.needed_raw(late_ns, block_frames, block_ns)
            .clamp(low.min(high), high)
    }

    /// 距上次任何调整是否已过驻留（从未调整过 = 立即允许：第一个决定不能被驻留拖住）。
    fn dwell_elapsed(&self, now_ns: u64) -> bool {
        self.last_change_ns == 0
            || now_ns.saturating_sub(self.last_change_ns) >= self.config.dwell_ns
    }

    /// 下调判据的干净状态起点：最近一次抬升/下调/启动的最晚时刻。
    fn stable_anchor_ns(&self) -> u64 {
        self.last_raise_ns
            .max(self.last_lower_ns)
            .max(self.started_at_ns)
    }

    /// 消费 [AdaptiveLatency::note_underrun] 记下的欠载证据：更新失败记忆与计数。
    fn take_underrun_evidence(&mut self, margin_frames: u64) -> bool {
        if self.pending_underruns == 0 {
            return false;
        }
        self.underruns_since_raise = self
            .underruns_since_raise
            .saturating_add(self.pending_underruns);
        if self.pending_underrun_at_ns > self.last_underrun_at_ns {
            self.last_underrun_at_ns = self.pending_underrun_at_ns;
        }
        self.pending_underruns = 0;
        self.pending_underrun_at_ns = 0;
        // 失败记忆：最近一次欠载证据发生时的目标 + 一块余量 = 允许下调的安全线下限。
        // 它不按时间衰减（「定时再试」= 周期盲探，用户明确否掉），只被更强的欠载证据抬高。
        self.floor_frames = self.target_frames.saturating_add(margin_frames);
        true
    }

    /// 把目标抬到 needed：夹到上限、并按单步上限钳住（保证两步内收敛）。
    /// 返回实际可达的新目标（可能 == 当前目标，表示已在上限/已到步长之外）。
    fn plan_raise(&mut self, needed: u64, over_max: bool, block_frames: u64) -> u64 {
        let (_, high) = self.config.bounds();
        let step_cap = self.config.raise_step_cap_frames.max(block_frames);
        let target = needed
            .min(high)
            .min(self.target_frames.saturating_add(step_cap));
        if over_max || needed > high {
            self.capped = true;
        }
        target.max(self.target_frames)
    }

    /// 应用一次抬升并产出记录。
    fn apply_raise(
        &mut self,
        new_target: u64,
        cause: AdaptiveCause,
        deficit_frames: u64,
        now_ns: u64,
    ) -> Adjustment {
        let before = self.target_frames;
        self.target_frames = new_target;
        self.last_change_ns = now_ns;
        self.last_raise_ns = now_ns;
        // 抬升是「重新开始计数」的时刻：自上次抬升以来的欠载从 0 起算。
        self.underruns_since_raise = 0;
        self.last_decision = match cause {
            AdaptiveCause::UnderrunRaise => AdaptiveDecision::UnderrunRaise,
            _ => AdaptiveDecision::DeficitRaise,
        };
        if self.capped {
            self.last_decision = AdaptiveDecision::CappedAtMax;
        }
        Adjustment {
            before_frames: before,
            target_frames: new_target,
            reason: Reason::Raise,
            cause,
            at_ns: now_ns,
            deficit_frames,
            floor_frames: self.floor_frames,
        }
    }

    /// 一步决策：吃一个（可选的）偏差窗口 + 欠载证据 + 当前时刻，必要时产出一条调整。
    ///
    /// - window：自上次轮询以来的到达偏差窗口（None = 没有样本/窗口被时间线重建作废）。
    /// - cumulative_peak_ns：自上次时间线重建以来的累计最大迟到（ns；None = 没有样本）。
    ///   抬升用它与窗口峰值的较大者：单次轮询只覆盖几毫秒，偶尔的迟到尖峰在窗口里可能
    ///   只出现一次，而欠载恰恰由这种尖峰造成。
    /// - now_ns：与到达时刻同一个单调钟（ns）。
    fn observe(
        &mut self,
        window: Option<ProbeWindow>,
        cumulative_peak_ns: Option<i64>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> Option<Adjustment> {
        if block_frames == 0 || block_ns == 0 {
            return None;
        }
        if self.started_at_ns == 0 && now_ns > 0 {
            self.started_at_ns = now_ns;
        }
        let margin_frames = self.margin_frames(block_frames);
        let underrun_evidence = self.take_underrun_evidence(margin_frames);

        // 迟到峰值：窗口峰值与累计峰值取大（都截到非负：早到不构成缺口）。
        let late_ns = window
            .map(|window| window.max_ns)
            .unwrap_or(0)
            .max(cumulative_peak_ns.unwrap_or(0))
            .max(0) as u64;
        let (low, high) = self.config.bounds();
        let need_raw = self.needed_raw(late_ns, block_frames, block_ns);
        let deficit_frames = need_raw.clamp(low.min(high), high);
        let over_max = need_raw > high;

        // 预热：只测量、不决策；真欠载证据让预热立即结束（缺口就是证据，不等于偏差虚高）。
        if let Phase::Starting { until_ns } = self.phase {
            if now_ns < until_ns && !underrun_evidence {
                self.last_decision = if window.is_some() {
                    AdaptiveDecision::WarmingUp
                } else {
                    AdaptiveDecision::NoWindow
                };
                return None;
            }
            self.phase = Phase::Steady;
        }

        // ---- 抬升 ----
        if underrun_evidence {
            let by_margin = align_up(
                self.target_frames.saturating_add(margin_frames),
                block_frames,
            );
            let needed = by_margin.max(deficit_frames);
            if needed <= self.target_frames {
                // 目标已经容得下：欠载来自丢包/时间线跳变，抬目标治不了（设计 §13.9b），
                // 但 floor 已经抬高，下调判据会跟着变严。
                self.last_decision = AdaptiveDecision::NeededMet;
                return None;
            }
            // 真缺口且缺口比当前目标还大 = 最高级别证据：立即一步到缺口（不受驻留限制）。
            // 欠载但缺口没变大 = 可能是 ASRC 还在爬升，按驻留一次一块地涨，防止连涨到上限。
            let escalation = deficit_frames > self.target_frames;
            if !escalation && !self.dwell_elapsed(now_ns) {
                self.last_decision = AdaptiveDecision::DwellHold;
                return None;
            }
            let new_target = self.plan_raise(needed, over_max, block_frames);
            if new_target <= self.target_frames {
                // 缺口要的更多、但上限已经顶住：不是一次调整（数值没变不是事件，T292），
                // 但状态必须说清是被上限挡住的。
                self.last_decision = if self.capped {
                    AdaptiveDecision::CappedAtMax
                } else {
                    AdaptiveDecision::NeededMet
                };
                return None;
            }
            return Some(self.apply_raise(
                new_target,
                AdaptiveCause::UnderrunRaise,
                deficit_frames,
                now_ns,
            ));
        }

        if deficit_frames > self.target_frames {
            if !self.dwell_elapsed(now_ns) {
                self.last_decision = AdaptiveDecision::DwellHold;
                return None;
            }
            let new_target = self.plan_raise(deficit_frames, over_max, block_frames);
            if new_target > self.target_frames {
                return Some(self.apply_raise(
                    new_target,
                    AdaptiveCause::DeficitRaise,
                    deficit_frames,
                    now_ns,
                ));
            }
            self.last_decision = if self.capped {
                AdaptiveDecision::CappedAtMax
            } else {
                AdaptiveDecision::NeededMet
            };
            return None;
        }

        // ---- 下调（drain_after_stable）----
        if !self.dwell_elapsed(now_ns) {
            self.last_decision = AdaptiveDecision::DwellHold;
            return None;
        }
        if self.underruns_since_raise > 0 {
            // 上次抬升之后又欠载过：干净窗口被打断，按发送端给的更严判据不降。
            self.last_decision = AdaptiveDecision::StableHold;
            return None;
        }
        if now_ns.saturating_sub(self.stable_anchor_ns()) < self.config.lower_stable_ns {
            self.last_decision = AdaptiveDecision::StableHold;
            return None;
        }
        let Some(window) = window else {
            self.last_decision = AdaptiveDecision::NoWindow;
            return None;
        };
        // 「当前目标明显高于最近观测到的需求」：只用一个**最近窗口**（不是累计峰值）——
        // 累计峰值会把历史尖峰永远算进需求里，目标就再也降不下来。
        let recent_frames =
            self.deficit_frames(window.max_ns.max(0) as u64, block_frames, block_ns);
        let step = self.config.lower_step_frames.min(block_frames).max(1);
        // 一次最多降一档，且不能降到「最近观测到的需求」之下（需求 = 迟到 + 一块余量）。
        let candidate = self
            .target_frames
            .saturating_sub(step)
            .max(recent_frames)
            .max(low);
        if candidate >= self.target_frames {
            // 目标已经贴着最近需求：没有可降的余量。
            self.last_decision = AdaptiveDecision::NeededMet;
            return None;
        }
        if candidate < self.floor_frames {
            // 失败记忆优先于一切证据：降到这一档已经证实会欠载（§14.5）。
            self.last_decision = AdaptiveDecision::FloorGuard;
            return None;
        }
        let before = self.target_frames;
        self.target_frames = candidate;
        self.last_change_ns = now_ns;
        self.last_lower_ns = now_ns;
        self.last_decision = AdaptiveDecision::DrainAfterStable;
        Some(Adjustment {
            before_frames: before,
            target_frames: candidate,
            reason: Reason::Lower,
            cause: AdaptiveCause::DrainAfterStable,
            at_ns: now_ns,
            deficit_frames: recent_frames,
            floor_frames: self.floor_frames,
        })
    }

    fn note_underrun(&mut self, now_ns: u64) {
        self.pending_underruns = self.pending_underruns.saturating_add(1);
        if now_ns > self.pending_underrun_at_ns {
            self.pending_underrun_at_ns = now_ns;
        }
    }

    fn status(&self) -> AdaptiveStatus {
        AdaptiveStatus {
            mode: "adaptive",
            mode_source: "config",
            target_frames: self.target_frames,
            starting: self.is_starting(),
            floor_frames: self.floor_frames,
            last_underrun_at_ns: self.last_underrun_at_ns,
            last_decision: self.last_decision,
            capped: self.capped,
            max_frames: self.config.bounds().1,
        }
    }
}

/// 按块向上取整（block_frames 必须 > 0，调用方已保证）。
fn align_up(frames: u64, block_frames: u64) -> u64 {
    frames.div_ceil(block_frames).saturating_mul(block_frames)
}

/// 生产链的自适应延迟（**默认就是 disabled**，即「固定 4 ms、每路自锚」不变）。
///
/// 关闭时连窗口都不取、不决策、不写 setpoint（Aes67Input::poll_adaptive_inner 第一行就返回）。
#[derive(Debug)]
pub struct AdaptiveLatency {
    controller: Option<Controller>,
}

impl AdaptiveLatency {
    /// 默认状态：关闭。不分配、不决策、不改变任何行为。
    pub fn disabled() -> Self {
        Self { controller: None }
    }

    /// 显式开启（只有配置说了才走这里）。
    pub fn enabled(config: AdaptiveConfig, target_frames: u64) -> Self {
        Self {
            controller: Some(Controller::new(config, target_frames)),
        }
    }

    /// 是否在跑自适应（状态出口用）。
    pub fn is_enabled(&self) -> bool {
        self.controller.is_some()
    }

    /// 当前目标延迟（帧）。关闭时返回 None（调用方用配置值）。
    pub fn target_frames(&self) -> Option<u64> {
        self.controller.as_ref().map(Controller::target_frames)
    }

    /// 是否仍在启动预热（窗口内只测量、不决策）。
    pub fn is_starting(&self) -> bool {
        self.controller
            .as_ref()
            .is_some_and(Controller::is_starting)
    }

    /// RT：记一个欠载块（fill_block 的 BlockStatus::Underrun）。
    ///
    /// 这是「失败记忆」与「欠载抬升」的唯一证据来源；关闭时零成本（一次 is_some）。
    pub fn note_underrun(&mut self, now_ns: u64) {
        if let Some(controller) = self.controller.as_mut() {
            controller.note_underrun(now_ns);
        }
    }

    /// 一步决策：吃窗口/累计峰值/时刻，必要时产出一条调整。**不应用**——应用由调用方在块边界做。
    pub fn poll(
        &mut self,
        window: Option<ProbeWindow>,
        cumulative_peak_ns: Option<i64>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> Option<Adjustment> {
        let controller = self.controller.as_mut()?;
        controller.observe(window, cumulative_peak_ns, now_ns, block_frames, block_ns)
    }

    /// 一步到位：决策 -> 把新目标交给调用方（apply 只在真有调整时被调用一次）。
    ///
    /// 返回是否真的发生了一次调整（用于计数/日志，不参与控制）。
    pub fn poll_and_apply<F: FnOnce(u64)>(
        &mut self,
        window: Option<ProbeWindow>,
        cumulative_peak_ns: Option<i64>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
        apply: F,
    ) -> bool {
        match self.poll(window, cumulative_peak_ns, now_ns, block_frames, block_ns) {
            Some(decision) => {
                apply(decision.target_frames);
                true
            }
            None => false,
        }
    }

    /// 出状态。关闭时 mode = "fixed"、mode_source = "default"、starting = false。
    pub fn status(&self, fixed_frames: u64) -> AdaptiveStatus {
        match &self.controller {
            None => AdaptiveStatus::fixed(fixed_frames),
            Some(controller) => controller.status(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = 128;
    const BLOCK_NS: u64 = 2_666_666;
    const MS: u64 = 1_000_000;

    fn config() -> AdaptiveConfig {
        // 生产配置同式：128 帧块 + 1024 帧环 => 上限 512 帧（10.67 ms）。
        AdaptiveConfig::for_ring(BLOCK, 1024)
    }

    fn window(min_ns: i64, max_ns: i64) -> ProbeWindow {
        ProbeWindow {
            min_ns,
            max_ns,
            samples: 100,
        }
    }

    /// 「没有迟到」：窗口 max = 0（负 = 早到，不构成缺口）。注意 max > 0 时缺口估计
    /// 按块向上取整会多出一块，这是块分辨率的既有语义，测试里要区分「零迟到」与「几十微秒」。
    fn calm() -> ProbeWindow {
        window(-500_000, 0)
    }

    #[test]
    fn disabled_by_default_and_never_decides() {
        let mut adaptive = AdaptiveLatency::disabled();
        assert!(!adaptive.is_enabled());
        assert_eq!(adaptive.target_frames(), None);
        assert!(!adaptive.is_starting());
        assert!(adaptive
            .poll(
                Some(window(0, 50_000_000)),
                None,
                10_000 * MS,
                BLOCK,
                BLOCK_NS
            )
            .is_none());
        adaptive.note_underrun(1_000 * MS);
        assert!(adaptive
            .poll(
                Some(window(0, 50_000_000)),
                None,
                11_000 * MS,
                BLOCK,
                BLOCK_NS
            )
            .is_none());
        let status = adaptive.status(192);
        assert_eq!(status.mode, "fixed");
        assert_eq!(status.mode_source, "default");
        assert_eq!(status.target_frames, 192);
        assert!(!status.starting);
        assert_eq!(status.floor_frames, 0);
        assert_eq!(status.last_decision, AdaptiveDecision::None);
    }

    #[test]
    fn enabled_controller_starts_in_warmup() {
        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        assert!(adaptive.is_enabled());
        assert_eq!(adaptive.target_frames(), Some(192));
        assert!(adaptive.is_starting(), "3 s 预热窗口内仍在 Starting");
        assert!(adaptive
            .poll(
                Some(window(0, 80_000_000)),
                None,
                1_000 * MS,
                BLOCK,
                BLOCK_NS
            )
            .is_none());
        assert!(adaptive.is_starting());
        assert_eq!(
            adaptive.status(192).last_decision,
            AdaptiveDecision::WarmingUp
        );
    }

    /// 驻留是最后一个安全属性：同一秒内最多一次调整；关闭时回调一次都不触发。
    #[test]
    fn poll_and_apply_is_dwell_limited_and_silent_when_disabled() {
        let mut disabled = AdaptiveLatency::disabled();
        let mut applied = 0usize;
        let fired = disabled.poll_and_apply(
            Some(window(0, 100_000_000)),
            None,
            1_000 * MS,
            BLOCK,
            BLOCK_NS,
            |_| applied += 1,
        );
        assert!(!fired);
        assert_eq!(applied, 0);

        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        let mut raises = 0usize;
        let first = adaptive.poll_and_apply(
            Some(window(0, 7_374_000)),
            None,
            4_000 * MS,
            BLOCK,
            BLOCK_NS,
            |_| raises += 1,
        );
        assert!(first);
        assert_eq!(raises, 1);
        assert_eq!(adaptive.target_frames(), Some(512));
        let second = adaptive.poll_and_apply(
            Some(window(0, 7_374_000)),
            None,
            5_000 * MS,
            BLOCK,
            BLOCK_NS,
            |_| raises += 1,
        );
        assert!(!second, "驻留期内不允许第二次抬升");
        assert_eq!(raises, 1);
        assert_eq!(
            adaptive.status(192).last_decision,
            AdaptiveDecision::DwellHold
        );
    }

    /// 缺口公式：迟到先按块向上取整，再加一块余量，最后夹到 [min, max]。
    #[test]
    fn deficit_frames_rounds_late_evidence_up_to_blocks_plus_one_margin() {
        let controller = Controller::new(config(), 192);
        assert_eq!(controller.deficit_frames(800_000, BLOCK, BLOCK_NS), 256);
        assert_eq!(controller.deficit_frames(7_374_000, BLOCK, BLOCK_NS), 512);
        // 生产环上限 512：5 块（640）被夹到 512，且 needed_raw 仍能说明「缺口更大」。
        assert_eq!(controller.deficit_frames(10_200_000, BLOCK, BLOCK_NS), 512);
        assert_eq!(controller.needed_raw(10_200_000, BLOCK, BLOCK_NS), 640);
        assert_eq!(controller.deficit_frames(0, BLOCK, BLOCK_NS), 128);
        assert_eq!(controller.deficit_frames(200_000_000, BLOCK, BLOCK_NS), 512);
    }

    /// 一次到位：一个 7.374 ms 的迟到尖峰把目标从配置的 192 直接抬到 512（480–576 建议区间内）。
    #[test]
    fn deficit_raise_is_one_shot_from_measured_lateness() {
        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        let decision = adaptive
            .poll(
                Some(window(0, 7_374_000)),
                None,
                4_000 * MS,
                BLOCK,
                BLOCK_NS,
            )
            .expect("有缺口证据就必须抬");
        assert_eq!(decision.before_frames, 192);
        assert_eq!(decision.target_frames, 512);
        assert_eq!(decision.reason, Reason::Raise);
        assert_eq!(decision.cause, AdaptiveCause::DeficitRaise);
        assert_eq!(decision.deficit_frames, 512);
        assert_eq!(decision.floor_frames, 0);
        assert_eq!(adaptive.target_frames(), Some(512));
    }

    /// 没有证据就不许乱加：窗口零迟到、没有欠载，跑 10 分钟一次抬升都不许发生；
    /// 唯一的动作是 300 s 干净窗口后的那**一次**一块下调。
    #[test]
    fn no_evidence_never_raises() {
        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        let mut decisions = Vec::new();
        for step in 0..600u64 {
            let now_ns = (step + 1) * 1_000 * MS;
            if let Some(decision) = adaptive.poll(Some(calm()), None, now_ns, BLOCK, BLOCK_NS) {
                decisions.push((now_ns, decision));
            }
        }
        assert_eq!(decisions.len(), 1, "10 分钟里只允许 300 s 之后的那一次下调");
        assert_eq!(decisions[0].0, 301_000 * MS);
        assert_eq!(decisions[0].1.reason, Reason::Lower);
        assert_eq!(decisions[0].1.target_frames, 128);
        assert_eq!(adaptive.target_frames(), Some(128));
    }

    /// 两次调整之间至少一个驻留（30 s）；抬升后的下调必须等 300 s 干净窗口。
    #[test]
    fn dwell_and_stability_hold_second_adjustment_for_ten_dwells() {
        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        let raise = adaptive
            .poll(
                Some(window(0, 7_374_000)),
                None,
                4_000 * MS,
                BLOCK,
                BLOCK_NS,
            )
            .expect("抬升");
        assert_eq!(raise.target_frames, 512);
        for second in 1..30u64 {
            assert!(
                adaptive
                    .poll(
                        Some(calm()),
                        None,
                        (4 + second) * 1_000 * MS,
                        BLOCK,
                        BLOCK_NS
                    )
                    .is_none(),
                "第 {second} s 不许再调整"
            );
        }
        for second in 30..300u64 {
            assert!(
                adaptive
                    .poll(
                        Some(calm()),
                        None,
                        (4 + second) * 1_000 * MS,
                        BLOCK,
                        BLOCK_NS
                    )
                    .is_none(),
                "第 {second} s 干净窗口不足，不许下调"
            );
        }
        assert_eq!(
            adaptive.status(192).last_decision,
            AdaptiveDecision::StableHold
        );
        let lower = adaptive
            .poll(Some(calm()), None, 304_000 * MS, BLOCK, BLOCK_NS)
            .expect("300 s 无欠载后允许降一块");
        assert_eq!(lower.before_frames, 512);
        assert_eq!(lower.target_frames, 384);
        assert_eq!(lower.reason, Reason::Lower);
        assert_eq!(lower.cause, AdaptiveCause::DrainAfterStable);
        assert!(adaptive
            .poll(Some(calm()), None, 305_000 * MS, BLOCK, BLOCK_NS)
            .is_none());
    }

    /// 配置下限 `min_frames`（KHAEN_JITTER_MIN_FRAMES 的落点）：稳定期下调不能越过它，
    /// 即便没有欠载记忆；到下限后目标保持、last_decision 显示 needed_met。
    #[test]
    fn lowering_never_crosses_configured_min_frames() {
        let floored = AdaptiveConfig {
            min_frames: 384,
            max_frames: 512,
            ..config()
        };
        let mut adaptive = AdaptiveLatency::enabled(floored, 512);
        // 首个轮询确立 started_at（预热期只测量）；300 s 干净窗口从启动时刻算起。
        assert!(adaptive
            .poll(Some(calm()), None, 4_000 * MS, BLOCK, BLOCK_NS)
            .is_none());
        // 第一档：512 -> 384（= 下限），300 s 干净窗口后允许。
        let lower = adaptive
            .poll(Some(calm()), None, 304_000 * MS, BLOCK, BLOCK_NS)
            .expect("允许降到配置下限");
        assert_eq!(lower.before_frames, 512);
        assert_eq!(lower.target_frames, 384);
        assert_eq!(lower.cause, AdaptiveCause::DrainAfterStable);
        // 再来 300 s 干净窗口：不允许降到 384 以下；候选被 .max(min_frames) 夹回 384。
        assert!(adaptive
            .poll(Some(calm()), None, 604_000 * MS, BLOCK, BLOCK_NS)
            .is_none());
        assert_eq!(adaptive.target_frames(), Some(384));
        assert_eq!(
            adaptive.status(512).last_decision,
            AdaptiveDecision::NeededMet
        );
    }

    /// floor 记忆：欠载发生在 192 时，允许下调的安全线是 192 + 1 块 = 320；
    /// 目标 384 想降到 256 会被 floor_guard 挡住，且目标不动。
    #[test]
    fn floor_guard_blocks_lowering_below_last_underrun_target_plus_margin() {
        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        adaptive.note_underrun(4_100 * MS);
        let raise = adaptive
            .poll(Some(calm()), None, 4_200 * MS, BLOCK, BLOCK_NS)
            .expect("欠载证据必须抬升");
        assert_eq!(raise.target_frames, 384, "192 + 1 块余量，按块对齐");
        assert_eq!(raise.cause, AdaptiveCause::UnderrunRaise);
        assert_eq!(raise.floor_frames, 320);
        let status = adaptive.status(192);
        assert_eq!(status.floor_frames, 320);
        assert_eq!(status.last_underrun_at_ns, 4_100 * MS);
        assert!(adaptive
            .poll(Some(calm()), None, 304_300 * MS, BLOCK, BLOCK_NS)
            .is_none());
        assert_eq!(adaptive.target_frames(), Some(384));
        assert_eq!(
            adaptive.status(192).last_decision,
            AdaptiveDecision::FloorGuard
        );
    }

    /// 欠载抬升：至少 +1 块；缺口更大时一步到缺口；连续「欠载但没有更大缺口」按驻留限速。
    #[test]
    fn underrun_raise_is_immediate_then_dwell_limited() {
        // 用带余量（1536）的配置：生产环的 512 上限会让第二次 +1 块无处可去。
        let generous = AdaptiveConfig {
            min_frames: 128,
            ..AdaptiveConfig::default()
        };
        let mut adaptive = AdaptiveLatency::enabled(generous, 192);
        adaptive.note_underrun(4_100 * MS);
        let first = adaptive
            .poll(
                Some(window(0, 7_374_000)),
                None,
                4_200 * MS,
                BLOCK,
                BLOCK_NS,
            )
            .expect("欠载 + 大缺口：一步到缺口");
        assert_eq!(first.target_frames, 512);
        assert_eq!(first.cause, AdaptiveCause::UnderrunRaise);
        adaptive.note_underrun(4_700 * MS);
        assert!(adaptive
            .poll(Some(calm()), None, 4_800 * MS, BLOCK, BLOCK_NS)
            .is_none());
        assert_eq!(
            adaptive.status(192).last_decision,
            AdaptiveDecision::DwellHold
        );
        adaptive.note_underrun(34_700 * MS);
        let second = adaptive
            .poll(Some(calm()), None, 34_800 * MS, BLOCK, BLOCK_NS)
            .expect("驻留过后允许再涨一块");
        assert_eq!(second.before_frames, 512);
        assert_eq!(second.target_frames, 640);
        assert_eq!(second.cause, AdaptiveCause::UnderrunRaise);
    }

    /// 超过上限就停在上限，并把 capped 暴露出来（不静默）。
    #[test]
    fn capped_raise_stops_at_max_frames() {
        let mut adaptive = AdaptiveLatency::enabled(config(), 192);
        let decision = adaptive
            .poll(
                Some(window(0, 200_000_000)),
                None,
                4_000 * MS,
                BLOCK,
                BLOCK_NS,
            )
            .expect("有缺口就必须抬，哪怕被上限截住");
        assert_eq!(decision.target_frames, 512, "停在本环允许的最大值");
        assert_eq!(decision.deficit_frames, 512);
        let status = adaptive.status(192);
        assert!(status.capped, "被上限截住必须暴露 capped");
        assert_eq!(status.max_frames, 512);
        assert_eq!(status.last_decision, AdaptiveDecision::CappedAtMax);
    }

    /// 单步上限保证两步内收敛：极端缺口 192 -> 1216 -> 1536 两步。
    #[test]
    fn raise_step_cap_converges_within_two_steps() {
        let config = AdaptiveConfig {
            max_frames: ABSOLUTE_MAX_TARGET_FRAMES,
            ..AdaptiveConfig::default()
        };
        let mut adaptive = AdaptiveLatency::enabled(config, 192);
        let first = adaptive
            .poll(
                Some(window(0, 500_000_000)),
                None,
                4_000 * MS,
                BLOCK,
                BLOCK_NS,
            )
            .expect("第一步");
        assert_eq!(first.target_frames, 192 + 1_024, "单步上限 8 块");
        let second = adaptive
            .poll(
                Some(window(0, 500_000_000)),
                None,
                34_000 * MS,
                BLOCK,
                BLOCK_NS,
            )
            .expect("第二步就到顶");
        assert_eq!(second.target_frames, ABSOLUTE_MAX_TARGET_FRAMES);
        assert!(adaptive.status(192).capped);
    }
}
