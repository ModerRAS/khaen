//! 第 4 步「对比」端点的集成测试（GET /api/calibration/compare）。
//!
//! 覆盖（全部离线：合成扫频 WAV，不连设备、不出声）：
//! 1. 三条都有：工程里真实落盘 measurement + analysis + targets + solution 后，端点给出
//!    measured（来自 analysis/ir，逐通道，dB re 1 kHz）、target（该组当前曲线原样点集）、
//!    predicted（measured + solution.json 的 PEQ 级联），available=true 且 reasons 为空；
//! 2. 只有 measured：没有目标曲线、没有 solution 时，measured 仍给真实数据，
//!    target/predicted 为 null + 稳定原因码，available=false；
//! 3. 布局不可派生：没有 audio profile / 通道模型时三条都给 null + layout_unavailable
//!    （200，不猜 2.0、不 500）；
//! 4. 工程不存在/还没测过 -> **200** available=false + reasons.project=project_missing（T379：
//!    "数据还没有"不再用 404，与其它缺失态同形；见 docs/API.md §7.4）；
//!    组不在当前布局里 -> 404 E_COMPARE_GROUP_NOT_FOUND（这是请求写错，不是缺数据）；
//! 5. 参数校验：缺 group / 未知参数 -> 400 invalid_request；
//! 6. 只读：调用前后工程目录的文件清单（名字 + sha256）逐字节不变。

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};
use khaen_daemon::audio_profile::model::SpeakerRole;
use khaen_daemon::calibration::analysis::{
    analyze_project, render_reference, AnalysisRequest, QualityThresholds, StimulusSpec,
};
use khaen_daemon::calibration::measure_job::{
    CAPTURE_INDEX_SCHEMA, PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX,
};
use khaen_daemon::calibration::solve_job::{solve_project, SolveRequest};
use khaen_daemon::calibration::targets::{
    derive_groups, BoostBlock, CoverageBlock, CurveContent, CurvePoint, GroupsDerivation,
    SpeakerRow, TargetCurveFile, CURVE_SCHEMA, FAMILY_MAGNITUDE_ONLY, SOURCE_USER, TARGETS_DIR,
};
use khaen_host::sha256_hex;

const RATE: u32 = 48_000;
const COMPARE: &str = "/api/calibration/compare";
const PROJECT: &str = "demo";

// ---------------------------------------------------------------------------
// 合成测量（离线）
// ---------------------------------------------------------------------------

fn stimulus() -> StimulusSpec {
    StimulusSpec {
        seconds: 0.2,
        repeats: 1,
        pre_seconds: 0.5,
        post_seconds: 0.2,
        tail_s: 0.3,
        ..StimulusSpec::default()
    }
}

fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let nfft = next_pow2_at_least(a.len() + b.len());
    let fa = rfft(a, nfft);
    let fb = rfft(b, nfft);
    let product: Vec<C64> = fa
        .iter()
        .zip(fb.iter())
        .map(|(x, y)| C64::new(x.re * y.re - x.im * y.im, x.re * y.im + x.im * y.re))
        .collect();
    irfft(&product, nfft)
}

fn delta_ir(frames: usize, delay: usize, gain: f64) -> Vec<f64> {
    let mut ir = vec![0.0f64; frames];
    ir[delay] = gain;
    ir
}

fn synthetic_capture(stimulus: &StimulusSpec, ir: &[f64]) -> Vec<f64> {
    let frames = stimulus.validate().expect("declared frames");
    let window = frames.window_frames();
    let reference = render_reference(stimulus, &frames, window).expect("reference");
    let mut capture = convolve(&reference, ir);
    capture.truncate(window + ir.len() - 1);
    if capture.len() < window {
        capture.resize(window, 0.0);
    }
    capture
}

fn wav_pcm24(samples: &[f64], sample_rate_hz: u32) -> Vec<u8> {
    let channels = 1u16;
    let mut data = Vec::with_capacity(samples.len() * 3);
    for sample in samples {
        let mut int = (sample.clamp(-1.0, 1.0) * 8_388_608.0).round() as i64;
        int = int.clamp(-8_388_608, 8_388_607);
        for _ in 0..channels {
            data.push((int & 0xff) as u8);
            data.push(((int >> 8) & 0xff) as u8);
            data.push(((int >> 16) & 0xff) as u8);
        }
    }
    let block_align = channels * 3;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate_hz.to_le_bytes());
    out.extend_from_slice(&(sample_rate_hz * u32::from(block_align)).to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

/// 写一份采集 WAV，返回测量索引里的 capture 条目。
fn write_capture(project: &Path, channel: u32, samples: &[f64]) -> Value {
    let dir = project.join(PROJECT_MEASUREMENT_DIR);
    fs::create_dir_all(dir.join("capture")).expect("capture dir");
    let bytes = wav_pcm24(samples, RATE);
    let artifact = format!("capture/ch{channel}.wav");
    fs::write(dir.join(&artifact), &bytes).expect("write capture wav");
    json!({
        "channel": channel,
        "artifact": artifact,
        "bytes": bytes.len(),
        "sha256": sha256_hex(&bytes),
        "sample_rate_hz": RATE,
        "channels": 1,
        "frames": samples.len(),
        "recorded_unix": 1,
    })
}

fn write_measurement_index(project: &Path, captures: Vec<Value>) {
    let dir = project.join(PROJECT_MEASUREMENT_DIR);
    fs::create_dir_all(&dir).expect("measurement dir");
    let index = json!({
        "schema": CAPTURE_INDEX_SCHEMA,
        "job_id": "job-0001",
        "kind": "single_point_measure",
        "project": PROJECT,
        "tool": "fake-measure",
        "tool_version": "test",
        "recorded_unix": 1,
        "imported_unix": 2,
        "points": captures.len(),
        "captures": captures,
    });
    let bytes = serde_json::to_vec_pretty(&index).expect("index json");
    fs::write(dir.join(PROJECT_MEASUREMENT_INDEX), bytes).expect("write index");
}

/// 两个前置通道（L/R）的合成测量：ch0/ch1 各一份 WAV + 索引。
fn write_two_channel_measurement(project: &Path) {
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for channel in [0u32, 1] {
        let samples = synthetic_capture(&stimulus, &delta_ir(512, 240, 0.5));
        captures.push(write_capture(project, channel, &samples));
    }
    write_measurement_index(project, captures);
}

/// 保存一份两前置通道（L/R）的 audio profile：布局派生 2.0，组 all + front。
fn write_front_audio_profile(state_dir: &Path) {
    let profile = json!({
        "schema": "khaen-audio-profile/v1",
        "device": { "channels": 2 },
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 1, "enabled": true, "role": "R" },
        ],
    });
    let bytes = serde_json::to_vec_pretty(&profile).expect("profile json");
    fs::write(state_dir.join("audio-profile.json"), bytes).expect("write audio profile");
}

// ---------------------------------------------------------------------------
// 目标曲线（直接写 targets/ 的落盘形状）
// ---------------------------------------------------------------------------

/// 整数频点网格（20 Hz .. 20 kHz，约 1/6 oct）：整数 f64 在 JSON 里精确往返。
fn curve_hz_grid() -> Vec<f64> {
    let mut grid = Vec::new();
    let mut freq = 20.0f64;
    while freq < 20_000.0 {
        grid.push(freq.round());
        freq *= 2f64.powf(1.0 / 6.0);
    }
    grid.push(20_000.0);
    grid
}

fn curve_content(group: &str, layout: &str, gains: impl Fn(f64) -> f64) -> CurveContent {
    let points: Vec<CurvePoint> = curve_hz_grid()
        .into_iter()
        .map(|hz| CurvePoint { hz, db: gains(hz) })
        .collect();
    let point_count = points.len();
    let min_hz = points.first().expect("points").hz;
    let max_hz = points.last().expect("points").hz;
    CurveContent {
        layout: layout.to_string(),
        group: group.to_string(),
        name: None,
        note: None,
        points,
        point_count,
        interpolation: "log_frequency_linear".to_string(),
        edge_policy: "hold".to_string(),
        normalization: "none".to_string(),
        normalization_offset_db: 0.0,
        reference_gain_db: 0.0,
        applied_offset_db: 0.0,
        coverage: CoverageBlock {
            min_hz,
            max_hz,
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
        points_sha256: sha256_hex(b"points"),
        family: FAMILY_MAGNITUDE_ONLY.to_string(),
        source: SOURCE_USER.to_string(),
        base_id: None,
    }
}

fn write_curve(project: &Path, content: CurveContent) -> String {
    let id = TargetCurveFile::content_sha256(&content).expect("content sha256");
    let file = TargetCurveFile {
        schema: CURVE_SCHEMA.to_string(),
        id: id.clone(),
        sha256: id.clone(),
        created_at: "2026-12-13T00:00:00Z".to_string(),
        updated_at: "2026-12-13T00:00:00Z".to_string(),
        superseded_by: None,
        content,
    };
    let dir = project.join(TARGETS_DIR);
    fs::create_dir_all(&dir).expect("targets dir");
    let bytes = serde_json::to_vec_pretty(&file).expect("curve json");
    fs::write(dir.join(format!("{id}.json")), bytes).expect("write curve file");
    id
}

/// 100 Hz 附近一个 -3 dB 的谷（相对 1 kHz 无正 boost，合法用户曲线）。
fn write_front_curve(project: &Path, layout: &str) -> String {
    write_curve(
        project,
        curve_content("front", layout, |hz| {
            if (80.0..=125.0).contains(&hz) {
                -3.0
            } else {
                0.0
            }
        }),
    )
}

/// L/R 布局的组派生：all + front（channels = [0, 1]）。
fn derivation() -> GroupsDerivation {
    derive_groups(&[
        SpeakerRow {
            channel: 0,
            role: SpeakerRole::L,
        },
        SpeakerRow {
            channel: 1,
            role: SpeakerRole::R,
        },
    ])
}

/// 在状态目录里造一个可求解的工程：两通道合成测量 + front 曲线 + 2.0 布局 + solution。
fn prepare_solved_project(state_dir: &Path) -> String {
    let project_dir = state_dir.join("projects").join(PROJECT);
    fs::create_dir_all(&project_dir).expect("project dir");
    write_two_channel_measurement(&project_dir);
    write_front_audio_profile(state_dir);
    let derivation = derivation();
    let layout = derivation.layout.clone().expect("2.0 layout");
    let curve = write_front_curve(&project_dir, &layout);
    let request = SolveRequest {
        project: PROJECT.to_string(),
        group_curves: BTreeMap::from([("front".to_string(), curve.clone())]),
        stimulus: stimulus(),
        block_size: u32::from(khaen_core::rt::DEFAULT_BLOCK_SIZE),
        channels: None,
        fir: None,
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
        mic_calibration: None,
    };
    solve_project(&project_dir, &request, &derivation).expect("solve the fixture project");
    curve
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

async fn spawn(state_dir: &Path) -> support::TestServer {
    let mut server = support::spawn_at(state_dir).await;
    server.sign_in().await;
    server
}

async fn compare(server: &support::TestServer, query: &str) -> support::HttpResponse {
    support::request(server, "GET", &format!("{COMPARE}?{query}")).await
}

fn assert_error(response: &support::HttpResponse, status: u16, code: &str) {
    assert_eq!(
        response.status,
        status,
        "unexpected status, body: {}",
        response.body_text()
    );
    let body = response.json();
    assert_eq!(
        body["error"]["code"],
        json!(code),
        "unexpected error code, body: {body}"
    );
}

/// 递归收集工程目录下的文件 -> (相对路径, sha256)，用于"只读"断言。
fn snapshot_files(root: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, prefix: &Path, out: &mut Vec<(String, String)>) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = prefix.join(entry.file_name());
            if path.is_dir() {
                walk(&path, &relative, out);
            } else {
                let bytes = fs::read(&path).unwrap_or_default();
                out.push((
                    relative
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                    sha256_hex(&bytes),
                ));
            }
        }
    }
    let mut files = Vec::new();
    walk(root, Path::new(""), &mut files);
    files.sort();
    files
}

fn point_db(points: &Value, hz: f64) -> Option<f64> {
    points
        .as_array()?
        .iter()
        .find(|point| point["hz"].as_f64() == Some(hz))
        .and_then(|point| point["db"].as_f64())
}

// ---------------------------------------------------------------------------
// 1) 三条都有
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn the_three_curves_come_from_the_real_project_artifacts() {
    let state = support::TempStateDir::new("compare-three");
    let curve = prepare_solved_project(state.path());
    let project_dir = state.path().join("projects").join(PROJECT);
    let before = snapshot_files(&project_dir);
    let server = spawn(state.path()).await;

    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["schema"], json!("khaen-calibration-compare/v1"));
    assert_eq!(body["project"], json!(PROJECT));
    assert_eq!(body["group"], json!("front"));
    assert_eq!(body["layout"], json!("2.0"));
    assert_eq!(body["channels"], json!([0, 1]));
    assert_eq!(body["available"], json!(true), "{body}");
    assert_eq!(body["reasons"], json!({}), "{body}");

    // ---- measured：来自 analysis/ir，逐通道，dB re 1 kHz ----
    let measured = &body["curves"]["measured"];
    assert_eq!(measured["source"], json!("analysis/ir"));
    assert_eq!(measured["unit"], json!("dB re 1 kHz"));
    assert_eq!(measured["channel_count"], json!(2));
    assert_eq!(measured["sample_rate_hz"], json!(RATE));
    assert_eq!(measured["freq_min_hz"], json!(20.0));
    assert_eq!(measured["freq_max_hz"], json!(20000.0));
    let measured_points = measured["point_count"].as_u64().expect("point_count");
    assert!(
        measured_points > 100,
        "the solver grid is fine-grained: {body}"
    );
    let measured_channels = measured["channels"].as_array().expect("measured channels");
    assert_eq!(measured_channels.len(), 2);
    for (index, channel) in measured_channels.iter().enumerate() {
        assert_eq!(channel["dac"], json!(index as u64));
        assert_eq!(channel["point_count"], json!(measured_points));
        assert_eq!(channel["sample_rate_hz"], json!(RATE));
        let ir_path = project_dir
            .join("analysis")
            .join("ir")
            .join(format!("ch{index}.f32"));
        let ir_bytes = fs::read(&ir_path).expect("analysis IR exists");
        assert_eq!(
            channel["ir"]["sha256"],
            json!(sha256_hex(&ir_bytes)),
            "the measured curve must cite the IR sha256 recorded by the analysis"
        );
        assert_eq!(
            channel["ir"]["artifact"],
            json!(format!("analysis/ir/ch{index}.f32"))
        );
        // 报告里记录的 sha256 与磁盘字节一致（对比端点读 IR 时会复核）。
        let report: Value = serde_json::from_slice(
            &fs::read(project_dir.join("analysis").join("report.json")).expect("report"),
        )
        .expect("report json");
        assert_eq!(
            report["channels"][index]["ir"]["sha256"],
            channel["ir"]["sha256"]
        );
        let points = channel["points"].as_array().expect("points");
        assert_eq!(points.len() as u64, measured_points);
        assert_eq!(points[0]["hz"], json!(20.0));
        assert_eq!(points[points.len() - 1]["hz"], json!(20000.0));
        let response_sha = channel["response_sha256"].as_str().expect("response sha");
        assert_eq!(response_sha.len(), 64);
    }
    // 平直合成房间：实测幅度相对 1 kHz 应当基本平（锚点把 1 kHz 定义成 0 dB）。
    let flat_point = point_db(&measured_channels[0]["points"], 20.0).expect("20 Hz point");
    assert!(flat_point.abs() < 1.0, "20 Hz measured {flat_point} dB");

    // ---- 顶层速览：三条曲线的点数/频率范围（画图先看这一层）----
    let summary = &body["summary"];
    assert_eq!(summary["measured"]["channel_count"], json!(2));
    assert_eq!(summary["measured"]["point_count"], json!(measured_points));
    assert_eq!(summary["measured"]["freq_min_hz"], json!(20.0));
    assert_eq!(summary["measured"]["freq_max_hz"], json!(20000.0));
    assert_eq!(
        summary["target"]["point_count"],
        body["curves"]["target"]["point_count"]
    );
    assert_eq!(summary["predicted"]["channel_count"], json!(2));
    assert_eq!(summary["predicted"]["point_count"], json!(measured_points));

    // ---- target：该组当前曲线，原样点集 ----
    let target = &body["curves"]["target"];
    assert_eq!(target["curve_id"], json!(curve));
    assert_eq!(target["group"], json!("front"));
    assert_eq!(target["layout"], json!("2.0"));
    assert_eq!(target["normalization"], json!("none"));
    let target_points = target["points"].as_array().expect("target points");
    assert_eq!(target["point_count"], json!(target_points.len() as u64));
    assert_eq!(target_points[0]["hz"], json!(20.0));
    assert_eq!(
        target_points
            .iter()
            .find(|point| point["hz"] == json!(80.0))
            .and_then(|point| point["db"].as_f64()),
        Some(-3.0),
        "the stored curve is returned verbatim (no resampling): {target}"
    );
    // 与磁盘上那条曲线逐点相同（端点也原样保留）。
    let stored: Value = serde_json::from_slice(
        &fs::read(project_dir.join(TARGETS_DIR).join(format!("{curve}.json")))
            .expect("stored curve file"),
    )
    .expect("stored curve json");
    assert_eq!(target["points"], stored["content"]["points"]);
    assert_eq!(target["points_sha256"], stored["content"]["points_sha256"]);

    // ---- predicted：measured + solution.json 的 PEQ 级联（锚在 1 kHz） ----
    let predicted = &body["curves"]["predicted"];
    assert_eq!(predicted["anchor_hz"], json!(1000.0));
    assert!(
        predicted["basis"].as_str().unwrap_or("").contains("1 kHz"),
        "{predicted}"
    );
    let solution_bytes =
        fs::read(project_dir.join("solution").join("solution.json")).expect("solution");
    assert_eq!(
        predicted["solution"]["sha256"],
        json!(sha256_hex(&solution_bytes)),
        "the predicted block must cite the solution it was derived from"
    );
    assert_eq!(predicted["solution"]["plan_sample_rate_hz"], json!(RATE));
    let predicted_channels = predicted["channels"]
        .as_array()
        .expect("predicted channels");
    assert_eq!(predicted_channels.len(), 2);
    for channel in predicted_channels {
        assert!(
            channel["peq_band_count"].as_u64().unwrap_or(0) >= 1,
            "the solved PEQ must have at least one band: {channel}"
        );
        let points = channel["points"].as_array().expect("predicted points");
        assert_eq!(points.len() as u64, measured_points);
        // 与 measured 逐点同频：预测不引入任何新频点（不插值造点）。
        let measured_points_array = measured_channels
            .iter()
            .find(|item| item["dac"] == channel["dac"])
            .expect("same channel")
            .get("points")
            .and_then(Value::as_array)
            .expect("measured points");
        for (predicted_point, measured_point) in points.iter().zip(measured_points_array.iter()) {
            assert_eq!(predicted_point["hz"], measured_point["hz"]);
            assert!(predicted_point["db"].as_f64().expect("db").is_finite());
        }
        // 锚点：1 kHz 处 predicted 与 measured 相同（预测只改相对形状）。
        let anchor_hz = 1000.0;
        let predicted_at_anchor = points
            .iter()
            .min_by(|left, right| {
                let left = (left["hz"].as_f64().unwrap_or(0.0) - anchor_hz).abs();
                let right = (right["hz"].as_f64().unwrap_or(0.0) - anchor_hz).abs();
                left.partial_cmp(&right)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .and_then(|point| point["db"].as_f64())
            .expect("anchor point");
        assert!(
            predicted_at_anchor.abs() < 1.0,
            "predicted at 1 kHz {predicted_at_anchor}"
        );
    }

    // ---- 只读：调用前后工程目录逐字节不变 ----
    let after = snapshot_files(&project_dir);
    assert_eq!(before, after, "GET compare must not write anything");
}

// ---------------------------------------------------------------------------
// 2) 只有 measured
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn only_the_measured_curve_is_available_and_the_rest_reports_reasons() {
    let state = support::TempStateDir::new("compare-measured-only");
    let project_dir = state.path().join("projects").join(PROJECT);
    fs::create_dir_all(&project_dir).expect("project dir");
    write_two_channel_measurement(&project_dir);
    write_front_audio_profile(state.path());
    // 只跑分析（第 3 步才会做的同一函数），不写目标曲线、不求解。
    let request = AnalysisRequest {
        stimulus: stimulus(),
        thresholds: QualityThresholds::default(),
        channels: None,
    };
    analyze_project(&project_dir, &request).expect("analysis");
    let server = spawn(state.path()).await;

    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["available"], json!(false), "{body}");
    let measured = &body["curves"]["measured"];
    assert_eq!(measured["channel_count"], json!(2), "{body}");
    assert!(measured["point_count"].as_u64().unwrap_or(0) > 100);
    assert_eq!(body["curves"]["target"], Value::Null);
    assert_eq!(body["curves"]["predicted"], Value::Null);
    assert!(
        body["summary"]["measured"]["point_count"]
            .as_u64()
            .unwrap_or(0)
            > 100
    );
    assert_eq!(body["summary"]["target"], Value::Null);
    assert_eq!(body["summary"]["predicted"], Value::Null);
    assert_eq!(body["reasons"]["target"], json!("target_missing"), "{body}");
    assert_eq!(
        body["reasons"]["predicted"],
        json!("solution_missing"),
        "{body}"
    );
    assert!(
        body["reason_details"]["predicted"]
            .as_str()
            .unwrap_or("")
            .contains("step 3"),
        "the reason detail must point at the missing step: {body}"
    );
    assert!(body["reasons"].get("measured").is_none(), "{body}");
}

// ---------------------------------------------------------------------------
// 3) 布局不可派生（不猜 2.0）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_underivable_layout_is_reported_instead_of_guessed() {
    let state = support::TempStateDir::new("compare-no-layout");
    let project_dir = state.path().join("projects").join(PROJECT);
    fs::create_dir_all(&project_dir).expect("project dir");
    let server = spawn(state.path()).await;

    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["layout"], Value::Null, "{body}");
    assert_eq!(body["channels"], json!([]));
    assert_eq!(body["available"], json!(false));
    assert_eq!(
        body["reasons"]["layout"],
        json!("layout_unavailable"),
        "{body}"
    );
    assert_eq!(body["reasons"]["measured"], json!("layout_unavailable"));
    assert_eq!(body["reasons"]["predicted"], json!("layout_unavailable"));
    assert_eq!(body["curves"]["measured"], Value::Null);
    assert_eq!(body["curves"]["predicted"], Value::Null);
}

// ---------------------------------------------------------------------------
// 4) 工程/组不存在
// ---------------------------------------------------------------------------

/// 工程目录不存在 = 第 1 步测量还没跑：**200 + available:false + project_missing**（T379）。
///
/// 改造前这里是 404 E_COMPARE_PROJECT_NOT_FOUND：前端只能把它当"请求失败"记一条 console error，
/// 也拿不到 reasons；而且 404 与"端点不存在"无法区分。
#[tokio::test(flavor = "current_thread")]
async fn an_unmeasured_project_is_a_200_with_a_structured_reason() {
    let state = support::TempStateDir::new("compare-unmeasured");
    // 有布局（组 front 存在），只是工程目录还没被第 1 步创建出来。
    write_front_audio_profile(state.path());
    let server = spawn(state.path()).await;

    let response = compare(&server, "project=absent&group=front").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(body["schema"], json!("khaen-calibration-compare/v1"));
    assert_eq!(body["project"], json!("absent"), "{body}");
    assert_eq!(body["available"], json!(false), "{body}");
    assert_eq!(
        body["reasons"]["project"],
        json!("project_missing"),
        "{body}"
    );
    assert!(
        body["reason_details"]["project"]
            .as_str()
            .unwrap_or("")
            .contains("step 1"),
        "the detail must point at step 1: {body}"
    );
    // 加法而不是顶替：三条曲线的缺失原因照旧给。
    assert_eq!(
        body["reasons"]["measured"],
        json!("measurement_missing"),
        "{body}"
    );
    assert_eq!(body["reasons"]["target"], json!("target_missing"), "{body}");
    assert_eq!(
        body["reasons"]["predicted"],
        json!("solution_missing"),
        "{body}"
    );
    assert_eq!(body["curves"]["measured"], Value::Null);
    assert!(body.get("error").is_none(), "{body}");
}

/// 组不在当前布局里 = 请求写错，仍然是 404（不跟着"缺数据"变成 200）。
#[tokio::test(flavor = "current_thread")]
async fn a_group_outside_the_layout_is_a_404_with_a_stable_code() {
    let state = support::TempStateDir::new("compare-group-404");
    let project_dir = state.path().join("projects").join(PROJECT);
    fs::create_dir_all(&project_dir).expect("project dir");
    write_front_audio_profile(state.path());
    let server = spawn(state.path()).await;

    let missing_group = compare(&server, &format!("project={PROJECT}&group=surround")).await;
    assert_error(&missing_group, 404, "E_COMPARE_GROUP_NOT_FOUND");
    let details = missing_group.json()["error"]["details"].clone();
    assert_eq!(details["group"], json!("surround"));
    assert_eq!(details["groups"], json!(["all", "front"]));
}

// ---------------------------------------------------------------------------
// 5) 参数校验
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn query_parameters_are_validated_as_400() {
    let state = support::TempStateDir::new("compare-query");
    fs::create_dir_all(state.path().join("projects").join(PROJECT)).expect("project dir");
    write_front_audio_profile(state.path());
    let server = spawn(state.path()).await;

    let missing_group = compare(&server, &format!("project={PROJECT}")).await;
    assert_error(&missing_group, 400, "invalid_request");
    assert_eq!(
        missing_group.json()["error"]["details"]["field"],
        json!("group")
    );

    let unknown = compare(
        &server,
        &format!("project={PROJECT}&group=front&layout=2.0"),
    )
    .await;
    assert_error(&unknown, 400, "invalid_request");
    assert_eq!(unknown.json()["error"]["details"]["field"], json!("layout"));

    let bad_project = compare(&server, "project=../escape&group=front").await;
    assert_error(&bad_project, 400, "invalid_request");
}

// ---------------------------------------------------------------------------
// 6) 没有测量：measured 的 reason 码区分"没测量"和"没分析"
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_project_without_a_measurement_reports_measurement_missing() {
    let state = support::TempStateDir::new("compare-no-measurement");
    fs::create_dir_all(state.path().join("projects").join(PROJECT)).expect("project dir");
    write_front_audio_profile(state.path());
    let server = spawn(state.path()).await;

    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["reasons"]["measured"],
        json!("measurement_missing"),
        "{body}"
    );
    assert_eq!(body["curves"]["measured"], Value::Null);
}

/// 测量存在但分析还没跑：reason 必须是 analysis_missing（不是 measurement_missing）。
#[tokio::test(flavor = "current_thread")]
async fn a_measurement_without_analysis_reports_analysis_missing() {
    let state = support::TempStateDir::new("compare-no-analysis");
    let project_dir = state.path().join("projects").join(PROJECT);
    fs::create_dir_all(&project_dir).expect("project dir");
    write_two_channel_measurement(&project_dir);
    write_front_audio_profile(state.path());
    let server = spawn(state.path()).await;

    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["reasons"]["measured"],
        json!("analysis_missing"),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// 7) M2-04：同通道多测点（design / validation）不合并、可显式选择、不把 holdout
//    混进 design 预测；所有事实来自 analysis/report.json 的真实条目。
// ---------------------------------------------------------------------------

/// 把已求解的单点工程改写成真多测点形状：
/// - 每个 (position_id, channel) 一份真实 IR，落在 analysis/ir/positions/<id>/ch<N>.f32；
/// - 后续位置使用不同的 f32 样本（真实幅度曲线不同），证据是 artifact/sha256/点数；
/// - report.json 写每个通道的 position_id/label/role/weight 和顶层 positions 摘要。
fn make_multipoint_project(
    state_dir: &Path,
    positions: &[(&str, &str, &str, f64)],
) -> std::path::PathBuf {
    let _ = prepare_solved_project(state_dir);
    let project_dir = state_dir.join("projects").join(PROJECT);
    let analysis_dir = project_dir.join("analysis");
    let report_path = analysis_dir.join("report.json");
    let mut report: Value =
        serde_json::from_slice(&fs::read(&report_path).expect("analysis report")).expect("json");
    let base_channels = report["channels"]
        .as_array()
        .expect("channels array")
        .clone();
    let mut rewritten_channels: Vec<Value> = Vec::new();
    let mut summary: Vec<Value> = Vec::new();
    for (position_index, (position_id, label, role, weight)) in positions.iter().enumerate() {
        let mut position_channels: Vec<u64> = Vec::new();
        for base in &base_channels {
            let channel = base["channel"].as_u64().expect("channel number");
            let source_artifact = base["ir"]["artifact"].as_str().expect("source artifact");
            let source_path = analysis_dir.join(source_artifact);
            let mut bytes = fs::read(&source_path).expect("source IR");
            if position_index > 0 {
                // 真实可解码的 f32le IR：在原始 IR 上叠加一拍邻项（改变幅度响应），
                // 让同一 DAC 在不同位置的 measured 曲线确实不同，能抓到“按 dac 合并”。
                let (chunks, _) = bytes.as_chunks::<4>();
                let mut samples: Vec<f32> = chunks
                    .iter()
                    .map(|chunk| f32::from_le_bytes(*chunk))
                    .collect();
                let gain = 0.35 + 0.15 * position_index as f32;
                for index in (1..samples.len()).rev() {
                    samples[index] += gain * samples[index - 1];
                }
                bytes = samples
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
            }
            let relative = format!("ir/positions/{position_id}/ch{channel}.f32");
            let destination = analysis_dir.join(&relative);
            fs::create_dir_all(destination.parent().expect("parent")).expect("ir dir");
            fs::write(&destination, &bytes).expect("write position IR");
            let mut entry = base.clone();
            entry["ir"]["artifact"] = json!(relative);
            entry["ir"]["sha256"] = json!(sha256_hex(&bytes));
            entry["ir"]["bytes"] = json!(bytes.len());
            entry["position_id"] = json!(position_id);
            entry["position_label"] = json!(label);
            entry["position_role"] = json!(role);
            entry["position_weight"] = json!(weight);
            rewritten_channels.push(entry);
            position_channels.push(channel);
        }
        summary.push(json!({
            "position_id": position_id,
            "position_label": label,
            "position_role": role,
            "position_weight": weight,
            "channels": position_channels,
        }));
    }
    report["channels"] = json!(rewritten_channels);
    report["positions"] = json!(summary);
    fs::write(
        &report_path,
        serde_json::to_vec_pretty(&report).expect("serialize report"),
    )
    .expect("write multipoint report");
    project_dir
}

fn position_entry<'a>(body: &'a Value, position_id: &str) -> &'a Value {
    body["positions"]
        .as_array()
        .expect("positions array")
        .iter()
        .find(|position| position["position_id"] == json!(position_id))
        .unwrap_or_else(|| panic!("position {position_id} missing: {body}"))
}

fn position_channel(position: &Value, dac: u64) -> &Value {
    position["channels"]
        .as_array()
        .expect("position channels")
        .iter()
        .find(|channel| channel["dac"] == json!(dac))
        .unwrap_or_else(|| panic!("channel {dac} missing: {position}"))
}

#[tokio::test(flavor = "current_thread")]
async fn multipoint_design_and_validation_same_channel_stay_separate() {
    let state = support::TempStateDir::new("compare-multipoint-default");
    let project_dir = make_multipoint_project(
        state.path(),
        &[
            ("A", "Front seat listener", "design", 1.0),
            ("B", "Rear validation seat", "validation", 0.25),
        ],
    );
    let server = spawn(state.path()).await;

    // 恰好一个 design（A）+ 一个 validation（B）：默认允许选 A，但绝不默认选 B 或混合。
    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["selection"]["defaulted"], json!(true), "{body}");
    assert_eq!(body["selection"]["status"], json!("default_design"));
    assert_eq!(body["selection"]["applied_position_id"], json!("A"));
    assert_eq!(body["selection"]["reason"], Value::Null);
    assert_eq!(body["available"], json!(true), "{body}");
    assert_eq!(body["curves"]["measured"]["channel_count"], json!(2));
    assert_eq!(body["reasons"], json!({}), "{body}");

    let positions = body["positions"].as_array().expect("positions");
    assert_eq!(
        positions.len(),
        2,
        "both real positions must be listed: {body}"
    );
    let a = position_entry(&body, "A");
    let b = position_entry(&body, "B");
    assert_eq!(a["label"], json!("Front seat listener"));
    assert_eq!(a["role"], json!("design"));
    assert_eq!(a["weight"], json!(1.0));
    assert_eq!(a["holdout"], json!(false));
    assert_eq!(a["design_included"], json!(true));
    assert_eq!(b["label"], json!("Rear validation seat"));
    assert_eq!(b["role"], json!("validation"));
    assert_eq!(b["weight"], json!(0.25));
    assert_eq!(b["holdout"], json!(true));
    assert_eq!(b["design_included"], json!(false));

    let a0 = position_channel(a, 0);
    let b0 = position_channel(b, 0);
    assert!(
        a0["measured"]["channels"][0]["ir"]["artifact"]
            .as_str()
            .expect("A artifact")
            .contains("positions/A/"),
        "A must bind its own IR: {a0}"
    );
    assert!(
        b0["measured"]["channels"][0]["ir"]["artifact"]
            .as_str()
            .expect("B artifact")
            .contains("positions/B/"),
        "B must bind its own IR: {b0}"
    );
    assert_ne!(
        a0["measured"]["channels"][0]["response_sha256"],
        b0["measured"]["channels"][0]["response_sha256"],
        "same DAC at two positions must not be merged by channel"
    );
    let a_points = a0["measured"]["channels"][0]["points"]
        .as_array()
        .expect("A points");
    let b_points = b0["measured"]["channels"][0]["points"]
        .as_array()
        .expect("B points");
    assert!(
        a_points.len() == b_points.len()
            && a_points
                .iter()
                .zip(b_points.iter())
                .any(|(a, b)| a["db"] != b["db"]),
        "fixture must give the two positions different responses"
    );

    // validation 的 per-channel 预测必须 null + 原因，不拿 design 的 PEQ 叠到 holdout 上。
    assert_eq!(b0["predicted"], Value::Null, "{b0}");
    assert_eq!(
        b0["reasons"]["predicted"],
        json!("predicted_unavailable_holdout")
    );
    assert_eq!(
        b["reasons"]["predicted"],
        json!("predicted_unavailable_holdout")
    );
    assert_eq!(b0["holdout"], json!(true));
    assert_eq!(b0["design_included"], json!(false));
    // design A 的真实预测存在、是单通道整块，且和顶层 default 视图同源。
    assert_eq!(
        a0["predicted"]["channel_count"],
        json!(1),
        "per-channel predicted must be the single-channel block: {a0}"
    );
    assert_eq!(a0["predicted"]["channels"][0]["dac"], json!(0));
    assert_eq!(
        a0["predicted"]["channels"][0]["points"],
        body["curves"]["predicted"]["channels"][0]["points"],
        "top-level default prediction must be A's design prediction"
    );
    let coverage = &a0["coverage"];
    assert!(coverage["measured_points"].as_u64().unwrap() > 100);
    assert_eq!(coverage["target_points"], a0["target"]["point_count"]);
    assert!(coverage["predicted_points"].as_u64().unwrap() > 100);
    assert_eq!(
        a0["valid_band"]["source"],
        json!("measured_intersect_target")
    );
    assert!(
        a0["valid_band"]["low_hz"].as_f64().unwrap()
            <= a0["valid_band"]["high_hz"].as_f64().unwrap()
    );
    assert_eq!(a0["valid_band_reason"], Value::Null);

    // 显式选 validation B：顶层 measured 换成 B 的真实曲线，predicted 仍为 null + holdout。
    let b_body = compare(
        &server,
        &format!("project={PROJECT}&group=front&position_id=B"),
    )
    .await
    .json();
    assert_eq!(b_body["selection"]["status"], json!("explicit"), "{b_body}");
    assert_eq!(b_body["selection"]["defaulted"], json!(false));
    assert_eq!(b_body["selection"]["applied_position_id"], json!("B"));
    assert_eq!(b_body["available"], json!(false));
    assert_eq!(b_body["curves"]["predicted"], Value::Null);
    assert_eq!(
        b_body["reasons"]["predicted"],
        json!("predicted_unavailable_holdout")
    );
    assert_eq!(
        b_body["curves"]["measured"]["channels"][0]["points"],
        b0["measured"]["channels"][0]["points"]
    );
    assert_ne!(
        b_body["curves"]["measured"]["channels"][0]["points"],
        body["curves"]["measured"]["channels"][0]["points"]
    );

    // 通道过滤：只影响根旧视图，positions 清单仍完整保留两位置、各通道。
    let filtered = compare(
        &server,
        &format!("project={PROJECT}&group=front&position_id=A&dac=1"),
    )
    .await
    .json();
    assert_eq!(filtered["channels"], json!([1]), "{filtered}");
    assert_eq!(filtered["selection"]["applied_dac"], json!(1));
    assert_eq!(
        filtered["curves"]["measured"]["channels"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        filtered["curves"]["measured"]["channels"][0]["dac"],
        json!(1)
    );
    assert_eq!(
        filtered["curves"]["predicted"]["channels"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        filtered["curves"]["target"]["point_count"],
        body["curves"]["target"]["point_count"]
    );
    assert_eq!(
        position_entry(&filtered, "A")["channels"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        position_entry(&filtered, "B")["channels"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 非法/越界参数是请求错误，不静默回落。
    assert_error(
        &compare(&server, &format!("project={PROJECT}&group=front&dac=999")).await,
        400,
        "invalid_request",
    );
    assert_error(
        &compare(&server, &format!("project={PROJECT}&group=front&dac=abc")).await,
        400,
        "invalid_request",
    );
    assert_error(
        &compare(
            &server,
            &format!("project={PROJECT}&group=front&position_id="),
        )
        .await,
        400,
        "invalid_request",
    );
    let _ = project_dir;
}

#[tokio::test(flavor = "current_thread")]
async fn multiple_design_positions_are_never_silently_last_or_mixed() {
    let state = support::TempStateDir::new("compare-multipoint-ambiguous");
    make_multipoint_project(
        state.path(),
        &[
            ("A", "Listener left", "design", 1.0),
            ("C", "Listener right", "design", 0.5),
        ],
    );
    let server = spawn(state.path()).await;

    let response = compare(&server, &format!("project={PROJECT}&group=front")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["selection"]["status"], json!("ambiguous"), "{body}");
    assert_eq!(body["selection"]["reason"], json!("position_ambiguous"));
    assert_eq!(body["selection"]["applied_position_id"], Value::Null);
    assert_eq!(body["selection"]["defaulted"], json!(false));
    assert_eq!(body["available"], json!(false));
    assert_eq!(body["curves"]["measured"], Value::Null);
    assert_eq!(body["curves"]["target"], Value::Null);
    assert_eq!(body["curves"]["predicted"], Value::Null);
    assert_eq!(body["summary"]["measured"], Value::Null);
    assert_eq!(body["reasons"]["measured"], json!("position_ambiguous"));
    assert_eq!(body["reasons"]["target"], json!("position_ambiguous"));
    assert_eq!(body["reasons"]["predicted"], json!("position_ambiguous"));
    let positions = body["positions"].as_array().expect("positions");
    assert_eq!(
        positions.len(),
        2,
        "ambiguous view still lists all positions"
    );
    for position in positions {
        assert_eq!(position["role"], json!("design"));
        assert_eq!(position["holdout"], json!(false));
        assert_eq!(position["design_included"], json!(true));
        assert!(position["channels"][0]["predicted"].is_object());
    }
    let a_points =
        position_entry(&body, "A")["channels"][0]["measured"]["channels"][0]["points"].clone();
    let c_points =
        position_entry(&body, "C")["channels"][0]["measured"]["channels"][0]["points"].clone();
    assert_ne!(a_points, c_points, "two design positions stay separate");

    let chosen = compare(
        &server,
        &format!("project={PROJECT}&group=front&position_id=C"),
    )
    .await
    .json();
    assert_eq!(chosen["selection"]["status"], json!("explicit"));
    assert_eq!(chosen["selection"]["applied_position_id"], json!("C"));
    assert_eq!(chosen["selection"]["defaulted"], json!(false));
    assert_eq!(chosen["available"], json!(true), "{chosen}");
    assert_eq!(
        chosen["curves"]["measured"]["channels"][0]["points"],
        c_points
    );
    assert_ne!(
        chosen["curves"]["measured"]["channels"][0]["points"],
        a_points
    );

    let missing = compare(
        &server,
        &format!("project={PROJECT}&group=front&position_id=Z"),
    )
    .await
    .json();
    assert_eq!(
        missing["selection"]["status"],
        json!("not_found"),
        "{missing}"
    );
    assert_eq!(missing["selection"]["reason"], json!("position_not_found"));
    assert_eq!(missing["selection"]["applied_position_id"], Value::Null);
    assert_eq!(missing["curves"]["target"], Value::Null);
    for curve in ["measured", "target", "predicted"] {
        assert_eq!(missing["reasons"][curve], json!("position_not_found"));
        assert_eq!(missing["curves"][curve], Value::Null);
    }
    assert_eq!(missing["positions"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn missing_or_invalid_solve_bundle_reports_stable_reason_without_live_fallback() {
    let state = support::TempStateDir::new("compare-multipoint-bundle-missing");
    let project_dir = make_multipoint_project(state.path(), &[("A", "Design", "design", 1.0)]);
    fs::create_dir_all(project_dir.join("solves")).expect("solves dir");
    let server = spawn(state.path()).await;

    for query in [
        format!("project={PROJECT}&group=front"),
        format!("project={PROJECT}&group=front&job=no-such-job"),
    ] {
        let body = compare(&server, &query).await.json();
        assert_eq!(body["source_mode"], json!("solve_bundle"), "{body}");
        assert_eq!(body["available"], json!(false));
        assert_eq!(body["positions"], json!([]));
        assert_eq!(body["curves"]["measured"], Value::Null);
        assert_eq!(body["curves"]["target"], Value::Null);
        assert_eq!(body["curves"]["predicted"], Value::Null);
        for curve in ["measured", "target", "predicted"] {
            assert_eq!(
                body["reasons"][curve],
                json!("solve_bundle_missing"),
                "{body}"
            );
        }
        assert_eq!(body["selection"]["reason"], json!("solve_bundle_missing"));
        assert_eq!(body["selection"]["applied_position_id"], Value::Null);
    }

    // 存在但畸形/哈希不匹配的冻结包：同样稳定报 solve_bundle_invalid，不回落 live。
    let bad_job = project_dir.join("solves").join("bad-job");
    fs::create_dir_all(&bad_job).expect("bad job dir");
    fs::write(bad_job.join("manifest.json"), b"not-json").expect("bad manifest");
    let body = compare(
        &server,
        &format!("project={PROJECT}&group=front&job=bad-job"),
    )
    .await
    .json();
    assert_eq!(body["source_mode"], json!("solve_bundle"), "{body}");
    assert_eq!(body["curves"]["measured"], Value::Null);
    for curve in ["measured", "target", "predicted"] {
        assert_eq!(
            body["reasons"][curve],
            json!("solve_bundle_invalid"),
            "{body}"
        );
    }
    assert_eq!(body["selection"]["reason"], json!("solve_bundle_invalid"));
    assert_eq!(body["positions"], json!([]));
}
