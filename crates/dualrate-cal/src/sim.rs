//! 可复现模拟多扬声器/多位置案例：直达声 + 房间低频模态 + 扬声器染色。
//!
//! 用途：为离线设计系统提供**确定性、可复现、可解释**的测试与报告案例（不依赖真实测量/设备）。
//! 默认 4.1.2：7 扬声器 × 5 位置 = 6 只卫星（L / R / SL / SR / TopL / TopR）+ 1 只 Sub，听音区中心 ±0.8 m。
//! 索引 0..6 = L, R, SL, SR, TopL, TopR, Sub；输入 i 与扬声器 i 对应。
//! 仅前 `n_hf_speakers`（默认 6）只卫星有 HF 支路；Sub 只合成低频 plant（250 Hz 低通），
//! 系统目标 T_sub = T·C_LP，无 HF 目标、不参与 HF 校准。旧 5 声道全频布局（L/R/C/SL/SR）
//! 仍可用 `SimSpec { n_speakers: 5, n_hf_speakers: 5, .. }` 兼容，但不是默认。
//!
//! ## 声学模型（在 `cfg.freqs()` 的 48 kHz 网格上直接合成复频响）
//!
//! ```text
//! H[p][s](f) = [ A_ps·dev_s(f) + Σ_k amp_k·φ_{s,k}·ψ_{p,k}·MODE_GAIN / (1 + j·Q_k·(f/f_k − f_k/f)) ]
//!              · e^{-j2π f τ_s / fs}
//! ```
//!
//! - 直达声：`A_ps = clamp(1.00·lf_gain_s·(2.5 / dist_ps), 0.36, 1.62)`（按本位置实际距离）；
//!   **传播延迟按扬声器到参考位（0 号位 = 皇帝位）的距离**：`τ_s = dist(s, 参考位)/343`，同一扬声器对所有
//!   位置用同一延迟（远场单延迟近似）。默认 4.1.2（7 扬声器 × 5 位置）参考位距离约 1.97–2.55 m（含 ±4 cm 抖动）→ 延迟约
//!   5.54–7.46 ms，均 < `target_delay = 1024` 采样（21.33 ms），余量约 13.9 ms，因果滤波器可实现。
//!   这样逐扬声器 HF 滤波器可在所有位置对齐目标相位（位置间差异由幅度、模态、染色体现）；
//!   若改用逐 (p,s) 距离延迟，多位置 HF 相位在高频不相干，单只 HF 滤波器无法同时对齐各位置。
//! - 扬声器染色 `dev_s(f) = 10^(color_db_s(f)/20)`：150 Hz 以下 0 dB；150 Hz–20 kHz 由控制点
//!   （log-f 分段线性插值）给出：平滑倾斜 + 宽带峰/谷 + 高频缓降（各扬声器不同）；各扬声器不同（约 ±3–5 dB）。
//!   典型特征：L +2.5 dB@3.2k / −2 dB tilt；R −3.0 dB@1.2k、+1.5 dB@8k；C +3.5 dB@5k、−2 dB@10k；
//!   SL −2 dB@2k、+2 dB@12k；SR +2 dB@800、−3 dB@6k。
//! - 房间模态：5 个低频模态（34.5 / 47.0 / 58.5 / 73.0 / 91.0 Hz，Q ∈ [7, 8.5]，amp ≈ 1.0–1.2，含 seed 扰动）；
//!   φ/ψ 取 ±1 模式矩阵（在扬声器间、位置间都有正负变化），使不同位置在模态频点出现相反峰谷
//!   ——多位置 MIMO 的用武之地。模态项与直达声乘同一 `e^{-j2π f τ_s / fs}` 延迟。
//! - seed 确定性：φ/ψ 与 amp 按 seed 做 ±10% 扰动，扬声器/位置坐标按 seed 做 ±4 cm 抖动（LCG）；
//!   相同 seed 逐 bit 可复现，不同 seed 仅小幅差异。
//! - 幅度保护：`|H|` 钳位到 `[0.30, 2.60]`（避免 LF 模态叠加出现深度近零）；无钳位时自然范围约 [0.02, 2.77]。
//! - 整株 plant 相对早期 0.55 版本放大 1.8×：|H| 主体 ≈ 1（直达幅度 A ∈ [0.77, 1.62]），目标仍为 0 dB，
//!   使基线（未校准）复数误差达 2–4 dB、校准后有显著改善空间；模态幅度同比放大，相对尺度不变（LF 空间差异不变）。
//!
//! 卫星按**全频有源**（30 Hz–20 kHz）模拟；Sub（索引 >= `n_hf_speakers`）只模拟低频 plant：
//! 不叠染色、模态+直达后乘 `1/sqrt(1 + (f/250)^4)`（2 阶低通幅度，无附加相移）。
//!
//! 基线（未校准，`W_LF=I`、`W_HF=I`，`|C_LP+C_HP|=1` → `|H_total|=|H|`）默认 4.1.2 的统计见 `description`（`plant_stats`，与 `metrics::evaluate_band` 同口径）。

use std::f64::consts::PI;

use anyhow::{bail, Result};
use serde::Serialize;

use crate::linalg::Cx;
use crate::model::{DualRateConfig, PlantSet, PositionPlant, TargetCurve};

/// 模拟案例尺寸与随机种子。
#[derive(Clone, Debug)]
pub struct SimSpec {
    /// 扬声器数（支持 1..=8；默认 7 = 4.1.2 的 L/R/SL/SR/TopL/TopR/Sub）。
    pub n_speakers: usize,
    /// 带 HF 支路的扬声器数（支持 0..=n_speakers；默认 6 = 前 6 只卫星；末尾为 Sub，只 LF）。
    /// 旧 5 声道全频兼容案例用 `n_speakers = 5, n_hf_speakers = 5`。
    pub n_hf_speakers: usize,
    /// 测量位置数（支持 1..=8；5 为默认布局）。
    pub n_positions: usize,
    /// 确定性种子（相同 seed 逐 bit 可复现；不同 seed 仅小幅扰动）。
    pub seed: u64,
}

impl Default for SimSpec {
    fn default() -> Self {
        Self {
            n_speakers: 7,
            n_hf_speakers: 6,
            n_positions: 5,
            seed: 20261216,
        }
    }
}

/// 单个房间模态的公开描述（含 seed 扰动后的实际耦合与幅度）。
#[derive(Clone, Debug, Serialize)]
pub struct SimMode {
    /// 模态频率（Hz）。
    pub freq_hz: f64,
    /// 模态 Q（带宽 ≈ f/Q）。
    pub q: f64,
    /// 模态幅度（共振峰处相对直达声的尺度，含 seed ±10% 扰动）。
    pub amp: f64,
    /// 扬声器耦合 φ[s]（长度 S，∈ [-1, 1]）。
    pub speaker_coupling: Vec<f64>,
    /// 位置耦合 ψ[p]（长度 P，∈ [-1, 1]）。
    pub position_coupling: Vec<f64>,
}

/// 合成案例的“真值”描述：坐标/权重/模态/染色/随机种子与可读说明。
#[derive(Clone, Debug, Serialize)]
pub struct SimTruth {
    pub seed: u64,
    /// 带 HF 支路的卫星数（前 n_hf 个扬声器）；索引 >= n_hf 为 Sub（只 LF）。
    pub n_hf_speakers: usize,
    /// 扬声器名（长度 S）。
    pub speakers: Vec<String>,
    /// 位置名（长度 P）。
    pub positions: Vec<String>,
    /// 位置权重（长度 P；与 `PositionPlant::weight` 一致）。
    pub position_weights: Vec<f64>,
    /// 模态列表（默认 5 个）。
    pub modes: Vec<SimMode>,
    /// 每只扬声器的染色控制点 `(Hz, dB)`（长度 S；与合成用插值表一致）。
    pub speaker_colorations_db: Vec<Vec<(f64, f64)>>,
    /// 可读案例说明（Markdown：参数表、公式、基线统计、假设），可直接嵌入报告。
    pub description: String,
}

// ---------------------------------------------------------------------------
// 模型常量
// ---------------------------------------------------------------------------

/// 声速（m/s）。
const SPEED_OF_SOUND_MPS: f64 = 343.0;
/// 低频模态数。
const N_MODES: usize = 5;
/// 模态频率（Hz）：34.5–91 Hz（低频驻波带），由低到高。
const MODE_FREQS_HZ: [f64; N_MODES] = [34.5, 47.0, 58.5, 73.0, 91.0];
/// 模态 Q（7–11 范围；取 7–8.5 使模态在 30–150 Hz 内有足够覆盖）。
const MODE_Q: [f64; N_MODES] = [7.5, 8.5, 7.0, 8.0, 7.5];
/// 模态幅度（= 0.63/0.58/0.65/0.55/0.61 × 1.8；与直达声 A ∈ [0.77, 1.62] 同比放大，相对尺度不变）。
/// 模态频点处出现约 +6/−14 dB 级峰谷（含下限保护）。
const MODE_AMP: [f64; N_MODES] = [1.13, 1.04, 1.17, 0.99, 1.10];
/// 模态整体增益（与 lead 公式中的 gain_w 对应；取 1.0，即 amp_k 为共振处有效幅度）。
const MODE_GAIN: f64 = 1.0;
/// 直达声参考幅度（距离 2.5 m 处）；`A = 1.00·lf_gain·(2.5/dist)`，夹在 `[0.36, 1.62]`。
/// 整株 plant 相对早期 0.55 版本放大 1.8×（|H|≈1，基线复误差 2–4 dB；目标仍 0 dB）。
const DIRECT_GAIN: f64 = 1.0;
const DIRECT_REF_DIST_M: f64 = 2.5;
const DIRECT_AMP_MIN: f64 = 0.36;
const DIRECT_AMP_MAX: f64 = 1.62;
/// Sub（只 LF）plant 的 2 阶低通幅度截止频率（Hz）；仅对 f > 参数起作用。
const SUB_LP_FC_HZ: f64 = 250.0;
/// `|H|` 下限/上限保护（避免 LF 模态叠加深度近零；同时保证 |H| 落在 0.25–2.6 左右）。
const MAG_FLOOR: f64 = 0.30;
const MAG_CEIL: f64 = 2.60;
/// 耦合/幅度/坐标的 seed 扰动幅度。
const SEED_JITTER_FRAC: f64 = 0.10;
const COORD_JITTER_M: f64 = 0.04;
/// 支持的扬声器/位置数范围。
const MIN_DIM: usize = 1;
const MAX_DIM: usize = 8;

/// 染色控制点频率网格（Hz，升序；与 5 扬声器表共用）。
const COLOR_GRID_HZ: [f64; 15] = [
    100.0, 150.0, 300.0, 500.0, 800.0, 1200.0, 2000.0, 3200.0, 5000.0, 6000.0, 8000.0, 10000.0,
    12000.0, 16000.0, 20000.0,
];

/// 5 只默认扬声器的染色控制点（dB；含各扬声器不同的高频缓降/倾斜；150 Hz 以下 0 dB）。
/// 行序：S0=L、S1=R、S2=C、S3=SL、S4=SR。
const COLOR_TABLE_DB: [[f64; 15]; 5] = [
    // L：+2.5 dB@3.2k；中频 -1 dB 左右，高频缓降
    [
        0.0, 0.0, -0.5, -1.0, -1.4, -1.7, -0.3, 2.5, 2.0, 0.3, -1.0, -2.0, -2.5, -3.7, -5.4,
    ],
    // R：−3.0 dB@1.2k，+1.5 dB@8k；800 Hz 附近 -3.9 dB，高频 -1.7…-4.2 dB
    [
        0.0, 0.0, -0.8, -2.4, -3.9, -3.0, -2.5, -0.3, 1.4, 2.0, 1.5, 1.4, 0.0, -1.7, -4.2,
    ],
    // C：+3.5 dB@5k，−2.0 dB@10k；低中频 +0.3…+1.7 dB
    [
        0.0, 0.0, 0.3, 1.0, 1.4, 1.5, 1.7, 2.7, 3.5, 3.4, -0.3, -2.0, -2.7, -3.1, -4.8,
    ],
    // SL：−2.0 dB@2k，+2.0 dB@12k；800–1200 Hz -2…-3.1 dB
    [
        0.0, 0.0, -0.3, -1.0, -2.0, -3.1, -2.0, -2.0, -0.7, 0.3, 1.4, 2.0, 2.0, 0.9, -2.0,
    ],
    // SR：+2.0 dB@800，−3.0 dB@6k；5k -3.4 dB，16–20k -3.7/-5.4 dB
    [
        0.0, 0.0, 0.7, 2.0, 2.0, 2.0, 0.3, -0.7, -3.4, -3.0, -4.8, -3.7, -3.1, -3.7, -5.4,
    ],
];

/// 5 个模态的扬声器耦合 φ[s][k]（±1 模式矩阵；5×5 默认布局）。
const PHI_BASE: [[f64; N_MODES]; 5] = [
    // L
    [1.0, 1.0, -1.0, 1.0, -1.0],
    // R
    [1.0, -1.0, -1.0, -1.0, 1.0],
    // C
    [1.0, 1.0, 1.0, -1.0, -1.0],
    // SL
    [-1.0, 1.0, 1.0, 1.0, -1.0],
    // SR
    [-1.0, -1.0, 1.0, 1.0, 1.0],
];

/// 5 个模态的位置耦合 ψ[p][k]（±1 模式矩阵；5×5 默认布局）。
const PSI_BASE: [[f64; N_MODES]; 5] = [
    // 皇帝位
    [1.0, 1.0, -1.0, 1.0, -1.0],
    // 左移 0.8m
    [1.0, -1.0, 1.0, -1.0, 1.0],
    // 右移 0.8m
    [-1.0, 1.0, 1.0, 1.0, -1.0],
    // 前移 0.6m
    [1.0, 1.0, -1.0, -1.0, 1.0],
    // 后移 0.8m
    [-1.0, -1.0, 1.0, 1.0, 1.0],
];

// ---------------------------------------------------------------------------
// 公开 API
// ---------------------------------------------------------------------------

/// 生成确定性的多扬声器/多位置模拟 plant 及其真值说明。
///
/// - 相同 `spec` 逐 bit 可复现；不同 `seed` 仅小幅扰动（φ/ψ ±10%、amp ±10%、坐标 ±4 cm）。
/// - 默认 `SimSpec::default()`（7 扬声器 × 5 位置，seed=20261216）通过 `PlantSet::validate(cfg)`；
///   直达延迟（按各扬声器到参考位 0 的距离）约 5.5–7.5 ms < `cfg.target_delay`（默认 1024 采样 = 21.33 ms）；
///   若给定配置的 `target_delay` 小于模拟布局最大直达延迟，返回错误（不静默生成不可实现案例）。
pub fn synthetic_plants(cfg: &DualRateConfig, spec: &SimSpec) -> Result<(PlantSet, SimTruth)> {
    cfg.validate()?;
    let scene = resolve_scene(spec)?;
    let n_s = scene.speakers.len();
    let n_p = scene.seats.len();
    let freqs = cfg.freqs();
    let bins = freqs.len();
    if bins < 2 {
        bail!("频率网格 bins={bins} 过小");
    }

    // 直达链路参数（距离、延迟、幅度），并校验延迟 < target_delay。
    // 延迟取各扬声器到参考位（0 号位 = 皇帝位）的距离，同一扬声器对所有位置共用（单延迟近似）。
    let ref_seat = scene.seats[0].clone();
    let mut links: Vec<Vec<(f64, f64, f64)>> = Vec::with_capacity(n_p);
    let mut max_delay_samples = 0.0f64;
    for p in 0..n_p {
        let mut row = Vec::with_capacity(n_s);
        for s in 0..n_s {
            let link = direct_link(&scene.speakers[s], &scene.seats[p], &ref_seat);
            max_delay_samples = max_delay_samples.max(link.1 * cfg.fs);
            row.push(link);
        }
        links.push(row);
    }
    if max_delay_samples >= cfg.target_delay as f64 {
        bail!(
            "模拟布局最大直达延迟 {:.2} 采样（{:.2} ms）不小于 cfg.target_delay={}（{:.2} ms）：因果 HF/LF 滤波器无法对齐目标延迟；请使用默认 target_delay（1024）或更大值",
            max_delay_samples,
            max_delay_samples / cfg.fs * 1000.0,
            cfg.target_delay,
            cfg.target_delay as f64 / cfg.fs * 1000.0
        );
    }

    // 扬声器染色：控制点 → 线性幅度（[s][k]）。Sub 系列平坦 0 dB。
    let colorations: Vec<Vec<(f64, f64)>> = (0..n_s)
        .map(|s| coloration_points(s, &scene.speakers[s].name))
        .collect();
    let n_hf = spec.n_hf_speakers;
    let dev: Vec<Vec<f64>> = colorations
        .iter()
        .map(|pts| {
            freqs
                .iter()
                .map(|&f| 10f64.powf(coloration_db(pts, f) / 20.0))
                .collect()
        })
        .collect();

    // 模态共振因子 1/(1 + j·Q·(f/f_k − f_k/f))（只与频率有关，预计算）。
    let resonance: Vec<Vec<Cx>> = (0..N_MODES)
        .map(|m| {
            let fk = MODE_FREQS_HZ[m];
            let q = MODE_Q[m];
            freqs
                .iter()
                .map(|&f| {
                    if f <= 0.0 {
                        Cx::new(0.0, 0.0)
                    } else {
                        let x = q * (f / fk - fk / f);
                        let d = 1.0 + x * x;
                        // 1/(1 + jx) = (1 − jx)/(1 + x²)
                        Cx::new(1.0 / d, -x / d)
                    }
                })
                .collect()
        })
        .collect();

    // 逐位置、逐扬声器合成 H[p][s][k]。
    let mut positions = Vec::with_capacity(n_p);
    for p in 0..n_p {
        let mut rows: Vec<Vec<Cx>> = Vec::with_capacity(n_s);
        for s in 0..n_s {
            let (_dist, tau, amp) = links[p][s];
            let mut coef = [0.0f64; N_MODES];
            for m in 0..N_MODES {
                coef[m] = MODE_GAIN * scene.amps[m] * scene.phi[s][m] * scene.psi[p][m];
            }
            let dev_s = &dev[s];
            let mut row = Vec::with_capacity(bins);
            for k in 0..bins {
                let f = freqs[k];
                let mut mre = 0.0f64;
                let mut mim = 0.0f64;
                for m in 0..N_MODES {
                    let r = resonance[m][k];
                    mre += coef[m] * r.re;
                    mim += coef[m] * r.im;
                }
                let mut v = Cx::new(amp * dev_s[k] + mre, mim);
                let mag = v.norm();
                if mag > 0.0 {
                    if mag < MAG_FLOOR {
                        v = v * (MAG_FLOOR / mag);
                    } else if mag > MAG_CEIL {
                        v = v * (MAG_CEIL / mag);
                    }
                }
                // 直达声与模态同延迟：e^{-j2π f τ}
                let phase = -2.0 * PI * f * tau;
                let rot = Cx::new(phase.cos(), phase.sin());
                let mut hv = v * rot;
                if s >= n_hf {
                    // Sub：只 LF 支路；合成 plant 乘 2 阶低通幅度（250 Hz），无染色、无 HF 内容。
                    hv = hv * sub_lowpass_mag(f);
                }
                row.push(hv);
            }
            rows.push(row);
        }
        positions.push(PositionPlant {
            name: scene.seats[p].name.clone(),
            weight: scene.seats[p].weight,
            h: rows,
        });
    }
    let plants = PlantSet {
        positions,
        n_speakers: n_s,
        n_inputs: n_s,
        n_hf_speakers: n_hf,
        freqs,
        fs: cfg.fs,
    };
    plants.validate(cfg)?;

    // 真值描述。
    let modes: Vec<SimMode> = (0..N_MODES)
        .map(|m| SimMode {
            freq_hz: MODE_FREQS_HZ[m],
            q: MODE_Q[m],
            amp: scene.amps[m],
            speaker_coupling: (0..n_s).map(|s| scene.phi[s][m]).collect(),
            position_coupling: (0..n_p).map(|p| scene.psi[p][m]).collect(),
        })
        .collect();
    let stats = plant_stats(&plants);
    let description = build_description(cfg, spec, &scene, &plants, &modes, &colorations, &stats);
    let truth = SimTruth {
        seed: spec.seed,
        n_hf_speakers: n_hf,
        speakers: scene.speakers.iter().map(|s| s.name.clone()).collect(),
        positions: scene.seats.iter().map(|s| s.name.clone()).collect(),
        position_weights: scene.seats.iter().map(|s| s.weight).collect(),
        modes,
        speaker_colorations_db: colorations,
        description,
    };
    Ok((plants, truth))
}

/// 合成平坦目标：0 dB、延迟 = `cfg.target_delay`（`T(f) = e^{-j2π f·target_delay/fs}`）。
pub fn synthetic_target(cfg: &DualRateConfig) -> TargetCurve {
    TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay)
}

// ---------------------------------------------------------------------------
// 布局、随机数与直达链路
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Speaker {
    name: String,
    x: f64,
    y: f64,
    lf_gain: f64,
}

#[derive(Clone, Debug)]
struct Seat {
    name: String,
    x: f64,
    y: f64,
    weight: f64,
}

/// 解析后的场景（含 seed 扰动后的耦合、模态幅度与坐标）。
#[derive(Clone, Debug)]
struct Scene {
    speakers: Vec<Speaker>,
    seats: Vec<Seat>,
    /// φ[s][m]（长度 S × N_MODES）。
    phi: Vec<Vec<f64>>,
    /// ψ[p][m]（长度 P × N_MODES）。
    psi: Vec<Vec<f64>>,
    /// 模态幅度 amp[m]（含 seed 扰动）。
    amps: Vec<f64>,
}

/// 简易 LCG（与 `lf_mimo` 测试同族；仅用于可复现扰动）。
struct Lcg {
    state: u64,
}

impl Lcg {
    fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }
    fn next_u64(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.state
    }
    /// [0, 1) 均匀。
    fn next_unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// 对称乘子：1 + frac·(2u − 1)（u ∈ [0,1)）。
    fn jitter(&mut self, frac: f64) -> f64 {
        1.0 + frac * (2.0 * self.next_unit() - 1.0)
    }
    /// [−1, 1] 均匀。
    fn next_signed(&mut self) -> f64 {
        2.0 * self.next_unit() - 1.0
    }
}

fn speaker(name: &str, x: f64, y: f64, lf_gain: f64) -> Speaker {
    Speaker {
        name: name.to_string(),
        x,
        y,
        lf_gain,
    }
}

fn seat(name: &str, x: f64, y: f64, weight: f64) -> Seat {
    Seat {
        name: name.to_string(),
        x,
        y,
        weight,
    }
}

/// 扬声器布局（米）。
/// - 旧 5 声道全频兼容：L(-1.8,1.8)、R(1.8,1.8)、C(0,2.2)、SL(-1.7,-1.0)、SR(1.7,-1.0)；
/// - 4.1.2 默认 7 声道：索引 0..6 = L, R, SL, SR, TopL, TopR, Sub；
///   L(-1.8,1.8)、R(1.8,1.8)、SL(-1.7,-1.0)、SR(1.7,-1.0)、TopL(-1.3,0.8)、TopR(1.3,0.8)、Sub(0,-1.5)。
///   其他 n（1..=8）为确定性扩展布局（仅用于形状/边界测试）。
fn speaker_layout(n: usize) -> Vec<Speaker> {
    match n {
        1 => vec![speaker("C", 0.0, 2.2, 1.0)],
        2 => vec![speaker("L", -1.8, 1.8, 1.0), speaker("R", 1.8, 1.8, 1.0)],
        3 => vec![
            speaker("L", -1.8, 1.8, 1.0),
            speaker("C", 0.0, 2.2, 1.05),
            speaker("R", 1.8, 1.8, 1.0),
        ],
        4 => vec![
            speaker("L", -1.8, 1.8, 1.0),
            speaker("R", 1.8, 1.8, 1.0),
            speaker("SL", -1.7, -1.0, 0.94),
            speaker("SR", 1.7, -1.0, 0.94),
        ],
        5 => vec![
            speaker("L", -1.8, 1.8, 1.0),
            speaker("R", 1.8, 1.8, 1.0),
            speaker("C", 0.0, 2.2, 1.05),
            speaker("SL", -1.7, -1.0, 0.94),
            speaker("SR", 1.7, -1.0, 0.94),
        ],
        6 => vec![
            speaker("L", -1.8, 1.8, 1.0),
            speaker("R", 1.8, 1.8, 1.0),
            speaker("SL", -1.7, -1.0, 0.94),
            speaker("SR", 1.7, -1.0, 0.94),
            speaker("TopL", -1.3, 0.8, 0.96),
            speaker("TopR", 1.3, 0.8, 0.96),
        ],
        7 => {
            let mut v = speaker_layout(6);
            v.push(speaker("Sub", 0.0, -1.5, 0.94));
            v
        }
        8 => {
            let mut v = speaker_layout(7);
            v.push(speaker("Sub2", 0.0, -2.2, 0.94));
            v
        }
        _ => unreachable!("resolve_scene 已校验 n_speakers 在 1..=8"),
    }
}

/// 默认 5 位置：皇帝位 (0,0) 权重 1.0；左移 0.8m (-0.8,0) 0.7；右移 0.8m (0.8,0) 0.7；
/// 前移 0.6m (0,0.6) 0.6；后移 0.8m (0,-0.8) 0.6（米）。
fn seat_layout(n: usize) -> Vec<Seat> {
    match n {
        1 => vec![seat("皇帝位", 0.0, 0.0, 1.0)],
        2 => {
            let mut v = seat_layout(1);
            v.push(seat("左移 0.8m", -0.8, 0.0, 0.7));
            v
        }
        3 => {
            let mut v = seat_layout(2);
            v.push(seat("右移 0.8m", 0.8, 0.0, 0.7));
            v
        }
        4 => {
            let mut v = seat_layout(3);
            v.push(seat("后移 0.8m", 0.0, -0.8, 0.6));
            v
        }
        5 => vec![
            seat("皇帝位", 0.0, 0.0, 1.0),
            seat("左移 0.8m", -0.8, 0.0, 0.7),
            seat("右移 0.8m", 0.8, 0.0, 0.7),
            seat("前移 0.6m", 0.0, 0.6, 0.6),
            seat("后移 0.8m", 0.0, -0.8, 0.6),
        ],
        6 => {
            let mut v = seat_layout(5);
            v.push(seat("后移 1.4m", 0.0, -1.4, 0.5));
            v
        }
        7 => {
            let mut v = seat_layout(5);
            v.push(seat("左后移 0.8m", -0.8, -0.8, 0.5));
            v.push(seat("右后移 0.8m", 0.8, -0.8, 0.5));
            v
        }
        8 => {
            let mut v = seat_layout(7);
            v.push(seat("前移 1.2m", 0.0, 1.2, 0.5));
            v
        }
        _ => unreachable!("resolve_scene 已校验 n_positions 在 1..=8"),
    }
}

/// i ≥ 5 时的确定性耦合公式（S > 5 或 P > 5 的扩展行）：输出 ∈ [−1, 1] 且随 k 变化。
fn generic_coupling(i: usize, k: usize) -> f64 {
    let v = (((i + 1) * 3 + k * 5 + 1) % 7) as f64 - 3.0;
    v / 3.0
}

/// 基础 φ 行：按扬声器名映射旧 5×5 表（L/R/C/SL/SR），其余（TopL/TopR/Sub）公式扩展。
fn base_phi(s: usize, name: &str) -> [f64; N_MODES] {
    let row = match name {
        "L" => Some(0usize),
        "R" => Some(1),
        "C" => Some(2),
        "SL" => Some(3),
        "SR" => Some(4),
        _ => None,
    };
    if let Some(r) = row {
        PHI_BASE[r]
    } else {
        let mut out = [0.0; N_MODES];
        for (k, v) in out.iter_mut().enumerate() {
            *v = generic_coupling(s, k);
        }
        out
    }
}

/// 基础 ψ 行（p < 5 用 5×5 表；否则公式扩展）。
fn base_psi(p: usize) -> [f64; N_MODES] {
    if p < 5 {
        PSI_BASE[p]
    } else {
        let mut out = [0.0; N_MODES];
        for (k, v) in out.iter_mut().enumerate() {
            *v = generic_coupling(p, k);
        }
        out
    }
}

/// 按 spec 解析场景：校验维度；按固定顺序消耗 LCG（φ → ψ → amp → 扬声器坐标 → 位置坐标）。
fn resolve_scene(spec: &SimSpec) -> Result<Scene> {
    if spec.n_speakers < MIN_DIM || spec.n_speakers > MAX_DIM {
        bail!(
            "SimSpec.n_speakers={} 超出支持范围 {}..={}",
            spec.n_speakers,
            MIN_DIM,
            MAX_DIM
        );
    }
    if spec.n_positions < MIN_DIM || spec.n_positions > MAX_DIM {
        bail!(
            "SimSpec.n_positions={} 超出支持范围 {}..={}",
            spec.n_positions,
            MIN_DIM,
            MAX_DIM
        );
    }
    if spec.n_hf_speakers > spec.n_speakers {
        bail!(
            "SimSpec.n_hf_speakers={} 不能超过 n_speakers={}",
            spec.n_hf_speakers,
            spec.n_speakers
        );
    }
    let layout_names = speaker_layout(spec.n_speakers);
    let mut rng = Lcg::new(spec.seed);
    let mut phi = Vec::with_capacity(spec.n_speakers);
    for s in 0..spec.n_speakers {
        let base = base_phi(s, &layout_names[s].name);
        let row: Vec<f64> = (0..N_MODES)
            .map(|k| (base[k] * rng.jitter(SEED_JITTER_FRAC)).clamp(-1.0, 1.0))
            .collect();
        phi.push(row);
    }
    let mut psi = Vec::with_capacity(spec.n_positions);
    for p in 0..spec.n_positions {
        let base = base_psi(p);
        let row: Vec<f64> = (0..N_MODES)
            .map(|k| (base[k] * rng.jitter(SEED_JITTER_FRAC)).clamp(-1.0, 1.0))
            .collect();
        psi.push(row);
    }
    let amps: Vec<f64> = (0..N_MODES)
        .map(|m| MODE_AMP[m] * rng.jitter(SEED_JITTER_FRAC))
        .collect();
    let mut speakers = speaker_layout(spec.n_speakers);
    for sp in &mut speakers {
        sp.x += COORD_JITTER_M * rng.next_signed();
        sp.y += COORD_JITTER_M * rng.next_signed();
    }
    let mut seats = seat_layout(spec.n_positions);
    for st in &mut seats {
        st.x += COORD_JITTER_M * rng.next_signed();
        st.y += COORD_JITTER_M * rng.next_signed();
    }
    Ok(Scene {
        speakers,
        seats,
        phi,
        psi,
        amps,
    })
}

/// 直达链路：返回 `(dist_m, tau_s, A)`。
///
/// `dist_m` 与直达幅度 `A` 按**本位置**到扬声器的实际距离；`tau_s` 取扬声器到**参考位**
/// （`ref_seat`，0 号位 = 皇帝位）的距离 —— 同一扬声器对所有位置使用同一传播延迟（远场单延迟近似），
/// 使逐扬声器 HF 滤波器可在所有位置对齐目标相位；位置间差异由幅度 A_ps、模态 ψ 与染色体现。
/// Sub 低通幅度：`1/sqrt(1 + (f/fc)^4)`（2 阶 Butterworth 幅度，无附加相移）。
fn sub_lowpass_mag(f: f64) -> f64 {
    let x = (f / SUB_LP_FC_HZ).powi(2);
    1.0 / (1.0 + x * x).sqrt()
}

fn direct_link(sp: &Speaker, seat: &Seat, ref_seat: &Seat) -> (f64, f64, f64) {
    let dx = sp.x - seat.x;
    let dy = sp.y - seat.y;
    let dist = (dx * dx + dy * dy).sqrt().max(0.5);
    let rx = sp.x - ref_seat.x;
    let ry = sp.y - ref_seat.y;
    let ref_dist = (rx * rx + ry * ry).sqrt().max(0.5);
    let tau = ref_dist / SPEED_OF_SOUND_MPS;
    let amp = (DIRECT_GAIN * sp.lf_gain * (DIRECT_REF_DIST_M / dist))
        .clamp(DIRECT_AMP_MIN, DIRECT_AMP_MAX);
    (dist, tau, amp)
}

// ---------------------------------------------------------------------------
// 扬声器染色
// ---------------------------------------------------------------------------

/// 泛型染色（仅 s ≥ 5 的扩展扬声器）：倾斜 + 宽带峰 + 宽带谷 + 共同高频缓降，150 Hz 以下 0 dB。
fn generic_coloration_db(s: usize, f: f64) -> f64 {
    if f <= 150.0 {
        return 0.0;
    }
    let tilt = -2.2 + ((s * 3) % 5) as f64 * 0.6;
    let f_peak = 600.0 * 2f64.powf(((s * 2) % 6) as f64 * 0.5);
    let g_peak = 1.5 + ((s * 7) % 4) as f64 * 0.5;
    let f_dip = 1500.0 * 2f64.powf(((s * 3 + 1) % 5) as f64 * 0.5);
    let g_dip = -(1.0 + ((s * 5 + 2) % 4) as f64 * 0.5);
    let ramp = (f / 150.0).log2() / (16000.0f64 / 150.0).log2();
    let mut db = tilt * ramp.clamp(0.0, 1.0);
    db += g_peak * (-0.5 * ((f / f_peak).log2() / 0.55).powi(2)).exp();
    db += g_dip * (-0.5 * ((f / f_dip).log2() / 0.45).powi(2)).exp();
    db -= 0.8 * (f / 2000.0).log2().max(0.0).min(3.0);
    db.clamp(-5.5, 4.5)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// 第 s 只扬声器的染色控制点 `(Hz, dB)`（升序；150 Hz 以下 0 dB）。
/// 按名称映射旧 5 声道表（L/R/C/SL/SR）；Sub 系列平坦 0 dB（只走 LF）；
/// 其余卫星（TopL/TopR 等）用确定性泛型染色。
fn coloration_points(s: usize, name: &str) -> Vec<(f64, f64)> {
    let row = match name {
        "L" => Some(0usize),
        "R" => Some(1),
        "C" => Some(2),
        "SL" => Some(3),
        "SR" => Some(4),
        _ => None,
    };
    if let Some(r) = row {
        return COLOR_GRID_HZ
            .iter()
            .zip(COLOR_TABLE_DB[r].iter())
            .map(|(&f, &db)| (f, db))
            .collect();
    }
    if name.starts_with("Sub") || name.starts_with("SUB") {
        return COLOR_GRID_HZ.iter().map(|&f| (f, 0.0)).collect();
    }
    COLOR_GRID_HZ
        .iter()
        .map(|&f| (f, round1(generic_coloration_db(s, f))))
        .collect()
}

/// 在 log-f 上对控制点分段线性插值（端点外平延）；f ≤ 0 视为 0 dB。
fn coloration_db(points: &[(f64, f64)], f: f64) -> f64 {
    if f <= 0.0 || points.is_empty() {
        return 0.0;
    }
    let n = points.len();
    if f <= points[0].0 {
        return points[0].1;
    }
    if f >= points[n - 1].0 {
        return points[n - 1].1;
    }
    for i in 0..n - 1 {
        let (f0, d0) = points[i];
        let (f1, d1) = points[i + 1];
        if f >= f0 && f <= f1 {
            let t = (f.ln() - f0.ln()) / (f1.ln() - f0.ln());
            return d0 + t * (d1 - d0);
        }
    }
    points[n - 1].1
}

// ---------------------------------------------------------------------------
// 基线统计与说明文本
// ---------------------------------------------------------------------------

/// 由生成的 plant 直接计算的基线统计（与 `metrics::evaluate_band` 同口径）。
#[derive(Clone, Copy, Debug, Default)]
struct PlantStats {
    /// 30–150 Hz 跨位置加权幅度 std（dB）的均值（每个频点、每只扬声器）。
    lf_spatial_std_db: f64,
    /// HF 300 Hz–16 kHz 相对 0 dB 的平均 |幅度偏差|（dB）。
    hf_mean_abs_dev_db: f64,
    /// HF 频点跨扬声器（先对位置加权平均）幅度 std 的均值/最大值（dB）。
    hf_cross_speaker_std_mean_db: f64,
    hf_cross_speaker_std_max_db: f64,
    /// 30–150 Hz 的 |H| 范围。
    lf_mag_min: f64,
    lf_mag_max: f64,
    /// 全频带 |H| 范围。
    mag_min: f64,
    mag_max: f64,
}

fn plant_stats(plants: &PlantSet) -> PlantStats {
    let freqs = &plants.freqs;
    let bins = freqs.len();
    let n_p = plants.n_positions();
    let n_s = plants.n_speakers;
    let n_hf = plants.n_hf_speakers;
    let pw = plants.position_weights();
    let mut st = PlantStats {
        lf_mag_min: f64::INFINITY,
        lf_mag_max: f64::NEG_INFINITY,
        mag_min: f64::INFINITY,
        mag_max: f64::NEG_INFINITY,
        ..Default::default()
    };
    let mut lf_sd_sum = 0.0f64;
    let mut lf_sd_cnt = 0usize;
    let mut hf_abs_sum = 0.0f64;
    let mut hf_abs_cnt = 0usize;
    let mut hf_spread_sum = 0.0f64;
    let mut hf_spread_cnt = 0usize;
    for k in 0..bins {
        let f = freqs[k];
        let in_lf = (30.0..=150.0).contains(&f);
        let in_hf = (300.0..=16_000.0).contains(&f);
        if in_lf {
            for s in 0..n_s {
                let mut mean = 0.0f64;
                for p in 0..n_p {
                    mean += pw[p] * 20.0 * plants.positions[p].h[s][k].norm().max(1e-12).log10();
                }
                let mut var = 0.0f64;
                for p in 0..n_p {
                    let d = 20.0 * plants.positions[p].h[s][k].norm().max(1e-12).log10() - mean;
                    var += pw[p] * d * d;
                }
                lf_sd_sum += var.sqrt();
                lf_sd_cnt += 1;
            }
        }
        if in_hf {
            // HF 统计只看前 n_hf 只卫星；Sub 只 LF，不进入 HF 统计。
            let mut spk_db = Vec::with_capacity(n_hf);
            for s in 0..n_hf {
                let mut m = 0.0f64;
                for p in 0..n_p {
                    m += pw[p] * 20.0 * plants.positions[p].h[s][k].norm().max(1e-12).log10();
                }
                spk_db.push(m);
            }
            for p in 0..n_p {
                for s in 0..n_hf {
                    let mag = plants.positions[p].h[s][k].norm();
                    hf_abs_sum += (20.0 * mag.max(1e-12).log10()).abs();
                    hf_abs_cnt += 1;
                }
            }
            let mean = spk_db.iter().sum::<f64>() / n_hf.max(1) as f64;
            let var =
                spk_db.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n_hf.max(1) as f64;
            let sd = var.sqrt();
            hf_spread_sum += sd;
            hf_spread_cnt += 1;
            if sd > st.hf_cross_speaker_std_max_db {
                st.hf_cross_speaker_std_max_db = sd;
            }
        }
        for p in 0..n_p {
            for s in 0..n_s {
                let mag = plants.positions[p].h[s][k].norm();
                if mag < st.mag_min {
                    st.mag_min = mag;
                }
                if mag > st.mag_max {
                    st.mag_max = mag;
                }
                if in_lf {
                    if mag < st.lf_mag_min {
                        st.lf_mag_min = mag;
                    }
                    if mag > st.lf_mag_max {
                        st.lf_mag_max = mag;
                    }
                }
            }
        }
    }
    st.lf_spatial_std_db = if lf_sd_cnt > 0 {
        lf_sd_sum / lf_sd_cnt as f64
    } else {
        0.0
    };
    st.hf_mean_abs_dev_db = if hf_abs_cnt > 0 {
        hf_abs_sum / hf_abs_cnt as f64
    } else {
        0.0
    };
    st.hf_cross_speaker_std_mean_db = if hf_spread_cnt > 0 {
        hf_spread_sum / hf_spread_cnt as f64
    } else {
        0.0
    };
    st
}

fn build_description(
    cfg: &DualRateConfig,
    spec: &SimSpec,
    scene: &Scene,
    plants: &PlantSet,
    modes: &[SimMode],
    colorations: &[Vec<(f64, f64)>],
    stats: &PlantStats,
) -> String {
    let n_s = scene.speakers.len();
    let n_p = scene.seats.len();
    let n_hf = spec.n_hf_speakers;
    let bins = plants.freqs.len();
    let df = cfg.fs / cfg.nfft as f64;
    let target_ms = cfg.target_delay as f64 / cfg.fs * 1000.0;
    let mut out = String::new();
    let mut ln = |s: &str| {
        out.push_str(s);
        out.push_str("\n");
    };
    ln("# 可复现模拟案例（合成声学 plant，非实测）");
    ln("");
    ln(&format!(
        "- 生成：`sim::synthetic_plants(cfg, SimSpec {{ n_speakers: {n_s}, n_hf_speakers: {n_hf}, n_positions: {n_p}, seed: {} }})`；相同 seed 逐 bit 可复现，不同 seed 仅小幅扰动。",
        spec.seed
    ));
    ln(&format!(
        "- 网格：fs = {:.0} Hz，nfft = {}，bins = {bins}，Δf = {:.4} Hz；分频 LR4 @ {:.1} Hz（{}× 降采样，浮点设计网格）；`target_delay` = {} 采样（{:.3} ms）。",
        cfg.fs, cfg.nfft, df, cfg.fc_hz, cfg.lf_factor, cfg.target_delay, target_ms
    ));
    ln("- 目标曲线（`synthetic_target`）：所有 bin 平坦 0 dB，`T(f) = e^{-j2π f·target_delay/fs}`。");
    ln("- 幅度标度：整株 plant 相对早期 0.55 版本放大 1.8×（|H| 主体 ≈ 1、目标仍 0 dB；模态幅度同比放大，相对尺度不变）；基线复误差因此更显著。");
    ln(&format!(
        "- 拓扑（4.1.2）：{n_s} 个扬声器 = 前 {n_hf} 只卫星（全频有源 30 Hz–20 kHz，带 HF 支路）+ {} 路低音炮 Sub（索引 >= {n_hf}，只合成 250 Hz 低通 LF plant；无 HF 支路、无 HF 目标）。输入 i 与扬声器 i 对应。",
        n_s.saturating_sub(n_hf)
    ));
    ln("");
    ln("## 扬声器（坐标为 seed 抖动后的实际值，米）");
    ln("");
    ln("| # | 名称 | 角色 | x (m) | y (m) | LF 增益 | 距离范围 (m) | 传播延迟 (ms，到参考位) | 直达幅度 A 范围 |");
    ln("|---:|---|---|---:|---:|---:|---|---|---|");
    let mut dist_min = f64::INFINITY;
    let mut dist_max = f64::NEG_INFINITY;
    let mut tau_min = f64::INFINITY;
    let mut tau_max = f64::NEG_INFINITY;
    let mut amp_min = f64::INFINITY;
    let mut amp_max = f64::NEG_INFINITY;
    for (s, sp) in scene.speakers.iter().enumerate() {
        let (mut d0, mut d1) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut t0, mut t1) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut a0, mut a1) = (f64::INFINITY, f64::NEG_INFINITY);
        for st in &scene.seats {
            let (d, tau, a) = direct_link(sp, st, &scene.seats[0]);
            d0 = d0.min(d);
            d1 = d1.max(d);
            t0 = t0.min(tau * 1000.0);
            t1 = t1.max(tau * 1000.0);
            a0 = a0.min(a);
            a1 = a1.max(a);
        }
        dist_min = dist_min.min(d0);
        dist_max = dist_max.max(d1);
        tau_min = tau_min.min(t0);
        tau_max = tau_max.max(t1);
        amp_min = amp_min.min(a0);
        amp_max = amp_max.max(a1);
        let _ = t1;
        let role = if s < n_hf {
            "卫星（HF+LF）"
        } else {
            "Sub（仅 LF）"
        };
        ln(&format!(
            "| {s} | {} | {role} | {:.2} | {:.2} | {:.2} | {:.2}–{:.2} | {:.2} | {:.2}–{:.2} |",
            sp.name, sp.x, sp.y, sp.lf_gain, d0, d1, t0, a0, a1
        ));
    }
    ln("");
    ln("## 位置");
    ln("");
    ln("| # | 名称 | x (m) | y (m) | 权重 |");
    ln("|---:|---|---:|---:|---:|");
    for (p, st) in scene.seats.iter().enumerate() {
        ln(&format!(
            "| {p} | {} | {:.2} | {:.2} | {:.2} |",
            st.name, st.x, st.y, st.weight
        ));
    }
    ln("");
    ln("## 直达声与延迟");
    ln("");
    let ref_name = &scene.seats[0].name;
    ln(&format!(
        "- 直达幅度（按各位置实际距离）：`A_ps = clamp(1.00 · lf_gain_s · 2.5 / dist_ps, 0.36, 1.62)`；位置距离 {:.2}–{:.2} m → A ∈ [{:.2}, {:.2}]。",
        dist_min, dist_max, amp_min, amp_max
    ));
    ln(&format!(
        "- 传播延迟（按扬声器到参考位「{}」的距离，同一扬声器对所有位置相同）：{:.2}–{:.2} ms（{:.0}–{:.0} 采样 @ {:.0} Hz）；最大 {:.0} 采样 < `target_delay` = {} 采样（余量 {:.2} ms），因果 HF FIR / LF FIR 可对齐目标延迟。",
        ref_name,
        tau_min, tau_max, tau_min * cfg.fs / 1000.0, tau_max * cfg.fs / 1000.0, cfg.fs,
        tau_max * cfg.fs / 1000.0, cfg.target_delay, target_ms - tau_max
    ));
    ln("- 直达声 = `A_ps · dev_s(f) · e^{-j2π f τ_s}`；模态项乘同一 `e^{-j2π f τ_s}`（简化：模态与直达声同延迟传播）。相位按参考位对齐（远场单延迟近似）；位置间差异由幅度 A_ps、模态耦合 ψ_{p,k} 与染色体现。");
    ln("");
    ln("## 房间模态（5 个低频模态；`MODE_GAIN = 1.0`）");
    ln("");
    ln("模态项：`amp_k · φ_{s,k} · ψ_{p,k} · 1/(1 + j·Q_k·(f/f_k − f_k/f)) · e^{-j2π f τ_s}`。φ/ψ 与 amp 含 seed ±10% 扰动；φ/ψ 已钳位到 [−1, 1]。");
    ln("");
    ln("| k | f_k (Hz) | Q_k | amp_k | φ（按扬声器序） | ψ（按位置序） |");
    ln("|---:|---:|---:|---:|---|---|");
    for (m, md) in modes.iter().enumerate() {
        let phi_s: Vec<String> = md
            .speaker_coupling
            .iter()
            .map(|v| format!("{v:+.2}"))
            .collect();
        let psi_s: Vec<String> = md
            .position_coupling
            .iter()
            .map(|v| format!("{v:+.2}"))
            .collect();
        ln(&format!(
            "| {m} | {:.1} | {:.1} | {:.3} | [{}] | [{}] |",
            md.freq_hz,
            md.q,
            md.amp,
            phi_s.join(", "),
            psi_s.join(", ")
        ));
    }
    ln("");
    ln("设计特征：φ 与 ψ 在扬声器间、位置间都有正负变化（±1 模式矩阵），因此不同位置在模态频点出现相反峰谷——这是多位置 LF MIMO 要处理的空间差异来源。");
    ln("");
    ln("## 扬声器染色（dB 控制点；log-f 分段线性插值；150 Hz 以下 0 dB）");
    ln("");
    let header: Vec<String> = (0..n_s)
        .map(|s| format!("{} (#{s})", scene.speakers[s].name))
        .collect();
    ln(&format!("| f (Hz) | {} |", header.join(" | ")));
    let sep: Vec<&str> = (0..n_s).map(|_| "---:").collect();
    ln(&format!("|---:|{}|", sep.join("|")));
    for (i, f) in COLOR_GRID_HZ.iter().enumerate() {
        let row: Vec<String> = colorations
            .iter()
            .map(|pts| format!("{:+.1}", pts[i].1))
            .collect();
        ln(&format!("| {:.0} | {} |", f, row.join(" | ")));
    }
    ln("");
    if n_s == 5 && n_hf == 5 {
        ln("标称特征（旧 5 声道全频兼容布局）：L +2.5 dB@3.2k；R −3.0 dB@1.2k、+1.5 dB@8k；C +3.5 dB@5k、−2 dB@10k；SL −2 dB@2k、+2 dB@12k；SR +2 dB@800、−3 dB@6k；各扬声器另含高频缓降（详见上表）。");
    } else {
        ln(&format!("染色：按扬声器名映射旧 5 声道表（L/R/C/SL/SR）；TopL/TopR 等其余卫星用确定性公式（倾斜 + 宽带峰/谷 + 高频缓降）生成；Sub（索引 >= {n_hf}）平坦 0 dB，只合成低频 plant（250 Hz 2 阶低通）。"));
    }
    ln("");
    ln("## 合成公式与随机性");
    ln("");
    ln("```text");
    ln("H[p][s](f) = [ A_ps·dev_s(f) + Σ_k amp_k·φ_{s,k}·ψ_{p,k}·MODE_GAIN/(1 + j·Q_k·(f/f_k − f_k/f)) ] · e^{-j2π f τ_s}");
    ln("```");
    ln("- Sub（s >= n_hf）另乘 2 阶低通幅度 `1/sqrt(1+(f/250)^4)`（无附加相移）；只走 LF 支路，系统目标 `T_sub = T·C_LP`，HF 目标为 0。");
    ln(&format!(
        "- 随机性：LCG(seed = {})，按固定顺序消耗：φ 每项 ±{:.0}% → ψ 每项 ±{:.0}% → amp 每项 ±{:.0}% → 扬声器坐标 ±{:.2} m → 位置坐标 ±{:.2} m。",
        spec.seed,
        SEED_JITTER_FRAC * 100.0,
        SEED_JITTER_FRAC * 100.0,
        SEED_JITTER_FRAC * 100.0,
        COORD_JITTER_M,
        COORD_JITTER_M
    ));
    ln(&format!(
        "- 幅度保护：`|H|` 钳位到 [{:.2}, {:.2}]（避免 LF 模态叠加深度近零）；本 seed 全频 |H| ∈ [{:.2}, {:.2}]，30–150 Hz |H| ∈ [{:.2}, {:.2}]。",
        MAG_FLOOR, MAG_CEIL, stats.mag_min, stats.mag_max, stats.lf_mag_min, stats.lf_mag_max
    ));
    ln("");
    ln("## 基线统计（未校准：W_LF = I、W_HF = I，`|C_LP + C_HP| = 1` ⇒ `|H_total| = |H|`）");
    ln("");
    ln(&format!(
        "- 30–150 Hz 跨位置加权幅度 std 均值：{:.2} dB（与 `metrics::evaluate_band` 的 `spatial_std_mean_db` 同口径）；",
        stats.lf_spatial_std_db
    ));
    ln(&format!(
        "- 卫星 HF 300 Hz–16 kHz 相对 0 dB 的平均 |幅度偏差|：{:.2} dB；",
        stats.hf_mean_abs_dev_db
    ));
    ln(&format!(
        "- 卫星 HF 300 Hz–16 kHz 跨扬声器幅度 std（每频点先对位置加权平均）：均值 {:.2} dB、最大 {:.2} dB（扬声器染色差异 → HF 校准的改进空间）。",
        stats.hf_cross_speaker_std_mean_db, stats.hf_cross_speaker_std_max_db
    ));
    ln("");
    ln("> 说明：以上统计直接由本函数生成的 `H` 计算（合成真值的解析统计，**不是实测**）；未在真实房间/设备上验证。");
    out
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crossover::Crossover;
    use crate::metrics::evaluate_band;
    use crate::model::{split_targets, total_response, HfSolution, LfSolution};

    fn baseline_total(cfg: &DualRateConfig, plants: &PlantSet) -> crate::model::TotalResponse {
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let lf = LfSolution::identity(cfg, plants.n_speakers, plants.n_inputs);
        let hf = HfSolution::identity(cfg, plants.n_hf_speakers);
        total_response(plants, &lf, &hf, &xover, cfg).expect("baseline total_response")
    }

    #[test]
    fn default_case_is_valid_dims_and_deterministic() {
        let cfg = DualRateConfig::default();
        let spec = SimSpec::default();
        assert_eq!(
            (
                spec.n_speakers,
                spec.n_hf_speakers,
                spec.n_positions,
                spec.seed
            ),
            (7, 6, 5, 20261216)
        );
        let (plants_a, truth_a) = synthetic_plants(&cfg, &spec).expect("synthetic_plants");
        let (plants_b, truth_b) = synthetic_plants(&cfg, &spec).expect("synthetic_plants again");
        plants_a.validate(&cfg).expect("PlantSet::validate");
        // 维度
        assert_eq!(plants_a.n_speakers, 7);
        assert_eq!(plants_a.n_inputs, 7);
        assert_eq!(plants_a.n_hf_speakers, 6);
        assert_eq!(plants_a.n_positions(), 5);
        assert_eq!(truth_a.n_hf_speakers, 6);
        assert_eq!(plants_a.bins(), cfg.bins());
        assert_eq!(plants_a.bins(), 8193);
        assert_eq!(plants_a.fs, cfg.fs);
        assert_eq!(
            truth_a.speakers,
            vec!["L", "R", "SL", "SR", "TopL", "TopR", "Sub"]
        );
        assert_eq!(
            truth_a.positions,
            vec!["皇帝位", "左移 0.8m", "右移 0.8m", "前移 0.6m", "后移 0.8m"]
        );
        assert_eq!(truth_a.position_weights, vec![1.0, 0.7, 0.7, 0.6, 0.6]);
        assert_eq!(truth_a.modes.len(), N_MODES);
        assert_eq!(truth_a.speaker_colorations_db.len(), 7);
        for (s, md) in truth_a.modes.iter().enumerate() {
            let _ = s;
            assert_eq!(md.speaker_coupling.len(), 7);
            assert_eq!(md.position_coupling.len(), 5);
            assert!(md.speaker_coupling.iter().all(|v| (-1.0..=1.0).contains(v)));
            assert!(md
                .position_coupling
                .iter()
                .all(|v| (-1.0..=1.0).contains(v)));
            assert!(md.q >= 7.0 && md.q <= 11.0, "Q={}", md.q);
        }
        // 同一 seed：逐 bit 相同
        for p in 0..5 {
            assert_eq!(plants_a.positions[p].name, plants_b.positions[p].name);
            assert_eq!(plants_a.positions[p].weight, plants_b.positions[p].weight);
            for s in 0..7 {
                for k in 0..cfg.bins() {
                    let ha = plants_a.positions[p].h[s][k];
                    let hb = plants_b.positions[p].h[s][k];
                    assert_eq!(ha.re.to_bits(), hb.re.to_bits(), "re p={p} s={s} k={k}");
                    assert_eq!(ha.im.to_bits(), hb.im.to_bits(), "im p={p} s={s} k={k}");
                }
            }
        }
        assert_eq!(
            serde_json::to_string(&truth_a).unwrap(),
            serde_json::to_string(&truth_b).unwrap(),
            "SimTruth 序列化应逐 bit 相同"
        );
        assert_eq!(truth_a.description, truth_b.description);
        // 说明文本包含关键参数与表格
        for needle in [
            "可复现模拟案例",
            "20261216",
            "皇帝位",
            "左移 0.8m",
            "后移 0.8m",
            "34.5",
            "91.0",
            "target_delay",
            "1024",
            "+2.5",
            "-3.0",
            "30–150 Hz",
            "300 Hz–16 kHz",
        ] {
            assert!(
                truth_a.description.contains(needle),
                "description 缺少 {needle:?}"
            );
        }
    }

    #[test]
    fn synthetic_target_is_flat_at_target_delay() {
        let cfg = DualRateConfig::default();
        let target = synthetic_target(&cfg);
        assert_eq!(target.gain_db.len(), cfg.bins());
        assert_eq!(target.delay_samples, cfg.target_delay);
        assert!(target.gain_db.iter().all(|g| *g == 0.0));
        let freqs = cfg.freqs();
        let tc = target.complex(&cfg);
        for &k in &[0usize, 100, 1000, 4000, 8192] {
            assert!((tc[k].norm() - 1.0).abs() < 1e-12, "k={k}");
            let want = -2.0 * PI * freqs[k] * cfg.target_delay as f64 / cfg.fs;
            let d = (tc[k].arg() - want).abs();
            let d = d.min(2.0 * PI - d);
            assert!(d < 1e-9, "phase k={k}: {d}");
        }
    }

    #[test]
    fn baseline_lf_spatial_variation_hf_coloration_and_delay() {
        let cfg = DualRateConfig::default();
        let spec = SimSpec::default();
        let (plants, truth) = synthetic_plants(&cfg, &spec).expect("synthetic_plants");
        let target = synthetic_target(&cfg);
        // --- 延迟：按扬声器到参考位（皇帝位）的距离；全部 < 15 ms 且 < target_delay（余量 >= 6 ms）---
        let scene = resolve_scene(&spec).expect("scene");
        let ref_seat = &scene.seats[0];
        let mut tau_min = f64::INFINITY;
        let mut tau_max = 0.0f64;
        for s in 0..scene.speakers.len() {
            let mut tau_s: Option<f64> = None;
            for st in &scene.seats {
                let (dist, tau, amp) = direct_link(&scene.speakers[s], st, ref_seat);
                // Top 卫星靠近侧移座位、Sub 靠近后移座位（~0.7 m）；所有距离须 >0.5 m 且 <3.4 m。
                assert!(dist > 0.5 && dist < 3.4, "dist={dist}");
                assert!(amp >= 0.35 && amp <= 1.63, "A={amp}");
                // 同一扬声器对所有位置共用同一传播延迟
                match tau_s {
                    Some(prev) => assert!((prev - tau).abs() < 1e-12, "延迟应只与扬声器有关"),
                    None => tau_s = Some(tau),
                }
                tau_min = tau_min.min(tau);
                tau_max = tau_max.max(tau);
            }
        }
        assert!(
            tau_min * 1000.0 > 3.0,
            "min delay {:.2} ms",
            tau_min * 1000.0
        );
        assert!(
            tau_max * 1000.0 < 15.0,
            "max delay {:.2} ms",
            tau_max * 1000.0
        );
        let max_samples = tau_max * cfg.fs;
        let margin_ms = (cfg.target_delay as f64 - max_samples) / cfg.fs * 1000.0;
        assert!(
            max_samples < cfg.target_delay as f64,
            "delay {max_samples} samples"
        );
        assert!(margin_ms >= 6.0, "margin {margin_ms:.2} ms");
        // --- |H| 合理范围：全频 ∈ [0.25, 2.6]，30–150 Hz ∈ [0.25, 2.6] ---
        let freqs = cfg.freqs();
        let n_hf = plants.n_hf_speakers;
        let (mut lf_min, mut lf_max) = (f64::INFINITY, f64::NEG_INFINITY);
        for p in 0..5 {
            for s in 0..7 {
                for k in 0..cfg.bins() {
                    let mag = plants.positions[p].h[s][k].norm();
                    assert!(
                        mag.is_finite() && mag > 0.0,
                        "non-finite H p={p} s={s} k={k}"
                    );
                    let in_lf = (30.0..=150.0).contains(&freqs[k]);
                    if s < n_hf {
                        assert!(mag >= 0.25 && mag <= 2.6 + 1e-9, "卫星 |H|={mag}");
                        if in_lf {
                            lf_min = lf_min.min(mag);
                            lf_max = lf_max.max(mag);
                        }
                    } else if in_lf {
                        // Sub 低频 plant 应正常；高频段被 2 阶低通压到很小。
                        assert!(mag >= 0.25, "Sub LF |H|={mag}");
                        lf_min = lf_min.min(mag);
                        lf_max = lf_max.max(mag);
                    } else if freqs[k] > 2000.0 {
                        // 2 阶低通 250 Hz：2 kHz ≈ −36 dB，最高约 0.04；应有明显滚降。
                        assert!(mag < 0.06, "Sub 高频应被低通: |H|={mag}");
                    }
                }
            }
        }
        assert!(lf_min >= 0.25 && lf_min < 0.6, "LF min |H| = {lf_min}");
        assert!(
            lf_max <= 2.6 + 1e-9 && lf_max > 1.8,
            "LF max |H| = {lf_max}"
        );
        // --- 基线 LF 跨位置 std（经 metrics / total_response 全链路计算）---
        let tr = baseline_total(&cfg, &plants);
        let m30 = evaluate_band(&cfg, &plants, &tr, &target, (30.0, 150.0), "LF 30-150");
        let m25 = evaluate_band(&cfg, &plants, &tr, &target, (25.0, 150.0), "LF 25-150");
        assert!(
            m30.spatial_std_mean_db > 2.5,
            "基线 30–150 Hz 跨位置 std 应 > 2.5 dB，实际 {:.2} dB",
            m30.spatial_std_mean_db
        );
        assert!(
            m25.spatial_std_mean_db > 2.5,
            "基线 25–150 Hz 跨位置 std 应 > 2.5 dB，实际 {:.2} dB",
            m25.spatial_std_mean_db
        );
        assert!(
            m30.spatial_std_max_db > 5.0,
            "max std {:.2}",
            m30.spatial_std_max_db
        );
        // 单点 LF 峰谷（跨扬声器 × 频点）应显著（模态 + 直达距离差异）：平均 >= 10 dB
        let mut p2p_sum = 0.0f64;
        for p in 0..5 {
            let (mut mn, mut mx) = (f64::INFINITY, f64::NEG_INFINITY);
            for s in 0..7 {
                for k in 0..cfg.bins() {
                    if !(30.0..=150.0).contains(&freqs[k]) {
                        continue;
                    }
                    let db = 20.0 * plants.positions[p].h[s][k].norm().max(1e-12).log10();
                    mn = mn.min(db);
                    mx = mx.max(db);
                }
            }
            p2p_sum += mx - mn;
        }
        assert!(
            p2p_sum / 5.0 > 10.0,
            "LF 单点峰谷 {:.1} dB 过小",
            p2p_sum / 5.0
        );
        // --- HF 300 Hz–16 kHz：相对 0 dB 的平均 |偏差| > 2 dB；跨扬声器色散 > 1.2 dB ---
        let pw = plants.position_weights();
        let mut hf_abs = 0.0f64;
        let mut hf_cnt = 0usize;
        let mut spk_spread_sum = 0.0f64;
        let mut spk_spread_max = 0.0f64;
        let mut spk_spread_cnt = 0usize;
        for k in 0..cfg.bins() {
            if !(300.0..=16_000.0).contains(&freqs[k]) {
                continue;
            }
            // 卫星 HF 统计只取前 n_hf 只；Sub 只 LF，不参与 HF 染色/幅度统计。
            let mut per_spk = Vec::with_capacity(n_hf);
            for s in 0..n_hf {
                let mut m = 0.0f64;
                for p in 0..5 {
                    let db = 20.0 * plants.positions[p].h[s][k].norm().max(1e-12).log10();
                    hf_abs += db.abs();
                    hf_cnt += 1;
                    m += pw[p] * db;
                }
                per_spk.push(m);
            }
            let mean = per_spk.iter().sum::<f64>() / n_hf as f64;
            let sd =
                (per_spk.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n_hf as f64).sqrt();
            spk_spread_sum += sd;
            spk_spread_cnt += 1;
            spk_spread_max = spk_spread_max.max(sd);
        }
        let hf_abs_mean = hf_abs / hf_cnt as f64;
        assert!(
            hf_abs_mean > 2.0,
            "HF 平均幅度偏差 {hf_abs_mean:.2} dB 应 > 2 dB（HF 校准有改进空间）"
        );
        // 染色特征：按扬声器名映射的旧表（L/R/SL/SR），Top 泛型，Sub 全 0。
        let at = |s: usize, f: f64| -> f64 {
            truth.speaker_colorations_db[s]
                .iter()
                .find(|(hz, _)| (*hz - f).abs() < 1e-9)
                .map(|(_, db)| *db)
                .expect("control point")
        };
        assert_eq!(at(0, 3200.0), 2.5);
        assert_eq!(at(1, 1200.0), -3.0);
        assert_eq!(at(1, 8000.0), 1.5);
        assert_eq!(at(2, 2000.0), -2.0);
        assert_eq!(at(2, 12000.0), 2.0);
        assert_eq!(at(3, 800.0), 2.0);
        assert_eq!(at(3, 6000.0), -3.0);
        assert!(truth.speaker_colorations_db[4]
            .iter()
            .any(|(_, db)| db.abs() > 0.5));
        assert!(truth.speaker_colorations_db[6]
            .iter()
            .all(|(_, db)| *db == 0.0));
        let (sp_mean, sp_max) = (spk_spread_sum / spk_spread_cnt as f64, spk_spread_max);
        assert!(sp_mean > 1.5, "HF 跨扬声器 std 均值 {sp_mean:.2} dB 过小");
        assert!(sp_max > 2.2, "HF 跨扬声器 std 最大 {sp_max:.2} dB 过小");
        // 4–8 dB 量级：L@3.2k (+2.5) 与 SR@6k (−3.0) 的染色差应 >= 4 dB
        let d_feat = (at(0, 3200.0) - at(3, 6000.0)).abs();
        assert!(d_feat >= 4.0, "L@3.2k/SR@6k 的染色差 {d_feat} dB");
    }

    #[test]
    fn different_seed_is_only_a_small_perturbation() {
        let cfg = DualRateConfig::default();
        let a = SimSpec::default();
        let b = SimSpec {
            seed: a.seed + 1,
            ..SimSpec::default()
        };
        let (pa, ta) = synthetic_plants(&cfg, &a).expect("a");
        let (pb, tb) = synthetic_plants(&cfg, &b).expect("b");
        assert_ne!(ta.description, tb.description);
        assert_ne!(ta.modes[0].speaker_coupling, tb.modes[0].speaker_coupling);
        let n_hf = a.n_hf_speakers;
        let mut sum_db = 0.0f64;
        let mut max_db = 0.0f64;
        let mut sum_lin = 0.0f64;
        let mut cnt = 0usize;
        for p in 0..5 {
            for s in 0..n_hf {
                for k in 0..cfg.bins() {
                    let ma = pa.positions[p].h[s][k].norm();
                    let mb = pb.positions[p].h[s][k].norm();
                    let da = 20.0 * ma.max(1e-12).log10();
                    let db = 20.0 * mb.max(1e-12).log10();
                    let d = (da - db).abs();
                    sum_db += d;
                    max_db = max_db.max(d);
                    sum_lin += (ma - mb).abs();
                    cnt += 1;
                }
            }
        }
        let mean_db = sum_db / cnt as f64;
        let mean_lin = sum_lin / cnt as f64;
        assert!(mean_db > 1e-4, "不同 seed 应产生差异（mean {mean_db}）");
        assert!(
            mean_db < 1.0,
            "不同 seed 的平均 dB 差 {mean_db:.3} 应 < 1 dB"
        );
        assert!(
            mean_lin < 0.05,
            "不同 seed 的平均线性幅度差 {mean_lin:.4} 应 < 0.05"
        );
        assert!(
            max_db < 10.0,
            "不同 seed 的最大 dB 差 {max_db:.2} 应有限（模态 null 处可放大）"
        );
        // 两个 seed 的独立结果仍满足 |H| 保护与校验
        pb.validate(&cfg).expect("validate b");
        assert!(pa.bins() == pb.bins());
    }

    #[test]
    fn shape_sizes_1_to_8_and_bad_dimensions() {
        let cfg = DualRateConfig::default();
        for &(n_s, n_p) in &[(1usize, 1usize), (2, 2), (3, 4), (5, 5), (6, 8), (8, 8)] {
            let n_hf = if n_s >= 6 { 6 } else { n_s };
            let spec = SimSpec {
                n_speakers: n_s,
                n_hf_speakers: n_hf,
                n_positions: n_p,
                seed: 7,
            };
            let (plants, truth) =
                synthetic_plants(&cfg, &spec).unwrap_or_else(|e| panic!("{n_s}x{n_p}: {e}"));
            plants.validate(&cfg).expect("validate");
            assert_eq!(plants.n_speakers, n_s);
            assert_eq!(plants.n_inputs, n_s);
            assert_eq!(plants.n_hf_speakers, n_hf);
            assert_eq!(truth.n_hf_speakers, n_hf);
            assert_eq!(plants.n_positions(), n_p);
            assert_eq!(truth.speakers.len(), n_s);
            assert_eq!(truth.positions.len(), n_p);
            assert_eq!(truth.position_weights.len(), n_p);
            assert_eq!(truth.modes.len(), N_MODES);
            assert_eq!(truth.speaker_colorations_db.len(), n_s);
            for md in &truth.modes {
                assert_eq!(md.speaker_coupling.len(), n_s);
                assert_eq!(md.position_coupling.len(), n_p);
                assert!(md.speaker_coupling.iter().all(|v| (-1.0..=1.0).contains(v)));
                assert!(md
                    .position_coupling
                    .iter()
                    .all(|v| (-1.0..=1.0).contains(v)));
            }
            let freqs = cfg.freqs();
            for p in 0..n_p {
                for s in 0..n_s {
                    for k in 0..cfg.bins() {
                        let mag = plants.positions[p].h[s][k].norm();
                        assert!(mag.is_finite(), "{n_s}x{n_p} non-finite");
                        if s < n_hf {
                            assert!(mag >= 0.25 && mag <= 2.65, "{n_s}x{n_p} |H|={mag}");
                        } else if (30.0..=150.0).contains(&freqs[k]) {
                            assert!(mag >= 0.25, "Sub LF |H|={mag}");
                        }
                    }
                }
            }
        }
        // 越界维度 → 明确错误
        for bad in [
            SimSpec {
                n_speakers: 0,
                n_hf_speakers: 0,
                n_positions: 5,
                seed: 1,
            },
            SimSpec {
                n_speakers: 9,
                n_hf_speakers: 6,
                n_positions: 5,
                seed: 1,
            },
            SimSpec {
                n_speakers: 5,
                n_hf_speakers: 5,
                n_positions: 0,
                seed: 1,
            },
            SimSpec {
                n_speakers: 5,
                n_hf_speakers: 5,
                n_positions: 9,
                seed: 1,
            },
            SimSpec {
                n_speakers: 5,
                n_hf_speakers: 6,
                n_positions: 5,
                seed: 1,
            },
        ] {
            assert!(
                synthetic_plants(&cfg, &bad).is_err(),
                "bad dims {bad:?} 应报错"
            );
        }
        // target_delay 过小 → 明确错误（不静默生成不可实现案例）
        let mut cfg_bad = DualRateConfig::default();
        cfg_bad.target_delay = 256; // 5.33 ms < 最大传播延迟 ~7.5 ms
        assert!(synthetic_plants(&cfg_bad, &SimSpec::default()).is_err());
    }

    #[test]
    fn legacy_5_speaker_full_range_case_still_works() {
        let cfg = DualRateConfig::default();
        let spec = SimSpec {
            n_speakers: 5,
            n_hf_speakers: 5,
            n_positions: 5,
            seed: 20261216,
        };
        let (plants, truth) = synthetic_plants(&cfg, &spec).expect("legacy 5ch");
        plants.validate(&cfg).unwrap();
        assert_eq!(plants.n_hf_speakers, 5);
        assert_eq!(truth.speakers, vec!["L", "R", "C", "SL", "SR"]);
        let tr = baseline_total(&cfg, &plants);
        assert!(tr.hf[0][4][1000].norm() > 0.0);
    }

    #[test]
    fn f412_targets_split_sub_only_lf() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let target = synthetic_target(&cfg);
        let (plants, _truth) = synthetic_plants(&cfg, &SimSpec::default()).unwrap();
        let sys = crate::model::input_targets(&plants, &cfg, &xover, &target);
        let lf_t = crate::model::lf_branch_targets(&plants, &cfg, &xover, &target);
        let t = target.complex(&cfg);
        let (t_lf, _) = split_targets(&target, &cfg, &xover);
        let (c_lp, _) = xover.responses(&cfg.freqs());
        for k in 0..cfg.bins() {
            for i in 0..6 {
                assert!((sys[i][k] - t[k]).norm() < 1e-12);
                assert!((lf_t[i][k] - t_lf[k]).norm() < 1e-12);
            }
            // Sub（输入 6）：系统目标 T_sub = T·C_LP；LF 分支目标同为 T_sub（HF 目标为 0）。
            assert!((sys[6][k] - t[k] * c_lp[k]).norm() < 1e-12);
            assert!((lf_t[6][k] - t[k] * c_lp[k]).norm() < 1e-12);
        }
        // Sub 无 HF 贡献：identity HP 支路下 hf 贡献为 0
        let lf = LfSolution::identity(&cfg, 7, 7);
        let hf = HfSolution::identity(&cfg, 6);
        let tr = total_response(&plants, &lf, &hf, &xover, &cfg).unwrap();
        for k in 0..cfg.bins() {
            assert!(tr.hf[0][6][k].norm() < 1e-15);
        }
    }
}
