//! 准入：把方案交给实时图之前先算预算，超了就拒绝（fail-closed）。
//!
//! 拒绝不是"警告后继续"：任何一项超预算或内部不自洽，都要在 `rejections` 里点名，
//! 上层据此回 `admission_rejected`，不得带着超预算的图跑实时线程。
//!
//! 延迟预算的建模部分由 taps/延迟/系数直接算；`admit` 另用真实 `PlanGraph` 单位脉冲电输出
//! 实测峰覆盖建模低估，未覆盖/尾部活动/非有限输出显式拒绝。这里仍是电数字口径，不含传播或声学质量。

use khaen_core::latency::{DelaySource, LatencyLedger, StageDelay, StageKind};
use khaen_core::plan::{MAX_POST_FIR_PHASE_FAMILY, MAX_POST_FIR_TAPS};
use khaen_core::rt::SAMPLE_RATES_HZ;
use khaen_core::Plan;

/// 方案文件字节上限（默认 4 MiB）。
pub const DEFAULT_MAX_PLAN_BYTES: u64 = 4 * 1024 * 1024;
/// 系数总数上限。
pub const DEFAULT_MAX_COEFFICIENTS: u64 = 1_000_000;
/// 矩阵格数上限（行 × 列）。
pub const DEFAULT_MAX_MATRIX_CELLS: u64 = 65_536;
/// 每格矩阵抽头上限。
pub const DEFAULT_MAX_MATRIX_TAPS_PER_CELL: u32 = 4096;
/// 端到端延迟估算上限（全采样率样本数）。
/// 用户可配置总延迟预算在 daemon 编译期另做收紧；这里是 host 的硬安全上限。
pub const DEFAULT_MAX_LATENCY_SAMPLES: u64 = 16384;
/// lane 数上限。
pub const DEFAULT_MAX_LANES: u16 = 32;
/// 输入通道数上限（2 输入 / 22 输出时只有 2）。
pub const DEFAULT_MAX_INPUT_CHANNELS: u16 = 256;
/// DAC 通道数上限。
pub const DEFAULT_MAX_DAC_CHANNELS: u16 = 64;

/// **③ matrix** 段低频带个数上限。
///
/// 带是「一路低通单独走矩阵」的载体；实际用途（主箱低频 + 若干辅助低音）远小于此值，
/// 这里只是挡住把 65535 个带塞进一个 plan 再让 RT 线程算爆。
pub const MAX_MATRIX_BANDS: u16 = 64;

/// 准入预算上限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionLimits {
    /// 方案文件字节上限。
    pub max_plan_bytes: u64,
    /// 系数总数上限。
    pub max_coefficients: u64,
    /// 矩阵格数上限。
    pub max_matrix_cells: u64,
    /// 每格矩阵抽头上限。
    pub max_matrix_taps_per_cell: u32,
    /// 延迟估算上限（全采样率样本）。
    pub max_latency_samples: u64,
    /// **④ crossover** 段每 lane 的 biquad 上限（IIR 分频用）。
    ///
    /// 分频与保护各自独立计数：否则分频多吃额度，模态 EQ 就没有余量了。
    pub max_crossover_biquads_per_lane: u32,
    /// **⑥ protection** 段每 lane 的 biquad 上限（DC blocker / 模态 EQ / 保护类滤波）。
    ///
    /// 当前 `plan.rs` 的 u16 计数域允许 65535，若不在 admission 挡住，
    /// 会通过校验再把 block 线程算爆（64 段 × 22 lane ≈ 900k MAC/块，安全）。
    pub max_protection_biquads_per_lane: u32,
    /// lane 数上限。
    pub max_lanes: u16,
    /// 输入通道数上限。
    pub max_input_channels: u16,
    /// DAC 通道上限。
    pub max_dac_channels: u16,
}

impl Default for AdmissionLimits {
    fn default() -> Self {
        Self {
            max_plan_bytes: DEFAULT_MAX_PLAN_BYTES,
            max_coefficients: DEFAULT_MAX_COEFFICIENTS,
            max_matrix_cells: DEFAULT_MAX_MATRIX_CELLS,
            max_matrix_taps_per_cell: DEFAULT_MAX_MATRIX_TAPS_PER_CELL,
            max_latency_samples: DEFAULT_MAX_LATENCY_SAMPLES,
            max_crossover_biquads_per_lane: 64,
            max_protection_biquads_per_lane: 64,
            max_lanes: DEFAULT_MAX_LANES,
            max_input_channels: DEFAULT_MAX_INPUT_CHANNELS,
            max_dac_channels: DEFAULT_MAX_DAC_CHANNELS,
        }
    }
}

/// 一条拒绝理由；code 稳定，detail 给人看。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// 稳定错误码。
    pub code: &'static str,
    /// 具体说明（含实测值与上限）。
    pub detail: String,
}

impl Rejection {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// 预算估算结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Budget {
    /// 方案文件字节数。
    pub plan_bytes: u64,
    /// 系数总数。
    pub coefficients: u64,
    /// 矩阵格数（行 × 列）。
    pub matrix_cells: u64,
    /// 每格抽头数。
    pub matrix_taps_per_cell: u32,
    /// 卷积抽头总数（分频 + 矩阵 + post_fir；ABI v4）。
    pub convolution_taps: u64,
    /// 准入采用的数字延迟（全采样率样本）：分阶段建模值和整图单位脉冲实测峰取较大者。
    ///
    /// 建模值 = crossover + matrix + post_fir + protection；IIR 分频的相位群延迟、
    /// 多抽头合成及折叠 FIR 的峰由控制路径构造并处理真实 `PlanGraph` 得到。
    /// 实测口径为默认 `ElectricalLatencyOptions`（32768 帧、阈上峰值，逐输入新图）；
    /// 方案不自洽而无法构造时保留建模值，正式编译随后拒绝。
    ///
    /// post_fir 取 `max(声明 latency_samples, 各 lane FIR 冲激峰位置)`，**不是** (taps-1)/2；
    /// 与 `graph::post_fir_latency_samples` 是同一个函数（单一来源）。
    pub latency_samples: u64,
    /// 延迟分项（单一来源：`admit` 与 `plan_latency_breakdown` 共用同一份计算）。
    ///
    /// 恒有 `latency_breakdown.total_samples() == latency_samples`；整图单位脉冲峰
    /// 超过四项建模和时，差额只在 `whole_graph_impulse_peak_samples` / `impulse_excess_samples()`
    /// 如实体现，不摊进任何单项。
    ///
    /// 用 `Box` 存是为了不把 `Admission`/`Budget` 撑大：该结构嵌在 `RuntimeError::Admission`
    /// 与 `CompileError` 里，内联 48 字节会触发 `clippy::result_large_err`（>128 字节）。
    pub latency_breakdown: Box<LatencyBreakdown>,
    /// lane 数。
    pub lanes: u16,
    /// 输入通道数（content.in_channels）。
    pub input_channels: u16,
    /// DAC 通道数。
    pub dac_channels: u16,
    /// 需要常驻的滤波器状态样本数。
    pub state_samples: u64,
    /// 常驻内存估算（字节）。
    pub memory_bytes: u64,
}

/// 准入结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    /// 是否通过。
    pub accepted: bool,
    /// 拒绝理由（accepted=true 时为空）。
    pub rejections: Vec<Rejection>,
    /// 估算预算。
    pub budget: Budget,
}

impl Admission {
    /// 通过与否，带理由，便于直接回给控制面。
    pub fn summary(&self) -> String {
        if self.accepted {
            "admitted".to_string()
        } else {
            self.rejections
                .iter()
                .map(|rejection| format!("{}: {}", rejection.code, rejection.detail))
                .collect::<Vec<_>>()
                .join("; ")
        }
    }
}

/// 准入延迟分项（全采样率样本），与 `Budget::latency_samples` 同一口径。
///
/// 由 [`plan_latency_breakdown`]（只算建模四项）或 [`admit`]（另填整图实测峰）取得；
/// 调用方不需要自己复算任何一段公式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencyBreakdown {
    /// 分频 FIR 建模群延迟：各 lane `(taps - 1) / 2` 的最大值。
    /// IIR 分频没有线性相位群延迟，不计入分项；其非线性相位由整图单位脉冲峰覆盖。
    pub crossover_samples: u64,
    /// 矩阵段延迟：`graph::matrix::latency_samples`（重采样两侧群延迟 + 主抽头 × 抽取因子）。
    pub matrix_samples: u64,
    /// post-FIR 延迟：`graph::post_fir_latency_samples`（声明延迟与各 lane 峰取最大）。
    pub post_fir_samples: u64,
    /// protection 段最大声明延迟（各 lane `delay` 取最大）。
    pub protection_samples: u64,
    /// 整图单位脉冲实测峰（与 `admit` 同一 `ElectricalLatencyOptions` 口径）。
    ///
    /// `None` 表示没测到完整覆盖的实测峰（方案不自洽、图不可构造、输出非有限、
    /// 尾部未安静或超出窗口）；此时 `total_samples()` 只等于建模和。
    /// `Some(peak)` 时 `total_samples() = max(建模和, peak)`。
    pub whole_graph_impulse_peak_samples: Option<u64>,
}

impl LatencyBreakdown {
    /// 四项建模值之和（饱和加，防止手工构造的极端值溢出）。
    pub fn modeled_samples(&self) -> u64 {
        self.crossover_samples
            .saturating_add(self.matrix_samples)
            .saturating_add(self.post_fir_samples)
            .saturating_add(self.protection_samples)
    }

    /// 准入采用的数字延迟合计：`max(建模和, 整图实测峰)`，与 `Budget::latency_samples` 恒等。
    pub fn total_samples(&self) -> u64 {
        self.modeled_samples()
            .max(self.whole_graph_impulse_peak_samples.unwrap_or(0))
    }

    /// 整图单位脉冲峰相对四项建模和的超出量（不为正时为 0）。
    ///
    /// 这是唯一允许解释 `total_samples() > modeled_samples()` 的字段：
    /// 差额不会被摊进上面四个分项。
    pub fn impulse_excess_samples(&self) -> u64 {
        self.whole_graph_impulse_peak_samples
            .unwrap_or(0)
            .saturating_sub(self.modeled_samples())
    }

    /// 转成 `khaen-core` 的全链延迟账本阶段（core 已是本 crate 依赖，不新增依赖）。
    ///
    /// 四项分项各一条 `PlanDerived`（零值也写入，阶段形状稳定）；
    /// 整图脉冲峰超出建模和时，再把差额写成一条带 label 的 `Measured` 阶段。
    /// 因此 `to_ledger(fs).total_known_samples() == Ok(self.total_samples())`。
    pub fn to_ledger(&self, sample_rate_hz: u32) -> LatencyLedger {
        let mut ledger = LatencyLedger::new(sample_rate_hz)
            .with_stage(
                StageKind::Crossover,
                self.crossover_samples,
                DelaySource::PlanDerived,
            )
            .with_stage(
                StageKind::Matrix,
                self.matrix_samples,
                DelaySource::PlanDerived,
            )
            .with_stage(
                StageKind::PostFir,
                self.post_fir_samples,
                DelaySource::PlanDerived,
            )
            .with_stage(
                StageKind::Protection,
                self.protection_samples,
                DelaySource::PlanDerived,
            );
        let excess = self.impulse_excess_samples();
        if excess > 0 {
            ledger.push_stage_delay(
                StageDelay::new(StageKind::Other, excess, DelaySource::Measured)
                    .with_label("whole_graph_impulse_peak_excess"),
            );
        }
        ledger
    }
}

/// 分频 FIR 建模群延迟：各 lane `(taps - 1) / 2` 的最大值（IIR lane 与空 FIR 不计）。
fn crossover_fir_group_delay(plan: &Plan) -> u64 {
    plan.crossover.as_ref().map_or(0, |crossover| {
        crossover
            .filters
            .iter()
            .filter(|filter| !filter.is_iir() && !filter.coeffs.is_empty())
            .map(|filter| (filter.coeffs.len() as u64 - 1) / 2)
            .max()
            .unwrap_or(0)
    })
}

/// protection 建模延迟：各 lane 声明 `delay` 的最大值。
fn protection_declared_delay(plan: &Plan) -> u64 {
    plan.protection.as_ref().map_or(0, |protection| {
        protection
            .entries
            .iter()
            .map(|entry| u64::from(entry.delay))
            .max()
            .unwrap_or(0)
    })
}

/// 只算分项建模值（不构造 `PlanGraph`、不做整图实测峰）。
///
/// 与 `admit` 共用同一份分项逻辑：这里返回的 `whole_graph_impulse_peak_samples`
/// 恒为 `None`，`total_samples()` 等于四项建模和；要拿到含实测峰的合计用 `admit`。
pub fn plan_latency_breakdown(plan: &Plan) -> LatencyBreakdown {
    LatencyBreakdown {
        crossover_samples: crossover_fir_group_delay(plan),
        matrix_samples: plan
            .matrix
            .as_ref()
            .map_or(0, crate::graph::matrix_latency_samples),
        post_fir_samples: plan
            .post_fir
            .as_ref()
            .map_or(0, crate::graph::post_fir_latency_samples),
        protection_samples: protection_declared_delay(plan),
        whole_graph_impulse_peak_samples: None,
    }
}

/// 计算预算并判定准入。
pub fn admit(plan: &Plan, limits: &AdmissionLimits) -> Admission {
    let mut rejections = Vec::new();
    let mut budget = Budget::default();

    if plan.block_size == 0 {
        rejections.push(Rejection::new("block_size", "plan declares block_size = 0"));
    }
    if plan.sample_rate == 0 {
        rejections.push(Rejection::new(
            "sample_rate",
            "plan declares sample_rate = 0",
        ));
    } else if !SAMPLE_RATES_HZ.contains(&plan.sample_rate) {
        // 运行时能力集合由 core::rt::SAMPLE_RATES_HZ 唯一决定；不在集合里的速率
        // 不能进实时图（与 EngineConfig::validate 同一口径，fail-closed）。
        rejections.push(Rejection::new(
            "sample_rate",
            format!(
                "sample_rate {} is not supported at runtime; supported: {:?}",
                plan.sample_rate, SAMPLE_RATES_HZ
            ),
        ));
    }
    // 注意：host 引擎本身允许更宽的块长（见 EngineConfig::validate 的 MAX_BLOCK_FRAMES），
    // ABI 的 BLOCK_SIZES 是"方案文件规范集合"，由 plan-builder 与格式契约负责；
    // 准入这里只拒绝 0，不再二次收窄，否则 graph_executor 的块长无关性测试会被误杀。

    // 编码同样 fail-closed：手工构造的超限方案必须在这里变成一条 rejection，
    // 而不是让 panic 版 encode 把控制面线程带崩（decode/plan-builder 产物不可达此分支）。
    let plan_bytes = match plan.encode_checked() {
        Ok(bytes) => bytes.len() as u64,
        Err(err) => {
            rejections.push(Rejection::new(
                "plan_encoding",
                format!("plan cannot be encoded within ABI limits: {err}"),
            ));
            0
        }
    };
    budget.plan_bytes = plan_bytes;
    if plan_bytes > limits.max_plan_bytes {
        rejections.push(Rejection::new(
            "plan_bytes",
            format!(
                "plan is {plan_bytes} bytes, limit {}",
                limits.max_plan_bytes
            ),
        ));
    }

    // lane / DAC 规模取各区段声明的最大值，同时检查引用越界。
    let mut lanes = 0u16;
    let mut dac_channels = 0u16;
    if let Some(content) = &plan.content {
        lanes = lanes.max(content.out_lanes);
        budget.input_channels = content.in_channels;
        if content.in_channels == 0 {
            rejections.push(Rejection::new("content", "in_channels = 0"));
        }
        // 同一 lane 上多条带滤波的 fold 会求和；滤波器延差不一致就会破坏互补性
        // （典型场景：低切与高切指向同一个 DAC 做双线分音）。这里按 lane 收集延迟。
        let mut fold_delays: std::collections::BTreeMap<u16, u64> =
            std::collections::BTreeMap::new();
        for fold in &content.folds {
            if let Some(filter) = &fold.filter {
                // IIR 是递归结构，没有线性相位群延迟；FIR 按对称抽头估 (taps-1)/2。
                let delay = match filter.mode {
                    khaen_core::plan::FoldFilterMode::Iir => 0,
                    khaen_core::plan::FoldFilterMode::Fir => {
                        (filter.taps.len().saturating_sub(1) / 2) as u64
                    }
                };
                match fold_delays.get(&fold.dst) {
                    None => {
                        fold_delays.insert(fold.dst, delay);
                    }
                    Some(&first) if first != delay => {
                        rejections.push(Rejection::new(
                            "content_fold_filter_delay",
                            format!(
                                "lane {} has filtered folds with different delays ({first} vs {delay}); they are summed, so the shapes would not line up",
                                fold.dst
                            ),
                        ));
                    }
                    Some(_) => {}
                }
            }
            if fold.src >= content.in_channels || fold.dst >= content.out_lanes {
                rejections.push(Rejection::new(
                    "content_fold_range",
                    format!(
                        "fold {} -> {} out of range (in {}, lanes {})",
                        fold.src, fold.dst, content.in_channels, content.out_lanes
                    ),
                ));
            }
        }
    }

    let mut coefficients = 0u64;
    let mut convolution_taps = 0u64;
    let mut crossover_state = 0u64;
    if let Some(crossover) = &plan.crossover {
        lanes = lanes.max(crossover.lanes);
        for filter in &crossover.filters {
            if filter.lane >= crossover.lanes {
                rejections.push(Rejection::new(
                    "crossover_lane_range",
                    format!("filter lane {} >= lanes {}", filter.lane, crossover.lanes),
                ));
            }
            // IIR 记录：按 biquad 段数与独立额度计数（分频有自己的上限，不占模态 EQ 的额度）。
            if filter.is_iir() {
                if !filter.coeffs.is_empty() {
                    rejections.push(Rejection::new(
                        "crossover_iir_record",
                        format!("lane {}: IIR record must not carry FIR taps", filter.lane),
                    ));
                    continue;
                }
                let sections = filter.biquads.len() as u64;
                if sections > u64::from(limits.max_crossover_biquads_per_lane) {
                    rejections.push(Rejection::new(
                        "crossover_biquads",
                        format!(
                            "lane {}: {sections} biquads, limit {}",
                            filter.lane, limits.max_crossover_biquads_per_lane
                        ),
                    ));
                }
                // 每段 5 个系数（b0/b1/b2/a1/a2），每段 2 个状态。
                coefficients += sections * 5;
                convolution_taps += sections * 5;
                crossover_state += sections * 2;
                // IIR 没有线性相位群延迟；延迟由分频 FIR 群延迟与矩阵统一计。
                continue;
            }
            if filter.invert {
                rejections.push(Rejection::new(
                    "crossover_invert",
                    format!("lane {}: FIR record sets polarity invert", filter.lane),
                ));
            }
            if filter.coeffs.is_empty() {
                rejections.push(Rejection::new(
                    "crossover_taps",
                    format!("lane {} has an empty filter", filter.lane),
                ));
                continue;
            }
            let taps = filter.coeffs.len() as u64;
            coefficients += taps;
            convolution_taps += taps;
            crossover_state += taps - 1;
        }
    }

    let mut matrix_state = 0u64;
    if let Some(matrix) = &plan.matrix {
        lanes = lanes.max(matrix.rows);
        budget.matrix_cells = u64::from(matrix.rows) * u64::from(matrix.cols);
        budget.matrix_taps_per_cell = matrix.taps;
        let expected = budget.matrix_cells * u64::from(matrix.taps);
        if matrix.coeffs.len() as u64 != expected {
            rejections.push(Rejection::new(
                "matrix_coefficients",
                format!(
                    "{} coefficients, expected rows*cols*taps = {expected}",
                    matrix.coeffs.len()
                ),
            ));
        }
        coefficients += matrix.coeffs.len() as u64;
        convolution_taps += matrix.coeffs.len() as u64;
        // 低频带：行/列继承本段（`MatrixBand` 没有自己的 rows/cols，因此不可能与主矩阵不一致），
        // 但要挡住带数、每带抽头、系数个数与速率。
        if !matrix.bands.is_empty() {
            if matrix.bands.len() as u64 > u64::from(MAX_MATRIX_BANDS) {
                rejections.push(Rejection::new(
                    "matrix_bands",
                    format!("{} bands, limit {MAX_MATRIX_BANDS}", matrix.bands.len()),
                ));
            }
            let cells = u64::from(matrix.rows) * u64::from(matrix.cols);
            for (index, band) in matrix.bands.iter().enumerate() {
                if band.taps == 0 {
                    rejections.push(Rejection::new(
                        "matrix_band_taps",
                        format!("band {index} has zero taps"),
                    ));
                    continue;
                }
                if band.taps > limits.max_matrix_taps_per_cell {
                    rejections.push(Rejection::new(
                        "matrix_band_taps",
                        format!(
                            "band {index}: {} taps per cell, limit {}",
                            band.taps, limits.max_matrix_taps_per_cell
                        ),
                    ));
                }
                let band_expected = cells * u64::from(band.taps);
                if band.coeffs.len() as u64 != band_expected {
                    rejections.push(Rejection::new(
                        "matrix_band_coefficients",
                        format!(
                            "band {index}: {} coefficients, expected rows*cols*taps = {band_expected}",
                            band.coeffs.len()
                        ),
                    ));
                }
                if band.decimation == 0 || band.interpolation == 0 {
                    rejections.push(Rejection::new(
                        "matrix_band_rates",
                        format!(
                            "band {index}: decimation {} / interpolation {} must be non-zero",
                            band.decimation, band.interpolation
                        ),
                    ));
                } else if band.decimation != band.interpolation {
                    rejections.push(Rejection::new(
                        "matrix_band_rates",
                        format!(
                            "band {index}: decimation {} / interpolation {} must match (variable ratio is not supported)",
                            band.decimation, band.interpolation
                        ),
                    ));
                }
                coefficients += band.coeffs.len() as u64;
                convolution_taps += band.coeffs.len() as u64;
            }
        }
        if matrix.decimation == 0 || matrix.interpolation == 0 {
            rejections.push(Rejection::new(
                "matrix_rates",
                format!(
                    "decimation {} / interpolation {} must be non-zero",
                    matrix.decimation, matrix.interpolation
                ),
            ));
        }
        // 矩阵段延迟：**调用引擎的同一个函数**，本文件不再自己算一份。
        //
        // `graph::matrix::latency_samples` 的口径是「冲激峰落在第几帧」：重采样器两侧群延迟 +
        // 矩阵 FIR 的**主抽头位置** × 抽取因子（主轴与各低频带取最慢的一条）。
        //
        // 历史（别再走回头路）：本文件与引擎曾各写一份公式，且都用 `(taps−1)/2` 那个"系数居中"
        // 假设。部署方案的 5 条 4081 tap 延迟线唯一非零系数在 tap 4080（85 ms 前视），于是同一份
        // 方案报了三个数：准入 2040 / 图 12527 / 冲激实测 4080。合同值是**实测那个**：4080。
        // 现在两处调的是同一个函数，图与准入必然相等（图侧只是读编译期存下的同一个值）。
        // 分项数值由下面的 `plan_latency_breakdown` 统一取；这里只做校验。
        // 低速率域不允许跨 lane 耦合。
        //
        // **这是正确性限制，不是性能限制** —— 将来若有人觉得这条规则太严，先读这段：
        // 低速率域的输出被抽取—插值往返带限到约 0.45×输入速率（F=16 时约 1.35 kHz），
        // 矩阵从别的 lane 混进来的高频**不会被削低，而是被无声抹掉**：电平表看不出来、
        // 耳朵只会在「为什么高频没了」时才发现，而且事后无法从 plan 上判断是哪一步丢的。
        //
        // **范围收窄**：本条只约束**主轴**（`matrix.coeffs` / `matrix.taps`）。
        // 多带（`MatrixSection.bands`）已经落地，**低频带不受本条约束**——
        // 带就是「这条通路只承载低频」的显式声明，正是本规则要保护的那种意图的表达方式。
        // 换句话说：想让跨 lane 的混音只作用在低频上，就把它放进带里，而不是放宽主轴。
        //
        // 抽取—插值往返会把每条输出 lane 带限到 `0.9 × min(fs)/2`（F=16 时约 1.35 kHz），
        // 矩阵混进来的高频**无法恢复，只会被静默删除**。当前 ABI 没有任何字段能表达
        // 「这条 lane 只承载低频」，所以宁可拒绝，也不让一个计划悄悄把主箱变成低音喇叭。
        // 多带矩阵（每带独立速率 + 段内求和）落地后解除本条。
        let decimation = matrix.decimation.max(1);
        let interpolation = matrix.interpolation.max(1);
        if (decimation > 1 || interpolation > 1)
            && matrix.coeffs.len() as u64 == expected
            && matrix.rows as usize * matrix.cols as usize > 0
        {
            let taps = matrix.taps as usize;
            let cols = matrix.cols as usize;
            let mut coupled = false;
            for row in 0..matrix.rows as usize {
                for col in 0..cols {
                    if row == col || coupled {
                        continue;
                    }
                    let start = (row * cols + col) * taps;
                    if matrix.coeffs[start..start + taps].iter().any(|c| *c != 0.0) {
                        coupled = true;
                    }
                }
            }
            if coupled {
                rejections.push(Rejection::new(
                    "matrix_low_rate_coupling",
                    format!(
                        "matrix mixes lanes at decimation {} / interpolation {}: the low-rate domain band-limits every output to about 0.45 * input rate, so mixed-in content above that is silently removed; only a lane-diagonal low-rate matrix is accepted until multi-band support exists",
                        matrix.decimation, matrix.interpolation
                    ),
                ));
            }
        }
        matrix_state = (u64::from(matrix.taps.saturating_sub(1))) * budget.matrix_cells;
        if budget.matrix_cells > limits.max_matrix_cells {
            rejections.push(Rejection::new(
                "matrix_cells",
                format!(
                    "{} cells, limit {}",
                    budget.matrix_cells, limits.max_matrix_cells
                ),
            ));
        }
        if matrix.taps > limits.max_matrix_taps_per_cell {
            rejections.push(Rejection::new(
                "matrix_taps",
                format!(
                    "{} taps per cell, limit {}",
                    matrix.taps, limits.max_matrix_taps_per_cell
                ),
            ));
        }
    } else {
        rejections.push(Rejection::new(
            "missing_matrix",
            "plan has no matrix section; the runtime graph needs one",
        ));
    }

    let mut protection_state = 0u64;
    if let Some(protection) = &plan.protection {
        lanes = lanes.max(protection.lanes);
        for entry in &protection.entries {
            if entry.lane >= protection.lanes {
                rejections.push(Rejection::new(
                    "protection_lane_range",
                    format!("entry lane {} >= lanes {}", entry.lane, protection.lanes),
                ));
            }
            if entry.polarity != 1 && entry.polarity != -1 {
                rejections.push(Rejection::new(
                    "protection_polarity",
                    format!(
                        "lane {} polarity {} must be +1 or -1",
                        entry.lane, entry.polarity
                    ),
                ));
            }
            if entry.peq.len() as u64 > u64::from(limits.max_protection_biquads_per_lane) {
                rejections.push(Rejection::new(
                    "protection_biquads",
                    format!(
                        "protection lane {} has {} biquads, limit {} (section: protection)",
                        entry.lane,
                        entry.peq.len(),
                        limits.max_protection_biquads_per_lane
                    ),
                ));
            }
            protection_state += u64::from(entry.delay);
            coefficients += (entry.peq.len() as u64) * 5;
        }
    }

    let mut post_fir_state = 0u64;
    if let Some(section) = &plan.post_fir {
        lanes = lanes.max(section.lanes);
        match &plan.matrix {
            Some(matrix) => {
                if section.lanes != matrix.rows {
                    rejections.push(Rejection::new(
                        "post_fir_lanes",
                        format!(
                            "post_fir lanes {} != matrix rows {} (post_fir is per matrix output lane)",
                            section.lanes, matrix.rows
                        ),
                    ));
                }
            }
            None => rejections.push(Rejection::new(
                "post_fir_requires_matrix",
                "post_fir section requires a matrix section",
            )),
        }
        if section.lanes == 0 {
            rejections.push(Rejection::new("post_fir_lanes", "post_fir lanes = 0"));
        }
        // 延迟预算：声明 D 只是设计目标/对齐声明；实测冲激峰可能晚于 D（既有测量：budget +1..2，
        // 低频/超低 lane +68..123）。分项按 max(声明, 各 lane 峰) 由
        // `plan_latency_breakdown` 调 `graph::post_fir_latency_samples` 统一取。
        let mut seen = vec![false; section.lanes as usize];
        for entry in &section.entries {
            if entry.lane >= section.lanes {
                rejections.push(Rejection::new(
                    "post_fir_lane_range",
                    format!("entry lane {} >= lanes {}", entry.lane, section.lanes),
                ));
            } else if seen[entry.lane as usize] {
                rejections.push(Rejection::new(
                    "post_fir_duplicate_lane",
                    format!("lane {} appears more than once in post_fir", entry.lane),
                ));
            } else {
                seen[entry.lane as usize] = true;
            }
            if entry.phase_family > MAX_POST_FIR_PHASE_FAMILY {
                rejections.push(Rejection::new(
                    "post_fir_phase_family",
                    format!(
                        "lane {}: phase_family {} not in 0..={}",
                        entry.lane, entry.phase_family, MAX_POST_FIR_PHASE_FAMILY
                    ),
                ));
            }
            let taps = entry.coeffs.len();
            if taps == 0 {
                rejections.push(Rejection::new(
                    "post_fir_taps",
                    format!("lane {} has an empty FIR", entry.lane),
                ));
                continue;
            }
            if taps as u64 > u64::from(MAX_POST_FIR_TAPS) {
                rejections.push(Rejection::new(
                    "post_fir_taps",
                    format!(
                        "lane {}: {taps} taps, limit {MAX_POST_FIR_TAPS}",
                        entry.lane
                    ),
                ));
            }
            coefficients += taps as u64;
            convolution_taps += taps as u64;
            post_fir_state += (taps - 1) as u64;
            if entry.coeffs.iter().any(|coeff| !coeff.is_finite()) {
                rejections.push(Rejection::new(
                    "post_fir_coeff",
                    format!("lane {}: FIR contains a non-finite coefficient", entry.lane),
                ));
            }
            // 对齐合同：声明 latency_samples 是**对齐目标**，每条 lane 的冲激峰不得早于它
            // （否则该 lane 会比声明更早到达，与同段其他 lane 错位；典型误用是 D>0 却给
            // taps=[1.0] 恒等）。峰晚于声明允许（既有实测 budget +1..2、低频/超低 +68..123），
            // 延迟预算由 post_fir_latency_samples 按最晚峰保守计。
            let peak = khaen_core::plan::fir_peak_index(&entry.coeffs);
            if (peak as u64) < u64::from(section.latency_samples) {
                rejections.push(Rejection::new(
                    "post_fir_latency",
                    format!(
                        "lane {}: FIR peak at tap {} is earlier than declared latency_samples {} (no lane may arrive before the declared alignment latency)",
                        entry.lane, peak, section.latency_samples
                    ),
                ));
            }
        }
        for (lane, covered) in seen.iter().enumerate() {
            if !covered {
                rejections.push(Rejection::new(
                    "post_fir_missing_lane",
                    format!(
                        "lane {lane} has no post_fir entry; every matrix output lane needs exactly one FIR"
                    ),
                ));
            }
        }
    }

    if let Some(routing) = &plan.routing {
        dac_channels = routing.dac_channels;
        for (lane, dac) in &routing.routes {
            if *lane >= lanes.max(1) {
                rejections.push(Rejection::new(
                    "routing_lane_range",
                    format!("route lane {lane} >= lanes {lanes}"),
                ));
            }
            if *dac >= routing.dac_channels {
                rejections.push(Rejection::new(
                    "routing_dac_range",
                    format!("route dac {dac} >= dac_channels {}", routing.dac_channels),
                ));
            }
        }
    }

    budget.lanes = lanes;
    budget.dac_channels = dac_channels;
    budget.coefficients = coefficients;
    budget.convolution_taps = convolution_taps;
    budget.state_samples = crossover_state + matrix_state + post_fir_state + protection_state;
    let mut latency_breakdown = plan_latency_breakdown(plan);
    // 分阶段群延迟之和只是线性相位主抽头的建模值；多抽头/多输入合成、重采样相位与
    // 非线性相位 IIR 可能把真实电峰推得更晚（部署单点方案 LF-only 实测 1127 > 1007）。
    // 准入必须在控制路径核对整图实际单位脉冲峰，取两者较大值；否则会把低估的方案放进来。
    // 只有实测完整覆盖且尾部安静时才把实测峰并入上界；测不到完整窗口不能被当成零延迟或旧建模已足够。
    let mut observation_failure = None;
    let measured = match crate::electrical_latency::observe_electrical_peak_without_admission(plan)
    {
        crate::electrical_latency::AdmissionObservation::Measured(peak) => Some(peak),
        crate::electrical_latency::AdmissionObservation::Unbuildable => None,
        crate::electrical_latency::AdmissionObservation::NonFiniteOutput => {
            observation_failure = Some((
                "latency_nonfinite",
                "单位脉冲电输出含非有限值，不能建立准入延迟上界".to_owned(),
            ));
            None
        }
        crate::electrical_latency::AdmissionObservation::TailActive => {
            observation_failure = Some((
                "latency_tail_active",
                "单位脉冲电输出在实测窗口末尾仍活动，真实峰/尾未结束".to_owned(),
            ));
            None
        }
        crate::electrical_latency::AdmissionObservation::HorizonExceeded {
            required,
            available,
        } => {
            observation_failure = Some(("latency_horizon_unverified", format!("有限响应可能最晚到样本 {required}，但只有前 {available} 样本经尾部闸核对；不能把未覆盖区当静音")));
            None
        }
    };
    latency_breakdown.whole_graph_impulse_peak_samples = measured;
    let latency = latency_breakdown.total_samples();
    budget.latency_samples = latency;
    budget.latency_breakdown = Box::new(latency_breakdown);
    budget.memory_bytes = (coefficients + budget.state_samples) * 4 + plan_bytes;

    if let Some((code, message)) = observation_failure {
        rejections.push(Rejection::new(code, message));
    }
    if lanes > limits.max_lanes {
        rejections.push(Rejection::new(
            "lanes",
            format!("{lanes} lanes, limit {}", limits.max_lanes),
        ));
    }
    if dac_channels > limits.max_dac_channels {
        rejections.push(Rejection::new(
            "dac_channels",
            format!("{dac_channels} channels, limit {}", limits.max_dac_channels),
        ));
    }
    if budget.input_channels > limits.max_input_channels {
        rejections.push(Rejection::new(
            "input_channels",
            format!(
                "{} input channels, limit {}",
                budget.input_channels, limits.max_input_channels
            ),
        ));
    }
    if coefficients > limits.max_coefficients {
        rejections.push(Rejection::new(
            "coefficients",
            format!(
                "{coefficients} coefficients, limit {}",
                limits.max_coefficients
            ),
        ));
    }
    if latency > limits.max_latency_samples {
        rejections.push(Rejection::new(
            "latency",
            format!(
                "estimated {latency} samples, limit {}",
                limits.max_latency_samples
            ),
        ));
    }

    Admission {
        accepted: rejections.is_empty(),
        rejections,
        budget,
    }
}

#[cfg(test)]
mod latency_breakdown_tests {
    use super::*;
    use khaen_core::plan::{
        ContentSection, CrossoverFilter, CrossoverSection, Fold, LaneFir, MatrixSection,
        PeqSection, Plan, PostFirSection, ProtectionEntry, ProtectionSection, RoutingSection,
    };

    fn base_plan() -> Plan {
        Plan {
            post_fir: None,
            block_size: 128,
            sample_rate: 96_000,
            content: Some(ContentSection {
                in_channels: 2,
                out_lanes: 2,
                folds: vec![
                    Fold {
                        src: 0,
                        dst: 0,
                        gain: 1.0,
                        filter: None,
                    },
                    Fold {
                        src: 1,
                        dst: 1,
                        gain: 1.0,
                        filter: None,
                    },
                ],
            }),
            crossover: Some(CrossoverSection {
                lanes: 2,
                filters: vec![
                    CrossoverFilter::fir(0, vec![0.5, 0.5]),
                    CrossoverFilter::fir(1, vec![0.5, 0.5]),
                ],
            }),
            matrix: Some(MatrixSection {
                bands: Vec::new(),
                rows: 2,
                cols: 2,
                decimation: 8,
                interpolation: 8,
                taps: 4,
                coeffs: {
                    let mut coeffs = vec![0.0f32; 16];
                    coeffs[0] = 1.0;
                    coeffs[12] = 1.0;
                    coeffs
                },
            }),
            protection: Some(ProtectionSection {
                lanes: 2,
                entries: vec![ProtectionEntry {
                    lane: 0,
                    delay: 12,
                    polarity: 1,
                    gain_db: 0.0,
                    peq: vec![PeqSection {
                        b0: 1.0,
                        b1: 0.0,
                        b2: 0.0,
                        a1: 0.0,
                        a2: 0.0,
                    }],
                }],
            }),
            routing: Some(RoutingSection {
                dac_channels: 2,
                routes: vec![(0, 0), (1, 1)],
            }),
        }
    }

    fn assert_total_consistent(admission: &Admission, sample_rate_hz: u32) {
        let b = *admission.budget.latency_breakdown;
        assert_eq!(
            b.total_samples(),
            b.modeled_samples()
                .max(b.whole_graph_impulse_peak_samples.unwrap_or(0)),
            "total 必须是四项建模和与整图实测峰取大"
        );
        assert_eq!(
            b.total_samples(),
            admission.budget.latency_samples,
            "分项合计必须与旧字段 latency_samples 恒等"
        );
        assert_eq!(
            b.impulse_excess_samples(),
            b.total_samples().saturating_sub(b.modeled_samples())
        );
        // 账本总延迟与合计一致（core 账本作为消费端）。
        let ledger = b.to_ledger(sample_rate_hz);
        assert_eq!(ledger.total_known_samples(), Ok(b.total_samples()));
    }

    #[test]
    fn breakdown_matches_old_total_and_tracks_crossover_matrix_protection() {
        // 基线：分频 0 + 矩阵 127 + post_fir 0 + 保护 12 = 139。
        let plan = base_plan();
        let modeled = plan_latency_breakdown(&plan);
        assert_eq!(modeled.crossover_samples, 0);
        assert_eq!(modeled.matrix_samples, 127);
        assert_eq!(modeled.post_fir_samples, 0);
        assert_eq!(modeled.protection_samples, 12);
        assert_eq!(modeled.whole_graph_impulse_peak_samples, None);
        assert_eq!(modeled.modeled_samples(), 139);
        assert_eq!(modeled.total_samples(), 139);

        let admission = admit(&plan, &AdmissionLimits::default());
        assert!(admission.accepted, "{}", admission.summary());
        let b = *admission.budget.latency_breakdown;
        assert_eq!(b.crossover_samples, 0);
        assert_eq!(b.matrix_samples, 127);
        assert_eq!(b.post_fir_samples, 0);
        assert_eq!(b.protection_samples, 12);
        assert_eq!(admission.budget.latency_samples, 139);
        assert_eq!(b.total_samples(), 139);
        assert_eq!(b.impulse_excess_samples(), 0);
        assert_total_consistent(&admission, 96_000);

        // 分频 FIR 变长：9 tap 对称 FIR → 群延迟 4。
        let mut plan = base_plan();
        plan.crossover = Some(CrossoverSection {
            lanes: 2,
            filters: vec![
                CrossoverFilter::fir(0, vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
                CrossoverFilter::fir(1, vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            ],
        });
        let modeled = plan_latency_breakdown(&plan);
        assert_eq!(modeled.crossover_samples, 4);
        assert_eq!(modeled.modeled_samples(), 143);
        let admission = admit(&plan, &AdmissionLimits::default());
        assert!(admission.accepted, "{}", admission.summary());
        assert_eq!(admission.budget.latency_breakdown.crossover_samples, 4);
        assert!(
            admission.budget.latency_samples >= 143,
            "total={} 应覆盖建模和 143",
            admission.budget.latency_samples
        );
        assert_total_consistent(&admission, 96_000);

        // 矩阵抽取/插值因子变化：分项必须跟着 graph 的同一函数走。
        let mut plan = base_plan();
        let matrix = plan.matrix.as_mut().expect("base matrix");
        matrix.decimation = 4;
        matrix.interpolation = 4;
        let expected_matrix = crate::graph::matrix_latency_samples(matrix);
        let modeled = plan_latency_breakdown(&plan);
        assert_eq!(modeled.matrix_samples, expected_matrix);
        assert_ne!(modeled.matrix_samples, 127);
        let admission = admit(&plan, &AdmissionLimits::default());
        assert!(admission.accepted, "{}", admission.summary());
        assert_eq!(
            admission.budget.latency_breakdown.matrix_samples,
            expected_matrix
        );
        assert_total_consistent(&admission, 96_000);

        // 保护延迟变化：12 → 30，保护分项必须跟着变。
        let mut plan = base_plan();
        plan.protection.as_mut().expect("base protection").entries[0].delay = 30;
        let modeled = plan_latency_breakdown(&plan);
        assert_eq!(modeled.protection_samples, 30);
        assert_eq!(modeled.modeled_samples(), 127 + 30);
        let admission = admit(&plan, &AdmissionLimits::default());
        assert!(admission.accepted, "{}", admission.summary());
        assert_eq!(admission.budget.latency_breakdown.protection_samples, 30);
        assert!(
            admission.budget.latency_samples >= 157,
            "total={} 应覆盖建模和 157",
            admission.budget.latency_samples
        );
        assert_total_consistent(&admission, 96_000);
    }

    #[test]
    fn breakdown_tracks_post_fir_component() {
        let mut plan = base_plan();
        plan.post_fir = Some(PostFirSection {
            lanes: 2,
            latency_samples: 5,
            entries: vec![
                // lane 0 峰在 6（晚于声明 5，允许）；lane 1 峰在 5。
                LaneFir {
                    lane: 0,
                    phase_family: 0,
                    coeffs: vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                },
                LaneFir {
                    lane: 1,
                    phase_family: 0,
                    coeffs: vec![0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                },
            ],
        });
        let modeled = plan_latency_breakdown(&plan);
        assert_eq!(modeled.post_fir_samples, 6);
        assert_eq!(modeled.modeled_samples(), 127 + 6 + 12);
        let admission = admit(&plan, &AdmissionLimits::default());
        assert!(admission.accepted, "{}", admission.summary());
        let b = *admission.budget.latency_breakdown;
        assert_eq!(b.post_fir_samples, 6);
        assert!(admission.budget.latency_samples >= 145);
        assert_total_consistent(&admission, 96_000);
    }

    #[test]
    fn whole_graph_peak_excess_is_reported_separately_not_pushed_into_components() {
        // 非对称 21-tap FIR：峰在 tap 15，但建模按 (taps-1)/2 = 10 计。
        // 整图实测峰比四项建模和多出若干样本，差额只能由 peak/excess 表达。
        let mut plan = base_plan();
        let mut coeffs = vec![0.0f32; 21];
        coeffs[15] = 1.0;
        plan.crossover = Some(CrossoverSection {
            lanes: 2,
            filters: vec![
                CrossoverFilter::fir(0, coeffs.clone()),
                CrossoverFilter::fir(1, coeffs),
            ],
        });
        let modeled = plan_latency_breakdown(&plan);
        assert_eq!(modeled.crossover_samples, 10);
        assert_eq!(modeled.modeled_samples(), 10 + 127 + 12);

        let admission = admit(&plan, &AdmissionLimits::default());
        assert!(admission.accepted, "{}", admission.summary());
        let b = *admission.budget.latency_breakdown;
        // 建模四项值不被整图峰改写。
        assert_eq!(b.crossover_samples, 10);
        assert_eq!(b.matrix_samples, 127);
        assert_eq!(b.post_fir_samples, 0);
        assert_eq!(b.protection_samples, 12);
        assert_eq!(b.modeled_samples(), 149);
        let peak = b
            .whole_graph_impulse_peak_samples
            .expect("非对称 FIR 的整图实测峰应可取得");
        assert!(peak > b.modeled_samples(), "peak={peak} 应超过建模和 149");
        assert_eq!(b.impulse_excess_samples(), peak - 149);
        assert_eq!(b.total_samples(), peak);
        assert_eq!(admission.budget.latency_samples, peak);
        assert_total_consistent(&admission, 96_000);
        // 账本多出一条实测差额阶段，阶段总数 = 4 + 1。
        let ledger = b.to_ledger(96_000);
        assert_eq!(ledger.stages.len(), 5);
    }

    #[test]
    fn old_budget_fields_and_defaults_remain_compatible() {
        // 旧 API：字段与 Default 语义不变；新字段默认全零/None。
        let budget = Budget::default();
        assert_eq!(budget.latency_samples, 0);
        assert_eq!(*budget.latency_breakdown, LatencyBreakdown::default());
        assert_eq!(budget.latency_breakdown.total_samples(), 0);
        assert_eq!(budget.latency_breakdown.impulse_excess_samples(), 0);

        // 手工构造新类型：四项建模和 / 取大 / 差额语义。
        let breakdown = LatencyBreakdown {
            crossover_samples: 3,
            matrix_samples: 5,
            post_fir_samples: 7,
            protection_samples: 11,
            whole_graph_impulse_peak_samples: None,
        };
        assert_eq!(breakdown.modeled_samples(), 26);
        assert_eq!(breakdown.total_samples(), 26);
        let with_peak = LatencyBreakdown {
            whole_graph_impulse_peak_samples: Some(40),
            ..breakdown
        };
        assert_eq!(with_peak.total_samples(), 40);
        assert_eq!(with_peak.impulse_excess_samples(), 14);
        assert_eq!(with_peak.modeled_samples(), 26);
    }
}
