#![allow(dead_code, unused_imports, unused_variables)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};
use khaen_core::plan::Plan;
use khaen_daemon::audio_profile::model::SpeakerRole;
use khaen_daemon::calibration::analysis::{render_reference, StimulusSpec};
use khaen_daemon::calibration::measure_job::{
    CAPTURE_INDEX_SCHEMA, PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX,
};
use khaen_daemon::calibration::solve_job::{
    resolve_solve_request, solve_project, SolveError, SolveJobInputs, SolveRequest,
    E_SOLVE_ADMISSION, E_SOLVE_CURVE_GROUP_MISMATCH, E_SOLVE_CURVE_MISSING, E_SOLVE_FIT,
    E_SOLVE_GROUP_UNKNOWN, E_SOLVE_INPUT, E_SOLVE_MEASUREMENT, E_SOLVE_QUALITY, PLAN_FILE,
    SOLUTION_FILE, STAGE_BUNDLE, STAGE_COMPILE, STAGE_QUALITY_CHECK, STAGE_SOLVE_G, STAGE_VALIDATE,
};
use khaen_daemon::calibration::targets::{
    derive_groups, BoostBlock, CoverageBlock, CurveContent, CurvePoint, GroupsDerivation,
    SpeakerRow, TargetCurveFile, CURVE_SCHEMA, FAMILY_MAGNITUDE_ONLY, SOURCE_USER, TARGETS_DIR,
};
use khaen_host::sha256_hex;

mod support;

const RATE: u32 = 48_000;
const JOBS: &str = "/api/calibration/jobs";

// ---------------------------------------------------------------------------
// 合成测量（离线，不碰设备）
// ---------------------------------------------------------------------------

/// 测试用扫频声明：pre 0.5 s（高于 noise_est 的瞬态保护窗）、单遍 0.2 s、尾部 0.3 s。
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

/// 用声明扫频与给定 IR 合成一次采集（离线）。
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

/// 24-bit PCM WAV（不做峰值归一化：电平与削波都要如实表达）。
fn wav_pcm24(samples: &[f64], sample_rate_hz: u32) -> Vec<u8> {
    let channels_usize = 1usize;
    let mut data = Vec::with_capacity(samples.len() * 3);
    for sample in samples {
        let mut int = (sample.clamp(-1.0, 1.0) * 8_388_608.0).round() as i64;
        int = int.clamp(-8_388_608, 8_388_607);
        for _ in 0..channels_usize {
            data.push((int & 0xff) as u8);
            data.push(((int >> 8) & 0xff) as u8);
            data.push(((int >> 16) & 0xff) as u8);
        }
    }
    let block_align = (channels_usize * 3) as u32;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate_hz.to_le_bytes());
    out.extend_from_slice(&(sample_rate_hz * block_align).to_le_bytes());
    out.extend_from_slice(&(block_align as u16).to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

/// 临时工程目录（Drop 时删除）。
struct TempProject(PathBuf);

impl TempProject {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!("khaen-solve-{}-{tag}-{unique}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp project dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 写一份采集 WAV，返回测量索引里该通道的 capture 条目（逐字段与字节一致）。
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
        "project": "demo",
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

/// 递归收集相对路径（'/' 分隔），用于模拟测量 job 的 manifest。
fn collect_relative(dir: &Path, prefix: &Path, out: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative = prefix.join(entry.file_name());
        if path.is_dir() {
            collect_relative(&path, &relative, out);
        } else {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// 模拟测量 job 的封存：工程根 manifest.sha256 覆盖 measurement/ 下全部文件。
///
/// 求解 job 必须**保留并复核**这些行，只追加 solution/ 与 plan/；这份 fixture 让"追加"
/// 和"复核已有行"两条路径都被测到。
fn seal_measurement_manifest(project: &Path) {
    let measurement = project.join(PROJECT_MEASUREMENT_DIR);
    let mut files = Vec::new();
    collect_relative(&measurement, Path::new(PROJECT_MEASUREMENT_DIR), &mut files);
    files.sort();
    let mut text = String::new();
    for relative in files {
        let bytes = fs::read(project.join(&relative)).expect("manifest file");
        text.push_str(&format!("{}  {}\n", sha256_hex(&bytes), relative));
    }
    fs::write(project.join("manifest.sha256"), text).expect("write manifest");
}

/// 一份"两个前置通道"的合成测量（ch0/ch1 各一份 WAV + 索引 + 测量 job 的 manifest）。
fn write_two_channel_measurement(project: &Path) {
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for channel in [0u32, 1] {
        let samples = synthetic_capture(&stimulus, &delta_ir(512, 240, 0.5));
        captures.push(write_capture(project, channel, &samples));
    }
    write_measurement_index(project, captures);
    seal_measurement_manifest(project);
}

// ---------------------------------------------------------------------------
// 目标曲线（直接写工程 targets/ 下的落盘形状，等价于 POST /api/calibration/target-curves）
// ---------------------------------------------------------------------------

/// 整数频点网格（20 Hz .. 20 kHz，约 1/6 oct）：**整数 f64 在 JSON 里精确往返**。
///
/// 为什么不用 log 网格的计算值：crates/daemon 的曲线落盘-回读会用
/// TargetCurveFile::content_sha256 重算内容 sha256，而 serde_json 未启用 float_roundtrip
/// 特性时"打印 -> 解析"可能差 1 ulp；整数点的最短十进制表示就是整数字面量，解析精确，
/// 所以测试用的曲线不会因为浮点抖动被 read_curve_file 判成 E_TARGET_CURVE_STORE。
/// （生产曲线的同一风险见本测试模块的 NOT_RUN 说明与交接报告。）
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

/// 造一条合法用户曲线：gains(f) 给相对 1 kHz 的**整数**增益（dB）。
fn curve_content(group: &str, layout: &str, gains: impl Fn(f64) -> f64) -> CurveContent {
    let points: Vec<CurvePoint> = curve_hz_grid()
        .into_iter()
        .map(|hz| CurvePoint { hz, db: gains(hz) })
        .collect();
    let point_count = points.len();
    let min_hz = points.first().expect("points").hz;
    let max_hz = points.last().expect("points").hz;
    let at_1k = interpolate(&points, 1_000.0);
    let max_boost = points
        .iter()
        .map(|point| point.db - at_1k)
        .fold(f64::NEG_INFINITY, f64::max);
    let points_bytes = serde_json::to_vec(&points).expect("points json");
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
            computed_db: max_boost,
            warning: false,
        },
        max_boost_db: 6.0,
        curtains: None,
        points_sha256: sha256_hex(&points_bytes),
        family: FAMILY_MAGNITUDE_ONLY.to_string(),
        source: SOURCE_USER.to_string(),
        base_id: None,
    }
}

/// 在点表上做 log 频率线性插值（与 designer 的 log_frequency_linear 同口径）。
fn interpolate(points: &[CurvePoint], freq_hz: f64) -> f64 {
    if freq_hz <= points[0].hz {
        return points[0].db;
    }
    let last = points.len() - 1;
    if freq_hz >= points[last].hz {
        return points[last].db;
    }
    let mut low = 0usize;
    let mut high = last;
    while high - low > 1 {
        let middle = (low + high) / 2;
        if points[middle].hz <= freq_hz {
            low = middle;
        } else {
            high = middle;
        }
    }
    let ratio = (freq_hz / points[low].hz).ln() / (points[high].hz / points[low].hz).ln();
    points[low].db + ratio.clamp(0.0, 1.0) * (points[high].db - points[low].db)
}

/// 写入 targets/<id>.json（id/sha256 = 内容规范序列化 sha256），返回曲线 id。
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

/// 默认目标：100 Hz 处一个 -3 dB 的谷（相对 1 kHz 无正 boost，合法用户曲线）。
fn default_curve_group(project: &Path, group: &str, layout: &str) -> String {
    write_curve(
        project,
        curve_content(group, layout, |hz| {
            if (80.0..=125.0).contains(&hz) {
                -3.0
            } else {
                0.0
            }
        }),
    )
}

fn flat_points() -> CurvePoint {
    CurvePoint { hz: 20.0, db: 0.0 }
}

// ---------------------------------------------------------------------------
// 组派生 / 请求
// ---------------------------------------------------------------------------

/// 两个前置通道（L/R）的布局：派生 all + front（channels = [0, 1]）。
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

fn request(project: &str, group_curves: BTreeMap<String, String>) -> SolveRequest {
    SolveRequest {
        project: project.to_string(),
        group_curves,
        stimulus: stimulus(),
        block_size: u32::from(khaen_core::rt::DEFAULT_BLOCK_SIZE),
        channels: None,
        fir: None,
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
        mic_calibration: None,
    }
}

fn curves(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(group, curve)| ((*group).to_string(), (*curve).to_string()))
        .collect()
}

fn expect_code(error: &SolveError, code: &str, stage: &str) {
    assert_eq!(error.code(), code, "{}", error);
    assert_eq!(error.stage(), stage, "{}", error);
}

fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// manifest 逐行复算；返回 (sha256, 相对路径) 列表。
fn verify_manifest(project: &Path) -> Vec<(String, String)> {
    let manifest_path = project.join("manifest.sha256");
    let text = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", manifest_path.display()));
    let mut entries = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (sha256, relative) = line
            .split_once("  ")
            .unwrap_or_else(|| panic!("manifest line is not <sha256>  <path>: {line:?}"));
        let bytes = fs::read(project.join(relative))
            .unwrap_or_else(|error| panic!("manifest file {relative}: {error}"));
        assert_eq!(sha256_hex(&bytes), sha256, "manifest sha256 for {relative}");
        entries.push((sha256.to_string(), relative.to_string()));
    }
    entries
}

use std::sync::Arc;

use khaen_daemon::calibration::backend::JobManagerCalibration;

/// 保存一份两前置通道（L/R）的 audio profile：布局派生 "2.0"，组 all + front。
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

/// 在 daemon 状态目录里造一个可求解的工程：两通道合成测量 + front 曲线 + 保存的 2.0 布局。
///
/// 返回 (layout, curve id)。
fn prepare_solve_project(state_dir: &Path, project: &str) -> (String, String) {
    let project_dir = state_dir.join("projects").join(project);
    fs::create_dir_all(&project_dir).expect("project dir");
    write_two_channel_measurement(&project_dir);
    write_front_audio_profile(state_dir);
    let layout = derivation().layout.expect("2.0 layout");
    let curve = default_curve_group(&project_dir, "front", &layout);
    (layout, curve)
}

/// 每通道采集整体放大 60 倍：峰值接近满刻度（headroom 检查不过），但不削波。
fn prepare_quality_failing_project(state_dir: &Path, project: &str) -> String {
    let project_dir = state_dir.join("projects").join(project);
    fs::create_dir_all(&project_dir).expect("project dir");
    let stimulus = stimulus();
    let scaled: Vec<f64> = synthetic_capture(&stimulus, &delta_ir(512, 240, 0.5))
        .into_iter()
        .map(|value| value * 60.0)
        .collect();
    let captures = vec![write_capture(&project_dir, 0, &scaled)];
    write_measurement_index(&project_dir, captures);
    seal_measurement_manifest(&project_dir);
    write_front_audio_profile(state_dir);
    let layout = derivation().layout.expect("2.0 layout");
    default_curve_group(&project_dir, "all", &layout)
}

/// 求解 job 的 inputs：与直接调 solve_project 时同一份扫频声明（测量索引不记录扫频形状）。
fn solve_stimulus_json() -> Value {
    let spec = stimulus();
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

fn solve_body(project: &str, group: &str, curve: &str) -> Value {
    json!({
        "kind": "calibration_solve",
        "inputs": {
            "project": project,
            "group_curves": { group: curve },
            "stimulus": solve_stimulus_json(),
        },
    })
}

/// 起一个注入生产校准 backend 的 daemon（状态目录由测试持有；服务与 REST 同一个实例）。
async fn spawn_solve_daemon(state: &support::TempStateDir) -> support::TestServer {
    let backend = JobManagerCalibration::new(state.path()).expect("offline calibration backend");
    let mut server = support::spawn_at_with_service(state.path(), Arc::new(backend)).await;
    server.sign_in().await;
    server
}

async fn create_solve_job(server: &support::TestServer, body: &Value) -> support::HttpResponse {
    support::request_json(server, "POST", JOBS, &body.to_string()).await
}

async fn get_job(server: &support::TestServer, job_id: &str) -> Value {
    let response = support::request(server, "GET", &format!("{JOBS}/{job_id}")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    response.json()
}

/// 轮询到终态（求解 job 是离线数学通过；预算感知更大 taps 候选与并行测试下可能超过 60s，
/// 这里留足余量，避免把慢求解误判成卡死）。
async fn wait_solve_terminal(server: &support::TestServer, job_id: &str) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    loop {
        let body = get_job(server, job_id).await;
        let state = body["job"]["status"].as_str().unwrap_or("");
        if matches!(state, "succeeded" | "failed" | "cancelled") {
            return body;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "solve job {job_id} did not reach a terminal state: {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn download(server: &support::TestServer, job_id: &str, name: &str) -> support::HttpResponse {
    support::request(server, "GET", &format!("{JOBS}/{job_id}/artifacts/{name}")).await
}

fn artifact_names(body: &Value) -> Vec<String> {
    body["job"]["artifacts"]
        .as_array()
        .expect("artifacts array")
        .iter()
        .map(|artifact| {
            artifact["name"]
                .as_str()
                .expect("artifact name")
                .to_string()
        })
        .collect()
}

fn artifact_sha(body: &Value, name: &str) -> Option<String> {
    body["job"]["artifacts"]
        .as_array()?
        .iter()
        .find(|artifact| artifact["name"] == json!(name))
        .and_then(|artifact| artifact["sha256"].as_str())
        .map(str::to_string)
}

fn step_names(body: &Value) -> Vec<String> {
    body["job"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|step| step["name"].as_str().expect("step name").to_string())
        .collect()
}

fn step_status(body: &Value, name: &str) -> Option<String> {
    body["job"]["steps"]
        .as_array()?
        .iter()
        .find(|step| step["name"] == json!(name))
        .and_then(|step| step["status"].as_str())
        .map(str::to_string)
}

// ===========================================================================
// M1-04 / M1-05：受理冻结输入 + 每 job 不可变 bundle + 双解隔离（真实 HTTP）
// ===========================================================================

fn read_json_file(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[tokio::test(flavor = "current_thread")]
async fn frozen_inputs_let_the_solver_ignore_live_project_mutation_after_202() {
    let state = support::TempStateDir::new("e2e-closure-freeze");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let project_dir = state.path().join("projects").join("demo");

    let created = create_solve_job(&server, &solve_body("demo", "front", &curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    // 202 已返回 = 受理冻结已完成：此时破坏 live 工程的目标曲线与测量索引。
    // 若求解器读 live 工程，会失败或混入新内容；只读冻结快照则仍成功且摘要为原始输入。
    fs::remove_file(project_dir.join("targets").join(format!("{curve}.json")))
        .expect("remove live target curve after acceptance");
    fs::write(
        project_dir.join("measurement").join("measurement.json"),
        b"{\"corrupt\":true}\n",
    )
    .expect("corrupt live measurement index after acceptance");

    let body = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("succeeded"), "{body}");
    let steps = body["job"]["steps"].as_array().expect("steps");
    assert_eq!(steps.len(), 3, "{body}");
    for name in ["validate", "solve_g", "bundle"] {
        assert_eq!(
            step_status(&body, name).as_deref(),
            Some("succeeded"),
            "{body}"
        );
    }

    // 下载只读该 job bundle；工程当前目录没有第二事实源。
    let sol = download(&server, &job_id, "solution.json").await;
    assert_eq!(sol.status, 200, "{}", sol.body_text());
    let solution = sol.json();
    assert_eq!(solution["job_id"], json!(job_id), "{solution}");
    assert_eq!(solution["schema"], json!("khaen-calibration-solution/v1"));
    assert_eq!(solution["targets"][0]["curve"], json!(curve), "{solution}");
    assert_eq!(
        solution["targets"][0]["group"],
        json!("front"),
        "{solution}"
    );
    assert!(solution["targets"][0]["curve_sha256"].as_str().is_some());
    assert!(solution["measurement"]["index_sha256"].as_str().is_some());
    assert!(!project_dir.join("solution/solution.json").exists());
    assert!(!project_dir.join("plan/plan.bin").exists());

    let plan = download(&server, &job_id, "plan.bin").await;
    assert_eq!(plan.status, 200, "{}", plan.body_text());
    let plan_bytes = plan.body.clone();
    let plan_decoded = Plan::decode(&plan_bytes).expect("downloaded raw plan decodes");
    assert_eq!(
        plan_decoded.graph_id_hex(),
        solution["plan"]["graph_id"].as_str().unwrap()
    );

    // bundle manifest + snapshot 可直接下载且自洽。
    let manifest_resp = download(&server, &job_id, "manifest.json").await;
    assert_eq!(manifest_resp.status, 200, "{}", manifest_resp.body_text());
    let manifest = manifest_resp.json();
    assert_eq!(manifest["job_id"], json!(job_id));
    assert_eq!(manifest["solution_sha256"], json!(sha256_hex(&sol.body)));
    assert_eq!(manifest["raw_plan_sha256"], json!(sha256_hex(&plan_bytes)));
    assert_eq!(manifest["raw_plan_graph_id"], solution["plan"]["graph_id"]);
    assert_eq!(manifest["group_curves"]["front"], json!(curve));
    assert_eq!(manifest["targets"][0]["curve_id"], json!(curve));
    assert_eq!(manifest["targets"][0]["present"], json!(true));
    let snapshot_resp = download(&server, &job_id, "snapshot.json").await;
    assert_eq!(snapshot_resp.status, 200, "{}", snapshot_resp.body_text());
    let snapshot = snapshot_resp.json();
    assert_eq!(
        snapshot["schema"],
        json!("khaen-calibration-solve-snapshot/v1")
    );
    assert_eq!(snapshot["job_id"], json!(job_id));
    assert_eq!(
        sha256_hex(&snapshot_resp.body),
        manifest["snapshot_sha256"].as_str().unwrap()
    );
    assert_eq!(snapshot["targets"]["bindings"][0]["curve_id"], json!(curve));
    assert_eq!(snapshot["request"]["project"], json!("demo"));
    assert_eq!(
        snapshot["request"]["block_size"],
        json!(khaen_core::rt::DEFAULT_BLOCK_SIZE)
    );
    let bound_curve = snapshot["targets"]["bindings"][0]["sha256"]
        .as_str()
        .expect("binding sha");
    assert_eq!(
        snapshot["targets"]["bindings"][0]["path"],
        json!(format!("targets/{curve}.json"))
    );
    // 文件字节摘要（integrity）与曲线内容寻址版本（curve id/version）都冻结记录。
    assert_eq!(
        snapshot["targets"]["bindings"][0]["sha256"],
        json!(bound_curve)
    );
    assert_eq!(
        snapshot["targets"]["bindings"][0]["content_sha256"],
        solution["targets"][0]["curve_sha256"]
    );
    assert_eq!(
        snapshot["targets"]["bindings"][0]["content_sha256"],
        json!(curve)
    );
    let _ = bound_curve;

    // 磁盘上冻结输入、bundle 产物都在 solves/<job_id>/ 下。
    let job_dir = project_dir.join("solves").join(&job_id);
    for relative in [
        "inputs/snapshot.json",
        "inputs/measurement/measurement.json",
        format!("inputs/targets/{curve}.json").as_str(),
        "analysis/report.json",
        "solution/solution.json",
        "plan/plan.bin",
        "manifest.sha256",
        "manifest.json",
    ] {
        assert!(
            job_dir.join(relative).is_file(),
            "missing bundle file {relative}"
        );
    }
    // 求解私有 work 目录已清理。
    let leftovers: Vec<String> = fs::read_dir(&job_dir)
        .expect("job dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".work-"))
        .collect();
    assert!(leftovers.is_empty(), "work dirs left behind: {leftovers:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn dual_solves_download_their_own_bundle_and_tamper_is_refused() {
    let state = support::TempStateDir::new("e2e-closure-dual");
    let (layout, curve1) = prepare_solve_project(state.path(), "demo");
    let project_dir = state.path().join("projects").join("demo");
    let server = spawn_solve_daemon(&state).await;

    let c1 = create_solve_job(&server, &solve_body("demo", "front", &curve1)).await;
    assert_eq!(c1.status, 202, "{}", c1.body_text());
    let j1 = c1.json()["job_id"].as_str().expect("j1").to_string();
    let t1 = wait_solve_terminal(&server, &j1).await;
    assert_eq!(t1["job"]["status"], json!("succeeded"), "{t1}");
    let j1_solution = download(&server, &j1, "solution.json").await;
    let j1_plan = download(&server, &j1, "plan.bin").await;
    let j1_snapshot = download(&server, &j1, "snapshot.json").await;
    assert_eq!(
        (j1_solution.status, j1_plan.status, j1_snapshot.status),
        (200, 200, 200)
    );
    let j1_solution_bytes = j1_solution.body.clone();
    let j1_plan_bytes = j1_plan.body.clone();
    let j1_snapshot_bytes = j1_snapshot.body.clone();

    // 第二次求解：同组用一份内容不同的新曲线（新 curve id / sha / 新 plan 字节）。
    let changed = curve_content("front", &layout, |hz| {
        if (hz - 100.0).abs() < 30.0 {
            -1.5
        } else {
            0.0
        }
    });
    let curve2 = write_curve(&project_dir, changed);
    assert_ne!(curve1, curve2);
    let c2 = create_solve_job(&server, &solve_body("demo", "front", &curve2)).await;
    assert_eq!(c2.status, 202, "{}", c2.body_text());
    let j2 = c2.json()["job_id"].as_str().expect("j2").to_string();
    assert_ne!(j1, j2);
    let t2 = wait_solve_terminal(&server, &j2).await;
    assert_eq!(t2["job"]["status"], json!("succeeded"), "{t2}");

    // J1 仍下载到 J1 的原始字节（即使工程当前 targets 已有更新的 curve2）。
    let j1_solution_again = download(&server, &j1, "solution.json").await;
    let j1_plan_again = download(&server, &j1, "plan.bin").await;
    let j1_snapshot_again = download(&server, &j1, "snapshot.json").await;
    assert_eq!(
        j1_solution_again.status,
        200,
        "{}",
        j1_solution_again.body_text()
    );
    assert_eq!(j1_solution_again.body, j1_solution_bytes);
    assert_eq!(j1_plan_again.body, j1_plan_bytes);
    assert_eq!(j1_snapshot_again.body, j1_snapshot_bytes);

    // J2 是 J2 的 bundle：job id / 目标曲线 / 摘要互不串。
    let j2_solution = download(&server, &j2, "solution.json").await;
    let j2_plan = download(&server, &j2, "plan.bin").await;
    let j2_snapshot = download(&server, &j2, "snapshot.json").await;
    assert_eq!(j2_solution.status, 200, "{}", j2_solution.body_text());
    assert_ne!(j2_solution.body, j1_solution_bytes);
    assert_ne!(j2_plan.body, j1_plan_bytes);
    let s1 = serde_json::from_slice::<Value>(&j1_solution_bytes).unwrap();
    let s2 = j2_solution.json();
    assert_eq!(s1["job_id"], json!(j1));
    assert_eq!(s2["job_id"], json!(j2));
    assert_eq!(s1["targets"][0]["curve"], json!(curve1));
    assert_eq!(s2["targets"][0]["curve"], json!(curve2));
    assert_ne!(s1["snapshot_sha256"], s2["snapshot_sha256"]);
    let m1 = download(&server, &j1, "manifest.json").await.json();
    let m2 = download(&server, &j2, "manifest.json").await.json();
    assert_eq!(m1["job_id"], json!(j1));
    assert_eq!(m2["job_id"], json!(j2));
    assert_eq!(m1["solution_sha256"], json!(sha256_hex(&j1_solution_bytes)));
    assert_eq!(m2["solution_sha256"], json!(sha256_hex(&j2_solution.body)));
    assert_eq!(m1["raw_plan_sha256"], json!(sha256_hex(&j1_plan_bytes)));
    assert_eq!(m2["raw_plan_sha256"], json!(sha256_hex(&j2_plan.body)));
    assert_eq!(m1["targets"][0]["curve_id"], json!(curve1));
    assert_eq!(m2["targets"][0]["curve_id"], json!(curve2));
    assert_ne!(
        m1["snapshot_sha256"], m2["snapshot_sha256"],
        "two solves with different frozen targets must have different snapshots"
    );
    let sn1 = serde_json::from_slice::<Value>(&j1_snapshot_bytes).unwrap();
    let sn2 = j2_snapshot.json();
    assert_eq!(sn1["job_id"], json!(j1));
    assert_eq!(sn2["job_id"], json!(j2));
    assert_eq!(sn1["targets"]["bindings"][0]["curve_id"], json!(curve1));
    assert_eq!(sn2["targets"]["bindings"][0]["curve_id"], json!(curve2));

    // M1-08：对比只读所选 solve bundle 的冻结测量/绑定目标/预测；工程里再保存第三条曲线或求解 J2
    // 都不能改写 J1 的对比。默认选最新成功 bundle(J2)，显式 job=J1 仍固定 J1。
    let curve3 = write_curve(
        &project_dir,
        curve_content("front", &layout, |hz| {
            if (hz - 200.0).abs() < 40.0 {
                -2.5
            } else {
                0.0
            }
        }),
    );
    let live_curves = support::request(
        &server,
        "GET",
        "/api/calibration/target-curves?project=demo&group=front&include_superseded=false",
    )
    .await;
    assert_eq!(live_curves.status, 200, "{}", live_curves.body_text());
    assert!(
        live_curves.body_text().contains(&curve3),
        "new saved curve must be live: {}",
        live_curves.body_text()
    );

    let compare_default = support::request(
        &server,
        "GET",
        "/api/calibration/compare?project=demo&group=front",
    )
    .await;
    assert_eq!(
        compare_default.status,
        200,
        "{}",
        compare_default.body_text()
    );
    let default_body = compare_default.json();
    assert_eq!(default_body["solve_job_id"], json!(j2), "{default_body}");
    assert_eq!(default_body["source_mode"], json!("solve_bundle"));
    assert_eq!(default_body["curves"]["target"]["curve_id"], json!(curve2));
    assert_eq!(default_body["curves"]["target"]["pinned"], json!(true));
    assert_eq!(
        default_body["curves"]["measured"]["channel_count"],
        json!(2)
    );

    let compare_j1 = support::request(
        &server,
        "GET",
        &format!("/api/calibration/compare?project=demo&group=front&job={j1}"),
    )
    .await;
    assert_eq!(compare_j1.status, 200, "{}", compare_j1.body_text());
    let old_body = compare_j1.json();
    assert_eq!(old_body["solve_job_id"], json!(j1), "{old_body}");
    assert_eq!(old_body["source_mode"], json!("solve_bundle"));
    assert_eq!(old_body["curves"]["target"]["curve_id"], json!(curve1));
    assert_eq!(old_body["curves"]["target"]["group"], json!("front"));
    assert_eq!(
        old_body["curves"]["predicted"]["analysis_kind"],
        json!("peq_prediction_from_measured")
    );
    assert_eq!(
        old_body["curves"]["predicted"]["post_apply_remeasurement"],
        json!(false)
    );
    assert_eq!(
        old_body["curves"]["predicted"]["includes_unmodeled_processing"],
        json!(false)
    );
    assert_eq!(old_body["available"], json!(true));
    assert!(
        old_body["curves"]["predicted"]["channel_count"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );

    // 摘要不符 -> 409，绝不返回被改过的字节；缺失 -> 404，不降级读当前文件。
    let j1_dir = project_dir.join("solves").join(&j1);
    let plan_path = j1_dir.join("plan").join("plan.bin");
    let mut tampered = fs::read(&plan_path).unwrap();
    tampered.push(0xAA);
    fs::write(&plan_path, &tampered).unwrap();
    let refused = download(&server, &j1, "plan.bin").await;
    assert_eq!(refused.status, 409, "{}", refused.body_text());
    assert_eq!(
        refused.json()["error"]["code"],
        json!("artifact_sha_mismatch")
    );
    assert!(
        refused.body_text().contains("manifest"),
        "{}",
        refused.body_text()
    );

    let j2_solution_path = project_dir
        .join("solves")
        .join(&j2)
        .join("solution")
        .join("solution.json");
    fs::remove_file(&j2_solution_path).unwrap();
    let missing = download(&server, &j2, "solution.json").await;
    assert_eq!(missing.status, 404, "{}", missing.body_text());
    assert_eq!(missing.json()["error"]["code"], json!("artifact_not_found"));

    // 冻结输入被改动同样按 manifest 拒绝（不是只看当前产物）。
    let frozen_j1_curve = j1_dir
        .join("inputs")
        .join("targets")
        .join(format!("{curve1}.json"));
    fs::write(&frozen_j1_curve, b"{\"tampered\":true}\n").unwrap();
    let refused_solution = download(&server, &j1, "solution.json").await;
    assert_eq!(
        refused_solution.status,
        409,
        "{}",
        refused_solution.body_text()
    );
    assert_eq!(
        refused_solution.json()["error"]["code"],
        json!("artifact_sha_mismatch")
    );
}
