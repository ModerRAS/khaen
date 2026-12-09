//! 渲染管线：校准产物 → 逐声道增益 → 唤醒段 → 峰值限幅 → 报告。
//!
//! 顺序是有理由的，不能换：
//!
//! 1. **先算增益、后限幅**。增益来自校准产物的声压级（绝对量），限幅来自数字峰值（相对量），
//!    两者不是一回事；先算增益才知道"为了达到目标 SPL 需要多响"，再拿峰值上限去卡。
//! 2. **限幅只能是全局统一缩放**。七只喇叭是一个 MIMO 联合方案，声道之间的相对幅度就是
//!    "设计"本身；按声道各自限幅会把设计改掉（抵消量随之变化），测量结果不可比对。
//! 3. **唤醒段不进校准统计**。它是给低音炮自动唤醒电路看的，不是测量信号；
//!    算声道电平/预测 SPL 只取唤醒段之后的正式信号段。
//! 4. **预测 SPL 从写出的样点重新量**，不是把目标值抄一遍。这样"增益算错"会当场暴露成
//!    偏差列，而不是留下一份看起来成功的文件。

use std::fmt::Write as _;
use std::path::Path;

use crate::band::{self, Spectrum};
use crate::fft::{next_pow2, Fft};
use crate::fir;
use crate::plan::{Plan, Role};
use crate::wav;

/// 单个声道的渲染结论（报告里的一行）。
#[derive(Debug, Clone)]
pub struct ChannelRow {
    pub speaker: usize,
    pub channel: usize,
    pub role: Role,
    /// 为了达到目标 SPL 施加的增益（dB）。
    pub gain_db: f64,
    /// 渲染出的（未加增益的）信号在目标频段的电平。
    pub signal_dbfs: f64,
    /// 由校准产物得到的等效灵敏度（dB SPL / dBFS）。
    pub sensitivity_db: f64,
    /// 从最终样点重新量出来的预计 SPL。
    pub pred_spl_db: f64,
    /// 偏差（预计 - 目标）。
    pub delta_db: f64,
    /// 最终该声道数字峰值（dBFS）。
    pub peak_dbfs: f64,
    /// 该声道是否带唤醒段。
    pub wake: bool,
}

/// 唤醒段的实际参数（报告用）。
#[derive(Debug, Clone)]
pub struct WakeInfo {
    pub channels: Vec<usize>,
    pub seconds: f64,
    pub frames: usize,
    pub band_hz: (f64, f64),
    /// 噪声峰值电平（dBFS）：受峰值上限约束的那个量。
    pub level_dbfs: f64,
    /// 唤醒频带内的实际电平（dBFS）：真正决定"低音炮能不能醒"的是这个。
    pub band_dbfs: f64,
    pub gap_seconds: f64,
}

/// 唤醒段状态：区分"没要求""要求了但没有 sub 可打""真的加了"。
///
/// 这三种必须分开打印：把"没加唤醒段"静悄悄说成成功，正是 2026-12-09 那类事故的形态。
#[derive(Debug, Clone)]
pub enum WakeStatus {
    /// spec 里明确关掉了。
    Disabled,
    /// 打开了，但方案里没有 role=sub 的声道；没有可唤醒的对象。
    NoTarget,
    Enabled(WakeInfo),
}

/// 未达目标的声道记录。
#[derive(Debug, Clone)]
pub struct Shortfall {
    pub channel: usize,
    pub deficit_db: f64,
}

/// 渲染报告。
#[derive(Debug, Clone)]
pub struct Report {
    pub sample_rate: u32,
    pub output_channels: usize,
    pub target_spl_db: f64,
    pub target_band_hz: (f64, f64),
    pub tolerance_db: f64,
    pub ceiling_dbfs: f64,
    pub rows: Vec<ChannelRow>,
    pub peak_before_dbfs: f64,
    pub peak_after_dbfs: f64,
    /// 全局限幅衰减量（dB，≥0）。0 表示没触发。
    pub limiter_db: f64,
    pub frames: usize,
    pub main_frames: usize,
    pub main_start_frame: usize,
    pub wake: WakeStatus,
    pub sweep_frames: usize,
    pub filter_text: String,
    pub shortfalls: Vec<Shortfall>,
    pub bytes: Option<u64>,
}

impl Report {
    pub fn limiter_triggered(&self) -> bool {
        self.limiter_db > 0.0
    }

    /// 是否全部声道都达标。
    pub fn ok(&self) -> bool {
        self.shortfalls.is_empty()
    }

    pub fn duration_s(&self) -> f64 {
        self.frames as f64 / self.sample_rate as f64
    }

    /// 人读报告。所有数字都来自本次实际算/实际量的结果。
    pub fn to_text(&self, plan: &Plan) -> String {
        let mut s = String::new();
        let centers = plan.target_band_centers();
        let _ = writeln!(
            s,
            "khaen-render · {} 声道 / {} Hz / S24_3LE",
            self.output_channels, self.sample_rate
        );
        let _ = writeln!(s, "{}", "=".repeat(78));
        let _ = writeln!(s, "工况");
        let _ = writeln!(
            s,
            "  目标 SPL   : {:.2} dB（{}）",
            self.target_spl_db,
            crate::plan::band_range_text(self.target_band_hz.0, self.target_band_hz.1, &centers)
        );
        let _ = writeln!(s, "  容差       : ±{:.2} dB", self.tolerance_db);
        let _ = writeln!(s, "  峰值上限   : {:.2} dBFS", self.ceiling_dbfs);
        let _ = writeln!(
            s,
            "  扫频       : {} 帧（{:.3} s）",
            self.sweep_frames,
            self.sweep_frames as f64 / self.sample_rate as f64
        );
        let _ = writeln!(s, "  滤波       : {}", self.filter_text);
        match &self.wake {
            WakeStatus::Disabled => {
                let _ = writeln!(s, "  唤醒段     : 关闭（spec 里 enabled=false）");
            }
            WakeStatus::NoTarget => {
                let _ = writeln!(
                    s,
                    "  唤醒段     : 未加入 —— 方案里没有 role=\"sub\" 的声道，也没有显式 wake.channels"
                );
            }
            WakeStatus::Enabled(w) => {
                let _ = writeln!(
                    s,
                    "  唤醒段     : 声道 {:?}，{:.2} s（{} 帧），{}-{} Hz 噪声，峰值 {:.2} dBFS / \
                     频带实测 {} dBFS，之后静音 {:.2} s",
                    w.channels,
                    w.seconds,
                    w.frames,
                    w.band_hz.0,
                    w.band_hz.1,
                    w.level_dbfs,
                    f2(w.band_dbfs),
                    w.gap_seconds
                );
            }
        }
        let _ = writeln!(s);
        let _ = writeln!(
            s,
            "声道 喇叭 角色   增益dB  信号dBFS  灵敏度dB   预计SPL   目标    偏差  峰值dBFS 唤醒"
        );
        for r in &self.rows {
            let _ = writeln!(
                s,
                "{:>4} {:>4} {:>4} {:>8} {:>9} {:>9} {:>9} {:>6} {:>7} {:>8} {:>4}",
                r.channel,
                r.speaker,
                r.role.as_str(),
                f2(r.gain_db),
                f2(r.signal_dbfs),
                f2(r.sensitivity_db),
                f2(r.pred_spl_db),
                format!("{:.1}", self.target_spl_db),
                f2(r.delta_db),
                f2(r.peak_dbfs),
                if r.wake { "是" } else { "-" },
            );
        }
        let _ = writeln!(s);
        let _ = writeln!(s, "汇总");
        let _ = writeln!(
            s,
            "  文件时长   : {:.3} s（{} 帧，正式信号从第 {:.3} s 开始）",
            self.duration_s(),
            self.frames,
            self.main_start_frame as f64 / self.sample_rate as f64
        );
        let _ = writeln!(
            s,
            "  峰值       : 限幅前 {} dBFS → 限幅后 {} dBFS{}",
            f2(self.peak_before_dbfs),
            f2(self.peak_after_dbfs),
            if self.limiter_triggered() {
                format!("（全局衰减 {:.2} dB，已触发）", self.limiter_db)
            } else {
                "（未触发）".to_string()
            }
        );
        if let Some(bytes) = self.bytes {
            let _ = writeln!(
                s,
                "  写文件     : {:.1} MiB（{} 字节）",
                bytes as f64 / (1024.0 * 1024.0),
                bytes
            );
        }
        let _ = writeln!(s, "结论");
        if self.ok() {
            let _ = writeln!(
                s,
                "  ✓ {}/{} 声道全部达到目标 SPL（偏差在 ±{:.2} dB 内），峰值未越过上限。",
                self.rows.len(),
                self.rows.len(),
                self.tolerance_db
            );
        } else {
            let _ = writeln!(
                s,
                "  ✗ {}/{} 声道未达目标 SPL —— 这份文件**不可用于测量**。",
                self.shortfalls.len(),
                self.rows.len()
            );
            for f in &self.shortfalls {
                let _ = writeln!(s, "      声道 {} 差 {:.2} dB", f.channel, f.deficit_db);
            }
            if self.limiter_triggered() {
                let _ = writeln!(
                    s,
                    "      原因：峰值上限 {:.2} dBFS 绑住了电平，全局被迫衰减 {:.2} dB。",
                    self.ceiling_dbfs, self.limiter_db
                );
                let _ = writeln!(
                    s,
                    "      取舍（三条路选一条，别硬来）：抬高 peak_ceiling_dbfs、降低 target_spl_db、\
                     或用更小的数字电平重做校准产物。"
                );
            } else {
                let _ = writeln!(
                    s,
                    "      原因：增益与预测不一致（先看上面的偏差列），这是渲染侧的缺陷，不要直接去测。"
                );
            }
        }
        s
    }
}

/// 渲染结果：报告 + 22 路样点（空 Vec 表示该声道整段静音）。
#[derive(Debug)]
pub struct Rendered {
    pub report: Report,
    pub channels: Vec<Vec<f64>>,
    pub frames: usize,
    pub sample_rate: u32,
}

impl Rendered {
    /// 写 S24_3LE WAV，返回字节数并记录到报告里。
    pub fn write(&mut self, path: &Path) -> Result<u64, String> {
        let bytes = wav::write_s24_3le(
            path,
            self.sample_rate,
            self.channels.len(),
            self.frames,
            &self.channels,
        )?;
        self.report.bytes = Some(bytes);
        Ok(bytes)
    }

    /// 全部声道里的峰值绝对值（0..1 满幅）。
    pub fn peak(&self) -> f64 {
        self.channels
            .iter()
            .flat_map(|c| c.iter())
            .fold(0.0f64, |m, x| m.max(x.abs()))
    }
}

/// 渲染。
pub fn render(plan: &Plan) -> Result<Rendered, String> {
    plan.validate()?;
    let fs = plan.sample_rate as f64;
    let (lo, hi) = plan.target_band_hz;

    // 0) 扫频：只有显式要求时才归一化峰值。注意这一步**不影响**电平正确性——
    //    增益是拿"渲染后信号的实际频段电平"算的，扫频文件自身的绝对幅度只影响增益大小。
    let mut sweep = plan.sweep.clone();
    if plan.sweep_normalize_peak {
        let peak = sweep.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        for x in sweep.iter_mut() {
            *x /= peak;
        }
    }
    let sweep_frames = sweep.len();

    // 1) 每声道：干信号 → 目标频段电平 → 灵敏度 → 增益
    struct Work {
        speaker: usize,
        channel: usize,
        role: Role,
        gain_db: f64,
        signal_dbfs: f64,
        sensitivity_db: f64,
        main: Vec<f64>,
    }
    let mut work: Vec<Work> = Vec::with_capacity(plan.speakers.len());
    let filter_text = match &plan.filters {
        None => "不滤波（flat：扫频直通）".to_string(),
        Some(f) => format!("FIR {} 路（最长 {} taps）", f.len(), f.max_taps()),
    };
    for sp in &plan.speakers {
        let dry = match &plan.filters {
            None => sweep.clone(),
            Some(f) => {
                let taps = f.taps_for(sp.speaker).ok_or_else(|| {
                    format!(
                        "speaker={} 没有 taps（filters 与 speakers 不一致）",
                        sp.speaker
                    )
                })?;
                fir::convolve(&sweep, taps)
            }
        };
        let spectrum = Spectrum::of(&dry, fs);
        let sel = plan.band_indices(sp);
        if sel.is_empty() {
            return Err(format!(
                "声道 {}（speaker={}）在目标频段 [{lo}, {hi}] Hz 内没有校准点",
                sp.channel, sp.speaker
            ));
        }
        // 每个频段：信号均方 ms_i 与灵敏度 sens_i = spl_cal - reference_dbfs
        let mut weighted = 0.0; // Σ ms_i * 10^(sens_i/10)，量纲是"满幅正弦的等效功率"
        let mut ms_total = 0.0;
        for &i in &sel {
            let b = &sp.bands[i];
            let (blo, bhi) = band::band_edges(b.hz);
            let ms = spectrum.band_ms(blo, bhi);
            let sens = b.sensitivity_db();
            weighted += ms * 10f64.powf(sens / 10.0);
            ms_total += ms;
        }
        if !(weighted > 0.0 && ms_total > 0.0) {
            return Err(format!(
                "声道 {}（speaker={}）在目标频段里没有能量（-inf dBFS）：\
                 扫频或滤波器在该频段是空的，算不出增益",
                sp.channel, sp.speaker
            ));
        }
        // 单位增益下的预计 SPL；令它等于目标即为所需增益
        let spl_at_unity = band::ms_to_dbfs(weighted);
        let gain_db = plan.target_spl_db - spl_at_unity;
        if gain_db > plan.max_gain_db {
            return Err(format!(
                "声道 {}（speaker={}）需要 {:+.2} dB 增益，超过 max_gain_db={:.1} dB：\
                 校准产物与信号明显不匹配，先查校准链路，别靠加增益硬顶",
                sp.channel, sp.speaker, gain_db, plan.max_gain_db
            ));
        }
        let g = 10f64.powf(gain_db / 20.0);
        let main: Vec<f64> = dry.iter().map(|x| x * g).collect();
        work.push(Work {
            speaker: sp.speaker,
            channel: sp.channel,
            role: sp.role,
            gain_db,
            signal_dbfs: band::ms_to_dbfs(ms_total),
            sensitivity_db: 10.0 * (weighted / ms_total).log10(),
            main,
        });
    }

    // 2) 时间轴：唤醒段 + 静音间隔 + 正式信号。
    //    注意"打开了唤醒但没有任何可唤醒的声道"时**不能**留出唤醒段的时间：
    //    否则文件前面白白多出 N 秒静音，测量端会以为唤醒段是空信号。
    let wake_targets = plan.wake_channels();
    let wake_active = plan.wake.enabled && !wake_targets.is_empty();
    let (wake_frames, gap_frames) = if wake_active {
        (
            (plan.wake.seconds * fs).round() as usize,
            (plan.wake.gap_seconds * fs).round() as usize,
        )
    } else {
        (0usize, 0usize)
    };
    let main_frames = work.iter().map(|w| w.main.len()).max().unwrap_or(0);
    let main_start = wake_frames + gap_frames;
    let frames = main_start + main_frames;
    if frames == 0 {
        return Err("渲染结果为空（扫频与唤醒段都没有样本）".to_string());
    }

    // 3) 铺到输出声道
    let mut channels: Vec<Vec<f64>> = vec![Vec::new(); plan.output_channels];
    for w in &work {
        let buf = &mut channels[w.channel];
        buf.resize(frames, 0.0);
        buf[main_start..main_start + w.main.len()].copy_from_slice(&w.main);
    }

    // 4) 唤醒段：**不走 FIR**。设计的 FIR 是针对测量频段优化出来的（常带高通/抵消），
    //    唤醒噪声走一遍可能被滤掉，正好违背它存在的目的；这里直通并独立控电平。
    if wake_active {
        let level = plan.wake_level_dbfs();
        for &ch in &wake_targets {
            let seed = plan
                .wake
                .seed
                .wrapping_add((ch as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let noise = wake_noise(
                plan.sample_rate,
                plan.wake.seconds,
                plan.wake.band_hz,
                level,
                seed,
            );
            let buf = &mut channels[ch];
            buf.resize(frames, 0.0);
            let n = wake_frames.min(noise.len());
            buf[..n].copy_from_slice(&noise[..n]);
        }
    }

    // 5) 峰值上限：全局统一缩放（保持声道间相对幅度 = 保持设计）
    let ceiling_lin = 10f64.powf(plan.peak_ceiling_dbfs / 20.0);
    let peak_before = channels
        .iter()
        .flat_map(|c| c.iter())
        .fold(0.0f64, |m, x| m.max(x.abs()));
    let limiter_db = if peak_before > ceiling_lin {
        20.0 * (peak_before / ceiling_lin).log10()
    } else {
        0.0
    };
    if limiter_db > 0.0 {
        let scale = ceiling_lin / peak_before;
        for buf in channels.iter_mut() {
            for x in buf.iter_mut() {
                *x *= scale;
            }
        }
    }
    let peak_after = channels
        .iter()
        .flat_map(|c| c.iter())
        .fold(0.0f64, |m, x| m.max(x.abs()));

    // 6) 唤醒段的实际频带电平（限幅之后量，才是文件里真实存在的电平）。
    //    必须报这个数：噪声的峰值与频带能量差 15~20 dB，只报峰值会让人以为唤醒段
    //    跟扫频一样响——那正是"低音炮没醒"最容易复发的地方。
    let wake = if !plan.wake.enabled {
        WakeStatus::Disabled
    } else if wake_targets.is_empty() {
        WakeStatus::NoTarget
    } else {
        let prelude = &channels[wake_targets[0]][..wake_frames];
        let band_dbfs =
            Spectrum::of(prelude, fs).band_dbfs(plan.wake.band_hz.0, plan.wake.band_hz.1);
        WakeStatus::Enabled(WakeInfo {
            channels: wake_targets.clone(),
            seconds: plan.wake.seconds,
            frames: wake_frames,
            band_hz: plan.wake.band_hz,
            level_dbfs: plan.wake_level_dbfs(),
            band_dbfs,
            gap_seconds: plan.wake.gap_seconds,
        })
    };

    // 7) 从最终样点重新量 SPL：预测值是"量"出来的，不是把目标抄一遍
    let mut rows = Vec::with_capacity(work.len());
    let mut shortfalls = Vec::new();
    for w in &work {
        let buf = &channels[w.channel];
        if buf.len() < main_start + main_frames {
            return Err(format!("声道 {} 的缓冲长度异常", w.channel));
        }
        let final_main = &buf[main_start..main_start + main_frames];
        let spectrum = Spectrum::of(final_main, fs);
        let sel = plan.band_indices(
            plan.speakers
                .iter()
                .find(|sp| sp.channel == w.channel)
                .ok_or_else(|| format!("声道 {} 找不到对应喇叭", w.channel))?,
        );
        let sp = plan
            .speakers
            .iter()
            .find(|sp| sp.channel == w.channel)
            .ok_or_else(|| format!("声道 {} 找不到对应喇叭", w.channel))?;
        let mut weighted = 0.0;
        for &i in &sel {
            let b = &sp.bands[i];
            let (blo, bhi) = band::band_edges(b.hz);
            weighted += spectrum.band_ms(blo, bhi) * 10f64.powf(b.sensitivity_db() / 10.0);
        }
        let pred_spl = band::ms_to_dbfs(weighted);
        let ch_peak = buf.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let delta = pred_spl - plan.target_spl_db;
        if delta < -plan.spl_tolerance_db {
            shortfalls.push(Shortfall {
                channel: w.channel,
                deficit_db: -delta,
            });
        }
        rows.push(ChannelRow {
            speaker: w.speaker,
            channel: w.channel,
            role: w.role,
            gain_db: w.gain_db,
            signal_dbfs: w.signal_dbfs,
            sensitivity_db: w.sensitivity_db,
            pred_spl_db: pred_spl,
            delta_db: delta,
            peak_dbfs: 20.0 * ch_peak.log10(),
            wake: matches!(&wake, WakeStatus::Enabled(info) if info.channels.contains(&w.channel)),
        });
    }
    rows.sort_by_key(|r| r.channel);

    let report = Report {
        sample_rate: plan.sample_rate,
        output_channels: plan.output_channels,
        target_spl_db: plan.target_spl_db,
        target_band_hz: plan.target_band_hz,
        tolerance_db: plan.spl_tolerance_db,
        ceiling_dbfs: plan.peak_ceiling_dbfs,
        rows,
        peak_before_dbfs: 20.0 * peak_before.log10(),
        peak_after_dbfs: 20.0 * peak_after.log10(),
        limiter_db,
        frames,
        main_frames,
        main_start_frame: main_start,
        wake,
        sweep_frames,
        filter_text,
        shortfalls,
        bytes: None,
    };
    Ok(Rendered {
        report,
        channels,
        frames,
        sample_rate: plan.sample_rate,
    })
}

/// 生成带限噪声（唤醒段）。
///
/// 为什么是噪声而不是扫频：自动唤醒电路看的是"低频有没有持续能量"，扫频在低端只占一小段
/// 时间，噪声则整段时间都在激励；而且噪声不会像单频那样容易激起驻波、也不容易被误当成测量信号。
///
/// 做法：白噪声 FFT → 频域带限（1/12 倍频程余弦裙边，避免矩形边界在时域砸出脉冲）→ IFFT →
/// 归一化到指定峰值 → 20 ms 淡入淡出（起停不能有"啪"声）。
fn wake_noise(
    sample_rate: u32,
    seconds: f64,
    band_hz: (f64, f64),
    level_dbfs: f64,
    seed: u64,
) -> Vec<f64> {
    let fs = sample_rate as f64;
    let n = ((seconds * fs).round() as usize).max(1);
    let nfft = next_pow2(n.max(2));
    let mut re = vec![0.0; nfft];
    let mut im = vec![0.0; nfft];
    let mut s = seed | 1;
    for x in re.iter_mut() {
        // xorshift64*：确定性、零依赖，同一种子出同一段噪声（文件可复现）。
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *x = ((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
    }
    let fft = Fft::new(nfft);
    fft.forward(&mut re, &mut im);
    let bin_hz = fs / nfft as f64;
    let (lo, hi) = band_hz;
    let skirt = 2f64.powf(1.0 / 12.0);
    let (lo_k, hi_k) = (lo / skirt, hi * skirt);
    let gain_at = |f: f64| -> f64 {
        if f < lo_k || f > hi_k {
            0.0
        } else if f < lo {
            0.5 - 0.5 * (std::f64::consts::PI * (f - lo_k) / (lo - lo_k)).cos()
        } else if f > hi {
            0.5 - 0.5 * (std::f64::consts::PI * (hi_k - f) / (hi_k - hi)).cos()
        } else {
            1.0
        }
    };
    for k in 0..=nfft / 2 {
        let g = gain_at(k as f64 * bin_hz);
        re[k] *= g;
        im[k] *= g;
        // 共轭对称的一侧也要同样处理，否则 IFFT 出来是复数信号
        if k > 0 && k < nfft / 2 {
            re[nfft - k] *= g;
            im[nfft - k] *= g;
        }
    }
    fft.inverse(&mut re, &mut im);
    let mut out: Vec<f64> = re[..n].to_vec();
    let peak = out.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if peak > 0.0 {
        let target = 10f64.powf(level_dbfs / 20.0);
        for x in out.iter_mut() {
            *x = *x / peak * target;
        }
    }
    // 20 ms 淡入淡出：直接起停会在扬声器上打出一个脉冲（听起来是"啪"）。
    let fade = ((0.02 * fs).round() as usize).min(n / 2);
    for i in 0..fade {
        let w = (i as f64 + 1.0) / (fade as f64 + 1.0);
        out[i] *= w;
        out[n - 1 - i] *= w;
    }
    out
}

/// 固定宽度两位小数；-inf 显示成 "-inf"（不能让 log(0) 变成 "-inf" 之外的东西，更不能编数）。
fn f2(v: f64) -> String {
    if v.is_finite() {
        // 避免出现 "-0.00"：负零与四舍五入到 0 的偏差看起来像 bug
        if v.abs() < 0.005 {
            "0.00".to_string()
        } else {
            format!("{v:.2}")
        }
    } else if v.is_nan() {
        "NaN".to_string()
    } else if v > 0.0 {
        "inf".to_string()
    } else {
        "-inf".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Band, Filters, Speaker, Wake};

    const FS: u32 = 48_000;

    fn sine(f: f64, amp: f64, seconds: f64) -> Vec<f64> {
        let n = (seconds * FS as f64).round() as usize;
        (0..n)
            .map(|i| amp * (2.0 * std::f64::consts::PI * f * i as f64 / FS as f64).sin())
            .collect()
    }

    /// 至少两频段（50 / 63 / 80 Hz）的校准表：灵敏度 90 dB SPL / dBFS 起步，逐段微调。
    fn cal(spl: [f64; 3], reference: f64) -> Vec<Band> {
        [50.0, 63.0, 80.0]
            .iter()
            .zip(spl)
            .map(|(&hz, spl_db)| Band {
                hz,
                spl_db,
                reference_dbfs: reference,
            })
            .collect()
    }

    fn plan(speakers: Vec<Speaker>, sweep: Vec<f64>, ceiling: f64) -> Plan {
        Plan {
            sample_rate: FS,
            output_channels: 22,
            target_spl_db: 80.0,
            target_band_hz: (50.0, 200.0),
            spl_tolerance_db: 0.5,
            peak_ceiling_dbfs: ceiling,
            max_gain_db: 30.0,
            sweep,
            sweep_normalize_peak: false,
            filters: None,
            speakers,
            wake: Wake {
                enabled: false,
                seconds: 8.0,
                band_hz: (25.0, 90.0),
                level_dbfs: None,
                gap_seconds: 0.5,
                channels: None,
                seed: 7,
            },
        }
    }

    fn speaker(
        speaker: usize,
        channel: usize,
        role: Role,
        spl: [f64; 3],
        reference: f64,
    ) -> Speaker {
        Speaker {
            speaker,
            channel,
            role,
            bands: cal(spl, reference),
        }
    }

    #[test]
    fn gain_puts_every_channel_on_target() {
        let mut p = plan(
            vec![
                speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0),
                speaker(1, 1, Role::Lf, [70.0, 71.0, 72.0], -30.0),
            ],
            sine(63.0, 0.9, 0.5),
            -6.0,
        );
        p.wake.enabled = false;
        let r = render(&p).unwrap();
        assert!(r.report.ok(), "应全部达标：{:?}", r.report.shortfalls);
        for row in &r.report.rows {
            assert!(
                (row.pred_spl_db - 80.0).abs() < 0.05,
                "声道 {} 预计 SPL 应≈80，实际 {}",
                row.channel,
                row.pred_spl_db
            );
            assert!(row.delta_db.abs() < 0.05);
        }
        // 校准 SPL 低的喇叭（同样数字电平下更小声）必须拿到更多增益；
        // 这正是"按数字峰值归一化"做不到的事——那样两只喇叭会得到同样的增益。
        assert!(
            r.report.rows[0].gain_db > r.report.rows[1].gain_db,
            "校准 60 dB 的声道应比 70 dB 的多加约 10 dB 增益，实际 {:?}",
            r.report
                .rows
                .iter()
                .map(|x| (x.channel, x.gain_db))
                .collect::<Vec<_>>()
        );
        assert!(
            (r.report.rows[0].gain_db - r.report.rows[1].gain_db - 10.0).abs() < 0.05,
            "两者增益差应正好等于校准灵敏度差 10 dB"
        );
        // 每声道峰值不超过上限，且样点没有超过满幅
        assert!(r.report.peak_after_dbfs <= -6.0 + 1e-9);
        assert!(r.peak() <= 1.0);
    }

    #[test]
    fn limiter_scales_all_channels_equally_and_reports_it() {
        // 目标 SPL 很高 + 上限很低 → 必然触发限幅
        let mut p = plan(
            vec![
                speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0),
                speaker(1, 7, Role::Sub, [70.0, 71.0, 72.0], -30.0),
            ],
            sine(63.0, 0.9, 0.5),
            -24.0,
        );
        p.target_spl_db = 95.0;
        p.spl_tolerance_db = 0.1;
        let r = render(&p).unwrap();
        assert!(r.report.limiter_triggered(), "应当触发峰值限幅");
        assert!(r.report.limiter_db > 0.0);
        // 限幅后峰值正好等于上限，且没有任何样点超过它（没有削顶绕圈）
        assert!(
            (r.report.peak_after_dbfs - -24.0).abs() < 1e-6,
            "限幅后峰值应等于上限，实际 {}",
            r.report.peak_after_dbfs
        );
        let ceiling = 10f64.powf(-24.0 / 20.0);
        for buf in &r.channels {
            for x in buf {
                assert!(x.abs() <= ceiling + 1e-12, "样点越过上限：{x}");
            }
        }
        // 全局缩放：两个声道的峰值差（=设计里的相对幅度）必须保持
        let peaks: Vec<f64> = r.report.rows.iter().map(|x| x.peak_dbfs).collect();
        let before: Vec<f64> = r
            .report
            .rows
            .iter()
            .map(|x| x.peak_dbfs + r.report.limiter_db)
            .collect();
        assert!(
            ((peaks[0] - peaks[1]) - (before[0] - before[1])).abs() < 1e-9,
            "限幅必须是全局统一缩放，不能改声道间相对幅度"
        );
        // 未达标要如实报出来，欠额就是限幅量
        assert!(!r.report.ok(), "限幅后必须报告未达标");
        assert_eq!(r.report.shortfalls.len(), 2);
        for f in &r.report.shortfalls {
            assert!(
                (f.deficit_db - r.report.limiter_db).abs() < 1e-6,
                "欠额应等于限幅量：{} vs {}",
                f.deficit_db,
                r.report.limiter_db
            );
        }
        let text = r.report.to_text(&p);
        assert!(
            text.contains("不可用于测量"),
            "报告必须明确说不可用：\n{text}"
        );
        assert!(text.contains("已触发"), "报告必须写清限幅触发：\n{text}");
    }

    #[test]
    fn no_limiter_when_under_ceiling() {
        let mut p = plan(
            vec![speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0)],
            sine(63.0, 0.9, 0.3),
            -1.0,
        );
        p.target_spl_db = 70.0;
        let r = render(&p).unwrap();
        assert!(!r.report.limiter_triggered());
        assert_eq!(r.report.limiter_db, 0.0);
        assert!(r.report.ok());
        assert!(r.report.to_text(&p).contains("未触发"));
    }

    #[test]
    fn wake_prelude_comes_before_signal_on_sub_only() {
        let mut p = plan(
            vec![
                speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0),
                speaker(1, 7, Role::Sub, [70.0, 71.0, 72.0], -30.0),
            ],
            sine(63.0, 0.9, 0.2),
            -24.0,
        );
        p.wake.enabled = true;
        p.wake.seconds = 0.1;
        p.wake.gap_seconds = 0.05;
        let r = render(&p).unwrap();
        let wake_frames = (0.1 * FS as f64) as usize;
        let gap_frames = (0.05 * FS as f64) as usize;
        let main_start = wake_frames + gap_frames;
        assert_eq!(r.report.main_start_frame, main_start);

        // 唤醒段只在声道 7；声道 0 在这段时间必须是数字静音
        let sub = &r.channels[7];
        let lf = &r.channels[0];
        assert!(
            sub[..wake_frames].iter().any(|x| x.abs() > 1e-6),
            "低音炮应有唤醒段"
        );
        assert!(
            lf[..main_start].iter().all(|x| *x == 0.0),
            "非唤醒声道的正式信号之前必须是静音"
        );
        // 间隔静音：唤醒段之后到正式信号之前必须全 0
        assert!(
            sub[wake_frames..main_start].iter().all(|x| *x == 0.0),
            "唤醒段与正式信号之间必须有静音间隔"
        );
        // 正式信号只从 main_start 开始
        assert!(sub[main_start..].iter().any(|x| x.abs() > 1e-6));
        // 其它 20 个声道全程静音
        for ch in 0..22 {
            if ch != 0 && ch != 7 {
                assert!(r.channels[ch].is_empty(), "声道 {ch} 不该有内容");
            }
        }
        // 报告里唤醒段只在声道 7 上打勾
        assert!(r.report.rows.iter().find(|x| x.channel == 7).unwrap().wake);
        assert!(!r.report.rows.iter().find(|x| x.channel == 0).unwrap().wake);
    }

    #[test]
    fn wake_prelude_is_bandlimited_noise_with_honest_levels() {
        let mut p = plan(
            vec![speaker(0, 7, Role::Sub, [70.0, 71.0, 72.0], -30.0)],
            sine(63.0, 0.9, 0.2),
            -24.0,
        );
        // 目标 70 dB → 主段增益约 -20 dB，主段峰值远低于上限，本用例才不会触发限幅
        // （限幅是全局的，会把唤醒段一起压低——那属于另一个用例的断言）。
        p.target_spl_db = 70.0;
        p.wake.enabled = true;
        p.wake.seconds = 1.0;
        p.wake.gap_seconds = 0.0;
        p.wake.band_hz = (25.0, 90.0);
        let r = render(&p).unwrap();
        assert!(!r.report.limiter_triggered(), "本用例不应触发限幅");

        let prelude = &r.channels[7][..FS as usize];
        let spec = band::Spectrum::of(prelude, FS as f64);
        let band_db = spec.band_dbfs(25.0, 90.0);
        let high_db = spec.band_dbfs(300.0, 2000.0);

        // 报告里的唤醒段频带电平必须是"量出来的"，和这里独立量的结果一致
        let WakeStatus::Enabled(info) = &r.report.wake else {
            panic!("应有唤醒段");
        };
        assert!(
            (info.band_dbfs - band_db).abs() < 0.05,
            "报告的频带电平 {} 与实测 {} 必须一致",
            info.band_dbfs,
            band_db
        );
        // 带限：频带外至少低 20 dB（否则就是没滤波，会在中高频吵人）
        assert!(
            high_db < band_db - 20.0,
            "唤醒段必须是带限噪声：300–2000 Hz 应比频带低 20 dB 以上，实际 {high_db} vs {band_db}"
        );
        // 峰值被限制在指定电平，且贴近它
        let peak = prelude.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let peak_db = 20.0 * peak.log10();
        assert!(peak_db <= -24.0 + 1e-9, "唤醒段峰值越过上限：{peak_db}");
        assert!(peak_db > -26.0, "唤醒段峰值应贴近 -24 dBFS，实际 {peak_db}");
        // 噪声的峰值与频带能量本来就差一截：必须承认这个事实，不能拿峰值冒充频带电平
        assert!(
            band_db < peak_db - 5.0,
            "宽带噪声的频带电平应明显低于峰值：{band_db} vs {peak_db}"
        );
    }

    #[test]
    fn wake_is_disabled_without_a_sub_and_says_so() {
        let mut p = plan(
            vec![speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0)],
            sine(63.0, 0.9, 0.2),
            -6.0,
        );
        p.wake.enabled = true;
        let r = render(&p).unwrap();
        assert!(matches!(r.report.wake, WakeStatus::NoTarget));
        assert_eq!(r.report.main_start_frame, 0);
        let text = r.report.to_text(&p);
        assert!(
            text.contains("没有 role=\"sub\""),
            "必须说清为什么没加：\n{text}"
        );
    }

    #[test]
    fn fir_gain_shows_up_in_signal_level_not_in_spl() {
        // 纯增益 FIR（[2.0]）：信号频段电平 +6.02 dB，需要的增益相应 -6.02 dB，SPL 仍然达标。
        let mut p = plan(
            vec![speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0)],
            sine(63.0, 0.9, 0.3),
            -1.0,
        );
        let r_flat = render(&p).unwrap();
        p.filters = Some(Filters::new(vec![(0, vec![2.0])]));
        let r_fir = render(&p).unwrap();

        let a = &r_flat.report.rows[0];
        let b = &r_fir.report.rows[0];
        assert!(
            (b.signal_dbfs - a.signal_dbfs - 20.0 * 2f64.log10()).abs() < 0.02,
            "滤波后信号电平应 +6.02 dB 或 -6.02：{} vs {}",
            a.signal_dbfs,
            b.signal_dbfs
        );
        assert!(
            (b.gain_db - a.gain_db + 20.0 * 2f64.log10()).abs() < 0.02,
            "增益应相应反向补偿"
        );
        assert!((b.pred_spl_db - 80.0).abs() < 0.05, "有 FIR 时也要达标");
    }

    #[test]
    fn refuses_too_much_gain() {
        // 校准说这只喇叭极不灵敏（灵敏度 5 dB SPL/dBFS 级别），要 30 dB 以上增益
        let mut p = plan(
            vec![speaker(0, 0, Role::Lf, [60.0, 60.0, 60.0], -30.0)],
            sine(63.0, 0.9, 0.2),
            -6.0,
        );
        p.target_spl_db = 130.0;
        let err = render(&p).unwrap_err();
        assert!(err.contains("max_gain_db"), "实际错误：{err}");
    }

    #[test]
    fn refuses_when_target_band_has_far_too_little_signal() {
        // 扫频只有 63 Hz，目标频段却是 400–1000 Hz：该频段只剩泄漏，需要的增益离谱，
        // 必须拒绝而不是靠 +80 dB 增益硬顶（那会把本底噪声放大成"信号"）。
        let mut p = plan(
            vec![speaker(0, 0, Role::Lf, [60.0, 61.0, 62.0], -30.0)],
            sine(63.0, 0.9, 0.2),
            -6.0,
        );
        p.speakers[0].bands = vec![
            Band {
                hz: 400.0,
                spl_db: 60.0,
                reference_dbfs: -30.0,
            },
            Band {
                hz: 500.0,
                spl_db: 60.0,
                reference_dbfs: -30.0,
            },
        ];
        p.target_band_hz = (400.0, 1000.0);
        let err = render(&p).unwrap_err();
        assert!(err.contains("max_gain_db"), "实际错误：{err}");
    }

    #[test]
    fn deterministic_output_for_same_plan() {
        // 同一份 spec 两次渲染必须逐字节一致（唤醒段噪声靠固定种子）。
        let mut p = plan(
            vec![speaker(0, 7, Role::Sub, [70.0, 71.0, 72.0], -30.0)],
            sine(63.0, 0.9, 0.1),
            -24.0,
        );
        p.target_spl_db = 70.0;
        p.wake.enabled = true;
        p.wake.seconds = 0.2;
        let a = render(&p).unwrap();
        let b = render(&p).unwrap();
        assert_eq!(a.frames, b.frames);
        for (x, y) in a.channels.iter().zip(b.channels.iter()) {
            assert_eq!(x, y, "同样输入应得到逐样本相同的输出");
        }
    }

    #[test]
    fn writes_file_and_reports_size() {
        let dir = std::env::temp_dir().join("khaen_render_write");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut p = plan(
            vec![speaker(0, 7, Role::Sub, [70.0, 71.0, 72.0], -30.0)],
            sine(63.0, 0.9, 0.1),
            -24.0,
        );
        p.target_spl_db = 70.0;
        p.wake.enabled = true;
        p.wake.seconds = 0.05;
        let mut r = render(&p).unwrap();
        let path = dir.join("out.wav");
        let bytes = r.write(&path).unwrap();
        assert_eq!(
            bytes,
            44 + (r.frames * 22 * 3) as u64,
            "WAV 应为 44 字节头 + 帧数*声道*3"
        );
        // 读回来核对：声道数/位深/采样率，且回读峰值等于报告里的峰值
        let w = wav::read(&path).unwrap();
        assert_eq!(w.channels, 22);
        assert_eq!(w.bits, 24);
        assert_eq!(w.sample_rate, FS);
        assert_eq!(w.frames, r.frames);
        let read_peak = (0..22).map(|c| w.channel_peak(c)).fold(0.0f64, f64::max);
        assert!(
            (20.0 * read_peak.log10() - r.report.peak_after_dbfs).abs() < 0.01,
            "回读峰值 {} 与报告 {} 应一致",
            20.0 * read_peak.log10(),
            r.report.peak_after_dbfs
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
