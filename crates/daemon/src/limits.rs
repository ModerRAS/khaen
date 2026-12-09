//! GET /api/limits：WebUI 能填的范围（SPEC `3.16 + v10/v11 增量）。
//!
//! # 为什么有这个端点
//!
//! 前端不许硬编码任何上限/预算/抽头候选：设备（admission 预算）、DSP（卷积核上限）、
//! designer（分频族与阶）三处都会变，一旦前端抄一份，改后端就静默漂移。这里把三处的
//! **事实源**读出来一次性给前端：
//!
//! - `max_*` / `max_latency_samples` / `max_matrix_*` 来自 [`khaen_host::admission::AdmissionLimits`]
//!   （生产是后端可配字段，本端点读默认值）；
//! - `crossover_taps_min/max/default` 来自 model::compile 的运行期常量
//!   （max 即 direct 卷积核上限 `DIRECT_MAX_TAPS`）；
//! - `crossover_types` 来自 [`crate::model::FilterType::ALL`]，其族/阶语义由 designer 裁决；
//! - `crossover_latency_ms` 是 `(taps-1)/2` 样本按**当前 plan_rate** 换算的毫秒对照表；
//! - `block_frames` / `sample_rate` 来自运行期格式探测（process 引擎配置或 rt-host channels status）。
//!
//! # 边界
//!
//! - 拿不到运行期格式时 `block_frames`/`sample_rate`/`crossover_latency_ms` 是 `null` +
//!   `reasons`，**不假定 48000 Hz**（换采样率后同一 taps 的 ms 会变）。
//! - 本端点只读、幂等、不碰设备，也不会因为模型缺失而失败。

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use khaen_host::admission::AdmissionLimits;

use crate::model::compile::{
    round1, DEFAULT_CROSSOVER_TAPS, MAX_CROSSOVER_TAPS, MIN_CROSSOVER_TAPS,
};
use crate::model::{
    probe_runtime, CrossoverMode, FilterType, MAX_CELL_GAIN_DB, MAX_DELAY_MS, MAX_LEVEL_DB,
    MIN_CELL_GAIN_DB, MIN_LEVEL_DB,
};
use crate::DaemonState;

/// `/api/limits` 响应的 schema。
pub const SCHEMA: &str = "khaen-limits/v1";
/// taps -> ms 对照表的抽头候选（契约 `3.16 的四个点；前端不得硬编码）。
pub const CROSSOVER_TAPS_OPTIONS: [u32; 4] = [512, 1024, 2048, 4096];
/// 拿不到运行期采样率时的原因（稳定文案；绝不假定 48000）。
pub const NO_SAMPLE_RATE: &str =
    "the current plan sample rate is unknown (the rt-host channels status is unavailable and this daemon has no local engine format), so the taps -> ms table cannot be computed; the daemon does not assume 48000 Hz";

/// 组装 /api/limits 路由（挂在全局 auth 中间件之下）。
pub fn routes() -> Router<Arc<DaemonState>> {
    Router::new().route("/api/limits", get(get_limits))
}

/// GET /api/limits：范围与预算（`ok` 恒 true；拿不到的字段 null + `reasons`，不 500）。
pub(crate) async fn get_limits(State(state): State<Arc<DaemonState>>) -> Response {
    let worker = Arc::clone(&state);
    // 运行期格式探测要走控制通道（可能阻塞）：放到 blocking 线程池，不卡 axum reactor。
    match tokio::task::spawn_blocking(move || compose(&worker)).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(join_error) => {
            let _ = join_error;
            (StatusCode::OK, Json(degraded_body())).into_response()
        }
    }
}

/// 聚合任务 panic 时的兜底：schema 完整、运行期字段 null + 原因，仍 200。
fn degraded_body() -> Value {
    json!({
        "ok": true,
        "schema": SCHEMA,
        "block_frames": Value::Null,
        "sample_rate": Value::Null,
        "crossover_latency_ms": Value::Null,
        "reasons": {
            "block_frames": "the limits aggregation task failed before the runtime format was probed",
            "sample_rate": "the limits aggregation task failed before the runtime format was probed",
        },
    })
}

/// 合成 GET /api/limits 响应（同步；调用方在 blocking 线程池里）。
fn compose(state: &DaemonState) -> Value {
    let limits = AdmissionLimits::default();
    let (runtime, mut reasons) = probe_runtime(state);
    let block_frames = runtime.as_ref().map(|runtime| runtime.block_frames);
    let sample_rate = runtime.as_ref().map(|runtime| runtime.sample_rate);
    let latency_table = match sample_rate {
        Some(rate) => crossover_latency_ms(rate),
        None => {
            reasons.insert(
                "crossover_latency_ms".to_string(),
                NO_SAMPLE_RATE.to_string(),
            );
            Value::Null
        }
    };
    let modes: Vec<Value> = CrossoverMode::ALL
        .iter()
        .map(|mode| json!(mode.as_str()))
        .collect();
    let types: Vec<Value> = FilterType::ALL
        .iter()
        .map(|kind| json!(kind.as_str()))
        .collect();
    // 校验用的同一份常量（CrossoverMode::allowed_types），不要两处各写一份。
    let mut types_by_mode = Map::new();
    for mode in CrossoverMode::ALL {
        types_by_mode.insert(
            mode.as_str().to_string(),
            Value::Array(
                mode.allowed_types()
                    .iter()
                    .map(|kind| json!(kind.as_str()))
                    .collect(),
            ),
        );
    }
    let taps_options: Vec<Value> = CROSSOVER_TAPS_OPTIONS
        .iter()
        .map(|taps| json!(taps))
        .collect();
    json!({
        "ok": true,
        "schema": SCHEMA,
        // model.json 的 schema 常量（与存储层同源）：前端据此判断模型是否兼容，
        // 不必再为这一条单独发一次 GET /api/routing。
        "model_schema": crate::model::MODEL_SCHEMA,
        // 来自 AdmissionLimits：生产是后端可配字段，前端不得硬编码。
        "max_plan_bytes": limits.max_plan_bytes,
        "max_coefficients": limits.max_coefficients,
        "max_matrix_cells": limits.max_matrix_cells,
        "max_matrix_taps_per_cell": limits.max_matrix_taps_per_cell,
        "max_latency_samples": limits.max_latency_samples,
        "max_lanes": limits.max_lanes,
        "max_input_channels": limits.max_input_channels,
        "max_dac_channels": limits.max_dac_channels,
        // 来自 model 的字段范围（写接口 422 的同一份常量）。
        "max_delay_ms": MAX_DELAY_MS,
        "min_level_db": MIN_LEVEL_DB,
        "max_level_db": MAX_LEVEL_DB,
        "min_cell_gain_db": MIN_CELL_GAIN_DB,
        "max_cell_gain_db": MAX_CELL_GAIN_DB,
        // 分频域：族/阶来自 designer，taps 来自运行期卷积核上限。
        "crossover_modes": modes,
        "crossover_types": types,
        "crossover_types_by_mode": Value::Object(types_by_mode),
        "crossover_taps_min": MIN_CROSSOVER_TAPS,
        "crossover_taps_max": MAX_CROSSOVER_TAPS,
        "crossover_taps_default": DEFAULT_CROSSOVER_TAPS,
        "crossover_taps_options": taps_options,
        "crossover_latency_ms": latency_table,
        // 运行期格式（同一份快照；拿不到 null + reasons）。
        "block_frames": block_frames,
        "sample_rate": sample_rate,
        "reasons": reasons_json(&reasons),
    })
}

/// taps -> 毫秒对照表：群延迟 D = (taps-1)/2 样本，按当前 plan rate 换算。
fn crossover_latency_ms(sample_rate: u32) -> Value {
    let rate = f64::from(sample_rate);
    let mut table = Map::new();
    for taps in CROSSOVER_TAPS_OPTIONS {
        let samples = (u64::from(taps).saturating_sub(1)) / 2;
        table.insert(
            taps.to_string(),
            json!(round1(samples as f64 * 1000.0 / rate)),
        );
    }
    Value::Object(table)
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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "khaen-daemon-limits-{}-{tag}-{unique}",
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

    fn state(tag: &str) -> (TempDir, DaemonState) {
        let dir = TempDir::new(tag);
        let state = DaemonState::new_with_auth(
            EngineConfig {
                block_frames: 128,
                sample_rate: 48_000,
                input_channels: 22,
                output_channels: 22,
            },
            crate::auth::AuthConfig::for_tests(&dir.0),
        )
        .expect("daemon state");
        (
            dir,
            state.with_host_link(crate::host_link::HostLink::process()),
        )
    }

    /// 上限必须逐项等于 AdmissionLimits 的真实默认值（不是端点自己编的数）。
    #[test]
    fn limits_mirror_admission_and_designer_domains() {
        let (_dir, state) = state("domains");
        let body = compose(&state);
        let limits = AdmissionLimits::default();
        assert_eq!(body["max_lanes"], json!(limits.max_lanes));
        assert_eq!(body["max_input_channels"], json!(limits.max_input_channels));
        assert_eq!(body["max_dac_channels"], json!(limits.max_dac_channels));
        assert_eq!(body["max_plan_bytes"], json!(limits.max_plan_bytes));
        assert_eq!(body["max_coefficients"], json!(limits.max_coefficients));
        assert_eq!(body["max_matrix_cells"], json!(limits.max_matrix_cells));
        assert_eq!(
            body["max_matrix_taps_per_cell"],
            json!(limits.max_matrix_taps_per_cell)
        );
        assert_eq!(
            body["max_latency_samples"],
            json!(limits.max_latency_samples)
        );
        // 分频域来自 designer：12 个类型、没有 "linear"。
        let types = body["crossover_types"].as_array().expect("types");
        assert_eq!(types.len(), 12);
        assert!(types.contains(&json!("LR6")));
        assert!(types.contains(&json!("BW8")));
        assert!(!types.contains(&json!("linear")));
        assert_eq!(body["crossover_modes"], json!(["iir", "fir"]));
        assert_eq!(
            body["crossover_taps_options"],
            json!([512, 1024, 2048, 4096])
        );
        assert_eq!(body["crossover_taps_min"], json!(MIN_CROSSOVER_TAPS));
        assert_eq!(body["crossover_taps_max"], json!(MAX_CROSSOVER_TAPS));
        assert_eq!(
            body["crossover_taps_default"],
            json!(DEFAULT_CROSSOVER_TAPS)
        );
    }

    /// 运行期格式（process 目标用进程内引擎配置）+ taps -> ms 对照表。
    #[test]
    fn latency_table_uses_the_live_plan_rate() {
        let (_dir, state) = state("rate");
        let body = compose(&state);
        assert_eq!(body["block_frames"], json!(128));
        assert_eq!(body["sample_rate"], json!(48_000));
        // 48 kHz：(taps-1)/2 样本 -> 1024 => 511 样本 => 10.6 ms。
        assert_eq!(body["crossover_latency_ms"]["512"], json!(5.3));
        assert_eq!(body["crossover_latency_ms"]["1024"], json!(10.6));
        assert_eq!(body["crossover_latency_ms"]["2048"], json!(21.3));
        assert_eq!(body["crossover_latency_ms"]["4096"], json!(42.6));
    }
}
