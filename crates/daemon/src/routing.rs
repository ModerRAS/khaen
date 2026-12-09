//! GET /api/routing（T92）：只读路由矩阵（WebUI 路由页的数据源）。
//!
//! 响应形状（新加法端点，既有端点不变）：
//! {ok, schema, rows:[{id,label}], columns:[{id,label}], crosspoints:[{from,to,gain_db,polarity,delay_ms,muted}],
//! reasons:{字段路径:原因}, source}。
//!
//! 数据来源只有既有真实来源，不编数值（AGENTS.md `5）：
//! - **rt-host channels status**（`channels_status` op，经 `host_link` 控制 socket；主来源）：
//!   `current.content_channels` = 内容声道数（矩阵行），`current.channels` = 输出通道数（DAC 列），
//!   `input_mode` 只用于给内容声道挑角色名的来源。`source="rt-host-channels-status"`。
//! - **daemon 方案库的解码方案结构**（`plan_store`；prepare/upload 时解码的 ABI v3 元数据，
//!   与 POST /api/plan/inspect 读同一份 `PlanRecord`）：按 rt-host 控制 status 报告的
//!   `graph_id` 关联，取 `content.in_channels`（行）与 `routing.dac_channels`（列）。
//!   只有 channels status 整体不可用（socket 断 / 旧 rt-host 不支持该 op / process 目标）时才用。
//!   `source="plan-inspect"`。
//! - 两者都没有：`rows`/`columns` 空数组、`source=null`，并按字段路径写 `reasons`。
//!
//! 一次响应只用一个来源（不混拼）：来源优先级如上；行/列都取自同一个来源，缺哪一侧就
//! 空数组 + `reasons`，不拿另一个来源的值补半张矩阵（来源标注会失真）。
//!
//! **crosspoints 恒为空数组**：现有任何来源都不报“每个交点的 gain_db/polarity/delay_ms/muted”——
//! 方案 ABI v3 的 routing 段只有 (lane, dac) 连通性（`khaen_core::plan::RoutingSection`），
//! rt-host 的 `readback.routing` 与 channels status 也只报 lane->DAC 绑定与 AES67 map；
//! per-lane 的 gain/polarity/delay 在方案 protection 段，是 lane 级处理值，**不是**
//! 内容声道 -> DAC 的交点值。所以这里如实给空数组 + `reasons.crosspoints`，
//! **绝不用 0.0 dB / normal / 0 ms 假填**。页面要看当前 lane -> DAC 连通性请用
//! GET /api/channels 的 `mapping`（同一条路径的既有来源）。
//!
//! `rows[i].label` 的来源：daemon audio profile 里**运行中输入模式对应的已启用输入源**的
//! 通道角色（`sources[].channels[].role`，与 /api/channels 的加法字段 `input_roles` 同源）。
//! profile 不可读 / 输入模式未知 / 该源没有角色时 `label=null` + `reasons["rows.labels"]`，
//! 绝不按“lane i -> DAC i”之类的约定猜名字。`columns[i].label` 是生成式显示名 `DAC <i>`
//! （下标是真数据，不是编造值）。
//!
//! # 新契约字段（API-SPEC v9/v10，做加法，旧字段一个不删）
//!
//! 模型的 `content` / `channels` / `cells` 经 `model::routing_view` 合并进同一个响应：
//! `graph_id`、`version`（= `config_version`）、`inputs[]`（内容声道对象
//! `{id, source, label}`，source 形如 `motu:0` 的流内通道）、`outputs[]`（`motu:N`
//! 字符串）、`cells[{in_channel, out_channel, gain_db, connected}]`、`pending_draft: null`、
//! `latency{...}`。
//!
//! - **默认空路由表不是错误**：model.json 不存在 / 没有格子时 `cells: []` + HTTP 200 +
//!   `reasons.routing = "尚未配置任何路由"`，绝不 404/500/null。
//! - `gain_db` 是 `Cell::display_gain_db()`：断开（`connected:false`）时返回
//!   `last_connected_gain_db`，不是 null；断开只由 `connected:false` 表达。
//! - `latency` 用 §3.15 的三段公式（crossover → matrix → protection，total 相加），
//!   `total_ms` 用**同一份** channels status 快照里的 `current.plan_rate`；拿不到就是
//!   null + `reasons.latency`，不假定 48000 Hz。
//!
//! 认证：路由在 `lib.rs::router` 里注册，挂在全局 `auth::guard` 中间件之下，与其它 /api
//! 端点同一守卫（未登录 401；GET 不需要 CSRF 头）；本模块不重复实现认证。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api_error::ApiError;
use crate::audio_profile::model::{AudioProfile, SourceKind, SpeakerRole};
use crate::audio_profile::store::CurrentProfile;
use crate::host_link::{LinkSnapshot, WireReply};
use crate::model::ApiError as ModelError;
use crate::model::{self, routing_view};
use crate::DaemonState;

/// `/api/routing` 响应的 schema。
pub const SCHEMA: &str = "khaen-routing/v1";
/// `source`：行/列来自 rt-host channels status（主来源）。
pub const SOURCE_CHANNELS_STATUS: &str = "rt-host-channels-status";
/// `source`：行/列来自 daemon 方案库的解码方案结构（与 /api/plan/inspect 同源的回退）。
pub const SOURCE_PLAN_INSPECT: &str = "plan-inspect";
/// process 目标（`KHAEN_RT_TARGET=process`）没有 rt-host channels status 的原因（稳定文案）。
pub const PROCESS_TARGET_REASON: &str = "KHAEN_RT_TARGET=process: control ops act on the daemon process-internal engine, which has no rt-host channels status and no data-plane routing matrix; /api/routing only reads the real rt-host data plane";
/// crosspoints 为空数组的原因（稳定文案；绝不 0.0 假填）。
pub const CROSSPOINTS_REASON: &str = "no source reports a per-crosspoint routing matrix: the ABI v3 plan routing section only carries lane -> DAC connectivity (dac_channels + routes[lane,dac]) and the rt-host channels status / control status readback report only that routing table plus the AES67 input map; per-lane gain/polarity/delay live in the plan protection section and are not content-channel -> DAC crosspoint values, so crosspoints stays empty instead of being filled with 0 dB / normal / 0 ms placeholders (current lane -> DAC connectivity is available from GET /api/channels mapping)";
/// 行/列主来源不可用、方案库也关联不到时的公共说明片段。
const NO_PLAN_RECORD: &str =
    "no decoded plan record in the daemon plan library is associated with it";
/// 模型里一条路由格子都没有时的原因（**默认空路由表不是错误**，HTTP 仍 200）。
pub const NO_ROUTING_CONFIGURED: &str = "尚未配置任何路由";
/// 拿不到当前 plan 采样率时的 latency 原因（绝不假定 48000 Hz）。
pub const NO_PLAN_RATE: &str = "the rt-host channels status does not report current.plan_rate, so the derived latency cannot be converted to milliseconds with the live plan rate; the daemon does not assume 48000 Hz and reports latency=null instead";

/// 组装 /api/routing 路由（挂到全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new()
        .route("/api/routing", get(get_routing).put(put_routing))
        // 预设：只是往 cells 写条目的语法糖，落地走与 PUT 相同的管线。
        .route("/api/routing:preset", axum::routing::post(preset_routing))
}

/// PUT /api/routing：整表替换（乐观锁 + request_id 幂等 + 块边界落地）。
pub(crate) async fn put_routing(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> Response {
    let worker = Arc::clone(&state);
    // 编译 + prepare/commit 都是阻塞路径：放到 blocking 线程池。
    match tokio::task::spawn_blocking(move || put_routing_sync(&worker, payload)).await {
        Ok(Ok(body)) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(join_error) => {
            ApiError::internal(format!("routing write task failed: {join_error}")).into_response()
        }
    }
}

/// GET /api/routing：只读路由矩阵（`ok` 恒 true；拿不到的字段空 + `reasons`，不 500）。
pub(crate) async fn get_routing(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    // socket 往返是阻塞 IO：放到 blocking 线程池，不卡 axum reactor（与 /api/status 同做法）。
    match tokio::task::spawn_blocking(move || compose(&worker)).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(join_error) => {
            ApiError::internal(format!("routing snapshot task failed: {join_error}"))
                .into_response()
        }
    }
}

/// channels_status 的探测结果：拿到文档，或拿不到的人读原因。
struct ChannelsProbe {
    /// rt-host 的 channels_status 响应体（拿到时）。
    document: Option<Value>,
    /// 没拿到的原因（拿到时为 None）。
    reason: Option<String>,
}

/// 聚合主体：同步（socket 往返），只读，不缓存。
fn compose(state: &DaemonState) -> Value {
    let snapshot = state.host_link().status_snapshot();
    let probe = probe_channels_status(state, &snapshot);
    // rt-host 控制 status 报的当前图 id（方案库关联键）；process/断链时为 None。
    let graph_id = match &snapshot {
        LinkSnapshot::Socket { status, .. } => status
            .get("graph_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    };
    let current = probe
        .document
        .as_ref()
        .and_then(|document| document.get("current"))
        .filter(|value| value.is_object());
    let input_mode = probe
        .document
        .as_ref()
        .and_then(|document| document.get("input_mode"))
        .and_then(Value::as_str)
        .map(str::to_string);

    // 1) 主来源：rt-host channels status 的 current。
    let mut rows = current.and_then(|current| channel_count(current.get("content_channels")));
    let mut columns = current.and_then(|current| channel_count(current.get("channels")));
    let mut source = if rows.is_some() || columns.is_some() {
        Some(SOURCE_CHANNELS_STATUS)
    } else {
        None
    };

    // 2) 回退：方案库按 graph_id 关联到的解码方案结构（channels status 整体不可用时才用）。
    let mut plan_record_used = false;
    if source.is_none() {
        if let Some(record) = graph_id
            .as_deref()
            .and_then(|graph_id| state.plans().plan_by_graph_id(graph_id))
        {
            rows = record.in_channels.filter(|count| *count > 0);
            columns = record.dac_channels.filter(|count| *count > 0);
            plan_record_used = rows.is_some() || columns.is_some();
            if plan_record_used {
                source = Some(SOURCE_PLAN_INSPECT);
            }
        }
    }

    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    // 行/列缺失原因：说明试过的来源与真实原因（不为了“好看”编通道数）。
    let plan_hint = if plan_record_used {
        String::new()
    } else {
        match &graph_id {
            Some(graph_id) => format!(
                "{NO_PLAN_RECORD} (graph_id {graph_id}: the plan library only holds plans prepared/uploaded through this daemon since it started)"
            ),
            None => format!(
                "{NO_PLAN_RECORD}: the rt-host control status does not report a live graph_id, so a decoded plan cannot be associated"
            ),
        }
    };
    let field_reason = |field: &str, what: &str| -> String {
        match probe.reason.as_deref() {
            Some(reason) => {
                format!("the rt-host channels status is unavailable ({reason}); {plan_hint}")
            }
            None => format!(
                "the rt-host channels status does not report a usable current.{field} (a positive {what} count); the {what} count is not fabricated"
            ),
        }
    };
    if rows.is_none() {
        reasons.insert(
            "rows".to_string(),
            field_reason("content_channels", "content channel"),
        );
    }
    if columns.is_none() {
        reasons.insert(
            "columns".to_string(),
            field_reason("channels", "output channel"),
        );
    }

    // 3) 行名：audio profile 的输入角色（只在 rows 真的有内容声道时才去挑名字）。
    let row_count = rows.unwrap_or(0);
    let labels = if row_count > 0 {
        content_channel_labels(state, input_mode.as_deref(), &mut reasons)
    } else {
        BTreeMap::new()
    };
    let named = labels
        .keys()
        .filter(|channel| **channel < row_count)
        .count();
    if row_count > 0 && named < usize::from(row_count) && !reasons.contains_key("rows.labels") {
        reasons.insert(
            "rows.labels".to_string(),
            format!(
                "the audio profile names {named} of {row_count} content channels; channels without a role keep label=null (no name is invented)"
            ),
        );
    }

    // 4) 来源为 null 时说明为什么整张矩阵都没有真值来源。
    let source = match source {
        Some(source) => Value::String(source.to_string()),
        None => {
            let channels_part = match probe.reason.as_deref() {
                Some(reason) => format!("the rt-host channels status is unavailable ({reason}); "),
                None => String::new(),
            };
            reasons.insert(
                "source".to_string(),
                format!("no routing matrix source is available: {channels_part}{plan_hint}"),
            );
            Value::Null
        }
    };

    // 5) 交点：没有 per-crosspoint 数据源 -> 恒空数组 + 原因（绝不 0.0 假填）。
    //    新契约的 per-crosspoint 真值是下面的 `cells`（来自 model.json）；旧字段保持原口径不变。
    reasons.insert("crosspoints".to_string(), CROSSPOINTS_REASON.to_string());

    // 6) 模型视图（新契约）：cells 是唯一真相，空表不是错误。
    let model_snapshot = state.model().snapshot();
    if let Some(error) = &model_snapshot.error {
        reasons.insert("model".to_string(), error.message());
    }
    let mut model = model_snapshot.model.clone();
    // columns 就是运行期 DAC 数：有它就别再发第二次 channels_status；没有（process 目标或
    // 旧 rt-host）才退回本地运行期探测。
    match columns {
        Some(dac_channels) => crate::model::ensure_structure_with(&mut model, dac_channels),
        None => crate::model::ensure_structure(state, &mut model),
    }
    let model = &model;
    if model.cells.is_empty() {
        reasons.insert("routing".to_string(), NO_ROUTING_CONFIGURED.to_string());
    }
    // lanes = DAC 数；模型没写（还没 seed）时用运行期 DAC 数，非分频 lane 也要补 D_max。
    let lanes = if model.dac_channels > 0 {
        model.dac_channels
    } else {
        columns.unwrap_or(0)
    };
    let plan_rate = current
        .and_then(|current| current.get("plan_rate"))
        .and_then(Value::as_u64)
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| *rate > 0);
    let latency = match plan_rate {
        Some(plan_rate) => {
            Some(model::compile::latency_of_model(model, lanes, plan_rate).to_json())
        }
        None => {
            reasons.insert("latency".to_string(), NO_PLAN_RATE.to_string());
            None
        }
    };
    // SPEC v26：graph_id 与 latency 必须来自**同一份** status 快照；有 graph_id 却没有延迟的
    // 响应会误导前端。latency 缺失时 graph_id 一并置 null（状态 unknown），不单独报一个图。
    let (reported_graph_id, graph_id_status) = match (&graph_id, &latency) {
        (Some(id), Some(_)) => (Some(id.clone()), "active"),
        (Some(_), None) => (None, "unknown"),
        (None, Some(_)) => (None, "pending"),
        (None, None) => (None, "unknown"),
    };
    let view = routing_view(model, reported_graph_id.as_deref(), latency);

    let mut body = json!({
        "ok": true,
        "schema": SCHEMA,
        "rows": rows_json(row_count, &labels),
        "columns": columns_json(columns.unwrap_or(0)),
        "crosspoints": Value::Array(Vec::new()),
        "reasons": reasons_json(&reasons),
        "source": source,
    });
    merge_object(&mut body, view);
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "graph_id_status".to_string(),
            Value::String(graph_id_status.to_string()),
        );
    }
    body
}

// ---------------------------------------------------------------------------
// POST /api/routing:preset：预设只往 cells 写条目
// ---------------------------------------------------------------------------

/// 预设名：中置下混。
pub const PRESET_CENTER_DOWNMIX: &str = "center_downmix";
/// 预设名：低音也送进炮。
pub const PRESET_LFE_ASSIGN: &str = "lfe_assign";
/// 预设名：把现有内容展开到所有**有角色**的输出。
pub const PRESET_FANOUT: &str = "fanout";
/// 全部合法预设（顺序固定）。
pub const PRESETS: [&str; 3] = [PRESET_CENTER_DOWNMIX, PRESET_LFE_ASSIGN, PRESET_FANOUT];

/// POST /api/routing:preset：把一个预设**写进 cells**，然后走与 PUT 完全相同的落地管线。
///
/// 语义（SPEC v14 / Lead 裁决）：预设只是“往 cells 里加条目”的语法糖，效果**只体现在 cells 里**；
/// 响应里不会出现 downmix_applied 之类的字段，也不会调用 audio_profile 的旧推导。
pub(crate) async fn preset_routing(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> Response {
    let worker = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || preset_routing_sync(&worker, payload)).await {
        Ok(Ok(body)) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(join_error) => {
            ModelError::internal(format!("routing preset task failed: {join_error}"))
                .into_response()
        }
    }
}

fn preset_routing_sync(state: &DaemonState, payload: Value) -> Result<Value, ModelError> {
    use crate::model::{MAX_CELL_GAIN_DB, MIN_CELL_GAIN_DB};

    // 与 PUT 同一条防线：预设在同一个 UI 区域，漏一个就还是打地鼠。
    // 未知顶层字段在解析最前面就拒（任何字段校验之前）。
    let object = payload.as_object().ok_or_else(|| {
        ModelError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "the request body must be a JSON object",
        )
    })?;
    crate::model::reject_unknown_fields(
        object,
        &["name", "expected_version", "request_id"],
        "POST /api/routing:preset",
        "applies one preset by writing cells (see GET /api/routing for the resulting table)",
    )?;
    let request_id = optional_request_id(object)?;
    if let Some(id) = &request_id {
        if let Some(replay) = state.model().replay(id) {
            return Ok(replay);
        }
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ModelError::new(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "missing field: name",
            )
            .with_field("name")
        })?
        .trim()
        .to_string();
    if !PRESETS.contains(&name.as_str()) {
        return Err(ModelError::invalid_range(
            "name",
            format!("unknown preset {name:?}; allowed: {PRESETS:?}"),
        ));
    }
    let snapshot = state.model().snapshot();
    if let Some(expected) = object.get("expected_version") {
        let expected = expected.as_u64().ok_or_else(|| {
            ModelError::invalid_range(
                "expected_version",
                "expected_version must be an integer config_version",
            )
        })?;
        if expected != snapshot.version() {
            return Err(ModelError::version_conflict(expected, snapshot.version()));
        }
    }
    let mut candidate = snapshot.model.clone();
    crate::model::ensure_structure(state, &mut candidate);

    let role_of = |id: &str| {
        candidate
            .channel(id)
            .and_then(|channel| channel.role.clone())
    };
    let mut cells = candidate.cells.clone();
    let mut added = 0usize;
    match name.as_str() {
        PRESET_CENTER_DOWNMIX => {
            // 中置内容也送到 L/R，各低 3 dB（-3 dB ≈ 等功率下混；下限 -60 表示“连接但静音”）。
            let centers: Vec<String> = candidate
                .channels
                .iter()
                .filter(|channel| channel.role.as_deref() == Some("C"))
                .map(|channel| channel.id.clone())
                .collect();
            let targets: Vec<String> = candidate
                .channels
                .iter()
                .filter(|channel| matches!(channel.role.as_deref(), Some("L") | Some("R")))
                .map(|channel| channel.id.clone())
                .collect();
            if centers.is_empty() || targets.is_empty() {
                return Err(ModelError::invalid_range(
                    "name",
                    "center_downmix needs a \"C\" channel and at least one \"L\"/\"R\" channel; assign those roles first",
                ));
            }
            for cell in candidate.cells.iter().filter(|cell| cell.connected) {
                if !centers.contains(&cell.out_channel) {
                    continue;
                }
                let gain = (cell.gain_db - 3.0).clamp(MIN_CELL_GAIN_DB, MAX_CELL_GAIN_DB);
                for target in &targets {
                    if add_cell(
                        &mut cells,
                        &cell.in_channel,
                        target,
                        gain,
                        snapshot.version(),
                    ) {
                        added += 1;
                    }
                }
            }
        }
        PRESET_LFE_ASSIGN => {
            // L/R 的内容也送进炮，**沿用原增益**（不衰减：+6 dB 来自同相求和，正确手段是给
            // L/R 加 HPF，压低炮反而让 LFE 内容少 6 dB）。
            let subs: Vec<String> = candidate
                .channels
                .iter()
                .filter(|channel| {
                    channel
                        .role
                        .as_deref()
                        .is_some_and(|role| crate::model::compile::is_sub_role(Some(role)))
                })
                .map(|channel| channel.id.clone())
                .collect();
            if subs.is_empty() {
                return Err(ModelError::invalid_range(
                    "name",
                    "lfe_assign needs a subwoofer channel (role LFE or SW*); assign that role first",
                ));
            }
            for cell in candidate.cells.iter().filter(|cell| cell.connected) {
                if !matches!(role_of(&cell.out_channel).as_deref(), Some("L") | Some("R")) {
                    continue;
                }
                for sub in &subs {
                    if add_cell(
                        &mut cells,
                        &cell.in_channel,
                        sub,
                        cell.gain_db,
                        snapshot.version(),
                    ) {
                        added += 1;
                    }
                }
            }
        }
        _ => {
            // fanout：只展开到**有角色**的输出（不展开到全部 22 路）。
            let targets: Vec<String> = candidate
                .channels
                .iter()
                .filter(|channel| channel.role.is_some())
                .map(|channel| channel.id.clone())
                .collect();
            if targets.is_empty() {
                return Err(ModelError::invalid_range(
                    "name",
                    "fanout needs at least one output channel with a role; assign roles first",
                ));
            }
            for cell in candidate.cells.iter().filter(|cell| cell.connected) {
                for target in &targets {
                    if add_cell(
                        &mut cells,
                        &cell.in_channel,
                        target,
                        cell.gain_db,
                        snapshot.version(),
                    ) {
                        added += 1;
                    }
                }
            }
            // 超过矩阵上限就整条拒绝（不许部分展开）。
            let limit = khaen_host::admission::AdmissionLimits::default().max_matrix_cells;
            if cells.len() as u64 > limit {
                return Err(ModelError::invalid_range(
                    "cells",
                    format!(
                        "fanout would need {} crosspoints, above the {limit}-crosspoint matrix limit; nothing was written (presets never apply partially)",
                        cells.len()
                    ),
                ));
            }
        }
    }
    candidate.cells = cells;
    candidate.normalize();
    let applied = crate::model::apply_model(state, candidate)?;
    let body = json!({
        "ok": true,
        "schema": SCHEMA,
        "version": applied.model.version,
        "config_version": applied.model.version,
        "graph_id": applied.graph_id,
        "apply_at": applied.apply_at,
        "changed": added,
        "cells": crate::model::cells_json(&applied.model),
        "latency": applied.latency,
        "pending_draft": Value::Null,
    });
    if let Some(id) = request_id {
        state.model().remember(&id, body.clone());
    }
    Ok(body)
}

/// 追加一条已连接的格子（已存在同 (in,out) 就跳过，绝不覆盖用户手调值）。
fn add_cell(
    cells: &mut Vec<crate::model::Cell>,
    in_channel: &str,
    out_channel: &str,
    gain_db: f64,
    version: u64,
) -> bool {
    if cells
        .iter()
        .any(|cell| cell.in_channel == in_channel && cell.out_channel == out_channel)
    {
        return false;
    }
    cells.push(crate::model::Cell {
        in_channel: in_channel.to_string(),
        out_channel: out_channel.to_string(),
        gain_db,
        connected: true,
        last_connected_gain_db: Some(gain_db),
        connected_at_version: Some(version),
    });
    true
}

// ---------------------------------------------------------------------------
// PUT /api/routing：整表替换
// ---------------------------------------------------------------------------

/// PUT /api/routing 的同步主体（写入语义见 API-SPEC `4）。
///
/// - request_id 幂等：命中就原样返回首次响应并补 duplicate:true，不再编译/下发；
/// - expected_version 乐观锁：与当前 config_version 不符 -> 409 version_conflict；
/// - cells 是**整表**：请求里的数组就是最终路由表，没出现的格子等于不存在；
/// - 校验失败（未知内容声道/输出通道、增益越界、重复格子）-> 422，且不做任何部分写入；
/// - 落地是 prepare -> commit 两阶段，版本只在 commit 成功后 +1。
fn put_routing_sync(state: &DaemonState, payload: Value) -> Result<Value, ModelError> {
    let object = payload.as_object().ok_or_else(|| {
        ModelError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "the request body must be a JSON object",
        )
    })?;
    // 未知顶层字段一律拒（契约样例多写一个 key 就会静默改变语义）。
    crate::model::reject_unknown_fields(
        object,
        &["cells", "expected_version", "request_id"],
        "PUT /api/routing",
        "replaces the whole table (send [] to clear)",
    )?;
    let request_id = optional_request_id(object)?;
    if let Some(id) = &request_id {
        if let Some(replay) = state.model().replay(id) {
            return Ok(replay);
        }
    }
    let snapshot = state.model().snapshot();
    if let Some(expected) = object.get("expected_version") {
        let expected = expected.as_u64().ok_or_else(|| {
            ModelError::invalid_range(
                "expected_version",
                "expected_version must be an integer config_version",
            )
        })?;
        if expected != snapshot.version() {
            return Err(ModelError::version_conflict(expected, snapshot.version()));
        }
    }
    let cells_value = object.get("cells").ok_or_else(|| {
        ModelError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "missing field: cells (PUT /api/routing replaces the whole table; send [] to clear it)",
        )
        .with_field("cells")
    })?;
    let mut base = snapshot.model.clone();
    crate::model::ensure_structure(state, &mut base);
    let cells = parse_cells(cells_value, &base)?;
    let changed = count_changed_cells(&snapshot.model.cells, &cells);
    let mut candidate = base;
    candidate.cells = cells;
    candidate.normalize();
    let applied = crate::model::apply_model(state, candidate)?;
    let body = json!({
        "ok": true,
        "schema": SCHEMA,
        "version": applied.model.version,
        "config_version": applied.model.version,
        "graph_id": applied.graph_id,
        "apply_at": applied.apply_at,
        "changed": changed,
        "cells": crate::model::cells_json(&applied.model),
        "latency": applied.latency,
        "pending_draft": Value::Null,
    });
    if let Some(id) = request_id {
        state.model().remember(&id, body.clone());
    }
    Ok(body)
}

/// request_id 字段（缺省/null 表示不做幂等；给了就必须是非空字符串）。
fn optional_request_id(object: &Map<String, Value>) -> Result<Option<String>, ModelError> {
    match object.get("request_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.trim().is_empty() => Ok(Some(id.trim().to_string())),
        Some(_) => Err(ModelError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "field request_id must be a non-empty string",
        )
        .with_field("request_id")),
    }
}

/// 解析并校验 cells（整表）。任何一条不合法都 422，且不做部分写入。
fn parse_cells(
    value: &Value,
    model: &crate::model::Model,
) -> Result<Vec<crate::model::Cell>, ModelError> {
    use crate::model::{Cell, MAX_CELL_GAIN_DB, MIN_CELL_GAIN_DB};
    let array = value.as_array().ok_or_else(|| {
        ModelError::invalid_range(
            "cells",
            "cells must be an array of {in_channel, out_channel, gain_db, connected}",
        )
    })?;
    let content_ids: Vec<&str> = model.content.iter().map(|c| c.id.as_str()).collect();
    let mut cells: Vec<Cell> = Vec::with_capacity(array.len());
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (index, entry) in array.iter().enumerate() {
        let field = format!("cells[{index}]");
        let object = entry.as_object().ok_or_else(|| {
            ModelError::invalid_range(field.to_string(), "each cell must be an object")
        })?;
        // 请求侧同时接受 in/out 别名（前端 SPEC 用过这两个名字）；响应里只出现
        // in_channel/out_channel，不吐两份。
        let in_channel = object
            .get("in_channel")
            .or_else(|| object.get("in"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ModelError::invalid_range(
                    format!("{field}.in_channel"),
                    "in_channel must be a content channel id (c0..)",
                )
            })?;
        if !content_ids.contains(&in_channel.as_str()) {
            return Err(ModelError::invalid_range(
                format!("{field}.in_channel"),
                format!("unknown content channel {in_channel:?}; known: {content_ids:?}"),
            ));
        }
        let out_channel = object
            .get("out_channel")
            .or_else(|| object.get("out"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ModelError::invalid_range(
                    format!("{field}.out_channel"),
                    "out_channel must be an output channel id (motu:N)",
                )
            })?;
        if model.channel(&out_channel).is_none() {
            return Err(ModelError::invalid_range(
                format!("{field}.out_channel"),
                format!("unknown output channel {out_channel:?}"),
            ));
        }
        if !seen.insert((in_channel.clone(), out_channel.clone())) {
            return Err(ModelError::invalid_range(
                field,
                format!(
                    "duplicate cell {in_channel} -> {out_channel}: a routing table holds at most one gain per pair"
                ),
            ));
        }
        let gain_db = object
            .get("gain_db")
            .and_then(Value::as_f64)
            .ok_or_else(|| {
                ModelError::invalid_range(
                    format!("{field}.gain_db"),
                    "gain_db must be a number in [-60, 0] (-60 means connected but silent)",
                )
            })?;
        if !(MIN_CELL_GAIN_DB..=MAX_CELL_GAIN_DB).contains(&gain_db) {
            return Err(ModelError::invalid_range(
                format!("{field}.gain_db"),
                format!("gain_db {gain_db} is outside {MIN_CELL_GAIN_DB}..={MAX_CELL_GAIN_DB}"),
            ));
        }
        let connected =
            match object.get("connected") {
                None => true,
                Some(Value::Bool(connected)) => *connected,
                Some(_) => return Err(ModelError::invalid_range(
                    format!("{field}.connected"),
                    "connected must be a boolean (disconnecting is connected:false, not gain -inf)",
                )),
            };
        let previous = model
            .cells
            .iter()
            .find(|cell| cell.in_channel == in_channel && cell.out_channel == out_channel);
        let last_connected_gain_db = if connected {
            Some(gain_db)
        } else {
            previous
                .and_then(|cell| cell.last_connected_gain_db)
                .or(Some(gain_db))
        };
        cells.push(Cell {
            in_channel,
            out_channel,
            gain_db,
            connected,
            last_connected_gain_db,
            connected_at_version: if connected {
                Some(model.version)
            } else {
                previous.and_then(|cell| cell.connected_at_version)
            },
        });
    }
    Ok(cells)
}

/// 与旧表相比有多少条格子新增/删除/改了增益或连接状态。
fn count_changed_cells(previous: &[crate::model::Cell], next: &[crate::model::Cell]) -> usize {
    let mut changed = 0;
    for cell in next {
        match previous
            .iter()
            .find(|old| old.in_channel == cell.in_channel && old.out_channel == cell.out_channel)
        {
            Some(old)
                if old.connected == cell.connected && (old.gain_db - cell.gain_db).abs() < 1e-9 => {
            }
            _ => changed += 1,
        }
    }
    for old in previous {
        if !next
            .iter()
            .any(|cell| old.in_channel == cell.in_channel && old.out_channel == cell.out_channel)
        {
            changed += 1;
        }
    }
    changed
}

/// 把模型视图的键并进响应对象（新契约字段做加法，旧字段一个不删）。
fn merge_object(target: &mut Value, addition: Value) {
    let (Value::Object(target), Value::Object(addition)) = (&mut *target, addition) else {
        return;
    };
    for (key, value) in addition {
        target.insert(key, value);
    }
}

/// 探一次 channels_status（rt-host 目标且 socket 可用时才真的发请求）。
fn probe_channels_status(state: &DaemonState, snapshot: &LinkSnapshot) -> ChannelsProbe {
    match snapshot {
        LinkSnapshot::Socket { .. } => {
            match state.host_link().call(json!({ "op": "channels_status" })) {
                Ok(WireReply::Success(body)) => ChannelsProbe {
                    document: Some(body),
                    reason: None,
                },
                Ok(WireReply::Failure { code, message, .. }) => ChannelsProbe {
                    document: None,
                    reason: Some(format!(
                        "rt-host rejected channels_status with {code}: {message}"
                    )),
                },
                Err(error) => ChannelsProbe {
                    document: None,
                    reason: Some(error.message),
                },
            }
        }
        LinkSnapshot::Unavailable { reason, .. } => ChannelsProbe {
            document: None,
            reason: Some(format!(
                "the rt-host control socket is unavailable ({reason})"
            )),
        },
        LinkSnapshot::Process => ChannelsProbe {
            document: None,
            reason: Some(PROCESS_TARGET_REASON.to_string()),
        },
    }
}

/// 内容声道的角色名（audio profile 的已启用输入源，按 rt-host 报的运行中输入模式选源）。
///
/// 拿不到名字时（profile 损坏 / 输入模式未知 / 该源没有角色）返回空表并写
/// `reasons["rows.labels"]`；绝不按约定猜名字。
fn content_channel_labels(
    state: &DaemonState,
    input_mode: Option<&str>,
    reasons: &mut BTreeMap<String, String>,
) -> BTreeMap<u16, String> {
    let profile = match state.audio_profile().current() {
        CurrentProfile::Default { .. } => AudioProfile::default(),
        CurrentProfile::Saved(saved) => saved.profile,
        CurrentProfile::Unreadable { reason } => {
            reasons.insert(
                "rows.labels".to_string(),
                format!(
                    "the saved audio profile is unreadable ({reason}); content channel names are unknown"
                ),
            );
            return BTreeMap::new();
        }
    };
    let wanted = match input_mode {
        Some("aes67") => Some(SourceKind::Aes67),
        Some("alsa_capture") => Some(SourceKind::Device),
        _ => None,
    };
    let Some(kind) = wanted else {
        reasons.insert(
            "rows.labels".to_string(),
            match input_mode {
                Some(other) => format!(
                    "the rt-host reports an unknown runtime input mode {other:?}; the daemon cannot tell which profile input source names the content channels"
                ),
                None => "the rt-host reports no runtime input mode (channels status unavailable or older rt-host); the daemon cannot tell which profile input source names the content channels".to_string(),
            },
        );
        return BTreeMap::new();
    };
    let Some(source) = profile
        .sources
        .iter()
        .find(|source| source.enabled && source.kind == kind)
    else {
        reasons.insert(
            "rows.labels".to_string(),
            format!(
                "the audio profile has no enabled {} input source, so content channel names are unknown",
                kind.as_str()
            ),
        );
        return BTreeMap::new();
    };
    let labels: BTreeMap<u16, String> = source
        .channels
        .iter()
        .filter(|channel| channel.role != SpeakerRole::None)
        .map(|channel| (channel.channel, channel.role.as_str().to_string()))
        .collect();
    if labels.is_empty() {
        reasons.insert(
            "rows.labels".to_string(),
            format!(
                "the audio profile's enabled {} input source has no channel roles, so content channel names are unknown",
                kind.as_str()
            ),
        );
    }
    labels
}

/// 矩阵行（内容声道）：`id` 优先用角色名（与 `label` 同源），角色名重复/缺失时退回下标字符串，
/// 保证 `id` 唯一（页面用它做行键）。
fn rows_json(count: u16, labels: &BTreeMap<u16, String>) -> Value {
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut rows: Vec<Value> = Vec::with_capacity(usize::from(count));
    for index in 0..count {
        let label = labels.get(&index).cloned();
        // 首选角色名；角色名重复时退回下标字符串，下标也被占用时用显式前缀保证唯一。
        let mut id = label.clone().unwrap_or_else(|| index.to_string());
        if used.contains(&id) {
            id = index.to_string();
        }
        if used.contains(&id) {
            id = format!("in:{index}");
        }
        used.insert(id.clone());
        rows.push(json!({
            "id": id,
            "label": match &label {
                Some(name) => Value::String(name.clone()),
                None => Value::Null,
            },
        }));
    }
    Value::Array(rows)
}

/// 矩阵列（输出通道 / DAC）：`id` 是 0-based DAC 下标，`label` 是生成式显示名。
fn columns_json(count: u16) -> Value {
    Value::Array(
        (0..count)
            .map(|index| json!({ "id": index, "label": format!("DAC {index}") }))
            .collect(),
    )
}

/// 从 JSON 里取正的通道数；缺失/非数字/0/超出 u16 都返回 None（不编数值）。
fn channel_count(value: Option<&Value>) -> Option<u16> {
    value
        .and_then(Value::as_u64)
        .and_then(|count| u16::try_from(count).ok())
        .filter(|count| *count > 0)
}

fn reasons_json(reasons: &BTreeMap<String, String>) -> Value {
    let mut object = Map::new();
    for (path, reason) in reasons {
        object.insert(path.clone(), Value::String(reason.clone()));
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use khaen_host::EngineConfig;

    use super::*;
    use crate::model::{Cell, ContentChannel, Model};

    /// 测试用临时目录（Drop 时递归删除）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-routing-{}-{tag}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// process 目标的 daemon 状态（不碰 socket/设备；state_dir 指向临时目录）。
    fn state(tag: &str) -> (TempDir, DaemonState) {
        let dir = TempDir::new(tag);
        let build = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 22,
                output_channels: 22,
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        let state = build.with_host_link(crate::host_link::HostLink::process());
        (dir, state)
    }

    fn saved_model() -> Model {
        let mut model = Model::empty(2);
        model.content = vec![ContentChannel {
            id: "c0".to_string(),
            label: "L".to_string(),
            stream_id: "aes67-1".to_string(),
            channel_in_stream: 0,
        }];
        model.cells = vec![
            Cell {
                in_channel: "c0".to_string(),
                out_channel: "motu:0".to_string(),
                gain_db: -6.0,
                connected: true,
                last_connected_gain_db: Some(-6.0),
                connected_at_version: Some(1),
            },
            Cell {
                in_channel: "c0".to_string(),
                out_channel: "motu:1".to_string(),
                gain_db: -60.0,
                connected: false,
                last_connected_gain_db: Some(-3.0),
                connected_at_version: Some(1),
            },
        ];
        model
    }

    #[test]
    fn empty_routing_table_is_not_an_error() {
        let (_dir, state) = state("empty");
        let body = compose(&state);
        // 默认空路由表：200 + 空 cells + reason，不是 404/500。
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["schema"], json!(SCHEMA));
        assert_eq!(body["cells"], json!([]));
        assert_eq!(body["reasons"]["routing"], json!(NO_ROUTING_CONFIGURED));
        // 新契约字段齐全：内容声道为空（没有 cells 就没有输入），但输出通道按**运行期 DAC 数**
        // 建骨架列出（结构事实，不是编造的路由）；cells 仍然是空数组。
        assert_eq!(body["inputs"], json!([]));
        assert_eq!(body["outputs"].as_array().map(Vec::len), Some(22));
        assert_eq!(body["outputs"][0], json!("motu:0"));
        assert_eq!(body["pending_draft"], Value::Null);
        assert_eq!(body["version"], json!(0));
        assert_eq!(body["config_version"], json!(0));
        // latency 为 null 只因为**这个测试用的是 process 目标**（没有 rt-host channels status，
        // 拿不到 current.plan_rate）；生产 rt-host 可达时，即使 cells 为空也会给完整 latency
        // 对象。null 不是空表的默认值——空表照样有通道数与预算。
        assert_eq!(body["latency"], Value::Null);
        assert!(body["reasons"]["latency"].is_string());
        // 旧字段一个都没丢。
        assert!(body["rows"].is_array());
        assert!(body["columns"].is_array());
        assert!(body["crosspoints"].is_array());
        assert!(body["reasons"]["crosspoints"].is_string());
    }

    #[test]
    fn saved_model_cells_keep_gain_when_disconnected() {
        let (_dir, state) = state("saved");
        state.model().save(saved_model()).expect("save model");
        let body = compose(&state);
        assert_eq!(body["cells"][0]["in_channel"], json!("c0"));
        assert_eq!(body["cells"][0]["out_channel"], json!("motu:0"));
        assert_eq!(body["cells"][0]["gain_db"], json!(-6.0));
        assert_eq!(body["cells"][0]["connected"], json!(true));
        // 断开只由 connected:false 表达，gain_db 用 last_connected_gain_db（不是 null）。
        assert_eq!(body["cells"][1]["connected"], json!(false));
        assert_eq!(body["cells"][1]["gain_db"], json!(-3.0));
        assert_eq!(body["inputs"][0]["id"], json!("c0"));
        assert_eq!(body["inputs"][0]["source"], json!("aes67-1:0"));
        assert_eq!(body["outputs"], json!(["motu:0", "motu:1"]));
        assert_eq!(body["reasons"].get("routing"), None);
    }

    /// 预设与 PUT 同一条防线：未知顶层字段 422，field 指向该 key。
    #[test]
    fn preset_rejects_unknown_top_level_fields() {
        let (_dir, state) = state("preset-unknown");
        let mode = preset_routing_sync(&state, json!({ "name": "fanout", "mode": "patch" }))
            .expect_err("mode must be rejected");
        assert_eq!(mode.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(mode.code(), "invalid_range");
        assert_eq!(mode.field(), Some("mode"));
        let foo = preset_routing_sync(&state, json!({ "name": "fanout", "foo": 1 }))
            .expect_err("foo must be rejected");
        assert_eq!(foo.field(), Some("foo"));
        // 正常调用（只要一个带 role 的输出即可 fanout；没有 cells 时不新增任何格子）。
        let mut model = state.model().snapshot().model;
        crate::model::ensure_structure(&state, &mut model);
        model.channels[0].role = Some("L".to_string());
        state.model().save(model).expect("save model");
        let ok = preset_routing_sync(&state, json!({ "name": "fanout", "request_id": "p-1" }))
            .expect("a preset with only allowed fields must pass");
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(ok["cells"], json!([]));
    }

    /// 未知顶层字段一律 422（mode:"patch" 这个坑的通用防线）。
    #[test]
    fn put_rejects_unknown_top_level_fields() {
        let (_dir, state) = state("put-unknown");
        let mode = put_routing_sync(&state, json!({ "mode": "patch", "cells": [] }))
            .expect_err("mode must be rejected");
        assert_eq!(mode.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(mode.code(), "invalid_range");
        assert_eq!(mode.field(), Some("mode"));
        let foo = put_routing_sync(&state, json!({ "foo": 1, "cells": [] }))
            .expect_err("any unknown field must be rejected");
        assert_eq!(foo.field(), Some("foo"));
        // 允许集合内照常通过。
        let ok = put_routing_sync(
            &state,
            json!({ "cells": [], "expected_version": 0, "request_id": "r-ok" }),
        )
        .expect("allowed fields must pass");
        assert_eq!(ok["config_version"], json!(1));
    }

    /// PUT：整表替换 + 版本 +1 + request_id 幂等 + 乐观锁（process 目标，真实两阶段）。
    #[test]
    fn put_replaces_the_table_and_bumps_the_version() {
        let (_dir, state) = state("put");
        // 空表也是合法写入：编译成“显式空 content/routing + 恒等 matrix”，引擎全静音。
        let body = put_routing_sync(
            &state,
            json!({ "request_id": "req-1", "expected_version": 0, "cells": [] }),
        )
        .expect("PUT an empty table");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["config_version"], json!(1));
        assert_eq!(body["version"], json!(1));
        assert_eq!(body["cells"], json!([]));
        assert_eq!(body["changed"], json!(0));
        assert_eq!(body["duplicate"], Value::Null);
        // 幂等：同一 request_id 重放首次响应，不再下发、不再 +1。
        let replay = put_routing_sync(
            &state,
            json!({ "request_id": "req-1", "expected_version": 0, "cells": [] }),
        )
        .expect("replay");
        assert_eq!(replay["duplicate"], json!(true));
        assert_eq!(replay["config_version"], json!(1));
        assert_eq!(state.model().version(), 1);
        // 乐观锁：旧版本 -> 409 version_conflict（带 expected/actual）。
        let stale = put_routing_sync(
            &state,
            json!({ "request_id": "req-2", "expected_version": 0, "cells": [] }),
        )
        .expect_err("stale expected_version must be rejected");
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert_eq!(stale.code(), "version_conflict");
    }

    /// PUT 的校验失败必须 422 且**不改任何状态**（不做部分写入）。
    #[test]
    fn put_rejects_unknown_channels_without_writing() {
        let (_dir, state) = state("put-invalid");
        let unknown = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "c9", "out_channel": "motu:0", "gain_db": -6.0, "connected": true }] }),
        )
        .expect_err("unknown content channel");
        assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(unknown.code(), "invalid_range");
        assert_eq!(state.model().version(), 0);
        let out_of_range = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "c0", "out_channel": "motu:0", "gain_db": 3.0, "connected": true }] }),
        )
        .expect_err("gain above 0");
        assert_eq!(out_of_range.code(), "invalid_range");
        assert_eq!(state.model().version(), 0);
        assert!(!state.model().snapshot().exists);
    }

    /// 假 rt-host：只答 channels_status / status（不碰 socket、不碰设备）。
    #[derive(Debug)]
    struct FakeRtHost {
        channels_status: Value,
    }

    impl crate::host_link::Transport for FakeRtHost {
        fn exchange(
            &self,
            request: &Value,
            _timeout: std::time::Duration,
        ) -> Result<WireReply, crate::host_link::TransportError> {
            match request.get("op").and_then(Value::as_str) {
                Some("channels_status") => Ok(WireReply::Success(self.channels_status.clone())),
                Some("status") => Ok(WireReply::Success(json!({
                    "ok": true,
                    "graph_id": "graph-demo",
                    "actual_version": 7,
                }))),
                other => Ok(WireReply::Failure {
                    code: "unsupported".to_string(),
                    message: format!("op {other:?} is not served by this test rt-host"),
                    body: json!({ "ok": false, "error": "unsupported" }),
                }),
            }
        }
    }

    fn channels_status() -> Value {
        json!({
            "ok": true,
            "input_mode": "aes67",
            "current": {
                "content_channels": 2,
                "channels": 2,
                "sample_rate": 48_000,
                "block_frames": 128,
                "plan_rate": 48_000,
                "aes67_channels": 2,
            },
            "format": { "sample_rate": 48_000, "block_frames": 128 },
            "device": { "name": "MOTU UltraLite-mk5", "state": "present" },
        })
    }

    /// 带一条 FIR 分频（1024 taps）的模型：D_max = (1024-1)/2 = 511。
    fn saved_model_with_fir() -> Model {
        let mut model = saved_model();
        model.channels[0].design = Some(crate::model::Design {
            hpf_hz: 80.0,
            hpf_type: crate::model::FilterType::Lr4,
            lpf_hz: 0.0,
            lpf_type: crate::model::FilterType::Lr4,
            taps: Some(1024),
            mode: crate::model::CrossoverMode::Fir,
            source: crate::model::Source::Manual,
            dc_blocker_enabled: true,
            dc_blocker_hz: None,
            auto_invert_disabled: false,
            iir_coeffs_rev: crate::model::Design::CURRENT_IIR_COEFFS_REV,
        });
        model
    }

    /// rt-host 可达时的完整响应（前端解析器用；测试里原样打印）。
    #[test]
    fn documented_response_shape() {
        let (dir, state) = state("documented");
        let link = crate::host_link::HostLink::with_transport(
            crate::host_link::HostLinkConfig::rt_host("/nonexistent/test.sock"),
            std::sync::Arc::new(FakeRtHost {
                channels_status: channels_status(),
            }),
        );
        let state = state.with_host_link(link);
        state
            .model()
            .save(saved_model_with_fir())
            .expect("save model");
        let body = compose(&state);
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["config_version"], json!(0));
        assert_eq!(body["cells"].as_array().map(Vec::len), Some(2));
        // 空 cells 的 reasons 不应出现（有格子）。
        assert_eq!(body["reasons"].get("routing"), None);
        // 1024 taps 的 FIR：物理延迟 = D_max + 0 = 511；admission = 2*D_max = 1022
        // （另一条 lane 的 protection.delay 补了整段 D_max）。
        assert_eq!(body["latency"]["total_samples"], json!(511));
        assert_eq!(body["latency"]["admission_samples"], json!(1022));
        assert_eq!(body["latency"]["parts"]["crossover_samples"], json!(511));
        assert_eq!(body["latency"]["parts"]["protection_samples"], json!(511));
        assert_eq!(body["latency"]["delay_parts"]["align_samples"], json!(511));
        assert_eq!(body["latency"]["delay_parts"]["user_ms"], json!(0.0));
        assert_eq!(body["latency"]["total_ms"], json!(10.6));
        println!("{}", serde_json::to_string_pretty(&body).expect("json"));
        let _ = dir;
    }
}
