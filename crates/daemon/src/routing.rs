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
//! `graph_id`、`version`（= `config_version`）、`inputs[]`、`outputs[]`（`motu:N`
//! 字符串）、`cells[{in_channel, out_channel, gain_db, connected, filter}]`、
//! `pending_draft: null`、`latency{...}`。
//!
//! - `inputs[]` 每条是 `{id, source, label, stream_key, channel_in_stream, slot, orphaned}`（T318b）：
//!   `id` 是**稳定身份** `s:<stream_key>/<channel_in_stream>`（例 `s:239.69.69.1:5004/2`），
//!   矩阵行列 key 只能用 `id`；`stream_key` 从 `id` 反推（旧 id 为 null），`channel_in_stream`
//!   是流内通道号；`slot` 是**当前流表**下的输入总线槽位（只用于摆放/展示，**不参与身份**），
//!   孤儿或拿不到流表时为 null；`orphaned` = 模型标记的孤儿，或“当前没有槽位喂它”。
//!   `source` 是旧字段（`<流 id>:<流内通道>`），加法保留、不删。
//!
//! - `cells[].filter` 是交点滤波（T308）：`null` / 缺键 = 无滤波；对象 =
//!   `{kind: low_cut|high_cut, hz, filter_type, mode: iir|fir, taps}`，是**设计参数**，
//!   只存在 model.json，编译时才由 daemon 设计成方案里的系数。PUT 只接受契约值
//!   （`hz` 满足 `0 < hz < 采样率/2`，kind/mode/filter_type 是枚举），否则
//!   **400 `bad_request`** + 字段路径与原因；GET 与 PUT 回执**原样回显**（`hz` 不取整）。
//!
//! - **默认空路由表不是错误**：model.json 不存在 / 没有格子时 `cells: []` + HTTP 200 +
//!   `reasons.routing = "尚未配置任何路由"`，绝不 404/500/null。
//! - `gain_db` 是 `Cell::display_gain_db()`：断开（`connected:false`）时返回
//!   `last_connected_gain_db`，不是 null；断开只由 `connected:false` 表达。
//! - `latency` 用 §3.15 的三段公式（crossover → matrix → protection，total 相加），
//!   `total_ms` 用**同一份** channels status 快照里的 `current.plan_rate`；拿不到就是
//!   null + `reasons.latency`，不假定 48000 Hz。
//! - `inputs[]` 的真值是 model.json 的 `content_channels`。**新装**（还没写过 model.json）
//!   时磁盘上没有内容声道，此时用运行期流表**只读推导**出同样的 inputs 给前端看，并写
//!   `reasons.inputs` 说明“已推导但尚未写入模型，首次写路由时会落盘”；GET **绝不**写
//!   model.json。运行期也拿不到时 inputs 保持 `[]` + `reasons.inputs`：不编造通道。
//!   见 [`crate::model::ensure_structure`] / [`crate::model::seed_model_at_startup`]。
//! - 磁盘上**已经有**内容声道时也每次与当前 AES67 流表在内存里**合并**一次
//!   （[`crate::model::merge_content_from_runtime`]：新增缺失通道、更新元数据、被 cell 引用的
//!   孤儿保留并标记），并写 `reasons.inputs.merge` 说明新增/更新/孤儿/回收各几条、只在内存里。
//!   没有这一步，加了 AES67 流之后矩阵里永远看不到新通道（现场 2026-12-12，0.2.4）。
//! - 旧 model.json（内容声道 id 还是 `c<槽位>`）：GET 用当前流表**在内存里**迁移成稳定 id，
//!   并写 `reasons.content_id_scheme` 说明改了几条、几条解析不到；迁移幂等，第一次写路由时
//!   随整份模型落盘。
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
use crate::model::{self, routing_view, CellFilter, CellFilterKind, CrossoverMode, FilterType};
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
/// model.json 里还没有内容声道、本次响应按运行期流表**只读推导**出 inputs 时的说明。
///
/// GET 是只读路径：推导结果只进响应，不写 model.json；第一次写路由（PUT /api/routing、
/// 通道、低音等写路径）时才随整份模型落盘 —— 这就是“新装能从零建矩阵”的那一步。
pub const CONTENT_DERIVED_REASON: &str =
    "内容声道由运行期流表推导，尚未写入模型；首次写入路由时会落盘";
/// 运行期流表可用但一条内容声道都折算不出来时的说明（不编造通道）。
pub const CONTENT_STREAMS_EMPTY_REASON: &str =
    "运行期流表（AES67 输入设置/输入总线）没有给出任何落在输入总线宽度内的内容声道，模型里也没有内容声道；不编造通道，先确认 AES67 流配置";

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
    // T471：与校准 apply/rollback 共用流程锁；直接改 model 的整表写入不能插进合并的读-改-写。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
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
    // 磁盘上的模型有没有内容声道（decision 在下面：GET 只推导、不写盘）。
    let stored_content = model.content.len();
    // 一次运行期探测同时服务三件事：DAC 骨架（columns 没报时）、内容声道只读推导、以及
    // 稳定 id 迁移之后的**槽位摆放**（inputs[].slot）。channels_status 文档是复用的（不新增
    // 控制请求），额外开销只有本地读一份 AES67 设置文件 —— 换来的是“槽位不编造”。
    let (runtime, runtime_reasons) = match &probe.document {
        // 复用刚取到的 channels_status 文档：一次 GET 只发一次控制请求（不新增 op）。
        Some(document) => crate::model::runtime_from_channels_status(state, document),
        None => crate::model::probe_runtime(state),
    };
    // columns 就是运行期 DAC 数：有它就别再发第二次 channels_status；没有（process 目标或
    // 旧 rt-host）才用上面那次探测的运行期格式。
    match (columns, &runtime) {
        (Some(dac_channels), _) => crate::model::ensure_structure_with(&mut model, dac_channels),
        (None, Some(runtime)) => {
            crate::model::ensure_structure_with(&mut model, runtime.dac_channels)
        }
        (None, None) => {}
    }
    // 内容声道：**每次**都按当前运行期流表在内存里对齐一次（GET 绝不写 model.json）。
    // 空 cells 仍然是静音；这里补的只是“有哪些输入”，不补任何连接。
    //
    // 旧实现只在 content 为空时补一次（fill_content_from_runtime），于是模型里有了 2 条旧声道
    // 之后就再也不补新的：加了 AES67 流，矩阵里却没有它的通道（现场 2026-12-12，0.2.4）。
    // 现在与写路径同一条规则（[crate::model::merge_content_from_runtime]）：按稳定 id 合并、
    // 新增缺失通道、更新元数据、被 cell 引用的孤儿保留并标记、没有引用的回收；
    // 结果只活在这一次响应里 —— 读取不落盘，下一次写路由/通道时随整份模型落盘。
    let mut slots: Option<BTreeMap<String, u16>> = None;
    if let Some(runtime) = &runtime {
        // 旧 model.json 的内容声道 id 是槽位派生（c<N>，方案 slot-v1）：用**当前**流表迁移成
        // 稳定身份。迁移幂等；它改写了多少条单独报（不跟合并的计数混在一起）。
        let migration = crate::model::migrate_content_ids(&mut model, runtime);
        if migration.renamed > 0 || migration.orphaned > 0 {
            reasons.insert(
                "content_id_scheme".to_string(),
                format!(
                    "model.json 里的内容声道 id 还是按输入总线槽位写的（c<N>，旧方案 slot-v1）：本次已按当前 AES67 流表迁移成稳定 id（改写 {} 条，解析不到 {} 条并按孤儿保留），接线仍指向原来那条流的同一路；迁移只在内存里，第一次写入路由时落盘",
                    migration.renamed, migration.orphaned
                ),
            );
        }
        let merged = crate::model::merge_content_from_runtime(&mut model, runtime);
        if stored_content == 0 {
            // 磁盘上没有内容声道：要么把运行期的流表只读推导成 inputs（并说明还没落盘），
            // 要么保持空表 + 原因。两条路都不写 model.json。
            if model.content.is_empty() {
                reasons.insert(
                    "inputs".to_string(),
                    CONTENT_STREAMS_EMPTY_REASON.to_string(),
                );
            } else {
                reasons.insert("inputs".to_string(), CONTENT_DERIVED_REASON.to_string());
            }
        } else if !merged.is_empty() {
            // 磁盘上有内容声道，但已经和当前流表对不上（加/删 AES67 流之后）：这次响应按对齐
            // 之后的结果给，并**如实说明只在内存里**（GET 不落盘）。
            reasons.insert(
                "inputs.merge".to_string(),
                format!(
                    "矩阵输入已按当前 AES67 流表在内存里对齐（新增 {} 条、更新 {} 条、孤儿保留 {} 条、回收 {} 条）：GET 不写 model.json，下一次写入路由/通道时随整份模型落盘",
                    merged.added, merged.updated, merged.orphaned, merged.removed
                ),
            );
        }
        slots = Some(crate::model::content_slots(
            &model.content,
            &runtime.streams,
            runtime.input_channels,
        ));
    } else {
        if !model.content.is_empty() {
            reasons.insert(
                "inputs.slot".to_string(),
                "运行期流表不可用（rt-host channels_status 拿不到）：inputs[].slot 与“孤儿”判定都依赖当前流表，这里一律 null（不编造槽位）；cell 的接线本身不受影响".to_string(),
            );
        }
        if stored_content == 0 {
            // 没有内容声道、运行期也不可用：说明为什么 inputs 是空的（不编造通道）。
            let detail = runtime_reasons.get("runtime").cloned().unwrap_or_else(|| {
                "the runtime format (block_frames/sample_rate/channels) is unknown".to_string()
            });
            reasons.insert(
                "inputs".to_string(),
                format!(
                    "模型没有内容声道，且运行期流表不可用（{detail}）；不编造通道：等运行期可用后第一次写入路由时会按流表补齐并落盘"
                ),
            );
        }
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
            // T403b：GET 与写路径用同一份已安装产物里的 post_fir；读不到/不匹配则仍 v3（无 post_fir）。
            let store = crate::model::calibration::CalibrationStore::new(state.state_dir());
            let post_fir = crate::model::calibration::resolve_post_fir_for_compile(
                &store,
                model,
                lanes,
                Some(plan_rate),
            );
            Some(
                model::compile::latency_of_model_with_post_fir(
                    model,
                    lanes,
                    plan_rate,
                    post_fir.as_ref(),
                )
                .to_json(),
            )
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
    let view = routing_view(model, reported_graph_id.as_deref(), latency, slots.as_ref());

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
    // T471：预设最终也走 `put_routing_sync` 改 model，与校准 apply/rollback 串行。
    let _flow = crate::calibration::merged_rollback::lock_flow().await;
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
        "calibration": applied.calibration,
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
        filter: None,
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
    // 滤波频率的 Nyquist 上限要用**真实**采样率（不假定 48 kHz）：只有请求里真的带 filter
    // 时才探一次运行期格式（与 apply_model 的探测同源：process 用引擎配置、rt-host 用
    // channels_status）。拿不到采样率时只校验 hz > 0，Nyquist 由编译期（同一份运行期格式）兜底。
    let sample_rate = if contains_cell_filter(cells_value) {
        crate::model::probe_runtime(state)
            .0
            .map(|runtime| runtime.sample_rate)
    } else {
        None
    };
    let mut base = snapshot.model.clone();
    crate::model::ensure_structure(state, &mut base);
    let cells = parse_cells(cells_value, &base, sample_rate)?;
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
        "calibration": applied.calibration,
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

/// 请求的 cells 里是否真的有滤波（`filter` 键存在且不是 null）。
///
/// 没有滤波就不为 Nyquist 校验额外探测一次运行期格式（普通 PUT 的控制往返数不变）。
fn contains_cell_filter(value: &Value) -> bool {
    value.as_array().is_some_and(|cells| {
        cells
            .iter()
            .any(|cell| cell.get("filter").is_some_and(|filter| !filter.is_null()))
    })
}

/// 滤波字段的错误（契约 2026-12-11：越界 / 未知枚举一律 **400 + 明确原因**）。
///
/// 注意与 cells 其它字段（增益越界 -> 422 invalid_range）的差别：滤波是本轮新契约，
/// 前端按 400 处理；错误里 `field` 精确到 `cells[i].filter.<键>`，`message` 写清合法值/上限。
fn invalid_cell_filter(field: String, message: impl Into<String>) -> ModelError {
    ModelError::new(StatusCode::BAD_REQUEST, "bad_request", message).with_field(field)
}

/// 解析一条格子滤波：`filter` 缺失或 null = 无滤波（两者等价）。
///
/// 校验（全部 400，不静默回退成“无滤波”）：
/// - 键只能是 kind/hz/filter_type/mode/taps（拼错 `freq` 之类的键不会变成无滤波）；
/// - `kind ∈ {low_cut, high_cut}`、`mode ∈ {iir, fir}`、`filter_type ∈ /api/limits 的
///   crossover_types`；
/// - `hz > 0` 且（已知采样率时）`hz < 采样率/2`；
/// - `taps` 缺省/null 或正整数。
///
/// 类型/模式组合（例如 iir + LR8）不在 API 层判：那是“能编译吗”的问题，由编译期用
/// designer 的域给出 422，两条入口（PUT / 启动下发）同一判据。
fn parse_cell_filter(
    value: Option<&Value>,
    cell_field: &str,
    sample_rate: Option<u32>,
) -> Result<Option<CellFilter>, ModelError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let field = format!("{cell_field}.filter");
    let object = value.as_object().ok_or_else(|| {
        invalid_cell_filter(
            field.clone(),
            "filter must be an object {kind, hz, filter_type, mode, taps} or null (null = no filter)",
        )
    })?;
    const ALLOWED: [&str; 5] = ["kind", "hz", "filter_type", "mode", "taps"];
    for key in object.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(invalid_cell_filter(
                format!("{field}.{key}"),
                format!("unknown filter field {key:?}; allowed: {ALLOWED:?}"),
            ));
        }
    }
    let kind_field = format!("{field}.kind");
    let kind_text = object.get("kind").and_then(Value::as_str).ok_or_else(|| {
        invalid_cell_filter(
            kind_field.clone(),
            "filter.kind must be a string: low_cut (high-pass) or high_cut (low-pass)",
        )
    })?;
    let kinds = CellFilterKind::ALL.map(CellFilterKind::as_str);
    let kind = CellFilterKind::parse(kind_text).ok_or_else(|| {
        invalid_cell_filter(
            kind_field,
            format!("filter.kind {kind_text:?} is not one of {kinds:?}"),
        )
    })?;
    let hz_field = format!("{field}.hz");
    let hz = object
        .get("hz")
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid_cell_filter(hz_field.clone(), "filter.hz must be a number in Hz"))?;
    if !hz.is_finite() || hz <= 0.0 {
        return Err(invalid_cell_filter(
            hz_field.clone(),
            format!("filter.hz {hz} must be greater than 0"),
        ));
    }
    if let Some(rate) = sample_rate {
        let nyquist = f64::from(rate) / 2.0;
        if hz >= nyquist {
            return Err(invalid_cell_filter(
                hz_field,
                format!(
                    "filter.hz {hz} must be below the Nyquist frequency {nyquist} Hz (the live sample rate is {rate} Hz)"
                ),
            ));
        }
    }
    let type_field = format!("{field}.filter_type");
    let type_text = object
        .get("filter_type")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            invalid_cell_filter(
                type_field.clone(),
                "filter.filter_type must be a string (LR2/LR4/LR6/LR8/BW1..BW8)",
            )
        })?;
    let filter_type = FilterType::parse(type_text).ok_or_else(|| {
        let types = FilterType::ALL.map(FilterType::as_str);
        invalid_cell_filter(
            type_field,
            format!("filter.filter_type {type_text:?} is not one of {types:?}"),
        )
    })?;
    let mode_field = format!("{field}.mode");
    let mode_text = object.get("mode").and_then(Value::as_str).ok_or_else(|| {
        invalid_cell_filter(
            mode_field.clone(),
            "filter.mode must be a string: iir or fir",
        )
    })?;
    let modes = CrossoverMode::ALL.map(CrossoverMode::as_str);
    let mode = CrossoverMode::parse(mode_text).ok_or_else(|| {
        invalid_cell_filter(
            mode_field,
            format!("filter.mode {mode_text:?} is not one of {modes:?}"),
        )
    })?;
    let taps_field = format!("{field}.taps");
    let taps = match object.get("taps") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let taps = value.as_u64().ok_or_else(|| {
                invalid_cell_filter(
                    taps_field.clone(),
                    "filter.taps must be a positive integer when present (null or absent means the compile default for mode=fir; IIR ignores it)",
                )
            })?;
            let taps = u32::try_from(taps).map_err(|_| {
                invalid_cell_filter(taps_field.clone(), "filter.taps does not fit in u32")
            })?;
            if taps == 0 {
                return Err(invalid_cell_filter(
                    taps_field,
                    "filter.taps must be greater than 0",
                ));
            }
            Some(taps)
        }
    };
    Ok(Some(CellFilter {
        kind,
        hz,
        filter_type,
        mode,
        taps,
    }))
}

/// 解析并校验 cells（整表）。任何一条不合法都 422（滤波字段 400），且不做部分写入。
///
/// `sample_rate` 是运行期真实采样率（拿不到传 None）：只用于校验滤波频率的 Nyquist 上限。
fn parse_cells(
    value: &Value,
    model: &crate::model::Model,
    sample_rate: Option<u32>,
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
                    "in_channel must be a content channel id (s:<stream_key>/<ch>, e.g. s:239.69.69.1:5004/2; a legacy c<N> only before the model is migrated)",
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
        // 滤波：缺键 / null = 无滤波；对象 = 设计参数（校验见 parse_cell_filter）。
        let filter = parse_cell_filter(object.get("filter"), &field, sample_rate)?;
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
            filter,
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
            // 只改滤波（增益/连接不变）也算一次改动：filter 必须参与比较。
            Some(old)
                if old.connected == cell.connected
                    && (old.gain_db - cell.gain_db).abs() < 1e-9
                    && old.filter == cell.filter => {}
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

    /// process 目标的 daemon 状态，输入/输出宽度由调用方定（新装场景按运行期流表折算内容声道）。
    fn state_with_shape(
        tag: &str,
        input_channels: u16,
        output_channels: u16,
    ) -> (TempDir, DaemonState) {
        let dir = TempDir::new(tag);
        let build = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: usize::from(input_channels),
                output_channels: usize::from(output_channels),
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        let state = build.with_host_link(crate::host_link::HostLink::process());
        (dir, state)
    }

    /// 连不上的 rt-host（socket 不存在）：验证“运行期不可用”的降级路径。
    #[derive(Debug)]
    struct DownRtHost;

    impl crate::host_link::Transport for DownRtHost {
        fn exchange(
            &self,
            _request: &Value,
            _timeout: std::time::Duration,
        ) -> Result<WireReply, crate::host_link::TransportError> {
            Err(crate::host_link::TransportError::Connect(
                "no rt-host socket in this test".to_string(),
            ))
        }
    }

    /// rt-host 目标、但控制通道不可用（新装 + rt-host 还没起起来）。
    fn state_with_down_runtime(tag: &str) -> (TempDir, DaemonState) {
        let (dir, state) = state_with_shape(tag, 2, 2);
        let link = crate::host_link::HostLink::with_transport(
            crate::host_link::HostLinkConfig::rt_host("/nonexistent/khaen-test.sock"),
            std::sync::Arc::new(DownRtHost),
        );
        (dir, state.with_host_link(link))
    }

    fn saved_model() -> Model {
        let mut model = Model::empty(2);
        model.content = vec![ContentChannel {
            id: "c0".to_string(),
            label: "L".to_string(),
            stream_id: "aes67-1".to_string(),
            channel_in_stream: 0,
            orphaned: false,
        }];
        model.cells = vec![
            Cell {
                in_channel: "c0".to_string(),
                out_channel: "motu:0".to_string(),
                gain_db: -6.0,
                connected: true,
                last_connected_gain_db: Some(-6.0),
                connected_at_version: Some(1),
                filter: None,
            },
            Cell {
                in_channel: "c0".to_string(),
                out_channel: "motu:1".to_string(),
                gain_db: -60.0,
                connected: false,
                last_connected_gain_db: Some(-3.0),
                connected_at_version: Some(1),
                filter: None,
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
        // 新契约字段齐全：新装（没有 model.json）时内容声道按**运行期流表**只读推导出来
        // （process 目标 = 22 宽的运行期输入总线），输出通道按运行期 DAC 数建骨架；
        // cells 仍然是空数组（空表 = 静音）。推导结果不落盘，只在 reasons.inputs 里说明。
        assert_eq!(body["inputs"].as_array().map(Vec::len), Some(22));
        assert_eq!(body["inputs"][0]["id"], json!("s:bus/0"));
        assert_eq!(body["inputs"][0]["source"], json!("bus:0"));
        assert_eq!(body["reasons"]["inputs"], json!(CONTENT_DERIVED_REASON));
        assert!(
            !state.model().snapshot().exists,
            "GET must not write model.json"
        );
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
        assert_eq!(body["cells"][0]["in_channel"], json!("s:bus/0"));
        assert_eq!(body["cells"][0]["out_channel"], json!("motu:0"));
        assert_eq!(body["cells"][0]["gain_db"], json!(-6.0));
        assert_eq!(body["cells"][0]["connected"], json!(true));
        // 断开只由 connected:false 表达，gain_db 用 last_connected_gain_db（不是 null）。
        assert_eq!(body["cells"][1]["connected"], json!(false));
        assert_eq!(body["cells"][1]["gain_db"], json!(-3.0));
        assert_eq!(body["inputs"][0]["id"], json!("s:bus/0"));
        assert_eq!(body["inputs"][0]["source"], json!("bus:0"));
        assert_eq!(body["outputs"], json!(["motu:0", "motu:1"]));
        assert_eq!(body["reasons"].get("routing"), None);
        // 磁盘上的模型已经有内容声道：不需要只读推导，也没有“尚未写入模型”的说明。
        assert_eq!(body["reasons"].get("inputs"), None);
        // 这份 model.json 里的 id 还是旧的槽位派生（c0）：GET 用当前流表在内存里迁移成稳定 id，
        // 并如实说明改了几条；磁盘上的文件一个字节都没动（GET 绝不写模型）。
        let migration = body["reasons"]["content_id_scheme"]
            .as_str()
            .expect("a legacy model.json must explain the id migration");
        assert!(migration.contains("改写 1 条"), "{migration}");
        // GET 不落盘：磁盘上仍是旧 id，迁移只在内存里（第一次写路由时才随整份模型落盘）。
        let stored: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("model json");
        assert_eq!(stored["content_channels"][0]["id"], json!("c0"));
        assert_eq!(stored["content_id_scheme"], json!("slot-v1"));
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
    ///
    /// 内容声道现在来自运行期流表（process 目标 = 22 宽的运行期输入总线，c0..c21），
    /// 所以“未知内容声道”要用真正不存在的 id（c99）：校验仍然是严格的，不是放宽。
    #[test]
    fn put_rejects_unknown_channels_without_writing() {
        let (_dir, state) = state("put-invalid");
        let unknown = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "c99", "out_channel": "motu:0", "gain_db": -6.0, "connected": true }] }),
        )
        .expect_err("unknown content channel");
        assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(unknown.code(), "invalid_range");
        assert_eq!(state.model().version(), 0);
        let out_of_range = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": 3.0, "connected": true }] }),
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

    // -----------------------------------------------------------------------
    // 新装种子 / 结构补齐（P0：全新状态目录里路由矩阵从零可建）
    // -----------------------------------------------------------------------

    /// 空模型 + 运行期一条 2 声道输入流：`ensure_structure` 补出 c0/c1，cells 仍是空表。
    #[test]
    fn empty_model_gains_content_channels_from_the_runtime_without_cells() {
        let (_dir, state) = state_with_shape("structure", 2, 2);
        let mut model = state.model().snapshot().model;
        assert!(model.content.is_empty(), "a fresh model has no content");
        assert!(model.channels.is_empty(), "a fresh model has no channels");
        crate::model::ensure_structure(&state, &mut model);
        let ids: Vec<&str> = model
            .content
            .iter()
            .map(|content| content.id.as_str())
            .collect();
        assert_eq!(ids, vec!["s:bus/0", "s:bus/1"]);
        assert_eq!(model.content[0].stream_id, "bus");
        assert_eq!(model.content[0].channel_in_stream, 0);
        assert_eq!(model.content[1].channel_in_stream, 1);
        assert_eq!(model.dac_channels, 2);
        assert_eq!(model.channels.len(), 2);
        assert_eq!(model.channels[0].id, "motu:0");
        // 铁律：空 cells = 静音；结构补齐不补任何连接。
        assert!(model.cells.is_empty());
        // 只读路径不落盘。
        assert!(!state.model().snapshot().exists);
    }

    /// 启动种子：没有 model.json 时生成初始模型（骨架 + 内容声道 + 指纹）落盘，cells 恒空。
    #[test]
    fn startup_seed_writes_an_initial_model_with_empty_cells() {
        let (_dir, state) = state_with_shape("seed-absent", 2, 2);
        assert!(!state.model().snapshot().exists);
        let outcome = crate::model::seed_model_at_startup(&state);
        assert_eq!(
            outcome,
            crate::model::SeedOutcome::Seeded {
                content: 2,
                channels: 2,
            }
        );
        let path = state.model().path();
        let raw: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("model.json")).expect("json");
        assert_eq!(raw["dac_channels"], json!(2));
        assert_eq!(raw["channels"][0]["id"], json!("motu:0"));
        assert_eq!(raw["channels"][1]["id"], json!("motu:1"));
        assert_eq!(raw["content_channels"][0]["id"], json!("s:bus/0"));
        assert_eq!(raw["content_channels"][1]["id"], json!("s:bus/1"));
        assert_eq!(raw["cells"], json!([]));
        assert_eq!(raw["version"], json!(0));
        assert_eq!(raw["seeded_from"], json!("runtime"));
        assert!(
            raw["fingerprint"].is_object(),
            "seed records the fingerprint"
        );
        // 幂等：再跑一次什么都不改（绝不覆盖已有模型）。
        assert_eq!(
            crate::model::seed_model_at_startup(&state),
            crate::model::SeedOutcome::Kept {
                content: 2,
                channels: 2,
            }
        );
    }

    /// 有 model.json 但 content 为空（0.1.92 新装现场）+ 运行期可用：装载后补齐并落盘。
    #[test]
    fn startup_seed_fills_missing_content_channels_and_persists_them() {
        let (_dir, state) = state_with_shape("seed-fill", 2, 2);
        state
            .model()
            .save(Model::empty(2))
            .expect("save a channels-only model");
        let path = state.model().path();
        let before: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("model.json")).expect("json");
        assert_eq!(before["content_channels"], json!([]));
        assert_eq!(before["channels"].as_array().map(Vec::len), Some(2));
        let outcome = crate::model::seed_model_at_startup(&state);
        assert_eq!(
            outcome,
            crate::model::SeedOutcome::Filled {
                content: 2,
                channels: 2,
            }
        );
        // 落盘：不经缓存重读文件，确认 content_channels 真的写进 model.json。
        state.model().reload();
        let snapshot = state.model().snapshot();
        let ids: Vec<&str> = snapshot
            .model
            .content
            .iter()
            .map(|content| content.id.as_str())
            .collect();
        assert_eq!(ids, vec!["s:bus/0", "s:bus/1"]);
        assert!(snapshot.model.cells.is_empty());
        // 种子不是一次 commit：版本号不动。
        assert_eq!(snapshot.model.version, 0);
        let after: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("model.json")).expect("json");
        assert_eq!(after["content_channels"][0]["id"], json!("s:bus/0"));
        assert_eq!(after["content_channels"][1]["channel_in_stream"], json!(1));
        assert_eq!(after["cells"], json!([]));
        assert!(after["fingerprint"].is_object());
    }

    /// P0 现场：新装直接 PUT c0 必须成功（0.1.92 是 422 `known: []`），并把 content 落盘。
    #[test]
    fn put_routing_accepts_a_derived_content_channel_and_persists_the_content() {
        let (_dir, state) = state_with_shape("put-derived", 2, 2);
        assert!(!state.model().snapshot().exists);
        let body = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "connected": true }] }),
        )
        .expect("c0 must exist once the runtime stream table builds the structure");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["cells"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["cells"][0]["in_channel"], json!("s:bus/0"));
        assert_eq!(body["cells"][0]["out_channel"], json!("motu:0"));
        assert_eq!(body["config_version"], json!(1));
        // 落盘：model.json 里 content_channels 已持久化（不是只在内存里）。
        let raw: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("json");
        let ids: Vec<Value> = raw["content_channels"]
            .as_array()
            .expect("content channels")
            .iter()
            .map(|content| content["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!("s:bus/0"), json!("s:bus/1")]);
        assert_eq!(raw["cells"].as_array().map(Vec::len), Some(1));
        assert_eq!(raw["cells"][0]["in_channel"], json!("s:bus/0"));
    }

    /// GET /api/routing：model.json 没有内容声道时只读推导 inputs，说明“尚未落盘”且不写盘。
    #[test]
    fn routing_get_derives_content_channels_read_only_and_says_so() {
        let (_dir, state) = state_with_shape("get-derived", 2, 2);
        let body = compose(&state);
        assert_eq!(body["inputs"].as_array().map(Vec::len), Some(2));
        assert_eq!(body["inputs"][0]["id"], json!("s:bus/0"));
        assert_eq!(body["inputs"][0]["source"], json!("bus:0"));
        assert_eq!(body["inputs"][1]["id"], json!("s:bus/1"));
        assert_eq!(body["inputs"][1]["source"], json!("bus:1"));
        assert_eq!(body["reasons"]["inputs"], json!(CONTENT_DERIVED_REASON));
        // 空 cells 仍然是静音；GET 绝不写 model.json。
        assert_eq!(body["cells"], json!([]));
        assert_eq!(body["outputs"].as_array().map(Vec::len), Some(2));
        assert!(!state.model().snapshot().exists);
        assert!(!state.model().path().exists());
    }

    /// 运行期不可用：content 保持空、GET 不编造通道并给出 reasons.inputs，种子延后不落盘。
    #[test]
    fn runtime_unavailable_keeps_content_empty_and_explains_it() {
        let (_dir, state) = state_with_down_runtime("rt-down");
        // 结构补齐拿不到运行期 -> 什么都不补。
        let mut model = state.model().snapshot().model;
        crate::model::ensure_structure(&state, &mut model);
        assert!(model.content.is_empty(), "no channel is invented");
        assert!(model.channels.is_empty());
        assert!(model.cells.is_empty());
        // 启动种子：延后（不落盘、不阻塞）。
        let outcome = crate::model::seed_model_at_startup(&state);
        assert!(
            matches!(outcome, crate::model::SeedOutcome::Deferred { .. }),
            "expected a deferred seed, got {outcome:?}"
        );
        assert!(!state.model().path().exists());
        // GET：inputs 空 + reasons.inputs 说明原因（绝不出现编造通道）。
        let body = compose(&state);
        assert_eq!(body["inputs"], json!([]));
        assert_eq!(body["outputs"], json!([]));
        assert_eq!(body["cells"], json!([]));
        let reason = body["reasons"]["inputs"]
            .as_str()
            .expect("reasons.inputs must explain the empty inputs");
        assert!(
            reason.contains("运行期流表不可用"),
            "unexpected reason: {reason}"
        );
        // P0 的那个 422 仍然如实发生（没有内容声道就没有合法 in_channel）：不靠编造绕过。
        let rejected = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": 0.0 }] }),
        )
        .expect_err("with no runtime there is no content channel");
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(rejected.code(), "invalid_range");
        assert_eq!(rejected.field(), Some("cells[0].in_channel"));
        assert!(
            rejected.message().contains("known: []"),
            "the error must stay honest about the empty channel list: {}",
            rejected.message()
        );
        // 失败的写不做任何落盘。
        assert!(!state.model().path().exists());
    }

    // -----------------------------------------------------------------------
    // 路由格子滤波（T308）：API 契约
    // -----------------------------------------------------------------------

    /// ③ `filter: null` 与缺字段等价：两次 PUT 的回执/GET 回显相同，模型里都是 None；
    /// 老 model.json（cells 里没有 filter 键）也读成 None（老文件不受影响）。
    #[test]
    fn filter_null_and_missing_field_are_equivalent() {
        let (_dir, state) = state_with_shape("put-filter-none", 2, 2);
        let without = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "connected": true }] }),
        )
        .expect("a cell without a filter field");
        let with_null = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "connected": true, "filter": null }] }),
        )
        .expect("a cell with filter:null");
        // 回执与 GET 都是同一种形状：filter:null，且两种写法落出的 cells 完全一样。
        assert_eq!(without["cells"], with_null["cells"]);
        assert_eq!(with_null["cells"][0]["filter"], Value::Null);
        let get = compose(&state);
        assert_eq!(get["cells"][0]["filter"], Value::Null);
        assert!(state.model().snapshot().model.cells[0].filter.is_none());
        // model.json 里是 filter:null（被 serde 明确写出的 None）。
        let stored: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("model json");
        assert_eq!(stored["cells"][0]["filter"], Value::Null);
        // 老模型（没有 filter 键）照常加载：缺字段 = None，不是反序列化错误。
        let mut legacy = stored.clone();
        legacy["cells"][0]
            .as_object_mut()
            .expect("cell object")
            .remove("filter");
        let parsed: crate::model::Model =
            serde_json::from_value(legacy).expect("a legacy model.json without filter still loads");
        assert!(parsed.cells[0].filter.is_none());
    }

    /// ①（API）PUT 的 filter 原样进模型并在回执/GET 里回显（hz 不取整），
    /// “只改滤波”也算一次 changed；FIR 的 taps 同样保存并回显。
    #[test]
    fn put_filter_is_echoed_verbatim_and_persisted() {
        let (_dir, state) = state_with_shape("put-filter-echo", 2, 2);
        let filter = json!({
            "kind": "low_cut",
            "hz": 63.5,
            "filter_type": "LR4",
            "mode": "iir",
            "taps": null
        });
        let body = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "filter": filter }] }),
        )
        .expect("a filtered cell");
        assert_eq!(body["changed"], json!(1));
        assert_eq!(body["cells"][0]["filter"], filter);
        // 设计参数（不是系数）落进 model.json；GET 回显同一个对象。
        let stored: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("model json");
        assert_eq!(stored["cells"][0]["filter"], filter);
        assert_eq!(compose(&state)["cells"][0]["filter"], filter);
        // 只把频率从 63.5 改成 80：changed 也必须记 1（滤波参与变更计数）。
        let retuned = json!({
            "kind": "low_cut",
            "hz": 80.0,
            "filter_type": "LR4",
            "mode": "iir",
            "taps": null
        });
        let body = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "filter": retuned }] }),
        )
        .expect("retuning the filter");
        assert_eq!(body["changed"], json!(1));
        assert_eq!(body["cells"][0]["filter"], retuned);
        // FIR：taps 保存并回显（本层不设计系数，设计发生在编译期）。
        let fir = json!({
            "kind": "high_cut",
            "hz": 100.0,
            "filter_type": "LR4",
            "mode": "fir",
            "taps": 2048
        });
        let body = put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "filter": fir }] }),
        )
        .expect("an FIR filter");
        assert_eq!(body["cells"][0]["filter"], fir);
    }

    /// ④ 非法滤波一律 **400 + 明确原因**（越界/未知枚举/未知键），且不写任何状态。
    #[test]
    fn put_rejects_invalid_cell_filters_with_400() {
        let (_dir, state) = state_with_shape("put-filter-invalid", 2, 2);
        let base = |filter: Value| json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0, "connected": true, "filter": filter }] });
        let cases: Vec<(&str, Value)> = vec![
            (
                "hz at zero",
                json!({ "kind": "low_cut", "hz": 0.0, "filter_type": "LR4", "mode": "iir" }),
            ),
            (
                "negative hz",
                json!({ "kind": "low_cut", "hz": -5.0, "filter_type": "LR4", "mode": "iir" }),
            ),
            (
                "hz at Nyquist (48 kHz / 2)",
                json!({ "kind": "low_cut", "hz": 24000.0, "filter_type": "LR4", "mode": "iir" }),
            ),
            (
                "hz above Nyquist",
                json!({ "kind": "low_cut", "hz": 30000.0, "filter_type": "LR4", "mode": "iir" }),
            ),
            (
                "unknown kind",
                json!({ "kind": "bandpass", "hz": 60.0, "filter_type": "LR4", "mode": "iir" }),
            ),
            (
                "unknown mode",
                json!({ "kind": "low_cut", "hz": 60.0, "filter_type": "LR4", "mode": "linear" }),
            ),
            (
                "unknown filter_type",
                json!({ "kind": "low_cut", "hz": 60.0, "filter_type": "LR9", "mode": "iir" }),
            ),
            (
                "unknown filter key",
                json!({ "kind": "low_cut", "hz": 60.0, "filter_type": "LR4", "mode": "iir", "freq": 60.0 }),
            ),
            (
                "hz is not a number",
                json!({ "kind": "low_cut", "hz": "60", "filter_type": "LR4", "mode": "iir" }),
            ),
        ];
        for (label, filter) in cases {
            let error = put_routing_sync(&state, base(filter))
                .err()
                .unwrap_or_else(|| panic!("{label}: must be rejected"));
            assert_eq!(
                error.status(),
                StatusCode::BAD_REQUEST,
                "{label}: {error:?}"
            );
            assert_eq!(error.code(), "bad_request", "{label}");
            assert!(
                error
                    .field()
                    .is_some_and(|field| field.starts_with("cells[0].filter")),
                "{label}: the error must point at cells[0].filter, got {:?}",
                error.field()
            );
            assert!(!error.message().is_empty(), "{label}: a reason is required");
            // 失败的写不做任何状态改变（不编造“已清掉滤波”的模型）。
            assert_eq!(state.model().version(), 0, "{label}");
            assert!(!state.model().snapshot().exists, "{label}");
        }
        // 明确原因（不是只有状态码）：越界提到 Nyquist，未知枚举列出合法值。
        let nyquist = put_routing_sync(
            &state,
            base(json!({ "kind": "low_cut", "hz": 30000.0, "filter_type": "LR4", "mode": "iir" })),
        )
        .expect_err("above Nyquist");
        assert!(
            nyquist.message().contains("Nyquist"),
            "{}",
            nyquist.message()
        );
        let kind = put_routing_sync(
            &state,
            base(json!({ "kind": "bandpass", "hz": 60.0, "filter_type": "LR4", "mode": "iir" })),
        )
        .expect_err("unknown kind");
        assert!(kind.message().contains("low_cut"), "{}", kind.message());
    }

    /// ⑤ 绕过 API 直接写模型也一样：带越界频率的滤波在**编译期**报错（启动下发走同一条
    /// 链），不会静默退化成无滤波；apply 失败时模型不被改动。
    #[test]
    fn invalid_filter_in_a_saved_model_fails_compilation() {
        let (_dir, state) = state_with_shape("put-filter-compile", 2, 2);
        put_routing_sync(
            &state,
            json!({ "cells": [{ "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": -6.0 }] }),
        )
        .expect("baseline cell");
        let mut model = state.model().snapshot().model;
        model.cells[0].filter = Some(CellFilter {
            kind: CellFilterKind::LowCut,
            hz: 30_000.0,
            filter_type: FilterType::Lr4,
            mode: CrossoverMode::Iir,
            taps: None,
        });
        let error = crate::model::apply_model(&state, model)
            .expect_err("an out-of-range filter must fail compilation, not be dropped silently");
        assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            error
                .field()
                .is_some_and(|field| field.starts_with("cells(s:bus/0 -> motu:0).filter")),
            "the compile error must name the cell: field {:?}, message {:?}",
            error.field(),
            error.message()
        );
        // 失败不留半截：模型还是上一条没有滤波的格子。
        assert!(state.model().snapshot().model.cells[0].filter.is_none());
    }

    // -----------------------------------------------------------------------
    // T318b：inputs[] 的稳定身份 + 槽位 / 孤儿（API 契约）
    // -----------------------------------------------------------------------

    /// 每条 inputs 都带 {id, label, stream_key, channel_in_stream, slot, orphaned}：
    /// `id` 是稳定身份，`slot` 只是当前流表下的摆放（这里 process 目标 = 运行期输入总线）。
    #[test]
    fn inputs_expose_the_stable_identity_and_the_runtime_slot() {
        let (_dir, state) = state_with_shape("inputs-identity", 2, 2);
        let body = compose(&state);
        let inputs = body["inputs"].as_array().expect("inputs");
        assert_eq!(inputs.len(), 2, "{body}");
        assert_eq!(inputs[0]["id"], json!("s:bus/0"));
        assert_eq!(inputs[0]["stream_key"], json!("bus"));
        assert_eq!(inputs[0]["channel_in_stream"], json!(0));
        assert_eq!(inputs[0]["slot"], json!(0));
        assert_eq!(inputs[0]["orphaned"], json!(false));
        assert_eq!(inputs[0]["label"], json!("input bus 0"));
        assert_eq!(inputs[1]["id"], json!("s:bus/1"));
        assert_eq!(inputs[1]["slot"], json!(1));
        // 槽位只是摆放：id 里出现的不是槽位号，也不是数组下标。
        assert!(!inputs[0]["id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("c"));
        assert_eq!(body["reasons"].get("inputs.slot"), None, "{body}");
    }

    /// 稳定 id 指向的流已经不在当前流表里：`slot` 为 null、`orphaned` 为 true，
    /// cell 原样留着（绝不改指到别的通道）。GET 会先把输入与当前流表在内存里对齐
    /// （补出运行期总线上缺的那条），再逐条报身份/槽位/孤儿 —— 对齐只改这次响应，不落盘。
    #[test]
    fn an_input_without_a_live_slot_is_reported_as_an_orphan() {
        let (_dir, state) = state_with_shape("inputs-orphan", 2, 2);
        let mut model = Model::empty(2);
        model.content = vec![
            ContentChannel {
                id: "s:bus/0".to_string(),
                label: "input bus 0".to_string(),
                stream_id: "bus".to_string(),
                channel_in_stream: 0,
                orphaned: false,
            },
            // 流 239.69.5.5:5004 已经从 AES67 配置里删掉：身份保留、槽位没有。
            ContentChannel {
                id: "s:239.69.5.5:5004/3".to_string(),
                label: "239.69.5.5:5004 ch3".to_string(),
                stream_id: "gone-stream".to_string(),
                channel_in_stream: 3,
                orphaned: false,
            },
        ];
        model.cells = vec![Cell {
            in_channel: "s:239.69.5.5:5004/3".to_string(),
            out_channel: "motu:1".to_string(),
            gain_db: -6.0,
            connected: true,
            last_connected_gain_db: Some(-6.0),
            connected_at_version: Some(0),
            filter: None,
        }];
        state.model().save(model).expect("save model");
        let body = compose(&state);
        let inputs = body["inputs"].as_array().expect("inputs");
        // GET 每次都按当前流表在内存里对齐：运行期合成总线是 2 格，所以补出 s:bus/1；
        // 被 cell 引用、流已删的那条保留在最后并标孤儿（绝不是“只剩模型里那两条”）。
        assert_eq!(inputs.len(), 3, "{body}");
        let find = |id: &str| {
            inputs
                .iter()
                .find(|input| input["id"] == json!(id))
                .unwrap_or_else(|| panic!("input {id} missing: {body}"))
        };
        let live = find("s:bus/0");
        assert_eq!(live["slot"], json!(0));
        assert_eq!(live["orphaned"], json!(false));
        let added = find("s:bus/1");
        assert_eq!(added["slot"], json!(1));
        assert_eq!(added["orphaned"], json!(false));
        let gone = find("s:239.69.5.5:5004/3");
        assert_eq!(gone["stream_key"], json!("239.69.5.5:5004"));
        assert_eq!(gone["channel_in_stream"], json!(3));
        assert_eq!(gone["slot"], Value::Null, "{body}");
        assert_eq!(gone["orphaned"], json!(true), "{body}");
        // 对齐只在内存里：磁盘上的模型仍然只有那 2 条（GET 绝不写 model.json）。
        assert_eq!(state.model().reload().model.content.len(), 2);
        // 接线原样保留、没有改指。
        assert_eq!(body["cells"][0]["in_channel"], json!("s:239.69.5.5:5004/3"));
        assert_eq!(body["cells"][0]["out_channel"], json!("motu:1"));
    }

    /// 运行期流表拿不到：`slot` 一律 null + 原因（不编造槽位），接线本身不受影响。
    #[test]
    fn slot_is_null_and_explained_when_the_runtime_stream_table_is_unavailable() {
        let (_dir, state) = state_with_down_runtime("inputs-slot-unknown");
        let mut model = Model::empty(2);
        model.content = vec![ContentChannel {
            id: "s:bus/0".to_string(),
            label: "input bus 0".to_string(),
            stream_id: "bus".to_string(),
            channel_in_stream: 0,
            orphaned: false,
        }];
        state.model().save(model).expect("save model");
        let body = compose(&state);
        assert_eq!(body["inputs"][0]["id"], json!("s:bus/0"), "{body}");
        assert_eq!(body["inputs"][0]["slot"], Value::Null);
        // 拿不到流表就不敢说“孤儿”：只如实报模型里的标记。
        assert_eq!(body["inputs"][0]["orphaned"], json!(false));
        let reason = body["reasons"]["inputs.slot"]
            .as_str()
            .expect("reasons.inputs.slot must explain the null slot");
        assert!(reason.contains("不编造槽位"), "{reason}");
    }

    // -----------------------------------------------------------------------
    // T318b：老 model.json 在启动加载时迁移一次（落盘），之后幂等
    // -----------------------------------------------------------------------

    /// 旧 daemon 写的 model.json（内容声道 id = 槽位 `c<N>`）在启动加载时迁移成稳定 id 并
    /// **落盘一次**：cells 的 `in_channel` 跟着改写、版号不动；再跑一次什么都不改。
    #[test]
    fn startup_seed_migrates_legacy_content_ids_once() {
        let (_dir, state) = state_with_shape("seed-migrate", 2, 2);
        std::fs::create_dir_all(state.state_dir()).expect("state dir");
        // 旧 daemon 写的模型：id c0/c1（记录着运行期合成总线的第 0/1 路），接线接在 c1 上。
        let legacy: Model = serde_json::from_value(json!({
            "schema": "khaen-model/v1",
            "version": 5,
            "dac_channels": 2,
            "content_channels": [
                { "id": "c0", "label": "input bus 0", "stream_id": "bus", "channel_in_stream": 0 },
                { "id": "c1", "label": "input bus 1", "stream_id": "bus", "channel_in_stream": 1 }
            ],
            "channels": [],
            "cells": [{ "in_channel": "c1", "out_channel": "motu:1", "gain_db": -6.0, "connected": true }]
        }))
        .expect("legacy model");
        std::fs::write(
            state.model().path(),
            serde_json::to_vec_pretty(&legacy).expect("encode"),
        )
        .expect("write model.json");
        println!(
            "before =\n{}",
            serde_json::to_string_pretty(&legacy).expect("json")
        );
        let outcome = crate::model::seed_model_at_startup(&state);
        assert_eq!(
            outcome,
            crate::model::SeedOutcome::Migrated {
                content: 2,
                channels: 2,
                renamed: 2,
                orphaned: 0,
            }
        );
        // 落盘：内容 id 与 cell 都成了稳定身份，版本号仍是 5（迁移不是一次 commit）。
        let stored: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("json");
        println!(
            "after =\n{}",
            serde_json::to_string_pretty(&stored).expect("json")
        );
        assert_eq!(stored["content_channels"][0]["id"], json!("s:bus/0"));
        assert_eq!(stored["content_channels"][1]["id"], json!("s:bus/1"));
        assert_eq!(stored["content_id_scheme"], json!("stable-v2"));
        assert_eq!(stored["cells"][0]["in_channel"], json!("s:bus/1"));
        assert_eq!(stored["version"], json!(5));
        // 幂等：stable-v2 直接跳过迁移，什么都不改（也绝不覆盖用户模型）。
        assert_eq!(
            crate::model::seed_model_at_startup(&state),
            crate::model::SeedOutcome::Kept {
                content: 2,
                channels: 2,
            }
        );
        let again: Value =
            serde_json::from_slice(&std::fs::read(state.model().path()).expect("model.json"))
                .expect("json");
        assert_eq!(again, stored);
    }
}
