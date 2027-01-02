//! `GET /api/calibration/measurement/positions?project=<id>`：已保存测量位置的只读视图。
//!
//! # 背景与选择
//!
//! WebUI 刷新后只能看到当前 job 的报告，而工程已保存的测量索引在
//! `projects/<id>/measurement/measurement.json`。这个端点让前端随时能列出工程里已保存的测点。
//!
//! - 为什么不让前端继续读 job report：job 会轮转/过期，不是工程级真源；
//!   `measurement.json` 才是持久来源。
//! - 为什么不暴露文件路径或新增缓存/写接口：工程目录在 daemon 状态目录下，浏览器不应拿任意
//!   路径；新增缓存文件会制造第二份真源，刷新后仍要读盘。
//! - 选择：daemon 复用 [`parse_measurement_index`] 校验后，按 `position_id` 分组返回 JSON。
//! - 备选（否）：把畸形/缺失索引当 200 空列表——会静默吞掉坏数据，违背「不冒充成功」。
//!
//! 代价/边界：只反映已持久化索引的元数据，不做求解合法性判断；混合（部分带 `position_id`、
//! 部分不带）索引也如实返回两部分，求解阶段仍会拒绝混合索引。同一 `position_id` 的各条采集
//! 应写一致的元数据；本端点按索引顺序取每个字段的首个非 null 值，不合并冲突、不写回、不编造默认值。
//!
//! 违背信号：端点写盘/触发求解/碰设备；绕过 [`is_valid_project_id`] 直接拼路径；把缺失元数据
//! 编成默认值；把缺失/畸形索引伪装成 200 空列表；绕过 `api::routes()` 独立注册路由。
//!
//! # 响应（200）
//!
//! ```json
//! {
//!   "ok": true,
//!   "schema": "khaen-calibration-measure-positions/v1",
//!   "project": "demo",
//!   "mode": "legacy" | "multipoint",
//!   "positions": [{
//!     "position_id": "front",
//!     "label": "Front" | null,
//!     "role": "design" | "validation" | null,
//!     "weight": 1.0 | null,
//!     "channels": [0, 1],
//!     "capture_count": 2
//!   }],
//!   "unpositioned_channels": [2]
//! }
//! ```
//!
//! - `mode = "legacy"`：所有采集都没有 `position_id`（`positions = []`，
//!   `unpositioned_channels` 列出全部去重通道）；`mode = "multipoint"`：至少一条采集带
//!   `position_id`（正常应全部带；混合索引也如实列出已定位与未定位通道）。
//! - `positions` 按 `position_id` 字节序升序；每个位置的 `channels` 升序去重；`capture_count`
//!   是该 `position_id` 的采集条数。`label`/`role`/`weight` 原样反映索引中**已存储**的可选
//!   元数据，未存储为 `null`（不编造）：求解时 `role = null` 等效 `"design"`、`weight = null`
//!   等效 `1.0`；`label = null` 表示未存标签，UI 可显示未指定或 `position_id`。
//! - `unpositioned_channels` 是未带 `position_id` 的采集通道，升序去重。
//!
//! # 状态码与错误体
//!
//! 全部沿用既有 `{"error":{"code","message","details":{}}}` 形状：
//!
//! - `400 invalid_request`：缺少/空白/非法 `project`（[`is_valid_project_id`]）、未知 query 参数；
//! - `404 E_MEASURE_POSITIONS_PROJECT_NOT_FOUND`：`projects/<id>/` 不存在；
//! - `404 E_MEASURE_POSITIONS_NOT_FOUND`：工程存在但 `measurement/measurement.json` 不存在；
//! - `422 E_ANALYSIS_MEASUREMENT`：JSON 解析失败 / [`parse_measurement_index`] 校验失败 /
//!   索引里的 `project` 与请求的工程不一致（复用分析侧稳定码，坏数据不静默修正）；
//! - `500 internal_error`：其它读取文件错误。
//!
//! 路由注册在 [`crate::calibration::api::routes`]，因此落在 `/api` 既有鉴权中间件之后。
//! 全部逻辑只读 `measurement.json` 与内存，不写文件、不碰设备状态。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::calibration::analysis::{
    parse_measurement_index, MeasurementIndex, E_ANALYSIS_MEASUREMENT,
};
use crate::calibration::measure_job::{
    is_valid_position_id, is_valid_position_label, is_valid_position_role,
    is_valid_position_weight, is_valid_project_id, PROJECT_MEASUREMENT_DIR,
    PROJECT_MEASUREMENT_INDEX,
};
use crate::calibration::service::{code, CalibrationError};
use crate::calibration::store::write_atomic;
use crate::calibration::targets::project_root;
use crate::DaemonState;

/// 响应 schema 常量。
pub const MEASURE_POSITIONS_SCHEMA: &str = "khaen-calibration-measure-positions/v1";

/// 工程目录不存在（404）。
pub const E_MEASURE_POSITIONS_PROJECT_NOT_FOUND: &str = "E_MEASURE_POSITIONS_PROJECT_NOT_FOUND";
/// 工程存在但没有已保存的测量索引（404）。
pub const E_MEASURE_POSITIONS_NOT_FOUND: &str = "E_MEASURE_POSITIONS_NOT_FOUND";
/// 索引存在但没有指定 position_id 的已保存采集（404）。
pub const E_MEASURE_POSITIONS_POSITION_NOT_FOUND: &str = "E_MEASURE_POSITIONS_POSITION_NOT_FOUND";
/// 删除会清空索引全部采集时拒绝（409；不写盘、不删文件）。
pub const E_MEASURE_POSITIONS_LAST_CAPTURES: &str = "E_MEASURE_POSITIONS_LAST_CAPTURES";
/// 更新测点元数据会使已保存布局计划失效（如没有 design 测点）时拒绝（409；不写盘）。
pub const E_MEASURE_POSITIONS_LAYOUT_CONFLICT: &str = "E_MEASURE_POSITIONS_LAYOUT_CONFLICT";

/// 一个测点的汇总（仅来自索引里已持久化的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct PositionSummary {
    /// 测点 id。
    pub position_id: String,
    /// 索引中存储的显示标签；未存储为 None。
    pub label: Option<String>,
    /// 索引中存储的角色；未存储为 None（求解时默认 design）。
    pub role: Option<String>,
    /// 索引中存储的权重；未存储为 None（求解时默认 1.0）。
    pub weight: Option<f64>,
    /// 该测点覆盖的去重通道（升序）。
    pub channels: Vec<u32>,
    /// 该测点的采集条数。
    pub capture_count: usize,
}

/// 解析后索引的只读列表视图。
#[derive(Debug, Clone, PartialEq)]
pub struct PositionsListing {
    /// 索引里的工程 id。
    pub project: String,
    /// `legacy`（全部未定位）或 `multipoint`（至少一条已定位）。
    pub mode: &'static str,
    /// 已定位测点（按 position_id 升序）。
    pub positions: Vec<PositionSummary>,
    /// 未定位采集的通道（升序去重）。
    pub unpositioned_channels: Vec<u32>,
}

#[derive(Default)]
struct PositionAccumulator {
    label: Option<String>,
    role: Option<String>,
    weight: Option<f64>,
    channels: BTreeSet<u32>,
    capture_count: usize,
}

/// 纯函数：把已解析的测量索引汇总成位置列表（不读盘、不写盘）。
///
/// - 带 `position_id` 的采集按 id 分组（`BTreeMap`，结果按 id 字节序升序）；
/// - 每组 `channels` 用 `BTreeSet` 去重升序，`capture_count` 按采集条数累计；
/// - `label`/`role`/`weight` 取该组在索引顺序中的首个非 null 值（原样，不补默认值）；
/// - 未带 `position_id` 的采集进入 `unpositioned_channels`（升序去重）；
/// - 没有任何已定位采集时 `mode = "legacy"`，否则 `mode = "multipoint"`（混合索引如实列出两部分）。
pub fn summarize_positions(index: &MeasurementIndex) -> PositionsListing {
    let mut grouped: BTreeMap<String, PositionAccumulator> = BTreeMap::new();
    let mut unpositioned: BTreeSet<u32> = BTreeSet::new();
    for capture in &index.captures {
        let Some(position_id) = capture.position_id.as_deref() else {
            unpositioned.insert(capture.channel);
            continue;
        };
        let entry = grouped.entry(position_id.to_string()).or_default();
        entry.capture_count += 1;
        entry.channels.insert(capture.channel);
        if entry.label.is_none() {
            entry.label = capture.position_label.clone();
        }
        if entry.role.is_none() {
            entry.role = capture.position_role.clone();
        }
        if entry.weight.is_none() {
            entry.weight = capture.position_weight;
        }
    }
    let mode = if grouped.is_empty() {
        "legacy"
    } else {
        "multipoint"
    };
    let positions = grouped
        .into_iter()
        .map(|(position_id, entry)| PositionSummary {
            position_id,
            label: entry.label,
            role: entry.role,
            weight: entry.weight,
            channels: entry.channels.into_iter().collect(),
            capture_count: entry.capture_count,
        })
        .collect();
    PositionsListing {
        project: index.project.clone(),
        mode,
        positions,
        unpositioned_channels: unpositioned.into_iter().collect(),
    }
}

/// 纯函数：把已解析索引构造成响应 JSON（不含 handler 追加的 `ok: true`）。
pub fn build_positions_body(index: &MeasurementIndex) -> Value {
    let listing = summarize_positions(index);
    let positions: Vec<Value> = listing
        .positions
        .iter()
        .map(|position| {
            json!({
                "position_id": position.position_id,
                "label": position.label,
                "role": position.role,
                "weight": position.weight,
                "channels": position.channels,
                "capture_count": position.capture_count,
            })
        })
        .collect();
    json!({
        "schema": MEASURE_POSITIONS_SCHEMA,
        "project": listing.project,
        "mode": listing.mode,
        "positions": positions,
        "unpositioned_channels": listing.unpositioned_channels,
    })
}

/// 测点布局计划 schema（写入 `projects/<id>/measurement/layout-plan.json`）。
pub const LAYOUT_PLAN_SCHEMA: &str = "khaen-measurement-layout/v1";
/// 测点布局文件名（与 measurement.json 同目录，同一工程真源）。
pub const LAYOUT_PLAN_FILE: &str = "layout-plan.json";
/// PUT 布局请求体上限。
pub const MAX_LAYOUT_BODY_BYTES: usize = 64 * 1024;
/// 单个布局最大测点数。
pub const MAX_LAYOUT_POSITIONS: usize = 64;

/// 严格校验并规范化一份测点布局（纯函数，不读盘）。
///
/// 规则：
/// - 至少 1 个测点、至多 [`MAX_LAYOUT_POSITIONS`] 个；position_id 唯一且合法；
/// - 角色只能 design/validation，缺省 design；权重缺省 1.0，须在合法范围；
/// - 至少一个 design（只有 validation 的计划没有可拟合点，拒绝）；
/// - validation/holdout 可选；没有 design-only 强制第二点；
/// - 同一物理点（`physical_point_id`，缺省 = position_id）只能声明一次：
///   同一物理麦复测同一点只能作为重测，不得冒充独立的 validation 位置。
pub fn validate_layout_plan(payload: &Value) -> Result<Value, CalibrationError> {
    let object = payload.as_object().ok_or_else(|| {
        CalibrationError::invalid_request("<body>", "layout body must be a JSON object")
    })?;
    for key in object.keys() {
        if !matches!(key.as_str(), "schema" | "layout_id" | "positions") {
            return Err(CalibrationError::invalid_request(
                key,
                format!(
                    "unknown layout field {key:?}: allowed fields are schema, layout_id, positions"
                ),
            ));
        }
    }
    match object.get("schema") {
        Some(Value::String(schema)) if schema == LAYOUT_PLAN_SCHEMA => {}
        Some(Value::String(schema)) => {
            return Err(CalibrationError::invalid_request(
                "schema",
                format!("layout schema must be {LAYOUT_PLAN_SCHEMA:?}, got {schema:?}"),
            ))
        }
        _ => {
            return Err(CalibrationError::invalid_request(
                "schema",
                format!("layout schema is required and must be {LAYOUT_PLAN_SCHEMA:?}"),
            ))
        }
    }
    let layout_id = match object.get("layout_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if is_valid_position_id(text) => Some(text.clone()),
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "layout_id",
                "layout_id must be 1..=64 ASCII [A-Za-z0-9_-]",
            ))
        }
    };
    let positions = object
        .get("positions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CalibrationError::invalid_request("positions", "positions must be a non-empty array")
        })?;
    if positions.is_empty() || positions.len() > MAX_LAYOUT_POSITIONS {
        return Err(CalibrationError::invalid_request(
            "positions",
            format!("positions must contain 1..={MAX_LAYOUT_POSITIONS} entries"),
        ));
    }
    let mut seen_ids = BTreeSet::new();
    let mut seen_physical = BTreeSet::new();
    let mut design_count = 0usize;
    let mut validation_count = 0usize;
    let mut normalized = Vec::with_capacity(positions.len());
    for (index, item) in positions.iter().enumerate() {
        let entry = item.as_object().ok_or_else(|| {
            CalibrationError::invalid_request(
                format!("positions[{index}]"),
                "each layout position must be a JSON object",
            )
        })?;
        for key in entry.keys() {
            if !matches!(
                key.as_str(),
                "position_id" | "label" | "role" | "weight" | "physical_point_id"
            ) {
                return Err(CalibrationError::invalid_request(
                    format!("positions[{index}].{key}"),
                    format!("unknown layout position field {key:?}"),
                ));
            }
        }
        let position_id = entry
            .get("position_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CalibrationError::invalid_request(
                    format!("positions[{index}].position_id"),
                    "position_id is required and must be a string",
                )
            })?;
        if !is_valid_position_id(position_id) {
            return Err(CalibrationError::invalid_request(
                format!("positions[{index}].position_id"),
                format!("position_id must be 1..=64 ASCII [A-Za-z0-9_-], got {position_id:?}"),
            ));
        }
        if !seen_ids.insert(position_id.to_string()) {
            return Err(CalibrationError::invalid_request(
                format!("positions[{index}].position_id"),
                format!("duplicate position_id {position_id:?} in layout"),
            ));
        }
        let label = match entry.get("label") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if is_valid_position_label(text) => {
                Some(text.trim().to_string())
            }
            Some(_) => {
                return Err(CalibrationError::invalid_request(
                    format!("positions[{index}].label"),
                    "label must be a non-empty string of at most 128 characters",
                ))
            }
        };
        let role = match entry.get("role") {
            None | Some(Value::Null) => "design",
            Some(Value::String(text)) if is_valid_position_role(text) => text.as_str(),
            Some(_) => {
                return Err(CalibrationError::invalid_request(
                    format!("positions[{index}].role"),
                    "role must be \"design\" or \"validation\"",
                ))
            }
        };
        let weight = match entry.get("weight") {
            None | Some(Value::Null) => 1.0,
            Some(Value::Number(number)) => match number.as_f64() {
                Some(value) if is_valid_position_weight(value) => value,
                _ => {
                    return Err(CalibrationError::invalid_request(
                        format!("positions[{index}].weight"),
                        "weight must be a finite number in [0.05, 2.0]",
                    ))
                }
            },
            Some(_) => {
                return Err(CalibrationError::invalid_request(
                    format!("positions[{index}].weight"),
                    "weight must be a finite number in [0.05, 2.0]",
                ))
            }
        };
        let physical_point_id = match entry.get("physical_point_id") {
            None | Some(Value::Null) => position_id,
            Some(Value::String(text)) if is_valid_position_id(text) => text.as_str(),
            Some(_) => {
                return Err(CalibrationError::invalid_request(
                    format!("positions[{index}].physical_point_id"),
                    "physical_point_id must be 1..=64 ASCII [A-Za-z0-9_-]",
                ))
            }
        };
        if !seen_physical.insert(physical_point_id.to_string()) {
            return Err(CalibrationError::invalid_request(
                format!("positions[{index}].physical_point_id"),
                format!(
                    "physical point {physical_point_id:?} is declared more than once: remeasuring the same physical point is a retake, not a new or validation position"
                ),
            ));
        }
        match role {
            "design" => design_count += 1,
            _ => validation_count += 1,
        }
        let mut normalized_entry = serde_json::Map::new();
        normalized_entry.insert("position_id".to_string(), json!(position_id));
        normalized_entry.insert(
            "label".to_string(),
            label.map(Value::String).unwrap_or(Value::Null),
        );
        normalized_entry.insert("role".to_string(), json!(role));
        normalized_entry.insert("weight".to_string(), json!(weight));
        normalized_entry.insert("physical_point_id".to_string(), json!(physical_point_id));
        normalized.push(Value::Object(normalized_entry));
    }
    if design_count == 0 {
        return Err(CalibrationError::invalid_request(
            "positions",
            "layout must contain at least one design position (validation/holdout alone cannot be fitted)",
        ));
    }
    let layout_id = layout_id.unwrap_or_else(|| {
        if design_count == 1 && validation_count == 0 {
            "single".to_string()
        } else {
            "multi".to_string()
        }
    });
    Ok(json!({
        "schema": LAYOUT_PLAN_SCHEMA,
        "layout_id": layout_id,
        "positions": normalized,
    }))
}

/// 若布局计划包含同一 position_id，返回移除该项后的计划副本（未校验）；
/// 未包含该 position_id 时返回 None（布局计划保持不动）。
fn remove_layout_plan_position(plan: &Value, position_id: &str) -> Option<Value> {
    let mut updated = plan.clone();
    let positions = updated.get_mut("positions")?.as_array_mut()?;
    let before = positions.len();
    positions.retain(|entry| entry.get("position_id").and_then(Value::as_str) != Some(position_id));
    if positions.len() == before {
        None
    } else {
        Some(updated)
    }
}

/// 若布局计划包含同一 position_id，返回同口径更新 label/role/weight 后的计划副本（未校验）；
/// 未包含该 position_id 时返回 None（布局计划保持不动）。
fn patch_layout_plan_position(
    plan: &Value,
    position_id: &str,
    label_patch: &Option<Option<String>>,
    role_patch: &Option<Option<String>>,
    weight_patch: &Option<Option<f64>>,
) -> Option<Value> {
    let mut updated = plan.clone();
    let positions = updated.get_mut("positions")?.as_array_mut()?;
    let mut matched = false;
    for entry in positions {
        let Some(entry_object) = entry.as_object_mut() else {
            continue;
        };
        if entry_object.get("position_id").and_then(Value::as_str) != Some(position_id) {
            continue;
        }
        matched = true;
        if let Some(label) = label_patch {
            match label {
                Some(value) => {
                    entry_object.insert("label".to_string(), json!(value));
                }
                None => {
                    entry_object.remove("label");
                }
            }
        }
        if let Some(role) = role_patch {
            match role {
                Some(value) => {
                    entry_object.insert("role".to_string(), json!(value));
                }
                None => {
                    entry_object.remove("role");
                }
            }
        }
        if let Some(weight) = weight_patch {
            match weight {
                Some(value) => {
                    entry_object.insert("weight".to_string(), json!(value));
                }
                None => {
                    entry_object.remove("weight");
                }
            }
        }
    }
    if matched {
        Some(updated)
    } else {
        None
    }
}

/// 比较已保存测点视图与已保存布局计划，列出元数据漂移（label/role/weight）或未在布局中声明的测点。
/// 仅做只读披露（如 PUT 更新布局后尚未重新测量/PATCH 同步的测点）；缺失字段按文档默认值比较
/// （role=design、weight=1.0、label=null）。
fn layout_metadata_conflicts(positions: &[Value], layout: &Value) -> Vec<Value> {
    let layout_positions = layout
        .get("positions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut conflicts = Vec::new();
    for position in positions {
        let Some(position_id) = position.get("position_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(declared) = layout_positions
            .iter()
            .find(|item| item.get("position_id").and_then(Value::as_str) == Some(position_id))
        else {
            conflicts.push(json!({
                "position_id": position_id,
                "fields": ["missing_in_layout"],
            }));
            continue;
        };
        let mut fields: Vec<&str> = Vec::new();
        let saved_label = position.get("label").and_then(Value::as_str).map(str::trim);
        let declared_label = declared.get("label").and_then(Value::as_str).map(str::trim);
        if saved_label != declared_label {
            fields.push("label");
        }
        let saved_role = position
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("design");
        let declared_role = declared
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("design");
        if saved_role != declared_role {
            fields.push("role");
        }
        let saved_weight = position
            .get("weight")
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        let declared_weight = declared
            .get("weight")
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        if !saved_weight.is_finite()
            || !declared_weight.is_finite()
            || (saved_weight - declared_weight).abs() > 1e-9
        {
            fields.push("weight");
        }
        if !fields.is_empty() {
            conflicts.push(json!({
                "position_id": position_id,
                "fields": fields,
            }));
        }
    }
    conflicts
}

/// 布局计划与已保存测点的覆盖统计：列出布局中已声明但尚未保存任何采集的测点（按布局顺序）。
fn layout_coverage(layout: Option<&Value>, saved_positions: &[Value]) -> Value {
    let Some(plan) = layout else {
        return json!({
            "declared_positions": 0,
            "measured_declared_positions": 0,
            "measured_positions": saved_positions.len(),
            "unmeasured_positions": [],
        });
    };
    let declared: Vec<&str> = plan
        .get("positions")
        .and_then(Value::as_array)
        .map(|positions| {
            positions
                .iter()
                .filter_map(|entry| entry.get("position_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let measured: BTreeSet<&str> = saved_positions
        .iter()
        .filter_map(|position| position.get("position_id").and_then(Value::as_str))
        .collect();
    let unmeasured: Vec<&str> = declared
        .iter()
        .copied()
        .filter(|position_id| !measured.contains(position_id))
        .collect();
    let measured_declared = declared.len() - unmeasured.len();
    json!({
        "declared_positions": declared.len(),
        "measured_declared_positions": measured_declared,
        "measured_positions": saved_positions.len(),
        "unmeasured_positions": unmeasured,
    })
}

fn layout_plan_path(project_dir: &Path) -> std::path::PathBuf {
    project_dir
        .join(PROJECT_MEASUREMENT_DIR)
        .join(LAYOUT_PLAN_FILE)
}

fn load_layout_plan(project_dir: &Path, project: &str) -> Result<Option<Value>, CalibrationError> {
    let path = layout_plan_path(project_dir);
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&path).map_err(|error| {
        CalibrationError::internal(format!(
            "cannot read layout plan {}: {error}",
            path.display()
        ))
    })?;
    let raw: Value = serde_json::from_slice(&bytes).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "calibration_layout_corrupt",
            format!(
                "saved layout plan {} is not valid JSON: {error}",
                path.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    validate_layout_plan(&raw).map(Some).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "calibration_layout_corrupt",
            format!(
                "saved layout plan {} is invalid: {}",
                path.display(),
                error.message()
            ),
        )
        .with_detail("project", json!(project))
    })
}

/// `GET /api/calibration/measurement/positions?project=<id>`：列出已保存测点与布局计划。
/// 解析测量 job 声明 position_id 时的最终落盘元数据（role, label, weight）：
/// - 工程存在已保存布局且声明了 position_id：该测点必须已在布局声明；显式给出的 role/label/weight
///   不得与布局矛盾（400 原字段），省略的字段按布局计划规范化值补齐（label 去空白；布局 label=null 则保持
///   None）；这样后续 capture/solve 不会因省略字段默认成 design/1.0 而与布局分叉。
/// - 无布局计划或未声明 position_id：保持调用方原值，不强制迁移旧工程。
pub type ResolvedPositionMetadata = (Option<String>, Option<String>, Option<f64>);

pub fn resolve_measurement_position_metadata(
    project_dir: &Path,
    project: &str,
    position_id: Option<&str>,
    role: Option<&str>,
    label: Option<&str>,
    weight: Option<f64>,
) -> Result<ResolvedPositionMetadata, CalibrationError> {
    let Some(position_id) = position_id else {
        return Ok((role.map(str::to_string), label.map(str::to_string), weight));
    };
    let Some(plan) = load_layout_plan(project_dir, project)? else {
        return Ok((role.map(str::to_string), label.map(str::to_string), weight));
    };
    let declared = plan["positions"]
        .as_array()
        .and_then(|positions| {
            positions
                .iter()
                .find(|item| item["position_id"].as_str() == Some(position_id))
        })
        .ok_or_else(|| {
            CalibrationError::invalid_request(
                "inputs.position_id",
                format!(
                    "position_id {position_id:?} is not declared in the saved layout plan for project {project:?}; save the layout first or choose a declared position"
                ),
            )
        })?;
    let declared_role = declared["role"].as_str().unwrap_or("design");
    let declared_label = declared["label"].as_str().map(str::trim);
    let declared_weight = declared["weight"].as_f64().unwrap_or(1.0);
    if let Some(role) = role {
        if declared_role != role {
            return Err(CalibrationError::invalid_request(
                "inputs.position_role",
                format!(
                    "position_role {role:?} contradicts the saved layout role {:?} for {position_id:?}: repeating a measurement does not change a design point into a validation point",
                    declared["role"].as_str()
                ),
            ));
        }
    }
    if let Some(label) = label {
        if declared_label != Some(label.trim()) {
            return Err(CalibrationError::invalid_request(
                "inputs.position_label",
                format!(
                    "position_label {label:?} contradicts the saved layout label {:?} for {position_id:?}",
                    declared["label"]
                ),
            ));
        }
    }
    if let Some(weight) = weight {
        if (declared_weight - weight).abs() > 1e-9 {
            return Err(CalibrationError::invalid_request(
                "inputs.position_weight",
                format!(
                    "position_weight {weight} contradicts the saved layout weight {:?} for {position_id:?}",
                    declared["weight"]
                ),
            ));
        }
    }
    Ok((
        Some(declared_role.to_string()),
        declared_label.map(str::to_string),
        Some(declared_weight),
    ))
}

/// 兼容校验入口：只核对，不返回补齐后的元数据；新调用方应使用 [`resolve_measurement_position_metadata`]。
pub fn validate_measurement_position(
    project_dir: &Path,
    project: &str,
    position_id: Option<&str>,
    role: Option<&str>,
    label: Option<&str>,
    weight: Option<f64>,
) -> Result<(), CalibrationError> {
    resolve_measurement_position_metadata(project_dir, project, position_id, role, label, weight)
        .map(|_| ())
}

/// `GET /api/calibration/measurement/positions?project=<id>`：列出已保存测点与布局计划。
pub(crate) async fn get_measurement_positions(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Response {
    match build_positions_response(state.state_dir(), query) {
        Ok(value) => ok_json(value),
        Err(error) => error.into_response(),
    }
}

/// `PATCH /api/calibration/measurement/positions?project=<id>`：更新已保存测点的元数据。
///
/// 请求体 `{ "position_id": "<id>", "label"?: string|null, "role"?: "design"|"validation"|null, "weight"?: number|null }`；
/// 只改 `measurement.json` 中该 `position_id` 的全部采集的元数据字段（null 清除字段，未出现字段不变），
/// 至少给出一个可更新字段；若已保存布局计划中存在同一 position_id，则同口径更新其 label/role/weight
/// 并重新校验（会使布局计划失效时 409 `E_MEASURE_POSITIONS_LAYOUT_CONFLICT` 且不写盘）；不删除/修改采集文件。
/// 先原子写回索引，再原子写回布局计划（布局写失败时回滚索引并报错），返回更新后的测点列表、layout 与 `layout_updated`。
pub(crate) async fn patch_measurement_positions(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    body: Bytes,
) -> Response {
    match patch_measurement_positions_inner(state.state_dir(), query, body) {
        Ok(value) => ok_json(value),
        Err(error) => error.into_response(),
    }
}

fn patch_measurement_positions_inner(
    state_dir: &Path,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    body: Bytes,
) -> Result<Value, CalibrationError> {
    let params = query_params(query)?;
    reject_unknown_query(&params)?;
    let project = required_project(&params)?;
    let project_dir = project_root(state_dir, &project);
    if !project_dir.is_dir() {
        return Err(project_not_found(&project, &project_dir));
    }
    if body.len() > MAX_LAYOUT_BODY_BYTES {
        return Err(CalibrationError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "calibration_layout_too_large",
            format!("patch body exceeds the {MAX_LAYOUT_BODY_BYTES}-byte limit"),
        ));
    }
    let raw_body: Value = serde_json::from_slice(&body).map_err(|error| {
        CalibrationError::invalid_request(
            "<body>",
            format!("request body must be valid JSON: {error}"),
        )
    })?;
    let object = raw_body.as_object().ok_or_else(|| {
        CalibrationError::invalid_request("<body>", "patch body must be a JSON object")
    })?;
    for key in object.keys() {
        if !matches!(key.as_str(), "position_id" | "label" | "role" | "weight") {
            return Err(CalibrationError::invalid_request(
                format!("body.{key}"),
                "unknown field (allowed: position_id, label, role, weight)",
            ));
        }
    }
    let position_id = match object.get("position_id") {
        Some(Value::String(text)) if is_valid_position_id(text) => text.clone(),
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "body.position_id",
                "position_id must be 1-64 ASCII letters/digits/_/-",
            ))
        }
        None => {
            return Err(CalibrationError::invalid_request(
                "body.position_id",
                "position_id is required",
            ))
        }
    };
    let label_patch: Option<Option<String>> = match object.get("label") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) if is_valid_position_label(text) => {
            Some(Some(text.trim().to_string()))
        }
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "body.label",
                "label must be null or a non-empty string of at most 128 characters",
            ))
        }
    };
    let role_patch: Option<Option<String>> = match object.get("role") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) if is_valid_position_role(text) => Some(Some(text.clone())),
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "body.role",
                "role must be null, \"design\" or \"validation\"",
            ))
        }
    };
    let weight_patch: Option<Option<f64>> = match object.get("weight") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if is_valid_position_weight(value) => Some(Some(value)),
            _ => {
                return Err(CalibrationError::invalid_request(
                    "body.weight",
                    "weight must be null or a finite number in [0.05, 2.0]",
                ))
            }
        },
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "body.weight",
                "weight must be null or a finite number in [0.05, 2.0]",
            ))
        }
    };
    if label_patch.is_none() && role_patch.is_none() && weight_patch.is_none() {
        return Err(CalibrationError::invalid_request(
            "<body>",
            "at least one of label, role or weight must be present",
        ));
    }
    let index_path = project_dir
        .join(PROJECT_MEASUREMENT_DIR)
        .join(PROJECT_MEASUREMENT_INDEX);
    if !index_path.is_file() {
        return Err(measurement_not_found(&project, &index_path));
    }
    let bytes = fs::read(&index_path).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!(
                "cannot read measurement index {}: {error}",
                index_path.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    let mut raw: Value = serde_json::from_slice(&bytes).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index at {} is not valid JSON: {error}",
                index_path.display()
            ),
        )
    })?;
    let index = parse_measurement_index(&raw).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index at {} is invalid: {}",
                index_path.display(),
                error.message()
            ),
        )
    })?;
    if index.project != project {
        return Err(
            invalid_index(
                &project,
                &index_path,
                format!(
                    "the measurement index belongs to project {:?}, but the request is for project {:?}",
                    index.project, project
                ),
            )
            .with_detail("index_project", json!(index.project)),
        );
    }
    let mut updated = 0usize;
    if let Some(captures) = raw.get_mut("captures").and_then(Value::as_array_mut) {
        for capture in captures {
            let Some(obj) = capture.as_object_mut() else {
                continue;
            };
            if obj.get("position_id").and_then(Value::as_str) != Some(position_id.as_str()) {
                continue;
            }
            if let Some(label) = &label_patch {
                match label {
                    Some(value) => {
                        obj.insert("position_label".to_string(), json!(value));
                    }
                    None => {
                        obj.remove("position_label");
                    }
                }
            }
            if let Some(role) = &role_patch {
                match role {
                    Some(value) => {
                        obj.insert("position_role".to_string(), json!(value));
                    }
                    None => {
                        obj.remove("position_role");
                    }
                }
            }
            if let Some(weight) = &weight_patch {
                match weight {
                    Some(value) => {
                        obj.insert("position_weight".to_string(), json!(value));
                    }
                    None => {
                        obj.remove("position_weight");
                    }
                }
            }
            updated += 1;
        }
    }
    if updated == 0 {
        return Err(CalibrationError::new(
            StatusCode::NOT_FOUND,
            E_MEASURE_POSITIONS_POSITION_NOT_FOUND,
            format!("measurement position {position_id:?} was not found in project {project:?}"),
        )
        .with_detail("project", json!(project))
        .with_detail("position_id", json!(position_id)));
    }
    // 已保存布局计划里若有同一 position_id，则同口径更新其 label/role/weight 并重新校验，
    // 避免测点元数据与布局计划分叉导致后续测量校验冲突；校验失败在任何写盘之前拒绝。
    let layout_path = layout_plan_path(&project_dir);
    let layout_plan_before = load_layout_plan(&project_dir, &project)?;
    let layout_plan_after = match &layout_plan_before {
        Some(plan) => match patch_layout_plan_position(
            plan,
            &position_id,
            &label_patch,
            &role_patch,
            &weight_patch,
        ) {
            Some(candidate) => {
                let validated = validate_layout_plan(&candidate).map_err(|error| {
                    CalibrationError::new(
                        StatusCode::CONFLICT,
                        E_MEASURE_POSITIONS_LAYOUT_CONFLICT,
                        format!(
                            "changing measurement position {position_id:?} would make the saved layout plan invalid: {}",
                            error.message()
                        ),
                    )
                    .with_detail("project", json!(project))
                    .with_detail("position_id", json!(position_id))
                })?;
                Some(validated)
            }
            None => None,
        },
        None => None,
    };
    let layout_updated = layout_plan_after.is_some();
    let encoded = serde_json::to_vec_pretty(&raw).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!("cannot encode measurement index: {error}"),
        )
    })?;
    write_atomic(&index_path, &encoded, 0o600).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!(
                "cannot persist measurement index {}: {error}",
                index_path.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    if let Some(layout_plan) = &layout_plan_after {
        let layout_bytes = serde_json::to_vec_pretty(layout_plan).map_err(|error| {
            CalibrationError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                code::INTERNAL_ERROR,
                format!("cannot encode layout plan: {error}"),
            )
        })?;
        if let Err(error) = write_atomic(&layout_path, &layout_bytes, 0o644) {
            let rollback = write_atomic(&index_path, &bytes, 0o600);
            let message = match rollback {
                Ok(()) => format!(
                    "cannot persist layout plan {}: {error}; measurement index was rolled back",
                    layout_path.display()
                ),
                Err(rollback_error) => format!(
                    "cannot persist layout plan {}: {error}; rolling back measurement index also failed: {rollback_error}",
                    layout_path.display()
                ),
            };
            return Err(CalibrationError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                code::INTERNAL_ERROR,
                message,
            )
            .with_detail("project", json!(project))
            .with_detail("position_id", json!(position_id)));
        }
    }
    let updated_index = parse_measurement_index(&raw).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!("updated measurement index is invalid: {}", error.message()),
        )
    })?;
    let mut response = build_positions_body(&updated_index);
    if let Some(object) = response.as_object_mut() {
        object.insert("updated_captures".to_string(), json!(updated));
        object.insert("layout_updated".to_string(), json!(layout_updated));
        let layout_response = match layout_plan_after {
            Some(layout) => layout,
            None => load_layout_plan(&project_dir, &project)?.unwrap_or(Value::Null),
        };
        object.insert("layout".to_string(), layout_response);
    }
    Ok(response)
}

/// `DELETE /api/calibration/measurement/positions?project=<id>&position_id=<id>`：删除已保存测点的采集记录。
///
/// 从 `measurement.json` 移除该 position_id 的全部采集，并删除不再被其它采集引用的安全 artifact 文件
/// （相对测量目录、仅普通路径段；共享文件保留并计数）。默认不修改布局计划；仅当 query 显式
/// `remove_layout_position=true` 且已保存布局计划含该 position_id 时同时移除该项（移除后布局仍须
/// 合法，否则 409 `E_MEASURE_POSITIONS_LAYOUT_CONFLICT` 且不写盘不删文件；布局中无该项则
/// `layout_updated=false`）。若会清空全部采集则 409 `E_MEASURE_POSITIONS_LAST_CAPTURES` 且不写盘；
/// 先原子写回索引，再原子写回布局计划（布局写失败回滚索引），之后删除 artifact；文件删除错误如实
/// 列在响应 `file_removal_errors`（不掩盖）。返回同 GET 的列表与 layout + 删除计数 + `layout_updated`。
pub(crate) async fn delete_measurement_positions(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Response {
    match delete_measurement_positions_inner(state.state_dir(), query) {
        Ok(value) => ok_json(value),
        Err(error) => error.into_response(),
    }
}

fn delete_measurement_positions_inner(
    state_dir: &Path,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Value, CalibrationError> {
    let params = query_params(query)?;
    for key in params.keys() {
        if !matches!(
            key.as_str(),
            "project" | "position_id" | "remove_layout_position"
        ) {
            return Err(CalibrationError::invalid_request(
                key,
                format!(
                    "unknown query parameter {key:?}: allowed parameters are project, position_id, remove_layout_position"
                ),
            ));
        }
    }
    let remove_layout_position = match params.get("remove_layout_position") {
        None => false,
        Some(value) if value == "true" => true,
        Some(value) if value == "false" => false,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "remove_layout_position",
                "remove_layout_position must be \"true\" or \"false\"",
            ))
        }
    };
    let project = required_project(&params)?;
    let Some(raw_position_id) = params.get("position_id") else {
        return Err(CalibrationError::invalid_request(
            "position_id",
            "missing required query parameter \"position_id\"",
        ));
    };
    if !is_valid_position_id(raw_position_id) {
        return Err(CalibrationError::invalid_request(
            "position_id",
            "position_id must be 1-64 ASCII letters/digits/_/-",
        ));
    }
    let position_id = raw_position_id.clone();
    let project_dir = project_root(state_dir, &project);
    if !project_dir.is_dir() {
        return Err(project_not_found(&project, &project_dir));
    }
    let measurement_dir = project_dir.join(PROJECT_MEASUREMENT_DIR);
    let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
    if !index_path.is_file() {
        return Err(measurement_not_found(&project, &index_path));
    }
    let bytes = fs::read(&index_path).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!(
                "cannot read measurement index {}: {error}",
                index_path.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    let mut raw: Value = serde_json::from_slice(&bytes).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index at {} is not valid JSON: {error}",
                index_path.display()
            ),
        )
    })?;
    let index = parse_measurement_index(&raw).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index at {} is invalid: {}",
                index_path.display(),
                error.message()
            ),
        )
    })?;
    if index.project != project {
        return Err(invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index belongs to project {:?}, but the request is for project {:?}",
                index.project, project
            ),
        )
        .with_detail("index_project", json!(index.project)));
    }
    let captures = raw
        .get("captures")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_index(&project, &index_path, "captures array missing"))?;
    // 后续删除 artifact 时用规范化的测量目录作为边界，防止父目录符号链接指向目录外。
    let canonical_measurement_dir = fs::canonicalize(&measurement_dir).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!(
                "cannot resolve measurement directory {}: {error}",
                measurement_dir.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    let mut kept: Vec<Value> = Vec::with_capacity(captures.len());
    let mut removed_artifacts: BTreeSet<String> = BTreeSet::new();
    let mut removed_captures = 0usize;
    let mut remaining_artifacts: BTreeSet<String> = BTreeSet::new();
    for capture in captures {
        let matches =
            capture.get("position_id").and_then(Value::as_str) == Some(position_id.as_str());
        if matches {
            removed_captures += 1;
            if let Some(artifact) = capture.get("artifact").and_then(Value::as_str) {
                removed_artifacts.insert(artifact.to_string());
            }
        } else {
            if let Some(artifact) = capture.get("artifact").and_then(Value::as_str) {
                remaining_artifacts.insert(artifact.to_string());
            }
            kept.push(capture.clone());
        }
    }
    if removed_captures == 0 {
        return Err(CalibrationError::new(
            StatusCode::NOT_FOUND,
            E_MEASURE_POSITIONS_POSITION_NOT_FOUND,
            format!("measurement position {position_id:?} was not found in project {project:?}"),
        )
        .with_detail("project", json!(project))
        .with_detail("position_id", json!(position_id)));
    }
    if kept.is_empty() {
        return Err(CalibrationError::new(
            StatusCode::CONFLICT,
            E_MEASURE_POSITIONS_LAST_CAPTURES,
            format!(
                "deleting position {position_id:?} would remove all captures in project {project:?}; refusing to leave an empty measurement index"
            ),
        )
        .with_detail("project", json!(project))
        .with_detail("position_id", json!(position_id))
        .with_detail("remaining_captures", json!(0)));
    }
    // 可选：仅当调用方显式要求且移除后布局仍合法时，才从已保存布局计划中删除该测点；
    // 布局校验失败必须在写索引/删文件之前拒绝，避免两边分叉或部分落盘。
    let layout_path = layout_plan_path(&project_dir);
    let layout_plan_after = if remove_layout_position {
        match load_layout_plan(&project_dir, &project)? {
            Some(plan) => match remove_layout_plan_position(&plan, &position_id) {
                Some(candidate) => {
                    let validated = validate_layout_plan(&candidate).map_err(|error| {
                        CalibrationError::new(
                            StatusCode::CONFLICT,
                            E_MEASURE_POSITIONS_LAYOUT_CONFLICT,
                            format!(
                                "removing measurement position {position_id:?} would make the saved layout plan invalid: {}",
                                error.message()
                            ),
                        )
                        .with_detail("project", json!(project))
                        .with_detail("position_id", json!(position_id))
                    })?;
                    Some(validated)
                }
                None => None,
            },
            None => None,
        }
    } else {
        None
    };
    let layout_updated = layout_plan_after.is_some();
    if let Some(object) = raw.as_object_mut() {
        object.insert("captures".to_string(), Value::Array(kept));
    }
    let encoded = serde_json::to_vec_pretty(&raw).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!("cannot encode measurement index: {error}"),
        )
    })?;
    write_atomic(&index_path, &encoded, 0o600).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!(
                "cannot persist measurement index {}: {error}",
                index_path.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    if let Some(layout_plan) = &layout_plan_after {
        let layout_bytes = serde_json::to_vec_pretty(layout_plan).map_err(|error| {
            CalibrationError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                code::INTERNAL_ERROR,
                format!("cannot encode layout plan: {error}"),
            )
        })?;
        if let Err(error) = write_atomic(&layout_path, &layout_bytes, 0o644) {
            let rollback = write_atomic(&index_path, &bytes, 0o600);
            let message = match rollback {
                Ok(()) => format!(
                    "cannot persist layout plan {}: {error}; measurement index was rolled back",
                    layout_path.display()
                ),
                Err(rollback_error) => format!(
                    "cannot persist layout plan {}: {error}; rolling back measurement index also failed: {rollback_error}",
                    layout_path.display()
                ),
            };
            return Err(CalibrationError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                code::INTERNAL_ERROR,
                message,
            )
            .with_detail("project", json!(project))
            .with_detail("position_id", json!(position_id)));
        }
    }
    let updated_index = parse_measurement_index(&raw).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!("updated measurement index is invalid: {}", error.message()),
        )
    })?;
    let mut removed_files = 0usize;
    let mut kept_shared_files = 0usize;
    let mut missing_files = 0usize;
    let mut file_removal_errors: Vec<String> = Vec::new();
    for artifact in &removed_artifacts {
        if remaining_artifacts.contains(artifact) {
            kept_shared_files += 1;
            continue;
        }
        let Some(relative) = safe_measurement_artifact_path(artifact) else {
            file_removal_errors.push(format!(
                "unsafe artifact path {artifact:?} skipped (not deleted)"
            ));
            continue;
        };
        let path = measurement_dir.join(&relative);
        match remove_measurement_artifact(&path, &canonical_measurement_dir, artifact) {
            ArtifactRemoval::Removed => removed_files += 1,
            ArtifactRemoval::Missing => missing_files += 1,
            ArtifactRemoval::Rejected(reason) => file_removal_errors.push(reason),
        }
    }
    let mut response = build_positions_body(&updated_index);
    if let Some(object) = response.as_object_mut() {
        object.insert("removed_captures".to_string(), json!(removed_captures));
        object.insert("removed_files".to_string(), json!(removed_files));
        object.insert("kept_shared_files".to_string(), json!(kept_shared_files));
        object.insert("missing_files".to_string(), json!(missing_files));
        object.insert(
            "file_removal_errors".to_string(),
            json!(file_removal_errors),
        );
        object.insert("layout_updated".to_string(), json!(layout_updated));
        let layout_response = match layout_plan_after {
            Some(layout) => layout,
            None => load_layout_plan(&project_dir, &project)?.unwrap_or(Value::Null),
        };
        object.insert("layout".to_string(), layout_response);
    }
    Ok(response)
}

/// 单个 artifact 文件的删除结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ArtifactRemoval {
    /// 普通文件已删除。
    Removed,
    /// 文件（或其父目录）已不存在。
    Missing,
    /// 未删除并在响应 `file_removal_errors` 中如实说明。
    Rejected(String),
}

/// 只删除确实位于测量目录内的普通文件：
/// - 符号链接文件本身一律拒绝（不跟随、不删除链接）；
/// - 父目录经规范化后必须仍位于规范化测量目录内（阻止父目录符号链接越界）；
/// - 非普通文件（目录/设备等）拒绝；不存在的文件计为 Missing。
fn remove_measurement_artifact(
    path: &Path,
    canonical_root: &Path,
    artifact: &str,
) -> ArtifactRemoval {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ArtifactRemoval::Missing
        }
        Err(error) => {
            return ArtifactRemoval::Rejected(format!(
                "cannot inspect artifact {artifact:?}: {error}"
            ))
        }
    };
    if metadata.file_type().is_symlink() {
        return ArtifactRemoval::Rejected(format!(
            "artifact {artifact:?} is a symbolic link and was not deleted"
        ));
    }
    if !metadata.file_type().is_file() {
        return ArtifactRemoval::Rejected(format!(
            "artifact {artifact:?} is not a regular file and was not deleted"
        ));
    }
    let Some(parent) = path.parent() else {
        return ArtifactRemoval::Rejected(format!(
            "artifact {artifact:?} has no parent directory (not deleted)"
        ));
    };
    let canonical_parent = match fs::canonicalize(parent) {
        Ok(parent) => parent,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ArtifactRemoval::Missing
        }
        Err(error) => {
            return ArtifactRemoval::Rejected(format!(
                "cannot resolve artifact directory for {artifact:?}: {error}"
            ))
        }
    };
    if !canonical_parent.starts_with(canonical_root) {
        return ArtifactRemoval::Rejected(format!(
            "artifact {artifact:?} resolves outside the measurement directory through a symbolic link and was not deleted"
        ));
    }
    match fs::remove_file(path) {
        Ok(()) => ArtifactRemoval::Removed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ArtifactRemoval::Missing,
        Err(error) => ArtifactRemoval::Rejected(format!("cannot remove {artifact:?}: {error}")),
    }
}

/// 仅允许相对测量目录的普通路径段（拒绝绝对路径、..、. 与空段）的 artifact 路径。
fn safe_measurement_artifact_path(artifact: &str) -> Option<PathBuf> {
    if artifact.is_empty() {
        return None;
    }
    let path = Path::new(artifact);
    if path.is_absolute() {
        return None;
    }
    // 逐段按 / 与 \ 切分后再校验：`Path::components` 会静默折叠中间的 `.` 与重复分隔符，
    // 这里显式拒绝空段、`.`、`..` 与任何前缀/根组件，与函数文档一致。
    let mut out = PathBuf::new();
    for segment in artifact.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => out.push(segment),
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// `PUT /api/calibration/measurement/positions?project=<id>`：校验并持久化测点布局计划。
/// 单点 design-only 合法；validation/holdout 可选；同一物理点重复声明被拒绝。
/// 若已保存测量索引，同名 position_id 的采集元数据（label/role/weight）按新布局同步写回；
/// 未在布局中声明的已保存测点在 `layout_sync.unmatched_saved_positions` 列出且不改其采集；
/// 先写布局计划、再写索引（索引写失败回滚布局并报错）；坏索引/工程不匹配 422 且不写盘。
pub(crate) async fn put_measurement_positions(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    body: Bytes,
) -> Response {
    let result = (|| -> Result<Value, CalibrationError> {
        let params = query_params(query)?;
        reject_unknown_query(&params)?;
        let project = required_project(&params)?;
        let project_dir = project_root(state.state_dir(), &project);
        if !project_dir.is_dir() {
            return Err(project_not_found(&project, &project_dir));
        }
        if body.len() > MAX_LAYOUT_BODY_BYTES {
            return Err(CalibrationError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "calibration_layout_too_large",
                format!("layout body exceeds the {MAX_LAYOUT_BODY_BYTES}-byte limit"),
            ));
        }
        let raw: Value = serde_json::from_slice(&body).map_err(|error| {
            CalibrationError::invalid_request(
                "<body>",
                format!("request body must be valid JSON: {error}"),
            )
        })?;
        let plan = validate_layout_plan(&raw)?;
        let path = layout_plan_path(&project_dir);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                CalibrationError::internal(format!(
                    "cannot create layout directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let plan_bytes = serde_json::to_vec_pretty(&plan).map_err(|error| {
            CalibrationError::internal(format!("cannot serialize layout plan: {error}"))
        })?;
        // 与已保存采集同步：布局计划中同名 position_id 的 label/role/weight 写回 measurement.json
        // 的匹配采集（null label 移除字段；role/weight 使用规范化值），未在布局中声明的已保存测点
        // 不改采集、只在 layout_sync.unmatched_saved_positions 列出；无索引时不同步。
        let index_path = project_dir
            .join(PROJECT_MEASUREMENT_DIR)
            .join(PROJECT_MEASUREMENT_INDEX);
        let mut updated_captures = 0usize;
        let mut unmatched_saved_positions: Vec<String> = Vec::new();
        let mut updated_index_bytes: Option<Vec<u8>> = None;
        if index_path.is_file() {
            let index_bytes = fs::read(&index_path).map_err(|error| {
                CalibrationError::internal(format!(
                    "cannot read measurement index {}: {error}",
                    index_path.display()
                ))
                .with_detail("project", json!(project))
            })?;
            let mut index_raw: Value = serde_json::from_slice(&index_bytes).map_err(|error| {
                invalid_index(
                    &project,
                    &index_path,
                    format!(
                        "the measurement index at {} is not valid JSON: {error}",
                        index_path.display()
                    ),
                )
            })?;
            let index = parse_measurement_index(&index_raw).map_err(|error| {
                invalid_index(
                    &project,
                    &index_path,
                    format!(
                        "the measurement index at {} is invalid: {}",
                        index_path.display(),
                        error.message()
                    ),
                )
            })?;
            if index.project != project {
                return Err(
                    invalid_index(
                        &project,
                        &index_path,
                        format!(
                            "the measurement index belongs to project {:?}, but the request is for project {:?}",
                            index.project, project
                        ),
                    )
                    .with_detail("index_project", json!(index.project)),
                );
            }
            let declared: HashMap<String, Value> = plan["positions"]
                .as_array()
                .map(|positions| {
                    positions
                        .iter()
                        .filter_map(|entry| {
                            entry
                                .get("position_id")
                                .and_then(Value::as_str)
                                .map(|id| (id.to_string(), entry.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut unmatched: BTreeSet<String> = BTreeSet::new();
            if let Some(captures) = index_raw.get_mut("captures").and_then(Value::as_array_mut) {
                for capture in captures {
                    let Some(object) = capture.as_object_mut() else {
                        continue;
                    };
                    let Some(position_id) = object
                        .get("position_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    let Some(entry) = declared.get(&position_id) else {
                        unmatched.insert(position_id);
                        continue;
                    };
                    match entry.get("label").and_then(Value::as_str) {
                        Some(label) => {
                            object.insert("position_label".to_string(), json!(label));
                        }
                        None => {
                            object.remove("position_label");
                        }
                    }
                    if let Some(role) = entry.get("role").and_then(Value::as_str) {
                        object.insert("position_role".to_string(), json!(role));
                    }
                    if let Some(weight) = entry.get("weight").and_then(Value::as_f64) {
                        object.insert("position_weight".to_string(), json!(weight));
                    }
                    updated_captures += 1;
                }
            }
            unmatched_saved_positions = unmatched.into_iter().collect();
            if updated_captures > 0 {
                parse_measurement_index(&index_raw).map_err(|error| {
                    invalid_index(
                        &project,
                        &index_path,
                        format!("updated measurement index is invalid: {}", error.message()),
                    )
                })?;
                updated_index_bytes =
                    Some(serde_json::to_vec_pretty(&index_raw).map_err(|error| {
                        CalibrationError::internal(format!(
                            "cannot serialize updated measurement index: {error}"
                        ))
                    })?);
            }
        }
        let previous_layout = if path.is_file() {
            Some(fs::read(&path).map_err(|error| {
                CalibrationError::internal(format!(
                    "cannot read existing layout plan {}: {error}",
                    path.display()
                ))
            })?)
        } else {
            None
        };
        super::store::write_atomic(&path, &plan_bytes, 0o644).map_err(|error| {
            CalibrationError::internal(format!(
                "cannot write layout plan {}: {error}",
                path.display()
            ))
        })?;
        if let Some(index_bytes) = updated_index_bytes {
            if let Err(error) = write_atomic(&index_path, &index_bytes, 0o600) {
                let rollback = match &previous_layout {
                    Some(previous) => write_atomic(&path, previous, 0o644),
                    None => match fs::remove_file(&path) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(error),
                    },
                };
                let message = match rollback {
                    Ok(()) => format!(
                        "cannot write synchronized measurement index {}: {error}; layout plan was rolled back",
                        index_path.display()
                    ),
                    Err(rollback_error) => format!(
                        "cannot write synchronized measurement index {}: {error}; rolling back layout plan also failed: {rollback_error}",
                        index_path.display()
                    ),
                };
                return Err(
                    CalibrationError::internal(message).with_detail("project", json!(project))
                );
            }
        }
        Ok(json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "project": project,
            "layout": plan,
            "layout_sync": {
                "updated_captures": updated_captures,
                "unmatched_saved_positions": unmatched_saved_positions,
            },
        }))
    })();
    match result {
        Ok(value) => ok_json(value),
        Err(error) => error.into_response(),
    }
}

fn ok_json(mut value: Value) -> Response {
    if let Some(object) = value.as_object_mut() {
        // docs/API.md §1：成功体推荐 ok:true；新端点带上，不替代 schema。
        object.insert("ok".to_string(), Value::Bool(true));
    }
    (StatusCode::OK, Json(value)).into_response()
}

fn query_params(
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<HashMap<String, String>, CalibrationError> {
    match query {
        Ok(Query(params)) => Ok(params),
        Err(error) => Err(CalibrationError::invalid_request(
            "<query>",
            error.body_text(),
        )),
    }
}

fn reject_unknown_query(params: &HashMap<String, String>) -> Result<(), CalibrationError> {
    for key in params.keys() {
        if key != "project" {
            return Err(CalibrationError::invalid_request(
                key,
                format!("unknown query parameter {key:?}: allowed parameters are project"),
            ));
        }
    }
    Ok(())
}

fn required_project(params: &HashMap<String, String>) -> Result<String, CalibrationError> {
    let Some(raw) = params.get("project") else {
        return Err(CalibrationError::invalid_request(
            "project",
            "missing required query parameter \"project\"",
        ));
    };
    if !is_valid_project_id(raw) {
        return Err(CalibrationError::invalid_request(
            "project",
            format!(
                "project must be 1..=64 ASCII letters/digits/-/_ (no path separators), got {raw:?}"
            ),
        ));
    }
    Ok(raw.clone())
}

fn project_not_found(project: &str, project_dir: &Path) -> CalibrationError {
    CalibrationError::new(
        StatusCode::NOT_FOUND,
        E_MEASURE_POSITIONS_PROJECT_NOT_FOUND,
        format!(
            "the project {project:?} does not exist under the daemon state directory ({} is not a directory)",
            project_dir.display()
        ),
    )
    .with_detail("project", json!(project))
}

fn measurement_not_found(project: &str, index_path: &Path) -> CalibrationError {
    CalibrationError::new(
        StatusCode::NOT_FOUND,
        E_MEASURE_POSITIONS_NOT_FOUND,
        format!(
            "the project {project:?} has no saved measurement index at {}: run the measure-only job first",
            index_path.display()
        ),
    )
    .with_detail("project", json!(project))
}

fn invalid_index(project: &str, index_path: &Path, message: impl Into<String>) -> CalibrationError {
    CalibrationError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        E_ANALYSIS_MEASUREMENT,
        message.into(),
    )
    .with_detail("project", json!(project))
    .with_detail("index", json!(index_path.display().to_string()))
}

fn build_positions_response(
    state_dir: &Path,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Value, CalibrationError> {
    let params = query_params(query)?;
    reject_unknown_query(&params)?;
    let project = required_project(&params)?;

    let project_dir = project_root(state_dir, &project);
    if !project_dir.is_dir() {
        return Err(project_not_found(&project, &project_dir));
    }
    let layout = load_layout_plan(&project_dir, &project)?;
    let index_path = project_dir
        .join(PROJECT_MEASUREMENT_DIR)
        .join(PROJECT_MEASUREMENT_INDEX);
    if !index_path.is_file() {
        if let Some(layout) = layout {
            let coverage = layout_coverage(Some(&layout), &[]);
            return Ok(json!({
                "schema": MEASURE_POSITIONS_SCHEMA,
                "project": project,
                "mode": "none",
                "positions": [],
                "unpositioned_channels": [],
                "layout": layout,
                "layout_consistency": {
                    "status": "no_saved_positions",
                    "checked_positions": 0,
                    "conflicts": [],
                },
                "layout_coverage": coverage,
            }));
        }
        return Err(measurement_not_found(&project, &index_path));
    }
    let bytes = fs::read(&index_path).map_err(|error| {
        CalibrationError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL_ERROR,
            format!(
                "cannot read measurement index {}: {error}",
                index_path.display()
            ),
        )
        .with_detail("project", json!(project))
    })?;
    let raw: Value = serde_json::from_slice(&bytes).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index at {} is not valid JSON: {error}",
                index_path.display()
            ),
        )
    })?;
    let index = parse_measurement_index(&raw).map_err(|error| {
        invalid_index(
            &project,
            &index_path,
            format!(
                "the measurement index at {} is invalid: {}",
                index_path.display(),
                error.message()
            ),
        )
    })?;
    if index.project != project {
        return Err(
            invalid_index(
                &project,
                &index_path,
                format!(
                    "the measurement index belongs to project {:?}, but the request is for project {:?}",
                    index.project, project
                ),
            )
            .with_detail("index_project", json!(index.project)),
        );
    }
    let mut body = build_positions_body(&index);
    let saved_positions: Vec<Value> = body
        .get("positions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let layout_consistency = match &layout {
        None => json!({
            "status": "no_layout",
            "checked_positions": 0,
            "conflicts": [],
        }),
        Some(plan) => {
            let conflicts = layout_metadata_conflicts(&saved_positions, plan);
            let status = if conflicts.is_empty() {
                "consistent"
            } else {
                "conflicts"
            };
            json!({
                "status": status,
                "checked_positions": saved_positions.len(),
                "conflicts": conflicts,
            })
        }
    };
    let coverage = layout_coverage(layout.as_ref(), &saved_positions);
    if let Some(object) = body.as_object_mut() {
        object.insert("layout".to_string(), layout.unwrap_or(Value::Null));
        object.insert("layout_consistency".to_string(), layout_consistency);
        object.insert("layout_coverage".to_string(), coverage);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use khaen_host::EngineConfig;

    use crate::auth::AuthConfig;
    use crate::calibration::measure_job::CAPTURE_INDEX_SCHEMA;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-measure-positions-{}-{tag}-{unique}",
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

    fn test_state(state_dir: &Path) -> Arc<DaemonState> {
        Arc::new(
            DaemonState::new_with_auth(
                EngineConfig {
                    block_frames: 128,
                    sample_rate: 48_000,
                    input_channels: 2,
                    output_channels: 2,
                },
                AuthConfig::for_tests(state_dir),
            )
            .expect("daemon state"),
        )
    }

    fn write_index(state_dir: &Path, project: &str, value: &Value) {
        let dir = project_root(state_dir, project).join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(&dir).expect("create measurement dir");
        fs::write(
            dir.join(PROJECT_MEASUREMENT_INDEX),
            serde_json::to_vec_pretty(value).expect("index json"),
        )
        .expect("write measurement index");
    }

    fn capture(channel: u32) -> Value {
        json!({
            "channel": channel,
            "artifact": format!("captures/ch{channel}.wav"),
            "sha256": "a".repeat(64),
            "bytes": 16,
            "sample_rate_hz": 48_000,
            "channels": 1,
            "frames": 16,
        })
    }

    fn with_position(
        mut capture: Value,
        position_id: &str,
        label: Option<&str>,
        role: Option<&str>,
        weight: Option<f64>,
    ) -> Value {
        let object = capture.as_object_mut().expect("capture object");
        object.insert("position_id".to_string(), json!(position_id));
        if let Some(label) = label {
            object.insert("position_label".to_string(), json!(label));
        }
        if let Some(role) = role {
            object.insert("position_role".to_string(), json!(role));
        }
        if let Some(weight) = weight {
            object.insert("position_weight".to_string(), json!(weight));
        }
        capture
    }

    fn index(project: &str, captures: Vec<Value>) -> Value {
        json!({
            "schema": CAPTURE_INDEX_SCHEMA,
            "project": project,
            "captures": captures,
        })
    }

    fn parsed(project: &str, captures: Vec<Value>) -> MeasurementIndex {
        parse_measurement_index(&index(project, captures)).expect("valid measurement index")
    }

    async fn get_positions(
        state: &Arc<DaemonState>,
        params: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut query = HashMap::new();
        for (key, value) in params {
            query.insert((*key).to_string(), (*value).to_string());
        }
        let response = get_measurement_positions(State(Arc::clone(state)), Ok(Query(query))).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("response body");
        let body = serde_json::from_slice(&bytes).expect("response json");
        (status, body)
    }

    #[tokio::test]
    async fn put_syncs_matching_measurement_metadata_and_reports_unmatched_saved_positions() {
        let temp = TempDir::new("put-sync");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![
                with_position(capture(0), "front", Some("Old"), Some("design"), Some(1.0)),
                with_position(capture(1), "front", Some("Old"), Some("design"), Some(1.0)),
                with_position(capture(2), "rear", Some("Rear"), Some("design"), Some(1.0)),
                capture(3),
            ],
        );
        write_index(temp.path(), "demo", &original);
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "layout_id": "living",
            "positions": [
                {"position_id": "front", "label": "Front Left", "role": "validation", "weight": 0.75, "physical_point_id": "front"},
                {"position_id": "second", "label": "Second", "role": "design", "weight": 1.0, "physical_point_id": "second"}
            ]
        });
        let (status, body) = put_positions(&state, &[("project", "demo")], &plan).await;
        assert_eq!(status, StatusCode::OK, "put failed: {body}");
        assert_eq!(body["layout_sync"]["updated_captures"], json!(2));
        assert_eq!(
            body["layout_sync"]["unmatched_saved_positions"],
            json!(["rear"])
        );
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        let stored: Value = serde_json::from_slice(
            &fs::read(measurement_dir.join(PROJECT_MEASUREMENT_INDEX)).expect("read index"),
        )
        .expect("index json");
        let captures = stored["captures"].as_array().expect("captures");
        for (i, capture) in captures.iter().take(2).enumerate() {
            assert_eq!(capture["position_label"], json!("Front Left"));
            assert_eq!(capture["position_role"], json!("validation"));
            assert_eq!(capture["position_weight"], json!(0.75));
            assert_eq!(capture["artifact"], original["captures"][i]["artifact"]);
        }
        assert_eq!(captures[2], original["captures"][2]);
        assert_eq!(captures[3], original["captures"][3]);
        let stored_layout: Value = serde_json::from_slice(
            &fs::read(layout_plan_path(&project_root(temp.path(), "demo"))).expect("read layout"),
        )
        .expect("layout json");
        assert_eq!(stored_layout["positions"][0]["label"], json!("Front Left"));
        assert_eq!(stored_layout["positions"][0]["role"], json!("validation"));
        let (status, listing) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::OK, "listing={listing}");
        assert_eq!(listing["layout_consistency"]["status"], json!("conflicts"));
        assert_eq!(
            listing["layout_consistency"]["conflicts"],
            json!([{ "position_id": "rear", "fields": ["missing_in_layout"] }])
        );
    }

    #[tokio::test]
    async fn put_rejects_corrupt_measurement_index_without_writing_layout() {
        let temp = TempDir::new("put-corrupt-index");
        let state = test_state(temp.path());
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(&measurement_dir).expect("measurement dir");
        fs::write(
            measurement_dir.join(PROJECT_MEASUREMENT_INDEX),
            b"{not json",
        )
        .expect("write corrupt index");
        let layout_path = layout_plan_path(&project_root(temp.path(), "demo"));
        let old_layout = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "old", "label": "Old", "role": "design", "weight": 1.0, "physical_point_id": "old"}
            ]
        });
        let old_bytes = serde_json::to_vec_pretty(&old_layout).expect("old layout json");
        fs::write(&layout_path, &old_bytes).expect("write old layout");
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "design", "weight": 1.0, "physical_point_id": "front"}
            ]
        });
        let (status, body) = put_positions(&state, &[("project", "demo")], &plan).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "resp={body}");
        assert_eq!(body["error"]["code"], json!(E_ANALYSIS_MEASUREMENT));
        assert_eq!(fs::read(&layout_path).expect("layout bytes"), old_bytes);
    }

    #[tokio::test]
    async fn get_reports_layout_consistency_conflicts_without_changing_data() {
        let temp = TempDir::new("layout-consistency");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![
                with_position(
                    capture(0),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(1.0),
                ),
                with_position(capture(1), "rear", Some("Old"), Some("design"), Some(1.0)),
                capture(2),
            ],
        );
        write_index(temp.path(), "demo", &original);
        let layout_path = layout_plan_path(&project_root(temp.path(), "demo"));
        fs::create_dir_all(layout_path.parent().expect("layout parent")).expect("measurement dir");
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "design", "weight": 1.0, "physical_point_id": "front"},
                {"position_id": "rear", "label": "Rear", "role": "validation", "weight": 0.5, "physical_point_id": "rear"}
            ]
        });
        fs::write(
            &layout_path,
            serde_json::to_vec_pretty(&plan).expect("plan json"),
        )
        .expect("write plan");
        let (status, body) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::OK, "resp={body}");
        let consistency = &body["layout_consistency"];
        assert_eq!(consistency["status"], json!("conflicts"));
        assert_eq!(consistency["checked_positions"], json!(2));
        let conflicts = consistency["conflicts"].as_array().expect("conflicts");
        assert_eq!(conflicts.len(), 1, "只有 rear 与布局矛盾：{consistency}");
        assert_eq!(conflicts[0]["position_id"], json!("rear"));
        assert_eq!(conflicts[0]["fields"], json!(["label", "role", "weight"]));
        assert_eq!(
            body["layout_coverage"],
            json!({
                "declared_positions": 2,
                "measured_declared_positions": 2,
                "measured_positions": 2,
                "unmeasured_positions": [],
            })
        );
        // 只读披露，不改写索引或布局计划。
        let stored: Value = serde_json::from_slice(
            &fs::read(
                project_root(temp.path(), "demo")
                    .join(PROJECT_MEASUREMENT_DIR)
                    .join(PROJECT_MEASUREMENT_INDEX),
            )
            .expect("read index"),
        )
        .expect("index json");
        assert_eq!(stored, original);
        let stored_layout: Value =
            serde_json::from_slice(&fs::read(&layout_path).expect("layout")).expect("layout json");
        assert_eq!(stored_layout, plan);
    }

    #[tokio::test]
    async fn get_reports_missing_in_layout_consistent_and_no_layout() {
        let temp = TempDir::new("layout-consistency-missing");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![with_position(
                capture(0),
                "front",
                Some("Front"),
                Some("design"),
                Some(1.0),
            )],
        );
        write_index(temp.path(), "demo", &original);
        let layout_path = layout_plan_path(&project_root(temp.path(), "demo"));
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "design", "weight": 1.0, "physical_point_id": "front"}
            ]
        });
        fs::write(
            &layout_path,
            serde_json::to_vec_pretty(&plan).expect("plan json"),
        )
        .expect("write plan");
        let (status, body) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::OK, "resp={body}");
        assert_eq!(body["layout_consistency"]["status"], json!("consistent"));
        assert_eq!(body["layout_consistency"]["checked_positions"], json!(1));
        assert_eq!(body["layout_consistency"]["conflicts"], json!([]));
        assert_eq!(
            body["layout_coverage"],
            json!({
                "declared_positions": 1,
                "measured_declared_positions": 1,
                "measured_positions": 1,
                "unmeasured_positions": [],
            })
        );

        let mut missing_plan = plan.clone();
        missing_plan["positions"][0]["position_id"] = json!("rear");
        missing_plan["positions"][0]["physical_point_id"] = json!("rear");
        fs::write(
            &layout_path,
            serde_json::to_vec_pretty(&missing_plan).expect("missing plan json"),
        )
        .expect("write missing plan");
        let (status, body) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::OK, "resp={body}");
        assert_eq!(body["layout_consistency"]["status"], json!("conflicts"));
        assert_eq!(
            body["layout_consistency"]["conflicts"],
            json!([{ "position_id": "front", "fields": ["missing_in_layout"] }])
        );
        assert_eq!(
            body["layout_coverage"],
            json!({
                "declared_positions": 1,
                "measured_declared_positions": 0,
                "measured_positions": 1,
                "unmeasured_positions": ["rear"],
            })
        );

        fs::remove_file(&layout_path).expect("remove layout");
        let (status, body) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::OK, "resp={body}");
        assert_eq!(body["layout_consistency"]["status"], json!("no_layout"));
        assert_eq!(body["layout_consistency"]["checked_positions"], json!(0));
        assert_eq!(body["layout_consistency"]["conflicts"], json!([]));
        assert_eq!(
            body["layout_coverage"],
            json!({
                "declared_positions": 0,
                "measured_declared_positions": 0,
                "measured_positions": 1,
                "unmeasured_positions": [],
            })
        );
    }

    async fn put_positions(
        state: &Arc<DaemonState>,
        params: &[(&str, &str)],
        body: &Value,
    ) -> (StatusCode, Value) {
        let mut query = HashMap::new();
        for (key, value) in params {
            query.insert((*key).to_string(), (*value).to_string());
        }
        let bytes = Bytes::from(serde_json::to_vec(body).expect("put body json"));
        let response =
            put_measurement_positions(State(Arc::clone(state)), Ok(Query(query)), bytes).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("response body");
        let body = serde_json::from_slice(&bytes).expect("response json");
        (status, body)
    }

    async fn patch_positions(
        state: &Arc<DaemonState>,
        params: &[(&str, &str)],
        body: &Value,
    ) -> (StatusCode, Value) {
        let mut query = HashMap::new();
        for (key, value) in params {
            query.insert((*key).to_string(), (*value).to_string());
        }
        let bytes = Bytes::from(serde_json::to_vec(body).expect("patch body json"));
        let response =
            patch_measurement_positions(State(Arc::clone(state)), Ok(Query(query)), bytes).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("response body");
        let body = serde_json::from_slice(&bytes).expect("response json");
        (status, body)
    }

    #[tokio::test]
    async fn patch_updates_position_metadata_and_clears_with_null() {
        let temp = TempDir::new("patch");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![
                with_position(capture(0), "front", Some("Old"), Some("design"), Some(1.0)),
                with_position(capture(1), "front", Some("Old"), Some("design"), Some(1.0)),
                with_position(
                    capture(2),
                    "rear",
                    Some("Rear"),
                    Some("validation"),
                    Some(0.5),
                ),
                capture(3),
            ],
        );
        write_index(temp.path(), "demo", &original);
        let (status, body) = patch_positions(
            &state,
            &[("project", "demo")],
            &json!({
                "position_id": "front",
                "label": "  Front Left  ",
                "role": "validation",
                "weight": 0.75,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "patch failed: {body}");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["updated_captures"], json!(2));
        let front = body["positions"]
            .as_array()
            .expect("positions")
            .iter()
            .find(|p| p["position_id"] == "front")
            .expect("front position");
        assert_eq!(front["label"], json!("Front Left"));
        assert_eq!(front["role"], json!("validation"));
        assert_eq!(front["weight"], json!(0.75));
        assert_eq!(front["capture_count"], json!(2));
        assert_eq!(front["channels"], json!([0, 1]));
        let stored: Value = serde_json::from_slice(
            &fs::read(
                project_root(temp.path(), "demo")
                    .join(PROJECT_MEASUREMENT_DIR)
                    .join(PROJECT_MEASUREMENT_INDEX),
            )
            .expect("read updated index"),
        )
        .expect("index json");
        let captures = stored["captures"].as_array().expect("captures");
        for (i, capture) in captures.iter().take(2).enumerate() {
            assert_eq!(capture["position_label"], json!("Front Left"));
            assert_eq!(capture["position_role"], json!("validation"));
            assert_eq!(capture["position_weight"], json!(0.75));
            assert_eq!(capture["artifact"], json!(format!("captures/ch{}.wav", i)));
            assert_eq!(capture["sha256"], json!("a".repeat(64)));
        }
        assert_eq!(captures[2], original["captures"][2]);
        assert_eq!(captures[3], original["captures"][3]);

        let (status, body) = patch_positions(
            &state,
            &[("project", "demo")],
            &json!({ "position_id": "front", "label": null, "weight": null }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "clear patch failed: {body}");
        let front = body["positions"]
            .as_array()
            .expect("positions")
            .iter()
            .find(|p| p["position_id"] == "front")
            .expect("front position");
        assert_eq!(front["label"], Value::Null);
        assert_eq!(front["role"], json!("validation"));
        assert_eq!(front["weight"], Value::Null);
        let stored: Value = serde_json::from_slice(
            &fs::read(
                project_root(temp.path(), "demo")
                    .join(PROJECT_MEASUREMENT_DIR)
                    .join(PROJECT_MEASUREMENT_INDEX),
            )
            .expect("read updated index"),
        )
        .expect("index json");
        assert!(stored["captures"][0].get("position_label").is_none());
        assert!(stored["captures"][0].get("position_weight").is_none());
        assert_eq!(stored["captures"][0]["position_role"], json!("validation"));
    }

    #[tokio::test]
    async fn patch_rejects_invalid_requests_and_unknown_position() {
        let temp = TempDir::new("patch-invalid");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![with_position(capture(0), "front", None, None, None)],
        );
        write_index(temp.path(), "demo", &original);
        for (body, needle) in [
            (json!({ "label": "x" }), "position_id"),
            (json!({ "position_id": "front" }), "at least one"),
            (json!({ "position_id": "front", "label": "   " }), "label"),
            (json!({ "position_id": "front", "role": "main" }), "role"),
            (json!({ "position_id": "front", "weight": 0.01 }), "weight"),
            (json!({ "position_id": "front", "weight": 2.5 }), "weight"),
            (json!({ "position_id": "front", "unknown": 1 }), "unknown"),
        ] {
            let (status, response) = patch_positions(&state, &[("project", "demo")], &body).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body={body} resp={response}"
            );
            let message = response["error"]["message"].as_str().unwrap_or("");
            assert!(
                message.contains(needle),
                "expected {needle:?} in error message: {response}"
            );
        }
        let (status, response) = patch_positions(
            &state,
            &[("project", "demo")],
            &json!({ "position_id": "missing", "label": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "resp={response}");
        assert_eq!(
            response["error"]["code"],
            json!(E_MEASURE_POSITIONS_POSITION_NOT_FOUND)
        );
        let (status, response) = patch_positions(
            &state,
            &[("project", "other")],
            &json!({ "position_id": "front", "label": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "resp={response}");
        let stored: Value = serde_json::from_slice(
            &fs::read(
                project_root(temp.path(), "demo")
                    .join(PROJECT_MEASUREMENT_DIR)
                    .join(PROJECT_MEASUREMENT_INDEX),
            )
            .expect("read index"),
        )
        .expect("index json");
        assert_eq!(
            stored, original,
            "rejected patches must not change stored index"
        );
    }

    #[tokio::test]
    async fn patch_syncs_matching_layout_plan_metadata_and_ignores_unplanned_position() {
        let temp = TempDir::new("patch-layout");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![
                with_position(capture(0), "front", Some("Old"), Some("design"), Some(1.0)),
                with_position(capture(1), "side", Some("Side"), Some("design"), Some(1.0)),
            ],
        );
        write_index(temp.path(), "demo", &original);
        let layout_path = layout_plan_path(&project_root(temp.path(), "demo"));
        fs::create_dir_all(layout_path.parent().expect("layout parent")).expect("measurement dir");
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "layout_id": "living",
            "positions": [
                {"position_id": "front", "label": "Old", "role": "design", "weight": 1.0, "physical_point_id": "front"},
                {"position_id": "rear", "label": "Rear", "role": "design", "weight": 0.5, "physical_point_id": "rear"}
            ]
        });
        fs::write(
            &layout_path,
            serde_json::to_vec_pretty(&plan).expect("plan json"),
        )
        .expect("write plan");
        let (status, body) = patch_positions(
            &state,
            &[("project", "demo")],
            &json!({
                "position_id": "front",
                "label": "  Front Left  ",
                "role": "validation",
                "weight": 0.75,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "patch failed: {body}");
        assert_eq!(body["layout_updated"], json!(true));
        let layout_positions = body["layout"]["positions"]
            .as_array()
            .expect("layout positions");
        let front = layout_positions
            .iter()
            .find(|p| p["position_id"] == "front")
            .expect("layout front");
        assert_eq!(front["label"], json!("Front Left"));
        assert_eq!(front["role"], json!("validation"));
        assert_eq!(front["weight"], json!(0.75));
        let rear = layout_positions
            .iter()
            .find(|p| p["position_id"] == "rear")
            .expect("layout rear");
        assert_eq!(rear["label"], json!("Rear"));
        assert_eq!(rear["role"], json!("design"));
        assert_eq!(rear["weight"], json!(0.5));
        let stored_layout: Value =
            serde_json::from_slice(&fs::read(&layout_path).expect("read layout"))
                .expect("layout json");
        assert_eq!(stored_layout["positions"], body["layout"]["positions"]);

        let (status, body) = patch_positions(
            &state,
            &[("project", "demo")],
            &json!({ "position_id": "side", "label": "Side Right" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "unplanned patch failed: {body}");
        assert_eq!(body["layout_updated"], json!(false));
        assert_eq!(body["layout"]["positions"], stored_layout["positions"]);
    }

    #[tokio::test]
    async fn patch_rejects_layout_conflict_without_writing_either_file() {
        let temp = TempDir::new("patch-layout-conflict");
        let state = test_state(temp.path());
        let original = index(
            "demo",
            vec![with_position(
                capture(0),
                "front",
                Some("Front"),
                Some("design"),
                Some(1.0),
            )],
        );
        write_index(temp.path(), "demo", &original);
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        let layout_path = measurement_dir.join(LAYOUT_PLAN_FILE);
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "design", "weight": 1.0, "physical_point_id": "front"}
            ]
        });
        let plan_bytes = serde_json::to_vec_pretty(&plan).expect("plan json");
        fs::write(&layout_path, &plan_bytes).expect("write plan");
        let index_bytes = fs::read(&index_path).expect("read index bytes");
        let (status, body) = patch_positions(
            &state,
            &[("project", "demo")],
            &json!({ "position_id": "front", "role": "validation" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "patch resp: {body}");
        assert_eq!(
            body["error"]["code"],
            json!(E_MEASURE_POSITIONS_LAYOUT_CONFLICT)
        );
        assert_eq!(fs::read(&index_path).expect("index bytes"), index_bytes);
        assert_eq!(fs::read(&layout_path).expect("layout bytes"), plan_bytes);
    }

    async fn delete_positions(
        state: &Arc<DaemonState>,
        params: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut query = HashMap::new();
        for (key, value) in params {
            query.insert((*key).to_string(), (*value).to_string());
        }
        let response =
            delete_measurement_positions(State(Arc::clone(state)), Ok(Query(query))).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("response body");
        let body = serde_json::from_slice(&bytes).expect("response json");
        (status, body)
    }

    #[tokio::test]
    async fn delete_removes_position_captures_and_unshared_artifacts_only() {
        let temp = TempDir::new("delete");
        let state = test_state(temp.path());
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(measurement_dir.join("captures")).expect("captures dir");
        let mut shared = capture(3);
        shared["artifact"] = json!("captures/ch0.wav");
        let original = index(
            "demo",
            vec![
                with_position(
                    capture(0),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(1.0),
                ),
                with_position(
                    capture(1),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(1.0),
                ),
                with_position(capture(2), "rear", Some("Rear"), Some("design"), Some(1.0)),
                shared,
            ],
        );
        write_index(temp.path(), "demo", &original);
        for name in ["ch0.wav", "ch1.wav", "ch2.wav"] {
            fs::write(measurement_dir.join("captures").join(name), b"audio")
                .expect("artifact file");
        }
        let (status, body) =
            delete_positions(&state, &[("project", "demo"), ("position_id", "front")]).await;
        assert_eq!(status, StatusCode::OK, "delete failed: {body}");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["removed_captures"], json!(2));
        assert_eq!(body["removed_files"], json!(1));
        assert_eq!(body["kept_shared_files"], json!(1));
        assert_eq!(body["missing_files"], json!(0));
        assert_eq!(body["file_removal_errors"], json!([]));
        let positions = body["positions"].as_array().expect("positions");
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0]["position_id"], json!("rear"));
        assert_eq!(body["unpositioned_channels"], json!([3]));
        assert!(
            !measurement_dir.join("captures/ch1.wav").exists(),
            "unshared front capture file must be removed"
        );
        assert!(
            measurement_dir.join("captures/ch0.wav").exists(),
            "artifact still referenced by legacy capture must be kept"
        );
        assert!(measurement_dir.join("captures/ch2.wav").exists());
        let stored: Value = serde_json::from_slice(
            &fs::read(measurement_dir.join(PROJECT_MEASUREMENT_INDEX)).expect("read index"),
        )
        .expect("index json");
        assert_eq!(stored["captures"].as_array().expect("captures").len(), 2);
        assert_eq!(stored["captures"][0], original["captures"][2]);
        assert_eq!(stored["captures"][1], original["captures"][3]);
    }

    #[tokio::test]
    async fn delete_refuses_last_captures_and_reports_invalid_requests() {
        let temp = TempDir::new("delete-last");
        let state = test_state(temp.path());
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(measurement_dir.join("captures")).expect("captures dir");
        let original = index(
            "demo",
            vec![with_position(capture(0), "front", None, None, None)],
        );
        write_index(temp.path(), "demo", &original);
        fs::write(measurement_dir.join("captures/ch0.wav"), b"audio").expect("artifact");
        let (status, body) =
            delete_positions(&state, &[("project", "demo"), ("position_id", "front")]).await;
        assert_eq!(status, StatusCode::CONFLICT, "resp={body}");
        assert_eq!(
            body["error"]["code"],
            json!(E_MEASURE_POSITIONS_LAST_CAPTURES)
        );
        let stored: Value = serde_json::from_slice(
            &fs::read(measurement_dir.join(PROJECT_MEASUREMENT_INDEX)).expect("read index"),
        )
        .expect("index json");
        assert_eq!(stored, original, "refused delete must not change index");
        assert!(
            measurement_dir.join("captures/ch0.wav").exists(),
            "refused delete must not remove artifacts"
        );
        for (params, needle) in [
            (vec![("project", "demo")], "position_id"),
            (
                vec![("project", "demo"), ("position_id", "../x")],
                "position_id",
            ),
            (
                vec![
                    ("project", "demo"),
                    ("position_id", "front"),
                    ("extra", "1"),
                ],
                "extra",
            ),
            (
                vec![
                    ("project", "demo"),
                    ("position_id", "front"),
                    ("remove_layout_position", "maybe"),
                ],
                "remove_layout_position",
            ),
        ] {
            let (status, body) = delete_positions(&state, &params).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "params={params:?} resp={body}"
            );
            let message = body["error"]["message"].as_str().unwrap_or("");
            assert!(message.contains(needle), "expected {needle:?}: {body}");
        }
        let (status, body) =
            delete_positions(&state, &[("project", "demo"), ("position_id", "missing")]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "resp={body}");
        assert_eq!(
            body["error"]["code"],
            json!(E_MEASURE_POSITIONS_POSITION_NOT_FOUND)
        );
    }

    #[tokio::test]
    async fn delete_with_remove_layout_position_updates_valid_layout_plan() {
        let temp = TempDir::new("delete-layout");
        let state = test_state(temp.path());
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(measurement_dir.join("captures")).expect("captures dir");
        for ch in 0..3 {
            fs::write(
                measurement_dir.join(format!("captures/ch{ch}.wav")),
                b"audio",
            )
            .expect("artifact");
        }
        let original = index(
            "demo",
            vec![
                with_position(
                    capture(0),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(1.0),
                ),
                with_position(capture(1), "rear", Some("Rear"), Some("design"), Some(0.5)),
                capture(2),
            ],
        );
        write_index(temp.path(), "demo", &original);
        let layout_path = measurement_dir.join(LAYOUT_PLAN_FILE);
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "design", "weight": 1.0, "physical_point_id": "front"},
                {"position_id": "rear", "label": "Rear", "role": "design", "weight": 0.5, "physical_point_id": "rear"}
            ]
        });
        fs::write(
            &layout_path,
            serde_json::to_vec_pretty(&plan).expect("plan json"),
        )
        .expect("write plan");
        let (status, body) = delete_positions(
            &state,
            &[
                ("project", "demo"),
                ("position_id", "front"),
                ("remove_layout_position", "true"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "delete failed: {body}");
        assert_eq!(body["layout_updated"], json!(true));
        let layout_positions = body["layout"]["positions"]
            .as_array()
            .expect("layout positions");
        assert_eq!(layout_positions.len(), 1);
        assert_eq!(layout_positions[0]["position_id"], json!("rear"));
        let stored_layout: Value =
            serde_json::from_slice(&fs::read(&layout_path).expect("layout")).expect("layout json");
        assert_eq!(stored_layout["positions"], json!(layout_positions));
        assert!(!measurement_dir.join("captures/ch0.wav").exists());
        // 默认（不传 remove_layout_position）只删测量采集，不再改布局计划；剩余 rear 布局保留。
        let (status, body) =
            delete_positions(&state, &[("project", "demo"), ("position_id", "rear")]).await;
        assert_eq!(status, StatusCode::OK, "default delete failed: {body}");
        assert_eq!(body["layout_updated"], json!(false));
        assert_eq!(body["layout"]["positions"], json!(layout_positions));
        assert_eq!(body["layout"]["positions"][0]["position_id"], json!("rear"));
    }

    #[tokio::test]
    async fn delete_with_remove_layout_position_refuses_invalid_layout_without_writes() {
        let temp = TempDir::new("delete-layout-conflict");
        let state = test_state(temp.path());
        let measurement_dir = project_root(temp.path(), "demo").join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(measurement_dir.join("captures")).expect("captures dir");
        fs::write(measurement_dir.join("captures/ch0.wav"), b"audio").expect("artifact");
        let original = index(
            "demo",
            vec![
                with_position(
                    capture(0),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(1.0),
                ),
                capture(1),
            ],
        );
        write_index(temp.path(), "demo", &original);
        let index_path = measurement_dir.join(PROJECT_MEASUREMENT_INDEX);
        let layout_path = measurement_dir.join(LAYOUT_PLAN_FILE);
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "design", "weight": 1.0, "physical_point_id": "front"}
            ]
        });
        let plan_bytes = serde_json::to_vec_pretty(&plan).expect("plan json");
        fs::write(&layout_path, &plan_bytes).expect("write plan");
        let index_bytes = fs::read(&index_path).expect("index bytes");
        let (status, body) = delete_positions(
            &state,
            &[
                ("project", "demo"),
                ("position_id", "front"),
                ("remove_layout_position", "true"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "resp={body}");
        assert_eq!(
            body["error"]["code"],
            json!(E_MEASURE_POSITIONS_LAYOUT_CONFLICT)
        );
        assert_eq!(fs::read(&index_path).expect("index bytes"), index_bytes);
        assert_eq!(fs::read(&layout_path).expect("layout bytes"), plan_bytes);
        assert!(
            measurement_dir.join("captures/ch0.wav").exists(),
            "refused delete must not remove artifacts"
        );
    }

    #[test]
    fn artifact_path_validation_rejects_escapes_and_symlink_dirs_are_outside_root() {
        assert_eq!(
            safe_measurement_artifact_path("captures/ch0.wav"),
            Some(PathBuf::from("captures/ch0.wav"))
        );
        for bad in [
            "",
            ".",
            "..",
            "../escape.wav",
            "captures/../../escape.wav",
            "/abs.wav",
            "captures/./ch0.wav",
            "captures/../ch0.wav",
        ] {
            assert_eq!(safe_measurement_artifact_path(bad), None, "{bad:?}");
        }
        let root = Path::new("C:\\state\\projects\\demo\\measurement");
        assert!(root.join("captures").starts_with(root));
        assert!(!root.parent().unwrap().join("outside").starts_with(root));
    }

    #[test]
    fn artifact_removal_only_accepts_regular_files_inside_measurement_root() {
        let temp = TempDir::new("artifact");
        let root = fs::canonicalize(temp.path()).expect("canonical root");
        fs::create_dir_all(root.join("captures")).expect("captures dir");
        let file = root.join("captures/ch0.wav");
        fs::write(&file, b"wav").expect("write artifact");
        assert_eq!(
            remove_measurement_artifact(&file, &root, "captures/ch0.wav"),
            ArtifactRemoval::Removed
        );
        assert!(!file.exists());
        assert_eq!(
            remove_measurement_artifact(
                &root.join("captures/missing.wav"),
                &root,
                "captures/missing.wav"
            ),
            ArtifactRemoval::Missing
        );
        let unrelated_root = root.join("other");
        fs::create_dir_all(&unrelated_root).expect("other dir");
        let outside = unrelated_root.join("ch0.wav");
        fs::write(&outside, b"wav").expect("write outside");
        assert!(matches!(
            remove_measurement_artifact(&outside, &root.join("captures"), "other/ch0.wav"),
            ArtifactRemoval::Rejected(_)
        ));
        assert!(outside.exists());
        let directory = root.join("captures/dir.wav");
        fs::create_dir(&directory).expect("artifact dir");
        assert!(matches!(
            remove_measurement_artifact(&directory, &root, "captures/dir.wav"),
            ArtifactRemoval::Rejected(_)
        ));
    }

    #[test]
    fn resolve_measurement_position_metadata_fills_missing_fields_from_layout() {
        let temp = TempDir::new("resolve-position");
        let project_dir = project_root(temp.path(), "demo");
        let layout_path = layout_plan_path(&project_dir);
        fs::create_dir_all(layout_path.parent().expect("layout parent")).expect("measurement dir");
        let plan = json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "front", "label": "Front", "role": "validation", "weight": 0.75, "physical_point_id": "front"},
                {"position_id": "bare", "label": null, "role": "design", "weight": 1.0, "physical_point_id": "bare"}
            ]
        });
        fs::write(
            &layout_path,
            serde_json::to_vec_pretty(&plan).expect("plan json"),
        )
        .expect("write plan");
        let resolved = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("front"),
            None,
            None,
            None,
        )
        .expect("resolve missing fields");
        assert_eq!(
            resolved,
            (
                Some("validation".to_string()),
                Some("Front".to_string()),
                Some(0.75)
            )
        );
        // 显式给出且仅空白差异的 label 仍按布局规范化值返回。
        let matching = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("front"),
            Some("validation"),
            Some("  Front  "),
            Some(0.75),
        )
        .expect("matching fields");
        assert_eq!(matching.1, Some("Front".to_string()));
        // 布局 label=null 且省略 label -> 保持 None；role/weight 按布局补齐。
        let bare = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("bare"),
            None,
            None,
            None,
        )
        .expect("bare position");
        assert_eq!(bare, (Some("design".to_string()), None, Some(1.0)));
        // 矛盾字段必须 400。
        let error = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("front"),
            Some("design"),
            None,
            None,
        )
        .expect_err("contradictory role must fail");
        assert_eq!(error.code(), "invalid_request");
        let error = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("front"),
            None,
            Some("Other"),
            None,
        )
        .expect_err("contradictory label must fail");
        assert_eq!(error.code(), "invalid_request");
        let error = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("front"),
            None,
            None,
            Some(0.5),
        )
        .expect_err("contradictory weight must fail");
        assert_eq!(error.code(), "invalid_request");
        let error = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("missing"),
            None,
            None,
            None,
        )
        .expect_err("undeclared position must fail");
        assert_eq!(error.code(), "invalid_request");
        // 无布局计划：保持调用方原值，不强制迁移。
        fs::remove_file(&layout_path).expect("remove layout");
        let passthrough = resolve_measurement_position_metadata(
            &project_dir,
            "demo",
            Some("front"),
            Some("design"),
            Some(" Custom "),
            Some(1.25),
        )
        .expect("no layout passthrough");
        assert_eq!(
            passthrough,
            (
                Some("design".to_string()),
                Some(" Custom ".to_string()),
                Some(1.25)
            )
        );
    }

    #[test]
    fn schema_is_stable() {
        assert_eq!(
            MEASURE_POSITIONS_SCHEMA,
            "khaen-calibration-measure-positions/v1"
        );
        assert_ne!(
            E_MEASURE_POSITIONS_PROJECT_NOT_FOUND,
            E_MEASURE_POSITIONS_NOT_FOUND
        );
    }

    #[test]
    fn legacy_index_lists_all_channels_as_unpositioned() {
        // 分析索引拒绝重复的 legacy 通道；三条不同通道验证升序去重输出。
        let index = parsed("demo", vec![capture(2), capture(0), capture(1)]);
        let listing = summarize_positions(&index);
        assert_eq!(listing.project, "demo");
        assert_eq!(listing.mode, "legacy");
        assert!(listing.positions.is_empty());
        assert_eq!(listing.unpositioned_channels, vec![0, 1, 2]);
        assert_eq!(
            build_positions_body(&index),
            json!({
                "schema": MEASURE_POSITIONS_SCHEMA,
                "project": "demo",
                "mode": "legacy",
                "positions": [],
                "unpositioned_channels": [0, 1, 2],
            })
        );
    }

    #[test]
    fn multipoint_groups_positions_sorted_with_raw_metadata() {
        // 索引顺序故意把 rear 放前面；输出必须按 position_id 排序（front < rear）。
        let index = parsed(
            "demo",
            vec![
                with_position(
                    capture(3),
                    "rear",
                    Some("Rear"),
                    Some("validation"),
                    Some(0.5),
                ),
                with_position(capture(1), "front", None, Some("design"), Some(2.0)),
                with_position(capture(0), "front", Some("Front"), None, None),
                with_position(
                    capture(2),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(2.0),
                ),
            ],
        );
        let listing = summarize_positions(&index);
        assert_eq!(listing.mode, "multipoint");
        assert!(listing.unpositioned_channels.is_empty());
        assert_eq!(
            listing
                .positions
                .iter()
                .map(|position| position.position_id.as_str())
                .collect::<Vec<_>>(),
            vec!["front", "rear"]
        );
        let front = &listing.positions[0];
        assert_eq!(front.label.as_deref(), Some("Front"));
        assert_eq!(front.role.as_deref(), Some("design"));
        assert_eq!(front.weight, Some(2.0));
        assert_eq!(front.channels, vec![0, 1, 2]);
        assert_eq!(front.capture_count, 3);
        let rear = &listing.positions[1];
        assert_eq!(rear.label.as_deref(), Some("Rear"));
        assert_eq!(rear.role.as_deref(), Some("validation"));
        assert_eq!(rear.weight, Some(0.5));
        assert_eq!(rear.channels, vec![3]);
        assert_eq!(rear.capture_count, 1);
        let body = build_positions_body(&index);
        assert_eq!(body["schema"], json!(MEASURE_POSITIONS_SCHEMA));
        assert_eq!(body["mode"], json!("multipoint"));
        assert_eq!(body["positions"][0]["channels"], json!([0, 1, 2]));
        assert_eq!(body["positions"][0]["capture_count"], json!(3));
        assert_eq!(body["positions"][0]["weight"], json!(2.0));
        assert_eq!(body["positions"][1]["position_id"], json!("rear"));
    }

    #[test]
    fn missing_metadata_is_reported_as_null_not_invented() {
        let index = parsed(
            "demo",
            vec![with_position(capture(0), "front", None, None, None)],
        );
        let body = build_positions_body(&index);
        let position = &body["positions"][0];
        assert_eq!(position["position_id"], json!("front"));
        assert!(position["label"].is_null());
        assert!(position["role"].is_null());
        assert!(position["weight"].is_null());
        assert_eq!(position["channels"], json!([0]));
        assert_eq!(position["capture_count"], json!(1));
    }

    #[test]
    fn same_channel_at_distinct_positions_is_listed_for_each_position() {
        let index = parsed(
            "demo",
            vec![
                with_position(capture(0), "b", None, None, None),
                with_position(capture(0), "a", None, None, None),
            ],
        );
        let listing = summarize_positions(&index);
        assert_eq!(listing.mode, "multipoint");
        assert_eq!(listing.positions.len(), 2);
        assert_eq!(listing.positions[0].position_id, "a");
        assert_eq!(listing.positions[0].channels, vec![0]);
        assert_eq!(listing.positions[1].position_id, "b");
        assert_eq!(listing.positions[1].channels, vec![0]);
        assert_eq!(listing.positions[0].capture_count, 1);
        assert_eq!(listing.positions[1].capture_count, 1);
        assert!(listing.unpositioned_channels.is_empty());
    }

    #[test]
    fn mixed_index_reports_positions_and_unpositioned_channels_truthfully() {
        let index = parsed(
            "demo",
            vec![
                with_position(
                    capture(0),
                    "front",
                    Some("Front"),
                    Some("design"),
                    Some(1.0),
                ),
                capture(1),
                capture(3),
            ],
        );
        let body = build_positions_body(&index);
        assert_eq!(body["mode"], json!("multipoint"));
        assert_eq!(body["positions"].as_array().expect("positions").len(), 1);
        assert_eq!(body["positions"][0]["position_id"], json!("front"));
        assert_eq!(body["positions"][0]["capture_count"], json!(1));
        assert_eq!(body["unpositioned_channels"], json!([1, 3]));
    }

    #[tokio::test]
    async fn handler_requires_valid_project_query_with_400() {
        let temp = TempDir::new("query");
        let state = test_state(temp.path());
        for params in [
            vec![],
            vec![("project", "")],
            vec![("project", "  ")],
            vec![("project", "../escape")],
            vec![("project", "a/b")],
            vec![("project", "a\\b")],
        ] {
            let (status, body) = get_positions(&state, &params).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "params: {params:?}");
            assert_eq!(body["error"]["code"], json!(code::INVALID_REQUEST));
            assert_eq!(body["error"]["details"]["field"], json!("project"));
            assert!(body["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()));
        }
        let (status, body) = get_positions(&state, &[("project", "demo"), ("extra", "1")]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], json!(code::INVALID_REQUEST));
        assert_eq!(body["error"]["details"]["field"], json!("extra"));
    }

    #[tokio::test]
    async fn handler_reports_missing_project_and_missing_index_as_404() {
        let temp = TempDir::new("notfound");
        let state = test_state(temp.path());
        let (status, body) = get_positions(&state, &[("project", "ghost")]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body["error"]["code"],
            json!(E_MEASURE_POSITIONS_PROJECT_NOT_FOUND)
        );
        assert_eq!(body["error"]["details"]["project"], json!("ghost"));

        fs::create_dir_all(project_root(temp.path(), "empty")).expect("project dir");
        let (status, body) = get_positions(&state, &[("project", "empty")]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], json!(E_MEASURE_POSITIONS_NOT_FOUND));
        assert_eq!(body["error"]["details"]["project"], json!("empty"));
    }

    #[tokio::test]
    async fn handler_maps_malformed_index_to_structured_analysis_error() {
        let temp = TempDir::new("malformed");
        let state = test_state(temp.path());
        let dir = project_root(temp.path(), "broken").join(PROJECT_MEASUREMENT_DIR);
        fs::create_dir_all(&dir).expect("measurement dir");
        let index_path = dir.join(PROJECT_MEASUREMENT_INDEX);

        // 非法 JSON。
        fs::write(&index_path, b"{not json").expect("write malformed json");
        let (status, body) = get_positions(&state, &[("project", "broken")]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], json!(E_ANALYSIS_MEASUREMENT));
        assert_eq!(body["error"]["details"]["project"], json!("broken"));

        // 合法 JSON 但索引校验失败（未知 schema）。
        fs::write(
            &index_path,
            serde_json::to_vec(&json!({
                "schema": "not-a-capture-index",
                "project": "broken",
                "captures": [],
            }))
            .expect("bad schema json"),
        )
        .expect("write bad schema");
        let (status, body) = get_positions(&state, &[("project", "broken")]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], json!(E_ANALYSIS_MEASUREMENT));
        assert!(body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("is not")));
    }

    #[tokio::test]
    async fn handler_returns_saved_positions_after_refresh() {
        let temp = TempDir::new("ok");
        let state = test_state(temp.path());
        write_index(
            temp.path(),
            "demo",
            &index(
                "demo",
                vec![
                    with_position(
                        capture(3),
                        "rear",
                        Some("Rear"),
                        Some("validation"),
                        Some(0.5),
                    ),
                    with_position(
                        capture(0),
                        "front",
                        Some("Front"),
                        Some("design"),
                        Some(2.0),
                    ),
                    with_position(
                        capture(1),
                        "front",
                        Some("Front"),
                        Some("design"),
                        Some(2.0),
                    ),
                ],
            ),
        );
        let (status, body) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["schema"], json!(MEASURE_POSITIONS_SCHEMA));
        assert_eq!(body["project"], json!("demo"));
        assert_eq!(body["mode"], json!("multipoint"));
        assert_eq!(body["positions"].as_array().expect("positions").len(), 2);
        assert_eq!(body["positions"][0]["position_id"], json!("front"));
        assert_eq!(body["positions"][0]["channels"], json!([0, 1]));
        assert_eq!(body["positions"][0]["capture_count"], json!(2));
        assert_eq!(body["positions"][1]["position_id"], json!("rear"));
        assert_eq!(body["positions"][1]["role"], json!("validation"));
        assert_eq!(body["positions"][1]["weight"], json!(0.5));
        assert_eq!(body["unpositioned_channels"], json!([]));

        // 第二次调用结果相同：再次读盘得到同一份列表（幂等只读）。
        let (status2, body2) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(body2, body);
    }

    #[tokio::test]
    async fn handler_rejects_index_belonging_to_another_project() {
        let temp = TempDir::new("mismatch");
        let state = test_state(temp.path());
        write_index(
            temp.path(),
            "demo",
            &index(
                "other",
                vec![with_position(capture(0), "front", None, None, None)],
            ),
        );
        let (status, body) = get_positions(&state, &[("project", "demo")]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], json!(E_ANALYSIS_MEASUREMENT));
        assert_eq!(body["error"]["details"]["project"], json!("demo"));
        assert_eq!(body["error"]["details"]["index_project"], json!("other"));
    }

    #[test]
    fn layout_validation_accepts_single_design_only_and_rejects_fake_validation_points() {
        let single = validate_layout_plan(&json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [{"position_id": "MLP", "label": "Main listening position"}]
        }))
        .expect("single design-only layout is valid");
        assert_eq!(single["layout_id"], json!("single"));
        assert_eq!(single["positions"][0]["role"], json!("design"));
        assert_eq!(single["positions"][0]["weight"], json!(1.0));

        // 同一物理点换个 position_id 冒充 validation：必须拒绝（重测≠第二个验证点）。
        let duplicate_physical = validate_layout_plan(&json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "D1", "label": "Seat", "role": "design", "physical_point_id": "seat-a"},
                {"position_id": "V1", "label": "Seat retake", "role": "validation", "physical_point_id": "seat-a"}
            ]
        }))
        .expect_err("same physical point cannot be both design and validation");
        assert_eq!(duplicate_physical.code(), code::INVALID_REQUEST);
        assert_eq!(
            duplicate_physical.details()["field"],
            json!("positions[1].physical_point_id")
        );

        // 只有 validation、没有 design：拒绝。
        assert!(validate_layout_plan(&json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [{"position_id": "V1", "role": "validation"}]
        }))
        .is_err());

        // 真正的多点 design + 可选 validation 合法；不要求 holdout。
        let multi = validate_layout_plan(&json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "layout_id": "multi",
            "positions": [
                {"position_id": "D1", "label": "Left seat", "role": "design", "weight": 1.0},
                {"position_id": "D2", "label": "Right seat", "role": "design", "weight": 0.5}
            ]
        }))
        .expect("multi design-only without holdout is valid");
        assert_eq!(multi["layout_id"], json!("multi"));

        // 重复 position_id 拒绝。
        assert!(validate_layout_plan(&json!({
            "schema": LAYOUT_PLAN_SCHEMA,
            "positions": [
                {"position_id": "D1", "label": "Seat 1"},
                {"position_id": "D1", "label": "Seat 2"}
            ]
        }))
        .is_err());
    }
}
