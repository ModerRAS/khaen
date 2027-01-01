//! 校准第 3 步：求解 job（工程测量 + 按组目标曲线 -> 求解结果 + 编译好的方案）。
//!
//! # 为什么（背景）
//!
//! 校准四步的分工（D-037/D-038/D-034）：
//!
//! 1. 测量（crate::calibration::measure_job）：专用工具独占设备，把采集 WAV + 索引 +
//!    sha256 写进 projects/<id>/measurement/，**只录不算**；
//! 2. 分析（crate::calibration::analysis）：daemon 离线反卷积出每通道 IR + 质量门报告，
//!    落 projects/<id>/analysis/；
//! 3. **求解（本模块）**：吃"工程里的测量 + 按组目标曲线"，产出"求解结果 + 编译好的方案"；
//! 4. apply（另一个任务）：把方案交给实时图。本模块**不 apply、不碰设备、不出声**。
//!
//! 旧链路（single_point_rt_host）把 solve 塞在 rt-host 的 cal_solve 里，目标曲线只认内置
//! flat/tilt10 的 sha256（F-15 原文），用户在界面上画的目标进不了求解器。求解器侧已经把门
//! 收窄成"显式声明来源"（TargetSource::UserCurve）；本模块是那条新门在 daemon 侧的接线：
//! **按组**取曲线、**显式**声明用户曲线来源、把拟合结果**编译成可下发的方案字节**并过准入预算。
//!
//! # 输入（job inputs）
//!
//! | 字段 | 类型 | 必填 | 说明 |
//! |---|---|---|---|
//! | project | string | 否 | 工程 id（1..=64 个 ASCII 字母/数字/-/_）；缺省取 KHAEN_CAL_MEASURE_PROJECT，再缺省 default（与测量 job 同一解析） |
//! | group_curves | object {组 id: 曲线 id} | 是 | 至少一条。组 id 必须是当前布局派生出的组（all/front/surround/height/sub/custom）；曲线 id 是 projects/<id>/targets/<id>.json 的内容 sha256 |
//! | stimulus | object | 否 | 本次测量的扫频声明（见 StimulusInput）。请求里**显式给了**的字段永远优先；没给的字段从测量工具回执 projects/<id>/measurement/tool-receipt.json 推导（`pre_seconds` = 回执 `sweep.pre_seconds` + `devices.settle_ms`/1000，见 resolve_stimulus）；回执里也没有的才退回 StimulusSpec::default（48 kHz 口径）并写清原因 |
//! | block_size | integer | 否 | 方案块长（BLOCK_SIZES 成员，缺省 khaen_core::rt::DEFAULT_BLOCK_SIZE） |
//! | channels | integer | 否 | 方案 DAC 宽度（缺省 = 最大被处理通道号 + 1；未处理 lane 恒等直通） |
//!
//! # 产物布局（工程目录，D-038）
//!
//! - projects/<id>/solution/solution.json：求解结果（每通道 PEQ 系数 / 拟合统计 / 输入
//!   sha256 / 方案身份），schema khaen-calibration-solution/v1；
//! - projects/<id>/plan/plan.bin：编译好的方案 ABI v3 字节（路径常量直接取
//!   khaen_calibration::plan_compile::PLAN_ARTIFACT_PATH，不另起第二个约定）；
//! - projects/<id>/manifest.sha256：sha256sum 清单（每行 "<sha256>  <相对工程根路径>"）。
//!   本 job **追加/刷新** solution/ 与 plan/ 的行并复核其余行；measurement/ 的行由测量 job
//!   写，这里只校验不改写。
//!
//! # plan 路径契约（apply 侧读哪个：一次说清）
//!
//! 仓库里并存两套写法（PLAN.md §6 的警告），必须写明各自的归属：
//!
//! | 链路 | plan 字节在哪 | 谁写 | apply 读它吗 |
//! |---|---|---|---|
//! | 旧 single_point_rt_host job | **job 目录** calibration/jobs/job-NNNN/plan/plan.bin | rt-host backend 的 compile stage | 是（旧 backend.apply() 只读 job 目录那一份，本任务不改它） |
//! | 旧 profile 编译（/api/plan 链路） | <state>/calibration/apply-plan.json | 控制面自己的编译链路 | 是（控制面产物，与 job 无关） |
//! | **新链路（本模块）** | **工程目录** projects/<id>/plan/plan.bin | 本模块的 compile stage | **apply 侧应读这个** |
//!
//! 结论：**新的四步链路里，apply 侧读 projects/<id>/plan/plan.bin**（工程根相对路径
//! plan/plan.bin），并用 solution/solution.json 的 plan.sha256 / plan.graph_id / plan.bytes
//! 对账后再两阶段下发。本 job **不**把 plan 复制进 job 的 artifacts 目录（复制会产生"两份
//! 同名字节、哪份是真的"的第二真相）。apply-plan.json 属控制面自己的产物，与本链路无关。
//!
//! # 求解做了什么（每一步都可复算）
//!
//! 1. validate：输入形状 / 工程 id / 组 id / 曲线 id / 块长校验（稳定错误码）；
//! 2. quality_check：跑 analyze_project（与第 2 步同一条函数）——质量门不过就**结构化失败**
//!    （E_SOLVE_QUALITY，消息里带失败的检查名），绝不拿坏数据硬算；
//! 3. solve_g：按组取目标曲线（crate::calibration::targets::read_curve_file 回读校验内容
//!    sha256），在**求解采样率**下重新过 designer 的导入门，再走 khaen_calibration::peq_fit::
//!    fit_peq（target_source = UserCurve）拟合出每通道 RBJ 系数；
//! 4. compile：把拟合出的 khaen_designer::modal_peq::PeqDesign 交给
//!    khaen_calibration::plan_compile::compile_peq_design 编译成 ABI v3 字节（不自己写编码），
//!    再过 khaen_host::admission::admit 的预算准入（不通过就失败并给出一条条理由）；
//! 5. bundle：写 solution/solution.json + plan/plan.bin，封 manifest.sha256。
//!
//! 幂等：solution.json 里**没有任何墙钟时间戳**（时间只来自输入），所以同输入反复求解得到
//! 逐字节相同的 plan.bin / solution.json 与同样的 sha256（可复现、可对账）。
//!
//! # 诚实边界
//!
//! - 只做"设计 -> 方案"：**不 apply、不写设备、不出声**；方案进实时图仍需显式两阶段 apply。
//! - 判定是 **PREDICTED_ONLY**（拟合残差 + 准入预算），不是测量 PASS：没有复测/holdout。
//! - 单点测量：D1/H1 两个"测点"别名同一份测量曲线（测量 job 只测一个麦位）；这一点写进
//!   solution 的 positions 块，不假装有两点。
//! - PeqFitOptions::require_design_quality 置 false：测量链的 design scope 质量报告在
//!   measure-only 链路上还不存在（第 1/2 步没有产它），代之以第 2 步的质量门（门不过会在
//!   solve 之前失败）。这是**声明**而不是静默降级，写进 solution 的 notes。
//! - 目标曲线若不是合法用户曲线（点数/覆盖 20 Hz-20 kHz/相对 1 kHz 的 boost > +3 dB），
//!   求解器以 E_TARGET_CURVE_INVALID 拒收：本模块把该码**原样透传**，不改成别的码、不降级。
//!
//! # 未接线（本任务边界，不是 bug）
//!
//! 这个 job **还不能**通过 POST /api/calibration/jobs 启动：khaen_calibration::job::JobKind
//! 是闭枚举，新增 kind 需要改 crates/calibration/**（本任务写范围之外）。接线只需三步：
//!
//! 1. crates/calibration/src/job.rs：JobKind::CalibrationSolve + as_str()/parse()/plan()，
//!    计划用本模块 SOLVE_JOB_STEPS 的 stage 名（validate -> quality_check -> solve_g ->
//!    compile -> bundle，即 khaen_calibration::job::JobStage 里已有的四个 stage 加 validate）；
//! 2. crates/daemon/src/calibration/service.rs：把 JOB_KIND_CALIBRATION_SOLVE 加进
//!    job_step_names 并给 trait 加 start_solve_job（默认 503 not_wired）；
//! 3. crates/daemon/src/calibration/api.rs：POST /api/calibration/jobs 的 kind 分支解析
//!    SolveJobInputs 并调用服务（**同一路由，不新增端点**，所以 docs/API.md 的端点表不变）。
//!
//! 也就是说：本模块产出的是**可被 backend 直接调用的完整流水线**（solve_project），job
//! 状态机接线是下一步；接线前它只能由测试/后续 backend 显式调用，不会从 REST 被意外触发。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use khaen_calibration::job::sha256_hex;
use khaen_calibration::mic_calibration::{MicResponseCurve, MicResponseSource, SplCalibration};
use khaen_calibration::microfft::{next_pow2_at_least, rfft};
use khaen_calibration::peq_fit::{
    fit_peq, PeqFitOptions, PeqFitRequest, PositionCurve, TargetSource, E_TARGET_CURVE_INVALID,
    REFERENCE_FREQ_HZ,
};
use khaen_calibration::plan_compile::{
    compile_peq_design_with_post_fir, PlanCompileOptions, PLAN_ARTIFACT_PATH,
};
use khaen_calibration::positions::{MultipointPlan, MultipointPosition};
use khaen_core::plan::{PostFirSection, MAX_POST_FIR_TAPS};
use khaen_designer::mixed_phase::{MixedPhaseSpec, PhasePolicy, TargetPoint as DesignTargetPoint};
use khaen_designer::mixed_phase_budget::ChannelRole;
use khaen_designer::modal_peq::{ChannelPeq, CurvePoint, PeqDesign};
use khaen_designer::targets::TargetCurve;
use khaen_host::admission::{admit, AdmissionLimits, DEFAULT_MAX_DAC_CHANNELS};

use crate::audio_profile::model::SpeakerRole;
use crate::calibration::analysis::{
    analyze_project_with_calibration, AnalysisRequest, IrArtifact, QualityThresholds, StimulusSpec,
};
use crate::calibration::budget_design::{
    design_budget_hybrid, validate_runtime_stage_delays_json, BudgetHybridError,
    BudgetHybridRequest, BudgetLaneTarget, BudgetPositionInput, RuntimeStageDelaysInput,
    RuntimeStageDelaysOrigin,
};
use crate::calibration::measure_job::{
    is_valid_project_id, PROJECT_MANIFEST_FILE, PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX,
};
use crate::calibration::measure_tool::TOOL_RECEIPT_FILE;
use crate::calibration::mic::MicProfileStore;
use crate::calibration::post_fir::{
    design_post_fir_lanes, post_fir_section_from_outcomes, PostFirLaneInput, PostFirLaneOutcome,
};
use crate::calibration::solution_bundle::{
    self, BundleManifest, SnapshotDocument, SnapshotFileSet, SnapshotTargets, TargetBinding,
};
use crate::calibration::targets::{
    groups_from_state_dir, is_curve_id, read_curve_file, CurveReadError, GroupsDerivation,
    GROUP_ALL, GROUP_CUSTOM, GROUP_FRONT, GROUP_HEIGHT, GROUP_IDS, GROUP_SUB, GROUP_SURROUND,
    TARGETS_DIR,
};
use crate::model::calibration::FIR_LANES_SCHEMA;

// ---------------------------------------------------------------------------
// 常量（schema / 路径 / 步骤 / 稳定错误码）
// ---------------------------------------------------------------------------

/// 目标 job kind（机器名）。接进 JobKind 之前，它只是本模块声明的事实。
pub const JOB_KIND_CALIBRATION_SOLVE: &str = "calibration_solve";
/// solution 产物 schema。
pub const SOLUTION_SCHEMA: &str = "khaen-calibration-solution/v1";
/// 工程目录内的求解结果子目录。
pub const SOLUTION_DIR: &str = "solution";
/// 工程目录内的求解结果文件名。
pub const SOLUTION_FILE: &str = "solution.json";
/// 工程目录内的方案子目录。
pub const PLAN_DIR: &str = "plan";
/// 工程目录内的方案文件名（与 plan_compile::PLAN_ARTIFACT_PATH 的最后一段同源）。
pub const PLAN_FILE: &str = "plan.bin";
/// 方案文件 schema（ABI v3 的报告口径）。
pub const PLAN_SCHEMA: &str = "khaen-plan/v3";
/// 带 `post_fir` 的 ABI v4 方案报告 schema。
pub const PLAN_SCHEMA_V4: &str = "khaen-plan/v4";
/// 求解结果里 per-lane post FIR 诊断块的 schema。
pub const FIR_SOLUTION_SCHEMA: &str = "khaen-t403-solve-fir/v1";
/// 求解判定：**预测**（拟合残差 + 准入），不是测量 PASS。
pub const VERDICT_PREDICTED_ONLY: &str = "PREDICTED_ONLY";

/// 步骤名：validate（与 JobStage::Validate 同名）。
pub const STAGE_VALIDATE: &str = "validate";
/// 步骤名：quality_check（与 JobStage::QualityCheck 同名）。
pub const STAGE_QUALITY_CHECK: &str = "quality_check";
/// 步骤名：solve_g（与 JobStage::SolveG 同名）。
pub const STAGE_SOLVE_G: &str = "solve_g";
/// 步骤名：compile（与 JobStage::Compile 同名）。
pub const STAGE_COMPILE: &str = "compile";
/// 步骤名：bundle（与 JobStage::Bundle 同名）。
pub const STAGE_BUNDLE: &str = "bundle";

/// 求解 job 的步骤顺序（未来接 JobKind 时用它；与 stage 名逐字一致）。
pub const SOLVE_JOB_STEPS: [&str; 5] = [
    STAGE_VALIDATE,
    STAGE_QUALITY_CHECK,
    STAGE_SOLVE_G,
    STAGE_COMPILE,
    STAGE_BUNDLE,
];

/// 输入非法（形状/组 id/曲线 id/块长/通道数）。
pub const E_SOLVE_INPUT: &str = "E_SOLVE_INPUT";
/// 工程目录不可读/测量索引缺失/工程 id 与测量记录不一致。
pub const E_SOLVE_PROJECT: &str = "E_SOLVE_PROJECT";
/// 测量产物不可信（IR 文件 sha256 与报告不符/格式不对）。
pub const E_SOLVE_MEASUREMENT: &str = "E_SOLVE_MEASUREMENT";
/// 质量门不过（不硬算）。
pub const E_SOLVE_QUALITY: &str = "E_SOLVE_QUALITY";
/// 组 id 不在当前布局里（或布局不可派生）。
pub const E_SOLVE_GROUP_UNKNOWN: &str = "E_SOLVE_GROUP_UNKNOWN";
/// 组有曲线但曲线文件不存在。
pub const E_SOLVE_CURVE_MISSING: &str = "E_SOLVE_CURVE_MISSING";
/// 曲线文件存在但不可信（id/sha256 与内容不符）。
pub const E_SOLVE_CURVE_STORE: &str = "E_SOLVE_CURVE_STORE";
/// 曲线内容的 group 与 group_curves 声明的组不一致。
pub const E_SOLVE_CURVE_GROUP_MISMATCH: &str = "E_SOLVE_CURVE_GROUP_MISMATCH";
/// 没有任何通道能落到曲线（被处理通道为空）。
pub const E_SOLVE_NO_CHANNELS: &str = "E_SOLVE_NO_CHANNELS";
/// PEQ 拟合失败（求解器内部拒绝；目标曲线非法时透传 E_TARGET_CURVE_INVALID）。
pub const E_SOLVE_FIT: &str = "E_SOLVE_FIT";
/// 方案编译失败（plan-builder 拒绝/编码失败）。
pub const E_SOLVE_PLAN: &str = "E_SOLVE_PLAN";
/// 准入拒绝（超预算）。
pub const E_SOLVE_ADMISSION: &str = "E_SOLVE_ADMISSION";
/// manifest 封存失败（清单与磁盘不符/路径非法）。
pub const E_SOLVE_MANIFEST: &str = "E_SOLVE_MANIFEST";
/// 产物写盘失败。
pub const E_SOLVE_IO: &str = "E_SOLVE_IO";

/// 幅度曲线的频率下限（Hz；与 PEQ fit 的下限同口径）。
pub const CURVE_MIN_HZ: f64 = 20.0;
/// 幅度曲线的频率上限（Hz；与 PEQ fit 的上限同口径）。
pub const CURVE_MAX_HZ: f64 = 20_000.0;
/// 幅度曲线的对数频率分辨率（1/48 oct，与 PEQ fit 的拟合网格同量级）。
pub const CURVE_OCTAVE: f64 = 1.0 / 48.0;
/// 单点测量的设计测点名（不再别名 validation 点）。
pub const DESIGN_POSITION: &str = "D1";
/// 历史单点 validation 别名；现仅保留给旧产物/测试引用，单点求解不再声明此点。
pub const HOLD_POSITION: &str = "H1";
/// 麦朝向声明（听音位 session 必须是 90deg，见 MultipointPlan::validate）。
pub const MIC_ORIENTATION: &str = "90deg";
/// 相位基准语义（幅度拟合不消费相位，用 aligned_segment 契约值）。
pub const PHASE_REF: &str = "aligned_segment";

/// per-lane post FIR 设计/装配失败（单 lane 门失败是回退，不是错误）。
pub const E_SOLVE_FIR: &str = "E_SOLVE_FIR";

/// 求解失败：稳定错误码 + 失败步骤 + 人读说明。
///
/// 错误码是**稳定字符串**（REST/日志/测试直接匹配），不随实现细节漂移；目标曲线非法时
/// 错误码就是求解器自己的 E_TARGET_CURVE_INVALID（原样透传，不二次改装）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolveError {
    code: &'static str,
    stage: &'static str,
    message: String,
}

impl SolveError {
    /// 构造。
    pub fn new(code: &'static str, stage: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            stage,
            message: message.into(),
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 失败所在步骤名（SOLVE_JOB_STEPS 之一）。
    pub fn stage(&self) -> &'static str {
        self.stage
    }

    /// 人读说明（含字段/路径/实值，便于排障）。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for SolveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} ({}): {}",
            self.code, self.stage, self.message
        )
    }
}

impl std::error::Error for SolveError {}

// ---------------------------------------------------------------------------
// 输入（REST inputs 的 JSON 形状）
// ---------------------------------------------------------------------------

/// 一次测量的扫频声明（全部字段可选）。
///
/// 缺省从**测量工具回执**推导而不是猜：
///
/// - 请求里显式给了的字段永远优先（显式值不被回执覆盖，`pre_seconds` 也不会再叠加 settle）；
/// - 没给的字段取 projects/<id>/measurement/tool-receipt.json（worker 自报的扫频形状与设备参数），
///   其中 `pre_seconds` = 回执 `sweep.pre_seconds` + 回执 `devices.settle_ms`/1000——采集文件里
///   扫频起点在 settle+pre，不叠加 settle 的话质量门的 direct_sound 检查会把整段 settle 算成
//   "扫频提前了"（2026-12-14 N150 真机实测 E_SOLVE_QUALITY 12 条）；
/// - 回执不存在/坏/字段缺失时该字段退回 StimulusSpec::default，原因写进 solution 的
///   stimulus_source 与 notes（不猜、不静默）。
///
/// 推导实现见 resolve_stimulus；本结构只负责"请求声明了什么"。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StimulusInput {
    /// 采集采样率（Hz；44100/48000/88200/96000）。
    #[serde(default)]
    pub sample_rate_hz: Option<u32>,
    /// 扫频起始频率（Hz）。
    #[serde(default)]
    pub start_hz: Option<f64>,
    /// 扫频终止频率（Hz）。
    #[serde(default)]
    pub end_hz: Option<f64>,
    /// 单遍扫频时长（s）。
    #[serde(default)]
    pub seconds: Option<f64>,
    /// 数字驱动电平（dBFS）。
    #[serde(default)]
    pub level_dbfs: Option<f64>,
    /// 两端 fade（ms）。
    #[serde(default)]
    pub fade_ms: Option<f64>,
    /// 重复遍数（分析只看第一遍）。
    #[serde(default)]
    pub repeats: Option<u32>,
    /// 遍间静音（s）。
    #[serde(default)]
    pub repeat_gap_seconds: Option<f64>,
    /// 首遍扫频之前的静音（s）。
    #[serde(default)]
    pub pre_seconds: Option<f64>,
    /// 末遍扫频之后的静音（s）。
    #[serde(default)]
    pub post_seconds: Option<f64>,
    /// 反卷积尾部（s）。
    #[serde(default)]
    pub tail_s: Option<f64>,
}

impl StimulusInput {
    /// 合成为完整的扫频声明（缺省字段取 StimulusSpec::default）。
    pub fn to_spec(&self) -> StimulusSpec {
        let mut spec = StimulusSpec::default();
        if let Some(value) = self.sample_rate_hz {
            spec.sample_rate_hz = value;
        }
        if let Some(value) = self.start_hz {
            spec.start_hz = value;
        }
        if let Some(value) = self.end_hz {
            spec.end_hz = value;
        }
        if let Some(value) = self.seconds {
            spec.seconds = value;
        }
        if let Some(value) = self.level_dbfs {
            spec.level_dbfs = value;
        }
        if let Some(value) = self.fade_ms {
            spec.fade_ms = value;
        }
        if let Some(value) = self.repeats {
            spec.repeats = value;
        }
        if let Some(value) = self.repeat_gap_seconds {
            spec.repeat_gap_seconds = value;
        }
        if let Some(value) = self.pre_seconds {
            spec.pre_seconds = value;
        }
        if let Some(value) = self.post_seconds {
            spec.post_seconds = value;
        }
        if let Some(value) = self.tail_s {
            spec.tail_s = value;
        }
        spec
    }
}

impl StimulusInput {
    /// 11 个 stimulus 字段是否全部显式声明（全部给了就没有要推导的字段，连回执都不读）。
    pub fn declares_every_field(&self) -> bool {
        self.sample_rate_hz.is_some()
            && self.start_hz.is_some()
            && self.end_hz.is_some()
            && self.seconds.is_some()
            && self.level_dbfs.is_some()
            && self.fade_ms.is_some()
            && self.repeats.is_some()
            && self.repeat_gap_seconds.is_some()
            && self.pre_seconds.is_some()
            && self.post_seconds.is_some()
            && self.tail_s.is_some()
    }
}

// ---------------------------------------------------------------------------
// stimulus 的来源：请求声明 > 测量回执 > 分析缺省
// ---------------------------------------------------------------------------

/// solution.json 的 stimulus_source.receipt.status：回执读到了（且是 JSON 对象）。
pub const RECEIPT_STATUS_READ: &str = "read";
/// 回执文件不存在（这个工程没测过，或旧版工具没写）。
pub const RECEIPT_STATUS_MISSING: &str = "missing";
/// 回执文件存在但读不出来（IO/权限）。
pub const RECEIPT_STATUS_UNREADABLE: &str = "unreadable";
/// 回执不是合法 JSON 对象。
pub const RECEIPT_STATUS_INVALID_JSON: &str = "invalid_json";
/// 每个字段都由请求显式声明，没有要推导的字段（不读回执）。
pub const RECEIPT_STATUS_SKIPPED: &str = "skipped";

/// StimulusSpec 的全部字段名（与 solution.json 的 stimulus 块同名同序）。
pub const STIMULUS_FIELDS: [&str; 11] = [
    "sample_rate_hz",
    "start_hz",
    "end_hz",
    "seconds",
    "level_dbfs",
    "fade_ms",
    "repeats",
    "repeat_gap_seconds",
    "pre_seconds",
    "post_seconds",
    "tail_s",
];

/// 一个 stimulus 字段的来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StimulusOrigin {
    /// 请求里显式声明（永远优先：不叠加 settle、不被回执覆盖）。
    Request,
    /// 测量工具回执 measurement/tool-receipt.json。
    Receipt,
    /// 回执里没有可用值，退回分析侧缺省（原因写在 reason 里）。
    Default,
}

impl StimulusOrigin {
    /// 机器名（solution.json 里逐字写这个字符串）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Receipt => "receipt",
            Self::Default => "default",
        }
    }
}

/// 测量工具回执的读取状态（缺省推导"为什么没成"的第一手线索）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptStatus {
    /// 读到了，且是 JSON 对象。
    Read,
    /// 文件不存在。
    Missing,
    /// 文件存在但读不出来。
    Unreadable,
    /// 不是合法 JSON 对象。
    InvalidJson,
    /// 没有要推导的字段，没读。
    Skipped,
}

impl ReceiptStatus {
    /// 机器名（solution.json 的 stimulus_source.receipt.status）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => RECEIPT_STATUS_READ,
            Self::Missing => RECEIPT_STATUS_MISSING,
            Self::Unreadable => RECEIPT_STATUS_UNREADABLE,
            Self::InvalidJson => RECEIPT_STATUS_INVALID_JSON,
            Self::Skipped => RECEIPT_STATUS_SKIPPED,
        }
    }
}

/// 一个 stimulus 字段的来源记录（写进 solution.json 的 stimulus_source.fields）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StimulusFieldSource {
    /// 字段名（STIMULUS_FIELDS 之一）。
    pub field: &'static str,
    /// 来源。
    pub origin: StimulusOrigin,
    /// 人读原因：来自回执时写明取的是回执哪个键（pre_seconds 写明两条相加），
    /// 退回缺省时写明为什么没得用（不猜、不静默）。
    pub reason: String,
}

/// 一次 stimulus 的解析结果：有效声明 + 逐字段来源 + 人读备注。
#[derive(Clone, Debug, PartialEq)]
pub struct StimulusResolution {
    /// 有效声明（分析与求解真正消费的那一份）。
    pub spec: StimulusSpec,
    fields: BTreeMap<&'static str, StimulusFieldSource>,
    receipt_status: ReceiptStatus,
    receipt_detail: Option<String>,
    receipt_relative: String,
    notes: Vec<String>,
}

impl StimulusResolution {
    /// 请求里已完整声明（声明式入口）：不读回执，全部字段来源 = request。
    pub fn declared(spec: StimulusSpec) -> Self {
        Self::declared_with_reason(
            spec,
            "declared by the caller through solve_project: that entry point takes request.stimulus as the full stimulus and never consults the measurement receipt",
        )
    }

    /// 同上，但用给定原因（"全部字段显式声明"与"声明式入口"共用一套字段记录）。
    fn declared_with_reason(spec: StimulusSpec, reason: &str) -> Self {
        let mut fields = BTreeMap::new();
        for field in STIMULUS_FIELDS {
            fields.insert(
                field,
                StimulusFieldSource {
                    field,
                    origin: StimulusOrigin::Request,
                    reason: reason.to_string(),
                },
            );
        }
        Self {
            spec,
            fields,
            receipt_status: ReceiptStatus::Skipped,
            receipt_detail: Some(reason.to_string()),
            receipt_relative: receipt_relative(),
            notes: Vec::new(),
        }
    }

    /// 某字段的来源记录（字段名不在 STIMULUS_FIELDS 里时 None）。
    pub fn field(&self, field: &str) -> Option<&StimulusFieldSource> {
        self.fields.get(field)
    }

    /// 某字段的来源。
    pub fn origin(&self, field: &str) -> Option<StimulusOrigin> {
        self.fields.get(field).map(|source| source.origin)
    }

    /// 回执的读取状态。
    pub fn receipt_status(&self) -> ReceiptStatus {
        self.receipt_status
    }

    /// 回执状态的说明（缺省替换时用来说明"为什么退回缺省"）。
    pub fn receipt_detail(&self) -> Option<&str> {
        self.receipt_detail.as_deref()
    }

    /// 回执文件在工程目录里的相对路径。
    pub fn receipt_relative(&self) -> &str {
        &self.receipt_relative
    }

    /// 人读备注（有字段退回缺省、或 pre_seconds 由回执推导时非空）。
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// solution.json 里的 stimulus_source 块（逐字段来源 + 回执状态）。
    pub fn source_json(&self) -> Value {
        let fields: serde_json::Map<String, Value> = self
            .fields
            .values()
            .map(|source| {
                (
                    source.field.to_string(),
                    json!({
                        "origin": source.origin.as_str(),
                        "reason": source.reason,
                    }),
                )
            })
            .collect();
        json!({
            "receipt": {
                "path": self.receipt_relative,
                "status": self.receipt_status.as_str(),
                "detail": self.receipt_detail,
            },
            "fields": fields,
        })
    }
}

/// 回执里某个键的读取结果。
enum ReceiptRead<T> {
    /// 取到了（类型也对）。
    Value(T),
    /// 回执里没有这个键。
    Missing,
    /// 有这个键但类型/形状不对（原文放进说明）。
    Invalid(String),
}

/// 回执读取结果的人读说明（= 退回缺省的原因）。
fn receipt_reason<T>(read: &ReceiptRead<T>, pointer: &str) -> String {
    match read {
        ReceiptRead::Value(_) => format!("the measurement tool receipt records {pointer}"),
        ReceiptRead::Missing => format!("the measurement tool receipt records no {pointer}"),
        ReceiptRead::Invalid(detail) => {
            format!("the measurement tool receipt {pointer} is unusable: {detail}")
        }
    }
}

/// 一个从回执直取的数值字段（字段名 / 回执里的点分路径 / 分析缺省值）。
#[derive(Clone, Copy)]
struct ReceiptField<T> {
    field: &'static str,
    pointer: &'static str,
    default: T,
}

/// 回执文件在工程目录里的相对路径。
fn receipt_relative() -> String {
    format!("{PROJECT_MEASUREMENT_DIR}/{TOOL_RECEIPT_FILE}")
}

/// JSON 值的一行摘要（写进原因时截短，避免整份回执刷屏）。
fn brief(value: &Value) -> String {
    let text = value.to_string();
    let limit = 120;
    if text.chars().count() <= limit {
        text
    } else {
        let mut short: String = text.chars().take(limit).collect();
        short.push('…');
        short
    }
}

/// 读工程目录里的测量工具回执（只读一个小 JSON；坏掉不报错，交给调用方退回缺省）。
///
/// 新采集按 job 不可变保存在 `measurement/captures/<job>/tool-receipt.json`；优先从
/// 有效工程索引的 `tool_receipt.artifact` 指向的当前批次读取，旧布局根回执保留兼容。
fn read_tool_receipt(project_dir: &Path) -> (Option<Value>, ReceiptStatus, Option<String>) {
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let mut path = measurement_dir.join(TOOL_RECEIPT_FILE);
    if !path.is_file() {
        if let Ok(bytes) = fs::read(measurement_dir.join(PROJECT_MEASUREMENT_INDEX)) {
            if let Ok(index) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(relative) = index["tool_receipt"]["artifact"].as_str() {
                    let rel = Path::new(relative);
                    let safe = !relative.is_empty()
                        && rel
                            .components()
                            .all(|component| matches!(component, std::path::Component::Normal(_)));
                    if safe {
                        let candidate = measurement_dir.join(rel);
                        if candidate.is_file() {
                            path = candidate;
                        }
                    }
                }
            }
        }
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            let status = if error.kind() == std::io::ErrorKind::NotFound {
                ReceiptStatus::Missing
            } else {
                ReceiptStatus::Unreadable
            };
            return (None, status, Some(error.to_string()));
        }
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(object)) => (Some(Value::Object(object)), ReceiptStatus::Read, None),
        Ok(other) => (
            None,
            ReceiptStatus::InvalidJson,
            Some(format!("valid JSON but not an object: {}", brief(&other))),
        ),
        Err(error) => (None, ReceiptStatus::InvalidJson, Some(error.to_string())),
    }
}

/// 回执里的一个 JSON 节点（点分路径 -> JSON pointer）。
fn receipt_node<'a>(receipt: Option<&'a Value>, pointer: &str) -> Option<&'a Value> {
    receipt?.pointer(&format!("/{}", pointer.replace('.', "/")))
}

/// 读回执里的一个数值（有限值才算数）。
fn receipt_number(receipt: Option<&Value>, pointer: &str) -> ReceiptRead<f64> {
    let Some(node) = receipt_node(receipt, pointer) else {
        return ReceiptRead::Missing;
    };
    match node.as_f64() {
        Some(value) if value.is_finite() => ReceiptRead::Value(value),
        _ => ReceiptRead::Invalid(format!("expected a number, got {}", brief(node))),
    }
}

/// 读回执里的一个非负整数（写成 1200.0 这种整数值浮点也认，非整数不认）。
fn receipt_count(receipt: Option<&Value>, pointer: &str) -> ReceiptRead<u32> {
    let Some(node) = receipt_node(receipt, pointer) else {
        return ReceiptRead::Missing;
    };
    if let Some(value) = node.as_u64() {
        return match u32::try_from(value) {
            Ok(value) => ReceiptRead::Value(value),
            Err(_) => ReceiptRead::Invalid(format!("{value} does not fit in u32")),
        };
    }
    match node.as_f64() {
        Some(value) if value.is_finite() && value >= 0.0 && value.fract() == 0.0 => {
            match u32::try_from(value as u64) {
                Ok(value) => ReceiptRead::Value(value),
                Err(_) => ReceiptRead::Invalid(format!("{value} does not fit in u32")),
            }
        }
        _ => ReceiptRead::Invalid(format!(
            "expected a non-negative integer, got {}",
            brief(node)
        )),
    }
}

/// 把一个回执直取字段落到 spec：取到了用回执，没取到退回分析缺省并记原因（不猜）。
fn settle_value<T: Copy + std::fmt::Display>(
    slot: &mut T,
    descriptor: ReceiptField<T>,
    read: ReceiptRead<T>,
    fields: &mut BTreeMap<&'static str, StimulusFieldSource>,
    fallback_notes: &mut Vec<String>,
) {
    if let ReceiptRead::Value(value) = &read {
        *slot = *value;
        fields.insert(
            descriptor.field,
            StimulusFieldSource {
                field: descriptor.field,
                origin: StimulusOrigin::Receipt,
                reason: format!(
                    "the measurement tool receipt records {} = {value}",
                    descriptor.pointer
                ),
            },
        );
        return;
    }
    let reason = receipt_reason(&read, descriptor.pointer);
    *slot = descriptor.default;
    fields.insert(
        descriptor.field,
        StimulusFieldSource {
            field: descriptor.field,
            origin: StimulusOrigin::Default,
            reason: reason.clone(),
        },
    );
    fallback_notes.push(format!(
        "stimulus {} = {} comes from the analysis default, not from the measurement: {reason}",
        descriptor.field, descriptor.default
    ));
}

/// 请求里显式给的字段永远优先（不叠加 settle、不被回执覆盖）。
fn override_value<T: Copy>(
    slot: &mut T,
    field: &'static str,
    value: Option<T>,
    fields: &mut BTreeMap<&'static str, StimulusFieldSource>,
) {
    let Some(value) = value else {
        return;
    };
    *slot = value;
    fields.insert(
        field,
        StimulusFieldSource {
            field,
            origin: StimulusOrigin::Request,
            reason: "declared explicitly in inputs.stimulus: an explicit value is never replaced by the measurement receipt and never gets the settle time added".to_string(),
        },
    );
}

/// 从工程目录的测量回执推导 stimulus 的缺省值。
///
/// 优先级（从高到低）：
///
/// 1. inputs.stimulus 里**显式给了**的字段：永远优先，不叠加 settle、不被回执覆盖；
/// 2. 测量工具回执 projects/<id>/measurement/tool-receipt.json：采样率与电平取根键
///    （sample_rate_hz / level_dbfs），扫频形状取 sweep.*（start_hz / end_hz / seconds /
///    fade_ms / repeats / repeat_gap_seconds / post_seconds）；
/// 3. **pre_seconds = 回执 sweep.pre_seconds + 回执 devices.settle_ms / 1000**：采集文件里扫频
///    起点在 settle+pre（先起录、settle 之后才放扫频），只按 sweep.pre_seconds 声明会让质量门的
///    direct_sound 检查把整段 settle 算成"扫频提前了"。2026-12-14 N150 真机实测（0.2.38）：
///    sweep.pre_seconds=1.5 + devices.settle_ms=1200 时直声出现在声明播放起点 +1221.75 ms，
///    质量门 E_SOLVE_QUALITY 12 条失败；同一份测量把 pre_seconds 显式声明成 2.7 后全过
///    （重算不重测）。所以这条是**推导**而不是猜缺省；
/// 4. 回执不存在 / 不是 JSON 对象 / 字段缺失或类型不对 → 该字段**退回分析缺省**，原因写进
///    stimulus_source.fields.<字段>.reason 与 notes（不猜、不静默）。pre_seconds 的两半缺任一半
///    都不走"只用 sweep.pre_seconds"的捷径：那正是上面那个坑的成因；
/// 5. 类型对但**取值越界**（例如回执写了 12345 Hz 这种非允许采样率）不算"缺失"：推导值照原样
///    交给分析侧的 StimulusSpec::validate（结构化失败 E_ANALYSIS_STIMULUS），不在这里悄悄夹取
///    或换成缺省——那样会把"回执本身不对"伪装成"缺省值"。
///
/// 本函数只读一个小 JSON，不碰设备、不出声；回执坏掉也不返回错误（求解照旧，只是缺省值退回
/// 分析默认并写明原因）。返回的 spec 就是分析与求解真正消费的声明。
pub fn resolve_stimulus(input: Option<&StimulusInput>, project_dir: &Path) -> StimulusResolution {
    let defaults = StimulusSpec::default();
    // 每个字段都显式声明时没有可推导的东西：连回执都不读，让显式请求与回执文件解耦。
    if let Some(input) = input {
        if input.declares_every_field() {
            return StimulusResolution::declared_with_reason(
                input.to_spec(),
                "every stimulus field is declared explicitly in inputs.stimulus: there is nothing to derive, so the measurement receipt is not consulted",
            );
        }
    }
    let (receipt, receipt_status, receipt_detail) = read_tool_receipt(project_dir);
    let mut spec = defaults;
    let mut fields: BTreeMap<&'static str, StimulusFieldSource> = BTreeMap::new();
    let mut fallback_notes: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let receipt = receipt.as_ref();

    // 回执根键：采集采样率、数字驱动电平。
    settle_value(
        &mut spec.sample_rate_hz,
        ReceiptField {
            field: "sample_rate_hz",
            pointer: "sample_rate_hz",
            default: defaults.sample_rate_hz,
        },
        receipt_count(receipt, "sample_rate_hz"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.level_dbfs,
        ReceiptField {
            field: "level_dbfs",
            pointer: "level_dbfs",
            default: defaults.level_dbfs,
        },
        receipt_number(receipt, "level_dbfs"),
        &mut fields,
        &mut fallback_notes,
    );
    // 回执 sweep 块：扫频形状。
    settle_value(
        &mut spec.start_hz,
        ReceiptField {
            field: "start_hz",
            pointer: "sweep.start_hz",
            default: defaults.start_hz,
        },
        receipt_number(receipt, "sweep.start_hz"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.end_hz,
        ReceiptField {
            field: "end_hz",
            pointer: "sweep.end_hz",
            default: defaults.end_hz,
        },
        receipt_number(receipt, "sweep.end_hz"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.seconds,
        ReceiptField {
            field: "seconds",
            pointer: "sweep.seconds",
            default: defaults.seconds,
        },
        receipt_number(receipt, "sweep.seconds"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.fade_ms,
        ReceiptField {
            field: "fade_ms",
            pointer: "sweep.fade_ms",
            default: defaults.fade_ms,
        },
        receipt_number(receipt, "sweep.fade_ms"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.repeats,
        ReceiptField {
            field: "repeats",
            pointer: "sweep.repeats",
            default: defaults.repeats,
        },
        receipt_count(receipt, "sweep.repeats"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.repeat_gap_seconds,
        ReceiptField {
            field: "repeat_gap_seconds",
            pointer: "sweep.repeat_gap_seconds",
            default: defaults.repeat_gap_seconds,
        },
        receipt_number(receipt, "sweep.repeat_gap_seconds"),
        &mut fields,
        &mut fallback_notes,
    );
    settle_value(
        &mut spec.post_seconds,
        ReceiptField {
            field: "post_seconds",
            pointer: "sweep.post_seconds",
            default: defaults.post_seconds,
        },
        receipt_number(receipt, "sweep.post_seconds"),
        &mut fields,
        &mut fallback_notes,
    );

    // pre_seconds 不是单一回执键：扫频起点 = settle + pre（见函数文档第 3 条）。
    // 请求显式给了就不推导（显式值不叠加 settle），由下面的覆盖统一写来源。
    if input.and_then(|input| input.pre_seconds).is_none() {
        let pre_read = receipt_number(receipt, "sweep.pre_seconds");
        let settle_read = receipt_count(receipt, "devices.settle_ms");
        match (&pre_read, &settle_read) {
            (ReceiptRead::Value(pre_seconds), ReceiptRead::Value(settle_ms)) => {
                // 按 1 µs 取整：1.5 + 1200/1000 在 f64 里是 2.6999999999999997 / 2.7000000000000002
                // 这类噪声，直接写进产物会让 solution.json 的 pre_seconds 变成 2.7000000000000002
                // （settle 只到 ms 精度，µs 取整不损失任何真实信息）。
                let derived = ((*pre_seconds + f64::from(*settle_ms) / 1000.0) * 1_000_000.0)
                    .round()
                    / 1_000_000.0;
                spec.pre_seconds = derived;
                fields.insert(
                    "pre_seconds",
                    StimulusFieldSource {
                        field: "pre_seconds",
                        origin: StimulusOrigin::Receipt,
                        reason: format!(
                            "sweep.pre_seconds {pre_seconds} + devices.settle_ms {settle_ms}/1000 = {derived}: the capture starts at settle + pre, not at pre"
                        ),
                    },
                );
                notes.push(format!(
                    "stimulus pre_seconds = {derived} is derived from the measurement tool receipt (sweep.pre_seconds {pre_seconds} + devices.settle_ms {settle_ms}/1000), not from the {} s analysis default",
                    defaults.pre_seconds
                ));
            }
            _ => {
                let mut causes: Vec<String> = Vec::new();
                if !matches!(&pre_read, ReceiptRead::Value(_)) {
                    causes.push(receipt_reason(&pre_read, "sweep.pre_seconds"));
                }
                if !matches!(&settle_read, ReceiptRead::Value(_)) {
                    causes.push(receipt_reason(&settle_read, "devices.settle_ms"));
                }
                let reason = format!(
                    "pre_seconds = sweep.pre_seconds + devices.settle_ms/1000 and cannot be derived ({}): the {} s analysis default is used instead of guessing, because sweep.pre_seconds alone would under-declare the playback start by the whole settle time",
                    causes.join("; "),
                    defaults.pre_seconds
                );
                spec.pre_seconds = defaults.pre_seconds;
                fields.insert(
                    "pre_seconds",
                    StimulusFieldSource {
                        field: "pre_seconds",
                        origin: StimulusOrigin::Default,
                        reason: reason.clone(),
                    },
                );
                fallback_notes.push(format!(
                    "stimulus pre_seconds = {} comes from the analysis default, not from the measurement: {reason}",
                    defaults.pre_seconds
                ));
            }
        }
    }

    // tail_s 回执不记录（反卷积尾部是分析侧参数）：恒取分析缺省，字段记录照样写清楚。
    spec.tail_s = defaults.tail_s;
    fields.insert(
        "tail_s",
        StimulusFieldSource {
            field: "tail_s",
            origin: StimulusOrigin::Default,
            reason: "the measurement tool receipt records no deconvolution tail: tail_s is an analysis-side parameter and always comes from the analysis default".to_string(),
        },
    );

    // 显式声明最后覆盖（永远优先）。
    if let Some(input) = input {
        override_value(
            &mut spec.sample_rate_hz,
            "sample_rate_hz",
            input.sample_rate_hz,
            &mut fields,
        );
        override_value(&mut spec.start_hz, "start_hz", input.start_hz, &mut fields);
        override_value(&mut spec.end_hz, "end_hz", input.end_hz, &mut fields);
        override_value(&mut spec.seconds, "seconds", input.seconds, &mut fields);
        override_value(
            &mut spec.level_dbfs,
            "level_dbfs",
            input.level_dbfs,
            &mut fields,
        );
        override_value(&mut spec.fade_ms, "fade_ms", input.fade_ms, &mut fields);
        override_value(&mut spec.repeats, "repeats", input.repeats, &mut fields);
        override_value(
            &mut spec.repeat_gap_seconds,
            "repeat_gap_seconds",
            input.repeat_gap_seconds,
            &mut fields,
        );
        override_value(
            &mut spec.pre_seconds,
            "pre_seconds",
            input.pre_seconds,
            &mut fields,
        );
        override_value(
            &mut spec.post_seconds,
            "post_seconds",
            input.post_seconds,
            &mut fields,
        );
        override_value(&mut spec.tail_s, "tail_s", input.tail_s, &mut fields);
    }

    // 回执不可用：只写一条总结（逐字段原因在 stimulus_source.fields 里），不把 notes 刷满。
    match receipt_status {
        ReceiptStatus::Read => notes.extend(fallback_notes),
        other => {
            let mut kept: Vec<&str> = fields
                .values()
                .filter(|source| source.origin == StimulusOrigin::Default)
                .map(|source| source.field)
                .collect();
            kept.sort_unstable();
            notes.push(format!(
                "every stimulus field that inputs.stimulus does not declare falls back to the analysis defaults, not to the measurement: {} is {} ({}) so {:?} could not be derived (the per-field reason is in stimulus_source.fields)",
                receipt_relative(),
                other.as_str(),
                receipt_detail.as_deref().unwrap_or("no detail"),
                kept
            ));
        }
    }

    StimulusResolution {
        spec,
        fields,
        receipt_status,
        receipt_detail,
        receipt_relative: receipt_relative(),
        notes,
    }
}

/// post-FIR 混合相位 FIR 的相位策略（REST 输入；缺省 = zero）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolveFirPhaseInput {
    /// `zero`（全带零相位）或 `budget`（D 预算内的受限相位修正）。
    pub mode: String,
    /// budget 高带比例（`mode=budget` 必填）。
    #[serde(default)]
    pub frac: Option<f64>,
    /// budget 低频（<500 Hz）比例；缺省 = `frac`。
    #[serde(default)]
    pub frac_lo: Option<f64>,
}

/// 求解 job 的可选 post-FIR 设计请求（`inputs.fir`；缺省整个求解仍只产出 PEQ/ABI v3）。
///
/// 字段口径与 `khaen_designer::mixed_phase::MixedPhaseSpec` 同名同义；`taps`/`band_hz`/`latency_samples`/`lanes`
/// 必填，其余缺省按 MixedPhaseSpec::default（1/3 oct 平滑、+6/−12 dB、Zero、默认 1/5/0.5 dB 门）。
/// `lanes` 是**明确要求设计 FIR 的 DAC lane 列表**（由调用方决定，例如是否排除 sub）；不在列表里的
/// lane 全部由 `post_fir`/拼装桥写 δ@D。本模块不替调用方选路线或 sub 策略。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolveFirInputs {
    /// FIR taps（8..=4096，ABI v4 上限）。
    pub taps: u32,
    /// 校正带 `[lo_hz, hi_hz]`（20..=20000，lo<hi）。
    pub band_hz: [f64; 2],
    /// 声明对齐延迟 D（samples；D+1 <= 4096，且 <= 200 ms）。
    pub latency_samples: u32,
    /// 要求参与设计的 DAC lane（升序非必须，不可重复；越界/未测/无目标 -> 结构化失败）。
    pub lanes: Vec<u16>,
    /// 设计平滑宽度（oct；缺省 1/3）。
    #[serde(default)]
    pub smoothing_oct: Option<f64>,
    /// 评估平滑宽度（oct；缺省 = smoothing_oct 或 1/3）。
    #[serde(default)]
    pub eval_smoothing_oct: Option<f64>,
    /// 幅度提升上限（dB；缺省 6）。
    #[serde(default)]
    pub boost_db: Option<f64>,
    /// 幅度衰减上限（dB；缺省 12）。
    #[serde(default)]
    pub cut_db: Option<f64>,
    /// 相位策略；缺省 Zero。
    #[serde(default)]
    pub phase_policy: Option<SolveFirPhaseInput>,
    /// 额外带限幅 `[lo_hz, hi_hz, cap_db]`。
    #[serde(default)]
    pub band_cap: Option<[f64; 3]>,
    /// 质量门 `[max_mag_db, max_phase_deg, rms_db]`（缺省设计核的 1/5/0.5）。
    #[serde(default)]
    pub limits: Option<[f64; 3]>,
}

impl SolveFirInputs {
    /// 把 REST 输入解析成 MixedPhaseSpec（先做 ABI/设计核边界校验；错误是给人读的原因）。
    pub fn to_spec(&self, sample_rate_hz: u32) -> Result<MixedPhaseSpec, String> {
        if self.taps < 8 || self.taps > MAX_POST_FIR_TAPS {
            return Err(format!(
                "fir.taps {} is outside 8..={MAX_POST_FIR_TAPS} (ABI v4 post_fir limit)",
                self.taps
            ));
        }
        if self.latency_samples as usize >= MAX_POST_FIR_TAPS as usize {
            return Err(format!(
                "fir.latency_samples {} is too large: delta@D needs D+1 <= {MAX_POST_FIR_TAPS} taps",
                self.latency_samples
            ));
        }
        let mut spec = MixedPhaseSpec::new(self.taps as usize, self.band_hz, self.latency_samples);
        spec.fs = f64::from(sample_rate_hz);
        if let Some(value) = self.smoothing_oct {
            spec.smooth_oct = value;
            spec.eval_smooth_oct = value;
        }
        if let Some(value) = self.eval_smoothing_oct {
            spec.eval_smooth_oct = value;
        }
        if let Some(value) = self.boost_db {
            spec.boost_db = value;
        }
        if let Some(value) = self.cut_db {
            spec.cut_db = value;
        }
        if let Some(cap) = self.band_cap {
            spec.band_cap = Some((cap[0], cap[1], cap[2]));
        }
        if let Some(limits) = self.limits {
            spec.limits = Some((limits[0], limits[1], limits[2]));
        }
        if let Some(policy) = &self.phase_policy {
            match policy.mode.as_str() {
                "zero" => {
                    if policy.frac.is_some() || policy.frac_lo.is_some() {
                        return Err("fir.phase_policy mode=zero takes no frac/frac_lo".to_string());
                    }
                }
                "budget" => {
                    let frac = policy.frac.ok_or_else(|| {
                        "fir.phase_policy mode=budget requires frac (0..=1)".to_string()
                    })?;
                    spec.phase_policy = PhasePolicy::Budget {
                        frac,
                        frac_lo: policy.frac_lo,
                    };
                }
                other => {
                    return Err(format!(
                        "fir.phase_policy.mode {other:?} must be \"zero\" or \"budget\""
                    ));
                }
            }
        }
        spec.validate()
            .map_err(|error| error.message().to_string())?;
        Ok(spec)
    }

    /// 求解输入校验（validate 阶段；错误码 E_SOLVE_INPUT/字段路径与其它 inputs 校验同形）。
    /// `sample_rate_hz` 是生效扫频采样率（显式值或默认 48 kHz；per-lane post FIR 只支持 48 kHz）。
    pub fn validate_input(&self, sample_rate_hz: u32) -> Result<(), (String, String)> {
        let bad = |reason: String| Err(("inputs.fir".to_string(), reason));
        if self.lanes.is_empty() {
            return bad(
                "fir.lanes must list at least one DAC lane to design (other lanes stay delta@D)"
                    .to_string(),
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for lane in &self.lanes {
            if !seen.insert(*lane) {
                return bad(format!("fir.lanes lists lane {lane} more than once"));
            }
            if *lane >= DEFAULT_MAX_DAC_CHANNELS {
                return bad(format!(
                    "fir.lanes entry {lane} is outside 0..{DEFAULT_MAX_DAC_CHANNELS}"
                ));
            }
        }
        if let Err(reason) = self.to_spec(sample_rate_hz) {
            return bad(reason);
        }
        Ok(())
    }
}

/// 求解 job 的输入（REST inputs 与 backend 共用同一形状）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolveJobInputs {
    /// 工程 id（None = 配置的默认工程）。
    #[serde(default)]
    pub project: Option<String>,
    /// 按组的目标曲线：{组 id: 曲线 id}（至少一条）。
    #[serde(default)]
    pub group_curves: BTreeMap<String, String>,
    /// 本次测量的扫频声明（None = StimulusSpec::default）。
    #[serde(default)]
    pub stimulus: Option<StimulusInput>,
    /// 方案块长（None = khaen_core::rt::DEFAULT_BLOCK_SIZE）。
    #[serde(default)]
    pub block_size: Option<u32>,
    /// 方案 DAC 宽度（None = 最大被处理通道号 + 1）。
    #[serde(default)]
    pub channels: Option<u16>,
    /// 可选 post-FIR 混合相位 FIR 设计（None = 只求 PEQ，输出 ABI v3 与旧行为逐字节相同）。
    #[serde(default)]
    pub fir: Option<SolveFirInputs>,
    /// 用户可配置总延迟预算（ms；整条链路数字延迟合计）。None = host 默认上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_latency_budget_ms: Option<f64>,
    /// 调用方显式提供的运行时数字阶段延迟（ms；配置值非实测）。None = 未提供（继续披露 NOT_WIRED）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_stage_delays_ms: Option<RuntimeStageDelaysInput>,
    /// 运行时阶段延迟来源（solve_inputs / rt_host_status_file；None = 未提供）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_stage_delays_origin: Option<RuntimeStageDelaysOrigin>,
}

/// 解析后的求解请求（组 id 之外的全部参数都已落成强类型值）。
#[derive(Clone, Debug, PartialEq)]
pub struct SolveRequest {
    /// 工程 id（已校验）。
    pub project: String,
    /// 按组的目标曲线 id。
    pub group_curves: BTreeMap<String, String>,
    /// 扫频声明（已合成缺省值；越界由分析侧校验）。
    pub stimulus: StimulusSpec,
    /// 方案块长（已校验是 ABI 支持的块长）。
    pub block_size: u32,
    /// 方案 DAC 宽度（None = 从被处理通道推导）。
    pub channels: Option<u16>,
    /// 可选 post-FIR 设计请求（已通过 validate_solve_inputs；求解时解析成 spec）。
    pub fir: Option<SolveFirInputs>,
    /// 可选总延迟预算（ms；求解准入按它收紧，None = host 默认上限）。
    pub total_latency_budget_ms: Option<f64>,
    /// 调用方显式提供的运行时数字阶段延迟（已校验；None = 未提供）。
    pub runtime_stage_delays_ms: Option<RuntimeStageDelaysInput>,
    /// 运行时阶段延迟来源（solve_inputs / rt_host_status_file；None = 未提供/旧快照）。
    pub runtime_stage_delays_origin: Option<RuntimeStageDelaysOrigin>,
    /// 受理时冻结的麦克风/接口标定与频响修正曲线（旧快照缺省 None = 未标定 legacy）。
    pub mic_calibration: Option<FrozenMicCalibration>,
}

/// 求解输入快照里冻结的标定链：solve 只读这一份，不再回查工程当前 mic.json。
#[derive(Clone, Debug, PartialEq)]
pub struct FrozenMicCalibration {
    pub calibrated: bool,
    pub offset_db: f64,
    pub source: String,
    pub mic_sens_factor_db: Option<f64>,
    pub mic_sensitivity_dbv_per_pa: Option<f64>,
    pub interface_gain_db: Option<f64>,
    pub adc_reference_dbv: Option<f64>,
    pub mic_cal_sha256: Option<String>,
    pub interface_cal_sha256: Option<String>,
    pub reasons: Vec<String>,
    pub profile_id: Option<String>,
    pub profile_version: Option<String>,
    pub response_curve: Option<MicResponseCurve>,
}

impl FrozenMicCalibration {
    pub fn legacy(reason: impl Into<String>) -> Self {
        let spl = SplCalibration::uncalibrated_legacy(&reason.into());
        Self {
            calibrated: spl.calibrated,
            offset_db: spl.offset_db,
            source: spl.source,
            mic_sens_factor_db: spl.mic_sens_factor_db,
            mic_sensitivity_dbv_per_pa: spl.mic_sensitivity_dbv_per_pa,
            interface_gain_db: spl.interface_gain_db,
            adc_reference_dbv: spl.adc_reference_dbv,
            mic_cal_sha256: spl.mic_cal_sha256,
            interface_cal_sha256: spl.interface_cal_sha256,
            reasons: spl.reasons,
            profile_id: None,
            profile_version: None,
            response_curve: None,
        }
    }

    /// 非曲线摘要（solution/report 用；避免把整条曲线点复制进每个报告）。
    pub fn summary_json(&self) -> Value {
        json!({
            "calibrated": self.calibrated,
            "offset_db": self.offset_db,
            "source": self.source,
            "mic_sens_factor_db": self.mic_sens_factor_db,
            "mic_sensitivity_dbv_per_pa": self.mic_sensitivity_dbv_per_pa,
            "interface_gain_db": self.interface_gain_db,
            "adc_reference_dbv": self.adc_reference_dbv,
            "mic_cal_sha256": self.mic_cal_sha256,
            "interface_cal_sha256": self.interface_cal_sha256,
            "reasons": self.reasons,
            "profile_id": self.profile_id,
            "profile_version": self.profile_version,
            "response_curve_applied": self.response_curve.is_some(),
            "response_curve_sha256": self.response_curve.as_ref().map(curve_sha256),
            "response_curve_points": self.response_curve.as_ref().map(|curve| curve.points().len()),
            "response_curve_source": self.response_curve.as_ref().map(|curve| curve.source().as_str()),
            "response_curve_source_was_inverted": self.response_curve.as_ref().map(|curve| curve.source_was_inverted()),
        })
    }

    fn to_snapshot_json(&self) -> Value {
        let mut value = self.summary_json();
        if let Some(curve) = &self.response_curve {
            value["response_curve"] = json!({
                "source": curve.source().as_str(),
                "source_was_inverted": curve.source_was_inverted(),
                "points": curve.points().iter().map(|(freq, db)| json!([freq, db])).collect::<Vec<Value>>(),
            });
        }
        value
    }

    pub(crate) fn from_snapshot_json(value: &Value) -> Result<Self, SolveError> {
        let invalid = |message: String| SolveError::new(E_SOLVE_INPUT, STAGE_VALIDATE, message);
        let object = value.as_object().ok_or_else(|| {
            invalid("frozen snapshot request.mic_calibration must be an object".to_string())
        })?;
        let bool_field = |key: &str| -> Result<bool, SolveError> {
            object.get(key).and_then(Value::as_bool).ok_or_else(|| {
                invalid(format!(
                    "frozen snapshot request.mic_calibration.{key} must be a boolean"
                ))
            })
        };
        let opt_number = |key: &str| -> Result<Option<f64>, SolveError> {
            match object.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Number(number)) => number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(Some)
                    .ok_or_else(|| {
                        invalid(format!(
                            "frozen snapshot request.mic_calibration.{key} must be a finite number"
                        ))
                    }),
                Some(_) => Err(invalid(format!(
                    "frozen snapshot request.mic_calibration.{key} must be a number or null"
                ))),
            }
        };
        let opt_str = |key: &str| -> Result<Option<String>, SolveError> {
            match object.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(invalid(format!(
                    "frozen snapshot request.mic_calibration.{key} must be a string or null"
                ))),
            }
        };
        let offset_db = opt_number("offset_db")?.ok_or_else(|| {
            invalid("frozen snapshot request.mic_calibration.offset_db is required".to_string())
        })?;
        let source = opt_str("source")?.ok_or_else(|| {
            invalid("frozen snapshot request.mic_calibration.source is required".to_string())
        })?;
        let reasons = match object.get("reasons") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str().map(str::to_string).ok_or_else(|| {
                        invalid(
                            "frozen snapshot request.mic_calibration.reasons must contain strings"
                                .to_string(),
                        )
                    })
                })
                .collect::<Result<Vec<String>, SolveError>>()?,
            Some(_) => {
                return Err(invalid(
                    "frozen snapshot request.mic_calibration.reasons must be an array".to_string(),
                ))
            }
        };
        let response_curve = match object.get("response_curve") {
            None | Some(Value::Null) => None,
            Some(curve_value) => {
                let curve = curve_value.as_object().ok_or_else(|| {
                    invalid(
                        "frozen snapshot request.mic_calibration.response_curve must be an object"
                            .to_string(),
                    )
                })?;
                let source_text = curve.get("source").and_then(Value::as_str).ok_or_else(|| {
                    invalid("frozen response_curve.source is required".to_string())
                })?;
                let source = MicResponseSource::parse(source_text).ok_or_else(|| {
                    invalid(format!(
                        "frozen response_curve.source {source_text:?} is not supported"
                    ))
                })?;
                let inverted = curve
                    .get("source_was_inverted")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        invalid(
                            "frozen response_curve.source_was_inverted must be a boolean"
                                .to_string(),
                        )
                    })?;
                let points = curve
                    .get("points")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        invalid("frozen response_curve.points must be an array".to_string())
                    })?;
                let mut parsed = Vec::with_capacity(points.len());
                for point in points {
                    let pair = point.as_array().ok_or_else(|| {
                        invalid(
                            "frozen response_curve.points entries must be [freq, db] pairs"
                                .to_string(),
                        )
                    })?;
                    if pair.len() != 2 {
                        return Err(invalid(
                            "frozen response_curve.points entries must have exactly two numbers"
                                .to_string(),
                        ));
                    }
                    let freq = pair[0].as_f64().ok_or_else(|| {
                        invalid(
                            "frozen response_curve point frequency must be a number".to_string(),
                        )
                    })?;
                    let db = pair[1].as_f64().ok_or_else(|| {
                        invalid("frozen response_curve point gain must be a number".to_string())
                    })?;
                    parsed.push((freq, db));
                }
                Some(MicResponseCurve::new(parsed, source, inverted).map_err(invalid)?)
            }
        };
        Ok(Self {
            calibrated: bool_field("calibrated")?,
            offset_db,
            source,
            mic_sens_factor_db: opt_number("mic_sens_factor_db")?,
            mic_sensitivity_dbv_per_pa: opt_number("mic_sensitivity_dbv_per_pa")?,
            interface_gain_db: opt_number("interface_gain_db")?,
            adc_reference_dbv: opt_number("adc_reference_dbv")?,
            mic_cal_sha256: opt_str("mic_cal_sha256")?,
            interface_cal_sha256: opt_str("interface_cal_sha256")?,
            reasons,
            profile_id: opt_str("profile_id")?,
            profile_version: opt_str("profile_version")?,
            response_curve,
        })
    }
}

fn curve_sha256(curve: &MicResponseCurve) -> String {
    let mut canonical = String::with_capacity(curve.points().len() * 48 + 64);
    canonical.push_str("khaen-mic-response-curve/v1\n");
    canonical.push_str(curve.source().as_str());
    canonical.push('\n');
    canonical.push_str(if curve.source_was_inverted() {
        "inverted\n"
    } else {
        "normal\n"
    });
    for (freq, db) in curve.points() {
        canonical.push_str(&format!("{freq:.17e}:{db:.17e};"));
    }
    sha256_hex(canonical.as_bytes())
}

/// 输入形状校验（API 层已校验；服务层/backend 不信任调用方）。
///
/// 返回 (字段路径, 人读原因)，与 crate::calibration::measure_job 的同形函数口径一致。
pub fn validate_solve_inputs(inputs: &SolveJobInputs) -> Result<(), (String, String)> {
    if inputs.group_curves.is_empty() {
        return Err((
            "inputs.group_curves".to_string(),
            "inputs.group_curves must declare at least one group: curve id entry (the solve step needs a target per processed group)".to_string(),
        ));
    }
    for (group, curve) in &inputs.group_curves {
        if !GROUP_IDS.contains(&group.as_str()) {
            return Err((
                format!("inputs.group_curves.{group}"),
                format!(
                    "inputs.group_curves key {group:?} is not one of the speaker groups {GROUP_IDS:?}"
                ),
            ));
        }
        if !is_curve_id(curve) {
            return Err((
                format!("inputs.group_curves.{group}"),
                format!(
                    "inputs.group_curves[{group:?}] must be a 64-character lowercase hex curve id, got {curve:?}"
                ),
            ));
        }
    }
    if let Some(block_size) = inputs.block_size {
        let supported = u16::try_from(block_size)
            .map(|size| khaen_core::rt::BLOCK_SIZES.contains(&size))
            .unwrap_or(false);
        if !supported {
            return Err((
                "inputs.block_size".to_string(),
                format!(
                    "inputs.block_size {block_size} is not an ABI block size: {:?}",
                    khaen_core::rt::BLOCK_SIZES
                ),
            ));
        }
    }
    if let Some(channels) = inputs.channels {
        if channels == 0 || channels > DEFAULT_MAX_DAC_CHANNELS {
            return Err((
                "inputs.channels".to_string(),
                format!(
                    "inputs.channels must be in 1..={DEFAULT_MAX_DAC_CHANNELS}, got {channels}"
                ),
            ));
        }
    }
    if let Some(fir) = &inputs.fir {
        let sample_rate_hz = inputs
            .stimulus
            .as_ref()
            .and_then(|stimulus| stimulus.sample_rate_hz)
            .unwrap_or(48_000);
        fir.validate_input(sample_rate_hz)?;
    }
    let sample_rate_hz = inputs
        .stimulus
        .as_ref()
        .and_then(|stimulus| stimulus.sample_rate_hz)
        .unwrap_or(48_000);
    budget_samples_from_ms(inputs.total_latency_budget_ms, sample_rate_hz)?;
    if let Some(delays) = &inputs.runtime_stage_delays_ms {
        delays.validate("inputs.runtime_stage_delays_ms")?;
    }
    Ok(())
}

/// 把可选的用户总延迟预算（ms）换算成 samples；非法/超 host 硬上限显式报 (字段, 原因)。
pub fn budget_samples_from_ms(
    total_latency_budget_ms: Option<f64>,
    sample_rate_hz: u32,
) -> Result<Option<u64>, (String, String)> {
    let Some(ms) = total_latency_budget_ms else {
        return Ok(None);
    };
    let field = "inputs.total_latency_budget_ms".to_string();
    if !ms.is_finite() || ms <= 0.0 {
        return Err((
            field,
            format!("total_latency_budget_ms must be finite and > 0, got {ms}"),
        ));
    }
    if sample_rate_hz == 0 {
        return Err((
            field,
            "cannot convert total_latency_budget_ms without a sample rate".to_string(),
        ));
    }
    let hard = AdmissionLimits::default().max_latency_samples;
    let samples = (ms * f64::from(sample_rate_hz) / 1000.0).floor();
    if !samples.is_finite() || samples < 1.0 {
        return Err((
            field,
            format!("total_latency_budget_ms {ms} ms is below one sample at {sample_rate_hz} Hz"),
        ));
    }
    if samples > hard as f64 {
        return Err((field, format!("total latency budget {ms} ms = {samples} samples at {sample_rate_hz} Hz exceeds the host hard limit of {hard} samples")));
    }
    Ok(Some(samples as u64))
}

/// 把输入解析成请求（先做形状校验；工程 id 用与测量 job 同一套规则解析）。
pub fn resolve_solve_request(
    inputs: &SolveJobInputs,
    default_project: &str,
) -> Result<SolveRequest, SolveError> {
    validate_solve_inputs(inputs).map_err(|(field, reason)| {
        SolveError::new(E_SOLVE_INPUT, STAGE_VALIDATE, format!("{field}: {reason}"))
    })?;
    let project = match inputs.project.as_deref() {
        Some(project) => {
            let project = project.trim();
            if !is_valid_project_id(project) {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_VALIDATE,
                    format!(
                        "inputs.project must be 1..=64 ASCII letters/digits/-/_ (no path separators), got {project:?}"
                    ),
                ));
            }
            project.to_string()
        }
        None => {
            if !is_valid_project_id(default_project) {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_VALIDATE,
                    format!(
                        "the configured default project {default_project:?} is not a valid project id"
                    ),
                ));
            }
            default_project.to_string()
        }
    };
    Ok(SolveRequest {
        project,
        group_curves: inputs.group_curves.clone(),
        stimulus: inputs
            .stimulus
            .as_ref()
            .map(StimulusInput::to_spec)
            .unwrap_or_default(),
        block_size: inputs
            .block_size
            .unwrap_or(u32::from(khaen_core::rt::DEFAULT_BLOCK_SIZE)),
        channels: inputs.channels,
        fir: inputs.fir.clone(),
        total_latency_budget_ms: inputs.total_latency_budget_ms,
        runtime_stage_delays_ms: inputs
            .runtime_stage_delays_ms
            .clone()
            .filter(|delays| delays.is_provided()),
        runtime_stage_delays_origin: inputs.runtime_stage_delays_origin.or_else(|| {
            inputs
                .runtime_stage_delays_ms
                .as_ref()
                .filter(|delays| delays.is_provided())
                .map(|_| RuntimeStageDelaysOrigin::SolveInputs)
        }),
        mic_calibration: None,
    })
}

/// 读 `<state_dir>/model.json` 里的运行期 DAC 通道数（方案宽度）。
///
/// 为什么方案宽度必须等于它：编译出来的方案是**给正在跑的这个引擎**加载的，控制面在 prepare
/// 编译期会校验 `plan.channels == config.channels`，不等就 `{stage} channel mismatch`。只测一组时
/// 若按「最大被处理通道号 + 1」推导（例如只测 0/1 → 宽度 2），方案永远 apply 不了。
/// 文件缺失/字段非法 → None（调用方保留旧行为，不在这里猜）。
pub fn runtime_plan_channels(state_dir: &Path) -> Option<u16> {
    let bytes = std::fs::read(state_dir.join("model.json")).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let channels = value.get("dac_channels")?.as_u64()?;
    u16::try_from(channels)
        .ok()
        .filter(|channels| *channels > 0)
}

/// 落定方案宽度：请求没给宽度就用运行期通道数；给了但与运行期不一致则**在求解期**结构化失败。
///
/// 不在求解期拦住的话，用户会在第 4 步 apply 看到一句 `plan graph compile failed: content channel
/// mismatch`——那是编译期错误，说不清「宽度不对」这件事，也没法从工程里核对。
pub fn settle_plan_channels(
    mut request: SolveRequest,
    runtime_channels: Option<u16>,
) -> Result<SolveRequest, SolveError> {
    match (request.channels, runtime_channels) {
        (None, Some(runtime)) => {
            request.channels = Some(runtime);
            Ok(request)
        }
        (Some(want), Some(runtime)) if want != runtime => Err(SolveError::new(
            E_SOLVE_INPUT,
            STAGE_COMPILE,
            format!(
                "inputs.channels {want} must equal the running engine channel count {runtime}: the compiled plan is loaded by that engine, so a plan of a different width can never be applied"
            ),
        )),
        _ => Ok(request),
    }
}

// ---------------------------------------------------------------------------
// 混合相位 FIR（可选 inputs.fir）：设计 -> post_fir/json 诊断
// ---------------------------------------------------------------------------

/// 一次求解里 post-FIR 的设计结果（plan 的 post_fir 段与 solution 的审计块共用同一份 outcomes）。
struct FirSolveData {
    spec: MixedPhaseSpec,
    outcomes: Vec<PostFirLaneOutcome>,
    section: PostFirSection,
}

/// 为显式请求的 lane 跑 `design_post_fir_lanes`，并把结果装配成覆盖全部 plan lane 的 post_fir 段。
///
/// 单 lane 门失败/设计错误是回退（未通过 lane 不产生 FIR，由 `post_fir_section_from_outcomes` 写 δ@D）；
/// 只有配置/输入错误（lane 未测/无目标、参数非法、重复 lane）才让整个求解结构化失败。
fn solve_post_fir(
    fir: &SolveFirInputs,
    sample_rate_hz: u32,
    plan_channels: u16,
    ir_samples: &BTreeMap<u16, Vec<f32>>,
    targets: &BTreeMap<u16, Vec<DesignTargetPoint>>,
) -> Result<FirSolveData, SolveError> {
    let spec = fir.to_spec(sample_rate_hz).map_err(|reason| {
        SolveError::new(
            E_SOLVE_FIR,
            STAGE_SOLVE_G,
            format!("inputs.fir cannot be used for this solve: {reason}"),
        )
    })?;
    let mut ordered_lanes = fir.lanes.clone();
    ordered_lanes.sort_unstable();
    for lane in &ordered_lanes {
        if *lane >= plan_channels {
            return Err(SolveError::new(
                E_SOLVE_FIR,
                STAGE_SOLVE_G,
                format!(
                    "inputs.fir.lanes contains {lane}, but the plan only has {plan_channels} lane(s)"
                ),
            ));
        }
        if !ir_samples.contains_key(lane) {
            let measured: Vec<u16> = ir_samples.keys().copied().collect();
            return Err(SolveError::new(
                E_SOLVE_FIR,
                STAGE_SOLVE_G,
                format!(
                    "inputs.fir.lanes contains {lane}, which has no measured IR (measured lanes: {measured:?}); refusing to design a FIR for an unmeasured lane"
                ),
            ));
        }
        if !targets.contains_key(lane) {
            return Err(SolveError::new(
                E_SOLVE_FIR,
                STAGE_SOLVE_G,
                format!(
                    "inputs.fir.lanes contains {lane}, which has no assigned target curve (requested lanes: {ordered_lanes:?}); refusing to design a FIR without a target"
                ),
            ));
        }
    }
    let inputs: Vec<PostFirLaneInput<'_>> = ordered_lanes
        .iter()
        .map(|lane| PostFirLaneInput {
            lane: *lane,
            ir: ir_samples.get(lane).map_or(&[][..], Vec::as_slice),
            target: targets.get(lane).map_or(&[][..], Vec::as_slice),
            spec: &spec,
        })
        .collect();
    let outcomes = design_post_fir_lanes(&inputs).map_err(|error| {
        SolveError::new(
            E_SOLVE_FIR,
            STAGE_SOLVE_G,
            format!("post-FIR lane design failed ({}): {error}", error.code()),
        )
    })?;
    let section = post_fir_section_from_outcomes(plan_channels, fir.latency_samples, &outcomes)
        .map_err(|error| {
            SolveError::new(
                E_SOLVE_FIR,
                STAGE_COMPILE,
                format!("post-FIR assembly failed ({}): {error}", error.code()),
            )
        })?;
    Ok(FirSolveData {
        spec,
        outcomes,
        section,
    })
}

/// `solution.fir_lanes`：与产物 `fir_lanes` 段同形的机器载荷（schema/延迟/每 lane 系数与 sha）。
fn fir_lanes_solution_json(section: &PostFirSection) -> Value {
    let entries: Vec<Value> = section
        .entries
        .iter()
        .map(|entry| {
            json!({
                "lane": entry.lane,
                "phase_family": entry.phase_family,
                "coeffs": entry.coeffs,
                "coeff_sha256": crate::model::calibration::fir_coeffs_sha256(&entry.coeffs),
            })
        })
        .collect();
    json!({
        "schema": FIR_LANES_SCHEMA,
        "latency_samples": section.latency_samples,
        "entries": entries,
    })
}

/// 一条 post-FIR lane 的审计记录（Applied 带系数 sha/长度；回退带门诊断或错误码）。
fn fir_outcome_json(outcome: &PostFirLaneOutcome) -> Value {
    let mut value = json!({
        "lane": outcome.lane,
        "status": outcome.status.as_str(),
        "accepted": outcome.accepted,
        "passed": outcome.passed,
        "max_mag_error_db": outcome.max_mag_error_db,
        "max_phase_error_deg": outcome.max_phase_error_deg,
        "predicted_band_mag_rms_db": outcome.predicted_band_mag_rms_db,
        "predicted_band_phase_rms_deg": outcome.predicted_band_phase_rms_deg,
        "failures": outcome.failures,
        "error_code": outcome.error_code,
        "error_message": outcome.error_message,
    });
    if let Some(fir) = &outcome.fir {
        value["phase_family"] = json!(fir.phase_family);
        value["coeffs_len"] = json!(fir.coeffs.len());
        value["coeff_sha256"] = json!(crate::model::calibration::fir_coeffs_sha256(&fir.coeffs));
        value["peak_index"] = json!(khaen_core::plan::fir_peak_index(&fir.coeffs));
    }
    value
}

/// `solution.fir`：post-FIR 配置与逐 lane 结论的审计块（不是 apply 输入；apply 读 `fir_lanes`）。
fn fir_diagnostics_json(fir: &FirSolveData, plan_channels: u16) -> Value {
    let outcomes: Vec<Value> = fir.outcomes.iter().map(fir_outcome_json).collect();
    let applied_lanes: Vec<u16> = fir
        .outcomes
        .iter()
        .filter(|outcome| outcome.fir.is_some())
        .map(|outcome| outcome.lane)
        .collect();
    let fallback_lanes: Vec<u16> = fir
        .outcomes
        .iter()
        .filter(|outcome| outcome.fir.is_none())
        .map(|outcome| outcome.lane)
        .collect();
    let delta_lanes: Vec<u16> = (0..plan_channels)
        .filter(|lane| !applied_lanes.contains(lane))
        .collect();
    json!({
        "schema": FIR_SOLUTION_SCHEMA,
        "in_plan": true,
        "route": "per-lane post-FIR designed by design_post_fir_lanes; non-applied lanes are delta@D",
        "spec": {
            "taps": fir.spec.taps,
            "band_hz": fir.spec.band_hz,
            "latency_samples": fir.spec.delay_samples,
            "phase_policy": fir.spec.phase_policy.label(),
            "smoothing_oct": fir.spec.smooth_oct,
            "eval_smooth_oct": fir.spec.eval_smooth_oct,
            "boost_db": fir.spec.boost_db,
            "cut_db": fir.spec.cut_db,
            "band_cap": fir.spec.band_cap,
            "limits": fir.spec.limits,
        },
        "plan_lanes": plan_channels,
        "requested_lanes": fir.outcomes.iter().map(|outcome| outcome.lane).collect::<Vec<u16>>(),
        "applied_lanes": applied_lanes,
        "fallback_lanes": fallback_lanes,
        "delta_lanes": delta_lanes,
        "outcomes": outcomes,
    })
}

/// 求解产物（写盘后的真实身份；plan 字节也带回，便于调用方二次校验）。
#[derive(Clone, Debug)]
pub struct SolveOutcome {
    /// 工程 id（来自测量索引，已与请求核对）。
    pub project: String,
    /// 写进 solution.json 的完整内容（与磁盘字节一致）。
    pub solution: Value,
    /// solution.json 路径。
    pub solution_path: PathBuf,
    /// solution.json 的 sha256。
    pub solution_sha256: String,
    /// plan.bin 路径。
    pub plan_path: PathBuf,
    /// plan.bin 的 sha256（= 方案 ABI v3 字节的 sha256）。
    pub plan_sha256: String,
    /// 方案 graph_id（ABI v3 契约值）。
    pub plan_graph_id: String,
    /// plan.bin 字节（可直接交给控制面）。
    pub plan_bytes: Vec<u8>,
    /// manifest.sha256 路径。
    pub manifest_path: PathBuf,
    /// manifest.sha256 的 sha256。
    pub manifest_sha256: String,
    /// analysis/report.json 路径。
    pub analysis_report_path: PathBuf,
    /// analysis/report.json 的 sha256。
    pub analysis_report_sha256: String,
    /// 被处理的 DAC 通道（升序）。
    pub channels: Vec<u16>,
}

// ---------------------------------------------------------------------------
// 幅度曲线（IR -> dB，相对 1 kHz）：离线数学，不碰设备
// ---------------------------------------------------------------------------

/// 一条从实测 IR 算出的幅度曲线（相对 1 kHz 的形状）。
///
/// pub(crate) 而不是私有：第 4 步「对比」（`calibration::compare`）必须给用户看
/// **求解器实际吃到的那条实测曲线**，只能走同一份 IR -> dB 口径；另写一份就是两个真相。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MeasuredCurve {
    /// 对数频率网格（严格升序；20 Hz .. min(20 kHz, 0.45 fs)）。
    pub(crate) grid: Vec<f64>,
    /// 每个网格点的幅度（dB，已减 1 kHz 处的值）。
    pub(crate) values_db: Vec<f64>,
    /// 曲线内容 sha256（对网格与数值的规范序列化；写进 solution 供对账）。
    pub(crate) sha256: String,
}

/// 对数频率网格：从 lo_hz 起按 octave 步进，最后一个点**正好**是 hi_hz（严格升序）。
fn log_grid(lo_hz: f64, hi_hz: f64, octave: f64) -> Vec<f64> {
    let ratio = 2f64.powf(octave);
    let mut grid = Vec::new();
    let mut freq = lo_hz;
    while freq < hi_hz {
        grid.push(freq);
        freq *= ratio;
    }
    grid.push(hi_hz);
    grid
}

/// 在 log 频率上线性插值（跳过 DC 频点；端点 hold）。
fn interpolate_log_f(freqs: &[f64], values: &[f64], freq_hz: f64) -> f64 {
    if freqs.len() < 3 || values.len() != freqs.len() {
        return 0.0;
    }
    let first = 1usize;
    let last = freqs.len() - 1;
    if freq_hz <= freqs[first] {
        return values[first];
    }
    if freq_hz >= freqs[last] {
        return values[last];
    }
    let mut low = first;
    let mut high = last;
    while high - low > 1 {
        let middle = (low + high) / 2;
        if freqs[middle] <= freq_hz {
            low = middle;
        } else {
            high = middle;
        }
    }
    let ratio = (freq_hz / freqs[low]).ln() / (freqs[high] / freqs[low]).ln();
    let t = ratio.clamp(0.0, 1.0);
    values[low] + t * (values[high] - values[low])
}

/// IR -> (频点 Hz, 幅度 dB)：零填充到 2 的幂做实数 FFT，取幅值。
fn ir_spectrum(ir: &[f64], sample_rate_hz: u32) -> (Vec<f64>, Vec<f64>) {
    let fs = f64::from(sample_rate_hz);
    let nfft = next_pow2_at_least(ir.len().max(4096));
    let spectrum = rfft(ir, nfft);
    let mut freqs = Vec::with_capacity(spectrum.len());
    let mut db = Vec::with_capacity(spectrum.len());
    for (index, bin) in spectrum.iter().enumerate() {
        freqs.push(index as f64 * fs / nfft as f64);
        db.push(20.0 * bin.abs().max(1e-12).log10());
    }
    (freqs, db)
}

/// 曲线内容摘要（确定性文本 -> sha256；solution 里记录它，测点变了就跟着变）。
fn curve_digest(grid: &[f64], values_db: &[f64]) -> String {
    let mut canonical = String::with_capacity(grid.len() * 40 + 32);
    canonical.push_str("khaen-calibration-measured-curve/v1\n");
    for (freq, db) in grid.iter().zip(values_db.iter()) {
        canonical.push_str(&format!("{freq:.17e}:{db:.17e};"));
    }
    sha256_hex(canonical.as_bytes())
}

/// 从一份 IR 算出相对 1 kHz 的幅度曲线（20 Hz .. min(20 kHz, 0.45 fs)）。
///
/// 为什么锚在 1 kHz：PEQ fit 的目标形状（prepare_target_for_source）也是"减掉参考频率处的
/// 值"之后的相对形状，两边同一锚点，残差才可比（与 cal-tools 的 L2 步骤同口径）。
///
/// pub(crate)：第 4 步对比端点复用同一条口径（见 `calibration::compare`）。
#[allow(dead_code)]
pub(crate) fn measured_curve(ir: &[f64], sample_rate_hz: u32) -> Result<MeasuredCurve, SolveError> {
    measured_curve_with_correction(ir, sample_rate_hz, None)
}

/// [`measured_curve`] 的频响修正版本：把 ADD 语义的校准曲线加到实测曲线上，
/// 再以 1 kHz 处的修正后响应为相对锚点（保证与目标曲线的相对形状同口径）。
pub(crate) fn measured_curve_with_correction(
    ir: &[f64],
    sample_rate_hz: u32,
    response_curve: Option<&MicResponseCurve>,
) -> Result<MeasuredCurve, SolveError> {
    if ir.is_empty() {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_QUALITY_CHECK,
            "the analysis produced an empty IR: refusing to solve without measured data",
        ));
    }
    let fs = f64::from(sample_rate_hz);
    let upper = (0.45 * fs).min(CURVE_MAX_HZ);
    if !upper.is_finite() || upper <= REFERENCE_FREQ_HZ * 2.0 {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_QUALITY_CHECK,
            format!(
                "sample rate {sample_rate_hz} Hz leaves only up to {upper} Hz of usable response; the solver needs at least {} Hz",
                REFERENCE_FREQ_HZ * 2.0
            ),
        ));
    }
    let (freqs, magnitudes_db) = ir_spectrum(ir, sample_rate_hz);
    let anchor = interpolate_log_f(&freqs, &magnitudes_db, REFERENCE_FREQ_HZ);
    if !anchor.is_finite() {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_QUALITY_CHECK,
            "the measured response at 1 kHz is not finite",
        ));
    }
    let grid = log_grid(CURVE_MIN_HZ, upper, CURVE_OCTAVE);
    let mut values_db = Vec::with_capacity(grid.len());
    for freq in &grid {
        let value = interpolate_log_f(&freqs, &magnitudes_db, *freq) - anchor;
        if !value.is_finite() {
            return Err(SolveError::new(
                E_SOLVE_MEASUREMENT,
                STAGE_QUALITY_CHECK,
                format!("the measured response at {freq} Hz is not finite"),
            ));
        }
        values_db.push(value);
    }
    if let Some(curve) = response_curve {
        let reference = curve.correction_db_at(REFERENCE_FREQ_HZ);
        for (freq, value) in grid.iter().zip(values_db.iter_mut()) {
            *value += curve.correction_db_at(*freq) - reference;
        }
    }
    let sha256 = curve_digest(&grid, &values_db);
    Ok(MeasuredCurve {
        grid,
        values_db,
        sha256,
    })
}

/// 读一份分析的 IR 产物（f32 小端）并复核分析报告记录的 sha256。
///
/// pub(crate)：第 4 步对比端点读同一份 IR 产物（同一份 sha256 复核，不另写一套）。
pub(crate) fn read_ir_f32le(path: &Path, recorded_sha256: &str) -> Result<Vec<f64>, SolveError> {
    let bytes = fs::read(path).map_err(|error| {
        SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_QUALITY_CHECK,
            format!("cannot read the analysis IR {}: {error}", path.display()),
        )
    })?;
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(recorded_sha256) {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_QUALITY_CHECK,
            format!(
                "the analysis IR {} hashes to {actual} but analysis/report.json records {recorded_sha256}: the IR was replaced after analysis, so it is not solved",
                path.display()
            ),
        ));
    }
    if bytes.len() % 4 != 0 {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_QUALITY_CHECK,
            format!(
                "the analysis IR {} is {} bytes, not a whole number of f32 samples",
                path.display(),
                bytes.len()
            ),
        ));
    }
    let frames = bytes.len() / 4;
    let mut samples = Vec::with_capacity(frames);
    for index in 0..frames {
        let chunk = &bytes[index * 4..index * 4 + 4];
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64);
    }
    Ok(samples)
}

// ---------------------------------------------------------------------------
// 组 -> 曲线分配
// ---------------------------------------------------------------------------

/// 一个通道落到哪个组、用哪条曲线。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ChannelTarget {
    /// DAC 通道号。
    dac: u16,
    /// 组 id（当前布局里真实存在的组）。
    group: String,
    /// 曲线 id。
    curve: String,
    /// 为什么选中这个组：`explicit_specific`（专用组）或 `fallback_all`（all）。
    selection_reason: &'static str,
    /// 是否由专用组（非 all）命中；单组 all 请求为 false。
    is_dedicated_override: bool,
    /// 专用组与 all 同时适用于该通道时，专用组是否优先于 all。
    overrides_all: bool,
}

const SELECTION_EXPLICIT_SPECIFIC: &str = "explicit_specific";
const SELECTION_FALLBACK_ALL: &str = "fallback_all";

/// 预算 HF 卫星 lane 的角色窗口：按布局派生组归属，不依赖已声明目标曲线（只声明 all 时
/// `assign_group_curves` 的记录组是 all，但不是扬声器的布局组角色）。
/// front -> Main 2 ms；surround/height -> Support 5 ms；sub（不在 HF 卫星列表）/custom/未知 ->
/// Main 2 ms 保守回退。只影响 HF 预响应门窗口。
fn budget_hf_lane_role(derivation: &GroupsDerivation, dac: u16) -> ChannelRole {
    let belongs = |group: &str| {
        derivation
            .group(group)
            .is_some_and(|view| view.channels.contains(&dac))
    };
    if belongs(GROUP_FRONT) {
        ChannelRole::Main
    } else if belongs(GROUP_SURROUND) || belongs(GROUP_HEIGHT) {
        ChannelRole::Support
    } else {
        ChannelRole::Main
    }
}

/// 按"最具体的组优先"把被处理通道分配到声明的曲线。
///
/// 组由当前布局派生（crate::calibration::targets）；一条通道可能同时属于 all 与其家族组
/// （front/surround/height/sub/custom），家族组更具体，所以优先。声明了但布局里没有的组
/// 直接失败（不静默忽略用户的选择）。
fn assign_group_curves(
    derivation: &GroupsDerivation,
    declared: &BTreeMap<String, String>,
    measured: &[u32],
) -> Result<Vec<ChannelTarget>, SolveError> {
    if derivation.layout.is_none() || derivation.groups.is_empty() {
        let reasons: Vec<String> = derivation.reasons.values().cloned().collect();
        return Err(SolveError::new(
            E_SOLVE_GROUP_UNKNOWN,
            STAGE_VALIDATE,
            format!(
                "the speaker layout is unavailable, so no group can be resolved (save an audio profile or write a channel model first): {}",
                reasons.join("; ")
            ),
        ));
    }
    let mut available: Vec<&str> = derivation.groups.iter().map(|view| view.id).collect();
    available.sort_unstable();
    for group in declared.keys() {
        if derivation.group(group).is_none() {
            return Err(SolveError::new(
                E_SOLVE_GROUP_UNKNOWN,
                STAGE_VALIDATE,
                format!(
                    "group {group:?} is declared in inputs.group_curves but the current layout only derives {available:?}"
                ),
            ));
        }
    }
    let specificity = [
        GROUP_FRONT,
        GROUP_SURROUND,
        GROUP_HEIGHT,
        GROUP_SUB,
        GROUP_CUSTOM,
        GROUP_ALL,
    ];
    let mut assignments = Vec::with_capacity(measured.len());
    for channel in measured {
        let dac = u16::try_from(*channel).map_err(|_| {
            SolveError::new(
                E_SOLVE_INPUT,
                STAGE_VALIDATE,
                format!("measured channel {channel} does not fit in a u16 DAC index"),
            )
        })?;
        for group in specificity {
            let Some(view) = derivation.group(group) else {
                continue;
            };
            let Some(curve) = declared.get(group) else {
                continue;
            };
            if !view.channels.contains(&dac) {
                continue;
            }
            let dedicated = group != GROUP_ALL;
            let overrides_all = dedicated
                && declared.contains_key(GROUP_ALL)
                && derivation
                    .group(GROUP_ALL)
                    .is_some_and(|view| view.channels.contains(&dac));
            assignments.push(ChannelTarget {
                dac,
                group: group.to_string(),
                curve: curve.clone(),
                selection_reason: if dedicated {
                    SELECTION_EXPLICIT_SPECIFIC
                } else {
                    SELECTION_FALLBACK_ALL
                },
                is_dedicated_override: dedicated,
                overrides_all,
            });
            break;
        }
    }
    Ok(assignments)
}

/// 结构化的组映射预览（加法字段）：完全来自本次实际 assignment 与已成功的组拟合。
///
/// processed = 本次实际分配并拟合的通道；unprocessed = 有实测但没有任何声明组适用、
/// 本步骤不为其生成校正的通道（保留模型已有校正，不静默移除）。
fn group_mapping_preview(
    declared: &BTreeMap<String, String>,
    assignments: &[ChannelTarget],
    fitted_groups: &BTreeSet<String>,
    measured: &[u32],
) -> Value {
    let mut ordered: Vec<&ChannelTarget> = assignments.iter().collect();
    ordered.sort_by_key(|assignment| assignment.dac);
    let processed: BTreeSet<u16> = ordered.iter().map(|assignment| assignment.dac).collect();
    let channels: Vec<Value> = ordered
        .iter()
        .map(|assignment| {
            json!({
                "dac": assignment.dac,
                "name": channel_name(assignment.dac),
                "assigned_group": assignment.group,
                "curve_id": assignment.curve,
                "fit_executed": fitted_groups.contains(&assignment.group),
                "selection_reason": assignment.selection_reason,
                "is_dedicated_override": assignment.is_dedicated_override,
                "overrides_all": assignment.overrides_all,
            })
        })
        .collect();
    let unprocessed_channels: Vec<Value> = measured
        .iter()
        .filter_map(|channel| u16::try_from(*channel).ok())
        .filter(|dac| !processed.contains(dac))
        .collect::<BTreeSet<u16>>()
        .into_iter()
        .map(|dac| {
            json!({
                "dac": dac,
                "name": channel_name(dac),
                "preserved_model_correction": true,
            })
        })
        .collect();
    json!({
        "declared_groups": declared.keys().cloned().collect::<Vec<String>>(),
        "channels": channels,
        "unprocessed_channels": unprocessed_channels,
    })
}

// ---------------------------------------------------------------------------
// 目标曲线（工程目录 -> designer TargetCurve，求解采样率）
// ---------------------------------------------------------------------------

/// 一条已校验、已按求解采样率导入的目标曲线。
#[derive(Clone, Debug)]
struct LoadedTarget {
    /// 曲线 id（= 内容 sha256）。
    curve_id: String,
    /// 曲线文件里的 sha256（与 id 同值；回读时已核对）。
    curve_sha256: String,
    /// designer 的 canonical points sha256（第 2 步落盘时算的）。
    points_sha256: String,
    /// designer 的 TargetCurve（runtime_rate = 求解采样率）。
    target: TargetCurve,
    /// designer 的 target sha256（= 求解采样率下的曲线身份）。
    target_sha256: String,
}

/// 读一条曲线文件并导入成求解采样率下的 TargetCurve。
///
/// 失败码故意分开：文件不存在 / 文件不可信 / 组不匹配 / 内容被 designer 拒收（后者用求解器
/// 自己的 E_TARGET_CURVE_INVALID，REST 可以直接把它当 400 语义错误）。
fn load_group_target(
    project_dir: &Path,
    group: &str,
    curve_id: &str,
    sample_rate_hz: u32,
) -> Result<LoadedTarget, SolveError> {
    let path = project_dir
        .join(TARGETS_DIR)
        .join(format!("{curve_id}.json"));
    let file = match read_curve_file(&path) {
        Ok(file) => file,
        Err(CurveReadError::NotFound) => {
            return Err(SolveError::new(
                E_SOLVE_CURVE_MISSING,
                STAGE_SOLVE_G,
                format!(
                    "group {group:?} refers to target curve {curve_id}, but {} does not exist: create the curve first (POST /api/calibration/target-curves)",
                    path.display()
                ),
            ))
        }
        Err(CurveReadError::Corrupt(reason)) => {
            return Err(SolveError::new(
                E_SOLVE_CURVE_STORE,
                STAGE_SOLVE_G,
                format!("target curve {curve_id} is not usable: {reason}"),
            ))
        }
    };
    if file.id != curve_id {
        return Err(SolveError::new(
            E_SOLVE_CURVE_STORE,
            STAGE_SOLVE_G,
            format!(
                "{} contains curve id {} but the inputs refer to {curve_id}: refusing to solve with a curve that is not the one asked for",
                path.display(),
                file.id
            ),
        ));
    }
    if file.content.group != group {
        return Err(SolveError::new(
            E_SOLVE_CURVE_GROUP_MISMATCH,
            STAGE_SOLVE_G,
            format!(
                "target curve {curve_id} belongs to group {:?} but inputs.group_curves binds it to group {group:?}",
                file.content.group
            ),
        ));
    }
    let target = crate::calibration::targets::import_curve_at_rate(&file.content, sample_rate_hz)
        .map_err(|error| {
            SolveError::new(
                E_TARGET_CURVE_INVALID,
                STAGE_SOLVE_G,
                format!(
                    "target curve {curve_id} (group {group:?}) is rejected by the designer import gate at {sample_rate_hz} Hz: {error}"
                ),
            )
        })?;
    let target_sha256 = target.target_sha256().to_string();
    Ok(LoadedTarget {
        curve_id: curve_id.to_string(),
        curve_sha256: file.sha256,
        points_sha256: file.content.points_sha256,
        target,
        target_sha256,
    })
}

// ---------------------------------------------------------------------------
// PEQ 拟合（每个组一次 fit：同一组的通道共用一条目标曲线）
// ---------------------------------------------------------------------------

/// 一个组的拟合产物。
struct GroupFit {
    /// 该组的拟合设计（channel.index 已改写成 DAC 号）。
    design: PeqDesign,
    /// 每通道的拟合统计（键 = DAC 号；写进 solution）。
    stats: BTreeMap<u16, Value>,
    /// 求解器报告的 warnings（进 solution，不静默丢弃）。
    warnings: Vec<String>,
}

/// 通道名（PEQ fit 契约：^[A-Z][A-Z0-9]*$）。
fn channel_name(dac: u16) -> String {
    format!("CH{dac}")
}

/// 一条拟合统计的 JSON（只用求解器报告里已有的字段，不编数值）。
fn fit_stat_json(report: &khaen_calibration::peq_fit::ChannelFitReport) -> Value {
    let wide = report.wide_residual_after_p.as_ref().map(|stats| {
        json!({
            "rms_after_db": stats.rms_after_db,
            "max_after_db": stats.max_after_db,
        })
    });
    // 求解器按真实设计测点报告的 role/weight/残差原样进 solution；有效权重不只停在请求里。
    // 只收 design：validation/holdout 是独立评估，它的曲线变化不应改变设计侧统计（既有不变量）。
    let design_position_residuals: Vec<Value> = report
        .modal_residual_per_position
        .iter()
        .filter(|position| position.role == "design")
        .map(|position| {
            json!({
                "label": position.label,
                "role": position.role,
                "weight": position.weight,
                "modal_rms_before_db": position.modal_rms_before_db,
                "modal_rms_after_peq_db": position.modal_rms_after_peq_db,
                "modal_rms_after_p_db": position.modal_rms_after_p_db,
                "modal_max_after_p_db": position.modal_max_after_p_db,
                "rule_2a_pass": position.rule_2a_pass,
                "rule_2b_pass": position.rule_2b_pass,
            })
        })
        .collect();
    json!({
        "band_count": report.band_count,
        "modal_band_count": report.modal_band_count,
        "wide_band_count": report.wide_band_count,
        "shelf_count": report.shelf_count,
        "work_band_hz": [report.work_band_hz[0], report.work_band_hz[1]],
        "trim_db": report.trim_db,
        "predicted_peak_dbfs": report.predicted_peak_dbfs,
        "headroom_db": report.headroom_db,
        "headroom_pass": report.headroom_pass,
        "boost_limits_pass": report.boost_limits_pass,
        "rule_2a_pass": report.rule_2a_pass,
        "rule_2b_pass": report.rule_2b_pass,
        "modal_residual_after_p": {
            "rms_after_db": report.modal_residual_after_p.rms_after_db,
            "max_after_db": report.modal_residual_after_p.max_after_db,
        },
        "wide_residual_after_p": wide,
        "design_position_residuals": design_position_residuals,
        "target_fir_taps": report.target_fir_taps,
        "target_fir_max_deviation_db": report.target_fir_max_deviation_db,
        "target_fir_max_positive_db": report.target_fir_max_positive_db,
    })
}

/// 一个真实多点测点的已解析声明（position_id 是分析产物的身份，label 是 positions/PEQ 的身份）。
#[derive(Clone, Debug, PartialEq)]
struct ResolvedPosition {
    position_id: String,
    label: String,
    role: &'static str,
    weight: f64,
}

impl ResolvedPosition {
    fn is_holdout(&self) -> bool {
        self.role == "validation"
    }
}

/// 分析产物的测点形态：旧单点（全部没有 position_id）或全部带 position_id 的多点。
#[derive(Clone, Debug, PartialEq)]
enum IrPositioning {
    Legacy,
    Multipoint(Vec<ResolvedPosition>),
}

/// 多点实测曲线：position_id -> (DAC -> 该测点该通道自己的幅度曲线)。
type MeasuredByPosition = BTreeMap<String, BTreeMap<u16, MeasuredCurve>>;

/// fit_group 的实测输入：旧单点继续吃一张按通道的曲线表；多点吃真实测点 x 通道。
enum FitMeasurement<'a> {
    Legacy(&'a BTreeMap<u16, MeasuredCurve>),
    Multipoint {
        positions: &'a [ResolvedPosition],
        measured: &'a MeasuredByPosition,
    },
}

/// 判定分析 IR 的测点形态，并把多点元数据解析成真实测点（按 position_id 排序）。
///
/// 只接受两种完整形态：
/// - 旧单点：所有 IR 都没有 position_id，也没有任何其它 position_* 字段；
/// - 多点：所有 IR 都有 position_id，同 (channel, position_id) 唯一，同一测点跨通道元数据一致。
///
/// 混合、孤儿元数据、重复身份、非法角色/权重/标签都是结构化输入错误，绝不静默覆盖。
fn classify_ir_positions(irs: &[IrArtifact]) -> Result<IrPositioning, String> {
    let mut saw_legacy = false;
    let mut positions: BTreeMap<String, ResolvedPosition> = BTreeMap::new();
    let mut seen_pairs: BTreeSet<(u32, String)> = BTreeSet::new();
    for ir in irs {
        if ir.position_id.is_none()
            && (ir.position_label.is_some()
                || ir.position_role.is_some()
                || ir.position_weight.is_some())
        {
            return Err(format!(
                "ambiguous position metadata: channel {} has no position_id but carries position_* fields ({}); orphan metadata is rejected",
                ir.channel,
                ir.path.display()
            ));
        }
        let Some(position_id) = ir.position_id.as_deref() else {
            if !positions.is_empty() {
                return Err(format!(
                    "mixed position metadata: channel {} at {} has no position_id while other IRs carry position metadata; single-point and multipoint captures cannot be mixed",
                    ir.channel,
                    ir.path.display()
                ));
            }
            saw_legacy = true;
            continue;
        };
        if saw_legacy {
            return Err(format!(
                "mixed position metadata: channel {} at {} carries position_id {position_id:?} while other IRs have no position metadata; single-point and multipoint captures cannot be mixed",
                ir.channel,
                ir.path.display()
            ));
        }
        if !seen_pairs.insert((ir.channel, position_id.to_string())) {
            return Err(format!(
                "duplicate (channel {}, position {:?}) IR in the analysis output; refusing to overwrite {}",
                ir.channel,
                position_id,
                ir.path.display()
            ));
        }
        let role = match ir.position_role.as_deref() {
            None | Some("design") => "design",
            Some("validation") => "validation",
            Some(other) => {
                return Err(format!(
                    "multipoint position {position_id:?} has unknown role {other:?}; expected \"design\" or \"validation\""
                ))
            }
        };
        let weight = ir.position_weight.unwrap_or(1.0);
        let label = ir
            .position_label
            .clone()
            .unwrap_or_else(|| position_id.to_string());
        let declared = if role == "validation" {
            MultipointPosition::validation(&label, weight)
        } else {
            MultipointPosition::design(&label, weight)
        };
        if let Err(error) = declared {
            return Err(format!(
                "multipoint position {position_id:?} (label {label:?}, role {role:?}, weight {weight}) is invalid: {error}"
            ));
        }
        let resolved = ResolvedPosition {
            position_id: position_id.to_string(),
            label,
            role,
            weight,
        };
        if let Some(previous) = positions.get(position_id) {
            if previous != &resolved {
                return Err(format!(
                    "multipoint position {position_id:?} has conflicting metadata across its IRs: label/role/weight must be identical on every channel"
                ));
            }
        } else {
            positions.insert(position_id.to_string(), resolved);
        }
    }
    if positions.is_empty() {
        Ok(IrPositioning::Legacy)
    } else {
        Ok(IrPositioning::Multipoint(positions.into_values().collect()))
    }
}

/// 用真实测点声明 + 每测点每通道自己的实测曲线构造 PEQ fit 输入。
///
/// 返回的 plan.positions 与返回的 PositionCurve 都来自同一批真实测点；validation 曲线只作
/// holdout（由 fit_peq 依据 plan 角色拆分，不在这里重实现），不会拿 design 曲线去别名顶替。
fn build_multipoint_fit_inputs(
    project: &str,
    layout: &str,
    sample_rate_hz: u32,
    channels: &[ChannelTarget],
    positions: &[ResolvedPosition],
    measured: &MeasuredByPosition,
) -> Result<(MultipointPlan, Vec<PositionCurve>), SolveError> {
    let names: Vec<String> = channels
        .iter()
        .map(|channel| channel_name(channel.dac))
        .collect();
    let mut plan_positions = Vec::with_capacity(positions.len());
    for position in positions {
        let declared = if position.is_holdout() {
            MultipointPosition::validation(&position.label, position.weight)
        } else {
            MultipointPosition::design(&position.label, position.weight)
        }
        .map_err(|error| {
            SolveError::new(
                E_SOLVE_MEASUREMENT,
                STAGE_SOLVE_G,
                format!(
                    "multipoint position {:?} (label {:?}, role {:?}, weight {}) cannot be declared: {error}",
                    position.position_id, position.label, position.role, position.weight
                ),
            )
        })?;
        plan_positions.push(declared.with_mic_orientation(MIC_ORIENTATION));
    }
    let plan = MultipointPlan {
        session_id: project.to_string(),
        layout: layout.to_string(),
        sample_rate_hz,
        participants: names
            .first()
            .cloned()
            .map(|name| vec![name])
            .unwrap_or_default(),
        common_d0: Default::default(),
        phase_ref: PHASE_REF.to_string(),
        positions: plan_positions,
    };
    plan.validate().map_err(|error| {
        let actual_positions = positions
            .iter()
            .map(|position| {
                format!(
                    "{:?} (label {:?}, role {:?}, weight {})",
                    position.position_id, position.label, position.role, position.weight
                )
            })
            .collect::<Vec<String>>()
            .join("; ");
        let design_count = positions.iter().filter(|position| !position.is_holdout()).count();
        let validation_count = positions.len() - design_count;
        SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_SOLVE_G,
            format!(
                "the multipoint plan derived from the measurement is not valid ({error}); actual positions from the measurement: [{actual_positions}] ({design_count} design, {validation_count} validation/holdout); at least one design position is required and validation/holdout is optional"
            ),
        )
    })?;
    let mut curves = Vec::with_capacity(positions.len() * channels.len());
    for position in positions {
        let Some(at_position) = measured.get(&position.position_id) else {
            return Err(SolveError::new(
                E_SOLVE_MEASUREMENT,
                STAGE_SOLVE_G,
                format!(
                    "multipoint position {:?} has no measured curve at all",
                    position.position_id
                ),
            ));
        };
        for (channel, name) in channels.iter().zip(names.iter()) {
            let Some(curve) = at_position.get(&channel.dac) else {
                return Err(SolveError::new(
                    E_SOLVE_MEASUREMENT,
                    STAGE_SOLVE_G,
                    format!(
                        "channel {} has no measured curve at multipoint position {:?} (label {:?}); every requested channel needs its own measurement at every real position",
                        channel.dac, position.position_id, position.label
                    ),
                ));
            };
            let points: Vec<CurvePoint> = curve
                .grid
                .iter()
                .zip(curve.values_db.iter())
                .map(|(freq, db)| CurvePoint::new(*freq, *db))
                .collect();
            curves.push(PositionCurve::new(
                position.label.clone(),
                name.clone(),
                points,
            ));
        }
    }
    Ok((plan, curves))
}

/// 每个被求解通道在每个真实多点测点都必须有实测曲线；缺一即结构化失败，不补造、不别名。
fn ensure_multipoint_coverage(
    assignments: &[ChannelTarget],
    positions: &[ResolvedPosition],
    measured: &MeasuredByPosition,
) -> Result<(), SolveError> {
    for position in positions {
        let Some(at_position) = measured.get(&position.position_id) else {
            return Err(SolveError::new(
                E_SOLVE_MEASUREMENT,
                STAGE_SOLVE_G,
                format!(
                    "multipoint position {:?} has no measured curve at all",
                    position.position_id
                ),
            ));
        };
        for assignment in assignments {
            if !at_position.contains_key(&assignment.dac) {
                return Err(SolveError::new(
                    E_SOLVE_MEASUREMENT,
                    STAGE_SOLVE_G,
                    format!(
                        "channel {} has no measured curve at multipoint position {:?} (label {:?}); every requested channel needs its own measurement at every real position",
                        assignment.dac, position.position_id, position.label
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// 对一个组的通道做一次 PEQ fit（目标 = 该组用户曲线；来源 = UserCurve）。
fn fit_group(
    project: &str,
    layout: &str,
    sample_rate_hz: u32,
    target: &LoadedTarget,
    channels: &[ChannelTarget],
    measured: &FitMeasurement<'_>,
) -> Result<GroupFit, SolveError> {
    if channels.is_empty() {
        return Err(SolveError::new(
            E_SOLVE_NO_CHANNELS,
            STAGE_SOLVE_G,
            "a group without channels cannot be fitted",
        ));
    }
    let first = &channels[0];
    let names: Vec<String> = channels
        .iter()
        .map(|channel| channel_name(channel.dac))
        .collect();
    let (plan, curves) = match measured {
        FitMeasurement::Legacy(measured) => {
            let design_position = MultipointPosition::design(DESIGN_POSITION, 1.0)
                .map(|position| position.with_mic_orientation(MIC_ORIENTATION))
                .map_err(|error| {
                    SolveError::new(
                        E_SOLVE_FIT,
                        STAGE_SOLVE_G,
                        format!("cannot declare the design position {DESIGN_POSITION:?}: {error}"),
                    )
                })?;
            let plan = MultipointPlan {
                session_id: project.to_string(),
                layout: layout.to_string(),
                sample_rate_hz,
                participants: vec![names[0].clone()],
                common_d0: Default::default(),
                phase_ref: PHASE_REF.to_string(),
                // 原生 design-only：单点实测仅作为设计输入；不再伪造 validation/holdout 点。
                positions: vec![design_position],
            };
            plan.validate().map_err(|error| {
                SolveError::new(
                    E_SOLVE_FIT,
                    STAGE_SOLVE_G,
                    format!("the PEQ fit plan is not valid: {error}"),
                )
            })?;
            // 原生单点：只给 D1 设计曲线；validation/holdout 可选，不借位。
            let mut curves = Vec::with_capacity(channels.len());
            for (channel, name) in channels.iter().zip(names.iter()) {
                let Some(curve) = measured.get(&channel.dac) else {
                    return Err(SolveError::new(
                        E_SOLVE_MEASUREMENT,
                        STAGE_SOLVE_G,
                        format!("channel {} has no measured curve", channel.dac),
                    ));
                };
                let points: Vec<CurvePoint> = curve
                    .grid
                    .iter()
                    .zip(curve.values_db.iter())
                    .map(|(freq, db)| CurvePoint::new(*freq, *db))
                    .collect();
                curves.push(PositionCurve::new(DESIGN_POSITION, name.clone(), points));
            }
            (plan, curves)
        }
        FitMeasurement::Multipoint {
            positions,
            measured,
        } => build_multipoint_fit_inputs(
            project,
            layout,
            sample_rate_hz,
            channels,
            positions,
            measured,
        )?,
    };
    let options = PeqFitOptions {
        // 声明：measure-only 链路还没有 design scope 质量报告，代之以第 2 步的质量门。
        require_design_quality: false,
        require_position_minimums: false,
        ..PeqFitOptions::default()
    };
    let request = PeqFitRequest::new(&plan, &target.target, &curves)
        .with_options(options)
        .with_target_source(TargetSource::UserCurve);
    let output = fit_peq(&request).map_err(|error| {
        // 目标曲线非法：**原样**透传求解器的稳定码（不改成 E_SOLVE_FIT，也不降级）。
        let code = if error.code() == E_TARGET_CURVE_INVALID {
            E_TARGET_CURVE_INVALID
        } else {
            E_SOLVE_FIT
        };
        // fit_peq 的稳定码/原因保持原样；daemon 只补上本次请求里真实存在的分组、
        // 通道与多点身份，用户才看得出是哪个组/通道/测点不合格，而不是只有一个码。
        let channel_context = channels
            .iter()
            .map(|item| format!("{} (dac {})", channel_name(item.dac), item.dac))
            .collect::<Vec<String>>()
            .join(", ");
        let position_context = match measured {
            FitMeasurement::Legacy(_) => {
                "single-point measurement (no multipoint position_id)".to_string()
            }
            FitMeasurement::Multipoint { positions, .. } => positions
                .iter()
                .map(|position| {
                    format!(
                        "position_id {:?}, label {:?}, role {:?}, weight {}",
                        position.position_id, position.label, position.role, position.weight
                    )
                })
                .collect::<Vec<String>>()
                .join("; "),
        };
        SolveError::new(
            code,
            STAGE_SOLVE_G,
            format!(
                "PEQ fit failed for group {:?}; channels [{channel_context}]; positions [{position_context}]; solver reason {}: {}",
                first.group,
                error.code(),
                error.message
            ),
        )
    })?;
    let mut design = output.peq.clone();
    for channel in &mut design.channels {
        let dac = channels
            .iter()
            .find(|item| channel_name(item.dac) == channel.name)
            .map(|item| item.dac)
            .ok_or_else(|| {
                SolveError::new(
                    E_SOLVE_FIT,
                    STAGE_SOLVE_G,
                    format!(
                        "the PEQ fit reported channel {:?}, which was not part of the request",
                        channel.name
                    ),
                )
            })?;
        channel.index = u32::from(dac);
    }
    let mut stats = BTreeMap::new();
    for report in &output.report.channels {
        if let Some(item) = channels
            .iter()
            .find(|item| channel_name(item.dac) == report.name)
        {
            stats.insert(item.dac, fit_stat_json(report));
        }
    }
    Ok(GroupFit {
        design,
        stats,
        warnings: output.report.warnings.clone(),
    })
}

// ---------------------------------------------------------------------------
// manifest 封存（sha256sum 清单：追加/刷新 solution/ 与 plan/，复核其余行）
// ---------------------------------------------------------------------------

/// 封存工程根 manifest.sha256：保留并复核已有行，刷新 refreshed 里的路径，按路径排序写出。
fn seal_manifest(
    project_dir: &Path,
    refreshed: &[&str],
) -> Result<(PathBuf, String, String), SolveError> {
    let manifest_path = project_dir.join(PROJECT_MANIFEST_FILE);
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    if manifest_path.is_file() {
        let text = fs::read_to_string(&manifest_path).map_err(|error| {
            SolveError::new(
                E_SOLVE_MANIFEST,
                STAGE_BUNDLE,
                format!(
                    "cannot read the project manifest {}: {error}",
                    manifest_path.display()
                ),
            )
        })?;
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let Some((sha256, relative)) = line.split_once("  ") else {
                return Err(SolveError::new(
                    E_SOLVE_MANIFEST,
                    STAGE_BUNDLE,
                    format!(
                        "project manifest {} line {} is not \"<sha256>  <relative path>\"",
                        manifest_path.display(),
                        index + 1
                    ),
                ));
            };
            let relative = relative.trim();
            validate_relative_path(relative)?;
            if refreshed.contains(&relative) {
                continue;
            }
            let path = project_dir.join(relative);
            let bytes = fs::read(&path).map_err(|error| {
                SolveError::new(
                    E_SOLVE_MANIFEST,
                    STAGE_BUNDLE,
                    format!("the project manifest lists {relative} but it cannot be read: {error}"),
                )
            })?;
            let actual = sha256_hex(&bytes);
            if !actual.eq_ignore_ascii_case(sha256.trim()) {
                return Err(SolveError::new(
                    E_SOLVE_MANIFEST,
                    STAGE_BUNDLE,
                    format!(
                        "the project manifest lists {relative} with sha256 {}, but the file hashes to {actual}: the project was modified after it was sealed",
                        sha256.trim()
                    ),
                ));
            }
            entries.insert(relative.to_string(), actual);
        }
    }
    for relative in refreshed {
        validate_relative_path(relative)?;
        let path = project_dir.join(relative);
        let bytes = fs::read(&path).map_err(|error| {
            SolveError::new(
                E_SOLVE_MANIFEST,
                STAGE_BUNDLE,
                format!("cannot read {relative} to seal it: {error}"),
            )
        })?;
        entries.insert((*relative).to_string(), sha256_hex(&bytes));
    }
    let mut text = String::with_capacity(entries.len() * 90);
    for (relative, sha256) in &entries {
        text.push_str(sha256);
        text.push_str("  ");
        text.push_str(relative);
        text.push('\n');
    }
    fs::write(&manifest_path, text.as_bytes()).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_BUNDLE,
            format!(
                "cannot write the project manifest {}: {error}",
                manifest_path.display()
            ),
        )
    })?;
    let sha256 = sha256_hex(text.as_bytes());
    Ok((manifest_path, text, sha256))
}

/// 只接受普通相对路径（无盘符/无 .. /无绝对路径）。
fn validate_relative_path(relative: &str) -> Result<(), SolveError> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return Err(SolveError::new(
            E_SOLVE_MANIFEST,
            STAGE_BUNDLE,
            format!("manifest path {relative:?} must be relative to the project directory"),
        ));
    }
    let mut normal = !relative.is_empty();
    for component in candidate.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            normal = false;
            break;
        }
    }
    if !normal {
        return Err(SolveError::new(
            E_SOLVE_MANIFEST,
            STAGE_BUNDLE,
            format!("manifest path {relative:?} must be a plain relative path"),
        ));
    }
    Ok(())
}

/// 扫频声明 JSON（solution 回显；与 StimulusSpec 字段一一对应）。
fn stimulus_json(spec: &StimulusSpec) -> Value {
    json!({
        "sample_rate_hz": spec.sample_rate_hz,
        "start_hz": spec.start_hz,
        "end_hz": spec.end_hz,
        "seconds": spec.seconds,
        "level_dbfs": spec.level_dbfs,
        "fade_ms": spec.fade_ms,
        "repeats": spec.repeats,
        "repeat_gap_seconds": spec.repeat_gap_seconds,
        "pre_seconds": spec.pre_seconds,
        "post_seconds": spec.post_seconds,
        "tail_s": spec.tail_s,
    })
}

// ---------------------------------------------------------------------------
// 主流水线：validate -> quality_check -> solve_g -> compile -> bundle
// ---------------------------------------------------------------------------

/// 对账分析产物：目前求解器只吃「单测点、每通道一条 IR」。
///
/// 多测点分析会给同一通道产出多条 IR（`ir/positions/<position>/ch<N>.f32`）；下游的
/// `BTreeMap<channel, _>` 会静默覆盖先写的那条。多点加权合入求解器之前，这里先把它挡成
/// 结构化失败，绝不丢数据。纯函数，错误文本只描述输入本身。
pub(crate) fn ensure_one_ir_per_channel(irs: &[IrArtifact]) -> Result<(), String> {
    let mut seen: BTreeMap<u32, &IrArtifact> = BTreeMap::new();
    for ir in irs {
        if let Some(previous) = seen.insert(ir.channel, ir) {
            return Err(format!(
                "multiple positions detected for channel {} ({} at {} and {} at {}): multi-position solve is not wired yet; refusing to overwrite the per-channel IR map",
                ir.channel,
                previous.position_id.as_deref().unwrap_or("<unpositioned>"),
                previous.path.display(),
                ir.position_id.as_deref().unwrap_or("<unpositioned>"),
                ir.path.display(),
            ));
        }
        // 任何没有 position_id 的 position_* 字段都说明元数据自相矛盾；不猜它属于哪个测点。
        if ir.position_id.is_none()
            && (ir.position_label.is_some()
                || ir.position_role.is_some()
                || ir.position_weight.is_some())
        {
            return Err(format!(
                "ambiguous position metadata for channel {} at {}: position label/role/weight present without position_id; multi-position solve is not wired yet; refusing to solve",
                ir.channel,
                ir.path.display(),
            ));
        }
    }
    let mut positioned: BTreeSet<&str> = BTreeSet::new();
    let mut unpositioned = false;
    for ir in irs {
        match ir.position_id.as_deref() {
            Some(position_id) => {
                positioned.insert(position_id);
            }
            None => unpositioned = true,
        }
    }
    if positioned.len() > 1 || (positioned.len() == 1 && unpositioned) {
        let mut described: Vec<String> = positioned.iter().map(|id| (*id).to_string()).collect();
        if unpositioned {
            described.push("<unpositioned>".to_string());
        }
        return Err(format!(
            "multiple positions detected in the analysis IRs ({}): multi-position solve is not wired yet; refusing to solve a single-position plan",
            described.join(", "),
        ));
    }
    Ok(())
}

/// 求解一个工程（声明式入口）：request.stimulus 就是本次测量的完整声明。
///
/// 调用方（REST/backend）负责提供当前布局派生出的组
/// （crate::calibration::targets::groups_from_state）；本函数只做"布局 -> 组 -> 曲线"的
/// 分配与求解，不读 daemon 状态、不开设备、不出声。
///
/// 这个入口**不读**测量回执：SolveRequest 里的 stimulus 是调用方给的声明。需要"缺省字段从
/// 回执推导的 job 路径走 solve_project_with_stimulus。
///
/// 幂等：同输入（同测量字节、同曲线、同 stimulus/block_size/channels）反复调用得到逐字节
/// 相同的 plan.bin 与 solution.json。
///
/// 多测点产物（同一通道多条 IR）在这里就挡成 E_SOLVE_MEASUREMENT / solve_g，不静默覆盖。
pub fn solve_project(
    project_dir: &Path,
    request: &SolveRequest,
    derivation: &GroupsDerivation,
) -> Result<SolveOutcome, SolveError> {
    solve_project_with_stimulus(
        project_dir,
        request,
        derivation,
        &StimulusResolution::declared(request.stimulus),
    )
}

/// 求解一个工程（job 入口）：stimulus 的缺省值由调用方按测量回执解析好后传进来。
///
/// 为什么多这一层：请求里没给的 stimulus 字段必须从 projects/<id>/measurement/tool-receipt.json
/// 推导（尤其是 pre_seconds = 回执 sweep.pre_seconds + devices.settle_ms/1000，见
/// resolve_stimulus），而 SolveRequest 里的 stimulus 是"请求 + 分析缺省"的合成值，分不出
/// "显式写 1.5"与"缺省 1.5"这两种情况——所以要带上逐字段来源（StimulusResolution），一起
/// 记进 solution.json 的 inputs.stimulus / stimulus_source / notes。
///
/// 幂等性同 solve_project：回执字节也是输入之一（同回执 + 同请求 -> 逐字节相同的产物）。
pub fn solve_project_with_stimulus(
    project_dir: &Path,
    request: &SolveRequest,
    derivation: &GroupsDerivation,
    stimulus: &StimulusResolution,
) -> Result<SolveOutcome, SolveError> {
    // ---- validate ----
    if !is_valid_project_id(&request.project) {
        return Err(SolveError::new(
            E_SOLVE_INPUT,
            STAGE_VALIDATE,
            format!(
                "request.project {:?} is not a valid project id",
                request.project
            ),
        ));
    }
    if !project_dir.is_dir() {
        return Err(SolveError::new(
            E_SOLVE_PROJECT,
            STAGE_VALIDATE,
            format!(
                "the project directory {} does not exist: run the measure-only job first",
                project_dir.display()
            ),
        ));
    }
    let measurement_index_path = project_dir
        .join(PROJECT_MEASUREMENT_DIR)
        .join(PROJECT_MEASUREMENT_INDEX);
    if !measurement_index_path.is_file() {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_VALIDATE,
            format!(
                "the project has no measurement index at {}: run the measure-only job first",
                measurement_index_path.display()
            ),
        ));
    }

    // ---- quality_check：与第 2 步同一条分析函数；质量门不过就失败，不硬算 ----
    let analysis_request = AnalysisRequest {
        stimulus: stimulus.spec,
        thresholds: QualityThresholds::default(),
        channels: None,
    };
    let frozen_calibration = request.mic_calibration.clone().unwrap_or_else(|| {
        FrozenMicCalibration::legacy(
            "solve request carries no frozen microphone calibration (legacy snapshot)",
        )
    });
    let spl_calibration = SplCalibration {
        calibrated: frozen_calibration.calibrated,
        offset_db: frozen_calibration.offset_db,
        source: frozen_calibration.source.clone(),
        mic_sens_factor_db: frozen_calibration.mic_sens_factor_db,
        mic_sensitivity_dbv_per_pa: frozen_calibration.mic_sensitivity_dbv_per_pa,
        interface_gain_db: frozen_calibration.interface_gain_db,
        adc_reference_dbv: frozen_calibration.adc_reference_dbv,
        mic_cal_sha256: frozen_calibration.mic_cal_sha256.clone(),
        interface_cal_sha256: frozen_calibration.interface_cal_sha256.clone(),
        reasons: frozen_calibration.reasons.clone(),
    };
    let analysis =
        analyze_project_with_calibration(project_dir, &analysis_request, &spl_calibration)
            .map_err(|error| {
                SolveError::new(
                    error.code(),
                    STAGE_QUALITY_CHECK,
                    format!("analysis failed: {}", error.message()),
                )
            })?;
    if analysis.project != request.project {
        return Err(SolveError::new(
            E_SOLVE_PROJECT,
            STAGE_QUALITY_CHECK,
            format!(
                "the measurement index belongs to project {:?}, but the request solves project {:?}",
                analysis.project, request.project
            ),
        ));
    }
    if !analysis.pass {
        let failures: Vec<String> = analysis.report["verdict"]["failures"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        format!(
                            "channel {} check {}: {}",
                            item["channel"],
                            item["check"].as_str().unwrap_or("?"),
                            item["detail"].as_str().unwrap_or("")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        // 失败检查已带 channel/check/detail；再补上本次分析产物里真实存在的通道与
        // 测点身份（旧单点没有 position_id/label 时明确说明，不编造位置）。
        let failing_channels: BTreeSet<u32> = analysis.irs.iter().map(|ir| ir.channel).collect();
        let failing_positions: BTreeSet<String> = analysis
            .irs
            .iter()
            .filter_map(|ir| match (&ir.position_id, &ir.position_label) {
                (Some(id), Some(label)) => Some(format!("position_id {id:?}, label {label:?}")),
                (Some(id), None) => Some(format!("position_id {id:?}, label unavailable")),
                (None, Some(label)) => Some(format!("position_id unavailable, label {label:?}")),
                (None, None) => None,
            })
            .collect();
        let position_context = if failing_positions.is_empty() {
            "no position_id/position_label on the measured IRs (legacy single-point)".to_string()
        } else {
            failing_positions
                .into_iter()
                .collect::<Vec<String>>()
                .join("; ")
        };
        return Err(SolveError::new(
            E_SOLVE_QUALITY,
            STAGE_QUALITY_CHECK,
            format!(
                "the measurement does not pass the quality gate, so nothing is solved ({} failing check(s)): {}; measured channels {:?}; positions [{}]",
                failures.len(),
                failures.join("; "),
                failing_channels,
                position_context
            ),
        ));
    }

    // ---- solve_g：读 IR -> 幅度曲线 -> 按组取曲线 -> PEQ fit ----
    // 两种完整形态：旧单点（没有 position_id，所有 position_* 都要没有）或真实多点
    // （所有 IR 都带 position_id）。混合/孤儿元数据/重复身份由 classify_ir_positions 拒绝。
    let positioning = classify_ir_positions(&analysis.irs)
        .map_err(|message| SolveError::new(E_SOLVE_MEASUREMENT, STAGE_SOLVE_G, message))?;
    if request.fir.is_some() && matches!(positioning, IrPositioning::Multipoint(_)) {
        return Err(SolveError::new(
            E_SOLVE_MEASUREMENT,
            STAGE_SOLVE_G,
            "post-FIR multipoint solve is not supported yet: inputs.fir (per-lane post-FIR) is single-point only; remove inputs.fir or solve a single-point measurement. Nothing was fitted",
        ));
    }
    if matches!(positioning, IrPositioning::Legacy) {
        // 旧单点保持原有 fail-closed 对账（同通道多条无测点 IR 不静默覆盖）。
        ensure_one_ir_per_channel(&analysis.irs)
            .map_err(|message| SolveError::new(E_SOLVE_MEASUREMENT, STAGE_SOLVE_G, message))?;
    }
    let sample_rate_hz = stimulus.spec.sample_rate_hz;
    let mut measured: BTreeMap<u16, MeasuredCurve> = BTreeMap::new();
    let mut measured_by_position: MeasuredByPosition = BTreeMap::new();
    // post-FIR 用原始 f32 IR（design_mixed_phase 的输入必须是 f32 量化后的样本，不能拿 dB 曲线倒推）。
    let mut ir_samples_f32: BTreeMap<u16, Vec<f32>> = BTreeMap::new();
    // 多点预算设计需要按 (position_id, DAC) 保留每个测点自己的原始 f32 IR：
    // 同通道在多个测点各有不同位置的响应，不能像单点那样用 DAC 键互相覆盖。
    let mut ir_samples_f32_by_position: BTreeMap<String, BTreeMap<u16, Vec<f32>>> = BTreeMap::new();
    let mut ir_entries: Vec<Value> = Vec::with_capacity(analysis.irs.len());
    for ir in &analysis.irs {
        let dac = u16::try_from(ir.channel).map_err(|_| {
            SolveError::new(
                E_SOLVE_MEASUREMENT,
                STAGE_SOLVE_G,
                format!(
                    "measured channel {} does not fit in a u16 DAC index",
                    ir.channel
                ),
            )
        })?;
        let samples = read_ir_f32le(&ir.path, &ir.sha256)?;
        let raw_f32: Vec<f32> = samples.iter().map(|&value| value as f32).collect();
        ir_samples_f32.insert(dac, raw_f32.clone());
        let curve = measured_curve_with_correction(
            &samples,
            sample_rate_hz,
            frozen_calibration.response_curve.as_ref(),
        )?;
        let mut entry = json!({
            "channel": ir.channel,
            "artifact": relative_to(project_dir, &ir.path),
            "sha256": ir.sha256,
            "bytes": ir.bytes,
            "frames": ir.frames,
            "measured_curve_sha256": curve.sha256,
            "measured_curve_points": curve.grid.len(),
        });
        if let Some(position_id) = &ir.position_id {
            entry["position_id"] = json!(position_id);
        }
        if let Some(position_label) = &ir.position_label {
            entry["position_label"] = json!(position_label);
        }
        if let Some(position_role) = &ir.position_role {
            entry["position_role"] = json!(position_role);
        }
        if let Some(position_weight) = ir.position_weight {
            entry["position_weight"] = json!(position_weight);
        }
        ir_entries.push(entry);
        match &positioning {
            IrPositioning::Legacy => {
                measured.insert(dac, curve);
            }
            IrPositioning::Multipoint(_) => {
                let position_id = ir.position_id.clone().expect(
                    "classify_ir_positions accepts Multipoint only when every IR has position_id",
                );
                ir_samples_f32_by_position
                    .entry(position_id.clone())
                    .or_default()
                    .insert(dac, raw_f32.clone());
                measured_by_position
                    .entry(position_id)
                    .or_default()
                    .insert(dac, curve);
            }
        }
    }
    if measured.is_empty() && measured_by_position.is_empty() {
        return Err(SolveError::new(
            E_SOLVE_NO_CHANNELS,
            STAGE_SOLVE_G,
            "the analysis produced no IR for any channel: nothing to solve",
        ));
    }
    let measured_channels: Vec<u32> = {
        let mut channels: Vec<u32> = analysis.irs.iter().map(|ir| ir.channel).collect();
        channels.sort_unstable();
        // 多点分析里同一通道会在多个测点各有一条 IR；通道只分一次组，绝不能按 IR 条目重复。
        channels.dedup();
        channels
    };
    let assignments = assign_group_curves(derivation, &request.group_curves, &measured_channels)?;
    if assignments.is_empty() {
        return Err(SolveError::new(
            E_SOLVE_NO_CHANNELS,
            STAGE_SOLVE_G,
            format!(
                "none of the measured channels {:?} belongs to a group with a declared curve (declared groups {:?}): every measured channel needs a target to be solved",
                measured_channels,
                request.group_curves.keys().collect::<Vec<_>>()
            ),
        ));
    }
    let layout = derivation.layout.clone().unwrap_or_default();
    let fit_measurement = match &positioning {
        IrPositioning::Legacy => FitMeasurement::Legacy(&measured),
        IrPositioning::Multipoint(positions) => {
            ensure_multipoint_coverage(&assignments, positions, &measured_by_position)?;
            FitMeasurement::Multipoint {
                positions,
                measured: &measured_by_position,
            }
        }
    };
    let mut target_points_by_dac: BTreeMap<u16, Vec<DesignTargetPoint>> = BTreeMap::new();
    let mut by_group: BTreeMap<String, Vec<ChannelTarget>> = BTreeMap::new();
    for assignment in &assignments {
        by_group
            .entry(assignment.group.clone())
            .or_default()
            .push(assignment.clone());
    }
    let mut design: Option<PeqDesign> = None;
    let mut stats: BTreeMap<u16, Value> = BTreeMap::new();
    let mut fit_warnings: Vec<String> = Vec::new();
    let mut fitted_groups: BTreeSet<String> = BTreeSet::new();
    let mut target_blocks: Vec<Value> = Vec::with_capacity(by_group.len());
    let mut all_target_context: Option<(String, Vec<(f64, f64)>)> = None;
    let mut group_target_context: BTreeMap<String, (String, Vec<(f64, f64)>)> = BTreeMap::new();
    for (group, channels) in &by_group {
        let curve_id = channels[0].curve.clone();
        let loaded = load_group_target(project_dir, group, &curve_id, sample_rate_hz)?;
        let raw_points: Vec<(f64, f64)> = loaded
            .target
            .raw_points()
            .iter()
            .map(|point| (point.freq_hz, point.mag_db))
            .collect();
        group_target_context.insert(group.clone(), (loaded.curve_id.clone(), raw_points.clone()));
        if group == GROUP_ALL {
            all_target_context = Some((
                format!("project_target_curve:{group}:{curve_id}"),
                raw_points.clone(),
            ));
        }
        let target_points: Vec<DesignTargetPoint> = loaded
            .target
            .raw_points()
            .iter()
            .map(|point| DesignTargetPoint::new(point.freq_hz, point.mag_db))
            .collect();
        for channel in channels {
            target_points_by_dac.insert(channel.dac, target_points.clone());
        }
        let fit = fit_group(
            &request.project,
            &layout,
            sample_rate_hz,
            &loaded,
            channels,
            &fit_measurement,
        )?;
        fitted_groups.insert(group.clone());
        match &mut design {
            None => design = Some(fit.design),
            Some(existing) => existing.channels.extend(fit.design.channels),
        }
        for (dac, stat) in fit.stats {
            stats.insert(dac, stat);
        }
        fit_warnings.extend(fit.warnings);
        target_blocks.push(json!({
            "group": group,
            "curve": loaded.curve_id,
            "curve_sha256": loaded.curve_sha256,
            "points_sha256": loaded.points_sha256,
            "target_sha256": loaded.target_sha256,
            "target_reference_gain_db": loaded.target.meta().reference_gain_db,
            "target_point_count": loaded.target.raw_points().len(),
            "channels": channels.iter().map(|channel| channel.dac).collect::<Vec<u16>>(),
        }));
    }
    // 预算混合相位设计库目前只有单条系统目标曲线（不支持逐输入/逐组目标）。
    // 项目只声明了 front/surround/height/sub 等分组曲线而未声明 all 时，不能静默退回
    // default_flat_0db：按主组优先级选一条项目曲线作为单曲线模型的系统目标，并在
    // target_source/disclosure 中明确标为 fallback（不代表逐组目标已映射）。
    const FALLBACK_GROUP_PRIORITY: [&str; 6] = [
        GROUP_FRONT,
        GROUP_SURROUND,
        GROUP_HEIGHT,
        GROUP_SUB,
        GROUP_CUSTOM,
        GROUP_ALL,
    ];
    let fallback_target_context: Option<(String, Vec<(f64, f64)>)> = if all_target_context.is_none()
    {
        let chosen_group = FALLBACK_GROUP_PRIORITY
            .iter()
            .copied()
            .find(|group| group_target_context.contains_key(*group))
            .or_else(|| group_target_context.keys().next().map(String::as_str));
        chosen_group.and_then(|group| {
            group_target_context.get(group).map(|(curve_id, points)| {
                (
                    format!(
                        "fallback_project_group_curve:{group}:{curve_id} (no all group declared; single-curve budget model uses dominant declared group curve; per-group targets not individually mapped)"
                    ),
                    points.clone(),
                )
            })
        })
    } else {
        None
    };
    let Some(design) = design else {
        return Err(SolveError::new(
            E_SOLVE_NO_CHANNELS,
            STAGE_SOLVE_G,
            "the PEQ fit produced no channel design",
        ));
    };
    if design.channels.is_empty() {
        return Err(SolveError::new(
            E_SOLVE_NO_CHANNELS,
            STAGE_SOLVE_G,
            "the PEQ fit produced an empty design: refusing to compile a plan with no processed channel",
        ));
    }

    // ---- compile：设计 -> ABI v3（无 FIR）或 v4（带 post_fir）字节 + 准入预算 ----
    let max_dac = design
        .channels
        .iter()
        .map(|channel| channel.index)
        .max()
        .unwrap_or(0);
    let plan_channels = match request.channels {
        Some(channels) => {
            if u32::from(channels) <= max_dac {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_COMPILE,
                    format!(
                        "inputs.channels {channels} is too narrow: the highest processed DAC lane is {max_dac}, so the plan needs at least {} channels",
                        max_dac + 1
                    ),
                ));
            }
            channels
        }
        None => u16::try_from(max_dac + 1).map_err(|_| {
            SolveError::new(
                E_SOLVE_INPUT,
                STAGE_COMPILE,
                format!("the highest processed DAC lane {max_dac} does not fit in a plan width"),
            )
        })?,
    };
    // post-FIR 只在显式请求 inputs.fir 时设计；未请求时下面的输出与旧路径逐字节相同。
    // 预算混合相位分支：fir=None + total_latency_budget_ms=Some + 旧单测点或
    // 多点形态（至少一个 role="design" 测点参与优化；validation 只作 holdout 披露）。
    // 其余（含显式 post-FIR）保持旧路径字节不变。
    let budget_hybrid = request.fir.is_none() && request.total_latency_budget_ms.is_some();
    if budget_hybrid {
        if let IrPositioning::Multipoint(positions) = &positioning {
            if !positions.iter().any(|position| !position.is_holdout()) {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_SOLVE_G,
                    format!(
                        "multipoint budget hybrid design requires at least one role=\"design\" measurement position, but the analysis only has validation/holdout positions ({}); validation positions never feed the optimizer",
                        positions
                            .iter()
                            .map(|position| position.position_id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
        }
    }
    let mut budget_design_json: Option<Value> = None;
    let budget_compiled: Option<khaen_calibration::plan_compile::CompiledPlan> = if budget_hybrid {
        let (target_label, target_points_owned) = match &all_target_context {
            Some((label, points)) => (label.clone(), Some(points.clone())),
            None => match &fallback_target_context {
                Some((label, points)) => (label.clone(), Some(points.clone())),
                None => (
                    "default_flat_0db（项目未提供 all 组目标曲线，且没有任何已加载的组目标曲线）"
                        .to_string(),
                    None,
                ),
            },
        };
        // 低音炮优先取布局 sub 组中全部已实测通道（不假定低音炮在最大通道），按通道升序去重；
        // 多个实测 sub 全部进入预算设计（扬声器顺序末尾、各自 LF-only）；
        // 无实测 sub 时回退为“实测通道升序最后一只”，并在 design 披露来源。
        let mut measured_subwoofers: Vec<u16> = derivation
            .group(GROUP_SUB)
            .map(|group| {
                group
                    .channels
                    .iter()
                    .copied()
                    .filter(|dac| measured_channels.contains(&u32::from(*dac)))
                    .collect()
            })
            .unwrap_or_default();
        measured_subwoofers.sort_unstable();
        measured_subwoofers.dedup();
        let (subwoofer_dac, subwoofer_dacs, subwoofer_source) = match measured_subwoofers.as_slice()
        {
            [only] => (Some(*only), measured_subwoofers.clone(), "group_sub"),
            [] => (
                None,
                Vec::new(),
                "fallback_assumed_last_measured_no_measured_sub",
            ),
            _ => (None, measured_subwoofers.clone(), "group_sub_multiple"),
        };
        // 多点时按 (position_id, DAC) 收集每个测点自己的原始 f32 IR；Legacy 保持空列表走旧单点请求。
        let multipoint_budget_inputs: Option<Vec<BudgetPositionInput<'_>>> = match &positioning {
            IrPositioning::Multipoint(positions) => {
                let mut inputs = Vec::with_capacity(positions.len());
                for position in positions {
                    let irs = ir_samples_f32_by_position
                                .get(&position.position_id)
                                .ok_or_else(|| {
                                    SolveError::new(
                                        E_SOLVE_MEASUREMENT,
                                        STAGE_SOLVE_G,
                                        format!(
                                            "multipoint budget design is missing raw f32 IRs for position {:?}",
                                            position.position_id
                                        ),
                                    )
                                })?;
                    inputs.push(BudgetPositionInput {
                        position_id: position.position_id.as_str(),
                        label: position.label.as_str(),
                        weight: position.weight,
                        role: position.role,
                        irs_f32: irs,
                    });
                }
                Some(inputs)
            }
            IrPositioning::Legacy => None,
        };
        let budget_positions: &[BudgetPositionInput<'_>] =
            multipoint_budget_inputs.as_deref().unwrap_or(&[]);
        // HF 逐 lane 分组目标：按预算设计的扬声器顺序（非低音炮升序 + 低音炮升序），
        // 为每个 HF 卫星 lane 取其实测 DAC 所属分组曲线的控制点；
        // 若存在 HF 卫星实测通道没有可用的已声明分组曲线，则整体传空回退旧单一目标，
        // 由 target_mapping.mode 如实披露，不半映射冒充逐 lane 目标。
        // 逐 sub lane 分组目标同理：对每个预算低音炮 DAC 取其 assignment 分组曲线；
        // 任一缺失则整体留空并回退单一系统目标（由 target_mapping.sub_target_mapping
        // 如实披露），不伪造部分顺序；基础 target_points 仍作为无 lane 曲线的回退。
        let all_budget_dacs: Vec<u16> = ir_samples_f32.keys().copied().collect();
        let budget_subwoofers: Vec<u16> = if !subwoofer_dacs.is_empty() {
            subwoofer_dacs.clone()
        } else if let Some(sub) = subwoofer_dac {
            vec![sub]
        } else {
            all_budget_dacs.last().copied().into_iter().collect()
        };
        let assignment_by_dac: BTreeMap<u16, &ChannelTarget> =
            assignments.iter().map(|a| (a.dac, a)).collect();
        let hf_satellite_dacs: Vec<u16> = all_budget_dacs
            .iter()
            .copied()
            .filter(|dac| !budget_subwoofers.contains(dac))
            .collect();
        let hf_lane_targets: Vec<BudgetLaneTarget<'_>> = if !hf_satellite_dacs.is_empty()
            && hf_satellite_dacs.iter().all(|dac| {
                assignment_by_dac
                    .get(dac)
                    .is_some_and(|assignment| group_target_context.contains_key(&assignment.group))
            }) {
            hf_satellite_dacs
                .iter()
                .filter_map(|&dac| {
                    let assignment = assignment_by_dac.get(&dac)?;
                    let (curve_id, points) = group_target_context.get(&assignment.group)?;
                    Some(BudgetLaneTarget {
                        dac,
                        group: assignment.group.as_str(),
                        curve: curve_id.as_str(),
                        points: points.as_slice(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        // 逐 HF lane 角色窗口：按与预算设计器相同的 HF 卫星 lane 顺序（非低音炮 DAC 升序）。
        // 角色取扬声器在布局派生组中的真实归属（front / surround / height / sub / custom），
        // 不依赖已声明目标曲线：只声明 all 曲线时 assign_group_curves 会把所有通道记成 "all"，
        // 但那不代表 surround/height 音箱失去 Support 5 ms 角色；hf_lane_targets 为空时同样映射。
        // front -> Main(2 ms)；surround/height -> Support(5 ms)；sub 不在 HF 卫星列表（只走
        // LF MIMO/Bass Control）；custom/未知/无归属 / 卫星被标为 sub 组时保守回退 Main(2 ms)。
        // 角色只影响各 lane 预响应门窗口，不改变优化目标/候选评分/噪声权重/内部阈值。
        let hf_lane_roles: Vec<ChannelRole> = hf_satellite_dacs
            .iter()
            .map(|dac| budget_hf_lane_role(derivation, *dac))
            .collect();
        let sub_lane_targets: Vec<BudgetLaneTarget<'_>> = if !budget_subwoofers.is_empty()
            && budget_subwoofers.iter().all(|dac| {
                assignment_by_dac
                    .get(dac)
                    .is_some_and(|assignment| group_target_context.contains_key(&assignment.group))
            }) {
            budget_subwoofers
                .iter()
                .filter_map(|&dac| {
                    let assignment = assignment_by_dac.get(&dac)?;
                    let (curve_id, points) = group_target_context.get(&assignment.group)?;
                    Some(BudgetLaneTarget {
                        dac,
                        group: assignment.group.as_str(),
                        curve: curve_id.as_str(),
                        points: points.as_slice(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let budget_request = BudgetHybridRequest {
            sample_rate_hz,
            block_size: request.block_size,
            plan_channels,
            total_latency_budget_ms: request.total_latency_budget_ms.unwrap_or(0.0),
            other_stages_delay_ms: 0.0,
            runtime_stage_delays: request.runtime_stage_delays_ms.as_ref(),
            runtime_stage_delays_origin: request.runtime_stage_delays_origin,
            irs_f32: &ir_samples_f32,
            positions: budget_positions,
            target_points: target_points_owned.as_deref(),
            target_source_label: &target_label,
            hf_lane_targets: &hf_lane_targets,
            hf_lane_roles,
            sub_lane_targets: &sub_lane_targets,
            subwoofer_dacs,
            subwoofer_dac,
            subwoofer_source,
        };
        match design_budget_hybrid(&budget_request) {
            Ok(outcome) => {
                budget_design_json = Some(outcome.design);
                Some(outcome.compiled)
            }
            Err(BudgetHybridError::Invalid { field, reason }) => {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_COMPILE,
                    format!("budget hybrid design rejected the input ({field}): {reason}"),
                ));
            }
            Err(BudgetHybridError::BudgetInsufficient {
                message,
                minimum_required_total_delay_ms,
                minimum_required_total_delay_samples,
                available_for_fir_samples,
            }) => {
                return Err(SolveError::new(
                    E_SOLVE_ADMISSION,
                    STAGE_COMPILE,
                    format!(
                        "total_latency_budget_ms cannot fit any legal FIR candidate: {message}; minimum required total delay {:?} ms ({:?} samples), available for FIR {available_for_fir_samples} samples",
                        minimum_required_total_delay_ms,
                        minimum_required_total_delay_samples,
                    ),
                ));
            }
        }
    } else {
        None
    };
    let budget_path = budget_compiled.is_some();
    let fir_plan = match &request.fir {
        Some(fir) => Some(solve_post_fir(
            fir,
            sample_rate_hz,
            plan_channels,
            &ir_samples_f32,
            &target_points_by_dac,
        )?),
        None => None,
    };
    let compile_options = PlanCompileOptions {
        sample_rate: sample_rate_hz,
        block_size: request.block_size,
        channels: plan_channels,
        lane_gain_db: Vec::new(),
        lane_delay: Vec::new(),
    };
    let compiled = match budget_compiled {
        Some(compiled) => compiled,
        None => compile_peq_design_with_post_fir(
            &design,
            &compile_options,
            fir_plan.as_ref().map(|fir| &fir.section),
        )
        .map_err(|error| {
            SolveError::new(
                E_SOLVE_PLAN,
                STAGE_COMPILE,
                format!(
                    "plan compile rejected the solved design ({}): {}",
                    error.code(),
                    error.message()
                ),
            )
        })?,
    };
    let mut limits = AdmissionLimits::default();
    if let Some(budget_samples) =
        budget_samples_from_ms(request.total_latency_budget_ms, sample_rate_hz).map_err(
            |(field, reason)| {
                SolveError::new(E_SOLVE_INPUT, STAGE_COMPILE, format!("{field}: {reason}"))
            },
        )?
    {
        limits.max_latency_samples = budget_samples;
    }
    let admission = admit(&compiled.plan, &limits);
    if !admission.accepted {
        return Err(SolveError::new(
            E_SOLVE_ADMISSION,
            STAGE_COMPILE,
            format!(
                "the compiled plan is over the admission budget, so it is not written: {}",
                admission.summary()
            ),
        ));
    }
    let plan_bytes = compiled.bytes.clone();
    let plan_sha256 = compiled.sha256.clone();
    let plan_graph_id = compiled.graph_id.clone();
    let plan_schema = if fir_plan.is_some() {
        PLAN_SCHEMA_V4
    } else {
        PLAN_SCHEMA
    };

    // ---- bundle：写 plan.bin + solution.json，封 manifest ----
    let plan_path = project_dir.join(PLAN_ARTIFACT_PATH);
    if let Some(parent) = plan_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            SolveError::new(
                E_SOLVE_IO,
                STAGE_BUNDLE,
                format!(
                    "cannot create the plan directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    fs::write(&plan_path, &plan_bytes).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_BUNDLE,
            format!("cannot write the plan {}: {error}", plan_path.display()),
        )
    })?;
    let analysis_report_bytes = fs::read(&analysis.report_path).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_BUNDLE,
            format!(
                "cannot re-read the analysis report {}: {error}",
                analysis.report_path.display()
            ),
        )
    })?;
    let analysis_report_sha256 = sha256_hex(&analysis_report_bytes);
    let measurement_index_bytes = fs::read(&measurement_index_path).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_BUNDLE,
            format!(
                "cannot re-read the measurement index {}: {error}",
                measurement_index_path.display()
            ),
        )
    })?;
    let mut sorted_channels: Vec<ChannelPeq> = design.channels.clone();
    sorted_channels.sort_by_key(|channel| channel.index);
    let channel_blocks: Vec<Value> = sorted_channels
        .iter()
        .map(|channel| {
            let assignment = assignments
                .iter()
                .find(|assignment| u32::from(assignment.dac) == channel.index);
            let bands: Vec<Value> = channel
                .bands
                .iter()
                .map(|band| {
                    json!({
                        "type": band.band_type.as_str(),
                        "freq_hz": band.freq_hz,
                        "q": band.q,
                        "gain_db": band.gain_db,
                        "b": [band.b[0], band.b[1], band.b[2]],
                        "a": [band.a[0], band.a[1], band.a[2]],
                    })
                })
                .collect();
            json!({
                "dac": channel.index,
                "name": channel.name,
                "group": assignment.map(|assignment| assignment.group.clone()),
                "curve": assignment.map(|assignment| assignment.curve.clone()),
                "peq": {
                    "band_count": bands.len(),
                    "bands": bands,
                },
                "fit": stats.get(&u16::try_from(channel.index).unwrap_or(0)).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let budget = &admission.budget;
    // 求解说明 + stimulus 的逐字段来源备注：缺省值被替换/退回的原因必须能从产物里看出来
    // （pre_seconds 是否叠加了 settle、为什么叠加，都在这里）。
    let positions_json = match &positioning {
        IrPositioning::Legacy => json!({
            "mode": "single_position",
            "design": DESIGN_POSITION,
            "validation": Value::Null,
            "mic_orientation": MIC_ORIENTATION,
            "phase_ref": PHASE_REF,
            "note": "the measure-only job records one microphone position; D1 is the only design position and validation/holdout is omitted (never aliased or fabricated)",
        }),
        IrPositioning::Multipoint(positions) => {
            let declared: Vec<Value> = positions
                .iter()
                .map(|position| {
                    json!({
                        "position_id": position.position_id,
                        "label": position.label,
                        "role": position.role,
                        "weight": position.weight,
                        "holdout": position.is_holdout(),
                    })
                })
                .collect();
            json!({
                "mode": "multipoint",
                "mic_orientation": MIC_ORIENTATION,
                "phase_ref": PHASE_REF,
                "positions": declared,
                "note": "multipoint fit consumes the real measured positions listed here: weighted design positions feed the PEQ fit; validation positions are optional independent holdout measurements (never fit inputs); order is deterministic by position_id",
            })
        }
    };
    let mut solution_notes: Vec<Value> = vec![
        json!("the solve step reads the project measurement + analysis outputs and the per-group user target curves; it opens no device, plays nothing and applies nothing"),
        json!("the analysis quality gate runs again inside this step (same function as the analysis step): a failing gate is a structured failure and nothing is fitted"),
        json!("the plan is written to <project>/plan/plan.bin and sealed by <project>/manifest.sha256 together with <project>/solution/solution.json; the job's own artifacts directory does not get a second copy (one plan, one path: apply reads <project>/plan/plan.bin)"),
        json!("solution.json carries no wall-clock timestamp, so the same inputs produce byte-identical plan.bin and solution.json (reproducible sha256)"),
        json!("require_design_quality is declared false: the measure-only chain has no T63 design-scope quality report yet; the analysis quality gate stands in for it"),
        json!("inputs.stimulus is the effective declaration: the fields inputs.stimulus did not set were derived from the measurement tool receipt, and stimulus_source.fields records where every field came from (explicit request, measurement receipt, or the analysis default with its reason)"),
    ];
    solution_notes.extend(stimulus.notes().iter().map(|note| json!(note)));
    let fir_input_json = match &request.fir {
        Some(fir) => Some(serde_json::to_value(fir).map_err(|error| {
            SolveError::new(
                E_SOLVE_IO,
                STAGE_BUNDLE,
                format!("cannot serialize inputs.fir: {error}"),
            )
        })?),
        None => None,
    };
    if let Some(fir) = &fir_plan {
        let applied: Vec<u16> = fir
            .outcomes
            .iter()
            .filter(|outcome| outcome.fir.is_some())
            .map(|outcome| outcome.lane)
            .collect();
        let fallback: Vec<u16> = fir
            .outcomes
            .iter()
            .filter(|outcome| outcome.fir.is_none())
            .map(|outcome| outcome.lane)
            .collect();
        solution_notes.push(json!(format!(
            "per-lane post-FIR (inputs.fir): {} lane(s) requested, applied {:?}, fell back {:?}; every other plan lane (including the non-applied requested lanes) is pure delta@D with D={} (taps=D+1); single-lane gate/design failures do not abort the whole solve",
            fir.outcomes.len(), applied, fallback, fir.spec.delay_samples
        )));
        solution_notes.push(json!("fir_lanes is the machine payload of the ABI v4 post_fir section (same shape as the calibration artifact field, coeff_sha256 included); artifact_from_solution carries it into the calibration artifact and the merged apply compiles the model (not an identity plan) with these FIRs. The verdict stays PREDICTED_ONLY: no acoustic re-measurement or device apply happened"));
    }
    let verdict_reason = if budget_path {
        "a single-point latency-budget hybrid-phase FIR design compiled into a plan ABI v3 file: the verdict is PREDICTED_ONLY (explicit latency budget ledger + internal design gate; met_gate=false means best-effort), not a measured PASS. Nothing is applied by this step: applying the plan is a separate explicit two-phase control-plane operation"
    } else if fir_plan.is_some() {
        "a solved PEQ design and per-lane post-FIR compiled into a plan ABI v4 file: the verdict is PREDICTED_ONLY (fit residual + designer gate + admission budget), not a measured PASS. Nothing is applied by this step: applying the plan or the merged calibration artifact is a separate explicit control-plane operation"
    } else {
        "a solved PEQ design compiled into a plan ABI v3 file: the verdict is PREDICTED_ONLY (fit residual + admission budget), not a measured PASS. Nothing is applied by this step: applying the plan is a separate explicit two-phase control-plane operation"
    };
    let mut solution = json!({
        "schema": SOLUTION_SCHEMA,
        "kind": JOB_KIND_CALIBRATION_SOLVE,
        "project": analysis.project,
        "verdict": {
            "status": VERDICT_PREDICTED_ONLY,
            "applied": false,
            "reason": verdict_reason,
        },
        // 加法字段：job detail 的 solve.group_mapping_preview 由 api.rs 从这里透传。
        "solve": {
            "group_mapping_preview": group_mapping_preview(
                &request.group_curves,
                &assignments,
                &fitted_groups,
                &measured_channels,
            ),
        },
        "inputs": {
            "project": request.project,
            "group_curves": request.group_curves,
            "stimulus": stimulus_json(&stimulus.spec),
            "block_size": request.block_size,
            "channels": plan_channels,
            "mic_calibration": frozen_calibration.summary_json(),
        },
        "stimulus_source": stimulus.source_json(),
        "measurement": {
            "index": format!("{PROJECT_MEASUREMENT_DIR}/{PROJECT_MEASUREMENT_INDEX}"),
            "index_sha256": sha256_hex(&measurement_index_bytes),
            "captures": analysis.report["measurement"]["captures"].clone(),
        },
        "analysis": {
            "report": relative_to(project_dir, &analysis.report_path),
            "report_sha256": analysis_report_sha256,
            "pass": analysis.pass,
            "quality": analysis.report["verdict"].clone(),
            "irs": ir_entries,
        },
        "positions": positions_json,
        "targets": target_blocks,
        "channels": channel_blocks,
        "plan": {
            "path": relative_to(project_dir, &plan_path),
            "sha256": plan_sha256,
            "bytes": plan_bytes.len(),
            "graph_id": plan_graph_id,
            "schema": plan_schema,
            "sample_rate_hz": sample_rate_hz,
            "block_size": request.block_size,
            "channels": plan_channels,
            "lanes": sorted_channels.len(),
            "artifact_constant": PLAN_ARTIFACT_PATH,
        },
        "admission": {
            "accepted": admission.accepted,
            "rejections": admission.rejections.iter().map(|rejection| json!({
                "code": rejection.code,
                "detail": rejection.detail,
            })).collect::<Vec<Value>>(),
            "budget": {
                "plan_bytes": budget.plan_bytes,
                "coefficients": budget.coefficients,
                "matrix_cells": budget.matrix_cells,
                "matrix_taps_per_cell": budget.matrix_taps_per_cell,
                "convolution_taps": budget.convolution_taps,
                "latency_samples": budget.latency_samples,
                "lanes": budget.lanes,
                "input_channels": budget.input_channels,
                "dac_channels": budget.dac_channels,
                "state_samples": budget.state_samples,
                "memory_bytes": budget.memory_bytes,
            },
        },
        "fit": {
            "peq_fit": "khaen-peq-fit/v1",
            "target_source": "user_curve",
            "require_design_quality": false,
            "warnings": fit_warnings,
        },
        "not_applied": true,
        "notes": solution_notes,
    });
    if let Some(design_diag) = budget_design_json.clone() {
        let object = solution
            .as_object_mut()
            .expect("solution is built from a JSON object");
        object.insert("design".to_string(), design_diag);
        if let Some(inputs) = object.get_mut("inputs").and_then(Value::as_object_mut) {
            inputs.insert(
                "design_mode".to_string(),
                Value::String("budget_hybrid".to_string()),
            );
            if let Some(delays) = request
                .runtime_stage_delays_ms
                .as_ref()
                .filter(|delays| delays.is_provided())
            {
                inputs.insert(
                    "runtime_stage_delays_ms".to_string(),
                    serde_json::to_value(delays).unwrap_or(Value::Null),
                );
            }
        }
    }
    if let Some(fir) = &fir_plan {
        let object = solution
            .as_object_mut()
            .expect("solution is built from a JSON object");
        object.insert(
            "fir_lanes".to_string(),
            fir_lanes_solution_json(&fir.section),
        );
        object.insert("fir".to_string(), fir_diagnostics_json(fir, plan_channels));
        if let Some(inputs) = object.get_mut("inputs").and_then(Value::as_object_mut) {
            if let Some(fir_input) = fir_input_json {
                inputs.insert("fir".to_string(), fir_input);
            }
        }
        if let Some(plan) = object.get_mut("plan").and_then(Value::as_object_mut) {
            plan.insert(
                "post_fir".to_string(),
                json!({
                    "lanes": plan_channels,
                    "latency_samples": fir.spec.delay_samples,
                    "applied_lanes": fir.outcomes.iter().filter(|outcome| outcome.fir.is_some()).map(|outcome| outcome.lane).collect::<Vec<u16>>(),
                    "delta_lanes": (0..plan_channels).filter(|lane| !fir.outcomes.iter().any(|outcome| outcome.fir.is_some() && outcome.lane == *lane)).collect::<Vec<u16>>(),
                    "schema": FIR_LANES_SCHEMA,
                }),
            );
        }
    }
    let solution_bytes = serde_json::to_vec_pretty(&solution).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_BUNDLE,
            format!("cannot serialize solution.json: {error}"),
        )
    })?;
    let solution_path = project_dir.join(SOLUTION_DIR).join(SOLUTION_FILE);
    if let Some(parent) = solution_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            SolveError::new(
                E_SOLVE_IO,
                STAGE_BUNDLE,
                format!(
                    "cannot create the solution directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    fs::write(&solution_path, &solution_bytes).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_BUNDLE,
            format!(
                "cannot write the solution {}: {error}",
                solution_path.display()
            ),
        )
    })?;
    let solution_sha256 = sha256_hex(&solution_bytes);
    let solution_relative = relative_to(project_dir, &solution_path);
    let plan_relative = relative_to(project_dir, &plan_path);
    let (manifest_path, _manifest_text, manifest_sha256) = seal_manifest(
        project_dir,
        &[solution_relative.as_str(), plan_relative.as_str()],
    )?;
    let channels: Vec<u16> = sorted_channels
        .iter()
        .filter_map(|channel| u16::try_from(channel.index).ok())
        .collect();
    Ok(SolveOutcome {
        project: analysis.project,
        solution,
        solution_path,
        solution_sha256,
        plan_path,
        plan_sha256,
        plan_graph_id,
        plan_bytes,
        manifest_path,
        manifest_sha256,
        analysis_report_path: analysis.report_path,
        analysis_report_sha256,
        channels,
    })
}
/// 工程目录内的相对路径（'/' 分隔）；不在工程内时退回原路径（只用于报告，不用于读文件）。
fn relative_to(project_dir: &Path, path: &Path) -> String {
    match path.strip_prefix(project_dir) {
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

// ---------------------------------------------------------------------------
// 冻结输入快照 + 每次求解的不可变 bundle
// ---------------------------------------------------------------------------

/// 秒级时间戳（只用于观测字段；不进 solution/plan 的求解结果字节）。
fn snapshot_now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn bundle_io_error(
    stage: &'static str,
    context: &str,
    error: &solution_bundle::BundleError,
) -> SolveError {
    SolveError::new(
        E_SOLVE_IO,
        stage,
        format!("{context}: {} ({})", error.message, error.code),
    )
}

impl StimulusResolution {
    /// 冻结到快照：有效 spec + 逐字段来源 + 回执状态 + 人读 notes（求解侧只读这份）。
    pub(crate) fn to_snapshot_json(&self) -> Value {
        json!({
            "spec": stimulus_json(&self.spec),
            "source": self.source_json(),
            "notes": self.notes,
        })
    }

    /// 从冻结快照恢复（不读 live 工程回执）。
    pub(crate) fn from_snapshot_json(value: &Value) -> Result<Self, SolveError> {
        let spec_json = value.get("spec").ok_or_else(|| {
            SolveError::new(
                E_SOLVE_INPUT,
                STAGE_VALIDATE,
                "frozen snapshot request.stimulus_resolution.spec is missing",
            )
        })?;
        let number = |name: &str| -> Result<f64, SolveError> {
            spec_json.get(name).and_then(Value::as_f64).ok_or_else(|| {
                SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_VALIDATE,
                    format!("frozen snapshot stimulus field {name} is missing or not a number"),
                )
            })
        };
        let integer = |name: &str| -> Result<u32, SolveError> {
            spec_json
                .get(name)
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| {
                    SolveError::new(
                        E_SOLVE_INPUT,
                        STAGE_VALIDATE,
                        format!("frozen snapshot stimulus field {name} is missing or not a u32"),
                    )
                })
        };
        let spec = StimulusSpec {
            sample_rate_hz: integer("sample_rate_hz")?,
            start_hz: number("start_hz")?,
            end_hz: number("end_hz")?,
            seconds: number("seconds")?,
            level_dbfs: number("level_dbfs")?,
            fade_ms: number("fade_ms")?,
            repeats: integer("repeats")?,
            repeat_gap_seconds: number("repeat_gap_seconds")?,
            pre_seconds: number("pre_seconds")?,
            post_seconds: number("post_seconds")?,
            tail_s: number("tail_s")?,
        };
        let source = value.get("source").ok_or_else(|| {
            SolveError::new(
                E_SOLVE_INPUT,
                STAGE_VALIDATE,
                "frozen snapshot request.stimulus_resolution.source is missing",
            )
        })?;
        let receipt = &source["receipt"];
        let status_text = receipt["status"].as_str().unwrap_or(RECEIPT_STATUS_SKIPPED);
        let receipt_status = match status_text {
            RECEIPT_STATUS_READ => ReceiptStatus::Read,
            RECEIPT_STATUS_MISSING => ReceiptStatus::Missing,
            RECEIPT_STATUS_UNREADABLE => ReceiptStatus::Unreadable,
            RECEIPT_STATUS_INVALID_JSON => ReceiptStatus::InvalidJson,
            RECEIPT_STATUS_SKIPPED => ReceiptStatus::Skipped,
            other => {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_VALIDATE,
                    format!("frozen snapshot has unknown receipt status {other:?}"),
                ))
            }
        };
        let receipt_detail = receipt["detail"].as_str().map(str::to_string);
        let receipt_relative = receipt["path"]
            .as_str()
            .unwrap_or("measurement/tool-receipt.json")
            .to_string();
        let mut fields: BTreeMap<&'static str, StimulusFieldSource> = BTreeMap::new();
        if let Some(object) = source["fields"].as_object() {
            for (name, entry) in object {
                let Some(static_field) = STIMULUS_FIELDS
                    .iter()
                    .copied()
                    .find(|candidate| *candidate == name.as_str())
                else {
                    continue;
                };
                let origin = match entry["origin"].as_str().unwrap_or("request") {
                    "request" => StimulusOrigin::Request,
                    "receipt" => StimulusOrigin::Receipt,
                    "default" => StimulusOrigin::Default,
                    other => {
                        return Err(SolveError::new(
                            E_SOLVE_INPUT,
                            STAGE_VALIDATE,
                            format!(
                                "frozen snapshot has unknown stimulus origin {other:?} for {static_field}"
                            ),
                        ))
                    }
                };
                fields.insert(
                    static_field,
                    StimulusFieldSource {
                        field: static_field,
                        origin,
                        reason: entry["reason"].as_str().unwrap_or("").to_string(),
                    },
                );
            }
        }
        let notes: Vec<String> = value["notes"]
            .as_array()
            .map(|notes| {
                notes
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            spec,
            fields,
            receipt_status,
            receipt_detail,
            receipt_relative,
            notes,
        })
    }
}

fn derivation_role(text: &str) -> Result<&'static str, SolveError> {
    SpeakerRole::ALL
        .iter()
        .map(|role| role.as_str())
        .find(|role| *role == text)
        .ok_or_else(|| {
            SolveError::new(
                E_SOLVE_INPUT,
                STAGE_VALIDATE,
                format!("frozen snapshot layout lists unknown speaker role {text:?}"),
            )
        })
}

fn derivation_group_id(text: &str) -> Result<&'static str, SolveError> {
    GROUP_IDS
        .iter()
        .copied()
        .find(|id| *id == text)
        .ok_or_else(|| {
            SolveError::new(
                E_SOLVE_INPUT,
                STAGE_VALIDATE,
                format!("frozen snapshot layout lists unknown group id {text:?}"),
            )
        })
}

/// 冻结布局/组派生（求解侧只读它，不再读 live state_dir）。
fn derivation_to_snapshot_json(derivation: &GroupsDerivation) -> Value {
    json!({
        "layout": derivation.layout,
        "source": derivation.source,
        "groups": derivation.groups.iter().map(|group| json!({
            "id": group.id,
            "roles": group.roles,
            "channels": group.channels,
            "inherits": group.inherits,
        })).collect::<Vec<Value>>(),
        "reasons": derivation.reasons,
    })
}

fn derivation_from_snapshot_json(value: &Value) -> Result<GroupsDerivation, SolveError> {
    use crate::calibration::targets::{GroupView, SOURCE_AUDIO_PROFILE, SOURCE_UNAVAILABLE};
    let layout = match value.get("layout") {
        Some(Value::Null) | None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(SolveError::new(
                E_SOLVE_INPUT,
                STAGE_VALIDATE,
                "frozen snapshot layout.layout must be a string or null",
            ))
        }
    };
    let source_text = value["source"].as_str().unwrap_or(SOURCE_UNAVAILABLE);
    let source = if source_text == SOURCE_AUDIO_PROFILE {
        SOURCE_AUDIO_PROFILE
    } else {
        SOURCE_UNAVAILABLE
    };
    let mut groups = Vec::new();
    for group in value["groups"].as_array().into_iter().flatten() {
        let id = derivation_group_id(group["id"].as_str().unwrap_or(""))?;
        let mut roles = Vec::new();
        for role in group["roles"].as_array().into_iter().flatten() {
            let text = role.as_str().ok_or_else(|| {
                SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_VALIDATE,
                    "frozen snapshot layout group role must be a string",
                )
            })?;
            roles.push(derivation_role(text)?);
        }
        let mut channels = Vec::new();
        for channel in group["channels"].as_array().into_iter().flatten() {
            let dac = channel
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .ok_or_else(|| {
                    SolveError::new(
                        E_SOLVE_INPUT,
                        STAGE_VALIDATE,
                        "frozen snapshot layout group channel must be a u16",
                    )
                })?;
            channels.push(dac);
        }
        let inherits = match group.get("inherits") {
            Some(Value::Null) | None => None,
            Some(Value::String(text)) => Some(derivation_group_id(text)?),
            Some(_) => {
                return Err(SolveError::new(
                    E_SOLVE_INPUT,
                    STAGE_VALIDATE,
                    "frozen snapshot layout group inherits must be a string or null",
                ))
            }
        };
        groups.push(GroupView {
            id,
            roles,
            channels,
            inherits,
        });
    }
    let mut reasons = BTreeMap::new();
    if let Some(object) = value["reasons"].as_object() {
        for (key, reason) in object {
            if let Some(text) = reason.as_str() {
                reasons.insert(key.clone(), text.to_string());
            }
        }
    }
    Ok(GroupsDerivation {
        layout,
        source,
        groups,
        reasons,
    })
}

/// 受理期暂存并冻结的求解输入（尚未绑定到具体 job id）。
#[derive(Clone, Debug)]
pub struct StagedSolveInputs {
    /// 工程目录 projects/<id>。
    pub project_dir: PathBuf,
    /// 暂存目录（绑定即 rename 为 solves/<job_id>/inputs）。
    pub staging_dir: PathBuf,
    /// 已冻结的输入文档（job_id 在绑定时写入）。
    pub snapshot: SnapshotDocument,
    /// 已解析并落定 channels 的请求（求解只读快照中的副本）。
    pub request: SolveRequest,
    /// 冻结的布局/组派生。
    pub derivation: GroupsDerivation,
}

/// 受理时冻结全部求解输入：同一临界区读取工程测量、按组曲线、配置/布局与预算，
/// 从状态目录读取当前已保存 MicProfile 并冻结 SPL 标定链 + 频响修正曲线；
/// 没有 profile 的旧工程仍可用（明确写入未标定 legacy，不伪造已标定）。
fn load_frozen_mic_calibration(state_dir: &Path) -> Result<FrozenMicCalibration, SolveError> {
    let store = MicProfileStore::new(state_dir);
    let load = store.load();
    let Some(profile) = load.profile else {
        return Ok(FrozenMicCalibration::legacy(if load.reasons.is_empty() {
            "no saved microphone profile; solver has no calibrated microphone response or SPL chain"
                .to_string()
        } else {
            load.reasons.join("; ")
        }));
    };
    let response_curve = profile.response_curve().map_err(|error| {
        SolveError::new(
            E_SOLVE_INPUT,
            STAGE_VALIDATE,
            format!(
                "the saved microphone profile's calibration file cannot be applied as a response correction: {}",
                error.message()
            ),
        )
    })?;
    let spl = profile.spl_calibration();
    let identity_material = format!(
        "khaen-mic-profile-id/v1\0{}\0{}\0{}",
        profile.serial, profile.orientation, profile.cal_sha256
    );
    let profile_id = sha256_hex(identity_material.as_bytes());
    let version_material = format!(
        "khaen-mic-profile-version/v1\0{profile_id}\0{}\0{}",
        profile.device, profile.updated_at
    );
    Ok(FrozenMicCalibration {
        calibrated: spl.calibrated,
        offset_db: spl.offset_db,
        source: spl.source,
        mic_sens_factor_db: spl.mic_sens_factor_db,
        mic_sensitivity_dbv_per_pa: spl.mic_sensitivity_dbv_per_pa,
        interface_gain_db: spl.interface_gain_db,
        adc_reference_dbv: spl.adc_reference_dbv,
        mic_cal_sha256: spl.mic_cal_sha256,
        interface_cal_sha256: spl.interface_cal_sha256,
        reasons: spl.reasons,
        profile_id: Some(profile_id),
        profile_version: Some(sha256_hex(version_material.as_bytes())),
        response_curve: Some(response_curve),
    })
}

/// 受理时冻结全部求解输入：同一临界区读取工程测量、按组曲线、配置/布局与预算，
/// 逐文件真实写入 staging 并回读 sha256；求解器之后只读这份冻结副本。
///
/// 本函数不启动 job（job_id 由 JobManager.start 分配）；成功后必须调用
/// bind_staged_solve_inputs 绑定到 job id，失败/放弃时调用 discard_staged_solve_inputs。
pub fn prepare_solve_inputs(
    projects_root: &Path,
    state_dir: &Path,
    default_project: &str,
    inputs: &SolveJobInputs,
) -> Result<StagedSolveInputs, SolveError> {
    let request = resolve_solve_request(inputs, default_project)?;
    let mut request = settle_plan_channels(request, runtime_plan_channels(state_dir))?;
    request.mic_calibration = Some(load_frozen_mic_calibration(state_dir)?);
    let derivation = groups_from_state_dir(state_dir);
    let project_dir = projects_root.join(&request.project);
    let project_present = project_dir.is_dir();
    let staging_dir = solution_bundle::new_staging_inputs_dir(&project_dir).map_err(|error| {
        bundle_io_error(
            STAGE_VALIDATE,
            "cannot create frozen solve input staging dir",
            &error,
        )
    })?;
    let outcome = (|| -> Result<StagedSolveInputs, SolveError> {
        let measurement_files = if project_present {
            solution_bundle::copy_input_tree(
                &project_dir.join(PROJECT_MEASUREMENT_DIR),
                &staging_dir,
                "measurement",
            )
            .map_err(|error| {
                bundle_io_error(
                    STAGE_VALIDATE,
                    "cannot freeze project measurement inputs",
                    &error,
                )
            })?
        } else {
            Vec::new()
        };
        let mut target_files = Vec::new();
        let mut bindings = Vec::new();
        for (group, curve_id) in &request.group_curves {
            let source = if is_curve_id(curve_id) {
                Some(
                    project_dir
                        .join(TARGETS_DIR)
                        .join(format!("{curve_id}.json")),
                )
            } else {
                None
            };
            let relative = format!("{TARGETS_DIR}/{curve_id}.json");
            match source {
                Some(source) if source.is_file() => {
                    let copied = solution_bundle::copy_input_file(
                        &source,
                        &staging_dir.join(&relative),
                        &relative,
                        "target",
                    )
                    .map_err(|error| {
                        bundle_io_error(STAGE_VALIDATE, "cannot freeze target curve input", &error)
                    })?;
                    let Some(file) = copied.first() else {
                        return Err(SolveError::new(
                            E_SOLVE_IO,
                            STAGE_VALIDATE,
                            format!(
                                "target curve {relative} did not produce a frozen snapshot file"
                            ),
                        ));
                    };
                    let parsed = fs::read(&source)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                    bindings.push(TargetBinding {
                        group: group.clone(),
                        curve_id: curve_id.clone(),
                        path: Some(relative),
                        present: true,
                        sha256: Some(file.sha256.clone()),
                        content_sha256: parsed
                            .as_ref()
                            .and_then(|value| value.get("sha256").or_else(|| value.get("id")))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        bytes: Some(file.bytes),
                        curve_group: parsed
                            .as_ref()
                            .and_then(|value| value.get("group"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        curve_layout: parsed
                            .as_ref()
                            .and_then(|value| value.get("layout"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        curve_version: parsed.as_ref().and_then(|value| {
                            value
                                .get("version")
                                .or_else(|| value.get("curve_version"))
                                .cloned()
                        }),
                    });
                    target_files.extend(copied);
                }
                _ => {
                    bindings.push(TargetBinding {
                        group: group.clone(),
                        curve_id: curve_id.clone(),
                        path: None,
                        present: false,
                        sha256: None,
                        content_sha256: None,
                        bytes: None,
                        curve_group: None,
                        curve_layout: None,
                        curve_version: None,
                    });
                }
            }
        }
        let mut config_files = Vec::new();
        for name in ["audio-profile.json", "model.json"] {
            let source = state_dir.join(name);
            if source.is_file() {
                let relative = format!("config/{name}");
                let copied = solution_bundle::copy_input_file(
                    &source,
                    &staging_dir.join(&relative),
                    &relative,
                    "config",
                )
                .map_err(|error| {
                    bundle_io_error(
                        STAGE_VALIDATE,
                        "cannot freeze solve configuration input",
                        &error,
                    )
                })?;
                config_files.extend(copied);
            }
        }
        // 缺省 stimulus 字段从受理时的回执推导并冻结；求解不再读 live 回执。
        let stimulus = resolve_stimulus(inputs.stimulus.as_ref(), &project_dir);
        let mut request_json = json!({
            "project": request.project,
            "group_curves": request.group_curves,
            "stimulus": stimulus_json(&stimulus.spec),
            "stimulus_resolution": stimulus.to_snapshot_json(),
            "block_size": request.block_size,
            "channels": request.channels,
            "fir": request.fir.clone(),
            "total_latency_budget_ms": request.total_latency_budget_ms,
            "mic_calibration": request.mic_calibration.as_ref().map(FrozenMicCalibration::to_snapshot_json),
            "source": {
                "default_project": default_project,
                "project_present": project_present,
            },
        });
        if let Some(delays) = request
            .runtime_stage_delays_ms
            .as_ref()
            .filter(|delays| delays.is_provided())
        {
            request_json["runtime_stage_delays_ms"] =
                serde_json::to_value(delays).unwrap_or(Value::Null);
            if let Some(origin) = request.runtime_stage_delays_origin {
                request_json["runtime_stage_delays_origin"] = json!(origin.as_str());
            }
        }
        let snapshot = SnapshotDocument {
            schema: solution_bundle::SNAPSHOT_SCHEMA.to_string(),
            job_id: String::new(),
            project: request.project.clone(),
            captured_unix: snapshot_now_unix(),
            request: request_json,
            layout: derivation_to_snapshot_json(&derivation),
            measurement: SnapshotFileSet {
                files: measurement_files,
            },
            config: SnapshotFileSet {
                files: config_files,
            },
            targets: SnapshotTargets {
                files: target_files,
                bindings,
            },
        };
        Ok(StagedSolveInputs {
            project_dir: project_dir.clone(),
            staging_dir: staging_dir.clone(),
            snapshot,
            request: request.clone(),
            derivation: derivation.clone(),
        })
    })();
    if outcome.is_err() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    outcome
}

/// 放弃暂存（manager.start 失败等）：删除未绑定的 staging。
pub fn discard_staged_solve_inputs(staged: &StagedSolveInputs) {
    let _ = fs::remove_dir_all(&staged.staging_dir);
}

/// 把暂存输入绑定到 JobManager 分配到的 job id：solves/<job_id>/inputs/，
/// 重写含 job_id 的快照并记录 snapshot.sha256。失败写 BINDING_ABORTED 让工作线程立即失败。
pub fn bind_staged_solve_inputs(
    staged: &StagedSolveInputs,
    job_id: &str,
) -> Result<solution_bundle::BoundSolveInputs, SolveError> {
    let mut document = staged.snapshot.clone();
    match solution_bundle::bind_staged_inputs(
        &staged.project_dir,
        job_id,
        &staged.staging_dir,
        &mut document,
    ) {
        Ok(bound) => Ok(bound),
        Err(error) => {
            solution_bundle::abort_job_binding(
                &staged.project_dir,
                job_id,
                &format!("cannot bind frozen solve inputs: {}", error.message),
            );
            Err(bundle_io_error(
                STAGE_VALIDATE,
                "cannot bind frozen solve inputs to job",
                &error,
            ))
        }
    }
}

/// 从冻结快照恢复求解请求 + stimulus 来源（不读 live 工程/回执）。
fn request_from_snapshot(
    document: &SnapshotDocument,
) -> Result<(SolveRequest, StimulusResolution), SolveError> {
    let request = &document.request;
    let invalid = |message: String| SolveError::new(E_SOLVE_INPUT, STAGE_VALIDATE, message);
    let project = request["project"]
        .as_str()
        .ok_or_else(|| invalid("frozen snapshot request.project is missing".to_string()))?
        .to_string();
    let group_curves: BTreeMap<String, String> =
        serde_json::from_value(request["group_curves"].clone()).map_err(|error| {
            invalid(format!(
                "frozen snapshot request.group_curves is invalid: {error}"
            ))
        })?;
    let stimulus =
        StimulusResolution::from_snapshot_json(request.get("stimulus_resolution").ok_or_else(
            || invalid("frozen snapshot request.stimulus_resolution is missing".to_string()),
        )?)?;
    let block_size = request["block_size"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| {
            invalid("frozen snapshot request.block_size is missing or invalid".to_string())
        })?;
    let channels = match request.get("channels") {
        Some(Value::Null) | None => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .ok_or_else(|| {
                    invalid("frozen snapshot request.channels is invalid".to_string())
                })?,
        ),
    };
    let fir = match request.get("fir") {
        Some(Value::Null) | None => None,
        Some(value) => Some(
            serde_json::from_value::<SolveFirInputs>(value.clone()).map_err(|error| {
                invalid(format!("frozen snapshot request.fir is invalid: {error}"))
            })?,
        ),
    };
    let total_latency_budget_ms = match request.get("total_latency_budget_ms") {
        Some(Value::Null) | None => None,
        Some(value) => Some(value.as_f64().ok_or_else(|| {
            invalid("frozen snapshot request.total_latency_budget_ms is invalid".to_string())
        })?),
    };
    let runtime_stage_delays_ms = match request.get("runtime_stage_delays_ms") {
        None | Some(Value::Null) => None,
        Some(value) => {
            validate_runtime_stage_delays_json(
                "frozen snapshot request.runtime_stage_delays_ms",
                value,
            )
            .map_err(|(field, reason)| invalid(format!("{field}: {reason}")))?;
            let delays: RuntimeStageDelaysInput =
                serde_json::from_value(value.clone()).map_err(|error| {
                    invalid(format!(
                        "frozen snapshot request.runtime_stage_delays_ms is invalid: {error}"
                    ))
                })?;
            delays
                .validate("frozen snapshot request.runtime_stage_delays_ms")
                .map_err(|(field, reason)| invalid(format!("{field}: {reason}")))?;
            Some(delays).filter(RuntimeStageDelaysInput::is_provided)
        }
    };
    let runtime_stage_delays_origin = match request.get("runtime_stage_delays_origin") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str() {
            Some("solve_inputs") => Some(RuntimeStageDelaysOrigin::SolveInputs),
            Some("rt_host_status_file") => Some(RuntimeStageDelaysOrigin::RtHostStatusFile),
            _ => {
                return Err(invalid(
                    "frozen snapshot request.runtime_stage_delays_origin is invalid".to_string(),
                ));
            }
        },
    };
    let mic_calibration = match request.get("mic_calibration") {
        None | Some(Value::Null) => None,
        Some(value) => Some(FrozenMicCalibration::from_snapshot_json(value)?),
    };
    Ok((
        SolveRequest {
            project,
            group_curves,
            stimulus: stimulus.spec,
            block_size,
            channels,
            fir,
            total_latency_budget_ms,
            runtime_stage_delays_ms,
            runtime_stage_delays_origin,
            mic_calibration,
        },
        stimulus,
    ))
}

/// 冻结求解的完整结果：产物路径指向 solves/<job_id>/，并带 bundle manifest 事实。
#[derive(Clone, Debug)]
pub struct FrozenSolveOutcome {
    pub job_id: String,
    pub bundle_dir: PathBuf,
    pub snapshot_sha256: String,
    pub bundle_manifest_path: PathBuf,
    pub bundle_manifest_sha256: String,
    pub bundle_manifest: BundleManifest,
    pub targets: Vec<TargetBinding>,
    /// 原 SolveOutcome 字段（路径已重定向到 job bundle）。
    pub outcome: SolveOutcome,
}

fn fresh_solve_work_dir(job_dir: &Path) -> Result<PathBuf, SolveError> {
    static WORK_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let work = job_dir.join(format!(
        ".work-{}-{}-{}",
        std::process::id(),
        snapshot_now_unix(),
        seq
    ));
    fs::create_dir_all(&work).map_err(|error| {
        SolveError::new(
            E_SOLVE_IO,
            STAGE_VALIDATE,
            format!(
                "cannot create private solve work dir {}: {error}",
                work.display()
            ),
        )
    })?;
    Ok(work)
}

/// 求解一个已在受理时冻结输入的 job（唯一 job 求解入口）。
///
/// - 等待受理线程把冻结输入绑定到 solves/<job_id>/inputs/（绑定失败标记则立即失败）；
/// - 逐文件对账冻结输入 sha256，复制到私有 work 目录（求解器只读冻结字节）；
/// - 调既有真实求解流水线（分析/质量门/PEQ/编译/准入）在 work 内完成；
/// - solution.json 增补 job_id / snapshot_sha256 并重新封存 manifest.sha256；
/// - 原子发布 solves/<job_id>/{analysis,plan,solution,manifest.sha256,manifest.json}；
/// - 工作目录清理；任何失败都不出现 manifest.json（无伪造产物）。
pub fn solve_frozen_job(
    project_dir: &Path,
    job_id: &str,
) -> Result<FrozenSolveOutcome, SolveError> {
    if !solution_bundle::is_safe_name(job_id) {
        return Err(SolveError::new(
            E_SOLVE_INPUT,
            STAGE_VALIDATE,
            format!("job id {job_id:?} is not a safe solve bundle name"),
        ));
    }
    let job_dir = solution_bundle::job_bundle_dir(project_dir, job_id);
    let wait_started = Instant::now();
    loop {
        if let Some(reason) = solution_bundle::binding_abort_reason(project_dir, job_id) {
            return Err(SolveError::new(
                E_SOLVE_IO,
                STAGE_VALIDATE,
                format!(
                    "frozen solve inputs for {job_id} failed to bind: {}",
                    reason.trim()
                ),
            ));
        }
        if solution_bundle::binding_ready(project_dir, job_id) {
            break;
        }
        if wait_started.elapsed() > Duration::from_secs(60) {
            return Err(SolveError::new(
                E_SOLVE_IO,
                STAGE_VALIDATE,
                format!(
                    "solve job {job_id} has no frozen input snapshot at {}: inputs were not frozen at acceptance",
                    job_dir
                        .join(solution_bundle::INPUTS_DIR)
                        .join(solution_bundle::SNAPSHOT_FILE)
                        .display()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let (document, snapshot_sha256) = solution_bundle::verify_bound_snapshot(project_dir, job_id)
        .map_err(|error| {
        bundle_io_error(
            STAGE_VALIDATE,
            "frozen solve input snapshot failed verification",
            &error,
        )
    })?;
    let (request, stimulus) = request_from_snapshot(&document)?;
    let derivation = derivation_from_snapshot_json(&document.layout)?;
    let project_present = document.request["source"]["project_present"]
        .as_bool()
        .unwrap_or(true);
    if !project_present {
        return Err(SolveError::new(
            E_SOLVE_PROJECT,
            STAGE_VALIDATE,
            format!(
                "the project directory {} did not exist when the solve was accepted (frozen snapshot records project_present=false)",
                project_dir.display()
            ),
        ));
    }
    if document.project != request.project {
        return Err(SolveError::new(
            E_SOLVE_PROJECT,
            STAGE_VALIDATE,
            format!(
                "frozen snapshot belongs to project {:?}, but its request solves {:?}",
                document.project, request.project
            ),
        ));
    }
    let work = fresh_solve_work_dir(&job_dir)?;
    let result = (|| -> Result<FrozenSolveOutcome, SolveError> {
        solution_bundle::materialize_inputs(project_dir, job_id, &document, &work).map_err(
            |error| {
                bundle_io_error(
                    STAGE_VALIDATE,
                    "cannot materialize frozen inputs for solving",
                    &error,
                )
            },
        )?;
        let mut outcome = solve_project_with_stimulus(&work, &request, &derivation, &stimulus)?;
        // solution 自证身份：job_id + snapshot_sha256（manifest/bundle 之外再次对账）。
        if let Some(object) = outcome.solution.as_object_mut() {
            object.insert("job_id".to_string(), json!(job_id));
            object.insert("snapshot_sha256".to_string(), json!(snapshot_sha256));
        }
        let solution_bytes = serde_json::to_vec_pretty(&outcome.solution).map_err(|error| {
            SolveError::new(
                E_SOLVE_IO,
                STAGE_BUNDLE,
                format!("cannot serialize solution.json with job binding: {error}"),
            )
        })?;
        let solution_relative = format!("{SOLUTION_DIR}/{SOLUTION_FILE}");
        fs::write(work.join(SOLUTION_DIR).join(SOLUTION_FILE), &solution_bytes).map_err(
            |error| {
                SolveError::new(
                    E_SOLVE_IO,
                    STAGE_BUNDLE,
                    format!("cannot rewrite solution.json with job binding: {error}"),
                )
            },
        )?;
        let (_, _, manifest_sha256) =
            seal_manifest(&work, &[solution_relative.as_str(), PLAN_ARTIFACT_PATH])?;
        outcome.solution_sha256 = sha256_hex(&solution_bytes);
        outcome.manifest_sha256 = manifest_sha256;
        let published = solution_bundle::publish_bundle(
            project_dir,
            job_id,
            &work,
            &snapshot_sha256,
            &request.group_curves,
            &document.targets.bindings,
        )
        .map_err(|error| {
            bundle_io_error(
                STAGE_BUNDLE,
                "cannot publish immutable solve bundle",
                &error,
            )
        })?;
        outcome.solution_path = published.job_dir.join(SOLUTION_DIR).join(SOLUTION_FILE);
        outcome.plan_path = published.job_dir.join(PLAN_ARTIFACT_PATH);
        outcome.manifest_path = published.job_dir.join(PROJECT_MANIFEST_FILE);
        outcome.analysis_report_path = published.job_dir.join("analysis").join("report.json");
        Ok(FrozenSolveOutcome {
            job_id: job_id.to_string(),
            bundle_dir: published.job_dir.clone(),
            snapshot_sha256: snapshot_sha256.clone(),
            bundle_manifest_path: published
                .job_dir
                .join(solution_bundle::BUNDLE_MANIFEST_FILE),
            bundle_manifest_sha256: published.bundle_manifest_sha256,
            bundle_manifest: published.manifest,
            targets: document.targets.bindings.clone(),
            outcome,
        })
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// 读取并逐项对账某 job 的 bundle manifest（供 REST 摘要/apply/compare 使用）。
pub fn read_solve_bundle_manifest(
    projects_root: &Path,
    project_id: &str,
    job_id: &str,
) -> Result<(BundleManifest, Vec<u8>), solution_bundle::BundleError> {
    let project_dir = projects_root.join(project_id);
    solution_bundle::read_bundle_manifest(&project_dir, job_id)
}

/// 只读指定 job bundle 的产物（永不回退工程当前文件）。
pub fn read_solve_bundle_artifact(
    projects_root: &Path,
    project_id: &str,
    job_id: &str,
    name: &str,
) -> Result<Vec<u8>, solution_bundle::BundleError> {
    let project_dir = projects_root.join(project_id);
    solution_bundle::read_bundle_artifact(&project_dir, job_id, name)
}

// ---------------------------------------------------------------------------
// 单测：stimulus 缺省从测量回执推导。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::targets::{derive_groups, GroupView, SpeakerRow};

    fn temp_project(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "khaen-solve-stimulus-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join(PROJECT_MEASUREMENT_DIR)).expect("temp project dir");
        path
    }

    /// 与 2026-12-14 N150 真机实测（0.2.38）的 tool-receipt.json 同形：worker 自报
    /// sweep.pre_seconds=1.5、devices.settle_ms=1200（采集里扫频起点 = settle + pre = 2.7 s）。
    fn device_receipt() -> Value {
        json!({
            "schema": "khaen-measure-tool-receipt/v1",
            "sample_rate_hz": 48_000,
            "level_dbfs": -30.0,
            "devices": { "playback": "hw:1,0", "capture": "hw:2,0", "settle_ms": 1_200 },
            "sweep": {
                "start_hz": 20.0,
                "end_hz": 20_000.0,
                "seconds": 5.0,
                "fade_ms": 10.0,
                "repeats": 3,
                "repeat_gap_seconds": 0.5,
                "pre_seconds": 1.5,
                "post_seconds": 1.5,
            },
        })
    }

    fn write_receipt(project_dir: &Path, receipt: &Value) {
        let path = project_dir
            .join(PROJECT_MEASUREMENT_DIR)
            .join(TOOL_RECEIPT_FILE);
        fs::write(
            &path,
            serde_json::to_vec_pretty(receipt).expect("receipt json"),
        )
        .expect("write tool receipt");
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn total_latency_budget_converts_validates_and_resolves_for_solve_jobs() {
        assert_eq!(budget_samples_from_ms(None, 48_000).unwrap(), None);
        assert_eq!(
            budget_samples_from_ms(Some(200.0), 48_000).unwrap(),
            Some(9600)
        );
        assert!(budget_samples_from_ms(Some(0.0), 48_000).is_err());
        assert!(budget_samples_from_ms(Some(f64::NAN), 48_000).is_err());
        assert!(budget_samples_from_ms(Some(200.0), 96_000).is_err()); // 19200 > host hard 16384
        let mut inputs = SolveJobInputs {
            project: None,
            group_curves: BTreeMap::from([("front".to_string(), "c".repeat(64))]),
            stimulus: None,
            block_size: None,
            channels: None,
            fir: None,
            total_latency_budget_ms: None,
            runtime_stage_delays_ms: None,
            runtime_stage_delays_origin: None,
        };
        validate_solve_inputs(&inputs).expect("budget None is valid");
        let old_json = serde_json::to_value(&inputs).unwrap();
        assert!(
            old_json.get("total_latency_budget_ms").is_none(),
            "None must not add a key to old-shaped JSON"
        );
        inputs.total_latency_budget_ms = Some(200.0);
        validate_solve_inputs(&inputs).expect("200ms at 48k is within host hard limit");
        let resolved = resolve_solve_request(&inputs, "default").unwrap();
        assert_eq!(resolved.total_latency_budget_ms, Some(200.0));
        inputs.total_latency_budget_ms = Some(-1.0);
        let (field, reason) = validate_solve_inputs(&inputs).unwrap_err();
        assert!(
            field.contains("total_latency_budget_ms"),
            "{field}: {reason}"
        );
        let old_inputs: SolveJobInputs = serde_json::from_value(json!({
            "project": null, "group_curves": {"front": "c".repeat(64)},
            "stimulus": null, "block_size": null, "channels": null, "fir": null
        }))
        .unwrap();
        assert_eq!(old_inputs.total_latency_budget_ms, None);
    }

    /// 回执 pre 1.5 + settle 1200 -> 推导出的 pre_seconds = 2.7；其它字段与回执一致。
    #[test]
    fn pre_seconds_is_derived_from_the_receipt_sweep_plus_the_device_settle() {
        let project = temp_project("derive");
        write_receipt(&project, &device_receipt());

        let resolution = resolve_stimulus(None, &project);

        assert_eq!(resolution.receipt_status(), ReceiptStatus::Read);
        // 核心：pre = 回执 sweep.pre_seconds 1.5 + devices.settle_ms 1200/1000 = 2.7
        assert_close(resolution.spec.pre_seconds, 2.7);
        // 其余字段跟着回执（不是分析缺省）。
        assert_eq!(resolution.spec.sample_rate_hz, 48_000);
        assert_close(resolution.spec.level_dbfs, -30.0);
        assert_close(resolution.spec.start_hz, 20.0);
        assert_close(resolution.spec.end_hz, 20_000.0);
        assert_close(resolution.spec.seconds, 5.0);
        assert_close(resolution.spec.fade_ms, 10.0);
        assert_eq!(resolution.spec.repeats, 3);
        assert_close(resolution.spec.repeat_gap_seconds, 0.5);
        assert_close(resolution.spec.post_seconds, 1.5);
        // 来源与原因可诊断（= solution.json 的 stimulus_source）。
        assert_eq!(
            resolution.origin("pre_seconds"),
            Some(StimulusOrigin::Receipt)
        );
        let reason = &resolution.field("pre_seconds").expect("pre field").reason;
        assert!(reason.contains("devices.settle_ms 1200"), "{reason}");
        assert_eq!(
            resolution.source_json()["fields"]["pre_seconds"]["origin"].as_str(),
            Some("receipt")
        );
        // notes 写明"从回执推导"，读者不用猜 2.7 是哪儿来的。
        assert!(
            resolution
                .notes()
                .iter()
                .any(|note| note.contains("pre_seconds = 2.7")
                    && note.contains("devices.settle_ms 1200")),
            "{:?}",
            resolution.notes()
        );
    }

    /// 请求显式给 pre_seconds 1.5 -> 结果用 1.5（显式优先），settle 不再叠加。
    #[test]
    fn explicit_pre_seconds_wins_and_gets_no_settle_added() {
        let project = temp_project("explicit");
        write_receipt(&project, &device_receipt());
        let input = StimulusInput {
            pre_seconds: Some(1.5),
            ..StimulusInput::default()
        };

        let resolution = resolve_stimulus(Some(&input), &project);

        // 显式 1.5 就是 1.5：没有 +1.2，也没有被回执的 2.7 覆盖。
        assert_close(resolution.spec.pre_seconds, 1.5);
        assert_eq!(
            resolution.origin("pre_seconds"),
            Some(StimulusOrigin::Request)
        );
        // 其余没给的字段照样来自回执（逐字段兜底，不是整份放弃推导）。
        assert_eq!(resolution.spec.repeats, 3);
        assert_close(resolution.spec.seconds, 5.0);
        // 没有任何"退回缺省"的字段 -> 没有备注噪声。
        assert!(resolution.notes().is_empty(), "{:?}", resolution.notes());
    }

    /// 回执缺失 / 坏 JSON -> 退回现有缺省，并把"来自缺省 + 原因"写进 notes 与字段记录（不静默）。
    #[test]
    fn missing_or_broken_receipt_falls_back_to_defaults_and_says_why() {
        let defaults = StimulusSpec::default();

        // (a) 回执文件不存在。
        let missing = temp_project("missing");
        let resolution = resolve_stimulus(None, &missing);
        assert_eq!(resolution.receipt_status(), ReceiptStatus::Missing);
        assert_eq!(resolution.spec, defaults);
        assert_eq!(
            resolution.origin("pre_seconds"),
            Some(StimulusOrigin::Default)
        );
        let note = resolution
            .notes()
            .first()
            .expect("a note explaining the fallback");
        assert!(note.contains("analysis defaults"), "{note}");
        assert!(note.contains("missing"), "{note}");
        assert!(note.contains("measurement/tool-receipt.json"), "{note}");
        let reason = &resolution.field("pre_seconds").expect("pre field").reason;
        assert!(reason.contains("records no sweep.pre_seconds"), "{reason}");
        assert!(reason.contains("settle_ms"), "{reason}");

        // (b) 回执是坏 JSON：同样是"退回缺省 + 说出为什么"，不是静默，也不是错误。
        let broken = temp_project("broken");
        fs::write(
            broken.join(PROJECT_MEASUREMENT_DIR).join(TOOL_RECEIPT_FILE),
            br#"{"sweep": ["#,
        )
        .expect("write broken receipt");
        let resolution = resolve_stimulus(None, &broken);
        assert_eq!(resolution.receipt_status(), ReceiptStatus::InvalidJson);
        assert_eq!(resolution.spec, defaults);
        let note = resolution
            .notes()
            .first()
            .expect("a note explaining the fallback");
        assert!(note.contains("invalid_json"), "{note}");
        assert!(!resolution.receipt_detail().unwrap_or_default().is_empty());
    }

    /// 回执有 sweep.pre_seconds 但少了 devices.settle_ms：不猜（不用 1.5 顶 2.7），退回缺省并说明。
    #[test]
    fn a_receipt_without_settle_ms_does_not_guess_pre_seconds() {
        let project = temp_project("no-settle");
        let mut receipt = device_receipt();
        receipt["devices"]
            .as_object_mut()
            .expect("devices block")
            .remove("settle_ms");
        write_receipt(&project, &receipt);

        let resolution = resolve_stimulus(None, &project);

        // 只用 sweep.pre_seconds 会少算整段 settle：退回分析缺省。
        assert_close(
            resolution.spec.pre_seconds,
            StimulusSpec::default().pre_seconds,
        );
        assert_eq!(
            resolution.origin("pre_seconds"),
            Some(StimulusOrigin::Default)
        );
        let reason = &resolution.field("pre_seconds").expect("pre field").reason;
        assert!(reason.contains("devices.settle_ms"), "{reason}");
        assert!(reason.contains("under-declare"), "{reason}");
        assert!(
            resolution
                .notes()
                .iter()
                .any(|note| note.contains("pre_seconds") && note.contains("devices.settle_ms")),
            "{:?}",
            resolution.notes()
        );
        // 其它字段仍然来自回执（逐字段兜底）。
        assert_close(resolution.spec.seconds, 5.0);
        assert_eq!(resolution.spec.repeats, 3);
    }

    /// 11 个字段全部显式声明 -> 连回执都不读（显式请求与回执文件解耦）。
    #[test]
    fn a_full_explicit_stimulus_does_not_read_the_receipt() {
        let project = temp_project("full");
        fs::write(
            project
                .join(PROJECT_MEASUREMENT_DIR)
                .join(TOOL_RECEIPT_FILE),
            b"not json",
        )
        .expect("write broken receipt");
        let input = StimulusInput {
            sample_rate_hz: Some(48_000),
            start_hz: Some(20.0),
            end_hz: Some(20_000.0),
            seconds: Some(5.0),
            level_dbfs: Some(-30.0),
            fade_ms: Some(10.0),
            repeats: Some(3),
            repeat_gap_seconds: Some(0.5),
            pre_seconds: Some(2.7),
            post_seconds: Some(1.5),
            tail_s: Some(0.9),
        };

        let resolution = resolve_stimulus(Some(&input), &project);

        assert_eq!(resolution.receipt_status(), ReceiptStatus::Skipped);
        assert_eq!(resolution.spec, input.to_spec());
        assert!(resolution.notes().is_empty(), "{:?}", resolution.notes());
    }

    fn ir_at(channel: u32, position_id: Option<&str>) -> IrArtifact {
        IrArtifact {
            channel,
            path: PathBuf::from(format!(
                "analysis/ir/{}/ch{channel}.f32",
                position_id.unwrap_or("legacy")
            )),
            frames: 64,
            bytes: 256,
            sha256: "0".repeat(64),
            position_id: position_id.map(str::to_string),
            position_label: None,
            position_role: None,
            position_weight: None,
        }
    }

    #[test]
    fn ensure_one_ir_per_channel_accepts_unique_channels_and_legacy_irs() {
        let legacy = vec![ir_at(0, None), ir_at(1, None)];
        assert!(ensure_one_ir_per_channel(&legacy).is_ok());
        assert!(ensure_one_ir_per_channel(&[]).is_ok());
        // 全部通道都来自同一个测点：仍是单测点求解。
        let same_position = vec![ir_at(0, Some("front")), ir_at(1, Some("front"))];
        assert!(ensure_one_ir_per_channel(&same_position).is_ok());
    }

    #[test]
    fn ensure_one_ir_per_channel_rejects_duplicate_channel_irs() {
        let multi = vec![ir_at(0, Some("front")), ir_at(0, Some("rear"))];
        let error =
            ensure_one_ir_per_channel(&multi).expect_err("duplicate channel must fail closed");
        assert!(error.contains("channel 0"), "{error}");
        assert!(error.contains("multiple positions detected"), "{error}");
        assert!(
            error.contains("multi-position solve is not wired"),
            "{error}"
        );
        // 即便是同身份的重复（解析器已拒）或没有测点的重复，也不能被覆盖。
        let duplicate_legacy = vec![ir_at(0, None), ir_at(0, None)];
        assert!(ensure_one_ir_per_channel(&duplicate_legacy).is_err());
    }

    #[test]
    fn ensure_one_ir_per_channel_rejects_mixed_or_multiple_positions() {
        let mixed = vec![ir_at(0, Some("front")), ir_at(1, None)];
        let error =
            ensure_one_ir_per_channel(&mixed).expect_err("mixed positions must fail closed");
        assert!(error.contains("multiple positions detected"), "{error}");
        assert!(error.contains("front"), "{error}");
        let split = vec![ir_at(0, Some("front")), ir_at(1, Some("rear"))];
        let error = ensure_one_ir_per_channel(&split).expect_err("two positions must fail closed");
        assert!(error.contains("front"), "{error}");
        assert!(error.contains("rear"), "{error}");
        let mut ambiguous = ir_at(0, None);
        ambiguous.position_weight = Some(1.0);
        let error =
            ensure_one_ir_per_channel(&[ambiguous]).expect_err("orphan metadata must fail closed");
        assert!(error.contains("ambiguous position metadata"), "{error}");
    }

    fn positioned_ir(
        channel: u32,
        position_id: Option<&str>,
        label: Option<&str>,
        role: Option<&str>,
        weight: Option<f64>,
    ) -> IrArtifact {
        let mut ir = ir_at(channel, position_id);
        ir.position_label = label.map(str::to_string);
        ir.position_role = role.map(str::to_string);
        ir.position_weight = weight;
        ir
    }

    fn measured_curve_at(marker: f64) -> MeasuredCurve {
        MeasuredCurve {
            grid: vec![100.0, 1_000.0, 10_000.0],
            values_db: vec![marker, 0.0, marker - 3.0],
            sha256: format!("{marker:.1}"),
        }
    }

    fn channel_target(dac: u16) -> ChannelTarget {
        ChannelTarget {
            dac,
            group: "all".to_string(),
            curve: "curve".to_string(),
            selection_reason: SELECTION_FALLBACK_ALL,
            is_dedicated_override: false,
            overrides_all: false,
        }
    }

    fn group_derivation(spec: &[(u16, &str)]) -> GroupsDerivation {
        let rows: Vec<SpeakerRow> = spec
            .iter()
            .map(|(channel, role)| SpeakerRow {
                channel: *channel,
                role: SpeakerRole::parse(role).expect("canonical test role"),
            })
            .collect();
        derive_groups(&rows)
    }

    fn declared(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(group, curve)| (group.to_string(), curve.to_string()))
            .collect()
    }

    #[test]
    fn assign_group_curves_prefers_each_dedicated_group_over_all() {
        let derivation = group_derivation(&[(0, "L"), (1, "R"), (2, "Ls"), (3, "LFE")]);
        let curves = declared(&[
            (GROUP_ALL, "all-curve"),
            (GROUP_FRONT, "front-curve"),
            (GROUP_SURROUND, "surround-curve"),
            (GROUP_SUB, "sub-curve"),
        ]);
        let assignments = assign_group_curves(&derivation, &curves, &[0, 1, 2, 3]).expect("assign");
        let answer: Vec<(u16, &str, &str, &str, bool, bool)> = assignments
            .iter()
            .map(|item| {
                (
                    item.dac,
                    item.group.as_str(),
                    item.curve.as_str(),
                    item.selection_reason,
                    item.is_dedicated_override,
                    item.overrides_all,
                )
            })
            .collect();
        assert_eq!(
            answer,
            vec![
                (
                    0,
                    "front",
                    "front-curve",
                    SELECTION_EXPLICIT_SPECIFIC,
                    true,
                    true
                ),
                (
                    1,
                    "front",
                    "front-curve",
                    SELECTION_EXPLICIT_SPECIFIC,
                    true,
                    true
                ),
                (
                    2,
                    "surround",
                    "surround-curve",
                    SELECTION_EXPLICIT_SPECIFIC,
                    true,
                    true
                ),
                (
                    3,
                    "sub",
                    "sub-curve",
                    SELECTION_EXPLICIT_SPECIFIC,
                    true,
                    true
                ),
            ]
        );
    }

    #[test]
    fn assign_group_curves_falls_back_to_all_and_leaves_unmatched_channels_alone() {
        let derivation = group_derivation(&[(0, "L"), (1, "R"), (2, "Ls"), (3, "LFE")]);
        let curves = declared(&[(GROUP_ALL, "all-curve"), (GROUP_FRONT, "front-curve")]);
        // 0 = 专用 front；2/3 无专用声明 -> all；9 不在布局任何组里 -> 不分配。
        let assignments = assign_group_curves(&derivation, &curves, &[0, 2, 3, 9]).expect("assign");
        assert_eq!(assignments.len(), 3);
        assert_eq!(assignments[0].group, GROUP_FRONT);
        assert_eq!(assignments[0].curve, "front-curve");
        assert!(assignments[0].is_dedicated_override);
        assert!(assignments[0].overrides_all);
        for assignment in &assignments[1..] {
            assert_eq!(assignment.group, GROUP_ALL);
            assert_eq!(assignment.curve, "all-curve");
            assert_eq!(assignment.selection_reason, SELECTION_FALLBACK_ALL);
            assert!(!assignment.is_dedicated_override);
            assert!(!assignment.overrides_all);
        }
        assert_eq!(assignments[1].dac, 2);
        assert_eq!(assignments[2].dac, 3);
        assert!(assignments.iter().all(|item| item.dac != 9));
    }

    #[test]
    fn assign_group_curves_uses_fixed_priority_when_dedicated_groups_overlap() {
        // 真实的角色家族互不重叠；这里故意让专用组重叠，固定优先级本身才可独立验证。
        let ids = [
            GROUP_FRONT,
            GROUP_SURROUND,
            GROUP_HEIGHT,
            GROUP_SUB,
            GROUP_CUSTOM,
            GROUP_ALL,
        ];
        let derivation = GroupsDerivation {
            layout: Some("synthetic-priority".to_string()),
            source: "test",
            groups: vec![
                GroupView {
                    id: GROUP_ALL,
                    roles: vec![],
                    channels: vec![0, 1, 2, 3, 4],
                    inherits: None,
                },
                GroupView {
                    id: GROUP_FRONT,
                    roles: vec![],
                    channels: vec![0],
                    inherits: Some(GROUP_ALL),
                },
                GroupView {
                    id: GROUP_SURROUND,
                    roles: vec![],
                    channels: vec![0, 1],
                    inherits: Some(GROUP_ALL),
                },
                GroupView {
                    id: GROUP_HEIGHT,
                    roles: vec![],
                    channels: vec![0, 1, 2],
                    inherits: Some(GROUP_ALL),
                },
                GroupView {
                    id: GROUP_SUB,
                    roles: vec![],
                    channels: vec![0, 1, 2, 3],
                    inherits: Some(GROUP_ALL),
                },
                GroupView {
                    id: GROUP_CUSTOM,
                    roles: vec![],
                    channels: vec![0, 1, 2, 3, 4],
                    inherits: Some(GROUP_ALL),
                },
            ],
            reasons: BTreeMap::new(),
        };
        let curves: BTreeMap<String, String> = ids
            .iter()
            .map(|group| (group.to_string(), format!("{group}-curve")))
            .collect();
        let assignments =
            assign_group_curves(&derivation, &curves, &[0, 1, 2, 3, 4]).expect("assign");
        let got: Vec<(u16, &str, &str)> = assignments
            .iter()
            .map(|item| (item.dac, item.group.as_str(), item.curve.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, "front", "front-curve"),
                (1, "surround", "surround-curve"),
                (2, "height", "height-curve"),
                (3, "sub", "sub-curve"),
                (4, "custom", "custom-curve"),
            ]
        );
        assert!(assignments
            .iter()
            .all(|item| item.is_dedicated_override && item.overrides_all));
    }

    #[test]
    fn group_mapping_preview_reports_real_assignment_fit_and_preserved_channels() {
        let derivation = group_derivation(&[(0, "L"), (1, "R"), (2, "Ls"), (3, "LFE")]);
        let curves = declared(&[(GROUP_ALL, "all-curve"), (GROUP_FRONT, "front-curve")]);
        let measured = [0u32, 2, 3, 9];
        let assignments = assign_group_curves(&derivation, &curves, &measured).expect("assign");
        // 只有 all 组成功拟合了：front 通道的 fit_executed 必须如实为 false，不能按 assignment 猜 true。
        let fitted: BTreeSet<String> = [GROUP_ALL.to_string()].into_iter().collect();
        let preview = group_mapping_preview(&curves, &assignments, &fitted, &measured);
        assert_eq!(preview["declared_groups"], json!(["all", "front"]));
        assert_eq!(
            preview["channels"],
            json!([
                {
                    "dac": 0, "name": "CH0", "assigned_group": "front", "curve_id": "front-curve",
                    "fit_executed": false, "selection_reason": "explicit_specific",
                    "is_dedicated_override": true, "overrides_all": true
                },
                {
                    "dac": 2, "name": "CH2", "assigned_group": "all", "curve_id": "all-curve",
                    "fit_executed": true, "selection_reason": "fallback_all",
                    "is_dedicated_override": false, "overrides_all": false
                },
                {
                    "dac": 3, "name": "CH3", "assigned_group": "all", "curve_id": "all-curve",
                    "fit_executed": true, "selection_reason": "fallback_all",
                    "is_dedicated_override": false, "overrides_all": false
                }
            ])
        );
        assert_eq!(
            preview["unprocessed_channels"],
            json!([
                { "dac": 9, "name": "CH9", "preserved_model_correction": true }
            ])
        );
        // 已处理通道绝不能被同时列为未处理。
        let unprocessed = preview["unprocessed_channels"].as_array().expect("array");
        assert!(unprocessed
            .iter()
            .all(|entry| entry["dac"] != 0 && entry["dac"] != 2 && entry["dac"] != 3));
    }

    #[test]
    fn classify_ir_positions_preserves_real_roles_weights_and_labels() {
        let irs = vec![
            positioned_ir(0, Some("front"), Some("Front"), Some("design"), Some(0.5)),
            positioned_ir(1, Some("front"), Some("Front"), Some("design"), Some(0.5)),
            positioned_ir(0, Some("mid"), None, None, Some(2.0)),
            positioned_ir(1, Some("mid"), None, None, Some(2.0)),
            positioned_ir(0, Some("rear"), Some("Rear"), Some("validation"), None),
            positioned_ir(1, Some("rear"), Some("Rear"), Some("validation"), None),
        ];
        let IrPositioning::Multipoint(positions) = classify_ir_positions(&irs).expect("valid")
        else {
            panic!("positioned IRs must classify as multipoint");
        };
        assert_eq!(positions.len(), 3);
        assert_eq!(positions[0].position_id, "front");
        assert_eq!(positions[0].label, "Front");
        assert_eq!(positions[0].role, "design");
        assert_eq!(positions[0].weight, 0.5);
        // 缺省 role 必须是 design，缺省 weight 必须是 1.0；label 缺省回退到 position_id。
        assert_eq!(positions[1].position_id, "mid");
        assert_eq!(positions[1].label, "mid");
        assert_eq!(positions[1].role, "design");
        assert_eq!(positions[1].weight, 2.0);
        assert_eq!(positions[2].role, "validation");
        assert_eq!(positions[2].weight, 1.0);
        assert!(positions[2].is_holdout());
        // 旧单点（没有 position_*）保持 Legacy。
        assert!(matches!(
            classify_ir_positions(&[ir_at(0, None), ir_at(1, None)]),
            Ok(IrPositioning::Legacy)
        ));
    }

    #[test]
    fn build_multipoint_fit_inputs_uses_each_real_position_curve() {
        let positions = vec![
            ResolvedPosition {
                position_id: "front".to_string(),
                label: "Front".to_string(),
                role: "design",
                weight: 0.5,
            },
            ResolvedPosition {
                position_id: "mid".to_string(),
                label: "Mid".to_string(),
                role: "design",
                weight: 2.0,
            },
            ResolvedPosition {
                position_id: "rear".to_string(),
                label: "Rear".to_string(),
                role: "validation",
                weight: 1.0,
            },
        ];
        let channels = vec![channel_target(0), channel_target(1)];
        let mut measured: MeasuredByPosition = BTreeMap::new();
        for (p_index, position) in positions.iter().enumerate() {
            let mut per_channel = BTreeMap::new();
            for channel in &channels {
                // 每个测点/通道都有不同的曲线，任何别名/覆盖都会被抓到。
                let marker = 10.0 * (p_index as f64 + 1.0) + f64::from(channel.dac);
                per_channel.insert(channel.dac, measured_curve_at(marker));
            }
            measured.insert(position.position_id.clone(), per_channel);
        }
        let (plan, curves) =
            build_multipoint_fit_inputs("demo", "stereo", 48_000, &channels, &positions, &measured)
                .expect("valid multipoint fit inputs");
        assert_eq!(plan.positions.len(), 3);
        assert_eq!(plan.design_positions().count(), 2);
        assert_eq!(plan.validation_positions().count(), 1);
        assert_eq!(plan.positions[0].label, "Front");
        assert_eq!(plan.positions[0].weight, 0.5);
        assert_eq!(plan.positions[1].weight, 2.0);
        assert_eq!(plan.positions[2].role_str(), "validation");
        assert!(plan
            .positions
            .iter()
            .all(|p| p.mic_orientation.as_deref() == Some(MIC_ORIENTATION)));
        assert_eq!(curves.len(), 6);
        for (p_index, position) in positions.iter().enumerate() {
            for channel in &channels {
                let name = channel_name(channel.dac);
                let curve = curves
                    .iter()
                    .find(|curve| curve.position == position.label && curve.channel == name)
                    .expect("real position x channel curve");
                let marker = 10.0 * (p_index as f64 + 1.0) + f64::from(channel.dac);
                assert_eq!(curve.points[0].mag_db, marker);
                assert_eq!(curve.points[2].mag_db, marker - 3.0);
            }
        }
    }

    #[test]
    fn build_multipoint_fit_inputs_rejects_invalid_plans_and_missing_coverage() {
        let channels = vec![channel_target(0)];
        let design_only = vec![ResolvedPosition {
            position_id: "front".to_string(),
            label: "Front".to_string(),
            role: "design",
            weight: 1.0,
        }];
        let mut measured: MeasuredByPosition = BTreeMap::new();
        measured.insert("front".to_string(), {
            let mut m = BTreeMap::new();
            m.insert(0, measured_curve_at(1.0));
            m
        });
        let (plan, curves) = build_multipoint_fit_inputs(
            "demo",
            "stereo",
            48_000,
            &channels,
            &design_only,
            &measured,
        )
        .expect("design-only multipoint must be valid without validation/holdout");
        assert_eq!(plan.design_count(), 1);
        assert_eq!(plan.validation_count(), 0);
        assert_eq!(plan.positions.len(), 1);
        assert_eq!(curves.len(), 1);
        assert_eq!(curves[0].position, "Front");

        // 只有 validation 没有 design 点：同样把真实测点列出来，不伪造 design 点。
        let validation_only = vec![ResolvedPosition {
            position_id: "rear".to_string(),
            label: "Rear".to_string(),
            role: "validation",
            weight: 2.5,
        }];
        let mut validation_measured: MeasuredByPosition = BTreeMap::new();
        validation_measured.insert("rear".to_string(), {
            let mut m = BTreeMap::new();
            m.insert(0, measured_curve_at(3.0));
            m
        });
        let error = build_multipoint_fit_inputs(
            "demo",
            "stereo",
            48_000,
            &channels,
            &validation_only,
            &validation_measured,
        )
        .expect_err("missing design position must fail");
        assert_eq!(error.code, E_SOLVE_MEASUREMENT);
        for needle in [
            "\"rear\"",
            "Rear",
            "validation",
            "weight 2.5",
            "0 design, 1 validation/holdout",
            "design position",
        ] {
            assert!(
                error.message.contains(needle),
                "missing {needle:?}: {}",
                error.message
            );
        }

        // 两个不同 position_id 用了同一个 label：positions 校验必须拒绝，不能静默合并。
        let duplicate_labels = vec![
            ResolvedPosition {
                position_id: "front".to_string(),
                label: "Same".to_string(),
                role: "design",
                weight: 1.0,
            },
            ResolvedPosition {
                position_id: "rear".to_string(),
                label: "Same".to_string(),
                role: "validation",
                weight: 1.0,
            },
        ];
        measured.insert("rear".to_string(), {
            let mut m = BTreeMap::new();
            m.insert(0, measured_curve_at(2.0));
            m
        });
        let error = build_multipoint_fit_inputs(
            "demo",
            "stereo",
            48_000,
            &channels,
            &duplicate_labels,
            &measured,
        )
        .expect_err("duplicate labels must fail");
        assert_eq!(error.code, E_SOLVE_MEASUREMENT);

        // 任一真实测点缺该通道的曲线：结构化失败，不拿别的测点顶替。
        let valid = vec![
            ResolvedPosition {
                position_id: "front".to_string(),
                label: "Front".to_string(),
                role: "design",
                weight: 1.0,
            },
            ResolvedPosition {
                position_id: "rear".to_string(),
                label: "Rear".to_string(),
                role: "validation",
                weight: 1.0,
            },
        ];
        let mut partial = measured.clone();
        partial.insert("rear".to_string(), BTreeMap::new());
        let error =
            build_multipoint_fit_inputs("demo", "stereo", 48_000, &channels, &valid, &partial)
                .expect_err("missing channel at a position must fail");
        assert_eq!(error.code, E_SOLVE_MEASUREMENT);
        assert!(error.message.contains("channel 0"), "{}", error.message);
        assert!(error.message.contains("rear"), "{}", error.message);
    }

    #[test]
    fn classify_ir_positions_rejects_mixed_orphan_duplicate_and_invalid_metadata() {
        let mixed = vec![
            ir_at(0, None),
            positioned_ir(1, Some("front"), None, None, None),
        ];
        let error = classify_ir_positions(&mixed).expect_err("mixed must fail");
        assert!(error.contains("mixed position metadata"), "{error}");

        let mut orphan = ir_at(0, None);
        orphan.position_role = Some("design".to_string());
        let error = classify_ir_positions(&[orphan]).expect_err("orphan must fail");
        assert!(error.contains("ambiguous position metadata"), "{error}");

        let duplicate = vec![
            positioned_ir(0, Some("front"), None, None, None),
            positioned_ir(0, Some("front"), None, None, None),
        ];
        let error = classify_ir_positions(&duplicate).expect_err("duplicate pair must fail");
        assert!(error.contains("duplicate (channel 0"), "{error}");

        let conflicting = vec![
            positioned_ir(0, Some("front"), Some("Front"), Some("design"), Some(1.0)),
            positioned_ir(1, Some("front"), Some("Front"), Some("design"), Some(2.0)),
        ];
        let error = classify_ir_positions(&conflicting).expect_err("conflicting weights fail");
        assert!(error.contains("conflicting metadata"), "{error}");

        let unknown_role = vec![positioned_ir(0, Some("front"), None, Some("holdout"), None)];
        let error = classify_ir_positions(&unknown_role).expect_err("unknown role must fail");
        assert!(error.contains("unknown role"), "{error}");

        let invalid_weight = vec![positioned_ir(
            0,
            Some("front"),
            None,
            Some("design"),
            Some(0.0),
        )];
        let error = classify_ir_positions(&invalid_weight).expect_err("zero weight must fail");
        assert!(error.contains("weight"), "{error}");

        let mixed_weight = vec![
            positioned_ir(0, Some("front"), None, Some("design"), Some(1.0)),
            positioned_ir(1, Some("front"), None, Some("validation"), Some(1.0)),
        ];
        let error = classify_ir_positions(&mixed_weight).expect_err("role conflict must fail");
        assert!(error.contains("conflicting metadata"), "{error}");
    }

    // ---- multipoint fit_group numerical integration (real fit_peq, not just request shape) ----

    fn multipoint_e2e_bump(freq_hz: f64, center_hz: f64, width_octaves: f64, gain_db: f64) -> f64 {
        let octaves = (freq_hz / center_hz).log2();
        gain_db * (-0.5 * (octaves / width_octaves).powi(2)).exp()
    }

    fn multipoint_e2e_curve(case_name: &str) -> MeasuredCurve {
        let grid = log_grid(20.0, 20_000.0, 1.0 / 12.0);
        let shape = |freq_hz: f64| match case_name {
            "design_a" => {
                multipoint_e2e_bump(freq_hz, 120.0, 0.45, 7.0)
                    + multipoint_e2e_bump(freq_hz, 2_500.0, 0.5, -4.0)
            }
            "design_b" => {
                multipoint_e2e_bump(freq_hz, 300.0, 0.35, 8.0)
                    + multipoint_e2e_bump(freq_hz, 4_000.0, 0.5, -5.0)
            }
            "holdout_a" => {
                multipoint_e2e_bump(freq_hz, 180.0, 0.5, 5.0)
                    + multipoint_e2e_bump(freq_hz, 1_600.0, 0.45, -3.0)
            }
            "holdout_b" => {
                multipoint_e2e_bump(freq_hz, 900.0, 0.4, 12.0)
                    + multipoint_e2e_bump(freq_hz, 350.0, 0.3, -8.0)
            }
            other => panic!("unknown synthetic curve {other:?}"),
        };
        let reference = shape(1_000.0);
        let values_db: Vec<f64> = grid
            .iter()
            .map(|freq_hz| shape(*freq_hz) - reference)
            .collect();
        assert!(grid.len() >= 2);
        assert!(grid.windows(2).all(|pair| pair[1] > pair[0]));
        assert!(values_db.iter().all(|value| value.is_finite()));
        let sha256 = sha256_hex(format!("multipoint-e2e:{case_name}").as_bytes());
        MeasuredCurve {
            grid,
            values_db,
            sha256,
        }
    }

    fn multipoint_e2e_position(
        position_id: &str,
        label: &str,
        role: &'static str,
        weight: f64,
    ) -> ResolvedPosition {
        ResolvedPosition {
            position_id: position_id.to_string(),
            label: label.to_string(),
            role,
            weight,
        }
    }

    fn multipoint_e2e_measured(positions: &[(ResolvedPosition, &str)]) -> MeasuredByPosition {
        let mut measured = BTreeMap::new();
        for (position, case_name) in positions {
            let mut channels = BTreeMap::new();
            channels.insert(0_u16, multipoint_e2e_curve(case_name));
            measured.insert(position.position_id.clone(), channels);
        }
        measured
    }

    fn multipoint_e2e_target(sample_rate_hz: u32) -> LoadedTarget {
        let target = khaen_designer::targets::builtin_flat(
            &khaen_designer::targets::BuiltinOptions::new(f64::from(sample_rate_hz)),
        )
        .expect("flat builtin target at solve sample rate");
        let target_sha256 = target.target_sha256().to_string();
        LoadedTarget {
            curve_id: "multipoint-e2e-flat".to_string(),
            curve_sha256: target_sha256.clone(),
            points_sha256: target_sha256.clone(),
            target,
            target_sha256,
        }
    }

    fn multipoint_e2e_fit_group(
        target: &LoadedTarget,
        channels: &[ChannelTarget],
        positions: &[ResolvedPosition],
        measured: &MeasuredByPosition,
    ) -> GroupFit {
        fit_group(
            "multipoint-e2e",
            "stereo",
            48_000,
            target,
            channels,
            &FitMeasurement::Multipoint {
                positions,
                measured,
            },
        )
        .expect("multipoint fit_group must succeed with valid synthetic curves")
    }

    #[test]
    fn multipoint_fit_group_uses_design_curves_and_keeps_holdout_read_only() {
        let target = multipoint_e2e_target(48_000);
        let channels = vec![ChannelTarget {
            dac: 0,
            group: "all".to_string(),
            curve: "multipoint-e2e-flat".to_string(),
            selection_reason: SELECTION_FALLBACK_ALL,
            is_dedicated_override: false,
            overrides_all: false,
        }];
        let design = multipoint_e2e_position("pos-design", "Design", "design", 1.0);
        let holdout = multipoint_e2e_position("pos-holdout", "Holdout", "validation", 1.0);
        let positions = vec![design.clone(), holdout.clone()];

        let baseline_measured = multipoint_e2e_measured(&[
            (design.clone(), "design_a"),
            (holdout.clone(), "holdout_a"),
        ]);
        let baseline = multipoint_e2e_fit_group(&target, &channels, &positions, &baseline_measured);
        assert_eq!(
            baseline.design.channels.len(),
            1,
            "one real channel was fitted"
        );
        assert_eq!(baseline.design.channels[0].name, "CH0");
        let baseline_bands = baseline.design.channels[0].bands.clone();
        assert!(
            !baseline_bands.is_empty(),
            "the fitted PEQ must contain real bands"
        );
        let baseline_stats = baseline.stats.get(&0).expect("CH0 fit stats present");
        assert!(
            baseline_stats["band_count"].as_u64().unwrap_or(0) > 0,
            "fit report must carry a positive band count: {baseline_stats}"
        );
        // 有效设计权重（不只请求）进入结果：solution 的每通道 fit 统计带出 solver 的
        // design 测点 label/role/weight 与残差，且不含 validation。
        let design_residuals = baseline_stats["design_position_residuals"]
            .as_array()
            .expect("design position residuals array");
        assert_eq!(design_residuals.len(), 1);
        assert_eq!(design_residuals[0]["label"], json!("Design"));
        assert_eq!(design_residuals[0]["role"], json!("design"));
        assert_eq!(design_residuals[0]["weight"], json!(1.0));
        assert!(design_residuals[0]["modal_rms_after_peq_db"]
            .as_f64()
            .is_some_and(f64::is_finite));
        // fit_group maps the validation position into the PEQ fit plan (otherwise fit_peq's
        // pre-declared design/validation gate would reject the plan).

        // Only the validation-position measured curve changes. The fitted PEQ, its
        // design-side stats, and the design/holdout split must be byte-for-byte equal.
        let holdout_measured = multipoint_e2e_measured(&[
            (design.clone(), "design_a"),
            (holdout.clone(), "holdout_b"),
        ]);
        let holdout_changed =
            multipoint_e2e_fit_group(&target, &channels, &positions, &holdout_measured);
        // The fitted coefficients must be identical. PeqDesign.source.measurement_sha256
        // is an input-provenance hash over all positions (including holdout), so the whole
        // PeqDesign struct is expected to differ there; the EQ result must not.
        assert_eq!(
            holdout_changed.design.channels, baseline.design.channels,
            "changing only validation measured curve must not move fitted PEQ bands",
        );
        assert_eq!(holdout_changed.design.fs, baseline.design.fs);
        assert_eq!(holdout_changed.design.mode, baseline.design.mode);
        assert_eq!(
            holdout_changed.design.allow_boost,
            baseline.design.allow_boost
        );
        assert_eq!(holdout_changed.design.band_hz, baseline.design.band_hz);
        assert_ne!(
            holdout_changed.design.source.measurement_sha256,
            baseline.design.source.measurement_sha256,
            "the changed holdout curve must reach the fit provenance hash (real input, not aliased)",
        );
        assert_eq!(
            holdout_changed.stats, baseline.stats,
            "changing only validation measured curve must not move design fit stats"
        );

        // Now change only the design-position measured curve. The fit must follow it.
        let design_measured = multipoint_e2e_measured(&[
            (design.clone(), "design_b"),
            (holdout.clone(), "holdout_a"),
        ]);
        let design_changed =
            multipoint_e2e_fit_group(&target, &channels, &positions, &design_measured);
        assert_ne!(
            design_changed.design, baseline.design,
            "changing the design measured curve must change the fitted PEQ"
        );
        assert_ne!(
            design_changed.design.channels[0].bands, baseline_bands,
            "design-position curve change must reach the fitted bands"
        );
    }

    #[test]
    #[ignore = "optional slow weight regression (~58s for two 2-design-position fits); run explicitly with --ignored"]
    fn multipoint_fit_group_weights_multiple_design_positions() {
        let target = multipoint_e2e_target(48_000);
        let channels = vec![ChannelTarget {
            dac: 0,
            group: "all".to_string(),
            curve: "multipoint-e2e-flat".to_string(),
            selection_reason: SELECTION_FALLBACK_ALL,
            is_dedicated_override: false,
            overrides_all: false,
        }];
        let front = multipoint_e2e_position("pos-front", "Front", "design", 4.0);
        let rear = multipoint_e2e_position("pos-rear", "Rear", "design", 1.0);
        let holdout = multipoint_e2e_position("pos-holdout", "Holdout", "validation", 1.0);
        let front_heavy_positions = vec![front.clone(), rear.clone(), holdout.clone()];
        let front_heavy_measured = multipoint_e2e_measured(&[
            (front.clone(), "design_a"),
            (rear.clone(), "design_b"),
            (holdout.clone(), "holdout_a"),
        ]);
        let front_heavy = multipoint_e2e_fit_group(
            &target,
            &channels,
            &front_heavy_positions,
            &front_heavy_measured,
        );

        let rear_heavy = multipoint_e2e_position("pos-rear", "Rear", "design", 4.0);
        let front_light = multipoint_e2e_position("pos-front", "Front", "design", 1.0);
        let rear_heavy_positions = vec![rear_heavy.clone(), front_light.clone(), holdout.clone()];
        let rear_heavy_measured = multipoint_e2e_measured(&[
            (front_light, "design_a"),
            (rear_heavy, "design_b"),
            (holdout, "holdout_a"),
        ]);
        let rear_heavy = multipoint_e2e_fit_group(
            &target,
            &channels,
            &rear_heavy_positions,
            &rear_heavy_measured,
        );

        assert_ne!(
            front_heavy.design.channels[0].bands, rear_heavy.design.channels[0].bands,
            "swapping 4:1 design-position weights must change the weighted fitted PEQ"
        );
        // 两边的有效权重与设计身份都必须如实进入 solution 统计（不是只有拟合系数变化）。
        // residuals 按 plan 的 design 声明顺序返回：rear_heavy 的声明顺序是 Rear 在前。
        for (fit, expected) in [
            (&front_heavy, [("Front", 4.0), ("Rear", 1.0)]),
            (&rear_heavy, [("Rear", 4.0), ("Front", 1.0)]),
        ] {
            let residuals = fit.stats[&0]["design_position_residuals"]
                .as_array()
                .expect("design position residuals array");
            let observed: Vec<(&str, f64)> = residuals
                .iter()
                .map(|item| {
                    (
                        item["label"].as_str().expect("label"),
                        item["weight"].as_f64().expect("weight"),
                    )
                })
                .collect();
            assert_eq!(observed, expected);
            assert!(residuals.iter().all(|item| item["role"] == json!("design")));
        }
    }

    /// 权重测试的较小粗网格（约 1/1 octave，保留端点）：同一形状函数的值，仅减少拟合采样点；
    /// 曲线数值来自真实形状函数，不是常值假数据。
    fn multipoint_fast_curve(case_name: &str) -> MeasuredCurve {
        let dense = multipoint_e2e_curve(case_name);
        let mut grid: Vec<f64> = dense.grid.iter().step_by(12).copied().collect();
        let mut values_db: Vec<f64> = dense.values_db.iter().step_by(12).copied().collect();
        let dense_end_hz = *dense.grid.last().expect("dense grid end");
        if grid.last().copied().expect("coarse grid non-empty") < dense_end_hz {
            grid.push(dense_end_hz);
            values_db.push(*dense.values_db.last().expect("dense values end"));
        }
        assert!(grid.len() >= 8);
        assert!(grid.windows(2).all(|pair| pair[1] > pair[0]));
        assert!(values_db.iter().all(|value| value.is_finite()));
        MeasuredCurve {
            grid,
            values_db,
            sha256: sha256_hex(format!("multipoint-fast:{case_name}").as_bytes()),
        }
    }

    fn multipoint_fast_measured(positions: &[(ResolvedPosition, &str)]) -> MeasuredByPosition {
        let mut measured = BTreeMap::new();
        for (position, case_name) in positions {
            let mut channels = BTreeMap::new();
            channels.insert(0_u16, multipoint_fast_curve(case_name));
            measured.insert(position.position_id.clone(), channels);
        }
        measured
    }

    /// 默认跑的较小权重已知答案：减少求解器阶段数/关闭目标 FIR，并用较小粗网格（不改拟合算法），
    /// 仍走 build_multipoint_fit_inputs -> fit_peq 的真实设计权重路径。
    fn multipoint_lightweight_weighted_fit(
        target: &LoadedTarget,
        positions: &[ResolvedPosition],
        measured: &MeasuredByPosition,
    ) -> khaen_calibration::peq_fit::PeqFitOutput {
        let channels = [channel_target(0)];
        let (plan, curves) = build_multipoint_fit_inputs(
            "multipoint-weight-fast",
            "synthetic",
            48_000,
            &channels,
            positions,
            measured,
        )
        .expect("valid lightweight multipoint inputs");
        let declared: Vec<(String, f64)> = plan
            .design_positions()
            .map(|position| (position.label.clone(), position.weight))
            .collect();
        let expected: Vec<(String, f64)> = positions
            .iter()
            .filter(|position| !position.is_holdout())
            .map(|position| (position.label.clone(), position.weight))
            .collect();
        assert_eq!(
            declared, expected,
            "effective design weights reach the solver plan"
        );
        let options = PeqFitOptions {
            max_total_stages: 3,
            wide_max_stages: 1,
            target_fir: khaen_calibration::peq_fit::TargetFirOptions {
                enabled: false,
                ..Default::default()
            },
            require_design_quality: false,
            require_position_minimums: false,
            ..PeqFitOptions::default()
        };
        let request = PeqFitRequest::new(&plan, &target.target, &curves)
            .with_options(options)
            .with_target_source(TargetSource::UserCurve);
        fit_peq(&request).expect("lightweight weighted multipoint fit")
    }

    #[test]
    fn multipoint_default_fast_weight_known_answer_changes_coefficients_and_stays_traceable() {
        let target = multipoint_e2e_target(48_000);
        let holdout = multipoint_e2e_position("pos-holdout", "Holdout", "validation", 1.0);
        let front_heavy_positions = vec![
            multipoint_e2e_position("pos-front", "Front", "design", 4.0),
            multipoint_e2e_position("pos-rear", "Rear", "design", 1.0),
            holdout.clone(),
        ];
        let rear_heavy_positions = vec![
            multipoint_e2e_position("pos-front", "Front", "design", 1.0),
            multipoint_e2e_position("pos-rear", "Rear", "design", 4.0),
            holdout.clone(),
        ];
        // 标签绑定真实曲线：Front 始终是 design_a、Rear 始终是 design_b，只交换权重。
        let front_heavy_measured = multipoint_fast_measured(&[
            (front_heavy_positions[0].clone(), "design_a"),
            (front_heavy_positions[1].clone(), "design_b"),
            (front_heavy_positions[2].clone(), "holdout_a"),
        ]);
        let rear_heavy_measured = multipoint_fast_measured(&[
            (rear_heavy_positions[0].clone(), "design_a"),
            (rear_heavy_positions[1].clone(), "design_b"),
            (rear_heavy_positions[2].clone(), "holdout_a"),
        ]);
        let front_heavy = multipoint_lightweight_weighted_fit(
            &target,
            &front_heavy_positions,
            &front_heavy_measured,
        );
        let rear_heavy = multipoint_lightweight_weighted_fit(
            &target,
            &rear_heavy_positions,
            &rear_heavy_measured,
        );
        let front_bands = &front_heavy.peq.channels[0].bands;
        let rear_bands = &rear_heavy.peq.channels[0].bands;
        assert!(
            !front_bands.is_empty(),
            "weighted fit must produce real PEQ bands"
        );
        assert!(
            !rear_bands.is_empty(),
            "weighted fit must produce real PEQ bands"
        );
        assert_ne!(
            front_bands, rear_bands,
            "swapping 4:1 design weights must change the fitted coefficients"
        );
        for (output, expected) in [
            (&front_heavy, [("Front", 4.0), ("Rear", 1.0)]),
            (&rear_heavy, [("Front", 1.0), ("Rear", 4.0)]),
        ] {
            let report = &output.report.channels[0];
            let traceable = fit_stat_json(report);
            let residuals = traceable["design_position_residuals"]
                .as_array()
                .expect("design position residuals array");
            let observed: Vec<(&str, f64)> = residuals
                .iter()
                .map(|item| {
                    (
                        item["label"].as_str().expect("label"),
                        item["weight"].as_f64().expect("weight"),
                    )
                })
                .collect();
            assert_eq!(
                observed, expected,
                "result-side weights must be the effective ones"
            );
            assert!(residuals.iter().all(|item| item["role"] == json!("design")));
            assert!(
                report
                    .modal_residual_per_position
                    .iter()
                    .all(|item| item.weight > 0.0),
                "solver residuals used positive real weights"
            );
        }
    }

    #[test]
    fn fit_group_bandwidth_failure_names_group_channels_positions_and_reason() {
        let target = multipoint_e2e_target(48_000);
        let positions = vec![
            multipoint_e2e_position("pos-design", "Design", "design", 1.5),
            multipoint_e2e_position("pos-holdout", "Holdout", "validation", 1.0),
        ];
        // 真实只有 100..180 Hz 的可信测量，覆盖跨度不足（hi 必须 > 2*lo）；不补造带外锚点。
        let narrow = MeasuredCurve {
            grid: vec![100.0, 140.0, 180.0],
            values_db: vec![0.5, -0.5, 0.25],
            sha256: sha256_hex(b"multipoint-narrow-band"),
        };
        let mut measured: MeasuredByPosition = BTreeMap::new();
        for position in &positions {
            measured.insert(
                position.position_id.clone(),
                [(0_u16, narrow.clone())].into_iter().collect(),
            );
        }
        let result = fit_group(
            "demo",
            "stereo",
            48_000,
            &target,
            &[channel_target(0)],
            &FitMeasurement::Multipoint {
                positions: &positions,
                measured: &measured,
            },
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!(
                "a 100..180 Hz-only fit must be rejected, not extrapolated from unmeasured anchors"
            ),
        };
        assert_eq!(error.code, E_SOLVE_FIT);
        for needle in [
            "group \"all\"",
            "CH0 (dac 0)",
            "position_id \"pos-design\", label \"Design\", role \"design\", weight 1.5",
            "position_id \"pos-holdout\", label \"Holdout\", role \"validation\", weight 1",
            "E_FIT_CURVE",
            "覆盖范围过窄（lo=100, hi=180）",
        ] {
            assert!(
                error.message.contains(needle),
                "missing {needle:?}: {}",
                error.message
            );
        }
    }

    #[test]
    fn multipoint_fit_group_bandlimited_sub_stays_inside_measured_band_without_out_of_band_anchors()
    {
        let target = multipoint_e2e_target(48_000);
        assert!(
            target
                .target
                .raw_points()
                .iter()
                .any(|point| point.freq_hz > 1_000.0),
            "the user target curve really has anchors outside the sub band"
        );
        let band = [25.0_f64, 120.0_f64];
        let in_band = |case_name: &str| {
            let dense = multipoint_e2e_curve(case_name);
            let selected: Vec<(f64, f64)> = dense
                .grid
                .iter()
                .zip(dense.values_db.iter())
                .filter(|(freq, _)| **freq >= band[0] && **freq <= band[1])
                .map(|(freq, value)| (*freq, *value))
                .collect();
            assert!(
                selected.len() >= 2,
                "bandlimited sub has real in-band samples only"
            );
            assert!(selected
                .iter()
                .all(|(freq, _)| *freq >= band[0] && *freq <= band[1]));
            MeasuredCurve {
                grid: selected.iter().map(|(freq, _)| *freq).collect(),
                values_db: selected.iter().map(|(_, value)| *value).collect(),
                sha256: sha256_hex(format!("bandlimited-sub:{case_name}").as_bytes()),
            }
        };
        let design = multipoint_e2e_position("pos-front-seat", "Front seat", "design", 1.0);
        let holdout = multipoint_e2e_position("pos-rear-seat", "Rear seat", "validation", 1.0);
        let positions = vec![design.clone(), holdout.clone()];
        let measured: MeasuredByPosition = [
            (
                design.position_id.clone(),
                [(0_u16, in_band("design_a"))].into_iter().collect(),
            ),
            (
                holdout.position_id.clone(),
                [(0_u16, in_band("holdout_a"))].into_iter().collect(),
            ),
        ]
        .into_iter()
        .collect();
        let fit = multipoint_e2e_fit_group(&target, &[channel_target(0)], &positions, &measured);
        assert!(!fit.design.channels[0].bands.is_empty());
        let stats = fit.stats.get(&0).expect("sub fit stats");
        let work_band = stats["work_band_hz"].as_array().expect("work band array");
        let lo = work_band[0].as_f64().expect("work band low");
        let hi = work_band[1].as_f64().expect("work band high");
        assert!(
            lo >= band[0] && hi <= band[1],
            "fit work band {lo}..{hi} Hz must stay inside the measured sub band {band:?}; it must not borrow target anchors outside the measurements"
        );
        let residuals = stats["design_position_residuals"]
            .as_array()
            .expect("design residuals");
        assert_eq!(residuals.len(), 1);
        assert_eq!(residuals[0]["label"], json!("Front seat"));
    }

    #[test]
    fn measured_curve_applies_frozen_response_curve_as_add_relative_to_1khz() {
        use khaen_calibration::mic_calibration::{MicResponseCurve, MicResponseSource};

        let impulse = [1.0_f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let raw = measured_curve(&impulse, 48_000).expect("raw curve");
        let curve = MicResponseCurve::new(
            vec![(20.0, 1.0), (1000.0, 2.0), (20_000.0, 6.0)],
            MicResponseSource::Ma1Frd,
            false,
        )
        .expect("valid response curve");
        let corrected = measured_curve_with_correction(&impulse, 48_000, Some(&curve))
            .expect("corrected curve");
        assert_eq!(corrected.grid, raw.grid);
        assert_ne!(
            corrected.sha256, raw.sha256,
            "curve must reach provenance hash"
        );
        let reference = curve.correction_db_at(REFERENCE_FREQ_HZ);
        for ((freq, before), after) in raw
            .grid
            .iter()
            .zip(raw.values_db.iter())
            .zip(corrected.values_db.iter())
        {
            let expected = before + curve.correction_db_at(*freq) - reference;
            assert!(
                (after - expected).abs() < 1e-12,
                "{freq} Hz: {after} vs {expected}"
            );
        }
        // 1 kHz 附近相对修正应约为 0（锚点不变），而低频得到 +1-2 = -1 dB、高频得到 6-2 = +4 dB 的相对偏移。
        let low = corrected
            .grid
            .iter()
            .position(|freq| (*freq - 20.0).abs() < 1.0)
            .expect("20 Hz grid point");
        assert!((corrected.values_db[low] - raw.values_db[low] + 1.0).abs() < 1e-9);
        let high = corrected
            .grid
            .iter()
            .position(|freq| (*freq - 20_000.0).abs() < 200.0)
            .expect("20 kHz grid point");
        assert!((corrected.values_db[high] - raw.values_db[high] - 4.0).abs() < 0.15);
    }
}
