//! 电平校准：唤醒前导 + PID 自动对准电平（用户 2026-11-30 口径）。
//!
//! 每个声道、每轮测量开始前各做一次：先播白噪声，确认这个音箱「醒着」；醒来后用 PID
//! 在约 5 s 内把采集宽带 RMS 拉到目标，冻结该声道本次测量的驱动电平；之后才开始正常扫频。
//!
//! 真机依据（2026-11-30 N150 job-0011，ch7 低音炮）：三遍扫频里第 1 遍宽带 RMS −72.6 dBFS
//! 与采集开头静音段完全一致（整遍没出声），第 2、3 遍 −26.4/−26.1 dBFS 正常 —— 即轮到它时
//! 功放还在待机。
//!
//! 边界：超时仍没声音 → TimedOut，调用方必须如实失败（E_WARMUP_NO_SIGNAL）；PID 不收敛也要
//! 在报告里写明；调整后的电平夹在 [−48, −6] dBFS。

use std::fmt;
use std::fmt::Write as _;

use crate::job::sha256_hex;

/// 白噪起始电平相对测量驱动电平的下调量（dB）。
pub const WARMUP_NOISE_LEVEL_OFFSET_DB: f64 = 12.0;
/// 判定「有声音」的裕量（dB，高于播放前底噪）。
pub const WARMUP_LEVEL_MARGIN_DB: f64 = 12.0;
/// 唤醒等待上限（秒）。
pub const WARMUP_TIMEOUT_SECONDS: f64 = 20.0;
/// PID 对准阶段时长（秒）。
pub const WARMUP_PID_SECONDS: f64 = 5.0;
/// PID 收敛判据（dB）。
pub const WARMUP_TOLERANCE_DB: f64 = 1.0;
/// 采集电平目标（宽带 RMS，dBFS）。
pub const WARMUP_TARGET_RMS_DBFS: f64 = -30.0;
/// 驱动电平下限（dBFS）。
pub const WARMUP_MIN_LEVEL_DBFS: f64 = -48.0;
/// 驱动电平上限（dBFS）。
pub const WARMUP_MAX_LEVEL_DBFS: f64 = -6.0;
/// 单步最大调整量（dB）。
pub const WARMUP_MAX_STEP_DB: f64 = 6.0;
/// 底噪估计用的开头块数。
pub const WARMUP_NOISE_BLOCKS: u32 = 3;
/// 单次白噪播放块上限（秒）。
pub const WARMUP_MAX_CHUNK_SECONDS: f64 = 6.0;
/// 报告 schema。
pub const WARMUP_SCHEMA: &str = "khaen-cal-warmup/v1";
/// 稳定错误码：白噪声期间一直没有电平（该声道没被唤醒）。
pub const E_WARMUP_NO_SIGNAL: &str = "E_STAGE_WARMUP_NO_SIGNAL";
/// 稳定错误码：引擎不支持电平校准（不得假装做过）。
pub const E_WARMUP_UNSUPPORTED: &str = "E_STAGE_WARMUP_UNSUPPORTED";

/// 电平校准请求。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarmupRequest {
    /// 目标声道（播放通道号）。
    pub channel: u32,
    /// 起始白噪电平（dBFS）。
    pub start_level_dbfs: f64,
    /// 采集电平目标（宽带 RMS，dBFS）。
    pub target_rms_dbfs: f64,
    /// 唤醒等待上限（秒）。
    pub timeout_seconds: f64,
    /// PID 阶段时长上限（秒）。
    pub pid_seconds: f64,
}

impl WarmupRequest {
    /// 按测量驱动电平推出默认请求（白噪比扫频低 12 dB）。
    pub fn for_drive_level(channel: u32, drive_dbfs: f64) -> Self {
        WarmupRequest {
            channel,
            start_level_dbfs: (drive_dbfs - WARMUP_NOISE_LEVEL_OFFSET_DB)
                .clamp(WARMUP_MIN_LEVEL_DBFS, WARMUP_MAX_LEVEL_DBFS),
            target_rms_dbfs: WARMUP_TARGET_RMS_DBFS,
            timeout_seconds: WARMUP_TIMEOUT_SECONDS,
            pid_seconds: WARMUP_PID_SECONDS,
        }
    }

    /// 严格校验。
    pub fn validate(&self) -> Result<(), String> {
        if !self.start_level_dbfs.is_finite()
            || !(WARMUP_MIN_LEVEL_DBFS..=WARMUP_MAX_LEVEL_DBFS).contains(&self.start_level_dbfs)
        {
            return Err(format!(
                "warmup start level {:.1} dBFS outside [{}, {}]",
                self.start_level_dbfs, WARMUP_MIN_LEVEL_DBFS, WARMUP_MAX_LEVEL_DBFS
            ));
        }
        if !self.target_rms_dbfs.is_finite() || !(-80.0..=-6.0).contains(&self.target_rms_dbfs) {
            return Err(format!(
                "warmup target {:.1} dBFS outside [-80, -6]",
                self.target_rms_dbfs
            ));
        }
        if !self.timeout_seconds.is_finite() || !(1.0..=120.0).contains(&self.timeout_seconds) {
            return Err(format!(
                "warmup timeout {:.1} s outside [1, 120]",
                self.timeout_seconds
            ));
        }
        if !self.pid_seconds.is_finite() || !(1.0..=30.0).contains(&self.pid_seconds) {
            return Err(format!(
                "warmup pid_seconds {:.1} outside [1, 30]",
                self.pid_seconds
            ));
        }
        Ok(())
    }
}

/// 电平校准状态机的输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupState {
    /// 还没听到声音（音箱可能仍在待机）：继续播。
    WaitingForSignal,
    /// 已听到声音，PID 正在对准电平。
    Aligning,
    /// 对准完成（或 PID 时间用尽），可以开始扫频。
    Ready,
    /// 超时仍没声音：如实失败。
    TimedOut,
}

/// PID 电平控制器（dB 域：误差 = 目标 − 实测）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelPid {
    kp: f64,
    ki: f64,
    integral: f64,
    prev_error: Option<f64>,
}

impl LevelPid {
    /// 构造。
    pub fn new() -> Self {
        LevelPid {
            kp: 0.7,
            ki: 0.25,
            integral: 0.0,
            prev_error: None,
        }
    }

    /// 一步 PID：返回下一块的调整量（dB，已限幅）。
    pub fn step(&mut self, target_dbfs: f64, measured_dbfs: f64) -> f64 {
        let error = target_dbfs - measured_dbfs;
        self.integral = (self.integral + error * self.ki).clamp(-18.0, 18.0);
        let _ = self.prev_error.replace(error);
        ((self.kp * error) + self.integral).clamp(-WARMUP_MAX_STEP_DB, WARMUP_MAX_STEP_DB)
    }
}

impl Default for LevelPid {
    fn default() -> Self {
        LevelPid::new()
    }
}

/// 电平校准状态机（纯逻辑，逐采集块推进）。
#[derive(Debug, Clone)]
pub struct WarmupTracker {
    request: WarmupRequest,
    noise_blocks: u32,
    noise_sum_dbfs: f64,
    noise_floor_dbfs: Option<f64>,
    pid: LevelPid,
    level_dbfs: f64,
    signal_dbfs: Option<f64>,
    blocks: u64,
    waited_seconds: Option<f64>,
    last_error_db: Option<f64>,
    timed_out: bool,
}

impl WarmupTracker {
    /// 新建。
    pub fn new(request: WarmupRequest) -> Self {
        WarmupTracker {
            request,
            noise_blocks: 0,
            noise_sum_dbfs: 0.0,
            noise_floor_dbfs: None,
            pid: LevelPid::new(),
            level_dbfs: request.start_level_dbfs,
            signal_dbfs: None,
            blocks: 0,
            waited_seconds: None,
            last_error_db: None,
            timed_out: false,
        }
    }

    /// 直接给定播放前底噪（调用方先用一段静音会话测出来）。
    ///
    /// 为什么需要它：白噪声是从第一块就开播的，若不先单独测底噪，前 3 块会把白噪本身
    /// 当成底噪，之后所有电平都"不够响"，永远等不到唤醒。
    pub fn set_noise_floor(&mut self, floor_dbfs: f64) {
        self.noise_floor_dbfs = Some(floor_dbfs);
        self.noise_blocks = WARMUP_NOISE_BLOCKS;
        self.noise_sum_dbfs = floor_dbfs * f64::from(WARMUP_NOISE_BLOCKS);
    }

    /// 当前应播放的白噪电平（dBFS）。
    pub fn level_dbfs(&self) -> f64 {
        self.level_dbfs
    }

    /// 最终采用的扫频驱动电平（白噪 + 12 dB，夹在合法范围）。
    pub fn drive_level_dbfs(&self) -> f64 {
        (self.level_dbfs + WARMUP_NOISE_LEVEL_OFFSET_DB)
            .clamp(WARMUP_MIN_LEVEL_DBFS, WARMUP_MAX_LEVEL_DBFS)
    }

    /// 推进一个采集块。
    pub fn push_block(&mut self, rms_dbfs: f64, elapsed_seconds: f64) -> WarmupState {
        self.blocks += 1;
        if self.noise_floor_dbfs.is_none() {
            self.noise_sum_dbfs += rms_dbfs;
            self.noise_blocks += 1;
            if self.noise_blocks >= WARMUP_NOISE_BLOCKS {
                self.noise_floor_dbfs = Some(self.noise_sum_dbfs / f64::from(self.noise_blocks));
            } else if elapsed_seconds >= self.request.timeout_seconds {
                self.timed_out = true;
                return WarmupState::TimedOut;
            } else {
                return WarmupState::WaitingForSignal;
            }
        }
        let floor = self.noise_floor_dbfs.unwrap_or(rms_dbfs);
        if rms_dbfs <= floor + WARMUP_LEVEL_MARGIN_DB {
            if elapsed_seconds >= self.request.timeout_seconds {
                self.timed_out = true;
                return WarmupState::TimedOut;
            }
            return WarmupState::WaitingForSignal;
        }
        if self.waited_seconds.is_none() {
            self.waited_seconds = Some(elapsed_seconds);
        }
        self.signal_dbfs = Some(rms_dbfs);
        let error = self.request.target_rms_dbfs - rms_dbfs;
        self.last_error_db = Some(error);
        if error.abs() <= WARMUP_TOLERANCE_DB {
            return WarmupState::Ready;
        }
        if elapsed_seconds - self.waited_seconds.unwrap_or(elapsed_seconds)
            >= self.request.pid_seconds
        {
            return WarmupState::Ready;
        }
        let step = self.pid.step(self.request.target_rms_dbfs, rms_dbfs);
        self.level_dbfs =
            (self.level_dbfs + step).clamp(WARMUP_MIN_LEVEL_DBFS, WARMUP_MAX_LEVEL_DBFS);
        WarmupState::Aligning
    }

    /// 汇总报告。
    pub fn report(&self, simulated: bool) -> WarmupReport {
        let converged = self
            .last_error_db
            .map(|error| error.abs() <= WARMUP_TOLERANCE_DB)
            .unwrap_or(false);
        WarmupReport {
            schema: WARMUP_SCHEMA,
            channel: self.request.channel,
            start_level_dbfs: self.request.start_level_dbfs,
            target_rms_dbfs: self.request.target_rms_dbfs,
            final_level_dbfs: self.level_dbfs,
            drive_level_dbfs: self.drive_level_dbfs(),
            noise_floor_dbfs: self.noise_floor_dbfs,
            signal_dbfs: self.signal_dbfs,
            waited_seconds: self.waited_seconds.unwrap_or(0.0),
            blocks: self.blocks,
            converged,
            timed_out: self.timed_out,
            simulated,
        }
    }
}

/// 一次电平校准的证据。
#[derive(Debug, Clone, PartialEq)]
pub struct WarmupReport {
    /// schema。
    pub schema: &'static str,
    /// 声道。
    pub channel: u32,
    /// 起始白噪电平（dBFS）。
    pub start_level_dbfs: f64,
    /// 目标采集电平（宽带 RMS，dBFS）。
    pub target_rms_dbfs: f64,
    /// 最终白噪电平（dBFS）。
    pub final_level_dbfs: f64,
    /// 最终采用的扫频驱动电平（dBFS）。
    pub drive_level_dbfs: f64,
    /// 播放前底噪（dBFS；块数不足为 None）。
    pub noise_floor_dbfs: Option<f64>,
    /// 检出的信号电平（dBFS；没声音为 None）。
    pub signal_dbfs: Option<f64>,
    /// 从开始到第一次听到声音的等待时长（秒）。
    pub waited_seconds: f64,
    /// 采集块数。
    pub blocks: u64,
    /// PID 是否收敛到 ±1 dB。
    pub converged: bool,
    /// 是否超时（没声音）。
    pub timed_out: bool,
    /// 是否来自离线合成引擎。
    pub simulated: bool,
}

impl WarmupReport {
    /// JSON（确定性）。
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("{\"schema\":\"khaen-cal-warmup/v1\"");
        let _ = write!(out, ",\"channel\":{}", self.channel);
        let _ = write!(out, ",\"start_level_dbfs\":{:.6}", self.start_level_dbfs);
        let _ = write!(out, ",\"target_rms_dbfs\":{:.6}", self.target_rms_dbfs);
        let _ = write!(out, ",\"final_level_dbfs\":{:.6}", self.final_level_dbfs);
        let _ = write!(out, ",\"drive_level_dbfs\":{:.6}", self.drive_level_dbfs);
        match self.noise_floor_dbfs {
            Some(value) => {
                let _ = write!(out, ",\"noise_floor_dbfs\":{value:.6}");
            }
            None => out.push_str(",\"noise_floor_dbfs\":null"),
        }
        match self.signal_dbfs {
            Some(value) => {
                let _ = write!(out, ",\"signal_dbfs\":{value:.6}");
            }
            None => out.push_str(",\"signal_dbfs\":null"),
        }
        let _ = write!(out, ",\"waited_seconds\":{:.6}", self.waited_seconds);
        let _ = write!(out, ",\"blocks\":{}", self.blocks);
        let _ = write!(out, ",\"converged\":{}", self.converged);
        let _ = write!(out, ",\"timed_out\":{}", self.timed_out);
        let _ = write!(out, ",\"simulated\":{}", self.simulated);
        out.push('}');
        out
    }

    /// 报告 sha256（证据绑定）。
    pub fn sha256(&self) -> String {
        sha256_hex(self.to_json().as_bytes())
    }

    /// 一句人读摘要。
    pub fn summary(&self) -> String {
        if self.timed_out {
            return format!(
                "level calibration TIMED OUT: white noise at {:.1} dBFS produced no level above the {:.1} dBFS noise floor — this speaker never woke up",
                self.start_level_dbfs,
                self.noise_floor_dbfs.unwrap_or(f64::NAN)
            );
        }
        format!(
            "level calibration ok: waited {:.1} s, drive level {:.1} dBFS, measured {:.1} dBFS RMS (target {:.1}), converged={}",
            self.waited_seconds,
            self.drive_level_dbfs,
            self.signal_dbfs.unwrap_or(f64::NAN),
            self.target_rms_dbfs,
            self.converged
        )
    }
}

impl fmt::Display for WarmupReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.summary())
    }
}

/// 生成一段白噪声（交错 f32，只写 channel 这一路，其它路静音）。
pub fn render_white_noise(
    frames: usize,
    channels: usize,
    channel: usize,
    level_dbfs: f64,
    seed: u64,
) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * channels];
    if frames == 0 || channels == 0 || channel >= channels {
        return out;
    }
    let peak = 10.0f64.powf(level_dbfs / 20.0) as f32;
    let mut state = seed | 1;
    for frame in 0..frames {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let unit = ((state >> 33) as u32) as f32 / (u32::MAX as f32);
        out[frame * channels + channel] = (unit * 2.0 - 1.0) * peak;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> WarmupRequest {
        WarmupRequest::for_drive_level(7, -12.0)
    }

    #[test]
    fn request_defaults_and_validation_are_explicit() {
        let request = request();
        assert_eq!(request.channel, 7);
        assert_eq!(request.start_level_dbfs, -24.0);
        assert_eq!(request.target_rms_dbfs, WARMUP_TARGET_RMS_DBFS);
        assert!(request.validate().is_ok());
        let bad = WarmupRequest {
            target_rms_dbfs: 0.0,
            ..request
        };
        assert!(bad.validate().unwrap_err().contains("target"));
        let bad = WarmupRequest {
            timeout_seconds: 0.0,
            ..request
        };
        assert!(bad.validate().unwrap_err().contains("timeout"));
    }

    #[test]
    fn tracker_waits_for_wakeup_then_aligns_level() {
        let mut tracker = WarmupTracker::new(request());
        for index in 0..3 {
            assert_eq!(
                tracker.push_block(-75.0, f64::from(index) * 0.1),
                WarmupState::WaitingForSignal
            );
        }
        let level_before = tracker.level_dbfs();
        assert_eq!(
            tracker.push_block(-74.0, 1.0),
            WarmupState::WaitingForSignal
        );
        assert_eq!(tracker.level_dbfs(), level_before);
        let state = tracker.push_block(-50.0, 6.0);
        assert_eq!(state, WarmupState::Aligning);
        assert!(
            tracker.level_dbfs() > level_before,
            "PID must raise the level when the capture is too quiet"
        );
        let report = tracker.report(false);
        assert!(!report.timed_out);
        assert!(report.signal_dbfs.is_some());
    }

    #[test]
    fn tracker_reports_timeout_when_never_audible() {
        let mut tracker = WarmupTracker::new(request());
        let mut state = WarmupState::WaitingForSignal;
        let mut elapsed = 0.0;
        while state != WarmupState::TimedOut && elapsed < 60.0 {
            elapsed += 0.1;
            state = tracker.push_block(-75.0, elapsed);
        }
        assert_eq!(state, WarmupState::TimedOut);
        let report = tracker.report(false);
        assert!(report.timed_out);
        assert!(report.signal_dbfs.is_none());
        assert!(report.summary().contains("never woke up"));
        assert!(report.drive_level_dbfs.is_finite());
    }

    #[test]
    fn tracker_converges_when_already_on_target() {
        let mut tracker = WarmupTracker::new(request());
        for index in 0..3 {
            tracker.push_block(-75.0, f64::from(index) * 0.1);
        }
        let state = tracker.push_block(WARMUP_TARGET_RMS_DBFS, 1.0);
        assert_eq!(state, WarmupState::Ready);
        let report = tracker.report(false);
        assert!(report.converged);
        assert!(report.summary().contains("converged=true"));
    }

    #[test]
    fn white_noise_is_deterministic_and_only_on_the_target_channel() {
        let frames = 480;
        let channels = 4;
        let first = render_white_noise(frames, channels, 2, -30.0, 7);
        let second = render_white_noise(frames, channels, 2, -30.0, 7);
        assert_eq!(first, second);
        for frame in 0..frames {
            for channel in 0..channels {
                let value = first[frame * channels + channel];
                if channel == 2 {
                    assert!(value.abs() <= 10f32.powf(-30.0 / 20.0) + 1.0e-6);
                } else {
                    assert_eq!(value, 0.0);
                }
            }
        }
    }
}
