//! 输出级（OutputStage）：DSP 之后、PCM 设备之前唯一的输出真值源。
//!
//! 背景：日常 mute 必须是**应用软件静音**——在送往声卡的输出链路上把节目清零，
//! 不依赖 MOTU/CueMix 或任何 ALSA 音量控制，因此任意声卡都成立。校准扫频时则需要在
//! 用户静音仍保持（cal_leave 要恢复原状态）的前提下临时放行输出，这个放行不能靠引擎
//! 再改一次静音状态，否则“用户意图”和“校准旁路”会互相覆盖。
//!
//! 设计：
//! - `program_mute` 是用户意图；请求在块边界生效（与块引擎的 MuteReceipt 语义一致）。
//! - `master_gain`（软件总音量，D-030）在这条链路上：**保护/DSP 之后、静音之前**，
//!   与每通道增益相乘；范围恒为 [−60, 0] dB，上限 0 dB（软件内只减不增，任何路径都不得 >0 dB），
//!   −60 dB 及以下视作静音（0 增益）。内部存 dB，块边界换算一次线性增益。
//! - `calibration_bypass` 是校准期间的临时放行；只在 program_mute 生效时才有意义。
//!   它同时放行总音量：扫频/测试音的激励必须满幅，否则测到的 IR 电平会被用户音量缩放，
//!   求解出的校准增益会整体偏移（D-008：宁可按契约满幅测量，也不拿被缩放的数据编结果）。
//! - 安全故障/输入欠载的 `hard_mute` 优先级最高，立即清零，不淡出（fail-closed）。
//! - program mute 立即清零（块边界生效，不淡出）；解除静音时约 5 ms 线性淡入，避免咔哒声。
//! - 0 dB 总音量 + 无淡入时**不碰样本**（bit-exact 直通）；总音量衰减只是乘一个标量。
//!
//! 实时约束：`apply` 只做定长乘加/fill，无分配、无锁、无 IO、无日志、不 panic。

use crate::engine::MuteReceipt;

/// 默认淡入时长（毫秒）；静音方向立即生效。
pub const DEFAULT_FADE_MS: u32 = 5;

/// 软件总音量下限（dB）。该值及以下视作静音（线性增益 0，不淡出；D-030）。
pub const MASTER_VOLUME_MIN_DB: f32 = -60.0;

/// 软件总音量上限（dB）：**恒为 0**，软件内只减不增（D-030）。
///
/// 任何路径（控制面/daemon/持久化恢复）都不能产生 >0 dB 的总增益：越界请求由控制面拒绝，
/// 这里再钳一次作为最后防线。
pub const MASTER_VOLUME_MAX_DB: f32 = 0.0;

/// 总音量 dB → 线性增益（每块换算一次，不在逐样本路径上做 powf）。
///
/// - 非有限值按 0 dB 处理（fail-safe：不改电平）；
/// - 钳制到 [−60, 0] dB，越界值不会产生 >1.0 的增益；
/// - −60 dB 及以下 = 静音（返回 0.0，而不是 0.001 的“很轻”）。
pub fn master_gain_from_db(db: f32) -> f32 {
    let db = clamp_master_db(db);
    if db <= MASTER_VOLUME_MIN_DB {
        return 0.0;
    }
    10f32.powf(db / 20.0)
}

/// 把任意请求值钳制到 [−60, 0] dB；非有限值按 0 dB（不改变电平）处理。
pub fn clamp_master_db(db: f32) -> f32 {
    if !db.is_finite() {
        return MASTER_VOLUME_MAX_DB;
    }
    db.clamp(MASTER_VOLUME_MIN_DB, MASTER_VOLUME_MAX_DB)
}

/// 软件总音量请求回执（块边界语义与静音一致）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MasterVolumeReceipt {
    /// 请求前的已生效值（dB）。
    pub previous_db: f32,
    /// 已生效（或即将在下一块生效）的值（dB）。
    pub db: f32,
    /// 生效块号（从 1 开始；未排队时是当前已生效块号）。
    pub applied_block: u64,
    /// 是否因为目标值已相同而没有排队。
    pub idempotent: bool,
}

/// 输出级状态快照（控制面读取；字段都是块边界后的值）。
#[derive(Debug, Clone, PartialEq)]
pub struct OutputStageStatus {
    /// 用户最近一次请求的静音状态（请求后、块边界前就可能为 true）。
    pub program_mute_requested: bool,
    /// 已生效的用户静音状态。
    pub program_mute_applied: bool,
    /// 校准旁路是否开启。
    pub calibration_bypass: bool,
    /// 当前生效的静音状态（program_mute && !bypass；不含安全故障）。
    pub muffled: bool,
    /// 最近一块是否因安全故障/输入欠载被硬清零。
    pub hard_muted: bool,
    /// 最近一次静音生效的块号（从 1 开始；未生效过为 0）。
    pub applied_block: u64,
    /// 已应用的块数。
    pub blocks: u64,
    /// 因 program mute（含淡出过程）而静音的块数。
    pub muted_blocks: u64,
    /// 因 hard_mute 而清零的块数。
    pub hard_muted_blocks: u64,
    /// 正常放行的块数。
    pub audible_blocks: u64,
    /// 淡入淡出帧数（每声道）。
    pub fade_frames: usize,
    /// 上一块结束时的增益（0..=1）。
    pub gain: f32,
    /// 最近一次请求的软件总音量（dB；请求后、块边界前就可能已变）。
    pub master_volume_requested_db: f32,
    /// 已生效的软件总音量（dB；恒在 [−60, 0]）。
    pub master_volume_db: f32,
    /// 已生效总音量对应的线性增益（0..=1；−60 dB = 0 = 静音）。
    pub master_volume_gain: f32,
    /// 最近一次总音量生效的块号（从 1 开始；未生效过为 0）。
    pub master_volume_applied_block: u64,
    /// 因总音量在 −60 dB（静音）而清零的块数。
    pub master_silent_blocks: u64,
}

impl Default for OutputStageStatus {
    fn default() -> Self {
        Self {
            program_mute_requested: false,
            program_mute_applied: false,
            calibration_bypass: false,
            muffled: false,
            hard_muted: false,
            applied_block: 0,
            blocks: 0,
            muted_blocks: 0,
            hard_muted_blocks: 0,
            audible_blocks: 0,
            fade_frames: 0,
            gain: 0.0,
            master_volume_requested_db: MASTER_VOLUME_MAX_DB,
            master_volume_db: MASTER_VOLUME_MAX_DB,
            master_volume_gain: 1.0,
            master_volume_applied_block: 0,
            master_silent_blocks: 0,
        }
    }
}

/// 输出级：软件静音/校准旁路/安全静音的唯一输出真值源。
#[derive(Debug, Clone, PartialEq)]
pub struct OutputStage {
    channels: usize,
    fade_frames: usize,
    program_mute_requested: bool,
    program_mute_applied: bool,
    calibration_bypass: bool,
    pending_mute: Option<bool>,
    gain: f32,
    master_volume_requested_db: f32,
    master_volume_db: f32,
    master_volume_gain: f32,
    master_volume_applied_block: u64,
    pending_master_volume: Option<f32>,
    master_silent_blocks: u64,
    applied_block: u64,
    blocks: u64,
    muted_blocks: u64,
    hard_muted_blocks: u64,
    audible_blocks: u64,
    hard_muted: bool,
}

impl OutputStage {
    /// 新建输出级。`fade_ms == 0` 表示解除静音也立即切换（测试/特殊用途）。
    pub fn new(sample_rate: u32, channels: usize, fade_ms: u32) -> Self {
        let fade_frames = if fade_ms == 0 {
            0
        } else {
            ((u64::from(sample_rate) * u64::from(fade_ms)) / 1000) as usize
        };
        Self {
            channels: channels.max(1),
            fade_frames,
            program_mute_requested: false,
            program_mute_applied: false,
            calibration_bypass: false,
            pending_mute: None,
            gain: 1.0,
            master_volume_requested_db: MASTER_VOLUME_MAX_DB,
            master_volume_db: MASTER_VOLUME_MAX_DB,
            master_volume_gain: 1.0,
            master_volume_applied_block: 0,
            pending_master_volume: None,
            master_silent_blocks: 0,
            applied_block: 0,
            blocks: 0,
            muted_blocks: 0,
            hard_muted_blocks: 0,
            audible_blocks: 0,
            hard_muted: false,
        }
    }

    /// 请求用户静音；下一块生效。回执的 applied_block 是即将开始的那一块。
    pub fn request_program_mute(&mut self, mute: bool) -> MuteReceipt {
        let effective = self.pending_mute.unwrap_or(self.program_mute_applied);
        self.program_mute_requested = mute;
        if effective == mute {
            return MuteReceipt {
                mute,
                applied_block: if self.pending_mute.is_some() {
                    self.blocks.saturating_add(1)
                } else {
                    self.applied_block
                },
                idempotent: true,
            };
        }
        self.pending_mute = Some(mute);
        MuteReceipt {
            mute,
            applied_block: self.blocks.saturating_add(1),
            idempotent: false,
        }
    }

    /// 请求软件总音量（dB）：下一块生效，钳制到 [−60, 0]。
    ///
    /// 语义（D-030）：0 dB = 不改变电平（bit-exact）；−60 dB 及以下 = 静音（0 增益）。
    /// 与静音开关相互独立：静音优先（清零），总音量只负责“现在多大声”。
    pub fn request_master_volume(&mut self, db: f32) -> MasterVolumeReceipt {
        let requested = clamp_master_db(db);
        let effective = self
            .pending_master_volume
            .unwrap_or(self.master_volume_db)
            .max(MASTER_VOLUME_MIN_DB);
        self.master_volume_requested_db = requested;
        if effective == requested {
            return MasterVolumeReceipt {
                previous_db: self.master_volume_db,
                db: requested,
                applied_block: if self.pending_master_volume.is_some() {
                    self.blocks.saturating_add(1)
                } else {
                    self.master_volume_applied_block
                },
                idempotent: true,
            };
        }
        self.pending_master_volume = Some(requested);
        MasterVolumeReceipt {
            previous_db: self.master_volume_db,
            db: requested,
            applied_block: self.blocks.saturating_add(1),
            idempotent: false,
        }
    }

    /// 已生效的软件总音量（dB）。
    pub fn master_volume_db(&self) -> f32 {
        self.master_volume_db
    }

    /// 已生效总音量的线性增益（0..=1）。
    pub fn master_volume_gain(&self) -> f32 {
        self.master_volume_gain
    }

    /// 最近一次总音量生效的块号。
    pub fn master_volume_applied_block(&self) -> u64 {
        self.master_volume_applied_block
    }

    /// 校准旁路：为 true 时 program mute 不再清零输出（供扫频播放）。
    ///
    /// 只应在校准控制路径、已确认安全状态后调用；本方法不检查安全故障，
    /// 安全故障在 `apply` 里始终优先。
    pub fn set_calibration_bypass(&mut self, on: bool) {
        if on && !self.calibration_bypass {
            // 扫频必须从满幅开始，不能把校准信号也淡入。
            self.gain = 1.0;
        }
        self.calibration_bypass = on;
    }

    /// 校准旁路是否开启。
    pub fn calibration_bypass(&self) -> bool {
        self.calibration_bypass
    }

    /// 用户最近一次请求的静音状态。
    pub fn program_mute_requested(&self) -> bool {
        self.program_mute_requested
    }

    /// 已生效的用户静音状态。
    pub fn program_mute_applied(&self) -> bool {
        self.program_mute_applied
    }

    /// 当前是否处在“节目被软件静音”的状态（不含安全硬静音；校准旁路时返回 false）。
    pub fn muffled(&self) -> bool {
        self.program_mute_applied && !self.calibration_bypass
    }

    /// 淡入淡出帧数。
    pub fn fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 应用一块输出（原地处理）。`hard_mute` 为安全故障/输入欠载，必须立即清零。
    ///
    /// 块长度不是 channels 的整数倍时按 fail-closed 整块清零并计数（不 panic）。
    pub fn apply(&mut self, block: &mut [f32], hard_mute: bool) {
        self.blocks = self.blocks.saturating_add(1);
        if let Some(mute) = self.pending_mute.take() {
            self.program_mute_applied = mute;
            self.applied_block = self.blocks;
        }
        if let Some(db) = self.pending_master_volume.take() {
            // 总音量也在块边界生效；线性增益每块只换算一次（不逐样本 powf）。
            self.master_volume_db = db;
            self.master_volume_gain = master_gain_from_db(db);
            self.master_volume_applied_block = self.blocks;
        }
        if let Some(hard) = self.apply_inner(block, hard_mute) {
            self.hard_muted = hard;
        }
    }

    /// 返回 Some(hard_muted) 表示正常应用；None 表示长度不合法、已清空。
    fn apply_inner(&mut self, block: &mut [f32], hard_mute: bool) -> Option<bool> {
        if self.channels == 0 || !block.len().is_multiple_of(self.channels) {
            block.fill(0.0);
            self.gain = 0.0;
            self.hard_muted = true;
            self.hard_muted_blocks = self.hard_muted_blocks.saturating_add(1);
            return None;
        }
        if hard_mute {
            block.fill(0.0);
            // 硬静音只清零本块，不重置 gain：输入欠载/安全故障恢复后应直接回到原有电平，
            // 而不是让第一块有效音频再淡入一次（会破坏逐位直通，也会吞掉恢复后的开头）。
            self.hard_muted = true;
            self.hard_muted_blocks = self.hard_muted_blocks.saturating_add(1);
            return Some(true);
        }
        self.hard_muted = false;
        let target = if self.program_mute_applied && !self.calibration_bypass {
            0.0
        } else {
            1.0
        };
        // 静音方向立即清零：mute 是用户/校准控制动作，不允许“半个块还有声”。
        if target == 0.0 {
            block.fill(0.0);
            self.gain = 0.0;
            self.muted_blocks = self.muted_blocks.saturating_add(1);
            return Some(false);
        }
        // 总音量（保护/DSP 之后、静音之前）：−60 dB 及以下 = 静音，直接清零。
        // 校准旁路期间放行（扫频必须满幅；见模块文档）。
        let master = if self.calibration_bypass {
            1.0
        } else {
            self.master_volume_gain
        };
        if master == 0.0 {
            block.fill(0.0);
            self.master_silent_blocks = self.master_silent_blocks.saturating_add(1);
            return Some(false);
        }
        // 0 dB 总音量 + 无淡入 ⇒ 不碰样本（bit-exact 直通）。
        if self.gain == 1.0 && master == 1.0 {
            self.audible_blocks = self.audible_blocks.saturating_add(1);
            return Some(false);
        }
        let step = if self.fade_frames == 0 {
            1.0
        } else {
            1.0 / self.fade_frames as f32
        };
        let mut gain = self.gain;
        for frame in block.chunks_exact_mut(self.channels) {
            if gain < target {
                gain = (gain + step).min(target);
            } else if gain > target {
                gain = (gain - step).max(target);
            }
            // 淡入增益与总音量相乘（两者都在线性域，顺序不影响结果）。
            let factor = gain * master;
            if factor != 1.0 {
                for sample in frame {
                    *sample *= factor;
                }
            }
        }
        self.gain = gain;
        self.audible_blocks = self.audible_blocks.saturating_add(1);
        Some(false)
    }

    /// 状态快照（控制路径）。
    pub fn status(&self) -> OutputStageStatus {
        OutputStageStatus {
            program_mute_requested: self.program_mute_requested,
            program_mute_applied: self.program_mute_applied,
            calibration_bypass: self.calibration_bypass,
            muffled: self.muffled(),
            hard_muted: self.hard_muted,
            applied_block: self.applied_block,
            blocks: self.blocks,
            muted_blocks: self.muted_blocks,
            hard_muted_blocks: self.hard_muted_blocks,
            audible_blocks: self.audible_blocks,
            fade_frames: self.fade_frames,
            gain: self.gain,
            master_volume_requested_db: self.master_volume_requested_db,
            master_volume_db: self.master_volume_db,
            master_volume_gain: self.master_volume_gain,
            master_volume_applied_block: self.master_volume_applied_block,
            master_silent_blocks: self.master_silent_blocks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_applies_at_next_block_immediately() {
        let mut stage = OutputStage::new(1000, 2, 5);
        let mut block = vec![1.0f32; 10];
        stage.apply(&mut block, false);
        assert_eq!(block, vec![1.0f32; 10]);
        assert!(!stage.muffled());

        let receipt = stage.request_program_mute(true);
        assert!(!receipt.idempotent);
        assert_eq!(receipt.applied_block, 2);
        // 请求后、块边界前仍是已生效的未静音值。
        assert!(!stage.muffled());

        let mut block = vec![1.0f32; 10];
        stage.apply(&mut block, false);
        assert!(stage.muffled());
        assert!(
            block.iter().all(|s| *s == 0.0),
            "mute must zero the applied block"
        );
        assert_eq!(stage.status().applied_block, 2);
    }

    #[test]
    fn unmute_fades_in_across_blocks() {
        let mut stage = OutputStage::new(1000, 1, 10);
        stage.request_program_mute(true);
        let mut block = vec![1.0f32; 4];
        stage.apply(&mut block, false);
        assert!(block.iter().all(|s| *s == 0.0));
        stage.request_program_mute(false);
        let mut block = vec![1.0f32; 4];
        stage.apply(&mut block, false);
        assert!(
            block[0] > 0.0 && block[0] < 1.0,
            "first sample must be attenuated"
        );
        assert!(block[3] > block[0], "gain increases over the block");
        let mut block2 = vec![1.0f32; 4];
        stage.apply(&mut block2, false);
        let mut block3 = vec![1.0f32; 4];
        stage.apply(&mut block3, false);
        let mut block4 = vec![1.0f32; 4];
        stage.apply(&mut block4, false);
        assert_eq!(block4, vec![1.0f32; 4]);
        assert!(!stage.muffled());
    }

    #[test]
    fn calibration_bypass_passes_program_mute() {
        let mut stage = OutputStage::new(48000, 2, 5);
        stage.request_program_mute(true);
        let mut muted = vec![0.5f32; 10];
        stage.apply(&mut muted, false);
        assert!(muted.iter().all(|s| *s == 0.0));
        stage.set_calibration_bypass(true);
        let mut block = vec![0.25f32; 256];
        stage.apply(&mut block, false);
        assert!(block.iter().all(|s| *s == 0.25));
        assert!(stage.program_mute_applied());
        assert!(!stage.muffled(), "bypass means audible output");
    }

    #[test]
    fn calibration_bypass_passes_master_volume() {
        // 扫频激励必须满幅：用户把总音量拉低不能把校准测量的电平一起拉低。
        let mut stage = OutputStage::new(48000, 1, 0);
        stage.request_master_volume(-30.0);
        let mut block = vec![1.0f32; 4];
        stage.apply(&mut block, false);
        assert!(block.iter().all(|s| *s < 0.1));
        stage.request_program_mute(true);
        stage.set_calibration_bypass(true);
        let mut sweep = vec![0.5f32; 4];
        stage.apply(&mut sweep, false);
        assert!(
            sweep.iter().all(|s| *s == 0.5),
            "calibration bypass must pass the full-scale sweep"
        );
        assert_eq!(stage.master_volume_db(), -30.0, "the user value is kept");
    }

    #[test]
    fn hard_mute_wins_and_preserves_gain() {
        let mut stage = OutputStage::new(48000, 1, 5);
        stage.set_calibration_bypass(true);
        let mut block = vec![1.0f32; 128];
        stage.apply(&mut block, true);
        assert!(block.iter().all(|s| *s == 0.0));
        assert!(stage.status().hard_muted);
        assert_eq!(stage.status().hard_muted_blocks, 1);
        // 解除 hard mute 后直接回到原电平（不额外淡入）。
        let mut block = vec![1.0f32; 128];
        stage.apply(&mut block, false);
        assert!(block.iter().all(|s| *s == 1.0));
    }

    #[test]
    fn odd_block_fails_closed() {
        let mut stage = OutputStage::new(48000, 2, 5);
        let mut block = vec![1.0f32; 7];
        stage.apply(&mut block, false);
        assert!(block.iter().all(|s| *s == 0.0));
        assert!(stage.status().hard_muted);
    }

    #[test]
    fn master_volume_clamps_to_the_zero_db_ceiling() {
        // D-030：任何路径都不得产生 >0 dB 的总增益，−60 dB 是下限。
        let mut stage = OutputStage::new(1000, 1, 0);
        let hot = stage.request_master_volume(12.0);
        assert_eq!(hot.db, MASTER_VOLUME_MAX_DB);
        // 钳到 0 dB = 当前值：同值请求幂等，并且完全不排队（不改任何东西）。
        assert!(hot.idempotent);
        assert_eq!(hot.applied_block, 0);
        let mut block = vec![1.0f32; 1];
        stage.apply(&mut block, false);
        assert_eq!(block[0], 1.0, "clamped to 0 dB must not boost");
        assert_eq!(stage.master_volume_gain(), 1.0);

        let quiet = stage.request_master_volume(-61.5);
        assert_eq!(quiet.db, MASTER_VOLUME_MIN_DB);
        stage.apply(&mut block, false);
        assert_eq!(stage.master_volume_gain(), 0.0, "<= -60 dB is silence");
        assert_eq!(block[0], 0.0);
    }

    #[test]
    fn master_volume_gain_math() {
        assert_eq!(master_gain_from_db(0.0), 1.0);
        assert_eq!(master_gain_from_db(-60.0), 0.0);
        assert_eq!(master_gain_from_db(-120.0), 0.0);
        assert_eq!(
            master_gain_from_db(6.0),
            1.0,
            "positive gain is clamped away"
        );
        assert_eq!(
            master_gain_from_db(f32::NAN),
            1.0,
            "non-finite must not change the level"
        );
        let half = master_gain_from_db(-6.0);
        assert!((half - 0.501_187_2).abs() < 1e-5, "-6 dB = {:?}", half);
        assert!(master_gain_from_db(-59.9) > 0.0);
        for db in [-60.0f32, -30.0, -6.0, 0.0] {
            assert!(master_gain_from_db(db) <= 1.0, "{db} dB gained above unity");
        }
    }

    #[test]
    fn master_volume_applies_at_the_next_block_boundary() {
        let mut stage = OutputStage::new(1000, 1, 0);
        let mut block = vec![1.0f32; 4];
        stage.apply(&mut block, false);
        assert_eq!(block, vec![1.0f32; 4]);

        let receipt = stage.request_master_volume(-6.0);
        assert!(!receipt.idempotent);
        assert_eq!(receipt.previous_db, 0.0);
        assert_eq!(receipt.db, -6.0);
        assert_eq!(receipt.applied_block, 2);
        // 块边界前：状态还是旧值（0 dB），样本也还没被改。
        assert_eq!(stage.status().master_volume_db, 0.0);
        assert_eq!(
            stage.status().master_volume_applied_block,
            0,
            "the first value is only applied at the next block boundary"
        );
        // 下一块入口生效：这一块的输出乘以 -6 dB 的线性增益，并记录生效块号。
        let mut after = vec![1.0f32; 4];
        stage.apply(&mut after, false);
        assert_eq!(stage.status().master_volume_applied_block, 2);
        assert_eq!(stage.status().master_volume_db, -6.0);
        assert!((stage.master_volume_gain() - 0.501_187_2).abs() < 1e-5);
        for sample in &after {
            assert!(
                (sample - 0.501_187_2).abs() < 1e-5,
                "the applied block must be scaled: {sample}"
            );
        }
    }

    #[test]
    fn master_volume_zero_db_is_bit_exact() {
        let mut stage = OutputStage::new(48000, 2, 5);
        let samples: Vec<f32> = (0..64).map(|i| (i as f32) / 64.0 - 0.5).collect();
        let expected = samples.clone();
        let mut first = samples.clone();
        stage.apply(&mut first, false);
        assert_eq!(first, expected, "default 0 dB must not touch samples");
        // 衰减后再回到 0 dB：仍是逐位一致（不引入累积误差）。
        let mut muted = vec![1.0f32; 64];
        stage.request_master_volume(-20.0);
        stage.apply(&mut muted, false);
        assert!(muted.iter().all(|s| *s < 1.0));
        stage.request_master_volume(0.0);
        let mut back = samples.clone();
        stage.apply(&mut back, false);
        assert_eq!(back, expected, "0 dB after attenuation must be bit-exact");
        assert_eq!(stage.master_volume_gain(), 1.0);
    }

    #[test]
    fn master_volume_and_program_mute_combine() {
        let mut stage = OutputStage::new(1000, 1, 0);
        // 静音 + −20 dB：静音优先，清零。
        stage.request_master_volume(-20.0);
        stage.request_program_mute(true);
        let mut block = vec![0.5f32; 4];
        stage.apply(&mut block, false);
        assert!(block.iter().all(|s| *s == 0.0));
        assert!(stage.muffled());
        // 解除静音（fade 0 立即）后只剩总音量衰减。
        stage.request_program_mute(false);
        let mut block = vec![1.0f32; 1];
        stage.apply(&mut block, false);
        assert!((block[0] - master_gain_from_db(-20.0)).abs() < 1e-6);
        // −60 dB 下碰巧解除静音：仍为零（总音量视作静音）。
        stage.request_master_volume(-60.0);
        stage.request_program_mute(true);
        stage.apply(&mut block, false);
        stage.request_program_mute(false);
        let mut block = vec![1.0f32; 1];
        stage.apply(&mut block, false);
        assert_eq!(block[0], 0.0);
        assert_eq!(stage.status().master_silent_blocks, 1);
    }

    #[test]
    fn master_volume_idempotent_request_reports_current_block() {
        let mut stage = OutputStage::new(1000, 1, 0);
        let first = stage.request_master_volume(-3.0);
        assert!(!first.idempotent);
        let again = stage.request_master_volume(-3.0);
        assert!(again.idempotent);
        assert_eq!(again.applied_block, first.applied_block);
        let mut block = vec![1.0f32; 1];
        stage.apply(&mut block, false);
        let third = stage.request_master_volume(-3.0);
        assert!(third.idempotent);
        assert_eq!(third.applied_block, 1);
    }

    #[test]
    fn idempotent_request_reports_current_state() {
        let mut stage = OutputStage::new(1000, 1, 0);
        let first = stage.request_program_mute(true);
        assert!(!first.idempotent);
        let again = stage.request_program_mute(true);
        assert!(again.idempotent);
        assert_eq!(again.applied_block, first.applied_block);
        stage.request_program_mute(false);
        let mut block = vec![1.0f32; 1];
        stage.apply(&mut block, false);
        assert!(!stage.muffled());
    }
}
