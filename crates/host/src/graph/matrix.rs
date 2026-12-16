//! matrix 段：跨 lane 满矩阵（全速率直算 / 3 kHz 低速率域 + 有理数重采样，T22）。
//!
//! 两种执行形态，编译期由方案的 `decimation` / `interpolation` 决定：
//!
//! 1. **全速率**（`decimation == interpolation == 1`）：每个格子 `(row, col)` 是一条 `taps`
//!    抽头 FIR，行输出是各列 FIR 之和（列序固定、tap 升序累加、历史跨块保留）。identity 判据
//!    （对角 1、`taps == 1`）在编译期折叠成逐样本拷贝，保证 identity 下逐位相等。
//! 2. **低速率域**（`decimation == interpolation == F > 1`）：全速率输入先按列抽取到
//!    `fs / F`（每列一个 [`RationalResampler`]，比例 `F / 1`），在低速率域做同一套满
//!    矩阵 FIR 卷积（复用全速率的格子 / 历史代码，块长换成 `chunk_frames / F`），再按行
//!    插值回全速率（每行一个重采样器，比例 `1 / F`）。`F = 16`、`sample_rate = 48000`
//!    即设计文档说的 3 kHz 域。
//!
//! 固定速率图（matrix 前后各段都跑全采样率）要求 matrix 段输入 / 输出速率一致，因此这里只接受
//! `decimation == interpolation`；其它组合（变比 / ASRC）在编译期返回
//! [`super::CompileError::UnsupportedRates`]，0 因子另按非法区段拒绝。
//!
//! # 延迟（全采样率样本）：唯一的真相是「冲激峰落在第几帧」
//!
//! ~~~text
//! latency = (L_dec - 1) / 2          // 列抽取器：输入侧群延迟（全速率样本）
//!         + peak_tap * F             // 低速率域矩阵 FIR 的**主抽头位置**，换算回全速率
//!         + (L_int - 1) / 2          // 行插值器：输出侧群延迟（全速率样本）
//! L_dec = L_int = taps_per_phase * F    （F > 1 时；见 resample 模块）
//! ~~~
//!
//! `peak_tap` 是这段系数里绝对值最大的抽头（[`dominant_tap`]），也就是冲激响应的峰值位置：
//! 全速率形态下它**就是**输出峰所在的那一帧。**它不是 `(taps - 1) / 2`** —— 那个数是
//! 「系数居中」假设下的线性相位中心，只对居中设计的 FIR 成立：
//!
//! - 居中线性相位 FIR：峰值在中心，两种口径重合；
//! - 部署方案的主矩阵：5 条 `taps = 4081` 的**纯延迟线**，唯一非零系数在 tap **4080**
//!   （85 ms 前视）。按容器中心报 2040，按主抽头报 4080；冲激实测峰在第 4080 帧，
//!   所以 4080 才是合同值。容器长度（4081）只决定"最迟能放多晚"，不决定延迟。
//!
//! [`latency_samples`] 是 matrix 段延迟的**唯一实现**：准入（`crate::admission`）与图
//! （[`MatrixStage::estimated_latency_samples`]）都从它取值。任何一处再抄一份公式都会重新
//! 制造「同一份方案几个延迟」的假象（本文件曾与准入各算一份，部署方案因此同时存在
//! 2040 / 12527 / 实测 4080 三个数，见 `HANDOFF/20261214-latency-single-source/REPORT.md`）。
//! crossover / protection 的延迟不在内。
//!
//! # 块长边界
//!
//! 低速率域每块样本数在编译期算出：`stride_low = chunk_frames / F`，因此要求
//! `chunk_frames % F == 0`；低速率域的全部缓冲（每列 / 每行的重采样器状态、低速率平面）在
//! 编译期一次性分配。运行期每块帧数也必须是 `F` 的整数倍：不足一组的尾部按 fail-safe 写
//! +0.0（不 panic、不破坏跨块状态）；真实块由引擎 / 调用方保证是整倍块长。
//!
//! # SIMD 派发评估（T56，未接 optimized，附实测依据）
//!
//! T56 把 crossover 两条卷积路径接到 `khaen_core::kernels::dispatch` 的优化入口；本段**没有**
//! 同样接线，原因来自实测拆分而不是"漏了"（本机 release quick，22 lane / B=128 / 48 kHz，
//! 单块预算 2.667 ms，p50 见 `khaen-bench` 的 graph 档位）：
//!
//! ~~~text
//! 档位                          p50 µs   budget%   说明
//! C-matrix3k        (8-tap)      90.0     3.4%    3 kHz 域：262 活跃格
//! C1-matrix3k-1tap  (1-tap)      82.2     3.1%    同一条链只把矩阵格换成 1 tap
//! E-matrix-full-rate(8-tap)     136.3     5.1%    全速率：262 × 8 tap
//! E1-full-rate-1tap (1-tap)       6.5     0.2%    全速率静态混音
//! ~~~
//!
//! 1. **生产形态（3 kHz 低速率域）的成本几乎全在重采样器**：C1 与 C 只差 8 µs（8 个 tap 的
//!    矩阵 FIR 全部代价），其余 ~82 µs 是每列抽取器 + 每行插值器（[RationalResampler]，
//!    16 taps/phase）。重采样器在 `khaen_core::kernels::resample`，T39a/T56 的内核优化入口
//!    只覆盖 direct / partitioned 卷积，**没有** resample 的 optimized 入口；在 core 之外
//!    无法把这段接到 SIMD，属于后续 core 任务。矩阵 FIR 本身即使归零也只省 ~0.3% 预算。
//! 2. **全速率形态（factor = 1）的矩阵 FIR 才是本段唯一可 SIMD 化的热点**（E 档 ~130 µs 的
//!    矩阵 FIR，约 4.9% 预算），但它不在生产形态里：DESIGN 的矩阵目标域是 3 kHz，校准链
//!    （`calibration::plan_levels`）用的是 identity 矩阵（编译期折叠为直通）。要接线只能
//!    按格子调 1 源/1 角色/1 容器的 direct 优化入口、再用 scratch 累加（内核入口是写不是
//!    累加）：每块 262 次内核调用 + 2 次额外搬运，估算收益 ~2-3% 预算，代价是 factor = 1
//!    配置的默认舍入行为改变，且需要一套新的矩阵格子对拍测试。T56 的写范围只含
//!    `crates/host/src/graph/**` 与两个既有测试文件，不值得为这个非生产形态扩大数值面；
//!    结论记为后续任务（若 factor = 1 成为生产配置，再按上面设计接线并补对拍）。
//!
//! 因此本段在两条 `KernelPath` 下都是同一套标量实现（`KernelChoice` 只影响 crossover）；
//! `PlanGraph::kernel_dispatch` 上报的是**图实际接的内核**，不会因为本段没接 SIMD 而虚报。
//!
//! # δ 快速路径（D-1：对角 δ 格不再当卷积算）
//!
//! MIMO 矩阵里"时间对齐的直达声"占绝大多数格子：这些格子的系数是**单抽头**单位脉冲（δ），
//! 只有一个非零系数 `a` 在抽头 `d`。改动前只有**整格全零**被跳过，δ 格仍然逐样本做
//! `taps` 次乘加 —— 审计实测（`HANDOFF/20261212-dsp-engine-audit/REPORT.md`）主矩阵
//! 5 条 δ@4080 吃掉 62.7% 的块预算，而这 62.7% 里几乎全是浪费。
//!
//! 现在在**编译期**（[`MatrixStage::compile`] -> `classify_cell`）把每格判成
//! [`CellKernel`] 之一，运行期只查表：
//!
//! ~~~text
//! Silent          整格全 0            -> 跳过
//! DeltaUnity{a=1} out[n] += x[n - d]  -> 下标偏移 + 加（连乘法都省）
//! Delta{a, d}     out[n] += a * x[n - d]
//! Fir             一般 FIR           -> 原有的逐样本卷积
//! ~~~
//!
//! δ 判定口径：绝对值最大的抽头当主抽头 `d`（`a = coeffs[d]`，要求 `a != 0`），其余抽头
//! 绝对值全部 `<= DELTA_TAIL_MAX_ABS`（1e-12）。**不是精确 0**：design / fork 出来的系数常带
//! 1e-16 级尾数，精确判定会把真 δ 格漏掉（代价是整块 4081-tap 卷积）；阈值的选择与代价写在
//! 常量注释里。
//!
//! **数值语义**：主抽头以外的抽头恰好为 0 时（本仓库 design 产物的实际形态），δ 快路径与逐
//! 样本卷积**逐位相同**——卷积里那些 `0.0 * v` 只会往累加器里加 `±0.0`，而输出平面在每格
//! 累加前是 `+0.0`（`+0.0 + (±0.0) == +0.0`），所以尾抽头的符号零不会泄漏到输出；单元测试
//! `delta_cells_match_convolution_bit_exactly` 用 `to_bits()` 钉死。尾抽头是非零但
//! `<= 1e-12` 时（fork 残留形态）两条路径的偏差 `<= 1e-12 × Σ|x|`（1 量级信号上 < 1 ULP），
//! 这是阈值本身的定义，测试 `tiny_tail_delta_deviation_is_bounded` 给出实测上界。
//!
//! 跨块：`d` 大于块长时 `x[n - d]` 取本格历史（`hist[t] = x[block_start - 1 - t]`，与卷积
//! 路径同一套缓冲 / 同一套更新规则，只是 δ 格只维护真正会被读到的 `d` 个样本）；`d == 0`
//! 退化成纯缩放。快路径不分配、不加锁、不 panic、不写日志（RT 路径要求）。
//!
//! # T22 边界
//!
//! 未实现（留给后续）：系数在块边界的原子切换（方案切换由 host 的 commit 层做整图切换）、
//! 变比重采样（ASRC）、低速率域分区卷积、矩阵段的 SIMD/Core-optimized 格子卷积（见上节）。

use khaen_core::kernels::resample::RationalResampler;
use khaen_core::plan::MatrixSection;

use super::CompileError;

/// 低速率域重采样器的每相抽头数（构造期固定的实现参数，不属于方案文件字段）。
pub(crate) const RESAMPLE_TAPS_PER_PHASE: usize = 16;
/// 低速率域重采样器截止频率占低侧 Nyquist 的比例。
pub(crate) const RESAMPLE_CUTOFF_NORM: f64 = 0.9;
/// 矩阵段支持的抽取 / 插值因子上限（超过此值的比例在编译期拒绝）。
pub(crate) const MAX_MATRIX_RATE_FACTOR: usize = 64;
/// δ（单抽头）判定阈值：主抽头以外所有抽头的绝对值都 `<= 它`，就把整格当 δ 延迟线。
///
/// **为什么不是精确 0**：本仓库的 design / fork 链路把系数从 f64 落到 f32 时会留下 1e-16 级
/// 尾数（转置、归一化、量化残留），精确判定会把真 δ 格漏成 `taps` 抽头卷积 —— 那正是本次
/// 要消灭的 62.7% 块预算（`HANDOFF/20261212-dsp-engine-audit/REPORT.md`）。1e-12 远低于 f32
/// 的相对分辨率（2^-23 ≈ 1.19e-7），也低于任何真实 FIR 抽头的量级：把这种尾数当 0 的输出
/// 偏差 `<= 1e-12 × Σ|x|`（1 量级信号上不到 1 ULP），所以它不会把有用的滤波器误判成 δ。
///
/// 口径是**绝对值**而不是相对值：尾数来自打印 / 量化精度，与主抽头的增益无关。
const DELTA_TAIL_MAX_ABS: f32 = 1e-12;

/// 单个格子的执行形态：**编译期**（[`MatrixStage::compile`]）判定一次，运行期只查表，
/// 不比较系数、不分配、不加锁。
#[derive(Debug, Clone, Copy)]
enum CellKernel {
    /// 整格系数全 0（含 `-0.0`）：该格跳过（与改动前的 `silent` 语义一致）。
    Silent,
    /// δ 延迟线且增益恰为 1.0：`out[n] += x[n - tap]`（省掉那一次乘法）。
    DeltaUnity { tap: usize },
    /// δ 延迟线：`out[n] += gain * x[n - tap]`。
    Delta { tap: usize, gain: f32 },
    /// 一般 FIR：逐样本卷积（改动前的实现）。
    Fir,
}

/// 单个矩阵格子的 FIR 状态。
#[derive(Debug)]
struct MatrixCell {
    /// 该格子的 taps 抽头系数（两条路径都保留原样：便于对拍与诊断；运行期只有 Fir 读它）。
    coeffs: Vec<f32>,
    /// 卷积历史：`hist[t] = x[block_start - 1 - t]`。
    ///
    /// 长度按"会被读到的那一段"分配：Fir 格 `taps - 1`；δ 格 `tap`（`tap < taps`，
    /// 只有块首 `n < tap` 的样本会读历史）；静音格 0。
    hist: Vec<f32>,
    /// 执行形态（编译期判定）。
    kernel: CellKernel,
}

impl MatrixCell {
    /// 该格是否整格全 0（跳过）。
    fn is_silent(&self) -> bool {
        matches!(self.kernel, CellKernel::Silent)
    }
}

/// 系数里绝对值最大的抽头下标（并列取最小下标，确定性）。
///
/// **δ 判定与延迟口径共用这一个判据**：若两处各写一遍 argmax，"哪一帧输出最大"就会有两种
/// 答案，延迟与实测峰又会分叉。全零系数返回 0（调用方按"无贡献"处理）。
fn dominant_tap(coeffs: &[f32]) -> usize {
    let mut main_tap = 0usize;
    let mut magnitude = 0.0f32;
    for (index, coeff) in coeffs.iter().enumerate() {
        let abs = coeff.abs();
        if abs > magnitude {
            magnitude = abs;
            main_tap = index;
        }
    }
    main_tap
}

/// 编译期判定一个格子的执行形态（每格只算一次，不进入 RT 路径）。
fn classify_cell(coeffs: &[f32]) -> CellKernel {
    // 顺序有意义：全零（含 -0.0）沿用改动前的 silent 语义，先判。
    if coeffs.iter().all(|coeff| *coeff == 0.0) {
        return CellKernel::Silent;
    }
    // 主抽头 = 绝对值最大的那个；并列时取下标最小的（与延迟口径同一判据）。
    let main_tap = dominant_tap(coeffs);
    let is_delta = coeffs
        .iter()
        .enumerate()
        .all(|(index, coeff)| index == main_tap || coeff.abs() <= DELTA_TAIL_MAX_ABS);
    if !is_delta {
        return CellKernel::Fir;
    }
    let gain = coeffs[main_tap];
    if gain == 1.0 {
        CellKernel::DeltaUnity { tap: main_tap }
    } else {
        CellKernel::Delta {
            tap: main_tap,
            gain,
        }
    }
}

// ===========================================================================
// 延迟口径（全模块唯一实现）
// ===========================================================================
//
// 这个块是 matrix 段延迟的**唯一**计算处。准入与图都从 `latency_samples` 取值，谁都不要再写
// 第二份公式：本文件历史上与 `admission.rs` 各算一份、且都按"系数居中"算，部署方案因此同时
// 存在 2040（准入）/ 12527（图）/ 4080（实测）三个数。

/// 一侧重采样器的群延迟（全速率样本）。
///
/// 低速率路径每列构造 `RationalResampler::new(F, 1, P)`、每行构造 `new(1, F, P)`，
/// 两者原型长度都是 `P × F`：抽取器的群延迟是 `(P×F − 1) / 2` 个**输入**样本，插值器是
/// 同值个**输出**样本，所以支路两端的重采样器相加正好 `P×F − 1`。
///
/// 这里**不**重新推导 core 的原型长度公式，而是钉住它：单元测试
/// `latency_side_delay_matches_core_resampler` 用真实的 [`RationalResampler`] 实例核对，
/// core 改公式时这条测试先红，两套口径不会悄悄分叉。
fn low_rate_side_delay(factor: usize) -> f64 {
    (RESAMPLE_TAPS_PER_PHASE as f64 * factor as f64 - 1.0) / 2.0
}

/// 一条支路（主轴或某个低频带）的延迟：重采样器两侧 + **主抽头位置** × 抽取因子。
fn branch_latency(decimation: u8, interpolation: u8, peak_tap: u64) -> u64 {
    let decimation = u64::from(decimation.max(1));
    let interpolation = u64::from(interpolation.max(1));
    if decimation == 1 && interpolation == 1 {
        // 全速率：主抽头位置就是输出峰所在帧，无重采样器。
        return peak_tap;
    }
    // 低速率域一个样本 = `decimation` 个**输入**样本（抽取器群延迟的单位是输入样本），
    // 插值器群延迟的单位是**输出**样本。变比（dec ≠ interp）在编译期被拒绝，这里只是给出
    // 一个与引擎旧公式连续的值，不构成额外承诺。
    let side =
        low_rate_side_delay(decimation as usize) + low_rate_side_delay(interpolation as usize);
    round_samples(side + peak_tap as f64 * decimation as f64)
}

/// 一段系数（`rows × cols` 个格子、每格 `taps`）里**最慢到达**的那个抽头下标。
///
/// 同一行是各格之和：格子之间延迟不同时最后一次到达决定"这条 lane 什么时候才有输出"，
/// 所以取各格主抽头的最大值。系数不完整（长度与 `rows*cols*taps` 不符）时只统计完整的格子：
/// 这种方案本来就会被准入拒绝，这里只要求不 panic。
fn section_peak_tap(coeffs: &[f32], rows: usize, cols: usize, taps: usize) -> u64 {
    if taps == 0 {
        return 0;
    }
    let mut peak = 0u64;
    for cell in 0..rows.saturating_mul(cols) {
        let Some(start) = cell.checked_mul(taps) else {
            break;
        };
        let Some(end) = start.checked_add(taps) else {
            break;
        };
        let Some(slice) = coeffs.get(start..end) else {
            break;
        };
        peak = peak.max(dominant_tap(slice) as u64);
    }
    peak
}

/// matrix 段延迟（全采样率样本）：主轴与每个低频带各算一条支路，取**最慢**的一条。
///
/// 支路之间是求和关系，延迟不同就会在输出上梳状干涉；调用方（保护段的延迟线、分支对齐）
/// 要拿这个数去补别的支路，所以报的必须是最后一次到达，而不是平均值。
///
/// **这是本模块对外唯一的延迟口径**：`crate::admission` 与
/// [`MatrixStage::estimated_latency_samples`] 都从这里取值。
pub(crate) fn latency_samples(section: &MatrixSection) -> u64 {
    let rows = usize::from(section.rows);
    let cols = usize::from(section.cols);
    let mut worst = branch_latency(
        section.decimation,
        section.interpolation,
        section_peak_tap(&section.coeffs, rows, cols, section.taps as usize),
    );
    for band in &section.bands {
        let band_delay = branch_latency(
            band.decimation,
            band.interpolation,
            section_peak_tap(&band.coeffs, rows, cols, band.taps as usize),
        );
        worst = worst.max(band_delay);
    }
    worst
}

/// 低速率域状态（仅 `decimation == interpolation == F > 1` 时存在）。
#[derive(Debug)]
struct LowRateState {
    /// 抽取 / 插值因子 F（= decimation = interpolation）。
    factor: usize,
    /// 低速率域每块最大样本数（= chunk_frames / F）。
    stride_low: usize,
    /// 每列一个抽取器（F/1）。
    decimators: Vec<RationalResampler>,
    /// 每行一个插值器（1/F）。
    interpolators: Vec<RationalResampler>,
    /// 抽取后的列信号平面（`cols * stride_low`）。
    low_in: Vec<f32>,
    /// 低速率域矩阵输出平面（`rows * stride_low`）。
    low_out: Vec<f32>,
}

/// 矩阵段的执行形态。
#[derive(Debug)]
enum MatrixMode {
    /// identity 判据成立：逐样本拷贝。
    Identity,
    /// 全速率满矩阵直接卷积（decimation == interpolation == 1）。
    FullRate,
    /// 低速率域满矩阵卷积 + 抽取 / 插值重采样。
    LowRate(LowRateState),
}

/// matrix 段状态。
#[derive(Debug)]
pub(crate) struct MatrixStage {
    /// 输出 lane 数。
    rows: usize,
    /// 输入 lane 数。
    cols: usize,
    /// 每格抽头数（低速率形态下是低速率域的抽头数）。
    taps: usize,
    /// 执行形态。
    mode: MatrixMode,
    /// 行优先排列的格子（`rows * cols`），Identity 模式下为空。
    cells: Vec<MatrixCell>,
    /// 低频带子矩阵：各自独立速率，结果累加到主轴输出。
    bands: Vec<LowRateBand>,
    /// 低频带累加用的临时输出平面（`rows * chunk_frames`）。
    band_out: Vec<f32>,
    /// 临时输出平面的行跨度（= `chunk_frames`）。
    band_stride: usize,
    /// 本段延迟（全采样率样本），编译期由 [`latency_samples`] 算**一次**，运行期只读。
    latency_samples: u64,
}

/// 低频带子矩阵：独立速率、独立历史，输出累加到主轴输出。
#[derive(Debug)]
struct LowRateBand {
    /// 低速率域的每格抽头数。
    taps: usize,
    /// 行优先排列的格子（`rows * cols`）。
    cells: Vec<MatrixCell>,
    /// 抽取 / 插值状态。
    low: LowRateState,
}

impl MatrixStage {
    /// 编译 matrix 段。
    ///
    /// `chunk_frames` 是宿主每块处理的最大帧数（全采样率），用于算出低速率域每块样本数并
    /// 一次性分配低速率缓冲。
    pub(crate) fn compile(
        section: &MatrixSection,
        cols: usize,
        rows: usize,
        chunk_frames: usize,
    ) -> Result<Self, CompileError> {
        if section.cols as usize != cols || section.rows as usize != rows {
            return Err(CompileError::LaneMismatch {
                stage: "matrix",
                expected: cols,
                actual: section.cols as usize,
            });
        }
        if rows == 0 || cols == 0 {
            return Err(CompileError::InvalidSection(
                "matrix rows and cols must be positive",
            ));
        }
        let taps = section.taps as usize;
        if taps == 0 {
            return Err(CompileError::InvalidSection("matrix taps must be positive"));
        }
        let expected = rows
            .checked_mul(cols)
            .and_then(|cells| cells.checked_mul(taps))
            .ok_or(CompileError::InvalidSection(
                "matrix coefficient count overflow",
            ))?;
        if section.coeffs.len() != expected {
            return Err(CompileError::InvalidSection(
                "matrix coefficient count mismatch",
            ));
        }
        for coeff in &section.coeffs {
            if !coeff.is_finite() {
                return Err(CompileError::NonFiniteCoefficient("matrix"));
            }
        }
        let decimation = usize::from(section.decimation);
        let interpolation = usize::from(section.interpolation);
        if decimation == 0 || interpolation == 0 {
            return Err(CompileError::InvalidSection(
                "matrix decimation and interpolation must be positive",
            ));
        }
        if decimation > MAX_MATRIX_RATE_FACTOR || interpolation > MAX_MATRIX_RATE_FACTOR {
            return Err(CompileError::UnsupportedRates {
                decimation: section.decimation,
                interpolation: section.interpolation,
            });
        }
        if decimation != interpolation {
            // 固定速率图要求 matrix 段输入 / 输出速率一致；变比（ASRC）留给后续任务。
            return Err(CompileError::UnsupportedRates {
                decimation: section.decimation,
                interpolation: section.interpolation,
            });
        }
        if decimation > 1 && !is_multiple(chunk_frames, decimation) {
            return Err(CompileError::InvalidSection(
                "matrix decimation must divide the processing chunk size",
            ));
        }
        let cells = Self::build_cells(&section.coeffs, rows, cols, taps);
        // 低频带：与主矩阵共用 rows/cols，各自独立速率；结果在 process 里累加到主轴输出。
        let mut bands = Vec::with_capacity(section.bands.len());
        for band in &section.bands {
            let band_taps = band.taps as usize;
            if band_taps == 0 {
                return Err(CompileError::InvalidSection(
                    "matrix band taps must be positive",
                ));
            }
            let band_expected = rows
                .checked_mul(cols)
                .and_then(|cells| cells.checked_mul(band_taps))
                .ok_or(CompileError::InvalidSection(
                    "matrix band coefficient count overflow",
                ))?;
            if band.coeffs.len() != band_expected {
                return Err(CompileError::InvalidSection(
                    "matrix band coefficient count mismatch",
                ));
            }
            for coeff in &band.coeffs {
                if !coeff.is_finite() {
                    return Err(CompileError::NonFiniteCoefficient("matrix band"));
                }
            }
            let band_decimation = usize::from(band.decimation);
            let band_interpolation = usize::from(band.interpolation);
            if band_decimation == 0 || band_interpolation == 0 {
                return Err(CompileError::InvalidSection(
                    "matrix band decimation and interpolation must be positive",
                ));
            }
            if band_decimation > MAX_MATRIX_RATE_FACTOR
                || band_interpolation > MAX_MATRIX_RATE_FACTOR
            {
                return Err(CompileError::UnsupportedRates {
                    decimation: band.decimation,
                    interpolation: band.interpolation,
                });
            }
            if band_decimation != band_interpolation {
                return Err(CompileError::UnsupportedRates {
                    decimation: band.decimation,
                    interpolation: band.interpolation,
                });
            }
            if band_decimation > 1 && !is_multiple(chunk_frames, band_decimation) {
                return Err(CompileError::InvalidSection(
                    "matrix band decimation must divide the processing chunk size",
                ));
            }
            let band_cells = Self::build_cells(&band.coeffs, rows, cols, band_taps);
            let band_low = Self::compile_low_rate(band_decimation, cols, rows, chunk_frames)?;
            bands.push(LowRateBand {
                taps: band_taps,
                cells: band_cells,
                low: band_low,
            });
        }
        let band_out = vec![0.0f32; rows * chunk_frames];
        // identity 判据：rows == cols、taps == 1、对角 1.0 其余 0（只在全速率形态成立）。
        let identity = decimation == 1
            && rows == cols
            && taps == 1
            && section.coeffs.iter().enumerate().all(|(index, coeff)| {
                if index % (cols + 1) == 0 {
                    *coeff == 1.0
                } else {
                    *coeff == 0.0
                }
            });
        // 延迟口径只算一次（不变量：图上报的数与准入用的数是同一个函数的结果）。
        let latency_samples = latency_samples(section);
        if identity {
            return Ok(Self {
                rows,
                cols,
                taps,
                mode: MatrixMode::Identity,
                cells: Vec::new(),
                bands,
                band_out,
                band_stride: chunk_frames,
                latency_samples,
            });
        }
        let mode = if decimation == 1 {
            MatrixMode::FullRate
        } else {
            MatrixMode::LowRate(Self::compile_low_rate(
                decimation,
                cols,
                rows,
                chunk_frames,
            )?)
        };
        Ok(Self {
            rows,
            cols,
            taps,
            mode,
            cells,
            bands,
            band_out,
            band_stride: chunk_frames,
            latency_samples,
        })
    }

    /// 把一段行优先系数切成格子：逐格判定执行形态，并按需分配历史。
    ///
    /// 历史长度只分配"会被读到的那一段"：δ 格只读块首 `tap` 个样本（`hist[tap - 1 - n]`），
    /// 所以 `tap` 就够（`tap < taps`）；Fir 格要全 `taps - 1`；静音格 0。
    fn build_cells(coeffs: &[f32], rows: usize, cols: usize, taps: usize) -> Vec<MatrixCell> {
        let mut cells = Vec::with_capacity(rows * cols);
        for row in 0..rows {
            for col in 0..cols {
                let base = (row * cols + col) * taps;
                let cell_coeffs = coeffs[base..base + taps].to_vec();
                let kernel = classify_cell(&cell_coeffs);
                let hist_len = match kernel {
                    CellKernel::Silent => 0,
                    CellKernel::Delta { tap, .. } | CellKernel::DeltaUnity { tap } => tap,
                    CellKernel::Fir => taps - 1,
                };
                cells.push(MatrixCell {
                    coeffs: cell_coeffs,
                    hist: vec![0.0f32; hist_len],
                    kernel,
                });
            }
        }
        cells
    }

    /// 编译低速率域：每列一个抽取器、每行一个插值器，并一次性分配低速率平面。
    fn compile_low_rate(
        factor: usize,
        cols: usize,
        rows: usize,
        chunk_frames: usize,
    ) -> Result<LowRateState, CompileError> {
        let stride_low = chunk_frames / factor;
        // 每个 lane 一个独立状态的重采样器（系数相同；构造在 NONRT，允许重复计算）。
        let mut decimators = Vec::with_capacity(cols);
        for _ in 0..cols {
            decimators.push(
                RationalResampler::new(
                    factor as u32,
                    1,
                    RESAMPLE_TAPS_PER_PHASE,
                    RESAMPLE_CUTOFF_NORM,
                )
                .map_err(|_| {
                    CompileError::InvalidSection("matrix decimation resampler rejected")
                })?,
            );
        }
        let mut interpolators = Vec::with_capacity(rows);
        for _ in 0..rows {
            interpolators.push(
                RationalResampler::new(
                    1,
                    factor as u32,
                    RESAMPLE_TAPS_PER_PHASE,
                    RESAMPLE_CUTOFF_NORM,
                )
                .map_err(|_| {
                    CompileError::InvalidSection("matrix interpolation resampler rejected")
                })?,
            );
        }
        let low_in_len = cols
            .checked_mul(stride_low)
            .ok_or(CompileError::InvalidSection(
                "matrix low-rate buffer size overflow",
            ))?;
        let low_out_len = rows
            .checked_mul(stride_low)
            .ok_or(CompileError::InvalidSection(
                "matrix low-rate buffer size overflow",
            ))?;
        Ok(LowRateState {
            factor,
            stride_low,
            decimators,
            interpolators,
            low_in: vec![0.0f32; low_in_len],
            low_out: vec![0.0f32; low_out_len],
        })
    }

    /// 处理一个子块：`input` 为 `cols` 个平面，`output` 为 `rows` 个平面。
    pub(crate) fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        stride: usize,
        frames: usize,
    ) {
        let Self {
            rows,
            cols,
            taps,
            mode,
            cells,
            bands,
            band_out,
            band_stride,
            // 延迟只在编译期算一次，运行期不读（RT 路径零成本）。
            latency_samples: _,
        } = self;
        let rows = *rows;
        let cols = *cols;
        let taps = *taps;
        let band_stride = *band_stride;
        match mode {
            MatrixMode::Identity => {
                let mut lane = 0;
                while lane < rows {
                    let inp = &input[lane * stride..lane * stride + frames];
                    output[lane * stride..lane * stride + frames].copy_from_slice(inp);
                    lane += 1;
                }
            }
            MatrixMode::FullRate => {
                Self::full_rate_matrix(cells, cols, rows, taps, input, output, stride, frames);
            }
            MatrixMode::LowRate(low) => {
                Self::low_rate_matrix(cells, low, cols, rows, taps, input, output, stride, frames);
            }
        }
        // 低频带：各自跑一遍低速率域，结果**累加**到主轴输出（不覆盖主轴已有的内容）。
        // 这是「低通支路走矩阵、高通支路直通、两路在多路矩阵段内求和」的落点：
        // 路由段禁止两条 lane 汇到同一个 DAC，所以求和只能发生在段内。
        let mut index = 0;
        while index < bands.len() {
            {
                let band = &mut bands[index];
                Self::low_rate_matrix(
                    &mut band.cells,
                    &mut band.low,
                    cols,
                    rows,
                    band.taps,
                    input,
                    band_out,
                    band_stride,
                    frames,
                );
            }
            let mut row = 0;
            while row < rows {
                let source = &band_out[row * band_stride..row * band_stride + frames];
                let target = &mut output[row * stride..row * stride + frames];
                let mut frame = 0;
                while frame < frames {
                    target[frame] += source[frame];
                    frame += 1;
                }
                row += 1;
            }
            index += 1;
        }
    }

    /// 全速率满矩阵直接卷积。
    #[allow(clippy::too_many_arguments)]
    fn full_rate_matrix(
        cells: &mut [MatrixCell],
        cols: usize,
        rows: usize,
        taps: usize,
        input: &[f32],
        output: &mut [f32],
        stride: usize,
        frames: usize,
    ) {
        let mut row = 0;
        while row < rows {
            output[row * stride..row * stride + frames].fill(0.0);
            let mut col = 0;
            while col < cols {
                let cell = &mut cells[row * cols + col];
                if !cell.is_silent() {
                    let x = &input[col * stride..col * stride + frames];
                    let out = &mut output[row * stride..row * stride + frames];
                    Self::accumulate_cell(cell, x, out, taps, frames);
                }
                col += 1;
            }
            row += 1;
        }
    }

    /// 低速率域：每列抽取 -> 低速率满矩阵 FIR -> 每行插值。
    #[allow(clippy::too_many_arguments)]
    fn low_rate_matrix(
        cells: &mut [MatrixCell],
        low: &mut LowRateState,
        cols: usize,
        _rows: usize,
        taps: usize,
        input: &[f32],
        output: &mut [f32],
        stride: usize,
        frames: usize,
    ) {
        let factor = low.factor;
        let stride_low = low.stride_low;
        let aligned = frames - frames % factor;
        let low_frames = aligned / factor;
        // 1) 每列抽取到低速率域（列间状态互相独立；块线程串行）。
        Self::low_rate_decimate(low, cols, input, stride, aligned, low_frames);
        // 2) 每行的低速率矩阵卷积 + 插值。这里只按完整行做；每行的 `low_out` 和插值器
        // 都是独立状态，后续多核 worker 可按行区间切分（T404，尚未接线）。
        let low_in = &low.low_in;
        let low_out = &mut low.low_out;
        let interpolators = &mut low.interpolators;
        Self::low_rate_rows(
            cells,
            low_in,
            low_out,
            interpolators,
            cols,
            taps,
            factor,
            stride_low,
            output,
            stride,
            aligned,
            frames,
        );
    }

    /// 低速率域列抽取（单线程共享段）：输入 `cols` 个全速率平面 → `low.low_in`。
    fn low_rate_decimate(
        low: &mut LowRateState,
        cols: usize,
        input: &[f32],
        stride: usize,
        aligned: usize,
        low_frames: usize,
    ) {
        let stride_low = low.stride_low;
        let mut col = 0;
        while col < cols {
            let source = &input[col * stride..col * stride + aligned];
            let target = &mut low.low_in[col * stride_low..col * stride_low + low_frames];
            let written = low.decimators[col].process(source, target);
            if written < low_frames {
                target[written..].fill(0.0);
            }
            col += 1;
        }
    }

    /// 低速率域的按行工作：矩阵 FIR 累加 + 该行插值 + 尾部静音。
    ///
    /// `cells` / `low_out` / `interpolators` 必须同为整段行（调用方负责按行切片的对应关系）。
    /// 行状态互不共享，`low_in` 只读；这是 T404 row-worker 的候选切分点，本函数本身不创建线程。
    #[allow(clippy::too_many_arguments)]
    fn low_rate_rows(
        cells: &mut [MatrixCell],
        low_in: &[f32],
        low_out: &mut [f32],
        interpolators: &mut [RationalResampler],
        cols: usize,
        taps: usize,
        factor: usize,
        stride_low: usize,
        output: &mut [f32],
        stride: usize,
        aligned: usize,
        frames: usize,
    ) {
        let low_frames = aligned / factor;
        let rows = interpolators.len();
        debug_assert_eq!(rows * cols, cells.len());
        let mut row = 0;
        while row < rows {
            low_out[row * stride_low..row * stride_low + low_frames].fill(0.0);
            let mut col = 0;
            while col < cols {
                let cell = &mut cells[row * cols + col];
                if !cell.is_silent() {
                    let source = &low_in[col * stride_low..col * stride_low + low_frames];
                    let target = &mut low_out[row * stride_low..row * stride_low + low_frames];
                    Self::accumulate_cell(cell, source, target, taps, low_frames);
                }
                col += 1;
            }
            let source = &low_out[row * stride_low..row * stride_low + low_frames];
            let target = &mut output[row * stride..row * stride + aligned];
            let written = interpolators[row].process(source, target);
            if written < aligned {
                target[written..].fill(0.0);
            }
            row += 1;
        }
        // 尾部不足一组：fail-safe 静音（不 panic、不破坏跨块状态）。
        if aligned < frames {
            let mut row = 0;
            while row < rows {
                output[row * stride + aligned..row * stride + frames].fill(0.0);
                row += 1;
            }
        }
    }

    /// 把一个格子的贡献累加进输出平面：静音格跳过，δ 格走快速路径，其余走逐样本卷积。
    fn accumulate_cell(
        cell: &mut MatrixCell,
        x: &[f32],
        out: &mut [f32],
        taps: usize,
        frames: usize,
    ) {
        match cell.kernel {
            CellKernel::Silent => {}
            CellKernel::DeltaUnity { tap } => {
                Self::accumulate_delta_unity(cell, tap, x, out, frames);
            }
            CellKernel::Delta { tap, gain } => {
                Self::accumulate_delta(cell, tap, gain, x, out, frames);
            }
            CellKernel::Fir => Self::accumulate_fir(cell, x, out, taps, frames),
        }
    }

    /// δ 快路径：`out[n] += gain * x[n - tap]`（`tap == 0` 退化成纯缩放）。
    ///
    /// 块首 `tap` 个样本的 `x[n - tap]` 落在上一块的历史里（`hist[tap - 1 - n]`，历史是
    /// 从旧到新反向存的），其余直接取块内 `x` 的下标偏移。两段都是顺序读 + 标量乘，
    /// 无分配、无锁、无分支。
    fn accumulate_delta(
        cell: &mut MatrixCell,
        tap: usize,
        gain: f32,
        x: &[f32],
        out: &mut [f32],
        frames: usize,
    ) {
        let from_hist = tap.min(frames);
        for (target, source) in out[..from_hist]
            .iter_mut()
            .zip(cell.hist[tap - from_hist..tap].iter().rev())
        {
            *target += gain * source;
        }
        for (target, source) in out[from_hist..frames]
            .iter_mut()
            .zip(x[..frames - from_hist].iter())
        {
            *target += gain * source;
        }
        shift_history(&mut cell.hist, x, frames);
    }

    /// δ 且增益恰为 1.0：`out[n] += x[n - tap]`（连那一次乘法都省）。
    ///
    /// 数值上等价：`1.0 * v` 与 `v` 逐位相同（含 ±0 与 ±inf），所以这条路径同样与卷积逐位相同。
    fn accumulate_delta_unity(
        cell: &mut MatrixCell,
        tap: usize,
        x: &[f32],
        out: &mut [f32],
        frames: usize,
    ) {
        let from_hist = tap.min(frames);
        for (target, source) in out[..from_hist]
            .iter_mut()
            .zip(cell.hist[tap - from_hist..tap].iter().rev())
        {
            *target += *source;
        }
        for (target, source) in out[from_hist..frames]
            .iter_mut()
            .zip(x[..frames - from_hist].iter())
        {
            *target += *source;
        }
        shift_history(&mut cell.hist, x, frames);
    }

    /// 一般 FIR：逐样本卷积（tap 升序累加，历史跨块保留）。实现与改动前逐位相同。
    fn accumulate_fir(
        cell: &mut MatrixCell,
        x: &[f32],
        out: &mut [f32],
        taps: usize,
        frames: usize,
    ) {
        let mut frame = 0;
        while frame < frames {
            let mut acc = cell.coeffs[0] * x[frame];
            let mut tap = 1;
            while tap < taps {
                let value = if tap <= frame {
                    x[frame - tap]
                } else {
                    cell.hist[tap - 1 - frame]
                };
                acc += cell.coeffs[tap] * value;
                tap += 1;
            }
            out[frame] += acc;
            frame += 1;
        }
        shift_history(&mut cell.hist, x, frames);
    }

    /// 本段延迟（全采样率样本）。
    ///
    /// 数值在编译期由 [`latency_samples`] 算**一次**并存在这里（本方法只是读字段）：图上报的
    /// 数、准入判据用的数因此必然同源。口径是「冲激峰落在第几帧」——重采样器两侧群延迟 +
    /// **主抽头位置** × 抽取因子，不是 `(taps - 1) / 2` 那个"容器中心"假设；理由与实测见
    /// 模块文档「延迟」。
    ///
    /// 段内多条支路（主轴 + 各低频带）是求和关系，延迟不同就会在输出上梳状干涉，所以报的是
    /// 各支路里**最慢**的一条：调用方要用它去给别的支路补延迟（例如保护段的延迟线）。
    pub(crate) fn estimated_latency_samples(&self) -> u64 {
        self.latency_samples
    }
}

/// 卷积历史滚动：`hist[t] = x[frames - 1 - t]`，比本块更旧的样本沿 `frames` 往下标大的方向平移。
///
/// `hist.len()` 就是这一格要维护的样本数（Fir 格 `taps - 1`，δ 格 `tap`）。旧值要搬到
/// 更高的下标，所以先整体右移（`copy_within` 处理重叠），再用本块样本填最前面的一段；
/// 目标下标全部严格大于源下标，所以不存在读写冲突。
fn shift_history(hist: &mut [f32], x: &[f32], frames: usize) {
    let limit = hist.len();
    if limit == 0 {
        return;
    }
    if frames >= limit {
        for (slot, sample) in hist.iter_mut().zip(x[frames - limit..frames].iter().rev()) {
            *slot = *sample;
        }
    } else {
        hist.copy_within(..limit - frames, frames);
        for (slot, sample) in hist[..frames].iter_mut().zip(x[..frames].iter().rev()) {
            *slot = *sample;
        }
    }
}

/// `chunk_frames % factor == 0`。
///
/// workspace MSRV 1.80：`usize::is_multiple_of` 自 1.87 才稳定，这里保持取模写法并
/// 关掉对应的 clippy 建议（与 `crates/aoip-aes67` 的处理一致）。
#[allow(clippy::manual_is_multiple_of)]
fn is_multiple(chunk_frames: usize, factor: usize) -> bool {
    chunk_frames % factor == 0
}

/// 四舍五入到样本数（估算值可能带 0.5 样本；返回最近整数）。
fn round_samples(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else {
        value.round() as u64
    }
}

#[cfg(test)]
mod tests {
    //! δ 快速路径（D-1）的验收测试。
    //!
    //! 目标是"**逐位相同**"，所以参考实现是改动前 `accumulate_cell` 的**原样抄写**（不共享新
    //! 代码路径），比较用 `f32::to_bits`。

    use khaen_core::plan::MatrixSection;

    use super::*;

    /// 与部署配置一致的块长（48 kHz / 128 帧 = 2.667 ms 预算）。
    const FRAMES: usize = 128;
    /// 部署方案主矩阵的 δ 抽头下标（4080 样本 ≈ 85 ms @ 48 kHz）。
    const DEPLOYED_DELTA_TAP: usize = 4080;

    // -----------------------------------------------------------------------
    // 信号 / 块工具
    // -----------------------------------------------------------------------

    /// 确定性伪随机信号：值域 (-1, 1)，与 `tests/graph_matrix_3k.rs` 同一 LCG（跨平台一致）。
    fn signal(samples: usize, seed: u32) -> Vec<f32> {
        let mut state = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let mut out = Vec::with_capacity(samples);
        for _ in 0..samples {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = (state >> 8) as f32 / (1u32 << 24) as f32;
            out.push(unit * 2.0 - 1.0);
        }
        out
    }

    /// 往信号里掺精确 `0.0`：验证"尾抽头的符号零不泄漏到输出"这条位级边界。
    fn sprinkle_zeros(mut samples: Vec<f32>) -> Vec<f32> {
        for (index, value) in samples.iter_mut().enumerate() {
            if index % 7 == 3 {
                *value = 0.0;
            }
        }
        samples
    }

    /// 把每条 lane 的整段信号切成 `frames` 帧一块的平面布局（`lane * frames + frame`）。
    fn planar_blocks(signals: &[Vec<f32>], frames: usize) -> Vec<Vec<f32>> {
        let lanes = signals.len();
        let blocks = signals.first().map_or(0, |data| data.len() / frames);
        (0..blocks)
            .map(|block| {
                let mut out = vec![0.0f32; lanes * frames];
                for (lane, data) in signals.iter().enumerate() {
                    out[lane * frames..lane * frames + frames]
                        .copy_from_slice(&data[block * frames..block * frames + frames]);
                }
                out
            })
            .collect()
    }

    /// 按固定块长把一段块喂给矩阵段，返回每块的输出平面。
    fn run_blocks(
        stage: &mut MatrixStage,
        rows: usize,
        frames: usize,
        blocks: &[Vec<f32>],
    ) -> Vec<Vec<f32>> {
        blocks
            .iter()
            .map(|block| {
                let mut out = vec![0.0f32; rows * frames];
                stage.process(block, &mut out, frames, frames);
                out
            })
            .collect()
    }

    /// 逐位比较（`to_bits`：+0.0 / -0.0 与 NaN 都按位算）。
    fn assert_bits_equal(actual: &[f32], expected: &[f32], what: &str) {
        assert_eq!(actual.len(), expected.len(), "{what}: 长度不同");
        for (index, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert_eq!(
                a.to_bits(),
                e.to_bits(),
                "{what}: 样本 {index} 位模式不同（{a} vs {e}）"
            );
        }
    }

    // -----------------------------------------------------------------------
    // 改动前的实现（参考基准，别优化它）
    // -----------------------------------------------------------------------

    /// 改动前 `accumulate_cell` 的格子状态。
    struct ReferenceCell {
        coeffs: Vec<f32>,
        hist: Vec<f32>,
    }

    /// 改动前的逐样本卷积 + 历史更新（从 git HEAD 的实现原样抄写）。
    fn reference_accumulate(
        cell: &mut ReferenceCell,
        x: &[f32],
        out: &mut [f32],
        taps: usize,
        frames: usize,
    ) {
        let mut frame = 0;
        while frame < frames {
            let mut acc = cell.coeffs[0] * x[frame];
            let mut tap = 1;
            while tap < taps {
                let value = if tap <= frame {
                    x[frame - tap]
                } else {
                    cell.hist[tap - 1 - frame]
                };
                acc += cell.coeffs[tap] * value;
                tap += 1;
            }
            out[frame] += acc;
            frame += 1;
        }
        let mut index = taps - 1;
        while index > 0 {
            index -= 1;
            cell.hist[index] = if frames > index {
                x[frames - 1 - index]
            } else {
                cell.hist[index - frames]
            };
        }
    }

    /// 参考矩阵：与改动前相同的跳过规则（整格全 0 才跳过），其余逐样本卷积。
    fn reference_run(
        coeffs: &[f32],
        rows: usize,
        cols: usize,
        taps: usize,
        blocks: &[Vec<f32>],
        frames: usize,
    ) -> Vec<Vec<f32>> {
        let mut cells: Vec<ReferenceCell> = (0..rows * cols)
            .map(|index| {
                let base = index * taps;
                ReferenceCell {
                    coeffs: coeffs[base..base + taps].to_vec(),
                    hist: vec![0.0f32; taps - 1],
                }
            })
            .collect();
        blocks
            .iter()
            .map(|block| {
                let mut out = vec![0.0f32; rows * frames];
                for row in 0..rows {
                    for col in 0..cols {
                        let cell = &mut cells[row * cols + col];
                        if cell.coeffs.iter().all(|coeff| *coeff == 0.0) {
                            continue;
                        }
                        reference_accumulate(
                            cell,
                            &block[col * frames..col * frames + frames],
                            &mut out[row * frames..row * frames + frames],
                            taps,
                            frames,
                        );
                    }
                }
                out
            })
            .collect()
    }

    /// 编译一个 matrix 段（`chunk_frames` 取测试块长）。
    fn compile_stage(
        section: &MatrixSection,
        rows: usize,
        cols: usize,
        frames: usize,
    ) -> MatrixStage {
        MatrixStage::compile(section, cols, rows, frames).expect("compile matrix stage")
    }

    // -------------------------------------------------------------------
    // δ 格：与逐样本卷积逐位相同
    // -------------------------------------------------------------------

    /// δ 格（单抽头）必须与改动前的逐样本卷积**逐位相同**：a = 1 / 0.5 / -1，d = 0 / 1 / 7 / 4080。
    ///
    /// 4080 那一档跑 34 块（4352 样本）> 4080，信号真正跨过延迟，覆盖"d 跨块"的历史分支；
    /// 纯缩放档（taps = 1、d = 0）覆盖"没有历史"的退化分支。
    #[test]
    fn delta_cells_match_convolution_bit_exactly() {
        let frames = FRAMES;
        let blocks = 34;
        // (增益, taps, 抽头下标)
        let cases: [(f32, usize, usize); 6] = [
            (1.0, 2, 0),  // 免乘变体（taps = 2 才不会被 identity 判据吃掉）
            (0.5, 1, 0),  // 纯缩放：没有历史
            (-1.0, 2, 1), // d = 1：跨块历史的最低一档
            (1.0, 8, 7),  // d = 7 < frames：块内偏移 + 历史前缀
            (0.5, DEPLOYED_DELTA_TAP + 1, DEPLOYED_DELTA_TAP), // 部署形态
            (-1.0, DEPLOYED_DELTA_TAP + 1, DEPLOYED_DELTA_TAP),
        ];
        for (gain, taps, tap) in cases {
            let mut coeffs = vec![0.0f32; taps];
            coeffs[tap] = gain;
            let section = MatrixSection::single_band(1, 1, 1, 1, taps as u32, coeffs.clone());
            for sprinkle in [false, true] {
                let mut lane = signal(frames * blocks, 0x5EED);
                if sprinkle {
                    lane = sprinkle_zeros(lane);
                }
                let blocks_data = planar_blocks(&[lane], frames);
                let mut stage = compile_stage(&section, 1, 1, frames);
                let actual = run_blocks(&mut stage, 1, frames, &blocks_data);
                let expected = reference_run(&coeffs, 1, 1, taps, &blocks_data, frames);
                for (block, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
                    assert_bits_equal(
                        a,
                        e,
                        &format!("δ a={gain} d={tap} taps={taps} 掺零={sprinkle} 块={block}"),
                    );
                }
            }
        }
    }

    // -------------------------------------------------------------------
    // 判定口径
    // -------------------------------------------------------------------

    /// δ 判定口径：主抽头 = 绝对值最大者；其余抽头绝对值 `<= 1e-12` 才算 δ；增益 1.0 走免乘变体。
    ///
    /// 阈值取 1e-12 而不是精确 0 的理由见 `DELTA_TAIL_MAX_ABS` 的注释（fork 尾数）。
    #[test]
    fn delta_classification_threshold_and_unity() {
        // 精确 δ
        assert!(matches!(
            classify_cell(&[0.0, 1.0, 0.0]),
            CellKernel::DeltaUnity { tap: 1 }
        ));
        assert!(matches!(
            classify_cell(&[0.5, 0.0]),
            CellKernel::Delta { tap: 0, gain } if gain == 0.5
        ));
        // 阈值内（fork 残留的 1e-16 尾数）：仍是 δ，且主抽头不被尾数抢走
        assert!(matches!(
            classify_cell(&[1e-16, 0.75, -1e-16]),
            CellKernel::Delta { tap: 1, gain } if gain == 0.75
        ));
        assert!(matches!(
            classify_cell(&[1e-12, 0.5, 0.0]),
            CellKernel::Delta { tap: 1, .. }
        ));
        // 阈值外：普通 FIR
        assert!(matches!(classify_cell(&[2e-12, 0.5, 0.0]), CellKernel::Fir));
        assert!(matches!(classify_cell(&[0.5, 0.25]), CellKernel::Fir));
        // 整格全零（含 -0.0）保持改动前的 silent 语义
        assert!(matches!(classify_cell(&[0.0, -0.0]), CellKernel::Silent));
        // 负增益不是免乘变体
        assert!(matches!(
            classify_cell(&[0.0, 0.0, -1.0]),
            CellKernel::Delta { tap: 2, gain } if gain == -1.0
        ));
    }

    /// δ 格的历史只分配 `d` 个样本（Fir 格 `taps - 1`，静音格 0）——构造期一次性分配。
    #[test]
    fn delta_cells_allocate_history_by_tap() {
        let frames = 64;
        // d = 4080（部署形态）
        let mut coeffs = vec![0.0f32; DEPLOYED_DELTA_TAP + 1];
        coeffs[DEPLOYED_DELTA_TAP] = 1.0;
        let section =
            MatrixSection::single_band(1, 1, 1, 1, (DEPLOYED_DELTA_TAP + 1) as u32, coeffs);
        let stage = compile_stage(&section, 1, 1, frames);
        assert!(matches!(
            stage.cells[0].kernel,
            CellKernel::DeltaUnity {
                tap: DEPLOYED_DELTA_TAP
            }
        ));
        assert_eq!(stage.cells[0].hist.len(), DEPLOYED_DELTA_TAP);

        // d = 0：不需要历史
        let mut coeffs = vec![0.0f32; 4];
        coeffs[0] = 0.5;
        let section = MatrixSection::single_band(1, 1, 1, 1, 4, coeffs);
        let stage = compile_stage(&section, 1, 1, frames);
        assert!(matches!(
            stage.cells[0].kernel,
            CellKernel::Delta { tap: 0, .. }
        ));
        assert_eq!(stage.cells[0].hist.len(), 0);

        // 密集格：taps - 1
        let section = MatrixSection::single_band(
            1,
            1,
            1,
            1,
            6,
            vec![0.5, 0.25, 0.125, 0.0625, 0.031_25, 0.015_625],
        );
        let stage = compile_stage(&section, 1, 1, frames);
        assert!(matches!(stage.cells[0].kernel, CellKernel::Fir));
        assert_eq!(stage.cells[0].hist.len(), 5);

        // 静音格：0
        let section = MatrixSection::single_band(1, 1, 1, 1, 3, vec![0.0; 3]);
        let stage = compile_stage(&section, 1, 1, frames);
        assert!(matches!(stage.cells[0].kernel, CellKernel::Silent));
        assert_eq!(stage.cells[0].hist.len(), 0);
    }

    // -------------------------------------------------------------------
    // 非 δ 格：改动前的数值行为逐位不变
    // -------------------------------------------------------------------

    /// 密集系数格走原路径：与改动前的逐样本卷积**逐位相同**（固定随机系数集回归）。
    #[test]
    fn dense_cells_still_match_convolution_bit_exactly() {
        let frames = 64;
        let blocks = 20;
        let rows = 3;
        let cols = 2;
        let taps = 17;
        // 固定随机系数集：seed 固定 → 跨平台确定；随机值不可能落进 δ 判定。
        let coeffs = signal(rows * cols * taps, 0xD1CE);
        let section =
            MatrixSection::single_band(rows as u16, cols as u16, 1, 1, taps as u32, coeffs.clone());
        let mut stage = compile_stage(&section, rows, cols, frames);
        assert!(
            stage
                .cells
                .iter()
                .all(|cell| matches!(cell.kernel, CellKernel::Fir)),
            "随机密集系数集里出现了非 Fir 格"
        );
        let lanes: Vec<Vec<f32>> = (0..cols)
            .map(|lane| signal(frames * blocks, 0x5EED + lane as u32))
            .collect();
        let blocks_data = planar_blocks(&lanes, frames);
        let actual = run_blocks(&mut stage, rows, frames, &blocks_data);
        let expected = reference_run(&coeffs, rows, cols, taps, &blocks_data, frames);
        for (block, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert_bits_equal(a, e, &format!("密集矩阵块={block}"));
        }
    }

    /// 混合矩阵：3 个 δ 格（免乘 / 缩放 / 负增益）+ 2 个密集格 + 1 个静音格，结果与卷积逐位相同。
    #[test]
    fn mixed_matrix_with_delta_and_dense_cells_matches_convolution() {
        let frames = 64;
        let blocks = 12;
        let rows = 2;
        let cols = 3;
        let taps = 9;
        let mut unit_delta = vec![0.0f32; taps];
        unit_delta[0] = 1.0;
        let mut scaled_delta = vec![0.0f32; taps];
        scaled_delta[4] = 0.5;
        let mut negative_delta = vec![0.0f32; taps];
        negative_delta[8] = -1.0;
        let dense_a = vec![0.25f32, -0.5, 0.125, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let dense_b = vec![0.5f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.25];
        let silent = vec![0.0f32; taps];
        // 行优先：(0,0) (0,1) (0,2) | (1,0) (1,1) (1,2)
        let cells: [&[f32]; 6] = [
            &unit_delta,
            &scaled_delta,
            &dense_a,
            &silent,
            &negative_delta,
            &dense_b,
        ];
        let mut coeffs = Vec::with_capacity(rows * cols * taps);
        for cell in cells {
            coeffs.extend_from_slice(cell);
        }
        let section =
            MatrixSection::single_band(rows as u16, cols as u16, 1, 1, taps as u32, coeffs.clone());
        let mut stage = compile_stage(&section, rows, cols, frames);
        // 判定：3 个 δ + 2 个密集 + 1 个静音，一格不差。
        assert!(matches!(
            stage.cells[0].kernel,
            CellKernel::DeltaUnity { tap: 0 }
        ));
        assert!(matches!(
            stage.cells[1].kernel,
            CellKernel::Delta { tap: 4, gain } if gain == 0.5
        ));
        assert!(matches!(stage.cells[2].kernel, CellKernel::Fir));
        assert!(matches!(stage.cells[3].kernel, CellKernel::Silent));
        assert!(matches!(
            stage.cells[4].kernel,
            CellKernel::Delta { tap: 8, gain } if gain == -1.0
        ));
        assert!(matches!(stage.cells[5].kernel, CellKernel::Fir));

        let lanes: Vec<Vec<f32>> = (0..cols)
            .map(|lane| sprinkle_zeros(signal(frames * blocks, 0xA11CE + lane as u32)))
            .collect();
        let blocks_data = planar_blocks(&lanes, frames);
        let actual = run_blocks(&mut stage, rows, frames, &blocks_data);
        let expected = reference_run(&coeffs, rows, cols, taps, &blocks_data, frames);
        for (block, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert_bits_equal(a, e, &format!("混合矩阵块={block}"));
        }
    }

    /// 阈值内的非零尾数（fork 残留）：判成 δ，与卷积的偏差有上界（阈值本身的定义）。
    ///
    /// 上界 `1e-12 × Σ|尾抽头 × 输入| <= 1e-12 × taps × max|x|`；实测远小于它（尾数只有 1e-16，
    /// 加进 0.75 量级的累加器时连 1 ULP 都动不了）。
    #[test]
    fn tiny_tail_delta_deviation_is_bounded() {
        let frames = FRAMES;
        let blocks = 8;
        let taps = 65;
        let tap = 5;
        for tail in [1e-16f32, 1e-13] {
            let mut coeffs = vec![tail; taps];
            coeffs[tap] = 0.75;
            let section = MatrixSection::single_band(1, 1, 1, 1, taps as u32, coeffs.clone());
            let mut stage = compile_stage(&section, 1, 1, frames);
            assert!(
                matches!(stage.cells[0].kernel, CellKernel::Delta { tap: 5, .. }),
                "尾数 {tail} 应该被判成 δ"
            );
            let lane = signal(frames * blocks, 0xF00D);
            let blocks_data = planar_blocks(&[lane], frames);
            let actual = run_blocks(&mut stage, 1, frames, &blocks_data);
            let expected = reference_run(&coeffs, 1, 1, taps, &blocks_data, frames);
            let mut worst = 0.0f32;
            for (a, e) in actual.iter().zip(expected.iter()) {
                for (x, y) in a.iter().zip(e.iter()) {
                    worst = worst.max((x - y).abs());
                }
            }
            let bound = DELTA_TAIL_MAX_ABS * taps as f32;
            assert!(
                worst <= bound,
                "尾数 {tail} 的偏差 {worst} 超过上界 {bound}"
            );
        }
    }

    // -------------------------------------------------------------------
    // 性能证据（#[ignore]：必须 --release 才有意义）
    // -------------------------------------------------------------------

    /// 每块耗时中位数（跑 `iterations` 次，`Instant` 单块计时；热身请调用方先做）。
    fn median_block_us(
        stage: &mut MatrixStage,
        input: &[f32],
        output: &mut [f32],
        frames: usize,
        iterations: usize,
    ) -> f64 {
        let mut samples = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = std::time::Instant::now();
            stage.process(input, output, frames, frames);
            samples.push(start.elapsed().as_secs_f64() * 1e6);
        }
        let _ = std::hint::black_box(output[0]);
        samples.sort_by(f64::total_cmp);
        samples[iterations / 2]
    }

    /// T404 行并行上限：真实 `low_rate` 矩阵（7×13×512，抽取/插值 16，块 128）里
    /// 「列抽取（串行）」与「行卷积+插值（可并行）」各占多少；两线程理想收益 = dec + rows/2。
    /// 本函数只测 `low_rate_matrix` 这一段，不含 crossover/protection/routing；不创建线程、不改引擎。
    /// 运行（**必须 --release**）：`cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_low_rate_band_decimate_vs_rows`
    #[test]
    #[ignore = "性能证据：需要 --release 与 --nocapture"]
    fn bench_low_rate_band_decimate_vs_rows_upper_bound() {
        let rows = 7usize;
        let cols = 13usize;
        let taps = 512usize;
        let factor = 16usize;
        let frames = FRAMES;
        let blocks = 2000usize;
        let coeffs = signal(rows * cols * taps, 0x5404);
        let input = signal(cols * frames, 0xA11C);
        let aligned = frames - frames % factor;
        let low_frames = aligned / factor;

        // 串行整段（当前生产路径）。
        let mut cells = MatrixStage::build_cells(&coeffs, rows, cols, taps);
        let mut low = MatrixStage::compile_low_rate(factor, cols, rows, frames).expect("low rate");
        let mut output = vec![0.0f32; rows * frames];
        MatrixStage::low_rate_matrix(
            &mut cells,
            &mut low,
            cols,
            rows,
            taps,
            &input,
            &mut output,
            frames,
            frames,
        );
        let start = std::time::Instant::now();
        for _ in 0..blocks {
            MatrixStage::low_rate_matrix(
                &mut cells,
                &mut low,
                cols,
                rows,
                taps,
                &input,
                &mut output,
                frames,
                frames,
            );
            let _ = std::hint::black_box(output[0]);
        }
        let full_us = start.elapsed().as_secs_f64() * 1e6 / blocks as f64;

        // 只测列抽取（共享串行段）。
        let mut low_dec =
            MatrixStage::compile_low_rate(factor, cols, rows, frames).expect("low rate");
        let start = std::time::Instant::now();
        for _ in 0..blocks {
            MatrixStage::low_rate_decimate(&mut low_dec, cols, &input, frames, aligned, low_frames);
            let _ = std::hint::black_box(low_dec.low_in[0]);
        }
        let dec_us = start.elapsed().as_secs_f64() * 1e6 / blocks as f64;

        // 只测行卷积+插值（预抽取一次；同一 low_in 反复跑行状态）。
        let mut cells_rows = MatrixStage::build_cells(&coeffs, rows, cols, taps);
        let mut low_rows =
            MatrixStage::compile_low_rate(factor, cols, rows, frames).expect("low rate");
        MatrixStage::low_rate_decimate(&mut low_rows, cols, &input, frames, aligned, low_frames);
        let mut output_rows = vec![0.0f32; rows * frames];
        let stride_low = low_rows.stride_low;
        let start = std::time::Instant::now();
        for _ in 0..blocks {
            let low_in = &low_rows.low_in;
            let low_out = &mut low_rows.low_out;
            let interps = &mut low_rows.interpolators;
            MatrixStage::low_rate_rows(
                &mut cells_rows,
                low_in,
                low_out,
                interps,
                cols,
                taps,
                factor,
                stride_low,
                &mut output_rows,
                frames,
                aligned,
                frames,
            );
            let _ = std::hint::black_box(output_rows[0]);
        }
        let rows_us = start.elapsed().as_secs_f64() * 1e6 / blocks as f64;
        let ideal_two = dec_us + rows_us / 2.0;
        println!(
            "low_rate 7x13x512@16: full={full_us:.2}us decimate={dec_us:.2}us rows={rows_us:.2}us ideal2={ideal_two:.2}us stage_speedup={:.3}x",
            full_us / ideal_two
        );
    }

    /// T404 两线程原型（仅离线 bench）：真实 `low_rate` 行按 4/3 行分给两个线程，块线程做列抽取，
    /// 三线程用 `Barrier`（测试专用；不进 RT）。比较整段耗时、检查输出逐位一致。
    /// 运行（**必须 --release**）：`cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_low_rate_band_two_thread_rows`
    #[test]
    #[ignore = "性能证据：需要 --release 与 --nocapture"]
    fn bench_low_rate_band_two_thread_rows() {
        use std::cell::UnsafeCell;
        use std::sync::Barrier;
        // 测试专用：用 UnsafeCell 模拟 RT 的「写者发布 → 读者读取」；屏障保证块线程写 low_in 时
        // 两个 worker 未读、worker 读时块线程未写。真实实现应换成原子发布 + 所有权切分。
        struct SharedLowIn(UnsafeCell<Vec<f32>>);
        // SAFETY: 仅本测试的两个 worker 与块线程访问；访问由两个 Barrier 互斥（start/done）。
        unsafe impl Sync for SharedLowIn {}
        let rows = 7usize;
        let cols = 13usize;
        let taps = 512usize;
        let factor = 16usize;
        let frames = FRAMES;
        let blocks = 2000usize;
        let mid = 4usize;
        let aligned = frames - frames % factor;
        let low_frames = aligned / factor;
        let coeffs = signal(rows * cols * taps, 0x5404);
        let input = signal(cols * frames, 0xA11C);

        // 串行基线。
        let mut cells_s = MatrixStage::build_cells(&coeffs, rows, cols, taps);
        let mut low_s =
            MatrixStage::compile_low_rate(factor, cols, rows, frames).expect("low rate");
        let mut output_s = vec![0.0f32; rows * frames];
        MatrixStage::low_rate_matrix(
            &mut cells_s,
            &mut low_s,
            cols,
            rows,
            taps,
            &input,
            &mut output_s,
            frames,
            frames,
        );
        let start = std::time::Instant::now();
        for _ in 0..blocks {
            MatrixStage::low_rate_matrix(
                &mut cells_s,
                &mut low_s,
                cols,
                rows,
                taps,
                &input,
                &mut output_s,
                frames,
                frames,
            );
            let _ = std::hint::black_box(output_s[0]);
        }
        let serial_us = start.elapsed().as_secs_f64() * 1e6 / blocks as f64;

        // 两线程行拆分：块线程抽取 → 两个 worker 各做自己的行 → 下一块。
        let mut cells = MatrixStage::build_cells(&coeffs, rows, cols, taps);
        let mut low = MatrixStage::compile_low_rate(factor, cols, rows, frames).expect("low rate");
        let mut output = vec![0.0f32; rows * frames];
        let LowRateState {
            factor: _,
            stride_low,
            decimators,
            interpolators,
            low_in: _,
            low_out,
        } = &mut low;
        let stride_low = *stride_low;
        let (cells_a, cells_b) = cells.split_at_mut(mid * cols);
        let (low_out_a, low_out_b) = low_out.split_at_mut(mid * stride_low);
        let (interp_a, interp_b) = interpolators.split_at_mut(mid);
        let (out_a, out_b) = output.split_at_mut(mid * frames);
        let shared_low_in = SharedLowIn(UnsafeCell::new(vec![0.0f32; cols * stride_low]));
        let mut dec_buf = vec![0.0f32; cols * stride_low];
        let shared_low_in = &shared_low_in;
        let start_gate = Barrier::new(3);
        let done_gate = Barrier::new(3);
        let start_gate = &start_gate;
        let done_gate = &done_gate;
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for (cells_part, low_out_part, interp_part, out_part) in [
                (cells_a, low_out_a, interp_a, out_a),
                (cells_b, low_out_b, interp_b, out_b),
            ] {
                scope.spawn(move || {
                    for _ in 0..blocks {
                        start_gate.wait();
                        // SAFETY: 块线程在 start_gate.wait() 前写完 low_in，done_gate 前不会改。
                        let low_in = unsafe { &*shared_low_in.0.get() };
                        MatrixStage::low_rate_rows(
                            cells_part,
                            low_in,
                            low_out_part,
                            interp_part,
                            cols,
                            taps,
                            factor,
                            stride_low,
                            out_part,
                            frames,
                            aligned,
                            frames,
                        );
                        done_gate.wait();
                    }
                });
            }
            for _ in 0..blocks {
                let mut col = 0;
                while col < cols {
                    let source = &input[col * frames..col * frames + aligned];
                    let target = &mut dec_buf[col * stride_low..col * stride_low + low_frames];
                    let written = decimators[col].process(source, target);
                    if written < low_frames {
                        target[written..].fill(0.0);
                    }
                    col += 1;
                }
                // SAFETY: 上一轮 done_gate.wait() 已确保两个 worker 都读完上一次的 low_in。
                unsafe {
                    (*shared_low_in.0.get()).copy_from_slice(&dec_buf);
                }
                start_gate.wait();
                done_gate.wait();
            }
        });
        let parallel_us = start.elapsed().as_secs_f64() * 1e6 / blocks as f64;
        let mut diff = 0usize;
        for (a, b) in output.iter().zip(output_s.iter()) {
            if a.to_bits() != b.to_bits() {
                diff += 1;
            }
        }
        println!(
            "low_rate 7x13x512@16 two threads: serial={serial_us:.2}us parallel={parallel_us:.2}us speedup={:.3}x bit_diff={diff}",
            serial_us / parallel_us
        );
        assert_eq!(
            diff, 0,
            "two-thread row split must be bit-identical to serial"
        );
    }

    /// D-1 性能证据：5 条 δ@4080 + 0 个密集格的主矩阵，每块耗时"改动前 vs 改动后"。
    ///
    /// 运行（**必须 --release**，debug 数字无意义；本机数字，只代表这台机器）：
    ///
    /// ~~~text
    /// cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_delta_cells
    /// ~~~
    ///
    /// "改动前"用**同一形状**、但 δ 判定失败的系数集：同一格再加一个 1e-3 的尾抽头，判定退化成
    /// `Fir`，于是跑的就是原来那条 4081-tap 逐样本卷积；taps、非零格数、20 个静音格、缓冲长度
    /// 都与改动前完全一样，所以这是干净的 A/B。
    #[test]
    #[ignore = "性能证据：需要 --release 与 --nocapture"]
    fn bench_delta_cells_against_convolution() {
        let lanes = 5;
        let taps = DEPLOYED_DELTA_TAP + 1;
        let frames = FRAMES;
        let iterations = 1000;
        // 48 kHz / 128 帧的块预算（µs）
        let budget_us = frames as f64 / 48_000.0 * 1e6;

        let mut delta_coeffs = vec![0.0f32; lanes * lanes * taps];
        let mut conv_coeffs = vec![0.0f32; lanes * lanes * taps];
        for lane in 0..lanes {
            let diag = (lane * lanes + lane) * taps;
            // 部署形态：对角一条 4080 样本的 δ 延迟线
            delta_coeffs[diag + DEPLOYED_DELTA_TAP] = 1.0;
            conv_coeffs[diag + DEPLOYED_DELTA_TAP] = 1.0;
            // 只加一个 1e-3 尾抽头：格、taps 全不变，唯一变化是判定退化成卷积
            conv_coeffs[diag] = 1e-3;
        }
        let lane_signal = signal(frames, 0xBEEF);
        let mut input = vec![0.0f32; lanes * frames];
        for chunk in input.chunks_mut(frames) {
            chunk.copy_from_slice(&lane_signal);
        }
        let mut output = vec![0.0f32; lanes * frames];

        let mut delta_stage = compile_stage(
            &MatrixSection::single_band(
                lanes as u16,
                lanes as u16,
                1,
                1,
                taps as u32,
                delta_coeffs,
            ),
            lanes,
            lanes,
            frames,
        );
        let mut conv_stage = compile_stage(
            &MatrixSection::single_band(lanes as u16, lanes as u16, 1, 1, taps as u32, conv_coeffs),
            lanes,
            lanes,
            frames,
        );
        assert_eq!(
            delta_stage
                .cells
                .iter()
                .filter(|cell| matches!(cell.kernel, CellKernel::DeltaUnity { .. }))
                .count(),
            lanes
        );
        assert_eq!(
            conv_stage
                .cells
                .iter()
                .filter(|cell| matches!(cell.kernel, CellKernel::Fir))
                .count(),
            lanes
        );

        // 热身，把首次访存的缺页成本排除在计量外。
        let _ = median_block_us(&mut delta_stage, &input, &mut output, frames, 50);
        let _ = median_block_us(&mut conv_stage, &input, &mut output, frames, 50);
        let delta_us = median_block_us(&mut delta_stage, &input, &mut output, frames, iterations);
        let conv_us = median_block_us(&mut conv_stage, &input, &mut output, frames, iterations);
        let ratio = delta_us / conv_us;
        let macs = lanes as f64 * taps as f64 * frames as f64;

        println!(
            "[D-1] 5x5 / taps={taps} / 5 条 δ@{DEPLOYED_DELTA_TAP} / 20 静音格 / 块长 {frames} @ 48 kHz"
        );
        println!(
            "  改动前（逐样本卷积）：p50 = {conv_us:9.1} µs/块 = {:.1}% 预算（{:.3} GMAC/s）",
            conv_us / budget_us * 100.0,
            macs / conv_us / 1e3
        );
        println!(
            "  改动后（δ 快路径，a=1）：p50 = {delta_us:9.3} µs/块 = {:.2}% 预算",
            delta_us / budget_us * 100.0
        );
        println!("  δ / 卷积 = {:.4}%（目标 < 1%）", ratio * 100.0);
        assert!(
            ratio < 0.01,
            "δ 快路径 {delta_us} µs 未达到 < 1% 原路径（{conv_us} µs）的目标（比值 {ratio}）"
        );
    }

    // -----------------------------------------------------------------------
    // 延迟口径（唯一实现）——见模块文档「延迟」
    // -----------------------------------------------------------------------

    /// 支路公式里的重采样器两侧必须等于 core 真实实例的群延迟。
    ///
    /// core 改原型长度 / 每相抽头数时这条先红，延迟口径不会和 core 悄悄分叉。
    #[test]
    fn latency_side_delay_matches_core_resampler() {
        for factor in [2u32, 3, 4, 8, 16, 32, 63] {
            let decimator =
                RationalResampler::new(factor, 1, RESAMPLE_TAPS_PER_PHASE, RESAMPLE_CUTOFF_NORM)
                    .expect("decimator");
            let interpolator =
                RationalResampler::new(1, factor, RESAMPLE_TAPS_PER_PHASE, RESAMPLE_CUTOFF_NORM)
                    .expect("interpolator");
            let side = low_rate_side_delay(factor as usize);
            assert!(
                (side - decimator.group_delay_input_samples()).abs() < 1.0e-9,
                "factor {factor}: 抽取器侧 {side} != core {}",
                decimator.group_delay_input_samples()
            );
            assert!(
                (side - interpolator.group_delay_output_samples()).abs() < 1.0e-9,
                "factor {factor}: 插值器侧 {side} != core {}",
                interpolator.group_delay_output_samples()
            );
        }
    }

    /// 部署形态：延迟跟**主抽头**走（4080），不跟容器中心走（2040）。
    #[test]
    fn latency_follows_the_dominant_tap_not_the_container_centre() {
        let taps = DEPLOYED_DELTA_TAP + 1;
        let mut coeffs = vec![0.0f32; taps];
        coeffs[DEPLOYED_DELTA_TAP] = 1.0;
        let section = MatrixSection::single_band(1, 1, 1, 1, taps as u32, coeffs);
        assert_eq!(latency_samples(&section), DEPLOYED_DELTA_TAP as u64);
        // 图侧读的是编译期存下的同一个数。
        let stage = MatrixStage::compile(&section, 1, 1, 128).expect("compile");
        assert_eq!(stage.estimated_latency_samples(), DEPLOYED_DELTA_TAP as u64);

        // 居中设计不受影响：3 tap 线性相位 [0, 1, 0] 在 F=16 域 = 255 + 1×16。
        let mut centered = vec![0.0f32; 3];
        centered[1] = 1.0;
        let banded = MatrixSection::single_band(1, 1, 16, 16, 3, centered);
        assert_eq!(latency_samples(&banded), 255 + 16);
    }

    /// 低速率形态：主抽头换算回全速率（× F）。
    ///
    /// 4081 tap 容器里的 δ@4080 在 F=16 域是 `(16×16 − 1) + 4080 × 16 = 65535` —— 1.365 s，
    /// 部署方案的主延迟线因此必须在全速率域（85 ms），不能搬进 3 kHz 域。
    #[test]
    fn low_rate_latency_scales_the_dominant_tap_by_the_factor() {
        let taps = DEPLOYED_DELTA_TAP + 1;
        let mut coeffs = vec![0.0f32; taps];
        coeffs[DEPLOYED_DELTA_TAP] = 1.0;
        let section = MatrixSection::single_band(1, 1, 16, 16, taps as u32, coeffs);
        assert_eq!(
            latency_samples(&section),
            (16 * 16 - 1) + DEPLOYED_DELTA_TAP as u64 * 16
        );
    }

    /// T404 真实方案占比：同一份真实 plan 上，matrix 段单独耗时 vs 整个 PlanGraph.process。
    /// 决定是否值得接 worker 池的判据：matrix 段占比 * (1 - 1/1.44) 是否 ≥ 整块 15%。
    /// 只读离线方案文件，不碰设备。
    /// 运行（**必须 --release**）：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_real_plan_matrix_share`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_real_plan_matrix_share() {
        use crate::admission::AdmissionLimits;
        use crate::engine::{EngineConfig, Processor};
        use crate::graph::PlanGraph;
        use khaen_core::plan::Plan;

        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let matrix = plan.matrix.as_ref().expect("plan has matrix");
        let rows = matrix.rows as usize;
        let cols = matrix.cols as usize;
        let frames = plan.block_size as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let out_channels = plan
            .routing
            .as_ref()
            .map_or(rows, |r| r.dac_channels as usize);
        let cfg = EngineConfig {
            block_frames: frames,
            sample_rate: plan.sample_rate,
            input_channels: in_channels,
            output_channels: out_channels,
        };
        let mut graph = PlanGraph::compile(&plan, &cfg, &AdmissionLimits::default())
            .expect("compile real plan graph");
        let mut stage = MatrixStage::compile(matrix, cols, rows, frames).expect("compile matrix");
        let mut planar_in = vec![0.0f32; cols * frames];
        let mut planar_out = vec![0.0f32; rows * frames];
        let mut inter_in = vec![0.0f32; in_channels * frames];
        let mut inter_out = vec![0.0f32; out_channels * frames];
        for (i, v) in planar_in.iter_mut().enumerate() {
            *v = ((i as f32) * 0.03).sin() * 0.1;
        }
        for (i, v) in inter_in.iter_mut().enumerate() {
            *v = ((i as f32) * 0.03).sin() * 0.1;
        }
        let blocks = 1200usize;
        let warmup = 100usize;
        for _ in 0..warmup {
            stage.process(&planar_in, &mut planar_out, frames, frames);
            graph.process(&inter_in, &mut inter_out);
        }
        let mut matrix_times = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            let start = std::time::Instant::now();
            stage.process(&planar_in, &mut planar_out, frames, frames);
            matrix_times.push(start.elapsed().as_secs_f64() * 1e6);
            let _ = std::hint::black_box(planar_out[0]);
        }
        let mut graph_times = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            let start = std::time::Instant::now();
            graph.process(&inter_in, &mut inter_out);
            graph_times.push(start.elapsed().as_secs_f64() * 1e6);
            let _ = std::hint::black_box(inter_out[0]);
        }
        matrix_times.sort_by(f64::total_cmp);
        graph_times.sort_by(f64::total_cmp);
        let mp50 = matrix_times[blocks / 2];
        let gp50 = graph_times[blocks / 2];
        let share = mp50 / gp50;
        let saved = share * (1.0 - 1.0 / 1.441);
        println!(
            "real plan {path}: frames={frames} rows={rows} cols={cols} bands={} matrix_p50={mp50:.2}us graph_p50={gp50:.2}us matrix_share={:.1}% projected_1.44x_block_save={:.1}%",
            matrix.bands.len(),
            share * 100.0,
            saved * 100.0
        );
    }
}
