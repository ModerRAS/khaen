//! lane_id.rs —— 离线「通道身份」判定：plant 文件与播放通道到底对没对上。
//!
//! 为什么要它（2026-12-12）：真机 joint-pl-100 的 EDC50 比预测浅 7 dB，其余原因
//! （增益/时延/形状误差）已被 gap7db 排除，只剩「播出去的不是算出来的那一路」。
//! 本 example 完全离线：只读 WAV / 裸录音 / plant f64，不碰任何音频设备。
//!
//! 模型：录音 r[n] 约等于 sum_j g_j * (P_j conv D_{pi(j)})[n]
//!   D_c = 播放文件第 c 声道的驱动（c 是物理通道号，LANE_PHYS = [0,1,2,3,7]）；
//!   P_j = plant_j（32768 点 IR，设计用的被控对象）；
//!   g_j = 待拟合复增益（每个频带一套，每路一个）；
//!   pi  = 待检验的「plant 对物理通道」双射；恒等 = 对齐。
//!
//! 频域求解（线性卷积在 >= Nw+32768-1 的 FFT 长度下精确，无循环混叠）：
//! 对某频带内所有 bin 做复数最小二乘，正规方程 G g = c，
//!   G_ij = sum_b conj(Y_i) Y_j， c_i = sum_b conj(Y_i) R， Y_i = P_i * D_{pi(i)}。
//! 残差 E = sum|R|^2 - Re(c^H g)，残差比 10log10(E/sum|R|^2)。
//!
//! 为什么不是逐 bin 拟合 5 个复增益：扫频只有一路激励，逐 bin 上
//! Y_j = P_j(f)*row_j(f)*Sweep(f) 是同一个复标量的 5 个倍数，帧维度 rank-1，
//! 逐 bin 的 5 个未知数只有 1 个（复）方程，完全不可辨识 —— 任何置换都能拟合到
//! 0 残差。可辨识性只能来自「带内不同 bin 的方向变化」，所以本程序给出每带条件数
//! （归一化 Gram 的 lmax/lmin），超过判据阈值的带一律标注「结论不可用」。
//!
//! 用法：
//!   cargo run --release -p khaen-sound-lab --example lane_id --
//!     --plants DIR --sweep-wav DIR --sweep-rec DIR --music-wav DIR --music-rec DIR
//!     --table tmp/laneident/lane_id.md [--lead-sweep 2.5] [--lead-music 1.0] [--only SUB]

#![allow(clippy::needless_range_loop)]
#![allow(clippy::too_many_arguments)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use khaen_sound_lab::cfg::LANE_PHYS;
use khaen_sound_lab::dsp::{next_pow2, Cx, Fft};
use khaen_sound_lab::io;

const FS: f64 = 48_000.0;
const HLEN: usize = 32_768;
const NLANE: usize = 5;
/// 需要做 FFT 的播放通道号：LANE_PHYS 的 5 个 + 4/5/6/8（用于「差一格」假设）。
const DCHAN: [usize; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];
/// 分析带：plant 的 PLANT_BAND = 35..230 Hz，再留开滤波器过渡带余量。
const BIN_LO_HZ: f64 = 45.0;
const BIN_HI_HZ: f64 = 232.0;
/// 判据：条件数超过它，该带的 g 不可信。
const COND_MAX: f64 = 1.0e4;

fn nl(out: &mut String) {
    out.push(char::from(10u8));
}

// ---------------------------------------------------------------- 频带

#[derive(Clone)]
struct Band {
    lo: f64,
    hi: f64,
    label: String,
}

fn bands_third() -> Vec<Band> {
    let mut v = Vec::new();
    for c in [50.0f64, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0] {
        v.push(Band {
            lo: c / 2f64.powf(1.0 / 6.0),
            hi: c * 2f64.powf(1.0 / 6.0),
            label: format!("{c:.0}Hz"),
        });
    }
    v
}

fn bands_wide() -> Vec<Band> {
    vec![
        Band {
            lo: 45.0,
            hi: 80.0,
            label: "45-80".into(),
        },
        Band {
            lo: 80.0,
            hi: 160.0,
            label: "80-160".into(),
        },
        Band {
            lo: 160.0,
            hi: 230.0,
            label: "160-230".into(),
        },
        Band {
            lo: 45.0,
            hi: 230.0,
            label: "45-230".into(),
        },
    ]
}

// ---------------------------------------------------------------- 复数小线性代数

fn cx0() -> Cx {
    Cx::new(0.0, 0.0)
}

/// 5x5 复线性方程组（部分选主元 LU）。奇异返回 None。
fn solve5(a0: &[[Cx; 5]; 5], b0: &[Cx; 5]) -> Option<[Cx; 5]> {
    let mut a = *a0;
    let mut b = *b0;
    for col in 0..5 {
        let mut piv = col;
        let mut best = a[col][col].norm();
        for r in (col + 1)..5 {
            let v = a[r][col].norm();
            if v > best {
                best = v;
                piv = r;
            }
        }
        if best.is_nan() || best <= 0.0 {
            return None;
        }
        if piv != col {
            a.swap(col, piv);
            b.swap(col, piv);
        }
        let d = a[col][col];
        for r in (col + 1)..5 {
            let f = a[r][col] / d;
            if f.norm() == 0.0 {
                continue;
            }
            for c in col..5 {
                let v = a[col][c] * f;
                a[r][c] -= v;
            }
            let v = b[col] * f;
            b[r] -= v;
        }
    }
    let mut x = [cx0(); 5];
    for col in (0..5).rev() {
        let mut s = b[col];
        for c in (col + 1)..5 {
            s -= a[col][c] * x[c];
        }
        x[col] = s / a[col][col];
    }
    if x.iter().any(|v| !v.re.is_finite() || !v.im.is_finite()) {
        return None;
    }
    Some(x)
}

fn matvec5(m: &[[Cx; 5]; 5], x: &[Cx; 5]) -> [Cx; 5] {
    let mut y = [cx0(); 5];
    for i in 0..5 {
        for j in 0..5 {
            y[i] += m[i][j] * x[j];
        }
    }
    y
}

/// 幂迭代求 Hermitian 5x5 的最大特征值（Rayleigh 商收尾）。
fn lam_max(m: &[[Cx; 5]; 5]) -> Option<f64> {
    let mut x = [cx0(); 5];
    for i in 0..5 {
        x[i] = Cx::new(1.0 + 0.17 * i as f64, 0.31 * (i * i) as f64);
    }
    let mut lam = 0.0;
    for _ in 0..500 {
        let y = matvec5(m, &x);
        let nrm = y.iter().map(|v| v.norm_sqr()).sum::<f64>().sqrt();
        if nrm.is_nan() || nrm <= 0.0 {
            return None;
        }
        for i in 0..5 {
            x[i] = y[i] / nrm;
        }
        let mx = matvec5(m, &x);
        let num: Cx = (0..5).map(|i| x[i].conj() * mx[i]).sum();
        lam = num.re;
    }
    if lam.is_finite() {
        Some(lam)
    } else {
        None
    }
}

/// 归一化 Gram（对角 1）的条件数 lmax/lmin。奇异返回 INFINITY。
fn cond_of(gram: &[[Cx; 5]; 5]) -> f64 {
    let mut c = [[cx0(); 5]; 5];
    for i in 0..5 {
        for j in 0..5 {
            let d = (gram[i][i].re * gram[j][j].re).sqrt();
            c[i][j] = if d > 0.0 { gram[i][j] / d } else { cx0() };
        }
    }
    let lmax = match lam_max(&c) {
        Some(v) => v,
        None => return f64::INFINITY,
    };
    if lmax.is_nan() || lmax <= 0.0 {
        return f64::INFINITY;
    }
    let mut inv_cols = [[cx0(); 5]; 5];
    for k in 0..5 {
        let mut e = [cx0(); 5];
        e[k] = Cx::new(1.0, 0.0);
        match solve5(&c, &e) {
            Some(v) => inv_cols[k] = v,
            None => return f64::INFINITY,
        }
    }
    let mut cinv = [[cx0(); 5]; 5];
    for i in 0..5 {
        for k in 0..5 {
            cinv[i][k] = inv_cols[k][i];
        }
    }
    let mumax = match lam_max(&cinv) {
        Some(v) => v,
        None => return f64::INFINITY,
    };
    if mumax.is_nan() || mumax <= 0.0 {
        return f64::INFINITY;
    }
    let lmin = 1.0 / mumax;
    if lmin.is_nan() || lmin <= 0.0 {
        return f64::INFINITY;
    }
    lmax / lmin
}

// ---------------------------------------------------------------- 数据

struct CaseSpec {
    id: String,
    group: String,
    freqs: Vec<f64>,
    plants: Vec<Vec<Cx>>,
    drives: Vec<Vec<Cx>>,
    r: Vec<Cx>,
    lag: i64,
    lead: usize,
    secs: f64,
}

fn load_plants(dir: &Path) -> Result<Vec<Vec<f64>>> {
    let mut out = Vec::with_capacity(NLANE);
    for j in 0..NLANE {
        let p = dir.join(format!("plant_{j}.f64"));
        let v = io::read_f64(&p).with_context(|| format!("读不到 {}", p.display()))?;
        if v.len() != HLEN {
            bail!("{} 长度 {}，期望 {}", p.display(), v.len(), HLEN);
        }
        out.push(v);
    }
    Ok(out)
}

fn slot_of(chan: usize) -> usize {
    DCHAN
        .iter()
        .position(|c| *c == chan)
        .expect("通道必须在 DCHAN 里")
}

fn build_case(
    id: &str,
    group: &str,
    wav: &Path,
    rec_path: &Path,
    lead_s: f64,
    plants: &[Vec<f64>],
) -> Result<CaseSpec> {
    let chans = io::read_wav24_multi(wav)?;
    if chans.len() < 22 {
        bail!("{} 只有 {} 声道，期望 22", wav.display(), chans.len());
    }
    let nw = chans[0].len();
    let mut drives_t: Vec<Vec<f64>> = Vec::with_capacity(DCHAN.len());
    for c in DCHAN.iter() {
        drives_t.push(chans[*c].clone());
    }
    drop(chans);
    let rec = io::read_umik_mono(rec_path)?;
    let lead = (lead_s * FS).round() as usize;
    if rec.len() < lead + 4096 {
        bail!("{} 太短：{} < lead {}", rec_path.display(), rec.len(), lead);
    }
    let l = next_pow2((nw + HLEN).max(rec.len() + 1));
    let fft = Fft::new(l);
    let kl = ((BIN_LO_HZ * l as f64 / FS).ceil() as usize).max(1);
    let kh = ((BIN_HI_HZ * l as f64 / FS).floor() as usize).min(l / 2);
    let freqs: Vec<f64> = (kl..=kh).map(|k| k as f64 * FS / l as f64).collect();
    let mut drives_spec: Vec<Vec<Cx>> = Vec::with_capacity(DCHAN.len());
    for c in DCHAN.iter() {
        let sp = fft.forward_real(&drives_t[*c]);
        drives_spec.push(sp[kl..=kh].to_vec());
    }
    let mut stk = vec![cx0(); l];
    let mut plants_spec: Vec<Vec<Cx>> = Vec::with_capacity(NLANE);
    for j in 0..NLANE {
        let ps = fft.forward_real(&plants[j]);
        let ds = fft.forward_real(&drives_t[LANE_PHYS[j]]);
        for k in 0..=l / 2 {
            stk[k] += ps[k] * ds[k];
        }
        plants_spec.push(ps[kl..=kh].to_vec());
    }
    let rf = fft.forward_real(&rec);
    let mut corr = vec![cx0(); l];
    for k in 0..l {
        corr[k] = stk[k].conj() * rf[k];
    }
    fft.inverse(&mut corr);
    let win_lo = lead.saturating_sub((0.5 * FS) as usize).max(1);
    let win_hi = (lead + (0.5 * FS) as usize).min(rec.len().saturating_sub(1));
    if win_lo >= win_hi {
        bail!("对齐搜索窗为空（lead {} / rec {}）", lead, rec.len());
    }
    let mut best_i = win_lo;
    let mut best_v = -1.0f64;
    for i in win_lo..=win_hi {
        let v = corr[i].re.abs();
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    let r_al: Vec<f64> = rec[best_i..].to_vec();
    let rs = fft.forward_real(&r_al);
    let r_bins = rs[kl..=kh].to_vec();
    let secs = nw as f64 / FS;
    drop(rs);
    drop(rf);
    drop(corr);
    drop(stk);
    drop(rec);
    Ok(CaseSpec {
        id: id.to_string(),
        group: group.to_string(),
        freqs,
        plants: plants_spec,
        drives: drives_spec,
        r: r_bins,
        lag: best_i as i64,
        lead,
        secs,
    })
}

// ---------------------------------------------------------------- 拟合

#[derive(Clone, Copy)]
struct Fit {
    g: [Cx; 5],
    resid: f64,
    total: f64,
    ok: bool,
    /// 每路 |g| 的 1 sigma 相对不确定度（线性，来自 sigma^2 * (G^-1)_jj）
    sigma_rel: [f64; 5],
}

impl Fit {
    fn resid_db(&self) -> f64 {
        10.0 * (self.resid.max(1e-300) / self.total.max(1e-300)).log10()
    }
}

fn gram_band(
    cases: &[&CaseSpec],
    hypot: &[usize],
    band: &Band,
) -> ([[Cx; 5]; 5], [Cx; 5], f64, usize) {
    let slot: Vec<usize> = hypot.iter().map(|c| slot_of(*c)).collect();
    let mut gram = [[cx0(); 5]; 5];
    let mut cvec = [cx0(); 5];
    let mut total = 0.0f64;
    let mut nbin = 0usize;
    let mut y = [cx0(); 5];
    for cs in cases {
        for b in 0..cs.r.len() {
            let f = cs.freqs[b];
            if f < band.lo || f > band.hi {
                continue;
            }
            nbin += 1;
            total += cs.r[b].norm_sqr();
            for j in 0..NLANE {
                y[j] = cs.plants[j][b] * cs.drives[slot[j]][b];
            }
            for i in 0..NLANE {
                let ci = y[i].conj();
                cvec[i] += ci * cs.r[b];
                for j in 0..NLANE {
                    gram[i][j] += ci * y[j];
                }
            }
        }
    }
    (gram, cvec, total, nbin)
}

fn fit5(cases: &[&CaseSpec], hypot: &[usize], band: &Band) -> Fit {
    let (mut gram, cvec, total, nbin) = gram_band(cases, hypot, band);
    let nan5 = [f64::NAN; 5];
    if nbin == 0 || total.is_nan() || total <= 0.0 {
        return Fit {
            g: [cx0(); 5],
            resid: total,
            total,
            ok: false,
            sigma_rel: nan5,
        };
    }
    let tr = (0..5).map(|i| gram[i][i].re).sum::<f64>().max(1e-300);
    for i in 0..5 {
        gram[i][i] += Cx::new(1e-12 * tr, 0.0);
    }
    match solve5(&gram, &cvec) {
        Some(g) => {
            let explained: Cx = (0..5).map(|i| cvec[i].conj() * g[i]).sum();
            let resid = (total - explained.re).max(0.0);
            let _ = nbin;
            // 协方差估计：Var(g_j) ~ (E_min/nbin) * (G^-1)_jj
            let s2 = resid / nbin.max(1) as f64;
            let mut sigma_rel = nan5;
            for k in 0..5 {
                let mut e = [cx0(); 5];
                e[k] = Cx::new(1.0, 0.0);
                if let Some(v) = solve5(&gram, &e) {
                    let var = s2 * v[k].re.max(0.0);
                    let mag = g[k].norm();
                    if mag > 0.0 && var.is_finite() {
                        sigma_rel[k] = var.sqrt() / mag;
                    }
                }
            }
            Fit {
                g,
                resid,
                total,
                ok: true,
                sigma_rel,
            }
        }
        None => Fit {
            g: [cx0(); 5],
            resid: total,
            total,
            ok: false,
            sigma_rel: nan5,
        },
    }
}

/// 单带、单复增益（所有路共用一个 gamma）：永远 1 个未知数，最稳的置换判别器。
fn fit1(cases: &[&CaseSpec], hypot: &[usize], band: &Band) -> Fit {
    let slot: Vec<usize> = hypot.iter().map(|c| slot_of(*c)).collect();
    let mut num = cx0();
    let mut den = 0.0f64;
    let mut total = 0.0f64;
    let mut nbin = 0usize;
    for cs in cases {
        for b in 0..cs.r.len() {
            let f = cs.freqs[b];
            if f < band.lo || f > band.hi {
                continue;
            }
            nbin += 1;
            total += cs.r[b].norm_sqr();
            let mut ytot = cx0();
            for j in 0..NLANE {
                ytot += cs.plants[j][b] * cs.drives[slot[j]][b];
            }
            num += ytot.conj() * cs.r[b];
            den += ytot.norm_sqr();
        }
    }
    let nan5 = [f64::NAN; 5];
    if nbin == 0 || den.is_nan() || den <= 0.0 || total.is_nan() || total <= 0.0 {
        return Fit {
            g: [cx0(); 5],
            resid: total,
            total,
            ok: false,
            sigma_rel: nan5,
        };
    }
    let gam = num / den;
    let mut g = [cx0(); 5];
    g[0] = gam;
    let mut sigma_rel = nan5;
    sigma_rel[0] = ((total - num.norm_sqr() / den).max(0.0) / nbin.max(1) as f64 / den).sqrt()
        / gam.norm().max(1e-300);
    Fit {
        g,
        resid: (total - num.norm_sqr() / den).max(0.0),
        total,
        ok: true,
        sigma_rel,
    }
}

fn cond_band(cases: &[&CaseSpec], hypot: &[usize], band: &Band) -> f64 {
    let (gram, _, _, nbin) = gram_band(cases, hypot, band);
    if nbin == 0 {
        return f64::INFINITY;
    }
    cond_of(&gram)
}

struct BandSum {
    r5: f64,
    r1: f64,
    total: f64,
}

fn perm_bands(cases: &[&CaseSpec], hypot: &[usize], bands: &[Band]) -> BandSum {
    let mut s = BandSum {
        r5: 0.0,
        r1: 0.0,
        total: 0.0,
    };
    for band in bands {
        let f5 = fit5(cases, hypot, band);
        let f1 = fit1(cases, hypot, band);
        s.r5 += f5.resid;
        s.r1 += f1.resid;
        s.total += f5.total;
    }
    s
}

fn permutations(n: usize) -> Vec<Vec<usize>> {
    let mut idx: Vec<usize> = (0..n).collect();
    let mut out = Vec::new();
    fn go(k: usize, idx: &mut [usize], out: &mut Vec<Vec<usize>>) {
        if k == idx.len() {
            out.push(idx.to_vec());
            return;
        }
        for i in k..idx.len() {
            idx.swap(k, i);
            go(k + 1, idx, out);
            idx.swap(k, i);
        }
    }
    go(0, &mut idx, &mut out);
    out
}

fn db(x: f64, base: f64) -> f64 {
    10.0 * (x.max(1e-300) / base.max(1e-300)).log10()
}

fn wrap_deg(x: f64) -> f64 {
    let mut v = x;
    while v > 180.0 {
        v -= 360.0;
    }
    while v < -180.0 {
        v += 360.0;
    }
    v
}

fn pct(v_in: &[f64], p: f64) -> f64 {
    if v_in.is_empty() {
        return f64::NAN;
    }
    let mut v = v_in.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = (((p / 100.0) * (v.len() - 1) as f64).round() as usize).min(v.len() - 1);
    v[i]
}

fn fmt_gdb(x: f64) -> String {
    format!("{:+.2}", 20.0 * x.max(1e-300).log10())
}

fn short_id(s: &str) -> String {
    s.replace("joint-", "").replace("baseline-", "base-")
}

// ---------------------------------------------------------------- plant 测量标度核对（stim 每路电平）

/// lab stim seq 的每个 lane{k}.wav 都整体缩放到同一峰值电平，所以「raw sweep 在
/// 第 k 路里的峰值」= s_k（播放 sweep 的等效幅度）。plant_k = deconv(mic, 名义单位 sweep)
/// = s_k · 真实路径，故 g_k = 1/s_k —— 只要把 5 个文件的 s_k 算出来，就能验证
/// 「plant 文件带未知逐路标度」这个假设，并解释拟合出的 g_k 相对结构。
fn stim_check(dir: &Path, out_table: Option<&Path>) -> Result<()> {
    let mut md = String::new();
    let _ = writeln!(md, "# plant 测量标度核对（stim/lane{{k}}.wav 每路峰值）");
    nl(&mut md);
    let _ = writeln!(md, "口径：lab stim seq 把每个 lane{{k}}.wav 整体缩放到同一峰值；第 k 路 raw sweep 的峰值即 s_k。");
    let _ = writeln!(md, "plant_k = deconv(mic, 名义单位 sweep) = s_k · 真实路径 ⇒ 拟合出的 g_k 应满足 g_k/g_1 = s_1/s_k。");
    nl(&mut md);
    let _ = writeln!(md, "| lane | 物理通道 | 文件全局峰值(dBFS) | 本路 sweep 峰值 s_k(dBFS) | s_k 相对 lane0(dB) | 预测 g_k 相对 lane0(dB) |");
    let _ = writeln!(md, "|---|---|---|---|---|---|");
    let mut s0 = f64::NAN;
    for k in 0..NLANE {
        let path = dir.join(format!("lane{k}.wav"));
        let b = std::fs::read(&path).with_context(|| format!("读不到 {}", path.display()))?;
        let mut pos = 12usize;
        let mut nch = 0usize;
        let mut bits = 0u16;
        let mut data_at = 0usize;
        let mut data_len = 0usize;
        while pos + 8 <= b.len() {
            let id = &b[pos..pos + 4];
            let sz = u32::from_le_bytes([b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]]) as usize;
            let body = pos + 8;
            if id == b"fmt " {
                nch = u16::from_le_bytes([b[body + 2], b[body + 3]]) as usize;
                bits = u16::from_le_bytes([b[body + 14], b[body + 15]]);
            } else if id == b"data" {
                data_at = body;
                data_len = sz.min(b.len().saturating_sub(body));
            }
            pos = body + sz + (sz & 1);
        }
        if bits != 24 || nch == 0 || data_at == 0 {
            bail!("{}：{} bit / {} 声道，不支持", path.display(), bits, nch);
        }
        let frame = nch * 3;
        let n = data_len / frame;
        let mut global = 0.0f64;
        let mut ch_peak = vec![0.0f64; nch];
        for i in 0..n {
            for c in 0..nch {
                let o = data_at + i * frame + c * 3;
                let u = (b[o] as u32) | ((b[o + 1] as u32) << 8) | ((b[o + 2] as u32) << 16);
                let v = if u & 0x0080_0000 != 0 {
                    (u | 0xFF00_0000) as i32
                } else {
                    u as i32
                };
                let a = f64::from(v).abs() / 8_388_608.0;
                if a > global {
                    global = a;
                }
                if a > ch_peak[c] {
                    ch_peak[c] = a;
                }
            }
        }
        let own = ch_peak[LANE_PHYS[k]];
        if k == 0 {
            s0 = own;
        }
        let _ = writeln!(
            md,
            "| {} | ch{} | {:.2} | {:.2} | {:+.2} | {:+.2} |",
            k,
            LANE_PHYS[k],
            20.0 * global.max(1e-300).log10(),
            20.0 * own.max(1e-300).log10(),
            20.0 * (own / s0.max(1e-300)).log10(),
            -20.0 * (own / s0.max(1e-300)).log10()
        );
    }
    nl(&mut md);
    let _ = writeln!(
        md,
        "（最后一列 = 若本假设成立，拟合出的 g_k 相对 g_1 应有的值）"
    );
    nl(&mut md);
    if let Some(p) = out_table {
        io::write_text(p, &md)?;
        eprintln!("写了 {}", p.display());
    }
    print!("{md}");
    Ok(())
}

// ---------------------------------------------------------------- 播放链路核对（MOTU 环回抓取）

/// 读 n 声道 S24_3LE 裸录音。
fn read_raw24_nch(path: &Path, nch: usize) -> Result<Vec<Vec<f64>>> {
    let b = std::fs::read(path).with_context(|| format!("读不到 {}", path.display()))?;
    let frame = nch * 3;
    let n = b.len() / frame;
    let mut out = vec![vec![0.0f64; n]; nch];
    for i in 0..n {
        for c in 0..nch {
            let o = i * frame + c * 3;
            let u = (b[o] as u32) | ((b[o + 1] as u32) << 8) | ((b[o + 2] as u32) << 16);
            let s = if u & 0x0080_0000 != 0 {
                (u | 0xFF00_0000) as i32
            } else {
                u as i32
            };
            out[c][i] = f64::from(s) / 8_388_608.0;
        }
    }
    Ok(out)
}

fn rms_db(x: &[f64]) -> f64 {
    let s: f64 = x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64;
    10.0 * s.max(1e-300).log10()
}

/// 播放链路：抓到的 MOTU 各通道到底装的是 WAV 的第几声道。
/// 判定方式：全带互相关求公共 lag，然后在固定 lag 上算归一化相关系数矩阵。
fn motu_check(
    motu_path: &Path,
    wav_path: &Path,
    lead_s: f64,
    out_table: Option<&Path>,
) -> Result<()> {
    const NMOTU: usize = 20;
    let mc = read_raw24_nch(motu_path, NMOTU)?;
    let chans = io::read_wav24_multi(wav_path)?;
    if chans.len() < 22 {
        bail!("{} 只有 {} 声道", wav_path.display(), chans.len());
    }
    let nw = chans[0].len();
    let nm = mc[0].len();
    let l = next_pow2(nw.max(nm) + 1);
    let fft = Fft::new(l);
    eprintln!("MOTU 抓取 {} 帧 / WAV {} 帧，FFT {}", nm, nw, l);
    // 公共 lag：用能量最大的 WAV 声道与能量最大的 MOTU 声道做全带互相关
    let jw = (0..22)
        .max_by(|a, b| {
            let ea: f64 = chans[*a].iter().map(|v| v * v).sum();
            let eb: f64 = chans[*b].iter().map(|v| v * v).sum();
            ea.partial_cmp(&eb).unwrap()
        })
        .unwrap();
    let jm = (0..NMOTU)
        .max_by(|a, b| {
            let ea: f64 = mc[*a].iter().map(|v| v * v).sum();
            let eb: f64 = mc[*b].iter().map(|v| v * v).sum();
            ea.partial_cmp(&eb).unwrap()
        })
        .unwrap();
    let a = fft.forward_real(&chans[jw]);
    let b = fft.forward_real(&mc[jm]);
    let mut corr = vec![cx0(); l];
    for k in 0..l {
        corr[k] = a[k].conj() * b[k];
    }
    fft.inverse(&mut corr);
    let lead = (lead_s * FS).round() as usize;
    let lo = lead.saturating_sub((0.5 * FS) as usize).max(1);
    let hi = (lead + (0.5 * FS) as usize).min(nm.min(nw).saturating_sub(1));
    let mut best_lag = lo;
    let mut best_v = -1.0f64;
    for i in lo..=hi {
        let v = corr[i].re.abs();
        if v > best_v {
            best_v = v;
            best_lag = i;
        }
    }
    // 固定 lag 上的相关系数矩阵
    let w0 = (5.0 * FS) as usize;
    let wlen = ((10.0 * FS) as usize)
        .min(nw.saturating_sub(w0))
        .min(nm.saturating_sub(w0));
    let mut md = String::new();
    let _ = writeln!(md, "# 播放链路通道核对（MOTU 环回抓取 对 WAV 声道）");
    nl(&mut md);
    let _ = writeln!(
        md,
        "抓取 {} 声道 / WAV 22 声道；公共 lag = {} 样本（{:+.2} ms 相对 lead {:.2} s）；相关窗 {} s @ {:.1} s",
        NMOTU,
        best_lag,
        (best_lag as f64 - lead as f64) / FS * 1e3,
        lead_s,
        wlen as f64 / FS,
        w0 as f64 / FS
    );
    nl(&mut md);
    let _ = writeln!(
        md,
        "| MOTU 抓取声道 | 电平(dBFS) | 最匹配 WAV 声道 | 相关系数 | 次匹配 | 相关系数 |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|");
    for c in 0..NMOTU {
        let level = rms_db(&mc[c]);
        let mut scores: Vec<(f64, usize)> = Vec::new();
        for d in 0..22 {
            let mut num = 0.0f64;
            let mut ea = 0.0f64;
            let mut eb = 0.0f64;
            for i in 0..wlen {
                let x = mc[c][best_lag + w0 + i];
                let y = chans[d][w0 + i];
                num += x * y;
                ea += x * x;
                eb += y * y;
            }
            let r = if ea > 0.0 && eb > 0.0 {
                num / (ea.sqrt() * eb.sqrt())
            } else {
                0.0
            };
            scores.push((r, d));
        }
        scores.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap());
        let _ = writeln!(
            md,
            "| {} | {:.1} | ch{} | {:+.3} | ch{} | {:+.3} |",
            c, level, scores[0].1, scores[0].0, scores[1].1, scores[1].0
        );
    }
    nl(&mut md);
    if let Some(p) = out_table {
        io::write_text(p, &md)?;
        eprintln!("写了 {}", p.display());
    }
    print!("{md}");
    Ok(())
}

// ---------------------------------------------------------------- main

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn opt_f64(args: &[String], name: &str, def: f64) -> f64 {
    opt(args, name).and_then(|s| s.parse().ok()).unwrap_or(def)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("lane_id 失败: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(d) = opt(&args, "--stim") {
        let t = opt(&args, "--table").map(PathBuf::from);
        return stim_check(Path::new(&d), t.as_deref());
    }
    if let Some(m) = opt(&args, "--motu") {
        let w = opt(&args, "--motu-wav").context("--motu 需要 --motu-wav")?;
        let lead = opt_f64(&args, "--lead-sweep", 2.5);
        let t = opt(&args, "--table").map(PathBuf::from);
        return motu_check(Path::new(&m), Path::new(&w), lead, t.as_deref());
    }
    let plants_dir = PathBuf::from(opt(&args, "--plants").context("缺 --plants")?);
    let sweep_wav = PathBuf::from(opt(&args, "--sweep-wav").context("缺 --sweep-wav")?);
    let sweep_rec = PathBuf::from(opt(&args, "--sweep-rec").context("缺 --sweep-rec")?);
    let music_wav = PathBuf::from(opt(&args, "--music-wav").context("缺 --music-wav")?);
    let music_rec = PathBuf::from(opt(&args, "--music-rec").context("缺 --music-rec")?);
    let lead_sweep = opt_f64(&args, "--lead-sweep", 2.5);
    let lead_music = opt_f64(&args, "--lead-music", 1.0);
    let only = opt(&args, "--only").map(|s| s.to_string());
    let out_table = opt(&args, "--table").map(PathBuf::from);

    let plants = load_plants(&plants_dir)?;
    let sweep_ids = [
        "joint-global-100",
        "joint-pl-100",
        "joint-pl-200",
        "joint-pl-partial",
        "joint-pl-4lane",
        "joint-pl-64",
        "baseline-nosupport",
    ];
    let mut cases: Vec<CaseSpec> = Vec::new();
    for id in sweep_ids {
        if let Some(o) = &only {
            if !id.contains(o.as_str()) {
                continue;
            }
        }
        let wav = sweep_wav.join(format!("play_{id}.wav"));
        let rec = sweep_rec.join(format!("{id}_umik.raw"));
        if !wav.exists() || !rec.exists() {
            eprintln!("跳过 {id}（缺文件）");
            continue;
        }
        eprintln!("载入 sweep/{id} ...");
        cases.push(build_case(id, "sweep", &wav, &rec, lead_sweep, &plants)?);
    }
    for (id, wavn, recn) in [
        ("music-off", "music_off.wav", "music-off_umik.raw"),
        ("music-on", "music_on.wav", "music-on_umik.raw"),
    ] {
        if let Some(o) = &only {
            if !id.contains(o.as_str()) {
                continue;
            }
        }
        let wav = music_wav.join(wavn);
        let rec = music_rec.join(recn);
        if !wav.exists() || !rec.exists() {
            eprintln!("跳过 {id}（缺文件）");
            continue;
        }
        eprintln!("载入 music/{id} ...");
        cases.push(build_case(id, "music", &wav, &rec, lead_music, &plants)?);
    }
    if cases.is_empty() {
        bail!("没有可用 case");
    }

    let third = bands_third();
    let perms = permutations(NLANE);
    let ident: Vec<usize> = LANE_PHYS.to_vec();
    let mut md = String::new();
    let _ = writeln!(md, "# lane identity（plant 与播放通道是否对齐）离线判定");
    nl(&mut md);
    let _ = writeln!(
        md,
        "模型：录音 ≈ Σ_j g_j·(plant_j ⊛ drive[ch_π(j)])；恒等 π = LANE_PHYS = {:?}",
        ident
    );
    let _ = writeln!(md, "FFT 长度取 next_pow2(Nw+32768)，线性卷积无循环混叠；判据：cond > {:.0e} 视为病态（该带结论不可用）。", COND_MAX);
    nl(&mut md);
    let _ = writeln!(
        md,
        "| case | 组 | 播放时长(s) | lead(s) | 互相关 lag(样本) | lag-lead(ms) | 分析 bin 数 |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|---|");
    for cs in &cases {
        let _ = writeln!(
            md,
            "| {} | {} | {:.2} | {:.2} | {} | {:+.3} | {} |",
            cs.id,
            cs.group,
            cs.secs,
            cs.lead as f64 / FS,
            cs.lag,
            (cs.lag - cs.lead as i64) as f64 / FS * 1e3,
            cs.r.len()
        );
    }
    nl(&mut md);

    for cs in &cases {
        let _ = writeln!(
            md,
            "## {}（{}）：每带 5 复增益（恒等假设）",
            cs.id, cs.group
        );
        nl(&mut md);
        let _ = writeln!(md, "| 带 | 条件数 | 残差(dB) | g1 | g2 | g3 | g4 | g5 | 相位 g1..g5 (度) | ±1sigma 最大(dB) | g5± | 备注 |");
        let _ = writeln!(md, "|---|---|---|---|---|---|---|---|---|---|---|---|");
        for band in &third {
            let f = fit5(&[cs], &ident, band);
            let cond = cond_band(&[cs], &ident, band);
            let mut mags = [0.0f64; 5];
            for j in 0..NLANE {
                mags[j] = f.g[j].norm();
            }
            if mags.iter().any(|m| *m > 0.0) {
                let lsum: f64 = mags.iter().filter(|m| **m > 0.0).map(|m| m.ln()).sum();
                let geo = (lsum / 5.0).exp();
                let ph: Vec<String> = (0..NLANE)
                    .map(|j| format!("{:+.0}", wrap_deg(f.g[j].arg().to_degrees())))
                    .collect();
                let remark = if !f.ok {
                    "拟合失败"
                } else if cond > COND_MAX {
                    "病态·结论不可用"
                } else {
                    ""
                };
                let smax = f
                    .sigma_rel
                    .iter()
                    .filter(|v| v.is_finite())
                    .fold(0.0f64, |a, v| a.max(20.0 * (1.0 + v).log10()));
                let sg5 = if f.sigma_rel[4].is_finite() {
                    format!("{:.1} dB", 20.0 * (1.0 + f.sigma_rel[4]).log10())
                } else {
                    "-".to_string()
                };
                let _ = writeln!(
                    md,
                    "| {} | {:.2e} | {:.2} | {} | {} | {} | {} | {} | {} | {:.1} | {} | {} |",
                    band.label,
                    cond,
                    f.resid_db(),
                    fmt_gdb(mags[0] / geo),
                    fmt_gdb(mags[1] / geo),
                    fmt_gdb(mags[2] / geo),
                    fmt_gdb(mags[3] / geo),
                    fmt_gdb(mags[4] / geo),
                    ph.join("/"),
                    smax,
                    sg5,
                    remark
                );
            } else {
                let _ = writeln!(
                    md,
                    "| {} | {:.2e} | {:.2} | - | - | - | - | - | - | - | - | 全零 |",
                    band.label,
                    cond,
                    f.resid_db()
                );
            }
        }
        nl(&mut md);
    }

    let sweep_refs: Vec<&CaseSpec> = cases.iter().filter(|c| c.group == "sweep").collect();
    let music_refs: Vec<&CaseSpec> = cases.iter().filter(|c| c.group == "music").collect();
    let _ = writeln!(
        md,
        "## 120 种通道置换（P1 = 每带 1 个共同复增益；P5 = 每带 5 个复增益）"
    );
    nl(&mut md);
    let _ = writeln!(md, "| 组 | 估计器 | 恒等残差(dB) | 最优置换 | 最优残差(dB) | 差值(dB) | 恒等排名 | 恒等比次优好(dB) | 残差分布 5%..95%(dB) |");
    let _ = writeln!(md, "|---|---|---|---|---|---|---|---|---|");
    for (gname, refs) in [("sweep", &sweep_refs), ("music", &music_refs)] {
        if refs.is_empty() {
            continue;
        }
        let mut r5: Vec<(Vec<usize>, f64)> = Vec::new();
        let mut r1: Vec<(Vec<usize>, f64)> = Vec::new();
        let mut total = 0.0f64;
        for p in &perms {
            let hypot: Vec<usize> = p.iter().map(|k| LANE_PHYS[*k]).collect();
            let bs = perm_bands(refs, &hypot, &third);
            total = bs.total;
            r5.push((hypot.clone(), bs.r5));
            r1.push((hypot, bs.r1));
        }
        for (tag, rows) in [("P5", &r5), ("P1", &r1)] {
            let mut e: Vec<(Vec<usize>, f64)> = rows.to_vec();
            e.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
            let ident_res = rows
                .iter()
                .find(|(h, _)| h == &ident)
                .map(|(_, v)| *v)
                .unwrap_or(f64::NAN);
            let rank = e
                .iter()
                .position(|(h, _)| h == &ident)
                .map(|i| i + 1)
                .unwrap_or(0);
            let spread: Vec<f64> = e.iter().map(|(_, v)| db(*v, total)).collect();
            let mut best_other = f64::INFINITY;
            for (h, v) in rows.iter() {
                if h != &ident {
                    best_other = best_other.min(*v);
                }
            }
            let margin = db(best_other, total) - db(ident_res, total);
            let _ = writeln!(
                md,
                "| {} | {} | {:.2} | {:?} | {:.2} | {:+.2} | {}/{} | {:.2} | {:.2} .. {:.2} |",
                gname,
                tag,
                db(ident_res, total),
                e[0].0,
                db(e[0].1, total),
                db(e[0].1, total) - db(ident_res, total),
                rank,
                e.len(),
                margin,
                pct(&spread, 5.0),
                pct(&spread, 95.0)
            );
        }
    }
    nl(&mut md);

    if !sweep_refs.is_empty() {
        let _ = writeln!(md, "## 具名通道假设（差一格 / 顺序反转类代码错误）");
        nl(&mut md);
        let _ = writeln!(
            md,
            "| 假设 | 通道表 | P1 残差(dB) | P5 残差(dB) | P1 相对恒等(dB) |"
        );
        let _ = writeln!(md, "|---|---|---|---|---|");
        let hyps: Vec<(String, Vec<usize>)> = vec![
            ("identity".into(), ident.clone()),
            ("sub=ch4".into(), vec![0, 1, 2, 3, 4]),
            ("sub=ch5".into(), vec![0, 1, 2, 3, 5]),
            ("sub=ch6".into(), vec![0, 1, 2, 3, 6]),
            ("sub=ch8".into(), vec![0, 1, 2, 3, 8]),
            ("shift+1".into(), vec![1, 2, 3, 4, 7]),
            ("rev".into(), vec![7, 3, 2, 1, 0]),
            ("swap01".into(), vec![1, 0, 2, 3, 7]),
            ("swap23".into(), vec![0, 1, 3, 2, 7]),
            ("swap04".into(), vec![7, 1, 2, 3, 0]),
        ];
        let mut base1 = f64::NAN;
        for (name, h) in &hyps {
            let bs = perm_bands(&sweep_refs, h, &third);
            if name == "identity" {
                base1 = db(bs.r1, bs.total);
            }
            let _ = writeln!(
                md,
                "| {} | {:?} | {:.2} | {:.2} | {:+.2} |",
                name,
                h,
                db(bs.r1, bs.total),
                db(bs.r5, bs.total),
                db(bs.r1, bs.total) - base1
            );
        }
        nl(&mut md);
    }

    let _ = writeln!(md, "## 单条录音独立的置换判别（P1，1/3 倍频带求和）");
    nl(&mut md);
    let _ = writeln!(
        md,
        "| case | 恒等(dB) | 最优置换 | 最优(dB) | 差值(dB) | 恒等排名 | 恒等比次优好(dB) |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|---|");
    for cs in &cases {
        let mut rows: Vec<(Vec<usize>, f64, f64)> = Vec::new();
        for p in &perms {
            let hypot: Vec<usize> = p.iter().map(|k| LANE_PHYS[*k]).collect();
            let bs = perm_bands(&[cs], &hypot, &third);
            rows.push((hypot, bs.r1, bs.total));
        }
        rows.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        let ident_res = rows
            .iter()
            .find(|(h, _, _)| h == &ident)
            .map(|(_, v, _)| *v)
            .unwrap_or(f64::NAN);
        let total = rows[0].2;
        let rank = rows
            .iter()
            .position(|(h, _, _)| h == &ident)
            .map(|i| i + 1)
            .unwrap_or(0);
        let mut best_other = f64::INFINITY;
        for (h, v, _) in rows.iter() {
            if h != &ident {
                best_other = best_other.min(*v);
            }
        }
        let margin = db(best_other, total) - db(ident_res, total);
        let _ = writeln!(
            md,
            "| {} | {:.2} | {:?} | {:.2} | {:+.2} | {}/120 | {:.2} |",
            cs.id,
            db(ident_res, total),
            rows[0].0,
            db(rows[0].1, total),
            db(rows[0].1, total) - db(ident_res, total),
            rank,
            margin
        );
    }
    nl(&mut md);

    if sweep_refs.len() >= 2 {
        let _ = writeln!(md, "## 跨方案一致性（7 条录音在恒等假设下的 g 是否同一套）");
        nl(&mut md);
        let _ = writeln!(md, "| 带 | 条件数 | 联合残差(dB) | 各录音单独残差(dB) |");
        let _ = writeln!(md, "|---|---|---|---|");
        for band in &bands_wide() {
            let fj = fit5(&sweep_refs, &ident, band);
            let cond = cond_band(&sweep_refs, &ident, band);
            let per: Vec<String> = sweep_refs
                .iter()
                .map(|c| {
                    let f = fit5(&[c], &ident, band);
                    format!("{}={:.1}", short_id(c.id.as_str()), f.resid_db())
                })
                .collect();
            let _ = writeln!(
                md,
                "| {} | {:.2e} | {:.2} | {} |",
                band.label,
                cond,
                fj.resid_db(),
                per.join("; ")
            );
        }
        nl(&mut md);
        let _ = writeln!(
            md,
            "联合（7 条一起，每带 1 套 5 复增益）——条件数最好、最可信的一套 g："
        );
        nl(&mut md);
        let _ = writeln!(md, "| 带 | 条件数 | 残差(dB) | g1 | g2 | g3 | g4 | g5 | 相位 g1..g5 (度) | ±1sigma 最大(dB) | 共同幅度(线性) |");
        let _ = writeln!(md, "|---|---|---|---|---|---|---|---|---|---|---|");
        for band in &bands_wide() {
            let f = fit5(&sweep_refs, &ident, band);
            let cond = cond_band(&sweep_refs, &ident, band);
            let mut mags = [0.0f64; 5];
            for j in 0..NLANE {
                mags[j] = f.g[j].norm();
            }
            let lsum: f64 = mags.iter().filter(|m| **m > 0.0).map(|m| m.ln()).sum();
            let geo = (lsum / 5.0).exp();
            let smax = f
                .sigma_rel
                .iter()
                .filter(|v| v.is_finite())
                .fold(0.0f64, |a, v| a.max(20.0 * (1.0 + v).log10()));
            let ph: Vec<String> = (0..NLANE)
                .map(|j| format!("{:+.0}", wrap_deg(f.g[j].arg().to_degrees())))
                .collect();
            let _ = writeln!(
                md,
                "| {} | {:.2e} | {:.2} | {} | {} | {} | {} | {} | {} | {:.1} | {:.2e} |",
                band.label,
                cond,
                f.resid_db(),
                fmt_gdb(mags[0] / geo),
                fmt_gdb(mags[1] / geo),
                fmt_gdb(mags[2] / geo),
                fmt_gdb(mags[3] / geo),
                fmt_gdb(mags[4] / geo),
                ph.join("/"),
                smax,
                geo
            );
        }
        nl(&mut md);
    }

    if let Some(p) = &out_table {
        io::write_text(p, &md)?;
        eprintln!("写了 {}", p.display());
    }
    print!("{md}");
    Ok(())
}
