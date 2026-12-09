//! 分带电平爬坡闭环（用户 2026-12-09 口径）。
//!
//! # 为什么不是「测一次算个差值加上去」
//!
//! 2026-12-09 的实测把两件事证伪了：
//!
//! 1. **宽带 RMS 判断不了对齐**：七只喇叭宽带只差 13 dB，但 50–200 Hz 分带差到 19–26 dB，
//!    天空声道明显偏响。宽带数字小，是因为差异被带外能量稀释了。所以目标必须是
//!    「每声道、每 1/3 倍频程」的 dB SPL 表，判据必须是**分带残差**。
//! 2. **一次实测算差值再加**在当前链路上不成立：低音炮 3 s 扫频段还在待机，
//!    测到的是本底噪声，算出来的差值毫无意义（当天真的发生过）。所以必须**逐步逼近、
//!    每步实测、发现不动就报错**。
//!
//! # 三条硬约束（都为了「不扰民」这个硬保证）
//!
//! - **只允许向上逼近**：任何一步的驱动电平都不降。这样中途每一步的声压级都 <= 目标，
//!   只要目标本身是许可的，整个过程就不会超标。
//! - **步长上限 3 dB、且不超过剩余残差**：驱动 +1 dB 时实测至多 +1 dB（无源系统增益
//!   不超过 1），因此 `step <= max_residual` 就严格保证不越过目标。若实测反而越过了
//!   （增益 > 1 dB/dB 的共振），必须如实判 `Overshoot` 失败，而不是继续。
//! - **每步测量窗 >= 200 ms**：更短的窗看不到低频（50 Hz 一个周期就 20 ms，
//!   8193 抽头带限 FIR 群延迟约 85 ms）。
//!
//! # 低音炮唤醒
//!
//! 实测低音炮要连续激励 **>= 5 s** 才醒。唤醒段本身也受「不超过目标」约束，
//! 所以唤醒只播**起始电平**（本来就是最低的），而不是先来一记大声。
//!
//! # 为什么这仍是离线/仿真驱动
//!
//! 本模块只做状态机与产物，不碰设备。真实测量由采集层（capture/stage_backend）喂进来，
//! 产物里的 `simulated` 字段标明数据来源——不许把仿真结果当成实测（AGENTS.md §8）。

use std::fmt::Write as _;

use crate::warmup::WARMUP_MAX_LEVEL_DBFS;

/// 产物 schema（khaen-render 以它为版本键）。
pub const LEVEL_RAMP_SCHEMA: &str = "khaen-level-ramp/v1";

/// 最小步长（dB）。小于它就退化成「一次算差值」。
pub const LEVEL_RAMP_MIN_STEP_DB: f64 = 2.0;
/// 最大步长（dB）。
pub const LEVEL_RAMP_MAX_STEP_DB: f64 = 3.0;
/// 收敛判据：每个带的分带残差都要 <= 这个值（dB）。
pub const LEVEL_RAMP_TOLERANCE_DB: f64 = 1.0;
/// 「加了电平实测不动」的判据（dB）：低于它判没响应/饱和，必须报错。
pub const LEVEL_RAMP_NO_RESPONSE_DB: f64 = 0.3;
/// 每步测量窗（s）。
pub const LEVEL_RAMP_MEASURE_WINDOW_SECONDS: f64 = 0.2;
/// 唤醒段单次时长（s）：低音炮实测需要 >= 5 s 才醒。
pub const LEVEL_RAMP_WAKE_SECONDS: f64 = 5.0;
/// 唤醒总超时（s）。
pub const LEVEL_RAMP_WAKE_TIMEOUT_SECONDS: f64 = 20.0;
/// 单声道最多爬多少步（防止在发散状态下无限逼近）。
pub const LEVEL_RAMP_MAX_STEPS: usize = 24;
/// 单声道允许的最大累计提升（dB）：超过它就不再往上顶，判 Clamped。
pub const LEVEL_RAMP_MAX_TOTAL_BOOST_DB: f64 = 24.0;
/// 唤醒判据：任一带达到「目标 − 这个值」就算醒了（再低就分不清是本底还是没出声）。
pub const LEVEL_RAMP_WAKE_MARGIN_DB: f64 = 30.0;

/// 错误码：目标/目标频带维度不一致。
pub const E_LEVEL_RAMP_DIM: &str = "E_LEVEL_RAMP_DIM";
/// 错误码：加了电平实测不动（没响应 / 饱和 / 还在待机）。
pub const E_LEVEL_RAMP_NO_RESPONSE: &str = "E_LEVEL_RAMP_NO_RESPONSE";
/// 错误码：起始电平已经超过目标（只允许上行，无法退回）。
pub const E_LEVEL_RAMP_OVERSHOOT: &str = "E_LEVEL_RAMP_OVERSHOOT";
/// 错误码：驱动电平已经到上限，仍达不到目标。
pub const E_LEVEL_RAMP_CLAMPED: &str = "E_LEVEL_RAMP_CLAMPED";
/// 错误码：步数用尽仍未收敛。
pub const E_LEVEL_RAMP_STEP_LIMIT: &str = "E_LEVEL_RAMP_STEP_LIMIT";
/// 错误码：目标表的**分带形状**不可达（单声道只有一个标量电平）。
pub const E_LEVEL_RAMP_SHAPE: &str = "E_LEVEL_RAMP_SHAPE";
/// 错误码：唤醒超时（一直只有本底噪声）。
pub const E_LEVEL_RAMP_NEVER_WOKE: &str = "E_LEVEL_RAMP_NEVER_WOKE";

/// 被测系统的抽象：只做「设驱动电平」和「测分带 SPL」两件事。
///
/// 这样同一套爬坡逻辑既能接真实采集（capture/stage_backend），也能接离线合成模型
/// （见 `SyntheticPlant`），状态机本身在 Windows 上可完整测试。
pub trait LevelPlant {
    /// 设置某声道的驱动电平（dBFS）。
    fn set_drive_dbfs(&mut self, channel: u32, level_dbfs: f64) -> Result<(), String>;
    /// 测一次分带 SPL（dB SPL），长度必须与目标表一致。
    ///
    /// 每次调用对应一个 >= 200 ms 的测量窗；唤醒阶段每次调用对应 5 s 激励窗。
    fn measure_bands(&mut self, channel: u32) -> Result<Vec<f64>, String>;
}

/// 一个声道的爬坡目标。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelTarget {
    /// 播放通道号。
    pub channel: u32,
    /// 人名（FL / FR / …；只用于报告）。
    pub label: String,
    /// 目标频带中心（Hz，1/3 倍频程）。
    pub bands_hz: Vec<f64>,
    /// 每带目标电平（dB SPL）。
    pub target_db_spl: Vec<f64>,
    /// 起始驱动电平（dBFS）。
    pub start_dbfs: f64,
    /// 驱动电平上限（dBFS）。
    pub max_dbfs: f64,
}

impl ChannelTarget {
    /// 校验。
    pub fn validate(&self) -> Result<(), String> {
        if self.bands_hz.len() != self.target_db_spl.len() {
            return Err(format!(
                "level_ramp: channel {} has {} bands but {} targets",
                self.channel,
                self.bands_hz.len(),
                self.target_db_spl.len()
            ));
        }
        if self.bands_hz.is_empty() {
            return Err(format!(
                "level_ramp: channel {} has an empty band table",
                self.channel
            ));
        }
        if !(self.start_dbfs.is_finite()) || !(self.max_dbfs.is_finite()) {
            return Err(format!(
                "level_ramp: channel {} has non-finite level bounds",
                self.channel
            ));
        }
        if self.max_dbfs < self.start_dbfs {
            return Err(format!(
                "level_ramp: channel {} max_dbfs {:.1} is below start {:.1}",
                self.channel, self.max_dbfs, self.start_dbfs
            ));
        }
        if self.target_db_spl.iter().any(|value| !value.is_finite()) {
            return Err(format!(
                "level_ramp: channel {} has non-finite target SPL",
                self.channel
            ));
        }
        Ok(())
    }
}

/// 爬坡结局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RampOutcome {
    /// 每带残差都在容差内。
    Converged,
    /// 唤醒超时。
    NeverWoke,
    /// 加电平后实测不动。
    NoResponse,
    /// 起始电平已越过目标（只允许上行）。
    Overshoot,
    /// 目标曲线的形状不可达：一个标量电平只能整体平移，消不掉带间差异。
    Shape,
    /// 驱动电平到达上限。
    Clamped,
    /// 步数用尽。
    StepLimit,
}

impl RampOutcome {
    /// 字符串（写进 JSON）。
    pub const fn as_str(self) -> &'static str {
        match self {
            RampOutcome::Converged => "converged",
            RampOutcome::NeverWoke => "never_woke",
            RampOutcome::NoResponse => "no_response",
            RampOutcome::Overshoot => "overshoot",
            RampOutcome::Shape => "shape_unreachable",
            RampOutcome::Clamped => "clamped",
            RampOutcome::StepLimit => "step_limit",
        }
    }

    /// 对应的稳定错误码（成功为 None）。
    pub const fn error_code(self) -> Option<&'static str> {
        match self {
            RampOutcome::Converged => None,
            RampOutcome::NeverWoke => Some(E_LEVEL_RAMP_NEVER_WOKE),
            RampOutcome::NoResponse => Some(E_LEVEL_RAMP_NO_RESPONSE),
            RampOutcome::Overshoot => Some(E_LEVEL_RAMP_OVERSHOOT),
            RampOutcome::Shape => Some(E_LEVEL_RAMP_SHAPE),
            RampOutcome::Clamped => Some(E_LEVEL_RAMP_CLAMPED),
            RampOutcome::StepLimit => Some(E_LEVEL_RAMP_STEP_LIMIT),
        }
    }

    /// 是否成功。
    pub const fn is_ok(self) -> bool {
        matches!(self, RampOutcome::Converged)
    }
}

/// 一步的记录（证据：每步的驱动电平与实测分带表）。
#[derive(Clone, Debug, PartialEq)]
pub struct RampStepRecord {
    /// 这一步的驱动电平（dBFS）。
    pub drive_dbfs: f64,
    /// 这一步实测的分带 SPL。
    pub measured_db_spl: Vec<f64>,
    /// 这一步的分带残差（目标 − 实测）。
    pub residual_db: Vec<f64>,
    /// 说明（"wake" / "ramp"）。
    pub note: &'static str,
}

/// 单声道爬坡报告。
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelRampReport {
    /// 通道号。
    pub channel: u32,
    /// 人名。
    pub label: String,
    /// 目标频带。
    pub bands_hz: Vec<f64>,
    /// 每带目标（dB SPL）。
    pub target_db_spl: Vec<f64>,
    /// 最终实测（dB SPL；未测到为 NaN）。
    pub measured_db_spl: Vec<f64>,
    /// 最终残差（目标 − 实测；未测到为 NaN）。
    pub residual_db: Vec<f64>,
    /// 起始驱动电平（dBFS）。
    pub start_dbfs: f64,
    /// 最终驱动电平（dBFS）。
    pub final_dbfs: f64,
    /// 累计提升（dB）。
    pub boost_db: f64,
    /// 起步时的分带极差（dB）：就是「校不校准」的直接证据。
    pub spread_before_db: f64,
    /// 结束时（已对齐后）的分带极差（dB）。
    pub spread_after_db: f64,
    /// 唤醒阶段实际用时（s）。
    pub wake_seconds: f64,
    /// 结局。
    pub outcome: RampOutcome,
    /// 稳定错误码（成功为 None）。
    pub error_code: Option<&'static str>,
    /// 人读说明。
    pub message: String,
    /// 每步记录。
    pub steps: Vec<RampStepRecord>,
}

impl ChannelRampReport {
    /// 是否成功。
    pub fn ok(&self) -> bool {
        self.outcome.is_ok()
    }
}

/// 全部声道的爬坡报告（khaen-render 的输入）。
#[derive(Clone, Debug, PartialEq)]
pub struct LevelRampReport {
    /// 采样率（Hz）。
    pub sample_rate_hz: f64,
    /// 每步测量窗（s）。
    pub window_seconds: f64,
    /// 数据是否来自离线合成模型（真机测量时为 false）。
    pub simulated: bool,
    /// 每声道报告。
    pub channels: Vec<ChannelRampReport>,
}

impl LevelRampReport {
    /// 是否全部声道成功。
    pub fn ok(&self) -> bool {
        self.channels.iter().all(|channel| channel.ok())
    }

    /// 每声道相对起始电平的增量（dB）：渲染侧直接加到该声道基线上。
    pub fn drive_offsets_dbfs(&self) -> Vec<f64> {
        self.channels
            .iter()
            .map(|channel| channel.boost_db)
            .collect()
    }

    /// 失败声道的错误码（第一个）。
    pub fn first_error_code(&self) -> Option<&'static str> {
        self.channels.iter().find_map(|channel| channel.error_code)
    }

    /// 确定性 JSON（对象键顺序固定；非有限数写 null）。
    ///
    /// 手写而不是用 serde：khaen-calibration 的生产依赖里没有 serde_json（那条依赖
    /// 只在 dev-dependencies 里），而这批产物又是跨 crate 契约（khaen-render 消费）。
    /// 手写一份固定键序的输出，比为了让 crate 多一个依赖而改 Cargo.toml 更小。
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(4_096);
        out.push('{');
        let _ = write!(out, "\"schema\":\"{LEVEL_RAMP_SCHEMA}\"");
        let _ = write!(out, ",\"simulated\":{}", self.simulated);
        let _ = write!(out, ",\"ok\":{}", self.ok());
        let _ = write!(out, ",\"sample_rate_hz\":{}", num(self.sample_rate_hz));
        let _ = write!(
            out,
            ",\"measure_window_seconds\":{}",
            num(self.window_seconds)
        );
        let _ = write!(out, ",\"min_step_db\":{}", num(LEVEL_RAMP_MIN_STEP_DB));
        let _ = write!(out, ",\"max_step_db\":{}", num(LEVEL_RAMP_MAX_STEP_DB));
        let _ = write!(out, ",\"tolerance_db\":{}", num(LEVEL_RAMP_TOLERANCE_DB));
        let _ = write!(
            out,
            ",\"no_response_db\":{}",
            num(LEVEL_RAMP_NO_RESPONSE_DB)
        );
        out.push_str(",\"drive_offsets_dbfs\":");
        push_numbers(&mut out, &self.drive_offsets_dbfs());
        out.push_str(",\"channels\":[");
        for (index, channel) in self.channels.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            channel.push_json(&mut out);
        }
        out.push_str("]}");
        out
    }
}

impl ChannelRampReport {
    fn push_json(&self, out: &mut String) {
        out.push('{');
        let _ = write!(out, "\"channel\":{}", self.channel);
        push_str(out, "label", &self.label);
        let _ = write!(out, ",\"ok\":{}", self.ok());
        push_str(out, "outcome", self.outcome.as_str());
        match self.error_code {
            Some(code) => push_str(out, "error_code", code),
            None => out.push_str(",\"error_code\":null"),
        }
        push_str(out, "message", &self.message);
        out.push_str(",\"bands_hz\":");
        push_numbers(out, &self.bands_hz);
        out.push_str(",\"target_db_spl\":");
        push_numbers(out, &self.target_db_spl);
        out.push_str(",\"measured_db_spl\":");
        push_numbers(out, &self.measured_db_spl);
        out.push_str(",\"residual_db\":");
        push_numbers(out, &self.residual_db);
        let _ = write!(out, ",\"start_dbfs\":{}", num(self.start_dbfs));
        let _ = write!(out, ",\"final_dbfs\":{}", num(self.final_dbfs));
        let _ = write!(out, ",\"boost_db\":{}", num(self.boost_db));
        let _ = write!(out, ",\"spread_before_db\":{}", num(self.spread_before_db));
        let _ = write!(out, ",\"spread_after_db\":{}", num(self.spread_after_db));
        let _ = write!(out, ",\"wake_seconds\":{}", num(self.wake_seconds));
        out.push_str(",\"steps\":[");
        for (index, step) in self.steps.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push('{');
            let _ = write!(out, "\"drive_dbfs\":{}", num(step.drive_dbfs));
            push_str(out, "note", step.note);
            out.push_str(",\"measured_db_spl\":");
            push_numbers(out, &step.measured_db_spl);
            out.push_str(",\"residual_db\":");
            push_numbers(out, &step.residual_db);
            out.push('}');
        }
        out.push_str("]}");
    }
}

/// JSON 数字：非有限值写 null（JSON 没有 NaN/Inf）。
fn num(value: f64) -> String {
    if value.is_finite() {
        // 6 位小数足够（dB 量级），同时避免 1e-17 之类的噪声让产物每次都不一样。
        format!("{value:.6}")
    } else {
        "null".to_string()
    }
}

fn push_numbers(out: &mut String, values: &[f64]) {
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&num(*value));
    }
    out.push(']');
}

fn push_str(out: &mut String, key: &str, value: &str) {
    out.push(',');
    out.push('"');
    out.push_str(key);
    out.push_str("\":");
    push_json_string(out, value);
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if (other as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", other as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// 分带极差（dB，max − min）：用户说的「分带差 19–26 dB」就是这个量。
fn spread_db(values: &[f64]) -> f64 {
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for value in values {
        if value.is_finite() {
            low = low.min(*value);
            high = high.max(*value);
        }
    }
    if low.is_finite() && high.is_finite() && high >= low {
        high - low
    } else {
        f64::NAN
    }
}

/// 下一步的步长：不超过 3 dB，也不超过**最小**分带残差。
///
/// 为什么卡在最小残差而不是最大：驱动 +1 dB 时每带大约 +1 dB，所以步长只要不超过
/// 最小残差，就一定没有任何一带越过目标 —— 这是「中途任何一步都不超标」这条
/// 不扰民保证的充分条件。固定 2–3 dB 的步长在最后一步会越过。
fn next_step_db(min_residual_db: f64) -> f64 {
    if !min_residual_db.is_finite() || min_residual_db <= 0.0 {
        return 0.0;
    }
    min_residual_db.min(LEVEL_RAMP_MAX_STEP_DB)
}

fn residuals(target: &[f64], measured: &[f64]) -> Vec<f64> {
    target
        .iter()
        .zip(measured.iter())
        .map(|(target, measured)| target - measured)
        .collect()
}

fn worst_band(residual_db: &[f64]) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, value) in residual_db.iter().enumerate() {
        if !value.is_finite() {
            continue;
        }
        match best {
            Some((_, current)) if *value <= current => {}
            _ => best = Some((index, *value)),
        }
    }
    best.map(|(index, _)| index)
}

/// 跑一个声道的爬坡闭环，返回报告（永不 panic，失败写进报告）。
pub fn run_channel_ramp(target: &ChannelTarget, plant: &mut dyn LevelPlant) -> ChannelRampReport {
    let mut report = ChannelRampReport {
        channel: target.channel,
        label: target.label.clone(),
        bands_hz: target.bands_hz.clone(),
        target_db_spl: target.target_db_spl.clone(),
        measured_db_spl: vec![f64::NAN; target.bands_hz.len()],
        residual_db: vec![f64::NAN; target.bands_hz.len()],
        start_dbfs: target.start_dbfs,
        final_dbfs: target.start_dbfs,
        boost_db: 0.0,
        spread_before_db: f64::NAN,
        spread_after_db: f64::NAN,
        wake_seconds: 0.0,
        outcome: RampOutcome::NeverWoke,
        error_code: Some(E_LEVEL_RAMP_NEVER_WOKE),
        message: String::new(),
        steps: Vec::new(),
    };
    if let Err(message) = target.validate() {
        report.outcome = RampOutcome::Overshoot;
        report.error_code = Some(E_LEVEL_RAMP_DIM);
        report.message = message;
        return report;
    }

    let mut drive = target.start_dbfs;
    if let Err(message) = plant.set_drive_dbfs(target.channel, drive) {
        report.outcome = RampOutcome::NoResponse;
        report.error_code = Some(E_LEVEL_RAMP_NO_RESPONSE);
        report.message = format!("set drive failed: {message}");
        return report;
    }

    // ---- 唤醒阶段：只播起始电平，一次 5 s，直到看见信号或超时 ----
    let wake_threshold = target
        .target_db_spl
        .iter()
        .cloned()
        .fold(f64::INFINITY, f64::min)
        - LEVEL_RAMP_WAKE_MARGIN_DB;
    let mut measured: Vec<f64>;
    loop {
        match plant.measure_bands(target.channel) {
            Ok(values) => measured = values,
            Err(message) => {
                report.outcome = RampOutcome::NoResponse;
                report.error_code = Some(E_LEVEL_RAMP_NO_RESPONSE);
                report.message = format!("wake measurement failed: {message}");
                return report;
            }
        }
        report.wake_seconds += LEVEL_RAMP_WAKE_SECONDS;
        report.steps.push(RampStepRecord {
            drive_dbfs: drive,
            residual_db: residuals(&target.target_db_spl, &measured),
            measured_db_spl: measured.clone(),
            note: "wake",
        });
        if measured.len() != target.target_db_spl.len() {
            report.outcome = RampOutcome::NoResponse;
            report.error_code = Some(E_LEVEL_RAMP_DIM);
            report.message = format!(
                "measured {} bands for {} targets",
                measured.len(),
                target.target_db_spl.len()
            );
            return report;
        }
        let loudest = measured.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        report.measured_db_spl = measured.clone();
        report.residual_db = residuals(&target.target_db_spl, &measured);
        if loudest >= wake_threshold {
            break;
        }
        if report.wake_seconds >= LEVEL_RAMP_WAKE_TIMEOUT_SECONDS {
            report.outcome = RampOutcome::NeverWoke;
            report.error_code = Some(E_LEVEL_RAMP_NEVER_WOKE);
            report.message = format!(
                "no band exceeded {wake_threshold:.1} dB SPL after {:.0} s of wake excitation at {drive:.1} dBFS (loudest band {loudest:.1}); the speaker is asleep, muted or disconnected",
                report.wake_seconds
            );
            return report;
        }
    }
    report.spread_before_db = spread_db(&measured);

    // ---- 爬坡阶段 ----
    //
    // 一个声道只有一个**标量**驱动电平，可达集合是「实测曲线整体平移」。
    // 所以目标表必须形状可达（各带残差同号且接近），否则怎么加都会顾此失彼：
    // 那不是电平问题，是每带 EQ 的问题。这条判据（Shape）就是为了不把
    // 「目标表本身不可达」伪装成「爬坡没收敛」。
    for _ in 0..LEVEL_RAMP_MAX_STEPS {
        let residual = residuals(&target.target_db_spl, &measured);
        if residual.iter().any(|value| !value.is_finite()) {
            report.outcome = RampOutcome::NoResponse;
            report.error_code = Some(E_LEVEL_RAMP_DIM);
            report.message = format!("non-finite measured level: {measured:?}");
            report.measured_db_spl = measured.clone();
            report.residual_db = residual;
            report.spread_after_db = spread_db(&measured);
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            return report;
        }
        if residual
            .iter()
            .all(|value| value.abs() <= LEVEL_RAMP_TOLERANCE_DB)
        {
            report.outcome = RampOutcome::Converged;
            report.error_code = None;
            report.measured_db_spl = measured.clone();
            report.residual_db = residual;
            report.spread_after_db = spread_db(&measured);
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            report.message = format!(
                "all {} bands within {LEVEL_RAMP_TOLERANCE_DB:.1} dB at {drive:.1} dBFS: per-band spread {:.2} dB -> {:.2} dB",
                measured.len(),
                report.spread_before_db,
                report.spread_after_db
            );
            return report;
        }
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        for value in &residual {
            low = low.min(*value);
            high = high.max(*value);
        }
        if high - low > LEVEL_RAMP_TOLERANCE_DB {
            report.outcome = RampOutcome::Shape;
            report.error_code = Some(E_LEVEL_RAMP_SHAPE);
            report.message = format!(
                "target curve is not reachable with one channel gain: residuals span {:.2} dB ({low:+.2}..{high:+.2}) > tolerance {LEVEL_RAMP_TOLERANCE_DB:.1} dB at {drive:.1} dBFS. A scalar level only shifts the whole curve; make the target table congruent (reference response + target offset) or apply per-band EQ",
                high - low
            );
            report.measured_db_spl = measured.clone();
            report.residual_db = residual;
            report.spread_after_db = spread_db(&measured);
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            return report;
        }
        if low <= 0.0 {
            // 某一带已经高出目标超过容差，而本闭环只能上行。
            report.outcome = RampOutcome::Overshoot;
            report.error_code = Some(E_LEVEL_RAMP_OVERSHOOT);
            report.message = format!(
                "at {drive:.1} dBFS the loudest band is already {overshoot:.2} dB above its target; this ramp only increases, so it cannot back off; lower the start level or the render baseline",
                overshoot = -low
            );
            report.measured_db_spl = measured.clone();
            report.residual_db = residual;
            report.spread_after_db = spread_db(&measured);
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            return report;
        }
        let step = next_step_db(low);
        let next = drive + step;
        let next = next.min(target.max_dbfs).min(WARMUP_MAX_LEVEL_DBFS);
        if !(next > drive) {
            report.outcome = RampOutcome::Clamped;
            report.error_code = Some(E_LEVEL_RAMP_CLAMPED);
            report.message = format!(
                "drive is clamped at {drive:.1} dBFS (limit {:.1}) with {low:.1} dB residual left; cannot go louder",
                target.max_dbfs
            );
            report.measured_db_spl = measured.clone();
            report.spread_after_db = spread_db(&measured);
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            return report;
        }
        if next - target.start_dbfs > LEVEL_RAMP_MAX_TOTAL_BOOST_DB {
            report.outcome = RampOutcome::Clamped;
            report.error_code = Some(E_LEVEL_RAMP_CLAMPED);
            report.message = format!(
                "total boost would exceed {LEVEL_RAMP_MAX_TOTAL_BOOST_DB:.1} dB; refusing to keep pushing"
            );
            report.measured_db_spl = measured.clone();
            report.spread_after_db = spread_db(&measured);
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            return report;
        }
        if let Err(message) = plant.set_drive_dbfs(target.channel, next) {
            report.outcome = RampOutcome::NoResponse;
            report.error_code = Some(E_LEVEL_RAMP_NO_RESPONSE);
            report.message = format!("set drive failed: {message}");
            return report;
        }
        let worst = worst_band(&residual);
        let next_measured = match plant.measure_bands(target.channel) {
            Ok(values) => values,
            Err(message) => {
                report.outcome = RampOutcome::NoResponse;
                report.error_code = Some(E_LEVEL_RAMP_NO_RESPONSE);
                report.message = format!("ramp measurement failed: {message}");
                return report;
            }
        };
        if next_measured.len() != target.target_db_spl.len() {
            report.outcome = RampOutcome::NoResponse;
            report.error_code = Some(E_LEVEL_RAMP_DIM);
            report.message = format!(
                "measured {} bands for {} targets",
                next_measured.len(),
                target.target_db_spl.len()
            );
            return report;
        }
        let prev = drive;
        drive = next;
        report.steps.push(RampStepRecord {
            drive_dbfs: drive,
            residual_db: residuals(&target.target_db_spl, &next_measured),
            measured_db_spl: next_measured.clone(),
            note: "ramp",
        });
        // 无响应/饱和：盯「最缺的那一带」——如果它不动，继续加只会越过别处。
        if let Some(worst) = worst {
            let delta = next_measured[worst] - measured[worst];
            if delta < LEVEL_RAMP_NO_RESPONSE_DB {
                report.outcome = RampOutcome::NoResponse;
                report.error_code = Some(E_LEVEL_RAMP_NO_RESPONSE);
                report.message = format!(
                    "band {:.1} Hz moved {delta:.2} dB for a {:+.2} dB drive change (threshold {LEVEL_RAMP_NO_RESPONSE_DB:.2} dB): no response / saturated / still asleep",
                    target.bands_hz[worst], drive - prev
                );
                report.residual_db = residuals(&target.target_db_spl, &next_measured);
                report.spread_after_db = spread_db(&next_measured);
                report.measured_db_spl = next_measured;
                report.final_dbfs = drive;
                report.boost_db = drive - target.start_dbfs;
                return report;
            }
        }
        // 越过目标同样必须报：只上行的保证被破坏了。
        let mut crossed = false;
        for (target_value, measured_value) in target.target_db_spl.iter().zip(next_measured.iter())
        {
            if *measured_value > *target_value + LEVEL_RAMP_TOLERANCE_DB {
                crossed = true;
            }
        }
        if crossed {
            report.outcome = RampOutcome::Overshoot;
            report.error_code = Some(E_LEVEL_RAMP_OVERSHOOT);
            report.message = format!(
                "a {:+.2} dB drive step overshot the target by more than {LEVEL_RAMP_TOLERANCE_DB:.1} dB at {drive:.1} dBFS; the plant gain exceeds 1 dB/dB — the no-overshoot guarantee is violated",
                drive - prev
            );
            report.residual_db = residuals(&target.target_db_spl, &next_measured);
            report.spread_after_db = spread_db(&next_measured);
            report.measured_db_spl = next_measured;
            report.final_dbfs = drive;
            report.boost_db = drive - target.start_dbfs;
            return report;
        }
        measured = next_measured;
    }

    report.outcome = RampOutcome::StepLimit;
    report.error_code = Some(E_LEVEL_RAMP_STEP_LIMIT);
    report.message =
        format!("still not within tolerance after {LEVEL_RAMP_MAX_STEPS} steps at {drive:.1} dBFS");
    report.measured_db_spl = measured.clone();
    report.residual_db = residuals(&target.target_db_spl, &measured);
    report.spread_after_db = spread_db(&measured);
    report.final_dbfs = drive;
    report.boost_db = drive - target.start_dbfs;
    report
}

/// 跑多个声道的爬坡。
pub fn run_level_ramp(
    targets: &[ChannelTarget],
    plant: &mut dyn LevelPlant,
    sample_rate_hz: f64,
    simulated: bool,
) -> LevelRampReport {
    let channels = targets
        .iter()
        .map(|target| run_channel_ramp(target, plant))
        .collect();
    LevelRampReport {
        sample_rate_hz,
        window_seconds: LEVEL_RAMP_MEASURE_WINDOW_SECONDS,
        simulated,
        channels,
    }
}

// ---------------------------------------------------------------------------
// 离线合成模型（供 --simulate 与单元测试）
// ---------------------------------------------------------------------------

/// 合成「房间 + 喇叭」模型：每带 SPL = 参考值 + (驱动 − 参考驱动) × gain，过了饱和点就夹住。
///
/// 这不是"假装测量"：它只用来离线验证状态机（见 `simulated` 字段），
/// 并且刻意建模了三种真机行为——待机唤醒延迟、饱和、本底噪声下限。
#[derive(Clone, Debug, PartialEq)]
pub struct SyntheticPlant {
    /// 本底噪声（dB SPL）：测得值不会低于它。
    pub noise_floor_db_spl: f64,
    /// 参考驱动电平（dBFS）。
    pub ref_drive_dbfs: f64,
    /// 参考驱动电平下每带的 SPL。
    pub ref_spl_db: Vec<f64>,
    /// 驱动 +1 dB 时实测涨多少 dB（真机约 1.0；>1 表示共振）。
    pub gain_db_per_db: f64,
    /// 每带饱和电平（dB SPL）：不设则用 f64::INFINITY。
    pub saturation_db_spl: Vec<f64>,
    /// 前几个 5 s 窗还在待机（返回本底噪声）。
    pub sleeping_windows: u32,
    /// 当前驱动电平。
    drive_dbfs: f64,
    /// 已经过去的唤醒窗数。
    windows: u32,
}

impl SyntheticPlant {
    /// 新建。
    pub fn new(
        noise_floor_db_spl: f64,
        ref_drive_dbfs: f64,
        ref_spl_db: Vec<f64>,
        gain_db_per_db: f64,
        saturation_db_spl: Vec<f64>,
        sleeping_windows: u32,
    ) -> Self {
        SyntheticPlant {
            noise_floor_db_spl,
            ref_drive_dbfs,
            ref_spl_db,
            gain_db_per_db,
            saturation_db_spl,
            sleeping_windows,
            drive_dbfs: ref_drive_dbfs,
            windows: 0,
        }
    }
}

impl LevelPlant for SyntheticPlant {
    fn set_drive_dbfs(&mut self, _channel: u32, level_dbfs: f64) -> Result<(), String> {
        self.drive_dbfs = level_dbfs;
        Ok(())
    }

    fn measure_bands(&mut self, _channel: u32) -> Result<Vec<f64>, String> {
        self.windows = self.windows.saturating_add(1);
        if self.windows <= self.sleeping_windows {
            return Ok(vec![self.noise_floor_db_spl; self.ref_spl_db.len()]);
        }
        let delta = (self.drive_dbfs - self.ref_drive_dbfs) * self.gain_db_per_db;
        Ok(self
            .ref_spl_db
            .iter()
            .enumerate()
            .map(|(index, reference)| {
                let ceiling = self
                    .saturation_db_spl
                    .get(index)
                    .copied()
                    .unwrap_or(f64::INFINITY);
                (reference + delta)
                    .min(ceiling)
                    .max(self.noise_floor_db_spl)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BANDS: [f64; 7] = [50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0];

    fn target() -> ChannelTarget {
        ChannelTarget {
            channel: 3,
            label: "SR".to_string(),
            bands_hz: BANDS.to_vec(),
            target_db_spl: vec![75.0; BANDS.len()],
            start_dbfs: -30.0,
            max_dbfs: -6.0,
        }
    }

    #[test]
    fn converges_with_small_upward_steps_and_never_overshoots() {
        // 参考点：驱动 -30 dBFS 时各带 60..81 dB（分带极差 21 dB），gain = 1。
        // 目标是「同一形状 + 15 dB 偏移」——单标量电平能到的那种目标。
        let plant_ref = [60.0, 63.0, 66.0, 69.0, 72.0, 75.0, 81.0];
        let mut target = target();
        target.target_db_spl = plant_ref.iter().map(|value| value + 15.0).collect();
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            plant_ref.to_vec(),
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_channel_ramp(&target, &mut plant);
        assert_eq!(report.outcome, RampOutcome::Converged, "{report:?}");
        assert!(report.ok());
        assert!(report.boost_db > 0.0);
        // 收敛判据是**分带残差**，不是实测极差：一个标量电平只能整体平移，
        // 喇叭自身的 21 dB 分带极差不会因为加电平而变小（这也正是产物必须带
        // 目标表、而判据必须看残差的原因）。
        assert!((report.spread_before_db - 21.0).abs() < 1e-6);
        assert!((report.spread_after_db - 21.0).abs() < 1e-6);
        assert!(
            report
                .residual_db
                .iter()
                .all(|value| value.abs() <= LEVEL_RAMP_TOLERANCE_DB),
            "residuals {:?}",
            report.residual_db
        );
        // 每一步都只上行、每步 <= 3 dB、实测都没越过目标。
        let mut previous = report.start_dbfs;
        for step in report.steps.iter().filter(|step| step.note == "ramp") {
            let delta = step.drive_dbfs - previous;
            assert!(delta > 0.0, "step must increase: {step:?}");
            assert!(
                delta <= LEVEL_RAMP_MAX_STEP_DB + 1e-9,
                "step {delta} too big"
            );
            let worst = step
                .measured_db_spl
                .iter()
                .zip(report.target_db_spl.iter())
                .map(|(measured, target)| measured - target)
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                worst <= LEVEL_RAMP_TOLERANCE_DB + 1e-9,
                "measured exceeded target by {worst}"
            );
            previous = step.drive_dbfs;
        }
        assert_eq!(report.final_dbfs, previous);
    }

    #[test]
    fn sleeping_subwoofer_converges_after_waking() {
        // 第一个 5 s 窗还在待机（返回本底），第二个窗醒来。
        let mut plant = SyntheticPlant::new(
            25.0,
            -30.0,
            vec![70.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            1,
        );
        let report = run_channel_ramp(&target(), &mut plant);
        assert_eq!(report.outcome, RampOutcome::Converged, "{report:?}");
        assert!((report.wake_seconds - 10.0).abs() < 1e-9);
        assert_eq!(report.steps[0].note, "wake");
        assert_eq!(report.steps[1].note, "wake");
    }

    #[test]
    fn never_waking_speaker_fails_loudly() {
        // 一直待机（> 20 s 超时）：必须 NeverWoke，不许假成功。
        let mut plant = SyntheticPlant::new(
            25.0,
            -30.0,
            vec![70.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            10,
        );
        let report = run_channel_ramp(&target(), &mut plant);
        assert_eq!(report.outcome, RampOutcome::NeverWoke);
        assert_eq!(report.error_code, Some(E_LEVEL_RAMP_NEVER_WOKE));
        assert!(!report.ok());
        assert!(report.message.contains("asleep"), "{}", report.message);
        assert!(report.final_dbfs == report.start_dbfs);
    }

    #[test]
    fn saturated_band_reports_no_response() {
        // 200 Hz 那只带饱和在 70 dB（目标 75）：加电平后它不动，必须报 NoResponse。
        let mut saturation = vec![f64::INFINITY; BANDS.len()];
        saturation[BANDS.len() - 1] = 70.0;
        let mut plant =
            SyntheticPlant::new(20.0, -30.0, vec![68.0; BANDS.len()], 1.0, saturation, 0);
        let report = run_channel_ramp(&target(), &mut plant);
        assert_eq!(report.outcome, RampOutcome::NoResponse, "{report:?}");
        assert_eq!(report.error_code, Some(E_LEVEL_RAMP_NO_RESPONSE));
        assert!(
            report.message.contains("200.0 Hz"),
            "message should name the band: {}",
            report.message
        );
    }

    #[test]
    fn starting_above_target_is_an_overshoot_not_a_silent_pass() {
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![90.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_channel_ramp(&target(), &mut plant);
        assert_eq!(report.outcome, RampOutcome::Overshoot);
        assert_eq!(report.error_code, Some(E_LEVEL_RAMP_OVERSHOOT));
    }

    #[test]
    fn drive_ceiling_produces_clamped() {
        // 目标 95 dB，但 max_dbfs 只允许 +3 dB（-27 dBFS）→ 顶到上限就 Clamped。
        let mut target = target();
        target.target_db_spl = vec![95.0; BANDS.len()];
        target.max_dbfs = -27.0;
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![70.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_channel_ramp(&target, &mut plant);
        assert_eq!(report.outcome, RampOutcome::Clamped, "{report:?}");
        assert_eq!(report.error_code, Some(E_LEVEL_RAMP_CLAMPED));
    }

    #[test]
    fn resonant_plant_that_overshoots_is_reported() {
        // gain = 3 dB/dB：2 dB 的驱动变化会让实测跳 6 dB，越过目标。
        let mut target = target();
        target.target_db_spl = vec![75.0; BANDS.len()];
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![70.0; BANDS.len()],
            3.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_channel_ramp(&target, &mut plant);
        assert_eq!(report.outcome, RampOutcome::Overshoot, "{report:?}");
    }

    #[test]
    fn report_json_is_parseable_and_carries_the_render_offsets() {
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![70.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_level_ramp(&[target()], &mut plant, 48_000.0, true);
        assert!(report.ok());
        let text = report.to_json();
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(parsed["schema"], LEVEL_RAMP_SCHEMA);
        assert_eq!(parsed["simulated"], true);
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["channels"][0]["channel"], 3);
        let offsets = parsed["drive_offsets_dbfs"].as_array().expect("offsets");
        assert_eq!(offsets.len(), 1);
        let boost = parsed["channels"][0]["boost_db"].as_f64().expect("boost");
        assert!((offsets[0].as_f64().expect("offset") - boost).abs() < 1e-6);
        // 确定性：同一份报告两次序列化逐字节相同。
        assert_eq!(text, report.to_json());
    }

    #[test]
    fn dimension_mismatch_is_rejected_before_touching_the_plant() {
        let mut bad = target();
        bad.target_db_spl.pop();
        let error = bad.validate().expect_err("must reject");
        assert!(error.contains("bands"), "{error}");
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![70.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_channel_ramp(&bad, &mut plant);
        assert!(!report.ok());
        assert!(report.steps.is_empty());
    }

    #[test]
    fn step_size_is_capped_by_the_smallest_residual() {
        // 关键不变量：步长 <= 最小残差 ⇒ 没有任何一带会越过目标。
        assert!((next_step_db(10.0) - LEVEL_RAMP_MAX_STEP_DB).abs() < 1e-12);
        assert!((next_step_db(2.5) - 2.5).abs() < 1e-12);
        assert!((next_step_db(1.4) - 1.4).abs() < 1e-12);
        assert_eq!(next_step_db(0.0), 0.0);
        assert_eq!(next_step_db(-1.0), 0.0);
        assert_eq!(next_step_db(f64::NAN), 0.0);
    }

    #[test]
    fn unreachable_target_shape_is_reported_not_ground_through() {
        // 平坦目标 90 dB，但喇叭自身分带极差 21 dB：单标量电平永远抹不平，
        // 必须报 shape_unreachable，而不是耗光步数后报个含糊的失败。
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![60.0, 63.0, 66.0, 69.0, 72.0, 75.0, 81.0],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let mut target = target();
        target.target_db_spl = vec![90.0; BANDS.len()];
        let report = run_channel_ramp(&target, &mut plant);
        assert_eq!(report.outcome, RampOutcome::Shape, "{report:?}");
        assert_eq!(report.error_code, Some(E_LEVEL_RAMP_SHAPE));
        assert!(
            report.message.contains("not reachable"),
            "{}",
            report.message
        );
        // 没有白走任何一步（形状不可达在起步就判掉）。
        assert_eq!(
            report
                .steps
                .iter()
                .filter(|step| step.note == "ramp")
                .count(),
            0
        );
    }

    #[test]
    fn drive_never_exceeds_the_warmup_ceiling() {
        // 复用 warmup 的限幅常量，而且必须真的生效：目标故意要 140 dB、上限给到 0 dBFS，
        // 实际驱动电平也不许超过 WARMUP_MAX_LEVEL_DBFS。
        let mut target = target();
        target.target_db_spl = vec![140.0; BANDS.len()];
        target.max_dbfs = 0.0;
        let mut plant = SyntheticPlant::new(
            20.0,
            -30.0,
            vec![70.0; BANDS.len()],
            1.0,
            vec![f64::INFINITY; BANDS.len()],
            0,
        );
        let report = run_channel_ramp(&target, &mut plant);
        assert!(!report.ok());
        assert!(
            report.final_dbfs <= WARMUP_MAX_LEVEL_DBFS + 1e-9,
            "final {} exceeded the warmup ceiling",
            report.final_dbfs
        );
        for step in &report.steps {
            assert!(
                step.drive_dbfs <= WARMUP_MAX_LEVEL_DBFS + 1e-9,
                "step {} exceeded the warmup ceiling",
                step.drive_dbfs
            );
        }
    }
}
