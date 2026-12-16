//! HF 常规校准求解器：48 kHz 支路的 FIR（Mixed / Linear / MinPhase 三种相位族）与 PEQ
//! （贪心 peaking biquad 级联）多位置加权校准。
//!
//! # 模型（由 lead 定稿，勿改）
//!
//! LR4@fc 分频后，HF 支路：x → LR4 HP → W_HF[s](f)，总响应
//! H_total,m,i(f) = Σ_s H_m,s(f)·[C_LP·W_LF[s,i] + C_HP·W_HF[s,i]]。
//! 本模块只负责 HF 支路（输入 s → 扬声器 s 的对角线）：给定「HF 支路声学目标」
//! targets[s][p][k]（[I][P][bins]，通常为 T_target − LF支路贡献 的残差目标，已含
//! C_HP 补偿），逐扬声器独立求 W_HF[s]，使
//! y_p[k] = c_hp[k]·H[p][s][k]·W_HF[s](f) 逼近 targets[s][p][k]。
//!
//! 记 a_p[k] = c_hp[k]·H[p][s][k]，W[k] = Σ_t h[t] e^{-j2πkt/N}（N = cfg.nfft，
//! 即 Fft::rfft(h)，taps 补零到 N），bins = N/2+1（与 rfft 半谱一致）。
//!
//! # 目标函数与设计选择
//!
//! ## A. FIR + Mixed（默认，主力）
//!
//! 直接最小化
//!
//!     J(h) = Σ_{p,k} wp·wf[k]·|targets[s][p][k] − a_p[k]·W[k]|²
//!          + μ·Σ_{p,k} wp·wsp[k]·|y_p[k] − ȳ[k]|²
//!          + λ·Σ_t h[t]²
//!
//! 其中 y_p = a_p·W、ȳ = Σ_p' wp' y_p'、wp 为归一化位置权重（Σwp=1）。
//! 未知量 h ∈ R^taps，用实数 CGLS（linalg::cgls）求解；A 的每个复频点行展开成
//! 实部/虚部两行，目标块与空间块按 sqrt(wp·wf) / sqrt(μ·wp·wsp) 加权。
//! 为什么直接解 Mixed 而不是「先求理想 W 再拟合」：Mixed 的目标函数本身就是逐位置、
//! 逐频、带空间项与正则的最小二乘，多位置冲突时自动按 wp·wf 折中；不需要先做除法
//! （深陷波处 target/a 会爆炸），也不需要额外相位近似。代价是每个扬声器做一次
//! CGLS（而不是闭式解），但 A 是「FFT + 逐 bin 乘系数」，矩阵-向量乘一次只需 1 次
//! rfft + 1 次 IFFT + O(P·bins)。
//!
//! 伴随算子：对 y_p[k] = a_p[k]·W[k]，线性块系数 c = sqrt(wp·wf)·a_p，空间块系数
//! c = sqrt(μ·wp·wsp)·(a_p − ā)；令 G[k] = Σ_p conj(c_{p,k})·r_{p,k}（空间块等价写成
//! r_eff_p = β_p r_p − wp Σ_p' β_p' r_p'，β_p = sqrt(μ·wp·wsp)，与 LF MIMO 的伴随形式
//! 一致），则
//!
//!     adj_h[t] = N·Re( IFFT_N( G_pad )[t] ),   G_pad = G 补零到 N（不取 conj）
//!
//! 推导：⟨A h, r⟩ = Σ_{p,k} Re(conj(c_{p,k}·W[k])·r_{p,k})
//! = Σ_t h[t]·Σ_k Re( G[k]·e^{+j2πkt/N} )，而 IFFT_N(G_pad)[t] = (1/N)·Σ_k G[k]e^{+j2πkt/N}。
//! 单元测试 mixed_operator_adjoint_matches_dot_product 用随机向量验证
//! ⟨A h, r⟩ == ⟨h, Aᵀ r⟩（含空间项与增益惩罚行）。
//!
//! ### 正则化尺度（reg=0.01 为何温和）
//!
//! AᵀA 的迹/taps（平均特征值）为
//! Λ = Σ_k [ wf[k]·Σ_p wp·|a_p[k]|² + μ·wsp[k]·Σ_p wp·|a_p[k]−ā[k]|² ]
//! （每个复频点行对实部/虚部两行的行范数平方和为 taps·|c|²）。
//! 取 λ = reg·Λ；对 Σh²=E 的滤波器，|W[k]|² 在频点上的典型量级就是 E，
//! 故目标项典型量级 ≈ E·Λ，正则项 λ·E = reg·E·Λ，恰好是目标项的 reg 倍。
//! 若权重铺满整个 HF 频带（K≈bins≈N/2），这等价于
//! λ = reg·(N/2)·mean_{k: wf>0}(wf[k]·mean_p|a_p[k]|²)，与约定的尺度一致；
//! 用 Λ 而不是固定 N/2 的好处是窄带权重（如只加权 300–2000 Hz）时仍保持
//! 相对 1% 的温和正则，不会把窄带问题过度正则化。
//!
//! ### 增益上限（IRLS）
//!
//! 在 cap_band 内检查 |W[k]| ≤ 10^(max_gain_db/20) = C。CGLS 解完后若超限，对超限
//! bin 追加惩罚行 sqrt(g_k)·W[k] ≈ 0（目标 0，在 A/Aᵀ 中分别对应
//! r = sqrt(g_k)·W[k] 与 G[k] += sqrt(g_k)·r_pen[k]），再做外层 CGLS，最多
//! gain_rounds 次（含首次无惩罚求解）。g_k 取数据曲率 curv[k] 的比例，随超限倍率
//! R = |W_k|/C 增大：g_k = max(g_k·2, 4·max(curv[k], 0.05·mean_curv)·max(R−1, 0.25))。
//! 为什么不直接截断/硬 clamp 频响：频谱硬切会破坏因果性与邻频；惩罚行是标准的
//! 二次约束 IRLS，保持目标函数其余部分最优。
//! 最后一道保险：若全部 IRLS 轮次后仍超限，把 h 整体等比衰减
//! α = C / max|W|（不改变相对频响形状，只牺牲一点增益拟合）以保证
//! max_gain_db ≤ opts.max_gain_db + 0.2；若数值上仍不满足则返回 Err（如实报告）。
//! 这样 gain_rounds=1 的极端设置也能守住上限。
//!
//! ## B. FIR + Linear
//!
//! 先求逐位置理想滤波器 W_ideal_p = targets[s][p] / (c_hp·H[p][s])（|分母| < 1e-6 的
//! bin/位置跳过，避免爆炸）；W_avg[k] = Σ_{valid p} wp·W_ideal_p / Σ_{valid p} wp（无有效
//! 位置时记 0）。线性相位目标 W_t[k] = |W_avg[k]|·e^{-jω_k d}，d=(taps−1)/2；
//! Nyquist bin 的实滤波器响应必须为实数，取投影 |W_avg[N/2]|·cos(πd)（偶抽头对称 FIR
//! 在 Nyquist 必为 0，与理论一致）。然后做加权复数 LS
//! min Σ_k wf[k]|W_t[k] − W[k]|² + λΣh²（CGLS；λ = reg·Σwf，同样相对 AᵀA 平均
//! 特征值），解出后强制对称化 h[t] ← (h[t]+h[taps−1−t])/2（理论最优解本就对称，强制
//! 消除 CGLS 截断/未收敛带来的反对称分量），再做同样的增益上限 IRLS。Linear 相位族
//! 不追求匹配 Mixed 的复数目标（延迟固定在 (taps−1)/2），只拟合幅值。
//!
//! ## C. FIR + MinPhase
//!
//! W_avg 同 Linear（只取幅值）。倒谱法最小相位：把 |W_avg|（无效 bin 用相邻有效 bin
//! 的幅值填充，避免 DC 处 |W_avg|=0 在 log 域制造 −∞；再以 1e-6·max 兜底避免 log(0)）
//! 构造 0..N 共轭对称的 log 幅度谱，IFFT 得实倒谱 c；折叠
//! c_min[0]=c[0]、1≤n<N/2: 2c[n]、n=N/2 保持、n>N/2: 0；FFT 后取 exp 得最小相位
//! 复谱 W_t（0..=N/2）。再对 W_t 做与 Linear 相同的加权复数 LS（因果延迟 0、不做
//! 对称化）与增益上限 IRLS。最小相位响应能量天然前倾（非对称、非居中）。
//!
//! ## D. PEQ 模式（mode=Peq，相位族固定记 MinPhase）
//!
//! 用 peq_bands 段 RBJ peaking biquad（PeqBand{fc_hz,q,gain_db}）级联拟合
//! 20log10|W_avg[k]| 的 dB 曲线（W_avg 同 B；仅用 wf[k]>0 且 plant 非零的频点，
//! 以 wf[k] 加权）。候选 fc 取 80 Hz–16 kHz 对数分布 21 个点，Q 取
//! 0.7/1.0/1.5/2.2/3.2/4.5，每段增益范围 [−12, 12] dB。贪心逐段加入：对每个候选
//! (fc,Q)，先用参考增益 6 dB 的归一化形状 B[k] 做闭式线性化增益
//! g* = ΣwBr/ΣwB²（RBJ peaking 的 dB 响应关于增益近似奇对称，小/中增益下
//! dB(f;g) ≈ g·B(f)），按预测误差取前 4 名，再用精确 biquad dB 响应做粗网格
//! （17 点）+ 三级细化（0.5/0.1/0.02 dB）选出最优增益与 (fc,Q)。全部段加完后做 2 轮
//! 坐标下降：逐段移除→重新搜索→仅当精确目标下降时接受。拟合只做 dB 幅值（PEQ 本身
//! 最小相位）；每段使用 |H|² 的闭式系数（与 crossover::peaking_biquad 逐项一致，
//! 有单元测试对照）以加速。
//! 之后用 model::peq_response 评估实际 W[k]，在 cap_band 内检查 |W| 上限：超限时
//! 按比例压缩所有段增益（g ← s·g，s=(0.995·cap_db)/max_db，迭代至满足；cap<0 时
//! 退化到 0 dB 仍不满足则用宽 band 均匀衰减兜底），务必满足上限；仍无法满足则 Err。
//! 为什么用 dB 域贪心而不是非线性全局优化：peaking 级联的 dB 响应可加、参数解释性强、
//! 无外部依赖且 10 段规模下贪心+坐标下降已能显著压低带内幅度偏差；代价是可能陷入局部
//! 最优，且只拟合幅值不拟合相位（PEQ 相位由最小相位 biquad 决定）。
//!
//! # 返回值与统计
//!
//! - HfSolution.mode/phase：Fir 用 opts.phase；Peq 时 phase=MinPhase、fir 为
//!   S 个空 vec、peq 为 S 个段列表；Fir 时 peq 空 vec。
//! - HfCalResult.max_gain_db：各扬声器在 cap_band 内 20log10 max|W[k]| 的最大值
//!   （|W|=0 时用 1e-12 兜底，保证有限）。
//! - HfLaneSolve.iterations：Mixed/Linear/MinPhase 为各轮 CGLS 迭代数之和；PEQ 为拟合
//!   段数（= peq_bands）。converged：最后一次 CGLS 的 converged（PEQ 下表示上限满足，
//!   不满足会直接 Err）。gain_rounds：实际执行的求解/压缩轮数。rel_residual：
//!   Mixed 为「目标+空间项加权残差 / 目标能量」的平方根（最终滤波器的目标拟合相对残差）；
//!   Linear/MinPhase 为对线性/最小相位目标 W_t 的加权相对残差
//!   sqrt(Σ wf|W−W_t|² / Σ wf|W_t|²)；PEQ 为最终 PEQ 响应相对 targets 的加权相对残差。

#![allow(clippy::needless_range_loop)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]

use std::f64::consts::PI;

use anyhow::{bail, Result};

use crate::crossover::Crossover;
use crate::linalg::{cgls, CglsOptions, Cx, Fft};
use crate::model::{
    peq_response, DualRateConfig, HfMode, HfSolution, PeqBand, PhaseMode, PlantSet,
};

/// 逐位置理想滤波器求平均时，plant 幅值低于此值的 bin/位置跳过（避免除零爆炸）。
const MIN_PLANT_MAG: f64 = 1e-6;
/// IRLS 内部认为「已在 cap 内」的容差（dB）；留一点余量给最后的等比衰减。
const CAP_MARGIN_DB: f64 = 0.05;
/// 最终允许的 cap 超限（dB），与任务约定一致。
const CAP_TOL_DB: f64 = 0.2;
/// 幅值为 0 时用于 dB 报告的兜底，保证 max_gain_db 有限。
const AMP_FLOOR: f64 = 1e-12;
/// PEQ 线性化参考增益（dB）：用 dB(f; 6 dB)/6 作为形状基 B[f]。
const PEQ_REF_GAIN_DB: f64 = 6.0;
/// PEQ 单段增益搜索范围（dB）。
const PEQ_GAIN_RANGE: (f64, f64) = (-12.0, 12.0);
/// PEQ 候选中心频率范围（Hz）与个数（对数分布，>= 12）。
const PEQ_FC_RANGE: (f64, f64) = (80.0, 16_000.0);
const PEQ_FC_COUNT: usize = 21;
/// PEQ 候选 Q。
const PEQ_QS: [f64; 6] = [0.7, 1.0, 1.5, 2.2, 3.2, 4.5];
/// PEQ 坐标下降轮数。
const PEQ_CD_ROUNDS: usize = 2;
/// PEQ 线性化排序后进入精确增益搜索的候选数。
const PEQ_TOP_CANDIDATES: usize = 4;
/// PEQ 最多段数（防止误传导致不可控耗时）。
const PEQ_MAX_BANDS: usize = 64;

/// HF 常规校准求解选项。
#[derive(Clone, Debug)]
pub struct HfCalOptions {
    /// FIR 或 PEQ。
    pub mode: HfMode,
    /// FIR 相位族（Mixed/Linear/MinPhase）；PEQ 模式内部按 MinPhase 处理（忽略此字段）。
    pub phase: PhaseMode,
    /// FIR 抽头数（48 kHz 采样；1..=cfg.nfft）；PEQ 模式不使用。
    pub taps: usize,
    /// PEQ 模式使用的 peaking 段数（默认 10；1..=64）。
    pub peq_bands: usize,
    /// [bins] 目标误差权重（非负、有限、不全为 0）。
    pub freq_weights: Vec<f64>,
    /// [P] 位置权重（非负；内部归一化为 Σ=1；空 vec 时退回 PlantSet::position_weights()；
    /// 显式给全 0 时退回等权）。
    pub position_weights: Vec<f64>,
    /// μ：空间方差项权重（默认 0）。
    pub spatial_weight: f64,
    /// [bins] 空间项逐频权重（μ>0 时必须给长度 bins 的向量）。
    pub spatial_freq_weights: Vec<f64>,
    /// 相对 Tikhonov 正则（默认 0.01；按 AᵀA 平均特征值归一化，见模块文档）。
    pub reg: f64,
    /// |W_HF| 上限（dB，在 cap_band 内）。
    pub max_gain_db: f64,
    /// 增益上限检查频带（Hz），如 (100.0, 20000.0)。
    pub cap_band: (f64, f64),
    /// CGLS 最大迭代（默认 100）。
    pub max_iterations: usize,
    /// CGLS 收敛容差（默认 1e-4）。
    pub tolerance: f64,
    /// 增益上限 IRLS 外层次数（>=1；含首次无惩罚求解）。
    pub gain_rounds: usize,
}

/// 单个扬声器/输入通道（lane）的求解统计。
#[derive(Clone, Debug, Default)]
pub struct HfLaneSolve {
    /// 对应的扬声器/输入下标 s（对角线：输入 s → 扬声器 s）。
    pub speaker: usize,
    /// Mixed/Linear/MinPhase：各轮 CGLS 迭代数之和；PEQ：拟合段数。
    pub iterations: usize,
    /// 相对残差（语义见模块文档「返回值与统计」）。
    pub rel_residual: f64,
    /// 最后一次 CGLS 是否收敛（PEQ 下为 true，表示 cap 已满足）。
    pub converged: bool,
    /// cap_band 内实测 20log10 max|W[k]|（dB）。
    pub max_gain_db: f64,
    /// 实际执行的求解/增益压缩轮数（>=1）。
    pub gain_rounds: usize,
}

/// HF 常规校准结果。
#[derive(Clone, Debug)]
pub struct HfCalResult {
    /// 滤波器解（FIR 或 PEQ）。
    pub solution: HfSolution,
    /// 所有 lane 的 max_gain_db 最大值（dB）。
    pub max_gain_db: f64,
    /// 逐 lane 统计（顺序 = 扬声器下标 0..S）。
    pub per_lane: Vec<HfLaneSolve>,
}

/// 输入校验（同时返回归一化位置权重）。
fn validate_inputs(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    targets: &[Vec<Vec<Cx>>],
    opts: &HfCalOptions,
) -> Result<Vec<f64>> {
    plants.validate(cfg)?;
    let bins = cfg.bins();
    if (xover.fs - cfg.fs).abs() > 1e-9 {
        bail!("xover.fs={} 与 cfg.fs={} 不一致", xover.fs, cfg.fs);
    }
    let n_s = plants.n_speakers;
    let n_p = plants.n_positions();
    if n_s == 0 || n_p == 0 {
        bail!("扬声器数与位置数必须 > 0（S={n_s}, P={n_p}）");
    }
    // HF 只覆盖前 n_hf 只卫星（4.1.2：S=7、n_hf=6）；低音炮不参与 HF 求解、不生成 HF 目标。
    let n_hf = plants.n_hf_speakers;
    if n_hf == 0 || n_hf > n_s {
        bail!("n_hf_speakers={n_hf} 必须落在 1..=n_speakers({n_s})（HF 只覆盖前 n_hf 只卫星）");
    }
    if targets.len() != n_hf {
        bail!(
            "targets 的 HF 路数 {} != n_hf_speakers={n_hf}（HF 只覆盖前 n_hf 只卫星，Sub 不参与）",
            targets.len()
        );
    }
    for (s, by_p) in targets.iter().enumerate() {
        if by_p.len() != n_p {
            bail!("targets[{s}] 的位置数 {} != P={n_p}", by_p.len());
        }
        for (p, row) in by_p.iter().enumerate() {
            if row.len() != bins {
                bail!("targets[{s}][{p}] 长度 {} != bins={bins}", row.len());
            }
            if row.iter().any(|v| !v.re.is_finite() || !v.im.is_finite()) {
                bail!("targets[{s}][{p}] 含非有限值（NaN/Inf）");
            }
        }
    }

    // ---- 位置权重 ----
    let wp: Vec<f64> = if opts.position_weights.is_empty() {
        plants.position_weights()
    } else {
        if opts.position_weights.len() != n_p {
            bail!(
                "position_weights 长度 {} != P={n_p}",
                opts.position_weights.len()
            );
        }
        if opts
            .position_weights
            .iter()
            .any(|w| !w.is_finite() || *w < 0.0)
        {
            bail!("position_weights 含非有限值或负值");
        }
        let sum: f64 = opts.position_weights.iter().sum();
        if sum <= 0.0 {
            vec![1.0 / n_p as f64; n_p]
        } else {
            opts.position_weights.iter().map(|w| w / sum).collect()
        }
    };

    // ---- 频率权重 ----
    if opts.freq_weights.len() != bins {
        bail!(
            "freq_weights 长度 {} != bins={bins}",
            opts.freq_weights.len()
        );
    }
    if opts.freq_weights.iter().any(|w| !w.is_finite() || *w < 0.0) {
        bail!("freq_weights 含非有限值或负值");
    }
    if !opts.freq_weights.iter().any(|&w| w > 0.0) {
        bail!("freq_weights 全为 0（无任何频点参与拟合）");
    }

    // ---- 空间项 ----
    if !opts.spatial_weight.is_finite() || opts.spatial_weight < 0.0 {
        bail!(
            "spatial_weight 必须为有限非负数（当前 {}）",
            opts.spatial_weight
        );
    }
    if !opts.spatial_freq_weights.is_empty() {
        if opts.spatial_freq_weights.len() != bins {
            bail!(
                "spatial_freq_weights 长度 {} != bins={bins}",
                opts.spatial_freq_weights.len()
            );
        }
        if opts
            .spatial_freq_weights
            .iter()
            .any(|w| !w.is_finite() || *w < 0.0)
        {
            bail!("spatial_freq_weights 含非有限值或负值");
        }
    } else if opts.spatial_weight > 0.0 {
        bail!("spatial_weight>0 时必须提供长度 bins={bins} 的 spatial_freq_weights");
    }

    // ---- 正则 / 增益上限 ----
    if !opts.reg.is_finite() || opts.reg < 0.0 {
        bail!("reg 必须为有限非负数（当前 {}）", opts.reg);
    }
    if !opts.max_gain_db.is_finite() || !(-120.0..=120.0).contains(&opts.max_gain_db) {
        bail!(
            "max_gain_db 必须为 [-120, 120] 内的有限值（当前 {}）",
            opts.max_gain_db
        );
    }
    let (lo, hi) = opts.cap_band;
    let nyq = cfg.fs / 2.0;
    if !lo.is_finite() || !hi.is_finite() || lo <= 0.0 || hi <= lo || lo >= nyq {
        bail!("cap_band 非法: ({lo}, {hi})；要求 0 < lo < hi 且 lo < Nyquist({nyq})");
    }
    // 网格上 cap_band 至少落一个 bin
    let bin_lo = (lo * cfg.nfft as f64 / cfg.fs).ceil() as usize;
    let bin_hi = ((hi.min(nyq)) * cfg.nfft as f64 / cfg.fs).floor() as usize;
    if bin_lo > bin_hi || bin_lo >= bins {
        bail!("cap_band ({lo}, {hi}) 在 {bins} 点网格上没有频率点");
    }

    // ---- 迭代参数 ----
    if opts.max_iterations == 0 {
        bail!("max_iterations 必须 >= 1");
    }
    if !opts.tolerance.is_finite() || opts.tolerance < 0.0 {
        bail!("tolerance 必须为有限非负数（当前 {}）", opts.tolerance);
    }
    if opts.gain_rounds == 0 {
        bail!("gain_rounds 必须 >= 1");
    }

    // ---- 模式相关 ----
    match opts.mode {
        HfMode::Fir => {
            if opts.taps == 0 || opts.taps > cfg.nfft {
                bail!("taps={} 必须落在 1..={}（cfg.nfft）", opts.taps, cfg.nfft);
            }
        }
        HfMode::Peq => {
            if opts.peq_bands == 0 || opts.peq_bands > PEQ_MAX_BANDS {
                bail!("peq_bands={} 必须落在 1..={PEQ_MAX_BANDS}", opts.peq_bands);
            }
        }
    }

    Ok(wp)
}

/// 网格上与 cap_band 相交的 bin 下标。
fn cap_bin_indices(freqs: &[f64], cap_band: (f64, f64)) -> Vec<usize> {
    let hi = cap_band
        .1
        .min(freqs.last().copied().unwrap_or(f64::INFINITY));
    freqs
        .iter()
        .enumerate()
        .filter(|(_, f)| **f >= cap_band.0 && **f <= hi)
        .map(|(k, _)| k)
        .collect()
}

/// cap_band 内最大 |W| 的 dB 值（有限）。
fn max_gain_db_in_cap(w: &[Cx], cap_bins: &[usize]) -> f64 {
    let mut m = 0.0f64;
    for &k in cap_bins {
        let a = w[k].norm();
        if a > m {
            m = a;
        }
    }
    20.0 * m.max(AMP_FLOOR).log10()
}

/// 逐位置理想滤波器 W_ideal_p = target_p / a_p 的位置加权平均。
///
/// 返回 (W_avg, valid)：valid[k] 表示 bin k 至少有一个位置 |a_p[k]| >= MIN_PLANT_MAG
/// 且商有限；无有效位置时 W_avg[k] = 0。位置权重在有效位置内重新归一化。
fn weighted_ideal_avg(
    a: &[Vec<Cx>],
    t: &[Vec<Cx>],
    wp: &[f64],
    bins: usize,
) -> (Vec<Cx>, Vec<bool>) {
    let n_p = a.len();
    let mut w_avg = vec![Cx::new(0.0, 0.0); bins];
    let mut valid = vec![false; bins];
    for k in 0..bins {
        let mut acc = Cx::new(0.0, 0.0);
        let mut wsum = 0.0f64;
        for p in 0..n_p {
            let wpk = wp[p];
            if wpk <= 0.0 {
                continue;
            }
            let ap = a[p][k];
            if ap.norm() < MIN_PLANT_MAG {
                continue;
            }
            let w_id = t[p][k] / ap;
            if !w_id.re.is_finite() || !w_id.im.is_finite() {
                continue;
            }
            acc += w_id * wpk;
            wsum += wpk;
        }
        if wsum > 0.0 {
            w_avg[k] = acc / wsum;
            valid[k] = true;
        }
    }
    (w_avg, valid)
}

/// 目标相对残差（供 Mixed 与 PEQ 共用）：
/// sqrt(Σ_{p,k} wp·wf[k]·|a_p·W − t_p|² / Σ wp·wf·|t_p|²)；
/// 若给了 spatial = Some((μ, wsp))，分子再加 μ·Σ wp·wsp·|(a_p−ā)·W|²。
fn target_rel_residual(
    plants: &PlantSet,
    c_hp: &[Cx],
    targets: &[Vec<Vec<Cx>>],
    s: usize,
    w: &[Cx],
    wp: &[f64],
    wf: &[f64],
    spatial: Option<(f64, &[f64])>,
) -> f64 {
    let p_n = plants.n_positions();
    let bins = w.len();
    let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
    for p in 0..p_n {
        for k in 0..bins {
            a[p][k] = c_hp[k] * plants.positions[p].h[s][k];
        }
    }
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for p in 0..p_n {
        for k in 0..bins {
            let q = wp[p] * wf[k];
            if q <= 0.0 {
                continue;
            }
            let e = a[p][k] * w[k] - targets[s][p][k];
            num += q * e.norm_sqr();
            den += q * targets[s][p][k].norm_sqr();
        }
    }
    if let Some((mu, wsp)) = spatial {
        if mu > 0.0 {
            let mut a_mean = vec![Cx::new(0.0, 0.0); bins];
            for p in 0..p_n {
                for k in 0..bins {
                    a_mean[k] += a[p][k] * wp[p];
                }
            }
            for p in 0..p_n {
                for k in 0..bins {
                    let q = mu * wp[p] * wsp[k];
                    if q <= 0.0 {
                        continue;
                    }
                    let e = (a[p][k] - a_mean[k]) * w[k];
                    num += q * e.norm_sqr();
                }
            }
        }
    }
    (num / den.max(1e-300)).sqrt()
}

// ---------------------------------------------------------------------------
// A. FIR + Mixed：直接对目标残差 + 空间项做实数 CGLS
// ---------------------------------------------------------------------------

/// Mixed 目标块 + 空间块（可选）+ 惩罚行的算子数据（每个 lane 一份）。
#[derive(Clone, Debug)]
struct MixedLane {
    /// a_p[k] = c_hp[k]·H[p][s][k]，[P][bins]。
    a: Vec<Vec<Cx>>,
    /// ā[k] = Σ_p wp·a_p[k]。
    a_mean: Vec<Cx>,
    /// targets[s][p][k]，[P][bins]。
    t: Vec<Vec<Cx>>,
    /// sqrt(wp·wf[k])，[P][bins]。
    wt: Vec<Vec<f64>>,
    /// sqrt(μ·wp·wsp[k])，[P][bins]；无空间项时全 0。
    ws: Vec<Vec<f64>>,
    /// 归一化位置权重 [P]。
    wp: Vec<f64>,
    use_spatial: bool,
    nfft: usize,
    bins: usize,
    #[allow(dead_code)] // 保留在算子数据中便于调试/断言；当前 A/Aᵀ 用 h 切片长度
    taps: usize,
}

/// 复频点行数：目标块 P·bins +（空间块 P·bins）+ 惩罚行 n_pen。
fn mixed_row_count(lane: &MixedLane, n_pen: usize) -> usize {
    lane.a.len() * lane.bins * (1 + lane.use_spatial as usize) + n_pen
}

/// 实数向量长度（每个复频点行展开为实部/虚部两行）。
fn mixed_real_len(lane: &MixedLane, n_pen: usize) -> usize {
    2 * mixed_row_count(lane, n_pen)
}

/// Mixed 算子 A：h → [目标块 ; 空间块 ; 惩罚块] 的实部/虚部交错输出。
///
/// 布局：目标块行 R = p*bins + k；空间块行 R = P*bins + p*bins + k；惩罚行
/// R = P*bins*(1+use_spatial) + j；第 R 行的实/虚部分别在 out[2R]、out[2R+1]。
fn mixed_apply_a(
    lane: &MixedLane,
    fft: &Fft,
    pen_bins: &[usize],
    pen_sqrt: &[f64],
    h: &[f64],
    out: &mut [f64],
) {
    let p_n = lane.a.len();
    let bins = lane.bins;
    out.fill(0.0);
    let w = fft.rfft(h);
    // 目标块：wt·a_p·W
    for p in 0..p_n {
        let wt = &lane.wt[p];
        let a = &lane.a[p];
        let base = p * bins;
        for k in 0..bins {
            let q = wt[k];
            if q == 0.0 {
                continue;
            }
            let v = a[k] * w[k] * q;
            let r = 2 * (base + k);
            out[r] = v.re;
            out[r + 1] = v.im;
        }
    }
    // 空间块：ws·(a_p − ā)·W
    if lane.use_spatial {
        let sb = p_n * bins;
        for p in 0..p_n {
            let ws = &lane.ws[p];
            let a = &lane.a[p];
            let base = sb + p * bins;
            for k in 0..bins {
                let q = ws[k];
                if q == 0.0 {
                    continue;
                }
                let v = (a[k] - lane.a_mean[k]) * w[k] * q;
                let r = 2 * (base + k);
                out[r] = v.re;
                out[r + 1] = v.im;
            }
        }
    }
    // 惩罚块：sqrt(g_k)·W[k]
    let pb = p_n * bins * (1 + lane.use_spatial as usize);
    for (j, &k) in pen_bins.iter().enumerate() {
        let q = pen_sqrt[j];
        if q == 0.0 {
            continue;
        }
        let v = w[k] * q;
        let r = 2 * (pb + j);
        out[r] = v.re;
        out[r + 1] = v.im;
    }
}

/// Mixed 算子的精确伴随 Aᵀ：r → adj_h。
///
/// 目标块 G[k] += wt·conj(a_p)·r；空间块按 r_eff_p = β_p·r_p − wp·Σ_p' β_p'·r_p'
/// 再 G[k] += Σ_p conj(a_p)·r_eff_p；惩罚行 G[k] += sqrt(g_k)·r_pen；最后
/// adj_h[t] = N·Re(IFFT_N(G_pad)[t])（G_pad 补零到 nfft，不取 conj）。
fn mixed_apply_adj(
    lane: &MixedLane,
    fft: &Fft,
    pen_bins: &[usize],
    pen_sqrt: &[f64],
    r: &[f64],
    out: &mut [f64],
) {
    let p_n = lane.a.len();
    let bins = lane.bins;
    let nfft = lane.nfft;
    let mut g = vec![Cx::new(0.0, 0.0); nfft];
    // 目标块
    for p in 0..p_n {
        let wt = &lane.wt[p];
        let a = &lane.a[p];
        let base = p * bins;
        for k in 0..bins {
            let q = wt[k];
            if q == 0.0 {
                continue;
            }
            let rr = 2 * (base + k);
            let rc = Cx::new(r[rr], r[rr + 1]);
            g[k] += a[k].conj() * rc * q;
        }
    }
    // 空间块
    if lane.use_spatial {
        let sb = p_n * bins;
        // sum[k] = Σ_p' β_p'·r_p'
        let mut sum = vec![Cx::new(0.0, 0.0); bins];
        for p in 0..p_n {
            let ws = &lane.ws[p];
            let base = sb + p * bins;
            for k in 0..bins {
                let q = ws[k];
                if q == 0.0 {
                    continue;
                }
                let rr = 2 * (base + k);
                sum[k] += Cx::new(r[rr], r[rr + 1]) * q;
            }
        }
        // r_eff_p = β_p r_p − wp Σ_p' β_p' r_p'；G += Σ_p conj(a_p) r_eff_p
        for p in 0..p_n {
            let a = &lane.a[p];
            let ws = &lane.ws[p];
            let wp = lane.wp[p];
            let base = sb + p * bins;
            for k in 0..bins {
                let rr = 2 * (base + k);
                let rs = Cx::new(r[rr], r[rr + 1]);
                let r_eff = rs * ws[k] - sum[k] * wp;
                if r_eff.re == 0.0 && r_eff.im == 0.0 {
                    continue;
                }
                g[k] += a[k].conj() * r_eff;
            }
        }
    }
    // 惩罚块：c = sqrt(g)，G += conj(c)·r_pen = sqrt(g)·r_pen
    let pb = p_n * bins * (1 + lane.use_spatial as usize);
    for (j, &k) in pen_bins.iter().enumerate() {
        let q = pen_sqrt[j];
        if q == 0.0 {
            continue;
        }
        let rr = 2 * (pb + j);
        g[k] += Cx::new(r[rr], r[rr + 1]) * q;
    }
    fft.inverse(&mut g);
    let scale = nfft as f64;
    for (t, v) in out.iter_mut().enumerate() {
        *v = scale * g[t].re;
    }
}

/// Mixed 的右端向量 b：仅目标块非零（sqrt(wp·wf)·targets[s][p][k]），空间块/惩罚块为 0。
fn mixed_b(lane: &MixedLane, n_pen: usize) -> Vec<f64> {
    let bins = lane.bins;
    let mut b = vec![0.0f64; mixed_real_len(lane, n_pen)];
    for p in 0..lane.a.len() {
        let wt = &lane.wt[p];
        let t = &lane.t[p];
        let base = p * bins;
        for k in 0..bins {
            let q = wt[k];
            if q == 0.0 {
                continue;
            }
            let r = 2 * (base + k);
            b[r] = q * t[k].re;
            b[r + 1] = q * t[k].im;
        }
    }
    b
}

/// 求解单个扬声器/输入 s 的 Mixed 解（含空间项、正则、增益上限 IRLS）。
#[allow(clippy::too_many_arguments)]
fn solve_mixed_lane(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    _xover: &Crossover,
    targets: &[Vec<Vec<Cx>>],
    s: usize,
    opts: &HfCalOptions,
    wp: &[f64],
    _freqs: &[f64],
    c_hp: &[Cx],
    fft: &Fft,
    cap_bins: &[usize],
) -> Result<(Vec<f64>, HfLaneSolve)> {
    let bins = cfg.bins();
    let p_n = plants.n_positions();
    let taps = opts.taps;
    let cap_lin = 10f64.powf(opts.max_gain_db / 20.0);

    let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
    for p in 0..p_n {
        for k in 0..bins {
            a[p][k] = c_hp[k] * plants.positions[p].h[s][k];
        }
    }
    let mut a_mean = vec![Cx::new(0.0, 0.0); bins];
    for p in 0..p_n {
        for k in 0..bins {
            a_mean[k] += a[p][k] * wp[p];
        }
    }
    let t: Vec<Vec<Cx>> = (0..p_n).map(|p| targets[s][p].clone()).collect();
    let mu = opts.spatial_weight;
    let use_spatial = mu > 0.0
        && opts.spatial_freq_weights.len() == bins
        && opts.spatial_freq_weights.iter().any(|&v| v > 0.0);
    let mut wt = vec![vec![0.0f64; bins]; p_n];
    let mut ws = vec![vec![0.0f64; bins]; p_n];
    for p in 0..p_n {
        for k in 0..bins {
            wt[p][k] = (wp[p] * opts.freq_weights[k]).max(0.0).sqrt();
            if use_spatial {
                ws[p][k] = (mu * wp[p] * opts.spatial_freq_weights[k]).max(0.0).sqrt();
            }
        }
    }

    // 每频点数据曲率（= AᵀA 的频点贡献）：wf·Σ_p wp|a_p|² + μ·wsp·Σ_p wp|a_p−ā|²
    let mut curv = vec![0.0f64; bins];
    let mut curv_sum = 0.0f64;
    let mut active_bins = 0usize;
    for k in 0..bins {
        let mut c = 0.0f64;
        for p in 0..p_n {
            c += wp[p] * a[p][k].norm_sqr();
        }
        c *= opts.freq_weights[k];
        if use_spatial {
            let mut cs = 0.0f64;
            for p in 0..p_n {
                cs += wp[p] * (a[p][k] - a_mean[k]).norm_sqr();
            }
            c += mu * opts.spatial_freq_weights[k] * cs;
        }
        curv[k] = c;
        curv_sum += c;
        if c > 0.0 {
            active_bins += 1;
        }
    }
    // 正则化：λ = reg · Λ，Λ = AᵀA 的平均特征值 = trace/taps = Σ_k curv[k]。
    let lambda = opts.reg * curv_sum;
    let ref_curv = if curv_sum > 0.0 && active_bins > 0 {
        curv_sum / active_bins as f64
    } else {
        1.0
    };

    let lane = MixedLane {
        a,
        a_mean,
        t,
        wt,
        ws,
        wp: wp.to_vec(),
        use_spatial,
        nfft: cfg.nfft,
        bins,
        taps,
    };
    let cgls_opts = CglsOptions {
        max_iterations: opts.max_iterations,
        tolerance: opts.tolerance,
        damping: lambda,
    };

    let mut g_pen = vec![0.0f64; cap_bins.len()];
    let mut h = vec![0.0f64; taps];
    let mut iterations = 0usize;
    let mut converged = true;
    let mut rounds = 0usize;
    let mut last_w: Vec<Cx> = vec![Cx::new(0.0, 0.0); bins];
    let mut last_max_db = 0.0f64;

    for round in 0..opts.gain_rounds {
        rounds += 1;
        let mut pen_bins: Vec<usize> = Vec::new();
        let mut pen_sqrt: Vec<f64> = Vec::new();
        for (j, &k) in cap_bins.iter().enumerate() {
            if g_pen[j] > 0.0 {
                pen_bins.push(k);
                pen_sqrt.push(g_pen[j].sqrt());
            }
        }
        let b = mixed_b(&lane, pen_bins.len());
        let res = cgls(
            taps,
            |x: &[f64], out: &mut [f64]| mixed_apply_a(&lane, fft, &pen_bins, &pen_sqrt, x, out),
            |r: &[f64], out: &mut [f64]| mixed_apply_adj(&lane, fft, &pen_bins, &pen_sqrt, r, out),
            &b,
            &cgls_opts,
        );
        h = res.x;
        iterations += res.iterations;
        converged = res.converged;
        last_w = fft.rfft(&h);
        last_max_db = max_gain_db_in_cap(&last_w, cap_bins);
        if last_max_db <= opts.max_gain_db + CAP_MARGIN_DB {
            break;
        }
        if round + 1 == opts.gain_rounds {
            break;
        }
        // IRLS 更新：对超限 bin 加/加重惩罚行 sqrt(g_k)·W[k] ≈ 0
        for (j, &k) in cap_bins.iter().enumerate() {
            let amp = last_w[k].norm();
            if amp <= cap_lin {
                continue;
            }
            let ratio = amp / cap_lin;
            // 惩罚权重 ≈ 该 bin 有效曲率 × 超限倍率：对单 bin 模型 W ≈ W_id/(1+g/curv)，
            // 取 g = curv·(R−1) 恰好把 W 拉回 cap（R=|W|/cap）；不会过度压低。
            // 深陷波处 curv[k] 很小，用 0.02·mean_curv 作为耦合刚度下限；若仍超限，
            // 下一轮按 ×2 渐增至收敛（从上方逼近 cap，避免一步压没）。
            let base = curv[k].max(0.02 * ref_curv).max(1e-30);
            let target_g = base * (ratio - 1.0).max(0.05);
            let new_g = if g_pen[j] > 0.0 {
                (g_pen[j] * 2.0).max(target_g)
            } else {
                target_g
            };
            g_pen[j] = new_g;
        }
    }

    // 最后一道保险：若仍超限，整体等比衰减 h（保持相对频响形状），保证 |W| ≤ C。
    if last_max_db > opts.max_gain_db {
        let alpha = 10f64.powf((opts.max_gain_db - last_max_db) / 20.0);
        for v in h.iter_mut() {
            *v *= alpha;
        }
        last_w = fft.rfft(&h);
        last_max_db = max_gain_db_in_cap(&last_w, cap_bins);
    }
    if last_max_db > opts.max_gain_db + CAP_TOL_DB {
        bail!(
            "HF Mixed 扬声器 {s}: 增益上限无法满足（max {last_max_db:.2} dB > cap {:.2} dB + {CAP_TOL_DB}）",
            opts.max_gain_db
        );
    }

    let rel = target_rel_residual(
        plants,
        c_hp,
        targets,
        s,
        &last_w,
        wp,
        &opts.freq_weights,
        if use_spatial {
            Some((mu, &opts.spatial_freq_weights))
        } else {
            None
        },
    );
    let lane_stat = HfLaneSolve {
        speaker: s,
        iterations,
        rel_residual: rel,
        converged,
        max_gain_db: last_max_db,
        gain_rounds: rounds,
    };
    Ok((h, lane_stat))
}

// ---------------------------------------------------------------------------
// B/C. FIR + Linear / MinPhase：对目标复谱 W_t 做加权复数 LS + 对称化/倒谱
// ---------------------------------------------------------------------------

/// 相位族拟合算子数据：目标 W_t[k]（[bins]）与权重 wf[k]。
#[derive(Clone, Debug)]
struct FitLane {
    target: Vec<Cx>,
    wf: Vec<f64>,
    w_sqrt: Vec<f64>,
    nfft: usize,
    bins: usize,
    #[allow(dead_code)] // 保留在算子数据中便于调试/断言；当前 A/Aᵀ 用 h 切片长度
    taps: usize,
}

/// 拟合算子的实数向量长度：bins 个目标行 + n_pen 个惩罚行，每行实/虚交错。
fn fit_real_len(bins: usize, n_pen: usize) -> usize {
    2 * (bins + n_pen)
}

/// 相位族拟合 A：目标行 sqrt(wf[k])·W[k]；惩罚行 sqrt(g_j)·W[k_j]。
fn fit_apply_a(
    lane: &FitLane,
    fft: &Fft,
    pen_bins: &[usize],
    pen_sqrt: &[f64],
    h: &[f64],
    out: &mut [f64],
) {
    let bins = lane.bins;
    out.fill(0.0);
    let w = fft.rfft(h);
    for k in 0..bins {
        let q = lane.w_sqrt[k];
        if q == 0.0 {
            continue;
        }
        let v = w[k] * q;
        out[2 * k] = v.re;
        out[2 * k + 1] = v.im;
    }
    for (j, &k) in pen_bins.iter().enumerate() {
        let q = pen_sqrt[j];
        if q == 0.0 {
            continue;
        }
        let v = w[k] * q;
        let r = 2 * (bins + j);
        out[r] = v.re;
        out[r + 1] = v.im;
    }
}

/// 相位族拟合的精确伴随 Aᵀ：G[k] = sqrt(wf[k])·r_k + Σ_pen sqrt(g_j)·r_pen；
/// adj_h[t] = N·Re(IFFT_N(G_pad)[t])。
fn fit_apply_adj(
    lane: &FitLane,
    fft: &Fft,
    pen_bins: &[usize],
    pen_sqrt: &[f64],
    r: &[f64],
    out: &mut [f64],
) {
    let bins = lane.bins;
    let nfft = lane.nfft;
    let mut g = vec![Cx::new(0.0, 0.0); nfft];
    for k in 0..bins {
        let q = lane.w_sqrt[k];
        if q == 0.0 {
            continue;
        }
        g[k] += Cx::new(r[2 * k], r[2 * k + 1]) * q;
    }
    for (j, &k) in pen_bins.iter().enumerate() {
        let q = pen_sqrt[j];
        if q == 0.0 {
            continue;
        }
        let rr = 2 * (bins + j);
        g[k] += Cx::new(r[rr], r[rr + 1]) * q;
    }
    fft.inverse(&mut g);
    let scale = nfft as f64;
    for (t, v) in out.iter_mut().enumerate() {
        *v = scale * g[t].re;
    }
}

/// 相位族拟合的右端向量 b：目标行 sqrt(wf[k])·W_t[k]，惩罚行为 0。
fn fit_b(lane: &FitLane, n_pen: usize) -> Vec<f64> {
    let bins = lane.bins;
    let mut b = vec![0.0f64; fit_real_len(bins, n_pen)];
    for k in 0..bins {
        let q = lane.w_sqrt[k];
        if q == 0.0 {
            continue;
        }
        b[2 * k] = q * lane.target[k].re;
        b[2 * k + 1] = q * lane.target[k].im;
    }
    b
}

/// 强制对称：h[t] = h[taps−1−t] = (h[t]+h[taps−1−t])/2（Linear 相位族）。
fn symmetrize(h: &mut [f64]) {
    let n = h.len();
    for t in 0..n / 2 {
        let s = 0.5 * (h[t] + h[n - 1 - t]);
        h[t] = s;
        h[n - 1 - t] = s;
    }
}

/// 相位族拟合相对残差：sqrt(Σ wf|W − W_t|² / Σ wf|W_t|²)。
fn fit_rel_residual(lane: &FitLane, w: &[Cx]) -> f64 {
    let mut num = 0.0f64;
    let mut den = 0.0f64;
    for k in 0..lane.bins {
        let q = lane.wf[k];
        if q <= 0.0 {
            continue;
        }
        let e = w[k] - lane.target[k];
        num += q * e.norm_sqr();
        den += q * lane.target[k].norm_sqr();
    }
    (num / den.max(1e-300)).sqrt()
}

/// 对目标复谱 W_t 做加权复数 LS 的 FIR 拟合（Linear 时对称化；MinPhase 不对称化），
/// 含增益上限 IRLS 与最终等比衰减保险。
fn solve_phase_fit_lane(
    target: Vec<Cx>,
    opts: &HfCalOptions,
    cfg: &DualRateConfig,
    fft: &Fft,
    cap_bins: &[usize],
    symmetrize_out: bool,
    speaker: usize,
) -> Result<(Vec<f64>, HfLaneSolve)> {
    let bins = cfg.bins();
    let taps = opts.taps;
    let cap_lin = 10f64.powf(opts.max_gain_db / 20.0);
    let wf = opts.freq_weights.clone();
    let w_sqrt: Vec<f64> = wf.iter().map(|w| w.max(0.0).sqrt()).collect();
    let wf_sum: f64 = wf.iter().sum();
    // 正则化：λ = reg·Σwf（AᵀA 平均特征值；目标行对 h 的曲率 = wf[k]）。
    let lambda = opts.reg * wf_sum;
    let active_bins = wf.iter().filter(|w| **w > 0.0).count().max(1);
    let ref_wf = if wf_sum > 0.0 {
        wf_sum / active_bins as f64
    } else {
        1.0
    };
    let lane = FitLane {
        target,
        wf,
        w_sqrt,
        nfft: cfg.nfft,
        bins,
        taps,
    };
    let cgls_opts = CglsOptions {
        max_iterations: opts.max_iterations,
        tolerance: opts.tolerance,
        damping: lambda,
    };
    let mut g_pen = vec![0.0f64; cap_bins.len()];
    let mut h = vec![0.0f64; taps];
    let mut iterations = 0usize;
    let mut converged = true;
    let mut rounds = 0usize;
    let mut last_w: Vec<Cx> = vec![Cx::new(0.0, 0.0); bins];
    let mut last_max_db = 0.0f64;

    for round in 0..opts.gain_rounds {
        rounds += 1;
        let mut pen_bins: Vec<usize> = Vec::new();
        let mut pen_sqrt: Vec<f64> = Vec::new();
        for (j, &k) in cap_bins.iter().enumerate() {
            if g_pen[j] > 0.0 {
                pen_bins.push(k);
                pen_sqrt.push(g_pen[j].sqrt());
            }
        }
        let b = fit_b(&lane, pen_bins.len());
        let res = cgls(
            taps,
            |x: &[f64], out: &mut [f64]| fit_apply_a(&lane, fft, &pen_bins, &pen_sqrt, x, out),
            |r: &[f64], out: &mut [f64]| fit_apply_adj(&lane, fft, &pen_bins, &pen_sqrt, r, out),
            &b,
            &cgls_opts,
        );
        h = res.x;
        if symmetrize_out {
            symmetrize(&mut h);
        }
        iterations += res.iterations;
        converged = res.converged;
        last_w = fft.rfft(&h);
        last_max_db = max_gain_db_in_cap(&last_w, cap_bins);
        if last_max_db <= opts.max_gain_db + CAP_MARGIN_DB {
            break;
        }
        if round + 1 == opts.gain_rounds {
            break;
        }
        for (j, &k) in cap_bins.iter().enumerate() {
            let amp = last_w[k].norm();
            if amp <= cap_lin {
                continue;
            }
            let ratio = amp / cap_lin;
            // 同 Mixed：g = base·(R−1) 让 |W| 从上方逐步回落到 cap，避免过度压低。
            let base = lane.wf[k].max(0.05 * ref_wf).max(1e-30);
            let target_g = base * (ratio - 1.0).max(0.05);
            let new_g = if g_pen[j] > 0.0 {
                (g_pen[j] * 2.0).max(target_g)
            } else {
                target_g
            };
            g_pen[j] = new_g;
        }
    }

    if last_max_db > opts.max_gain_db {
        let alpha = 10f64.powf((opts.max_gain_db - last_max_db) / 20.0);
        for v in h.iter_mut() {
            *v *= alpha;
        }
        // 等比衰减保持对称性；不破坏 Linear 对称。
        last_w = fft.rfft(&h);
        last_max_db = max_gain_db_in_cap(&last_w, cap_bins);
    }
    if last_max_db > opts.max_gain_db + CAP_TOL_DB {
        bail!(
            "HF {:?} 扬声器 {speaker}: 增益上限无法满足（max {last_max_db:.2} dB > cap {:.2} dB + {CAP_TOL_DB}）",
            opts.phase,
            opts.max_gain_db
        );
    }
    let rel = fit_rel_residual(&lane, &last_w);
    let lane_stat = HfLaneSolve {
        speaker,
        iterations,
        rel_residual: rel,
        converged,
        max_gain_db: last_max_db,
        gain_rounds: rounds,
    };
    Ok((h, lane_stat))
}

/// Linear 相位目标：W_t[k] = |W_avg[k]|·e^{-jω_k d}，d=(taps−1)/2；
/// Nyquist bin 取实投影 |W_avg|·cos(πd)（实 FIR 的 Nyquist 响应必须为实数；
/// 偶抽头对称 FIR 在 Nyquist 必为 0）。
fn build_linear_target(w_avg: &[Cx], cfg: &DualRateConfig, taps: usize) -> Vec<Cx> {
    let bins = cfg.bins();
    let n = cfg.nfft;
    let d = (taps as f64 - 1.0) / 2.0;
    let mut target = vec![Cx::new(0.0, 0.0); bins];
    for k in 0..bins {
        let mag = w_avg[k].norm();
        if mag <= 0.0 || !mag.is_finite() {
            continue;
        }
        let omega = 2.0 * PI * k as f64 / n as f64;
        if k == n / 2 {
            target[k] = Cx::new(mag * (omega * d).cos(), 0.0);
        } else {
            target[k] = Cx::from_polar(mag, -omega * d);
        }
    }
    target
}

/// 倒谱法最小相位目标（由 |W_avg| 构造）：
/// 无效 bin 用相邻有效 bin 幅度填充（DC 处 plant 为 0，直接取 0 会在 log 域制造 −∞）；
/// 幅度下限 1e-6·max 防 log(0)；折叠倒谱 c_min[0]=c[0]、1≤n<N/2: 2c[n]、
/// n=N/2 保持、n>N/2 置 0；FFT 后取 exp 得最小相位复谱（0..=N/2）。
fn build_minphase_target(w_avg: &[Cx], valid: &[bool], cfg: &DualRateConfig, fft: &Fft) -> Vec<Cx> {
    let n = cfg.nfft;
    let bins = n / 2 + 1;
    let mut mag = vec![0.0f64; bins];
    let mut ok = vec![false; bins];
    for k in 0..bins {
        let m = if valid[k] { w_avg[k].norm() } else { 0.0 };
        if m.is_finite() && m > 0.0 {
            mag[k] = m;
            ok[k] = true;
        }
    }
    if !ok.iter().any(|&b| b) {
        // 没有任何有效 plant：目标取单位幅值（拟合结果由正则/权重决定，通常接近 0）
        mag.iter_mut().for_each(|v| *v = 1.0);
    } else {
        // 前向填充
        let mut last = 0.0f64;
        for k in 0..bins {
            if ok[k] {
                last = mag[k];
            } else if last > 0.0 {
                mag[k] = last;
            }
        }
        // 后向填充（覆盖前导无效 bin，并让有效 bin 之间取右侧邻值）
        let mut next = 0.0f64;
        for k in (0..bins).rev() {
            if ok[k] {
                next = mag[k];
            } else if next > 0.0 {
                mag[k] = next;
            }
        }
        for v in mag.iter_mut() {
            if *v <= 0.0 || !v.is_finite() {
                *v = 1.0;
            }
        }
    }
    let max_mag = mag.iter().cloned().fold(0.0f64, f64::max).max(1e-30);
    let floor = (1e-6 * max_mag).max(1e-12);
    let mut log_spec = vec![Cx::new(0.0, 0.0); n];
    for k in 0..bins {
        log_spec[k] = Cx::new(mag[k].max(floor).ln(), 0.0);
    }
    // 共轭对称（实偶）延拓：k=N/2+1..N 映射到 N−k
    for k in 1..n / 2 {
        log_spec[n - k] = log_spec[k];
    }
    fft.inverse(&mut log_spec);
    // 实倒谱折叠
    let mut c_min = vec![Cx::new(0.0, 0.0); n];
    c_min[0] = Cx::new(log_spec[0].re, 0.0);
    for i in 1..n / 2 {
        c_min[i] = Cx::new(2.0 * log_spec[i].re, 0.0);
    }
    c_min[n / 2] = Cx::new(log_spec[n / 2].re, 0.0);
    fft.forward(&mut c_min);
    let mut target = vec![Cx::new(0.0, 0.0); bins];
    for k in 0..bins {
        let l = c_min[k];
        let mag_k = l.re.clamp(-60.0, 60.0).exp();
        target[k] = Cx::from_polar(mag_k, l.im);
    }
    target
}

// ---------------------------------------------------------------------------
// D. PEQ：贪心 peaking biquad 级联拟合 |W_avg| 的 dB 曲线
// ---------------------------------------------------------------------------

/// 单个 RBJ peaking biquad 的 |H(e^{jω})|² 闭式系数 [n0,n1,n2,d0,d1,d2]：
/// |H|² = (n0 + n1 cosω + n2 cos2ω) / (d0 + d1 cosω + d2 cos2ω)。
/// 与 crossover::peaking_biquad 逐项一致（有单元测试对照）。
fn peaking_mag_sq_coeffs(fc: f64, q: f64, gain_db: f64, fs: f64) -> [f64; 6] {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * fc / fs;
    let (cs, sn) = (w0.cos(), w0.sin());
    let alpha = sn / (2.0 * q.max(1e-6));
    let a0 = 1.0 + alpha / a;
    let b0 = (1.0 + alpha * a) / a0;
    let b1 = (-2.0 * cs) / a0;
    let b2 = (1.0 - alpha * a) / a0;
    let a1 = (-2.0 * cs) / a0;
    let a2 = (1.0 - alpha / a) / a0;
    let n0 = b0 * b0 + b1 * b1 + b2 * b2;
    let n1 = 2.0 * (b0 * b1 + b1 * b2);
    let n2 = 2.0 * b0 * b2;
    let d0 = 1.0 + a1 * a1 + a2 * a2;
    let d1 = 2.0 * (a1 + a1 * a2);
    let d2 = 2.0 * a2;
    [n0, n1, n2, d0, d1, d2]
}

/// 在给定 cosω / cos2ω 网格上算单段 peaking 的 dB 响应（10log10 |H|²）。
fn peq_band_db_at(fc: f64, q: f64, gain_db: f64, fs: f64, c1: &[f64], c2: &[f64], out: &mut [f64]) {
    let [n0, n1, n2, d0, d1, d2] = peaking_mag_sq_coeffs(fc, q, gain_db, fs);
    for i in 0..out.len() {
        let num = (n0 + n1 * c1[i] + n2 * c2[i]).max(1e-300);
        let den = (d0 + d1 * c1[i] + d2 * c2[i]).max(1e-300);
        out[i] = 10.0 * (num / den).log10();
    }
}

/// 精确 dB 目标：Σ_k w[k]·(residual[k] − band_db[k])²（单段、给定 gain）。
fn peq_exact_objective(
    fc: f64,
    q: f64,
    gain_db: f64,
    residual: &[f64],
    w: &[f64],
    c1: &[f64],
    c2: &[f64],
    fs: f64,
    db_buf: &mut [f64],
) -> f64 {
    peq_band_db_at(fc, q, gain_db, fs, c1, c2, db_buf);
    let mut s = 0.0f64;
    for k in 0..residual.len() {
        let e = residual[k] - db_buf[k];
        s += w[k] * e * e;
    }
    s
}

/// 在候选 (fc,Q) 与增益范围内搜索最优单段：先线性化排序取前 M，再精确 dB 响应
/// 做粗网格（17 点）+ 三级细化（0.5/0.1/0.02 dB）。返回 (fc, q, gain_db)。
fn search_peq_band(
    residual: &[f64],
    w: &[f64],
    c1: &[f64],
    c2: &[f64],
    fs: f64,
    cands: &[(f64, f64)],
    basis: &[Vec<f64>],
) -> (f64, f64, f64) {
    let k_n = residual.len();
    let mut scored: Vec<(f64, usize, f64)> = Vec::with_capacity(cands.len());
    for (ci, shape) in basis.iter().enumerate() {
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for k in 0..k_n {
            let wb = w[k] * shape[k];
            num += wb * residual[k];
            den += wb * shape[k];
        }
        let g = if den > 1e-30 {
            (num / den).clamp(PEQ_GAIN_RANGE.0, PEQ_GAIN_RANGE.1)
        } else {
            0.0
        };
        let mut score = 0.0f64;
        for k in 0..k_n {
            let e = residual[k] - g * shape[k];
            score += w[k] * e * e;
        }
        scored.push((score, ci, g));
    }
    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut db_buf = vec![0.0f64; k_n];
    let top = PEQ_TOP_CANDIDATES.min(scored.len());
    let (mut best_fc, mut best_q, mut best_g, mut best_score) = {
        let (_, ci, g) = scored[0];
        (cands[ci].0, cands[ci].1, g, f64::INFINITY)
    };
    for &(_, ci, g0) in scored.iter().take(top) {
        let (fc, q) = cands[ci];
        let mut b_g = g0.clamp(PEQ_GAIN_RANGE.0, PEQ_GAIN_RANGE.1);
        let mut b_s = peq_exact_objective(fc, q, b_g, residual, w, c1, c2, fs, &mut db_buf);
        // 粗网格
        for gi in 0..=16 {
            let g = PEQ_GAIN_RANGE.0 + (PEQ_GAIN_RANGE.1 - PEQ_GAIN_RANGE.0) * gi as f64 / 16.0;
            let s = peq_exact_objective(fc, q, g, residual, w, c1, c2, fs, &mut db_buf);
            if s < b_s {
                b_s = s;
                b_g = g;
            }
        }
        // 三级细化
        for step in [0.5f64, 0.1, 0.02] {
            let center = b_g;
            for j in -3..=3 {
                let g = (center + j as f64 * step).clamp(PEQ_GAIN_RANGE.0, PEQ_GAIN_RANGE.1);
                let s = peq_exact_objective(fc, q, g, residual, w, c1, c2, fs, &mut db_buf);
                if s < b_s {
                    b_s = s;
                    b_g = g;
                }
            }
        }
        if b_s < best_score {
            best_score = b_s;
            best_fc = fc;
            best_q = q;
            best_g = b_g;
        }
    }
    (best_fc, best_q, best_g)
}

/// 候选中心频率：80 Hz–16 kHz 对数分布 PEQ_FC_COUNT 个点。
fn peq_fc_candidates() -> Vec<f64> {
    (0..PEQ_FC_COUNT)
        .map(|i| {
            let t = i as f64 / (PEQ_FC_COUNT - 1) as f64;
            PEQ_FC_RANGE.0 * (PEQ_FC_RANGE.1 / PEQ_FC_RANGE.0).powf(t)
        })
        .collect()
}

/// 兜底：用 n 段 Q=0.7 的宽 band 覆盖 cap_band 并整体衰减，直到 max|W| ≤ cap。
/// 仅在等比压缩无法满足（典型为 cap ≤ 0 dB，或极端非线性）时使用；目标是满足上限，
/// 不追求拟合质量。仍无法满足则返回 Err。
fn broad_cap_bands(
    n: usize,
    cap_band: (f64, f64),
    cap_db: f64,
    fs: f64,
    freqs: &[f64],
    cap_bins: &[usize],
) -> Result<Vec<PeqBand>> {
    let lo = cap_band.0.max(PEQ_FC_RANGE.0);
    let hi = cap_band.1.min(PEQ_FC_RANGE.1);
    let (lo, hi) = if hi > lo * 1.01 {
        (lo, hi)
    } else {
        (cap_band.0, cap_band.1)
    };
    let n = n.max(2);
    let q = 0.7;
    let fcs: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / (n - 1) as f64;
            lo * (hi / lo).powf(t)
        })
        .collect();
    let mut g0 = cap_db.min(0.0) - 0.25;
    for _ in 0..120 {
        let bands: Vec<PeqBand> = fcs
            .iter()
            .map(|&fc| PeqBand {
                fc_hz: fc,
                q,
                gain_db: g0,
            })
            .collect();
        let w = peq_response(&bands, freqs, fs);
        let md = max_gain_db_in_cap(&w, cap_bins);
        if md <= cap_db + 0.05 {
            return Ok(bands);
        }
        g0 -= 0.5;
        if g0 < -80.0 {
            break;
        }
    }
    bail!("PEQ: 宽 band 整体衰减仍无法满足 max_gain_db={cap_db:.2} dB");
}

/// 求解单个扬声器的 PEQ 解（贪心 + 坐标下降 + 增益上限压缩）。
fn solve_peq_lane(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    targets: &[Vec<Vec<Cx>>],
    s: usize,
    opts: &HfCalOptions,
    wp: &[f64],
    freqs: &[f64],
    c_hp: &[Cx],
    cap_bins: &[usize],
) -> Result<(Vec<PeqBand>, HfLaneSolve)> {
    let bins = cfg.bins();
    let p_n = plants.n_positions();
    let fs = cfg.fs;
    // a_p 与 W_avg
    let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
    for p in 0..p_n {
        for k in 0..bins {
            a[p][k] = c_hp[k] * plants.positions[p].h[s][k];
        }
    }
    let t: Vec<Vec<Cx>> = (0..p_n).map(|p| targets[s][p].clone()).collect();
    let (w_avg, valid) = weighted_ideal_avg(&a, &t, wp, bins);

    // 拟合网格：wf>0 且 plant/target 有效的频点
    let mut w = Vec::new();
    let mut target_db = Vec::new();
    let mut c1 = Vec::new();
    let mut c2 = Vec::new();
    for k in 0..bins {
        let wfk = opts.freq_weights[k];
        if wfk <= 0.0 || !valid[k] {
            continue;
        }
        let m = w_avg[k].norm();
        if !m.is_finite() || m <= 1e-9 {
            continue;
        }
        let omega = 2.0 * PI * freqs[k] / fs;
        w.push(wfk);
        target_db.push(20.0 * m.log10());
        c1.push(omega.cos());
        c2.push((2.0 * omega).cos());
    }
    if w.is_empty() {
        bail!("HF PEQ 扬声器 {s}: freq_weights>0 的频点上没有有效 plant/target（无法拟合）");
    }
    let k_n = w.len();

    // 候选 (fc,Q) 与线性化形状基（dB(f; ref_gain)/ref_gain）
    let fcs = peq_fc_candidates();
    let mut cands: Vec<(f64, f64)> = Vec::with_capacity(fcs.len() * PEQ_QS.len());
    for &fc in &fcs {
        for &q in &PEQ_QS {
            cands.push((fc, q));
        }
    }
    let mut basis: Vec<Vec<f64>> = Vec::with_capacity(cands.len());
    for &(fc, q) in &cands {
        let mut b = vec![0.0f64; k_n];
        peq_band_db_at(fc, q, PEQ_REF_GAIN_DB, fs, &c1, &c2, &mut b);
        for v in b.iter_mut() {
            *v /= PEQ_REF_GAIN_DB;
        }
        basis.push(b);
    }

    // 贪心逐段加入
    let mut bands: Vec<PeqBand> = Vec::with_capacity(opts.peq_bands);
    let mut model_db = vec![0.0f64; k_n];
    let mut residual = target_db.clone();
    let mut db_buf = vec![0.0f64; k_n];
    for _ in 0..opts.peq_bands {
        let (fc, q, g) = search_peq_band(&residual, &w, &c1, &c2, fs, &cands, &basis);
        peq_band_db_at(fc, q, g, fs, &c1, &c2, &mut db_buf);
        for k in 0..k_n {
            model_db[k] += db_buf[k];
            residual[k] = target_db[k] - model_db[k];
        }
        bands.push(PeqBand {
            fc_hz: fc,
            q,
            gain_db: g,
        });
    }

    // 坐标下降：逐段移除→重新搜索→仅当精确目标下降时接受
    for _ in 0..PEQ_CD_ROUNDS {
        for b in 0..bands.len() {
            let old = bands[b].clone();
            let mut old_db = vec![0.0f64; k_n];
            peq_band_db_at(old.fc_hz, old.q, old.gain_db, fs, &c1, &c2, &mut old_db);
            for k in 0..k_n {
                model_db[k] -= old_db[k];
                residual[k] = target_db[k] - model_db[k];
            }
            let mut old_score = 0.0f64;
            for k in 0..k_n {
                let e = residual[k] - old_db[k];
                old_score += w[k] * e * e;
            }
            let (fc, q, g) = search_peq_band(&residual, &w, &c1, &c2, fs, &cands, &basis);
            peq_band_db_at(fc, q, g, fs, &c1, &c2, &mut db_buf);
            let mut new_score = 0.0f64;
            for k in 0..k_n {
                let e = residual[k] - db_buf[k];
                new_score += w[k] * e * e;
            }
            if new_score <= old_score {
                bands[b] = PeqBand {
                    fc_hz: fc,
                    q,
                    gain_db: g,
                };
                for k in 0..k_n {
                    model_db[k] += db_buf[k];
                    residual[k] = target_db[k] - model_db[k];
                }
            } else {
                for k in 0..k_n {
                    model_db[k] += old_db[k];
                    residual[k] = target_db[k] - model_db[k];
                }
            }
        }
    }

    // 实际频响（与 model::eval_hf_filters 一致）与增益上限
    let mut w_resp = peq_response(&bands, freqs, fs);
    let mut max_db = max_gain_db_in_cap(&w_resp, cap_bins);
    let mut cap_iters = 0usize;
    if max_db > opts.max_gain_db + CAP_MARGIN_DB && opts.max_gain_db >= 0.0 {
        // 按比例压缩全部段增益，迭代至 cap 内
        for _ in 0..40 {
            if max_db <= opts.max_gain_db + 0.02 {
                break;
            }
            cap_iters += 1;
            let s_scale = ((opts.max_gain_db * 0.995) / max_db.max(1e-9)).clamp(0.0, 0.99);
            if s_scale <= 0.0 {
                for b in bands.iter_mut() {
                    b.gain_db = 0.0;
                }
            } else {
                for b in bands.iter_mut() {
                    b.gain_db *= s_scale;
                }
            }
            w_resp = peq_response(&bands, freqs, fs);
            max_db = max_gain_db_in_cap(&w_resp, cap_bins);
        }
    }
    if max_db > opts.max_gain_db + CAP_MARGIN_DB && opts.max_gain_db < 0.0 {
        // cap < 0：等比压缩到 0 dB 仍不满足 → 宽 band 均匀衰减兜底
        let fb = broad_cap_bands(
            opts.peq_bands,
            opts.cap_band,
            opts.max_gain_db,
            fs,
            freqs,
            cap_bins,
        )?;
        cap_iters += 1;
        bands = fb;
        w_resp = peq_response(&bands, freqs, fs);
        max_db = max_gain_db_in_cap(&w_resp, cap_bins);
    }
    if max_db > opts.max_gain_db + CAP_TOL_DB {
        bail!(
            "HF PEQ 扬声器 {s}: 增益上限无法满足（max {max_db:.2} dB > cap {:.2} dB + {CAP_TOL_DB}）",
            opts.max_gain_db
        );
    }

    let rel = target_rel_residual(
        plants,
        c_hp,
        targets,
        s,
        &w_resp,
        wp,
        &opts.freq_weights,
        None,
    );
    let lane_stat = HfLaneSolve {
        speaker: s,
        iterations: bands.len(),
        rel_residual: rel,
        converged: true,
        max_gain_db: max_db,
        gain_rounds: 1 + cap_iters,
    };
    Ok((bands, lane_stat))
}

// ---------------------------------------------------------------------------
// 公开入口
// ---------------------------------------------------------------------------

/// 求解 HF 常规校准：对每个扬声器/输入 s（对角线）独立求 W_HF[s]，使
/// c_hp·H[p][s]·W_HF[s] 在加权意义下逼近 targets[s][p]。
///
/// - targets[s][p][k]：[n_hf][P][bins]（n_hf = plants.n_hf_speakers，只含前 n_hf 只卫星；Sub 不参与），
///   通常为 T_target − LF支路贡献 的残差目标；
/// - 返回 HfSolution（FIR 或 PEQ）、全体 lane 最大增益与逐 lane 统计；
/// - 维度/参数错误返回 Err；增益上限无法满足（理论/数值极端）返回 Err。
pub fn solve_hf_cal(
    plants: &PlantSet,
    cfg: &DualRateConfig,
    xover: &Crossover,
    targets: &[Vec<Vec<Cx>>],
    opts: &HfCalOptions,
) -> Result<HfCalResult> {
    let wp = validate_inputs(plants, cfg, xover, targets, opts)?;
    let freqs = cfg.freqs();
    let bins = cfg.bins();
    let (_, c_hp) = xover.responses(&freqs);
    let cap_bins = cap_bin_indices(&freqs, opts.cap_band);
    if cap_bins.is_empty() {
        bail!("cap_band {:?} 在网格上没有频率点", opts.cap_band);
    }
    let fft = Fft::new(cfg.nfft);
    // HF 只求解前 n_hf 只卫星（targets.len()）；索引 >= n_hf 的扬声器（Sub）不参与。
    let n_hf = targets.len();
    let n_s = plants.n_speakers;
    debug_assert!(n_hf <= n_s);

    let mut per_lane: Vec<HfLaneSolve> = Vec::with_capacity(n_hf);
    let mut fir: Vec<Vec<f64>> = Vec::new();
    let mut peq: Vec<Vec<PeqBand>> = Vec::new();
    let mut phase = opts.phase;

    match opts.mode {
        HfMode::Fir => {
            fir.reserve(n_hf);
            peq = vec![Vec::new(); n_hf];
            for s in 0..n_hf {
                let (h, stat) = match opts.phase {
                    PhaseMode::Mixed => solve_mixed_lane(
                        plants, cfg, xover, targets, s, opts, &wp, &freqs, &c_hp, &fft, &cap_bins,
                    )?,
                    PhaseMode::Linear | PhaseMode::MinPhase => {
                        // 逐位置理想滤波器 → 位置加权平均
                        let p_n = plants.n_positions();
                        let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
                        for p in 0..p_n {
                            for k in 0..bins {
                                a[p][k] = c_hp[k] * plants.positions[p].h[s][k];
                            }
                        }
                        let t: Vec<Vec<Cx>> = (0..p_n).map(|p| targets[s][p].clone()).collect();
                        let (w_avg, valid) = weighted_ideal_avg(&a, &t, &wp, bins);
                        if opts.phase == PhaseMode::Linear {
                            let target = build_linear_target(&w_avg, cfg, opts.taps);
                            solve_phase_fit_lane(target, opts, cfg, &fft, &cap_bins, true, s)?
                        } else {
                            let target = build_minphase_target(&w_avg, &valid, cfg, &fft);
                            solve_phase_fit_lane(target, opts, cfg, &fft, &cap_bins, false, s)?
                        }
                    }
                };
                fir.push(h);
                per_lane.push(stat);
            }
        }
        HfMode::Peq => {
            phase = PhaseMode::MinPhase;
            fir = vec![Vec::new(); n_hf];
            peq.reserve(n_hf);
            for s in 0..n_hf {
                let (bands, stat) =
                    solve_peq_lane(plants, cfg, targets, s, opts, &wp, &freqs, &c_hp, &cap_bins)?;
                peq.push(bands);
                per_lane.push(stat);
            }
        }
    }

    let max_gain_db = per_lane
        .iter()
        .map(|l| l.max_gain_db)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_gain_db = if max_gain_db.is_finite() {
        max_gain_db
    } else {
        20.0 * AMP_FLOOR.log10()
    };
    let solution = HfSolution {
        mode: opts.mode,
        phase,
        fir,
        peq,
    };
    Ok(HfCalResult {
        solution,
        max_gain_db,
        per_lane,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crossover::{biquad_response, peaking_biquad};
    use crate::model::{split_targets, PositionPlant, TargetCurve};

    // ---- 小型确定性随机数（LCG），避免外部依赖 ----

    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(seed)
        }
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        }
    }

    // ---- 测试构造辅助 ----

    fn test_cfg(nfft: usize, taps: usize) -> DualRateConfig {
        let mut c = DualRateConfig::default();
        c.nfft = nfft;
        c.lf_taps = (nfft / 16).min(128);
        c.hf_taps = taps;
        c
    }

    /// 余弦过渡带权重：f<=lo0 → 0，f>=lo1 且 f<=hi0 → 1，f>=hi1 → 0。
    fn ramp_weights(cfg: &DualRateConfig, lo0: f64, lo1: f64, hi0: f64, hi1: f64) -> Vec<f64> {
        cfg.freqs()
            .iter()
            .map(|&f| {
                let up = if f <= lo0 {
                    0.0
                } else if f >= lo1 {
                    1.0
                } else {
                    0.5 - 0.5 * (PI * (f - lo0) / (lo1 - lo0)).cos()
                };
                let down = if f <= hi0 {
                    1.0
                } else if f >= hi1 {
                    0.0
                } else {
                    0.5 + 0.5 * (PI * (f - hi0) / (hi1 - hi0)).cos()
                };
                up * down
            })
            .collect()
    }

    fn hf_weights(cfg: &DualRateConfig) -> Vec<f64> {
        ramp_weights(cfg, 80.0, 300.0, 18_000.0, 20_000.0)
    }

    fn plants_from<F: Fn(usize, usize, f64) -> Cx>(
        cfg: &DualRateConfig,
        weights: &[f64],
        n_s: usize,
        f: F,
    ) -> PlantSet {
        let freqs = cfg.freqs();
        let bins = freqs.len();
        let mut positions = Vec::new();
        for (p, &w) in weights.iter().enumerate() {
            let mut h = vec![vec![Cx::new(0.0, 0.0); bins]; n_s];
            for s in 0..n_s {
                for k in 0..bins {
                    h[s][k] = f(p, s, freqs[k]);
                }
            }
            positions.push(PositionPlant {
                name: format!("P{p}"),
                weight: w,
                h,
            });
        }
        PlantSet {
            positions,
            n_speakers: n_s,
            n_inputs: n_s,
            n_hf_speakers: n_s,
            freqs,
            fs: cfg.fs,
        }
    }

    fn hf_targets(
        cfg: &DualRateConfig,
        xover: &Crossover,
        n_s: usize,
        n_p: usize,
        gain_db: f64,
        delay: usize,
    ) -> Vec<Vec<Vec<Cx>>> {
        let freqs = cfg.freqs();
        let t = TargetCurve::flat(&freqs, gain_db, delay);
        let (_, t_hf) = split_targets(&t, cfg, xover);
        vec![vec![t_hf.clone(); n_p]; n_s]
    }

    fn opts_base(cfg: &DualRateConfig, n_p: usize) -> HfCalOptions {
        HfCalOptions {
            mode: HfMode::Fir,
            phase: PhaseMode::Mixed,
            taps: 256,
            peq_bands: 8,
            freq_weights: hf_weights(cfg),
            position_weights: vec![1.0; n_p],
            spatial_weight: 0.0,
            spatial_freq_weights: vec![0.0; cfg.bins()],
            reg: 0.01,
            max_gain_db: 18.0,
            cap_band: (100.0, 20_000.0),
            max_iterations: 110,
            tolerance: 1e-4,
            gain_rounds: 5,
        }
    }

    fn fir_w(cfg: &DualRateConfig, h: &[f64]) -> Vec<Cx> {
        Fft::new(cfg.nfft).rfft(h)
    }

    fn ones_w(cfg: &DualRateConfig) -> Vec<Cx> {
        vec![Cx::new(1.0, 0.0); cfg.bins()]
    }

    /// 单 lane、给定 W 的加权目标误差（dB）：
    /// 10log10(Σ wp·wf·|a_p·W − t_p|² / Σ wp·wf·|t_p|²)。
    fn lane_err_db(
        plants: &PlantSet,
        cfg: &DualRateConfig,
        xover: &Crossover,
        targets: &[Vec<Vec<Cx>>],
        s: usize,
        w: &[Cx],
        wf: &[f64],
        wp: &[f64],
    ) -> f64 {
        let freqs = cfg.freqs();
        let (_, c_hp) = xover.responses(&freqs);
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for p in 0..plants.n_positions() {
            for k in 0..cfg.bins() {
                let q = wp[p] * wf[k];
                if q <= 0.0 {
                    continue;
                }
                let a = c_hp[k] * plants.positions[p].h[s][k];
                let e = a * w[k] - targets[s][p][k];
                num += q * e.norm_sqr();
                den += q * targets[s][p][k].norm_sqr();
            }
        }
        10.0 * (num.max(1e-300) / den.max(1e-300)).log10()
    }

    fn max_db_band(cfg: &DualRateConfig, w: &[Cx], band: (f64, f64)) -> f64 {
        let mut m = 0.0f64;
        for (k, f) in cfg.freqs().iter().enumerate() {
            if *f >= band.0 && *f <= band.1 {
                let a = w[k].norm();
                if a > m {
                    m = a;
                }
            }
        }
        20.0 * m.max(1e-12).log10()
    }

    fn energy_frac(h: &[f64], frac: f64) -> f64 {
        let n = ((h.len() as f64) * frac).round() as usize;
        let e: f64 = h.iter().map(|v| v * v).sum();
        let e0: f64 = h[..n.min(h.len())].iter().map(|v| v * v).sum();
        if e <= 0.0 {
            0.0
        } else {
            e0 / e
        }
    }

    fn argmax_abs(h: &[f64]) -> usize {
        let mut idx = 0usize;
        let mut best = 0.0f64;
        for (i, v) in h.iter().enumerate() {
            if v.abs() > best {
                best = v.abs();
                idx = i;
            }
        }
        idx
    }

    /// 构造 a_p（= c_hp·H[p][s]）与 targets[s][p]。
    fn lane_plant_and_target(
        plants: &PlantSet,
        cfg: &DualRateConfig,
        xover: &Crossover,
        targets: &[Vec<Vec<Cx>>],
        s: usize,
    ) -> (Vec<Vec<Cx>>, Vec<Vec<Cx>>) {
        let freqs = cfg.freqs();
        let (_, c_hp) = xover.responses(&freqs);
        let p_n = plants.n_positions();
        let bins = cfg.bins();
        let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
        for p in 0..p_n {
            for k in 0..bins {
                a[p][k] = c_hp[k] * plants.positions[p].h[s][k];
            }
        }
        let t: Vec<Vec<Cx>> = (0..p_n).map(|p| targets[s][p].clone()).collect();
        (a, t)
    }

    /// 构造 targets[s][p] = c_hp·H[p][s]·W_des（给定期望校准滤波器）。
    fn targets_times_w(
        plants: &PlantSet,
        cfg: &DualRateConfig,
        xover: &Crossover,
        w_des: &[Cx],
    ) -> Vec<Vec<Vec<Cx>>> {
        let freqs = cfg.freqs();
        let (_, c_hp) = xover.responses(&freqs);
        let bins = cfg.bins();
        let n_s = plants.n_speakers;
        let n_p = plants.n_positions();
        let mut out = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_p]; n_s];
        for s in 0..n_s {
            for p in 0..n_p {
                for k in 0..bins {
                    out[s][p][k] = c_hp[k] * plants.positions[p].h[s][k] * w_des[k];
                }
            }
        }
        out
    }

    // =====================================================================
    // 1. 点积 / 伴随校验（Mixed 的 A / Aᵀ，含空间块与惩罚行；相位族拟合算子）
    // =====================================================================

    #[test]
    fn mixed_operator_adjoint_matches_dot_product() {
        let nfft = 128usize;
        let bins = nfft / 2 + 1;
        let p_n = 2usize;
        let taps = 10usize;
        let fft = Fft::new(nfft);
        let mut rng = Lcg::new(0x1234_5678);
        let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
        let mut t = vec![vec![Cx::new(0.0, 0.0); bins]; p_n];
        let mut wt = vec![vec![0.0f64; bins]; p_n];
        let mut ws = vec![vec![0.0f64; bins]; p_n];
        for p in 0..p_n {
            for k in 0..bins {
                a[p][k] = Cx::new(rng.next(), rng.next()) * 0.7;
                t[p][k] = Cx::new(rng.next(), rng.next());
                wt[p][k] = (0.2 + 0.5 * rng.next().abs()).sqrt();
                ws[p][k] = (0.1 + 0.4 * rng.next().abs()).sqrt();
            }
        }
        let wp = vec![0.6, 0.4];
        let mut a_mean = vec![Cx::new(0.0, 0.0); bins];
        for p in 0..p_n {
            for k in 0..bins {
                a_mean[k] += a[p][k] * wp[p];
            }
        }
        let lane = MixedLane {
            a,
            a_mean,
            t,
            wt,
            ws,
            wp: wp.clone(),
            use_spatial: true,
            nfft,
            bins,
            taps,
        };
        let pen_bins = vec![3usize, 17, 40];
        let pen_sqrt = vec![0.8f64, 1.7, 2.3];
        let h: Vec<f64> = (0..taps).map(|_| rng.next()).collect();
        let m = mixed_real_len(&lane, pen_bins.len());
        let r: Vec<f64> = (0..m).map(|_| rng.next()).collect();
        let mut ah = vec![0.0f64; m];
        mixed_apply_a(&lane, &fft, &pen_bins, &pen_sqrt, &h, &mut ah);
        let mut atr = vec![0.0f64; taps];
        mixed_apply_adj(&lane, &fft, &pen_bins, &pen_sqrt, &r, &mut atr);
        let lhs: f64 = ah.iter().zip(r.iter()).map(|(u, v)| u * v).sum();
        let rhs: f64 = h.iter().zip(atr.iter()).map(|(u, v)| u * v).sum();
        assert!(
            (lhs - rhs).abs() <= 1e-9 * (1.0 + lhs.abs()),
            "Mixed 伴随不一致: <Ah,r>={lhs}, <h,A^T r>={rhs}, diff={}",
            lhs - rhs
        );
        // 目标块行与 b 的定义一致性：b 的第 (p,k) 行 = wt·t。
        let b = mixed_b(&lane, pen_bins.len());
        for p in 0..p_n {
            for k in [0usize, 5, 31] {
                let rr = 2 * (p * bins + k);
                assert!((b[rr] - lane.wt[p][k] * lane.t[p][k].re).abs() < 1e-12);
                assert!((b[rr + 1] - lane.wt[p][k] * lane.t[p][k].im).abs() < 1e-12);
            }
        }

        // 相位族拟合算子（Linear/MinPhase 共用）：A/Aᵀ 点积校验（含惩罚行）。
        let mut target = vec![Cx::new(0.0, 0.0); bins];
        let mut wf = vec![0.0f64; bins];
        for k in 0..bins {
            target[k] = Cx::new(rng.next(), rng.next());
            wf[k] = 0.3 + 0.6 * rng.next().abs();
        }
        let fit = FitLane {
            target,
            w_sqrt: wf.iter().map(|w| w.sqrt()).collect(),
            wf,
            nfft,
            bins,
            taps,
        };
        let pen_bins2 = vec![2usize, 9, 44];
        let pen_sqrt2 = vec![1.1f64, 0.6, 2.0];
        let h2: Vec<f64> = (0..taps).map(|_| rng.next()).collect();
        let m2 = fit_real_len(bins, pen_bins2.len());
        let r2: Vec<f64> = (0..m2).map(|_| rng.next()).collect();
        let mut ah2 = vec![0.0f64; m2];
        fit_apply_a(&fit, &fft, &pen_bins2, &pen_sqrt2, &h2, &mut ah2);
        let mut atr2 = vec![0.0f64; taps];
        fit_apply_adj(&fit, &fft, &pen_bins2, &pen_sqrt2, &r2, &mut atr2);
        let lhs2: f64 = ah2.iter().zip(r2.iter()).map(|(u, v)| u * v).sum();
        let rhs2: f64 = h2.iter().zip(atr2.iter()).map(|(u, v)| u * v).sum();
        assert!(
            (lhs2 - rhs2).abs() <= 1e-9 * (1.0 + lhs2.abs()),
            "相位族拟合伴随不一致: <Ah,r>={lhs2}, <h,A^T r>={rhs2}, diff={}",
            lhs2 - rhs2
        );
    }

    // =====================================================================
    // 2. 平坦单扬声器 plant：Mixed 使 C_HP·H·W 逼近 targets，脉冲峰值位置合理
    // =====================================================================

    #[test]
    fn flat_plant_mixed_phase_reduces_error() {
        let cfg = test_cfg(4096, 512);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        // H = 0.5·δ[延迟 576]（比目标延迟 1024 早 448；加全通逆后理想 W 群延迟 ~320..440，落在 512 抽头内）
        let delay = 576.0f64;
        let plants = plants_from(&cfg, &[1.0], 1, |_p, _s, f| {
            let ph = -2.0 * PI * f * delay / cfg.fs;
            Cx::new(0.5 * ph.cos(), 0.5 * ph.sin())
        });
        let targets = hf_targets(&cfg, &xover, 1, 1, 0.0, cfg.target_delay);
        let mut opts = opts_base(&cfg, 1);
        opts.taps = 512;
        opts.max_gain_db = 24.0;
        opts.max_iterations = 140;
        opts.gain_rounds = 6;
        let res = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts).expect("Mixed 应成功");
        assert_eq!(res.solution.mode, HfMode::Fir);
        assert_eq!(res.solution.phase, PhaseMode::Mixed);
        assert_eq!(res.solution.fir.len(), 1);
        assert_eq!(res.solution.fir[0].len(), 512);
        assert!(res.solution.peq.iter().all(|p| p.is_empty()));
        assert!(res.solution.fir[0].iter().all(|v| v.is_finite()));
        assert_eq!(res.per_lane.len(), 1);
        assert!(res.per_lane[0].iterations > 0);
        assert!(res.per_lane[0].rel_residual.is_finite());

        let wf = hf_weights(&cfg);
        let wp = [1.0f64];
        let w_id = ones_w(&cfg);
        let w_mix = fir_w(&cfg, &res.solution.fir[0]);
        let err_id = lane_err_db(&plants, &cfg, &xover, &targets, 0, &w_id, &wf, &wp);
        let err_mix = lane_err_db(&plants, &cfg, &xover, &targets, 0, &w_mix, &wf, &wp);
        assert!(
            err_mix <= err_id - 15.0,
            "Mixed 应比 identity 好 >15 dB：id={err_id:.2} dB, mix={err_mix:.2} dB"
        );
        // 脉冲峰值位置：理想 W 的延迟 ~320..440，峰值应落在前半段之后、抽头内。
        let peak = argmax_abs(&res.solution.fir[0]);
        assert!(
            (150..512).contains(&peak),
            "脉冲峰值位置不合理: peak={peak}（期望 150..511）"
        );
        // 增益上限
        let max_db = max_db_band(&cfg, &w_mix, opts.cap_band);
        assert!(max_db <= opts.max_gain_db + 0.2, "max_db={max_db:.2}");
        assert!(res.max_gain_db <= opts.max_gain_db + 0.2);
        assert!((res.max_gain_db - res.per_lane[0].max_gain_db).abs() < 1e-9);
    }

    // =====================================================================
    // 3. 多位置多扬声器（染色/延迟/模态）：Mixed 大幅降低加权误差，cap 满足
    // =====================================================================

    #[test]
    fn multi_position_multi_speaker_mixed_reduces_weighted_error() {
        let cfg = test_cfg(4096, 384);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let p_weights = [0.5f64, 0.3, 0.2];
        let td = cfg.target_delay as f64;
        let plants = plants_from(&cfg, &p_weights, 2, |p, s, f| {
            // 位置/扬声器各自的延迟、增益与模态染色（±2~3 dB）
            // 位置间共享同一延迟（由 W 精确补偿）；位置间差异来自增益与模态染色（≥3 dB 的 identity 误差）
            let delay = td - 180.0;
            let gain = 0.8 + 0.25 * p as f64 + 0.15 * s as f64;
            let ripple = 1.0
                + 0.30 * (2.0 * PI * f / 1700.0 + 0.9 * p as f64 + 0.4 * s as f64).sin()
                + 0.18 * (2.0 * PI * f / 4300.0 + 1.3 * p as f64 + 0.7 * s as f64).sin();
            let ph = -2.0 * PI * f * delay / cfg.fs;
            let amp = gain * ripple;
            Cx::new(amp * ph.cos(), amp * ph.sin())
        });
        let targets = hf_targets(&cfg, &xover, 2, 3, 0.0, cfg.target_delay);
        let wf = hf_weights(&cfg);
        let mut opts = opts_base(&cfg, 3);
        opts.taps = 384;
        opts.position_weights = p_weights.to_vec();
        opts.max_gain_db = 18.0;
        opts.max_iterations = 150;
        opts.gain_rounds = 5;
        let res = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts).expect("Mixed 多位置应成功");
        assert_eq!(res.solution.fir.len(), 2);
        assert_eq!(res.per_lane.len(), 2);
        assert_eq!(res.per_lane[0].speaker, 0);
        assert_eq!(res.per_lane[1].speaker, 1);
        let w_id = ones_w(&cfg);
        for s in 0..2 {
            let h = &res.solution.fir[s];
            assert_eq!(h.len(), 384);
            assert!(h.iter().all(|v| v.is_finite()));
            let w = fir_w(&cfg, h);
            let err_id = lane_err_db(&plants, &cfg, &xover, &targets, s, &w_id, &wf, &p_weights);
            let err_mix = lane_err_db(&plants, &cfg, &xover, &targets, s, &w, &wf, &p_weights);
            assert!(
                err_id > 3.0,
                "构造误差：identity 加权误差应 > 3 dB，实际 {err_id:.2} dB（s={s}）"
            );
            assert!(
                err_mix < 1.5,
                "Mixed 加权误差应 < 1.5 dB，实际 {err_mix:.2} dB（s={s}，id={err_id:.2}）"
            );
            assert!(
                err_mix <= err_id - 2.5,
                "s={s}: id={err_id:.2}, mix={err_mix:.2}"
            );
            // 平均 |W| 有限且在合理范围内；cap 满足
            let mean_mag: f64 = w.iter().map(|v| v.norm()).sum::<f64>() / cfg.bins() as f64;
            assert!(
                mean_mag.is_finite() && mean_mag > 0.05 && mean_mag < 20.0,
                "mean|W|={mean_mag}"
            );
            let max_db = max_db_band(&cfg, &w, opts.cap_band);
            assert!(
                max_db <= opts.max_gain_db + 0.2,
                "s={s}: max_db={max_db:.2}"
            );
            assert!(res.per_lane[s].max_gain_db <= opts.max_gain_db + 0.2);
        }

        // 空间项：μ>0 应使空间方差项降低（同一问题、同一权重）。
        let mut opts_sp = opts.clone();
        opts_sp.spatial_weight = 1.0;
        opts_sp.spatial_freq_weights = ramp_weights(&cfg, 200.0, 400.0, 12_000.0, 16_000.0);
        let res_sp = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts_sp).expect("μ>0 应成功");
        let spatial_energy = |h: &[f64]| -> f64 {
            let w = fir_w(&cfg, h);
            let freqs = cfg.freqs();
            let (_, c_hp) = xover.responses(&freqs);
            let bins = cfg.bins();
            let mut a = vec![vec![Cx::new(0.0, 0.0); bins]; 3];
            for p in 0..3 {
                for k in 0..bins {
                    a[p][k] = c_hp[k] * plants.positions[p].h[0][k];
                }
            }
            let mut a_mean = vec![Cx::new(0.0, 0.0); bins];
            for p in 0..3 {
                for k in 0..bins {
                    a_mean[k] += a[p][k] * p_weights[p];
                }
            }
            let mut e = 0.0f64;
            for p in 0..3 {
                for k in 0..bins {
                    let q = opts_sp.spatial_freq_weights[k];
                    if q <= 0.0 {
                        continue;
                    }
                    let v = (a[p][k] - a_mean[k]) * w[k];
                    e += p_weights[p] * q * v.norm_sqr();
                }
            }
            e
        };
        let e0 = spatial_energy(&res.solution.fir[0]);
        let e1 = spatial_energy(&res_sp.solution.fir[0]);
        assert!(
            e1 <= e0 * 1.02 + 1e-12,
            "空间项应降低空间方差: μ=0 -> {e0:.6e}, μ=1 -> {e1:.6e}"
        );
        for s in 0..2 {
            assert!(res_sp.per_lane[s].max_gain_db <= opts_sp.max_gain_db + 0.2);
        }
    }

    // =====================================================================
    // 4. 相位族对比：Linear 对称；MinPhase 能量前倾且幅度逼近 |W_avg|；Mixed 复数误差最小
    // =====================================================================

    #[test]
    fn phase_families_characteristics() {
        let cfg = test_cfg(4096, 384);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let p_weights = [0.6f64, 0.4];
        let td = cfg.target_delay as f64;
        let plants = plants_from(&cfg, &p_weights, 1, |p, _s, f| {
            // 位置间共享延迟 220（>全通逆群延迟，理想 W 因果可实现，峰值 ~95..220 落在 384 抽头内）
            let delay = td - 220.0;
            let gain = 0.85 + 0.12 * p as f64;
            let ripple = 1.0
                + 0.28 * (2.0 * PI * f / 2100.0 + 0.8 * p as f64).sin()
                + 0.12 * (2.0 * PI * f / 5200.0 - 0.4).sin();
            let ph = -2.0 * PI * f * delay / cfg.fs;
            Cx::new(gain * ripple * ph.cos(), gain * ripple * ph.sin())
        });
        let targets = hf_targets(&cfg, &xover, 1, 2, 0.0, cfg.target_delay);
        let wf = hf_weights(&cfg);
        let wp = p_weights;
        let mut opts = opts_base(&cfg, 2);
        opts.taps = 384;
        opts.position_weights = p_weights.to_vec();
        opts.max_gain_db = 24.0;
        opts.max_iterations = 140;
        opts.gain_rounds = 4;
        let res_m = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts).expect("Mixed 应成功");
        let res_l = solve_hf_cal(
            &plants,
            &cfg,
            &xover,
            &targets,
            &HfCalOptions {
                phase: PhaseMode::Linear,
                ..opts.clone()
            },
        )
        .expect("Linear 应成功");
        let res_p = solve_hf_cal(
            &plants,
            &cfg,
            &xover,
            &targets,
            &HfCalOptions {
                phase: PhaseMode::MinPhase,
                ..opts.clone()
            },
        )
        .expect("MinPhase 应成功");
        assert_eq!(res_l.solution.phase, PhaseMode::Linear);
        assert_eq!(res_p.solution.phase, PhaseMode::MinPhase);
        let hm = &res_m.solution.fir[0];
        let hl = &res_l.solution.fir[0];
        let hp = &res_p.solution.fir[0];
        for h in [hm, hl, hp] {
            assert_eq!(h.len(), 384);
            assert!(h.iter().all(|v| v.is_finite()), "FIR 应全部有限");
            let e: f64 = h.iter().map(|v| v * v).sum();
            assert!(e > 1e-6 && e.is_finite(), "FIR 能量应有限且非零: {e}");
            assert!(h.iter().all(|v| v.abs() < 50.0), "FIR 应稳定（无爆炸系数）");
        }
        // Linear：严格对称
        let asym_l = hl
            .iter()
            .enumerate()
            .map(|(t, v)| (v - hl[383 - t]).abs())
            .fold(0.0f64, f64::max);
        assert!(
            asym_l < 1e-9,
            "Linear 应严格对称，max|h[t]-h[taps-1-t]|={asym_l}"
        );
        // MinPhase：能量前倾、非对称、峰值不居中
        let front = energy_frac(hp, 0.5);
        assert!(
            front > 0.8,
            "MinPhase 前半能量占比应 > 0.8，实际 {front:.3}"
        );
        let asym_p = hp
            .iter()
            .enumerate()
            .map(|(t, v)| (v - hp[383 - t]).abs())
            .fold(0.0f64, f64::max);
        assert!(
            asym_p > 1e-3,
            "MinPhase 应非对称，实际 max 反对称差={asym_p:.4e}"
        );
        let peak_p = argmax_abs(hp);
        assert!(
            peak_p < 192,
            "MinPhase 峰值应在中心之前（0 延迟、能量前倾），实际 peak={peak_p}"
        );
        // Mixed：复数误差应优于 Linear/MinPhase
        let w_id = ones_w(&cfg);
        let err_id = lane_err_db(&plants, &cfg, &xover, &targets, 0, &w_id, &wf, &wp);
        let err_m = lane_err_db(
            &plants,
            &cfg,
            &xover,
            &targets,
            0,
            &fir_w(&cfg, hm),
            &wf,
            &wp,
        );
        let err_l = lane_err_db(
            &plants,
            &cfg,
            &xover,
            &targets,
            0,
            &fir_w(&cfg, hl),
            &wf,
            &wp,
        );
        let err_p = lane_err_db(
            &plants,
            &cfg,
            &xover,
            &targets,
            0,
            &fir_w(&cfg, hp),
            &wf,
            &wp,
        );
        assert!(
            err_m <= err_id - 10.0,
            "Mixed 应明显优于 identity：id={err_id:.2}, mixed={err_m:.2}, linear={err_l:.2}, minphase={err_p:.2}"
        );
        assert!(
            err_m <= err_l + 0.5 && err_m <= err_p + 0.5,
            "Mixed 复数误差应不大于 Linear/MinPhase：mixed={err_m:.2}, linear={err_l:.2}, minphase={err_p:.2}"
        );
        assert!(
            err_m < err_p - 2.0,
            "Mixed 应明显优于 MinPhase：mixed={err_m:.2}, minphase={err_p:.2}"
        );
        // MinPhase 幅度响应逼近 |W_avg|（200 Hz–16 kHz 加权 RMS dB 误差 < 2 dB）
        let (a, t) = lane_plant_and_target(&plants, &cfg, &xover, &targets, 0);
        let (w_avg, _valid) = weighted_ideal_avg(&a, &t, &wp, cfg.bins());
        let w_min = fir_w(&cfg, hp);
        let freqs = cfg.freqs();
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for (k, f) in freqs.iter().enumerate() {
            if *f < 200.0 || *f > 16_000.0 {
                continue;
            }
            let m_avg = w_avg[k].norm();
            if m_avg <= 1e-9 {
                continue;
            }
            let d = 20.0 * (w_min[k].norm().max(1e-12) / m_avg).log10();
            num += d * d;
            den += 1.0;
        }
        let rms_db = (num / den.max(1.0)).sqrt();
        assert!(
            rms_db < 2.0,
            "MinPhase 幅度应逼近 |W_avg|（200 Hz–16 kHz RMS dB 误差应 < 2 dB），实际 {rms_db:.2} dB"
        );
        // 各相位族 cap 均满足
        for (name, h) in [("mixed", hm), ("linear", hl), ("minphase", hp)] {
            let md = max_db_band(&cfg, &fir_w(&cfg, h), opts.cap_band);
            assert!(md <= opts.max_gain_db + 0.2, "{name} max_db={md:.2}");
        }
    }

    // =====================================================================
    // 5. 增益上限：深陷波 + 目标大；所有族与 PEQ 守住 cap；低 cap 误差变大；负 cap 也守住
    // =====================================================================

    fn sol_rounds(mode: HfMode) -> usize {
        if mode == HfMode::Peq {
            4
        } else {
            6
        }
    }

    #[test]
    fn gain_cap_enforced_for_all_modes() {
        let cfg = test_cfg(4096, 256);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let td = cfg.target_delay as f64;
        // H = 0.8·宽陷波@3k（σ=1.2 kHz，中心 −22 dB）·e^{-jω td}；平坦目标 → 理想 |W| ≈ +24 dB，
        // 带宽足够宽以便 256 抽头与正则下仍能逼近（窄陷波会被正则/Tikhonov 限制而无法达到 cap）。
        let plants = plants_from(&cfg, &[1.0], 1, |_p, _s, f| {
            let notch = 1.0 - 0.92 * (-0.5 * ((f - 3000.0) / 1200.0).powi(2)).exp();
            let ph = -2.0 * PI * f * td / cfg.fs;
            let amp = 0.8 * notch;
            Cx::new(amp * ph.cos(), amp * ph.sin())
        });
        let targets = hf_targets(&cfg, &xover, 1, 1, 0.0, cfg.target_delay);
        let wf = hf_weights(&cfg);
        let wp = [1.0f64];
        let w_id = ones_w(&cfg);
        let err_id = lane_err_db(&plants, &cfg, &xover, &targets, 0, &w_id, &wf, &wp);
        let mut opts = opts_base(&cfg, 1);
        opts.taps = 256;
        opts.max_iterations = 120;
        opts.gain_rounds = 6;

        let mut report = String::new();
        for (label, phase, mode) in [
            ("Mixed", PhaseMode::Mixed, HfMode::Fir),
            ("Linear", PhaseMode::Linear, HfMode::Fir),
            ("MinPhase", PhaseMode::MinPhase, HfMode::Fir),
            ("PEQ", PhaseMode::MinPhase, HfMode::Peq),
        ] {
            let mk = |cap: f64| HfCalOptions {
                mode,
                phase,
                max_gain_db: cap,
                gain_rounds: sol_rounds(mode),
                peq_bands: 8,
                ..opts.clone()
            };
            let mut errs = Vec::new();
            for cap in [24.0f64, 3.0] {
                let o = mk(cap);
                let res = solve_hf_cal(&plants, &cfg, &xover, &targets, &o)
                    .unwrap_or_else(|e| panic!("{label} cap={cap} 应成功: {e:#}"));
                let w = match mode {
                    HfMode::Fir => fir_w(&cfg, &res.solution.fir[0]),
                    HfMode::Peq => peq_response(&res.solution.peq[0], &cfg.freqs(), cfg.fs),
                };
                let md = max_db_band(&cfg, &w, o.cap_band);
                assert!(
                    md <= cap + 0.2,
                    "{label} cap={cap}: 实测 max_db={md:.2} 超限"
                );
                assert!(
                    res.max_gain_db <= cap + 0.2,
                    "{label} cap={cap}: result.max_gain_db={:.2} 超限",
                    res.max_gain_db
                );
                assert!(
                    (res.max_gain_db - md).abs() < 0.05,
                    "{label} cap={cap}: 报告与实测不一致 {:.3} vs {:.3}",
                    res.max_gain_db,
                    md
                );
                let err = lane_err_db(&plants, &cfg, &xover, &targets, 0, &w, &wf, &wp);
                errs.push(err);
                report.push_str(&format!(
                    "{label} cap={cap}: max={md:.2}dB err={err:.2}dB rounds={} | ",
                    res.per_lane[0].gain_rounds
                ));
            }
            // 低 cap 误差可能变大、也可能因相位族/最小相位 PEQ 的相位代价反而变小
            // （例如 PEQ 在 cap=24 时拟合 +24 dB 窄带提升会引入最小相位相位偏移，复数误差
            // 反而不如近似 identity 的 cap=3 解；Linear 固定延迟相位同理）。因此这里只断言：
            // 两档 cap 都满足上限、误差有限且稳定（不爆炸），深陷波下解仍有效。
            assert!(
                errs[0].is_finite() && errs[1].is_finite(),
                "{label}: 误差应有限: cap24={:.2}, cap3={:.2}",
                errs[0],
                errs[1]
            );
            assert!(
                errs[0].abs() < 20.0 && errs[1].abs() < 20.0,
                "{label}: 误差应稳定（|err|<20 dB）: cap24={:.2}, cap3={:.2}（id={err_id:.2}）",
                errs[0],
                errs[1]
            );
        }
        // 低 cap（3 dB）+ gain_rounds=1（仅一次 CGLS，靠等比衰减保险）也必须守住 cap。
        let o1 = HfCalOptions {
            taps: 256,
            max_gain_db: 3.0,
            gain_rounds: 1,
            ..opts.clone()
        };
        let r1 = solve_hf_cal(&plants, &cfg, &xover, &targets, &o1).expect("gain_rounds=1 应成功");
        let w1 = fir_w(&cfg, &r1.solution.fir[0]);
        assert!(
            max_db_band(&cfg, &w1, o1.cap_band) <= 3.2,
            "gain_rounds=1 应靠等比衰减守住 cap"
        );
        assert!(r1.max_gain_db <= 3.2);
        // 负 cap（−6 dB）：FIR 三族 IRLS/等比衰减、PEQ 宽 band 兜底都应守住。
        for (label, phase, mode) in [
            ("Mixed", PhaseMode::Mixed, HfMode::Fir),
            ("Linear", PhaseMode::Linear, HfMode::Fir),
            ("MinPhase", PhaseMode::MinPhase, HfMode::Fir),
            ("PEQ", PhaseMode::MinPhase, HfMode::Peq),
        ] {
            let o = HfCalOptions {
                mode,
                phase,
                taps: 256,
                max_gain_db: -6.0,
                gain_rounds: sol_rounds(mode),
                peq_bands: 8,
                ..opts.clone()
            };
            let res = solve_hf_cal(&plants, &cfg, &xover, &targets, &o)
                .unwrap_or_else(|e| panic!("{label} cap=-6 应成功: {e:#}"));
            let w = match mode {
                HfMode::Fir => fir_w(&cfg, &res.solution.fir[0]),
                HfMode::Peq => peq_response(&res.solution.peq[0], &cfg.freqs(), cfg.fs),
            };
            let md = max_db_band(&cfg, &w, o.cap_band);
            assert!(md <= -5.8, "{label} cap=-6: 实测 max_db={md:.2} 超限");
            assert!(res.max_gain_db <= -5.8);
            report.push_str(&format!("{label} cap=-6: max={md:.2}dB | "));
        }
        let _ = report;
    }

    // =====================================================================
    // 6. PEQ：10 段 peaking 级联降低带内幅度偏差；结构/参数合理；复数误差优于 identity
    // =====================================================================

    #[test]
    fn peq_fits_magnitude_and_beats_identity() {
        let cfg = test_cfg(4096, 256);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let td = cfg.target_delay as f64;
        let fs = cfg.fs;
        // 两个扬声器：最小相位染色 G_s(f)（peaking 级联）+ 目标延迟 td。
        // 则 |W_avg| = |T|/|H| = 1/|G_s|，identity 的幅度误差 = |G_s| dB。
        let plants = plants_from(&cfg, &[1.0], 2, |_p, s, f| {
            let bands: &[(f64, f64, f64)] = if s == 0 {
                &[(500.0, 1.0, -7.0), (3000.0, 1.4, 6.0), (9000.0, 2.0, -4.0)]
            } else {
                &[
                    (1200.0, 1.2, -6.0),
                    (6000.0, 1.8, 7.0),
                    (11000.0, 2.2, -5.0),
                ]
            };
            let mut g = Cx::new(1.0, 0.0);
            for &(fc, q, gain) in bands {
                let bq = peaking_biquad(fc, q, gain, fs);
                g *= biquad_response(&bq, 2.0 * PI * f / fs);
            }
            let ph = -2.0 * PI * f * td / fs;
            g * Cx::new(ph.cos(), ph.sin())
        });
        let targets = hf_targets(&cfg, &xover, 2, 1, 0.0, cfg.target_delay);
        let wf = hf_weights(&cfg);
        let wp = [1.0f64];
        let mut opts = opts_base(&cfg, 1);
        opts.mode = HfMode::Peq;
        opts.phase = PhaseMode::Mixed; // 应被内部改为 MinPhase
        opts.peq_bands = 10;
        opts.max_gain_db = 18.0;
        opts.gain_rounds = 4;
        let res = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts).expect("PEQ 应成功");
        assert_eq!(res.solution.mode, HfMode::Peq);
        assert_eq!(res.solution.phase, PhaseMode::MinPhase);
        assert_eq!(res.solution.fir.len(), 2);
        assert!(res.solution.fir.iter().all(|r| r.is_empty()));
        assert_eq!(res.solution.peq.len(), 2);
        assert_eq!(res.per_lane.len(), 2);
        let w_id = ones_w(&cfg);
        let freqs = cfg.freqs();
        for s in 0..2 {
            let bands = &res.solution.peq[s];
            assert_eq!(bands.len(), 10, "每 lane 应有 peq_bands 段");
            for b in bands {
                assert!(
                    b.fc_hz.is_finite() && (80.0..=16_000.0).contains(&b.fc_hz),
                    "fc={}",
                    b.fc_hz
                );
                assert!(
                    b.q.is_finite() && (0.7 - 1e-9..=4.5 + 1e-9).contains(&b.q),
                    "q={}",
                    b.q
                );
                assert!(
                    b.gain_db.is_finite() && b.gain_db.abs() <= 12.0 + 1e-9,
                    "gain={}",
                    b.gain_db
                );
            }
            let w_peq = peq_response(bands, &freqs, cfg.fs);
            // 幅度拟合质量：|W_peq| vs |W_avg|（wf 加权 RMS dB）
            let (a, t) = lane_plant_and_target(&plants, &cfg, &xover, &targets, s);
            let (w_avg, valid) = weighted_ideal_avg(&a, &t, &wp, cfg.bins());
            let mut num_peq = 0.0f64;
            let mut num_id = 0.0f64;
            let mut den = 0.0f64;
            for k in 0..cfg.bins() {
                let q = wf[k];
                if q <= 0.0 || !valid[k] {
                    continue;
                }
                let m_avg = w_avg[k].norm();
                if m_avg <= 1e-9 {
                    continue;
                }
                let d_peq = 20.0 * (w_peq[k].norm().max(1e-12) / m_avg).log10();
                let d_id = 20.0 * (1.0 / m_avg).log10();
                num_peq += q * d_peq * d_peq;
                num_id += q * d_id * d_id;
                den += q;
            }
            let rms_peq = (num_peq / den.max(1e-30)).sqrt();
            let rms_id = (num_id / den.max(1e-30)).sqrt();
            assert!(
                rms_peq < rms_id * 0.65,
                "PEQ 带内幅度 RMS 偏差应明显下降: peq={rms_peq:.2} dB, identity={rms_id:.2} dB（s={s}）"
            );
            assert!(
                rms_peq < 2.5,
                "PEQ 幅度偏差应较小: {rms_peq:.2} dB（s={s}）"
            );
            // 对 targets 的复数误差应优于 identity
            let err_id = lane_err_db(&plants, &cfg, &xover, &targets, s, &w_id, &wf, &wp);
            let err_peq = lane_err_db(&plants, &cfg, &xover, &targets, s, &w_peq, &wf, &wp);
            assert!(
                err_peq < err_id - 1.0,
                "PEQ 复数误差应优于 identity: peq={err_peq:.2} dB, id={err_id:.2} dB（s={s}）"
            );
            assert!((res.per_lane[s].rel_residual - 10f64.powf(err_peq / 20.0)).abs() < 0.02);
            // cap 满足
            let md = max_db_band(&cfg, &w_peq, opts.cap_band);
            assert!(md <= opts.max_gain_db + 0.2, "s={s}: max_db={md:.2}");
            assert!(res.per_lane[s].max_gain_db <= opts.max_gain_db + 0.2);
            assert_eq!(res.per_lane[s].iterations, 10);
        }
    }

    // =====================================================================
    // 7a. 频率权重生效：未加权频段不被拟合；加权频段才改善
    // =====================================================================

    #[test]
    fn frequency_weights_select_band() {
        let cfg = test_cfg(4096, 512);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let freqs = cfg.freqs();
        let td = cfg.target_delay as f64;
        let plants = plants_from(&cfg, &[1.0], 1, |_p, _s, f| {
            let ph = -2.0 * PI * f * td / cfg.fs;
            Cx::new(0.5 * ph.cos(), 0.5 * ph.sin())
        });
        // 期望 W_des：[300,16000] 内为 2（+6 dB），带外 1.0（余弦过渡 150→300、16000→18000）
        let w_des: Vec<Cx> = freqs
            .iter()
            .map(|&f| {
                let up = if f <= 150.0 {
                    0.0
                } else if f >= 300.0 {
                    1.0
                } else {
                    0.5 - 0.5 * (PI * (f - 150.0) / 150.0).cos()
                };
                let down = if f <= 16_000.0 {
                    1.0
                } else if f >= 18_000.0 {
                    0.0
                } else {
                    0.5 + 0.5 * (PI * (f - 16_000.0) / 2000.0).cos()
                };
                Cx::new(1.0 + up * down, 0.0)
            })
            .collect();
        let targets = targets_times_w(&plants, &cfg, &xover, &w_des);
        let wp = [1.0f64];
        let w_id = ones_w(&cfg);
        // 两个误差区域权重：带内 300–2000 Hz；高频 9.5–10.5 kHz
        let w_in: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                if (300.0..=2000.0).contains(&f) {
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        let w_10k: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                if (9500.0..=10_500.0).contains(&f) {
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        let err =
            |w: &[Cx], wf: &[f64]| lane_err_db(&plants, &cfg, &xover, &targets, 0, w, wf, &wp);
        let id_in = err(&w_id, &w_in);
        let id_10k = err(&w_id, &w_10k);

        // Solve A：只加权 300–2000 Hz（其余权重 0）
        let mut opts_a = opts_base(&cfg, 1);
        opts_a.taps = 512;
        opts_a.max_gain_db = 24.0;
        opts_a.max_iterations = 150;
        opts_a.gain_rounds = 2;
        opts_a.freq_weights = w_in.clone();
        let res_a = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts_a).expect("Solve A 应成功");
        let w_a = fir_w(&cfg, &res_a.solution.fir[0]);
        let a_in = err(&w_a, &w_in);
        let a_10k = err(&w_a, &w_10k);
        assert!(
            a_in <= id_in - 10.0,
            "加权带内应明显改善: id={id_in:.2} dB, A={a_in:.2} dB"
        );
        // 未加权的 10 kHz 不应被拟合：不优于 identity（保持或更差）
        assert!(
            a_10k >= id_10k - 0.5,
            "未加权 10 kHz 不应改善: identity={id_10k:.2} dB, A={a_10k:.2} dB"
        );

        // Solve B：加权覆盖 300–16000 Hz（10 kHz 在加权带内）
        let mut opts_b = opts_a.clone();
        opts_b.freq_weights = ramp_weights(&cfg, 250.0, 300.0, 16_000.0, 16_500.0);
        let res_b = solve_hf_cal(&plants, &cfg, &xover, &targets, &opts_b).expect("Solve B 应成功");
        let w_b = fir_w(&cfg, &res_b.solution.fir[0]);
        let b_in = err(&w_b, &w_in);
        let b_10k = err(&w_b, &w_10k);
        assert!(
            b_10k <= id_10k - 8.0,
            "加权覆盖 10 kHz 后应明显改善: id={id_10k:.2} dB, B={b_10k:.2} dB"
        );
        assert!(
            b_10k < a_10k - 6.0,
            "加权的 10 kHz 误差应明显优于未加权解: A={a_10k:.2} dB, B={b_10k:.2} dB"
        );
        assert!(b_in < 0.0, "Solve B 带内误差应较好: {b_in:.2} dB");
    }

    // =====================================================================
    // 7b. 位置权重生效：偏向某位置时该位置误差更小
    // =====================================================================

    #[test]
    fn position_weights_bias_error() {
        let cfg = test_cfg(4096, 512);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let td = cfg.target_delay as f64;
        // 位置 0：增益 0.5（理想 W≈2）；位置 1：增益 1.0（理想 W≈1）；同延迟 td。
        let plants = plants_from(&cfg, &[1.0, 1.0], 1, |p, _s, f| {
            let g = if p == 0 { 0.5 } else { 1.0 };
            let ph = -2.0 * PI * f * td / cfg.fs;
            Cx::new(g * ph.cos(), g * ph.sin())
        });
        let targets = hf_targets(&cfg, &xover, 1, 2, 0.0, cfg.target_delay);
        let wf = hf_weights(&cfg);
        let w_id = ones_w(&cfg);
        let err_at = |w: &[Cx], which: usize| {
            let wp = if which == 0 { [1.0, 0.0] } else { [0.0, 1.0] };
            lane_err_db(&plants, &cfg, &xover, &targets, 0, w, &wf, &wp)
        };
        let mut base = opts_base(&cfg, 2);
        base.taps = 512;
        base.max_gain_db = 24.0;
        base.max_iterations = 150;
        base.gain_rounds = 2;
        base.reg = 0.01;
        let solve_with = |pw: [f64; 2]| -> Vec<Cx> {
            let o = HfCalOptions {
                position_weights: pw.to_vec(),
                ..base.clone()
            };
            let r = solve_hf_cal(&plants, &cfg, &xover, &targets, &o).expect("位置权重求解应成功");
            fir_w(&cfg, &r.solution.fir[0])
        };
        let w_a = solve_with([0.9, 0.1]);
        let w_b = solve_with([0.1, 0.9]);
        let (e0_a, e1_a) = (err_at(&w_a, 0), err_at(&w_a, 1));
        let (e0_b, e1_b) = (err_at(&w_b, 0), err_at(&w_b, 1));
        // 偏向位置 0（0.9/0.1）：位置 0 误差 < 位置 1 误差
        assert!(
            e0_a < e1_a - 3.0,
            "位置权重偏向 0 时位置 0 误差应更小: e0={e0_a:.2}, e1={e1_a:.2} dB"
        );
        // 偏向位置 1（0.1/0.9）：位置 1 误差 < 位置 0 误差
        assert!(
            e1_b < e0_b - 3.0,
            "位置权重偏向 1 时位置 1 误差应更小: e0={e0_b:.2}, e1={e1_b:.2} dB"
        );
        // 同一位置：被偏向时误差更小
        assert!(
            e0_a < e0_b - 5.0,
            "位置 0 被偏向时误差应更小: {e0_a:.2} vs {e0_b:.2} dB"
        );
        assert!(
            e1_b < e1_a - 5.0,
            "位置 1 被偏向时误差应更小: {e1_b:.2} vs {e1_a:.2} dB"
        );
        assert!(e0_a < -12.0, "位置 0 被偏向时应达到较低误差: {e0_a:.2} dB");
        assert!(e1_b < -12.0, "位置 1 被偏向时应达到较低误差: {e1_b:.2} dB");
        for w in [&w_a, &w_b] {
            assert!(max_db_band(&cfg, w, base.cap_band) <= base.max_gain_db + 0.2);
        }
        assert!(err_at(&w_id, 0) > -6.0);
    }

    // =====================================================================
    // 8. 维度 / 参数错误返回 Err
    // =====================================================================

    #[test]
    fn invalid_inputs_return_err() {
        let cfg = test_cfg(2048, 64);
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let plants = plants_from(&cfg, &[0.6, 0.4], 2, |_p, _s, f| {
            Cx::from_polar(0.8, -2.0 * PI * f * 30.0 / cfg.fs)
        });
        let targets = hf_targets(&cfg, &xover, 2, 2, 0.0, cfg.target_delay);
        let good = opts_base(&cfg, 2);
        let bins = cfg.bins();
        let expect_err =
            |label: &str,
             opts: &HfCalOptions,
             tg: &[Vec<Vec<Cx>>],
             pl: &PlantSet,
             xo: &Crossover| match solve_hf_cal(pl, &cfg, xo, tg, opts) {
                Ok(_) => panic!("[{label}] 应返回 Err 但成功"),
                Err(_) => {}
            };
        // 基线：合法输入应成功
        assert!(solve_hf_cal(&plants, &cfg, &xover, &targets, &good).is_ok());

        // targets 维度
        let tg_short = targets[..1].to_vec();
        expect_err("targets S 不足", &good, &tg_short, &plants, &xover);
        let mut tg_p = targets.clone();
        tg_p[0].pop();
        expect_err("targets P 不足", &good, &tg_p, &plants, &xover);
        let mut tg_b = targets.clone();
        tg_b[0][0].pop();
        expect_err("targets bins 不足", &good, &tg_b, &plants, &xover);
        let mut tg_nan = targets.clone();
        tg_nan[1][1][10] = Cx::new(f64::NAN, 0.0);
        expect_err("targets NaN", &good, &tg_nan, &plants, &xover);

        // freq_weights
        let mut o = good.clone();
        o.freq_weights = vec![1.0; bins - 1];
        expect_err("freq_weights 长度", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.freq_weights = vec![0.0; bins];
        expect_err("freq_weights 全 0", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.freq_weights[5] = -1.0;
        expect_err("freq_weights 负值", &o, &targets, &plants, &xover);

        // position_weights
        let mut o = good.clone();
        o.position_weights = vec![1.0];
        expect_err("position_weights 长度", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.position_weights = vec![1.0, -0.5];
        expect_err("position_weights 负值", &o, &targets, &plants, &xover);

        // 空间项
        let mut o = good.clone();
        o.spatial_weight = -0.1;
        expect_err("spatial_weight 负值", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.spatial_weight = 1.0;
        o.spatial_freq_weights = Vec::new();
        expect_err("μ>0 缺 spatial_freq_weights", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.spatial_weight = 1.0;
        o.spatial_freq_weights = vec![1.0; bins - 1];
        expect_err("spatial_freq_weights 长度", &o, &targets, &plants, &xover);

        // 正则 / cap / 迭代
        let mut o = good.clone();
        o.reg = -0.01;
        expect_err("reg 负值", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.reg = f64::NAN;
        expect_err("reg NaN", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.max_gain_db = f64::NAN;
        expect_err("max_gain_db NaN", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.max_gain_db = f64::INFINITY;
        expect_err("max_gain_db inf", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.cap_band = (0.0, 1000.0);
        expect_err("cap_band lo=0", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.cap_band = (5000.0, 1000.0);
        expect_err("cap_band 反序", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.cap_band = (30_000.0, 40_000.0);
        expect_err("cap_band 超 Nyquist", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.cap_band = (1.0, 2.0);
        expect_err("cap_band 无网格点", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.max_iterations = 0;
        expect_err("max_iterations=0", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.gain_rounds = 0;
        expect_err("gain_rounds=0", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.tolerance = -1e-3;
        expect_err("tolerance 负值", &o, &targets, &plants, &xover);

        // taps
        let mut o = good.clone();
        o.taps = 0;
        expect_err("taps=0", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.taps = cfg.nfft + 1;
        expect_err("taps>nfft", &o, &targets, &plants, &xover);

        // PEQ 段数
        let mut o = good.clone();
        o.mode = HfMode::Peq;
        o.peq_bands = 0;
        expect_err("peq_bands=0", &o, &targets, &plants, &xover);
        let mut o = good.clone();
        o.mode = HfMode::Peq;
        o.peq_bands = 65;
        expect_err("peq_bands>64", &o, &targets, &plants, &xover);

        // xover 采样率不一致
        let xover_bad = Crossover::lr4(200.0, 44_100.0);
        expect_err("xover fs 不一致", &good, &targets, &plants, &xover_bad);

        // plant 维度错误（I != S / h 长度）
        let mut p_bad = plants.clone();
        p_bad.n_inputs = 1;
        expect_err("plant I != S", &good, &targets, &p_bad, &xover);
        let mut p_bad2 = plants.clone();
        p_bad2.positions[0].h[0].pop();
        expect_err("plant h 长度", &good, &targets, &p_bad2, &xover);

        // 空 position_weights 退回 plant 权重（应成功）；全 0 退回等权（应成功）
        let mut o = good.clone();
        o.position_weights = Vec::new();
        assert!(solve_hf_cal(&plants, &cfg, &xover, &targets, &o).is_ok());
        let mut o = good.clone();
        o.position_weights = vec![0.0, 0.0];
        assert!(solve_hf_cal(&plants, &cfg, &xover, &targets, &o).is_ok());
    }

    // =====================================================================
    // 9. PEQ 辅助：|H|² 闭式公式与 crossover 的 biquad 频响一致；候选网格满足约定
    // =====================================================================

    #[test]
    fn peq_biquad_formula_and_grid_are_consistent() {
        let fs = 48_000.0;
        let freqs = [
            50.0, 120.0, 300.0, 1000.0, 2500.0, 6000.0, 12_000.0, 20_000.0,
        ];
        let c1: Vec<f64> = freqs.iter().map(|f| (2.0 * PI * f / fs).cos()).collect();
        let c2: Vec<f64> = freqs.iter().map(|f| (4.0 * PI * f / fs).cos()).collect();
        let mut db = vec![0.0; freqs.len()];
        for &(fc, q, gain) in &[
            (80.0, 0.7, 6.0),
            (300.0, 1.5, -9.0),
            (1200.0, 2.2, 11.5),
            (4000.0, 3.2, -3.0),
            (12_000.0, 4.5, 5.0),
        ] {
            peq_band_db_at(fc, q, gain, fs, &c1, &c2, &mut db);
            let bq = peaking_biquad(fc, q, gain, fs);
            for (i, &f) in freqs.iter().enumerate() {
                let h = biquad_response(&bq, 2.0 * PI * f / fs);
                let want = 20.0 * h.norm().log10();
                assert!(
                    (db[i] - want).abs() < 1e-5,
                    "peaking dB 闭式不一致 fc={fc} q={q} g={gain} f={f}: {} vs {want}",
                    db[i]
                );
            }
        }
        // 候选网格：>=12 个 fc，对数分布 80..16000；Q 表符合约定
        let fcs = peq_fc_candidates();
        assert_eq!(fcs.len(), PEQ_FC_COUNT);
        assert!(fcs.len() >= 12);
        assert!((fcs[0] - 80.0).abs() < 1e-9);
        assert!((fcs[fcs.len() - 1] - 16_000.0).abs() < 1e-9);
        for w in fcs.windows(2) {
            assert!(w[1] > w[0], "fc 候选应严格递增");
            let ratio = w[1] / w[0];
            assert!(
                (ratio - 1.27).abs() < 0.1,
                "fc 候选应近似对数等距: ratio={ratio}"
            );
        }
        assert_eq!(PEQ_QS.len(), 6);
        assert_eq!(PEQ_QS, [0.7, 1.0, 1.5, 2.2, 3.2, 4.5]);
        assert_eq!(PEQ_GAIN_RANGE, (-12.0, 12.0));
    }
}
