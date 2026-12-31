//! 全链数字延迟账本（纯算术、无外部依赖、非 RT 路径）。
//!
//! 背景（用户 2026-12-22 需求 / 2026-12-31 D-62 接线）：总延迟预算必须覆盖整条数字
//! 处理链（分频、矩阵、post-FIR、保护、HF 目标 FIR、重采样侧、ASRC、抖动缓冲、块调度、
//! 设备缓冲……），不含声传播；此前调用方以 `other_stages_delay_ms` 手工给出“其他阶段”，
//! 既容易漏项，也容易把重采样侧 / HF 目标重复扣减。本模块把各阶段统一记为**整数样本**
//! （主账本不用浮点 ms），由调用方按阶段来源填账：
//!
//! - `PlanDerived`：从方案 / 平面图直接得出（host 准入公式给出分频 / 矩阵 / post-FIR / 保护）；
//! - `ConfigDerived`：从配置推出（如重采样侧 `max(0, taps_per_phase*lf_factor-1)`）；
//! - `Measured`：实测（设备缓冲、ASRC 实测延迟等）；
//! - `Configured`：显式配置 / 调用方给定；
//! - `Unknown`：尚未确定——**不得当 0**；`budget_deduction` 直接 fail-closed。
//!
//! 采样率口径：账本以 `sample_rate_hz` 为唯一口径；`StageDelay::sample_rate_hz` 为
//! `None` 表示该阶段样本数已按账本采样率表达，`Some(hz)` 必须等于账本采样率，否则返回
//! `SampleRateMismatch`。本模块**不做任何隐式采样率换算**；不同采样率的阶段须由调用方在
//! 入账前换算成账本采样率的整数样本（不能整除时由调用方定舍入方向并留痕）。
//!
//! 排除项：`budget_deduction(total, exclude)` 的 `exclude` 用于避免与 dualrate-cal 内部
//! 已计入的 `HfTargetFir` / `ResamplerSide` 重复扣减；被排除的阶段不参与固定延迟合计
//! （也不作采样率校验），但仍会检查 `Unknown`（账本存在未知阶段即 fail-closed）。
//!
//! 本模块只做纯账本，不解析 Plan；`PlanLatency::from_plan` 由 host 复用准入公式提供。

use std::fmt;

/// 数字延迟阶段类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StageKind {
    /// 分频器支路 FIR 的峰值延迟。
    Crossover,
    /// 矩阵 / 联合 MIMO 前视（按实际系数峰计）。
    Matrix,
    /// 矩阵后 per-lane FIR（post-FIR）的峰值延迟。
    PostFir,
    /// HF 目标 FIR 延迟（dualrate-cal 内部计入，可被 `exclude` 排除防重复扣）。
    HfTargetFir,
    /// 保护段（IIR / 限幅等）延迟。
    Protection,
    /// 双速率重采样侧延迟（dualrate-cal 内部计入，可被 `exclude` 排除防重复扣）。
    ResamplerSide,
    /// ASRC 异步重采样延迟。
    Asrc,
    /// 抖动缓冲 / 环形缓冲目标水位。
    JitterBuffer,
    /// 块调度 / 块大小引入的延迟。
    BlockSchedule,
    /// 声卡 / AES67 / DAC / USB 等设备侧缓冲与投递延迟。
    DeviceBuffer,
    /// 其他数字阶段。
    Other,
}

impl StageKind {
    /// 全部类别（稳定顺序，供遍历 / 校验）。
    pub const ALL: [StageKind; 11] = [
        StageKind::Crossover,
        StageKind::Matrix,
        StageKind::PostFir,
        StageKind::HfTargetFir,
        StageKind::Protection,
        StageKind::ResamplerSide,
        StageKind::Asrc,
        StageKind::JitterBuffer,
        StageKind::BlockSchedule,
        StageKind::DeviceBuffer,
        StageKind::Other,
    ];

    /// 稳定的 snake_case 字符串标识（导出口径，不随 Debug 格式变化）。
    pub fn as_str(&self) -> &'static str {
        match self {
            StageKind::Crossover => "crossover",
            StageKind::Matrix => "matrix",
            StageKind::PostFir => "post_fir",
            StageKind::HfTargetFir => "hf_target_fir",
            StageKind::Protection => "protection",
            StageKind::ResamplerSide => "resampler_side",
            StageKind::Asrc => "asrc",
            StageKind::JitterBuffer => "jitter_buffer",
            StageKind::BlockSchedule => "block_schedule",
            StageKind::DeviceBuffer => "device_buffer",
            StageKind::Other => "other",
        }
    }
}

impl fmt::Display for StageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 延迟数值来源；`Unknown` 表示尚未确定，不得按 0 结算。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DelaySource {
    /// 由方案 / 图直接推导。
    PlanDerived,
    /// 由配置推导（如重采样侧延迟公式）。
    ConfigDerived,
    /// 实测值。
    Measured,
    /// 显式配置 / 调用方给定。
    Configured,
    /// 尚未确定——账本结算 fail-closed。
    Unknown,
}

impl DelaySource {
    /// 稳定的 snake_case 字符串标识。
    pub fn as_str(&self) -> &'static str {
        match self {
            DelaySource::PlanDerived => "plan_derived",
            DelaySource::ConfigDerived => "config_derived",
            DelaySource::Measured => "measured",
            DelaySource::Configured => "configured",
            DelaySource::Unknown => "unknown",
        }
    }
}

impl fmt::Display for DelaySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 单个数字阶段的延迟（整数样本）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageDelay {
    /// 阶段类别。
    pub kind: StageKind,
    /// 该阶段引入的数字延迟（整数样本，按 `sample_rate_hz` 或账本采样率计）。
    pub samples: u64,
    /// 数值来源。
    pub source: DelaySource,
    /// 该样本数所属采样率；`None` = 与账本 `sample_rate_hz` 相同（账本统一口径）。
    /// `Some(hz)` 与账本不一致时结算返回 `SampleRateMismatch`，不做隐式换算。
    pub sample_rate_hz: Option<u32>,
    /// 可选备注（例如 `"lane3:hf"`），不参与算术。
    pub label: Option<String>,
}

impl StageDelay {
    /// 以账本统一采样率口径构造阶段（`sample_rate_hz = None`，无 label）。
    pub fn new(kind: StageKind, samples: u64, source: DelaySource) -> Self {
        Self {
            kind,
            samples,
            source,
            sample_rate_hz: None,
            label: None,
        }
    }

    /// 显式声明该阶段样本数所属采样率（结算时与账本核对，不做换算）。
    pub fn with_sample_rate(mut self, sample_rate_hz: u32) -> Self {
        self.sample_rate_hz = Some(sample_rate_hz);
        self
    }

    /// 附加备注 label（不参与算术）。
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

/// 全链数字延迟账本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatencyLedger {
    /// 账本统一采样率（Hz），必须非 0；所有阶段样本数按此口径表达。
    pub sample_rate_hz: u32,
    /// 各数字阶段，按入账顺序保存（不要求按 kind 排序，重复 kind 允许）。
    pub stages: Vec<StageDelay>,
}

impl LatencyLedger {
    /// 新建空账本（采样率 0 会在结算时报 `InvalidSampleRate`）。
    pub fn new(sample_rate_hz: u32) -> Self {
        Self {
            sample_rate_hz,
            stages: Vec::new(),
        }
    }

    /// 追加一个按账本统一采样率表达的阶段。
    pub fn push_stage(&mut self, kind: StageKind, samples: u64, source: DelaySource) {
        self.stages.push(StageDelay::new(kind, samples, source));
    }

    /// 链式追加（构造期用）。
    pub fn with_stage(mut self, kind: StageKind, samples: u64, source: DelaySource) -> Self {
        self.push_stage(kind, samples, source);
        self
    }

    /// 追加已构造好的阶段（可携带显式采样率 / label）。
    pub fn push_stage_delay(&mut self, stage: StageDelay) {
        self.stages.push(stage);
    }

    /// 链式追加已构造好的阶段（可携带显式采样率 / label）。
    pub fn with_stage_delay(mut self, stage: StageDelay) -> Self {
        self.push_stage_delay(stage);
        self
    }

    /// 所有 `source == Unknown` 的阶段（账本顺序），供调用方报告缺什么。
    pub fn unknowns(&self) -> Vec<&StageDelay> {
        self.stages
            .iter()
            .filter(|stage| stage.source == DelaySource::Unknown)
            .collect()
    }

    /// 已知阶段样本合计（未知阶段不计入；溢出 / 采样率不一致返回结构化错误，不静默回绕）。
    ///
    /// 该接口只汇总确定值；是否允许账本存在未知阶段由 `budget_deduction` 判定
    /// （有未知阶段即返回 `UnknownStages`）。
    pub fn total_known_samples(&self) -> Result<u64, LatencyLedgerError> {
        self.check_sample_rate()?;
        let mut total = 0u64;
        for (index, stage) in self.stages.iter().enumerate() {
            if stage.source == DelaySource::Unknown {
                continue;
            }
            self.check_stage_rate(index, stage)?;
            total = total
                .checked_add(stage.samples)
                .ok_or(LatencyLedgerError::DelayOverflow {
                    stage_index: index,
                    stage_kind: stage.kind,
                    accumulated_before: total,
                    added_samples: stage.samples,
                })?;
        }
        Ok(total)
    }

    /// 从总预算中扣除固定阶段，得到留给待求解 FIR 的剩余预算（整数样本）。
    ///
    /// 顺序与语义：
    /// 1. 账本采样率为 0 → `InvalidSampleRate`；
    /// 2. 账本含任何 `Unknown` 阶段（即使在 `exclude` 中）→ `UnknownStages`，绝不默认 0；
    /// 3. `exclude` 中的类别不参与扣减（避免与 dualrate-cal 内部已计入的
    ///    `HfTargetFir` / `ResamplerSide` 重复扣），也不作采样率校验；
    /// 4. 参与扣减的阶段采样率与账本不一致 → `SampleRateMismatch`（不做隐式换算）；
    /// 5. 累加溢出 → `DelayOverflow`；
    /// 6. `total_budget_samples < fixed_delay_samples` → `InsufficientBudget`
    ///    （含 total / fixed / required 最小值）。
    pub fn budget_deduction(
        &self,
        total_budget_samples: u64,
        exclude: &[StageKind],
    ) -> Result<BudgetDeduction, LatencyLedgerError> {
        self.check_sample_rate()?;
        let unknown_stages: Vec<StageDelay> = self.unknowns().into_iter().cloned().collect();
        if !unknown_stages.is_empty() {
            return Err(LatencyLedgerError::UnknownStages {
                stages: unknown_stages,
            });
        }
        let mut fixed_delay_samples = 0u64;
        let mut counted = Vec::new();
        for (index, stage) in self.stages.iter().enumerate() {
            if exclude.contains(&stage.kind) {
                continue;
            }
            self.check_stage_rate(index, stage)?;
            fixed_delay_samples = fixed_delay_samples.checked_add(stage.samples).ok_or(
                LatencyLedgerError::DelayOverflow {
                    stage_index: index,
                    stage_kind: stage.kind,
                    accumulated_before: fixed_delay_samples,
                    added_samples: stage.samples,
                },
            )?;
            counted.push(stage.clone());
        }
        let remaining_for_fir_samples = total_budget_samples
            .checked_sub(fixed_delay_samples)
            .ok_or(LatencyLedgerError::InsufficientBudget {
                total_budget_samples,
                fixed_delay_samples,
                required_samples: fixed_delay_samples,
            })?;
        Ok(BudgetDeduction {
            sample_rate_hz: self.sample_rate_hz,
            total_budget_samples,
            fixed_delay_samples,
            remaining_for_fir_samples,
            stages: counted,
        })
    }

    /// 稳定的 JSON 表示（无外部依赖；整数不丢精度）。
    ///
    /// 字段固定：`sample_rate_hz`、`stages[]`；每个阶段含
    /// `kind / samples / source / sample_rate_hz / label`（label 缺省为 `null`）。
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\"sample_rate_hz\":");
        out.push_str(&self.sample_rate_hz.to_string());
        out.push_str(",\"stages\":[");
        for (index, stage) in self.stages.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            push_stage_json(&mut out, stage, self.sample_rate_hz);
        }
        out.push_str("]}");
        out
    }

    fn check_sample_rate(&self) -> Result<(), LatencyLedgerError> {
        if self.sample_rate_hz == 0 {
            return Err(LatencyLedgerError::InvalidSampleRate {
                sample_rate_hz: self.sample_rate_hz,
            });
        }
        Ok(())
    }

    fn check_stage_rate(&self, index: usize, stage: &StageDelay) -> Result<(), LatencyLedgerError> {
        if let Some(stage_rate_hz) = stage.sample_rate_hz {
            if stage_rate_hz != self.sample_rate_hz {
                return Err(LatencyLedgerError::SampleRateMismatch {
                    stage_index: index,
                    stage_kind: stage.kind,
                    stage_rate_hz,
                    ledger_rate_hz: self.sample_rate_hz,
                });
            }
        }
        Ok(())
    }
}

/// 总预算扣除固定阶段后的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetDeduction {
    /// 账本统一采样率（Hz）；所有样本字段均按此采样率计。
    pub sample_rate_hz: u32,
    /// 调用方给的整链总数字延迟预算（样本）。
    pub total_budget_samples: u64,
    /// 扣除 `exclude` 后，由账本已确定阶段贡献的固定延迟合计（样本）。
    pub fixed_delay_samples: u64,
    /// 留给待求解 FIR（如 HF 目标 FIR / 系统共同延迟）的剩余预算（样本，非负）。
    pub remaining_for_fir_samples: u64,
    /// 实际计入 `fixed_delay_samples` 的阶段（账本顺序，已排除 `exclude` 的类别）。
    pub stages: Vec<StageDelay>,
}

impl BudgetDeduction {
    /// 稳定的 JSON 表示（字段固定：`sample_rate_hz`、`total_budget_samples`、
    /// `fixed_delay_samples`、`remaining_for_fir_samples`、`stages[]`）。
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\"sample_rate_hz\":");
        out.push_str(&self.sample_rate_hz.to_string());
        out.push_str(",\"total_budget_samples\":");
        out.push_str(&self.total_budget_samples.to_string());
        out.push_str(",\"fixed_delay_samples\":");
        out.push_str(&self.fixed_delay_samples.to_string());
        out.push_str(",\"remaining_for_fir_samples\":");
        out.push_str(&self.remaining_for_fir_samples.to_string());
        out.push_str(",\"stages\":[");
        for (index, stage) in self.stages.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            // 已计入的阶段在进入 deduction 前都按账本采样率核对过；`None` 视为账本采样率。
            push_stage_json(&mut out, stage, self.sample_rate_hz);
        }
        out.push_str("]}");
        out
    }
}

/// 账本结算失败的结构化错误（绝不把 Unknown 或负剩余默认成 0）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LatencyLedgerError {
    /// 账本采样率为 0。
    InvalidSampleRate {
        /// 非法的账本采样率。
        sample_rate_hz: u32,
    },
    /// 账本含 `DelaySource::Unknown` 阶段，无法得出确定的全链固定延迟。
    UnknownStages {
        /// 所有未知阶段（账本顺序，含 kind / source / label）。
        stages: Vec<StageDelay>,
    },
    /// 阶段声明的采样率与账本不一致（不做隐式换算）。
    SampleRateMismatch {
        /// 阶段在账本中的下标。
        stage_index: usize,
        /// 阶段类别。
        stage_kind: StageKind,
        /// 阶段声明的采样率。
        stage_rate_hz: u32,
        /// 账本采样率。
        ledger_rate_hz: u32,
    },
    /// 已知阶段样本合计超出 u64 可表示范围。
    DelayOverflow {
        /// 导致溢出的阶段下标。
        stage_index: usize,
        /// 导致溢出的阶段类别。
        stage_kind: StageKind,
        /// 溢出前已累计的样本数。
        accumulated_before: u64,
        /// 本次要加的样本数。
        added_samples: u64,
    },
    /// 总预算小于固定阶段延迟；`required_samples` 是使预算成立所需的最小总预算。
    InsufficientBudget {
        /// 调用方给定的总预算（样本）。
        total_budget_samples: u64,
        /// 排除项之后的固定阶段延迟合计（样本）。
        fixed_delay_samples: u64,
        /// 成立所需的最小总预算（= `fixed_delay_samples`）。
        required_samples: u64,
    },
}

impl LatencyLedgerError {
    /// 预算不足的缺口（样本）；非 `InsufficientBudget` 返回 `None`。
    pub fn shortfall_samples(&self) -> Option<u64> {
        match self {
            LatencyLedgerError::InsufficientBudget {
                total_budget_samples,
                fixed_delay_samples,
                ..
            } => Some(fixed_delay_samples.saturating_sub(*total_budget_samples)),
            _ => None,
        }
    }
}

impl fmt::Display for LatencyLedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LatencyLedgerError::InvalidSampleRate { sample_rate_hz } => {
                write!(f, "invalid ledger sample rate: {sample_rate_hz} Hz")
            }
            LatencyLedgerError::UnknownStages { stages } => {
                write!(f, "latency ledger has {} unknown stage(s):", stages.len())?;
                for (index, stage) in stages.iter().enumerate() {
                    if index > 0 {
                        f.write_str(",")?;
                    }
                    write!(f, " {}", stage.kind)?;
                }
                Ok(())
            }
            LatencyLedgerError::SampleRateMismatch {
                stage_index,
                stage_kind,
                stage_rate_hz,
                ledger_rate_hz,
            } => write!(
                f,
                "stage #{stage_index} ({stage_kind}) is at {stage_rate_hz} Hz, ledger is {ledger_rate_hz} Hz (no implicit conversion)"
            ),
            LatencyLedgerError::DelayOverflow {
                stage_index,
                stage_kind,
                accumulated_before,
                added_samples,
            } => write!(
                f,
                "stage #{stage_index} ({stage_kind}) samples overflow u64: {accumulated_before} + {added_samples}"
            ),
            LatencyLedgerError::InsufficientBudget {
                total_budget_samples,
                fixed_delay_samples,
                required_samples,
            } => write!(
                f,
                "total latency budget {total_budget_samples} samples is below fixed delay {fixed_delay_samples} samples (requires at least {required_samples} samples)"
            ),
        }
    }
}

impl std::error::Error for LatencyLedgerError {}

fn push_stage_json(out: &mut String, stage: &StageDelay, ledger_rate_hz: u32) {
    out.push_str("{\"kind\":");
    push_json_string(out, stage.kind.as_str());
    out.push_str(",\"samples\":");
    out.push_str(&stage.samples.to_string());
    out.push_str(",\"source\":");
    push_json_string(out, stage.source.as_str());
    out.push_str(",\"sample_rate_hz\":");
    out.push_str(&stage.sample_rate_hz.unwrap_or(ledger_rate_hz).to_string());
    out.push_str(",\"label\":");
    match &stage.label {
        Some(label) => push_json_string(out, label),
        None => out.push_str("null"),
    }
    out.push('}');
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_ledger() -> LatencyLedger {
        LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 256, DelaySource::PlanDerived)
            .with_stage(StageKind::Matrix, 4_080, DelaySource::PlanDerived)
            .with_stage(StageKind::PostFir, 512, DelaySource::PlanDerived)
            .with_stage(StageKind::Protection, 64, DelaySource::PlanDerived)
    }

    #[test]
    fn plan_four_stage_ledger_total_matches_total_known() {
        let ledger = plan_ledger();
        assert_eq!(ledger.total_known_samples(), Ok(4_912));
        assert!(ledger.unknowns().is_empty());
        let deduction = ledger.budget_deduction(10_000, &[]).expect("budget fits");
        assert_eq!(deduction.sample_rate_hz, 48_000);
        assert_eq!(deduction.total_budget_samples, 10_000);
        assert_eq!(deduction.fixed_delay_samples, 4_912);
        assert_eq!(deduction.remaining_for_fir_samples, 5_088);
        assert_eq!(deduction.stages, ledger.stages);
        assert_eq!(
            deduction.fixed_delay_samples,
            ledger.stages.iter().map(|stage| stage.samples).sum::<u64>()
        );
        assert_eq!(
            deduction.fixed_delay_samples + deduction.remaining_for_fir_samples,
            deduction.total_budget_samples
        );
    }

    #[test]
    fn unknown_stage_fails_closed_instead_of_defaulting_to_zero() {
        let ledger = LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 256, DelaySource::PlanDerived)
            .with_stage(StageKind::DeviceBuffer, 96, DelaySource::Unknown)
            .with_stage(StageKind::HfTargetFir, 512, DelaySource::Unknown);
        assert_eq!(ledger.unknowns().len(), 2);
        assert_eq!(ledger.unknowns()[0].kind, StageKind::DeviceBuffer);
        assert_eq!(ledger.unknowns()[1].kind, StageKind::HfTargetFir);
        // total_known_samples 只汇总确定值；未知阶段不被算成 0 混入扣减。
        assert_eq!(ledger.total_known_samples(), Ok(256));
        let err = ledger
            .budget_deduction(10_000, &[StageKind::HfTargetFir])
            .expect_err("unknown must fail closed");
        match err {
            LatencyLedgerError::UnknownStages { stages } => {
                assert_eq!(stages.len(), 2);
                assert_eq!(stages[0], ledger.stages[1]);
                assert_eq!(stages[1], ledger.stages[2]);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // 预算 0 也不能静默成功或返回 0 剩余。
        assert!(matches!(
            ledger.budget_deduction(0, &[]),
            Err(LatencyLedgerError::UnknownStages { .. })
        ));
    }

    #[test]
    fn excluded_stages_are_not_deducted_twice() {
        let ledger = LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 256, DelaySource::PlanDerived)
            .with_stage(StageKind::Matrix, 4_080, DelaySource::PlanDerived)
            .with_stage(StageKind::PostFir, 512, DelaySource::PlanDerived)
            .with_stage(StageKind::Protection, 64, DelaySource::PlanDerived)
            .with_stage(StageKind::HfTargetFir, 1_000, DelaySource::ConfigDerived)
            .with_stage(StageKind::ResamplerSide, 511, DelaySource::ConfigDerived);
        let without_exclude = ledger.budget_deduction(10_000, &[]).expect("budget fits");
        assert_eq!(without_exclude.fixed_delay_samples, 4_912 + 1_000 + 511);
        assert_eq!(without_exclude.remaining_for_fir_samples, 10_000 - 6_423);
        let exclude = [StageKind::HfTargetFir, StageKind::ResamplerSide];
        let excluded = ledger
            .budget_deduction(10_000, &exclude)
            .expect("budget fits");
        assert_eq!(excluded.total_budget_samples, 10_000);
        assert_eq!(excluded.fixed_delay_samples, 4_912);
        assert_eq!(excluded.remaining_for_fir_samples, 5_088);
        assert_eq!(excluded.stages.len(), 4);
        assert!(excluded
            .stages
            .iter()
            .all(|stage| !exclude.contains(&stage.kind)));
        // 排除项只跳过扣减，不改账本本身。
        assert_eq!(ledger.stages.len(), 6);
        assert_eq!(ledger.total_known_samples(), Ok(6_423));
        // 只排除重采样侧：HF 目标 FIR 仍计入固定延迟。
        let only_resampler = ledger
            .budget_deduction(10_000, &[StageKind::ResamplerSide])
            .expect("budget fits");
        assert_eq!(only_resampler.fixed_delay_samples, 4_912 + 1_000);
        assert_eq!(only_resampler.remaining_for_fir_samples, 10_000 - 5_912);
    }

    #[test]
    fn insufficient_budget_returns_structured_error_with_required_minimum() {
        let ledger = LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 700, DelaySource::PlanDerived)
            .with_stage(StageKind::Matrix, 300, DelaySource::PlanDerived);
        let err = ledger.budget_deduction(999, &[]).expect_err("999 < 1000");
        assert_eq!(
            err,
            LatencyLedgerError::InsufficientBudget {
                total_budget_samples: 999,
                fixed_delay_samples: 1_000,
                required_samples: 1_000,
            }
        );
        assert_eq!(err.shortfall_samples(), Some(1));
        // u64 下 0 是最小预算；不够即结构化失败，绝不当 0 剩余或回绕。
        let err_zero = ledger.budget_deduction(0, &[]).expect_err("0 < 1000");
        assert_eq!(
            err_zero,
            LatencyLedgerError::InsufficientBudget {
                total_budget_samples: 0,
                fixed_delay_samples: 1_000,
                required_samples: 1_000,
            }
        );
        assert_eq!(err_zero.shortfall_samples(), Some(1_000));
        // 恰好等于固定延迟 → 剩余 0 合法；多 1 个样本 → 剩余 1。
        let exact = ledger
            .budget_deduction(1_000, &[])
            .expect("exact budget fits");
        assert_eq!(exact.remaining_for_fir_samples, 0);
        let one_more = ledger.budget_deduction(1_001, &[]).expect("budget fits");
        assert_eq!(one_more.remaining_for_fir_samples, 1);
    }

    #[test]
    fn overflow_and_underflow_boundaries_never_panic_or_wrap() {
        let overflow_ledger = LatencyLedger::new(48_000)
            .with_stage(StageKind::Other, u64::MAX, DelaySource::Configured)
            .with_stage(StageKind::JitterBuffer, 1, DelaySource::Configured);
        let expected = LatencyLedgerError::DelayOverflow {
            stage_index: 1,
            stage_kind: StageKind::JitterBuffer,
            accumulated_before: u64::MAX,
            added_samples: 1,
        };
        assert_eq!(overflow_ledger.total_known_samples(), Err(expected.clone()));
        assert_eq!(
            overflow_ledger.budget_deduction(u64::MAX, &[]),
            Err(expected)
        );
        // u64::MAX 本身可表示且恰好够用时剩余 0（checked_sub，不回绕）。
        let max_ledger = LatencyLedger::new(48_000).with_stage(
            StageKind::Other,
            u64::MAX,
            DelaySource::Configured,
        );
        assert_eq!(max_ledger.total_known_samples(), Ok(u64::MAX));
        let deduction = max_ledger
            .budget_deduction(u64::MAX, &[])
            .expect("u64::MAX budget fits exactly");
        assert_eq!(deduction.fixed_delay_samples, u64::MAX);
        assert_eq!(deduction.remaining_for_fir_samples, 0);
        // 负数不是 u64 的合法取值（类型层拒绝）；此处覆盖下溢边界：
        // total < fixed 绝不回绕成巨大剩余。
        let err = max_ledger
            .budget_deduction(u64::MAX - 1, &[])
            .expect_err("one sample short");
        assert_eq!(
            err,
            LatencyLedgerError::InsufficientBudget {
                total_budget_samples: u64::MAX - 1,
                fixed_delay_samples: u64::MAX,
                required_samples: u64::MAX,
            }
        );
        assert_eq!(err.shortfall_samples(), Some(1));
    }

    #[test]
    fn sample_rate_mismatch_is_rejected_without_silent_conversion() {
        let ledger = LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 256, DelaySource::PlanDerived)
            .with_stage_delay(
                StageDelay::new(StageKind::Asrc, 100, DelaySource::Configured)
                    .with_sample_rate(44_100),
            );
        let expected = LatencyLedgerError::SampleRateMismatch {
            stage_index: 1,
            stage_kind: StageKind::Asrc,
            stage_rate_hz: 44_100,
            ledger_rate_hz: 48_000,
        };
        assert_eq!(ledger.total_known_samples(), Err(expected.clone()));
        assert_eq!(ledger.budget_deduction(10_000, &[]), Err(expected));
        // 显式同采样率可以通过；None 按账本采样率口径入账。
        let same_rate = LatencyLedger::new(48_000)
            .with_stage_delay(
                StageDelay::new(StageKind::Asrc, 100, DelaySource::Configured)
                    .with_sample_rate(48_000),
            )
            .with_stage(StageKind::Other, 7, DelaySource::Measured);
        assert_eq!(same_rate.total_known_samples(), Ok(107));
        // 被排除项不参与扣减/算术，因此不做采样率校验；Unknown 仍 fail-closed。
        let excluded = LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 256, DelaySource::PlanDerived)
            .with_stage_delay(
                StageDelay::new(StageKind::HfTargetFir, 100, DelaySource::ConfigDerived)
                    .with_sample_rate(96_000),
            );
        let deduction = excluded
            .budget_deduction(10_000, &[StageKind::HfTargetFir])
            .expect("excluded stage is caller's arithmetic");
        assert_eq!(deduction.fixed_delay_samples, 256);
        assert_eq!(deduction.remaining_for_fir_samples, 9_744);
        // 零采样率账本非法。
        let zero_rate =
            LatencyLedger::new(0).with_stage(StageKind::Other, 1, DelaySource::Configured);
        assert_eq!(
            zero_rate.total_known_samples(),
            Err(LatencyLedgerError::InvalidSampleRate { sample_rate_hz: 0 })
        );
        assert_eq!(
            zero_rate.budget_deduction(10, &[]),
            Err(LatencyLedgerError::InvalidSampleRate { sample_rate_hz: 0 })
        );
    }

    #[test]
    fn stage_identifiers_and_error_display_are_stable() {
        assert_eq!(StageKind::ALL.len(), 11);
        let mut seen = Vec::new();
        for kind in StageKind::ALL {
            let token = kind.as_str();
            assert!(!token.is_empty());
            assert!(token.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'));
            assert!(!seen.contains(&token), "duplicate token {token}");
            seen.push(token);
            assert_eq!(kind.to_string(), token);
        }
        assert_eq!(StageKind::HfTargetFir.as_str(), "hf_target_fir");
        assert_eq!(StageKind::ResamplerSide.as_str(), "resampler_side");
        assert_eq!(DelaySource::PlanDerived.as_str(), "plan_derived");
        assert_eq!(DelaySource::ConfigDerived.as_str(), "config_derived");
        assert_eq!(DelaySource::Measured.as_str(), "measured");
        assert_eq!(DelaySource::Configured.as_str(), "configured");
        assert_eq!(DelaySource::Unknown.as_str(), "unknown");

        let err = LatencyLedgerError::InsufficientBudget {
            total_budget_samples: 10,
            fixed_delay_samples: 20,
            required_samples: 20,
        };
        let text = err.to_string();
        assert!(text.contains("10"));
        assert!(text.contains("20"));
        assert!(text.contains("requires at least 20"));
        assert_eq!(err.shortfall_samples(), Some(10));
        let mismatch = LatencyLedgerError::InvalidSampleRate { sample_rate_hz: 0 };
        assert!(mismatch.to_string().contains("0 Hz"));
        assert_eq!(mismatch.shortfall_samples(), None);
    }

    #[test]
    fn json_export_is_stable_and_escapes_labels() {
        let ledger = LatencyLedger::new(48_000)
            .with_stage(StageKind::Crossover, 256, DelaySource::PlanDerived)
            .with_stage_delay(
                StageDelay::new(StageKind::Other, 7, DelaySource::Measured)
                    .with_sample_rate(48_000)
                    .with_label("path \"x\"\\line\n\u{1}"),
            );
        assert_eq!(
            ledger.to_json(),
            concat!(
                "{\"sample_rate_hz\":48000,\"stages\":[",
                "{\"kind\":\"crossover\",\"samples\":256,\"source\":\"plan_derived\",\"sample_rate_hz\":48000,\"label\":null},",
                "{\"kind\":\"other\",\"samples\":7,\"source\":\"measured\",\"sample_rate_hz\":48000,\"label\":\"path \\\"x\\\"\\\\line\\n\\u0001\"}",
                "]}"
            )
        );
        let deduction = ledger.budget_deduction(1_000, &[]).expect("budget fits");
        assert_eq!(
            deduction.to_json(),
            concat!(
                "{\"sample_rate_hz\":48000,\"total_budget_samples\":1000,\"fixed_delay_samples\":263,",
                "\"remaining_for_fir_samples\":737,\"stages\":[",
                "{\"kind\":\"crossover\",\"samples\":256,\"source\":\"plan_derived\",\"sample_rate_hz\":48000,\"label\":null},",
                "{\"kind\":\"other\",\"samples\":7,\"source\":\"measured\",\"sample_rate_hz\":48000,\"label\":\"path \\\"x\\\"\\\\line\\n\\u0001\"}",
                "]}"
            )
        );
    }
}
