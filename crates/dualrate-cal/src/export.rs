//! 实时 DSP 可执行导出：
//!
//! 1. **JSON 滤波器包**（主交付，`FilterPackage`）：完整系数 + 配置 + 对齐说明 + 计算量估计；
//! 2. **ABI v3 `.plan`**（默认 4.1.2：7 内容输入 → 13 lane）：
//!
//! ```text
//! content:  输入 i (0..6) → LF lane i（无滤波）
//!            卫星 i (0..5) → HF lane (7+i)（fold FIR = W_HF[i]，或 PEQ IIR 段）
//!            Sub（输入 6）只在 LF lane 6；没有 HF lane、没有 HF 校准、没有 HF 目标
//! crossover: lane 0..6   = LR4 LP@fc（每 lane 2 个 IIR biquad）
//!            lane 7..12  = LR4 HP@fc（每 lane 2 个 IIR biquad）
//! matrix:    rows=7, cols=13；主带（全速率，taps>=max(L_hf+1,256)，L_hf=255）δ@255 只在
//!            (j, 7+j) j=0..5（6 只卫星）；Sub 行无主带 δ；
//!            低频带（16×/16×，taps=W_LF taps=512）仅 LF 列 0..6 放 W_LF[j][i]（7×7 全 MIMO，含
//!            Sub 行/列与交叉项），HF 列 7..12 为 0。
//! routing:   lane j → DAC（默认 [0,1,2,3,4,5,7]）
//! ```
//!
//! 统一模型：`H_total,m,i = Σ_s H_m,s·[C_LP·W_LF[s,i] + C_HP·W_HF[s,i]]`，W_HF 只对卫星对角
//! （s = i < n_hf = 6）；Sub 只有 LF 支路。W_HF 放在 HF lane 的 fold FIR（或 PEQ IIR）里，
//! 因此不需要 ABI v4“matrix 之后逐 DAC FIR”，`.plan` 保持 ABI v3、`post_fir = None`。
//!
//! 对齐：模型里 W_LF / W_HF 已包含目标延迟 d 与各自分频/plant 相位补偿；plan 链在两条支路上
//! 各加同一延迟 `L_hf = 255`（重采样器两侧 255 / 主带 δ@255），故 `plan 响应 = 模型响应·e^{-jω·255}`，
//! LF/HF 相对对齐不变；LR4 与 W_HF 都在 fold/crossover 内、与模型一致（LTI 可交换）。
//! 引擎 `estimated_latency_samples()` 只统计 crossover FIR + matrix 段：
//! `max(L_hf, 255 + peak_tap(W_LF)·16)`；HF 支路的 fold FIR 延迟不在该口径内（用于 A/V 对齐时
//! 以实际到达为准）。

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, FoldFilter, FoldFilterKind,
    FoldFilterMode, MatrixBand, MatrixSection, PeqSection, Plan, RoutingSection,
};

use crate::crossover::{peaking_biquad, Biquad, Crossover};
use crate::model::{DualRateConfig, HfMode, HfSolution, LfSolution, PeqBand, TargetCurve, Weights};

/// 滤波器包格式标识。
pub const FILTER_PACKAGE_FORMAT: &str = "khaen-dualrate-cal.filters.v1";

/// 对齐信息（供实时引擎/部署参考）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlignmentInfo {
    pub target_delay_samples: usize,
    pub target_delay_ms: f64,
    pub lf_rate_hz: f64,
    pub hf_rate_hz: f64,
    pub lf_resampler: String,
    /// W_LF 的主抽头（3 kHz 域，跨 s,i 取最慢到达者，与引擎 `matrix::latency_samples` 同口径）与等效 48 kHz 延迟。
    pub lf_peak_tap_3k: usize,
    pub lf_effective_delay_samples_at_48k: usize,
    /// 低频带支路延迟估计 = 重采样器两侧 255 + peak_tap×16（与引擎 matrix::latency_samples 口径一致）。
    pub lf_band_latency_samples_estimate: usize,
    /// W_HF 的主抽头（48 kHz，跨 s 取最慢到达者；仅对齐参考，不在 matrix 段）。
    pub hf_peak_tap: usize,
    /// Plan 主带 δ 位置（= 重采样器两侧延迟 255）。
    pub plan_main_delta_tap: usize,
    /// Plan 矩阵段估计延迟 = max(L_hf, 255 + peak_tap(W_LF)·16)。
    pub plan_matrix_latency_estimate: usize,
    pub notes: Vec<String>,
}

/// 计算量/内存估计（离线估算，非实测）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DspCost {
    pub lf_mimo_mac_per_sec: f64,
    pub hf_fir_mac_per_sec: f64,
    pub lr4_biquad_count: usize,
    pub lr4_mac_per_sec: f64,
    pub hf_peq_biquad_count: usize,
    pub matrix_band_mac_per_sec: f64,
    pub resampler_mac_per_sec: f64,
    pub total_mac_per_sec: f64,
    pub state_bytes_estimate: usize,
    pub notes: Vec<String>,
}

/// 离线设计产物：可直接被实时 DSP 消费的滤波器包。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FilterPackage {
    pub format: String,
    pub crate_version: String,
    pub config: DualRateConfig,
    pub crossover: Crossover,
    pub lf: LfSolution,
    pub hf: HfSolution,
    pub target: TargetCurve,
    pub weights: Weights,
    pub alignment: AlignmentInfo,
    pub dsp_cost: DspCost,
    pub notes: Vec<String>,
}

/// Plan 导出选项。
#[derive(Clone, Debug)]
pub struct PlanExportOptions {
    pub block_size: u32,
    pub dac_channels: u16,
    /// 7 个扬声器对应的 DAC 通道（默认 [0,1,2,3,4,5,7] = L,R,SL,SR,TopL,TopR,Sub 的 4.1.2 路由；
    /// Sub 默认走 DAC7）；调用方可按部署覆盖。
    pub dac_routes: Vec<u16>,
    /// 主带每格抽头数（None → max(L_hf+1, 256) = 256）。
    pub main_taps: Option<usize>,
    /// 设备输入通道数（content.in_channels）。默认 7（7 个内容输入）。
    /// 设备（如 22 输入）的实际输入槽位由部署侧给出，需按部署传入；本 crate 不内置固定设备映射。
    pub input_channels: u16,
    /// 每个内容通道 i 对应的输入槽位（fold.src）。默认 [0,1,2,3,4,5,6]；
    /// 设备槽位由部署侧给出，需按部署传入（README 仅说明如何传参，不写具体设备槽位）。
    pub fold_src: Vec<u16>,
}

impl Default for PlanExportOptions {
    fn default() -> Self {
        Self {
            block_size: 256,
            dac_channels: 22,
            dac_routes: vec![0, 1, 2, 3, 4, 5, 7],
            main_taps: None,
            input_channels: 7,
            fold_src: (0..7u16).collect(),
        }
    }
}

fn argmax_abs(v: &[f64]) -> usize {
    let mut best = 0usize;
    let mut bv = -1.0f64;
    for (i, x) in v.iter().enumerate() {
        if x.abs() > bv {
            bv = x.abs();
            best = i;
        }
    }
    best
}

fn biquad_to_section(bq: &Biquad) -> PeqSection {
    PeqSection {
        b0: bq.b0 as f32,
        b1: bq.b1 as f32,
        b2: bq.b2 as f32,
        a1: bq.a1 as f32,
        a2: bq.a2 as f32,
    }
}

/// HF 路数（仅前 n_hf 只卫星）：FIR / PEQ 两种模式下 fir 与 peq 长度都必须与 n_hf 一致。
fn hf_lane_count(hf: &HfSolution) -> Result<usize> {
    let n_fir = hf.fir.len();
    let n_peq = hf.peq.len();
    if n_fir != n_peq {
        bail!("HfSolution.fir 路数 {n_fir} != peq 路数 {n_peq}");
    }
    Ok(n_fir)
}

/// 计算对齐信息与计算量估计。
pub fn alignment_and_cost(
    cfg: &DualRateConfig,
    _xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
) -> Result<(AlignmentInfo, DspCost)> {
    cfg.validate()?;
    let n_s = lf.filters.len();
    let n_i = lf.filters.first().map_or(0, |r| r.len());
    if n_s == 0 || n_i == 0 {
        bail!("LF 滤波器为空");
    }
    if n_i != n_s || lf.filters.iter().any(|r| r.len() != n_i) {
        bail!("LF 滤波器维度异常（要求 I==S，得到 S={n_s}, I={n_i}）");
    }
    let n_hf = hf_lane_count(hf)?;
    if n_hf == 0 || n_hf > n_s {
        bail!("HF 路数 {n_hf} 必须在 1..=S({n_s})（HF 只覆盖前 n_hf 只卫星；Sub 只 LF）");
    }
    let fs = cfg.fs;
    let fs_lf = cfg.fs_lf();
    let f = cfg.lf_factor;
    let side = cfg.resampler_taps_per_phase * f - 1; // 两侧群延迟之和（P=16,F=16 → 255）
                                                     // LF 主抽头：与引擎 matrix::latency_samples 同口径——跨所有格子取**最慢到达**的主抽头（max 而非按幅度选格）
    let mut lf_peak = 0usize;
    for row in &lf.filters {
        for cell in row {
            lf_peak = lf_peak.max(argmax_abs(cell));
        }
    }
    let lf_band_latency = side + lf_peak * f;
    // HF 主抽头：跨扬声器取最慢到达的主抽头（仅作对齐参考；W_HF 不在 matrix 段）
    let hf_peak = match hf.mode {
        HfMode::Fir => {
            let mut p = 0usize;
            for row in &hf.fir {
                p = p.max(argmax_abs(row));
            }
            p
        }
        HfMode::Peq => 0,
    };
    let l_hf = side;
    let plan_latency = l_hf.max(lf_band_latency);
    let target_delay_ms = cfg.target_delay as f64 / fs * 1000.0;
    let alignment = AlignmentInfo {
        target_delay_samples: cfg.target_delay,
        target_delay_ms,
        lf_rate_hz: fs_lf,
        hf_rate_hz: fs,
        lf_resampler: format!(
            "RationalResampler：{}× 抽取 + {}× 插值，每相 {} 抽头，cutoff={}；两侧延迟 {} 样本",
            f, f, cfg.resampler_taps_per_phase, cfg.resampler_cutoff_norm, side
        ),
        lf_peak_tap_3k: lf_peak,
        lf_effective_delay_samples_at_48k: lf_peak * f,
        lf_band_latency_samples_estimate: lf_band_latency,
        hf_peak_tap: hf_peak,
        plan_main_delta_tap: l_hf,
        plan_matrix_latency_estimate: plan_latency,
        notes: vec![
            "模型 W_LF / W_HF 已含 target_delay 与各自分频/plant 相位补偿；plan 在两条支路各加同一 L_hf=255，故 plan 总响应 = 模型总响应·e^{-jω·255}，LF/HF 相对对齐不变。".into(),
            "ABI v3 引擎的 estimated_latency_samples 只含 crossover FIR 与 matrix 段（= max(L_hf, 255+peak_tap(W_LF)·16)）；W_HF 位于 HF lane 的 fold FIR/PEQ，其延迟不在该口径内，A/V 对齐请以实际到达（模型 target_delay + 255 样本）为准。".into(),
            "4.1.2 拓扑：7 内容输入/7 扬声器（L,R,SL,SR,TopL,TopR,Sub，输入 i 与扬声器 i 对应）；LF 为 7×7 全 MIMO FIR@3 kHz（含 Sub 行/列与交叉项）；HF 只校准前 6 只卫星（48 kHz FIR 或 PEQ），Sub 只走 LF、无 HF 校准与 HF 目标。".into(),
            "Sub 系统目标 T_sub = T·C_LP；卫星目标按 T_LF=T·C_LP/(C_LP+C_HP)、T_HF=T·C_HP/(C_LP+C_HP) 分摊。ABI v3 plan 为 13 lane（7 LF + 6 HF），W_HF 直接放 HF lane 的 fold FIR/PEQ，不需要 post_fir（post_fir=None，仍编码 ABI v3）。".into(),
        ],
    };

    let lf_mac = n_s as f64 * n_i as f64 * lf.taps as f64 * fs_lf; // 7×7 LF MIMO @3 kHz
                                                                   // 用实际系数长度而不是 cfg.hf_taps：T403 HF 支路可用 4096 taps（D-59 高档），
                                                                   // 而 cfg.hf_taps 默认 1536；用固定值会低估算力/状态内存。
    let hf_fir_taps_total: usize = hf.fir.iter().map(Vec::len).sum();
    let hf_fir_state: usize = hf.fir.iter().map(|t| t.len().saturating_sub(1)).sum();
    let hf_mac = match hf.mode {
        HfMode::Fir => hf_fir_taps_total as f64 * fs, // 仅卫星 @48 kHz
        HfMode::Peq => 0.0,
    };
    // 13 lane：7 条 LF lane（LR4 LP，2 biquad）+ 6 条卫星 HF lane（LR4 HP，2 biquad）。
    let n_lanes = n_s + n_hf;
    let lr4_bq = 2 * n_lanes;
    let lr4_mac = lr4_bq as f64 * 5.0 * fs; // 每 biquad 约 5 MAC/样本（DF2T：b0*x + z1 等）
    let hf_peq_bq = match hf.mode {
        HfMode::Peq => hf.peq.iter().map(|v| v.len()).sum::<usize>(),
        HfMode::Fir => 0,
    };
    let hf_peq_mac = hf_peq_bq as f64 * 5.0 * fs;
    // 低频带矩阵：rows=7 × cols=13（7 LF 列 + 6 HF 列）× lf_taps @3 kHz；
    // 重采样器按 13 lane（每列抽取/插值各 1 个）粗估。
    let matrix_band_mac = n_s as f64 * n_lanes as f64 * lf.taps as f64 * fs_lf;
    let resampler_mac = 2.0 * n_lanes as f64 * cfg.resampler_taps_per_phase as f64 * fs;
    let total = lf_mac + hf_mac + lr4_mac + hf_peq_mac + matrix_band_mac + resampler_mac;
    // 状态内存粗估（f32）：矩阵带 FIR 每格 (taps−1)（7×13）、HF fold FIR 每卫星路 (taps−1)（6）、
    // LR4 biquad 每段 2、PEQ 状态、重采样器状态等。
    let state_bytes = ((n_s * n_lanes * (lf.taps.saturating_sub(1)))
        + hf_fir_state
        + (lr4_bq * 2)
        + (hf_peq_bq * 2)
        + (2 * n_lanes * 16 * 4))
        * 4;
    let cost = DspCost {
        lf_mimo_mac_per_sec: lf_mac,
        hf_fir_mac_per_sec: hf_mac,
        lr4_biquad_count: lr4_bq,
        lr4_mac_per_sec: lr4_mac,
        hf_peq_biquad_count: hf_peq_bq,
        matrix_band_mac_per_sec: matrix_band_mac,
        resampler_mac_per_sec: resampler_mac,
        total_mac_per_sec: total,
        state_bytes_estimate: state_bytes,
        notes: vec![
            format!("LF MIMO 为 3 kHz 域直接卷积（7×7×512 @3 kHz，含 Sub 行/列与交叉项）；HF 为 48 kHz 直接 FIR（仅 {n_hf} 只卫星，实际总抽头 {hf_fir_taps_total} @48 kHz），实际可换分区卷积/SIMD。"),
            "重采样器按每相 16 抽头、2×13 个实例（13 lane 的抽取/插值各 1）粗估；矩阵带（7 行 × 13 列）MAC 按全部列计（HF 列系数为 0）。".into(),
            "以上为离线估算（非实测）；N150 单核 3+ GHz、NEON 可用时估算余量充足；以 plan 实测为准。".into(),
        ],
    };
    Ok((alignment, cost))
}

/// 组装滤波器包（JSON 导出用）。
pub fn build_filter_package(
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    target: &TargetCurve,
    weights: &Weights,
    notes: Vec<String>,
) -> Result<FilterPackage> {
    let (alignment, dsp_cost) = alignment_and_cost(cfg, xover, lf, hf)?;
    Ok(FilterPackage {
        format: FILTER_PACKAGE_FORMAT.to_string(),
        crate_version: env!("CARGO_PKG_VERSION").to_string(),
        config: cfg.clone(),
        crossover: xover.clone(),
        lf: lf.clone(),
        hf: hf.clone(),
        target: target.clone(),
        weights: weights.clone(),
        alignment,
        dsp_cost,
        notes,
    })
}

/// 写 JSON 滤波器包（自动建父目录）。
pub fn write_filter_package(path: &Path, pkg: &FilterPackage) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录 {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(pkg).context("序列化滤波器包")?;
    std::fs::write(path, json).with_context(|| format!("写 {}", path.display()))?;
    Ok(())
}

/// 读回 JSON 滤波器包（自检/回归用）。
pub fn read_filter_package(path: &Path) -> Result<FilterPackage> {
    let text = std::fs::read_to_string(path).with_context(|| format!("读 {}", path.display()))?;
    let pkg: FilterPackage = serde_json::from_str(&text).context("解析滤波器包")?;
    if pkg.format != FILTER_PACKAGE_FORMAT {
        bail!("未知滤波器包格式: {}", pkg.format);
    }
    Ok(pkg)
}

/// 构造 ABI v3 `.plan`（2S lane；LF 列 0..S-1，HF 列 S..2S-1）。
pub fn build_plan(
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    opts: &PlanExportOptions,
) -> Result<Plan> {
    cfg.validate()?;
    if cfg.resampler_taps_per_phase != 16 || (cfg.resampler_cutoff_norm - 0.9).abs() > 1e-9 {
        bail!(
            "ABI v3 引擎的重采样器固定为每相 16 抽头 / cutoff 0.9（cfg 为 {} / {}）；plan 对齐公式不适用",
            cfg.resampler_taps_per_phase, cfg.resampler_cutoff_norm
        );
    }
    let f = cfg.lf_factor;
    if f > u8::MAX as usize {
        bail!("lf_factor={f} 超过 ABI 的 u8 抽取因子");
    }
    let n_s = lf.filters.len();
    if n_s == 0 || n_s > 16 {
        bail!("扬声器数 {n_s} 不支持（1..=16）");
    }
    if n_s > opts.dac_routes.len() {
        bail!(
            "dac_routes 只有 {} 项，少于扬声器数 {n_s}",
            opts.dac_routes.len()
        );
    }
    let n_i = lf.filters[0].len();
    if n_i != n_s || lf.filters.iter().any(|r| r.len() != n_i) {
        bail!("ABI v3 导出要求 I==S 且每行等长（得到 I={n_i}, S={n_s}）");
    }
    let n_hf = hf_lane_count(hf)?;
    if n_hf == 0 || n_hf > n_s {
        bail!("HF 路数 {n_hf} 必须在 1..=S({n_s})（HF 只覆盖前 n_hf 只卫星；Sub 只 LF）");
    }
    let side = cfg.resampler_taps_per_phase * f - 1; // 255
    let l_hf = side;
    let main_taps = opts.main_taps.unwrap_or(0).max(l_hf + 1).max(256);
    let cols = n_s + n_hf;
    let rows = n_s;
    // 输入通道数 / 内容源槽位：默认 7 输入 / fold_src=[0..=6]；设备实际槽位由部署侧传入。
    let in_channels: u16 = if opts.input_channels == 0 {
        n_s as u16
    } else {
        opts.input_channels
    };
    let fold_src: Vec<u16> = if opts.fold_src.is_empty() {
        (0..n_s as u16).collect()
    } else {
        opts.fold_src.clone()
    };
    if fold_src.len() < n_s {
        bail!("fold_src 只有 {} 项，少于扬声器数 {n_s}", fold_src.len());
    }
    if fold_src.iter().any(|&s| s >= in_channels) {
        bail!("fold_src 含 >= input_channels({in_channels}) 的槽位: {fold_src:?}");
    }
    if (in_channels as usize) < n_s {
        bail!("input_channels={in_channels} 小于扬声器数 {n_s}");
    }
    let fold_src: Vec<u16> = fold_src[..n_s].to_vec();

    // ---- content folds：13 lane = 7 LF lane (0..6) + 6 HF lane (7..12) ----
    // 前 n_s 个 fold：输入 i → LF lane i（无滤波，LR4 LP 在 crossover 段）；
    // 后 n_hf 个 fold：卫星 i → HF lane (n_s+i)（fold FIR = W_HF[i] 或 PEQ 段）；Sub 没有 HF fold。
    let mut folds = Vec::with_capacity(n_s + n_hf);
    for i in 0..n_s {
        folds.push(Fold {
            src: fold_src[i],
            dst: i as u16,
            gain: 1.0,
            filter: None,
        });
    }
    for i in 0..n_hf {
        let src = fold_src[i];
        let hf_filter = match hf.mode {
            HfMode::Fir => {
                let taps = hf
                    .fir
                    .get(i)
                    .with_context(|| format!("HF FIR 缺第 {i} 路"))?;
                if taps.is_empty() || taps.len() > (1 << 16) {
                    bail!("HF FIR 第 {i} 路 taps={} 非法（1..=65536）", taps.len());
                }
                FoldFilter {
                    kind: FoldFilterKind::LowCut,
                    mode: FoldFilterMode::Fir,
                    label: 0,
                    hz: cfg.fc_hz as f32,
                    sections: Vec::new(),
                    taps: taps.iter().map(|v| *v as f32).collect(),
                }
            }
            HfMode::Peq => {
                let bands: &Vec<PeqBand> = hf
                    .peq
                    .get(i)
                    .with_context(|| format!("HF PEQ 缺第 {i} 路"))?;
                if bands.is_empty() {
                    bail!("HF PEQ 第 {i} 路为空；PEQ 模式每路至少 1 段");
                }
                let sections: Vec<PeqSection> = bands
                    .iter()
                    .map(|b| biquad_to_section(&peaking_biquad(b.fc_hz, b.q, b.gain_db, cfg.fs)))
                    .collect();
                FoldFilter {
                    kind: FoldFilterKind::LowCut,
                    mode: FoldFilterMode::Iir,
                    label: 0,
                    hz: cfg.fc_hz as f32,
                    sections,
                    taps: Vec::new(),
                }
            }
        };
        folds.push(Fold {
            src,
            dst: (n_s + i) as u16,
            gain: 1.0,
            filter: Some(hf_filter),
        });
    }
    let content = ContentSection {
        in_channels,
        out_lanes: cols as u16,
        folds,
    };

    // ---- crossover：LR4 LP / HP biquads ----
    let lp_sections = vec![
        biquad_to_section(&xover.lp[0]),
        biquad_to_section(&xover.lp[1]),
    ];
    let hp_sections = vec![
        biquad_to_section(&xover.hp[0]),
        biquad_to_section(&xover.hp[1]),
    ];
    let mut filters = Vec::with_capacity(n_s + n_hf);
    // LF lane 0..6：LR4 LP（每 lane 2 个 IIR biquad）
    for i in 0..n_s {
        filters.push(CrossoverFilter::iir(i as u16, lp_sections.clone(), false));
    }
    // HF lane 7..12（仅 6 只卫星）：LR4 HP（每 lane 2 个 IIR biquad）
    for i in 0..n_hf {
        filters.push(CrossoverFilter::iir(
            (n_s + i) as u16,
            hp_sections.clone(),
            false,
        ));
    }
    let crossover = CrossoverSection {
        lanes: cols as u16,
        filters,
    };

    // ---- matrix：主带 δ@L_hf 只在 6 只卫星 (j, n_s+j) j=0..n_hf；
    // Sub 行（j=n_s-1=6）无主带 δ；低频带仅 LF 列 0..n_s-1 放 W_LF，HF 列 n_s..cols-1 为 0。 ----
    let mut main = vec![0.0f32; rows * cols * main_taps];
    for j in 0..n_hf {
        let idx = (j * cols + (n_s + j)) * main_taps + l_hf;
        main[idx] = 1.0;
    }
    let band_taps = lf.taps;
    let mut band = vec![0.0f32; rows * cols * band_taps];
    for s in 0..rows {
        for i in 0..n_s {
            let cell = lf
                .filters
                .get(s)
                .and_then(|r| r.get(i))
                .with_context(|| format!("LF 滤波器缺 [{s}][{i}]"))?;
            if cell.len() != band_taps {
                bail!(
                    "LF 滤波器 [{s}][{i}] 长度 {} != lf.taps {band_taps}",
                    cell.len()
                );
            }
            let base = (s * cols + i) * band_taps;
            for (t, v) in cell.iter().enumerate() {
                band[base + t] = *v as f32;
            }
        }
    }
    let matrix = MatrixSection {
        rows: rows as u16,
        cols: cols as u16,
        bands: vec![MatrixBand {
            decimation: f as u8,
            interpolation: f as u8,
            taps: band_taps as u32,
            coeffs: band,
        }],
        decimation: 1,
        interpolation: 1,
        taps: main_taps as u32,
        coeffs: main,
    };

    // ---- routing ----
    let routes: Vec<(u16, u16)> = (0..n_s).map(|j| (j as u16, opts.dac_routes[j])).collect();
    let routing = RoutingSection {
        dac_channels: opts.dac_channels,
        routes,
    };

    Ok(Plan {
        post_fir: None,
        block_size: opts.block_size,
        sample_rate: cfg.fs as u32,
        content: Some(content),
        crossover: Some(crossover),
        matrix: Some(matrix),
        protection: None,
        routing: Some(routing),
    })
}

/// 编码并写 `.plan`（返回字节数）。
pub fn write_plan(path: &Path, plan: &Plan) -> Result<usize> {
    let bytes = plan
        .encode_checked()
        .map_err(|e| anyhow::anyhow!("编码 plan 失败: {e}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录 {}", parent.display()))?;
    }
    std::fs::write(path, &bytes).with_context(|| format!("写 {}", path.display()))?;
    Ok(bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HfSolution, LfSolution};

    fn dummy_solutions(
        cfg: &DualRateConfig,
        n_s: usize,
        n_hf: usize,
    ) -> (Crossover, LfSolution, HfSolution) {
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let mut lf = LfSolution::identity(cfg, n_s, n_s);
        // 把 LF 主抽头挪到 64，模拟目标延迟（3 kHz 域）
        for s in 0..n_s {
            for i in 0..n_s {
                lf.filters[s][i] = vec![0.0; cfg.lf_taps];
                if s == i {
                    lf.filters[s][i][64] = 1.0;
                } else {
                    // 非对角交叉项（含 Sub 行/列）：用于验证 band 7×7 全格映射。
                    lf.filters[s][i][64] = 0.25 + 0.01 * (s * 7 + i) as f64;
                }
            }
        }
        let mut hf = HfSolution::identity(cfg, n_hf);
        for s in 0..n_hf {
            hf.fir[s] = vec![0.0; cfg.hf_taps];
            hf.fir[s][800] = 1.0;
        }
        (xover, lf, hf)
    }

    #[test]
    fn alignment_and_cost_estimates_are_sane() {
        let cfg = DualRateConfig::default();
        let (xover, lf, hf) = dummy_solutions(&cfg, 7, 6);
        let (al, cost) = alignment_and_cost(&cfg, &xover, &lf, &hf).unwrap();
        assert_eq!(al.target_delay_samples, 1024);
        assert!((al.target_delay_ms - 21.333).abs() < 0.01);
        assert_eq!(al.plan_main_delta_tap, 255);
        assert_eq!(al.lf_peak_tap_3k, 64);
        assert_eq!(al.lf_band_latency_samples_estimate, 255 + 64 * 16);
        assert_eq!(al.plan_matrix_latency_estimate, 255 + 64 * 16);
        assert_eq!(al.hf_peak_tap, 800);
        // 7×7 LF MIMO、6 只卫星 HF、13 lane
        let lf_mac = 7.0 * 7.0 * cfg.lf_taps as f64 * cfg.fs_lf();
        let hf_mac = 6.0 * cfg.hf_taps as f64 * cfg.fs;
        let band_mac = 7.0 * 13.0 * cfg.lf_taps as f64 * cfg.fs_lf();
        let res_mac = 2.0 * 13.0 * cfg.resampler_taps_per_phase as f64 * cfg.fs;
        assert!((cost.lf_mimo_mac_per_sec - lf_mac).abs() < 1e-6);
        assert!((cost.hf_fir_mac_per_sec - hf_mac).abs() < 1e-6);
        assert!((cost.matrix_band_mac_per_sec - band_mac).abs() < 1e-6);
        assert!((cost.resampler_mac_per_sec - res_mac).abs() < 1e-6);
        assert_eq!(cost.lr4_biquad_count, 26);
        assert!(cost.total_mac_per_sec > 0.0);
        assert!(cost.state_bytes_estimate > 0);
    }

    #[test]
    fn plan_roundtrips_and_has_expected_structure() {
        let cfg = DualRateConfig::default();
        let (xover, lf, hf) = dummy_solutions(&cfg, 7, 6);
        let opts = PlanExportOptions::default();
        let plan = build_plan(&cfg, &xover, &lf, &hf, &opts).unwrap();
        assert!(plan.post_fir.is_none());
        let bytes = plan.encode_checked().unwrap();
        // ABI 版本字段偏移 8..10（小端 u16）：必须仍编码 v3。
        assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 3);
        let back = Plan::decode(&bytes).unwrap();
        assert!(back.post_fir.is_none());
        assert_eq!(back.block_size, 256);
        assert_eq!(back.sample_rate, 48_000);
        let content = back.content.as_ref().unwrap();
        assert_eq!(content.in_channels, 7);
        assert_eq!(content.out_lanes, 13);
        assert_eq!(content.folds.len(), 13);
        // 前 7 个 fold：输入 i → LF lane i（无滤波）
        for i in 0..7usize {
            let f = &content.folds[i];
            assert_eq!((f.src, f.dst), (i as u16, i as u16));
            assert!(f.filter.is_none());
        }
        // 后 6 个 fold：卫星 i → HF lane 7+i，FIR = W_HF[i]
        for i in 0..6usize {
            let f = &content.folds[7 + i];
            assert_eq!((f.src, f.dst), (i as u16, (7 + i) as u16));
            let ff = f.filter.as_ref().unwrap();
            assert_eq!(ff.mode, FoldFilterMode::Fir);
            assert_eq!(ff.taps.len(), cfg.hf_taps);
            assert_eq!(ff.taps[800], 1.0);
        }
        let xo = back.crossover.as_ref().unwrap();
        assert_eq!(xo.lanes, 13);
        assert_eq!(xo.filters.len(), 13);
        assert!(xo
            .filters
            .iter()
            .all(|f| f.biquads.len() == 2 && f.coeffs.is_empty()));
        let mx = back.matrix.as_ref().unwrap();
        assert_eq!((mx.rows, mx.cols), (7u16, 13u16));
        assert_eq!(mx.bands.len(), 1);
        assert!(mx.taps as usize >= 256);
        let b = &mx.bands[0];
        assert_eq!(b.decimation, 16);
        assert_eq!(b.interpolation, 16);
        assert_eq!(b.taps as usize, cfg.lf_taps);
        assert_eq!(b.coeffs.len(), 7 * 13 * cfg.lf_taps);
        assert_eq!(mx.coeffs.len(), 7 * 13 * mx.taps as usize);
        // 主带：只有 (j, 5+j) @ tap 255 = 1
        let mut nz = 0;
        for j in 0..7usize {
            for c in 0..13usize {
                for t in 0..mx.taps as usize {
                    let v = mx.coeffs[(j * 13 + c) * mx.taps as usize + t];
                    if v != 0.0 {
                        nz += 1;
                        assert_eq!((j, c, t), (j, 7 + j, 255));
                        assert_eq!(v, 1.0);
                    }
                }
            }
        }
        assert_eq!(nz, 6);
        // 低频带：LF 列 0..6 逐格映射 W_LF[j][i]；dummy 在 tap 64 含对角=1 与全部交叉项（含 Sub 行/列）。
        let mut band_nz = 0;
        for j in 0..7usize {
            for c in 0..13usize {
                for t in 0..b.taps as usize {
                    let v = b.coeffs[(j * 13 + c) * b.taps as usize + t];
                    if c >= 7 {
                        assert_eq!(v, 0.0);
                    } else {
                        let want = lf.filters[j][c][t] as f32;
                        assert_eq!(v, want, "band mismatch at ({j},{c},{t})");
                    }
                    if v != 0.0 {
                        band_nz += 1;
                        assert_eq!(t, 64);
                    }
                }
            }
        }
        assert_eq!(band_nz, 49);
        let rt = back.routing.as_ref().unwrap();
        assert_eq!(
            rt.routes,
            vec![(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 7)]
        );
    }

    #[test]
    fn plan_export_peq_mode_uses_iir_fold_sections() {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let lf = LfSolution::identity(&cfg, 7, 7);
        let hf = HfSolution {
            mode: HfMode::Peq,
            phase: crate::model::PhaseMode::MinPhase,
            fir: vec![Vec::new(); 6],
            peq: (0..6)
                .map(|i| {
                    vec![
                        PeqBand {
                            fc_hz: 1000.0 + 500.0 * i as f64,
                            q: 1.4,
                            gain_db: 3.0,
                        },
                        PeqBand {
                            fc_hz: 4000.0,
                            q: 2.0,
                            gain_db: -2.0,
                        },
                    ]
                })
                .collect(),
        };
        let opts = PlanExportOptions::default();
        let plan = build_plan(&cfg, &xover, &lf, &hf, &opts).unwrap();
        let bytes = plan.encode_checked().unwrap();
        let back = Plan::decode(&bytes).unwrap();
        let content = back.content.as_ref().unwrap();
        assert_eq!(content.folds.len(), 13);
        for i in 0..6usize {
            let f = content.folds[7 + i].filter.as_ref().unwrap();
            assert_eq!(f.mode, FoldFilterMode::Iir);
            assert_eq!(f.sections.len(), hf.peq[i].len());
            assert!(f.taps.is_empty());
            assert_eq!(content.folds[7 + i].dst, (7 + i) as u16);
        }
    }

    #[test]
    fn filter_package_json_roundtrip() {
        let cfg = DualRateConfig::default();
        let (xover, lf, hf) = dummy_solutions(&cfg, 7, 6);
        let target = TargetCurve::flat(&cfg.freqs(), 0.0, cfg.target_delay);
        let weights = Weights::default_for(&cfg);
        let pkg = build_filter_package(
            &cfg,
            &xover,
            &lf,
            &hf,
            &target,
            &weights,
            vec!["test".into()],
        )
        .unwrap();
        let dir = std::env::temp_dir().join("khaen-dualrate-cal-test");
        let path = dir.join("pkg.json");
        write_filter_package(&path, &pkg).unwrap();
        let back = read_filter_package(&path).unwrap();
        assert_eq!(back.format, FILTER_PACKAGE_FORMAT);
        assert_eq!(back.lf.filters.len(), 7);
        assert_eq!(back.hf.fir.len(), 6);
        assert_eq!(back.crossover.fc_hz, 200.0);
        assert_eq!(back.alignment.target_delay_samples, 1024);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn plan_rejects_incompatible_config() {
        let mut cfg = DualRateConfig::default();
        cfg.resampler_taps_per_phase = 8;
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let lf = LfSolution::identity(&cfg, 2, 2);
        let hf = HfSolution::identity(&cfg, 2);
        assert!(build_plan(&cfg, &xover, &lf, &hf, &PlanExportOptions::default()).is_err());
    }

    #[test]
    fn plan_device_layout_uses_input_slots() {
        // 设备输入槽位由部署侧传入（此处用通用示例槽位 [1..=7] / 12 输入；不内置固定设备映射）。
        let cfg = DualRateConfig::default();
        let (xover, lf, hf) = dummy_solutions(&cfg, 7, 6);
        let opts = PlanExportOptions {
            input_channels: 12,
            fold_src: vec![1, 2, 3, 4, 5, 6, 7],
            ..Default::default()
        };
        let plan = build_plan(&cfg, &xover, &lf, &hf, &opts).unwrap();
        let bytes = plan.encode_checked().unwrap();
        let back = Plan::decode(&bytes).unwrap();
        let content = back.content.as_ref().unwrap();
        assert_eq!(content.in_channels, 12);
        assert_eq!(content.out_lanes, 13);
        assert_eq!(content.folds.len(), 13);
        for i in 0..7usize {
            assert_eq!(content.folds[i].src, (1 + i) as u16);
            assert_eq!(content.folds[i].dst, i as u16);
        }
        for i in 0..6usize {
            assert_eq!(content.folds[7 + i].src, (1 + i) as u16);
            assert_eq!(content.folds[7 + i].dst, (7 + i) as u16);
        }
        // 非法 fold_src / input_channels 被拒
        let bad = PlanExportOptions {
            input_channels: 5,
            fold_src: vec![1, 2, 3, 4, 5, 6, 7],
            ..Default::default()
        };
        assert!(build_plan(&cfg, &xover, &lf, &hf, &bad).is_err());
        let bad_len = PlanExportOptions {
            input_channels: 12,
            fold_src: vec![0, 1, 2],
            ..Default::default()
        };
        assert!(build_plan(&cfg, &xover, &lf, &hf, &bad_len).is_err());
        // HF 路数超过扬声器数被拒
        let hf_bad = HfSolution::identity(&cfg, 8);
        assert!(build_plan(&cfg, &xover, &lf, &hf_bad, &PlanExportOptions::default()).is_err());
    }
}
