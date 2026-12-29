//! T97/D-038：measure-only job（single_point_measure）端到端测试。
//!
//! 覆盖：
//! - 成功：validate -> sweep_capture -> bundle；测量工具适配器（FakeMeasure，不出声/不碰设备）
//!   把 WAV 写进工程目录；job 只做索引与 sha256 校验。断言
//!   ① 工程目录出现 WAV + measurement.json + 根 manifest.sha256（逐行复算通过）；
//!   ② job 目录的 artifacts.manifest.json 有 capture-index.json/report.json 的 sha256；
//!   ③ **没有** plan.bin/design.json/compile-report.json（measure-only 不求解/不编译）；
//!   ④ REST 可下载 capture-index.json，plan.bin 404；inputs_measure 如实回显。
//! - 负向：工具回执里的 sha256 与真实 WAV 不符 -> job failed（E_MEASURE_CAPTURE），
//!   工程目录没有 manifest/索引（不把未校验字节当测量数据）。
//! - 输入校验：缺 audible / 非法工程 id -> 400，且不排队 job。
//!
//! 适配器选择（KHAEN_CAL_MEASURE_TOOL=fake|external）的纯函数解析在
//! crates/daemon/src/calibration/measure_tool.rs 的单元测试里；真实 ExternalTool 的
//! shell out / systemd 停启是 NOT_RUN（需设备与授权，本测试不执行）。

mod support;

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use khaen_daemon::calibration::backend::JobManagerCalibration;
use khaen_daemon::calibration::measure_tool::FakeMeasure;
use khaen_host::sha256_hex;

const JOBS: &str = "/api/calibration/jobs";

fn create_body(project: &str) -> Value {
    json!({
        "kind": "single_point_measure",
        "inputs": {
            "audible": true,
            "project": project,
            "channels": [0, 1],
            "level_dbfs": -12.0,
        },
    })
}

/// 起一个注入测量工具的 daemon（状态目录由测试持有，服务与 REST 同一个实例）。
async fn spawn_with_measure_tool(
    tool: Arc<FakeMeasure>,
) -> (support::TestServer, support::TempStateDir) {
    let dir = support::TempStateDir::new("measure-only");
    let backend = JobManagerCalibration::new_with_measure_tool(dir.path(), tool)
        .expect("measure-only calibration backend");
    let mut server = support::spawn_at_with_service(dir.path(), Arc::new(backend)).await;
    server.sign_in().await;
    save_fixture_mic_profile(&server).await;
    (server, dir)
}

/// 每个测量集成测试先走真实 REST 保存有效 MicProfile，避免测试绕过来源闸门。
async fn save_fixture_mic_profile(server: &support::TestServer) {
    const CAL: &str = concat!(
        "\"Sens Factor =-0.0109999dB, SERNO: 7187696\"\n",
        "\"Auto-generated 90-degree calibration file\"\n",
        "10.054\t-4.7795\n10.179\t-4.6166\n10.306\t-4.4569\n10.434\t-4.3004\n10.564\t-4.1471\n"
    );
    let session = server.session().expect("session").clone();
    let headers = vec![
        (
            "Cookie".to_string(),
            format!("khaen_session={}", session.token),
        ),
        ("X-KHAEN-CSRF".to_string(), session.csrf),
        (
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        ),
        (
            "x-khaen-filename".to_string(),
            "umik1_718-7696_90deg.txt".to_string(),
        ),
    ];
    let up = support::request_bytes_with(
        server,
        "POST",
        "/api/calibration/mic/calibration",
        &headers,
        Some(CAL.as_bytes()),
    )
    .await;
    assert_eq!(up.status, 200, "{}", up.body_text());
    let sha = up.json()["sha256"].as_str().expect("sha").to_string();
    let put = support::request_json(server, "PUT", "/api/calibration/mic", &json!({
        "device": "hw:CARD=U18dB,DEV=0", "serial": "7187696", "orientation": "90deg", "cal_sha256": sha
    }).to_string()).await;
    assert_eq!(put.status, 200, "{}", put.body_text());
}

async fn create_job(server: &support::TestServer, body: &Value) -> support::HttpResponse {
    support::request_json(server, "POST", JOBS, &body.to_string()).await
}

async fn get_job(server: &support::TestServer, job_id: &str) -> Value {
    let response = support::request(server, "GET", &format!("{JOBS}/{job_id}")).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    response.json()
}

async fn wait_terminal(server: &support::TestServer, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let body = get_job(server, job_id).await;
        let state = body["job"]["status"].as_str().unwrap_or("");
        if matches!(state, "succeeded" | "failed" | "cancelled") {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "job {job_id} did not reach a terminal state: {body}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn artifact<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body["job"]["artifacts"]
        .as_array()?
        .iter()
        .find(|artifact| artifact["name"] == json!(name))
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

async fn download(server: &support::TestServer, job_id: &str, name: &str) -> support::HttpResponse {
    support::request(server, "GET", &format!("{JOBS}/{job_id}/artifacts/{name}")).await
}

fn read_json(path: &std::path::Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// 校验 sha256sum 清单：每行 "<sha256>  <相对路径>"，文件真实 sha 必须与清单一致。
fn verify_manifest(project_dir: &std::path::Path, manifest: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for line in manifest.lines().filter(|line| !line.trim().is_empty()) {
        let (sha256, relative) = line
            .split_once("  ")
            .unwrap_or_else(|| panic!("manifest line is not \"<sha256>  <path>\": {line:?}"));
        let bytes = fs::read(project_dir.join(relative))
            .unwrap_or_else(|error| panic!("manifest file {relative}: {error}"));
        assert_eq!(
            sha256_hex(&bytes),
            sha256,
            "manifest sha256 mismatch for {relative}"
        );
        entries.push((sha256.to_string(), relative.to_string()));
    }
    entries
}

#[tokio::test(flavor = "current_thread")]
async fn measure_only_job_records_project_wav_manifest_and_no_plan() {
    let fake = FakeMeasure::new();
    let (server, dir) = spawn_with_measure_tool(Arc::clone(&fake)).await;
    let created = create_job(&server, &create_body("demo")).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let body = wait_terminal(&server, &job_id).await;
    let job = &body["job"];
    assert_eq!(job["status"], json!("succeeded"), "{body}");
    assert_eq!(job["kind"], json!("single_point_measure"));
    // measure-only 不报 PASS，也没有 result/plan。
    assert_eq!(job["verdict"], Value::Null);
    assert_eq!(job["error"], Value::Null);
    assert_eq!(job["result"], Value::Null);
    assert_eq!(job["apply_state"], json!("not_applied"));
    // 步骤只有 validate/sweep_capture/bundle，且没有 quality/solve/compile。
    let steps = job["steps"].as_array().expect("steps");
    let names: Vec<&str> = steps
        .iter()
        .map(|step| step["name"].as_str().expect("step name"))
        .collect();
    assert_eq!(names, ["validate", "measure", "bundle"], "{body}");
    assert!(
        steps
            .iter()
            .all(|step| step["status"] == json!("succeeded")),
        "{steps:?}"
    );
    // 工具确实被调用一次，且 daemon 传的是工程测量目录 + 真实会话输入。
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].project, "demo");
    assert_eq!(calls[0].channels, Some(vec![0, 1]));
    assert_eq!(calls[0].level_dbfs, Some(-12.0));
    assert!(calls[0].audible);
    assert!(calls[0]
        .measurement_dir
        .ends_with(std::path::Path::new("projects/demo/measurement/captures").join(&job_id)));

    // ---- 工程目录：WAV + measurement.json + 根 manifest.sha256 ----
    let project_dir = dir.path().join("projects").join("demo");
    let measurement_dir = project_dir.join("measurement");
    let capture_dir = measurement_dir
        .join("captures")
        .join(&job_id)
        .join("capture");
    let wav0 = capture_dir.join("ch0.wav");
    let wav1 = capture_dir.join("ch1.wav");
    for wav in [&wav0, &wav1] {
        let metadata = fs::metadata(wav)
            .unwrap_or_else(|error| panic!("project WAV {}: {error}", wav.display()));
        // 4096 帧 × 2 声道 × 24-bit + 44 B 头。
        assert_eq!(metadata.len(), 44 + 4096 * 2 * 3, "{}", wav.display());
    }
    assert_eq!(
        fs::read(&wav0).expect("wav0"),
        fs::read(&wav1).expect("wav1"),
        "fake measure writes the same deterministic WAV per channel"
    );
    let index = read_json(&measurement_dir.join("measurement.json"));
    assert_eq!(
        index["schema"],
        json!("khaen-calibration-measure-capture-index/v1")
    );
    assert_eq!(index["kind"], json!("single_point_measure"));
    assert_eq!(index["project"], json!("demo"));
    assert_eq!(index["tool"], json!("fake-measure"));
    assert_eq!(index["points"], json!(2));
    assert_eq!(index["frames"], json!(8192));
    assert_eq!(index["sample_rates_hz"], json!([48000]));
    assert!(index["recorded_unix"].as_u64().unwrap_or(0) > 0, "{index}");
    assert!(index["imported_unix"].as_u64().unwrap_or(0) > 0, "{index}");
    for (entry, wav) in index["captures"]
        .as_array()
        .expect("captures")
        .iter()
        .zip([&wav0, &wav1])
    {
        let bytes = fs::read(wav).expect("project wav");
        assert_eq!(
            entry["artifact"],
            json!(format!(
                "captures/{}/capture/{}",
                job_id,
                wav.file_name().expect("file name").to_string_lossy()
            ))
        );
        assert_eq!(entry["bytes"], json!(bytes.len()));
        assert_eq!(entry["sha256"], json!(sha256_hex(&bytes)));
        assert_eq!(entry["sample_rate_hz"], json!(48000));
        assert_eq!(entry["channels"], json!(2));
        assert_eq!(entry["frames"], json!(4096));
    }

    let manifest_path = project_dir.join("manifest.sha256");
    let manifest = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", manifest_path.display()));
    let entries = verify_manifest(&project_dir, &manifest);
    let mut relative: Vec<String> = entries.iter().map(|(_, path)| path.to_string()).collect();
    relative.sort();
    assert_eq!(
        relative,
        [
            format!("measurement/captures/{job_id}/capture/ch0.wav"),
            format!("measurement/captures/{job_id}/capture/ch1.wav"),
            format!("measurement/captures/{job_id}/tool-receipt.json"),
            "measurement/measurement.json".to_string(),
        ]
    );
    assert_eq!(
        fs::read(&manifest_path).expect("manifest bytes").len(),
        manifest.len()
    );
    let manifest_sha256 = sha256_hex(manifest.as_bytes());

    // ---- job 目录：artifacts.manifest.json（capture-index/report 的真实 sha256）----
    let job_dir = dir.path().join("calibration").join("jobs").join(&job_id);
    let job_manifest = read_json(&job_dir.join("artifacts.manifest.json"));
    assert_eq!(
        job_manifest["schema"],
        json!("khaen-calibration-artifacts/v1")
    );
    assert_eq!(job_manifest["kind"], json!("single_point_measure"));
    let ledger = job_manifest["artifacts"].as_array().expect("ledger");
    let ledger_paths: Vec<&str> = ledger
        .iter()
        .map(|artifact| artifact["relative_path"].as_str().expect("relative path"))
        .collect();
    assert!(
        ledger_paths.contains(&"capture/capture-index.json"),
        "{ledger_paths:?}"
    );
    assert!(ledger_paths.contains(&"report.json"), "{ledger_paths:?}");
    // 没有 plan/design/quality/compile 产物（measure-only 不求解/不编译）。
    for forbidden in [
        "plan/plan.bin",
        "design.json",
        "quality.json",
        "compile/compile-report.json",
        "measurement.json",
    ] {
        assert!(
            !ledger_paths.contains(&forbidden),
            "measure-only job must not produce {forbidden}: {ledger_paths:?}"
        );
    }
    // job 目录里也不存在 plan/design 文件。
    for forbidden in [
        "plan/plan.bin",
        "design.json",
        "quality.json",
        "compile/compile-report.json",
    ] {
        assert!(
            !job_dir.join(forbidden).exists(),
            "job dir unexpectedly contains {forbidden}"
        );
    }
    let index_entry = artifact(&body, "capture-index.json").expect("capture-index artifact");
    assert_eq!(
        index_entry["sha256"],
        json!(sha256_hex(
            &fs::read(measurement_dir.join("measurement.json")).expect("index bytes")
        ))
    );
    let report_entry = artifact(&body, "report.json").expect("report artifact");
    let manifest_entry = artifact(&body, "artifacts.manifest.json").expect("manifest artifact");
    for entry in [index_entry, report_entry, manifest_entry] {
        assert_eq!(entry["downloadable"], json!(true), "{entry}");
        assert_eq!(entry["sha256"].as_str().map(str::len), Some(64));
        assert!(entry["bytes"].as_u64().unwrap_or(0) > 0);
    }
    assert!(artifact(&body, "plan.bin").is_none(), "{body}");

    // ---- report.json：真实 sha 汇总、verdict null、明确无 plan/design/applied ----
    let response = download(&server, &job_id, "report.json").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert_eq!(
        response.header("x-khaen-artifact-sha256"),
        report_entry["sha256"].as_str()
    );
    let report = response.json();
    assert_eq!(
        report["schema"],
        json!("khaen-calibration-measure-report/v1")
    );
    assert_eq!(report["job_id"], json!(job_id));
    assert_eq!(report["kind"], json!("single_point_measure"));
    assert_eq!(report["project"], json!("demo"));
    assert_eq!(report["verdict"], Value::Null);
    assert_eq!(report["plan"]["available"], json!(false));
    assert_eq!(report["design"]["available"], json!(false));
    assert_eq!(report["applied"], json!(false));
    assert_eq!(report["points"], json!(2));
    assert_eq!(report["frames"], json!(8192));
    assert_eq!(report["project_manifest"]["sha256"], json!(manifest_sha256));
    for (entry, wav) in report["captures"]
        .as_array()
        .expect("report captures")
        .iter()
        .zip([&wav0, &wav1])
    {
        assert_eq!(
            entry["sha256"],
            json!(sha256_hex(&fs::read(wav).expect("wav")))
        );
    }

    // ---- REST 下载：capture-index.json 就是工程索引的同一份字节；plan.bin 404 ----
    let response = download(&server, &job_id, "capture-index.json").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert_eq!(
        response.header("x-khaen-artifact-sha256"),
        index_entry["sha256"].as_str()
    );
    assert_eq!(
        response.body,
        fs::read(measurement_dir.join("measurement.json")).expect("project index")
    );
    for forbidden in [
        "plan.bin",
        "design.json",
        "compile-report.json",
        "quality.json",
    ] {
        let response = download(&server, &job_id, forbidden).await;
        assert_eq!(
            response.status,
            404,
            "measure-only job must not expose {forbidden}: {}",
            response.body_text()
        );
    }

    // ---- REST 详情：inputs_measure 如实回显（不是 inputs_rt_host）----
    assert_eq!(
        body["inputs_measure"],
        json!({ "project": "demo", "channels": [0, 1], "level_dbfs": -12.0, "sample_rate_hz": null })
    );
    assert!(body.get("inputs_rt_host").is_none(), "{body}");
    // reasons 明确说明没有 plan（不是缺失证据，而是这个 job 不产 plan）。
    assert!(
        body["reasons"]["plan"]
            .as_str()
            .unwrap_or("")
            .contains("never solves or compiles"),
        "{body}"
    );
    assert!(artifact_names(&body).len() >= 3);
}

#[tokio::test(flavor = "current_thread")]
async fn measure_only_job_rejects_unverified_capture_bytes() {
    let fake = FakeMeasure::new();
    fake.corrupt_receipt_sha256();
    let (server, dir) = spawn_with_measure_tool(Arc::clone(&fake)).await;
    let created = create_job(&server, &create_body("tampered")).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let body = wait_terminal(&server, &job_id).await;
    let job = &body["job"];
    assert_eq!(job["status"], json!("failed"), "{body}");
    assert_eq!(job["error"]["code"], json!("E_MEASURE_CAPTURE"), "{body}");
    let message = job["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("hashes to"), "{message}");
    let steps = job["steps"].as_array().expect("steps");
    assert_eq!(steps[0]["status"], json!("succeeded"));
    assert_eq!(steps[1]["name"], json!("measure"));
    assert_eq!(steps[1]["status"], json!("failed"));
    assert_eq!(steps[2]["status"], json!("pending"));
    // 未校验的字节不能变成测量证据：工程目录没有索引/manifest，job 目录没有索引产物。
    let project_dir = dir.path().join("projects").join("tampered");
    assert!(!project_dir
        .join("measurement")
        .join("measurement.json")
        .exists());
    assert!(!project_dir.join("manifest.sha256").exists());
    let job_dir = dir.path().join("calibration").join("jobs").join(&job_id);
    assert!(!job_dir.join("capture/capture-index.json").exists());
    assert!(!job_dir.join("report.json").exists());
    assert!(artifact(&body, "capture-index.json").is_none(), "{body}");
}

#[tokio::test(flavor = "current_thread")]
async fn measure_job_creation_validates_inputs_without_queueing() {
    let fake = FakeMeasure::new();
    let (server, _dir) = spawn_with_measure_tool(Arc::clone(&fake)).await;
    // 缺 audible：400（P08：必须显式授权可闻扫频）。
    let missing_audible = json!({
        "kind": "single_point_measure",
        "inputs": { "project": "demo" },
    });
    let response = create_job(&server, &missing_audible).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.audible")
    );
    // 非法工程 id：400，字段是 inputs.project（路径穿越不能变成目录名）。
    let bad_project = json!({
        "kind": "single_point_measure",
        "inputs": { "audible": true, "project": "../escape" },
    });
    let response = create_job(&server, &bad_project).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.project")
    );
    // 未知 inputs 字段：400（不静默忽略）。
    let unknown = json!({
        "kind": "single_point_measure",
        "inputs": { "audible": true, "project": "demo", "ir": "x" },
    });
    let response = create_job(&server, &unknown).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    // 三次失败都没有排队 job，也没有调用测量工具。
    assert!(fake.calls().is_empty());
    let response = support::request(&server, "GET", JOBS).await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["jobs"].as_array().map(Vec::len), Some(0));
}

/// M1-03：真实测量没有有效 MicProfile 时必须在排队前明确拒绝，不交给 worker 缺省设备。
#[tokio::test(flavor = "current_thread")]
async fn measure_without_saved_mic_profile_is_rejected_before_queueing() {
    let fake = FakeMeasure::new();
    let dir = support::TempStateDir::new("measure-no-mic");
    let tool: Arc<dyn khaen_daemon::calibration::measure_tool::MeasureTool> = fake.clone();
    let backend = JobManagerCalibration::new_with_measure_tool(dir.path(), tool)
        .expect("measure-only calibration backend");
    let mut server = support::spawn_at_with_service(dir.path(), Arc::new(backend)).await;
    server.sign_in().await;
    let response = create_job(&server, &create_body("no-profile")).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_eq!(
        body["error"]["code"],
        json!("mic_profile_missing"),
        "{body}"
    );
    assert!(
        fake.calls().is_empty(),
        "worker must never be invoked without a profile"
    );
    let jobs = support::request(&server, "GET", JOBS).await;
    assert_eq!(jobs.status, 200, "{}", jobs.body_text());
    assert_eq!(
        jobs.json()["total"],
        json!(0),
        "a refused request must not create a job"
    );
}

/// T372b/D-050 的闭环字段（target_spl_db / levels / bands / probe）必须能穿过 REST 白名单。
///
/// 为什么单独有这条：解析函数 `parse_measure_inputs` 早已支持这四个字段，但 handler 里的
/// `reject_unknown_fields` 白名单一度没跟上——单测直接调 parser 所以全绿，真机 REST 却一律
/// 400 unknown field。这条用「值非法 → 400 但 field 指向具体字段、message 里不是 unknown
/// field」来钉住白名单，不依赖测量工具、也不排任何 job。
#[tokio::test(flavor = "current_thread")]
async fn measure_job_accepts_the_closed_loop_inputs_past_the_rest_whitelist() {
    let fake = FakeMeasure::new();
    let (server, _dir) = spawn_with_measure_tool(Arc::clone(&fake)).await;
    let cases = [
        json!({
            "kind": "single_point_measure",
            "inputs": { "audible": true, "project": "demo", "channels": [0], "target_spl_db": 10.0 },
        }),
        json!({
            "kind": "single_point_measure",
            "inputs": { "audible": true, "project": "demo", "channels": [0],
                        "bands": [{ "channel": 0, "start_hz": 200.0, "end_hz": 20.0 }] },
        }),
        json!({
            "kind": "single_point_measure",
            "inputs": { "audible": true, "project": "demo", "channels": [0],
                        "levels": [{ "channel": 0, "level_dbfs": 3.0 }] },
        }),
    ];
    for case in cases {
        let response = create_job(&server, &case).await;
        assert_eq!(response.status, 400, "{}", response.body_text());
        let body = response.json();
        let message = body["error"]["message"].as_str().unwrap_or("").to_string();
        assert!(
            !message.contains("unknown field"),
            "the REST whitelist rejected a known closed-loop field: {message}"
        );
    }
    assert!(
        fake.calls().is_empty(),
        "invalid inputs must not reach the measure tool"
    );
}

/// 复现 F2：同一工程同一通道的 A/B 两个位置各自保存，失败重测不覆盖已有录音。
#[tokio::test(flavor = "current_thread")]
async fn f2_positions_keep_distinct_immutable_captures_and_failed_remeasure_preserves_them() {
    let fake = FakeMeasure::new();
    let (server, dir) = spawn_with_measure_tool(Arc::clone(&fake)).await;
    let project_dir = dir.path().join("projects").join("demo");
    let measurement_dir = project_dir.join("measurement");

    let position_body = |id: &str, role: &str, level: f64| {
        json!({
            "kind": "single_point_measure",
            "inputs": {
                "audible": true,
                "project": "demo",
                "channels": [0],
                "level_dbfs": level,
                "position_id": id,
                "position_label": format!("位置 {id}"),
                "position_role": role,
                "position_weight": 1.0,
            },
        })
    };
    async fn submit(server: &support::TestServer, body: Value) -> (String, Value) {
        let response = create_job(server, &body).await;
        assert_eq!(response.status, 202, "{}", response.body_text());
        let accepted = response.json();
        let job_id = accepted["job_id"].as_str().expect("job_id").to_string();
        let terminal = wait_terminal(server, &job_id).await;
        (job_id, terminal)
    }

    let (job_a, done_a) = submit(&server, position_body("A", "design", -52.0)).await;
    assert_eq!(done_a["job"]["status"], json!("succeeded"), "{done_a}");
    let index_a = read_json(&measurement_dir.join("measurement.json"));
    // M1-03：有效档案不仅要有设备字段，还必须记录可核验的档案身份与版本。
    let profile_a = &index_a["mic_profile"];
    assert_eq!(profile_a["source"], json!("saved-profile"), "{profile_a}");
    let profile_id_a = profile_a["profile_id"]
        .as_str()
        .expect("mic_profile.profile_id");
    let profile_version_a = profile_a["version"].as_str().expect("mic_profile.version");
    assert_eq!(
        profile_id_a.len(),
        64,
        "profile id must be a sha256: {profile_a}"
    );
    assert_eq!(
        profile_version_a.len(),
        64,
        "profile version must be a sha256: {profile_a}"
    );
    assert_ne!(
        profile_id_a, profile_version_a,
        "id is intrinsic; version covers the saved binding"
    );
    let artifact_a = index_a["captures"][0]["artifact"]
        .as_str()
        .expect("artifact A")
        .to_string();
    let bytes_a = fs::read(measurement_dir.join(&artifact_a)).expect("A wav");
    assert!(
        artifact_a.starts_with(&format!("captures/{job_a}/")),
        "{artifact_a}"
    );

    let (job_b, done_b) = submit(&server, position_body("B", "design", -54.0)).await;
    assert_eq!(done_b["job"]["status"], json!("succeeded"), "{done_b}");
    let index_b = read_json(&measurement_dir.join("measurement.json"));
    let captures_b = index_b["captures"].as_array().expect("captures B");
    assert_eq!(captures_b.len(), 2, "{index_b}");
    let entry_a = captures_b
        .iter()
        .find(|e| e["position_id"] == json!("A"))
        .expect("A entry");
    let entry_b = captures_b
        .iter()
        .find(|e| e["position_id"] == json!("B"))
        .expect("B entry");
    let artifact_b = entry_b["artifact"]
        .as_str()
        .expect("artifact B")
        .to_string();
    assert_eq!(entry_a["artifact"], json!(artifact_a));
    assert!(
        artifact_b.starts_with(&format!("captures/{job_b}/")),
        "{artifact_b}"
    );
    assert_ne!(artifact_a, artifact_b);
    let bytes_b = fs::read(measurement_dir.join(&artifact_b)).expect("B wav");
    assert_ne!(
        sha256_hex(&bytes_a),
        sha256_hex(&bytes_b),
        "different inputs must produce distinct recordings"
    );
    assert_eq!(
        fs::read(measurement_dir.join(&artifact_a)).expect("A wav reread"),
        bytes_a
    );

    // 重测 B 中途校验失败：不能破坏 A/B 索引与原始录音。
    fake.corrupt_receipt_sha256();
    let (job_fail, failed) = submit(&server, position_body("B", "design", -56.0)).await;
    assert_eq!(failed["job"]["status"], json!("failed"), "{failed}");
    assert_eq!(
        failed["job"]["error"]["code"],
        json!("E_MEASURE_CAPTURE"),
        "{failed}"
    );
    let index_after = read_json(&measurement_dir.join("measurement.json"));
    assert_eq!(
        index_after, index_b,
        "failed job {job_fail} must not alter the committed index"
    );
    assert_eq!(
        fs::read(measurement_dir.join(&artifact_a)).expect("A preserved"),
        bytes_a
    );
    assert_eq!(
        fs::read(measurement_dir.join(&artifact_b)).expect("B preserved"),
        bytes_b
    );
}
