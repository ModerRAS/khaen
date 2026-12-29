//! 第 4 步「对比」的只读 REST 端点（GET /api/calibration/compare）。
//!
//! # 为什么现在加
//!
//! 四步页的第 4 步（webui CalibrationViewV2.vue 的 compare/apply）此前只有 apply 相关控件：
//! 用户看不到「测量 / 目标 / 求解预测」三条曲线，也就没法判断方案值不值得应用。daemon 侧
//! 没有任何端点同时给出这三条曲线（groups/target-curves 只给曲线，solve job 只给摘要），
//! 于是前端只能空着 —— 本模块补上这个契约缺口。
//!
//! # 三条曲线各自从哪来（只读工程里已有的真实产物，不重测、不重算求解）
//!
//! - measured：projects/<id>/analysis/report.json 里每通道 IR 的 artifact + sha256
//!   -> 读 projects/<id>/analysis/ir/ch<N>.f32（读的时候按报告记录的 sha256 复核）
//!   -> 调 solve_job::measured_curve（**与求解器同一口径**：相对 1 kHz 的对数网格幅度）。
//!   为什么必须复用求解器的函数：第 4 步要看的就是「求解器当时吃到的实测曲线」，另写一份
//!   FFT/归一化就是两个真相（D-027 的教训）。
//! - target：projects/<id>/targets/<内容 id>.json 里该组**当前版本**（superseded_by = null）
//!   的点集，逐点原样返回（不重采样、不裁剪、不归一化）。
//! - predicted：projects/<id>/solution/solution.json 里该组每通道的 PEQ b/a 系数，按
//!   crates/calibration/src/plan_levels.rs 文档里的 biquad 口径算级联幅度（dB），再叠到 measured 上：
//!   predicted(f) = measured(f) + peq(f) - peq(1 kHz)。1 kHz 锚点与 measured/target 同源，
//!   三条曲线才在同一 dB 基准上可比。
//!
//! # 为什么 predicted 要叠 measured（备选方案与否决理由）
//!
//! 备选 A（否）：predicted 只给 PEQ 级联幅度（0 dB = 不滤波）。它是**修正量**不是**房间响应**，
//!   和目标曲线不是同一物理量，画在一起会误导（用户会以为房间在 1 kHz 处 0 dB）。
//! 备选 B（否）：predicted 完全不从 solution 推，直接给 null + reason，等将来 solution.json
//!   里存了响应曲线再说。这样第 4 步永远只有两条线，等于没补缺口。
//! 选择：由 solution.json 里**求解器自己写出的**系数做确定性推演，并显式标注 basis/source；
//!   系数是真实求解产物，推演不引入任何编造的点（网格与 measured 逐点相同）。
//! 代价/边界：predicted 依赖 measured（没有实测就没有预测），且只覆盖 PEQ 段（方案里的
//!   整体增益/延迟不改变相对形状，故不影响本口径；矩阵/路由不参与，因为按 DAC 逐通道比较）。
//! 违背信号：如果哪天把 predicted 存成文件、或在这里另写一份曲线拟合，就说明偏离了本意。
//!
//! # 诚实边界
//!
//! - predicted 是**预测**，不是实测：响应里 basis/source 明说，页面文案也必须标注。
//! - 缺任何一个产物都给 null + 稳定 reason 码（reasons）+ 人读细节（reason_details），
//!   **绝不补点、不插值造曲线、不拿默认曲线顶上**。
//! - 损坏的目标曲线/solution 不静默修复，也不 500：只读视图里给 null + target_unreadable /
//!   solution_unreadable，并保留磁盘上的原文件不动。
//!
//! # 「工程还没测过」为什么是 200 + reasons 而不是 404（2026-12-14，T379）
//!
//! 背景：真机只读巡检里 `GET /api/calibration/compare?project=<没测过的工程>&group=front`
//! 返回 404 E_COMPARE_PROJECT_NOT_FOUND，而同一端点其它「数据还没有」的情况（没有目标曲线、
//! 没有 solution、布局不可派生）都是 200 + 结构化 reasons。后果是两件事分不清：浏览器每次
//! 打开对比页都记一条 404（前端只能当成"请求失败"），而 404 与"端点不存在"无法区分，前端也
//! 拿不到 reasons 里的原因码，只能原样贴 code/message。
//! 备选 A（否）：保持 404，前端专门识别 E_COMPARE_PROJECT_NOT_FOUND 当"还没测"处理 —— 那是把
//!   "缺数据"的语义写进前端，且每加一种缺失态就要再改一次前端（本端点的其它缺失态已经证明
//!   这条路走不通）。
//! 备选 B（否）：工程不存在时也给 200，但不带 reasons —— 前端只知道"不可用"，不知道为什么。
//! 选择：沿用本端点已有的缺失态形状（200 + available=false + 稳定原因码 + 人读细节），新增
//!   reasons.project = project_missing；三条曲线各自的原因码照旧给（加法，不顶替）。
//! 代价/边界：客户端不能再靠 404 判断"工程不存在"（要读 reasons.project）；真正的请求错误
//!   （缺 group / 未知参数 / 组不在当前布局里）仍然是 400/404，不跟着变成 200。
//! 违背信号：如果哪天又给"工程没测过"返回 404/409，或者把 400（参数非法）也改成 200 + reasons，
//!   就说明这个口径被推翻了。
//!
//! # 端点语义
//!
//! | 情况 | HTTP | 说明 |
//! |---|---|---|
//! | 参数非法（未知参数/缺 group/工程 id 非法） | 400 | invalid_request（沿用全局错误体） |
//! | 工程不存在/还没测过 | 200 | available=false，reasons.project=project_missing（**不是 404**） |
//! | 布局可派生但组不在其中 | 404 | E_COMPARE_GROUP_NOT_FOUND（这是请求写错，不是缺数据） |
//! | 布局不可派生 | 200 | available=false，reasons.layout=layout_unavailable |
//! | 产物缺失/损坏 | 200 | 对应曲线 null + reason 码；available 只在三条都在时为 true |
//!
//! GET /api/calibration/compare?project=<id>&group=<group-id>（两者都只读；不写盘、不碰设备）

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use khaen_calibration::job::sha256_hex;
use khaen_calibration::mic_calibration::MicResponseCurve;

use crate::calibration::analysis::{
    ANALYSIS_DIR, ANALYSIS_IR_SUBDIR, ANALYSIS_REPORT_FILE, ANALYSIS_REPORT_SCHEMA,
};
use crate::calibration::measure_job::{
    default_project_from_env, resolve_project_id, MeasureJobInputs, PROJECT_MEASUREMENT_DIR,
    PROJECT_MEASUREMENT_INDEX,
};
use crate::calibration::service::CalibrationError;
use crate::calibration::solve_job::{
    measured_curve_with_correction, read_ir_f32le, FrozenMicCalibration, MeasuredCurve,
    SOLUTION_DIR, SOLUTION_FILE, SOLUTION_SCHEMA,
};
use crate::calibration::targets::{
    groups_from_state, read_curve_file, CurveReadError, GroupsDerivation, TargetCurveFile,
    TARGETS_DIR,
};
use crate::DaemonState;

// ---------------------------------------------------------------------------
// schema / 稳定码
// ---------------------------------------------------------------------------

/// 对比响应 schema。
pub const COMPARE_SCHEMA: &str = "khaen-calibration-compare/v1";
/// 历史错误码：工程目录不存在（**不再由本端点返回**）。
///
/// 2026-12-14（T379）起「工程不存在/还没测过」是 200 + [`REASON_PROJECT_MISSING`]（理由见模块
/// 文档「为什么不是 404」）。常量保留只为让旧客户端/旧日志里的这个码仍有可查的出处，不会有新
/// 响应用它；不要拿它判断"工程是否存在"，那件事读 `reasons.project`。
pub const E_COMPARE_PROJECT_NOT_FOUND: &str = "E_COMPARE_PROJECT_NOT_FOUND";
/// 布局里没有这个组（404）。
pub const E_COMPARE_GROUP_NOT_FOUND: &str = "E_COMPARE_GROUP_NOT_FOUND";

/// 原因码：工程目录不存在（还没跑过第 1 步测量；工程目录由测量 job 创建）。
pub const REASON_PROJECT_MISSING: &str = "project_missing";
/// 原因码：当前布局不可派生（不知道组 -> 通道，三条都给不出）。
pub const REASON_LAYOUT_UNAVAILABLE: &str = "layout_unavailable";
/// 原因码：工程里没有 measurement/measurement.json。
pub const REASON_MEASUREMENT_MISSING: &str = "measurement_missing";
/// 原因码：有测量但没有分析产物（analysis/report.json）。
pub const REASON_ANALYSIS_MISSING: &str = "analysis_missing";
/// 原因码：analysis/report.json 存在但畸形/不可读。
pub const REASON_ANALYSIS_UNREADABLE: &str = "analysis_unreadable";
/// 原因码：分析报告列了该通道但 IR 文件不存在。
pub const REASON_IR_MISSING: &str = "ir_missing";
/// 原因码：IR 文件字节与报告记录的 sha256 不符（被换过）。
pub const REASON_IR_UNTRUSTWORTHY: &str = "ir_untrustworthy";
/// 原因码：IR 读到了但算不出幅度曲线（空 IR/采样率不可用等）。
pub const REASON_MEASURED_UNAVAILABLE: &str = "measured_unavailable";
/// 原因码：该组没有目标曲线。
pub const REASON_TARGET_MISSING: &str = "target_missing";
/// 原因码：targets/ 里有该组的文件但都不可信（内容与 id 不符等）。
pub const REASON_TARGET_UNREADABLE: &str = "target_unreadable";
/// 原因码：工程里没有 solution/solution.json。
pub const REASON_SOLUTION_MISSING: &str = "solution_missing";
/// 原因码：solution.json 畸形/不可读/该组系数不完整。
pub const REASON_SOLUTION_UNREADABLE: &str = "solution_unreadable";
/// 原因码：solution.json 里没有属于该组的通道。
pub const REASON_SOLUTION_GROUP_MISSING: &str = "solution_group_missing";
/// 原因码：有 solution 也有实测曲线，但预测点算不出来（系数非有限等）。
pub const REASON_PREDICTED_UNAVAILABLE: &str = "predicted_unavailable";
/// 原因码：有 solution 但没有实测曲线，预测无从谈起。
pub const REASON_PREDICTED_NEEDS_MEASURED: &str = "predicted_needs_measured";

/// 预测曲线的锚点频率（与 measured_curve / 目标曲线 ref_1k 同一口径）。
pub const PREDICTED_ANCHOR_HZ: f64 = 1_000.0;

// ---------------------------------------------------------------------------
// 路由 handler
// ---------------------------------------------------------------------------

/// GET /api/calibration/compare：三条曲线 + 每项的稳定原因码（只读）。
pub(crate) async fn get_compare(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    match build_compare(&state, query) {
        Ok(body) => ok_json(body),
        Err(error) => error.into_response(),
    }
}

fn ok_json(mut value: Value) -> Response {
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(true));
    }
    (StatusCode::OK, Json(value)).into_response()
}

struct PinnedCompareBundle {
    job_id: String,
    dir: PathBuf,
    snapshot: crate::calibration::solution_bundle::SnapshotDocument,
}

/// (是否使用 bundle 语义, 选中的有效 bundle, 缺失/无效原因)。
type BundleSelection = (bool, Option<PinnedCompareBundle>, Option<(String, String)>);

/// M1-08：对比优先固定在一次求解的不可变 bundle。旧夹具没有 solves/ 目录时保留 legacy 读法；
/// 只要工程出现过 solve 产物，就绝不因后续另存目标/新求解而偷偷切换来源。
/// 本次对比使用的频响修正曲线：pinned 求解绑定读取 bundle 快照内冻结的曲线，
/// 不使用工程当前文件；legacy 工程路径才读取当前 MicProfile 的已校验曲线。
fn response_curve_for_compare(
    state: &DaemonState,
    pinned: Option<&PinnedCompareBundle>,
) -> Result<Option<MicResponseCurve>, CalibrationError> {
    if let Some(pinned) = pinned {
        return match pinned.snapshot.request.get("mic_calibration") {
            None | Some(Value::Null) => Ok(None),
            Some(value) => FrozenMicCalibration::from_snapshot_json(value)
                .map(|frozen| frozen.response_curve)
                .map_err(|error| {
                    CalibrationError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "calibration_compare_snapshot_invalid",
                        format!(
                            "pinned solve bundle {} has an invalid frozen mic_calibration snapshot: {}",
                            pinned.job_id,
                            error.message()
                        ),
                    )
                }),
        };
    }
    let load = state.calibration().mic().load();
    match load.profile {
        Some(profile) => profile.response_curve().map(Some),
        None => Ok(None),
    }
}

fn select_pinned_bundle(
    project_dir: &Path,
    requested: Option<&str>,
) -> Result<BundleSelection, CalibrationError> {
    let solves_dir = project_dir.join("solves");
    let use_bundles = requested.is_some() || solves_dir.exists();
    if !use_bundles {
        return Ok((false, None, None));
    }
    if let Some(job) = requested {
        if !crate::calibration::solution_bundle::is_safe_name(job) {
            return Err(CalibrationError::invalid_request(
                "job",
                format!("job must be a safe solve job id, got {job:?}"),
            ));
        }
    }
    let mut names: Vec<String> = fs::read_dir(&solves_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    let chosen = if let Some(job) = requested {
        Some(job.to_string())
    } else {
        let mut valid: Vec<(u64, String)> = Vec::new();
        for job in &names {
            if let Ok((manifest, _)) =
                crate::calibration::solution_bundle::read_bundle_manifest(project_dir, job)
            {
                valid.push((manifest.created_unix, job.clone()));
            }
        }
        valid
            .into_iter()
            .max_by_key(|(created, job)| (*created, job.clone()))
            .map(|(_, job)| job)
            .or_else(|| names.last().cloned())
    };
    let Some(job) = chosen else {
        return Ok((
            true,
            None,
            Some((
                "solve_bundle_missing".to_string(),
                format!("no solve bundle exists in {}", solves_dir.display()),
            )),
        ));
    };
    let dir = crate::calibration::solution_bundle::job_bundle_dir(project_dir, &job);
    let manifest =
        match crate::calibration::solution_bundle::read_bundle_manifest(project_dir, &job) {
            Ok((manifest, _)) => manifest,
            Err(error) => {
                let code = if error.kind
                    == crate::calibration::solution_bundle::BundleErrorKind::NotFound
                {
                    "solve_bundle_missing"
                } else {
                    "solve_bundle_invalid"
                };
                return Ok((true, None, Some((code.to_string(), error.message))));
            }
        };
    if manifest.project_id
        != project_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
    {
        return Ok((
            true,
            None,
            Some((
                "solve_bundle_invalid".to_string(),
                format!(
                    "bundle job {} belongs to project {:?}, not this project",
                    job, manifest.project_id
                ),
            )),
        ));
    }
    match crate::calibration::solution_bundle::verify_bound_snapshot(project_dir, &job) {
        Ok((snapshot, _)) => Ok((
            true,
            Some(PinnedCompareBundle {
                job_id: job,
                dir,
                snapshot,
            }),
            None,
        )),
        Err(error) => Ok((
            true,
            None,
            Some(("solve_bundle_invalid".to_string(), error.message)),
        )),
    }
}

fn target_block_pinned(
    project_dir: &Path,
    pinned: &PinnedCompareBundle,
    group: &str,
    reasons: &mut BTreeMap<String, String>,
    details: &mut BTreeMap<String, String>,
) -> Option<Value> {
    let binding = pinned
        .snapshot
        .targets
        .bindings
        .iter()
        .find(|binding| binding.group == group);
    let Some(binding) = binding else {
        reasons.insert("target".to_string(), REASON_TARGET_MISSING.to_string());
        details.insert(
            "target".to_string(),
            format!(
                "solve job {} did not bind a target curve for group {group:?}; a later curve cannot be substituted into an older solve",
                pinned.job_id
            ),
        );
        return None;
    };
    let Some(relative) = binding.path.as_deref().filter(|_| binding.present) else {
        reasons.insert("target".to_string(), REASON_TARGET_MISSING.to_string());
        details.insert(
            "target".to_string(),
            format!(
                "solve job {} recorded target {:?} for group {group:?} as missing at freeze time",
                pinned.job_id, binding.curve_id
            ),
        );
        return None;
    };
    let artifact_name = format!("inputs/{relative}");
    let bytes = match crate::calibration::solution_bundle::read_bundle_artifact(
        project_dir,
        &pinned.job_id,
        &artifact_name,
    ) {
        Ok(bytes) => bytes,
        Err(error) => {
            reasons.insert("target".to_string(), REASON_TARGET_UNREADABLE.to_string());
            details.insert("target".to_string(), error.message);
            return None;
        }
    };
    let file = match crate::calibration::targets::parse_curve_file_bytes(
        &bytes,
        &format!("solves/{}/{artifact_name}", pinned.job_id),
    ) {
        Ok(file) => file,
        Err(error) => {
            reasons.insert("target".to_string(), REASON_TARGET_UNREADABLE.to_string());
            details.insert("target".to_string(), error.reason());
            return None;
        }
    };
    if file.content.group != group
        || file.id != binding.curve_id
        || binding
            .content_sha256
            .as_deref()
            .is_some_and(|expected| expected != file.id)
    {
        reasons.insert("target".to_string(), REASON_TARGET_UNREADABLE.to_string());
        details.insert(
            "target".to_string(),
            format!(
                "frozen target identity does not match snapshot binding: group {:?}, file id {}, bound curve {}",
                file.content.group, file.id, binding.curve_id
            ),
        );
        return None;
    }
    let content = &file.content;
    let points: Vec<Value> = content
        .points
        .iter()
        .map(|point| json!({"hz": point.hz, "db": point.db}))
        .collect();
    let freq_min = content.points.first().map(|point| point.hz);
    let freq_max = content.points.last().map(|point| point.hz);
    Some(json!({
        "source": format!("solves/{}/inputs/{relative}", pinned.job_id),
        "solve_job_id": pinned.job_id,
        "pinned": true,
        "curve_id": file.id,
        "sha256": file.sha256,
        "points_sha256": content.points_sha256,
        "created_at": file.created_at,
        "updated_at": file.updated_at,
        "superseded_by": file.superseded_by,
        "layout": content.layout,
        "group": content.group,
        "name": content.name,
        "note": content.note,
        "interpolation": content.interpolation,
        "edge_policy": content.edge_policy,
        "normalization": content.normalization,
        "reference_gain_db": content.reference_gain_db,
        "curtains": content.curtains,
        "point_count": points.len(),
        "freq_min_hz": freq_min,
        "freq_max_hz": freq_max,
        "family": content.family,
        "curve_source": content.source,
        "points": points,
    }))
}

/// 一个已组装的多测点位置：保留旧视图组装根曲线所需的原块与原因，不二次推导数值。
#[derive(Clone)]
struct BuiltPositionView {
    id: Option<String>,
    role: Option<String>,
    value: Value,
    aggregate_measured: Option<Value>,
    aggregate_predicted: Option<Value>,
    local_reasons: BTreeMap<String, String>,
    local_details: BTreeMap<String, String>,
}

#[allow(clippy::too_many_arguments)]
fn compare_response_body(
    project: &str,
    group: &str,
    layout: Option<String>,
    channels: &[u16],
    measured_value: Option<Value>,
    target_value: Option<Value>,
    predicted_value: Option<Value>,
    reasons: BTreeMap<String, String>,
    reason_details: BTreeMap<String, String>,
    use_bundles: bool,
    solve_job_id: Option<String>,
    positions: Vec<Value>,
    selection: Value,
) -> Value {
    let available = measured_value.is_some() && target_value.is_some() && predicted_value.is_some();
    let summary = json!({
        "measured": measured_value.as_ref().map(curve_summary).unwrap_or(Value::Null),
        "target": target_value.as_ref().map(curve_summary).unwrap_or(Value::Null),
        "predicted": predicted_value.as_ref().map(curve_summary).unwrap_or(Value::Null),
    });
    json!({
        "schema": COMPARE_SCHEMA,
        "project": project,
        "group": group,
        "layout": layout,
        "channels": channels,
        "available": available,
        "solve_job_id": solve_job_id,
        "source_mode": if use_bundles { "solve_bundle" } else { "legacy_project" },
        "summary": summary,
        "curves": {
            "measured": measured_value.unwrap_or(Value::Null),
            "target": target_value.unwrap_or(Value::Null),
            "predicted": predicted_value.unwrap_or(Value::Null),
        },
        "reasons": reasons,
        "reason_details": reason_details,
        "positions": positions,
        "selection": selection,
        "notes": [
            "this endpoint is read-only: it never measures, solves, writes a file or touches a device",
            "measured and predicted are relative to 1 kHz on the same logarithmic grid the solver fitted against; the target curve is returned exactly as stored (its own points, no resampling)",
            "predicted is a PREDICTION (measured + solved PEQ cascade re-anchored at 1 kHz), not a measurement: there is no remeasure and no holdout here",
            "positions are the real measurement positions in the report; validation/holdout positions are never folded into the design prediction, and each channel curve is the same block shape as the top-level curves narrowed to that channel"
        ],
    })
}

fn selection_json(
    requested_position: Option<&str>,
    requested_dac: Option<u16>,
    applied_position_id: Option<String>,
    applied_dac: Option<u16>,
    defaulted: bool,
    status: Option<&str>,
    reason: Option<String>,
) -> Value {
    json!({
        "requested_position_id": requested_position,
        "requested_dac": requested_dac,
        "applied_position_id": applied_position_id,
        "applied_dac": applied_dac,
        "defaulted": defaulted,
        "status": status,
        "reason": reason,
    })
}

/// M2-04：多测点 / 带 position_id 或 dac 选择的只读组装。
/// 所有位置来自 analysis/report.json 的真实 (position_id, channel) 条目；不同位置的同 DAC
/// 绝不合并。design 位置的 predicted 仍由“同一位置的 measured + solution PEQ”推演；
/// validation/holdout 与 role 缺失的位置永不进入 predicted。旧位置（无 position_* 字段）
/// 只在用户未指定新参数时走旧 build_compare 路径，本函数处理带新参数或真多测点报告。
#[allow(clippy::too_many_arguments)]
fn build_positioned_compare(
    project: &str,
    group: &str,
    layout: Option<String>,
    channels: Vec<u16>,
    project_dir: &Path,
    use_bundles: bool,
    pinned: Option<&PinnedCompareBundle>,
    bundle_error: Option<&(String, String)>,
    report: Result<AnalysisReportEntries, AnalysisReadFailure>,
    response_curve: Option<&MicResponseCurve>,
    requested_position: Option<&str>,
    requested_dac: Option<u16>,
    mut reasons: BTreeMap<String, String>,
    mut reason_details: BTreeMap<String, String>,
) -> Result<Value, CalibrationError> {
    let solve_job_id = pinned.map(|item| item.job_id.clone());
    let measured_root = pinned.map(|item| item.dir.as_path()).unwrap_or(project_dir);
    let solution_root = measured_root;
    if let Some((code, detail)) = bundle_error {
        for curve in ["measured", "target", "predicted"] {
            reasons.insert(curve.to_string(), code.clone());
            reason_details.insert(curve.to_string(), detail.clone());
        }
        return Ok(compare_response_body(
            project,
            group,
            layout,
            &channels,
            None,
            None,
            None,
            reasons,
            reason_details,
            true,
            solve_job_id,
            Vec::new(),
            selection_json(
                requested_position,
                requested_dac,
                None,
                None,
                false,
                None,
                Some(code.clone()),
            ),
        ));
    }

    if layout.is_none() {
        for curve in ["measured", "predicted"] {
            reasons
                .entry(curve.to_string())
                .or_insert_with(|| REASON_LAYOUT_UNAVAILABLE.to_string());
            reason_details
                .entry(curve.to_string())
                .or_insert_with(|| "the current speaker layout could not be derived".to_string());
        }
        let mut target_reasons = BTreeMap::new();
        let mut target_details = BTreeMap::new();
        let target_value = if let Some(pinned) = pinned {
            target_block_pinned(
                project_dir,
                pinned,
                group,
                &mut target_reasons,
                &mut target_details,
            )
        } else {
            target_block(
                project_dir,
                project,
                group,
                &mut target_reasons,
                &mut target_details,
            )
        };
        if target_value.is_none() {
            reasons.insert(
                "target".to_string(),
                target_reasons
                    .get("target")
                    .cloned()
                    .unwrap_or_else(|| REASON_TARGET_MISSING.to_string()),
            );
            if let Some(detail) = target_details.get("target") {
                reason_details.insert("target".to_string(), detail.clone());
            }
        }
        return Ok(compare_response_body(
            project,
            group,
            layout,
            &channels,
            None,
            target_value,
            None,
            reasons,
            reason_details,
            use_bundles,
            solve_job_id,
            Vec::new(),
            selection_json(
                requested_position,
                requested_dac,
                None,
                None,
                false,
                None,
                Some(REASON_LAYOUT_UNAVAILABLE.to_string()),
            ),
        ));
    }

    // target 是组级真实曲线：所有位置共用同一个原样块；不按位置/通道重采样或重算。
    let mut target_reasons: BTreeMap<String, String> = BTreeMap::new();
    let mut target_details: BTreeMap<String, String> = BTreeMap::new();
    let target_value = if let Some(pinned) = pinned {
        target_block_pinned(
            project_dir,
            pinned,
            group,
            &mut target_reasons,
            &mut target_details,
        )
    } else {
        target_block(
            project_dir,
            project,
            group,
            &mut target_reasons,
            &mut target_details,
        )
    };
    let target_code = target_value.as_ref().map(|_| None).unwrap_or_else(|| {
        Some(
            target_reasons
                .get("target")
                .cloned()
                .unwrap_or_else(|| REASON_TARGET_MISSING.to_string()),
        )
    });
    let target_detail = target_details.get("target").cloned();

    let mut built: Vec<BuiltPositionView> = Vec::new();
    let mut report_failure: Option<(&'static str, String)> = None;
    let mut all_entries: Vec<AnalysisChannelEntry> = Vec::new();
    let mut legacy_synthetic = false;
    match report {
        Ok(data) => {
            legacy_synthetic = !data.multipoint;
            all_entries = data.entries;
        }
        Err(AnalysisReadFailure::Missing) => {
            let measurement_index = measured_root
                .join(PROJECT_MEASUREMENT_DIR)
                .join(PROJECT_MEASUREMENT_INDEX);
            let has_measurement = measurement_index.is_file();
            let (code, detail) = if has_measurement {
                (
                    REASON_ANALYSIS_MISSING,
                    format!(
                        "the project has a measurement index but no analysis report ({}); the analysis runs inside the solve step (step 3)",
                        measured_root.join(ANALYSIS_DIR).join(ANALYSIS_REPORT_FILE).display()
                    ),
                )
            } else {
                (
                    REASON_MEASUREMENT_MISSING,
                    format!(
                        "the project has no measurement index at {}: run the measure-only job (step 1) first",
                        measurement_index.display()
                    ),
                )
            };
            report_failure = Some((code, detail));
        }
        Err(AnalysisReadFailure::Unreadable(detail)) => {
            report_failure = Some((REASON_ANALYSIS_UNREADABLE, detail));
        }
    }

    // 以 (position_id) 分组；同一 DAC 在 B、A 两个位置分别保留，不落进同一个 map key。
    let mut grouped: BTreeMap<Option<String>, Vec<AnalysisChannelEntry>> = BTreeMap::new();
    for entry in &all_entries {
        grouped
            .entry(entry.position_id.clone())
            .or_default()
            .push(entry.clone());
    }
    for (id, entries) in grouped {
        if !entries.iter().any(|entry| {
            u16::try_from(entry.channel)
                .map(|channel| channels.contains(&channel))
                .unwrap_or(false)
        }) {
            continue;
        }
        let mut role: Option<String> = None;
        let mut label: Option<String> = None;
        let mut weight: Option<f64> = None;
        let mut conflict = false;
        for entry in &entries {
            if let Some(value) = &entry.position_role {
                match &role {
                    Some(known) if known != value => conflict = true,
                    None => role = Some(value.clone()),
                    _ => {}
                }
            }
            if label.is_none() {
                label = entry.position_label.clone();
            }
            if weight.is_none() {
                weight = entry.position_weight;
            }
        }
        let role_reason: Option<&'static str> = if legacy_synthetic {
            Some("position_metadata_unavailable")
        } else if conflict {
            role = None;
            Some("position_metadata_conflict")
        } else if role.is_none() {
            Some("position_role_missing")
        } else {
            None
        };
        let (holdout, design_included) = if legacy_synthetic {
            (Value::Null, Value::Null)
        } else {
            match role.as_deref() {
                Some("design") => (json!(false), json!(true)),
                Some("validation") => (json!(true), json!(false)),
                _ => (Value::Null, Value::Null),
            }
        };
        let role_value = role.clone().map(Value::String).unwrap_or(Value::Null);

        let mut local_m_reasons: BTreeMap<String, String> = BTreeMap::new();
        let mut local_m_details: BTreeMap<String, String> = BTreeMap::new();
        let measured = measured_for_position(
            measured_root,
            &entries,
            &channels,
            &mut local_m_reasons,
            &mut local_m_details,
            response_curve,
        );
        let mut local_p_reasons: BTreeMap<String, String> = BTreeMap::new();
        let mut local_p_details: BTreeMap<String, String> = BTreeMap::new();
        let predicted_block = if legacy_synthetic || role.as_deref() == Some("design") {
            predicted_block(
                solution_root,
                group,
                &measured.curves,
                &mut local_p_reasons,
                &mut local_p_details,
            )
        } else {
            let code = if role.as_deref() == Some("validation") {
                "predicted_unavailable_holdout"
            } else {
                "position_role_missing"
            };
            local_p_reasons.insert("predicted".to_string(), code.to_string());
            local_p_details.insert(
                "predicted".to_string(),
                if code == "predicted_unavailable_holdout" {
                    "this position is a validation/holdout point: its measured data is never folded into a design prediction"
                } else {
                    "this position declares no design/validation role in the analysis report, so it is never assumed to be a design point"
                }
                .to_string(),
            );
            None
        };

        let mut per_channel_values: Vec<Value> = Vec::new();
        for channel in &channels {
            let dac = u32::from(*channel);
            let measured_channel = measured
                .block
                .as_ref()
                .and_then(|block| narrow_channel_block(block, dac));
            let predicted_channel = predicted_block
                .as_ref()
                .and_then(|block| narrow_channel_block(block, dac));
            let mut channel_reasons: BTreeMap<String, String> = BTreeMap::new();
            let measured_reason = if measured_channel.is_none() {
                let code = measured
                    .channel_reasons
                    .get(&dac)
                    .map(|(code, _)| (*code).to_string())
                    .or_else(|| local_m_reasons.get("measured").cloned())
                    .unwrap_or_else(|| REASON_MEASURED_UNAVAILABLE.to_string());
                channel_reasons.insert("measured".to_string(), code.clone());
                Some(code)
            } else {
                None
            };
            let target_reason = if target_value.is_none() {
                let code = target_code
                    .clone()
                    .unwrap_or_else(|| REASON_TARGET_MISSING.to_string());
                channel_reasons.insert("target".to_string(), code.clone());
                Some(code)
            } else {
                None
            };
            if predicted_channel.is_none() {
                let code = local_p_reasons
                    .get("predicted")
                    .cloned()
                    .or_else(|| {
                        if !measured.curves.contains_key(&dac) {
                            Some(REASON_PREDICTED_NEEDS_MEASURED.to_string())
                        } else if predicted_block.is_none() {
                            Some(REASON_PREDICTED_UNAVAILABLE.to_string())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| REASON_PREDICTED_UNAVAILABLE.to_string());
                channel_reasons.insert("predicted".to_string(), code.clone());
            }
            let (valid_band_value, valid_band_reason) = valid_band(
                measured_channel.as_ref(),
                target_value.as_ref(),
                measured_reason.as_deref(),
                target_reason.as_deref(),
            );
            let coverage = json!({
                "measured_points": block_point_count(measured_channel.as_ref()),
                "target_points": block_point_count(target_value.as_ref()),
                "predicted_points": block_point_count(predicted_channel.as_ref()),
            });
            per_channel_values.push(json!({
                "channel": channel,
                "dac": dac,
                "name": format!("CH{channel}"),
                "role": role_value.clone(),
                "weight": weight,
                "holdout": holdout.clone(),
                "design_included": design_included.clone(),
                "measured": measured_channel.unwrap_or(Value::Null),
                "target": target_value.clone().unwrap_or(Value::Null),
                "predicted": predicted_channel.unwrap_or(Value::Null),
                "coverage": coverage,
                "valid_band": valid_band_value,
                "valid_band_reason": valid_band_reason,
                "reasons": channel_reasons,
            }));
        }

        let mut position_reasons = local_m_reasons.clone();
        if let Some(reason) = &target_code {
            position_reasons.insert("target".to_string(), reason.clone());
        }
        if predicted_block.is_none() {
            if let Some(reason) = local_p_reasons.get("predicted") {
                position_reasons.insert("predicted".to_string(), reason.clone());
            }
        }
        if let Some(reason) = role_reason {
            position_reasons.insert("role".to_string(), reason.to_string());
        }
        let mut local_details = local_m_details.clone();
        for (key, value) in &local_p_details {
            local_details
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        let value = json!({
            "position_id": id.clone().map(Value::String).unwrap_or(Value::Null),
            "label": label,
            "role": role_value,
            "weight": weight,
            "holdout": holdout,
            "design_included": design_included,
            "reasons": position_reasons,
            "channels": per_channel_values,
        });
        built.push(BuiltPositionView {
            id,
            role,
            value,
            aggregate_measured: measured.block,
            aggregate_predicted: predicted_block,
            local_reasons: position_reasons,
            local_details,
        });
    }

    if built.is_empty() {
        // 没有可供选择的位置：不输出任意一条曲线；原因取真实的分析/报告缺失原因。
        let (measured_code, measured_detail) = match report_failure {
            Some((code, detail)) => (code.to_string(), detail),
            None => (
                REASON_MEASURED_UNAVAILABLE.to_string(),
                "the analysis report lists no channel of this group at any position".to_string(),
            ),
        };
        reasons.insert("measured".to_string(), measured_code.clone());
        reason_details.insert("measured".to_string(), measured_detail);
        let mut predicted_reasons: BTreeMap<String, String> = BTreeMap::new();
        let mut predicted_details: BTreeMap<String, String> = BTreeMap::new();
        predicted_block(
            solution_root,
            group,
            &BTreeMap::new(),
            &mut predicted_reasons,
            &mut predicted_details,
        );
        let predicted_code = predicted_reasons
            .get("predicted")
            .cloned()
            .unwrap_or_else(|| REASON_PREDICTED_UNAVAILABLE.to_string());
        reasons.insert("predicted".to_string(), predicted_code.clone());
        if let Some(detail) = predicted_details.get("predicted") {
            reason_details.insert("predicted".to_string(), detail.clone());
        }
        reasons.insert(
            "target".to_string(),
            target_code
                .clone()
                .unwrap_or_else(|| "positions_unavailable".to_string()),
        );
        if let Some(detail) = target_detail {
            reason_details.insert("target".to_string(), detail);
        }
        let (status, selection_reason) = if requested_position.is_some() {
            (Some("not_found"), Some("position_not_found".to_string()))
        } else {
            (None, Some(measured_code))
        };
        return Ok(compare_response_body(
            project,
            group,
            layout,
            &channels,
            None,
            None,
            None,
            reasons,
            reason_details,
            use_bundles,
            solve_job_id,
            built.into_iter().map(|view| view.value).collect(),
            selection_json(
                requested_position,
                requested_dac,
                None,
                None,
                false,
                status,
                selection_reason,
            ),
        ));
    }

    let explicit_index = requested_position.and_then(|wanted| {
        built
            .iter()
            .position(|view| view.id.as_deref() == Some(wanted))
    });
    let design_indices: Vec<usize> = if legacy_synthetic {
        Vec::new()
    } else {
        built
            .iter()
            .enumerate()
            .filter(|(_, view)| view.role.as_deref() == Some("design"))
            .map(|(index, _)| index)
            .collect()
    };
    let (selected_index, defaulted, status, selection_reason): (
        Option<usize>,
        bool,
        Option<&'static str>,
        Option<String>,
    ) = if requested_position.is_some() {
        if let Some(index) = explicit_index {
            (Some(index), false, Some("explicit"), None)
        } else {
            (
                None,
                false,
                Some("not_found"),
                Some("position_not_found".to_string()),
            )
        }
    } else if legacy_synthetic && built.len() == 1 {
        (Some(0), true, Some("legacy_single_point"), None)
    } else if design_indices.len() == 1 {
        (Some(design_indices[0]), true, Some("default_design"), None)
    } else {
        (
            None,
            false,
            Some("ambiguous"),
            Some("position_ambiguous".to_string()),
        )
    };

    let positions_json: Vec<Value> = built.iter().map(|view| view.value.clone()).collect();
    let Some(selected_index) = selected_index else {
        let code = if let Some(reason) = &selection_reason {
            if reason.starts_with("position_not_found") {
                "position_not_found".to_string()
            } else {
                reason.clone()
            }
        } else {
            "position_ambiguous".to_string()
        };
        for curve in ["measured", "target", "predicted"] {
            reasons.insert(curve.to_string(), code.clone());
            reason_details.insert(
                curve.to_string(),
                if code == "position_ambiguous" {
                    "multiple design positions exist (or no unique design position): pass position_id to choose one; no last/mixed position is selected silently"
                        .to_string()
                } else {
                    "the requested position_id does not exist in the analysis report for this group"
                        .to_string()
                },
            );
        }
        return Ok(compare_response_body(
            project,
            group,
            layout,
            &channels,
            None,
            None,
            None,
            reasons,
            reason_details,
            use_bundles,
            solve_job_id,
            positions_json,
            selection_json(
                requested_position,
                requested_dac,
                None,
                None,
                defaulted,
                status,
                selection_reason,
            ),
        ));
    };

    let selected = &built[selected_index];
    let selected_channel = requested_dac.and_then(|dac| {
        selected
            .value
            .get("channels")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter().find(|channel| {
                    channel.get("dac").and_then(Value::as_u64) == Some(u64::from(dac))
                })
            })
            .cloned()
    });
    let measured_top = if requested_dac.is_some() {
        selected_channel
            .as_ref()
            .map(|channel| channel["measured"].clone())
            .filter(|value| !value.is_null())
    } else {
        selected.aggregate_measured.clone()
    };
    let predicted_top = if requested_dac.is_some() {
        selected_channel
            .as_ref()
            .map(|channel| channel["predicted"].clone())
            .filter(|value| !value.is_null())
    } else {
        selected.aggregate_predicted.clone()
    };
    let target_top = target_value.clone();
    if measured_top.is_none() {
        let code = selected_channel
            .as_ref()
            .and_then(|channel| channel["reasons"].get("measured").and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| selected.local_reasons.get("measured").cloned())
            .unwrap_or_else(|| REASON_MEASURED_UNAVAILABLE.to_string());
        reasons.insert("measured".to_string(), code);
        if let Some(detail) = selected.local_details.get("measured") {
            reason_details.insert("measured".to_string(), detail.clone());
        }
    }
    if target_top.is_none() {
        let code = target_code
            .clone()
            .unwrap_or_else(|| REASON_TARGET_MISSING.to_string());
        reasons.insert("target".to_string(), code.clone());
        if let Some(detail) = target_detail.clone() {
            reason_details.insert("target".to_string(), detail);
        }
    }
    if predicted_top.is_none() {
        let code = selected_channel
            .as_ref()
            .and_then(|channel| channel["reasons"].get("predicted").and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| selected.local_reasons.get("predicted").cloned())
            .unwrap_or_else(|| REASON_PREDICTED_UNAVAILABLE.to_string());
        reasons.insert("predicted".to_string(), code);
        if let Some(detail) = selected.local_details.get("predicted") {
            reason_details.insert("predicted".to_string(), detail.clone());
        }
    }
    let applied_position = selected.id.clone();
    let applied_dac = requested_dac;
    let channels_top: Vec<u16> = match requested_dac {
        Some(dac) => vec![dac],
        None => channels.clone(),
    };
    Ok(compare_response_body(
        project,
        group,
        layout,
        &channels_top,
        measured_top,
        target_top,
        predicted_top,
        reasons,
        reason_details,
        use_bundles,
        solve_job_id,
        positions_json,
        selection_json(
            requested_position,
            requested_dac,
            applied_position,
            applied_dac,
            defaulted,
            status,
            selection_reason,
        ),
    ))
}

/// 组装响应（纯读；任何缺失都进 reasons，不 500）。
fn build_compare(
    state: &DaemonState,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Result<Value, CalibrationError> {
    let params = query_params(query)?;
    reject_unknown_query(&params, &["project", "group", "job", "position_id", "dac"])?;
    let group = required_group(&params)?;
    let project = resolve_project(params.get("project").map(String::as_str))?;
    let requested_position = params.get("position_id").map(String::as_str);
    if matches!(requested_position, Some("")) {
        return Err(CalibrationError::invalid_request(
            "position_id",
            "position_id must not be empty",
        ));
    }
    let requested_dac: Option<u16> = match params.get("dac") {
        Some(raw) => Some(raw.parse::<u16>().map_err(|_| {
            CalibrationError::invalid_request(
                "dac",
                format!("dac must be a channel number in 0..=65535, got {raw:?}"),
            )
        })?),
        None => None,
    };

    let project_dir = crate::calibration::targets::project_root(state.state_dir(), &project);
    let (use_bundles, pinned, bundle_error) =
        select_pinned_bundle(&project_dir, params.get("job").map(String::as_str))?;

    let derivation = groups_from_state(state);
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let mut reason_details: BTreeMap<String, String> = BTreeMap::new();

    // 工程目录由第 1 步的测量 job 创建：不存在 = 还没测过。这是「数据还没有」而不是请求写错，
    // 所以走 200 + reasons（与其它缺失态同形），不再 404（理由见模块文档）。
    if !project_dir.is_dir() {
        reasons.insert("project".to_string(), REASON_PROJECT_MISSING.to_string());
        reason_details.insert(
            "project".to_string(),
            format!(
                "project {project:?} has no measurement results yet: {} does not exist; run the measure-only job (step 1) first",
                project_dir.display()
            ),
        );
    }

    let (layout, channels): (Option<String>, Vec<u16>) = if derivation.is_available() {
        let layout = derivation.layout.clone();
        match derivation.group(&group) {
            Some(view) => (layout, view.channels.clone()),
            None => {
                return Err(group_not_found(&project, &group, &derivation));
            }
        }
    } else {
        reasons.insert("layout".to_string(), REASON_LAYOUT_UNAVAILABLE.to_string());
        reason_details.insert(
            "layout".to_string(),
            derivation
                .reasons
                .get("groups")
                .cloned()
                .unwrap_or_else(|| "the current speaker layout could not be derived".to_string()),
        );
        (None, Vec::new())
    };

    if let Some(dac) = requested_dac {
        if !channels.is_empty() && !channels.contains(&dac) {
            return Err(CalibrationError::invalid_request(
                "dac",
                format!("channel {dac} is not in group {group:?} (group channels: {channels:?})"),
            ));
        }
    }

    // M2-04：真多测点报告，或请求了新参数（position_id/dac），走逐位置视图。
    // 旧单点工程未带新参数时，下面完全沿用旧组装路径（随后只做位置字段的加法注入）。
    let probe_root = pinned
        .as_ref()
        .map(|item| item.dir.as_path())
        .unwrap_or(project_dir.as_path());
    let probe = read_analysis_entries(probe_root);
    let probe_multipoint = matches!(&probe, Ok(data) if data.multipoint);
    let response_curve = response_curve_for_compare(state, pinned.as_ref())?;
    if probe_multipoint || requested_position.is_some() || requested_dac.is_some() {
        return build_positioned_compare(
            &project,
            &group,
            layout,
            channels,
            &project_dir,
            use_bundles,
            pinned.as_ref(),
            bundle_error.as_ref(),
            probe,
            response_curve.as_ref(),
            requested_position,
            requested_dac,
            reasons,
            reason_details,
        );
    }

    // measured / predicted 需要"组 -> DAC 通道"的映射；布局不可派生时两者都明确不可用。
    if let Some((code, detail)) = &bundle_error {
        for curve in ["measured", "target", "predicted"] {
            reasons.insert(curve.to_string(), code.clone());
            reason_details.insert(curve.to_string(), detail.clone());
        }
    }
    let (measured_value, measured_curves) = if layout.is_none() {
        reasons.insert(
            "measured".to_string(),
            REASON_LAYOUT_UNAVAILABLE.to_string(),
        );
        (None, BTreeMap::new())
    } else if bundle_error.is_some() {
        (None, BTreeMap::new())
    } else if let Some(pinned) = &pinned {
        measured_block(
            &pinned.dir,
            &channels,
            &mut reasons,
            &mut reason_details,
            response_curve.as_ref(),
        )
    } else {
        measured_block(
            &project_dir,
            &channels,
            &mut reasons,
            &mut reason_details,
            response_curve.as_ref(),
        )
    };

    let target_value = if bundle_error.is_some() {
        None
    } else if let Some(pinned) = &pinned {
        target_block_pinned(
            &project_dir,
            pinned,
            &group,
            &mut reasons,
            &mut reason_details,
        )
    } else {
        target_block(
            &project_dir,
            &project,
            &group,
            &mut reasons,
            &mut reason_details,
        )
    };

    let predicted_value = if layout.is_none() {
        reasons.insert(
            "predicted".to_string(),
            REASON_LAYOUT_UNAVAILABLE.to_string(),
        );
        None
    } else if bundle_error.is_some()
        || measured_curves.is_empty() && pinned.is_some() && reasons.contains_key("measured")
    {
        // 若 bundle 存在但 measured 不可用，下面既有函数会给出 pred_needs_measured 之外的精确原因；
        // 只在 bundle 本身缺失/无效时直接保持同码。
        if bundle_error.is_some() {
            None
        } else {
            let root = pinned
                .as_ref()
                .map(|item| item.dir.as_path())
                .unwrap_or(&project_dir);
            predicted_block(
                root,
                &group,
                &measured_curves,
                &mut reasons,
                &mut reason_details,
            )
        }
    } else if let Some(pinned) = &pinned {
        predicted_block(
            &pinned.dir,
            &group,
            &measured_curves,
            &mut reasons,
            &mut reason_details,
        )
    } else {
        predicted_block(
            &project_dir,
            &group,
            &measured_curves,
            &mut reasons,
            &mut reason_details,
        )
    };

    let available = measured_value.is_some() && target_value.is_some() && predicted_value.is_some();
    // 顶层速览：三条曲线各自的点数/频率范围（前端画图与表格先看这一层，不用自己遍历通道）。
    let summary = json!({
        "measured": measured_value.as_ref().map(curve_summary).unwrap_or(Value::Null),
        "target": target_value.as_ref().map(curve_summary).unwrap_or(Value::Null),
        "predicted": predicted_value.as_ref().map(curve_summary).unwrap_or(Value::Null),
    });
    let mut body = json!({
        "schema": COMPARE_SCHEMA,
        "project": project,
        "group": group,
        "layout": layout,
        "channels": channels,
        "available": available,
        "solve_job_id": pinned.as_ref().map(|item| item.job_id.clone()),
        "source_mode": if use_bundles { "solve_bundle" } else { "legacy_project" },
        "summary": summary,
        "curves": {
            "measured": measured_value.unwrap_or(Value::Null),
            "target": target_value.unwrap_or(Value::Null),
            "predicted": predicted_value.unwrap_or(Value::Null),
        },
        "reasons": reasons,
        "reason_details": reason_details,
        "notes": [
            "this endpoint is read-only: it never measures, solves, writes a file or touches a device",
            "measured and predicted are relative to 1 kHz on the same logarithmic grid the solver fitted against; the target curve is returned exactly as stored (its own points, no resampling)",
            "predicted is a PREDICTION (measured + solved PEQ cascade re-anchored at 1 kHz), not a measurement: there is no remeasure and no holdout here",
        ],
    });
    inject_legacy_positions(&mut body, &channels);
    Ok(body)
}

/// 旧单点响应只增不改：从已经算好的旧 measured/target/predicted 块收窄出单通道块，
/// 形成一个没有测点元数据的合成位置（null 字段 + 原因，不伪造 position_id/role/weight）。
fn inject_legacy_positions(body: &mut Value, channels: &[u16]) {
    let curves = body["curves"].clone();
    let measured_top = curves.get("measured").cloned().unwrap_or(Value::Null);
    let target_top = curves.get("target").cloned().unwrap_or(Value::Null);
    let predicted_top = curves.get("predicted").cloned().unwrap_or(Value::Null);
    let top_reasons = body["reasons"].clone();
    let mut position_channels: Vec<Value> = Vec::new();
    for channel in channels {
        let dac = u32::from(*channel);
        let measured = if measured_top.is_null() {
            None
        } else {
            narrow_channel_block(&measured_top, dac)
        };
        let target = if target_top.is_null() {
            None
        } else {
            Some(target_top.clone())
        };
        let predicted = if predicted_top.is_null() {
            None
        } else {
            narrow_channel_block(&predicted_top, dac)
        };
        let mut reasons = BTreeMap::new();
        let measured_reason = if measured.is_none() {
            let code = if measured_top.is_null() {
                top_reasons
                    .get("measured")
                    .and_then(Value::as_str)
                    .unwrap_or(REASON_MEASURED_UNAVAILABLE)
                    .to_string()
            } else {
                REASON_MEASURED_UNAVAILABLE.to_string()
            };
            reasons.insert("measured".to_string(), code.clone());
            Some(code)
        } else {
            None
        };
        let target_reason = if target.is_none() {
            let code = if target_top.is_null() {
                top_reasons
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or(REASON_TARGET_MISSING)
                    .to_string()
            } else {
                REASON_TARGET_MISSING.to_string()
            };
            reasons.insert("target".to_string(), code.clone());
            Some(code)
        } else {
            None
        };
        if predicted.is_none() {
            let code = if predicted_top.is_null() {
                top_reasons
                    .get("predicted")
                    .and_then(Value::as_str)
                    .unwrap_or(REASON_PREDICTED_UNAVAILABLE)
                    .to_string()
            } else {
                REASON_PREDICTED_UNAVAILABLE.to_string()
            };
            reasons.insert("predicted".to_string(), code.clone());
        }
        let (valid_band_value, valid_band_reason) = valid_band(
            measured.as_ref(),
            target.as_ref(),
            measured_reason.as_deref(),
            target_reason.as_deref(),
        );
        let coverage = json!({
            "measured_points": block_point_count(measured.as_ref()),
            "target_points": block_point_count(target.as_ref()),
            "predicted_points": block_point_count(predicted.as_ref()),
        });
        position_channels.push(json!({
            "channel": channel,
            "dac": dac,
            "name": format!("CH{channel}"),
            "role": Value::Null,
            "weight": Value::Null,
            "holdout": Value::Null,
            "design_included": Value::Null,
            "measured": measured.unwrap_or(Value::Null),
            "target": target.unwrap_or(Value::Null),
            "predicted": predicted.unwrap_or(Value::Null),
            "coverage": coverage,
            "valid_band": valid_band_value,
            "valid_band_reason": valid_band_reason,
            "reasons": reasons,
        }));
    }
    let positions = if position_channels.is_empty() {
        Vec::new()
    } else {
        vec![json!({
            "position_id": Value::Null,
            "label": Value::Null,
            "role": Value::Null,
            "weight": Value::Null,
            "holdout": Value::Null,
            "design_included": Value::Null,
            "reasons": { "role": "position_metadata_unavailable" },
            "channels": position_channels,
        })]
    };
    body["positions"] = json!(positions);
    body["selection"] = json!({
        "requested_position_id": Value::Null,
        "requested_dac": Value::Null,
        "applied_position_id": Value::Null,
        "applied_dac": Value::Null,
        "defaulted": !positions.is_empty(),
        "status": "legacy_single_point",
        "reason": Value::Null,
    });
}

/// 一条曲线的顶层速览（点数 / 频率范围 / 通道数；缺失字段为 null，不补值）。
fn curve_summary(block: &Value) -> Value {
    let field = |key: &str| block.get(key).cloned().unwrap_or(Value::Null);
    json!({
        "channel_count": field("channel_count"),
        "point_count": field("point_count"),
        "freq_min_hz": field("freq_min_hz"),
        "freq_max_hz": field("freq_max_hz"),
    })
}

// ---------------------------------------------------------------------------
// measured：analysis/report.json + IR -> 幅度曲线（与求解器同一口径）
// ---------------------------------------------------------------------------

/// 分析报告里一个通道的 IR 引用（对比端点只信报告里记录的 sha256）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct IrReference {
    /// 相对 analysis/ 的 IR 路径（报告里的 ir.artifact）。
    artifact: String,
    /// 分析时记录的字节 sha256。
    sha256: String,
    /// 样本数（报告里记录的 frames）。
    frames: u64,
    /// IR 采样率（Hz）。
    sample_rate_hz: u32,
}

/// 读 analysis/report.json 的通道 -> IR 引用表。
enum AnalysisReadFailure {
    /// 报告文件不存在。
    Missing,
    /// 存在但读不出来/畸形。
    Unreadable(String),
}

fn read_analysis_channels(
    project_dir: &Path,
) -> Result<BTreeMap<u32, IrReference>, AnalysisReadFailure> {
    let analysis_dir = project_dir.join(ANALYSIS_DIR);
    let report_path = analysis_dir.join(ANALYSIS_REPORT_FILE);
    if !report_path.is_file() {
        return Err(AnalysisReadFailure::Missing);
    }
    let bytes = match fs::read(&report_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(AnalysisReadFailure::Unreadable(format!(
                "cannot read {}: {error}",
                report_path.display()
            )))
        }
    };
    let report: Value = serde_json::from_slice(&bytes).map_err(|error| {
        AnalysisReadFailure::Unreadable(format!(
            "{} is not valid JSON: {error}",
            report_path.display()
        ))
    })?;
    let object = report.as_object().ok_or_else(|| {
        AnalysisReadFailure::Unreadable("analysis report is not a JSON object".to_string())
    })?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != ANALYSIS_REPORT_SCHEMA {
        return Err(AnalysisReadFailure::Unreadable(format!(
            "analysis report schema {schema:?} is not {ANALYSIS_REPORT_SCHEMA:?}"
        )));
    }
    let channels = object
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AnalysisReadFailure::Unreadable("analysis report has no channels array".to_string())
        })?;
    let mut references = BTreeMap::new();
    for (index, entry) in channels.iter().enumerate() {
        let channel = entry
            .as_object()
            .and_then(|entry| entry.get("channel"))
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].channel is not a u32"
                ))
            })?;
        let ir = entry
            .as_object()
            .and_then(|entry| entry.get("ir"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}] has no ir object"
                ))
            })?;
        let artifact = ir
            .get("artifact")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.artifact is missing"
                ))
            })?;
        let sha256 = ir
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.sha256 is not 64 hex characters"
                ))
            })?;
        let frames = ir
            .get("frames")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.frames is not a positive integer"
                ))
            })?;
        let sample_rate_hz = ir
            .get("sample_rate_hz")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.sample_rate_hz is not a positive integer"
                ))
            })?;
        if references.contains_key(&channel) {
            return Err(AnalysisReadFailure::Unreadable(format!(
                "analysis report lists channel {channel} twice"
            )));
        }
        references.insert(
            channel,
            IrReference {
                artifact: artifact.to_string(),
                sha256: sha256.to_ascii_lowercase(),
                frames,
                sample_rate_hz,
            },
        );
    }
    Ok(references)
}

// ---------------------------------------------------------------------------
// M2-04：多测点（position_id）视图的只读解析与组装
// ---------------------------------------------------------------------------

/// analysis/report.json 的一个通道条目：IR 引用 + 该采集真实声明的测点元数据。
/// 同一 DAC 可以在多个测点下各出现一次；身份是 (position_id, channel)，不能按通道合并。
#[derive(Clone, Debug)]
struct AnalysisChannelEntry {
    channel: u32,
    reference: IrReference,
    position_id: Option<String>,
    position_label: Option<String>,
    position_role: Option<String>,
    position_weight: Option<f64>,
}

#[derive(Clone, Debug)]
struct AnalysisReportEntries {
    entries: Vec<AnalysisChannelEntry>,
    /// 报告是否是多测点形状（写有顶层 positions，或任一通道带 position_* 字段）。
    multipoint: bool,
}

type ParsedPositionMetadata = (Option<String>, Option<String>, Option<String>, Option<f64>);
type PositionSummaryMetadata = (Option<String>, Option<String>, Option<f64>);

fn parse_position_metadata(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<ParsedPositionMetadata, String> {
    let position_id = match object.get("position_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => return Err(format!("{context}.position_id must be a non-empty string")),
    };
    let label = match object.get("position_label") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        _ => return Err(format!("{context}.position_label must be a string")),
    };
    let role = match object.get("position_role") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value == "design" || value == "validation" => {
            Some(value.clone())
        }
        _ => {
            return Err(format!(
                "{context}.position_role must be exactly \"design\" or \"validation\""
            ))
        }
    };
    let weight = match object.get("position_weight") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() && (0.05..=2.0).contains(&number) => Some(number),
            _ => {
                return Err(format!(
                    "{context}.position_weight must be a finite number in [0.05, 2]"
                ))
            }
        },
    };
    if position_id.is_none() && (label.is_some() || role.is_some() || weight.is_some()) {
        return Err(format!(
            "{context}: position_* metadata requires position_id"
        ));
    }
    Ok((position_id, label, role, weight))
}

/// 解析多测点分析报告。与旧单点解析器的区别：重复的 channel 只有在同一 position_id 下
/// 才判畸形；不同位置下同一个 DAC 是合法且必须分别保留的事实。
fn read_analysis_entries(project_dir: &Path) -> Result<AnalysisReportEntries, AnalysisReadFailure> {
    let analysis_dir = project_dir.join(ANALYSIS_DIR);
    let report_path = analysis_dir.join(ANALYSIS_REPORT_FILE);
    if !report_path.is_file() {
        return Err(AnalysisReadFailure::Missing);
    }
    let bytes = match fs::read(&report_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(AnalysisReadFailure::Unreadable(format!(
                "cannot read {}: {error}",
                report_path.display()
            )))
        }
    };
    let report: Value = serde_json::from_slice(&bytes).map_err(|error| {
        AnalysisReadFailure::Unreadable(format!(
            "{} is not valid JSON: {error}",
            report_path.display()
        ))
    })?;
    let object = report.as_object().ok_or_else(|| {
        AnalysisReadFailure::Unreadable("analysis report is not a JSON object".to_string())
    })?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != ANALYSIS_REPORT_SCHEMA {
        return Err(AnalysisReadFailure::Unreadable(format!(
            "analysis report schema {schema:?} is not {ANALYSIS_REPORT_SCHEMA:?}"
        )));
    }
    // 可选：顶层 positions 摘要作为通道条目缺元数据时的真实来源（analysis.rs 写同名事实）。
    let mut summary_meta: BTreeMap<Option<String>, PositionSummaryMetadata> = BTreeMap::new();
    if let Some(summary) = object.get("positions") {
        let summary = summary.as_array().ok_or_else(|| {
            AnalysisReadFailure::Unreadable("analysis report positions is not an array".to_string())
        })?;
        for (index, entry) in summary.iter().enumerate() {
            let entry = entry.as_object().ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report positions[{index}] is not an object"
                ))
            })?;
            let (id, label, role, weight) =
                parse_position_metadata(entry, &format!("analysis report positions[{index}]"))
                    .map_err(AnalysisReadFailure::Unreadable)?;
            summary_meta.insert(id, (label, role, weight));
        }
    }
    let channels = object
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AnalysisReadFailure::Unreadable("analysis report has no channels array".to_string())
        })?;
    let mut entries = Vec::with_capacity(channels.len());
    let mut identities: Vec<(Option<String>, u32)> = Vec::new();
    for (index, entry) in channels.iter().enumerate() {
        let entry = entry.as_object().ok_or_else(|| {
            AnalysisReadFailure::Unreadable(format!(
                "analysis report channels[{index}] is not an object"
            ))
        })?;
        let channel = entry
            .get("channel")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].channel is not a u32"
                ))
            })?;
        let ir = entry.get("ir").and_then(Value::as_object).ok_or_else(|| {
            AnalysisReadFailure::Unreadable(format!(
                "analysis report channels[{index}] has no ir object"
            ))
        })?;
        let artifact = ir
            .get("artifact")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.artifact is missing"
                ))
            })?;
        let sha256 = ir
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.sha256 is not 64 hex characters"
                ))
            })?;
        let frames = ir
            .get("frames")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.frames is not a positive integer"
                ))
            })?;
        let sample_rate_hz = ir
            .get("sample_rate_hz")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                AnalysisReadFailure::Unreadable(format!(
                    "analysis report channels[{index}].ir.sample_rate_hz is not a positive integer"
                ))
            })?;
        let (id, mut label, mut role, mut weight) =
            parse_position_metadata(entry, &format!("analysis report channels[{index}]"))
                .map_err(AnalysisReadFailure::Unreadable)?;
        if let Some((fallback_label, fallback_role, fallback_weight)) =
            summary_meta.get(&id).cloned()
        {
            if label.is_none() {
                label = fallback_label;
            }
            if role.is_none() {
                role = fallback_role;
            }
            if weight.is_none() {
                weight = fallback_weight;
            }
        }
        let identity = (id.clone(), channel);
        if identities.contains(&identity) {
            return Err(AnalysisReadFailure::Unreadable(format!(
                "analysis report lists channel {channel} twice at position {id:?}"
            )));
        }
        identities.push(identity);
        entries.push(AnalysisChannelEntry {
            channel,
            reference: IrReference {
                artifact: artifact.to_string(),
                sha256: sha256.to_ascii_lowercase(),
                frames,
                sample_rate_hz,
            },
            position_id: id,
            position_label: label,
            position_role: role,
            position_weight: weight,
        });
    }
    let multipoint = object.contains_key("positions")
        || entries.iter().any(|entry| {
            entry.position_id.is_some()
                || entry.position_label.is_some()
                || entry.position_role.is_some()
                || entry.position_weight.is_some()
        });
    Ok(AnalysisReportEntries {
        entries,
        multipoint,
    })
}

/// 某个测点下按组内通道重建 measured；与旧 measured_block 同口径，但输入是该位置的
/// 通道条目（不按 dac 覆盖），并且保留逐通道失败原因供 positions[].channels[].reasons 使用。
struct PositionMeasured {
    block: Option<Value>,
    curves: BTreeMap<u32, MeasuredCurve>,
    channel_reasons: BTreeMap<u32, (&'static str, String)>,
}

fn measured_for_position(
    root: &Path,
    entries: &[AnalysisChannelEntry],
    group_channels: &[u16],
    reasons: &mut BTreeMap<String, String>,
    details: &mut BTreeMap<String, String>,
    response_curve: Option<&MicResponseCurve>,
) -> PositionMeasured {
    let analysis_dir = root.join(ANALYSIS_DIR);
    let by_channel: BTreeMap<u32, &AnalysisChannelEntry> =
        entries.iter().map(|entry| (entry.channel, entry)).collect();
    let mut per_channel: Vec<Value> = Vec::new();
    let mut raw: BTreeMap<u32, MeasuredCurve> = BTreeMap::new();
    let mut failures: Vec<(u16, &'static str, String)> = Vec::new();
    let mut channel_reasons: BTreeMap<u32, (&'static str, String)> = BTreeMap::new();
    let mut missing_channels: Vec<u16> = Vec::new();
    for channel in group_channels {
        let dac = u32::from(*channel);
        let Some(entry) = by_channel.get(&dac).copied() else {
            missing_channels.push(*channel);
            continue;
        };
        let reference = &entry.reference;
        let path = match safe_join_inside(&analysis_dir, &reference.artifact) {
            Ok(path) => path,
            Err(reason) => {
                channel_reasons.insert(dac, (REASON_IR_UNTRUSTWORTHY, reason.clone()));
                failures.push((*channel, REASON_IR_UNTRUSTWORTHY, reason));
                continue;
            }
        };
        if !path.is_file() {
            let detail = format!("the analysis IR {} does not exist", path.display());
            channel_reasons.insert(dac, (REASON_IR_MISSING, detail.clone()));
            failures.push((*channel, REASON_IR_MISSING, detail));
            continue;
        }
        let samples = match read_ir_f32le(&path, &reference.sha256) {
            Ok(samples) => samples,
            Err(error) => {
                let detail = format!("{}: {}", path.display(), error.message());
                channel_reasons.insert(dac, (REASON_IR_UNTRUSTWORTHY, detail.clone()));
                failures.push((*channel, REASON_IR_UNTRUSTWORTHY, detail));
                continue;
            }
        };
        let curve = match measured_curve_with_correction(
            &samples,
            reference.sample_rate_hz,
            response_curve,
        ) {
            Ok(curve) => curve,
            Err(error) => {
                let detail = format!("channel {channel}: {}", error.message());
                channel_reasons.insert(dac, (REASON_MEASURED_UNAVAILABLE, detail.clone()));
                failures.push((*channel, REASON_MEASURED_UNAVAILABLE, detail));
                continue;
            }
        };
        let relative_artifact = relative_artifact(ANALYSIS_DIR, &reference.artifact);
        let points: Vec<Value> = curve
            .grid
            .iter()
            .zip(curve.values_db.iter())
            .map(|(hz, db)| json!({ "hz": hz, "db": db }))
            .collect();
        per_channel.push(json!({
            "dac": *channel,
            "point_count": curve.grid.len(),
            "freq_min_hz": curve.grid.first().copied(),
            "freq_max_hz": curve.grid.last().copied(),
            "sample_rate_hz": reference.sample_rate_hz,
            "response_sha256": curve.sha256,
            "ir": {
                "artifact": relative_artifact,
                "sha256": reference.sha256,
                "frames": reference.frames,
                "sample_rate_hz": reference.sample_rate_hz,
            },
            "points": points,
        }));
        raw.insert(dac, curve);
    }
    if per_channel.is_empty() {
        let (code, detail) = dominant_failure(&failures, &missing_channels, group_channels.len());
        reasons.insert("measured".to_string(), code.to_string());
        details.insert("measured".to_string(), detail.clone());
        return PositionMeasured {
            block: None,
            curves: raw,
            channel_reasons,
        };
    }
    let point_count = per_channel
        .iter()
        .filter_map(|value| value.get("point_count").and_then(Value::as_u64))
        .max()
        .unwrap_or(0);
    let freq_min = raw
        .values()
        .filter_map(|curve| curve.grid.first().copied())
        .fold(f64::INFINITY, f64::min);
    let freq_max = raw
        .values()
        .filter_map(|curve| curve.grid.last().copied())
        .fold(f64::NEG_INFINITY, f64::max);
    let sample_rate_hz = per_channel
        .first()
        .and_then(|value| value.get("sample_rate_hz").and_then(Value::as_u64));
    let block = json!({
        "source": "analysis/ir",
        "unit": "dB re 1 kHz",
        "channel_count": per_channel.len(),
        "point_count": point_count,
        "freq_min_hz": finite_or_null(freq_min),
        "freq_max_hz": finite_or_null(freq_max),
        "sample_rate_hz": sample_rate_hz,
        "missing_channels": missing_channels,
        "channels": per_channel,
    });
    PositionMeasured {
        block: Some(block),
        curves: raw,
        channel_reasons,
    }
}

/// 从旧同形的 measured/predicted 块里收窄到一个通道；仅改聚合元数据，不重算/补点。
fn narrow_channel_block(block: &Value, dac: u32) -> Option<Value> {
    let channels = block.get("channels")?.as_array()?;
    let channel = channels
        .iter()
        .find(|channel| channel.get("dac").and_then(Value::as_u64) == Some(u64::from(dac)))?;
    let mut narrowed = block.clone();
    let object = narrowed.as_object_mut()?;
    object.insert("channel_count".to_string(), json!(1));
    for key in [
        "point_count",
        "freq_min_hz",
        "freq_max_hz",
        "sample_rate_hz",
    ] {
        if let Some(value) = channel.get(key) {
            object.insert(key.to_string(), value.clone());
        }
    }
    object.insert("channels".to_string(), json!([channel]));
    if object.contains_key("missing_channels") {
        object.insert("missing_channels".to_string(), json!([]));
    }
    Some(narrowed)
}

fn block_point_count(block: Option<&Value>) -> Value {
    block
        .and_then(|block| block.get("point_count"))
        .and_then(Value::as_u64)
        .map(|value| json!(value))
        .unwrap_or(Value::Null)
}

fn block_frequency_range(block: &Value) -> Option<(f64, f64)> {
    let low = block.get("freq_min_hz")?.as_f64()?;
    let high = block.get("freq_max_hz")?.as_f64()?;
    if low.is_finite() && high.is_finite() && low <= high {
        Some((low, high))
    } else {
        None
    }
}

/// 有效频段 = 该通道真实 measured 曲线与真实 target 曲线频点的交集范围；
/// 任一缺失/无交集都返回 null + 原因，不按 20 Hz–20 kHz 或 PEQ/采样率编造上限。
fn valid_band(
    measured: Option<&Value>,
    target: Option<&Value>,
    measured_reason: Option<&str>,
    target_reason: Option<&str>,
) -> (Value, Option<String>) {
    let Some(measured) = measured else {
        return (
            Value::Null,
            Some(
                measured_reason
                    .unwrap_or("measured_unavailable")
                    .to_string(),
            ),
        );
    };
    let Some(target) = target else {
        return (
            Value::Null,
            Some(target_reason.unwrap_or(REASON_TARGET_MISSING).to_string()),
        );
    };
    let (Some(measured_range), Some(target_range)) = (
        block_frequency_range(measured),
        block_frequency_range(target),
    ) else {
        return (Value::Null, Some("frequency_range_unavailable".to_string()));
    };
    let low = measured_range.0.max(target_range.0);
    let high = measured_range.1.min(target_range.1);
    if low > high {
        return (Value::Null, Some("no_overlap".to_string()));
    }
    (
        json!({
            "low_hz": low,
            "high_hz": high,
            "source": "measured_intersect_target",
        }),
        None,
    )
}

/// measured 段：每通道一条曲线 + 元数据；一个都算不出来时整段 null + reason 码。
fn measured_block(
    project_dir: &Path,
    channels: &[u16],
    reasons: &mut BTreeMap<String, String>,
    details: &mut BTreeMap<String, String>,
    response_curve: Option<&MicResponseCurve>,
) -> (Option<Value>, BTreeMap<u32, MeasuredCurve>) {
    let measurement_index = project_dir
        .join(PROJECT_MEASUREMENT_DIR)
        .join(PROJECT_MEASUREMENT_INDEX);
    let has_measurement = measurement_index.is_file();
    let references = match read_analysis_channels(project_dir) {
        Ok(references) => references,
        Err(AnalysisReadFailure::Missing) => {
            let (code, detail) = if has_measurement {
                (
                    REASON_ANALYSIS_MISSING,
                    format!(
                        "the project has a measurement index but no analysis report ({}); the analysis runs inside the solve step (step 3)",
                        project_dir.join(ANALYSIS_DIR).join(ANALYSIS_REPORT_FILE).display()
                    ),
                )
            } else {
                (
                    REASON_MEASUREMENT_MISSING,
                    format!(
                        "the project has no measurement index at {}: run the measure-only job (step 1) first",
                        measurement_index.display()
                    ),
                )
            };
            reasons.insert("measured".to_string(), code.to_string());
            details.insert("measured".to_string(), detail);
            return (None, BTreeMap::new());
        }
        Err(AnalysisReadFailure::Unreadable(reason)) => {
            reasons.insert(
                "measured".to_string(),
                REASON_ANALYSIS_UNREADABLE.to_string(),
            );
            details.insert("measured".to_string(), reason);
            return (None, BTreeMap::new());
        }
    };

    let analysis_dir = project_dir.join(ANALYSIS_DIR);
    let mut per_channel: Vec<Value> = Vec::new();
    let mut raw: BTreeMap<u32, MeasuredCurve> = BTreeMap::new();
    let mut failures: Vec<(u16, &'static str, String)> = Vec::new();
    let mut missing_channels: Vec<u16> = Vec::new();
    for channel in channels {
        let dac = u32::from(*channel);
        let Some(reference) = references.get(&dac) else {
            missing_channels.push(*channel);
            continue;
        };
        let path = match safe_join_inside(&analysis_dir, &reference.artifact) {
            Ok(path) => path,
            Err(reason) => {
                failures.push((*channel, REASON_IR_UNTRUSTWORTHY, reason));
                continue;
            }
        };
        if !path.is_file() {
            failures.push((
                *channel,
                REASON_IR_MISSING,
                format!("the analysis IR {} does not exist", path.display()),
            ));
            continue;
        }
        let samples = match read_ir_f32le(&path, &reference.sha256) {
            Ok(samples) => samples,
            Err(error) => {
                failures.push((
                    *channel,
                    REASON_IR_UNTRUSTWORTHY,
                    format!("{}: {}", path.display(), error.message()),
                ));
                continue;
            }
        };
        let curve = match measured_curve_with_correction(
            &samples,
            reference.sample_rate_hz,
            response_curve,
        ) {
            Ok(curve) => curve,
            Err(error) => {
                failures.push((
                    *channel,
                    REASON_MEASURED_UNAVAILABLE,
                    format!("channel {channel}: {}", error.message()),
                ));
                continue;
            }
        };
        let points: Vec<Value> = curve
            .grid
            .iter()
            .zip(curve.values_db.iter())
            .map(|(hz, db)| json!({ "hz": hz, "db": db }))
            .collect();
        per_channel.push(json!({
            "dac": *channel,
            "point_count": curve.grid.len(),
            "freq_min_hz": curve.grid.first().copied(),
            "freq_max_hz": curve.grid.last().copied(),
            "sample_rate_hz": reference.sample_rate_hz,
            "response_sha256": curve.sha256,
            "ir": {
                "artifact": relative_artifact(ANALYSIS_DIR, &reference.artifact),
                "sha256": reference.sha256,
                "frames": reference.frames,
                "sample_rate_hz": reference.sample_rate_hz,
            },
            "points": points,
        }));
        raw.insert(dac, curve);
    }

    if per_channel.is_empty() {
        let (code, detail) = dominant_failure(&failures, &missing_channels, channels.len());
        reasons.insert("measured".to_string(), code.to_string());
        details.insert("measured".to_string(), detail);
        return (None, raw);
    }

    let point_count = per_channel
        .iter()
        .filter_map(|value| value.get("point_count").and_then(Value::as_u64))
        .max()
        .unwrap_or(0);
    let freq_min = raw
        .values()
        .filter_map(|curve| curve.grid.first().copied())
        .fold(f64::INFINITY, f64::min);
    let freq_max = raw
        .values()
        .filter_map(|curve| curve.grid.last().copied())
        .fold(f64::NEG_INFINITY, f64::max);
    let sample_rate_hz = per_channel
        .first()
        .and_then(|value| value.get("sample_rate_hz").and_then(Value::as_u64));
    let block = json!({
        "source": "analysis/ir",
        "unit": "dB re 1 kHz",
        "channel_count": per_channel.len(),
        "point_count": point_count,
        "freq_min_hz": finite_or_null(freq_min),
        "freq_max_hz": finite_or_null(freq_max),
        "sample_rate_hz": sample_rate_hz,
        "missing_channels": missing_channels,
        "channels": per_channel,
    });
    (Some(block), raw)
}

/// 一个通道都没算出来时，reason 码取"最能解释问题"的那个（顺序固定，便于前端稳定映射）。
fn dominant_failure(
    failures: &[(u16, &'static str, String)],
    missing_channels: &[u16],
    group_channels: usize,
) -> (&'static str, String) {
    for code in [
        REASON_IR_UNTRUSTWORTHY,
        REASON_MEASURED_UNAVAILABLE,
        REASON_IR_MISSING,
    ] {
        if let Some((channel, _, detail)) = failures.iter().find(|(_, found, _)| *found == code) {
            return (code, format!("channel {channel}: {detail}"));
        }
    }
    if !missing_channels.is_empty() {
        return (
            REASON_MEASURED_UNAVAILABLE,
            format!(
                "none of the group channels {missing_channels:?} appears in the analysis report (the measurement covered other channels); the group has {group_channels} channel(s)"
            ),
        );
    }
    (
        REASON_MEASURED_UNAVAILABLE,
        "the analysis report lists no channel of this group".to_string(),
    )
}

// ---------------------------------------------------------------------------
// target：该组当前版本曲线，原样返回点集
// ---------------------------------------------------------------------------

/// target 段：该组当前版本（superseded_by = null）里 created_at 最新的那条。
fn target_block(
    project_dir: &Path,
    project: &str,
    group: &str,
    reasons: &mut BTreeMap<String, String>,
    details: &mut BTreeMap<String, String>,
) -> Option<Value> {
    let dir = project_dir.join(TARGETS_DIR);
    let (curves, unreadable) = read_target_curves(&dir);
    let mut candidates: Vec<&TargetCurveFile> = curves
        .iter()
        .filter(|curve| curve.content.group == group && curve.superseded_by.is_none())
        .collect();
    if candidates.is_empty() {
        let (code, detail) = if unreadable.is_empty() {
            (
                REASON_TARGET_MISSING,
                format!(
                    "no current target curve for group {group:?} in project {project:?} ({}); create one in step 2",
                    dir.display()
                ),
            )
        } else {
            (
                REASON_TARGET_UNREADABLE,
                format!(
                    "no usable current target curve for group {group:?}: {}",
                    unreadable.join("; ")
                ),
            )
        };
        reasons.insert("target".to_string(), code.to_string());
        details.insert("target".to_string(), detail);
        return None;
    }
    candidates.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    let file = candidates[0];
    let content = &file.content;
    let points: Vec<Value> = content
        .points
        .iter()
        .map(|point| json!({ "hz": point.hz, "db": point.db }))
        .collect();
    let freq_min = content.points.first().map(|point| point.hz);
    let freq_max = content.points.last().map(|point| point.hz);
    Some(json!({
        "source": format!("projects/{project}/targets/{}.json", file.id),
        "curve_id": file.id,
        "sha256": file.sha256,
        "points_sha256": content.points_sha256,
        "created_at": file.created_at,
        "updated_at": file.updated_at,
        "superseded_by": file.superseded_by,
        "layout": content.layout,
        "group": content.group,
        "name": content.name,
        "note": content.note,
        "interpolation": content.interpolation,
        "edge_policy": content.edge_policy,
        "normalization": content.normalization,
        "reference_gain_db": content.reference_gain_db,
        "curtains": content.curtains,
        "point_count": points.len(),
        "freq_min_hz": freq_min,
        "freq_max_hz": freq_max,
        "family": content.family,
        "curve_source": content.source,
        "points": points,
    }))
}

/// 读 targets/ 下所有曲线文件；不可信文件不参与选择，原因收集起来（不静默修复）。
fn read_target_curves(dir: &Path) -> (Vec<TargetCurveFile>, Vec<String>) {
    let mut curves = Vec::new();
    let mut unreadable = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (curves, unreadable),
        Err(error) => {
            unreadable.push(format!("cannot read {}: {error}", dir.display()));
            return (curves, unreadable);
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    paths.sort();
    for path in paths {
        match read_curve_file(&path) {
            Ok(file) => curves.push(file),
            Err(CurveReadError::NotFound) => {}
            Err(CurveReadError::Corrupt(reason)) => unreadable.push(reason),
        }
    }
    (curves, unreadable)
}

// ---------------------------------------------------------------------------
// predicted：solution.json 的 PEQ 系数 -> 修正曲线 -> 叠到 measured 上
// ---------------------------------------------------------------------------

/// solution 里一个通道的 PEQ 级联（已解析成 b/a 三元组）。
struct SolutionChannel {
    dac: u32,
    bands: Vec<([f64; 3], [f64; 3])>,
    fit: Value,
}

/// 读 solution.json 里属于该组的通道（畸形即 Unreadable，不猜系数）。
fn read_solution_channels(
    project_dir: &Path,
    group: &str,
) -> Result<(Vec<SolutionChannel>, Value), SolutionFailure> {
    let path = project_dir.join(SOLUTION_DIR).join(SOLUTION_FILE);
    if !path.is_file() {
        return Err(SolutionFailure::Missing);
    }
    let bytes = fs::read(&path).map_err(|error| {
        SolutionFailure::Unreadable(format!("cannot read {}: {error}", path.display()))
    })?;
    let solution: Value = serde_json::from_slice(&bytes).map_err(|error| {
        SolutionFailure::Unreadable(format!("{} is not valid JSON: {error}", path.display()))
    })?;
    let object = solution.as_object().ok_or_else(|| {
        SolutionFailure::Unreadable("solution.json is not a JSON object".to_string())
    })?;
    let schema = object.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != SOLUTION_SCHEMA {
        return Err(SolutionFailure::Unreadable(format!(
            "solution.json schema {schema:?} is not {SOLUTION_SCHEMA:?}"
        )));
    }
    let channels = object
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            SolutionFailure::Unreadable("solution.json has no channels array".to_string())
        })?;
    let mut parsed = Vec::new();
    for (index, entry) in channels.iter().enumerate() {
        let entry = entry.as_object().ok_or_else(|| {
            SolutionFailure::Unreadable(format!("solution.json channels[{index}] is not an object"))
        })?;
        let channel_group = entry.get("group").and_then(Value::as_str).unwrap_or("");
        if channel_group != group {
            continue;
        }
        let dac = entry
            .get("dac")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| {
                SolutionFailure::Unreadable(format!(
                    "solution.json channels[{index}].dac is not a u32"
                ))
            })?;
        let bands = entry
            .get("peq")
            .and_then(Value::as_object)
            .and_then(|peq| peq.get("bands"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                SolutionFailure::Unreadable(format!(
                    "solution.json channels[{index}].peq.bands is not an array"
                ))
            })?;
        let mut coefficients = Vec::with_capacity(bands.len());
        for band in bands {
            coefficients.push(parse_band_coefficients(band).ok_or_else(|| {
                SolutionFailure::Unreadable(format!(
                    "solution.json channels[{index}] has a PEQ band without finite b[3]/a[3] coefficients"
                ))
            })?);
        }
        let fit = entry.get("fit").cloned().unwrap_or(Value::Null);
        parsed.push(SolutionChannel {
            dac,
            bands: coefficients,
            fit,
        });
    }
    let solution_meta = json!({
        "path": format!("{SOLUTION_DIR}/{SOLUTION_FILE}"),
        "sha256": sha256_hex(&bytes),
        "plan_sha256": object
            .get("plan")
            .and_then(|plan| plan.get("sha256"))
            .and_then(Value::as_str),
        "plan_graph_id": object
            .get("plan")
            .and_then(|plan| plan.get("graph_id"))
            .and_then(Value::as_str),
        "plan_sample_rate_hz": object
            .get("plan")
            .and_then(|plan| plan.get("sample_rate_hz"))
            .and_then(Value::as_u64),
        "verdict": object
            .get("verdict")
            .and_then(|verdict| verdict.get("status"))
            .and_then(Value::as_str),
    });
    Ok((parsed, solution_meta))
}

enum SolutionFailure {
    Missing,
    Unreadable(String),
}

fn parse_band_coefficients(band: &Value) -> Option<([f64; 3], [f64; 3])> {
    let object = band.as_object()?;
    let mut b = [0.0f64; 3];
    let mut a = [0.0f64; 3];
    for (index, slot) in b.iter_mut().enumerate() {
        let value = object.get("b")?.as_array()?.get(index)?.as_f64()?;
        if !value.is_finite() {
            return None;
        }
        *slot = value;
    }
    for (index, slot) in a.iter_mut().enumerate() {
        let value = object.get("a")?.as_array()?.get(index)?.as_f64()?;
        if !value.is_finite() {
            return None;
        }
        *slot = value;
    }
    if a[0] == 0.0 {
        return None;
    }
    Some((b, a))
}

/// 单只 biquad 在 freq_hz 处的幅度（dB）。
///
/// 差分方程 y[n] = b0*x[n] + b1*x[n-1] + b2*x[n-2] - a1*y[n-1] - a2*y[n-2]（a0 = 1），
/// 稳态频响 = (b0 + b1*z^-1 + b2*z^-2) / (a0 + a1*z^-1 + a2*z^-2)，z = e^{j*2*pi*f/fs}。
fn biquad_magnitude_db(
    b: &[f64; 3],
    a: &[f64; 3],
    freq_hz: f64,
    sample_rate_hz: f64,
) -> Option<f64> {
    if !freq_hz.is_finite()
        || freq_hz <= 0.0
        || !sample_rate_hz.is_finite()
        || sample_rate_hz <= 0.0
    {
        return None;
    }
    let omega = 2.0 * std::f64::consts::PI * freq_hz / sample_rate_hz;
    let (sin1, cos1) = omega.sin_cos();
    let (sin2, cos2) = (2.0 * omega).sin_cos();
    let numerator_re = b[0] + b[1] * cos1 + b[2] * cos2;
    let numerator_im = -(b[1] * sin1 + b[2] * sin2);
    let denominator_re = a[0] + a[1] * cos1 + a[2] * cos2;
    let denominator_im = -(a[1] * sin1 + a[2] * sin2);
    let numerator = (numerator_re * numerator_re + numerator_im * numerator_im).sqrt();
    let denominator = (denominator_re * denominator_re + denominator_im * denominator_im).sqrt();
    if !numerator.is_finite() || !denominator.is_finite() || denominator <= 0.0 {
        return None;
    }
    let magnitude = 20.0 * (numerator / denominator).log10();
    magnitude.is_finite().then_some(magnitude)
}

/// 拟合统计摘要（只搬 solution 里已经存在的字段，缺失 null，不重算）。
fn fit_summary(fit: &Value) -> Value {
    let field = |key: &str| fit.get(key).cloned().unwrap_or(Value::Null);
    json!({
        "modal_residual_after_p": field("modal_residual_after_p"),
        "trim_db": field("trim_db"),
        "headroom_db": field("headroom_db"),
        "headroom_pass": field("headroom_pass"),
    })
}

/// 级联幅度：所有 band 的 dB 相加（串联滤波器幅度相乘 = dB 相加）。
fn cascade_magnitude_db(
    bands: &[([f64; 3], [f64; 3])],
    freq_hz: f64,
    sample_rate_hz: f64,
) -> Option<f64> {
    let mut total = 0.0f64;
    for (b, a) in bands {
        total += biquad_magnitude_db(b, a, freq_hz, sample_rate_hz)?;
    }
    total.is_finite().then_some(total)
}

/// predicted 段：measured + PEQ 级联（两边都锚在 1 kHz）。
fn predicted_block(
    project_dir: &Path,
    group: &str,
    measured: &BTreeMap<u32, MeasuredCurve>,
    reasons: &mut BTreeMap<String, String>,
    details: &mut BTreeMap<String, String>,
) -> Option<Value> {
    let (solution_channels, solution_meta) = match read_solution_channels(project_dir, group) {
        Ok(parsed) => parsed,
        Err(SolutionFailure::Missing) => {
            reasons.insert("predicted".to_string(), REASON_SOLUTION_MISSING.to_string());
            details.insert(
                "predicted".to_string(),
                format!(
                    "the project has no {SOLUTION_DIR}/{SOLUTION_FILE}: run the solve job (step 3) first"
                ),
            );
            return None;
        }
        Err(SolutionFailure::Unreadable(reason)) => {
            reasons.insert(
                "predicted".to_string(),
                REASON_SOLUTION_UNREADABLE.to_string(),
            );
            details.insert("predicted".to_string(), reason);
            return None;
        }
    };
    if solution_channels.is_empty() {
        reasons.insert(
            "predicted".to_string(),
            REASON_SOLUTION_GROUP_MISSING.to_string(),
        );
        details.insert(
            "predicted".to_string(),
            format!("solution.json has no channel in group {group:?} (the solve job did not process this group)"),
        );
        return None;
    }
    if measured.is_empty() {
        reasons.insert(
            "predicted".to_string(),
            REASON_PREDICTED_NEEDS_MEASURED.to_string(),
        );
        details.insert(
            "predicted".to_string(),
            "a prediction is measured response + PEQ cascade, so it needs the measured curve; measure and solve first"
                .to_string(),
        );
        return None;
    }

    let Some(sample_rate_hz) = solution_meta
        .get("plan_sample_rate_hz")
        .and_then(Value::as_u64)
        .map(|rate| rate as f64)
    else {
        reasons.insert(
            "predicted".to_string(),
            REASON_SOLUTION_UNREADABLE.to_string(),
        );
        details.insert(
            "predicted".to_string(),
            "solution.json records no plan.sample_rate_hz, so the PEQ response cannot be evaluated (the coefficient math needs a sample rate)".to_string(),
        );
        return None;
    };
    let mut per_channel: Vec<Value> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for channel in &solution_channels {
        let Some(curve) = measured.get(&channel.dac) else {
            failures.push(format!(
                "channel {} has a solved PEQ but no measured curve",
                channel.dac
            ));
            continue;
        };
        let Some(anchor) =
            cascade_magnitude_db(&channel.bands, PREDICTED_ANCHOR_HZ, sample_rate_hz)
        else {
            failures.push(format!(
                "channel {} has a PEQ cascade that is not finite at the anchor frequency",
                channel.dac
            ));
            continue;
        };
        let mut points: Vec<Value> = Vec::with_capacity(curve.grid.len());
        let mut finite = true;
        for (freq_hz, measured_db) in curve.grid.iter().zip(curve.values_db.iter()) {
            let Some(filters_db) = cascade_magnitude_db(&channel.bands, *freq_hz, sample_rate_hz)
            else {
                finite = false;
                break;
            };
            let predicted_db = measured_db + filters_db - anchor;
            if !predicted_db.is_finite() {
                finite = false;
                break;
            }
            points.push(json!({ "hz": freq_hz, "db": predicted_db }));
        }
        if !finite {
            failures.push(format!(
                "channel {} has a predicted curve that is not finite on the measured grid",
                channel.dac
            ));
            continue;
        }
        per_channel.push(json!({
            "dac": channel.dac,
            "point_count": points.len(),
            "freq_min_hz": curve.grid.first().copied(),
            "freq_max_hz": curve.grid.last().copied(),
            "sample_rate_hz": sample_rate_hz as u64,
            "peq_band_count": channel.bands.len(),
            "fit": fit_summary(&channel.fit),
            "points": points,
        }));
    }
    if per_channel.is_empty() {
        reasons.insert(
            "predicted".to_string(),
            REASON_PREDICTED_UNAVAILABLE.to_string(),
        );
        details.insert(
            "predicted".to_string(),
            if failures.is_empty() {
                "the solved PEQ could not be evaluated into a predicted curve".to_string()
            } else {
                failures.join("; ")
            },
        );
        return None;
    }

    let point_count = per_channel
        .iter()
        .filter_map(|value| value.get("point_count").and_then(Value::as_u64))
        .max()
        .unwrap_or(0);
    let freq_min = per_channel
        .iter()
        .filter_map(|value| value.get("freq_min_hz").and_then(Value::as_f64))
        .fold(f64::INFINITY, f64::min);
    let freq_max = per_channel
        .iter()
        .filter_map(|value| value.get("freq_max_hz").and_then(Value::as_f64))
        .fold(f64::NEG_INFINITY, f64::max);
    Some(json!({
        "source": format!("{SOLUTION_DIR}/{SOLUTION_FILE} + {ANALYSIS_DIR}/{ANALYSIS_IR_SUBDIR}"),
        "basis": "predicted(f) = measured(f) + peq(f) - peq(1 kHz): the measured response plus the solved PEQ cascade, both re-anchored at 1 kHz",
        "analysis_kind": "peq_prediction_from_measured",
        "post_apply_remeasurement": false,
        "includes_unmodeled_processing": false,
        "label": "基于测量的 PEQ 预测（未包含未建模处理）",
        "anchor_hz": PREDICTED_ANCHOR_HZ,
        "group": group,
        "channel_count": per_channel.len(),
        "point_count": point_count,
        "freq_min_hz": finite_or_null(freq_min),
        "freq_max_hz": finite_or_null(freq_max),
        "solution": solution_meta,
        "channels": per_channel,
    }))
}

// ---------------------------------------------------------------------------
// 请求辅助
// ---------------------------------------------------------------------------

fn query_params(
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Result<HashMap<String, String>, CalibrationError> {
    match query {
        Ok(Query(params)) => Ok(params),
        Err(error) => Err(CalibrationError::invalid_request(
            "<query>",
            error.body_text(),
        )),
    }
}

fn reject_unknown_query(
    params: &HashMap<String, String>,
    allowed: &[&str],
) -> Result<(), CalibrationError> {
    for key in params.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CalibrationError::invalid_request(
                key,
                format!(
                    "unknown query parameter {key:?}: allowed parameters are {}",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// group 必填非空；格式不在本端点猜含义（语义检查交给派生布局：不在布局里即 404）。
fn required_group(params: &HashMap<String, String>) -> Result<String, CalibrationError> {
    match params.get("group") {
        None => Err(CalibrationError::invalid_request(
            "group",
            "missing required query parameter 'group': the comparison is per group (for example front or all)",
        )),
        Some(value) if value.trim().is_empty() => Err(CalibrationError::invalid_request(
            "group",
            "query parameter 'group' must not be empty",
        )),
        Some(value) => Ok(value.clone()),
    }
}

fn resolve_project(value: Option<&str>) -> Result<String, CalibrationError> {
    let inputs = MeasureJobInputs {
        project: value.map(str::to_string),
        ..MeasureJobInputs::default()
    };
    let default_project = default_project_from_env();
    resolve_project_id(&inputs, &default_project)
        .map_err(|(field, reason)| CalibrationError::invalid_request(&field, reason))
}

fn group_not_found(project: &str, group: &str, derivation: &GroupsDerivation) -> CalibrationError {
    let derived: Vec<&str> = derivation.groups.iter().map(|view| view.id).collect();
    CalibrationError::new(
        StatusCode::NOT_FOUND,
        E_COMPARE_GROUP_NOT_FOUND,
        format!(
            "group {group:?} does not exist in the current speaker layout {:?} of project {project:?}; derived groups are {}",
            derivation.layout.clone().unwrap_or_default(),
            derived.join(", ")
        ),
    )
    .with_detail("project", json!(project))
    .with_detail("group", json!(group))
    .with_detail("groups", json!(derived))
}

/// 把报告里的相对路径安全拼到根目录上（拒绝绝对路径/.. 前缀/盘符）。
fn safe_join_inside(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return Err(format!("artifact {relative:?} must be relative"));
    }
    let mut joined = root.to_path_buf();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "artifact {relative:?} contains a non-normal component"
                ))
            }
        }
    }
    Ok(joined)
}

/// 报告里相对 analysis/ 的 artifact（ir/ch0.f32）拼成展示用工程相对路径（analysis/ir/ch0.f32）。
fn relative_artifact(dir: &str, artifact: &str) -> String {
    format!("{dir}/{artifact}")
}

fn finite_or_null(value: f64) -> Value {
    if value.is_finite() {
        json!(value)
    } else {
        Value::Null
    }
}

// ---------------------------------------------------------------------------
// 单元测试（纯函数；REST 端到端在 tests/calibration_compare.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use khaen_host::EngineConfig;

    use super::*;
    use crate::auth::AuthConfig;
    use crate::calibration::targets::{BoostBlock, CoverageBlock, CurveContent, CurvePoint};

    #[test]
    fn biquad_pure_gain_matches_the_arithmetic() {
        // b = [2, 0, 0], a = [1, 0, 0]：全频带 x2 = +6.0206 dB，与频率无关。
        let b = [2.0, 0.0, 0.0];
        let a = [1.0, 0.0, 0.0];
        for hz in [20.0, 100.0, 1_000.0, 10_000.0] {
            let db = biquad_magnitude_db(&b, &a, hz, 48_000.0).expect("finite");
            assert!(
                (db - 20.0 * 2.0f64.log10()).abs() < 1e-9,
                "{hz} Hz -> {db} dB"
            );
        }
        let cascade = cascade_magnitude_db(&[(b, a), (b, a)], 1_000.0, 48_000.0).expect("finite");
        assert!((cascade - 40.0 * 2.0f64.log10()).abs() < 1e-9, "{cascade}");
    }

    #[test]
    fn a_peaking_biquad_peaks_at_its_center_and_is_flat_far_away() {
        // RBJ peaking EQ：G = +6 dB @ 100 Hz, Q = 1, fs = 48 kHz。
        let gain_db = 6.0f64;
        let amp = 10f64.powf(gain_db / 40.0);
        let omega = 2.0 * std::f64::consts::PI * 100.0 / 48_000.0;
        let alpha = omega.sin() / (2.0 * 1.0);
        let a0 = 1.0 + alpha / amp;
        let b = [1.0 + alpha * amp, -2.0 * omega.cos(), 1.0 - alpha * amp].map(|value| value / a0);
        let a = [1.0, (-2.0 * omega.cos()) / a0, (1.0 - alpha / amp) / a0];
        let at_peak = biquad_magnitude_db(&b, &a, 100.0, 48_000.0).expect("finite");
        assert!((at_peak - gain_db).abs() < 0.05, "peak {at_peak} dB");
        let far = biquad_magnitude_db(&b, &a, 10_000.0, 48_000.0).expect("finite");
        assert!(far.abs() < 0.05, "10 kHz {far} dB");
    }

    #[test]
    fn malformed_coefficients_are_rejected_instead_of_guessed() {
        assert!(parse_band_coefficients(&json!({"b": [1, 0], "a": [1, 0, 0]})).is_none());
        assert!(parse_band_coefficients(&json!({"b": [1, 0, 0], "a": [0, 0, 0]})).is_none());
        assert!(parse_band_coefficients(&json!({"b": ["1", 0, 0], "a": [1, 0, 0]})).is_none());
        assert!(parse_band_coefficients(&json!("nope")).is_none());
        assert!(
            parse_band_coefficients(&json!({"b": [1.0, 0.0, 0.0], "a": [1.0, 0.0, 0.0]})).is_some()
        );
    }

    /// 预测口径：measured + peq(f) - peq(1 kHz)。纯增益滤波器的锚点等于同一增益，
    /// 所以叠加后 predicted 与 measured 逐点相同（锚定不引入假的斜率）。
    #[test]
    fn predicted_curve_is_anchored_at_1khz() {
        let measured = MeasuredCurve {
            grid: vec![20.0, 100.0, 1_000.0, 10_000.0],
            values_db: vec![1.0, -2.0, 0.0, 3.0],
            sha256: "a".repeat(64),
        };
        let bands = [([2.0, 0.0, 0.0], [1.0, 0.0, 0.0])];
        let anchor = cascade_magnitude_db(&bands, PREDICTED_ANCHOR_HZ, 48_000.0).expect("anchor");
        for (freq_hz, measured_db) in measured.grid.iter().zip(measured.values_db.iter()) {
            let filters = cascade_magnitude_db(&bands, *freq_hz, 48_000.0).expect("finite");
            let predicted = measured_db + filters - anchor;
            assert!(
                (predicted - measured_db).abs() < 1e-9,
                "{freq_hz} Hz: predicted {predicted} vs measured {measured_db}"
            );
        }
    }

    fn curve_content(group: &str, created: &str) -> CurveContent {
        let points = vec![
            CurvePoint { hz: 20.0, db: 0.0 },
            CurvePoint {
                hz: 1_000.0,
                db: 0.0,
            },
            CurvePoint {
                hz: 20_000.0,
                db: 0.0,
            },
        ];
        CurveContent {
            layout: "2.0".to_string(),
            group: group.to_string(),
            name: Some(created.to_string()),
            note: None,
            point_count: points.len(),
            points,
            interpolation: "log_frequency_linear".to_string(),
            edge_policy: "hold".to_string(),
            normalization: "ref_1k".to_string(),
            normalization_offset_db: 0.0,
            reference_gain_db: 0.0,
            applied_offset_db: 0.0,
            coverage: CoverageBlock {
                min_hz: 20.0,
                max_hz: 20_000.0,
                covers_20_20k: true,
                at_20hz: Some(0.0),
                at_20khz: Some(0.0),
            },
            boost: BoostBlock {
                computed_db: 0.0,
                warning: false,
            },
            max_boost_db: 6.0,
            curtains: None,
            points_sha256: "c".repeat(64),
            family: "magnitude_only".to_string(),
            source: "user".to_string(),
            base_id: None,
        }
    }

    #[test]
    fn the_current_curve_for_a_group_is_the_newest_unsuperseded_one() {
        let older = TargetCurveFile {
            schema: "khaen-calibration-target-curve/v1".to_string(),
            id: "1".repeat(64),
            sha256: "1".repeat(64),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
            superseded_by: None,
            content: curve_content("front", "older"),
        };
        let newest = TargetCurveFile {
            schema: "khaen-calibration-target-curve/v1".to_string(),
            id: "2".repeat(64),
            sha256: "2".repeat(64),
            created_at: "2026-12-13T00:00:00Z".to_string(),
            updated_at: "2026-12-13T00:00:00Z".to_string(),
            superseded_by: None,
            content: curve_content("front", "newest"),
        };
        let replaced = TargetCurveFile {
            schema: "khaen-calibration-target-curve/v1".to_string(),
            id: "3".repeat(64),
            sha256: "3".repeat(64),
            created_at: "2026-12-20T00:00:00Z".to_string(),
            updated_at: "2026-12-20T00:00:00Z".to_string(),
            superseded_by: Some("2".repeat(64)),
            content: curve_content("front", "replaced"),
        };
        let other_group = TargetCurveFile {
            schema: "khaen-calibration-target-curve/v1".to_string(),
            id: "4".repeat(64),
            sha256: "4".repeat(64),
            created_at: "2026-12-21T00:00:00Z".to_string(),
            updated_at: "2026-12-21T00:00:00Z".to_string(),
            superseded_by: None,
            content: curve_content("sub", "other"),
        };
        let mut candidates: Vec<&TargetCurveFile> = [&older, &newest, &replaced, &other_group]
            .into_iter()
            .filter(|curve| curve.content.group == "front" && curve.superseded_by.is_none())
            .collect();
        candidates.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].content.name.as_deref(), Some("newest"));
    }

    #[test]
    fn query_parameters_are_validated_with_stable_reasons() {
        let mut params = HashMap::new();
        assert_eq!(
            required_group(&params).expect_err("missing group").code(),
            crate::calibration::service::code::INVALID_REQUEST
        );
        params.insert("group".to_string(), "  ".to_string());
        assert_eq!(
            required_group(&params).expect_err("blank group").code(),
            crate::calibration::service::code::INVALID_REQUEST
        );
        params.insert("group".to_string(), "front".to_string());
        assert_eq!(required_group(&params).expect("group"), "front");
        assert!(reject_unknown_query(&params, &["project", "group"]).is_ok());
        params.insert("layout".to_string(), "2.0".to_string());
        let error = reject_unknown_query(&params, &["project", "group"]).expect_err("unknown");
        assert_eq!(
            error.details().get("field").and_then(Value::as_str),
            Some("layout")
        );
    }

    #[test]
    fn reason_and_error_codes_are_stable_and_distinct() {
        let reasons = [
            REASON_PROJECT_MISSING,
            REASON_LAYOUT_UNAVAILABLE,
            REASON_MEASUREMENT_MISSING,
            REASON_ANALYSIS_MISSING,
            REASON_ANALYSIS_UNREADABLE,
            REASON_IR_MISSING,
            REASON_IR_UNTRUSTWORTHY,
            REASON_MEASURED_UNAVAILABLE,
            REASON_TARGET_MISSING,
            REASON_TARGET_UNREADABLE,
            REASON_SOLUTION_MISSING,
            REASON_SOLUTION_UNREADABLE,
            REASON_SOLUTION_GROUP_MISSING,
            REASON_PREDICTED_UNAVAILABLE,
            REASON_PREDICTED_NEEDS_MEASURED,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for code in reasons {
            assert!(!code.is_empty());
            assert!(seen.insert(code), "duplicate reason code {code}");
        }
        assert_eq!(COMPARE_SCHEMA, "khaen-calibration-compare/v1");
        assert_ne!(E_COMPARE_PROJECT_NOT_FOUND, E_COMPARE_GROUP_NOT_FOUND);
        assert_eq!(PREDICTED_ANCHOR_HZ, 1_000.0);
        // T379：「工程没测过」的原因码逐字钉住（daemon / 前端 / docs 三处按字符串对齐）。
        assert_eq!(REASON_PROJECT_MISSING, "project_missing");
        // 历史 404 错误码与原因码不是同一层的东西：它不该出现在任何 reasons 里。
        assert!(!reasons.contains(&E_COMPARE_PROJECT_NOT_FOUND));
    }

    #[test]
    fn artifact_paths_cannot_escape_the_analysis_directory() {
        let root = Path::new("root");
        assert!(safe_join_inside(root, "ir/ch0.f32").is_ok());
        assert!(safe_join_inside(root, "../escape").is_err());
        assert!(safe_join_inside(root, "/abs").is_err());
        assert_eq!(
            relative_artifact(ANALYSIS_DIR, "ir/ch0.f32"),
            "analysis/ir/ch0.f32"
        );
    }

    // -----------------------------------------------------------------------
    // 端点行为：「工程还没测过」是 200 + reasons（T379），以及"有数据的老路径"回归
    // -----------------------------------------------------------------------

    /// 测试用临时状态目录（Drop 时递归删除）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-t379-{}-{tag}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 一个布局固定成 2.0（L/R）的 daemon 状态：组派生给 all + front（channels = [0, 1]）。
    ///
    /// 只写 audio-profile.json（与集成测试同一份形状）：布局可派生，才能区分
    /// "工程缺数据"（本任务）与"布局不可派生"（另一条独立原因码）。
    fn compare_state(state_dir: &Path) -> Arc<DaemonState> {
        let profile = json!({
            "schema": "khaen-audio-profile/v1",
            "device": { "channels": 2 },
            "outputs": [
                { "dac": 0, "enabled": true, "role": "L" },
                { "dac": 1, "enabled": true, "role": "R" },
            ],
        });
        fs::write(
            state_dir.join("audio-profile.json"),
            serde_json::to_vec_pretty(&profile).expect("profile json"),
        )
        .expect("write audio profile");
        let state = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 2,
                output_channels: 2,
            },
            AuthConfig::for_tests(state_dir),
        )
        .expect("daemon state");
        Arc::new(state)
    }

    /// 走真实 handler（拿状态码 + JSON body），等价于一次 GET。
    async fn compare_response(
        state: &Arc<DaemonState>,
        params: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut query: HashMap<String, String> = HashMap::new();
        for (key, value) in params {
            query.insert((*key).to_string(), (*value).to_string());
        }
        let response = get_compare(State(Arc::clone(state)), Ok(Query(query))).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("response body");
        let body = serde_json::from_slice(&bytes).expect("response json");
        (status, body)
    }

    /// 在工程目录里造一份「测量 + 分析」产物（analysis/report.json + analysis/ir/ch0.f32）。
    ///
    /// 只写对比端点真正读的字段（schema + channels[].ir），不跑整条分析管线：这个单测验的是
    /// "工程已有数据时走改造前的老路径"，分析算法本身由 analysis.rs 的单测与集成测试负责。
    fn seed_measured_analysis(state_dir: &Path, project: &str) {
        let project_dir = crate::calibration::targets::project_root(state_dir, project);
        let analysis_dir = project_dir.join(ANALYSIS_DIR);
        let ir_dir = analysis_dir.join(ANALYSIS_IR_SUBDIR);
        fs::create_dir_all(&ir_dir).expect("analysis ir dir");
        // 单位冲激 IR：频谱平，measured_curve 的锚点与各频点都是 0 dB（有限、可算）。
        let mut samples = vec![0.0f32; 4_096];
        samples[0] = 1.0;
        let ir_bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        fs::write(ir_dir.join("ch0.f32"), &ir_bytes).expect("analysis IR");
        let report = json!({
            "schema": ANALYSIS_REPORT_SCHEMA,
            "channels": [{
                "channel": 0,
                "ir": {
                    "artifact": "ir/ch0.f32",
                    "sha256": sha256_hex(&ir_bytes),
                    "frames": samples.len(),
                    "sample_rate_hz": 48_000,
                },
            }],
        });
        fs::write(
            analysis_dir.join(ANALYSIS_REPORT_FILE),
            serde_json::to_vec_pretty(&report).expect("report json"),
        )
        .expect("analysis report");
    }

    /// ① 没测过的工程（工程目录根本不存在）：200 + available:false + project_missing。
    ///
    /// 改造前这里是 404 E_COMPARE_PROJECT_NOT_FOUND：前端只能当"请求失败"记一条 console error，
    /// 且与"端点不存在"无法区分（见模块文档「为什么不是 404」）。
    #[tokio::test]
    async fn an_unmeasured_project_is_missing_data_not_a_404() {
        let dir = TempDir::new("unmeasured-project");
        let state = compare_state(dir.path());

        let (status, body) =
            compare_response(&state, &[("project", "never-measured"), ("group", "front")]).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], json!(true), "{body}");
        assert_eq!(body["available"], json!(false), "{body}");
        assert_eq!(body["project"], json!("never-measured"), "{body}");
        // 稳定原因码（逐字钉住：前端与文档按字符串匹配）。
        assert_eq!(
            body["reasons"]["project"],
            json!("project_missing"),
            "{body}"
        );
        assert_eq!(
            body["reasons"]["project"],
            json!(REASON_PROJECT_MISSING),
            "{body}"
        );
        // 人读细节必须说清「还没有测量结果 + 先做第 1 步」。
        let detail = body["reason_details"]["project"]
            .as_str()
            .expect("project reason detail");
        assert!(detail.contains("never-measured"), "{detail}");
        assert!(detail.contains("measurement results yet"), "{detail}");
        assert!(detail.contains("step 1"), "{detail}");
        // 加法而不是顶替：三条曲线各自的缺失原因照旧给（前端按 curve 逐个展示原因）。
        assert_eq!(
            body["reasons"]["measured"],
            json!(REASON_MEASUREMENT_MISSING),
            "{body}"
        );
        assert_eq!(
            body["reasons"]["target"],
            json!(REASON_TARGET_MISSING),
            "{body}"
        );
        assert_eq!(
            body["reasons"]["predicted"],
            json!(REASON_SOLUTION_MISSING),
            "{body}"
        );
        assert_eq!(body["curves"]["measured"], Value::Null, "{body}");
        assert_eq!(body["curves"]["target"], Value::Null, "{body}");
        assert_eq!(body["curves"]["predicted"], Value::Null, "{body}");
        // 布局与组仍是派生的真值：工程缺失不改变"这个布局里 front 是哪些通道"。
        assert_eq!(body["layout"], json!("2.0"), "{body}");
        assert_eq!(body["channels"], json!([0, 1]), "{body}");
        // 不再是错误体：没有 error 段（这正是"前端不再记 404"的判据）。
        assert!(body.get("error").is_none(), "{body}");
    }

    /// ② 已有实测数据的工程：响应与改造前**完全一致**（没有新增 project 键，measured 照旧给）。
    ///
    /// 这是回归测试：新增的 "工程缺失" 分支只该在工程目录不存在时触发。
    #[tokio::test]
    async fn a_project_with_measured_data_keeps_the_previous_response_shape() {
        let dir = TempDir::new("measured-project");
        let state = compare_state(dir.path());
        seed_measured_analysis(dir.path(), "demo");

        let (status, body) =
            compare_response(&state, &[("project", "demo"), ("group", "front")]).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["schema"], json!(COMPARE_SCHEMA), "{body}");
        assert_eq!(body["project"], json!("demo"), "{body}");
        assert_eq!(body["group"], json!("front"), "{body}");
        // 回归点 1：工程目录存在 -> 新分支不触发，reasons 的键集与今天逐字相同（BTreeMap 有序）。
        assert!(body["reasons"].get("project").is_none(), "{body}");
        let reason_keys: Vec<&str> = body["reasons"]
            .as_object()
            .expect("reasons object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(reason_keys, ["predicted", "target"], "{body}");
        assert_eq!(
            body["reasons"]["target"],
            json!(REASON_TARGET_MISSING),
            "{body}"
        );
        assert_eq!(
            body["reasons"]["predicted"],
            json!(REASON_SOLUTION_MISSING),
            "{body}"
        );
        // 回归点 2：measured 照旧从 analysis/ir 给真实曲线（有一个通道就够，不补另一个）。
        let measured = &body["curves"]["measured"];
        assert_eq!(measured["source"], json!("analysis/ir"), "{body}");
        assert_eq!(measured["unit"], json!("dB re 1 kHz"), "{body}");
        assert_eq!(measured["channel_count"], json!(1), "{body}");
        assert_eq!(measured["channels"][0]["dac"], json!(0), "{body}");
        assert!(
            measured["point_count"].as_u64().unwrap_or(0) > 100,
            "{body}"
        );
        // 组里 ch1 没有产物：如实列进 missing_channels（不补点、不插值）。
        assert_eq!(measured["missing_channels"], json!([1]), "{body}");
        assert_eq!(body["curves"]["target"], Value::Null, "{body}");
        assert_eq!(body["curves"]["predicted"], Value::Null, "{body}");
        assert_eq!(body["available"], json!(false), "{body}");
    }
}
