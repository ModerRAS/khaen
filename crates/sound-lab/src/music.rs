//! 立体声音乐过 MIMO 五路：`lab music` 的 DSP 主体。
//!
//! 为什么要它（2026-12-12，用户要求）：扫频只能证明衰减，听不出好坏。
//! 用户要的是「立体声进去、其它音箱该支援支援」——内容保持 L/R 两声道，
//! 五只喇叭按解出来的 5×5 联合逆各自承担一份驱动，把房间模态余振按住。
//!
//! 口径：content<s_i> 定义第 i 只喇叭"负责"的内容（左前/左后 = L，右前/右后 = R，
//! 低音炮 = (L+R)/2 的 80 Hz 以下）；驱动 drive_j = Σ_i f[j][i] ⊛ s_i。
//! support=off 时 drive_j = s_j（直出）。峰值定标到 `peak_dbfs`，绝不削顶。

use crate::bench::make_cfg;
use crate::cfg::{LabParams, LANE_PHYS, N_CHANNELS};
use crate::dsp::{next_pow2, Fft};
use crate::io;
use anyhow::{bail, Result};
use khaen_mimo_joint::{solve_joint_with, Allocation};
use std::path::Path;

pub struct MusicReport {
    pub pred_band_rms_dbfs: f64,
    pub out: String,
    pub seconds: f64,
    pub peak_dbfs: f64,
    pub lane_peak_dbfs: Vec<f64>,
    pub support: bool,
    pub filter_len: usize,
    pub lookahead_ms: f64,
}

/// 一阶低通（80 Hz），用于把 (L+R)/2 变成低音炮内容。
fn lowpass(x: &[f64], fs: f64, fc: f64) -> Vec<f64> {
    let a = (-2.0 * std::f64::consts::PI * fc / fs).exp();
    let b = 1.0 - a;
    let mut y = 0.0;
    let mut out = Vec::with_capacity(x.len());
    for v in x {
        y = b * v + a * y;
        out.push(y);
    }
    out
}

pub fn render(
    in_wav: &Path,
    plants_dir: &Path,
    support: bool,
    start_s: f64,
    dur_s: f64,
    peak_dbfs: f64,
    lookahead_ms: f64,
    band_rms_target: Option<f64>,
    out_path: &Path,
) -> Result<MusicReport> {
    let p = LabParams::default();
    let fs = p.fs;
    let mut chans = io::read_wav24_multi(in_wav)?;
    if chans.len() < 2 {
        bail!("输入必须是立体声，实际 {} 声道", chans.len());
    }
    let n_total = chans[0].len();
    let i0 = ((start_s * fs).round() as usize).min(n_total.saturating_sub(1));
    let want = ((dur_s * fs).round() as usize).min(n_total - i0);
    if want < (0.5 * fs) as usize {
        bail!("片段太短（{} 采样）", want);
    }
    let l: Vec<f64> = chans[0][i0..i0 + want].to_vec();
    let r: Vec<f64> = chans[1][i0..i0 + want].to_vec();
    chans.clear();
    let mid: Vec<f64> = l.iter().zip(r.iter()).map(|(a, b)| 0.5 * (a + b)).collect();
    let sub = lowpass(&mid, fs, 80.0);
    // 每只喇叭"负责"的内容（顺序 = LANE_PHYS）
    let content: Vec<Vec<f64>> = vec![l.clone(), l.clone(), r.clone(), r.clone(), sub];

    let plants = crate::cli::load_allsum_plants(plants_dir)?;
    let cfg = make_cfg(&p, lookahead_ms, 38.0);
    let alloc = Allocation {
        support: if support { 1.0 } else { 0.0 },
        ..Allocation::default()
    };
    let sol = solve_joint_with(&plants, &cfg, &alloc)
        .map_err(|e| anyhow::anyhow!("联合求解失败: {e}"))?;

    let n = LANE_PHYS.len();
    let mut drives: Vec<Vec<f64>> = Vec::with_capacity(n);
    if support {
        // 一个 FFT 大小复用：所有 (j,i) 卷积同长
        let flen = cfg.filter_len;
        let nfft = next_pow2(want + flen);
        let fft = Fft::new(nfft);
        for j in 0..n {
            let mut acc = vec![0.0f64; want + flen];
            for i in 0..n {
                let f = &sol.filters[j][i];
                let y = fft.convolve(&content[i], f, want + flen - 1);
                for (t, v) in y.iter().enumerate() {
                    if t < acc.len() {
                        acc[t] += *v;
                    }
                }
            }
            drives.push(acc);
        }
    } else {
        for c in content.iter() {
            drives.push(c.clone());
        }
    }

    // 响度对齐（用户 2026-12-12 要求：处理完音量不能明显变大变小）：
    // 用 plant 预测麦克风信号，把 50–200 Hz 带内 RMS 拉到给定目标；
    // 只调公共增益，不改变设计关系。
    let mic_pred: Vec<f64> = {
        let total = drives.iter().map(|d| d.len()).max().unwrap_or(0);
        let fft = Fft::new(next_pow2(
            total + plants.iter().map(|p| p.len()).max().unwrap_or(0),
        ));
        let mut acc = vec![0.0f64; total];
        for (j, d) in drives.iter().enumerate() {
            let y = fft.convolve(d, &plants[j], d.len() + plants[j].len() - 1);
            for (t, v) in y.iter().enumerate() {
                if t < acc.len() {
                    acc[t] += *v;
                }
            }
        }
        acc
    };
    let band_pred = crate::decay::band_limit_pub(&mic_pred, fs, (50.0, 200.0));
    let band_rms =
        (band_pred.iter().map(|v| v * v).sum::<f64>() / band_pred.len().max(1) as f64).sqrt();
    let mut band_rms_db = 20.0 * band_rms.max(1e-300).log10();
    if let Some(target) = band_rms_target {
        let adj = target - band_rms_db;
        let g2 = 10f64.powf(adj / 20.0);
        for d in drives.iter_mut() {
            for v in d.iter_mut() {
                *v *= g2;
            }
        }
        band_rms_db += adj;
    }

    let total = drives.iter().map(|d| d.len()).max().unwrap_or(0);
    let peak = drives
        .iter()
        .flat_map(|d| d.iter())
        .fold(0.0f64, |a, v| a.max(v.abs()));
    if peak <= 0.0 || !peak.is_finite() {
        bail!("驱动信号全零");
    }
    let g = 10f64.powf(peak_dbfs / 20.0) / peak;
    let mut out: Vec<Vec<f64>> = vec![Vec::new(); N_CHANNELS];
    let mut lane_peak = vec![0.0f64; n];
    for (j, d) in drives.iter().enumerate() {
        let ch = LANE_PHYS[j];
        out[ch] = d.iter().map(|v| v * g).collect();
        lane_peak[j] = 20.0
            * (d.iter().fold(0.0f64, |a, v| a.max(v.abs())) * g)
                .max(1e-300)
                .log10();
    }
    for c in out.iter_mut() {
        if c.is_empty() {
            *c = vec![0.0; total];
        }
    }
    // 10 ms 淡入淡出，避免起止爆音
    let fade = ((0.01 * fs) as usize).min(total / 2);
    for c in out.iter_mut() {
        for k in 0..fade {
            let w = k as f64 / fade as f64;
            c[k] *= w;
            let t = total - 1 - k;
            c[t] *= w;
        }
    }
    io::write_wav24_multi(out_path, &out, fs as u32)?;
    Ok(MusicReport {
        pred_band_rms_dbfs: band_rms_db,
        out: out_path.display().to_string(),
        seconds: total as f64 / fs,
        peak_dbfs,
        lane_peak_dbfs: lane_peak,
        support,
        filter_len: cfg.filter_len,
        lookahead_ms,
    })
}
