//! /api/update/* 端到端测试（T48）。
//!
//! 纪律（与仓库其它测试一致）：
//! - 绝不真装、绝不联网、绝不落设备文件：更新源用 file: 目录里的假发布包，
//!   安装/回滚执行器是只记录命令的假实现，磁盘探针是假可用空间；
//! - 发布包是真的 tar.gz（用系统 tar 打包，与 CI/发布机同一格式），这样解包 + manifest
//!   逐文件 sha256 校验走的是生产代码；
//! - 重启对账（成功/失败/自动回滚）直接调 UpdateHub::reconcile_startup，因为真实路径就是
//!   新进程起来读状态文件；测试不需要真的重启 daemon。

mod support;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use khaen_daemon::system::BuildInfo;
use khaen_daemon::update::{
    error_code, exec, progress, DetachedCommand, DetachedRunner, DiskSpace, ExecReceipt,
    FetchError, SystemTransport, UpdateConfig, UpdateHub, UpdateTransport,
};

use support::{request, request_json, spawn_with_update, TempStateDir, TestServer};

const TARGET_TRIPLE: &str = "x86_64-unknown-linux-gnu";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/* ------------------------------------------------------------------ 夹具 */

fn build_info(version: &str) -> BuildInfo {
    BuildInfo {
        crate_version: "0.2.19".to_string(),
        release_version: Some(version.to_string()),
        commit: Some(COMMIT.to_string()),
        commit_source: Some("test".to_string()),
        rustc: Some("rustc test".to_string()),
        build_profile: "test".to_string(),
        target: TARGET_TRIPLE.to_string(),
        reasons: BTreeMap::new(),
    }
}

/// release.json 里的 sha256 写法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShaMode {
    Correct,
    Omit,
    Wrong,
}

#[derive(Debug, Clone, Copy)]
struct FixtureSpec<'a> {
    version: &'a str,
    sha: ShaMode,
    /// manifest 写完后篡改包内文件（manifest 校验必须拒绝）。
    tamper_after_manifest: bool,
    /// 直接改 manifest 里第一条的 sha256（manifest 校验必须拒绝）。
    corrupt_manifest_sha: bool,
}

impl<'a> FixtureSpec<'a> {
    fn new(version: &'a str) -> Self {
        Self {
            version,
            sha: ShaMode::Correct,
            tamper_after_manifest: false,
            corrupt_manifest_sha: false,
        }
    }
}

/// 一个假的离线更新源：<root>/release.json + khaen-<ver>-linux-x86_64.tar.gz。
struct ReleaseFixture {
    root: TempStateDir,
    sha256: String,
    size: u64,
}

impl ReleaseFixture {
    fn source(&self) -> String {
        self.root.path().display().to_string()
    }
}

fn make_fixture(spec: FixtureSpec<'_>) -> ReleaseFixture {
    let root = TempStateDir::new("update-release");
    let package_name = format!("khaen-{}-linux-x86_64", spec.version);
    let stage_parent = root.path().join("stage");
    let package = stage_parent.join(&package_name);
    std::fs::create_dir_all(package.join("bin")).expect("create bin");
    std::fs::create_dir_all(package.join("deploy")).expect("create deploy");
    std::fs::write(
        package.join("bin").join("khaen-daemon"),
        b"fake daemon binary\n",
    )
    .expect("write daemon");
    std::fs::write(
        package.join("deploy").join("install.sh"),
        b"#!/bin/sh\necho fake install\n",
    )
    .expect("write install");
    std::fs::write(
        package.join("deploy").join("rollback.sh"),
        b"#!/bin/sh\necho fake rollback\n",
    )
    .expect("write rollback");
    std::fs::write(
        package.join("BUILD"),
        format!(
            "schema: khaen-build/v1\nversion: {}\ncommit: {COMMIT}\ntarget: {TARGET_TRIPLE}\n",
            spec.version
        ),
    )
    .expect("write BUILD");

    // manifest：包内除 manifest.json 外的每个文件都要有 path/bytes/sha256。
    let mut files: Vec<Value> = Vec::new();
    collect_files(&package, &package, &mut files);
    if spec.corrupt_manifest_sha {
        let first = files.get_mut(0).expect("at least one file");
        first["sha256"] = json!("0".repeat(64));
    }
    let manifest = json!({
        "schema": "khaen-release/v1",
        "version": spec.version,
        "commit": COMMIT,
        "target": TARGET_TRIPLE,
        "files": files,
    });
    std::fs::write(
        package.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).expect("manifest json"),
    )
    .expect("write manifest");

    if spec.tamper_after_manifest {
        std::fs::write(
            package.join("bin").join("khaen-daemon"),
            b"tampered after manifest\n",
        )
        .expect("tamper");
    }

    let archive = root.path().join(format!("{package_name}.tar.gz"));
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&stage_parent)
        .arg(&package_name)
        .status()
        .expect("run tar (the release pipeline needs GNU tar / bsdtar too)");
    assert!(status.success(), "tar failed");
    let bytes = std::fs::read(&archive).expect("read archive");
    let sha256 = khaen_core::sha256::sha256_hex(&bytes);
    let size = bytes.len() as u64;
    std::fs::write(
        root.path().join(format!("{package_name}.tar.gz.sha256")),
        format!("{sha256}  {package_name}.tar.gz\n"),
    )
    .expect("write sha file");

    let mut asset = json!({
        "name": format!("{package_name}.tar.gz"),
        "url": format!("{package_name}.tar.gz"),
        "size": size,
    });
    match spec.sha {
        ShaMode::Correct => asset["sha256"] = json!(sha256),
        ShaMode::Wrong => asset["sha256"] = json!("f".repeat(64)),
        ShaMode::Omit => {}
    }
    let doc = json!({
        "schema": "khaen-update-source/v1",
        "version": spec.version,
        "notes": "test release notes",
        "published_at": "2026-12-13T00:00:00Z",
        "asset": asset,
    });
    std::fs::write(
        root.path().join("release.json"),
        serde_json::to_vec_pretty(&doc).expect("source json"),
    )
    .expect("write release.json");

    ReleaseFixture { root, sha256, size }
}

fn collect_files(package: &Path, directory: &Path, out: &mut Vec<Value>) {
    for entry in std::fs::read_dir(directory).expect("read package dir") {
        let entry = entry.expect("package entry");
        let path = entry.path();
        if path.is_dir() {
            collect_files(package, &path, out);
            continue;
        }
        if path.file_name().and_then(|name| name.to_str()) == Some("manifest.json") {
            continue;
        }
        let relative = path
            .strip_prefix(package)
            .expect("inside package")
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(&path).expect("read package file");
        out.push(json!({
            "path": relative,
            "bytes": bytes.len(),
            "sha256": khaen_core::sha256::sha256_hex(&bytes),
        }));
    }
}

/* -------------------------------------------------------------- 假组件 */

#[derive(Default)]
struct FakeRunner {
    available: bool,
    calls: Mutex<Vec<DetachedCommand>>,
}

impl FakeRunner {
    fn working() -> Arc<Self> {
        Arc::new(Self {
            available: true,
            ..Self::default()
        })
    }

    fn unavailable() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn calls(&self) -> Vec<DetachedCommand> {
        self.calls.lock().expect("runner calls lock").clone()
    }
}

impl DetachedRunner for FakeRunner {
    fn available(&self) -> Result<(), String> {
        if self.available {
            Ok(())
        } else {
            Err("the test host has no systemd-run".to_string())
        }
    }

    fn run(&self, command: &DetachedCommand) -> Result<ExecReceipt, String> {
        self.calls
            .lock()
            .expect("runner calls lock")
            .push(command.clone());
        Ok(ExecReceipt {
            runner: "fake".to_string(),
            detail: "recorded only; nothing was installed".to_string(),
        })
    }
}

struct FakeDisk {
    available: u64,
}

impl DiskSpace for FakeDisk {
    fn available_bytes(&self, _path: &Path) -> Result<u64, String> {
        Ok(self.available)
    }
}

/// 下载前固定延迟（给并发 apply 一个确定的时间窗）。
struct SlowTransport {
    inner: SystemTransport,
    delay: Duration,
}

impl UpdateTransport for SlowTransport {
    fn fetch_text(&self, url: &str) -> Result<String, FetchError> {
        self.inner.fetch_text(url)
    }

    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<u64, FetchError> {
        std::thread::sleep(self.delay);
        self.inner.download(url, dest, progress)
    }
}

/* -------------------------------------------------------------- 装配 */

struct Harness {
    server: TestServer,
    runner: Arc<FakeRunner>,
    _dir: TempStateDir,
}

fn hub_config(dir: &Path, source: &str) -> UpdateConfig {
    UpdateConfig::for_state_dir(dir)
        .with_source(source)
        .with_state_file(dir.join("update-state.json"))
        .with_updates_dir(dir.join("updates"))
        .with_deploy_root(dir.join("deploy"))
        .with_rollback_script(dir.join("deploy").join("rollback.sh"))
        .with_expected_target(Some(TARGET_TRIPLE.to_string()))
}

async fn harness(build_version: &str, fixture: &ReleaseFixture) -> Harness {
    harness_with(build_version, fixture, FakeRunner::working(), 1 << 40, None).await
}

async fn harness_with(
    build_version: &str,
    fixture: &ReleaseFixture,
    runner: Arc<FakeRunner>,
    disk_available: u64,
    transport: Option<Arc<dyn UpdateTransport>>,
) -> Harness {
    let dir = TempStateDir::new("update-state");
    let config = hub_config(dir.path(), &fixture.source());
    let mut hub = UpdateHub::new(config)
        .with_runner(Arc::clone(&runner) as Arc<dyn DetachedRunner>)
        .with_disk(Arc::new(FakeDisk {
            available: disk_available,
        }) as Arc<dyn DiskSpace>);
    if let Some(transport) = transport {
        hub = hub.with_transport(transport);
    }
    let server = spawn_with_update(build_info(build_version), Arc::new(hub)).await;
    Harness {
        server,
        runner,
        _dir: dir,
    }
}

/* -------------------------------------------------------------- 工具 */

async fn get_status(server: &TestServer) -> Value {
    let response = request(server, "GET", "/api/update/status").await;
    assert_eq!(response.status, 200, "status: {}", response.body_text());
    response.json()
}

fn is_terminal(job: &Value) -> bool {
    matches!(
        job.get("step").and_then(Value::as_str),
        Some("succeeded" | "failed" | "rolled_back")
    )
}

async fn wait_for_job(server: &TestServer, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..500 {
        let status = get_status(server).await;
        if let Some(job) = status.get("job") {
            if done(job) {
                return status;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "job never reached {what}; last status = {}",
        get_status(server).await
    );
}

fn job_error_code(status: &Value) -> &str {
    status["job"]["error"]["code"]
        .as_str()
        .expect("job error code")
}

fn apply_body(body: Value) -> String {
    body.to_string()
}

/* ------------------------------------------------------------ HTTP 测试 */

#[tokio::test]
async fn status_and_check_refuse_when_the_switch_is_off() {
    let hub = UpdateHub::new(UpdateConfig::disabled("KHAEN_UPDATE=0 (test)"));
    let server = spawn_with_update(build_info("0.2.19"), Arc::new(hub)).await;
    let status = get_status(&server).await;
    assert_eq!(status["enabled"], json!(false));
    assert_eq!(status["disabled_reason"], json!("KHAEN_UPDATE=0 (test)"));
    assert_eq!(status["current"]["version"], json!("0.2.19"));
    assert_eq!(status["current"]["commit"], json!(COMMIT));
    assert!(status["job"].is_null());
    let check = request(&server, "POST", "/api/update/check").await;
    assert_eq!(check.status, 403, "{}", check.body_text());
    assert_eq!(check.json()["error"]["code"], json!(error_code::DISABLED));
    let apply = request_json(&server, "POST", "/api/update/apply", &apply_body(json!({}))).await;
    assert_eq!(apply.status, 403, "{}", apply.body_text());
}

#[tokio::test]
async fn check_parses_the_offline_source_metadata() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.2.19", &fixture).await;
    let response = request(&h.server, "POST", "/api/update/check").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let status = response.json();
    assert_eq!(status["latest"]["version"], json!("0.3.0"));
    assert_eq!(status["latest"]["size"], json!(fixture.size));
    assert_eq!(status["latest"]["sha256"], json!(fixture.sha256));
    assert_eq!(status["latest"]["notes"], json!("test release notes"));
    assert_eq!(status["update_available"], json!(true));
    assert!(status["checked_at"].as_str().is_some());
    // 检查结果必须落盘：daemon 重启后仍能回答 latest。
    let state_text =
        std::fs::read_to_string(h._dir.path().join("update-state.json")).expect("state file");
    let state: Value = serde_json::from_str(&state_text).expect("state json");
    assert_eq!(state["schema"], json!("khaen-update-state/v1"));
    assert_eq!(state["latest"]["version"], json!("0.3.0"));
    assert!(state["checked_at"].as_str().is_some());
}

#[tokio::test]
async fn check_reports_stable_codes_for_missing_source_and_bad_json() {
    // 源路径不存在 → E_UPDATE_SOURCE（503）。
    let dir = TempStateDir::new("update-missing-source");
    let missing = dir.path().join("does-not-exist");
    let hub = UpdateHub::new(hub_config(dir.path(), &missing.display().to_string()));
    let server = spawn_with_update(build_info("0.2.19"), Arc::new(hub)).await;
    let response = request(&server, "POST", "/api/update/check").await;
    assert_eq!(response.status, 503, "{}", response.body_text());
    assert_eq!(response.json()["error"]["code"], json!(error_code::SOURCE));
    assert!(response.body_text().contains("does-not-exist"));

    // 坏 JSON → E_UPDATE_PARSE（502）。
    let root = TempStateDir::new("update-bad-json");
    std::fs::write(root.path().join("release.json"), b"not json at all").expect("write");
    let hub = UpdateHub::new(hub_config(dir.path(), &root.path().display().to_string()));
    let server = spawn_with_update(build_info("0.2.19"), Arc::new(hub)).await;
    let response = request(&server, "POST", "/api/update/check").await;
    assert_eq!(response.status, 502, "{}", response.body_text());
    assert_eq!(response.json()["error"]["code"], json!(error_code::PARSE));
}

#[tokio::test]
async fn check_reports_a_network_error_for_an_unreachable_http_source() {
    // 固定用端口 0：TCP 不可能有服务监听端口 0，connect 必然在传输层失败（E_UPDATE_NETWORK）。
    // 2026-12-17 CI 实测：先 bind 再 drop 取“空闲端口”有竞态——端口在请求前被别的进程占走，
    // 对方返回非 JSON → 按契约得到 E_UPDATE_PARSE，测试假红（run 50031792119）。
    let dir = TempStateDir::new("update-network");
    let source = "http://127.0.0.1:0/releases".to_string();
    let hub = UpdateHub::new(hub_config(dir.path(), &source));
    let server = spawn_with_update(build_info("0.2.19"), Arc::new(hub)).await;
    let response = request(&server, "POST", "/api/update/check").await;
    assert_eq!(response.status, 502, "{}", response.body_text());
    assert_eq!(response.json()["error"]["code"], json!(error_code::NETWORK));
    assert!(response.body_text().contains("127.0.0.1"));
}

#[tokio::test]
async fn apply_downloads_verifies_and_hands_off_then_reconciles_to_succeeded() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.2.19", &fixture).await;
    let response = request(&h.server, "POST", "/api/update/check").await;
    assert_eq!(response.status, 200, "{}", response.body_text());

    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 202, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["job"]["kind"], json!("update"));
    assert_eq!(body["job"]["target_version"], json!("0.3.0"));
    assert_eq!(body["job"]["from_version"], json!("0.2.19"));

    // 走到交棒（installing）且安装脚本被假执行器记录（只记录，绝不执行）。
    let status = wait_for_job(&h.server, "installing", |job| {
        job["step"] == json!("installing")
    })
    .await;
    let calls = h.runner.calls();
    assert_eq!(
        calls.len(),
        1,
        "install.sh must be started exactly once: {calls:?}"
    );
    let command = &calls[0];
    assert!(
        command.program.ends_with("deploy/install.sh"),
        "program = {}",
        command.program.display()
    );
    assert_eq!(command.args.len(), 1, "install.sh takes the archive path");
    assert!(command.args[0].ends_with(".tar.gz"));
    assert_eq!(status["job"]["progress"], json!(progress::INSTALLING));
    assert!(status["job"]["handoff_at"].as_str().is_some());
    // 给 install.sh 复校的 sha256 旁文件已写（sha256sum 格式）。
    assert!(h
        ._dir
        .path()
        .join("updates")
        .join("khaen-0.3.0-linux-x86_64.tar.gz.sha256")
        .is_file());

    // 模拟 install.sh 重启后的新 daemon：版本 == 目标 → succeeded。
    let line = h
        .server
        .state
        .update()
        .reconcile_startup(&build_info("0.3.0"))
        .expect("reconcile must act on an installing job");
    assert!(line.contains("succeeded"), "{line}");
    let status = get_status(&h.server).await;
    assert_eq!(status["job"]["step"], json!("succeeded"));
    assert_eq!(status["job"]["progress"], json!(progress::DONE));
    assert!(status["job"]["error"].is_null());
    assert!(status["job"]["ended_at"].as_str().is_some());
}

#[tokio::test]
async fn apply_rejects_a_sha256_mismatch_and_never_runs_install() {
    let fixture = make_fixture(FixtureSpec {
        sha: ShaMode::Wrong,
        ..FixtureSpec::new("0.3.0")
    });
    let h = harness("0.2.19", &fixture).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 202, "{}", response.body_text());
    let status = wait_for_job(&h.server, "failed", is_terminal_job).await;
    assert_eq!(status["job"]["step"], json!("failed"));
    assert_eq!(job_error_code(&status), error_code::SHA_MISMATCH);
    let message = status["job"]["error"]["message"].as_str().unwrap();
    assert!(message.contains("expected"), "{message}");
    assert!(message.contains("got"), "{message}");
    assert_eq!(status["job"]["progress"], json!(progress::DOWNLOAD_END));
    assert!(
        h.runner.calls().is_empty(),
        "install.sh must not run when the archive sha256 does not match"
    );
}

#[tokio::test]
async fn apply_rejects_a_manifest_mismatch_and_never_runs_install() {
    let fixture = make_fixture(FixtureSpec {
        tamper_after_manifest: true,
        ..FixtureSpec::new("0.3.0")
    });
    let h = harness("0.2.19", &fixture).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 202, "{}", response.body_text());
    let status = wait_for_job(&h.server, "failed", is_terminal_job).await;
    assert_eq!(job_error_code(&status), error_code::MANIFEST_MISMATCH);
    let message = status["job"]["error"]["message"].as_str().unwrap();
    assert!(message.contains("bin/khaen-daemon"), "{message}");
    assert!(message.contains("checksum mismatch"), "{message}");
    assert!(
        h.runner.calls().is_empty(),
        "install.sh must not run on a manifest mismatch"
    );
    // 失败进度停在 manifest 步骤区间内，不补到 100%。
    let value = status["job"]["progress"].as_f64().unwrap();
    assert!((progress::MANIFEST_START..=progress::MANIFEST_END).contains(&value));
}

#[tokio::test]
async fn apply_rejects_a_corrupted_manifest_entry() {
    let fixture = make_fixture(FixtureSpec {
        corrupt_manifest_sha: true,
        ..FixtureSpec::new("0.3.0")
    });
    let h = harness("0.2.19", &fixture).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    assert_eq!(
        request_json(
            &h.server,
            "POST",
            "/api/update/apply",
            &apply_body(json!({}))
        )
        .await
        .status,
        202
    );
    let status = wait_for_job(&h.server, "failed", is_terminal_job).await;
    assert_eq!(job_error_code(&status), error_code::MANIFEST_MISMATCH);
    assert!(h.runner.calls().is_empty());
}

#[tokio::test]
async fn apply_refuses_downgrade_unless_explicitly_allowed() {
    let fixture = make_fixture(FixtureSpec::new("0.2.9"));
    let h = harness("0.3.0", &fixture).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["code"],
        json!(error_code::DOWNGRADE)
    );
    assert!(h.runner.calls().is_empty());
    // 显式允许后才放行（依然是 202 + job，不静默降级）。
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({ "allow_downgrade": true })),
    )
    .await;
    assert_eq!(response.status, 202, "{}", response.body_text());
    let status = wait_for_job(&h.server, "installing", |job| {
        job["step"] == json!("installing")
    })
    .await;
    assert_eq!(status["job"]["target_version"], json!("0.2.9"));
}

#[tokio::test]
async fn apply_refuses_the_same_version() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.3.0", &fixture).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["code"],
        json!(error_code::SAME_VERSION)
    );
    assert!(h.runner.calls().is_empty());
}

#[tokio::test]
async fn apply_refuses_an_unadvertised_target_version() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.2.19", &fixture).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({ "version": "0.4.0" })),
    )
    .await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["code"],
        json!(error_code::NO_TARGET)
    );
}

#[tokio::test]
async fn apply_rejects_a_non_boolean_allow_downgrade() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.2.19", &fixture).await;
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({ "allow_downgrade": "yes" })),
    )
    .await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(response.json()["error"]["code"], json!("bad_request"));
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("allow_downgrade")
    );
}

#[tokio::test]
async fn apply_is_busy_while_a_job_is_running() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let transport: Arc<dyn UpdateTransport> = Arc::new(SlowTransport {
        inner: SystemTransport,
        delay: Duration::from_millis(400),
    });
    let h = harness_with(
        "0.2.19",
        &fixture,
        FakeRunner::working(),
        1 << 40,
        Some(transport),
    )
    .await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let first = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(first.status, 202, "{}", first.body_text());
    let second = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(second.status, 409, "{}", second.body_text());
    let error = second.json();
    assert_eq!(error["error"]["code"], json!(error_code::BUSY));
    assert!(error["error"]["details"]["job_id"].as_str().is_some());
    // 让 job 走完，避免线程拖到测试结束。
    wait_for_job(&h.server, "installing", |job| {
        job["step"] == json!("installing")
    })
    .await;
}

#[tokio::test]
async fn apply_reports_a_real_disk_shortage() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness_with("0.2.19", &fixture, FakeRunner::working(), 64, None).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 507, "{}", response.body_text());
    let error = response.json();
    assert_eq!(error["error"]["code"], json!(error_code::DISK));
    assert_eq!(error["error"]["details"]["available_bytes"], json!(64));
    assert_eq!(
        error["error"]["details"]["required_bytes"],
        json!(fixture.size * 2)
    );
    assert!(h.runner.calls().is_empty());
}

#[tokio::test]
async fn apply_reports_unsupported_when_the_runner_is_unavailable() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness_with("0.2.19", &fixture, FakeRunner::unavailable(), 1 << 40, None).await;
    assert_eq!(
        request(&h.server, "POST", "/api/update/check").await.status,
        200
    );
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 503, "{}", response.body_text());
    let error = response.json();
    assert_eq!(error["error"]["code"], json!(error_code::UNSUPPORTED));
    assert!(error["error"]["details"]["reason"]
        .as_str()
        .unwrap()
        .contains("systemd-run"));
    assert!(h.runner.calls().is_empty());
}

#[tokio::test]
async fn apply_requires_a_published_sha256() {
    let fixture = make_fixture(FixtureSpec {
        sha: ShaMode::Omit,
        ..FixtureSpec::new("0.3.0")
    });
    let h = harness("0.2.19", &fixture).await;
    let response = request(&h.server, "POST", "/api/update/check").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert!(response.json()["latest"]["sha256"].is_null());
    let response = request_json(
        &h.server,
        "POST",
        "/api/update/apply",
        &apply_body(json!({})),
    )
    .await;
    assert_eq!(response.status, 502, "{}", response.body_text());
    assert_eq!(response.json()["error"]["code"], json!(error_code::PARSE));
    assert!(h.runner.calls().is_empty());
}

#[tokio::test]
async fn rollback_without_another_release_is_a_conflict() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.3.0", &fixture).await;
    let response = request(&h.server, "POST", "/api/update/rollback").await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["code"],
        json!(error_code::NO_ROLLBACK)
    );
    assert!(h.runner.calls().is_empty());
}

#[tokio::test]
async fn rollback_starts_a_detached_job_and_reconciles_to_rolled_back() {
    let fixture = make_fixture(FixtureSpec::new("0.3.0"));
    let h = harness("0.3.0", &fixture).await;
    // 假部署根：current 的版本从 manifest.json 读（真机是符号链接；测试不依赖 Windows 符号链接权限），
    // releases/ 下留一个上一版本。
    let deploy = h._dir.path().join("deploy");
    let current = deploy.join("current");
    let releases = deploy.join("releases");
    std::fs::create_dir_all(&current).expect("current");
    std::fs::create_dir_all(releases.join("0.2.19")).expect("previous release");
    std::fs::create_dir_all(releases.join("0.3.0")).expect("current release");
    std::fs::write(
        current.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema": "khaen-release/v1",
            "version": "0.3.0",
        }))
        .expect("manifest json"),
    )
    .expect("write current manifest");
    let script = h._dir.path().join("deploy").join("rollback.sh");
    std::fs::write(&script, b"#!/bin/sh\nexit 0\n").expect("write rollback script");

    let status = get_status(&h.server).await;
    assert_eq!(status["rollback"]["available"], json!(true));
    assert_eq!(status["rollback"]["version"], json!("0.2.19"));

    let response = request(&h.server, "POST", "/api/update/rollback").await;
    assert_eq!(response.status, 202, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["job"]["kind"], json!("rollback"));
    assert_eq!(body["job"]["target_version"], json!("0.2.19"));
    assert_eq!(body["job"]["step"], json!("rolling_back"));
    let calls = h.runner.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].program.ends_with("rollback.sh"));
    assert_eq!(calls[0].args, vec!["0.2.19".to_string()]);

    // 重启后新 daemon 的版本 == 回滚目标 → rolled_back。
    let line = h
        .server
        .state
        .update()
        .reconcile_startup(&build_info("0.2.19"))
        .expect("reconcile must act on a rolling_back job");
    assert!(line.contains("rolled back"), "{line}");
    let status = get_status(&h.server).await;
    assert_eq!(status["job"]["step"], json!("rolled_back"));
    assert_eq!(status["job"]["rollback"]["ok"], json!(true));
}

/* ------------------------------------------------------- 启动对账（hub） */

fn is_terminal_job(job: &Value) -> bool {
    is_terminal(job)
}

fn reconcile_hub(dir: &Path, runner: Arc<FakeRunner>) -> Arc<UpdateHub> {
    let config = hub_config(dir, &dir.join("no-source").display().to_string());
    Arc::new(
        UpdateHub::new(config)
            .with_runner(runner as Arc<dyn DetachedRunner>)
            .with_disk(Arc::new(FakeDisk { available: 1 << 40 }) as Arc<dyn DiskSpace>),
    )
}

fn write_state(path: &Path, value: Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("state parent");
    }
    std::fs::write(path, serde_json::to_vec_pretty(&value).expect("state json"))
        .expect("write state");
}

fn read_state(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).expect("read state")).expect("state json")
}

fn installing_state(dir: &Path, target: &str, from: &str) {
    write_state(
        &dir.join("update-state.json"),
        json!({
            "schema": "khaen-update-state/v1",
            "checked_at": "2026-12-13T00:00:00Z",
            "job": {
                "id": "upd-test-1",
                "kind": "update",
                "step": "installing",
                "step_label": "installing (test)",
                "progress": progress::INSTALLING,
                "started_at": "2026-12-13T00:00:00Z",
                "from_version": from,
                "target_version": target,
                "handoff_at": "2026-12-13T00:00:00Z",
                "handoff_unix_ms": 0,
            },
        }),
    );
}

#[test]
fn reconcile_marks_succeeded_when_the_new_daemon_reports_the_target_version() {
    let dir = TempStateDir::new("reconcile-ok");
    installing_state(dir.path(), "0.3.0", "0.2.19");
    let hub = reconcile_hub(dir.path(), FakeRunner::working());
    let line = hub
        .reconcile_startup(&build_info("0.3.0"))
        .expect("must reconcile");
    assert!(line.contains("succeeded"), "{line}");
    let state = read_state(&dir.path().join("update-state.json"));
    assert_eq!(state["job"]["step"], json!("succeeded"));
    assert_eq!(state["job"]["progress"], json!(progress::DONE));
    assert!(state["job"]["ended_at"].as_str().is_some());
}

#[test]
fn reconcile_runs_the_auto_rollback_when_the_version_did_not_change() {
    let dir = TempStateDir::new("reconcile-fail");
    installing_state(dir.path(), "0.3.0", "0.2.19");
    let script = dir.path().join("deploy").join("rollback.sh");
    std::fs::create_dir_all(script.parent().expect("parent")).expect("deploy dir");
    std::fs::write(&script, b"#!/bin/sh\nexit 0\n").expect("write script");
    let runner = FakeRunner::working();
    let hub = reconcile_hub(dir.path(), Arc::clone(&runner));
    let line = hub
        .reconcile_startup(&build_info("0.2.19"))
        .expect("must reconcile");
    assert!(line.contains("failed"), "{line}");
    let state = read_state(&dir.path().join("update-state.json"));
    assert_eq!(state["job"]["step"], json!("rolling_back"));
    assert_eq!(
        state["job"]["error"]["code"],
        json!(error_code::INSTALL_FAILED)
    );
    assert_eq!(state["job"]["rollback"]["target_version"], json!("0.2.19"));
    let calls = runner.calls();
    assert_eq!(
        calls.len(),
        1,
        "auto rollback must actually be started: {calls:?}"
    );
    assert!(calls[0].program.ends_with("rollback.sh"));
    assert_eq!(calls[0].args, vec!["0.2.19".to_string()]);

    // 回滚脚本重启 daemon 后，版本 == 回滚目标 → rolled_back。
    let line = hub
        .reconcile_startup(&build_info("0.2.19"))
        .expect("must reconcile the rollback");
    assert!(line.contains("rolled back"), "{line}");
    let state = read_state(&dir.path().join("update-state.json"));
    assert_eq!(state["job"]["step"], json!("rolled_back"));
    assert_eq!(state["job"]["rollback"]["ok"], json!(true));
}

#[test]
fn reconcile_marks_failed_when_the_rollback_did_not_take_effect() {
    let dir = TempStateDir::new("reconcile-rollback-fail");
    write_state(
        &dir.path().join("update-state.json"),
        json!({
            "schema": "khaen-update-state/v1",
            "job": {
                "id": "upd-test-2",
                "kind": "rollback",
                "step": "rolling_back",
                "step_label": "rolling back (test)",
                "progress": progress::INSTALLING,
                "started_at": "2026-12-13T00:00:00Z",
                "target_version": "0.2.19",
                "handoff_at": "2026-12-13T00:00:00Z",
                "handoff_unix_ms": 0,
            },
        }),
    );
    let hub = reconcile_hub(dir.path(), FakeRunner::working());
    let line = hub
        .reconcile_startup(&build_info("0.3.0"))
        .expect("must reconcile");
    assert!(line.contains("rollback failed"), "{line}");
    let state = read_state(&dir.path().join("update-state.json"));
    assert_eq!(state["job"]["step"], json!("failed"));
    assert_eq!(
        state["job"]["error"]["code"],
        json!(error_code::ROLLBACK_FAILED)
    );
}

#[test]
fn reconcile_fails_a_job_interrupted_before_the_handoff() {
    let dir = TempStateDir::new("reconcile-interrupted");
    write_state(
        &dir.path().join("update-state.json"),
        json!({
            "schema": "khaen-update-state/v1",
            "job": {
                "id": "upd-test-3",
                "kind": "update",
                "step": "extracting",
                "step_label": "extracting (test)",
                "progress": progress::VERIFIED,
                "started_at": "2026-12-13T00:00:00Z",
                "target_version": "0.3.0",
            },
        }),
    );
    let hub = reconcile_hub(dir.path(), FakeRunner::working());
    let line = hub
        .reconcile_startup(&build_info("0.2.19"))
        .expect("must reconcile");
    assert!(line.contains("interrupted"), "{line}");
    let state = read_state(&dir.path().join("update-state.json"));
    assert_eq!(state["job"]["step"], json!("failed"));
    assert_eq!(
        state["job"]["error"]["code"],
        json!(error_code::INTERRUPTED)
    );
}

#[test]
fn the_install_timeout_watchdog_fails_the_job_and_rolls_back() {
    let dir = TempStateDir::new("reconcile-timeout");
    installing_state(dir.path(), "0.3.0", "0.2.19");
    let script = dir.path().join("deploy").join("rollback.sh");
    std::fs::create_dir_all(script.parent().expect("parent")).expect("deploy dir");
    std::fs::write(&script, b"#!/bin/sh\nexit 0\n").expect("write script");
    // handoff_unix_ms = 0 表示很久以前交棒：任何正的超时都应立即过期。
    let config = hub_config(
        dir.path(),
        &dir.path().join("no-source").display().to_string(),
    )
    .with_install_timeout_ms(1);
    let runner = FakeRunner::working();
    let hub = Arc::new(
        UpdateHub::new(config)
            .with_runner(Arc::clone(&runner) as Arc<dyn DetachedRunner>)
            .with_disk(Arc::new(FakeDisk { available: 1 << 40 }) as Arc<dyn DiskSpace>),
    );
    let line = hub
        .observe(&build_info("0.2.19"))
        .expect("the watchdog must act after the install timeout");
    assert!(line.contains("failed"), "{line}");
    assert_eq!(runner.calls().len(), 1, "auto rollback must be started");
    let state = read_state(&dir.path().join("update-state.json"));
    assert_eq!(state["job"]["step"], json!("rolling_back"));
    assert_eq!(
        state["job"]["error"]["code"],
        json!(error_code::INSTALL_FAILED)
    );
}

#[test]
fn a_corrupt_state_file_is_reported_instead_of_guessed() {
    let dir = TempStateDir::new("update-corrupt-state");
    std::fs::write(dir.path().join("update-state.json"), b"{not json").expect("write");
    let hub = reconcile_hub(dir.path(), FakeRunner::working());
    let status = hub.status_json(&build_info("0.2.19"));
    let reason = status["reasons"]["state_file"]
        .as_str()
        .expect("corrupt state file must be reported");
    assert!(reason.contains("cannot parse"), "{reason}");
    assert!(status["job"].is_null());
}

#[test]
fn version_helpers_and_unit_names_are_exposed_for_the_ui_contract() {
    use khaen_daemon::update::{compare_versions, normalize_version, versions_equal};
    assert_eq!(normalize_version(" v0.3.0 "), "0.3.0");
    assert!(versions_equal("v0.3.0", "0.3.0"));
    assert!(compare_versions("0.3.0", "0.2.19").is_gt());
    assert!(compare_versions("0.2.19", "0.3.0").is_lt());
    assert_eq!(exec::sanitize_unit_name("a b"), "a-b");
}
