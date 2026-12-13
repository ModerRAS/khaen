//! 更新 job 的执行流水线（T48）：下载 → 校验 sha256 → 解包 → 校验 manifest → 交棒安装。
//!
//! 纪律：
//! - 每一步都先把 step/进度写进状态文件，再做下一步；进度只由**真实事件**推进
//!   （下载用实测字节，其余步骤用「做完了」），失败停在失败的那一刻；
//! - 任何校验失败都**在拉起 install.sh 之前**中止（绝不在校验没过的包上执行安装）；
//! - 最后一步安装必须交棒（[super::exec::DetachedRunner]）：install.sh 会重启 daemon，
//!   交棒之后本线程随时可能被杀，所以状态在交棒前就写成 installing。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::exec::{extract_archive, sha256_file_hex, DetachedCommand};
use super::{error_code, progress, step, JobFailure, UpdateHub};

/// manifest 的 schema（与 deploy/install.sh 校验的一致）。
const MANIFEST_SCHEMA: &str = "khaen-release/v1";
/// 下载进度落盘的最小间隔（避免每 64 KiB 刷一次盘）。
const PROGRESS_FLUSH: Duration = Duration::from_millis(200);

impl UpdateHub {
    /// 在独立线程里跑更新 job（由 apply 拉起）。
    pub(crate) fn run_update_job(self: &Arc<Self>, job_id: &str) {
        super::exec::note(&format!("job {job_id} started"));
        match self.execute_update_job(job_id) {
            Ok(()) => super::exec::note(&format!(
                "job {job_id} handed off to deploy/install.sh (waiting for the daemon to restart)"
            )),
            Err(failure) => {
                super::exec::note(&format!(
                    "job {job_id} failed: {} ({})",
                    failure.message, failure.code
                ));
                self.fail_job(job_id, failure.code, failure.message);
            }
        }
    }

    fn execute_update_job(&self, job_id: &str) -> Result<(), JobFailure> {
        let (latest, target) = {
            let state = self.state();
            let latest = state.latest.clone();
            let target = state
                .job
                .as_ref()
                .filter(|job| job.id == job_id)
                .and_then(|job| job.target_version.clone());
            (latest, target)
        };
        let latest = latest.ok_or_else(|| {
            JobFailure::new(
                error_code::INTERNAL,
                "the release metadata disappeared from the update state file before the job ran",
            )
        })?;
        let target = target.unwrap_or_else(|| latest.version.clone());
        let asset_name = latest.asset_name.clone().ok_or_else(|| {
            JobFailure::new(
                error_code::PARSE,
                "the update source did not name the release asset",
            )
        })?;
        let expected_sha = latest.sha256.clone().ok_or_else(|| {
            JobFailure::new(
                error_code::PARSE,
                "the update source did not publish a sha256 for the release asset",
            )
        })?;
        let updates_dir = self.config.updates_dir().to_path_buf();
        std::fs::create_dir_all(&updates_dir).map_err(|error| {
            JobFailure::new(
                error_code::INTERNAL,
                format!(
                    "cannot create the update directory {}: {error}",
                    updates_dir.display()
                ),
            )
        })?;
        let archive = updates_dir.join(&asset_name);

        // ① 下载（进度来自 transport 实测字节；不超过已知大小的 100%）。
        self.set_step(
            job_id,
            step::DOWNLOADING,
            progress::DOWNLOAD_START,
            format!("downloading {asset_name}"),
        )
        .map_err(internal_failure)?;
        let expected_size = latest.size;
        let mut last_flush = Instant::now();
        self.transport
            .download(&latest.asset_url, &archive, &mut |bytes| {
                self.set_download_progress(job_id, bytes, expected_size);
                if last_flush.elapsed() >= PROGRESS_FLUSH {
                    last_flush = Instant::now();
                    let state = self.state();
                    let _ = self.persist_locked(&state);
                }
            })
            .map_err(fetch_failure)?;
        let written = std::fs::metadata(&archive)
            .map(|metadata| metadata.len())
            .map_err(|error| {
                JobFailure::new(
                    error_code::INTERNAL,
                    format!("cannot stat {}: {error}", archive.display()),
                )
            })?;
        if let Some(size) = expected_size {
            if written != size {
                return Err(JobFailure::new(
                    error_code::NETWORK,
                    format!(
                        "the downloaded archive {asset_name} is {written} bytes but the update source promised {size} bytes"
                    ),
                ));
            }
        }

        // ② 校验整包 sha256（不符就中止，绝不进解包/安装）。
        self.set_step(
            job_id,
            step::VERIFYING,
            progress::DOWNLOAD_END,
            format!("verifying sha256 of {asset_name}"),
        )
        .map_err(internal_failure)?;
        let actual_sha = sha256_file_hex(&archive).map_err(internal_failure)?;
        if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
            return Err(JobFailure::new(
                error_code::SHA_MISMATCH,
                format!(
                    "sha256 mismatch for {asset_name}: expected {expected_sha}, got {actual_sha} (the download was corrupted or tampered with; nothing was installed)"
                ),
            ));
        }
        // install.sh 若发现 <archive>.sha256 会再校验一次：写一份 sha256sum 格式的旁文件。
        let sha_file = updates_dir.join(format!("{asset_name}.sha256"));
        std::fs::write(&sha_file, format!("{expected_sha}  {asset_name}\n")).map_err(|error| {
            JobFailure::new(
                error_code::INTERNAL,
                format!("cannot write {}: {error}", sha_file.display()),
            )
        })?;
        self.set_step(
            job_id,
            step::VERIFYING,
            progress::VERIFIED,
            format!("sha256 verified: {actual_sha}"),
        )
        .map_err(internal_failure)?;

        // ③ 解包到 updates 目录（不能放临时目录：daemon 的 PrivateTmp 与安装脚本不在同一个命名空间）。
        self.set_step(
            job_id,
            step::EXTRACTING,
            progress::VERIFIED,
            format!("extracting {asset_name}"),
        )
        .map_err(internal_failure)?;
        let stage_root = updates_dir.join(format!("stage-{job_id}"));
        let _ = std::fs::remove_dir_all(&stage_root);
        let package = extract_archive(&archive, &stage_root)
            .map_err(|reason| JobFailure::new(error_code::EXTRACT, reason))?;
        self.set_step(
            job_id,
            step::EXTRACTING,
            progress::EXTRACTED,
            format!("extracted to {}", package.display()),
        )
        .map_err(internal_failure)?;

        // ④ 逐文件校验 manifest（逐步推进进度）。
        self.set_step(
            job_id,
            step::VERIFYING_MANIFEST,
            progress::MANIFEST_START,
            "verifying manifest.json".to_string(),
        )
        .map_err(internal_failure)?;
        let manifest_line = self.verify_manifest(job_id, &package, &target)?;
        self.set_step(
            job_id,
            step::VERIFYING_MANIFEST,
            progress::MANIFEST_END,
            manifest_line,
        )
        .map_err(internal_failure)?;

        // ⑤ 交棒：先落盘 installing + handoff，再拉起 install.sh（它会重启本 daemon）。
        let install_script = package.join("deploy").join("install.sh");
        if !install_script.is_file() {
            return Err(JobFailure::new(
                error_code::MANIFEST_MISMATCH,
                format!(
                    "the release package has no deploy/install.sh at {}; refusing to hand off",
                    install_script.display()
                ),
            ));
        }
        let log_path = updates_dir.join(format!("{job_id}.install.log"));
        self.begin_handoff(
            job_id,
            &archive,
            format!("installing {target}: deploy/install.sh is running; khaen-daemon will restart"),
        )
        .map_err(internal_failure)?;
        let command = DetachedCommand {
            program: install_script,
            args: vec![archive.display().to_string()],
            log_path,
            working_dir: Some(package),
            unit: Some(format!("khaen-update-{job_id}")),
        };
        self.runner.run(&command).map_err(|reason| {
            JobFailure::new(
                error_code::INSTALL,
                format!("cannot start deploy/install.sh detached from the daemon: {reason}"),
            )
        })?;
        Ok(())
    }

    /// 校验包内 manifest.json 与解包内容逐条一致；返回一行真实结论。
    fn verify_manifest(
        &self,
        job_id: &str,
        package: &Path,
        target_version: &str,
    ) -> Result<String, JobFailure> {
        let manifest_path = package.join("manifest.json");
        let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
            JobFailure::new(
                error_code::MANIFEST_MISMATCH,
                format!(
                    "the release package has no readable manifest.json ({}: {error}); refusing to install",
                    manifest_path.display()
                ),
            )
        })?;
        let manifest: Value = serde_json::from_str(&text).map_err(|error| {
            JobFailure::new(
                error_code::MANIFEST_MISMATCH,
                format!("manifest.json is not valid JSON: {error}"),
            )
        })?;
        let schema = manifest.get("schema").and_then(Value::as_str).unwrap_or("");
        if schema != MANIFEST_SCHEMA {
            return Err(JobFailure::new(
                error_code::MANIFEST_MISMATCH,
                format!("manifest.json schema is {schema:?}, expected {MANIFEST_SCHEMA}"),
            ));
        }
        let version = manifest
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !super::versions_equal(version, target_version) {
            return Err(JobFailure::new(
                error_code::MANIFEST_MISMATCH,
                format!(
                    "manifest.json declares version {version:?}, but the update target is {target_version:?}"
                ),
            ));
        }
        if let Some(expected_target) = self.config.expected_target() {
            if let Some(manifest_target) = manifest.get("target").and_then(Value::as_str) {
                if manifest_target != expected_target {
                    return Err(JobFailure::new(
                        error_code::MANIFEST_MISMATCH,
                        format!(
                            "manifest.json targets {manifest_target:?}, but this daemon is built for {expected_target:?}"
                        ),
                    ));
                }
            }
        }
        let files = manifest
            .get("files")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                JobFailure::new(
                    error_code::MANIFEST_MISMATCH,
                    "manifest.json has no files[] array",
                )
            })?;
        if files.is_empty() {
            return Err(JobFailure::new(
                error_code::MANIFEST_MISMATCH,
                "manifest.json files[] is empty",
            ));
        }
        let total = files.len();
        for (index, entry) in files.iter().enumerate() {
            let relative = entry.get("path").and_then(Value::as_str).ok_or_else(|| {
                JobFailure::new(
                    error_code::MANIFEST_MISMATCH,
                    format!("manifest.json files[{index}] has no path"),
                )
            })?;
            let file_path = safe_manifest_path(package, relative).ok_or_else(|| {
                JobFailure::new(
                    error_code::MANIFEST_MISMATCH,
                    format!("manifest.json files[{index}] has an unsafe path {relative:?}"),
                )
            })?;
            let expected = entry.get("sha256").and_then(Value::as_str).unwrap_or("");
            if expected.len() != 64 || !expected.chars().all(|ch| ch.is_ascii_hexdigit()) {
                return Err(JobFailure::new(
                    error_code::MANIFEST_MISMATCH,
                    format!("manifest.json entry {relative:?} has a malformed sha256 {expected:?}"),
                ));
            }
            let actual = sha256_file_hex(&file_path).map_err(|reason| {
                JobFailure::new(
                    error_code::MANIFEST_MISMATCH,
                    format!(
                        "manifest.json entry {relative:?} is missing from the package: {reason}"
                    ),
                )
            })?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(JobFailure::new(
                    error_code::MANIFEST_MISMATCH,
                    format!(
                        "manifest.json entry {relative:?} checksum mismatch: expected {expected}, got {actual}"
                    ),
                ));
            }
            if let Some(bytes) = entry.get("bytes").and_then(Value::as_u64) {
                let actual_bytes = std::fs::metadata(&file_path)
                    .map(|metadata| metadata.len())
                    .map_err(|error| {
                        JobFailure::new(
                            error_code::MANIFEST_MISMATCH,
                            format!("cannot stat manifest entry {relative:?}: {error}"),
                        )
                    })?;
                if actual_bytes != bytes {
                    return Err(JobFailure::new(
                        error_code::MANIFEST_MISMATCH,
                        format!(
                            "manifest.json entry {relative:?} is {actual_bytes} bytes, manifest says {bytes}"
                        ),
                    ));
                }
            }
            let fraction = (index + 1) as f64 / total as f64;
            let current = progress::MANIFEST_START
                + (progress::MANIFEST_END - progress::MANIFEST_START) * fraction;
            self.set_step(
                job_id,
                step::VERIFYING_MANIFEST,
                current.min(progress::MANIFEST_END),
                format!("verifying manifest.json ({}/{total} files)", index + 1),
            )
            .map_err(internal_failure)?;
        }
        Ok(format!(
            "manifest verified: version {version}, {total} files match their sha256"
        ))
    }
}

fn internal_failure(reason: String) -> JobFailure {
    JobFailure::new(error_code::INTERNAL, reason)
}

fn fetch_failure(error: super::source::FetchError) -> JobFailure {
    let sink = super::fetch_error(error);
    JobFailure::new(sink.code(), sink.message().to_string())
}

/// manifest 里的 path 必须是包内相对路径（拒绝绝对路径与 .. 穿越）。
fn safe_manifest_path(package: &Path, relative: &str) -> Option<PathBuf> {
    let path = Path::new(relative);
    if path.is_absolute() {
        return None;
    }
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {}
            _ => return None,
        }
    }
    Some(package.join(path))
}
