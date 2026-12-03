//! cal_step 共用骨架：报告 schema、产物落盘（写前打印路径 + sha256）、判据结构、
//! CLI 参数解析与 stdout 判决输出。
//!
//! 落盘 JSON 统一 schema（T93，明早一键测量用）：
//!
//!   {"schema":"khaen-cal-step/v1","step":"l1|l2|l3","pass":bool,
//!    "criteria":{...},"measurements":{...},"artifacts":[{"path":...,"sha256":...}]}
//!
//! 约定：
//!
//! - 每个产物在写之前先把绝对路径打到 stdout（一行 "[write] <path>"），写之后把 sha256 记进报告；
//! - 报告 JSON 自身不列进 artifacts（自引用不可能），它的 sha256 打 stdout，便于人工留证；
//! - 退出码：0 = 判据全过；1 = 判据未过（产物照样写）；2 = 用法/输入错误；3 = 写产物失败。
//! - 所有分析都是离线纯计算：不打开声卡、不碰设备、不发声。

pub mod analysis;
pub mod l1;
pub mod l2;
pub mod l3;

use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use khaen_calibration::job::sha256_hex;

/// 报告 schema（所有 step 共用）。
pub const SCHEMA: &str = "khaen-cal-step/v1";
/// 工具名（写进产物 JSON 与 stdout）。
pub const TOOL: &str = "khaen-cal-step";

/// 判据全过。
pub const EXIT_PASS: u8 = 0;
/// 判据未过（产物仍然写，便于事后看数字）。
pub const EXIT_FAIL: u8 = 1;
/// 用法/输入错误（没写任何产物）。
pub const EXIT_USAGE: u8 = 2;
/// 写产物失败。
pub const EXIT_WRITE: u8 = 3;

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

/// 带稳定错误码的 CLI 错误。
#[derive(Clone, Debug, PartialEq)]
pub struct StepError {
    code: &'static str,
    message: String,
}

impl StepError {
    /// 构造。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 人读消息。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 写产物失败。
    pub fn write(message: impl Into<String>) -> Self {
        Self::new("E_WRITE", message)
    }

    /// 用法错误。
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("E_USAGE", message)
    }

    /// 输入内容错误。
    pub fn input(message: impl Into<String>) -> Self {
        Self::new("E_INPUT", message)
    }

    /// 该码是不是写产物失败（决定退出码 1 还是 3）。
    pub fn is_write(&self) -> bool {
        self.code == "E_WRITE"
    }
}

impl fmt::Display for StepError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for StepError {}

/// 便捷 Result。
pub type StepResult<T> = Result<T, StepError>;

// ---------------------------------------------------------------------------
// 判据
// ---------------------------------------------------------------------------

/// 一条判据（判据名 + 实测值 + 限值 + 是否通过）。口径写进 detail。
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    /// 判据名（稳定短名，e.g. noise_floor_dbfs_a）。
    pub name: String,
    /// 实测值。
    pub measured: f64,
    /// 限值。
    pub limit: f64,
    /// 比较方向：le / ge / abs_le。
    pub op: &'static str,
    /// 是否通过。
    pub pass: bool,
    /// 人读口径说明（单位/窗口/参考）。
    pub detail: String,
}

impl Check {
    /// measured <= limit。
    pub fn max(
        name: impl Into<String>,
        measured: f64,
        limit: f64,
        detail: impl Into<String>,
    ) -> Self {
        let pass = measured.is_finite() && measured <= limit;
        Self {
            name: name.into(),
            measured,
            limit,
            op: "le",
            pass,
            detail: detail.into(),
        }
    }

    /// |measured| <= limit。
    pub fn abs_max(
        name: impl Into<String>,
        measured: f64,
        limit: f64,
        detail: impl Into<String>,
    ) -> Self {
        let pass = measured.is_finite() && measured.abs() <= limit;
        Self {
            name: name.into(),
            measured,
            limit,
            op: "abs_le",
            pass,
            detail: detail.into(),
        }
    }

    /// JSON 形态。
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "op": self.op,
            "measured": self.measured,
            "limit": self.limit,
            "pass": self.pass,
            "detail": self.detail,
        })
    }

    /// markdown 单行。
    pub fn to_md_row(&self) -> String {
        let op = match self.op {
            "le" => "&le;",
            "ge" => "&ge;",
            other => other,
        };
        format!(
            "| {} | {} | {} {} | {} | {} |",
            self.name,
            num(self.measured),
            op,
            num(self.limit),
            if self.pass { "PASS" } else { "FAIL" },
            self.detail
        )
    }
}

/// 判据全过 = 所有 Check 通过（空集合也视为通过）。
pub fn all_pass(checks: &[Check]) -> bool {
    checks.iter().all(|check| check.pass)
}

/// 判据 JSON 数组。
pub fn checks_json(checks: &[Check]) -> Value {
    Value::Array(checks.iter().map(Check::to_json).collect())
}

// ---------------------------------------------------------------------------
// 产物
// ---------------------------------------------------------------------------

/// 一个已写完的产物（路径 + sha256）。
#[derive(Clone, Debug, PartialEq)]
pub struct Artifact {
    /// 产物路径（按写的时候给定）。
    pub path: String,
    /// 文件字节的 sha256（小写 hex）。
    pub sha256: String,
}

impl Artifact {
    /// JSON 形态。
    pub fn to_json(&self) -> Value {
        json!({ "path": self.path, "sha256": self.sha256 })
    }
}

/// 产物写入器：每写一个文件先打印路径，再落盘并记录 sha256。
#[derive(Clone, Debug)]
pub struct ArtifactSink {
    out_dir: PathBuf,
    artifacts: Vec<Artifact>,
}

impl ArtifactSink {
    /// 以输出目录构造（目录不存在时第一次写才创建）。
    pub fn new(out_dir: impl Into<PathBuf>) -> Self {
        Self {
            out_dir: out_dir.into(),
            artifacts: Vec::new(),
        }
    }

    /// 输出目录。
    pub fn out_dir(&self) -> &Path {
        &self.out_dir
    }

    /// 已写产物（按写入顺序）。
    pub fn artifacts(&self) -> &[Artifact] {
        &self.artifacts
    }

    /// 已写产物快照（用于把 JSON 自身之前的产物冻结进报告）。
    pub fn snapshot(&self) -> Vec<Artifact> {
        self.artifacts.clone()
    }

    /// 写字节：先打印将要写的路径，再落盘。
    pub fn write_bytes(&mut self, name: &str, bytes: &[u8]) -> StepResult<Artifact> {
        if name.is_empty() || name.contains("..") || name.contains('/') || name.contains('\\') {
            return Err(StepError::usage(format!(
                "artifact name must be a plain file name, got {name:?}"
            )));
        }
        let path = self.out_dir.join(name);
        println!("[write] {}", path.display());
        if !self.out_dir.as_os_str().is_empty() {
            std::fs::create_dir_all(&self.out_dir).map_err(|err| {
                StepError::write(format!("create {}: {err}", self.out_dir.display()))
            })?;
        }
        std::fs::write(&path, bytes)
            .map_err(|err| StepError::write(format!("write {}: {err}", path.display())))?;
        let artifact = Artifact {
            path: path.display().to_string(),
            sha256: sha256_hex(bytes),
        };
        self.artifacts.push(artifact.clone());
        Ok(artifact)
    }

    /// 写文本。
    pub fn write_text(&mut self, name: &str, text: &str) -> StepResult<Artifact> {
        self.write_bytes(name, text.as_bytes())
    }

    /// 写 JSON（compact 形态 + 结尾换行）。
    pub fn write_json(&mut self, name: &str, value: &Value) -> StepResult<Artifact> {
        let mut text = serde_json::to_string(value)
            .map_err(|err| StepError::write(format!("encode {name}: {err}")))?;
        text.push('\n');
        self.write_text(name, &text)
    }
}

// ---------------------------------------------------------------------------
// 报告
// ---------------------------------------------------------------------------

/// 一步的报告（khaen-cal-step/v1）。
#[derive(Clone, Debug, PartialEq)]
pub struct StepReport {
    /// l1 / l2 / l3。
    pub step: &'static str,
    /// 判据全过。
    pub pass: bool,
    /// 判据（含限值与口径）。
    pub criteria: Value,
    /// 全部测量值。
    pub measurements: Value,
    /// 产物（不含本 JSON 自身）。
    pub artifacts: Vec<Artifact>,
    /// 告警（不影响 pass，但必须看）。
    pub warnings: Vec<String>,
}

impl StepReport {
    /// JSON 形态（键序固定：schema/tool/step/pass/criteria/measurements/warnings/artifacts）。
    pub fn to_json(&self) -> Value {
        json!({
            "schema": SCHEMA,
            "tool": TOOL,
            "step": self.step,
            "pass": self.pass,
            "criteria": self.criteria,
            "measurements": self.measurements,
            "warnings": self.warnings,
            "artifacts": self.artifacts.iter().map(Artifact::to_json).collect::<Vec<_>>(),
        })
    }
}

// ---------------------------------------------------------------------------
// stdout / markdown
// ---------------------------------------------------------------------------

/// 数字格式化：有限值保留 3 位小数，非有限值写 null。
pub fn num(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.3}")
    } else {
        "null".to_string()
    }
}

/// 打印判决块（stdout 必须能被 grep 到 PASS/FAIL）。
pub fn print_verdict(step: &str, pass: bool, criteria: &Value, measurements: &Value) {
    println!("[{step}] verdict: {}", if pass { "PASS" } else { "FAIL" });
    println!("[{step}] criteria: {criteria}");
    println!("[{step}] measurements: {measurements}");
}

/// 打印一行机器可读摘要（最后一行，便于 shell 提取）。
pub fn print_summary(step: &str, pass: bool, json_path: &Path, artifacts: &[Artifact]) {
    let value = json!({
        "tool": TOOL,
        "step": step,
        "pass": pass,
        "json": json_path.display().to_string(),
        "artifacts": artifacts.iter().map(Artifact::to_json).collect::<Vec<_>>(),
    });
    println!("[{step}] summary: {value}");
}

/// markdown 判据表（表头 + 每行一条判据）。
pub fn md_checks_table(checks: &[Check]) -> String {
    let mut out =
        String::from("| 判据 | 实测 | 限值 | 结果 | 口径 |\n| --- | --- | --- | --- | --- |\n");
    for check in checks {
        out.push_str(&check.to_md_row());
        out.push('\n');
    }
    out
}

/// markdown 产物表。
pub fn md_artifacts_table(artifacts: &[Artifact]) -> String {
    let mut out = String::from("| 产物 | sha256 |\n| --- | --- |\n");
    for artifact in artifacts {
        out.push_str(&format!("| {} | {} |\n", artifact.path, artifact.sha256));
    }
    out
}

/// markdown 报告头：标题 + PASS/FAIL + schema。
pub fn md_header(step: &str, pass: bool, title: &str) -> String {
    format!(
        "# {title}\n\n**step**: {step} · **verdict**: **{}** · **schema**: {SCHEMA}\n\n",
        if pass { "PASS" } else { "FAIL" }
    )
}

/// markdown 键值表。
pub fn md_kv(rows: &[(&str, String)]) -> String {
    let mut out = String::from("| 项 | 值 |\n| --- | --- |\n");
    for (key, value) in rows {
        out.push_str(&format!("| {key} | {value} |\n"));
    }
    out
}

// ---------------------------------------------------------------------------
// CLI 参数
// ---------------------------------------------------------------------------

/// 手写参数解析器（与仓库其余 cal-tools CLI 一致：不引第三方 arg parser）。
#[derive(Clone, Debug)]
pub struct Args {
    items: std::vec::IntoIter<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self::from_items(std::env::args().skip(1))
    }
}

impl Args {
    /// 从任意字符串序列构造。
    pub fn from_items<I: IntoIterator<Item = String>>(items: I) -> Self {
        Self {
            items: items.into_iter().collect::<Vec<_>>().into_iter(),
        }
    }

    /// 取下一个参数。
    pub fn take(&mut self) -> Option<String> {
        self.items.next()
    }

    /// 取一个值（缺值时 E_USAGE）。
    pub fn value(&mut self, flag: &str) -> StepResult<String> {
        self.take()
            .ok_or_else(|| StepError::usage(format!("{flag} needs a value")))
    }

    /// 取一个路径。
    pub fn path(&mut self, flag: &str) -> StepResult<PathBuf> {
        Ok(PathBuf::from(self.value(flag)?))
    }

    /// 取一个 f64。
    pub fn number(&mut self, flag: &str) -> StepResult<f64> {
        let raw = self.value(flag)?;
        let value = raw
            .parse::<f64>()
            .map_err(|_| StepError::usage(format!("{flag} must be a number, got {raw:?}")))?;
        if !value.is_finite() {
            return Err(StepError::usage(format!(
                "{flag} must be finite, got {raw:?}"
            )));
        }
        Ok(value)
    }

    /// 取一个 usize。
    pub fn count(&mut self, flag: &str) -> StepResult<usize> {
        let raw = self.value(flag)?;
        raw.parse::<usize>().map_err(|_| {
            StepError::usage(format!(
                "{flag} must be a non-negative integer, got {raw:?}"
            ))
        })
    }
}

/// 读一个 WAV 文件（错误码映射成 E_IO / E_INPUT）。
pub fn read_wav(path: &Path) -> StepResult<khaen_calibration::Wav> {
    khaen_calibration::wav::read_wav_file(path).map_err(|err| {
        if err.code() == khaen_calibration::wav::IO {
            StepError::new("E_IO", err.message())
        } else {
            StepError::input(err.message())
        }
    })
}

/// 读文件字节并算 sha256（用于把输入文件指纹记进报告）。
pub fn file_sha256(path: &Path) -> StepResult<String> {
    let bytes = std::fs::read(path)
        .map_err(|err| StepError::new("E_IO", format!("read {}: {err}", path.display())))?;
    Ok(sha256_hex(&bytes))
}

/// 检查输出目录参数非空。
pub fn require_out_dir(out: &Path) -> StepResult<()> {
    if out.as_os_str().is_empty() {
        return Err(StepError::usage("--out must not be empty"));
    }
    Ok(())
}
