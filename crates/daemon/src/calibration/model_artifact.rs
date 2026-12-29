//! 四步校准的第 4 步「应用」的**合并**路径：求解结果（projects/<id>/solution/solution.json）
//! -> 校准产物（khaen-delay-proposal/v1）-> 合并进 model 的写路径（POST /api/model/calibration）。
//!
//! # 为什么需要这条路径（2026-12-14 真机缺口）
//!
//! 四步链（measure -> targets -> solve -> apply）的求解步骤把结果写成工程目录里的
//! solution/solution.json **和**一份由 khaen_calibration::plan_compile::compile_peq_design
//! 编译出来的完整 ABI v3 方案 plan/plan.bin。那份方案的 content / crossover / matrix /
//! protection / routing **全部是 identity**，只把 PEQ 加在测量过的通道上——它是"纯 PEQ 夹具"，
//! 不是"这台机器的方案"。
//!
//! 而设备上正在跑的方案是**从 model.json 编译出来的**（startup_apply + model::compile），
//! 里面有真正的路由与低音管理。真机 /api/status.readback.content.folds（2026-12-14）实测为四条折叠：
//! src=0 -> dst=0 gain=1.0；src=0 -> dst=7 gain=0.5012；src=3 -> dst=0 gain=1.0；
//! src=3 -> dst=7 gain=1.0（dst7 = 低音炮；前置低频按 -6 dB 折进炮）。
//! 所以"把 plan.bin 推给引擎"= 用 identity 路由
//! **覆盖**设计路由：低音炮不再收到前置低频、各通道变全频直通。这就是 2026-12-14 真机
//! apply 之后只能立刻 rollback 的原因。
//!
//! # 已有的正确路径（本模块把它接到求解结果上）
//!
//! [crate::model::apply_calibration_artifact] 会解析一份 khaen-delay-proposal/v1 产物，
//! 把 modal_eq.channels[].bands 合并进 model 每通道的 PEQ，再走与 startup_apply **同一套**
//! 「编译 + prepare/commit + 落盘」管线；产物同时落 <state_dir>/calibration/apply-plan.json，
//! 所以**重启后 startup_apply 仍会把它合并进去**（路由/分频/低音管理也一并保留）。
//! 这条路径此前没有 HTTP 入口，只有测试在用；四步 apply 走的是"推 plan.bin"。
//!
//! # 本模块做的三件事
//!
//! 1. artifact_from_solution：solution.json -> 产物 JSON（纯函数、fail-closed）；
//! 2. prepare_from_solution / preview_merge：用 daemon 自己的事实（运行期采样率 / lane 数 /
//!    当前 model 的配置指纹）核对，**写之前**就判定这份产物会不会被真的合并；
//! 3. model_calibration：POST /api/model/calibration 的 handler（两种 body：产物 JSON，
//!    或 {"job":"job-00xx"} 让 daemon 自己从工程生成产物）。
//!
//! # 契约（照 [crate::model::calibration] 的现有契约，不新造一套）
//!
//! - **modal_eq.channels[].index 是唯一 join key**（DAC 序号），只放**有解的通道**；
//!   没有解出 PEQ 的通道**不出现在产物里**，也不编空 band（空 band 只会让段数统计失真）。
//! - **b/a 系数逐字照抄 solution.json**：系数是 designer 的 RBJ biquad 计算结果，
//!   **daemon 不重算系数**（重算会引入第二份实现，两边一旦漂移就会静默给错滤波器）。
//!   freq_hz / q / gain_db 只在产物里作追溯（产物解析不参与数学）。
//! - **采样率必须一致**：solution.json 声明的 plan.sample_rate_hz 与运行期采样率不符即
//!   拒绝（不同采样率的 biquad 系数等于给错滤波器）。
//! - **指纹必须对得上**：config_fingerprint 用 daemon 自己的
//!   [crate::model::calibration::live_config_fingerprint] 从**当前** model 算（channel 名 +
//!   分频 + 极性 + 已连接路由格子），与算法侧同一套 FNV-1a 口径。算法侧若用别的命名/极性口径，
//!   产物解析侧的四个候选指纹仍能对上（见 live_config_fingerprints），本模块只用主口径。
//! - **延迟段为空**：本产物只带模态 EQ，**绝不重写** model.hot.delay_ms（延迟由 model 自己
//!   管理；求解结果里也没有延迟建议）。
//!
//! # 被否掉的备选
//!
//! - **让求解 job 直接产出一份带 model 路由的 plan.bin**：那要把 model 的 content/crossover/
//!   matrix/protection 全量复制进算法侧，等于把 daemon 的编译规则抄一份到 crates/calibration
//!   ——两份规则一定会漂移，而且启动/看门狗的方案来源就不再单一。
//! - **让 POST /api/calibration/jobs/{id}/apply 默认改行为**：真机已跑过的 raw 路径（推
//!   plan.bin）语义不能变，改默认值等于让"应用校准"在两条不同的东西之间来回切换。
//!   所以新增独立的 POST /api/model/calibration，raw 路径一个字节都不动。
//! - **在 daemon 里重算 b/a**：见上（第二份实现 + 静默漂移风险）。
//! - **产物里放空 band 占位**：段数统计、receipt 的 modal_bands 都会失真，且编译期会多出
//!   无意义段；宁可让通道缺席并把名字写进 notes。
//!
//! # 代价与边界
//!
//! - [prepare_from_solution] 复刻了 apply_calibration_artifact 构造候选模型的**同一顺序**
//!   （ensure_structure_with -> merge_content_from_runtime -> normalize）来算指纹。
//!   那个顺序若改了，本模块必须跟着改；**漂移的方向是安全的**：预检会以
//!   calibration_fingerprint_mismatch 失败（什么都不写），而不是把段挂到错通道上。
//! - 从"算指纹"到"apply 内部重算指纹"之间仍有一个毫秒级窗口（与 model 写路径同一类窗口）：
//!   期间若有别的写事务改了 model，apply 的回执会带 used=false；本模块**不假装成功**，
//!   返回 409 calibration_merge_mismatch 并把回执原文放进 details（model 已写、图已换）。
//! - 每 lane 的段数上限（modal + IIR 分频 + DC blocker）由编译侧判；超限是 422
//!   （invalid_calibration），本模块不截断（截断后的 EQ 不是算法侧验证过的那一条）。
//! - 只支持 b/a 已归一化（a0 = 1）的 biquad：solution.json 里 designer 写出的系数本来如此，
//!   非归一化的手写产物在解析侧就被拒（422 invalid_calibration）。
//!
//! # 违背信号（后续出现这些做法说明偏离了原目的）
//!
//! - 为了让"校准生效"去改 raw plan 路径的默认行为，或在前端把 merged 路径当可选开关藏起来；
//! - 在 daemon 里重算 b/a，或在 channel 字段（designer 名）上做配对；
//! - 指纹/采样率不符时跳过检查、或改用"上一次的模态 EQ"；
//! - 把没有解出 PEQ 的通道补成空 band / 编造成段数；
//! - 产物里顺手写延迟（覆盖 model 自己的延迟语义）。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use khaen_core::plan::MAX_POST_FIR_TAPS;
use serde_json::{json, Map, Value};

use crate::calibration::measure_job::PROJECTS_DIR;
use crate::calibration::service::{CalibrationError, JobState, JOB_KIND_CALIBRATION_SOLVE};
use crate::calibration::solve_job::{SOLUTION_DIR, SOLUTION_FILE, SOLUTION_SCHEMA};
use crate::model::calibration;
use crate::model::calibration::{
    live_config_fingerprint, live_config_fingerprints, resolve_artifact, CalibrationArtifact,
    CalibrationEq, SCHEMA,
};
use crate::model::{self, ApiError, Model, Runtime};
use crate::DaemonState;

/// 请求体上限：产物不超过 4 MiB（解析侧同口径）+ JSON 余量；job 形式只有几十字节。
pub const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024 + 64 * 1024;
/// solution.json 读取上限（与产物同量级：32 lane × 32 段足够）。
pub const MAX_SOLUTION_BYTES: u64 = 8 * 1024 * 1024;
/// session_id 上限（与产物解析侧 MAX_SESSION_ID_CHARS 同口径）。
pub const MAX_SESSION_ID_CHARS: usize = 128;
/// 工程名在 session_id 里保留的最大字符数。
const SESSION_PROJECT_CHARS: usize = 48;
/// 双二阶段 a0 与 1 的容差（与产物解析侧同口径：产物不带 a0，归一化是硬前提）。
const A0_TOLERANCE: f64 = 1e-9;

/// 稳定错误码（REST error.code；**不要改字符串**，前端/测试按它匹配）。
pub mod code {
    /// 工程里没有 solution/solution.json（job 记着工程，但目录被删/被换）。
    pub const SOLUTION_MISSING: &str = "calibration_solution_missing";
    /// solution.json 读不出来 / 不是合法 JSON / 不是对象。
    pub const SOLUTION_UNREADABLE: &str = "calibration_solution_unreadable";
    /// solution.json 的 schema 不是 khaen-calibration-solution/v1。
    pub const SOLUTION_SCHEMA: &str = "calibration_solution_schema";
    /// channels 缺失/不是数组/条目不是对象。
    pub const SOLUTION_CHANNELS: &str = "calibration_solution_channels";
    /// dac 缺失/不是非负整数/不可转 u16/重复。
    pub const SOLUTION_DAC: &str = "calibration_solution_dac";
    /// dac 落在运行期 lane 之外（拓扑对不上，挂上去就是把段挂错通道）。
    pub const SOLUTION_DAC_OUT_OF_RANGE: &str = "calibration_solution_dac_out_of_range";
    /// 通道缺 peq / peq.bands 不是数组。
    pub const SOLUTION_PEQ: &str = "calibration_solution_peq";
    /// band 的系数/参数非法（非有限、freq/q 非正、a0 未归一化）。
    pub const SOLUTION_BAND: &str = "calibration_solution_band";
    /// solution.json 没有声明 plan.sample_rate_hz（系数是按哪个采样率算的不可知）。
    pub const SOLUTION_SAMPLE_RATE: &str = "calibration_solution_sample_rate";
    /// 一条 band 都没有（没有任何东西可合并：报错，不写空产物）。
    pub const SOLUTION_EMPTY: &str = "calibration_solution_empty";
    /// 求解声明的采样率与运行期采样率不符。
    pub const SAMPLE_RATE_MISMATCH: &str = "calibration_sample_rate_mismatch";
    /// 产物指纹与当前 model 的候选指纹都不符（配置变了 / 产物是别的机器上的）。
    pub const FINGERPRINT_MISMATCH: &str = "calibration_fingerprint_mismatch";
    /// 产物引用的 DAC 序号超出当前 lane 数。
    pub const DAC_OUT_OF_RANGE: &str = "calibration_dac_out_of_range";
    /// 产物通过解析但编译判据判定"不会合并"（防御性；正常不可达）。
    pub const NOT_MERGEABLE: &str = "calibration_artifact_not_mergeable";
    /// 预检说会合并、apply 回执说没合并（毫秒级并发窗口）：如实报冲突，不假装成功。
    pub const MERGE_MISMATCH: &str = "calibration_merge_mismatch";
    /// 产物本身不可用（解析/校验失败）。
    pub const INVALID_ARTIFACT: &str = "invalid_calibration";
    /// 请求体形状不对（既不是产物也不是 {"job":...}）。
    pub const BAD_REQUEST: &str = "bad_request";
    /// 这个 job 不是求解 job（没有 solution.json 可读）。
    pub const JOB_NOT_SOLVE: &str = "calibration_job_not_solve";
    /// T403b：`attach_fir_lanes_to_artifact` 的 FIR 输入非法（lane 越界/重复、taps/D/phase 超限、非有限系数）。
    pub const INVALID_FIR_LANES: &str = "invalid_fir_lanes";
}

// ---------------------------------------------------------------------------
// 转换错误（fail-closed：稳定码 + 明确文案）
// ---------------------------------------------------------------------------

/// 求解结果 -> 产物的转换失败。
///
/// 每一种失败都有**稳定码**（见 [code]）与点名具体字段/数值的文案；调用方把它翻成 HTTP 错误，
/// 绝不返回半成品产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversionError {
    kind: &'static str,
    message: String,
}

impl ConversionError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// 稳定码（REST error.code）。
    pub fn kind(&self) -> &'static str {
        self.kind
    }

    /// 人读说明。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// HTTP 状态：工程状态不一致 409；求解结果内容不合法 422。
    pub fn status(&self) -> StatusCode {
        match self.kind {
            code::SOLUTION_MISSING | code::SAMPLE_RATE_MISMATCH => StatusCode::CONFLICT,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        }
    }

    /// 翻成 REST 错误体（details.kind 保留稳定码，details.message 保留原文）。
    pub fn into_api_error(self) -> ApiError {
        ApiError::new(self.status(), self.kind, self.message.clone())
            .with_details(json!({ "kind": self.kind, "message": self.message }))
    }
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.kind, self.message)
    }
}

// ---------------------------------------------------------------------------
// 转换上下文与结果
// ---------------------------------------------------------------------------

/// 转换需要的**daemon 侧事实**：全部由当前 model + 运行期格式推出，绝不从 solution.json 借。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactContext {
    /// 当前 model 的配置指纹（fnv1a64:...，见 live_config_fingerprint）。
    pub config_fingerprint: String,
    /// 运行期采样率（Hz）：系数必须按它算出来。
    pub sample_rate: u32,
    /// 运行期 lane 数（= DAC 数）：dac 必须落在 0..lanes。
    pub lanes: u16,
    /// 这一次校准的会话 id（项目名 + 时间戳；写进产物与 apply 回执，可追溯）。
    pub session_id: String,
}

/// 有解的通道（DAC + designer 名 + 产物里的 band 数组）。
#[derive(Debug, Clone, PartialEq)]
struct SolvedChannel {
    dac: u16,
    name: String,
    bands: Vec<Value>,
}

/// 一次转换的结果：产物字节 + 追溯摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct SolutionArtifact {
    /// 可直接交给 [crate::model::apply_calibration_artifact] 的产物 JSON 字节。
    pub bytes: Vec<u8>,
    /// 工程 id（{"job":...} 入口有；直接送产物的入口为 None）。
    pub project: Option<String>,
    /// solution.json 磁盘字节的 sha256（追溯）。
    pub solution_sha256: String,
    /// 会话 id（写进产物）。
    pub session_id: String,
    /// 采样率（写进产物；= 运行期采样率）。
    pub sample_rate: u32,
    /// 配置指纹（写进产物；= 当前 model 的主口径指纹）。
    pub config_fingerprint: String,
    /// 会被合并的 lane（按 DAC 升序；只含有解的通道）。
    pub lanes: Vec<u16>,
    /// 段总数。
    pub bands: usize,
    /// 有通道但一条 band 都没有的 lane（按 DAC 升序；它们**不**出现在产物里）。
    pub channels_without_bands: Vec<u16>,
}

impl SolutionArtifact {
    /// 产物字节的 sha256（与 apply 回执里的 artifact_install.sha256 同源）。
    pub fn artifact_sha256(&self) -> String {
        khaen_host::sha256_hex(&self.bytes)
    }

    /// 回执里的追溯块（逐字字段：session_id / sample_rate / config_fingerprint / 段与 lane）。
    pub fn summary_json(&self) -> Value {
        json!({
            "source": "solve result: projects/<project>/solution/solution.json",
            "project": self.project,
            "solution_sha256": self.solution_sha256,
            "schema": SCHEMA,
            "session_id": self.session_id,
            "sample_rate": self.sample_rate,
            "config_fingerprint": self.config_fingerprint,
            "channels": self.lanes.len(),
            "bands": self.bands,
            "lanes": self.lanes,
            "channels_without_bands": self.channels_without_bands,
            "artifact_sha256": self.artifact_sha256(),
        })
    }
}

/// 预检结论：这份产物在**当前**编译判据下会不会被真的合并。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergePreview {
    /// 模态 EQ 会被合并（指纹/采样率/lane 全部对上）。
    Applied {
        /// 会被合并的段总数。
        bands: usize,
        /// 会被挂上段的 lane（按 DAC 升序）。
        lanes: Vec<u16>,
    },
    /// 产物明确只带延迟（modal_eq.include = false）：合法，只是没有模态 EQ 可合并。
    DelayOnly,
}

impl MergePreview {
    /// 是否真的会合并模态 EQ。
    pub fn used(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    /// 回执 JSON。
    pub fn to_json(&self) -> Value {
        match self {
            Self::Applied { bands, lanes } => json!({
                "used": true,
                "bands": bands,
                "lanes": lanes,
            }),
            Self::DelayOnly => json!({
                "used": false,
                "reason": "the artifact declares modal_eq.include = false (a delay-only calibration): nothing is merged into the per-lane PEQ",
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// 纯转换：solution.json -> 产物 JSON
// ---------------------------------------------------------------------------

/// 工程目录里的求解结果路径（<project_dir>/solution/solution.json）。
pub fn solution_path(project_dir: &Path) -> PathBuf {
    project_dir.join(SOLUTION_DIR).join(SOLUTION_FILE)
}

/// daemon 状态目录下的工程目录（<state_dir>/projects/<project>）。
pub fn project_dir(state: &DaemonState, project: &str) -> PathBuf {
    state.state_dir().join(PROJECTS_DIR).join(project)
}

/// 会话 id：项目名 + unix 毫秒时间戳（稳定、可追溯；不超过 128 字符）。
///
/// 为什么带项目名：一个 daemon 上有多个工程时，回执里只看到一串时间戳无法回答"哪次校准"。
/// 为什么用时间戳而不是漂亮的日期：solution.json 本身没有墙钟时间（幂等），而 apply 的回执
/// 需要区分"同一份求解结果被应用过几次"——时间戳是唯一不需要额外状态就能给出的信息。
pub fn session_id_for(project: &str) -> String {
    let project_tag: String = project
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .take(SESSION_PROJECT_CHARS)
        .collect();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let project_tag = if project_tag.is_empty() {
        "project".to_string()
    } else {
        project_tag
    };
    let session = format!("cal-{project_tag}-{stamp}");
    session.chars().take(MAX_SESSION_ID_CHARS).collect()
}

/// 把求解结果（solution.json 字节）转成校准产物（khaen-delay-proposal/v1）字节。
///
/// fail-closed：schema / 采样率 / channels[].dac / peq.bands / 系数 / 段数任何一项不对
/// 都返回稳定码，**不生成半成品产物**。
pub fn artifact_from_solution(
    solution_bytes: &[u8],
    context: &ArtifactContext,
    project: Option<&str>,
) -> Result<SolutionArtifact, ConversionError> {
    if solution_bytes.len() as u64 > MAX_SOLUTION_BYTES {
        return Err(ConversionError::new(
            code::SOLUTION_UNREADABLE,
            format!(
                "the solve result is {} bytes, above the {MAX_SOLUTION_BYTES}-byte limit",
                solution_bytes.len()
            ),
        ));
    }
    let root: Value = serde_json::from_slice(solution_bytes).map_err(|error| {
        ConversionError::new(
            code::SOLUTION_UNREADABLE,
            format!("solution.json is not valid JSON: {error}"),
        )
    })?;
    let object = root.as_object().ok_or_else(|| {
        ConversionError::new(
            code::SOLUTION_UNREADABLE,
            "solution.json is not a JSON object",
        )
    })?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != SOLUTION_SCHEMA {
        return Err(ConversionError::new(
            code::SOLUTION_SCHEMA,
            format!(
                "solution.json declares schema {schema:?}, expected {SOLUTION_SCHEMA:?}: this daemon does not know how to read that solve result"
            ),
        ));
    }
    let declared_sample_rate = object
        .get("plan")
        .and_then(|plan| plan.get("sample_rate_hz"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_SAMPLE_RATE,
                "solution.json does not record a plan.sample_rate_hz: the coefficients are only valid at the rate they were computed for, so no artifact is produced",
            )
        })?;
    if declared_sample_rate != context.sample_rate {
        return Err(ConversionError::new(
            code::SAMPLE_RATE_MISMATCH,
            format!(
                "the solve result was computed at {declared_sample_rate} Hz but the runtime runs at {} Hz: biquad coefficients are never applied at a rate they were not computed for",
                context.sample_rate
            ),
        ));
    }
    let channels = object
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_CHANNELS,
                "solution.json has no channels array: there is nothing to merge",
            )
        })?;
    let mut seen_dac: BTreeSet<u16> = BTreeSet::new();
    let mut merged: Vec<SolvedChannel> = Vec::new();
    let mut channels_without_bands: Vec<u16> = Vec::new();
    for (position, entry) in channels.iter().enumerate() {
        let entry = entry.as_object().ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_CHANNELS,
                format!("solution.json channels[{position}] is not an object"),
            )
        })?;
        let dac = entry
            .get("dac")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .ok_or_else(|| {
                ConversionError::new(
                    code::SOLUTION_DAC,
                    format!(
                        "solution.json channels[{position}].dac is missing or is not a DAC index (0..={})",
                        u16::MAX
                    ),
                )
            })?;
        if dac >= context.lanes {
            return Err(ConversionError::new(
                code::SOLUTION_DAC_OUT_OF_RANGE,
                format!(
                    "solution.json channels[{position}] was solved for DAC {dac} but the runtime has {} lane(s): the bands would be attached to the wrong channel",
                    context.lanes
                ),
            ));
        }
        if !seen_dac.insert(dac) {
            return Err(ConversionError::new(
                code::SOLUTION_DAC,
                format!(
                    "solution.json has more than one entry for DAC {dac}: one lane cannot carry two solved PEQ chains"
                ),
            ));
        }
        let peq = entry.get("peq").and_then(Value::as_object).ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_PEQ,
                format!(
                    "solution.json channels[{position}] (DAC {dac}) has no peq object: the solve step did not record a filter design for it"
                ),
            )
        })?;
        let bands = peq.get("bands").and_then(Value::as_array).ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_PEQ,
                format!("solution.json channels[{position}] (DAC {dac}) has no peq.bands array"),
            )
        })?;
        if bands.is_empty() {
            // 有通道、无段：不编 band，也不放进产物；只记下来给回执/notes。
            channels_without_bands.push(dac);
            continue;
        }
        let mut out_bands: Vec<Value> = Vec::with_capacity(bands.len());
        for (band_position, band) in bands.iter().enumerate() {
            out_bands.push(band_json(dac, position, band_position, band)?);
        }
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        merged.push(SolvedChannel {
            dac,
            name,
            bands: out_bands,
        });
    }
    merged.sort_by_key(|channel| channel.dac);
    if merged.is_empty() {
        return Err(ConversionError::new(
            code::SOLUTION_EMPTY,
            format!(
                "no channel in solution.json carries a solved PEQ band ({} channel(s) were recorded, all empty): there is nothing to merge, so no artifact is produced",
                channels.len()
            ),
        ));
    }
    let bands: usize = merged.iter().map(|channel| channel.bands.len()).sum();
    let lanes: Vec<u16> = merged.iter().map(|channel| channel.dac).collect();
    let solution_sha256 = khaen_host::sha256_hex(solution_bytes);
    let source_line = match project {
        Some(project) => format!(
            "produced by this daemon from projects/{project}/solution/solution.json (sha256 {solution_sha256}); nothing was re-fitted, the bands are the solve step's own result"
        ),
        None => format!(
            "produced from a solve result (solution.json sha256 {solution_sha256}); nothing was re-fitted"
        ),
    };
    let mut notes: Vec<String> = vec![
        source_line,
        "the b/a coefficients are the designer's normalised RBJ biquads copied verbatim from solution.json; the daemon never recomputes coefficients (a second implementation would drift silently)".to_string(),
        "freq_hz / q / gain_db ride along for traceability only: the artifact parser and the plan compiler use b/a".to_string(),
        "the delay section is empty on purpose: this artifact merges modal EQ into the model and never rewrites model.hot.delay_ms".to_string(),
        format!(
            "config_fingerprint {} was computed by the daemon from the current model (channel names + crossover + polarity + connected routing cells, FNV-1a), so the modal EQ only compiles while the configuration it was solved for is still in place",
            context.config_fingerprint
        ),
        "applying this artifact merges the bands into the model's per-lane PEQ and compiles the model (POST /api/model/calibration): routing, crossover and bass management are preserved, unlike pushing the solve step's identity-routing plan.bin".to_string(),
    ];
    if !channels_without_bands.is_empty() {
        notes.push(format!(
            "channels with no solved PEQ band (left untouched, no bands invented): {}",
            channels_without_bands
                .iter()
                .map(|dac| format!("motu:{dac}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if object.contains_key("fir_lanes") {
        notes.push(
            "fir_lanes was carried over verbatim from solution.json (T403 post_fir payload; schema khaen-fir-lanes/v1); the daemon re-parses the assembled artifact with CalibrationArtifact::parse below and refuses to emit bytes its own parser rejects".to_string(),
        );
    }
    let mut artifact = json!({
        "schema": SCHEMA,
        "session_id": context.session_id,
        "sample_rate": context.sample_rate,
        "config_fingerprint": context.config_fingerprint,
        "delay": { "reference_channel": "", "channels": [] },
        "modal_eq": {
            "include": true,
            "channels": merged
                .iter()
                .map(|channel| {
                    json!({
                        "channel": if channel.name.is_empty() {
                            format!("motu:{}", channel.dac)
                        } else {
                            channel.name.clone()
                        },
                        "index": channel.dac,
                        "bands": channel.bands,
                    })
                })
                .collect::<Vec<_>>(),
        },
        "excluded": [],
        "notes": notes,
        "diagnostics": null,
    });
    let has_fir_lanes = match object.get("fir_lanes") {
        Some(fir_lanes) => {
            artifact
                .as_object_mut()
                .expect("artifact is built from a JSON object")
                .insert("fir_lanes".to_string(), fir_lanes.clone());
            true
        }
        None => false,
    };
    let bytes = serde_json::to_vec_pretty(&artifact).map_err(|error| {
        ConversionError::new(
            code::SOLUTION_UNREADABLE,
            format!("cannot serialize the produced calibration artifact: {error}"),
        )
    })?;
    if has_fir_lanes {
        // The solution is user-editable input: re-parse with the same parser the apply path uses
        // before returning any bytes (fail-closed on bad schema/lanes/coeffs/peak/sha).
        if let Err(problem) = crate::model::calibration::CalibrationArtifact::parse(&bytes) {
            return Err(ConversionError::new(
                code::INVALID_FIR_LANES,
                format!(
                    "the fir_lanes carried by solution.json is rejected by the daemon artifact parser ({}: {}); no artifact was produced",
                    problem.kind, problem.message
                ),
            ));
        }
    }
    Ok(SolutionArtifact {
        bytes,
        project: project.map(str::to_string),
        solution_sha256,
        session_id: context.session_id.clone(),
        sample_rate: context.sample_rate,
        config_fingerprint: context.config_fingerprint.clone(),
        lanes,
        bands,
        channels_without_bands,
    })
}

/// 一条 band：字段逐字校验 + 抄成产物里的形状。
fn band_json(
    dac: u16,
    channel_position: usize,
    band_position: usize,
    band: &Value,
) -> Result<Value, ConversionError> {
    let field = format!(
        "solution.json channels[{channel_position}] (DAC {dac}) peq.bands[{band_position}]"
    );
    let object = band.as_object().ok_or_else(|| {
        ConversionError::new(code::SOLUTION_BAND, format!("{field} is not an object"))
    })?;
    let freq_hz = object
        .get("freq_hz")
        .and_then(Value::as_f64)
        .ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_BAND,
                format!("{field}.freq_hz is missing or is not a number"),
            )
        })?;
    let q = object.get("q").and_then(Value::as_f64).ok_or_else(|| {
        ConversionError::new(
            code::SOLUTION_BAND,
            format!("{field}.q is missing or is not a number"),
        )
    })?;
    let gain_db = object
        .get("gain_db")
        .and_then(Value::as_f64)
        .ok_or_else(|| {
            ConversionError::new(
                code::SOLUTION_BAND,
                format!("{field}.gain_db is missing or is not a number"),
            )
        })?;
    let b = coefficient_triple(object, "b").ok_or_else(|| {
        ConversionError::new(
            code::SOLUTION_BAND,
            format!("{field}.b must be three finite numbers"),
        )
    })?;
    let a = coefficient_triple(object, "a").ok_or_else(|| {
        ConversionError::new(
            code::SOLUTION_BAND,
            format!("{field}.a must be three finite numbers"),
        )
    })?;
    if !freq_hz.is_finite() || freq_hz <= 0.0 {
        return Err(ConversionError::new(
            code::SOLUTION_BAND,
            format!("{field}.freq_hz {freq_hz} must be finite and > 0"),
        ));
    }
    if !q.is_finite() || q <= 0.0 {
        return Err(ConversionError::new(
            code::SOLUTION_BAND,
            format!("{field}.q {q} must be finite and > 0"),
        ));
    }
    if !gain_db.is_finite() {
        return Err(ConversionError::new(
            code::SOLUTION_BAND,
            format!("{field}.gain_db {gain_db} is not finite"),
        ));
    }
    if (a[0] - 1.0).abs() > A0_TOLERANCE {
        return Err(ConversionError::new(
            code::SOLUTION_BAND,
            format!(
                "{field}.a[0] is {} but the plan ABI v3 PEQ section assumes a normalised a0 = 1: the solve result must carry normalised biquads",
                a[0]
            ),
        ));
    }
    let band_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(json!({
        "type": band_type,
        "freq_hz": freq_hz,
        "q": q,
        "gain_db": gain_db,
        "b": b,
        "a": a,
    }))
}

/// 读一个 [f64; 3]（长度必须正好 3，元素必须是有限数字）。
fn coefficient_triple(object: &Map<String, Value>, field: &str) -> Option<[f64; 3]> {
    let array = object.get(field)?.as_array()?;
    if array.len() != 3 {
        return None;
    }
    let mut values = [0.0_f64; 3];
    for (index, slot) in values.iter_mut().enumerate() {
        let value = array.get(index)?.as_f64()?;
        if !value.is_finite() {
            return None;
        }
        *slot = value;
    }
    Some(values)
}

// ---------------------------------------------------------------------------
// 与当前 daemon 状态对齐：候选模型 / 预检 / 从工程生成产物
// ---------------------------------------------------------------------------

/// 复刻 [crate::model::apply_calibration_artifact] 构造候选模型的同一顺序，供指纹计算与预检用。
///
/// 顺序必须是 ensure_structure_with -> merge_content_from_runtime -> normalize：
/// 指纹取的是"编译这份方案时的那份 model"，两步之间任何一个顺序不同都会让预检与 apply
/// 算出不同指纹（预检会以指纹不符失败，方向安全，但功能不生效）。
pub fn candidate_for_state(state: &DaemonState) -> Result<(Model, Runtime), ApiError> {
    let (runtime, reasons) = model::probe_runtime(state);
    let Some(runtime) = runtime else {
        let detail = reasons
            .get("runtime")
            .cloned()
            .unwrap_or_else(|| "the runtime format is unknown".to_string());
        return Err(ApiError::device_offline(format!(
            "the runtime format (block_frames/sample_rate/channels) is unknown, so the model cannot be compiled: {detail}"
        )));
    };
    let snapshot = state.model().snapshot();
    let mut candidate = snapshot.model.clone();
    model::ensure_structure_with(&mut candidate, runtime.dac_channels);
    model::merge_content_from_runtime(&mut candidate, &runtime);
    candidate.normalize();
    Ok((candidate, runtime))
}

/// 写之前的预检：这份产物在**当前**编译判据下会不会被真的合并。
///
/// 判据与编译期**同一份**（[resolve_artifact]），只是把"会不会合并"提前到写之前：
/// 指纹/采样率/lane 对不上就返回 409，一个字节都不写（否则会静默把上一份好产物换成一份
/// 永远不会被使用的产物）。
pub fn preview_merge(
    bytes: &[u8],
    model: &Model,
    lanes: u16,
    sample_rate: Option<u32>,
) -> Result<MergePreview, ApiError> {
    let artifact = CalibrationArtifact::parse(bytes).map_err(|problem| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            code::INVALID_ARTIFACT,
            format!(
                "the calibration artifact is unusable ({}: {}); nothing was written",
                problem.kind, problem.message
            ),
        )
        .with_details(json!({ "kind": problem.kind, "message": problem.message }))
    })?;
    if !artifact.modal_eq.include {
        // 只带延迟的产物：合法（没有模态 EQ 可合并），交给 apply 的既有语义。
        return Ok(MergePreview::DelayOnly);
    }
    let candidates = live_config_fingerprints(model);
    if !candidates
        .iter()
        .any(|candidate| candidate.value == artifact.config_fingerprint)
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::FINGERPRINT_MISMATCH,
            format!(
                "the calibration artifact was computed for a different configuration: artifact fingerprint {} vs live fingerprints [{}]; nothing was written (a stale EQ is never merged silently)",
                artifact.config_fingerprint,
                candidates
                    .iter()
                    .map(|candidate| format!(
                        "{} ({}, {})",
                        candidate.value,
                        candidate.naming.as_str(),
                        candidate.polarity.as_str()
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
        .with_details(json!({
            "artifact_fingerprint": artifact.config_fingerprint,
            "live_fingerprints": candidates
                .iter()
                .map(|candidate| json!({
                    "value": candidate.value,
                    "naming": candidate.naming.as_str(),
                    "polarity": candidate.polarity.as_str(),
                }))
                .collect::<Vec<_>>(),
        })));
    }
    let Some(sample_rate) = sample_rate else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::SAMPLE_RATE_MISMATCH,
            format!(
                "the runtime sample rate is unknown, so the calibration artifact ({} Hz) cannot be checked for sample-rate compatibility; nothing was written",
                artifact.sample_rate
            ),
        ));
    };
    if artifact.sample_rate != sample_rate {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::SAMPLE_RATE_MISMATCH,
            format!(
                "the calibration bands were computed at {} Hz but the runtime runs at {sample_rate} Hz; different-rate biquad coefficients are never applied, so nothing was written",
                artifact.sample_rate
            ),
        ));
    }
    for channel in &artifact.modal_eq.channels {
        if channel.index >= lanes {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                code::DAC_OUT_OF_RANGE,
                format!(
                    "the calibration artifact references DAC index {} but the runtime has {lanes} lanes (session {}, channel {:?}); the bands would be attached to the wrong lane, so nothing was written",
                    channel.index, artifact.session_id, channel.channel
                ),
            ));
        }
    }
    match resolve_artifact(&artifact, None, None, model, lanes, Some(sample_rate)) {
        CalibrationEq::Applied(applied) => Ok(MergePreview::Applied {
            bands: applied.bands,
            lanes: applied.lanes.keys().copied().collect(),
        }),
        CalibrationEq::Off { reason, .. } => Err(ApiError::new(
            StatusCode::CONFLICT,
            code::NOT_MERGEABLE,
            format!(
                "the compile-time judge would not merge this artifact: {reason}; nothing was written"
            ),
        )),
        CalibrationEq::Invalid { reason, .. } => Err(ApiError::new(
            StatusCode::CONFLICT,
            code::NOT_MERGEABLE,
            format!(
                "the compile-time judge rejects this artifact as inconsistent: {reason}; nothing was written"
            ),
        )),
    }
}

/// 一次带追溯的"从工程生成产物"结果。
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedArtifact {
    /// 产物体（含字节与追溯摘要）。
    pub artifact: SolutionArtifact,
    /// 预检结论（写之前就知道会不会合并）。
    pub preview: MergePreview,
    /// 运行期 lane 数。
    pub lanes: u16,
    /// 运行期采样率。
    pub sample_rate: u32,
    /// 运行期格式来源（rt-host-channels-status / process-engine）。
    pub runtime_source: &'static str,
}

/// 用当前 daemon 状态（运行期格式 + model 指纹）把工程里的 solution.json 转成产物并预检。
pub fn prepare_from_solution(
    state: &DaemonState,
    solution_bytes: &[u8],
    project: Option<&str>,
    session_id: &str,
) -> Result<PreparedArtifact, ApiError> {
    let (candidate, runtime) = candidate_for_state(state)?;
    let context = ArtifactContext {
        config_fingerprint: live_config_fingerprint(&candidate),
        sample_rate: runtime.sample_rate,
        lanes: runtime.dac_channels,
        session_id: session_id.to_string(),
    };
    let artifact = artifact_from_solution(solution_bytes, &context, project)
        .map_err(ConversionError::into_api_error)?;
    let preview = preview_merge(
        &artifact.bytes,
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    )?;
    Ok(PreparedArtifact {
        artifact,
        preview,
        lanes: runtime.dac_channels,
        sample_rate: runtime.sample_rate,
        runtime_source: runtime.source,
    })
}

// ---------------------------------------------------------------------------
// M1-07：最终合并编译前的预算 / 模型设置 / 引擎硬上限复核
// ---------------------------------------------------------------------------

/// 最终合并图的编译预检结果：只编译与准入，不写盘、不调用引擎 prepare。
#[derive(Debug, Clone, PartialEq)]
pub struct FinalGraphCheck {
    /// 实际编译出的最终图身份（ABI graph_id，不是求解夹具 plan 的 graph_id）。
    pub graph_id: String,
    /// 最终编译 plan 字节的 sha256。
    pub plan_sha256: String,
    /// 最终图实际编码的采样率（必须等于运行期实际采样率）。
    pub sample_rate: u32,
    /// 本次最终编译实际生效的总延迟预算（samples）。
    pub budget_samples: u64,
    /// 最终图编译估算的准入延迟（samples）。
    pub latency_samples: u64,
    /// 最终图实际采用的总延迟预算（毫秒）。None 表示仅受引擎硬上限约束。
    pub budget_ms: Option<f64>,
    /// 预算来源：model / solve_request / solve_and_model / hard_limit。
    pub budget_source: &'static str,
}

impl FinalGraphCheck {
    /// 回执 JSON。
    pub fn to_json(&self) -> Value {
        json!({
            "graph_id": self.graph_id,
            "plan_sha256": self.plan_sha256,
            "sample_rate": self.sample_rate,
            "budget_samples": self.budget_samples,
            "latency_samples": self.latency_samples,
            "budget_ms": self.budget_ms,
            "budget_source": self.budget_source,
        })
    }
}

/// M1-07：在合并回执里同时记录求解原始 plan 身份与最终编译图身份，并把两者写进
/// `source` 追溯块。`graph_id` 的语义仍是实际提交的最终图，不被原始 plan 身份替换。
pub fn record_solve_plan_identity(
    response: &mut Value,
    raw_plan_sha256: &str,
    solve_plan_graph_id: &str,
) {
    let final_graph_id = response.get("graph_id").cloned().unwrap_or(Value::Null);
    let Some(object) = response.as_object_mut() else {
        return;
    };
    object.insert("raw_plan_sha256".to_string(), json!(raw_plan_sha256));
    object.insert(
        "solve_plan_graph_id".to_string(),
        json!(solve_plan_graph_id),
    );
    if let Some(source) = object.get_mut("source").and_then(Value::as_object_mut) {
        source.insert("raw_plan_sha256".to_string(), json!(raw_plan_sha256));
        source.insert(
            "solve_plan_graph_id".to_string(),
            json!(solve_plan_graph_id),
        );
        source.insert("final_graph_id".to_string(), final_graph_id);
    }
}

/// 在真正写 model/产物、调用引擎 prepare 之前，把「当前已提交模型 + 校准产物」的最终图
/// 完整编译一遍并过引擎准入（admission）硬上限。
///
/// 求解阶段校验的是 solve job 自己生成的纯 PEQ 夹具 plan：它不包含当前模型的路由、分频、
/// 低音管理与用户总延迟预算，也没有每 lane protection biquad 的 admission 硬上限。
/// 因此最终合并必须按实际运行期采样率、当前模型设置和用户预算重新编译并 admit；
/// 任一不符都在写入 model/产物或调用 prepare 之前拒绝。
pub fn check_final_merge(
    model: &Model,
    runtime: &Runtime,
    artifact: &CalibrationArtifact,
    artifact_path: Option<&Path>,
    artifact_sha256: Option<String>,
    solve_request_budget_ms: Option<f64>,
) -> Result<FinalGraphCheck, ApiError> {
    // 1) 实际运行期采样率：系数只在计算它的采样率下有效。延迟-only 产物同样不能跳过。
    if artifact.sample_rate != runtime.sample_rate {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::SAMPLE_RATE_MISMATCH,
            format!(
                "the calibration artifact was computed at {} Hz but the runtime runs at {} Hz; the final merged graph is rejected before anything is written or prepared",
                artifact.sample_rate, runtime.sample_rate
            ),
        )
        .with_details(json!({
            "artifact_sample_rate": artifact.sample_rate,
            "runtime_sample_rate": runtime.sample_rate,
            "written": false,
            "prepare_called": false,
        })));
    }

    // 2) 与 model::apply_calibration_artifact 相同顺序构造候选模型：保留当前模型的路由、
    // 分频、低音管理和用户设置，只叠加这份产物的延迟与校正。
    let mut candidate = model.clone();
    model::ensure_structure_with(&mut candidate, runtime.dac_channels);
    model::merge_content_from_runtime(&mut candidate, runtime);
    let delay_plan = calibration::plan_delay_writes(&candidate, artifact).map_err(|problem| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            code::INVALID_ARTIFACT,
            format!(
                "the calibration artifact cannot be merged into the final graph ({}: {}); nothing was written",
                problem.kind, problem.message
            ),
        )
    })?;
    calibration::apply_delay_plan(&mut candidate, &delay_plan);
    candidate.normalize();
    let calibration_eq = resolve_artifact(
        artifact,
        artifact_path,
        artifact_sha256,
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    );
    if let CalibrationEq::Invalid { reason, .. } = &calibration_eq {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            code::INVALID_ARTIFACT,
            format!("the final merged graph would contain an inconsistent calibration: {reason}; nothing was written"),
        ));
    }
    if artifact.modal_eq.include && !calibration_eq.used() {
        let reason = match &calibration_eq {
            CalibrationEq::Off { reason, .. } => reason.clone(),
            _ => "the calibration was not applied".to_string(),
        };
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::NOT_MERGEABLE,
            format!("the final merged graph would not contain this calibration: {reason}; nothing was written"),
        ));
    }

    // 3) 编译配置取实际运行期格式与当前模型设置；总延迟预算同时服从当前模型设置与
    // 绑定求解请求的显式预算：两者都有时取更紧的一个，不允许求解预算被最终图悄悄放宽。
    let model_budget_ms = candidate.total_latency_budget_ms;
    let (effective_budget_ms, budget_source) = match (model_budget_ms, solve_request_budget_ms) {
        (None, None) => (None, "hard_limit"),
        (Some(model_budget), None) => (Some(model_budget), "model"),
        (None, Some(solve_budget)) => (Some(solve_budget), "solve_request"),
        (Some(model_budget), Some(solve_budget)) => {
            let tighter = if model_budget <= solve_budget {
                model_budget
            } else {
                solve_budget
            };
            (Some(tighter), "solve_and_model")
        }
    };
    let mut config = runtime.compile_config();
    config.calibration = Some(calibration_eq);
    config.post_fir = calibration::resolve_post_fir_artifact(
        artifact,
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    );
    config.total_latency_budget_ms = effective_budget_ms;
    let budget_samples = config.effective_latency_budget_samples().map_err(|error| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "final_graph_budget_rejected",
            format!(
                "the user latency budget cannot be applied to the final merged graph ({}): {}; nothing was written",
                error.code, error.message
            ),
        )
        .with_details(json!({
            "field": error.field,
            "written": false,
            "prepare_called": false,
        }))
    })?;

    // 4) 真实编译最终图：模型设置（路由/分频/保护）、采样率、用户预算都在这里校验。
    let compiled = model::compile(&candidate, &config).map_err(|error| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "final_graph_compile_rejected",
            format!(
                "the final merged graph is rejected by the compiler ({}): {}; nothing was written",
                error.code, error.message
            ),
        )
        .with_details(json!({
            "field": error.field,
            "compile_code": error.code,
            "written": false,
            "prepare_called": false,
        }))
    })?;
    if compiled.plan.sample_rate != runtime.sample_rate {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::SAMPLE_RATE_MISMATCH,
            format!(
                "the final merged graph encodes {} Hz but the runtime runs at {} Hz; nothing was written or prepared",
                compiled.plan.sample_rate, runtime.sample_rate
            ),
        ));
    }

    // 5) 引擎准入硬上限：与 solve job 相同的 admit，但跑在包含当前模型设置的最终图上。
    //    默认硬上限 max_latency_samples 被用户预算收紧；其余上限不放宽。
    let limits = khaen_host::admission::AdmissionLimits {
        max_latency_samples: budget_samples,
        ..khaen_host::admission::AdmissionLimits::default()
    };
    let admission = khaen_host::admission::admit(&compiled.plan, &limits);
    if !admission.accepted {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "final_graph_over_hard_limit",
            format!(
                "the final merged graph exceeds the engine admission limits: {}; nothing was written or prepared",
                admission.summary()
            ),
        )
        .with_details(json!({
            "rejections": admission
                .rejections
                .iter()
                .map(|rejection| json!({ "code": rejection.code, "detail": rejection.detail }))
                .collect::<Vec<_>>(),
            "plan_bytes": admission.budget.plan_bytes,
            "coefficients": admission.budget.coefficients,
            "latency_samples": admission.budget.latency_samples,
            "budget_samples": budget_samples,
            "written": false,
            "prepare_called": false,
        })));
    }

    Ok(FinalGraphCheck {
        graph_id: compiled.graph_id,
        plan_sha256: compiled.sha256,
        sample_rate: compiled.plan.sample_rate,
        budget_samples,
        latency_samples: compiled.latency.admission_samples,
        budget_ms: effective_budget_ms,
        budget_source,
    })
}

// ---------------------------------------------------------------------------
// T403b：给既有产物附加 fir_lanes（求解侧 FIR 设计 → daemon apply 的桥）
// ---------------------------------------------------------------------------

/// 一条已设计的每 lane FIR（T403 设计核的输出，f32 量化后的系数）。
///
/// 没出现在 `designs` 里的 lane 由 [`attach_fir_lanes_to_artifact`] 写成纯延迟 δ@D
/// （`taps = D+1, coeff[D] = 1.0`）；哪些 lane 通过质量门由产出方决定，本层不重跑门。
#[derive(Debug, Clone, PartialEq)]
pub struct FirLaneDesign {
    /// 矩阵输出 lane 下标（0..lanes）。
    pub lane: u16,
    /// 相位族（0=zero/linear、1=budget/mixed、2=minimum、3=other）。
    pub phase_family: u8,
    /// 该 lane 的 FIR 系数（f32；长度 1..=4096）。
    pub coeffs: Vec<f32>,
}

/// 给一份已有的 `khaen-delay-proposal/v1` 产物附加 `fir_lanes` 段（T403b）。
///
/// 这是 **FIR 产出方（求解/离线设计）与 daemon 消费侧之间的唯一拼装点**：
/// - 产物其余字段（`modal_eq`/`delay`/指纹/采样率/notes）原样保留，只加 `fir_lanes`；
/// - `lanes` 必须等于矩阵 lane 数（真实 T403 基线是 22，不是已校准通道数 7）；
/// - 给 `designs` 的 lane 用其 f32 系数与 `phase_family`；其余 lane 写纯延迟
///   δ@D（`taps = D+1, coeff[D] = 1.0`，`phase_family = 0`），保证覆盖每条 lane；
/// - 每 lane 都写 `coeff_sha256`（ABI 顺序 f32 little-endian 字节的 SHA-256）；
/// - 写完后**用 daemon 自己的解析器再读一遍**，任何 lane/taps/phase/峰早于 D/指纹形状
///   问题都在这里暴露（fail-closed），不会产出 daemon 读不懂的半成品；
/// - 已有 `fir_lanes` 的产物拒绝覆盖（避免静默换掉上一次设计的 FIR）。
///
/// 为什么需要它：`artifact_from_solution` 只把 PEQ 解转成产物（T403 之前）；T403 设计核
/// 产出的是 f32 系数，直接手写 JSON 很容易把 lane 数（7 vs 22）或 δ@D 形状写错。
pub fn attach_fir_lanes_to_artifact(
    artifact_bytes: &[u8],
    lanes: u16,
    latency_samples: u32,
    designs: &[FirLaneDesign],
) -> Result<Vec<u8>, ConversionError> {
    let fir_error = |message: String| ConversionError::new(code::INVALID_FIR_LANES, message);
    // 先确认底稿本身是 daemon 读得懂的产物（status/指纹/delay 形状合法）。
    CalibrationArtifact::parse(artifact_bytes).map_err(|problem| {
        ConversionError::new(
            code::INVALID_ARTIFACT,
            format!("cannot attach fir_lanes: the base artifact is not valid: {problem}"),
        )
    })?;
    if lanes == 0 {
        return Err(fir_error(
            "lanes must be >= 1: a post_fir section needs one entry per matrix lane".to_string(),
        ));
    }
    if latency_samples as usize >= MAX_POST_FIR_TAPS as usize {
        return Err(fir_error(format!(
            "latency_samples {latency_samples} is too large: delta@D needs D+1 <= {MAX_POST_FIR_TAPS} taps"
        )));
    }
    let mut selected: std::collections::BTreeMap<u16, &FirLaneDesign> =
        std::collections::BTreeMap::new();
    for design in designs {
        if design.lane >= lanes {
            return Err(fir_error(format!(
                "lane {} is outside the {lanes} lane(s) of this artifact",
                design.lane
            )));
        }
        if design.phase_family > 3 {
            return Err(fir_error(format!(
                "lane {} phase_family {} is not in 0..=3",
                design.lane, design.phase_family
            )));
        }
        if design.coeffs.is_empty() || design.coeffs.len() > MAX_POST_FIR_TAPS as usize {
            return Err(fir_error(format!(
                "lane {} has {} taps, allowed 1..={MAX_POST_FIR_TAPS}",
                design.lane,
                design.coeffs.len()
            )));
        }
        if let Some((tap, value)) = design
            .coeffs
            .iter()
            .enumerate()
            .find(|(_, value)| !value.is_finite())
        {
            return Err(fir_error(format!(
                "lane {} coeffs[{tap}] is not finite: {value}",
                design.lane
            )));
        }
        if selected.insert(design.lane, design).is_some() {
            return Err(fir_error(format!(
                "lane {} is listed more than once in the FIR designs",
                design.lane
            )));
        }
    }
    let mut object: Map<String, Value> = match serde_json::from_slice(artifact_bytes) {
        Ok(Value::Object(object)) => object,
        Ok(_) => {
            return Err(ConversionError::new(
                code::INVALID_ARTIFACT,
                "cannot attach fir_lanes: the base artifact is not a JSON object".to_string(),
            ))
        }
        Err(error) => {
            return Err(ConversionError::new(
                code::INVALID_ARTIFACT,
                format!("cannot attach fir_lanes: the base artifact is not valid JSON: {error}"),
            ))
        }
    };
    if object.contains_key("fir_lanes") {
        return Err(fir_error(
            "the base artifact already carries fir_lanes; refusing to overwrite a previous FIR design"
                .to_string(),
        ));
    }
    let mut entries: Vec<Value> = Vec::with_capacity(usize::from(lanes));
    let mut designed = 0usize;
    for lane in 0..lanes {
        let (phase_family, coeffs): (u8, Vec<f32>) = match selected.get(&lane) {
            Some(design) => {
                designed += 1;
                (design.phase_family, design.coeffs.clone())
            }
            None => {
                let mut delta = vec![0.0f32; latency_samples as usize + 1];
                delta[latency_samples as usize] = 1.0;
                (0, delta)
            }
        };
        entries.push(json!({
            "lane": lane,
            "phase_family": phase_family,
            "coeffs": coeffs,
            "coeff_sha256": crate::model::calibration::fir_coeffs_sha256(&coeffs),
        }));
    }
    object.insert(
        "fir_lanes".to_string(),
        json!({
            "schema": crate::model::calibration::FIR_LANES_SCHEMA,
            "latency_samples": latency_samples,
            "entries": entries,
        }),
    );
    let notes = object
        .entry("notes".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(notes) = notes.as_array_mut() {
        notes.push(Value::String(format!(
            "fir_lanes: attached by attach_fir_lanes_to_artifact (lanes={lanes}, latency_samples={latency_samples}, designed_fir_lanes={designed}, delta_lanes={}, phase_family default 0 for delta placeholders)",
            usize::from(lanes) - designed
        )));
    }
    let bytes = serde_json::to_vec(&Value::Object(object)).map_err(|error| {
        ConversionError::new(
            code::INVALID_FIR_LANES,
            format!("cannot encode the artifact with fir_lanes: {error}"),
        )
    })?;
    // 最后一道：用真正消费这份字节的解析器验一遍（不信任自己拼的 JSON）。
    let parsed = CalibrationArtifact::parse(&bytes).map_err(|problem| {
        fir_error(format!(
            "the assembled artifact is rejected by the daemon parser: {problem}"
        ))
    })?;
    let section = parsed.fir_lanes.as_ref().ok_or_else(|| {
        fir_error("the assembled artifact has no fir_lanes after serialization".to_string())
    })?;
    if section.lanes != lanes || section.latency_samples != latency_samples {
        return Err(fir_error(format!(
            "the assembled fir_lanes section declares lanes={} latency_samples={}, expected lanes={lanes} latency_samples={latency_samples}",
            section.lanes, section.latency_samples
        )));
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// HTTP：POST /api/model/calibration
// ---------------------------------------------------------------------------

/// POST /api/model/calibration：把一份校准产物**合并进 model** 并下发。
///
/// body 二选一：
/// - 一份 khaen-delay-proposal/v1 产物 JSON（算法侧 CalibrationApplyPlan 的产物，或本 daemon
///   上一次生成的那一份）；
/// - {"job":"job-00xx"}：由 daemon 自己从该求解 job 的工程目录生成产物
///   （推荐：指纹按当前 model 现算，不会因为配置改过而失效）。
///
/// 与 POST /api/calibration/jobs/{id}/apply（raw：把求解出来的 plan/plan.bin 原样推给引擎）
/// 的区别：raw 的 plan 是 identity 路由，会把设计路由/低音管理**覆盖**掉；本端点走
/// [crate::model::apply_calibration_artifact]，只把模态 EQ 合并进 model 的每 lane PEQ，
/// 路由/分频/低音管理原样保留。默认行为（raw 端点）不变。
pub(crate) async fn model_calibration(
    State(state): State<std::sync::Arc<DaemonState>>,
    body: Body,
) -> Response {
    let bytes = match axum::body::to_bytes(body, MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                code::INVALID_ARTIFACT,
                format!(
                    "the request body is larger than the {MAX_REQUEST_BYTES}-byte limit for a calibration artifact: {error}"
                ),
            )
            .into_response()
        }
    };
    // T470：与 apply/rollback 共用流程锁；合并 apply 的“读-改-写”必须串行。
    let _flow = super::merged_rollback::lock_flow().await;
    match tokio::task::spawn_blocking(move || merged_calibration_sync(&state, &bytes)).await {
        Ok(Ok(value)) => (StatusCode::OK, Json(value)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            ApiError::internal(format!("the merged calibration apply task failed: {error}"))
                .into_response()
        }
    }
}

/// handler 的同步主体（阻塞 IO/编译放 blocking 线程池；测试直接调它）。
pub fn merged_calibration_sync(
    state: &std::sync::Arc<DaemonState>,
    body: &[u8],
) -> Result<Value, ApiError> {
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            code::BAD_REQUEST,
            format!("request body is not valid JSON: {error}"),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            code::BAD_REQUEST,
            "request body must be a JSON object: either a khaen-delay-proposal/v1 calibration artifact or {\"job\": \"job-00xx\"}",
        )
    })?;
    match object.get("job") {
        Some(job) => {
            for key in object.keys() {
                if !matches!(key.as_str(), "job" | "intent_id" | "expected_model_version") {
                    return Err(ApiError::new(
                        StatusCode::BAD_REQUEST,
                        code::BAD_REQUEST,
                        format!(
                            "unknown field {key:?}: a job request accepts \"job\" plus optional \"intent_id\" and \"expected_model_version\" (send a calibration artifact as the body to apply one directly)"
                        ),
                    ));
                }
            }
            let job_id = job.as_str().ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    code::BAD_REQUEST,
                    "job must be a string (e.g. {\"job\": \"job-0001\"})",
                )
            })?;
            let intent_id = match object.get("intent_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(intent))
                    if !intent.is_empty()
                        && intent.len() <= 128
                        && intent.chars().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.')
                        }) =>
                {
                    Some(intent.clone())
                }
                Some(_) => {
                    return Err(ApiError::new(
                        StatusCode::BAD_REQUEST,
                        code::BAD_REQUEST,
                        "intent_id must be 1..=128 ASCII letters, digits, '-', '_', ':' or '.'",
                    ))
                }
            };
            let expected_model_version = match object.get("expected_model_version") {
                None | Some(Value::Null) => None,
                Some(Value::Number(number)) => match number.as_u64() {
                    Some(version) => Some(version),
                    None => {
                        return Err(ApiError::new(
                            StatusCode::BAD_REQUEST,
                            code::BAD_REQUEST,
                            "expected_model_version must be a non-negative integer",
                        ))
                    }
                },
                Some(_) => {
                    return Err(ApiError::new(
                        StatusCode::BAD_REQUEST,
                        code::BAD_REQUEST,
                        "expected_model_version must be a non-negative integer",
                    ))
                }
            };
            if intent_id.is_none() && expected_model_version.is_some() {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    code::BAD_REQUEST,
                    "expected_model_version requires intent_id so a retry can be reconciled to the same operation",
                ));
            }
            merged_from_job(state, job_id, intent_id.as_deref(), expected_model_version)
        }
        None => {
            if !object.contains_key("schema") {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    code::BAD_REQUEST,
                    format!(
                        "the body is neither a calibration artifact (it has no schema field; expected {SCHEMA:?}) nor a job request (it has no job field); nothing was written"
                    ),
                ));
            }
            // 逐字节原样交给 apply：产物字节就是回执里 artifact_install.sha256 的那一份。
            merged_apply(state, body, None, None)
        }
    }
}

/// {"job":...} 入口：job -> 工程 -> solution.json -> 产物 -> 合并。
pub(super) fn runtime_control_identity(
    state: &DaemonState,
) -> Option<(Option<String>, Option<u64>)> {
    match state.host_link().target() {
        crate::host_link::Target::Process => {
            // 仅 debug + 显式隔离验收开关：Process 目标在原进程引擎提交后要等下一个块边界才换图；
            // 无声卡节拍的测试栈需要由替身驱动一个零块，读回的才是实际运行图而不是待生效草稿。
            #[cfg(debug_assertions)]
            let status = {
                let mut control = state.control();
                if std::env::var_os("KHAEN_CALIBRATION_E2E_PUMP_GRAPH").is_some() {
                    let _ = control.run_one_block_for_isolated_calibration_test();
                }
                control.status_json()
            };
            #[cfg(not(debug_assertions))]
            let status = state.control().status_json();
            if !status.is_object() {
                return None;
            }
            Some((
                status
                    .get("graph_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                status.get("actual_version").and_then(Value::as_u64),
            ))
        }
        crate::host_link::Target::RtHost => match state.host_link().status_snapshot() {
            crate::host_link::LinkSnapshot::Socket { status, .. } => Some((
                status
                    .get("graph_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                status.get("actual_version").and_then(Value::as_u64),
            )),
            _ => None,
        },
    }
}

fn merged_from_job(
    state: &std::sync::Arc<DaemonState>,
    job_id: &str,
    intent_id: Option<&str>,
    expected_model_version: Option<u64>,
) -> Result<Value, ApiError> {
    let service = std::sync::Arc::clone(state.calibration().service());
    let record = service.job(job_id).map_err(calibration_to_api)?;
    if record.state != JobState::Succeeded {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            crate::calibration::service::code::JOB_NOT_SUCCEEDED,
            format!(
                "calibration job {job_id} is {}: only a succeeded solve job has a solution.json that could be merged",
                record.state.as_str()
            ),
        ));
    }
    if record.kind != JOB_KIND_CALIBRATION_SOLVE {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::JOB_NOT_SOLVE,
            format!(
                "calibration job {job_id} is a {:?} job, not {JOB_KIND_CALIBRATION_SOLVE:?}: only a solve job writes solution/solution.json, so there is nothing to merge (see POST /api/calibration/jobs/{{id}}/apply for plan-producing jobs)",
                record.kind
            ),
        ));
    }
    let summary = service.solve_summary(job_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            code::JOB_NOT_SOLVE,
            format!(
                "calibration job {job_id} has no solve summary in the daemon job index (recovered from a checkpoint or a corrupt index), so its project and solution.json cannot be located"
            ),
        )
    })?;
    let project = summary.project.clone();
    // 同 intent 的幂等重放必须先于任何 bundle 读取/产物编译：即使源文件后来变化或 J2 已写入，
    // 已成功的原回执仍原样返回，未决操作仍指向同一个 op，绝不再次提交。
    if let Some(intent) = intent_id {
        if let Some(operation) = super::operations::find_intent(state.state_dir(), &project, intent)
        {
            if operation.status == "succeeded" {
                if let Some(original) = operation.original_response {
                    return Ok(original);
                }
                return Err(ApiError::internal(format!(
                    "succeeded operation {} has no stored original response",
                    operation.operation_id
                )));
            }
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "operation_not_terminal",
                format!(
                    "operation {} for this intent is {}; inspect/reconcile it instead of applying again",
                    operation.operation_id, operation.status
                ),
            )
            .with_details(json!({
                "operation_id": operation.operation_id,
                "status": operation.status,
            })));
        }
    }
    // F4：按 job 登记的产物字节读取并再次核对 solution_sha256，绝不读工程当前可能已是 J2 的文件。
    let solution_bytes = service
        .read_artifact(job_id, SOLUTION_FILE)
        .map_err(calibration_to_api)?;
    let actual_sha = khaen_host::sha256_hex(&solution_bytes);
    if solution_bytes.len() as u64 > MAX_SOLUTION_BYTES
        || !actual_sha.eq_ignore_ascii_case(summary.solution_sha256.trim())
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::SOLUTION_UNREADABLE,
            format!(
                "solve job {job_id} solution artifact identity mismatch (summary sha256 {}, artifact sha256 {actual_sha}, {} bytes); nothing was written",
                summary.solution_sha256,
                solution_bytes.len()
            ),
        ));
    }
    let session_id = session_id_for(&project);
    let prepared = prepare_from_solution(state, &solution_bytes, Some(&project), &session_id)?;
    // M1-09：请求携带 intent_id 时，先持久化 prepared，再做任何生效写入；同 intent 返回同一操作。
    let mut tracked_operation: Option<super::operations::Operation> = None;
    if let Some(intent) = intent_id {
        let current_version = state.model().snapshot().version();
        match super::operations::begin(
            state.state_dir(),
            &project,
            "apply",
            job_id,
            intent,
            expected_model_version,
            current_version,
        ) {
            Ok(operation) if operation.status == "succeeded" => {
                if let Some(original) = operation.original_response.clone() {
                    return Ok(original);
                }
                return Err(ApiError::internal(format!(
                    "succeeded operation {} has no stored original response",
                    operation.operation_id
                )));
            }
            Ok(operation) if operation.status != "prepared" => {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "operation_not_terminal",
                    format!(
                        "operation {} for this intent is {}; inspect/reconcile it instead of applying again",
                        operation.operation_id, operation.status
                    ),
                )
                .with_details(json!({
                    "operation_id": operation.operation_id,
                    "status": operation.status,
                    "operation": operation,
                })));
            }
            Ok(operation) => tracked_operation = Some(operation),
            Err((status, error_code, message, details)) => {
                let mut error = ApiError::new(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    error_code,
                    message,
                );
                if let Some(details) = details {
                    error = error.with_details(details);
                }
                return Err(error);
            }
        }
    }
    // M1-07：求解请求显式预算从本 job 冻结快照读取；缺失/旧 job 为 None 时仍由模型预算与硬上限约束。
    let snapshot_path = state
        .state_dir()
        .join("projects")
        .join(&project)
        .join("solves")
        .join(job_id)
        .join("snapshot.json");
    let solve_request_budget_ms = std::fs::read(&snapshot_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|snapshot| {
            snapshot
                .pointer("/request/total_latency_budget_ms")
                .and_then(Value::as_f64)
        });
    // T461：在写 model/产物前保存合并前快照；legacy rollback 在 service.rollback 拒绝后用它恢复。
    let rollback_backup = match super::merged_rollback::prepare(state, job_id) {
        Ok(backup) => backup,
        Err(error) => {
            if let Some(operation) = tracked_operation.as_mut() {
                // prepare 失败发生在任何 model/产物写入/引擎 prepare 之前：模型版本未切换可证，
                // 操作必须终止为 failed 而不是永远停在 prepared 伪“进行中”。
                let _ = super::operations::transition(
                    state.state_dir(),
                    operation,
                    "failed",
                    Some(operation.base_model_version),
                    None,
                );
                super::operations::record_failure(
                    state.state_dir(),
                    operation,
                    error.code(),
                    error.message(),
                );
            }
            return Err(error);
        }
    };
    if let Some(operation) = tracked_operation.as_mut() {
        if let Err(error) =
            super::operations::transition(state.state_dir(), operation, "committing", None, None)
        {
            return Err(ApiError::internal(format!(
                "cannot persist committing operation before applying: {error}"
            )));
        }
    }
    let mut response = match merged_apply(
        state,
        &prepared.artifact.bytes,
        Some(&prepared),
        solve_request_budget_ms,
    ) {
        Ok(response) => {
            super::merged_rollback::after_apply(
                state,
                rollback_backup.as_ref(),
                response["applied"]["version"].as_u64(),
            );
            response
        }
        Err(error) => {
            super::merged_rollback::after_failed_apply(state, rollback_backup.as_ref());
            if let Some(operation) = tracked_operation.as_mut() {
                let current = state.model().snapshot().version();
                let status = if current == operation.base_model_version {
                    "failed"
                } else {
                    "needs_reconcile"
                };
                let _ = super::operations::transition(
                    state.state_dir(),
                    operation,
                    status,
                    Some(current),
                    None,
                );
                super::operations::record_failure(
                    state.state_dir(),
                    operation,
                    error.code(),
                    error.message(),
                );
            }
            return Err(error);
        }
    };
    if let Some(object) = response.as_object_mut() {
        if let Some(operation) = tracked_operation.as_ref() {
            object.insert("operation_id".to_string(), json!(operation.operation_id));
            object.insert("operation_status".to_string(), json!("applied_unverified"));
        }
        object.insert(
            "source".to_string(),
            json!({
                "kind": "solve_job",
                "job_id": job_id,
                "project": project,
                "solution_path": format!("projects/{project}/solves/{job_id}/{SOLUTION_DIR}/{SOLUTION_FILE}"),
                "solution_sha256": prepared.artifact.solution_sha256,
                "raw_plan_path": format!("projects/{project}/solves/{job_id}/plan/plan.bin"),
                "runtime_source": prepared.runtime_source,
                "runtime_sample_rate": prepared.sample_rate,
                "runtime_lanes": prepared.lanes,
            }),
        );
    }
    record_solve_plan_identity(&mut response, &summary.plan_sha256, &summary.plan_graph_id);
    if let Err(error) = super::operations::record(state.state_dir(), "apply", job_id, &response) {
        if let Some(operation) = tracked_operation.as_mut() {
            let _ = super::operations::transition(
                state.state_dir(),
                operation,
                "applied_unverified",
                response["applied"]["version"].as_u64(),
                response["graph_id"].as_str().map(str::to_string),
            );
            super::operations::record_failure(
                state.state_dir(),
                operation,
                "operation_log_write_failed",
                &error.to_string(),
            );
        }
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "operation_log_write_failed",
            format!("merged apply succeeded but its durable operation receipt could not be written: {error}"),
        ));
    }
    if let Some(operation) = tracked_operation.as_mut() {
        let expected_graph = response["graph_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let expected_version = response["applied"]["version"].as_u64().unwrap_or_default();
        // 控制面 actual_version 是方案生效计数（draft/commit 的 version），不是 model.config_version。
        // 两者不能直接比较；只接受本次 commit 回执给出的运行版本作为期望，缺失则无法确认。
        let expected_runtime_version = response["runtime_version"].as_u64();
        operation.runtime_version = expected_runtime_version;
        // 即使读回尚未确认，也要把已提交的原始回执连同 applied_unverified 一起落盘，供显式对账/
        // 丢响应重放还原，而不是让调用方猜测模型是否写成功。
        operation.original_response = Some(response.clone());
        if let Err(error) = super::operations::transition(
            state.state_dir(),
            operation,
            "applied_unverified",
            Some(expected_version),
            Some(expected_graph.clone()),
        ) {
            return Err(ApiError::internal(format!(
                "model was committed but applied_unverified state could not be persisted: {error}"
            )));
        }
        let readback = runtime_control_identity(state);
        let graph_ok = readback.as_ref().and_then(|(graph, _)| graph.as_deref())
            == Some(expected_graph.as_str());
        let version_ok = expected_runtime_version.is_some()
            && readback.as_ref().and_then(|(_, version)| *version) == expected_runtime_version;
        if !(graph_ok && version_ok) {
            let (actual_graph, actual_version) = readback.unwrap_or((None, None));
            let status = if actual_graph.is_some() || actual_version.is_some() {
                "failed_verify"
            } else {
                "needs_reconcile"
            };
            let _ = super::operations::transition(state.state_dir(), operation, status, None, None);
            let message = format!(
                "model version {expected_version} was committed but runtime readback does not confirm it: expected graph {expected_graph}, expected runtime version {:?}, actual graph {:?}, actual runtime version {:?}; operation {} is {status}",
                expected_runtime_version, actual_graph, actual_version, operation.operation_id
            );
            super::operations::record_failure(
                state.state_dir(),
                operation,
                "applied_unverified",
                &message,
            );
            return Err(
                ApiError::new(StatusCode::CONFLICT, "applied_unverified", message).with_details(
                    json!({
                        "operation_id": operation.operation_id,
                        "status": status,
                        "expected_graph_id": expected_graph,
                        "actual_graph_id": actual_graph,
                        "expected_version": expected_version,
                        "expected_runtime_version": expected_runtime_version,
                        "actual_version": actual_version,
                    }),
                ),
            );
        }
        if let Some(object) = response.as_object_mut() {
            object.insert("operation_status".to_string(), json!("succeeded"));
        }
        if let Err(error) =
            super::operations::record_success(state.state_dir(), operation, response.clone())
        {
            return Err(ApiError::internal(format!(
                "runtime confirmed the graph, but succeeded operation receipt could not be persisted: {error}"
            )));
        }
    }
    Ok(response)
}

/// 预检 -> [crate::model::apply_calibration_artifact] -> 回执。
fn merged_apply(
    state: &std::sync::Arc<DaemonState>,
    bytes: &[u8],
    prepared: Option<&PreparedArtifact>,
    solve_request_budget_ms: Option<f64>,
) -> Result<Value, ApiError> {
    let (candidate, runtime) = candidate_for_state(state)?;
    let preview = match prepared {
        Some(prepared) => prepared.preview.clone(),
        None => preview_merge(
            bytes,
            &candidate,
            runtime.dac_channels,
            Some(runtime.sample_rate),
        )?,
    };
    // M1-07：写盘 / 引擎 prepare 之前，按实际运行期采样率、用户总延迟预算、当前模型设置
    // 重新编译最终图并过 admission 硬上限。求解 job 校验的是它自己的纯 PEQ 夹具 plan，
    // 不能替最终合并图作保。
    let artifact = CalibrationArtifact::parse(bytes).map_err(|problem| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            code::INVALID_ARTIFACT,
            format!(
                "the calibration artifact is unusable ({}: {}); nothing was written",
                problem.kind, problem.message
            ),
        )
    })?;
    let store = calibration::CalibrationStore::new(state.state_dir());
    let final_graph = check_final_merge(
        &candidate,
        &runtime,
        &artifact,
        Some(store.path().as_path()),
        Some(khaen_host::sha256_hex(bytes)),
        solve_request_budget_ms,
    )?;
    let before = state.model().snapshot().model;
    let applied = model::apply_calibration_artifact(state, bytes)?;
    if applied.graph_id != final_graph.graph_id {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "final_graph_identity_mismatch",
            format!(
                "the apply committed graph {} but the validated final graph was {}: the committed graph is not the one that passed the final budget/admission check",
                applied.graph_id, final_graph.graph_id
            ),
        )
        .with_details(json!({
            "validated_final_graph": final_graph.to_json(),
            "committed_graph_id": applied.graph_id,
            "model_written": true,
        })));
    }
    // 权威判据是 apply 自己的回执（它用的候选模型可能比预检时新了几毫秒）。
    let used = applied
        .calibration
        .get("used")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if prepared.is_some() && preview.used() && !used {
        // 预检说会合并，apply 的回执说没合并：只可能是这中间有人改了 model。模型与图已经写下去了，
        // 所以如实报冲突（带完整回执），绝不假装成功、也不回滚到"半截"状态。
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            code::MERGE_MISMATCH,
            format!(
                "the calibration artifact was written and graph {} was committed, but the compile did not merge its modal EQ (the model changed between the fingerprint pre-check and the apply); model.json was written — re-apply to recompute the fingerprint against the current model",
                applied.graph_id
            ),
        )
        .with_details(json!({
            "model_written": true,
            "graph_id": applied.graph_id,
            "version": applied.model.version,
            "calibration": applied.calibration,
            "preview": preview.to_json(),
        })));
    }
    let connected_before = before.cells.iter().filter(|cell| cell.connected).count();
    let connected_after = applied
        .model
        .cells
        .iter()
        .filter(|cell| cell.connected)
        .count();
    let artifact_block = prepared.map(|prepared| {
        let mut summary = prepared.artifact.summary_json();
        if let Some(object) = summary.as_object_mut() {
            object.insert("preview".to_string(), preview.to_json());
        }
        summary
    });
    Ok(json!({
        "ok": true,
        "mode": "merged",
        "graph_id": applied.graph_id,
        "runtime_version": applied.runtime_version,
        "final_graph": final_graph.to_json(),
        "model_written": true,
        "applied": {
            "version": applied.model.version,
            "config_version": applied.model.version,
            "runtime_version": applied.runtime_version,
            "dac_channels": applied.model.dac_channels,
            "apply_at": applied.apply_at,
            "latency": applied.latency,
            "calibration": applied.calibration,
            "modal_eq": preview.to_json(),
            "artifact": artifact_block.unwrap_or(Value::Null),
        },
        "model_before": {
            "version": before.version,
            "cells": before.cells.len(),
            "connected_cells": connected_before,
        },
        "model_routing": {
            "cells": applied.model.cells.len(),
            "connected_cells": connected_after,
            "folds_expected": connected_after,
            "note": "the merged apply compiled the model with its own routing cells (one content fold per connected cell), so /api/status.readback.content.folds still lists the model's connections (src/dst/gain) instead of the identity folds a raw plan push would install; compare readback.protection.entries[].peq_bands with the model's own PEQ to see the merged bands",
        },
    }))
}

/// 校准服务的错误 -> REST 错误体（保留状态码/稳定码/details）。
fn calibration_to_api(error: CalibrationError) -> ApiError {
    let mut api = ApiError::new(error.status(), error.code(), error.message());
    if !error.details().is_empty() {
        api = api.with_details(Value::Object(error.details().clone()));
    }
    api
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use khaen_host::EngineConfig;
    use serde_json::{json, Value};

    use super::*;
    use crate::auth::AuthConfig;
    use crate::calibration::service::{
        AppliedVersion, ApplyPlan, ArtifactInfo, CalibrationService, CalibrationStatus, JobInputs,
        JobPage, JobQuery, JobRecord, NewJob, RollbackTarget, SolveJobSummary, UploadRef,
        JOB_KIND_CALIBRATION_SOLVE,
    };
    use crate::host_link::{HostLink, HostLinkConfig, Transport, TransportError, WireReply};
    use crate::model::calibration::{
        live_config_fingerprint, resolve_for_compile, CalibrationArtifact, CalibrationStore,
    };

    /// 测试用临时状态目录（Drop 时递归删除）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-t374-{}-{tag}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 假 rt-host：记录收到的契约 B 请求，按 op 答 channels_status / status / prepare / commit。
    ///
    /// 不碰 socket、不碰设备；prepare/commit 的回执与生产同形（engine_token / version / graph_id）。
    #[derive(Debug, Default)]
    struct FakeRtHost {
        calls: Mutex<Vec<Value>>,
        runtime_status: Mutex<Option<Value>>,
    }

    impl FakeRtHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                runtime_status: Mutex::new(Some(json!({
                    "ok": true,
                    "actual_version": 7,
                    "graph_id": "graph-around",
                }))),
            })
        }

        fn set_runtime(&self, graph_id: Option<&str>, version: Option<u64>) {
            *self.runtime_status.lock().expect("runtime status") = Some(json!({
                "ok": true,
                "actual_version": version,
                "graph_id": graph_id,
            }));
        }

        fn calls(&self) -> Vec<Value> {
            self.calls.lock().expect("calls").clone()
        }

        fn ops(&self) -> Vec<String> {
            self.calls()
                .iter()
                .filter_map(|call| call["op"].as_str().map(str::to_string))
                .collect()
        }
    }

    impl Transport for FakeRtHost {
        fn exchange(
            &self,
            request: &Value,
            _timeout: Duration,
        ) -> Result<WireReply, TransportError> {
            self.calls.lock().expect("calls").push(request.clone());
            match request["op"].as_str() {
                // 4 路内容声道 -> 8 路 DAC、48 kHz、128 帧（与夹具一致）。
                Some("channels_status") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "input_mode": "aes67",
                    "current": {
                        "content_channels": 4,
                        "channels": 8,
                        "sample_rate": 48_000,
                        "block_frames": 128,
                        "plan_rate": 48_000,
                        "aes67_channels": 4,
                    },
                    "format": { "sample_rate": 48_000, "block_frames": 128 },
                }))),
                Some("status") => match self.runtime_status.lock().expect("runtime status").clone()
                {
                    Some(status) => Ok(WireReply::Success(status)),
                    None => Ok(WireReply::Failure {
                        code: "device_offline".to_string(),
                        message: "status unavailable in fake".to_string(),
                        body: json!({ "ok": false, "error": "device_offline", "message": "status unavailable in fake" }),
                    }),
                },
                Some("prepare") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "engine_token": "tok-1",
                    "staged": true,
                }))),
                Some("commit") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "version": 8,
                    "graph_id": "graph-2",
                    "applied_block": 11,
                }))),
                other => Ok(WireReply::Failure {
                    code: "unsupported".to_string(),
                    message: format!("op {other:?} is not served by this test rt-host"),
                    body: json!({ "ok": false, "error": "unsupported" }),
                }),
            }
        }
    }

    /// 假校准服务：只实现本模块用到的两条路（job/solve_summary 与 apply/apply_committed）。
    struct FakeSolveService {
        record: JobRecord,
        summary: Option<SolveJobSummary>,
        apply_plan: Option<ApplyPlan>,
        committed: Mutex<Option<AppliedVersion>>,
        /// 登记给这个 fake job 的 solution.json 字节（供 read_artifact 按 job 身份读取）。
        solution: Mutex<Option<Vec<u8>>>,
    }

    impl FakeSolveService {
        /// 一个 succeeded 的求解 job（工程 = project）。
        fn solve(job_id: &str, project: &str) -> Arc<Self> {
            let mut record = queued_record(job_id);
            record.state = JobState::Succeeded;
            record.verdict = Some("PREDICTED_ONLY".to_string());
            Arc::new(Self {
                record,
                summary: Some(SolveJobSummary {
                    project: project.to_string(),
                    solution_sha256: "0".repeat(64),
                    plan_sha256: "1".repeat(64),
                    plan_graph_id: "graph-solved".to_string(),
                    manifest_sha256: "2".repeat(64),
                    channels: vec![0, 7],
                    admission_accepted: true,
                    verdict: "PREDICTED_ONLY".to_string(),
                    fit_warnings: 0,
                }),
                apply_plan: None,
                committed: Mutex::new(None),
                solution: Mutex::new(None),
            })
        }

        /// 登记这个 fake job 封存的 solution.json 字节；摘要随之由字节计算。
        fn register_solution(&self, bytes: Vec<u8>) {
            *self.solution.lock().expect("solution") = Some(bytes);
        }

        /// 一个可 apply 的 job（raw 回归测试用：apply 返回工程方案路径）。
        fn with_plan(job_id: &str, plan_path: PathBuf, plan_sha256: &str) -> Arc<Self> {
            let service = Self {
                record: queued_record(job_id),
                summary: None,
                apply_plan: Some(ApplyPlan {
                    job_id: job_id.to_string(),
                    plan_path,
                    plan_sha256: plan_sha256.to_string(),
                }),
                committed: Mutex::new(None),
                solution: Mutex::new(None),
            };
            Arc::new(service)
        }
    }

    fn queued_record(job_id: &str) -> JobRecord {
        let new_job = NewJob {
            kind: JOB_KIND_CALIBRATION_SOLVE.to_string(),
            inputs: JobInputs {
                plan_sha: "0".repeat(64),
                baseline_upload_id: "1".repeat(64),
                applied_upload_id: "2".repeat(64),
                centers_hz: vec![100.0],
                tolerance_db: 2.0,
                min_bands: 1,
            },
            baseline: UploadRef {
                upload_id: "1".repeat(64),
                sha256: "1".repeat(64),
                bytes: 1,
                path: PathBuf::from("baseline.wav"),
            },
            applied: UploadRef {
                upload_id: "2".repeat(64),
                sha256: "2".repeat(64),
                bytes: 2,
                path: PathBuf::from("applied.wav"),
            },
        };
        JobRecord::new_queued(job_id, &new_job, Some("2026-12-14T00:00:00Z".to_string()))
    }

    impl CalibrationService for FakeSolveService {
        fn status(&self) -> Result<CalibrationStatus, CalibrationError> {
            Ok(CalibrationStatus {
                wired: true,
                engine: Some("fake".to_string()),
                active_job: None,
                last_job_id: Some(self.record.job_id.clone()),
                last_verdict: self.record.verdict.clone(),
                reason: None,
            })
        }

        fn start_job(&self, _request: &NewJob) -> Result<JobRecord, CalibrationError> {
            Err(CalibrationError::internal(
                "the test service does not start jobs",
            ))
        }

        fn list_jobs(&self, _query: &JobQuery) -> Result<JobPage, CalibrationError> {
            Ok(JobPage {
                jobs: Vec::new(),
                total: 0,
            })
        }

        fn job(&self, job_id: &str) -> Result<JobRecord, CalibrationError> {
            if job_id == self.record.job_id {
                Ok(self.record.clone())
            } else {
                Err(CalibrationError::job_not_found(job_id))
            }
        }

        fn cancel(&self, _job_id: &str) -> Result<JobRecord, CalibrationError> {
            Err(CalibrationError::internal(
                "not supported by the test service",
            ))
        }

        fn artifacts(&self, _job_id: &str) -> Result<Vec<ArtifactInfo>, CalibrationError> {
            Ok(Vec::new())
        }

        fn read_artifact(&self, job_id: &str, name: &str) -> Result<Vec<u8>, CalibrationError> {
            if job_id == self.record.job_id && name == SOLUTION_FILE {
                return self
                    .solution
                    .lock()
                    .expect("solution")
                    .clone()
                    .ok_or_else(|| {
                        CalibrationError::internal(
                            "the test fake has no registered solution bytes for this job",
                        )
                    });
            }
            Err(CalibrationError::internal(
                "not supported by the test service",
            ))
        }

        fn apply(&self, job_id: &str) -> Result<ApplyPlan, CalibrationError> {
            match &self.apply_plan {
                Some(plan) if plan.job_id == job_id => Ok(plan.clone()),
                _ => Err(CalibrationError::plan_unavailable(
                    job_id,
                    "the test service has no plan for this job",
                )),
            }
        }

        fn apply_committed(
            &self,
            _job_id: &str,
            applied: &AppliedVersion,
        ) -> Result<JobRecord, CalibrationError> {
            *self.committed.lock().expect("committed") = Some(applied.clone());
            let mut record = self.record.clone();
            record.apply.state = crate::calibration::service::ApplyState::Applied;
            record.apply.applied_version = Some(applied.version);
            record.apply.plan_sha256 = self.apply_plan.as_ref().map(|p| p.plan_sha256.clone());
            Ok(record)
        }

        fn rollback(&self, _job_id: &str) -> Result<RollbackTarget, CalibrationError> {
            Err(CalibrationError::internal(
                "not supported by the test service",
            ))
        }

        fn rollback_committed(
            &self,
            _job_id: &str,
            _applied: &AppliedVersion,
        ) -> Result<JobRecord, CalibrationError> {
            Err(CalibrationError::internal(
                "not supported by the test service",
            ))
        }

        fn solve_summary(&self, job_id: &str) -> Option<SolveJobSummary> {
            if job_id == self.record.job_id {
                let mut summary = self.summary.clone()?;
                if let Some(bytes) = self.solution.lock().expect("solution").as_ref() {
                    summary.solution_sha256 = khaen_host::sha256_hex(bytes);
                }
                Some(summary)
            } else {
                None
            }
        }
    }

    /// 有真实路由/分频的 model.json：4 路内容声道 -> 8 路 DAC，前置低频折进炮（-6 dB）。
    fn model_json() -> Value {
        json!({
            "schema": "khaen-model/v1",
            "version": 3,
            "dac_channels": 8,
            "content_id_scheme": "stable-v2",
            "content_channels": [
                { "id": "s:bus/0", "label": "L", "stream_id": "bus", "channel_in_stream": 0 },
                { "id": "s:bus/1", "label": "R", "stream_id": "bus", "channel_in_stream": 1 },
                { "id": "s:bus/2", "label": "C", "stream_id": "bus", "channel_in_stream": 2 },
                { "id": "s:bus/3", "label": "LFE", "stream_id": "bus", "channel_in_stream": 3 }
            ],
            "channels": [
                {
                    "id": "motu:0", "sink_id": "motu", "index": 0, "role": "L", "name": "front-left",
                    "design": { "hpf_hz": 80.0, "hpf_type": "LR4", "lpf_hz": 0.0, "lpf_type": "LR4" }
                },
                {
                    "id": "motu:7", "sink_id": "motu", "index": 7, "role": "Sub", "name": "sub",
                    "design": { "hpf_hz": 0.0, "hpf_type": "LR4", "lpf_hz": 120.0, "lpf_type": "LR4" }
                }
            ],
            "cells": [
                { "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": 0.0, "connected": true },
                { "in_channel": "s:bus/0", "out_channel": "motu:7", "gain_db": -6.0, "connected": true },
                { "in_channel": "s:bus/3", "out_channel": "motu:0", "gain_db": 0.0, "connected": true },
                { "in_channel": "s:bus/3", "out_channel": "motu:7", "gain_db": 0.0, "connected": true }
            ]
        })
    }

    /// 写一份 model.json，返回字节（前后对比用）。
    fn seed_model(dir: &std::path::Path) -> Vec<u8> {
        let bytes = serde_json::to_vec_pretty(&model_json()).expect("encode model");
        std::fs::write(dir.join("model.json"), &bytes).expect("write model.json");
        bytes
    }

    /// 一条已知稳定的 RBJ 双二阶段（与 tests/model_calibration.rs 的夹具一致）。
    fn band() -> Value {
        json!({
            "type": "peaking",
            "freq_hz": 63.0,
            "q": 8.0,
            "gain_db": -4.5,
            "b": [0.5, -0.5, 0.25],
            "a": [1.0, -0.5, 0.25],
        })
    }

    fn solved_channel(dac: u16, name: &str, bands: Vec<Value>) -> Value {
        json!({
            "dac": dac,
            "name": name,
            "group": "subs",
            "curve": Value::Null,
            "peq": { "band_count": bands.len(), "bands": bands },
            "fit": Value::Null,
        })
    }

    /// solution.json 字节（schema 与求解 job 一致；plan.sample_rate_hz 可改）。
    fn solution_bytes(sample_rate: u32, channels: Vec<Value>) -> Vec<u8> {
        json!({
            "schema": SOLUTION_SCHEMA,
            "kind": JOB_KIND_CALIBRATION_SOLVE,
            "project": "default",
            "verdict": { "status": "PREDICTED_ONLY", "applied": false },
            "channels": channels,
            "plan": { "path": "plan/plan.bin", "sample_rate_hz": sample_rate, "block_size": 128, "channels": 8 },
            "notes": [],
        })
        .to_string()
        .into_bytes()
    }

    /// 一份"两个通道有解、一个通道没有解"的标准 solution。
    fn standard_solution() -> Vec<u8> {
        solution_bytes(
            48_000,
            vec![
                solved_channel(0, "FRONT-L", vec![band(), band()]),
                solved_channel(7, "SUB1", vec![band()]),
                solved_channel(3, "CENTER", Vec::new()),
            ],
        )
    }

    fn context(fingerprint: &str) -> ArtifactContext {
        ArtifactContext {
            config_fingerprint: fingerprint.to_string(),
            sample_rate: 48_000,
            lanes: 8,
            session_id: "cal-default-1".to_string(),
        }
    }

    /// 起一个带真 model.json + 假 rt-host（+ 可选假校准服务）的 daemon 状态。
    fn state_with(
        tag: &str,
        service: Option<Arc<FakeSolveService>>,
    ) -> (TempDir, Arc<DaemonState>, Arc<FakeRtHost>) {
        let dir = TempDir::new(tag);
        seed_model(dir.path());
        let fake = FakeRtHost::new();
        let transport: Arc<dyn Transport> = fake.clone();
        let link = HostLink::with_transport(
            HostLinkConfig::rt_host("/nonexistent/khaen-t374-test.sock"),
            transport,
        );
        let mut build = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 4,
                output_channels: 8,
            },
            AuthConfig::for_tests(dir.path()),
        )
        .expect("daemon state");
        if let Some(service) = service {
            build = build.with_calibration(service);
        }
        let state = Arc::new(build.with_host_link(link));
        (dir, state, fake)
    }

    /// 当前 model 生成一份模型指纹（与 daemon 预检/apply 同口径）。
    fn model_fingerprint(state: &DaemonState) -> String {
        let (candidate, _) = candidate_for_state(state).expect("candidate model");
        live_config_fingerprint(&candidate)
    }

    /// 用当前 model + 状态目录里的产物编译一次（folds / 每 lane 段数）。
    fn compile_state(state: &DaemonState) -> (Vec<(u16, u16, f32)>, Vec<usize>) {
        let (runtime, _) = model::probe_runtime(state);
        let runtime = runtime.expect("runtime format");
        let snapshot = state.model().snapshot();
        let store = CalibrationStore::new(state.state_dir());
        let mut config = runtime.compile_config();
        config.calibration = Some(resolve_for_compile(
            &store,
            &snapshot.model,
            runtime.dac_channels,
            Some(runtime.sample_rate),
        ));
        let compiled = model::compile(&snapshot.model, &config).expect("model compiles");
        let folds = compiled
            .plan
            .content
            .as_ref()
            .map(|content| {
                content
                    .folds
                    .iter()
                    .map(|fold| (fold.src, fold.dst, fold.gain))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let peq: Vec<usize> = compiled
            .plan
            .protection
            .as_ref()
            .map(|protection| {
                protection
                    .entries
                    .iter()
                    .map(|entry| entry.peq.len())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        (folds, peq)
    }

    /// 异步调 handler 并取 (状态码, JSON body)。
    async fn call(state: &Arc<DaemonState>, body: Vec<u8>) -> (u16, Value) {
        use axum::extract::State as AxumState;
        let response =
            super::model_calibration(AxumState(Arc::clone(state)), axum::body::Body::from(body))
                .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("response is JSON")
        };
        (status, value)
    }

    // ---- ① 转换：bands 与 dac 下标 ----------------------------------------

    #[test]
    fn solution_converts_into_an_artifact_with_the_solver_dac_indices() {
        let artifact = artifact_from_solution(
            &standard_solution(),
            &context("fnv1a64:abc"),
            Some("default"),
        )
        .expect("conversion succeeds");
        // 只含有解的通道，按 DAC 升序；没有解出 band 的通道不进产物。
        assert_eq!(artifact.lanes, vec![0, 7], "{}", artifact.lanes.len());
        assert_eq!(artifact.bands, 3);
        assert_eq!(artifact.channels_without_bands, vec![3]);
        assert_eq!(artifact.session_id, "cal-default-1");
        assert_eq!(artifact.sample_rate, 48_000);
        assert_eq!(artifact.config_fingerprint, "fnv1a64:abc");
        assert_eq!(artifact.project.as_deref(), Some("default"));
        assert_eq!(
            artifact.solution_sha256,
            khaen_host::sha256_hex(&standard_solution())
        );
        assert_eq!(
            artifact.artifact_sha256(),
            khaen_host::sha256_hex(&artifact.bytes)
        );
        // 产物必须是 daemon 自己的解析器能读的合法产物。
        let parsed = CalibrationArtifact::parse(&artifact.bytes).expect("artifact parses");
        assert_eq!(parsed.schema, SCHEMA);
        assert_eq!(parsed.session_id, "cal-default-1");
        assert_eq!(parsed.sample_rate, 48_000);
        assert_eq!(parsed.config_fingerprint, "fnv1a64:abc");
        assert!(parsed.modal_eq.include);
        assert!(parsed.delay.channels.is_empty(), "no delay is invented");
        assert_eq!(parsed.modal_eq.channels.len(), 2);
        assert_eq!(parsed.modal_eq.channels[0].index, 0);
        assert_eq!(parsed.modal_eq.channels[0].channel, "FRONT-L");
        assert_eq!(parsed.modal_eq.channels[0].bands.len(), 2);
        assert_eq!(parsed.modal_eq.channels[1].index, 7);
        assert_eq!(parsed.modal_eq.channels[1].channel, "SUB1");
        assert_eq!(parsed.modal_eq.channels[1].bands.len(), 1);
        // 系数逐字照抄（daemon 不重算）。
        let band = &parsed.modal_eq.channels[0].bands[0];
        assert_eq!(band.band_type, "peaking");
        assert_eq!(band.freq_hz, 63.0);
        assert_eq!(band.q, 8.0);
        assert_eq!(band.gain_db, -4.5);
        assert_eq!(band.b, [0.5, -0.5, 0.25]);
        assert_eq!(band.a, [1.0, -0.5, 0.25]);
        // 追溯：notes 里写明系数来源、延迟段为空、指纹口径。
        let notes = parsed.notes.join(" | ");
        assert!(notes.contains("copied verbatim"), "{notes}");
        assert!(notes.contains("delay section is empty"), "{notes}");
        assert!(notes.contains("fnv1a64:abc"), "{notes}");
        assert!(notes.contains("motu:3"), "{notes}");
    }

    #[test]
    fn session_ids_are_project_tagged_and_bounded() {
        let session = session_id_for("default");
        assert!(session.starts_with("cal-default-"), "{session}");
        assert!(session.len() <= MAX_SESSION_ID_CHARS, "{session}");
        let weird = session_id_for("my project / 2026-12-14");
        assert!(!weird.contains(' ') && !weird.contains('/'), "{weird}");
        let long = session_id_for(&"x".repeat(200));
        assert!(long.chars().count() <= MAX_SESSION_ID_CHARS, "{long}");
        assert!(
            long.chars().count() < 200,
            "the project tag is capped, not copied verbatim: {long}"
        );
        // 两个工程不会得到同一个前缀。
        assert_ne!(
            session_id_for("alpha").split('-').nth(1),
            session_id_for("beta").split('-').nth(1)
        );
    }

    // ---- ② 转换 fail-closed ------------------------------------------------

    #[test]
    fn conversion_is_fail_closed_and_names_every_broken_field() {
        let good = standard_solution();
        let mut cases: Vec<(&'static str, Vec<u8>, &'static str)> = Vec::new();

        // 缺 peq
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][0]
            .as_object_mut()
            .expect("object")
            .remove("peq");
        cases.push((
            "missing peq",
            value.to_string().into_bytes(),
            code::SOLUTION_PEQ,
        ));
        // 缺 peq.bands
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][0]["peq"]
            .as_object_mut()
            .expect("peq")
            .remove("bands");
        cases.push((
            "missing peq.bands",
            value.to_string().into_bytes(),
            code::SOLUTION_PEQ,
        ));
        // dac 越界（8 条 lane，dac = 8）
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][0]["dac"] = json!(8);
        cases.push((
            "dac out of range",
            value.to_string().into_bytes(),
            code::SOLUTION_DAC_OUT_OF_RANGE,
        ));
        // dac 不是索引
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][0]["dac"] = json!("zero");
        cases.push((
            "bad dac",
            value.to_string().into_bytes(),
            code::SOLUTION_DAC,
        ));
        // 重复 dac
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][1]["dac"] = json!(0);
        cases.push((
            "duplicate dac",
            value.to_string().into_bytes(),
            code::SOLUTION_DAC,
        ));
        // 采样率不符
        let mismatch = solution_bytes(44_100, vec![solved_channel(0, "FRONT-L", vec![band()])]);
        cases.push(("sample rate mismatch", mismatch, code::SAMPLE_RATE_MISMATCH));
        // 没有声明采样率
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["plan"]
            .as_object_mut()
            .expect("plan")
            .remove("sample_rate_hz");
        cases.push((
            "missing sample rate",
            value.to_string().into_bytes(),
            code::SOLUTION_SAMPLE_RATE,
        ));
        // schema 不符
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["schema"] = json!("khaen-calibration-solution/v2");
        cases.push((
            "wrong schema",
            value.to_string().into_bytes(),
            code::SOLUTION_SCHEMA,
        ));
        // 缺 channels
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value.as_object_mut().expect("object").remove("channels");
        cases.push((
            "missing channels",
            value.to_string().into_bytes(),
            code::SOLUTION_CHANNELS,
        ));
        // 未归一化的 a0
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][0]["peq"]["bands"][0]["a"][0] = json!(2.0);
        cases.push((
            "non-normalised a0",
            value.to_string().into_bytes(),
            code::SOLUTION_BAND,
        ));
        // freq_hz 非正
        let mut value: Value = serde_json::from_slice(&good).expect("solution json");
        value["channels"][0]["peq"]["bands"][0]["freq_hz"] = json!(0.0);
        cases.push((
            "zero frequency",
            value.to_string().into_bytes(),
            code::SOLUTION_BAND,
        ));
        // 一条 band 都没有
        cases.push((
            "no solved bands",
            solution_bytes(48_000, vec![solved_channel(0, "FRONT-L", Vec::new())]),
            code::SOLUTION_EMPTY,
        ));
        // 坏 JSON
        cases.push(("broken json", b"{".to_vec(), code::SOLUTION_UNREADABLE));

        for (label, bytes, expected) in cases {
            let error = artifact_from_solution(&bytes, &context("fnv1a64:abc"), None)
                .expect_err(&format!("{label} must fail"));
            assert_eq!(error.kind(), expected, "{label}: {error}");
            assert!(!error.message().is_empty(), "{label}: empty message");
            assert!(error.status().is_client_error(), "{label}: {error}");
        }
    }

    // ---- ③ 端点：merged apply 走通 -----------------------------------------

    #[tokio::test(flavor = "current_thread")]
    async fn merged_apply_from_a_solve_job_merges_the_modal_eq_and_returns_a_graph_id() {
        let service = FakeSolveService::solve("job-0007", "default");
        service.register_solution(standard_solution());
        let (dir, state, fake) = state_with("merged-ok", Some(Arc::clone(&service)));
        let solution_path = dir
            .path()
            .join("projects")
            .join("default")
            .join("solution")
            .join("solution.json");
        std::fs::create_dir_all(solution_path.parent().expect("dir")).expect("create solution dir");
        std::fs::write(&solution_path, standard_solution()).expect("write solution.json");
        let fingerprint = model_fingerprint(&state);

        let (status, body) = call(&state, br#"{"job":"job-0007"}"#.to_vec()).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["ok"], json!(true), "{body}");
        assert_eq!(body["mode"], json!("merged"), "{body}");
        assert_eq!(body["model_written"], json!(true), "{body}");
        // merged 路径的 graph_id 是**按 model 编译出来的那份方案**自己的 graph_id
        // （apply_candidate 记的是方案库里的 record.graph_id，不是 commit 回执里引擎自报的那个）：
        // 64 位十六进制、与身份无关地每份方案不同。
        let graph_id = body["graph_id"].as_str().expect("graph_id");
        assert_eq!(graph_id.len(), 64, "{body}");
        assert!(
            graph_id.chars().all(|c| c.is_ascii_hexdigit()),
            "{graph_id}"
        );
        // M1-07 双身份：原始求解 plan 摘要/图身份与最终编译图身份分别记录，互不冒充。
        assert_eq!(body["raw_plan_sha256"], json!("1".repeat(64)), "{body}");
        assert_eq!(body["solve_plan_graph_id"], json!("graph-solved"), "{body}");
        assert_eq!(
            body["source"]["raw_plan_sha256"],
            json!("1".repeat(64)),
            "{body}"
        );
        assert_eq!(
            body["source"]["solve_plan_graph_id"],
            json!("graph-solved"),
            "{body}"
        );
        assert_eq!(body["source"]["final_graph_id"], json!(graph_id), "{body}");
        assert_eq!(body["final_graph"]["graph_id"], json!(graph_id), "{body}");
        assert_eq!(body["final_graph"]["sample_rate"], json!(48_000), "{body}");
        assert_eq!(
            body["final_graph"]["plan_sha256"].as_str().map(str::len),
            Some(64),
            "{body}"
        );
        assert_ne!(body["raw_plan_sha256"], body["graph_id"], "{body}");
        // commit 回执的 applied_block 原样进回执（apply_at）。
        assert_eq!(body["applied"]["apply_at"], json!(11), "{body}");
        assert_eq!(body["applied"]["version"], json!(4), "{body}");
        assert_eq!(
            body["applied"]["calibration"]["used"],
            json!(true),
            "{body}"
        );
        assert_eq!(
            body["applied"]["calibration"]["session_id"],
            json!(body["applied"]["artifact"]["session_id"]
                .as_str()
                .expect("session")),
            "{body}"
        );
        assert!(body["applied"]["artifact"]["session_id"]
            .as_str()
            .expect("session")
            .starts_with("cal-default-"));
        assert_eq!(
            body["applied"]["artifact"]["sample_rate"],
            json!(48_000),
            "{body}"
        );
        assert_eq!(
            body["applied"]["artifact"]["config_fingerprint"],
            json!(fingerprint),
            "{body}"
        );
        assert_eq!(body["applied"]["artifact"]["bands"], json!(3), "{body}");
        assert_eq!(
            body["applied"]["artifact"]["lanes"],
            json!([0, 7]),
            "{body}"
        );
        assert_eq!(
            body["applied"]["artifact"]["channels_without_bands"],
            json!([3]),
            "{body}"
        );
        assert_eq!(body["source"]["kind"], json!("solve_job"), "{body}");
        assert_eq!(body["source"]["project"], json!("default"), "{body}");
        // 控制面确实走过 prepare + commit。
        let ops = fake.ops();
        assert!(ops.contains(&"prepare".to_string()), "{ops:?}");
        assert!(ops.contains(&"commit".to_string()), "{ops:?}");
        // model.json 落盘（版本 +1），产物也落盘（重启后 startup_apply 会再合并一次）。
        let stored: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("model.json")).expect("model"))
                .expect("model json");
        assert_eq!(stored["version"], json!(4), "{stored}");
        let artifact_path = CalibrationStore::new(dir.path()).path();
        let persisted = std::fs::read(&artifact_path).expect("artifact persisted");
        let persisted: Value = serde_json::from_slice(&persisted).expect("artifact json");
        assert_eq!(
            persisted["config_fingerprint"],
            json!(fingerprint),
            "{persisted}"
        );
        assert!(
            persisted["notes"].as_array().map(Vec::len).unwrap_or(0) >= 5,
            "the artifact carries its traceability notes: {persisted}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn intent_apply_without_runtime_readback_is_not_reported_success_and_never_applies_twice()
    {
        let service = FakeSolveService::solve("job-0007", "default");
        service.register_solution(standard_solution());
        let (dir, state, _fake) = state_with("merged-intent-readback", Some(Arc::clone(&service)));
        let base_version = state.model().snapshot().version();
        let body = format!(
            r#"{{"job":"job-0007","intent_id":"intent-readback-001","expected_model_version":{base_version}}}"#
        );
        let (status, first) = call(&state, body.clone().into_bytes()).await;
        assert_eq!(status, 409, "{first}");
        assert_eq!(
            first["error"]["code"],
            json!("applied_unverified"),
            "{first}"
        );
        assert_eq!(
            first["error"]["details"]["status"],
            json!("failed_verify"),
            "{first}"
        );
        let operation_id = first["error"]["details"]["operation_id"]
            .as_str()
            .expect("operation id")
            .to_string();
        let ops = super::super::operations::list_project(state.state_dir(), "default");
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert_eq!(ops[0].operation_id, operation_id);
        assert_eq!(ops[0].status, "failed_verify");
        assert_eq!(ops[0].base_model_version, base_version);
        assert_eq!(ops[0].new_model_version, Some(base_version + 1));
        assert_eq!(
            ops[0].graph_id.as_deref(),
            first["error"]["details"]["expected_graph_id"].as_str()
        );
        assert_eq!(
            state.model().snapshot().version(),
            base_version + 1,
            "model was committed once; readback did not confirm it"
        );
        let (second_status, second) = call(&state, body.into_bytes()).await;
        assert_eq!(second_status, 409, "{second}");
        assert_eq!(
            second["error"]["code"],
            json!("operation_not_terminal"),
            "{second}"
        );
        assert_eq!(
            second["error"]["details"]["operation_id"],
            json!(operation_id)
        );
        assert_eq!(state.model().snapshot().version(), base_version + 1);
        assert_eq!(
            super::super::operations::list_project(state.state_dir(), "default").len(),
            1
        );
        let op_file =
            super::super::operations::project_operations_dir(state.state_dir(), "default")
                .join(format!("{operation_id}.json"));
        let disk_before = std::fs::read(&op_file).expect("persisted operation");
        let view = super::super::api::calibration_operation_view(&state, "default", &ops[0]);
        assert_eq!(view["schema"], json!("khaen-calibration-operation-view/v1"));
        assert_eq!(view["operation"]["status"], json!("failed_verify"));
        assert_eq!(view["runtime"]["graph_id"], json!("graph-around"));
        assert_eq!(view["runtime"]["version"], json!(7));
        assert_eq!(view["runtime"]["model_version"], json!(base_version + 1));
        assert_eq!(view["reconcile"]["verified"], json!(false));
        assert_eq!(view["reconcile"]["observed_matches"], json!(false));
        assert_eq!(view["reconcile"]["graph_matches"], json!(false));
        assert_eq!(view["reconcile"]["version_matches"], json!(false));
        assert_eq!(view["can_rollback"], json!(false));
        assert_eq!(
            std::fs::read(&op_file).expect("operation still persisted"),
            disk_before
        );
        let _ = dir;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_reconcile_only_succeeds_after_matching_runtime_graph_and_version() {
        let service = FakeSolveService::solve("job-0007", "default");
        service.register_solution(standard_solution());
        let (dir, state, fake) = state_with("merged-reconcile-success", Some(Arc::clone(&service)));
        let base_version = state.model().snapshot().version();
        let body = format!(
            r#"{{"job":"job-0007","intent_id":"intent-reconcile-001","expected_model_version":{base_version}}}"#
        );
        let (status, first) = call(&state, body.into_bytes()).await;
        assert_eq!(status, 409, "{first}");
        assert_eq!(
            first["error"]["code"],
            json!("applied_unverified"),
            "{first}"
        );
        let details = &first["error"]["details"];
        let operation_id = details["operation_id"]
            .as_str()
            .expect("operation id")
            .to_string();
        let expected_graph = details["expected_graph_id"]
            .as_str()
            .expect("expected graph")
            .to_string();
        let expected_version = details["expected_version"]
            .as_u64()
            .expect("expected version");
        assert_eq!(expected_version, base_version + 1);
        let expected_runtime_version = details["expected_runtime_version"]
            .as_u64()
            .expect("expected runtime version");
        assert_eq!(
            expected_runtime_version, 8,
            "fake commit receipt reports control plan version 8, distinct from model version"
        );

        // 不一致时的显式对账必须拒绝，且不能改状态或再写模型。
        let mismatch = super::super::api::operation_reconcile(
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path(("default".to_string(), operation_id.clone())),
        )
        .await;
        assert_eq!(mismatch.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(mismatch.into_body(), 1 << 20)
            .await
            .expect("body");
        let mismatch_body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            mismatch_body["error"]["code"],
            json!("operation_still_unverified"),
            "{mismatch_body}"
        );
        let still = super::super::operations::load(state.state_dir(), "default", &operation_id)
            .expect("operation");
        assert_eq!(still.status, "failed_verify");
        assert_eq!(state.model().snapshot().version(), base_version + 1);

        // 运行图随后读回为提交目标：显式对账才把同一 op 推进 succeeded；不再 apply/递增版本。
        fake.set_runtime(Some(&expected_graph), Some(expected_runtime_version));
        let response = super::super::api::operation_reconcile(
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path(("default".to_string(), operation_id.clone())),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let view: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(view["operation"]["status"], json!("succeeded"), "{view}");
        assert_eq!(view["operation"]["error_code"], Value::Null);
        assert_eq!(
            view["operation"]["original_response"]["operation_status"],
            json!("succeeded")
        );
        assert_eq!(
            view["operation"]["original_response"]["reconciled_after_readback"],
            json!(true)
        );
        assert_eq!(view["reconcile"]["verified"], json!(true));
        assert_eq!(view["runtime"]["graph_id"], json!(expected_graph));
        assert_eq!(view["runtime"]["version"], json!(expected_runtime_version));
        assert_eq!(view["runtime"]["model_version"], json!(base_version + 1));
        assert_eq!(state.model().snapshot().version(), base_version + 1);
        let persisted = super::super::operations::load(state.state_dir(), "default", &operation_id)
            .expect("operation");
        assert_eq!(persisted.status, "succeeded");
        assert_eq!(persisted.error_code, None);
        assert_eq!(
            super::super::operations::list_project(state.state_dir(), "default").len(),
            1
        );
        let _ = dir;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unavailable_runtime_readback_is_needs_reconcile_and_only_later_matching_readback_recovers_it(
    ) {
        let service = FakeSolveService::solve("job-0007", "default");
        service.register_solution(standard_solution());
        let (dir, state, fake) = state_with("merged-needs-reconcile", Some(Arc::clone(&service)));
        fake.set_runtime(None, None);
        let base_version = state.model().snapshot().version();
        let body = format!(
            r#"{{"job":"job-0007","intent_id":"intent-needs-reconcile-001","expected_model_version":{base_version}}}"#
        );
        let (status, first) = call(&state, body.clone().into_bytes()).await;
        assert_eq!(status, 409, "{first}");
        assert_eq!(
            first["error"]["code"],
            json!("applied_unverified"),
            "{first}"
        );
        let details = &first["error"]["details"];
        assert_eq!(details["status"], json!("needs_reconcile"), "{first}");
        assert_eq!(details["actual_graph_id"], Value::Null);
        assert_eq!(details["actual_version"], Value::Null);
        let operation_id = details["operation_id"]
            .as_str()
            .expect("operation id")
            .to_string();
        let expected_graph = details["expected_graph_id"]
            .as_str()
            .expect("graph")
            .to_string();
        let expected_runtime_version = details["expected_runtime_version"]
            .as_u64()
            .expect("runtime version");
        let persisted = super::super::operations::load(state.state_dir(), "default", &operation_id)
            .expect("operation");
        assert_eq!(persisted.status, "needs_reconcile");
        assert_eq!(
            state.model().snapshot().version(),
            base_version + 1,
            "model committed exactly once"
        );
        assert_eq!(
            persisted
                .original_response
                .as_ref()
                .expect("original receipt")["ok"],
            json!(true)
        );

        // 同 intent 重试仍是同一 op，被阻止再次 apply；模型字节不能再次递增。
        let model_after_apply = std::fs::read(state.model().path()).expect("model bytes");
        let (retry_status, retry) = call(&state, body.into_bytes()).await;
        assert_eq!(retry_status, 409, "{retry}");
        assert_eq!(
            retry["error"]["code"],
            json!("operation_not_terminal"),
            "{retry}"
        );
        assert_eq!(
            retry["error"]["details"]["operation_id"],
            json!(operation_id)
        );
        assert_eq!(state.model().snapshot().version(), base_version + 1);
        assert_eq!(
            std::fs::read(state.model().path()).expect("model bytes"),
            model_after_apply
        );

        // 运行图还读不到：显式对账拒绝，保持 needs_reconcile（不把未知当成功）。
        let unavailable = super::super::api::operation_reconcile(
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path(("default".to_string(), operation_id.clone())),
        )
        .await;
        assert_eq!(unavailable.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(unavailable.into_body(), 1 << 20)
            .await
            .expect("body");
        let unavailable_body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            unavailable_body["error"]["code"],
            json!("operation_still_unverified"),
            "{unavailable_body}"
        );
        assert_eq!(
            unavailable_body["error"]["details"]["status"],
            json!("needs_reconcile")
        );
        assert_eq!(
            super::super::operations::load(state.state_dir(), "default", &operation_id)
                .unwrap()
                .status,
            "needs_reconcile"
        );

        // 新 intent 仍被未决操作阻止（带当前事实），不会绕过对账覆盖模型。
        let fresh_intent = format!(
            r#"{{"job":"job-0007","intent_id":"intent-needs-reconcile-second","expected_model_version":{}}}"#,
            base_version + 1
        );
        let (blocked_status, blocked) = call(&state, fresh_intent.into_bytes()).await;
        assert_eq!(blocked_status, 409, "{blocked}");
        assert_eq!(
            blocked["error"]["code"],
            json!("operation_in_progress"),
            "{blocked}"
        );
        assert_eq!(
            blocked["error"]["details"]["operation_id"],
            json!(operation_id)
        );
        assert_eq!(
            std::fs::read(state.model().path()).expect("model bytes"),
            model_after_apply
        );

        // 只有重新读到实际运行图与运行版本都匹配后才推进；不再次写模型。
        fake.set_runtime(Some(&expected_graph), Some(expected_runtime_version));
        let response = super::super::api::operation_reconcile(
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path(("default".to_string(), operation_id.clone())),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let view: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(view["operation"]["status"], json!("succeeded"), "{view}");
        assert_eq!(
            view["operation"]["original_response"]["operation_status"],
            json!("succeeded")
        );
        assert_eq!(view["reconcile"]["verified"], json!(true));
        assert_eq!(view["runtime"]["graph_id"], json!(expected_graph));
        assert_eq!(view["runtime"]["version"], json!(expected_runtime_version));
        assert_eq!(state.model().snapshot().version(), base_version + 1);
        assert_eq!(
            std::fs::read(state.model().path()).expect("model bytes"),
            model_after_apply
        );
        assert_eq!(
            super::super::operations::load(state.state_dir(), "default", &operation_id)
                .unwrap()
                .status,
            "succeeded"
        );
        let _ = dir;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_preparation_failure_before_commit_is_failed_not_success_or_stuck_prepared() {
        let service = FakeSolveService::solve("job-0007", "default");
        service.register_solution(standard_solution());
        let (dir, state, fake) =
            state_with("merged-prepare-write-fail", Some(Arc::clone(&service)));
        fake.set_runtime(Some("initial-graph"), Some(1));
        // 在回滚快照目录位置放普通文件：prepare 在落盘阶段失败，但此时尚未调用 merged_apply。
        let calibration_dir = dir.path().join("calibration");
        std::fs::create_dir_all(&calibration_dir).expect("calibration dir");
        std::fs::write(calibration_dir.join("merged-rollback"), b"not a directory")
            .expect("blocking file");
        let before_model = std::fs::read(state.model().path()).expect("model before");
        let before_artifact = CalibrationStore::new(dir.path()).path();
        assert!(!before_artifact.exists());
        let base_version = state.model().snapshot().version();
        let body = format!(
            r#"{{"job":"job-0007","intent_id":"intent-prepare-fail-001","expected_model_version":{base_version}}}"#
        );
        let (status, first) = call(&state, body.clone().into_bytes()).await;
        assert!(
            status >= 400,
            "prepare failure must be an error: {status} {first}"
        );
        let operations = super::super::operations::list_project(state.state_dir(), "default");
        assert_eq!(operations.len(), 1, "{operations:?}");
        let operation = &operations[0];
        assert_eq!(operation.status, "failed", "{operation:?}");
        assert_eq!(operation.base_model_version, base_version);
        assert_eq!(operation.new_model_version, Some(base_version));
        assert!(
            operation.error_code.is_some(),
            "failure code must be persisted"
        );
        assert!(
            operation.error_message.is_some(),
            "failure reason must be persisted"
        );
        assert_eq!(operation.graph_id, None);
        assert_eq!(operation.original_response, None);
        assert_eq!(
            std::fs::read(state.model().path()).expect("model after"),
            before_model
        );
        assert_eq!(state.model().snapshot().version(), base_version);
        assert!(
            !before_artifact.exists(),
            "no calibration artifact may be installed"
        );
        assert!(
            !fake
                .ops()
                .iter()
                .any(|op| op == "prepare" || op == "commit"),
            "no engine apply may be attempted after snapshot preparation failed: {:?}",
            fake.ops()
        );
        // 确定未切换的 failed 是终态：同 intent 重放返回同一 op（不重写），新 intent 可受理。
        let (retry_status, retry) = call(&state, body.into_bytes()).await;
        assert_eq!(retry_status, 409, "{retry}");
        assert_eq!(
            retry["error"]["details"]["operation_id"],
            json!(operation.operation_id)
        );
        assert_eq!(retry["error"]["details"]["status"], json!("failed"));
        assert_eq!(
            std::fs::read(state.model().path()).expect("model after retry"),
            before_model
        );
        let next = format!(
            r#"{{"job":"job-0007","intent_id":"intent-prepare-fail-second","expected_model_version":{base_version}}}"#
        );
        let (next_status, next_body) = call(&state, next.into_bytes()).await;
        assert_ne!(next_status, 409, "{next_body}");
        let after = super::super::operations::list_project(state.state_dir(), "default");
        assert_eq!(
            after.len(),
            2,
            "failed terminal operation releases a new intent"
        );
        let second = after
            .iter()
            .find(|op| op.intent_id == "intent-prepare-fail-second")
            .expect("second op");
        assert_ne!(second.operation_id, operation.operation_id);
        assert_eq!(
            std::fs::read(state.model().path()).expect("model unchanged"),
            before_model
        );
    }

    // ---- ④ 端点：坏产物 400 且不动 model.json ------------------------------

    #[tokio::test(flavor = "current_thread")]
    async fn merged_apply_rejects_an_unusable_artifact_without_writing_model_json() {
        let (dir, state, fake) = state_with("merged-bad", None);
        let before = std::fs::read(dir.path().join("model.json")).expect("model before");
        let fingerprint = model_fingerprint(&state);
        // 合法 JSON、合法指纹，但 a0 未归一化：解析侧必须拒。
        let mut artifact: Value = serde_json::from_slice(
            &artifact_from_solution(&standard_solution(), &context(&fingerprint), None)
                .expect("conversion")
                .bytes,
        )
        .expect("artifact json");
        artifact["modal_eq"]["channels"][0]["bands"][0]["a"][0] = json!(2.0);

        let (status, body) = call(&state, artifact.to_string().into_bytes()).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(
            body["error"]["code"],
            json!(code::INVALID_ARTIFACT),
            "{body}"
        );
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains("a0"), "{message}");
        // model.json 一个字节都没变；产物没落盘；控制面没被调用。
        let after = std::fs::read(dir.path().join("model.json")).expect("model after");
        assert_eq!(before, after, "model.json must be untouched");
        assert!(!CalibrationStore::new(dir.path()).path().exists());
        assert!(
            !fake.ops().contains(&"prepare".to_string()),
            "{:?}",
            fake.ops()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn merged_apply_refuses_an_artifact_from_another_configuration() {
        let (dir, state, _fake) = state_with("merged-stale", None);
        let before = std::fs::read(dir.path().join("model.json")).expect("model before");
        let stale = "fnv1a64:0000000000000000";
        let artifact = artifact_from_solution(&standard_solution(), &context(stale), None)
            .expect("conversion")
            .bytes;

        let (status, body) = call(&state, artifact).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body["error"]["code"],
            json!(code::FINGERPRINT_MISMATCH),
            "{body}"
        );
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains(stale), "{message}");
        assert!(message.contains("live fingerprints"), "{message}");
        assert_eq!(
            std::fs::read(dir.path().join("model.json")).expect("model after"),
            before,
            "model.json must be untouched"
        );
        assert!(!CalibrationStore::new(dir.path()).path().exists());
    }

    // ---- ⑤ 路由保持：folds 不是 identity ------------------------------------

    #[tokio::test(flavor = "current_thread")]
    async fn merged_apply_keeps_the_model_routing_folds_instead_of_identity() {
        let service = FakeSolveService::solve("job-0009", "default");
        service.register_solution(standard_solution());
        let (dir, state, _fake) = state_with("merged-routing", Some(Arc::clone(&service)));
        let solution_path = dir
            .path()
            .join("projects")
            .join("default")
            .join("solution")
            .join("solution.json");
        std::fs::create_dir_all(solution_path.parent().expect("dir")).expect("create dir");
        std::fs::write(&solution_path, standard_solution()).expect("write solution.json");

        let (folds_before, peq_before) = compile_state(&state);
        assert_eq!(folds_before.len(), 4, "{folds_before:?}");
        assert_eq!(
            peq_before[0], 2,
            "IIR LR4 HPF = two biquads: {peq_before:?}"
        );

        let (status, body) = call(&state, br#"{"job":"job-0009"}"#.to_vec()).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["model_routing"]["folds_expected"], json!(4), "{body}");

        let (folds_after, peq_after) = compile_state(&state);
        // 路由保持：folds 与 apply 之前逐条一致（src slot / dst DAC / 线性增益）。
        assert_eq!(
            folds_after, folds_before,
            "the merged apply must not rewire"
        );
        // 而且它不是 identity：前置低频确实折进了炮（-6 dB = 0.5012）。
        assert_eq!(folds_after[0], (0, 0, 1.0));
        assert_eq!(folds_after[1].0, 0);
        assert_eq!(folds_after[1].1, 7);
        assert!(
            (folds_after[1].2 - 0.501_187_3).abs() < 1e-5,
            "{folds_after:?}"
        );
        assert_eq!(folds_after[2], (3, 0, 1.0));
        assert_eq!(folds_after[3], (3, 7, 1.0));
        // PEQ 段数增加：lane 0 多 2 段、lane 7 多 1 段，其它 lane 不变。
        assert_eq!(
            peq_after[0],
            peq_before[0] + 2,
            "lane 0 keeps its crossover sections and gains the solved bands: {peq_before:?} -> {peq_after:?}"
        );
        assert_eq!(
            peq_after[7],
            peq_before[7] + 1,
            "lane 7 (sub) gains its solved band: {peq_before:?} -> {peq_after:?}"
        );
        assert_eq!(peq_after[3], peq_before[3], "lane 3 has no solved band");
    }

    // ---- ⑥ 默认 raw 路径行为不变（回归） -----------------------------------

    #[tokio::test(flavor = "current_thread")]
    async fn raw_job_apply_still_pushes_the_project_plan_and_leaves_the_model_alone() {
        use axum::extract::Path as AxumPath;
        use axum::extract::State as AxumState;

        let (dir, state, fake) = state_with("raw-apply", None);
        let before = std::fs::read(dir.path().join("model.json")).expect("model before");
        // 求解 job 推给引擎的是工程目录里的 plan.bin（identity 路由），不是 model 编译的结果。
        let plan_path = dir
            .path()
            .join("projects")
            .join("default")
            .join("plan")
            .join("plan.bin");
        std::fs::create_dir_all(plan_path.parent().expect("dir")).expect("create plan dir");
        std::fs::write(&plan_path, b"identity-plan-bytes").expect("write plan");
        let plan_sha = khaen_host::sha256_hex(b"identity-plan-bytes");
        let service = FakeSolveService::with_plan("job-0010", plan_path.clone(), &plan_sha);
        let mut state = state;
        // 服务必须在建 state 时注入：这里重建一个带服务的等价状态，但沿用同一份 model/产物目录。
        let _ = &mut state;
        let build = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 4,
                output_channels: 8,
            },
            AuthConfig::for_tests(dir.path()),
        )
        .expect("daemon state");
        let transport: Arc<dyn Transport> = fake.clone();
        let link = HostLink::with_transport(
            HostLinkConfig::rt_host("/nonexistent/khaen-t374-raw.sock"),
            transport,
        );
        let state = Arc::new(
            build
                .with_calibration(Arc::clone(&service) as Arc<dyn CalibrationService>)
                .with_host_link(link),
        );

        // 旧单发语义：body 为空 = prepare + commit 一次完成。
        let response = crate::calibration::api::apply_job(
            AxumState(Arc::clone(&state)),
            AxumPath("job-0010".to_string()),
            axum::body::Body::empty(),
        )
        .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["applied"], json!(true), "{body}");
        assert_eq!(body["graph_id"], json!("graph-2"), "{body}");
        assert_eq!(body["job_id"], json!("job-0010"), "{body}");
        // raw 路径把**工程方案**原样交给控制面（prepare 的 plan_path 是工程目录那一份）。
        let prepare = fake
            .calls()
            .into_iter()
            .find(|call| call["op"] == json!("prepare"))
            .expect("prepare was forwarded");
        assert_eq!(
            prepare["plan_path"],
            json!(plan_path.to_string_lossy().to_string()),
            "{prepare}"
        );
        assert_eq!(prepare["plan_sha256"], json!(plan_sha), "{prepare}");
        // raw 路径不碰 model.json、也不写校准产物（它推的是方案，不是合并）。
        assert_eq!(
            std::fs::read(dir.path().join("model.json")).expect("model after"),
            before
        );
        assert!(!CalibrationStore::new(dir.path()).path().exists());
        // 回写走了服务的 apply_committed（commit 生效版本 8）。
        let committed = service.committed.lock().expect("committed").clone();
        assert_eq!(committed.map(|applied| applied.version), Some(8));
    }

    // ---- ⑦ T403b：FIR 产出方拼装 fir_lanes（不影响 modal_eq / delay） --------

    #[test]
    fn attaching_fir_lanes_keeps_modal_eq_and_fills_the_remaining_lanes_with_delta_at_d() {
        let artifact = artifact_from_solution(
            &standard_solution(),
            &context("fnv1a64:abc"),
            Some("default"),
        )
        .expect("conversion succeeds");
        let lane0 = vec![0.0f32, 0.5, 0.75, 0.25]; // peak at 2 = D
        let lane7 = vec![0.0f32, 0.25, 1.0, 0.5]; // peak at 2 = D
        let bytes = attach_fir_lanes_to_artifact(
            &artifact.bytes,
            8,
            2,
            &[
                FirLaneDesign {
                    lane: 7,
                    phase_family: 1,
                    coeffs: lane7.clone(),
                },
                FirLaneDesign {
                    lane: 0,
                    phase_family: 0,
                    coeffs: lane0.clone(),
                },
            ],
        )
        .expect("fir_lanes attaches to a valid artifact");
        let before = CalibrationArtifact::parse(&artifact.bytes).expect("base parses");
        let after = CalibrationArtifact::parse(&bytes).expect("assembled artifact parses");
        // 其余段逐项保留：只多了 fir_lanes 与一条说明。
        assert_eq!(after.schema, before.schema);
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.sample_rate, before.sample_rate);
        assert_eq!(after.config_fingerprint, before.config_fingerprint);
        assert_eq!(after.modal_eq, before.modal_eq);
        assert_eq!(after.delay, before.delay);
        assert_eq!(after.excluded, before.excluded);
        assert_eq!(after.diagnostics, before.diagnostics);
        assert_eq!(after.notes.len(), before.notes.len() + 1);
        assert!(after.notes.iter().any(|note| {
            note.contains("designed_fir_lanes=2") && note.contains("delta_lanes=6")
        }));
        // 8 条 lane：设计的 2 条 + 其余 6 条 δ@D（taps=3, coeff[2]=1）。
        let fir = after.fir_lanes.expect("fir_lanes section");
        assert_eq!(fir.lanes, 8);
        assert_eq!(fir.latency_samples, 2);
        assert_eq!(
            fir.entries
                .iter()
                .map(|entry| entry.lane)
                .collect::<Vec<_>>(),
            (0..8).collect::<Vec<_>>()
        );
        assert_eq!(fir.entries[0].coeffs, lane0);
        assert_eq!(fir.entries[7].phase_family, 1);
        assert_eq!(fir.entries[7].coeffs, lane7);
        for lane in [1u16, 2, 3, 4, 5, 6] {
            let entry = &fir.entries[usize::from(lane)];
            assert_eq!(entry.phase_family, 0, "lane {lane}");
            assert_eq!(entry.coeffs, vec![0.0f32, 0.0, 1.0], "lane {lane}");
        }
        // 每条 lane 的 coeff_sha256 覆盖的是实际写入 JSON 的 f32 系数。
        let raw: Value = serde_json::from_slice(&bytes).expect("json");
        let entries = raw["fir_lanes"]["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 8);
        assert_eq!(raw["fir_lanes"]["schema"], json!("khaen-fir-lanes/v1"));
        for entry in entries {
            let coeffs: Vec<f32> = entry["coeffs"]
                .as_array()
                .expect("coeffs")
                .iter()
                .map(|value| value.as_f64().expect("number") as f32)
                .collect();
            assert_eq!(
                entry["coeff_sha256"].as_str().expect("sha"),
                crate::model::calibration::fir_coeffs_sha256(&coeffs),
                "sha of lane {}",
                entry["lane"]
            );
        }
        assert!(
            bytes.len() > artifact.bytes.len(),
            "the FIR section adds bytes"
        );
    }

    #[test]
    fn attaching_fir_lanes_is_fail_closed_for_bad_designs_and_never_overwrites() {
        let artifact = artifact_from_solution(
            &standard_solution(),
            &context("fnv1a64:abc"),
            Some("default"),
        )
        .expect("conversion succeeds");
        let base = artifact.bytes.clone();
        let design = |lane: u16, phase_family: u8, coeffs: Vec<f32>| FirLaneDesign {
            lane,
            phase_family,
            coeffs,
        };
        let delta = |lane: u16| design(lane, 0, vec![0.0, 0.0, 1.0]);
        let attach = |designs: &[FirLaneDesign]| {
            attach_fir_lanes_to_artifact(&base, 8, 2, designs).expect_err("must reject")
        };
        assert_eq!(
            attach(&[delta(0), delta(0)]).kind(),
            code::INVALID_FIR_LANES,
            "duplicate lane"
        );
        assert_eq!(
            attach(&[delta(8)]).kind(),
            code::INVALID_FIR_LANES,
            "lane outside 0..lanes"
        );
        assert_eq!(
            attach(&[design(0, 4, vec![0.0, 0.0, 1.0])]).kind(),
            code::INVALID_FIR_LANES,
            "phase_family above 3"
        );
        assert_eq!(
            attach(&[design(0, 0, vec![f32::NAN, 0.0, 1.0])]).kind(),
            code::INVALID_FIR_LANES,
            "non-finite coefficient"
        );
        assert_eq!(
            attach(&[design(0, 0, vec![0.0; 4097])]).kind(),
            code::INVALID_FIR_LANES,
            "more than 4096 taps"
        );
        assert_eq!(
            attach(&[design(0, 0, vec![0.0, 1.0, 0.0])]).kind(),
            code::INVALID_FIR_LANES,
            "a FIR peaking before the declared D would be early"
        );
        assert_eq!(
            attach_fir_lanes_to_artifact(&base, 8, 2, &[design(0, 0, vec![0.0, 0.0, 0.0])])
                .expect_err("all-zero FIR peaks at 0 < D")
                .kind(),
            code::INVALID_FIR_LANES,
            "all-zero lane cannot meet the declared D"
        );
        assert_eq!(
            attach_fir_lanes_to_artifact(&base, 8, 4096, &[])
                .expect_err("delta@4096 needs 4097 taps")
                .kind(),
            code::INVALID_FIR_LANES,
            "D+1 above the taps limit"
        );
        assert_eq!(
            attach_fir_lanes_to_artifact(&base, 0, 0, &[])
                .expect_err("zero lanes is not a usable artifact")
                .kind(),
            code::INVALID_FIR_LANES,
            "no lanes"
        );
        assert_eq!(
            attach_fir_lanes_to_artifact(b"not json", 8, 2, &[])
                .expect_err("base artifact must parse")
                .kind(),
            code::INVALID_ARTIFACT,
            "malformed base artifact"
        );
        // 已有 fir_lanes 的产物拒绝覆盖（不静默替换上一份设计）。
        let attached = attach_fir_lanes_to_artifact(&base, 8, 2, &[delta(0)]).expect("valid");
        let error = attach_fir_lanes_to_artifact(&attached, 8, 2, &[delta(0)])
            .expect_err("must not overwrite existing fir_lanes");
        assert_eq!(error.kind(), code::INVALID_FIR_LANES);
        assert!(
            error.message().contains("already carries fir_lanes"),
            "{error}"
        );
    }

    // ---- M1-07: final merged compile must re-check engine admission before write/prepare ----

    #[tokio::test(flavor = "current_thread")]
    async fn final_merged_graph_above_engine_protection_limit_is_rejected_before_prepare_or_write()
    {
        let (dir, state, fake) = state_with("final-hard-limit", None);
        let before = std::fs::read(dir.path().join("model.json")).expect("model before");
        let fingerprint = model_fingerprint(&state);
        // 65 peaking bands on one lane: below plan-encode/compile u16 limit, above the
        // engine admission hard limit (64 protection biquads per lane, plus the DC blocker).
        let bands = vec![band(); 65];
        let solution = solution_bytes(48_000, vec![solved_channel(0, "FRONT-L", bands)]);
        let artifact = artifact_from_solution(&solution, &context(&fingerprint), None)
            .expect("conversion")
            .bytes;

        let (status, body) = call(&state, artifact).await;
        assert_ne!(
            status, 200,
            "the final merged graph must be rejected before prepare: {body}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("model.json")).expect("model after"),
            before,
            "model.json must be untouched"
        );
        assert!(
            !fake.ops().contains(&"prepare".to_string()),
            "prepare must not be called: {:?}",
            fake.ops()
        );
        assert!(!CalibrationStore::new(dir.path()).path().exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delay_only_artifact_with_a_different_sample_rate_is_rejected_before_prepare_or_write()
    {
        let (dir, state, fake) = state_with("final-sample-rate", None);
        let before = std::fs::read(dir.path().join("model.json")).expect("model before");
        let fingerprint = model_fingerprint(&state);
        let solution = solution_bytes(48_000, vec![solved_channel(0, "FRONT-L", vec![band()])]);
        let artifact =
            artifact_from_solution(&solution, &context(&fingerprint), None).expect("conversion");
        let mut value: Value = serde_json::from_slice(&artifact.bytes).expect("artifact json");
        value["modal_eq"]["include"] = json!(false);
        value["modal_eq"]["channels"] = json!([]);
        value["sample_rate"] = json!(44_100);
        let bytes = serde_json::to_vec(&value).expect("encode");

        let (status, body) = call(&state, bytes).await;
        assert_ne!(
            status, 200,
            "a 44.1 kHz artifact must not be merged at 48 kHz: {body}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("model.json")).expect("model after"),
            before,
            "model.json must be untouched"
        );
        assert!(
            !fake.ops().contains(&"prepare".to_string()),
            "prepare must not be called: {:?}",
            fake.ops()
        );
        assert!(!CalibrationStore::new(dir.path()).path().exists());
    }
}
