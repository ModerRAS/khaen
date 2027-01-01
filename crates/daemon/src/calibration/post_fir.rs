//! 设计核输出 → 每 lane 质量门/回退决策 → `FirLaneDesign`（求解/离线产出方 → 拼装桥）。
//!
//! 背景：daemon 的消费侧已经闭环——校准产物可选 `fir_lanes`（`57c87d8`）、合并 apply/重放/
//! GET 延迟（`57c87d8`）、产物拼装桥 `attach_fir_lanes_to_artifact`（`230ee86`）。本模块补上
//! 拼装桥之前那一步：把 `khaen_designer::mixed_phase::design_mixed_phase` 的逐 lane 结果按**每 lane 门策略**
//! 变成 `FirLaneDesign`，没过门的 lane 明确省略（由拼装桥写 δ@D 占位）。
//!
//! 为什么这样切：
//! - 设计核（designer）不知道 lane/ABI；拼装桥（model_artifact）不知道质量门。
//!   本模块是两者之间唯一的口径转换点：`accepted && passed` + taps 对齐 + f32 有限才出 FIR；
//!   其余省略并保留诊断（门失败项/设计错误码），由拼装桥统一补 δ@D——**不在这里再写一份 δ**。
//! - 被否掉的备选：①「任一路门失败 → 整 plan 拒收」会让一个临界通道（1/3 oct 的 ch1/ch3/ch4）
//!   挡住全部通道，与已离线验证的 per-lane 回退相反；② 在 attach 里重跑设计/判门会把算法依赖
//!   带进纯 JSON 拼装层；③ 静默把失败 lane 当通过会把未验证的滤波器挂上喇叭。
//! - 参数/目标错误（`E_T403_SPEC`/`E_T403_TARGET`）是配置错误，直接 `Err`（fail-closed）；
//!   单 lane 的 IR 为空/非有限、设计报 `E_FIR_*`、门失败都是该 lane 的 `Fallback*`，不阻断其它 lane。
//! - **本模块不做文件 I/O、不读工程、不写产物、不触发 apply、不碰设备**；求解 job 仍没有调用它
//!   （语义路线/分辨率/最低频率/延迟仍待用户拍板，见 `HANDOFF/20261216-khaen-t403-decision/DECISION-BRIEF.md`）。
//!   生产默认仍 v3；接求解 job/离线 CLI 是下一步。
//! - 哪些 lane 作为输入由调用方决定：建议 **sub（lane 7）不进 FIR**（平直目标失配，45–200 Hz 长
//!   taps 不可行）；调用方不传 lane7 时，拼装桥自动写 δ@D 占位。本模块不会擅自过滤/增删 lane。
//!
//! 违背信号：任何 lane 在 `accepted/passed=false` 时仍出现在 `fir` 里；失败 lane 被编造成通过；
//! 拼装桥之外再写一份 δ@D；或本模块偷偷决定/写死路线参数。

use khaen_core::plan::{LaneFir, PostFirSection, MAX_POST_FIR_TAPS};
use khaen_designer::mixed_phase::{
    design_mixed_phase, find_peak, MixedPhaseError, MixedPhaseSpec, PhasePolicy, TargetPoint,
};

use super::model_artifact::FirLaneDesign;

/// 一条 lane 的设计输入（measured IR 已是 f32 量化后的采样，目标为该 lane 的幅度目标点）。
#[derive(Clone, Copy, Debug)]
pub struct PostFirLaneInput<'a> {
    /// 矩阵输出 lane 下标（= 校准通道的 DAC 序号）。
    pub lane: u16,
    /// 该 lane 的实测 IR（f32 little-endian 读出的样本）。
    pub ir: &'a [f32],
    /// 该 lane 的幅度目标点（Hz、dB；1 kHz 归零由设计核完成）。
    pub target: &'a [TargetPoint],
    /// 设计参数（taps/band/D/平滑/boost/cut/phase policy/limits）。
    pub spec: &'a MixedPhaseSpec,
}

/// 单 lane 结果：是否产出 FIR；未产出时为什么（门失败 vs 设计错误）。
#[derive(Clone, Debug, PartialEq)]
pub enum PostFirLaneStatus {
    /// `accepted && passed`：`fir` 为 Some（f32 系数，长度 = spec.taps）。
    Applied,
    /// 设计成功但质量门未全过：`fir=None`（由拼装桥写 δ@D 占位），诊断字段保留。
    FallbackGate,
    /// 该 lane 的设计/IR 无效或设计核报错：`fir=None`，`error_code` 指出原因。
    FallbackDesignError,
}

impl PostFirLaneStatus {
    /// 稳定字符串标签（报告/JSON 用）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::FallbackGate => "fallback_gate",
            Self::FallbackDesignError => "fallback_design_error",
        }
    }
}

/// 一条 lane 的设计结论与诊断（不带任何派生延迟样本；D 由拼装桥统一声明）。
#[derive(Clone, Debug, PartialEq)]
pub struct PostFirLaneOutcome {
    /// 该 lane。
    pub lane: u16,
    /// 决策。
    pub status: PostFirLaneStatus,
    /// 仅 `Applied` 时有值。
    pub fir: Option<FirLaneDesign>,
    /// 设计核是否接受（设计错误/IR 无效时为 None）。
    pub accepted: Option<bool>,
    /// 设计核验证是否通过（设计错误/IR 无效时为 None）。
    pub passed: Option<bool>,
    /// 对校正目标的最大幅度误差（dB）。
    pub max_mag_error_db: Option<f64>,
    /// 对校正目标的最大相位误差（deg）。
    pub max_phase_error_deg: Option<f64>,
    /// 预测（对原始目标）带内幅度 RMS 残差（dB）。
    pub predicted_band_mag_rms_db: Option<f64>,
    /// 预测（对原始目标）带内相位 RMS 残差（deg）。
    pub predicted_band_phase_rms_deg: Option<f64>,
    /// 质量门失败项（原样来自设计核）。
    pub failures: Vec<String>,
    /// 设计错误码（仅 `FallbackDesignError`）。
    pub error_code: Option<String>,
    /// 设计错误说明（仅 `FallbackDesignError`）。
    pub error_message: Option<String>,
}

/// 顶层配置错误（不是某条 lane 的可回退问题）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostFirError {
    /// 同一 lane 在输入中出现多次（配置错误，无法知道用哪条）。
    DuplicateLane(u16),
    /// 参数/目标点本身非法（`E_T403_SPEC` / `E_T403_TARGET` / 目标导入失败）。
    InvalidConfig {
        /// 出错的 lane（便于定位是哪个输入）。
        lane: u16,
        /// 稳定错误码（如 `E_T403_SPEC`）。
        code: String,
        /// 原说明。
        message: String,
    },
    /// 输出装配问题（D/lanes 越界、Applied 却缺 FIR、或非 Applied 却带 FIR 等内部不一致）。
    InvalidLayout(String),
}

impl std::fmt::Display for PostFirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateLane(lane) => {
                write!(
                    f,
                    "lane {lane} appears more than once in the post-FIR lane inputs"
                )
            }
            Self::InvalidConfig {
                lane,
                code,
                message,
            } => {
                write!(
                    f,
                    "lane {lane} has invalid post-FIR lane configuration ({code}): {message}"
                )
            }
            Self::InvalidLayout(message) => write!(f, "{message}"),
        }
    }
}

impl PostFirError {
    /// 稳定错误码：配置错误保留设计核的码；内部装配错误给稳定兜底码。
    pub fn code(&self) -> &str {
        match self {
            Self::DuplicateLane(_) => "E_SOLVE_FIR_LANE",
            Self::InvalidConfig { code, .. } => code.as_str(),
            Self::InvalidLayout(_) => "E_SOLVE_FIR",
        }
    }
}

impl std::error::Error for PostFirError {}

/// ABI v4 `phase_family`：0=zero/linear、1=budget/mixed（2=minimum、3=other 不由此设计核产出）。
pub fn post_fir_phase_family(policy: PhasePolicy) -> u8 {
    match policy {
        PhasePolicy::Zero => 0,
        PhasePolicy::Budget { .. } => 1,
        PhasePolicy::MinPhase => 2,
    }
}

/// 跑一条 lane 的设计并按门决策；配置错误返回 `Err`，其余问题按 lane 回退。
pub fn design_post_fir_lane(
    input: &PostFirLaneInput<'_>,
) -> Result<PostFirLaneOutcome, PostFirError> {
    // 参数/目标错误是共享配置问题：先统一 fatal（不把配置错误伪装成单 lane 失败）。
    if let Err(error) = input.spec.validate() {
        return Err(config_error(input.lane, error));
    }
    let config_failure = |error: MixedPhaseError| -> Result<PostFirLaneOutcome, PostFirError> {
        match error {
            MixedPhaseError::InvalidSpec(_)
            | MixedPhaseError::InvalidTarget(_)
            | MixedPhaseError::TargetImport { .. } => Err(config_error(input.lane, error)),
            other @ MixedPhaseError::Design { .. } => Ok(PostFirLaneOutcome {
                lane: input.lane,
                status: PostFirLaneStatus::FallbackDesignError,
                fir: None,
                accepted: None,
                passed: None,
                max_mag_error_db: None,
                max_phase_error_deg: None,
                predicted_band_mag_rms_db: None,
                predicted_band_phase_rms_deg: None,
                failures: Vec::new(),
                error_code: Some(other.code().to_string()),
                error_message: Some(other.message().to_string()),
            }),
        }
    };
    if input.ir.is_empty() {
        return Ok(design_error_outcome(
            input.lane,
            "E_T403_IR_EMPTY",
            "the measured IR is empty: there is nothing to design a FIR from",
        ));
    }
    if input.ir.iter().any(|value| !value.is_finite()) {
        return Ok(design_error_outcome(
            input.lane,
            "E_T403_IR_NONFINITE",
            "the measured IR contains a non-finite sample (NaN/Inf): refusing to design from it",
        ));
    }
    if input.ir.iter().all(|&value| value == 0.0) {
        // An all-zero IR has no measured signal; designing from it would fit a flat gain to
        // silence and "correct" a dead lane. Treat it as a per-lane design error instead.
        return Ok(design_error_outcome(
            input.lane,
            "E_T403_IR_ZERO",
            "the measured IR is all zeros (no signal): refusing to design a FIR from silence",
        ));
    }
    let ir: Vec<f64> = input.ir.iter().map(|&value| f64::from(value)).collect();
    let peak = find_peak(&ir);
    let design = match design_mixed_phase(&ir, peak, input.target, input.spec) {
        Ok(design) => design,
        Err(error) => return config_failure(error),
    };
    let gate_passed = design.accepted && design.passed;
    let mut failures = design.failures.clone();
    if !gate_passed && failures.is_empty() {
        failures.push(format!(
            "designer gate did not accept this lane (accepted={}, passed={})",
            design.accepted, design.passed
        ));
    }
    let mut outcome = PostFirLaneOutcome {
        lane: input.lane,
        status: PostFirLaneStatus::FallbackGate,
        fir: None,
        accepted: Some(design.accepted),
        passed: Some(design.passed),
        max_mag_error_db: Some(design.max_mag_error_db),
        max_phase_error_deg: design.max_phase_error_deg,
        predicted_band_mag_rms_db: Some(design.predicted.band_mag_rms_db),
        predicted_band_phase_rms_deg: Some(design.predicted.band_phase_rms_deg),
        failures,
        error_code: None,
        error_message: None,
    };
    if !gate_passed {
        return Ok(outcome);
    }
    if design.coeffs.len() != input.spec.taps {
        outcome.status = PostFirLaneStatus::FallbackDesignError;
        outcome.error_code = Some("E_T403_TAPS_MISMATCH".to_string());
        outcome.error_message = Some(format!(
            "the design returned {} taps but the spec asked for {}",
            design.coeffs.len(),
            input.spec.taps
        ));
        return Ok(outcome);
    }
    let coeffs: Vec<f32> = design.coeffs.iter().map(|&value| value as f32).collect();
    if let Some((tap, value)) = coeffs
        .iter()
        .enumerate()
        .find(|(_, value)| !value.is_finite())
    {
        outcome.status = PostFirLaneStatus::FallbackDesignError;
        outcome.error_code = Some("E_T403_COEFF_F32".to_string());
        outcome.error_message = Some(format!(
            "the f64 coefficients do not fit finite f32 at tap {tap} ({value} is not finite): refusing to silently truncate or wrap"
        ));
        return Ok(outcome);
    }
    outcome.status = PostFirLaneStatus::Applied;
    outcome.fir = Some(FirLaneDesign {
        lane: input.lane,
        phase_family: post_fir_phase_family(input.spec.phase_policy),
        coeffs,
    });
    Ok(outcome)
}

fn config_error(lane: u16, error: MixedPhaseError) -> PostFirError {
    PostFirError::InvalidConfig {
        lane,
        code: error.code().to_string(),
        message: error.message().to_string(),
    }
}

fn design_error_outcome(lane: u16, code: &str, message: &str) -> PostFirLaneOutcome {
    PostFirLaneOutcome {
        lane,
        status: PostFirLaneStatus::FallbackDesignError,
        fir: None,
        accepted: None,
        passed: None,
        max_mag_error_db: None,
        max_phase_error_deg: None,
        predicted_band_mag_rms_db: None,
        predicted_band_phase_rms_deg: None,
        failures: Vec::new(),
        error_code: Some(code.to_string()),
        error_message: Some(message.to_string()),
    }
}

/// 对一组 lane 逐一跑设计并按 per-lane 门策略决策；重复 lane 或非法配置 fatal，单 lane 失败回退。
pub fn design_post_fir_lanes(
    inputs: &[PostFirLaneInput<'_>],
) -> Result<Vec<PostFirLaneOutcome>, PostFirError> {
    let mut seen = std::collections::BTreeSet::new();
    for input in inputs {
        if !seen.insert(input.lane) {
            return Err(PostFirError::DuplicateLane(input.lane));
        }
    }
    let mut outcomes = Vec::with_capacity(inputs.len());
    for input in inputs {
        outcomes.push(design_post_fir_lane(input)?);
    }
    Ok(outcomes)
}

/// 把逐 lane 决策变成 ABI v4 `PostFirSection`：Applied lane 用设计系数；其余 lane 一律写
/// 纯延迟 δ@D（`taps = D + 1`、`coeff[D] = 1.0`、`phase_family = 0`）。这与拼装桥
/// `attach_fir_lanes_to_artifact` 的 δ 形状逐字节一致（同一 D / 同一 f32 字节序）。
///
/// `outcomes` 只包含本次要求设计的 lane；未出现的 lane（没要求设计/未校准/按策略排除的 sub 等）
/// 同样填 δ@D。`lanes` 是方案的矩阵/输出 lane 数（真实基线是 22，不是 7）。
pub fn post_fir_section_from_outcomes(
    lanes: u16,
    latency_samples: u32,
    outcomes: &[PostFirLaneOutcome],
) -> Result<PostFirSection, PostFirError> {
    let invalid = |message: String| PostFirError::InvalidLayout(message);
    if lanes == 0 {
        return Err(invalid(
            "lanes must be >= 1: a post_fir section needs one entry per matrix lane".to_string(),
        ));
    }
    if latency_samples as usize >= MAX_POST_FIR_TAPS as usize {
        return Err(invalid(format!(
            "latency_samples {latency_samples} is too large: delta@D needs D + 1 <= {MAX_POST_FIR_TAPS} taps"
        )));
    }
    let mut by_lane: std::collections::BTreeMap<u16, &PostFirLaneOutcome> =
        std::collections::BTreeMap::new();
    for outcome in outcomes {
        if outcome.lane >= lanes {
            return Err(invalid(format!(
                "outcome lane {} is outside the {lanes} plan lane(s)",
                outcome.lane
            )));
        }
        if by_lane.insert(outcome.lane, outcome).is_some() {
            return Err(invalid(format!(
                "lane {} appears more than once in the post-FIR outcomes",
                outcome.lane
            )));
        }
        if matches!(outcome.status, PostFirLaneStatus::Applied) != outcome.fir.is_some() {
            return Err(invalid(format!(
                "lane {} has status {:?} but fir {} present: an applied lane needs FIR and a fallback lane must not carry one",
                outcome.lane,
                outcome.status,
                if outcome.fir.is_some() { "is" } else { "is not" }
            )));
        }
    }
    let mut entries = Vec::with_capacity(usize::from(lanes));
    for lane in 0..lanes {
        let (phase_family, coeffs) =
            match by_lane.get(&lane).and_then(|outcome| outcome.fir.as_ref()) {
                Some(fir) => (fir.phase_family, fir.coeffs.clone()),
                None => {
                    let mut delta = vec![0.0f32; latency_samples as usize + 1];
                    delta[latency_samples as usize] = 1.0;
                    (0, delta)
                }
            };
        if coeffs.is_empty() || coeffs.len() > MAX_POST_FIR_TAPS as usize {
            return Err(invalid(format!(
                "lane {lane} has {} taps, allowed 1..={MAX_POST_FIR_TAPS}",
                coeffs.len()
            )));
        }
        if phase_family > 3 {
            return Err(invalid(format!(
                "lane {lane} phase_family {phase_family} is not in 0..=3"
            )));
        }
        if let Some((tap, value)) = coeffs
            .iter()
            .enumerate()
            .find(|(_, value)| !value.is_finite())
        {
            return Err(invalid(format!(
                "lane {lane} coeffs[{tap}] is not finite: {value}"
            )));
        }
        let peak = khaen_core::plan::fir_peak_index(&coeffs);
        if peak < latency_samples as usize {
            return Err(invalid(format!(
                "lane {lane} peaks at {peak}, earlier than the declared latency_samples {latency_samples}: refusing to emit an early FIR"
            )));
        }
        entries.push(LaneFir {
            lane,
            phase_family,
            coeffs,
        });
    }
    Ok(PostFirSection {
        lanes,
        latency_samples,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat() -> Vec<TargetPoint> {
        vec![TargetPoint::new(20.0, 0.0), TargetPoint::new(20_000.0, 0.0)]
    }

    fn impulse(peak: usize, len: usize) -> Vec<f32> {
        let mut ir = vec![0.0f32; len];
        ir[peak] = 1.0;
        ir
    }

    #[test]
    fn accepted_lane_becomes_a_f32_fir_design() {
        let ir = impulse(32, 64);
        let target = flat();
        let spec = MixedPhaseSpec::new(256, [500.0, 8000.0], 64);
        let outcome = design_post_fir_lane(&PostFirLaneInput {
            lane: 5,
            ir: &ir,
            target: &target,
            spec: &spec,
        })
        .expect("config is valid");
        assert_eq!(
            outcome.status,
            PostFirLaneStatus::Applied,
            "{:?}",
            outcome.failures
        );
        assert_eq!(outcome.accepted, Some(true));
        assert_eq!(outcome.passed, Some(true));
        assert!(outcome.failures.is_empty());
        let fir = outcome
            .fir
            .expect("accepted+passed lane must carry a FirLaneDesign");
        assert_eq!(fir.lane, 5);
        assert_eq!(fir.phase_family, 0, "zero policy is ABI phase_family 0");
        assert_eq!(fir.coeffs.len(), 256);
        assert!(fir.coeffs.iter().all(|v| v.is_finite()));
        let peak = fir
            .coeffs
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().partial_cmp(&b.abs()).unwrap())
            .unwrap()
            .0;
        assert_eq!(peak, 64, "the designed FIR peaks at the declared D");
    }

    #[test]
    fn gate_failure_falls_back_without_a_fir_and_keeps_diagnostics() {
        let ir = impulse(32, 64);
        let target = flat();
        let mut spec = MixedPhaseSpec::new(256, [500.0, 8000.0], 64);
        spec.limits = Some((0.0001, 0.0001, 0.0001));
        let outcome = design_post_fir_lane(&PostFirLaneInput {
            lane: 2,
            ir: &ir,
            target: &target,
            spec: &spec,
        })
        .expect("gate failure is a lane fallback, not a config error");
        assert_eq!(outcome.status, PostFirLaneStatus::FallbackGate);
        assert!(
            outcome.fir.is_none(),
            "a failed gate must never return FIR coefficients"
        );
        assert_eq!(outcome.accepted, Some(false));
        assert_eq!(outcome.passed, Some(false));
        assert!(!outcome.failures.is_empty());
        assert!(outcome.max_mag_error_db.is_some());
        assert!(outcome.error_code.is_none());
    }

    #[test]
    fn empty_and_nonfinite_ir_are_lane_fallbacks_not_a_whole_plan_failure() {
        let target = flat();
        let spec = MixedPhaseSpec::new(256, [500.0, 8000.0], 64);
        let empty = design_post_fir_lane(&PostFirLaneInput {
            lane: 1,
            ir: &[],
            target: &target,
            spec: &spec,
        })
        .expect("empty IR is per-lane fallback");
        assert_eq!(empty.status, PostFirLaneStatus::FallbackDesignError);
        assert_eq!(empty.error_code.as_deref(), Some("E_T403_IR_EMPTY"));
        assert!(empty.fir.is_none());
        let nan_ir = [0.0f32, f32::NAN, 1.0];
        let nan = design_post_fir_lane(&PostFirLaneInput {
            lane: 3,
            ir: &nan_ir,
            target: &target,
            spec: &spec,
        })
        .expect("non-finite IR is per-lane fallback");
        assert_eq!(nan.error_code.as_deref(), Some("E_T403_IR_NONFINITE"));
        assert!(nan.fir.is_none());
    }

    #[test]
    fn duplicate_lanes_and_invalid_spec_are_fatal_config_errors() {
        let ir = impulse(32, 64);
        let target = flat();
        let spec = MixedPhaseSpec::new(256, [500.0, 8000.0], 64);
        let duplicate = design_post_fir_lanes(&[
            PostFirLaneInput {
                lane: 4,
                ir: &ir,
                target: &target,
                spec: &spec,
            },
            PostFirLaneInput {
                lane: 4,
                ir: &ir,
                target: &target,
                spec: &spec,
            },
        ]);
        assert_eq!(duplicate, Err(PostFirError::DuplicateLane(4)));
        let bad = MixedPhaseSpec::new(256, [8000.0, 500.0], 64);
        let error = design_post_fir_lane(&PostFirLaneInput {
            lane: 0,
            ir: &ir,
            target: &target,
            spec: &bad,
        });
        match error {
            Err(PostFirError::InvalidConfig { code, .. }) => assert_eq!(code, "E_T403_SPEC"),
            other => panic!("expected fatal E_T403_SPEC, got {other:?}"),
        }
    }

    #[test]
    fn mixed_lanes_keep_only_accepted_designs_and_budget_maps_to_phase_family_one() {
        let good = impulse(32, 64);
        let bad = vec![0.0f32; 64];
        let target = flat();
        let spec = MixedPhaseSpec::new(256, [500.0, 8000.0], 64);
        let outcomes = design_post_fir_lanes(&[
            PostFirLaneInput {
                lane: 0,
                ir: &good,
                target: &target,
                spec: &spec,
            },
            PostFirLaneInput {
                lane: 1,
                ir: &bad,
                target: &target,
                spec: &spec,
            },
            PostFirLaneInput {
                lane: 7,
                ir: &good,
                target: &target,
                spec: &spec,
            },
        ])
        .expect("valid config");
        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcomes[0].status, PostFirLaneStatus::Applied);
        assert!(
            outcomes[1].fir.is_none(),
            "all-zero IR must not produce FIR"
        );
        assert_eq!(outcomes[1].status, PostFirLaneStatus::FallbackDesignError);
        assert_eq!(outcomes[1].error_code.as_deref(), Some("E_T403_IR_ZERO"));
        assert_eq!(outcomes[2].status, PostFirLaneStatus::Applied);
        assert_eq!(outcomes[2].fir.as_ref().unwrap().lane, 7);
        let budget = MixedPhaseSpec::new(256, [500.0, 8000.0], 64).with_budget(0.5, None);
        assert_eq!(post_fir_phase_family(budget.phase_policy), 1);
        let minphase = MixedPhaseSpec::new(256, [500.0, 8000.0], 64).with_min_phase();
        assert_eq!(post_fir_phase_family(minphase.phase_policy), 2);
        // Budget with an impulse should remain accepted; its phase_family must be 1.
        let outcome = design_post_fir_lane(&PostFirLaneInput {
            lane: 0,
            ir: &good,
            target: &target,
            spec: &budget,
        })
        .expect("valid budget spec");
        if outcome.status == PostFirLaneStatus::Applied {
            assert_eq!(outcome.fir.unwrap().phase_family, 1);
        }
    }

    /// Real-data replay (default ignored): measured IRs of full-1215-1004 + target_flat.csv
    /// through the 1/3 oct 500-16k D=480 gate => applied lanes must be exactly 0/2/5.
    ///
    /// `KHAEN_MEASURED_REPLAY_IR_DIR=<.../analysis/ir>`  `KHAEN_MEASURED_REPLAY_TARGET=<.../target_flat.csv>`
    #[test]
    #[ignore = "real-data measured gate replay: set KHAEN_MEASURED_REPLAY_IR_DIR and KHAEN_MEASURED_REPLAY_TARGET"]
    fn replay_project_irs_through_gate_match_the_measured_gate_table() {
        let dir = std::path::PathBuf::from(
            std::env::var("KHAEN_MEASURED_REPLAY_IR_DIR")
                .expect("set KHAEN_MEASURED_REPLAY_IR_DIR to <project>/analysis/ir"),
        );
        let target_path = std::env::var("KHAEN_MEASURED_REPLAY_TARGET")
            .expect("set KHAEN_MEASURED_REPLAY_TARGET to the flat target CSV");
        let target_text = std::fs::read_to_string(&target_path).expect("read target CSV");
        let mut target: Vec<TargetPoint> = Vec::new();
        for (index, line) in target_text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || (index == 0 && line.starts_with("freq"))
            {
                continue;
            }
            let (freq, mag) = line
                .split_once(',')
                .expect("target CSV row must be freq,mag");
            target.push(TargetPoint::new(
                freq.trim().parse().expect("target freq"),
                mag.trim().parse().expect("target mag"),
            ));
        }
        assert!(target.len() >= 2, "target curve needs at least two points");
        let mut storage: Vec<(u16, Vec<f32>)> = Vec::new();
        for lane in [0u16, 1, 2, 3, 4, 5, 7] {
            let bytes = std::fs::read(dir.join(format!("ch{lane}.f32")))
                .unwrap_or_else(|error| panic!("read ch{lane}.f32: {error}"));
            let (samples, remainder) = bytes.as_chunks::<4>();
            assert!(
                remainder.is_empty(),
                "ch{lane}.f32 is not whole f32 samples"
            );
            let ir: Vec<f32> = samples
                .iter()
                .map(|chunk| f32::from_le_bytes(*chunk))
                .collect();
            storage.push((lane, ir));
        }
        let mut spec = MixedPhaseSpec::new(2048, [500.0, 16_000.0], 480);
        // The gate table was produced by the CLI with `--smooth-oct 0.333` (three decimals), not 1/3 exact.
        spec.smooth_oct = 0.333;
        spec.eval_smooth_oct = 0.333;
        let inputs: Vec<PostFirLaneInput<'_>> = storage
            .iter()
            .map(|(lane, ir)| PostFirLaneInput {
                lane: *lane,
                ir,
                target: &target,
                spec: &spec,
            })
            .collect();
        let outcomes = design_post_fir_lanes(&inputs).expect("valid post-FIR lane configuration");
        let applied: Vec<u16> = outcomes
            .iter()
            .filter(|outcome| outcome.status == PostFirLaneStatus::Applied)
            .map(|outcome| outcome.lane)
            .collect();
        // Gate table (flat target, 1/3 oct 500-16k, D=480): main channels 0/2/5 pass,
        // 1/3/4 fail; ch7 passes the flat-target gate too (4/7 strict pass), but the policy
        // recommends keeping the sub out of FIR — the caller decides whether lane 7 is given
        // as an input at all (omitted lanes are filled with delta@D by the attach bridge).
        assert_eq!(
            applied,
            vec![0, 2, 5, 7],
            "gate table: 0/2/5 and ch7 pass 1 dB / 5 deg; 1/3/4 fail"
        );
        for lane in [1u16, 3, 4] {
            let outcome = outcomes
                .iter()
                .find(|outcome| outcome.lane == lane)
                .expect("lane outcome");
            assert_eq!(
                outcome.status,
                PostFirLaneStatus::FallbackGate,
                "lane {lane}"
            );
            assert!(
                outcome.fir.is_none(),
                "failed lane {lane} must not produce FIR"
            );
            assert_eq!(outcome.accepted, Some(false), "lane {lane}");
        }
        for (lane, want_mag, want_phase) in [
            (0u16, 0.5795, 3.6606),
            (2, 0.4031, 2.681),
            (5, 0.6515, 3.648),
        ] {
            let outcome = outcomes
                .iter()
                .find(|outcome| outcome.lane == lane)
                .expect("lane outcome");
            let mag = outcome.max_mag_error_db.expect("max mag error recorded");
            let phase = outcome
                .max_phase_error_deg
                .expect("max phase error recorded");
            assert!(
                (mag - want_mag).abs() < 0.001,
                "lane {lane} maxM {mag} vs {want_mag}"
            );
            assert!(
                (phase - want_phase).abs() < 0.01,
                "lane {lane} maxP {phase} vs {want_phase}"
            );
            let fir = outcome.fir.as_ref().expect("applied lane has FIR");
            assert_eq!(fir.coeffs.len(), 2048);
            let peak = fir
                .coeffs
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.abs().partial_cmp(&b.abs()).unwrap())
                .map(|(index, _)| index)
                .unwrap();
            assert_eq!(peak, 480, "lane {lane} FIR peaks at declared D");
            eprintln!(
                "lane {lane}: maxM={mag:.4} dB maxP={phase:.4} deg taps={}",
                fir.coeffs.len()
            );
        }
        let sub = outcomes
            .iter()
            .find(|outcome| outcome.lane == 7)
            .expect("lane 7 outcome");
        assert_eq!(sub.status, PostFirLaneStatus::Applied);
        assert!(
            sub.fir.is_some(),
            "ch7 passes the flat-target gate; the per-lane post-FIR policy may omit it"
        );
    }

    #[test]
    fn post_fir_section_keeps_applied_fir_and_fills_every_other_lane_with_delta_at_d() {
        let spec = MixedPhaseSpec::new(64, [500.0, 8000.0], 32);
        let ir = impulse(32, 64);
        let target = flat();
        let applied = design_post_fir_lane(&PostFirLaneInput {
            lane: 0,
            ir: &ir,
            target: &target,
            spec: &spec,
        })
        .expect("applied design");
        let mut fallback = applied.clone();
        fallback.lane = 1;
        fallback.status = PostFirLaneStatus::FallbackGate;
        fallback.fir = None;
        let section =
            post_fir_section_from_outcomes(4, 32, &[applied.clone(), fallback]).expect("section");
        assert_eq!(section.lanes, 4);
        assert_eq!(section.latency_samples, 32);
        assert_eq!(section.entries.len(), 4);
        for (index, entry) in section.entries.iter().enumerate() {
            assert_eq!(entry.lane, index as u16);
        }
        assert_eq!(section.entries[0].coeffs, applied.fir.expect("fir").coeffs);
        for lane in [1usize, 2, 3] {
            let delta = &section.entries[lane];
            assert_eq!(delta.phase_family, 0);
            assert_eq!(delta.coeffs.len(), 33);
            assert_eq!(delta.coeffs[32], 1.0);
            assert!((0..32).all(|tap| delta.coeffs[tap] == 0.0));
            assert_eq!(delta.peak_index(), 32);
        }
    }

    #[test]
    fn post_fir_section_rejects_inconsistent_outcomes_and_oversized_d() {
        let spec = MixedPhaseSpec::new(64, [500.0, 8000.0], 32);
        let ir = impulse(32, 64);
        let target = flat();
        let applied = design_post_fir_lane(&PostFirLaneInput {
            lane: 0,
            ir: &ir,
            target: &target,
            spec: &spec,
        })
        .expect("applied design");
        assert!(matches!(
            post_fir_section_from_outcomes(0, 32, &[]),
            Err(PostFirError::InvalidLayout(_))
        ));
        assert!(matches!(
            post_fir_section_from_outcomes(2, 4096, &[]),
            Err(PostFirError::InvalidLayout(_))
        ));
        let mut missing_fir = applied.clone();
        missing_fir.status = PostFirLaneStatus::FallbackGate;
        assert!(matches!(
            post_fir_section_from_outcomes(2, 32, &[missing_fir]),
            Err(PostFirError::InvalidLayout(_))
        ));
        let mut unexpected_fir = applied.clone();
        unexpected_fir.status = PostFirLaneStatus::FallbackGate;
        assert!(matches!(
            post_fir_section_from_outcomes(2, 32, &[applied.clone(), unexpected_fir]),
            Err(PostFirError::InvalidLayout(_))
        ));
    }
}
