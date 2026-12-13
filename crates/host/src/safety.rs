//! 故障隔离：last-good 保留、安全静音、欠载/溢出处理。
//!
//! 原则（T24）：
//! - 故障后**不能**让音频线程崩，也不能继续用坏系数：进 Faulted 安全静音，输出静音。
//! - 切图失败时保留 **last-good**（上一个成功生效的版本），失败版本绝不变成现役。
//! - 欠载/溢出按连续次数判定；偶发一次不算故障，连续超阈值才进安全静音。
//! - 恢复分两类：`Recoverability::Automatic` 的域内故障（输入欠载/溢出）在连续
//!   `auto_clear_clean_blocks` 个正常块后自动解除（保留故障记录与计数，用于"已恢复"判定）；
//!   其余故障（处理器/切图/内部）必须显式调用 `clear_fault`，不允许"下一次成功就自动恢复"。
//!
//! # 输入空洞容忍（2026-12-13 产品口径，修"一卡就卡好几秒"）
//!
//! 背景（N150 真机实测）：两路 RTP 最大到达间隔 6 ms / 3 ms（tcpdump 60 s 无 100 ms 以上
//! 空洞），但块路径按「连续 3 块无输入 → 锁存欠载」+「锁存后要连续 1875 个干净块才自动
//! 恢复」处理，于是一次 6 ms 的网络抖动被放大成 **≈5 s 的整机 fail-closed 静音**，状态在
//! running/faulted 之间反复跳，journal 反复打 "safety requires mute"。
//!
//! 产品语义（只放宽 `Recoverability::Automatic` 的输入欠载，处理器/切图/设备故障仍然人工确认）：
//! 1. **瞬时空洞只补静音，不锁整机**：连续无输入不超过 [`SafetyPolicy::INPUT_HOLE_TOLERANCE_MS`]
//!    （250 ms）时，块路径每块照旧 fail-closed 整块静音（这一块绝不出脏声），但不进 Faulted、
//!    不动用户静音/图版本等任何其它状态，下一块继续跑。
//! 2. **只有输入长期缺失才锁存**：连续无输入超过容忍时长（=发送端真断了/线路断了）才
//!    `note_fault(Underrun)`，仍然 fail-closed。
//! 3. **恢复要快**：锁存后连续干净块达到 [`SafetyPolicy::AUTO_CLEAR_CLEAN_BLOCKS_48K_128`]
//!    （188 块 ≈ 0.5 s @48 kHz/128 帧）即自动解除；5 s 的恢复窗口本身就是"卡好几秒"的一部分。
//!
//! 冷启动例外（`Runtime` 的 `input_filled_once == false`）：本次输入会话一块输入都还没
//! 收到过时没有可"补静音"的节目、链路根本没通，仍用 [`SafetyPolicy::max_consecutive_underruns`]
//! 的短阈值快速 fail-closed（行为与引入空洞容忍之前一致，由 0.5 s 自动恢复兜住）。
//!
//! 为什么用「毫秒 → 块数」而不是直接写死块数：容忍时长是听感量，与块长/采样率无关；
//! 48 kHz/128 帧下 250 ms = 94 块（见 [`SafetyPolicy::INPUT_HOLE_TOLERANCE_BLOCKS_48K_128`]），
//! 换块长（256 帧）时自动折算成 47 块，行为仍是 250 ms。

/// 运行时状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    /// 还没开始跑。
    Idle,
    /// 正常运行。
    Running,
    /// 用户静音（不是故障）。
    Muted,
    /// 故障导致的安全静音：输出静音、现役图保留 last-good，等显式恢复。
    Faulted,
}

impl RuntimeState {
    /// 状态名（协议里用的字符串）。
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeState::Idle => "idle",
            RuntimeState::Running => "running",
            RuntimeState::Muted => "muted",
            RuntimeState::Faulted => "faulted",
        }
    }

    /// 该状态下是否必须输出静音。
    pub fn requires_mute(self) -> bool {
        matches!(self, RuntimeState::Muted | RuntimeState::Faulted)
    }
}

/// 故障原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultReason {
    /// 处理链报错。
    ProcessorFault,
    /// 设备欠载（缓冲该有数据却没有）。
    Underrun,
    /// 设备溢出（生产者追上消费者）。
    Overrun,
    /// 图切换失败。
    CommitFailed,
    /// 其它内部错误。
    Internal,
}

impl FaultReason {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            FaultReason::ProcessorFault => "processor_fault",
            FaultReason::Underrun => "underrun",
            FaultReason::Overrun => "overrun",
            FaultReason::CommitFailed => "commit_failed",
            FaultReason::Internal => "internal",
        }
    }

    /// 该原因的默认作用域/恢复策略。
    ///
    /// 输入欠载/溢出是**输入域**故障：输入恢复后可自动恢复；本地校准也可以把输入暂停后
    /// 绕过它继续测量。其它故障不得用校准绕过。
    pub fn default_policy(self) -> (FaultScope, Recoverability, RecoveryAction) {
        match self {
            FaultReason::Underrun | FaultReason::Overrun => (
                FaultScope::Input,
                Recoverability::Automatic,
                RecoveryAction::EnterCalibrationOrResumeInput,
            ),
            FaultReason::ProcessorFault => (
                FaultScope::Processor,
                Recoverability::ControlPlane,
                RecoveryAction::RestartProcess,
            ),
            FaultReason::CommitFailed => (
                FaultScope::Plan,
                Recoverability::RestartRequired,
                RecoveryAction::ReloadPlan,
            ),
            FaultReason::Internal => (
                FaultScope::Processor,
                Recoverability::RestartRequired,
                RecoveryAction::ManualOnly,
            ),
        }
    }
}

/// 故障作用域：决定“这个故障能不能被某个能力绕过”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultScope {
    /// AES67/采集输入（欠载/溢出/无流）。校准可暂停输入绕过。
    Input,
    /// 输出设备/ALSA 写路径。校准也必须先修好输出。
    Output,
    /// 处理器/图执行。校准也不能绕过。
    Processor,
    /// 设备生命周期（absent/reopen）。等待设备恢复。
    Device,
    /// 方案 ABI/准入/换图。
    Plan,
    /// 环境/配置错误。
    Config,
}

impl FaultScope {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            FaultScope::Input => "input",
            FaultScope::Output => "output",
            FaultScope::Processor => "processor",
            FaultScope::Device => "device",
            FaultScope::Plan => "plan",
            FaultScope::Config => "config",
        }
    }
}

/// 恢复类别：谁能让这个故障消失。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recoverability {
    /// 条件恢复后自动清除（例如输入重新有流后欠载计数归零）。
    Automatic,
    /// 需要控制面显式动作（retry/暂停输入/重新 enter 等）。
    ControlPlane,
    /// 需要改配置/方案并重启进程。
    RestartRequired,
    /// 需要硬件/现场处理（设备不在位）。
    HardwareRequired,
}

impl Recoverability {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Recoverability::Automatic => "automatic",
            Recoverability::ControlPlane => "control_plane",
            Recoverability::RestartRequired => "restart_required",
            Recoverability::HardwareRequired => "hardware_required",
        }
    }
}

/// 推荐的恢复动作；这是“怎么恢复”的稳定提示，不是强制执行器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// 输入恢复后继续，或在测量时进入校准暂停输入。
    EnterCalibrationOrResumeInput,
    /// 重新尝试/重开设备。
    RetryDevice,
    /// 重新加载/编译方案。
    ReloadPlan,
    /// 重启进程。
    RestartProcess,
    /// 只能人工处理。
    ManualOnly,
}

impl RecoveryAction {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            RecoveryAction::EnterCalibrationOrResumeInput => "enter_calibration_or_resume_input",
            RecoveryAction::RetryDevice => "retry_device",
            RecoveryAction::ReloadPlan => "reload_plan",
            RecoveryAction::RestartProcess => "restart_process",
            RecoveryAction::ManualOnly => "manual_only",
        }
    }
}

/// 安全策略阈值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyPolicy {
    /// 连续欠载达到该次数即进安全静音。
    ///
    /// 两处使用：
    /// - [`SafetySupervisor::note_underrun`] 的锁存阈值（监督器 API 的既有语义，默认 3）；
    /// - 块路径的**冷启动**阈值：本次输入会话一块输入都还没收到过（没有可"补静音"的节目，
    ///   输入链路根本没通）时，仍按这个短阈值快速 fail-closed 上报。已进流之后块路径用
    ///   [`SafetyPolicy::input_hole_latch_blocks`]（更宽：空洞容忍时长），见模块文档。
    pub max_consecutive_underruns: u32,
    /// 连续溢出达到该次数即进安全静音。
    pub max_consecutive_overruns: u32,
    /// 输入域自动恢复阈值：进入 Faulted 后连续这么多个**干净**块，自动解除
    /// `Recoverability::Automatic` 的故障（默认 188 块 ≈ 48 kHz/128 帧下 0.5 s）。
    ///
    /// 为什么需要自动恢复：AES67 源偶发一连串欠载会把运行时长年锁在 fail-closed 的 faulted 上，
    /// 而 daemon 没有清除端点，用户只能重启进程；输入流恢复后状态却仍是红的。
    ///
    /// 为什么是 0.5 s（188 块）而不是旧的 5 s（1875 块）：锁存本身已经要求"连续无输入超过
    /// 空洞容忍 250 ms"（见 [`SafetyPolicy::INPUT_HOLE_TOLERANCE_MS`]），也就是锁存只会在
    /// 输入真的断了时发生；输入一回来，用户最迟 ≈0.5 s 就该听到声音，5 s 的恢复窗口本身就是
    /// "一卡就卡好几秒"的一半。这里不需要为"抖动"留更长窗口：恢复期间再出现空洞只会让
    /// 干净块计数停下（见 [`SafetySupervisor::note_dirty_block`]），不会把恢复判成成功；
    /// 而偶发短空洞已不会重新锁存（不到 250 ms）。若现场确实出现恢复过早，
    /// 可调到 375（1 s）——那是更保守的备选，不是默认。
    pub auto_clear_clean_blocks: u32,
}

impl SafetyPolicy {
    /// 输入空洞容忍时长（毫秒）：连续无输入不超过它时只做逐块补静音，不锁整机。
    ///
    /// 250 ms 的口径：用户能接受的"卡一下"上限，同时远大于 AES67 收包抖动（N150 实测最大
    /// 到达间隔 6 ms / 3 ms）；超过 250 ms 的连续无输入基本等于发送端/线路断了，那时候
    /// fail-closed 锁存才是诚实的。
    pub const INPUT_HOLE_TOLERANCE_MS: u32 = 250;

    /// 48 kHz / 128 帧下 250 ms 对应的块数（94，向上取整）：钉住产品口径的换算结果。
    ///
    /// 实际使用 [`SafetyPolicy::input_hole_tolerance_blocks`] 按真实采样率/块长折算，
    /// 因此换块长（256 帧 → 47 块）或换速率时行为仍是 250 ms；本常量用于文档与测试断言。
    pub const INPUT_HOLE_TOLERANCE_BLOCKS_48K_128: u32 = 94;

    /// 48 kHz / 128 帧下 0.5 s 对应的干净块数（188）：默认自动恢复窗口，钉住数字。
    pub const AUTO_CLEAR_CLEAN_BLOCKS_48K_128: u32 = 188;

    /// 输入空洞容忍时长折算成块数（向上取整；非实时路径/块路径都可用，无分配无锁无 IO）。
    ///
    /// 与 [`SafetyPolicy::INPUT_HOLE_TOLERANCE_MS`] 的换算关系：
    /// `ceil(ms × sample_rate / (1000 × block_frames))`，例如 48 kHz/128 帧 = 94 块。
    pub fn input_hole_tolerance_blocks(sample_rate: u32, block_frames: usize) -> u32 {
        let rate = u64::from(sample_rate.max(1));
        let frames = u64::try_from(block_frames.max(1)).unwrap_or(u64::MAX);
        let per_block_ms = 1_000 * frames;
        let wanted = u64::from(Self::INPUT_HOLE_TOLERANCE_MS) * rate;
        wanted.div_ceil(per_block_ms).min(u64::from(u32::MAX)) as u32
    }

    /// 块路径的输入欠载锁存阈值（块数）：已进流（至少收到过一块输入）之后生效。
    ///
    /// 取「配置阈值」与「产品空洞容忍」中更宽的一个：
    /// - 默认配置（`max_consecutive_underruns = 3`）→ 94 块（250 ms），修掉"6 ms 抖动 →
    ///   5 s 静音"的放大；
    /// - 运维/测试显式调大（例如 10_000 用来关掉欠载锁存）→ 尊重配置，仍等效关闭。
    ///
    /// 为什么取更宽而不是直接替换配置值：3 这条老默认本身就是要被替换掉的缺陷参数，
    /// 但它仍被 `note_underrun`/冷启动路径使用；块路径必须以产品口径为下界，
    /// 否则任何沿用老配置的部署都会重新引入缺陷。
    pub fn input_hole_latch_blocks(&self, sample_rate: u32, block_frames: usize) -> u32 {
        self.max_consecutive_underruns
            .max(Self::input_hole_tolerance_blocks(sample_rate, block_frames))
    }
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            max_consecutive_underruns: 3,
            max_consecutive_overruns: 3,
            auto_clear_clean_blocks: Self::AUTO_CLEAR_CLEAN_BLOCKS_48K_128,
        }
    }
}

/// 一条故障记录。
///
/// 除原因分类外，记录作用域、恢复类别和推荐动作；这样上层不需要再从
/// `state == faulted` 猜“这个故障能不能绕过/怎么恢复”。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultRecord {
    /// 原因分类。
    pub reason: FaultReason,
    /// 作用域（输入/输出/处理器/设备/方案/配置）。
    pub scope: FaultScope,
    /// 恢复类别。
    pub recoverability: Recoverability,
    /// 推荐恢复动作。
    pub action: RecoveryAction,
    /// 发生在第几块（0 表示非音频线程触发）。
    pub block: u64,
    /// 人看的说明。
    pub message: String,
}

impl FaultRecord {
    /// 该故障是否允许用“进入校准并暂停输入”来绕过。
    ///
    /// 只允许输入域、且推荐动作包含校准的故障。输出/处理器/方案/设备故障一律不允许；
    /// 这是本地测量不被 AES67 输入缺失卡死的唯一入口。
    pub fn calibration_bypassable(&self) -> bool {
        self.scope == FaultScope::Input
            && self.action == RecoveryAction::EnterCalibrationOrResumeInput
    }
}

/// 安全状态快照（给 status 用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyStatus {
    /// 当前状态。
    pub state: RuntimeState,
    /// 已处理块数。
    pub blocks: u64,
    /// 累计故障数。
    pub total_faults: u64,
    /// 连续欠载次数。
    pub consecutive_underruns: u32,
    /// 连续溢出次数。
    pub consecutive_overruns: u32,
    /// 现役版本（还没成功切过图为 None）。
    pub active_version: Option<u64>,
    /// last-good 版本：切图失败时保持不动。
    pub last_good_version: Option<u64>,
    /// 最近一次故障（自动恢复后**不**清除：有 `last_fault` 而 `fault_latched == false`
    /// 就是"曾经发生过、已自动恢复"的显示依据；`total_faults` 是累计次数）。
    pub last_fault: Option<FaultRecord>,
    /// 用户静音请求。
    pub user_mute: bool,
    /// 故障是否仍锁存（`state == faulted`）；自动恢复后变 false，但 `last_fault` 保留。
    pub fault_latched: bool,
    /// 自动恢复还差多少个正常块（0 = 不适用：非 Faulted 或该故障不可自动恢复）。
    pub auto_clear_blocks_left: u32,
}

/// 恢复失败的 reason。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryError {
    /// 当前没有故障，无需恢复。
    NotFaulted,
}

impl core::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            RecoveryError::NotFaulted => write!(f, "runtime is not faulted"),
        }
    }
}

impl std::error::Error for RecoveryError {}

/// 安全监督器。所有方法都在非实时线程调用，音频线程只读 `requires_mute` 的结果。
#[derive(Debug)]
pub struct SafetySupervisor {
    policy: SafetyPolicy,
    state: RuntimeState,
    blocks: u64,
    total_faults: u64,
    consecutive_underruns: u32,
    consecutive_overruns: u32,
    active_version: Option<u64>,
    last_good_version: Option<u64>,
    last_fault: Option<FaultRecord>,
    user_mute: bool,
    /// 进入 Faulted 之后累计的连续正常块数（自动恢复用；任何故障/欠载都会清零）。
    clean_blocks: u32,
}

impl SafetySupervisor {
    /// 新建（Idle）。
    pub fn new(policy: SafetyPolicy) -> Self {
        Self {
            policy,
            state: RuntimeState::Idle,
            blocks: 0,
            total_faults: 0,
            consecutive_underruns: 0,
            consecutive_overruns: 0,
            active_version: None,
            last_good_version: None,
            last_fault: None,
            user_mute: false,
            clean_blocks: 0,
        }
    }

    /// 当前状态。
    pub fn state(&self) -> RuntimeState {
        self.state
    }

    /// 是否必须静音输出（音频线程只读这个；含用户静音，供仍把用户静音放在安全监督器里的调用方使用）。
    pub fn requires_mute(&self) -> bool {
        self.state.requires_mute() || self.user_mute
    }

    /// 仅安全故障是否要求静音（不含用户静音）。
    ///
    /// Runtime 使用 OutputStage 单独处理用户静音/校准旁路；若这里仍把 user_mute 算进去，
    /// 校准扫频会被用户静音再次清零，无法做到“保持用户静音状态但临时放行”。
    pub fn fault_requires_mute(&self) -> bool {
        self.state == RuntimeState::Faulted
    }

    /// 用户静音请求。
    pub fn user_mute_requested(&self) -> bool {
        self.user_mute
    }

    /// 开始运行（Idle → Running）。
    pub fn start(&mut self) {
        if self.state == RuntimeState::Idle {
            self.state = RuntimeState::Running;
        }
    }

    /// 记录一块**输入干净**的正常处理块（块路径在输入真的填上时调用）。
    pub fn note_block_ok(&mut self) {
        self.blocks += 1;
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        if self.state == RuntimeState::Idle {
            self.state = RuntimeState::Running;
        }
        self.clean_blocks = self.clean_blocks.saturating_add(1);
        self.auto_clear_if_recovered();
    }

    /// 记录一块"已处理但输入不干净"的块（输入空洞期间逐块补静音的那一块）。
    ///
    /// 为什么需要和 [`SafetySupervisor::note_block_ok`] 分开：
    /// - **不推进** `clean_blocks`：输入没恢复时不能算"恢复进度"，否则锁存的输入欠载会在
    ///   输入仍然缺失时被"假恢复"（状态 running/faulted 反复跳，正是 2026-12-13 现场现象）；
    /// - **也不清零** `clean_blocks`：空洞本身不是新故障（容忍时长内的空洞只做补静音），
    ///   把它当成"故障重新开始"会让偶发短空洞把自动恢复永久卡住（历史上的"锁存后永不恢复"）。
    ///
    /// 只推进已处理块计数，让 `blocks` 仍等于"跑过的块数"。
    pub fn note_dirty_block(&mut self) {
        self.blocks = self.blocks.saturating_add(1);
    }

    /// 输入域故障自愈：连续正常块达到阈值后解除锁存（保留 `last_fault`/总计数）。
    ///
    /// 只对 `Recoverability::Automatic` 生效——处理器/切图/内部故障照旧要求显式恢复。
    fn auto_clear_if_recovered(&mut self) {
        if self.state != RuntimeState::Faulted {
            return;
        }
        let automatic = self
            .last_fault
            .as_ref()
            .is_some_and(|fault| fault.recoverability == Recoverability::Automatic);
        if !automatic || self.clean_blocks < self.policy.auto_clear_clean_blocks {
            return;
        }
        // 恢复后状态与显式 clear_fault 一致，但不清故障记录：上层据此显示"已自动恢复"。
        self.state = if self.user_mute {
            RuntimeState::Muted
        } else {
            RuntimeState::Running
        };
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        self.clean_blocks = 0;
    }

    /// 记录一次欠载；返回是否因此进入安全静音。
    pub fn note_underrun(&mut self) -> bool {
        self.consecutive_underruns += 1;
        if self.consecutive_underruns >= self.policy.max_consecutive_underruns {
            self.enter_fault(
                FaultReason::Underrun,
                format!("{} consecutive underruns", self.consecutive_underruns),
            );
            return true;
        }
        false
    }

    /// 记录一次溢出；返回是否因此进入安全静音。
    pub fn note_overrun(&mut self) -> bool {
        self.consecutive_overruns += 1;
        if self.consecutive_overruns >= self.policy.max_consecutive_overruns {
            self.enter_fault(
                FaultReason::Overrun,
                format!("{} consecutive overruns", self.consecutive_overruns),
            );
            return true;
        }
        false
    }

    /// 记录处理链故障：立刻进安全静音。
    pub fn note_processor_fault(&mut self, message: impl Into<String>) {
        self.enter_fault(FaultReason::ProcessorFault, message);
    }

    /// 记录图切换失败：**不**改变现役版本，保留 last-good，并进安全静音等人工确认。
    pub fn note_commit_failed(&mut self, message: impl Into<String>) {
        self.enter_fault(FaultReason::CommitFailed, message);
    }

    /// 记录一次成功的图切换：现役版本与 last-good 同时前进。
    pub fn note_commit_applied(&mut self, version: u64) {
        self.active_version = Some(version);
        self.last_good_version = Some(version);
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        // 成功切换本身不代表故障已清除：Faulted 仍要显式 clear_fault。
        if self.state == RuntimeState::Idle {
            self.state = RuntimeState::Running;
        }
    }

    /// 用户静音开关（与故障静音独立）。
    pub fn set_user_mute(&mut self, mute: bool) {
        self.user_mute = mute;
        if mute {
            if self.state == RuntimeState::Running {
                self.state = RuntimeState::Muted;
            }
        } else if self.state == RuntimeState::Muted {
            self.state = RuntimeState::Running;
        }
    }

    /// 显式清除故障：只允许从 Faulted 恢复。
    pub fn clear_fault(&mut self) -> Result<(), RecoveryError> {
        if self.state != RuntimeState::Faulted {
            return Err(RecoveryError::NotFaulted);
        }
        self.state = if self.user_mute {
            RuntimeState::Muted
        } else {
            RuntimeState::Running
        };
        self.consecutive_underruns = 0;
        self.consecutive_overruns = 0;
        Ok(())
    }

    /// 状态快照。
    pub fn status(&self) -> SafetyStatus {
        SafetyStatus {
            state: self.state,
            blocks: self.blocks,
            total_faults: self.total_faults,
            consecutive_underruns: self.consecutive_underruns,
            consecutive_overruns: self.consecutive_overruns,
            active_version: self.active_version,
            last_good_version: self.last_good_version,
            last_fault: self.last_fault.clone(),
            user_mute: self.user_mute,
            fault_latched: self.state == RuntimeState::Faulted,
            auto_clear_blocks_left: if self.state == RuntimeState::Faulted
                && self
                    .last_fault
                    .as_ref()
                    .is_some_and(|fault| fault.recoverability == Recoverability::Automatic)
            {
                self.policy
                    .auto_clear_clean_blocks
                    .saturating_sub(self.clean_blocks)
            } else {
                0
            },
        }
    }

    fn enter_fault(&mut self, reason: FaultReason, message: impl Into<String>) {
        self.clean_blocks = 0;
        let (scope, recoverability, action) = reason.default_policy();
        self.note_fault(reason, scope, recoverability, action, message, self.blocks);
    }

    /// 记录一条带作用域/恢复策略的故障（控制路径调用；会分配 message）。
    ///
    /// `block` 是故障发生时已完成的块号，允许调用方在块路径只记录 Copy 枚举后补报。
    pub fn note_fault(
        &mut self,
        reason: FaultReason,
        scope: FaultScope,
        recoverability: Recoverability,
        action: RecoveryAction,
        message: impl Into<String>,
        block: u64,
    ) {
        self.total_faults += 1;
        self.state = RuntimeState::Faulted;
        self.clean_blocks = 0;
        self.last_fault = Some(FaultRecord {
            reason,
            scope,
            recoverability,
            action,
            block,
            message: message.into(),
        });
    }
}
