//! 离线 plan 生成器：从 model.json + 显式 format 编译出真 plan 并落盘。
//!
//! # 为什么有这个 example
//!
//! 生产路径的 format（block_frames / sample_rate / 通道数 / 流表）来自 rt-host 的
//! channels status；没有 rt-host 时 `model::probe_runtime` 拿不到运行期格式，PUT 会如实回
//! `device_offline`——**这不是缺陷，是“不编运行期格式”的设计**。所以离线对拍（DSP 的 B0
//! 校验与 B 段）需要一条**显式给 format**的编译路径，这个 example 就是那条路径。
//!
//! # 格式必须显式给（没有默认值）
//!
//! admission 层**不校验** block_size/sample_rate 与设备是否一致，只有 PlanGraph::compile
//! 才比（BlockSizeMismatch / SampleRateMismatch）。这里悄悄用 48000/128 会让本地 plan-check
//! 绿、设备 prepare 才红，所以四个 format 参数缺一个就直接退 2。
//!
//! # 退出码
//!
//! - 0：成功（plan 已落盘，stdout 一行对账 JSON）；
//! - 2：参数/读文件/解析/编译失败（stderr 说明，绝不 panic）；
//! - 3：--expect-graph-id 与实际 graph_id 不一致（此时**不落盘**）。
//!
//! # 它复用真实编译路径
//!
//! 调用的是 `khaen_daemon::model::compile`（与 PUT /api/routing 完全同一条代码），
//! model.json 用 `model::store::decode` 读（与 daemon 同一套 schema 校验），
//! 不另写一份“简化编译”，否则对拍结果没有意义。
//!
//! # 边界
//!
//! - 不连 rt-host、不读状态目录、不写任何 daemon 状态（只写你给的 out.plan）；
//! - 流表：给了 `--streams <file.json>` 就用它；没给且模型里有内容声道时，按模型**推导**
//!   一份（每个 stream_id 一条，channels = 该流内最大 channel_in_stream + 1，map 为恒等），
//!   并在 stderr 明说推导了什么——不静默猜；
//! - 解析/编译失败一律退出码 2 + stderr 说明，不 panic。
//!
//! ```text
//! cargo run -p khaen-daemon --example plan-dump -- \
//!   model.json out.plan --block-frames 128 --sample-rate 48000 \
//!   --input-channels 2 --output-channels 4 [--streams streams.json]
//! ```

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use khaen_daemon::model::{compile, store, CompileConfig, Model, StreamInfo};
use khaen_host::admission::AdmissionLimits;

/// 用法说明（退出码 2 时打到 stderr）。
const USAGE: &str = "usage: plan-dump <model.json> <out.plan> \
--block-frames N --sample-rate N --input-channels N --output-channels N \
[--streams streams.json] [--expect-graph-id <hex>]";

/// 必须显式给出的 format 参数（一个都不能默认）。
const REQUIRED_FLAGS: [&str; 4] = [
    "block-frames",
    "sample-rate",
    "input-channels",
    "output-channels",
];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) | Err(Failure::Input(message)) => {
            eprintln!("plan-dump: {message}");
            ExitCode::from(2)
        }
        Err(Failure::GraphIdMismatch { expected, actual }) => {
            eprintln!(
                "plan-dump: graph_id mismatch: --expect-graph-id {expected}, compiled {actual}"
            );
            ExitCode::from(3)
        }
    }
}

/// 失败类别（决定退出码）。
enum Failure {
    /// 参数/format 缺失或不可解析。
    Usage(String),
    /// 读文件/解析/编译失败。
    Input(String),
    /// 期望的 graph_id 与实际不一致。
    GraphIdMismatch { expected: String, actual: String },
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Input(message)
    }
}

/// 解析参数 -> 读模型 -> 编译 -> 落盘 -> 打一行 JSON。
fn run() -> Result<(), Failure> {
    let mut positional: Vec<String> = Vec::new();
    let mut flags: BTreeMap<String, String> = BTreeMap::new();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if let Some(name) = argument.strip_prefix("--") {
            match name {
                "help" | "h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                _ => {
                    let value = arguments
                        .next()
                        .ok_or_else(|| format!("flag --{name} needs a value\n{USAGE}"))?;
                    flags.insert(name.to_string(), value);
                }
            }
        } else {
            positional.push(argument);
        }
    }
    let [model_path, out_path] = positional.as_slice() else {
        return Err(Failure::Usage(format!(
            "expected <model.json> <out.plan>\n{USAGE}"
        )));
    };

    let model_bytes =
        std::fs::read(model_path).map_err(|error| format!("cannot read {model_path}: {error}"))?;
    let model: Model = store::decode(&model_bytes).map_err(|error| {
        format!(
            "{model_path} is not a usable model file: {}",
            error.message()
        )
    })?;

    // format 必须显式：缺一个都不编（默认值会让本地绿、设备红）。
    let missing: Vec<&str> = REQUIRED_FLAGS
        .into_iter()
        .filter(|name| !flags.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        return Err(Failure::Usage(format!(
            "missing required format flag(s): {}\n{USAGE}",
            missing
                .iter()
                .map(|name| format!("--{name}"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let block_frames = required_u16(&flags, "block-frames")?;
    let sample_rate = required_u16(&flags, "sample-rate")?;
    let input_channels = required_u16(&flags, "input-channels")?;
    let dac_channels = required_u16(&flags, "output-channels")?;

    let streams = match flags.get("streams") {
        Some(path) => read_streams(Path::new(path))?,
        None => derive_streams(&model),
    };

    let config = CompileConfig {
        block_frames: u32::from(block_frames),
        sample_rate: u32::from(sample_rate),
        input_channels,
        dac_channels,
        streams,
        // plan-dump 只编“模型本身”，不读校准产物（校准是写路径的职责）。
        calibration: None,
        post_fir: None,
        total_latency_budget_ms: model.total_latency_budget_ms,
    };
    let compiled = compile(&model, &config).map_err(|error| {
        format!(
            "compile failed: {}: {}",
            error.field.as_deref().unwrap_or("<plan>"),
            error.message
        )
    })?;
    // 期望值先比：不一致时**不落盘**，避免下游拿错文件继续跑。
    if let Some(expected) = flags.get("expect-graph-id") {
        let expected = expected.trim();
        if !expected.eq_ignore_ascii_case(&compiled.graph_id) {
            return Err(Failure::GraphIdMismatch {
                expected: expected.to_string(),
                actual: compiled.graph_id,
            });
        }
    }

    std::fs::write(out_path, &compiled.bytes)
        .map_err(|error| format!("cannot write {out_path}: {error}"))?;

    // 与 plan-check 独立算出来的那组数逐字段可比：预算取 admission，分解取 Latency。
    let admission = khaen_host::admission::admit(&compiled.plan, &AdmissionLimits::default());
    let budget = &admission.budget;
    let latency = compiled.latency;
    println!(
        "{}",
        serde_json::json!({
            // 永远打印 graph_id（写错哈希已经出现过两次）。
            "graph_id": compiled.graph_id,
            "bytes": compiled.bytes.len(),
            "lanes": budget.lanes,
            "dac_channels": budget.dac_channels,
            "coefficients": budget.coefficients,
            "folds": compiled.folds,
            "admission_accepted": admission.accepted,
            "latency": {
                "total_samples": latency.total_samples,
                "total_ms": latency.total_ms(),
                // admission 口径：crossover_max + matrix + max(protection.delay)
                "admission_samples": latency.admission_samples,
                "budget_samples": latency.budget_samples,
                // DSP 要的两个单级最大值（Latency 的现成字段，不推算）。
                "crossover_max": latency.crossover_samples,
                "protection_max": latency.protection_samples,
                "parts": {
                    "crossover_samples": latency.crossover_samples,
                    "matrix_samples": latency.matrix_samples,
                    "protection_samples": latency.protection_samples,
                    "align_samples": latency.align_samples,
                    "user_samples": latency.user_samples,
                },
            },
            "out": out_path,
        })
    );
    if !admission.accepted {
        // 预算层拒收：仍然落盘（给 DSP 看），但明确回报失败。
        let reasons: Vec<String> = admission
            .rejections
            .iter()
            .map(|rejection| format!("{}: {}", rejection.code, rejection.detail))
            .collect();
        return Err(Failure::Input(format!(
            "compiled plan is rejected by admission: {}",
            reasons.join("; ")
        )));
    }
    Ok(())
}

/// 取必填的无符号整数参数。
fn required_u16(flags: &BTreeMap<String, String>, name: &str) -> Result<u16, Failure> {
    let Some(value) = flags.get(name) else {
        return Err(Failure::Usage(format!(
            "missing required flag --{name}\n{USAGE}"
        )));
    };
    value
        .trim()
        .parse::<u16>()
        .map_err(|error| Failure::Usage(format!("--{name} {value:?} is not a u16: {error}")))
}

/// 读显式流表（JSON 数组，元素形状与 `StreamInfo` 一致）。
fn read_streams(path: &Path) -> Result<Vec<StreamInfo>, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_slice::<Vec<StreamInfo>>(&bytes)
        .map_err(|error| format!("{} is not a StreamInfo array: {error}", path.display()))
}

/// 没给流表时按模型推导（每个 stream_id 一条，map 恒等），并在 stderr 说明推导结果。
///
/// 推导只决定“内容声道折算到哪个输入总线槽位”，不猜真实网络参数：group/port/payload_type
/// 留空位（空串/0/0），它们不参与折叠计算。
fn derive_streams(model: &Model) -> Vec<StreamInfo> {
    let mut widths: BTreeMap<&str, u16> = BTreeMap::new();
    for content in &model.content {
        let width = content.channel_in_stream.saturating_add(1);
        let entry = widths.entry(content.stream_id.as_str()).or_insert(0);
        *entry = (*entry).max(width);
    }
    if widths.is_empty() {
        return Vec::new();
    }
    let streams: Vec<StreamInfo> = widths
        .into_iter()
        .map(|(id, channels)| StreamInfo {
            id: id.to_string(),
            group: String::new(),
            port: 0,
            payload_type: 0,
            channels,
            map: (0..channels).collect(),
        })
        .collect();
    eprintln!(
        "plan-dump: no --streams given; derived {} stream(s) from the model: {}",
        streams.len(),
        streams
            .iter()
            .map(|stream| format!("{} ({} ch, identity map)", stream.id, stream.channels))
            .collect::<Vec<_>>()
            .join(", ")
    );
    streams
}
