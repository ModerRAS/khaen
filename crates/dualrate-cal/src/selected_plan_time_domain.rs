//! 被选预算解的参考位**声学合成链**离线核对（含 plant 传播，不是数字延迟或 Dirac 认证）。
//!
//! 用实际 `RationalResampler`、LR4、有限 LF/HF FIR 与 plant IR 卷积模拟参考位，量测
//! 含现实传播/房间到达的总主峰与主峰前时间窗（默认 2 ms）幅度/能量。因为乘了 plant IR，
//! 本模块**不能**用作数字总延迟预算、电输出对齐或导出强制闸门；这些必须用 host `PlanGraph`
//! 的不含 plant 核对。这里只做离线研究，不写设备、不把任何研究原型当成可执行方案。
use anyhow::{bail, ensure, Context, Result};
use khaen_core::kernels::resample::RationalResampler;
use serde::Serialize;

use crate::crossover::Crossover;
use crate::linalg::{Cx, Fft};
use crate::metrics::reference_position;
use crate::model::{DualRateConfig, HfSolution, LfSolution, PlantSet};

/// 默认内部线：峰前最大瞬时幅度相对总峰不得超过 −40 dB。
pub const INTERNAL_PRE_PEAK_LIMIT_DB: f64 = -40.0;
/// 默认内部线：峰前窗外能量相对整个输出响应能量不得超过 −40 dB。
pub const INTERNAL_PRE_ENERGY_LIMIT_DB: f64 = -40.0;
/// 默认激励长度（单点脉冲样本数）；覆盖所选滤波器/plant 尾长。
pub const DEFAULT_TIME_DOMAIN_IMPULSE_SAMPLES: usize = 1usize << 15;

/// 时域导出闸门选项。阈值只是项目内部保守量化，不是 Dirac 标准。
#[derive(Clone, Debug)]
pub struct AcousticReferenceCheckOptions {
    /// 单位脉冲输入长度（48 kHz 样本）。
    pub impulse_samples: usize,
    /// 主峰之前排除在“窗外”之外的保护窗宽（48 kHz 样本）。
    pub pre_window_samples: usize,
    /// 峰前窗外最大瞬时幅度/总峰幅度上限（dB）。
    pub max_pre_peak_db: f64,
    /// 峰前窗外能量/全输出能量上限（dB）。
    pub max_pre_energy_db: f64,
    /// 可选逐 HF 输入声道峰前窗覆盖（48 kHz 样本，按输入索引）；空 = 全部使用 `pre_window_samples`。
    /// 用于按角色窗宽（main 2 ms / support 5 ms / sub 15 ms）汇报多座位时域风险；不改变内部阈值含义。
    pub channel_pre_window_samples: Vec<usize>,
    /// 可选逐输入声道角色标签（main/support/sub 等，按输入索引）；空 = channels[].role 记 unspecified。
    pub channel_role_labels: Vec<String>,
}

impl Default for AcousticReferenceCheckOptions {
    fn default() -> Self {
        Self {
            impulse_samples: DEFAULT_TIME_DOMAIN_IMPULSE_SAMPLES,
            pre_window_samples: 96,
            max_pre_peak_db: INTERNAL_PRE_PEAK_LIMIT_DB,
            max_pre_energy_db: INTERNAL_PRE_ENERGY_LIMIT_DB,
            channel_pre_window_samples: Vec::new(),
            channel_role_labels: Vec::new(),
        }
    }
}

impl AcousticReferenceCheckOptions {
    /// 按配置采样率取 2 ms 峰前窗（48 kHz 为 96 samples），其余用默认内部线。
    pub fn for_config(cfg: &DualRateConfig) -> Self {
        let window = ((0.002 * cfg.fs).round() as usize).max(1);
        Self {
            pre_window_samples: window,
            ..Self::default()
        }
    }
}

/// 双采样率分频链路中重采样器引入的固定侧延迟（48 kHz samples）。
///
/// 参考位 HF 路径为对齐 LF 抽取/插值而延迟 `taps_per_phase * lf_factor - 1` 样本；
/// 该量是实际数字延迟，必须进入系统总预算，不能只校验 FIR 的 `D_sys`。
pub fn resampler_side_delay_samples(cfg: &DualRateConfig) -> Result<usize> {
    if cfg.resampler_taps_per_phase == 0 || cfg.lf_factor == 0 {
        bail!("重采样器抽头数和降采样倍数必须 > 0");
    }
    cfg.resampler_taps_per_phase
        .checked_mul(cfg.lf_factor)
        .and_then(|v| v.checked_sub(1))
        .context("重采样侧延迟样本数溢出")
}

/// 单个参考位输入声道的时域核对结果。
#[derive(Clone, Debug, Serialize)]
pub struct TimeDomainChannelReport {
    /// 内容输入索引（HF lane 0..n_hf-1 也是对应 HF 扬声器索引；其后为 sub 输入索引）。
    pub input: usize,
    /// 本输入声道实际使用的峰前窗宽（48 kHz 样本；可由角色窗口覆盖）。
    pub pre_window_samples: usize,
    /// 输入声道角色标签（HF lane 的 main/support 或 sub 输入；未提供时 unspecified）。
    pub role: String,
    /// 完整输出样本数。
    pub output_samples: usize,
    /// 完整输出（LF+HF）主峰样本 index。
    pub total_peak_sample: usize,
    /// 仅 LF 支路主峰样本 index（诊断）。
    pub lf_only_peak_sample: usize,
    /// 仅 HF 支路主峰样本 index（诊断）。
    pub hf_only_peak_sample: usize,
    /// 声明的完整输出主峰 index。
    pub expected_peak_sample: usize,
    /// 主峰窗外最大瞬时幅度相对总峰（dB）。
    pub pre_peak_db: f64,
    /// 主峰窗外能量相对全输出能量（dB）。
    pub pre_energy_db: f64,
    /// 峰前窗外绝对能量（dB，相对单位脉冲输出能量；仅供分解诊断，不是 SPL 或 Dirac 认证）。
    pub pre_energy_abs_db: f64,
    /// 全输出绝对能量（dB，相对单位脉冲输出能量；用于判断峰前比变化来自分子还是分母）。
    pub total_energy_abs_db: f64,
}

/// 参考位时域核对汇总。
#[derive(Clone, Debug, Serialize)]
pub struct AcousticReferenceReport {
    /// 被核对的位置 index。
    pub reference_position: usize,
    /// 输出主峰声明值（候选 D_sys + 重采样侧延迟）。
    pub expected_peak_sample: usize,
    /// 重采样器引入并须计入数字预算的侧延迟（48 kHz samples）。
    pub resampler_side_delay_samples: usize,
    /// 排除在“窗外”之外的峰前 2 ms 窗宽。
    pub pre_window_samples: usize,
    /// 各输入声道最差（最大）峰前瞬时幅度 dB。
    pub max_pre_peak_db: f64,
    /// 各输入声道最差（最大）峰前能量 dB。
    pub max_pre_energy_db: f64,
    /// 所用内部上限（dB），明确非 Dirac 认证。
    pub limit_pre_peak_db: f64,
    /// 所用内部上限（dB）。
    pub limit_pre_energy_db: f64,
    /// 逐输入声道明细。
    pub channels: Vec<TimeDomainChannelReport>,
}

/// 多个测点声学时域风险报告的最差峰前幅度/能量摘要（仅披露，不参与门控/排序/资格）。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AcousticRiskWorst {
    /// 全部报告全部输入声道中最大的峰前瞬时幅度（dB）。
    pub worst_pre_peak_db: f64,
    /// 该最大值在输入 reports 切片中的下标（不是 PlantSet 参考位编号）。
    pub worst_pre_peak_position: usize,
    /// 对应输入声道 index。
    pub worst_pre_peak_input: usize,
    /// 对应输入声道角色标签（main/support/sub/unspecified 等）。
    pub worst_pre_peak_role: String,
    /// 全部报告全部输入声道中最大的峰前能量（dB）。
    pub worst_pre_energy_db: f64,
    pub worst_pre_energy_position: usize,
    pub worst_pre_energy_input: usize,
    pub worst_pre_energy_role: String,
    /// 报告所用内部峰前幅度/能量上限（dB，仅内部工程阈值，不是 Dirac 标准）。
    pub limit_pre_peak_db: f64,
    pub limit_pre_energy_db: f64,
    pub worst_pre_peak_exceeds_internal_limit: bool,
    pub worst_pre_energy_exceeds_internal_limit: bool,
    /// 最差峰前幅度/能量相对内部评价线的最大超出量（dB；线内为 0，线外 >0）。
    /// 仅内部风险披露与候选排序诊断，不是 Dirac 认证，不改门控/资格。
    pub worst_excess_db: f64,
}

/// 从逐测点风险报告汇总最差峰前幅度/能量及其位置/输入/角色。
/// 空报告、空声道或无非有限数值时返回 None；只做汇总，不改变报告或门控。
pub fn worst_acoustic_risk(reports: &[AcousticReferenceReport]) -> Option<AcousticRiskWorst> {
    let mut peak: Option<(f64, usize, usize, String)> = None;
    let mut energy: Option<(f64, usize, usize, String)> = None;
    let mut limits: Option<(f64, f64)> = None;
    for (position, report) in reports.iter().enumerate() {
        if limits.is_none()
            && report.limit_pre_peak_db.is_finite()
            && report.limit_pre_energy_db.is_finite()
        {
            limits = Some((report.limit_pre_peak_db, report.limit_pre_energy_db));
        }
        for channel in &report.channels {
            if channel.pre_peak_db.is_finite()
                && peak
                    .as_ref()
                    .is_none_or(|(worst, _, _, _)| channel.pre_peak_db > *worst)
            {
                peak = Some((
                    channel.pre_peak_db,
                    position,
                    channel.input,
                    channel.role.clone(),
                ));
            }
            if channel.pre_energy_db.is_finite()
                && energy
                    .as_ref()
                    .is_none_or(|(worst, _, _, _)| channel.pre_energy_db > *worst)
            {
                energy = Some((
                    channel.pre_energy_db,
                    position,
                    channel.input,
                    channel.role.clone(),
                ));
            }
        }
    }
    let (peak_db, peak_position, peak_input, peak_role) = peak?;
    let (energy_db, energy_position, energy_input, energy_role) = energy?;
    let (limit_peak, limit_energy) = limits?;
    Some(AcousticRiskWorst {
        worst_pre_peak_db: peak_db,
        worst_pre_peak_position: peak_position,
        worst_pre_peak_input: peak_input,
        worst_pre_peak_role: peak_role,
        worst_pre_energy_db: energy_db,
        worst_pre_energy_position: energy_position,
        worst_pre_energy_input: energy_input,
        worst_pre_energy_role: energy_role,
        limit_pre_peak_db: limit_peak,
        limit_pre_energy_db: limit_energy,
        worst_pre_peak_exceeds_internal_limit: peak_db > limit_peak,
        worst_pre_energy_exceeds_internal_limit: energy_db > limit_energy,
        worst_excess_db: (peak_db - limit_peak)
            .max(energy_db - limit_energy)
            .max(0.0),
    })
}

/// 最差声学风险相对内部峰/能量线的最大超出量（dB，线内为 0，线外 >0）。
/// 仅用于多点候选在均未过内部线时按风险严重程度排序，不改变 met_gate/资格或内部线判定。
pub fn acoustic_risk_excess_db(worst: &AcousticRiskWorst) -> f64 {
    worst.worst_excess_db
}

/// 最差声学风险是否同时不超过内部峰前幅度/能量评价线（仅内部候选评价/披露，不是 Dirac 认证）。
pub fn acoustic_risk_within_internal_line(worst: &AcousticRiskWorst) -> bool {
    !worst.worst_pre_peak_exceeds_internal_limit && !worst.worst_pre_energy_exceeds_internal_limit
}

fn down(x: &[f64], factor: usize, taps: usize, cutoff: f64) -> Result<Vec<f64>> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut r =
        RationalResampler::new(factor as u32, 1, taps, cutoff).context("构建降采样器失败")?;
    let n = r.output_len_for(xf.len());
    let mut out = vec![0.0f32; n];
    let got = r.process(&xf, &mut out);
    out.truncate(got);
    Ok(out.iter().map(|v| *v as f64).collect())
}

fn up(x: &[f64], factor: usize, taps: usize, cutoff: f64) -> Result<Vec<f64>> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut r =
        RationalResampler::new(1, factor as u32, taps, cutoff).context("构建升采样器失败")?;
    let n = r.output_len_for(xf.len());
    let mut out = vec![0.0f32; n];
    let got = r.process(&xf, &mut out);
    out.truncate(got);
    Ok(out.iter().map(|v| *v as f64).collect())
}

fn fft_conv(a: &[f64], b: &[f64]) -> Vec<f64> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let need = a.len() + b.len().saturating_sub(1);
    let mut n = 1usize;
    while n < need {
        n <<= 1;
    }
    let fft = Fft::new(n);
    let mut ab = vec![Cx::new(0.0, 0.0); n];
    let mut bb = vec![Cx::new(0.0, 0.0); n];
    for (i, v) in a.iter().enumerate() {
        ab[i].re = *v;
    }
    for (i, v) in b.iter().enumerate() {
        bb[i].re = *v;
    }
    fft.forward(&mut ab);
    fft.forward(&mut bb);
    for i in 0..n {
        ab[i] *= bb[i];
    }
    fft.inverse(&mut ab);
    ab.into_iter().map(|v| v.re).collect()
}

fn add_into(dst: &mut Vec<f64>, src: &[f64]) {
    if dst.len() < src.len() {
        dst.resize(src.len(), 0.0);
    }
    for (i, v) in src.iter().enumerate() {
        dst[i] += *v;
    }
}

/// 单个输入声道在进入 plant 卷积之前的预计算信号（与评估参考座位无关）。
struct PreparedInput {
    /// HF 支路（HF FIR → 高通 → 重采样侧延迟）信号；sub 输入为 None。
    hf_before_plant: Option<Vec<f64>>,
}

/// 所有输入声道的 plant 前信号缓存；多座位评估时只构建一次，避免逐座位重复重采样/分频/卷积。
struct PreparedSimulation {
    inputs: Vec<PreparedInput>,
    /// 逐输入声道、逐扬声器的 LF 支路（已上采样）信号；基线固定，候选共享同一 Arc。
    lf_before_plant: std::sync::Arc<Vec<Vec<Vec<f64>>>>,
    /// 逐评估位置、逐扬声器的 plant IR（时域），跨输入复用，避免每输入重复逆变换；
    /// 候选评价共享只读基线时用 Arc 克隆指针，不整份复制大向量。
    h_ir: std::sync::Arc<Vec<Vec<Vec<f64>>>>,
    /// 可选：逐评估位置、逐输入声道的 LF 支路经 plant 后的时域输出缓存（跨候选复用）。
    lf_out: Option<std::sync::Arc<Vec<Vec<Vec<f64>>>>>,
}

/// 与候选 HF FIR 无关的时域预计算（LF 解、分频、重采样参数与 plant 固定时可在多候选间复用）。
/// 口径与 [`prepare_simulation`] 相同：LF 支路已下采样→LF FIR→上采样；plant IR 由频域响应逆变换。
pub struct AcousticRiskPreparedBase {
    impulse_samples: usize,
    input_end: usize,
    lf_before_plant: std::sync::Arc<Vec<Vec<Vec<f64>>>>,
    h_ir: std::sync::Arc<Vec<Vec<Vec<f64>>>>,
    /// 可选：逐评估位置、逐输入声道的 LF 支路经 plant 后的时域输出（与候选 HF 无关，可跨候选复用）。
    lf_out: Option<std::sync::Arc<Vec<Vec<Vec<f64>>>>>,
}

/// 准备跨候选复用的 LF/plant 时域基线；只依赖 LF 解与 plant，不依赖 HF FIR。
/// 同时预计算逐位置/逐输入的 LF 经 plant 时域输出，候选只重建 HF 支路即可复核总输出。
pub fn prepare_plan_acoustic_risk_base(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    include_sub_inputs: bool,
    impulse_samples: usize,
) -> Result<AcousticRiskPreparedBase> {
    prepare_plan_acoustic_risk_base_inner(
        plants,
        cfg,
        xover,
        lf,
        include_sub_inputs,
        impulse_samples,
        true,
    )
}

fn prepare_plan_acoustic_risk_base_inner(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    include_sub_inputs: bool,
    impulse_samples: usize,
    compute_lf_out: bool,
) -> Result<AcousticRiskPreparedBase> {
    plants.validate(cfg)?;
    ensure!(!plants.positions.is_empty(), "至少需要一个测量位置");
    if impulse_samples == 0 || impulse_samples > (1usize << 20) {
        bail!("impulse_samples 必须落在 1..=1048576");
    }
    if lf.filters.len() != plants.n_speakers
        || lf.filters.iter().any(|r| r.len() != plants.n_inputs)
    {
        bail!("LF 解维度与 plant 不符");
    }
    let input_end = if include_sub_inputs {
        plants.n_inputs
    } else {
        plants.n_hf_speakers
    };
    let factor = cfg.lf_factor;
    let taps = cfg.resampler_taps_per_phase;
    let cutoff = cfg.resampler_cutoff_norm;
    let mut x = vec![0.0f64; impulse_samples];
    x[0] = 1.0;
    let lp = xover.process(&x, false);
    let low = down(&lp, factor, taps, cutoff)?;
    let h_ir: Vec<Vec<Vec<f64>>> = plants
        .positions
        .iter()
        .map(|position| {
            position
                .h
                .iter()
                .map(|h| Fft::new(cfg.nfft).irfft(h))
                .collect()
        })
        .collect();
    let mut lf_before_plant = Vec::with_capacity(input_end);
    for input in 0..input_end {
        let mut per_speaker = Vec::with_capacity(lf.filters.len());
        for filter in &lf.filters {
            let w_low = fft_conv(&low, &filter[input]);
            per_speaker.push(up(&w_low, factor, taps, cutoff)?);
        }
        lf_before_plant.push(per_speaker);
    }
    let lf_out = if compute_lf_out {
        let mut per_position = Vec::with_capacity(h_ir.len());
        for reference_irs in &h_ir {
            let mut per_input = Vec::with_capacity(input_end);
            for input in 0..input_end {
                let mut acc: Vec<f64> = Vec::new();
                for (s, u) in lf_before_plant[input].iter().enumerate() {
                    let h_ir_s = reference_irs
                        .get(s)
                        .context("LF 基线 plant IR 缺少扬声器")?;
                    let y = fft_conv(u, h_ir_s);
                    add_into(&mut acc, &y);
                }
                per_input.push(acc);
            }
            per_position.push(per_input);
        }
        Some(per_position)
    } else {
        None
    };
    Ok(AcousticRiskPreparedBase {
        impulse_samples,
        input_end,
        lf_before_plant: std::sync::Arc::new(lf_before_plant),
        h_ir: std::sync::Arc::new(h_ir),
        lf_out: lf_out.map(std::sync::Arc::new),
    })
}

fn assemble_prepared_simulation(
    base: &AcousticRiskPreparedBase,
    cfg: &DualRateConfig,
    xover: &Crossover,
    hf: &HfSolution,
) -> Result<PreparedSimulation> {
    let side = resampler_side_delay_samples(cfg)?;
    let mut x = vec![0.0f64; base.impulse_samples];
    x[0] = 1.0;
    let mut inputs = Vec::with_capacity(base.input_end);
    for input in 0..base.input_end {
        let hf_before_plant = if input < hf.fir.len() {
            let hf_sig = fft_conv(&hf.fir[input], &x);
            let hp = xover.process(&hf_sig, true);
            let mut delayed = vec![0.0f64; side];
            delayed.extend(hp);
            Some(delayed)
        } else {
            None
        };
        inputs.push(PreparedInput { hf_before_plant });
    }
    Ok(PreparedSimulation {
        inputs,
        lf_before_plant: std::sync::Arc::clone(&base.lf_before_plant),
        h_ir: std::sync::Arc::clone(&base.h_ir),
        lf_out: base.lf_out.clone(),
    })
}

fn prepare_simulation(
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    plants: &PlantSet,
    input_end: usize,
    impulse_samples: usize,
) -> Result<PreparedSimulation> {
    let include_sub_inputs = input_end == plants.n_inputs;
    let base = prepare_plan_acoustic_risk_base_inner(
        plants,
        cfg,
        xover,
        lf,
        include_sub_inputs,
        impulse_samples,
        false,
    )?;
    ensure!(
        base.input_end == input_end,
        "预计算输入声道数 {} 与请求 {} 不一致",
        base.input_end,
        input_end
    );
    assemble_prepared_simulation(&base, cfg, xover, hf)
}

fn simulate_prepared(
    reference: usize,
    input: usize,
    prepared: &PreparedSimulation,
) -> Result<(Vec<f64>, usize, usize)> {
    let prepared_input = prepared
        .inputs
        .get(input)
        .context("预计算时域信号缺少输入声道")?;
    let reference_irs = prepared
        .h_ir
        .get(reference)
        .context("预计算 plant IR 缺少参考位置")?;
    let lf_before_plant = prepared
        .lf_before_plant
        .get(input)
        .context("预计算 LF 信号缺少输入声道")?;
    let lf_out: Vec<f64> = match prepared
        .lf_out
        .as_ref()
        .and_then(|all| all.get(reference))
        .and_then(|per_input| per_input.get(input))
    {
        Some(cached) => cached.clone(),
        None => {
            let mut computed: Vec<f64> = Vec::new();
            for (s, u) in lf_before_plant.iter().enumerate() {
                let h_ir = reference_irs.get(s).context("预计算 plant IR 缺少扬声器")?;
                let y = fft_conv(u, h_ir);
                add_into(&mut computed, &y);
            }
            computed
        }
    };
    let hf_out = match &prepared_input.hf_before_plant {
        Some(delayed) => {
            let h_ir_i = reference_irs
                .get(input)
                .context("预计算 plant IR 缺少 HF 输入")?;
            fft_conv(delayed, h_ir_i)
        }
        None => Vec::new(),
    };
    // 调用方只需要 LF/HF 各自的主峰位置与完整 total；直接返回峰值下标避免再克隆两份大向量。
    let lf_only_peak = peak_index(&lf_out);
    let hf_only_peak = peak_index(&hf_out);
    let mut total = lf_out;
    add_into(&mut total, &hf_out);
    Ok((total, lf_only_peak, hf_only_peak))
}

fn peak_index(y: &[f64]) -> usize {
    y.iter()
        .enumerate()
        .max_by(|a, b| {
            a.1.abs()
                .partial_cmp(&b.1.abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn waveform_metrics(
    y: &[f64],
    expected_peak: usize,
    pre_window: usize,
) -> Result<(usize, f64, f64, f64, f64)> {
    ensure!(!y.is_empty(), "时域输出为空");
    ensure!(y.iter().all(|v| v.is_finite()), "时域输出含非有限值");
    let peak = peak_index(y);
    let peak_mag = y[peak].abs();
    ensure!(peak_mag > 1e-300, "时域输出总峰为零，无法核对声明延迟");
    let cut = peak.saturating_sub(pre_window);
    let max_pre = y[..cut].iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let pre_energy: f64 = y[..cut].iter().map(|v| v * v).sum();
    let total_energy: f64 = y.iter().map(|v| v * v).sum();
    let pre_peak_db = if max_pre > 0.0 {
        (20.0 * (max_pre / peak_mag).log10()).max(-300.0)
    } else {
        -300.0
    };
    let pre_energy_db = if pre_energy > 0.0 {
        (10.0 * (pre_energy / total_energy.max(1e-300)).log10()).max(-300.0)
    } else {
        -300.0
    };
    let pre_energy_abs_db = 10.0 * pre_energy.max(1e-300).log10();
    let total_energy_abs_db = 10.0 * total_energy.max(1e-300).log10();
    let _ = expected_peak;
    Ok((
        peak,
        pre_peak_db,
        pre_energy_db,
        pre_energy_abs_db,
        total_energy_abs_db,
    ))
}

/// 对参考位实际多速率时域链做内部导出核对。
///
/// 该函数假定 `h` 是已按时间原点对齐的 plant 复频响（单位脉冲卷积后的直达主峰在
/// 原点）；若实测 IR 带传播/对齐偏移，应先把参考直达峰对齐后再调用。
pub fn verify_selected_plan_acoustic_reference(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
) -> Result<AcousticReferenceReport> {
    verify_selected_plan_acoustic_reference_impl(
        plants, cfg, xover, lf, hf, options, true, false, None, None,
    )
}

/// 与 [`verify_selected_plan_acoustic_reference`] 相同，但不把峰前超限当错误，用于风险报告披露。
pub fn verify_selected_plan_acoustic_reference_for_risk(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
) -> Result<AcousticReferenceReport> {
    verify_selected_plan_acoustic_reference_impl(
        plants, cfg, xover, lf, hf, options, false, true, None, None,
    )
}

fn verify_selected_plan_acoustic_reference_impl(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
    enforce_limits: bool,
    include_sub_inputs: bool,
    prepared: Option<&PreparedSimulation>,
    reference_override: Option<usize>,
) -> Result<AcousticReferenceReport> {
    plants.validate(cfg)?;
    if options.impulse_samples == 0 || options.impulse_samples > (1usize << 20) {
        bail!("impulse_samples 必须落在 1..=1048576");
    }
    if !options.max_pre_peak_db.is_finite() || !options.max_pre_energy_db.is_finite() {
        bail!("时域内部阈值必须有限");
    }
    let n_s = plants.n_speakers;
    let n_i = plants.n_inputs;
    let n_hf = plants.n_hf_speakers;
    let input_end = if include_sub_inputs { n_i } else { n_hf };
    if !options.channel_pre_window_samples.is_empty()
        && options.channel_pre_window_samples.len() != input_end
    {
        bail!(
            "channel_pre_window_samples 数量 {} 必须等于输入声道数 {}",
            options.channel_pre_window_samples.len(),
            input_end
        );
    }
    if options.channel_pre_window_samples.contains(&0) {
        bail!("channel_pre_window_samples 必须全部 > 0");
    }
    if !options.channel_role_labels.is_empty() && options.channel_role_labels.len() != input_end {
        bail!(
            "channel_role_labels 数量 {} 必须等于输入声道数 {}",
            options.channel_role_labels.len(),
            input_end
        );
    }
    if lf.filters.len() != n_s || lf.filters.iter().any(|r| r.len() != n_i) {
        bail!("LF 解维度与 plant 不符");
    }
    if hf.fir.len() != n_hf || hf.fir.iter().any(|r| r.is_empty()) {
        bail!("HF FIR 路数/长度与声明的 n_hf_speakers 不符");
    }
    let side = resampler_side_delay_samples(cfg)?;
    let expected = cfg.target_delay.saturating_add(side);
    let reference = match reference_override {
        Some(position) => {
            ensure!(
                position < plants.n_positions(),
                "评估参考位置下标 {position} 越界（共 {} 个位置）",
                plants.n_positions()
            );
            position
        }
        None => reference_position(plants),
    };
    let prepared_owned;
    let prepared = match prepared {
        Some(cache) => cache,
        None => {
            prepared_owned = prepare_simulation(
                cfg,
                xover,
                lf,
                hf,
                plants,
                input_end,
                options.impulse_samples,
            )?;
            &prepared_owned
        }
    };
    let mut channels = Vec::with_capacity(n_hf);
    let mut max_pre_peak = f64::NEG_INFINITY;
    let mut max_pre_energy = f64::NEG_INFINITY;
    for input in 0..input_end {
        let (total, lf_only_peak, hf_only_peak) = simulate_prepared(reference, input, prepared)
            .with_context(|| format!("模拟参考位输入 {input} 失败"))?;
        let (peak, pre_peak_db, pre_energy_db, pre_energy_abs_db, total_energy_abs_db, pre_window) = {
            let pre_window = options
                .channel_pre_window_samples
                .get(input)
                .copied()
                .unwrap_or(options.pre_window_samples);
            waveform_metrics(&total, expected, pre_window)
                .map(|m| (m.0, m.1, m.2, m.3, m.4, pre_window))?
        };
        // HF 输入与 HF 对齐后的声明总峰一致；sub 输入只有 LF 支路，其峰时刻不等于 HF 对齐峰，
        // 风险模式下以实际主峰为基准计算峰前窗，不把该差异当失败。
        if input < n_hf {
            ensure!(
                peak == expected,
                "输入 {input}: 完整时域主峰 {peak} != 声明总峰 {expected}（D_sys {} + 重采样侧延迟 {side}）",
                cfg.target_delay
            );
        }
        if enforce_limits {
            ensure!(
                pre_peak_db <= options.max_pre_peak_db,
                "输入 {input}: 峰前窗外最大幅度 {pre_peak_db:.3} dB > 内部线 {:.3} dB",
                options.max_pre_peak_db
            );
            ensure!(
                pre_energy_db <= options.max_pre_energy_db,
                "输入 {input}: 峰前窗外能量 {pre_energy_db:.3} dB > 内部线 {:.3} dB",
                options.max_pre_energy_db
            );
        }
        max_pre_peak = max_pre_peak.max(pre_peak_db);
        max_pre_energy = max_pre_energy.max(pre_energy_db);
        channels.push(TimeDomainChannelReport {
            input,
            pre_window_samples: pre_window,
            role: options
                .channel_role_labels
                .get(input)
                .cloned()
                .unwrap_or_else(|| "unspecified".to_string()),
            output_samples: total.len(),
            total_peak_sample: peak,
            lf_only_peak_sample: lf_only_peak,
            hf_only_peak_sample: hf_only_peak,
            expected_peak_sample: if input < n_hf { expected } else { peak },
            pre_peak_db,
            pre_energy_db,
            pre_energy_abs_db,
            total_energy_abs_db,
        });
    }
    Ok(AcousticReferenceReport {
        reference_position: reference,
        expected_peak_sample: expected,
        resampler_side_delay_samples: side,
        pre_window_samples: options.pre_window_samples,
        max_pre_peak_db: max_pre_peak,
        max_pre_energy_db: max_pre_energy,
        limit_pre_peak_db: options.max_pre_peak_db,
        limit_pre_energy_db: options.max_pre_energy_db,
        channels,
    })
}

/// 对每个测量位置分别作为参考座位做与单参考位完全同口径的合成声学时域核对。
/// 仅改变“选哪个座位作为评估参考”，不会改滤波器、目标或plant；返回顺序与测量位置一致。
/// 注意：这是合成声学风险展示，不是数字预算/真实多点/Dirac认证。
pub fn verify_selected_plan_acoustic_positions(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
) -> Result<Vec<AcousticReferenceReport>> {
    verify_selected_plan_acoustic_positions_impl(
        plants, cfg, xover, lf, hf, options, true, false, None,
    )
}

/// 与 [`verify_selected_plan_acoustic_positions`] 相同，但不把超限当错误，用于多座位风险报告披露。
pub fn verify_selected_plan_acoustic_positions_for_risk(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
) -> Result<Vec<AcousticReferenceReport>> {
    verify_selected_plan_acoustic_positions_impl(
        plants, cfg, xover, lf, hf, options, false, true, None,
    )
}

/// 与 [`verify_selected_plan_acoustic_positions_for_risk`] 相同，但复用 [`prepare_plan_acoustic_risk_base`]
/// 预计算的 LF/plant 基线（只对 seed LF 计算一次），每候选仅重建与 HF FIR 相关的支路信号。
/// 调用方须保证 base、plants、cfg、xover、lf 与候选 HF 对应的同一设计上下文；维度/impulse_samples
/// 不一致时返回 Err。结果与逐候选重新 prepare_simulation 的同口径计算结果一致。
pub fn verify_prepared_plan_acoustic_risk_positions(
    base: &AcousticRiskPreparedBase,
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
) -> Result<Vec<AcousticReferenceReport>> {
    verify_selected_plan_acoustic_positions_impl(
        plants,
        cfg,
        xover,
        lf,
        hf,
        options,
        false,
        true,
        Some(base),
    )
}

fn verify_selected_plan_acoustic_positions_impl(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    lf: &LfSolution,
    hf: &HfSolution,
    options: &AcousticReferenceCheckOptions,
    enforce_limits: bool,
    include_sub_inputs: bool,
    prepared_base: Option<&AcousticRiskPreparedBase>,
) -> Result<Vec<AcousticReferenceReport>> {
    ensure!(!plants.positions.is_empty(), "至少需要一个测量位置");
    plants.validate(cfg)?;
    if options.impulse_samples == 0 || options.impulse_samples > (1usize << 20) {
        bail!("impulse_samples 必须落在 1..=1048576");
    }
    if lf.filters.len() != plants.n_speakers
        || lf.filters.iter().any(|r| r.len() != plants.n_inputs)
    {
        bail!("LF 解维度与 plant 不符");
    }
    if hf.fir.len() != plants.n_hf_speakers || hf.fir.iter().any(|r| r.is_empty()) {
        bail!("HF FIR 路数/长度与声明的 n_hf_speakers 不符");
    }
    let input_end = if include_sub_inputs {
        plants.n_inputs
    } else {
        plants.n_hf_speakers
    };
    let prepared = match prepared_base {
        Some(base) => {
            ensure!(
                base.input_end == input_end,
                "预计算基线输入声道数 {} 与请求 {input_end} 不一致",
                base.input_end
            );
            ensure!(
                base.impulse_samples == options.impulse_samples,
                "预计算基线 impulse_samples {} 与请求 {} 不一致",
                base.impulse_samples,
                options.impulse_samples
            );
            ensure!(
                base.lf_before_plant.len() == input_end
                    && base
                        .lf_before_plant
                        .iter()
                        .all(|r| r.len() == plants.n_speakers),
                "预计算基线 LF 维度不匹配"
            );
            ensure!(
                base.h_ir.len() == plants.positions.len()
                    && base.h_ir.iter().all(|r| r.len() == plants.n_speakers),
                "预计算基线 plant IR 维度不匹配"
            );
            if let Some(lf_out) = &base.lf_out {
                ensure!(
                    lf_out.len() == plants.positions.len()
                        && lf_out.iter().all(|r| r.len() == input_end),
                    "预计算基线 LF 时域输出维度不匹配"
                );
            }
            assemble_prepared_simulation(base, cfg, xover, hf)?
        }
        None => prepare_simulation(
            cfg,
            xover,
            lf,
            hf,
            plants,
            input_end,
            options.impulse_samples,
        )?,
    };
    let mut reports = Vec::with_capacity(plants.positions.len());
    for position in 0..plants.positions.len() {
        // 逐位置报告只改“评估参考位”下标（reference_override），不再克隆整个 PlantSet 并改写权重。
        let mut report = verify_selected_plan_acoustic_reference_impl(
            plants,
            cfg,
            xover,
            lf,
            hf,
            options,
            enforce_limits,
            include_sub_inputs,
            Some(&prepared),
            Some(position),
        )
        .with_context(|| format!("合成声学参考核对位置 {position} 失败"))?;
        report.reference_position = position;
        reports.push(report);
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_gate_accepts_clean_peak_and_rejects_early_lobe() {
        let mut y = vec![0.0f64; 256];
        y[80] = 1.0;
        y[10] = 0.001;
        let (peak, amp, en, pre_abs, total_abs) = waveform_metrics(&y, 80, 24).unwrap();
        assert_eq!(peak, 80);
        assert!(amp <= INTERNAL_PRE_PEAK_LIMIT_DB);
        assert!(en <= INTERNAL_PRE_ENERGY_LIMIT_DB);
        assert!(pre_abs <= total_abs);
        assert!(total_abs.is_finite());
        y[30] = 0.05; // 在 2ms 窗外（80-24=56 → 仅 0..56 属窗外）
        let (_, amp, en, _, _) = waveform_metrics(&y, 80, 24).unwrap();
        assert!(amp > INTERNAL_PRE_PEAK_LIMIT_DB);
        assert!(en > INTERNAL_PRE_ENERGY_LIMIT_DB);
    }

    #[test]
    fn waveform_gate_rejects_zero_and_non_finite() {
        assert!(waveform_metrics(&[0.0; 16], 8, 4).is_err());
        let mut y = vec![0.0; 16];
        y[4] = f64::NAN;
        assert!(waveform_metrics(&y, 4, 2).is_err());
    }

    fn test_channel(
        input: usize,
        role: &str,
        pre_peak_db: f64,
        pre_energy_db: f64,
    ) -> TimeDomainChannelReport {
        TimeDomainChannelReport {
            input,
            pre_window_samples: 96,
            role: role.to_string(),
            output_samples: 1024,
            total_peak_sample: 600,
            lf_only_peak_sample: 600,
            hf_only_peak_sample: 600,
            expected_peak_sample: 600,
            pre_peak_db,
            pre_energy_db,
            pre_energy_abs_db: -80.0,
            total_energy_abs_db: -20.0,
        }
    }

    fn test_report(
        reference_position: usize,
        channels: Vec<TimeDomainChannelReport>,
    ) -> AcousticReferenceReport {
        AcousticReferenceReport {
            reference_position,
            expected_peak_sample: 600,
            resampler_side_delay_samples: 255,
            pre_window_samples: 96,
            max_pre_peak_db: channels
                .iter()
                .map(|c| c.pre_peak_db)
                .fold(f64::NEG_INFINITY, f64::max),
            max_pre_energy_db: channels
                .iter()
                .map(|c| c.pre_energy_db)
                .fold(f64::NEG_INFINITY, f64::max),
            limit_pre_peak_db: INTERNAL_PRE_PEAK_LIMIT_DB,
            limit_pre_energy_db: INTERNAL_PRE_ENERGY_LIMIT_DB,
            channels,
        }
    }

    #[test]
    fn worst_acoustic_risk_summarizes_positions_inputs_and_roles() {
        let reports = vec![
            test_report(
                0,
                vec![
                    test_channel(0, "main", -50.0, -48.0),
                    test_channel(1, "sub", -42.0, -41.0),
                ],
            ),
            test_report(
                1,
                vec![
                    test_channel(0, "support", -39.0, -38.0),
                    test_channel(1, "sub", -44.0, -40.5),
                ],
            ),
        ];
        let worst =
            worst_acoustic_risk(&reports).expect("non-empty reports must yield worst summary");
        assert_eq!(worst.worst_pre_peak_db, -39.0);
        assert_eq!(worst.worst_pre_peak_position, 1);
        assert_eq!(worst.worst_pre_peak_input, 0);
        assert_eq!(worst.worst_pre_peak_role, "support");
        assert_eq!(worst.worst_pre_energy_db, -38.0);
        assert_eq!(worst.worst_pre_energy_position, 1);
        assert_eq!(worst.worst_pre_energy_input, 0);
        assert_eq!(worst.worst_pre_energy_role, "support");
        assert_eq!(worst.limit_pre_peak_db, INTERNAL_PRE_PEAK_LIMIT_DB);
        assert_eq!(worst.limit_pre_energy_db, INTERNAL_PRE_ENERGY_LIMIT_DB);
        assert!(worst.worst_pre_peak_exceeds_internal_limit);
        assert!(worst.worst_pre_energy_exceeds_internal_limit);
        assert_eq!(worst.worst_excess_db, 2.0);
        assert_eq!(acoustic_risk_excess_db(&worst), 2.0);
        assert!(!acoustic_risk_within_internal_line(&worst));
        let mut compliant = worst.clone();
        compliant.worst_pre_peak_db = -41.0;
        compliant.worst_pre_energy_db = -41.0;
        compliant.worst_pre_peak_exceeds_internal_limit = false;
        compliant.worst_pre_energy_exceeds_internal_limit = false;
        compliant.worst_excess_db = 0.0;
        assert_eq!(acoustic_risk_excess_db(&compliant), 0.0);
        assert!(acoustic_risk_within_internal_line(&compliant));
        assert!(worst_acoustic_risk(&[]).is_none());
        assert!(worst_acoustic_risk(&[test_report(0, Vec::new())]).is_none());
    }
}
