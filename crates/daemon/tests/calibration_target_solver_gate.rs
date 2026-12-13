//! 第 2 步（`/api/calibration/target-curves` 落盘门）与第 3 步（`calibration_solve` 用户曲线门）
//! 的**一致性**测试（2026-12-13 四步 E2E 实测缺陷 1 的回归）。
//!
//! 现场（HANDOFF/20261213-khaen-four-step-sim-e2e/job-0013）：6 点目标曲线
//! `POST /api/calibration/target-curves` 返回 **201 保存成功**，随后 calibration_solve job 以
//! `E_TARGET_CURVE_INVALID`（"用户目标曲线点数 6 < 8"，`USER_CURVE_MIN_POINTS = 8`）失败 ——
//! 用户在"画完保存成功"之后才在第 3 步被打回。
//!
//! 修复：targets 端点落盘前调用**求解器的同一个函数**
//! `khaen_calibration::peq_fit::validate_user_target_curve_points`（不复制第二份规则）。
//! 本文件对**同一份曲线**同时问两端，断言 code 与失败原因（求解器消息）完全一致：
//! - 6 点：REST 400 / 求解器 E_TARGET_CURVE_INVALID，两端消息逐字相同，reason 落既有码表
//!   `E_TGT_POINTS`；
//! - 8 点（求解器下限）：两端都接受（REST 201 + 求解器 `prepare_target_for_source` 成功）；
//! - 相对 1 kHz 的 boost 超求解器 +3 dB 硬帽：显式 `max_boost_db` 抬不过去，两端同样拒收
//!   （reason `E_TGT_BOOST`）。
//!
//! 求解侧不另造夹具：直接走 calibration_solve 的内部入口
//! `prepare_target_for_source(..., TargetSource::UserCurve)`（`fit_peq` 就是调它），曲线按
//! `solve_job::import_curve_at_rate` 同一组 designer 导入选项在求解采样率下重建。

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use khaen_calibration::peq_fit::{
    prepare_target_for_source, TargetSource, E_TARGET_CURVE_INVALID, USER_CURVE_TARGET_ID,
};
use khaen_daemon::audio_profile::{AudioProfile, SpeakerRole};
use khaen_designer::targets::{import_json_bytes, ImportOptions, TargetCurve, TARGET_SCHEMA};

const CURVES: &str = "/api/calibration/target-curves";
const PROJECT: &str = "demo";
/// 求解采样率（calibration_solve 的离线数学在 48 kHz 上跑）。
const SOLVE_RATE_HZ: u32 = 48_000;
/// 求解器的参考频率（`PeqFitOptions::default().reference_freq_hz`）。
const REFERENCE_FREQ_HZ: f64 = 1_000.0;

/// 把一个布局写进已保存的 audio profile（与 tests/calibration_targets.rs 同一份夹具）。
fn profile_json(rows: &[(u16, &str)]) -> Value {
    let mut profile = AudioProfile::default();
    for row in profile.outputs.iter_mut() {
        row.enabled = false;
        row.role = SpeakerRole::None;
    }
    for (dac, role) in rows {
        let row = profile
            .outputs
            .iter_mut()
            .find(|row| row.dac == *dac)
            .expect("profile has a row for every device channel");
        row.enabled = true;
        row.role = SpeakerRole::parse(role).expect("canonical role");
    }
    profile.to_json()
}

async fn spawn_with_layout(rows: &[(u16, &str)]) -> (support::TestServer, support::TempStateDir) {
    let dir = support::TempStateDir::new("target-solver-parity");
    let bytes = serde_json::to_vec(&profile_json(rows)).expect("profile bytes");
    fs::write(dir.path().join("audio-profile.json"), bytes).expect("write audio profile");
    let mut server = support::spawn_at(dir.path()).await;
    server.sign_in().await;
    (server, dir)
}

fn targets_dir(dir: &Path) -> PathBuf {
    dir.join("projects").join(PROJECT).join("targets")
}

fn stored_curve_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(targets_dir(dir)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// 20 Hz-20 kHz 但只有 6 点：designer 导入门放行（点数 >= 2），求解器用户曲线门拒收（>= 8）。
fn six_point_curve() -> Vec<Value> {
    [20.0, 50.0, 200.0, 1000.0, 5000.0, 20000.0]
        .into_iter()
        .map(|hz| json!({"hz": hz, "db": 0.0}))
        .collect()
}

/// 8 点（= 求解器下限）全带网格。
fn eight_point_curve() -> Vec<Value> {
    [20.0, 50.0, 100.0, 200.0, 1000.0, 5000.0, 10000.0, 20000.0]
        .into_iter()
        .map(|hz| json!({"hz": hz, "db": 0.0}))
        .collect()
}

/// 把 REST 请求里的同一份点重建成求解器吃的 TargetCurve。
///
/// 导入选项与 `crate::calibration::targets::import_curve_at_rate`（solve_job 读落盘曲线时用它）
/// 一致：allow_boost=true + require_20_20k_coverage=true，runtime_rate = 求解采样率。
fn solver_target(points: &[Value]) -> TargetCurve {
    let document = json!({
        "schema": TARGET_SCHEMA,
        "frequency_unit": "Hz",
        "magnitude_unit": "dB",
        "runtime_rate": f64::from(SOLVE_RATE_HZ),
        "normalization": "ref_1k",
        "reference_gain_db": 0.0,
        "interpolation": "log_frequency_linear",
        "edge_policy": "hold",
        "points": points
            .iter()
            .map(|point| json!({"freq_hz": point["hz"], "mag_db": point["db"]}))
            .collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec(&document).expect("target json");
    let options = ImportOptions::new(f64::from(SOLVE_RATE_HZ))
        .with_allow_boost(true)
        .with_require_20_20k_coverage(true);
    import_json_bytes(&bytes, &options).expect("the designer import gate accepts both fixtures")
}

/// 求解侧对同一份曲线的结论（calibration_solve 的 fit 入口）。
///
/// 成功时返回 (目标形状 id, 点数)：`TargetShape` 不实现 Debug，测试只需要这两个值。
fn solve_side(points: &[Value]) -> Result<(String, usize), String> {
    let target = solver_target(points);
    prepare_target_for_source(
        &target,
        SOLVE_RATE_HZ,
        REFERENCE_FREQ_HZ,
        TargetSource::UserCurve,
    )
    .map(|shape| (shape.id, shape.point_count))
    .map_err(|error| format!("{}: {}", error.code, error.message))
}

async fn create(
    server: &support::TestServer,
    points: &[Value],
    extra: Value,
) -> support::HttpResponse {
    let mut body = json!({"project": PROJECT, "group": "front", "points": points});
    if let (Some(object), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    support::request_json(server, "POST", CURVES, &body.to_string()).await
}

// ---------------------------------------------------------------------------
// 1) 6 点：两端同一 code、同一失败原因，且保存时就不落盘
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn the_six_point_curve_is_rejected_by_the_same_gate_and_reason_on_both_steps() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let points = six_point_curve();

    // 第 2 步：保存时就拒（不再 201）。
    let response = create(&server, &points, json!({})).await;
    assert_eq!(
        response.status,
        400,
        "step 2 must reject at save time: {}",
        response.body_text()
    );
    let rest = response.json();
    assert_eq!(rest["error"]["code"], json!(E_TARGET_CURVE_INVALID));
    assert_eq!(
        rest["error"]["details"]["reason"],
        json!("E_TGT_POINTS"),
        "the reason must come from the existing sub-code table: {rest}"
    );
    assert_eq!(rest["error"]["details"]["field"], json!("points"), "{rest}");

    // 第 3 步：求解器同一个函数对同一份曲线的结论。
    let solve_error = solve_side(&points).expect_err("the solve job must reject the same curve");
    assert_eq!(
        solve_error,
        format!("{E_TARGET_CURVE_INVALID}: 用户目标曲线点数 6 < 8")
    );

    // 两端一致：同一个 code；REST 的 details.detail 是求解器的人读消息，逐字相同。
    let solver_message = "用户目标曲线点数 6 < 8";
    assert_eq!(
        rest["error"]["details"]["detail"].as_str(),
        Some(solver_message),
        "the REST detail must be the solver's own message: {rest}"
    );
    assert_eq!(
        rest["error"]["code"].as_str(),
        Some(E_TARGET_CURVE_INVALID),
        "{rest}"
    );
    assert!(
        rest["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains(solver_message),
        "the message must carry the solver's reason so step 2 shows why step 3 would fail: {rest}"
    );

    // 不落盘：被拒的曲线没有写进工程目录。
    assert!(
        stored_curve_files(dir.path()).is_empty(),
        "a rejected curve must not be stored: {:?}",
        stored_curve_files(dir.path())
    );
}

// ---------------------------------------------------------------------------
// 2) 8 点（求解器下限）：两端都接受
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn the_eight_point_curve_is_accepted_by_both_steps() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let points = eight_point_curve();

    let response = create(&server, &points, json!({})).await;
    assert_eq!(
        response.status,
        201,
        "8 points are at the solver floor: {}",
        response.body_text()
    );
    let rest = response.json();
    assert_eq!(rest["point_count"], json!(8));
    assert_eq!(rest["coverage"]["covers_20_20k"], json!(true));
    let id = rest["id"].as_str().expect("curve id").to_string();
    assert_eq!(stored_curve_files(dir.path()), vec![format!("{id}.json")]);

    let (shape_id, shape_points) =
        solve_side(&points).expect("the solve job accepts the curve the endpoint stored");
    assert_eq!(shape_points, 8);
    assert_eq!(shape_id, USER_CURVE_TARGET_ID);
}

// ---------------------------------------------------------------------------
// 3) 求解器的 +3 dB boost 硬帽：显式 max_boost_db 抬不过去，两端同样拒
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn the_solver_boost_ceiling_is_the_same_on_both_steps() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    // 20 Hz 抬 4 dB（相对 1 kHz 的 boost = 4 dB）：本端点默认 cap 是 6 dB、显式 9 dB 也放行，
    // 但求解器的用户曲线硬帽是 +3 dB —— 保存时就必须拒。
    let mut points = eight_point_curve();
    points[0]["db"] = json!(4.0);

    let response = create(&server, &points, json!({"max_boost_db": 9.0})).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    let rest = response.json();
    assert_eq!(rest["error"]["code"], json!(E_TARGET_CURVE_INVALID));
    assert_eq!(
        rest["error"]["details"]["reason"],
        json!("E_TGT_BOOST"),
        "{rest}"
    );

    let solve_error = solve_side(&points).expect_err("the solve job must reject 4 dB of boost");
    assert!(
        solve_error.starts_with(E_TARGET_CURVE_INVALID),
        "{solve_error}"
    );
    assert!(solve_error.contains("boost"), "{solve_error}");
    let solver_message = solve_error
        .strip_prefix(&format!("{E_TARGET_CURVE_INVALID}: "))
        .expect("code prefix");
    assert_eq!(
        rest["error"]["details"]["detail"].as_str(),
        Some(solver_message),
        "the REST detail must be the solver's own message: {rest}"
    );

    assert!(
        stored_curve_files(dir.path()).is_empty(),
        "a rejected curve must not be stored: {:?}",
        stored_curve_files(dir.path())
    );

    // 同一份网格把 20 Hz 收回 3 dB（= 硬帽）后两端都接受：上下文没有别的差异。
    points[0]["db"] = json!(3.0);
    let accepted = create(&server, &points, json!({"max_boost_db": 9.0})).await;
    assert_eq!(accepted.status, 201, "{}", accepted.body_text());
    solve_side(&points).expect("3 dB is within the solver hard cap");
}
