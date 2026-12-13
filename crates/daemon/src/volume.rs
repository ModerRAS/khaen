//! 软件总音量（D-030）：`GET/PUT /api/volume` + 持久化 + 引擎重启后的恢复。
//!
//! # 为什么这样做
//!
//! 音量页原先的做法是“逐 lane 保护增益草稿 + 满屏协议术语”（surface=volume 两阶段），那不是
//! 总音量：用户要的是**软件内**“现在多大声”的一个旋钮，和声卡/功放硬件音量无关。D-030 定稿：
//!
//! - 唯一真值源是 rt-host 输出级（`OutputStage::master_gain`：保护/DSP 之后、静音之前，与每路
//!   增益相乘）。daemon 不自己算电平、不碰 CueMix/ALSA（那是 `/api/motu*` 的独立模块）；
//! - 范围 **−60…0 dB**，上限恒为 0：软件内只减不增，任何路径都不得产生 >0 dB 的总增益；
//!   −60 dB 及以下视作静音（另有一个独立静音开关 = 既有 `program_mute`，不另造状态）；
//! - 持久化到**既有设置文件 model.json**（`master_volume_db` 加法字段，不新开配置文件）。它只存
//!   daemon 侧的用户设置，不参与方案编译（不改 graph_id / config_version）；
//! - 恢复：rt-host 重启后输出级回到 0 dB，daemon 的恢复看门狗按持久值重新下发（op 幂等）；
//!   daemon 重启后同理，所以“重启 rt-host / daemon 都回到上次的值”。
//!   静音开关（`{muted}`）从 T42 起把**用户意图**也写进 `model.json` 的
//!   `desired_mute` 加法字段，但恢复由 [`crate::mute_restore`] 负责：它要等方案重推完成
//!   （`plan_watch.in_sync`）并过安全门才解除静音。rt-host 的 `KHAEN_START_MUTED` 启动静音
//!   仍是 fail-closed 基线——不能把“上次没静音”当成重启后的安全策略。
//!
//! # 备选与被否掉的做法
//!
//! - **在 daemon 里再存一份“当前电平”并自己算增益**：两份事实来源必然分叉（页面显示 -6 dB、
//!   引擎实际 0 dB），D-008 明令禁止；所以 GET 只报 rt-host 的回读，拿不到就 null + 原因。
//! - **新开 volume.json 配置文件**：设置文件已经有一份（model.json），多一份就多一套“哪个是
//!   真的”的解释成本；也不新建 plan 字段（音量不是方案内容）。
//! - **正增益 / 自动归一化**：D-030 明确“不需要正的，最大就是零”，越界一律 400。
//!
//! # 边界
//!
//! - `KHAEN_RT_TARGET=process`（daemon 进程内引擎）没有输出级，也没有总音量：GET 给
//!   `available:false` + 具体原因，PUT 503 `host_link_unsupported`，不假装成功。
//! - `model.json` 还不存在（新装、种子还没写）时值无法持久化：PUT 仍会下发生效，但回执里
//!   `persisted:false` + `persist_reason`，不谎报“已保存”。
//! - 越界只拒绝、不静默钳制（钳制只是输出级里的最后防线）。
//! - 发声/设备：本模块只改数字域增益，不碰硬件音量、不出声。

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use khaen_host::output_stage::{MASTER_VOLUME_MAX_DB, MASTER_VOLUME_MIN_DB};

use crate::api_error::{read_json_body, ApiError};
use crate::host_link::{LinkSnapshot, Target, WireReply};
use crate::DaemonState;

/// 串行化「用户下发 + 落盘」与恢复看门狗。
///
/// 为什么需要：恢复线程按持久值比较回读，如果它恰好在「rt-host 已接受新值、model.json 还没写」
/// 的窗口里跑一轮，就会把旧值推回去（滑块“自己弹回”）。两个入口都用这把锁，窗口不存在。
static VOLUME_OP_LOCK: Mutex<()> = Mutex::new(());

/// 取音量操作锁（poison 视为可恢复：临界区里没有会 panic 的逻辑）。
fn volume_op_lock() -> MutexGuard<'static, ()> {
    VOLUME_OP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// GET/PUT `/api/volume`。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new().route("/api/volume", get(get_volume).put(put_volume))
}

/// 恢复看门狗开关（`0`/`off` 关闭，默认开）。
pub const ENV_RESTORE_ENABLED: &str = "KHAEN_VOLUME_RESTORE";
/// 恢复看门狗间隔（毫秒，默认 2000）。
pub const ENV_RESTORE_INTERVAL_MS: &str = "KHAEN_VOLUME_RESTORE_MS";
/// 默认探测间隔（毫秒）。rt-host 重启到恢复的验收目标是秒级，2 s 足够且不给控制通道加负载。
pub const DEFAULT_RESTORE_INTERVAL_MS: u64 = 2_000;
/// 允许的最小间隔（毫秒）：再密只是刷控制通道。
pub const MIN_RESTORE_INTERVAL_MS: u64 = 200;
/// 允许的最大间隔（毫秒）。
pub const MAX_RESTORE_INTERVAL_MS: u64 = 60_000;

/// 恢复看门狗配置（启动时解析一次，线程不读环境变量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreConfig {
    enabled: bool,
    interval: Duration,
}

impl Default for RestoreConfig {
    fn default() -> Self {
        Self::enabled()
    }
}

impl RestoreConfig {
    /// 开启（默认间隔）。
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_millis(DEFAULT_RESTORE_INTERVAL_MS),
        }
    }

    /// 关闭（排障用）。
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_millis(DEFAULT_RESTORE_INTERVAL_MS),
        }
    }

    /// 是否开启。
    pub fn is_enabled(self) -> bool {
        self.enabled
    }

    /// 探测间隔。
    pub fn interval(self) -> Duration {
        self.interval
    }

    /// 探测间隔（毫秒）。
    pub fn interval_ms(self) -> u64 {
        self.interval.as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// 纯解析（缺失/空串 = 默认；非法值返回稳定错误，与其它开关同样的 fail-closed）。
    pub fn parse(enabled: Option<&str>, interval_ms: Option<&str>) -> Result<Self, String> {
        let enabled = match enabled.map(str::trim).filter(|value| !value.is_empty()) {
            None => true,
            Some(value) => match value.to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => true,
                "0" | "false" | "off" | "no" => false,
                other => {
                    return Err(format!(
                        "{ENV_RESTORE_ENABLED}={other:?} is not a boolean (use 1/0, true/false, on/off, yes/no)"
                    ))
                }
            },
        };
        let interval_ms = match interval_ms.map(str::trim).filter(|value| !value.is_empty()) {
            None => DEFAULT_RESTORE_INTERVAL_MS,
            Some(value) => {
                let parsed = value.parse::<u64>().map_err(|_| {
                    format!("{ENV_RESTORE_INTERVAL_MS}={value:?} is not a positive integer (milliseconds)")
                })?;
                if !(MIN_RESTORE_INTERVAL_MS..=MAX_RESTORE_INTERVAL_MS).contains(&parsed) {
                    return Err(format!(
                        "{ENV_RESTORE_INTERVAL_MS}={parsed} is outside [{MIN_RESTORE_INTERVAL_MS}, {MAX_RESTORE_INTERVAL_MS}] ms"
                    ));
                }
                parsed
            }
        };
        Ok(Self {
            enabled,
            interval: Duration::from_millis(interval_ms),
        })
    }

    /// 从进程环境解析（只在 main 里调用一次）。
    pub fn from_env() -> Result<Self, String> {
        Self::parse(
            std::env::var(ENV_RESTORE_ENABLED).ok().as_deref(),
            std::env::var(ENV_RESTORE_INTERVAL_MS).ok().as_deref(),
        )
    }

    /// 一行启动日志。
    pub fn line(self) -> String {
        if self.enabled {
            format!(
                "volume restore watchdog enabled interval_ms={} (re-pushes the persisted software master volume after an engine restart)",
                self.interval_ms()
            )
        } else {
            format!("volume restore watchdog disabled by {ENV_RESTORE_ENABLED}=0")
        }
    }
}

// -------------------------------------------------------------------
// GET /api/volume
// -------------------------------------------------------------------

/// GET `/api/volume`（恒 200；拿不到就 null + 具体原因，不编数值）。
///
/// 字段：`{ok, db, muted, applied_block, available, reason, source, persisted_db, reasons}`。
/// `db`/`muted`/`applied_block` 是 **rt-host 回读**；`persisted_db` 是 daemon 持久化的用户设置
/// （重启恢复用，显式分开，别把两者混成一个数）。
pub(crate) async fn get_volume(State(state): State<Arc<DaemonState>>) -> Response {
    // 控制通道往返是阻塞 socket IO：丢到 blocking 池，不卡 axum reactor。
    let worker = Arc::clone(&state);
    let body = match tokio::task::spawn_blocking(move || read_volume(&worker)).await {
        Ok(body) => body,
        Err(join_error) => json!({
            "ok": true,
            "db": Value::Null,
            "muted": Value::Null,
            "applied_block": Value::Null,
            "available": false,
            "reason": format!("volume aggregation task failed: {join_error}"),
            "source": "daemon",
            "persisted_db": Value::Null,
            "reasons": { "db": "the daemon could not run the volume aggregation task" },
        }),
    };
    (StatusCode::OK, Json(body)).into_response()
}

/// 一次音量视图（GET 与 PUT 的回读共用；非实时路径）。
pub fn read_volume(state: &DaemonState) -> Value {
    let persisted = state.model().master_volume_db();
    let mut reasons = Map::new();
    let link = state.host_link().status_snapshot();
    match link {
        LinkSnapshot::Socket { status, .. } => {
            let db = status.get("master_volume_db").and_then(Value::as_f64);
            let muted = status.get("program_mute").and_then(Value::as_bool);
            let applied_block = status
                .get("master_volume_applied_block")
                .and_then(Value::as_u64);
            if db.is_none() {
                reasons.insert(
                    "db".to_string(),
                    json!("the running rt-host does not report master_volume_db (older build): no software master volume readback; the persisted setting is reported separately as persisted_db"),
                );
            }
            if muted.is_none() {
                reasons.insert(
                    "muted".to_string(),
                    json!("the running rt-host does not report program_mute (older build): the mute switch state cannot be read back"),
                );
            }
            json!({
                "ok": true,
                "db": db,
                "muted": muted,
                "applied_block": applied_block,
                "available": db.is_some(),
                "reason": if db.is_some() { Value::Null } else { json!("the running rt-host does not expose the software master volume; nothing is fabricated") },
                "source": "rt-host",
                "persisted_db": persisted,
                "reasons": Value::Object(reasons),
            })
        }
        LinkSnapshot::Unavailable { reason, .. } => json!({
            "ok": true,
            "db": Value::Null,
            "muted": Value::Null,
            "applied_block": Value::Null,
            "available": false,
            "reason": format!("rt-host control socket is unavailable: {reason}"),
            "source": "rt-host",
            "persisted_db": persisted,
            "reasons": Value::Object(reasons),
        }),
        LinkSnapshot::Process => json!({
            "ok": true,
            "db": Value::Null,
            "muted": Value::Null,
            "applied_block": Value::Null,
            "available": false,
            "reason": "the control target is the daemon in-process engine (KHAEN_RT_TARGET=process): it has no output stage, so it has no software master volume; point the daemon at rt-host (KHAEN_RT_TARGET=rt-host) to use it",
            "source": "daemon-process",
            "persisted_db": persisted,
            "reasons": Value::Object(reasons),
        }),
    }
}

// -------------------------------------------------------------------
// PUT /api/volume
// -------------------------------------------------------------------

/// PUT `/api/volume`：接受 `{db}` 或 `{muted}`（二选一）。
///
/// - `{db}`：校验范围 [−60, 0] dB → 控制通道 `master_volume` op → 成功后写 model.json →
///   回读 rt-host 状态并一起返回（receipt + 回读值）；
/// - `{muted}`：复用既有 `mute` op（= program_mute，不另造静音状态）→ 回读；
/// - 越界/字段问题 400（M1 错误体，点名字段与范围）；链路不可用 503；process 目标 503，不假成功。
pub(crate) async fn put_volume(
    State(state): State<Arc<DaemonState>>,
    body: axum::body::Body,
) -> Response {
    let object = match read_json_body(body).await {
        Ok(object) => object,
        Err(error) => return error.into_response(),
    };
    let db_field = object.get("db");
    let muted_field = object.get("muted");
    let request = match (db_field, muted_field) {
        (Some(_), Some(_)) => {
            return ApiError::bad_request(
                "give either db (software master volume, -60..0 dB) or muted (switch), not both",
            )
            .into_response();
        }
        (None, None) => {
            return ApiError::bad_request(
                "missing field: db (software master volume, -60..0 dB) or muted (switch)",
            )
            .into_response();
        }
        (Some(value), None) => {
            let Some(db) = value.as_f64() else {
                return ApiError::invalid_field(
                    "db",
                    "field db must be a number of decibels within [-60, 0] dB",
                )
                .into_response();
            };
            // 越界显式拒绝并点名字段与范围（>0 会制造削波；<−60 没有意义，−60 就是静音下限）。
            if !db.is_finite()
                || db > f64::from(MASTER_VOLUME_MAX_DB)
                || db < f64::from(MASTER_VOLUME_MIN_DB)
            {
                return ApiError::invalid_field(
                    "db",
                    format!(
                        "field db is {db} dB, outside the allowed range [-60, 0] dB: the software master volume never boosts above 0 dB (the maximum is a fixed 0 dB) and -60 dB is the mute floor"
                    ),
                )
                .with_detail("range_db", json!([MASTER_VOLUME_MIN_DB, MASTER_VOLUME_MAX_DB]))
                .with_detail("value", json!(db))
                .into_response();
            }
            VolumeRequest::SetDb(db as f32)
        }
        (None, Some(value)) => {
            let Some(muted) = value.as_bool() else {
                return ApiError::invalid_field(
                    "muted",
                    "field muted must be a boolean (true = mute the program output, false = unmute)",
                )
                .into_response();
            };
            VolumeRequest::SetMuted(muted)
        }
    };

    if state.host_link().target() == Target::Process {
        return ApiError::not_wired(
            "host_link_unsupported",
            "the control target is the daemon in-process engine (KHAEN_RT_TARGET=process): it has no output stage / master gain, so the software master volume cannot be applied; point the daemon at rt-host (KHAEN_RT_TARGET=rt-host)",
        )
        .into_response();
    }

    let worker = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || apply_volume(&worker, request)).await {
        Ok(response) => response,
        Err(join_error) => {
            ApiError::internal(format!("volume control task failed: {join_error}")).into_response()
        }
    }
}

/// 一次 PUT 请求（二选一，已在 handler 里校验过形状）。
#[derive(Debug, Clone, Copy, PartialEq)]
enum VolumeRequest {
    /// 设置软件总音量（dB；恒在 [−60, 0]）。
    SetDb(f32),
    /// 设置静音开关（= 既有 program_mute）。
    SetMuted(bool),
}

/// 回读是否已经跟上目标值（块边界生效 + 快照按块发布，回读可能滞后几十毫秒）。
fn readback_matches(body: &Value, expected_db: Option<f32>, expected_muted: Option<bool>) -> bool {
    let db_ok = match (expected_db, body.get("db").and_then(Value::as_f64)) {
        (Some(want), Some(got)) => (got as f32 - want).abs() <= 0.05,
        (Some(_), None) => false,
        (None, _) => true,
    };
    let muted_ok = match (expected_muted, body.get("muted").and_then(Value::as_bool)) {
        (Some(want), Some(got)) => want == got,
        (Some(_), None) => false,
        (None, _) => true,
    };
    db_ok && muted_ok
}

/// 有界等待回读跟上（最多约 150 ms），拿到真回读再返回；超时也给最后一次真回读 + receipt。
fn read_volume_confirming(
    state: &DaemonState,
    expected_db: Option<f32>,
    expected_muted: Option<bool>,
) -> Value {
    const ATTEMPTS: u32 = 6;
    const SLEEP_MS: u64 = 25;
    let mut body = read_volume(state);
    for _ in 0..ATTEMPTS {
        if readback_matches(&body, expected_db, expected_muted) {
            return body;
        }
        std::thread::sleep(Duration::from_millis(SLEEP_MS));
        body = read_volume(state);
    }
    body
}

/// 执行一次 PUT：下发 → 持久化（仅 db）→ 回读（等块边界生效后再返回）。
fn apply_volume(state: &DaemonState, request: VolumeRequest) -> Response {
    // 与恢复看门狗互斥：不在“已下发、未落盘”的窗口里被旧值覆盖。
    let _guard = volume_op_lock();
    let link = state.host_link();
    match request {
        VolumeRequest::SetDb(db) => {
            let reply = link.call(json!({ "op": "master_volume", "db": db }));
            let receipt = match reply {
                Ok(WireReply::Success(body)) => body,
                Ok(WireReply::Failure { code, body, .. }) => {
                    return (crate::http_status(&code), Json(body)).into_response();
                }
                Err(error) => {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(error.to_json()))
                        .into_response();
                }
            };
            // 下发成功后才落盘（先真实生效再承诺“记住了”）。
            let (persisted, persist_reason) = match state.model().set_master_volume_db(db) {
                Ok(Some(_)) => (true, Value::Null),
                Ok(None) => (
                    false,
                    json!("model.json does not exist yet (a fresh install: the seed/write path owns it), so the value was applied but not persisted"),
                ),
                Err(error) => (false, json!(format!("cannot write the setting to model.json: {error}"))),
            };
            let readback = read_volume_confirming(state, Some(db), None);
            let mut body = json!({
                "ok": true,
                "op": "master_volume",
                "receipt": receipt,
                "db": readback["db"],
                "muted": readback["muted"],
                "applied_block": receipt["applied_block"],
                "idempotent": receipt["idempotent"],
                "available": readback["available"],
                "reason": readback["reason"],
                "source": "rt-host",
                "persisted": persisted,
                "persist_reason": persist_reason,
                "persisted_db": readback["persisted_db"],
            });
            if let Some(object) = body.as_object_mut() {
                object.insert("reasons".to_string(), readback["reasons"].clone());
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        VolumeRequest::SetMuted(muted) => {
            let reply = link.call(json!({ "op": "mute", "mute": muted }));
            let receipt = match reply {
                Ok(WireReply::Success(body)) => body,
                Ok(WireReply::Failure { code, body, .. }) => {
                    return (crate::http_status(&code), Json(body)).into_response();
                }
                Err(error) => {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(error.to_json()))
                        .into_response();
                }
            };
            // T42：静音开关的**用户意图**持久化（rt-host 重启后由 crate::mute_restore 恢复；
            // rt-host 自己的 KHAEN_START_MUTED 启动静音仍是 fail-closed 基线，不受影响）。
            let (persisted, persist_reason) = crate::persist_desired_mute(state, muted);
            let readback = read_volume_confirming(state, None, Some(muted));
            let body = json!({
                "ok": true,
                "op": "mute",
                "receipt": receipt,
                "db": readback["db"],
                "muted": readback["muted"],
                "applied_block": receipt["applied_block"],
                "idempotent": receipt["idempotent"],
                "available": readback["available"],
                "reason": readback["reason"],
                "source": "rt-host",
                "persisted": persisted,
                "persist_reason": persist_reason,
                "persisted_db": readback["persisted_db"],
                "reasons": readback["reasons"].clone(),
            });
            (StatusCode::OK, Json(body)).into_response()
        }
    }
}

// -------------------------------------------------------------------
// 引擎重启后的恢复（看门狗）
// -------------------------------------------------------------------

/// 把持久化的总音量重新下发给刚启动的 rt-host（幂等）。返回要打的日志行（没做事 = None）。
///
/// 设计取舍：只在**持久值存在且不是 0 dB**时才探测/下发（0 dB 是引擎重启后的默认值，无需往返，
/// 也不给控制通道加无谓负载）。rt-host 还没发布快照（`master_volume_db` 缺失/null）时这一轮
/// 什么也不做，下一轮再看——不把“还没起来”当成“值不对”。
pub fn restore_once(state: &DaemonState) -> Option<String> {
    // 与用户 PUT 互斥（见 VOLUME_OP_LOCK 的说明）。
    let _guard = volume_op_lock();
    if state.host_link().target() != Target::RtHost {
        return None;
    }
    let persisted = state.model().master_volume_db()?;
    if persisted == MASTER_VOLUME_MAX_DB {
        return None;
    }
    let LinkSnapshot::Socket { status, .. } = state.host_link().status_snapshot() else {
        return None;
    };
    let Some(reported) = status.get("master_volume_db").and_then(Value::as_f64) else {
        // 旧 rt-host 不报这个字段：没有回读就没有“恢复”的依据，不猜。
        return None;
    };
    if (reported as f32 - persisted).abs() <= 0.05 {
        return None;
    }
    match state
        .host_link()
        .call(json!({ "op": "master_volume", "db": persisted }))
    {
        Ok(WireReply::Success(body)) => Some(format!(
            "re-pushed the persisted software master volume {persisted} dB to an engine that reported {reported} dB (applied_block={}, idempotent={})",
            body.get("applied_block").cloned().unwrap_or(Value::Null),
            body.get("idempotent").cloned().unwrap_or(Value::Null),
        )),
        Ok(WireReply::Failure { code, message, .. }) => Some(format!(
            "could not restore the persisted software master volume {persisted} dB: {code}: {message}"
        )),
        Err(error) => Some(format!(
            "could not restore the persisted software master volume {persisted} dB: {} ({})",
            error.message, error.code
        )),
    }
}

/// 恢复看门狗线程（main 启动时 spawn；阻塞循环，和 plan_watch 同构）。
pub fn run_restore_watch(state: Arc<DaemonState>, config: RestoreConfig) {
    if !config.is_enabled() {
        return;
    }
    loop {
        std::thread::sleep(config.interval());
        if let Some(line) = restore_once(&state) {
            println!("khaen-daemon volume restore: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readback_confirmation_never_accepts_the_old_value() {
        let stale = json!({ "db": 0.0, "muted": false });
        let fresh = json!({ "db": -6.0, "muted": false });
        // 旧回读不能算“已生效”——否则 PUT 会把旧值当结果返回（回读一致性就破了）。
        assert!(!readback_matches(&stale, Some(-6.0), None));
        assert!(readback_matches(&fresh, Some(-6.0), None));
    }

    #[test]
    fn readback_confirmation_handles_db_mute_and_unavailable() {
        // 1) db 目标：只要回读等于目标（±0.05 dB）就算跟上；不同就是没跟上。
        let at_minus_six = json!({ "db": -6.0, "muted": false });
        assert!(readback_matches(&at_minus_six, Some(-6.0), None));
        assert!(readback_matches(&json!({ "db": -6.02 }), Some(-6.0), None));
        assert!(!readback_matches(&json!({ "db": 0.0 }), Some(-6.0), None));
        // 2) 静音目标：只看 muted。
        assert!(readback_matches(
            &json!({ "muted": true }),
            None,
            Some(true)
        ));
        assert!(!readback_matches(
            &json!({ "muted": false }),
            None,
            Some(true)
        ));
        // 3) 回读拿不到（旧 rt-host / 链路不可用）：不算跟上，PUT 会等到超时后如实返回 null。
        assert!(!readback_matches(&json!({ "db": null }), Some(-6.0), None));
        assert!(!readback_matches(&json!({}), None, Some(true)));
    }

    #[test]
    fn restore_config_parses_env() {
        assert_eq!(
            RestoreConfig::parse(None, None).expect("default"),
            RestoreConfig::default()
        );
        assert!(RestoreConfig::parse(Some("1"), None)
            .expect("on")
            .is_enabled());
        assert!(!RestoreConfig::parse(Some("0"), None)
            .expect("off")
            .is_enabled());
        assert!(!RestoreConfig::parse(Some("off"), None)
            .expect("off word")
            .is_enabled());
        assert_eq!(
            RestoreConfig::parse(None, Some("500"))
                .expect("500ms")
                .interval_ms(),
            500
        );
        // 非法值 fail-closed（启动即失败，不静默按默认跑）。
        assert!(RestoreConfig::parse(Some("maybe"), None).is_err());
        assert!(RestoreConfig::parse(None, Some("0")).is_err());
        assert!(RestoreConfig::parse(None, Some("abc")).is_err());
    }
}
