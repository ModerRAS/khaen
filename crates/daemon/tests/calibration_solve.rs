//! 求解 job（第 3 步）端到端测试——**假测量 + 合成 WAV，不连设备、不出声**。
//!
//! 覆盖：
//! - 正常路径：合成采集 WAV + 按组目标曲线 -> solution/solution.json + plan/plan.bin，
//!   manifest 逐行复算通过；plan 字节可用 khaen_core 解码，solution 里记录的 sha256 与磁盘
//!   一致；
//! - 幂等：同输入重复求解得到逐字节相同的 plan.bin / solution.json；
//! - 质量门不过 -> E_SOLVE_QUALITY（不硬算）；
//! - 目标曲线非法（相对 1 kHz 的 boost 超 +3 dB）-> E_TARGET_CURVE_INVALID（求解器的码原样透传）；
//! - 缺曲线 -> E_SOLVE_CURVE_MISSING；组不存在 -> E_SOLVE_GROUP_UNKNOWN；
//!   曲线绑定到别的组 -> E_SOLVE_CURVE_GROUP_MISMATCH；
//! - 准入不过（方案宽 64 > max_lanes）-> E_SOLVE_ADMISSION；
//! - 输入非法（空 group_curves/坏曲线 id/坏块长/未知字段/channels=0）-> E_SOLVE_INPUT；
//! - 没有测量 -> E_SOLVE_MEASUREMENT。
//!
//! 合成采集的方式与 crate::calibration::analysis 的单元测试同一口径：用声明的扫频渲染参考
//! 信号，与已知 IR 卷积得到"采集"，再写成 24-bit PCM WAV（逐字节可由 anal分析反解）。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use khaen_calibration::microfft::{irfft, next_pow2_at_least, rfft, C64};
use khaen_core::plan::Plan;
use khaen_daemon::audio_profile::model::SpeakerRole;
use khaen_daemon::calibration::analysis::{render_reference, StimulusSpec};
use khaen_daemon::calibration::budget_design::RuntimeStageDelaysInput;
use khaen_daemon::calibration::measure_job::{
    CAPTURE_INDEX_SCHEMA, PROJECT_MEASUREMENT_DIR, PROJECT_MEASUREMENT_INDEX,
};
use khaen_daemon::calibration::solve_apply::{verify_solve_plan, SolvePlanExpectation};
use khaen_daemon::calibration::solve_job::{
    resolve_solve_request, solve_project, SolveError, SolveJobInputs, SolveOutcome, SolveRequest,
    E_SOLVE_ADMISSION, E_SOLVE_CURVE_GROUP_MISMATCH, E_SOLVE_CURVE_MISSING, E_SOLVE_FIT,
    E_SOLVE_GROUP_UNKNOWN, E_SOLVE_INPUT, E_SOLVE_MEASUREMENT, E_SOLVE_QUALITY, PLAN_FILE,
    SOLUTION_FILE, STAGE_BUNDLE, STAGE_COMPILE, STAGE_QUALITY_CHECK, STAGE_SOLVE_G, STAGE_VALIDATE,
};
use khaen_daemon::calibration::targets::{
    derive_groups, BoostBlock, CoverageBlock, CurveContent, CurvePoint, GroupsDerivation,
    SpeakerRow, TargetCurveFile, CURVE_SCHEMA, FAMILY_MAGNITUDE_ONLY, GROUP_SUB, SOURCE_USER,
    TARGETS_DIR,
};
use khaen_designer::mixed_phase_budget::ChannelRole;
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

/// 写一份带测点身份的采集 WAV（多点测量；artifact 按位置分目录，避免同通道不同位置互相覆盖）。
fn write_position_capture(
    project: &Path,
    position_id: &str,
    label: &str,
    role: &str,
    weight: f64,
    channel: u32,
    samples: &[f64],
) -> Value {
    let dir = project.join(PROJECT_MEASUREMENT_DIR);
    let relative = format!("capture/positions/{position_id}");
    fs::create_dir_all(dir.join(&relative)).expect("position capture dir");
    let bytes = wav_pcm24(samples, RATE);
    let artifact = format!("{relative}/ch{channel}.wav");
    fs::write(dir.join(&artifact), &bytes).expect("write position capture wav");
    json!({
        "channel": channel,
        "artifact": artifact,
        "bytes": bytes.len(),
        "sha256": sha256_hex(&bytes),
        "sample_rate_hz": RATE,
        "channels": 1,
        "frames": samples.len(),
        "recorded_unix": 1,
        "position_id": position_id,
        "position_label": label,
        "position_role": role,
        "position_weight": weight,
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

/// 一份 4.1.2 单测点合成测量：7 个实测通道（DAC 0..=6），前 6 只卫星（L/R/Ls/Rs/Tfl/Tfr）
/// IR 相似，最后一只 ch6 为低音炮（Lfe，比卫星多 60 样本延迟且反相），用于验证
/// budget_hybrid 在 7 扬声器规模下的通道映射（dac_routes / input_channels / fold_src / n_hf）。
fn write_seven_channel_measurement(project: &Path) {
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for channel in 0..7u32 {
        let ir = if channel == 6 {
            delta_ir(512, 300, -0.5)
        } else {
            delta_ir(512, 240, 0.5)
        };
        let samples = synthetic_capture(&stimulus, &ir);
        captures.push(write_capture(project, channel, &samples));
    }
    write_measurement_index(project, captures);
    seal_measurement_manifest(project);
}

/// 4.1 布局、低音炮不在最大通道号的合成测量：DAC 0..=4 中 ch3 为低音炮（延时反相），
/// 最大通道 ch4 是右环绕；用于验证按布局 sub 组而非“升序最后一只”选择低音炮。
fn write_five_channel_sub_not_last_measurement(project: &Path) {
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for channel in 0..5u32 {
        let ir = if channel == 3 {
            delta_ir(512, 300, -0.5)
        } else {
            delta_ir(512, 240, 0.5)
        };
        let samples = synthetic_capture(&stimulus, &ir);
        captures.push(write_capture(project, channel, &samples));
    }
    write_measurement_index(project, captures);
    seal_measurement_manifest(project);
}

/// 6 通道 4.2 双低音炮合成测量：DAC 0..=5 中 ch1、ch5 为两只低音炮（Lfe，延迟与增益
/// 各不相同），非低音炮通道 0/2/3/4 为卫星；用于验证 budget_hybrid 把全部已实测 sub
/// 排到扬声器顺序最后、各自独立 LF-only。
fn write_six_channel_two_sub_measurement(project: &Path) {
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for channel in 0..6u32 {
        let ir = match channel {
            1 => delta_ir(512, 300, -0.5),
            5 => delta_ir(512, 330, 0.6),
            _ => delta_ir(512, 240, 0.5),
        };
        let samples = synthetic_capture(&stimulus, &ir);
        captures.push(write_capture(project, channel, &samples));
    }
    write_measurement_index(project, captures);
    seal_measurement_manifest(project);
}

/// 2 通道多点合成测量：2 个 design 测点（主位权重 1.0、第二位置权重 0.5，IR 延迟/增益不同）
/// + 1 个 validation 测点（holdout，权重 `holdout_weight`，不参与优化）。
fn write_multipoint_budget_measurement_with_holdout_weight(project: &Path, holdout_weight: f64) {
    let stimulus = stimulus();
    let positions = [
        (
            "main",
            "Main seat",
            "design",
            1.0,
            [(240, 0.5), (244, 0.48)],
        ),
        (
            "second",
            "Second seat",
            "design",
            0.5,
            [(252, 0.42), (258, 0.40)],
        ),
        (
            "holdout",
            "Holdout seat",
            "validation",
            holdout_weight,
            [(270, 0.35), (276, 0.30)],
        ),
    ];
    let mut captures = Vec::new();
    for (position_id, label, role, weight, irs) in positions {
        for (channel, (delay, gain)) in irs.into_iter().enumerate() {
            let ir = delta_ir(512, delay, gain);
            let samples = synthetic_capture(&stimulus, &ir);
            captures.push(write_position_capture(
                project,
                position_id,
                label,
                role,
                weight,
                channel as u32,
                &samples,
            ));
        }
    }
    write_measurement_index(project, captures);
    seal_measurement_manifest(project);
}

/// 默认多点夹具：holdout 权重 0.6（小于主位 1.0、大于第二位置 0.5，但不参与优化）。
fn write_multipoint_budget_measurement(project: &Path) {
    write_multipoint_budget_measurement_with_holdout_weight(project, 0.6);
}

/// 单点但带 position_id 的夹具（1 个 design 测点、2 个通道）；用于验证仍如实报 single_point。
fn write_single_positioned_budget_measurement(project: &Path) {
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for (channel, (delay, gain)) in [(240, 0.5), (244, 0.48)].into_iter().enumerate() {
        let ir = delta_ir(512, delay, gain);
        let samples = synthetic_capture(&stimulus, &ir);
        captures.push(write_position_capture(
            project,
            "main",
            "Main seat",
            "design",
            0.75,
            channel as u32,
            &samples,
        ));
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

/// 7 通道 4.1.2 布局：DAC 0..=5 为卫星（L/R/Ls/Rs/Tfl/Tfr），DAC 6 为低音炮（Lfe）。
/// 派生 all + custom 等组；通道号即测试构造的实测通道号。
fn derivation_412() -> GroupsDerivation {
    derive_groups(&[
        SpeakerRow {
            channel: 0,
            role: SpeakerRole::L,
        },
        SpeakerRow {
            channel: 1,
            role: SpeakerRole::R,
        },
        SpeakerRow {
            channel: 2,
            role: SpeakerRole::Ls,
        },
        SpeakerRow {
            channel: 3,
            role: SpeakerRole::Rs,
        },
        SpeakerRow {
            channel: 4,
            role: SpeakerRole::Tfl,
        },
        SpeakerRow {
            channel: 5,
            role: SpeakerRole::Tfr,
        },
        SpeakerRow {
            channel: 6,
            role: SpeakerRole::Lfe,
        },
    ])
}

/// 5 通道 4.1 布局：DAC 0=L, 1=R, 2=Ls, 3=Lfe（低音炮不在最大通道）, 4=Rs。
fn derivation_41_sub_middle() -> GroupsDerivation {
    derive_groups(&[
        SpeakerRow {
            channel: 0,
            role: SpeakerRole::L,
        },
        SpeakerRow {
            channel: 1,
            role: SpeakerRole::R,
        },
        SpeakerRow {
            channel: 2,
            role: SpeakerRole::Ls,
        },
        SpeakerRow {
            channel: 3,
            role: SpeakerRole::Lfe,
        },
        SpeakerRow {
            channel: 4,
            role: SpeakerRole::Rs,
        },
    ])
}

/// 6 通道 4.2 布局（低音炮非连续、不在最大通道）：DAC 0=L, 1=Lfe, 2=R, 3=Ls, 4=Rs, 5=Lfe。
/// 非低音炮通道升序 = [0, 2, 3, 4]，低音炮通道升序 = [1, 5]；
/// speaker_order = [0, 2, 3, 4, 1, 5]，n_hf_speakers = 6 - 2 = 4。
fn derivation_42_two_subs() -> GroupsDerivation {
    derive_groups(&[
        SpeakerRow {
            channel: 0,
            role: SpeakerRole::L,
        },
        SpeakerRow {
            channel: 1,
            role: SpeakerRole::Lfe,
        },
        SpeakerRow {
            channel: 2,
            role: SpeakerRole::R,
        },
        SpeakerRow {
            channel: 3,
            role: SpeakerRole::Ls,
        },
        SpeakerRow {
            channel: 4,
            role: SpeakerRole::Rs,
        },
        SpeakerRow {
            channel: 5,
            role: SpeakerRole::Lfe,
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

// ---------------------------------------------------------------------------
// 1) 正常路径
// ---------------------------------------------------------------------------

#[test]
fn solve_writes_a_plan_and_a_solution_that_agree_with_the_manifest() {
    let project = TempProject::new("happy");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let request = request("demo", curves(&[("front", &curve)]));

    // 求解：产物落工程目录，不动 job artifacts 目录（新链路只有工程目录这一份）。
    let solution = solve_project(project.path(), &request, &group).expect("solve");

    // 工程目录：solution/solution.json + plan/plan.bin 都在。
    assert_eq!(solution.project, "demo");
    assert!(
        solution.plan_path.ends_with(Path::new(PLAN_FILE)),
        "{:?}",
        solution.plan_path
    );
    assert!(solution.solution_path.ends_with(Path::new(SOLUTION_FILE)));
    assert_eq!(
        fs::read(&solution.plan_path).expect("plan bytes"),
        solution.plan_bytes
    );
    assert_eq!(solution.plan_sha256, sha256_hex(&solution.plan_bytes));
    assert_eq!(solution.channels, vec![0, 1]);
    assert!(solution.plan_bytes.len() > 64);

    // plan 字节是合法的 ABI v3 方案，且每个被处理 lane 有 PEQ 段。
    let plan = Plan::decode(&solution.plan_bytes).expect("ABI v3 decode");
    assert_eq!(plan.sample_rate, RATE);
    assert_eq!(plan.block_size, 128);
    let peq_sections: usize = plan
        .protection
        .as_ref()
        .map(|section| section.entries.iter().map(|entry| entry.peq.len()).sum())
        .unwrap_or(0);
    assert!(
        peq_sections > 0,
        "the solved design must carry at least one PEQ section"
    );
    assert_eq!(solution.plan_graph_id, plan.graph_id_hex());

    // solution.json 落盘的字段与本次求解一致（数值逐项比对；serde_json 的 f64 解析会有
    // 1 ulp 级的打印-解析抖动，所以不做整棵 Value 的相等断言）。
    let on_disk = read_json(&solution.solution_path);
    assert_eq!(
        on_disk["plan"]["sha256"],
        solution.solution["plan"]["sha256"]
    );
    assert_eq!(on_disk["channels"].as_array().map(Vec::len), Some(2));
    assert_eq!(on_disk["schema"], json!("khaen-calibration-solution/v1"));
    assert_eq!(on_disk["project"], json!("demo"));
    assert_eq!(on_disk["verdict"]["status"], json!("PREDICTED_ONLY"));
    assert_eq!(on_disk["verdict"]["applied"], json!(false));
    assert_eq!(on_disk["not_applied"], json!(true));
    assert_eq!(on_disk["plan"]["sha256"], json!(solution.plan_sha256));
    assert_eq!(on_disk["plan"]["path"], json!("plan/plan.bin"));
    assert_eq!(on_disk["plan"]["bytes"], json!(solution.plan_bytes.len()));
    assert_eq!(on_disk["plan"]["sample_rate_hz"], json!(RATE));
    assert_eq!(on_disk["admission"]["accepted"], json!(true));
    assert_eq!(on_disk["analysis"]["pass"], json!(true));
    assert_eq!(on_disk["targets"][0]["group"], json!("front"));
    assert_eq!(on_disk["targets"][0]["curve"], json!(curve));
    assert_eq!(on_disk["channels"].as_array().expect("channels").len(), 2);
    // 每个被处理通道都记录了组、曲线与系数。
    for channel in on_disk["channels"].as_array().expect("channels") {
        assert_eq!(channel["group"], json!("front"));
        assert_eq!(channel["curve"], json!(curve));
        assert!(
            channel["peq"]["band_count"].as_u64().unwrap_or(0) > 0,
            "{channel}"
        );
        let bands = channel["peq"]["bands"].as_array().expect("bands");
        for band in bands {
            assert_eq!(band["a"][0], json!(1.0), "{band}");
        }
    }
    // solution 里没有任何墙钟时间戳（幂等的前提）。
    let text = fs::read_to_string(&solution.solution_path).expect("solution text");
    for forbidden in [
        "generated_unix",
        "created_unix",
        "created_at",
        "generated_at",
    ] {
        assert!(
            !text.contains(forbidden),
            "solution.json must stay time-free: {forbidden}"
        );
    }

    // manifest：measurement/ 的行核对通过，solution/ 与 plan/ 的行由本步追加。
    let entries = verify_manifest(project.path());
    let paths: Vec<&str> = entries.iter().map(|(_, path)| path.as_str()).collect();
    assert!(paths.contains(&"measurement/measurement.json"), "{paths:?}");
    assert!(paths.contains(&"plan/plan.bin"), "{paths:?}");
    assert!(paths.contains(&"solution/solution.json"), "{paths:?}");
    let plan_entry = entries
        .iter()
        .find(|(_, path)| path == "plan/plan.bin")
        .expect("plan manifest line");
    assert_eq!(plan_entry.0, solution.plan_sha256);
    let solution_entry = entries
        .iter()
        .find(|(_, path)| path == "solution/solution.json")
        .expect("solution manifest line");
    assert_eq!(solution_entry.0, solution.solution_sha256);
    let manifest_bytes = fs::read(&solution.manifest_path).expect("manifest bytes");
    assert_eq!(solution.manifest_sha256, sha256_hex(&manifest_bytes));
    // plan.bin 不在 job artifacts 目录（新链路只有工程目录这一份）。
    assert!(!project.path().join("calibration").exists());
}

// ---------------------------------------------------------------------------
// 2) 幂等
// ---------------------------------------------------------------------------

#[test]
fn solving_twice_with_the_same_inputs_is_byte_identical() {
    let project = TempProject::new("idempotent");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let request = request("demo", curves(&[("front", &curve)]));

    let seal_before = verify_manifest(project.path()).len();
    let first = solve_project(project.path(), &request, &group).expect("first solve");
    let first_plan = fs::read(&first.plan_path).expect("plan bytes");
    let first_solution = fs::read(&first.solution_path).expect("solution bytes");
    let first_manifest = fs::read(&first.manifest_path).expect("manifest bytes");

    let second = solve_project(project.path(), &request, &group).expect("second solve");
    assert_eq!(first.plan_sha256, second.plan_sha256);
    assert_eq!(first.solution_sha256, second.solution_sha256);
    assert_eq!(fs::read(&second.plan_path).expect("plan bytes"), first_plan);
    assert_eq!(
        fs::read(&second.solution_path).expect("solution bytes"),
        first_solution
    );
    assert_eq!(
        fs::read(&second.manifest_path).expect("manifest bytes"),
        first_manifest
    );
    // 重复求解不会把 manifest 写重复行：本工程没有测量 job 封的 measurement/ 行，
    // 所以 manifest 只由本步的两行（solution/ + plan/）组成。
    let entries = verify_manifest(project.path());
    assert_eq!(entries.len(), seal_before + 2, "{entries:?}");
    let paths: Vec<&str> = entries.iter().map(|(_, path)| path.as_str()).collect();
    assert!(paths.contains(&"plan/plan.bin"), "{paths:?}");
    assert!(paths.contains(&"solution/solution.json"), "{paths:?}");
}

// ---------------------------------------------------------------------------
// 3) 质量门不过
// ---------------------------------------------------------------------------

#[test]
fn a_failing_quality_gate_is_a_structured_failure_and_writes_no_plan() {
    let project = TempProject::new("quality");
    // 采集整体放大 60 倍：峰值接近满刻度（headroom 检查不过），但不削波。
    let stimulus = stimulus();
    let scaled: Vec<f64> = synthetic_capture(&stimulus, &delta_ir(512, 240, 0.5))
        .into_iter()
        .map(|value| value * 60.0)
        .collect();
    let captures = vec![write_capture(project.path(), 0, &scaled)];
    write_measurement_index(project.path(), captures);
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "all", &layout);
    let request = request("demo", curves(&[("all", &curve)]));

    let error = solve_project(project.path(), &request, &group).expect_err("quality gate");
    expect_code(&error, E_SOLVE_QUALITY, STAGE_QUALITY_CHECK);
    assert!(
        error.message().contains("headroom") || error.message().contains("check"),
        "{}",
        error
    );
    assert!(!project.path().join("plan").join("plan.bin").exists());
    assert!(!project
        .path()
        .join("solution")
        .join("solution.json")
        .exists());
}

// ---------------------------------------------------------------------------
// 4) 缺曲线
// ---------------------------------------------------------------------------

#[test]
fn a_declared_curve_that_does_not_exist_is_a_stable_missing_code() {
    let project = TempProject::new("missing-curve");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let absent = "a".repeat(64);
    let request = request("demo", curves(&[("front", &absent)]));

    let error = solve_project(project.path(), &request, &group).expect_err("missing curve");
    expect_code(&error, E_SOLVE_CURVE_MISSING, STAGE_SOLVE_G);
    assert!(error.message().contains(&absent), "{}", error);
    assert!(!project.path().join("plan").join("plan.bin").exists());
}

// ---------------------------------------------------------------------------
// 5) 组不存在
// ---------------------------------------------------------------------------

#[test]
fn a_group_that_the_layout_does_not_derive_is_rejected_before_any_solve() {
    let project = TempProject::new("unknown-group");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    // 曲线本身是合法的（写在 front 组上），但声明的组是 layout 里没有的 surround。
    let curve = default_curve_group(project.path(), "front", &layout);
    let request = request("demo", curves(&[("surround", &curve)]));

    let error = solve_project(project.path(), &request, &group).expect_err("unknown group");
    expect_code(&error, E_SOLVE_GROUP_UNKNOWN, STAGE_VALIDATE);
    assert!(error.message().contains("surround"), "{}", error);
}

// ---------------------------------------------------------------------------
// 6) 曲线绑定到别的组
// ---------------------------------------------------------------------------

#[test]
fn a_curve_bound_to_another_group_is_a_stable_mismatch_code() {
    let project = TempProject::new("group-mismatch");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    // 把 front 的曲线声明成 all。
    let request = request("demo", curves(&[("all", &curve)]));

    let error = solve_project(project.path(), &request, &group).expect_err("group mismatch");
    expect_code(&error, E_SOLVE_CURVE_GROUP_MISMATCH, STAGE_SOLVE_G);
    assert!(error.message().contains("front"), "{}", error);
}

// ---------------------------------------------------------------------------
// 7) 目标曲线非法（用户曲线门的 +3 dB 上限）
// ---------------------------------------------------------------------------

#[test]
fn an_invalid_user_curve_passes_through_the_solver_error_code() {
    let project = TempProject::new("invalid-curve");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    // +6 dB 的钟形 boost：designer 的导入门（+18 dB 硬上限）放行，但求解器的用户曲线门
    // （相对 1 kHz 不得超过 +3 dB）必须拒收。
    let curve = write_curve(
        project.path(),
        curve_content("front", &layout, |hz| {
            if (80.0..=125.0).contains(&hz) {
                6.0
            } else {
                0.0
            }
        }),
    );
    let request = request("demo", curves(&[("front", &curve)]));

    let error = solve_project(project.path(), &request, &group).expect_err("invalid user curve");
    expect_code(&error, "E_TARGET_CURVE_INVALID", STAGE_SOLVE_G);
    assert!(error.message().contains("boost"), "{}", error);
    assert!(!project.path().join("plan").join("plan.bin").exists());
}

// ---------------------------------------------------------------------------
// 8) 准入不过
// ---------------------------------------------------------------------------

#[test]
fn a_plan_over_the_admission_budget_is_rejected_with_a_stable_code() {
    let project = TempProject::new("admission");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let mut request = request("demo", curves(&[("front", &curve)]));
    // 64 条 lane 超过 host 准入默认的 max_lanes（32）：方案结构合法但预算不过。
    request.channels = Some(64);

    let error = solve_project(project.path(), &request, &group).expect_err("admission");
    expect_code(&error, E_SOLVE_ADMISSION, STAGE_COMPILE);
    assert!(error.message().contains("lanes"), "{}", error);
    assert!(!project.path().join("plan").join("plan.bin").exists());
    assert!(!project
        .path()
        .join("solution")
        .join("solution.json")
        .exists());
}

// ---------------------------------------------------------------------------
// 9) 输入校验
// ---------------------------------------------------------------------------

#[test]
fn solve_inputs_are_validated_with_stable_field_reasons() {
    // REST 形状：直接反序列化文档里的 JSON。
    let inputs: SolveJobInputs = serde_json::from_value(json!({
        "project": "demo",
        "group_curves": { "front": "b".repeat(64) },
        "stimulus": { "sample_rate_hz": 48000, "seconds": 0.2, "repeats": 1 },
        "block_size": 128,
        "channels": 2,
    }))
    .expect("documented inputs shape");
    let resolved = resolve_solve_request(&inputs, "default").expect("resolved");
    assert_eq!(resolved.project, "demo");
    assert_eq!(resolved.stimulus.sample_rate_hz, 48_000);
    assert_eq!(resolved.stimulus.seconds, 0.2);
    assert_eq!(resolved.block_size, 128);
    assert_eq!(resolved.channels, Some(2));

    // 空 group_curves：求解没有目标，必须拒收。
    let error = resolve_solve_request(&SolveJobInputs::default(), "default")
        .expect_err("empty group_curves");
    expect_code(&error, E_SOLVE_INPUT, STAGE_VALIDATE);
    assert!(error.message().contains("group_curves"), "{}", error);

    // 坏曲线 id。
    let inputs = SolveJobInputs {
        project: None,
        group_curves: curves(&[("front", "not-a-curve-id")]),
        stimulus: None,
        block_size: None,
        channels: None,
        fir: None,
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
    };
    let error = resolve_solve_request(&inputs, "default").expect_err("bad curve id");
    assert_eq!(error.code(), E_SOLVE_INPUT);
    assert!(error.message().contains("curve id"), "{}", error);

    // 坏块长（不是 ABI 支持的块长）。
    let inputs = SolveJobInputs {
        project: None,
        group_curves: curves(&[("front", &"c".repeat(64))]),
        stimulus: None,
        block_size: Some(100),
        channels: None,
        fir: None,
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
    };
    let error = resolve_solve_request(&inputs, "default").expect_err("bad block size");
    assert_eq!(error.code(), E_SOLVE_INPUT);
    assert!(error.message().contains("block_size"), "{}", error);

    // channels = 0。
    let inputs = SolveJobInputs {
        project: None,
        group_curves: curves(&[("front", &"d".repeat(64))]),
        stimulus: None,
        block_size: None,
        channels: Some(0),
        fir: None,
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
    };
    let error = resolve_solve_request(&inputs, "default").expect_err("zero channels");
    assert_eq!(error.code(), E_SOLVE_INPUT);
    assert!(error.message().contains("channels"), "{}", error);

    // 未知字段：形状错误直接拒收（不静默忽略）。
    let unknown = serde_json::from_value::<SolveJobInputs>(json!({
        "group_curves": { "front": "e".repeat(64) },
        "target": "flat",
    }));
    assert!(unknown.is_err(), "unknown fields must be rejected");
}

// ---------------------------------------------------------------------------
// 10) 没有测量
// ---------------------------------------------------------------------------

#[test]
fn solving_without_a_measurement_is_rejected_and_touches_nothing() {
    let project = TempProject::new("no-measurement");
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let request = request("demo", curves(&[("front", &curve)]));

    let error = solve_project(project.path(), &request, &group).expect_err("no measurement");
    expect_code(&error, E_SOLVE_MEASUREMENT, STAGE_VALIDATE);
    assert!(error.message().contains("measure"), "{}", error);
    assert!(!project.path().join("analysis").exists());
    assert!(!project.path().join("plan").exists());
    assert!(!project.path().join("solution").exists());
}

#[test]
fn solve_job_steps_are_the_documented_pipeline() {
    use khaen_daemon::calibration::solve_job::SOLVE_JOB_STEPS;
    assert_eq!(
        SOLVE_JOB_STEPS,
        [
            STAGE_VALIDATE,
            STAGE_QUALITY_CHECK,
            STAGE_SOLVE_G,
            STAGE_COMPILE,
            STAGE_BUNDLE
        ]
    );
    // 拟合失败也用稳定码（不与目标曲线非法混淆）。
    assert_ne!(E_SOLVE_FIT, "E_TARGET_CURVE_INVALID");
    assert_eq!(flat_points().hz, 20.0);
}

// ===========================================================================
// 求解 job 接线（kind calibration_solve）——REST 创建 -> 轮询 -> 下载产物
//
// 这一段的 fixture 就是上面第 1 部分用的那套：合成采集 WAV（离线，不碰设备）+ 按组目标曲线；
// 差别只是把求解从"直接调 solve_project"换成"经 POST /api/calibration/jobs 排队给 JobManager"，
// 并额外写一份保存的 audio-profile.json（组由当前布局派生：daemon 与 REST 用同一判据）。
// ===========================================================================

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

// ---------------------------------------------------------------------------
// 1) 正常路径：validate -> solve_g -> bundle，solution/plan 可下载且 sha 对账
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_runs_the_pipeline_and_exposes_solution_and_plan() {
    let state = support::TempStateDir::new("solve-job-happy");
    let (layout, curve) = prepare_solve_project(state.path(), "demo");
    assert_eq!(layout, "2.0");
    let server = spawn_solve_daemon(&state).await;

    let created = create_solve_job(&server, &solve_body("demo", "front", &curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let body = wait_solve_terminal(&server, &job_id).await;
    let job = &body["job"];
    assert_eq!(job["status"], json!("succeeded"), "{body}");
    assert_eq!(job["kind"], json!("calibration_solve"));
    // 求解不报 PASS、不 apply、没有闭环 result。
    assert_eq!(job["verdict"], Value::Null, "{body}");
    assert_eq!(job["error"], Value::Null, "{body}");
    assert_eq!(job["result"], Value::Null, "{body}");
    assert_eq!(job["apply_state"], json!("not_applied"));
    // 步骤 = validate -> solve_g -> bundle，全部成功；不测量。
    assert_eq!(step_names(&body), ["validate", "solve_g", "bundle"]);
    for name in ["validate", "solve_g", "bundle"] {
        assert_eq!(
            step_status(&body, name).as_deref(),
            Some("succeeded"),
            "{body}"
        );
    }
    // solve_g 的产物 sha 是 solution.json 的（bundle 的是报告）。
    assert_eq!(
        job["steps"][1]["sha256"],
        json!(artifact_sha(&body, "solution.json").expect("solution artifact"))
    );

    // ---- 工程目录：solution + plan（唯一副本）----
    let project_dir = state.path().join("projects").join("demo");
    let bundle_dir = project_dir.join("solves").join(&job_id);
    let solution_bytes = fs::read(bundle_dir.join("solution/solution.json")).expect("solution");
    let plan_bytes = fs::read(bundle_dir.join("plan/plan.bin")).expect("plan");
    let solution: Value = serde_json::from_slice(&solution_bytes).expect("solution json");
    assert_eq!(solution["schema"], json!("khaen-calibration-solution/v1"));
    assert_eq!(solution["project"], json!("demo"));
    assert_eq!(solution["verdict"]["status"], json!("PREDICTED_ONLY"));
    assert_eq!(solution["verdict"]["applied"], json!(false));
    assert_eq!(solution["not_applied"], json!(true));
    assert_eq!(solution["plan"]["sha256"], json!(sha256_hex(&plan_bytes)));
    assert_eq!(solution["plan"]["path"], json!("plan/plan.bin"));
    assert_eq!(solution["plan"]["bytes"], json!(plan_bytes.len()));
    assert_eq!(solution["admission"]["accepted"], json!(true));
    assert_eq!(solution["targets"][0]["group"], json!("front"));
    assert_eq!(solution["targets"][0]["curve"], json!(curve));
    let plan = Plan::decode(&plan_bytes).expect("ABI v3 decode");
    assert_eq!(solution["plan"]["graph_id"], json!(plan.graph_id_hex()));

    // ---- 工程 manifest：solution/plan 行与磁盘逐字节相符 ----
    let manifest = fs::read_to_string(bundle_dir.join("manifest.sha256")).expect("manifest");
    let entries = verify_manifest(&bundle_dir);
    assert!(manifest.contains("plan/plan.bin"), "{manifest}");
    let find = |relative: &str| {
        entries
            .iter()
            .find(|(_, path)| path == relative)
            .map(|(sha256, _)| sha256.clone())
    };
    assert_eq!(find("plan/plan.bin"), Some(sha256_hex(&plan_bytes)));
    assert_eq!(
        find("solution/solution.json"),
        Some(sha256_hex(&solution_bytes))
    );
    // 旧工程的 manifest.sha256 只封存 plan+solution；M1-04 的冻结输入与快照由
    // job bundle 自己封存/校验（bundle manifest 与 snapshot.json 均在 solves/<job_id>/）。
    assert!(bundle_dir.join("snapshot.json").is_file());
    assert!(bundle_dir.join("manifest.json").is_file());

    // ---- job 目录：有 report.json，**没有**第二份 plan/solution ----
    let job_dir = state.path().join("calibration").join("jobs").join(&job_id);
    assert!(job_dir.join("report.json").is_file(), "job report");
    assert!(!job_dir.join("plan/plan.bin").exists(), "no plan copy");
    assert!(!job_dir.join("solution.json").exists(), "no solution copy");
    let job_manifest = read_json(&job_dir.join("artifacts.manifest.json"));
    assert_eq!(
        job_manifest["schema"],
        json!("khaen-calibration-artifacts/v1")
    );
    assert_eq!(job_manifest["kind"], json!("calibration_solve"));

    // ---- artifacts 列表：solution.json / plan.bin / report.json / manifest 都可下载 ----
    let names = artifact_names(&body);
    for expected in [
        "solution.json",
        "plan.bin",
        "report.json",
        "artifacts.manifest.json",
    ] {
        assert!(
            names.contains(&expected.to_string()),
            "missing {expected}: {names:?}"
        );
    }
    let solution_entry = body["job"]["artifacts"]
        .as_array()
        .expect("artifacts")
        .iter()
        .find(|artifact| artifact["name"] == json!("solution.json"))
        .cloned()
        .expect("solution artifact");
    assert_eq!(
        solution_entry["sha256"],
        json!(sha256_hex(&solution_bytes)),
        "{solution_entry}"
    );
    assert_eq!(solution_entry["bytes"], json!(solution_bytes.len()));
    assert_eq!(solution_entry["downloadable"], json!(true));

    // ---- REST 下载：字节就是工程目录那一份，header sha == 列表 sha == 工程 manifest 行 ----
    let response = download(&server, &job_id, "solution.json").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert_eq!(
        response.header("x-khaen-artifact-sha256"),
        Some(sha256_hex(&solution_bytes).as_str())
    );
    assert_eq!(response.body, solution_bytes);
    let response = download(&server, &job_id, "plan.bin").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert_eq!(
        response.header("x-khaen-artifact-sha256"),
        Some(sha256_hex(&plan_bytes).as_str())
    );
    assert_eq!(response.body, plan_bytes);

    // ---- report.json：job 侧证据，sha 与 solution/manifest 对账 ----
    let response = download(&server, &job_id, "report.json").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let report = response.json();
    assert_eq!(report["schema"], json!("khaen-calibration-solve-report/v1"));
    assert_eq!(report["job_id"], json!(job_id));
    assert_eq!(report["kind"], json!("calibration_solve"));
    assert_eq!(report["project"], json!("demo"));
    assert_eq!(
        report["solution"]["sha256"],
        json!(sha256_hex(&solution_bytes))
    );
    assert_eq!(report["plan"]["sha256"], json!(sha256_hex(&plan_bytes)));
    assert_eq!(report["plan"]["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(report["plan"]["channels"], json!(2));
    assert_eq!(
        report["manifest"]["sha256"],
        json!(sha256_hex(manifest.as_bytes()))
    );
    assert_eq!(report["channels"], json!([0, 1]));
    assert_eq!(report["admission"]["accepted"], json!(true));
    assert_eq!(report["verdict"]["status"], json!("PREDICTED_ONLY"));
    assert_eq!(report["applied"], json!(false));

    // ---- REST 详情：inputs_solve + solve 摘要 + reasons 明说不报 PASS、plan 在哪 ----
    assert_eq!(body["inputs_solve"]["project"], json!("demo"));
    assert_eq!(body["inputs_solve"]["group_curves"]["front"], json!(curve));
    assert_eq!(body["solve"]["project"], json!("demo"));
    assert_eq!(
        body["solve"]["plan"]["sha256"],
        json!(sha256_hex(&plan_bytes))
    );
    assert_eq!(body["solve"]["verdict"], json!("PREDICTED_ONLY"));
    assert_eq!(body["solve"]["applied"], json!(false));
    assert!(
        body["reasons"]["verdict"]
            .as_str()
            .unwrap_or("")
            .contains("PREDICTED_ONLY"),
        "{body}"
    );
    assert!(
        body["reasons"]["plan"]
            .as_str()
            .unwrap_or("")
            .contains("plan/plan.bin"),
        "{body}"
    );
    // apply 端点对该 kind 已接线——对账通过后把**工程目录**的方案交给控制面 prepare。
    // 本用例的 host_link 是 process 目标（daemon 进程内引擎 96 kHz/128/2），而求解产物按测量
    // 48 kHz 编译，控制面会如实拒绝格式不符（400 bad_request：sample_rate 不一致），
    // 而不是 daemon 假装成功、也不是过去的"本 kind 未接线"409。
    let response =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/apply"), "{}").await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    let control_error = response.json();
    assert_eq!(
        control_error["error"],
        json!("bad_request"),
        "{control_error}"
    );
    assert!(
        control_error["message"]
            .as_str()
            .unwrap_or("")
            .contains("sample_rate"),
        "the control plane must reject the 48 kHz plan against the 96 kHz test engine: {control_error}"
    );
    // 拒绝发生在控制面 prepare：job 的 apply 段仍是 not_applied（没有假的回执）。
    let refused = get_job(&server, &job_id).await;
    assert_eq!(refused["job"]["applied"], json!(false), "{refused}");
    assert_eq!(refused["job"]["apply_state"], json!("not_applied"));
}

// ---------------------------------------------------------------------------
// 1b) 预算输入：合法 60 ms 必须穿过 HTTP 白名单、回显、真实求解并以该限额编译
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_accepts_and_echoes_sixty_ms_budget_through_real_http() {
    let state = support::TempStateDir::new("solve-job-budget");
    prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let group = derivation();
    let layout = group.layout.clone().expect("layout");
    let curve = default_curve_group(&state.path().join("projects/demo"), "front", &layout);
    let mut body = solve_body("demo", "front", &curve);
    body["inputs"]["total_latency_budget_ms"] = json!(60.0);
    let created = create_solve_job(&server, &body).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let terminal = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(terminal["job"]["status"], json!("succeeded"), "{terminal}");
    assert_eq!(
        terminal["inputs_solve"]["total_latency_budget_ms"],
        json!(60.0)
    );
    let solution = download(&server, &job_id, "solution.json").await;
    assert_eq!(solution.status, 200, "{}", solution.body_text());
    let solution_json: Value = serde_json::from_slice(&solution.body).expect("solution json");
    assert_eq!(solution_json["plan"]["sample_rate_hz"], json!(48000));
    assert!(
        solution_json["admission"]["budget"]["latency_samples"]
            .as_u64()
            .is_some_and(|samples| samples <= 2_880),
        "60 ms at 48 kHz must bound the compiled solution: {solution_json}"
    );
    // 非法值：不能静默忽略，不能受理。
    for bad in [json!(-1.0), json!(0.0), json!("60")] {
        let mut invalid = solve_body("demo", "front", &curve);
        invalid["inputs"]["total_latency_budget_ms"] = bad.clone();
        let response = create_solve_job(&server, &invalid).await;
        assert_eq!(
            response.status,
            400,
            "bad budget {bad}: {}",
            response.body_text()
        );
        let error = response.json();
        assert!(
            error.to_string().contains("total_latency_budget_ms"),
            "bad budget {bad}: {error}"
        );
    }
    let mut absent = solve_body("demo", "front", &curve);
    absent["inputs"]["total_latency_budget_ms"] = Value::Null;
    let created = create_solve_job(&server, &absent).await;
    assert_eq!(
        created.status,
        202,
        "explicit null should stay compatible: {}",
        created.body_text()
    );
}
// ---------------------------------------------------------------------------
// 2) 缺曲线：求解器的稳定码透传（E_SOLVE_CURVE_MISSING）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_passes_a_missing_curve_code_through() {
    let state = support::TempStateDir::new("solve-job-curve");
    prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let absent = "a".repeat(64);
    let created = create_solve_job(&server, &solve_body("demo", "front", &absent)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let body = wait_solve_terminal(&server, &job_id).await;
    let job = &body["job"];
    assert_eq!(job["status"], json!("failed"), "{body}");
    assert_eq!(job["error"]["code"], json!("E_SOLVE_CURVE_MISSING"));
    let message = job["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains(&absent), "{message}");
    // 失败步骤如实标在 solve_g 上；bundle 没有跑。
    assert_eq!(step_status(&body, "validate").as_deref(), Some("succeeded"));
    assert_eq!(step_status(&body, "solve_g").as_deref(), Some("failed"));
    assert_eq!(step_status(&body, "bundle").as_deref(), Some("pending"));
    // 没有伪造产物（不落 solution/plan，也没有可下载的 solution.json）。
    let project_dir = state.path().join("projects").join("demo");
    assert!(!project_dir.join("plan/plan.bin").exists());
    assert!(!project_dir.join("solution/solution.json").exists());
    assert!(!artifact_names(&body).contains(&"solution.json".to_string()));
}

// ---------------------------------------------------------------------------
// 3) 组不存在：稳定码 E_SOLVE_GROUP_UNKNOWN（validate 就失败，不做无谓拟合）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_rejects_a_group_the_layout_does_not_derive() {
    let state = support::TempStateDir::new("solve-job-group");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    // 曲线本身合法（写在 front 上），但布局里没有 surround 组。
    let created = create_solve_job(&server, &solve_body("demo", "surround", &curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let body = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("failed"), "{body}");
    assert_eq!(body["job"]["error"]["code"], json!("E_SOLVE_GROUP_UNKNOWN"));
    let message = body["job"]["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("surround"), "{message}");
    assert_eq!(step_status(&body, "validate").as_deref(), Some("failed"));
    assert_eq!(step_status(&body, "solve_g").as_deref(), Some("pending"));
}

// ---------------------------------------------------------------------------
// 4) 质量门不过：稳定码 E_SOLVE_QUALITY（不拿坏数据硬算）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_passes_a_failing_quality_gate_through() {
    let state = support::TempStateDir::new("solve-job-quality");
    let curve = prepare_quality_failing_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let created = create_solve_job(&server, &solve_body("demo", "all", &curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let body = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("failed"), "{body}");
    assert_eq!(body["job"]["error"]["code"], json!("E_SOLVE_QUALITY"));
    let message = body["job"]["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("quality_check") || message.contains("headroom"),
        "{message}"
    );
    // M2-02：质量不足的错误不只给检查项，还列出真实测到的 channels 与位置来源；
    // 这个旧单点夹具没有 position_id/label，必须如实说没有，不能编造位置。
    assert!(message.contains("measured channels {0}"), "{message}");
    assert!(
        message.contains(
            "positions [no position_id/position_label on the measured IRs (legacy single-point)]"
        ),
        "{message}"
    );
    assert_eq!(step_status(&body, "solve_g").as_deref(), Some("failed"));
    let project_dir = state.path().join("projects").join("demo");
    assert!(!project_dir.join("plan/plan.bin").exists());
    assert!(!project_dir.join("solution/solution.json").exists());
}

// ---------------------------------------------------------------------------
// 5) 准入不过：稳定码 E_SOLVE_ADMISSION（方案宽 33 lane > 默认上限 32）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_passes_an_admission_rejection_through() {
    let state = support::TempStateDir::new("solve-job-admission");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let mut body_value = solve_body("demo", "front", &curve);
    // 33 条 lane 超过 host 准入默认的 max_lanes（32）：方案结构合法但预算不过。
    body_value["inputs"]["channels"] = json!(33);
    let created = create_solve_job(&server, &body_value).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let body = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("failed"), "{body}");
    assert_eq!(body["job"]["error"]["code"], json!("E_SOLVE_ADMISSION"));
    let message = body["job"]["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("lanes"), "{message}");
    let project_dir = state.path().join("projects").join("demo");
    assert!(!project_dir.join("plan/plan.bin").exists());
    assert!(!project_dir.join("solution/solution.json").exists());
}

// ---------------------------------------------------------------------------
// 6) 创建期形状校验：400 + 具体字段，且不排队假 job
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_creation_validates_inputs_without_queueing() {
    let state = support::TempStateDir::new("solve-job-shape");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;

    // 缺 group_curves：求解没有目标，必须拒收（字段指向 inputs.group_curves）。
    let response = create_solve_job(
        &server,
        &json!({ "kind": "calibration_solve", "inputs": { "project": "demo" } }),
    )
    .await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.group_curves")
    );
    // 坏曲线 id。
    let response = create_solve_job(&server, &solve_body("demo", "front", "not-a-curve-id")).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.group_curves.front")
    );
    // 未知 inputs 字段：400（不静默忽略）。
    let mut unknown = solve_body("demo", "front", &curve);
    unknown["inputs"]["target"] = json!("flat");
    let response = create_solve_job(&server, &unknown).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.target")
    );
    // 坏块长（不是 ABI 支持的块长）。
    let mut bad_block = solve_body("demo", "front", &curve);
    bad_block["inputs"]["block_size"] = json!(100);
    let response = create_solve_job(&server, &bad_block).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.block_size")
    );
    // 四次失败都没有排队 job。
    let response = support::request(&server, "GET", JOBS).await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["jobs"].as_array().map(Vec::len), Some(0));
}

// ---------------------------------------------------------------------------
// 7) 幂等：同输入两遍，工程里的 solution/plan 逐字节相同（sha 也对得上）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_is_idempotent_for_the_same_inputs() {
    let state = support::TempStateDir::new("solve-job-idempotent");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let project_dir = state.path().join("projects").join("demo");

    let mut shas = Vec::new();
    let mut canonical_solutions: Vec<Vec<u8>> = Vec::new();
    for _ in 0..2 {
        let body = solve_body("demo", "front", &curve);
        let mut created = create_solve_job(&server, &body).await;
        // 终态 job 先出现在 job 列表、manager 快照随后才清掉 active：CI 慢机上第二次创建
        // 可能短暂拿到 409 switch_busy。这里等它收敛（不是放宽“同时两个 job”的约束）。
        for _ in 0..20 {
            if created.status == 202 {
                break;
            }
            if created.status != 409 || created.json()["error"]["code"] != json!("switch_busy") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            created = create_solve_job(&server, &body).await;
        }
        assert_eq!(created.status, 202, "{}", created.body_text());
        let job_id = created.json()["job_id"]
            .as_str()
            .expect("job_id")
            .to_string();
        let body = wait_solve_terminal(&server, &job_id).await;
        assert_eq!(body["job"]["status"], json!("succeeded"), "{body}");
        let bundle_dir = project_dir.join("solves").join(&job_id);
        let solution_bytes = fs::read(bundle_dir.join("solution/solution.json")).expect("solution");
        let plan_bytes = fs::read(bundle_dir.join("plan/plan.bin")).expect("plan");
        let mut canonical: Value = serde_json::from_slice(&solution_bytes).expect("solution json");
        canonical
            .as_object_mut()
            .expect("solution object")
            .remove("job_id");
        canonical
            .as_object_mut()
            .expect("solution object")
            .remove("snapshot_sha256");
        canonical_solutions.push(serde_json::to_vec(&canonical).expect("canonical solution bytes"));
        shas.push((sha256_hex(&solution_bytes), sha256_hex(&plan_bytes)));
        // 每个 job 自己登记的产物 sha 必须与磁盘一致（两个 job 因此登记同一对 sha）。
        assert_eq!(
            artifact_sha(&body, "solution.json"),
            Some(shas.last().expect("sha").0.clone())
        );
        assert_eq!(
            artifact_sha(&body, "plan.bin"),
            Some(shas.last().expect("sha").1.clone())
        );
        // 下载到的字节也逐字节一致（不是"重新生成一份看起来一样的东西"）。
        let response = download(&server, &job_id, "plan.bin").await;
        assert_eq!(response.status, 200, "{}", response.body_text());
        assert_eq!(response.body, plan_bytes);
    }
    assert_eq!(
        shas[0].1, shas[1].1,
        "same inputs must solve byte-identically for the raw plan"
    );
    assert_eq!(
        canonical_solutions[0], canonical_solutions[1],
        "the solved content must be identical; only per-job identity fields may differ"
    );
}

// ===========================================================================
// 第 4 步"应用"——求解 job 的 apply 走**既有**两阶段控制面（prepare -> commit）
//
// 这一段的 fixture 与上面相同（合成测量 + 按组曲线）；差别只是 apply 的 host_link.target
// 指向**假 rt-host 控制通道**（support::host_link_fake::FakeTransport）：
// - 不连设备、不出声：prepare/commit 只是内存里的脚本化回执；
// - 也不碰 daemon 进程内引擎：apply 的 plan 是 48 kHz 求解产物，进程内引擎是 96 kHz，
//   按目标路由到假控制通道正好避开格式差异，同时验证"按 host_link.target 路由"这条契约。
//
// 覆盖：
// 1. 正常 apply：prepare 下发的是**工程目录**的 plan（sha 与磁盘一致）-> commit 生效 ->
//    GET 详情 applied:true + 应用时刻/回执；
// 2. plan 被改一个字节 -> 409 E_SOLVE_PLAN_MISMATCH（details 带期望/实际 sha256 与字节数），
//    控制面**一次都没收到** prepare，job 的 apply.error 留痕；
// 3. solution 与工程 manifest 不一致 -> 同一个稳定码；
// 4. 重复 apply 幂等：第二次 409 apply_already_applied + 既有回执，不再下发控制面；
// 5. prepare 成功但 commit 失败 -> job 状态如实（仍 not_applied，没有假的 applied_at）；
// 6. 未求解（失败）的 job apply -> 既有 job_not_succeeded（码不变）；
// 7. plan 文件不见了 -> 既有 plan_unavailable（"没有方案"与"方案对不上账"不混码）。
// ===========================================================================

use khaen_daemon::host_link::HostLink;

/// 起一个注入生产校准后端 + 假 rt-host 控制通道的 daemon（apply 按目标转发到假传输）。
async fn spawn_solve_apply_daemon(
    state: &support::TempStateDir,
    transport: std::sync::Arc<support::host_link_fake::FakeTransport>,
) -> support::TestServer {
    let backend = JobManagerCalibration::new(state.path()).expect("calibration backend");
    let link: std::sync::Arc<HostLink> = support::injected_link(transport);
    let mut server =
        support::spawn_at_with_service_and_link(state.path(), std::sync::Arc::new(backend), link)
            .await;
    server.sign_in().await;
    server
}

fn apply_path(job_id: &str) -> String {
    format!("{JOBS}/{job_id}/apply")
}

async fn apply_prepare(server: &support::TestServer, job_id: &str) -> support::HttpResponse {
    support::request_json(
        server,
        "POST",
        &apply_path(job_id),
        r#"{"stage":"prepare"}"#,
    )
    .await
}

async fn apply_commit(
    server: &support::TestServer,
    job_id: &str,
    engine_token: &str,
) -> support::HttpResponse {
    let body = json!({ "stage": "commit", "engine_token": engine_token }).to_string();
    support::request_json(server, "POST", &apply_path(job_id), &body).await
}

async fn apply_single_shot(server: &support::TestServer, job_id: &str) -> support::HttpResponse {
    support::request_json(server, "POST", &apply_path(job_id), "{}").await
}

/// 跑一个求解 job 到 succeeded，返回 job id。
async fn run_solve_job(server: &support::TestServer, curve: &str) -> String {
    let created = create_solve_job(server, &solve_body("demo", "front", curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let body = wait_solve_terminal(server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("succeeded"), "{body}");
    job_id
}

/// 工程目录里 plan/plan.bin 的磁盘 sha256（apply 必须下发的就是这一份字节）。
fn project_plan_sha(state: &support::TempStateDir, project: &str) -> String {
    let solves = state.path().join("projects").join(project).join("solves");
    let latest = fs::read_dir(&solves)
        .expect("solves dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .max()
        .expect("at least one solve bundle");
    let path = solves.join(latest).join("plan/plan.bin");
    sha256_hex(&fs::read(&path).expect("bundle plan"))
}

fn forwarded_ops(transport: &support::host_link_fake::FakeTransport) -> Vec<String> {
    transport
        .calls()
        .iter()
        .map(|call| call["op"].as_str().unwrap_or("<no op>").to_string())
        .collect()
}

fn assert_error_code(body: &Value, expected: &str) {
    assert_eq!(
        body["error"]["code"],
        json!(expected),
        "unexpected error body: {body}"
    );
    assert!(
        body["error"]["details"].is_object(),
        "error.details must be an object: {body}"
    );
}

// ---------------------------------------------------------------------------
// 1) 正常路径：prepare 下发工程方案 -> commit -> GET 详情带 applied/回执
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_prepare_commit_applies_the_project_plan() {
    let state = support::TempStateDir::new("solve-apply-happy");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let plan_sha = project_plan_sha(&state, "demo");

    // ---- prepare：只生成控制面草稿，job 仍未应用 ----
    let response = apply_prepare(&server, &job_id).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let prepare = response.json();
    assert_eq!(prepare["ok"], json!(true), "{prepare}");
    assert_eq!(prepare["stage"], json!("prepare"));
    assert_eq!(prepare["job_id"].as_str(), Some(job_id.as_str()));
    assert_eq!(prepare["plan_sha256"].as_str(), Some(plan_sha.as_str()));
    assert_eq!(
        prepare["previous_version"],
        Value::Null,
        "假控制通道没有运行版本: {prepare}"
    );
    let token = prepare["engine_token"]
        .as_str()
        .expect("engine_token")
        .to_string();
    let before_commit = get_job(&server, &job_id).await;
    assert_eq!(before_commit["job"]["apply_state"], json!("not_applied"));
    assert_eq!(before_commit["job"]["applied"], json!(false));

    // 转发出去的就是工程目录那一份方案（不是 job 目录里的副本，那不存在）。
    let calls = transport.calls();
    let plan_call = calls
        .iter()
        .find(|call| call["op"] == json!("prepare"))
        .expect("prepare must be forwarded to the control channel");
    let forwarded_path = plan_call["plan_path"]
        .as_str()
        .expect("plan_path")
        .replace('\\', "/");
    assert!(
        forwarded_path.ends_with(&format!("projects/demo/solves/{job_id}/plan/plan.bin")),
        "prepare must hand over the immutable job-bundle plan, got {forwarded_path}"
    );
    assert_eq!(plan_call["plan_sha256"].as_str(), Some(plan_sha.as_str()));

    // ---- commit：块边界生效 + 回写 job 回执 ----
    let response = apply_commit(&server, &job_id, &token).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let commit = response.json();
    assert_eq!(commit["stage"], json!("commit"), "{commit}");
    assert_eq!(commit["applied"], json!(true), "{commit}");
    assert_eq!(commit["sha256"].as_str(), Some(plan_sha.as_str()));
    assert_eq!(commit["applied_version"], json!(2));
    assert_eq!(commit["job"]["apply_state"], json!("applied"), "{commit}");
    assert_eq!(commit["job"]["applied"], json!(true), "{commit}");

    // ---- GET /jobs/{id}：applied:true + 应用时刻/回执都能看到 ----
    let detail = get_job(&server, &job_id).await;
    let job = &detail["job"];
    assert_eq!(job["applied"], json!(true), "{detail}");
    assert_eq!(job["apply_state"], json!("applied"));
    assert_eq!(job["apply"]["state"], json!("applied"));
    assert_eq!(job["apply"]["applied_version"], json!(2));
    assert_eq!(
        job["apply"]["plan_sha256"].as_str(),
        Some(plan_sha.as_str())
    );
    let applied_at = job["apply"]["applied_at"]
        .as_str()
        .expect("applied_at must be recorded");
    assert!(applied_at.ends_with('Z'), "applied_at: {applied_at}");
    assert_eq!(job["apply"]["error"], Value::Null, "{detail}");
    // 求解摘要里的 applied 也必须如实（此前恒 false）。
    assert_eq!(detail["solve"]["applied"], json!(true), "{detail}");
    // 控制面按目标路由：只出现 prepare/commit。
    let ops = forwarded_ops(&transport);
    assert!(ops.contains(&"prepare".to_string()), "{ops:?}");
    assert!(ops.contains(&"commit".to_string()), "{ops:?}");
}

// ---------------------------------------------------------------------------
// 2) plan 被改一个字节：结构化失败，且控制面一次都没收到 prepare
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_rejects_a_plan_tampered_after_the_solve() {
    let state = support::TempStateDir::new("solve-apply-tampered");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let plan_sha = project_plan_sha(&state, "demo");

    // 求解之后改一个字节（不改长度）：只有重算 sha256 才抓得到。
    let plan_path = state
        .path()
        .join("projects/demo/solves")
        .join(&job_id)
        .join("plan/plan.bin");
    let mut bytes = fs::read(&plan_path).expect("plan");
    let index = bytes.len() / 3;
    bytes[index] ^= 0x01;
    fs::write(&plan_path, &bytes).expect("tamper plan");
    let tampered_sha = sha256_hex(&bytes);
    assert_ne!(tampered_sha, plan_sha);

    for prepare_only in [true, false] {
        let response = if prepare_only {
            apply_prepare(&server, &job_id).await
        } else {
            apply_single_shot(&server, &job_id).await
        };
        assert_eq!(response.status, 409, "{}", response.body_text());
        let body = response.json();
        assert_error_code(&body, "E_SOLVE_PLAN_MISMATCH");
        // 新 bundle 由 manifest 一次性逐项重算，不再走旧的四步分散错误码；
        // 但两段 sha256 都保留在明确错误里，仍证明捕获了“仅改一字节不改长度”。
        assert_eq!(
            body["error"]["details"]["step"],
            json!("bundle_manifest"),
            "{body}"
        );
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains(&plan_sha), "{message}");
        assert!(message.contains(&tampered_sha), "{message}");
    }
    // 控制面一次都没收到 prepare/commit：对账失败连草稿都不发。
    let ops = forwarded_ops(&transport);
    assert!(
        !ops.iter().any(|op| op == "prepare" || op == "commit"),
        "a mismatched plan must never be handed to the control plane: {ops:?}"
    );
    // 失败码可从 GET 详情看到（job 执行状态仍是 succeeded，apply 段如实失败）。
    let detail = get_job(&server, &job_id).await;
    let job = &detail["job"];
    assert_eq!(job["status"], json!("succeeded"));
    assert_eq!(job["applied"], json!(false));
    assert_eq!(job["apply_state"], json!("not_applied"));
    assert_eq!(
        job["apply"]["error"]["code"],
        json!("E_SOLVE_PLAN_MISMATCH"),
        "{detail}"
    );
    assert_eq!(job["apply"]["applied_at"], Value::Null);
}

// ---------------------------------------------------------------------------
// 3) solution 与工程 manifest 不一致 -> 同一个稳定码
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_rejects_solution_that_disagrees_with_the_manifest() {
    let state = support::TempStateDir::new("solve-apply-manifest");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 只改 solution.json（工程文件），不动 manifest：两边对不上账。
    let solution_path = state
        .path()
        .join("projects/demo/solves")
        .join(&job_id)
        .join("solution/solution.json");
    let mut bytes = fs::read(&solution_path).expect("solution");
    bytes.push(b'\n');
    fs::write(&solution_path, &bytes).expect("rewrite solution");
    let actual_solution_sha = sha256_hex(&bytes);

    let response = apply_prepare(&server, &job_id).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_error_code(&body, "E_SOLVE_PLAN_MISMATCH");
    let _actual_solution_sha = actual_solution_sha;
    assert_eq!(
        body["error"]["details"]["step"],
        json!("bundle_manifest"),
        "{body}"
    );
    assert!(
        body["error"]["message"].as_str().is_some_and(
            |message| message.contains("solution.json") && message.contains("manifest")
        ),
        "{body}"
    );
    let ops = forwarded_ops(&transport);
    assert!(
        !ops.iter().any(|op| op == "prepare"),
        "a project that does not reconcile must not reach the control plane: {ops:?}"
    );
}

// ---------------------------------------------------------------------------
// 4) 重复 apply：幂等（409 + 既有回执，不再下发控制面）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_is_idempotent_after_the_commit() {
    let state = support::TempStateDir::new("solve-apply-idempotent");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let plan_sha = project_plan_sha(&state, "demo");

    // 旧单发语义先应用一次。
    let response = apply_single_shot(&server, &job_id).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let applied = response.json();
    assert_eq!(applied["applied"], json!(true), "{applied}");
    assert_eq!(applied["job"]["job"]["apply_state"], json!("applied"));
    let prepares_after_first = forwarded_ops(&transport)
        .iter()
        .filter(|op| *op == "prepare")
        .count();
    assert_eq!(prepares_after_first, 1, "首次 apply 只下发一次 prepare");

    // 第二次 apply：不重复下发，返回 409 + 既有回执。
    let response = apply_single_shot(&server, &job_id).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_error_code(&body, "apply_already_applied");
    assert_eq!(
        body["error"]["details"]["receipt"]["applied_version"],
        json!(2),
        "{body}"
    );
    assert_eq!(
        body["error"]["details"]["receipt"]["plan_sha256"].as_str(),
        Some(plan_sha.as_str()),
        "{body}"
    );
    assert!(
        body["error"]["details"]["receipt"]["applied_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')),
        "既有回执必须带应用时刻: {body}"
    );
    let prepares_after_second = forwarded_ops(&transport)
        .iter()
        .filter(|op| *op == "prepare")
        .count();
    assert_eq!(
        prepares_after_second, prepares_after_first,
        "重复 apply 不得再次下发 prepare"
    );
    // 状态仍然是已应用、回执没被覆盖。
    let detail = get_job(&server, &job_id).await;
    assert_eq!(detail["job"]["applied"], json!(true));
    assert_eq!(
        detail["job"]["apply"]["plan_sha256"].as_str(),
        Some(plan_sha.as_str())
    );
}

// ---------------------------------------------------------------------------
// 5) prepare 成功但 commit 失败：状态如实（仍 not_applied，没有假的 applied_at）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_commit_failure_leaves_the_job_not_applied() {
    let state = support::TempStateDir::new("solve-apply-commit-fail");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 脚本化：status 正常、prepare 成功、commit 被控制面拒绝。
    transport.push_reply(json!({ "ok": true, "actual_version": Value::Null }));
    transport.push_reply(json!({
        "ok": true,
        "engine_token": "apply-token-1",
        "planned_version": 1,
        "graph_id": "graph-fake",
    }));
    transport.push_error_reply("commit_rejected", "the control plane refused the commit");

    let response = apply_prepare(&server, &job_id).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let token = response.json()["engine_token"]
        .as_str()
        .expect("engine_token")
        .to_string();
    assert_eq!(token, "apply-token-1");

    let response = apply_commit(&server, &job_id, &token).await;
    assert_eq!(
        response.status,
        500,
        "the control channel rejection must be forwarded as-is: {}",
        response.body_text()
    );
    assert_eq!(
        response.json()["error"],
        json!("commit_rejected"),
        "{}",
        response.body_text()
    );

    // 状态如实：job 执行成功，但 apply 段仍是 not_applied、没有版本/时刻。
    let detail = get_job(&server, &job_id).await;
    let job = &detail["job"];
    assert_eq!(job["status"], json!("succeeded"));
    assert_eq!(job["applied"], json!(false), "{detail}");
    assert_eq!(job["apply_state"], json!("not_applied"));
    assert_eq!(job["applied_version"], Value::Null);
    assert_eq!(job["apply"]["applied_at"], Value::Null);
    assert_eq!(job["apply"]["plan_sha256"], Value::Null);
    // NOTE：控制面拒绝的码在本次 POST 的响应体里（上面的 commit_rejected），不进 job.apply.error
    // ——那一栏只记 daemon 侧对账失败（稳定码）。这里断言它没被伪造成"已应用"。
    // staged apply commit 被拒后引擎仍握着 apply 草稿，必须 best-effort abort（token 已消费）。
    assert_eq!(
        transport.op_count("abort"),
        1,
        "staged apply commit 被拒后必须 best-effort abort 已签发的 apply 草稿"
    );
    // 同一个 token 已消费：再 commit 是既有的 409 engine_token_invalid。
    let response = apply_commit(&server, &job_id, &token).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    assert_error_code(&response.json(), "engine_token_invalid");
}

// legacy raw apply 的 commit 失败也必须 best-effort abort 已签发的 apply 草稿，
// 不把 job 标成 applied、不吞控制面原始码；随后直接重试必须成功（无需重启/重新求解）。
#[tokio::test(flavor = "current_thread")]
async fn legacy_apply_commit_failure_aborts_prepared_draft_and_allows_retry() {
    let state = support::TempStateDir::new("solve-legacy-apply-commit-fail");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 单发 legacy apply：status、prepare 成功，commit 被控制面拒绝。
    transport.push_reply(json!({ "ok": true, "actual_version": Value::Null }));
    transport.push_reply(json!({
        "ok": true,
        "engine_token": "apply-token-legacy-1",
        "planned_version": 1,
        "graph_id": "graph-fake",
    }));
    transport.push_error_reply("commit_rejected", "the control plane refused the commit");
    let failed = apply_single_shot(&server, &job_id).await;
    assert_eq!(
        failed.status,
        500,
        "the control channel rejection must be forwarded as-is: {}",
        failed.body_text()
    );
    assert_eq!(
        failed.json()["error"],
        json!("commit_rejected"),
        "{}",
        failed.body_text()
    );
    assert_eq!(
        transport.op_count("abort"),
        1,
        "legacy apply commit 被拒后必须 best-effort abort 已签发的 apply 草稿"
    );

    // job 仍如实为 not_applied，没有假回执/假应用时刻。
    let detail = get_job(&server, &job_id).await;
    let job = &detail["job"];
    assert_eq!(job["status"], json!("succeeded"), "{detail}");
    assert_eq!(job["applied"], json!(false), "{detail}");
    assert_eq!(job["apply_state"], json!("not_applied"), "{detail}");
    assert_eq!(job["applied_version"], Value::Null, "{detail}");
    assert_eq!(job["apply"]["applied_at"], Value::Null, "{detail}");
    assert_eq!(job["apply"]["plan_sha256"], Value::Null, "{detail}");

    // 不重启、不重新求解：默认假传输应答，直接重试单发 apply 必须 200 且回读 applied。
    let retried = apply_single_shot(&server, &job_id).await;
    assert_eq!(retried.status, 200, "{}", retried.body_text());
    let applied = retried.json();
    assert_eq!(applied["applied"], json!(true), "{applied}");
    assert_eq!(
        applied["job"]["job"]["apply_state"],
        json!("applied"),
        "{applied}"
    );
    assert_eq!(
        transport.op_count("prepare"),
        2,
        "首次 apply 一次 prepare，重试再一次 prepare"
    );
    let detail = get_job(&server, &job_id).await;
    assert_eq!(detail["job"]["applied"], json!(true), "{detail}");
    assert_eq!(detail["job"]["apply_state"], json!("applied"), "{detail}");
    assert_eq!(detail["job"]["applied_version"], json!(2), "{detail}");
}

// ---------------------------------------------------------------------------
// 6) 未求解（失败）的 job：apply 仍返回既有 job_not_succeeded（码不变）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_on_an_unsolved_job_keeps_the_existing_error_code() {
    let state = support::TempStateDir::new("solve-apply-unsolved");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;

    // 工程不存在：validate 阶段失败（E_SOLVE_PROJECT），job 是 failed。
    let created = create_solve_job(&server, &solve_body("missing-project", "front", &curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let body = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("failed"), "{body}");
    assert_eq!(
        body["job"]["error"]["code"],
        json!("E_SOLVE_PROJECT"),
        "{body}"
    );

    let response = apply_prepare(&server, &job_id).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let error = response.json();
    assert_error_code(&error, "job_not_succeeded");
    assert_eq!(
        error["error"]["details"]["state"],
        json!("failed"),
        "{error}"
    );
    let ops = forwarded_ops(&transport);
    assert!(
        !ops.iter().any(|op| op == "prepare"),
        "a failed job has no plan to hand over: {ops:?}"
    );
}

// ---------------------------------------------------------------------------
// 7) plan 文件不见了：既有 plan_unavailable（与"对不上账"不混码）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_apply_missing_plan_file_keeps_plan_unavailable() {
    let state = support::TempStateDir::new("solve-apply-no-plan");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let transport = support::host_link_fake::FakeTransport::new();
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    fs::remove_file(
        state
            .path()
            .join("projects/demo/solves")
            .join(&job_id)
            .join("plan/plan.bin"),
    )
    .expect("remove plan");

    let response = apply_prepare(&server, &job_id).await;
    assert_eq!(response.status, 409, "{}", response.body_text());
    let body = response.json();
    assert_error_code(&body, "plan_unavailable");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(message.contains("plan.bin"), "{message}");
    let detail = get_job(&server, &job_id).await;
    assert_eq!(
        detail["job"]["apply"]["error"]["code"],
        json!("plan_unavailable"),
        "{detail}"
    );
    assert_eq!(detail["job"]["applied"], json!(false));
}

// ---------------------------------------------------------------------------
// 8) 可选 inputs.fir -> ABI v4 plan + solution.fir_lanes -> artifact
// ---------------------------------------------------------------------------

fn post_fir_request() -> khaen_daemon::calibration::solve_job::SolveFirInputs {
    khaen_daemon::calibration::solve_job::SolveFirInputs {
        taps: 1024,
        band_hz: [500.0, 8000.0],
        latency_samples: 240,
        lanes: vec![0, 1],
        smoothing_oct: Some(0.333),
        eval_smoothing_oct: Some(0.333),
        boost_db: None,
        cut_db: None,
        phase_policy: None,
        band_cap: None,
        // Loose gate for this synthetic 240-sample delta fixture: this test is about
        // wiring/serialization/compile, not about the quality thresholds (the real
        // IR gate replay is post_fir::tests::replay_project_irs_through_gate_match_the_measured_gate_table).
        limits: Some([100.0, 1000.0, 100.0]),
    }
}

#[test]
fn solve_with_explicit_fir_writes_abi_v4_plan_and_solution_carries_fir_lanes() {
    let project = TempProject::new("fir");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let mut request = request("demo", curves(&[("front", &curve)]));
    request.fir = Some(post_fir_request());

    let solved = solve_project(project.path(), &request, &group).expect("FIR solve");
    let solution = &solved.solution;
    assert_eq!(
        solution["plan"]["schema"],
        json!("khaen-plan/v4"),
        "{solution}"
    );
    assert_eq!(solution["plan"]["channels"], json!(2));
    assert_eq!(solution["plan"]["post_fir"]["lanes"], json!(2));
    assert_eq!(solution["fir"]["in_plan"], json!(true), "{solution}");
    assert_eq!(solution["fir"]["schema"], json!("khaen-t403-solve-fir/v1"));
    let outcomes = solution["fir"]["outcomes"].as_array().expect("outcomes");
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    let applied: Vec<u64> = solution["fir"]["applied_lanes"]
        .as_array()
        .expect("applied")
        .iter()
        .map(|value| value.as_u64().expect("lane"))
        .collect();
    assert!(
        !applied.is_empty(),
        "at least one lane must produce FIR with the loose test gate: {outcomes:?}"
    );
    let plan = Plan::decode(&solved.plan_bytes).expect("v4 plan decodes");
    assert_eq!(
        khaen_core::plan::Plan::decode(&solved.plan_bytes)
            .expect("abi")
            .graph_id_hex(),
        solved.plan_graph_id
    );
    let post_fir = plan.post_fir.as_ref().expect("post_fir present");
    assert_eq!(post_fir.lanes, 2);
    assert_eq!(post_fir.latency_samples, 240);
    assert_eq!(post_fir.entries.len(), 2);
    let step = solution["fir_lanes"].as_object().expect("fir_lanes");
    assert_eq!(
        step["schema"],
        json!(khaen_daemon::model::calibration::FIR_LANES_SCHEMA)
    );
    let entries = step["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2);
    for (lane, entry) in post_fir.entries.iter().enumerate() {
        assert_eq!(entry.lane as usize, lane);
        assert!(
            entry.peak_index() >= 240,
            "lane {lane} peaks at {}",
            entry.peak_index()
        );
        let value = &entries[lane];
        assert_eq!(value["lane"], json!(lane as u64));
        assert_eq!(value["phase_family"], json!(entry.phase_family));
        assert_eq!(
            value["coeff_sha256"],
            json!(khaen_daemon::model::calibration::fir_coeffs_sha256(
                &entry.coeffs
            ))
        );
        let json_coeffs: Vec<f32> = value["coeffs"]
            .as_array()
            .expect("coeffs")
            .iter()
            .map(|c| c.as_f64().expect("number") as f32)
            .collect();
        assert_eq!(
            json_coeffs, entry.coeffs,
            "lane {lane} plan vs solution coeffs"
        );
    }
    // Same input twice -> byte-identical solution and plan (fir_lanes is deterministic).
    let again = solve_project(project.path(), &request, &group).expect("FIR solve again");
    assert_eq!(again.plan_bytes, solved.plan_bytes);
    assert_eq!(again.solution_sha256, solved.solution_sha256);
    assert_eq!(again.plan_sha256, solved.plan_sha256);

    // solution -> artifact carries fir_lanes; the assembled artifact parses with the apply parser.
    use khaen_daemon::calibration::model_artifact::{artifact_from_solution, ArtifactContext};
    use khaen_daemon::model::calibration::CalibrationArtifact;
    let context = ArtifactContext {
        config_fingerprint: "fnv1a64:0000000000000000".to_string(),
        sample_rate: RATE,
        lanes: 2,
        session_id: "cal-measured-replay-solve".to_string(),
    };
    let artifact = artifact_from_solution(
        &fs::read(&solved.solution_path).expect("solution bytes"),
        &context,
        Some("demo"),
    )
    .expect("artifact from FIR solution");
    let parsed = CalibrationArtifact::parse(&artifact.bytes).expect("artifact parses");
    let artifact_fir = parsed
        .fir_lanes
        .as_ref()
        .expect("artifact fir_lanes present");
    assert_eq!(artifact_fir.lanes, post_fir.lanes);
    assert_eq!(artifact_fir.latency_samples, post_fir.latency_samples);
    assert_eq!(artifact_fir.entries.len(), post_fir.entries.len());
    for (left, right) in artifact_fir.entries.iter().zip(post_fir.entries.iter()) {
        assert_eq!(left.lane, right.lane);
        assert_eq!(left.phase_family, right.phase_family);
        assert_eq!(left.coeffs, right.coeffs);
    }
    // The solution is user-editable: a corrupted fir_lanes payload is rejected by
    // artifact_from_solution before any artifact bytes are returned (fail-closed).
    let mut tampered: Value =
        serde_json::from_slice(&fs::read(&solved.solution_path).expect("solution bytes"))
            .expect("solution json");
    tampered["fir_lanes"]["entries"][0]["coeff_sha256"] = json!("00");
    let tampered_bytes = serde_json::to_vec(&tampered).expect("tampered bytes");
    let error = artifact_from_solution(&tampered_bytes, &context, Some("demo"))
        .expect_err("bad fir_lanes must be rejected");
    assert_eq!(error.kind(), "invalid_fir_lanes", "{}", error.message());
    assert!(
        error.message().contains("coeff_sha256"),
        "{}",
        error.message()
    );
}

#[test]
fn solve_with_fir_rejects_an_unmeasured_lane_and_touches_no_artifacts() {
    let project = TempProject::new("fir-bad-lane");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let mut request = request("demo", curves(&[("front", &curve)]));
    request.channels = Some(4); // lanes 0/1 are measured; lane 3 exists in the plan but has no IR
    let mut fir = post_fir_request();
    fir.lanes = vec![0, 3];
    request.fir = Some(fir);
    let error = solve_project(project.path(), &request, &group).expect_err("unmeasured FIR lane");
    expect_code(
        &error,
        khaen_daemon::calibration::solve_job::E_SOLVE_FIR,
        STAGE_SOLVE_G,
    );
    assert!(error.message().contains("no measured IR"), "{}", error);
    assert!(!project.path().join("solution/solution.json").exists());
    assert!(!project.path().join("plan/plan.bin").exists());
}

#[test]
fn solve_input_validation_covers_fir_shape() {
    use khaen_daemon::calibration::solve_job::{validate_solve_inputs, SolveFirInputs};
    let base = || SolveJobInputs {
        project: None,
        group_curves: curves(&[("front", &"c".repeat(64))]),
        stimulus: None,
        block_size: None,
        channels: None,
        fir: Some(post_fir_request()),
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
    };
    validate_solve_inputs(&base()).expect("the test FIR request is valid");
    let mut empty = base();
    empty.fir.as_mut().unwrap().lanes.clear();
    let (field, reason) = validate_solve_inputs(&empty).expect_err("empty fir.lanes");
    assert_eq!(field, "inputs.fir");
    assert!(reason.contains("at least one"), "{reason}");
    let mut duplicate = base();
    duplicate.fir.as_mut().unwrap().lanes = vec![1, 1];
    let (_, reason) = validate_solve_inputs(&duplicate).expect_err("duplicate fir.lanes");
    assert!(reason.contains("more than once"), "{reason}");
    let mut huge = base();
    huge.fir.as_mut().unwrap().taps = 4097;
    let (_, reason) = validate_solve_inputs(&huge).expect_err("taps over ABI limit");
    assert!(reason.contains("fir.taps"), "{reason}");
    let mut late = base();
    late.fir.as_mut().unwrap().latency_samples = 4096;
    let (_, reason) = validate_solve_inputs(&late).expect_err("D too large for delta@D");
    assert!(reason.contains("latency_samples"), "{reason}");
    let mut bad_band = base();
    bad_band.fir.as_mut().unwrap().band_hz = [8000.0, 500.0];
    let (_, reason) = validate_solve_inputs(&bad_band).expect_err("inverted band");
    assert!(reason.contains("band"), "{reason}");
    let mut budget_without_frac = base();
    budget_without_frac.fir.as_mut().unwrap().phase_policy =
        Some(khaen_daemon::calibration::solve_job::SolveFirPhaseInput {
            mode: "budget".into(),
            frac: None,
            frac_lo: None,
        });
    let (_, reason) = validate_solve_inputs(&budget_without_frac).expect_err("budget without frac");
    assert!(reason.contains("requires frac"), "{reason}");
    let mut zero_with_frac = base();
    zero_with_frac.fir.as_mut().unwrap().phase_policy =
        Some(khaen_daemon::calibration::solve_job::SolveFirPhaseInput {
            mode: "zero".into(),
            frac: Some(0.5),
            frac_lo: None,
        });
    let (_, reason) = validate_solve_inputs(&zero_with_frac).expect_err("zero with frac");
    assert!(reason.contains("takes no frac"), "{reason}");
    let mut wrong_rate = base();
    wrong_rate.stimulus = Some(khaen_daemon::calibration::solve_job::StimulusInput {
        sample_rate_hz: Some(96_000),
        ..Default::default()
    });
    let (_, reason) =
        validate_solve_inputs(&wrong_rate).expect_err("post-FIR only supports 48 kHz");
    assert!(
        reason.contains("48000") || reason.contains("48"),
        "{reason}"
    );
    // Unknown fields inside fir are rejected by serde (deny_unknown_fields), not silently ignored.
    let unknown = json!({
        "group_curves": { "front": "c".repeat(64) },
        "fir": { "taps": 1024, "band_hz": [500.0, 8000.0], "latency_samples": 240, "lanes": [0], "surprise": true }
    });
    assert!(serde_json::from_value::<SolveJobInputs>(unknown).is_err());
    // The public type is nameable from the test (guards against accidental removal).
    let _typed: Option<SolveFirInputs> = base().fir;
}

#[tokio::test(flavor = "current_thread")]
async fn solve_job_accepts_optional_fir_inputs_and_writes_a_v4_plan() {
    let state = support::TempStateDir::new("solve-job-fir");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;
    let mut body = solve_body("demo", "front", &curve);
    body["inputs"]["fir"] = json!(post_fir_request());
    let created = create_solve_job(&server, &body).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let created = created.json();
    let job_id = created["job_id"].as_str().expect("job_id").to_string();
    let detail = wait_solve_terminal(&server, &job_id).await;
    let job = &detail["job"];
    assert_eq!(job["status"], json!("succeeded"), "{detail}");
    assert_eq!(
        detail["inputs_solve"]["fir"]["taps"],
        json!(1024),
        "{detail}"
    );
    assert_eq!(
        detail["inputs_solve"]["fir"]["lanes"],
        json!([0, 1]),
        "{detail}"
    );
    assert_eq!(job["error"], Value::Null, "{detail}");
    let bundle_dir = state.path().join("projects/demo/solves").join(&job_id);
    let plan_bytes = fs::read(bundle_dir.join("plan/plan.bin")).expect("plan bytes");
    let solution: Value = serde_json::from_slice(
        &fs::read(bundle_dir.join("solution/solution.json")).expect("solution"),
    )
    .expect("solution json");
    assert_eq!(
        solution["plan"]["schema"],
        json!("khaen-plan/v4"),
        "{solution}"
    );
    assert_eq!(solution["fir_lanes"]["schema"], json!("khaen-fir-lanes/v1"));
    assert_eq!(solution["inputs"]["fir"]["lanes"], json!([0, 1]));
    assert!(
        solution["fir"]["applied_lanes"]
            .as_array()
            .expect("applied")
            .iter()
            .any(|lane| lane == &json!(0)),
        "{solution}"
    );
    let plan = Plan::decode(&plan_bytes).expect("v4 plan decodes");
    let post_fir = plan.post_fir.as_ref().expect("post_fir present");
    assert_eq!(post_fir.lanes, 2);
    assert_eq!(post_fir.latency_samples, 240);
    assert_eq!(post_fir.entries.len(), 2);
    assert_eq!(solution["plan"]["graph_id"], json!(plan.graph_id_hex()));
    // Job report / bundle also accepted the v4 plan (the job reached succeeded, not failed).
    assert_eq!(
        step_status(&detail, "bundle").as_deref(),
        Some("succeeded"),
        "{detail}"
    );
}

// ---------------------------------------------------------------------------
// 9) 真实 full-1215-1004 工程 + 真实 model.json：显式 inputs.fir 走完整 solve
// ---------------------------------------------------------------------------

/// Real-data replay (default ignored): set KHAEN_MEASURED_REPLAY_PROJECT to a *writable copy* of the
/// full-1215-1004 project (measurement/ + analysis/ + targets/ + solution/ + plan/ +
/// manifest.sha256) and KHAEN_MEASURED_REPLAY_STATE to a directory containing the matching 22-lane
/// model.json. Optional KHAEN_MEASURED_REPLAY_OUT writes the solved artifact + a summary JSON there.
#[test]
#[ignore = "real-data full-1215-1004 solve: set KHAEN_MEASURED_REPLAY_PROJECT (writable copy) and KHAEN_MEASURED_REPLAY_STATE (model.json dir)"]
fn real_full_1215_1004_solve_with_explicit_fir_writes_v4_and_gate_table() {
    use khaen_daemon::calibration::model_artifact::{artifact_from_solution, ArtifactContext};
    use khaen_daemon::calibration::solve_job::{
        resolve_stimulus, runtime_plan_channels, settle_plan_channels, solve_project_with_stimulus,
        SolveFirInputs,
    };
    use khaen_daemon::calibration::targets::groups_from_state_dir;
    use khaen_daemon::model::calibration::{
        live_config_fingerprint, resolve_post_fir_artifact, CalibrationArtifact,
    };
    use khaen_daemon::model::ModelStore;

    let project_dir = PathBuf::from(
        std::env::var("KHAEN_MEASURED_REPLAY_PROJECT")
            .expect("set KHAEN_MEASURED_REPLAY_PROJECT to a writable project copy"),
    );
    let state_dir = PathBuf::from(
        std::env::var("KHAEN_MEASURED_REPLAY_STATE")
            .expect("set KHAEN_MEASURED_REPLAY_STATE to the model.json directory"),
    );
    let project = "full-1215-1004";
    let before_solution_bytes =
        fs::read(project_dir.join("solution/solution.json")).expect("read original solution");
    let before_solution_sha256 = sha256_hex(&before_solution_bytes);
    let before_solution: Value =
        serde_json::from_slice(&before_solution_bytes).expect("original solution json");
    let mut group_curves = BTreeMap::new();
    for target in before_solution["targets"].as_array().expect("targets") {
        group_curves.insert(
            target["group"].as_str().expect("group").to_string(),
            target["curve"].as_str().expect("curve").to_string(),
        );
    }
    assert_eq!(group_curves.len(), 4, "{group_curves:?}");
    let derivation = groups_from_state_dir(&state_dir);
    assert_eq!(
        derivation.layout.as_deref(),
        Some("4.1.2"),
        "{derivation:?}"
    );
    let inputs = SolveJobInputs {
        project: Some(project.to_string()),
        group_curves,
        stimulus: None,
        block_size: Some(128),
        channels: None,
        fir: Some(SolveFirInputs {
            taps: 2048,
            band_hz: [500.0, 16_000.0],
            latency_samples: 480,
            // main channels 0..5 are designed; sub (lane7) and unmeasured lanes stay delta@D.
            lanes: vec![0, 1, 2, 3, 4, 5],
            smoothing_oct: Some(0.333),
            eval_smoothing_oct: Some(0.333),
            boost_db: None,
            cut_db: None,
            phase_policy: None,
            band_cap: None,
            limits: None,
        }),
        total_latency_budget_ms: None,
        runtime_stage_delays_ms: None,
        runtime_stage_delays_origin: None,
    };
    let request = resolve_solve_request(&inputs, project).expect("resolve real solve request");
    let request =
        settle_plan_channels(request, runtime_plan_channels(&state_dir)).expect("settle channels");
    assert_eq!(request.channels, Some(22));
    let stimulus = resolve_stimulus(inputs.stimulus.as_ref(), &project_dir);
    assert_eq!(stimulus.spec.sample_rate_hz, 48_000);
    let solved = solve_project_with_stimulus(&project_dir, &request, &derivation, &stimulus)
        .expect("the real full-1215-1004 project solves with explicit per-lane post-FIR");
    let solution = &solved.solution;
    assert_eq!(
        solution["plan"]["schema"],
        json!("khaen-plan/v4"),
        "{}",
        solution["verdict"]
    );
    assert_eq!(solution["plan"]["channels"], json!(22));
    assert_eq!(solution["plan"]["block_size"], json!(128));
    assert_eq!(solution["plan"]["post_fir"]["lanes"], json!(22));
    assert_eq!(solution["plan"]["post_fir"]["latency_samples"], json!(480));
    let fir = &solution["fir"];
    let applied: Vec<u64> = fir["applied_lanes"]
        .as_array()
        .expect("applied")
        .iter()
        .map(|v| v.as_u64().expect("lane"))
        .collect();
    assert_eq!(
        applied,
        vec![0, 2, 5],
        "real gate table (1/3 oct 500-16k D=480, limits 1/5/0.5): {fir}"
    );
    let fallback: Vec<u64> = fir["fallback_lanes"]
        .as_array()
        .expect("fallback")
        .iter()
        .map(|v| v.as_u64().expect("lane"))
        .collect();
    assert_eq!(fallback, vec![1, 3, 4], "{fir}");
    assert_eq!(fir["requested_lanes"], json!([0, 1, 2, 3, 4, 5]));
    let outcomes = fir["outcomes"].as_array().expect("outcomes");
    assert_eq!(outcomes.len(), 6);
    for outcome in outcomes {
        let lane = outcome["lane"].as_u64().expect("lane");
        let want = if [0u64, 2, 5].contains(&lane) {
            "applied"
        } else {
            "fallback_gate"
        };
        assert_eq!(outcome["status"], json!(want), "lane {lane}: {outcome}");
        if want == "applied" {
            assert_eq!(outcome["coeffs_len"], json!(2048), "lane {lane}");
            assert_eq!(outcome["accepted"], json!(true), "lane {lane}");
            assert_eq!(outcome["passed"], json!(true), "lane {lane}");
        } else {
            assert_eq!(outcome["accepted"], json!(false), "lane {lane}");
            assert!(
                outcome["failures"]
                    .as_array()
                    .map(|a| !a.is_empty())
                    .unwrap_or(false),
                "lane {lane}"
            );
        }
    }
    let delta: Vec<u64> = fir["delta_lanes"]
        .as_array()
        .expect("delta")
        .iter()
        .map(|v| v.as_u64().expect("lane"))
        .collect();
    assert_eq!(delta.len(), 19, "22 lanes minus 3 applied: {delta:?}");
    assert!(delta.contains(&1) && delta.contains(&3) && delta.contains(&4) && delta.contains(&7));

    let plan = Plan::decode(&solved.plan_bytes).expect("real v4 plan decodes");
    assert_eq!(solution["plan"]["graph_id"], json!(plan.graph_id_hex()));
    assert_eq!(
        solution["plan"]["sha256"],
        json!(sha256_hex(&solved.plan_bytes))
    );
    let post_fir = plan.post_fir.as_ref().expect("post_fir present");
    assert_eq!(post_fir.lanes, 22);
    assert_eq!(post_fir.latency_samples, 480);
    assert_eq!(post_fir.entries.len(), 22);
    for entry in &post_fir.entries {
        assert_eq!(entry.peak_index(), 480, "lane {} peak", entry.lane);
        if [0u16, 2, 5].contains(&entry.lane) {
            assert_eq!(
                entry.coeffs.len(),
                2048,
                "lane {} designed taps",
                entry.lane
            );
            assert_eq!(entry.phase_family, 0, "zero policy");
        } else {
            assert_eq!(entry.coeffs.len(), 481, "lane {} delta taps", entry.lane);
            assert_eq!(entry.coeffs[480], 1.0, "lane {} delta at D", entry.lane);
        }
    }
    let solution_fir_lanes = solution["fir_lanes"]
        .as_object()
        .expect("solution.fir_lanes");
    assert_eq!(solution_fir_lanes["schema"], json!("khaen-fir-lanes/v1"));
    assert_eq!(
        solution_fir_lanes["entries"].as_array().map(Vec::len),
        Some(22)
    );
    assert_eq!(solution["admission"]["accepted"], json!(true));
    assert_eq!(
        solution["admission"]["budget"]["latency_samples"],
        json!(480)
    );

    // artifact_from_solution against the matching real 22-lane model context.
    let snapshot = ModelStore::new(&state_dir).snapshot();
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    let lanes = snapshot.model.dac_channels;
    assert_eq!(lanes, 22);
    let fingerprint = live_config_fingerprint(&snapshot.model);
    let context = ArtifactContext {
        config_fingerprint: fingerprint,
        sample_rate: stimulus.spec.sample_rate_hz,
        lanes,
        session_id: "cal-measured-replay-full-1215-1004".to_string(),
    };
    let solved_solution_bytes = fs::read(&solved.solution_path).expect("solved solution bytes");
    let artifact = artifact_from_solution(&solved_solution_bytes, &context, Some(project))
        .expect("solution with fir_lanes converts to a calibration artifact");
    let parsed = CalibrationArtifact::parse(&artifact.bytes).expect("assembled artifact parses");
    assert_eq!(
        parsed.modal_eq.channels.len(),
        7,
        "7 solved PEQ channels preserved"
    );
    let artifact_fir = parsed.fir_lanes.as_ref().expect("artifact fir_lanes");
    assert_eq!(artifact_fir.lanes, 22);
    assert_eq!(artifact_fir.latency_samples, 480);
    assert_eq!(artifact_fir.entries.len(), 22);
    for (left, right) in artifact_fir.entries.iter().zip(post_fir.entries.iter()) {
        assert_eq!(left.lane, right.lane);
        assert_eq!(left.phase_family, right.phase_family);
        assert_eq!(
            left.coeffs, right.coeffs,
            "lane {} artifact vs plan coeffs",
            left.lane
        );
    }
    let resolved = resolve_post_fir_artifact(&parsed, &snapshot.model, lanes, Some(48_000))
        .expect("artifact FIR resolves against the real model fingerprint");
    assert_eq!(resolved.entries.len(), 22);

    if let Ok(out) = std::env::var("KHAEN_MEASURED_REPLAY_OUT") {
        let out_dir = PathBuf::from(out);
        fs::create_dir_all(&out_dir).expect("create out dir");
        fs::write(out_dir.join("apply-plan-with-fir.json"), &artifact.bytes)
            .expect("write artifact");
        let summary = json!({
            "schema": "khaen-measured-replay-solve-summary/v1",
            "project": project,
            "source_solution_sha256_before": before_solution_sha256,
            "plan": {
                "schema": solution["plan"]["schema"],
                "sha256": solved.plan_sha256,
                "graph_id": solved.plan_graph_id,
                "bytes": solved.plan_bytes.len(),
                "channels": solution["plan"]["channels"],
                "block_size": solution["plan"]["block_size"],
            },
            "solution": {
                "sha256": solved.solution_sha256,
                "bytes": fs::metadata(&solved.solution_path).expect("meta").len(),
                "verdict": solution["verdict"]["status"],
            },
            "fir": fir,
            "fir_lanes_schema": solution["fir_lanes"]["schema"],
            "admission": solution["admission"],
            "artifact": {
                "sha256": artifact.artifact_sha256(),
                "bytes": artifact.bytes.len(),
                "modal_eq_channels": parsed.modal_eq.channels.len(),
                "fir_lanes": 22,
                "config_fingerprint": parsed.config_fingerprint,
                "sample_rate": parsed.sample_rate,
            },
            "manifest_sha256": solved.manifest_sha256,
            "model_fingerprint": live_config_fingerprint(&snapshot.model),
            "note": "PREDICTED_ONLY: solve/artifact only, nothing applied to a device; real full-1215-1004 project copy + real 22-lane model.json"
        });
        fs::write(
            out_dir.join("real_solve_summary.json"),
            serde_json::to_vec_pretty(&summary).expect("summary json"),
        )
        .expect("write summary");
    }
}

// ===========================================================================
// 合并 apply（POST /api/model/calibration）后的回滚
// ===========================================================================

/// 与假 rt-host 的 channels_status 相符的 4 路 DAC 模型（内容 4 路 / 稳定 id）。
fn merged_rollback_model() -> Value {
    json!({
        "schema": "khaen-model/v1",
        "version": 3,
        "dac_channels": 4,
        "content_id_scheme": "stable-v2",
        "content_channels": [
            { "id": "s:bus/0", "label": "L", "stream_id": "bus", "channel_in_stream": 0 },
            { "id": "s:bus/1", "label": "R", "stream_id": "bus", "channel_in_stream": 1 },
            { "id": "s:bus/2", "label": "C", "stream_id": "bus", "channel_in_stream": 2 },
            { "id": "s:bus/3", "label": "LFE", "stream_id": "bus", "channel_in_stream": 3 }
        ],
        "channels": [
            { "id": "motu:0", "sink_id": "motu", "index": 0, "role": "L", "name": "front-left", "design": { "hpf_hz": 80.0, "hpf_type": "LR4", "lpf_hz": 0.0, "lpf_type": "LR4" } },
            { "id": "motu:1", "sink_id": "motu", "index": 1, "role": "R", "name": "front-right", "design": { "hpf_hz": 80.0, "hpf_type": "LR4", "lpf_hz": 0.0, "lpf_type": "LR4" } },
            { "id": "motu:2", "sink_id": "motu", "index": 2, "role": "C", "name": "center", "design": { "hpf_hz": 80.0, "hpf_type": "LR4", "lpf_hz": 0.0, "lpf_type": "LR4" } },
            { "id": "motu:3", "sink_id": "motu", "index": 3, "role": "Sub", "name": "sub", "design": { "hpf_hz": 0.0, "hpf_type": "LR4", "lpf_hz": 120.0, "lpf_type": "LR4" } }
        ],
        "cells": [
            { "in_channel": "s:bus/0", "out_channel": "motu:0", "gain_db": 0.0, "connected": true },
            { "in_channel": "s:bus/1", "out_channel": "motu:1", "gain_db": 0.0, "connected": true },
            { "in_channel": "s:bus/2", "out_channel": "motu:2", "gain_db": 0.0, "connected": true },
            { "in_channel": "s:bus/3", "out_channel": "motu:3", "gain_db": -6.0, "connected": true }
        ]
    })
}

fn merged_rollback_channels_status() -> Value {
    let mut document = support::host_link_fake::channels_status_document();
    document["current"]["content_channels"] = json!(4);
    document["current"]["channels"] = json!(4);
    document["current"]["aes67_channels"] = json!(4);
    document
}

#[tokio::test(flavor = "current_thread")]
async fn merged_apply_then_rollback_restores_the_previous_model_and_artifact() {
    let state = support::TempStateDir::new("solve-merged-rollback");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 合并 apply：真实 daemon 路由 + 真实 model 写入（只假 rt-host 传输）。
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let merged_body = merged.json();
    assert_eq!(merged_body["mode"], json!("merged"), "{merged_body}");
    assert_eq!(merged_body["model_written"], json!(true), "{merged_body}");
    let model_after: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("model after"))
            .expect("model after json");
    assert_eq!(model_after["version"], json!(4), "{model_after}");
    // M2-03：求解只分配 front 的实测通道 0/1；模型里的 channel 2/3（C/Sub）未处理，
    // 合并 apply 必须原样保留它们已有模型定义/校正（hpf/lpf 等），不得静默清掉。
    let seeded_model: Value = serde_json::from_slice(&seeded).expect("seeded model json");
    assert!(seeded_model["channels"][2]["design"].is_object());
    for index in [2_usize, 3] {
        let before = &seeded_model["channels"][index];
        let after = &model_after["channels"][index];
        // normalize 会补默认字段，所以逐字段核对原模型身份与既有 HPF/LPF 校正未被改写。
        for key in ["id", "sink_id", "index", "role", "name"] {
            assert_eq!(
                after[key], before[key],
                "unprocessed channel {index} key {key}: {model_after}"
            );
        }
        for key in ["hpf_hz", "hpf_type", "lpf_hz", "lpf_type"] {
            assert_eq!(
                after["design"][key], before["design"][key],
                "unprocessed channel {index} design.{key} must keep its model correction: {model_after}"
            );
        }
        assert_eq!(after["design"]["mode"], json!("iir"), "{model_after}");
    }
    assert!(state.path().join("calibration/apply-plan.json").exists());
    // 合并不回写 job.apply_state，raw 排障入口保持可用。
    let before_rollback = get_job(&server, &job_id).await;
    assert_eq!(before_rollback["job"]["apply_state"], json!("not_applied"));

    // 回滚：真实 daemon 必须能撤销刚完成的合并 apply，恢复 model 与校准产物。
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rollback.status,
        200,
        "rollback after merged apply failed: {}",
        rollback.body_text()
    );
    let body = rollback.json();
    assert_eq!(body["rolled_back"], json!(true), "{body}");
    assert_eq!(body["restored_version"], json!(7), "{body}");
    // legacy rollback 响应沿用 raw rollback 的 job 包装：{"schema", "job": {...}}。
    assert_eq!(
        body["job"]["job"]["apply_state"],
        json!("rolled_back"),
        "{body}"
    );
    assert_eq!(body["job"]["job"]["applied"], json!(false), "{body}");

    let restored = fs::read(state.path().join("model.json")).expect("model restored to disk");
    let restored_model: Value = serde_json::from_slice(&restored).expect("restored model json");
    assert_eq!(restored_model["version"], json!(3), "{restored_model}");
    let before_model: Value = serde_json::from_slice(&seeded).expect("seeded json");
    assert_eq!(
        restored_model, before_model,
        "model must be restored to the pre-merged snapshot"
    );
    assert!(
        !state.path().join("calibration/apply-plan.json").exists(),
        "the pre-merged state had no calibration artifact; rollback must remove the merged one"
    );

    // 回滚后的 job 状态来自真实回执，不再允许再次回滚。
    let after = get_job(&server, &job_id).await;
    assert_eq!(after["job"]["apply_state"], json!("rolled_back"), "{after}");
    assert_eq!(after["job"]["applied"], json!(false), "{after}");
}

#[tokio::test(flavor = "current_thread")]
async fn merged_rollback_is_refused_when_the_model_changed_after_merged_apply() {
    let state = support::TempStateDir::new("solve-merged-rollback-stale");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(merged.status, 200, "{}", merged.body_text());
    let model_after = fs::read(state.path().join("model.json")).expect("model after");
    let artifact_after =
        fs::read(state.path().join("calibration/apply-plan.json")).expect("artifact after");

    // 合并之后用户又改了模型（版本 4 → 5）：旧快照不能覆盖这个新模型。
    let mut changed: Value = serde_json::from_slice(&model_after).expect("model json");
    changed["version"] = json!(5);
    let changed_bytes = serde_json::to_vec_pretty(&changed).expect("changed json");
    fs::write(state.path().join("model.json"), &changed_bytes).expect("write changed model");
    assert_eq!(server.state.model().reload().model.version, 5);

    let blocked =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(blocked.status, 409, "{}", blocked.body_text());
    assert_eq!(
        blocked.json()["error"]["code"],
        json!("rollback_unavailable")
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model still there"),
        changed_bytes,
        "stale snapshot must not overwrite the changed model"
    );
    assert_eq!(
        fs::read(state.path().join("calibration/apply-plan.json")).expect("artifact still there"),
        artifact_after,
        "stale snapshot must not overwrite the changed artifact"
    );

    // 把模型放回合并后的版本：快照未被破坏，此时回滚应成功并恢复 seed。
    fs::write(state.path().join("model.json"), &model_after).expect("restore merged model");
    assert_eq!(server.state.model().reload().model.version, 4);
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(rollback.status, 200, "{}", rollback.body_text());
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("restored model"),
        seeded,
        "rollback after restoring the merged model must restore the pre-merged bytes"
    );
    assert!(!state.path().join("calibration/apply-plan.json").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn merged_rollback_restores_a_preexisting_calibration_artifact() {
    let state = support::TempStateDir::new("solve-merged-rollback-artifact");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 第一次合并产生一份真实 artifact A。把它留下并把手动模型复原为 seed（版本 3），
    // 模拟“合并前已有一份校准产物”的现场。
    let first = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(first.status, 200, "{}", first.body_text());
    let existing_artifact =
        fs::read(state.path().join("calibration/apply-plan.json")).expect("first merged artifact");
    assert!(!existing_artifact.is_empty());
    fs::write(state.path().join("model.json"), &seeded).expect("reset model");
    assert_eq!(server.state.model().reload().model.version, 3);

    // 带着已有 artifact A 再次合并：成功后应保存 A，回滚时恢复 A 的原始字节。
    let second = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(second.status, 200, "{}", second.body_text());
    let merged_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("merged model"))
            .expect("merged model json");
    assert_eq!(
        merged_model["version"],
        json!(4),
        "sanity: merged apply writes version 4"
    );

    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(rollback.status, 200, "{}", rollback.body_text());
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("restored model"),
        seeded,
        "model bytes restored to the pre-merged snapshot"
    );
    assert_eq!(
        fs::read(state.path().join("calibration/apply-plan.json")).expect("restored artifact"),
        existing_artifact,
        "pre-existing artifact bytes restored exactly"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn staged_merged_rollback_prepare_is_side_effect_free_and_commit_restores_previous_state() {
    let state = support::TempStateDir::new("solve-merged-rollback-staged");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(
            &fs::read(state.path().join("model.json")).expect("model after")
        )
        .expect("model after json")["version"],
        json!(4)
    );
    assert!(state.path().join("calibration/apply-plan.json").exists());

    // staged prepare 只签发控制面草稿，不得提前改 model/产物，也不得回写 job。
    let prepare = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "prepare" }).to_string(),
    )
    .await;
    assert_eq!(
        prepare.status,
        200,
        "staged prepare failed: {}",
        prepare.body_text()
    );
    let pbody = prepare.json();
    assert_eq!(pbody["stage"], json!("prepare"), "{pbody}");
    assert_eq!(pbody["target_version"], json!(7), "{pbody}");
    assert_eq!(pbody["merged_rollback"], json!(true), "{pbody}");
    let token = pbody["engine_token"]
        .as_str()
        .expect("staged rollback prepare must return engine_token")
        .to_string();
    let after_prepare: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after prepare"),
    )
    .expect("model after prepare json");
    assert_eq!(
        after_prepare["version"],
        json!(4),
        "prepare must not restore the model yet: {after_prepare}"
    );
    assert!(
        state.path().join("calibration/apply-plan.json").exists(),
        "prepare must not remove the artifact yet"
    );
    assert_eq!(
        get_job(&server, &job_id).await["job"]["apply_state"],
        json!("not_applied")
    );

    let commit = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "commit", "engine_token": token }).to_string(),
    )
    .await;
    assert_eq!(
        commit.status,
        200,
        "staged commit failed: {}",
        commit.body_text()
    );
    let body = commit.json();
    assert_eq!(body["stage"], json!("commit"), "{body}");
    assert_eq!(body["rolled_back"], json!(true), "{body}");
    assert_eq!(body["restored_version"], json!(7), "{body}");
    assert_eq!(body["job"]["apply_state"], json!("rolled_back"), "{body}");
    assert_eq!(body["job"]["applied"], json!(false), "{body}");
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model restored"),
        seeded,
        "staged rollback must restore the exact pre-merge model.json bytes"
    );
    assert!(
        !state.path().join("calibration/apply-plan.json").exists(),
        "staged rollback must remove the merged artifact when none existed before"
    );
    assert!(
        !state
            .path()
            .join(format!("calibration/merged-rollback/{job_id}"))
            .exists(),
        "successful staged rollback must discard its snapshot"
    );
    let after = get_job(&server, &job_id).await;
    assert_eq!(after["job"]["apply_state"], json!("rolled_back"), "{after}");
    assert_eq!(after["job"]["applied"], json!(false), "{after}");
}

#[tokio::test(flavor = "current_thread")]
async fn raw_apply_after_merged_apply_discards_merged_snapshot_and_raw_rollback_stays_raw() {
    let state = support::TempStateDir::new("solve-merged-then-raw");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let snapshot_dir = state
        .path()
        .join(format!("calibration/merged-rollback/{job_id}"));
    assert!(state.path().join("calibration/apply-plan.json").exists());
    assert!(
        snapshot_dir.exists(),
        "merged apply should leave a rollback snapshot"
    );

    // 合并之后 raw apply 仍可用；raw 提交成功后不能再被旧 merged 快照回滚。
    let raw_apply =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/apply"), "{}").await;
    assert_eq!(
        raw_apply.status,
        200,
        "raw apply after merged apply failed: {}",
        raw_apply.body_text()
    );
    let raw_body = raw_apply.json();
    assert_eq!(
        raw_body["job"]["job"]["apply_state"],
        json!("applied"),
        "{raw_body}"
    );
    assert_eq!(raw_body["applied"], json!(true), "{raw_body}");
    assert!(
        !snapshot_dir.exists(),
        "raw apply success must discard the stale merged snapshot"
    );
    let model_after_raw: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after raw apply"),
    )
    .expect("model after raw apply json");
    assert_eq!(
        model_after_raw["version"],
        json!(4),
        "raw apply does not edit model.json: {model_after_raw}"
    );
    assert!(state.path().join("calibration/apply-plan.json").exists());

    // raw rollback 只切回控制面版本，不恢复 model/产物（那是 merged rollback 的职责）。
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rollback.status,
        200,
        "raw rollback failed: {}",
        rollback.body_text()
    );
    let rollback_body = rollback.json();
    assert_eq!(rollback_body["rolled_back"], json!(true), "{rollback_body}");
    assert_eq!(
        rollback_body["restored_version"],
        json!(7),
        "{rollback_body}"
    );
    assert_eq!(
        rollback_body["job"]["job"]["apply_state"],
        json!("rolled_back"),
        "{rollback_body}"
    );
    let model_after_rollback: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after raw rollback"),
    )
    .expect("model after raw rollback json");
    assert_eq!(
        model_after_rollback["version"],
        json!(4),
        "{model_after_rollback}"
    );
    assert!(state.path().join("calibration/apply-plan.json").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn staged_merged_rollback_commit_refuses_a_missing_snapshot_without_changing_state() {
    let state = support::TempStateDir::new("solve-merged-rollback-stale");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let prepare = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "prepare" }).to_string(),
    )
    .await;
    assert_eq!(
        prepare.status,
        200,
        "staged prepare failed: {}",
        prepare.body_text()
    );
    let token = prepare.json()["engine_token"]
        .as_str()
        .expect("engine_token")
        .to_string();
    // 模拟快照在 prepare 与 commit 之间丢失/失效：commit 必须拒绝，不能只切引擎或改模型。
    let snapshot_dir = state
        .path()
        .join(format!("calibration/merged-rollback/{job_id}"));
    fs::remove_dir_all(&snapshot_dir).expect("remove snapshot for stale test");
    let commit = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "commit", "engine_token": token }).to_string(),
    )
    .await;
    assert_eq!(
        commit.status,
        409,
        "stale staged commit must be refused: {}",
        commit.body_text()
    );
    let body = commit.json();
    assert_eq!(
        body["error"]["code"],
        json!("rollback_unavailable"),
        "{body}"
    );
    let model_after: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after refused commit"),
    )
    .expect("model json");
    assert_eq!(
        model_after["version"],
        json!(4),
        "refused commit must leave model untouched: {model_after}"
    );
    assert!(state.path().join("calibration/apply-plan.json").exists());
    assert_eq!(
        get_job(&server, &job_id).await["job"]["apply_state"],
        json!("not_applied")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_merged_rollback_commit_failure_restores_merged_state_and_allows_retry() {
    let state = support::TempStateDir::new("solve-merged-rollback-legacy-commit-fail");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let merged_model_bytes = fs::read(state.path().join("model.json")).expect("merged model");
    let merged_model: Value =
        serde_json::from_slice(&merged_model_bytes).expect("merged model json");
    let merged_artifact = fs::read(state.path().join("calibration/apply-plan.json"))
        .expect("merged calibration artifact");
    let snapshot_dir = state
        .path()
        .join(format!("calibration/merged-rollback/{job_id}"));
    assert!(snapshot_dir.join("record.json").exists());

    // rollback prepare 成功，但控制面 commit 拒绝：不能留下“引擎旧、模型新”的半回滚。
    transport.push_reply(json!({
        "ok": true,
        "rolled_back_to": 7,
        "engine_token": "0011223344556677",
        "planned_version": 8,
        "graph_id": "graph-8",
    }));
    transport.push_error_reply("commit_rejected", "the control plane refused the commit");
    let failed =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        failed.status,
        500,
        "commit rejection must be forwarded: {}",
        failed.body_text()
    );
    assert_eq!(
        failed.json()["error"],
        json!("commit_rejected"),
        "{}",
        failed.body_text()
    );
    assert_eq!(
        forwarded_ops(&transport)
            .iter()
            .filter(|op| op.as_str() == "abort")
            .count(),
        1,
        "a rejected merged legacy rollback commit must best-effort abort the draft",
    );
    let after_failure_model: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after failure"),
    )
    .expect("model json");
    assert_eq!(
        after_failure_model, merged_model,
        "failed rollback must restore the merged model; got {after_failure_model}"
    );
    assert_eq!(
        fs::read(state.path().join("calibration/apply-plan.json")).expect("artifact after failure"),
        merged_artifact,
        "failed rollback must restore the merged calibration artifact byte-for-byte"
    );
    assert!(
        snapshot_dir.join("record.json").exists(),
        "a failed commit must keep the merged rollback snapshot for retry"
    );
    let job_after_failure = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_failure["job"]["apply_state"],
        json!("not_applied"),
        "{job_after_failure}"
    );
    assert_eq!(
        job_after_failure["job"]["applied"],
        json!(false),
        "{job_after_failure}"
    );

    // 同一 job 再试一次（默认控制面应答成功）：恢复合并前的模型/产物，并记录 rolled_back。
    let retried =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(retried.status, 200, "retry failed: {}", retried.body_text());
    let retried_body = retried.json();
    assert_eq!(retried_body["rolled_back"], json!(true), "{retried_body}");
    assert_eq!(retried_body["restored_version"], json!(7), "{retried_body}");
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("restored model"),
        seeded,
        "retry must restore the pre-merged model bytes"
    );
    assert!(
        !state.path().join("calibration/apply-plan.json").exists(),
        "retry must remove the merged artifact that did not exist before merged apply"
    );
    assert!(
        !snapshot_dir.exists(),
        "successful retry must consume the snapshot"
    );
    let job_after_retry = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_retry["job"]["apply_state"],
        json!("rolled_back"),
        "{job_after_retry}"
    );
    assert_eq!(
        job_after_retry["job"]["applied"],
        json!(false),
        "{job_after_retry}"
    );
}

// 多个 merged apply 并发到达时必须串行成独立层。
// 没有串行化时，两个请求都会读到同一份旧 model/version，谁最后写盘谁覆盖谁；
// 两个都报 200 但 model 只多 1 个版本/只含一层，并且回滚顺序与快照记录对不上。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_applies_serialize_into_two_independent_rollback_layers() {
    let state = support::TempStateDir::new("solve-merged-rollback-concurrent");
    let (_layout_a, curve_a) = prepare_solve_project(state.path(), "demo");
    let (layout_b, _default_curve_b) = prepare_solve_project(state.path(), "demo-b");
    let project_b_dir = state.path().join("projects/demo-b");
    let index_b_path = project_b_dir.join("measurement/measurement.json");
    let mut index_b: Value =
        serde_json::from_slice(&fs::read(&index_b_path).expect("index B json"))
            .expect("measurement index must be JSON");
    index_b["project"] = json!("demo-b");
    fs::write(
        &index_b_path,
        serde_json::to_vec_pretty(&index_b).expect("index B bytes"),
    )
    .expect("write index B");
    seal_measurement_manifest(&project_b_dir);
    let curve_b = write_curve(
        &state.path().join("projects/demo-b"),
        curve_content("front", &layout_b, |hz| {
            if (160.0..=250.0).contains(&hz) {
                -3.0
            } else {
                0.0
            }
        }),
    );
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_a = run_solve_job(&server, &curve_a).await;
    let job_b = run_solve_job_for_project(&server, "demo-b", &curve_b).await;
    let artifact_path = state.path().join("calibration/apply-plan.json");
    let snapshot_root = state.path().join("calibration/merged-rollback");

    let body_a = json!({ "job": job_a }).to_string();
    let body_b = json!({ "job": job_b }).to_string();
    let (applied_a, applied_b) = tokio::join!(
        support::request_json(&server, "POST", "/api/model/calibration", &body_a),
        support::request_json(&server, "POST", "/api/model/calibration", &body_b)
    );
    assert_eq!(
        applied_a.status,
        200,
        "merged apply A failed: {}",
        applied_a.body_text()
    );
    assert_eq!(
        applied_b.status,
        200,
        "merged apply B failed: {}",
        applied_b.body_text()
    );
    let version_a = applied_a.json()["applied"]["version"]
        .as_u64()
        .expect("A applied version");
    let version_b = applied_b.json()["applied"]["version"]
        .as_u64()
        .expect("B applied version");
    let mut versions = vec![version_a, version_b];
    versions.sort_unstable();
    assert_eq!(
        versions,
        vec![4, 5],
        "concurrent merged applies must serialize into two consecutive model versions"
    );
    let (first_job, second_job) = if version_a < version_b {
        (job_a.clone(), job_b.clone())
    } else {
        (job_b.clone(), job_a.clone())
    };
    let final_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("final model"))
            .expect("final model JSON");
    assert_eq!(
        final_model["version"],
        json!(5),
        "final model must include both layers"
    );
    assert!(
        snapshot_root.join(&first_job).is_dir(),
        "first layered job snapshot must exist"
    );
    assert!(
        snapshot_root.join(&second_job).is_dir(),
        "second layered job snapshot must exist"
    );
    // 第二层快照里保存的旧 model/旧产物就是第一层应用后的字节；回滚第二层必须逐字节恢复它们。
    let layer1_model = fs::read(snapshot_root.join(&second_job).join("model.json"))
        .expect("layer-1 model backup in second snapshot");
    let layer1_artifact = fs::read(snapshot_root.join(&second_job).join("apply-plan.json"))
        .expect("layer-1 artifact backup in second snapshot");
    let layer1_parsed: Value = serde_json::from_slice(&layer1_model).expect("layer-1 model JSON");
    assert_eq!(
        layer1_parsed["version"],
        json!(4),
        "backup in the second snapshot must be the first applied layer"
    );

    // 先回滚第二层：只应撤销一层，恢复第一层的 model/产物字节与版本 4。
    let rollback_second = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{second_job}/rollback"),
        "{}",
    )
    .await;
    assert_eq!(
        rollback_second.status,
        200,
        "{}",
        rollback_second.body_text()
    );
    let rollback_second_body = rollback_second.json();
    assert_eq!(
        rollback_second_body["rolled_back"],
        json!(true),
        "{rollback_second_body}"
    );
    assert_eq!(
        rollback_second_body["restored_version"],
        json!(7),
        "{rollback_second_body}"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after rolling back second"),
        layer1_model,
        "rolling back the second layer must restore the first layer model bytes"
    );
    assert_eq!(
        fs::read(&artifact_path).expect("artifact after rolling back second"),
        layer1_artifact,
        "rolling back the second layer must restore the first layer artifact bytes"
    );
    assert!(
        !snapshot_root.join(&second_job).exists(),
        "second snapshot must be consumed"
    );
    assert!(
        snapshot_root.join(&first_job).is_dir(),
        "first snapshot must remain for its own rollback"
    );
    let first_before = get_job(&server, &first_job).await;
    assert_eq!(
        first_before["job"]["apply_state"],
        json!("not_applied"),
        "{first_before}"
    );
    let second_after = get_job(&server, &second_job).await;
    assert_eq!(
        second_after["job"]["apply_state"],
        json!("rolled_back"),
        "{second_after}"
    );

    // 再回滚第一层：恢复 seed 字节、删除原本不存在的产物、消费最后一个快照。
    let rollback_first = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{first_job}/rollback"),
        "{}",
    )
    .await;
    assert_eq!(rollback_first.status, 200, "{}", rollback_first.body_text());
    let rollback_first_body = rollback_first.json();
    assert_eq!(
        rollback_first_body["rolled_back"],
        json!(true),
        "{rollback_first_body}"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after rolling back first"),
        seeded,
        "rolling back the first layer must restore the pre-merged seed model bytes"
    );
    assert!(
        !artifact_path.exists(),
        "rolling back the first layer must remove the merged artifact"
    );
    assert!(
        !snapshot_root.join(&first_job).exists(),
        "first snapshot must be consumed"
    );
    for job in [&first_job, &second_job] {
        let after = get_job(&server, job).await;
        assert_eq!(after["job"]["apply_state"], json!("rolled_back"), "{after}");
        assert_eq!(after["job"]["applied"], json!(false), "{after}");
    }
}

// 同一个 merged job 的并发 rollback 只能成功一次；另一个请求必须在拿到锁后看到已回滚状态并 409，
// 不能两个都进 control_rollback/restore（否则会用同一份快照恢复两次/两次 commit）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_rollbacks_allow_exactly_one_and_leave_no_residue() {
    let state = support::TempStateDir::new("solve-merged-rollback-concurrent-rb");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(merged.status, 200, "{}", merged.body_text());
    let artifact_path = state.path().join("calibration/apply-plan.json");
    let snapshot_dir = state
        .path()
        .join("calibration/merged-rollback")
        .join(&job_id);
    assert!(
        artifact_path.exists(),
        "merged apply must install the artifact"
    );
    assert!(
        snapshot_dir.is_dir(),
        "merged apply must record a rollback snapshot"
    );

    let path = format!("{JOBS}/{job_id}/rollback");
    let commits_before_rollback = transport.op_count("commit");
    let (first, second) = tokio::join!(
        support::request_json(&server, "POST", &path, "{}"),
        support::request_json(&server, "POST", &path, "{}")
    );
    let mut statuses = vec![first.status, second.status];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        vec![200, 409],
        "exactly one concurrent merged rollback may succeed; first={} second={}",
        first.body_text(),
        second.body_text()
    );
    let ok = if first.status == 200 { &first } else { &second };
    let refused = if first.status == 409 { &first } else { &second };
    let ok_body = ok.json();
    assert_eq!(ok_body["rolled_back"], json!(true), "{ok_body}");
    assert_eq!(ok_body["restored_version"], json!(7), "{ok_body}");
    let refused_body = refused.json();
    assert_eq!(
        refused_body["error"]["code"],
        json!("rollback_unavailable"),
        "{refused_body}"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after concurrent rollback"),
        seeded,
        "the single successful rollback must restore the pre-merged model bytes"
    );
    assert!(
        !artifact_path.exists(),
        "the successful rollback must remove the merged artifact"
    );
    assert!(
        !snapshot_dir.exists(),
        "the successful rollback must consume the snapshot"
    );
    assert_eq!(
        transport.op_count("rollback"),
        1,
        "the refused concurrent request must not prepare a second control-plane rollback"
    );
    assert_eq!(
        transport.op_count("commit"),
        commits_before_rollback + 1,
        "the refused concurrent request must not commit an extra control-plane version"
    );
    let after = get_job(&server, &job_id).await;
    assert_eq!(after["job"]["apply_state"], json!("rolled_back"), "{after}");
    assert_eq!(after["job"]["applied"], json!(false), "{after}");
}

/// 同一 daemon 上两个工程各自求解/合并 apply，验证按 LIFO 逐层回滚快照。
async fn run_solve_job_for_project(
    server: &support::TestServer,
    project: &str,
    curve: &str,
) -> String {
    let created = create_solve_job(server, &solve_body(project, "front", curve)).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let body = wait_solve_terminal(server, &job_id).await;
    assert_eq!(body["job"]["status"], json!("succeeded"), "{body}");
    job_id
}

#[tokio::test(flavor = "current_thread")]
async fn nested_merged_applies_roll_back_in_reverse_order_restoring_each_layer() {
    let state = support::TempStateDir::new("solve-merged-rollback-nested");
    let (_layout_a, curve_a) = prepare_solve_project(state.path(), "demo");
    let (layout_b, _default_curve_b) = prepare_solve_project(state.path(), "demo-b");
    // 共享的合成测量 fixture 把工程名写死为 demo；第二个工程要改成自己的 id 并重封 manifest。
    let project_b_dir = state.path().join("projects/demo-b");
    let index_b_path = project_b_dir.join("measurement/measurement.json");
    let mut index_b: Value =
        serde_json::from_slice(&fs::read(&index_b_path).expect("index B json"))
            .expect("measurement index must be JSON");
    index_b["project"] = json!("demo-b");
    fs::write(
        &index_b_path,
        serde_json::to_vec_pretty(&index_b).expect("index B bytes"),
    )
    .expect("write index B");
    seal_measurement_manifest(&project_b_dir);
    // 第二个工程用不同的用户曲线（200 Hz 附近 -3 dB 谷），确保第二层 model/产物与第一层不同。
    let curve_b = write_curve(
        &state.path().join("projects/demo-b"),
        curve_content("front", &layout_b, |hz| {
            if (160.0..=250.0).contains(&hz) {
                -3.0
            } else {
                0.0
            }
        }),
    );
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_a = run_solve_job(&server, &curve_a).await;
    let job_b = run_solve_job_for_project(&server, "demo-b", &curve_b).await;
    let artifact_path = state.path().join("calibration/apply-plan.json");
    let snapshot_root = state.path().join("calibration/merged-rollback");

    let applied_a = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_a }).to_string(),
    )
    .await;
    assert_eq!(applied_a.status, 200, "{}", applied_a.body_text());
    let model_a = fs::read(state.path().join("model.json")).expect("model after A");
    let artifact_a = fs::read(&artifact_path).expect("artifact after A");
    assert_ne!(model_a, seeded, "first merged apply must change the model");
    assert!(snapshot_root.join(&job_a).is_dir(), "snapshot A must exist");

    let applied_b = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_b }).to_string(),
    )
    .await;
    assert_eq!(applied_b.status, 200, "{}", applied_b.body_text());
    let model_b = fs::read(state.path().join("model.json")).expect("model after B");
    let artifact_b = fs::read(&artifact_path).expect("artifact after B");
    assert_ne!(
        model_b, model_a,
        "second merged apply must change the model again"
    );
    assert_ne!(
        artifact_b, artifact_a,
        "second merged apply must replace the artifact"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&model_a).expect("model A json")["version"],
        json!(4),
        "A writes model version 4"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&model_b).expect("model B json")["version"],
        json!(5),
        "B writes model version 5"
    );
    assert!(
        snapshot_root.join(&job_a).is_dir(),
        "snapshot A must survive merge B"
    );
    assert!(snapshot_root.join(&job_b).is_dir(), "snapshot B must exist");

    // 非 LIFO 直接回滚被 B 压住的 A 必须 409 rollback_unavailable；不得只切引擎/改盘/删任一层快照。
    let rollback_a_while_b =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_a}/rollback"), "{}").await;
    assert_eq!(
        rollback_a_while_b.status,
        409,
        "{}",
        rollback_a_while_b.body_text()
    );
    let refused = rollback_a_while_b.json();
    assert_eq!(
        refused["error"]["code"],
        json!("rollback_unavailable"),
        "{refused}"
    );
    let refused_message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        refused_message.contains("current model version 5"),
        "refusal must explain the current model version: {refused}"
    );
    assert!(
        refused_message.contains("merged apply result 4"),
        "refusal must name the superseded merged apply version: {refused}"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after refused A rollback"),
        model_b,
        "refusing a non-LIFO rollback must not touch the current model"
    );
    assert_eq!(
        fs::read(&artifact_path).expect("artifact after refused A rollback"),
        artifact_b,
        "refusing a non-LIFO rollback must not touch the current artifact"
    );
    assert!(
        snapshot_root.join(&job_a).is_dir(),
        "refused A rollback must keep snapshot A for after B is rolled back"
    );
    assert!(
        snapshot_root.join(&job_b).is_dir(),
        "refused A rollback must keep snapshot B"
    );
    for job in [&job_a, &job_b] {
        let body = get_job(&server, job).await;
        assert_eq!(
            body["job"]["apply_state"],
            json!("not_applied"),
            "refused rollback must not mark {job} applied/rolled_back: {body}"
        );
        assert_eq!(body["job"]["applied"], json!(false), "{body}");
    }

    // 只能先撤销最后一层 B：恢复 B 合并前的 model/产物（即 A 合并后的现场），A 的快照仍可用。
    let rollback_b =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_b}/rollback"), "{}").await;
    assert_eq!(rollback_b.status, 200, "{}", rollback_b.body_text());
    let rollback_b_body = rollback_b.json();
    assert_eq!(
        rollback_b_body["rolled_back"],
        json!(true),
        "{rollback_b_body}"
    );
    assert_eq!(
        rollback_b_body["restored_version"],
        json!(7),
        "{rollback_b_body}"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after rolling back B"),
        model_a,
        "rolling back B must restore the model layer written by A"
    );
    assert_eq!(
        fs::read(&artifact_path).expect("artifact after rolling back B"),
        artifact_a,
        "rolling back B must restore A's calibration artifact"
    );
    assert!(
        snapshot_root.join(&job_a).is_dir(),
        "snapshot A must remain after B rollback"
    );
    assert!(
        !snapshot_root.join(&job_b).exists(),
        "snapshot B must be consumed"
    );
    let after_b = get_job(&server, &job_b).await;
    assert_eq!(
        after_b["job"]["apply_state"],
        json!("rolled_back"),
        "{after_b}"
    );
    assert_eq!(after_b["job"]["applied"], json!(false), "{after_b}");
    let a_still_merged = get_job(&server, &job_a).await;
    assert_eq!(
        a_still_merged["job"]["apply_state"],
        json!("not_applied"),
        "{a_still_merged}"
    );
    assert_eq!(
        a_still_merged["job"]["applied"],
        json!(false),
        "{a_still_merged}"
    );

    // 再撤销 A：恢复到最初 seed 的 model，并删除 A 首次写入的产物。
    let rollback_a =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_a}/rollback"), "{}").await;
    assert_eq!(rollback_a.status, 200, "{}", rollback_a.body_text());
    let rollback_a_body = rollback_a.json();
    assert_eq!(
        rollback_a_body["rolled_back"],
        json!(true),
        "{rollback_a_body}"
    );
    assert_eq!(
        rollback_a_body["restored_version"],
        json!(7),
        "{rollback_a_body}"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after rolling back A"),
        seeded,
        "rolling back A must restore the original seeded model bytes"
    );
    assert!(
        !artifact_path.exists(),
        "rolling back A must remove the first artifact"
    );
    assert!(
        !snapshot_root.join(&job_a).exists(),
        "snapshot A must be consumed"
    );
    let after_a = get_job(&server, &job_a).await;
    assert_eq!(
        after_a["job"]["apply_state"],
        json!("rolled_back"),
        "{after_a}"
    );
    assert_eq!(after_a["job"]["applied"], json!(false), "{after_a}");
    let b_still_rolled_back = get_job(&server, &job_b).await;
    assert_eq!(
        b_still_rolled_back["job"]["apply_state"],
        json!("rolled_back"),
        "{b_still_rolled_back}"
    );
    assert_eq!(
        b_still_rolled_back["job"]["applied"],
        json!(false),
        "{b_still_rolled_back}"
    );

    // 已撤销的 B 不得再次回退到 A 的层（没有快照可重放），且不得改动当前磁盘现场。
    let rollback_b_again =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_b}/rollback"), "{}").await;
    assert_eq!(
        rollback_b_again.status,
        409,
        "a rolled_back job cannot be rolled back twice: {}",
        rollback_b_again.body_text()
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after repeated rollback"),
        seeded,
        "repeated B rollback must not overwrite the current model"
    );
    assert!(
        !artifact_path.exists(),
        "repeated B rollback must not resurrect an artifact"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn raw_apply_failure_after_merged_apply_keeps_snapshot_and_merged_rollback_still_restores() {
    // 合并方案生效时 raw apply 是排障覆盖入口。raw apply 在 commit 阶段被拒绝时：
    // 不能清掉 merged-rollback 快照、不能改 model/产物；页面上的回滚入口必须仍能真正恢复旧方案。
    let state = support::TempStateDir::new("solve-raw-fail-after-merged");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let snapshot_dir = state
        .path()
        .join("calibration/merged-rollback")
        .join(&job_id);
    assert!(
        snapshot_dir.join("record.json").exists(),
        "merged apply must create a rollback snapshot"
    );
    let merged_model_bytes = fs::read(state.path().join("model.json")).expect("merged model");
    let merged_artifact_bytes =
        fs::read(state.path().join("calibration/apply-plan.json")).expect("merged artifact");

    // raw 单发 apply：status、prepare 成功，commit 被控制面拒绝。
    transport.push_reply(json!({ "ok": true, "actual_version": Value::Null }));
    transport.push_reply(json!({
        "ok": true,
        "engine_token": "apply-token-after-merged",
        "planned_version": 1,
        "graph_id": "graph-raw-fail",
    }));
    transport.push_error_reply(
        "commit_rejected",
        "the control plane refused the raw apply commit",
    );
    let failed = apply_single_shot(&server, &job_id).await;
    assert_eq!(
        failed.status,
        500,
        "raw apply rejection after merged apply must be forwarded: {}",
        failed.body_text()
    );
    assert_eq!(
        failed.json()["error"],
        json!("commit_rejected"),
        "{}",
        failed.body_text()
    );
    assert_eq!(
        transport.op_count("abort"),
        1,
        "rejected legacy raw apply must abort its prepared draft even over a merged apply"
    );

    // 失败的 raw apply 没有改变生效现场：model/产物仍是合并后的字节，job 仍 not_applied。
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after failed raw apply"),
        merged_model_bytes,
        "failed raw apply must not modify the merged model bytes"
    );
    assert_eq!(
        fs::read(state.path().join("calibration/apply-plan.json"))
            .expect("artifact after failed raw apply"),
        merged_artifact_bytes,
        "failed raw apply must not modify the merged calibration artifact bytes"
    );
    let detail_after_failure = get_job(&server, &job_id).await;
    assert_eq!(
        detail_after_failure["job"]["apply_state"],
        json!("not_applied"),
        "failed raw apply over merged must leave the job not_applied: {detail_after_failure}"
    );
    assert_eq!(
        detail_after_failure["job"]["applied"],
        json!(false),
        "{detail_after_failure}"
    );
    assert!(
        snapshot_dir.join("record.json").exists(),
        "failed raw apply must keep the merged rollback snapshot for the later merged rollback"
    );

    // 紧接着走 legacy 回滚（脚本耗尽后回到默认成功应答）：必须仍恢复合并前的旧 model/产物。
    let rolled =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rolled.status,
        200,
        "merged rollback after failed raw apply must still succeed: {}",
        rolled.body_text()
    );
    let rolled_body = rolled.json();
    assert_eq!(rolled_body["rolled_back"], json!(true), "{rolled_body}");
    assert_eq!(rolled_body["restored_version"], json!(7), "{rolled_body}");
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("restored model"),
        seeded,
        "merged rollback after failed raw apply must restore the pre-merge model bytes"
    );
    assert!(
        !state.path().join("calibration/apply-plan.json").exists(),
        "merged rollback after failed raw apply must remove the merged artifact"
    );
    assert!(
        !snapshot_dir.exists(),
        "merged rollback must consume its snapshot"
    );
    let detail_after_rollback = get_job(&server, &job_id).await;
    assert_eq!(
        detail_after_rollback["job"]["apply_state"],
        json!("rolled_back"),
        "{detail_after_rollback}"
    );
    assert_eq!(
        detail_after_rollback["job"]["applied"],
        json!(false),
        "{detail_after_rollback}"
    );
}

// legacy merged rollback 的 restore 失败注入。必须让 capture_state 能读、restore_state 写失败。
#[cfg(windows)]
fn block_model_restore(state_dir: &std::path::Path) {
    let path = state_dir.join("model.json");
    let mut perms = fs::metadata(&path).expect("model metadata").permissions();
    perms.set_readonly(true);
    fs::set_permissions(&path, perms).expect("block model restore on Windows");
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn unblock_model_restore(state_dir: &std::path::Path) {
    let path = state_dir.join("model.json");
    let mut perms = fs::metadata(&path).expect("model metadata").permissions();
    perms.set_readonly(false);
    fs::set_permissions(&path, perms).expect("unblock model restore on Windows");
}

#[cfg(unix)]
fn block_model_restore(state_dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(state_dir)
        .expect("state dir metadata")
        .permissions();
    perms.set_mode(0o555);
    fs::set_permissions(state_dir, perms).expect("block state dir writes on Unix");
}

#[cfg(unix)]
fn unblock_model_restore(state_dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(state_dir)
        .expect("state dir metadata")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(state_dir, perms).expect("unblock state dir writes on Unix");
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_merged_rollback_restore_failure_aborts_prepared_rollback_and_retries() {
    let state = support::TempStateDir::new("solve-merged-rollback-restore-fail");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let merged_model_bytes = fs::read(state.path().join("model.json")).expect("merged model");
    let merged_artifact = fs::read(state.path().join("calibration/apply-plan.json"))
        .expect("merged calibration artifact");
    let snapshot_dir = state
        .path()
        .join(format!("calibration/merged-rollback/{job_id}"));
    assert!(snapshot_dir.join("record.json").exists());

    // 让 restore 对 model.json 的原子写失败，但允许 capture 读取当前模型：
    // Windows 置只读（rename 覆盖只读目标失败）；Unix 收走状态目录写权限（目录内 tmp 写失败）。
    block_model_restore(state.path());
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("merged model remains readable"),
        merged_model_bytes,
        "failure injection must keep the merged model readable for capture_state"
    );

    let failed =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        failed.status,
        500,
        "restore failure must be reported: {}",
        failed.body_text()
    );
    let failed_body: Value = serde_json::from_str(&failed.body_text())
        .unwrap_or_else(|_| panic!("restore failure must be JSON: {}", failed.body_text()));
    assert_eq!(
        failed_body["error"]["code"],
        json!("internal_error"),
        "restore failure must keep its structured error: {failed_body}"
    );
    assert!(
        failed_body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("restore model.json"),
        "restore failure must name the model restore step: {failed_body}"
    );
    // 解除写阻塞：后续断言失败也不留下只读状态目录；快照/产物仍保持失败后的现场。
    unblock_model_restore(state.path());
    // 已签发 rollback 草稿必须被 abort（staged 回滚已有这条清理，legacy 此前漏了），否则遗留 token 会挡住重试。
    assert_eq!(
        transport.op_count("abort"),
        1,
        "restore failure must abort the prepared rollback token"
    );
    assert_eq!(
        transport.op_count("rollback"),
        1,
        "first attempt prepared exactly one rollback"
    );
    assert_eq!(
        fs::read(state.path().join("calibration/apply-plan.json"))
            .expect("artifact after failed restore"),
        merged_artifact,
        "revert must put the merged artifact back"
    );
    assert!(
        snapshot_dir.join("record.json").exists(),
        "failed rollback must keep the snapshot for retry"
    );
    let job_after_failure = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_failure["job"]["apply_state"],
        json!("not_applied"),
        "{job_after_failure}"
    );
    assert_eq!(
        job_after_failure["job"]["applied"],
        json!(false),
        "{job_after_failure}"
    );

    // 直接重试 legacy rollback：快照仍可用，不需要 daemon 重启，也不需要改写模型。
    let retry =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(retry.status, 200, "retry failed: {}", retry.body_text());
    let retry_body = retry.json();
    assert_eq!(retry_body["rolled_back"], json!(true), "{retry_body}");
    assert_eq!(retry_body["restored_version"], json!(7), "{retry_body}");
    assert_eq!(
        transport.op_count("rollback"),
        2,
        "retry must prepare a fresh rollback"
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("restored model"),
        seeded,
        "retry must restore the pre-merged model bytes"
    );
    assert!(
        !state.path().join("calibration/apply-plan.json").exists(),
        "retry must remove the merged artifact that did not exist before merged apply"
    );
    assert!(!snapshot_dir.exists(), "retry must consume the snapshot");
    let after = get_job(&server, &job_id).await;
    assert_eq!(after["job"]["apply_state"], json!("rolled_back"), "{after}");
    assert_eq!(after["job"]["applied"], json!(false), "{after}");
}

#[tokio::test(flavor = "current_thread")]
async fn staged_merged_rollback_commit_failure_restores_merged_state_and_fresh_prepare_retries() {
    let state = support::TempStateDir::new("solve-merged-rollback-staged-commit-fail");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;
    let merged = support::request_json(
        &server,
        "POST",
        "/api/model/calibration",
        &json!({ "job": job_id }).to_string(),
    )
    .await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed: {}",
        merged.body_text()
    );
    let merged_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("merged model"))
            .expect("merged model json");
    let merged_artifact = fs::read(state.path().join("calibration/apply-plan.json"))
        .expect("merged calibration artifact");
    let snapshot_dir = state
        .path()
        .join(format!("calibration/merged-rollback/{job_id}"));
    assert!(snapshot_dir.join("record.json").exists());

    let prepare = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "prepare" }).to_string(),
    )
    .await;
    assert_eq!(
        prepare.status,
        200,
        "staged prepare failed: {}",
        prepare.body_text()
    );
    let prepare_body = prepare.json();
    assert_eq!(
        prepare_body["merged_rollback"],
        json!(true),
        "{prepare_body}"
    );
    let token = prepare_body["engine_token"]
        .as_str()
        .expect("engine_token")
        .to_string();

    // commit 被控制面拒绝：token 已消费，但 model/产物要回到合并后的现场，快照仍可再次 prepare。
    transport.push_error_reply("commit_rejected", "the control plane refused the commit");
    let commit = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "commit", "engine_token": token }).to_string(),
    )
    .await;
    assert_eq!(
        commit.status,
        500,
        "staged commit rejection must be forwarded: {}",
        commit.body_text()
    );
    assert_eq!(
        commit.json()["error"],
        json!("commit_rejected"),
        "{}",
        commit.body_text()
    );
    assert_eq!(
        forwarded_ops(&transport)
            .iter()
            .filter(|op| op.as_str() == "abort")
            .count(),
        1,
        "a rejected staged rollback commit must best-effort abort the engine draft",
    );
    let after_failure_model: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after failure"),
    )
    .expect("model json");
    assert_eq!(
        after_failure_model, merged_model,
        "failed staged rollback must restore the merged model; got {after_failure_model}"
    );
    assert_eq!(
        fs::read(state.path().join("calibration/apply-plan.json")).expect("artifact after failure"),
        merged_artifact,
        "failed staged rollback must restore the merged calibration artifact byte-for-byte"
    );
    assert!(
        snapshot_dir.join("record.json").exists(),
        "failed staged commit must keep the snapshot so a fresh prepare can retry"
    );
    let job_after_failure = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_failure["job"]["apply_state"],
        json!("not_applied"),
        "{job_after_failure}"
    );
    assert_eq!(
        job_after_failure["job"]["applied"],
        json!(false),
        "{job_after_failure}"
    );

    // 已消费的 token 不能复用；重新 prepare 后 commit 成功。
    let replay = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "commit", "engine_token": token }).to_string(),
    )
    .await;
    assert_eq!(
        replay.status,
        409,
        "consumed token replay: {}",
        replay.body_text()
    );
    assert_eq!(
        replay.json()["error"]["code"],
        json!("engine_token_invalid"),
        "{}",
        replay.body_text()
    );

    let prepare2 = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "prepare" }).to_string(),
    )
    .await;
    assert_eq!(
        prepare2.status,
        200,
        "fresh prepare failed: {}",
        prepare2.body_text()
    );
    let token2 = prepare2.json()["engine_token"]
        .as_str()
        .expect("engine_token")
        .to_string();
    let commit2 = support::request_json(
        &server,
        "POST",
        &format!("{JOBS}/{job_id}/rollback"),
        &json!({ "stage": "commit", "engine_token": token2 }).to_string(),
    )
    .await;
    assert_eq!(
        commit2.status,
        200,
        "retry commit failed: {}",
        commit2.body_text()
    );
    let commit2_body = commit2.json();
    assert_eq!(commit2_body["rolled_back"], json!(true), "{commit2_body}");
    assert_eq!(commit2_body["restored_version"], json!(7), "{commit2_body}");
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("restored model"),
        seeded,
        "retry must restore the pre-merged model bytes"
    );
    assert!(
        !state.path().join("calibration/apply-plan.json").exists(),
        "retry must remove the merged artifact that did not exist before merged apply"
    );
    assert!(
        !snapshot_dir.exists(),
        "successful retry must consume the snapshot"
    );
    let job_after_retry = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_retry["job"]["apply_state"],
        json!("rolled_back"),
        "{job_after_retry}"
    );
    assert_eq!(
        job_after_retry["job"]["applied"],
        json!(false),
        "{job_after_retry}"
    );
}

// raw legacy rollback 的 commit 失败也必须 best-effort abort 已签发的 rollback 草稿，
// 且不能把 job 标成 rolled_back 或吞掉控制面的原始错误码；随后直接重试必须成功。
#[tokio::test(flavor = "current_thread")]
async fn raw_legacy_rollback_commit_failure_aborts_prepared_draft_and_allows_retry() {
    let state = support::TempStateDir::new("solve-raw-rollback-commit-fail");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status(rt_status);
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let applied = apply_single_shot(&server, &job_id).await;
    assert_eq!(
        applied.status,
        200,
        "raw apply failed: {}",
        applied.body_text()
    );
    let job_before = get_job(&server, &job_id).await;
    assert_eq!(
        job_before["job"]["apply_state"],
        json!("applied"),
        "{job_before}"
    );

    // raw legacy rollback 会先读一次控制面 status 作为 before 快照；脚本必须先应答它，
    // 再排 rollback prepare 成功（签发 engine_token）与随后被拒绝的 commit。
    let mut status_reply = support::host_link_fake::rt_status_document();
    status_reply["actual_version"] = json!(7);
    transport.push_reply(status_reply);
    transport.push_reply(json!({
        "ok": true,
        "rolled_back_to": 7,
        "engine_token": "8899001122334455",
        "planned_version": 8,
        "graph_id": "graph-8",
    }));
    transport.push_error_reply("commit_rejected", "the control plane refused the commit");
    let failed =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        failed.status,
        500,
        "raw rollback commit rejection must be forwarded: {}",
        failed.body_text()
    );
    assert_eq!(
        failed.json()["error"],
        json!("commit_rejected"),
        "{}",
        failed.body_text()
    );
    assert_eq!(
        forwarded_ops(&transport)
            .iter()
            .filter(|op| op.as_str() == "abort")
            .count(),
        1,
        "a rejected raw legacy rollback commit must best-effort abort the draft"
    );
    let job_after_failure = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_failure["job"]["apply_state"],
        json!("applied"),
        "failed raw rollback must not mark the job rolled_back: {job_after_failure}"
    );
    assert_eq!(
        job_after_failure["job"]["applied"],
        json!(true),
        "{job_after_failure}"
    );

    // 直接重试（脚本耗尽后回到默认成功应答）：不重启 daemon 也能完成回滚。
    let retried =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(retried.status, 200, "retry failed: {}", retried.body_text());
    let retried_body = retried.json();
    assert_eq!(retried_body["rolled_back"], json!(true), "{retried_body}");
    assert_eq!(retried_body["restored_version"], json!(7), "{retried_body}");
    let job_after_retry = get_job(&server, &job_id).await;
    assert_eq!(
        job_after_retry["job"]["apply_state"],
        json!("rolled_back"),
        "{job_after_retry}"
    );
    assert_eq!(
        job_after_retry["job"]["applied"],
        json!(false),
        "{job_after_retry}"
    );
}

// 合并 apply 与直接修改 model 的通道属性写入必须共用 FLOW_LOCK。
// 用 FakeTransport 的 commit 闸门把合并 apply 确定性地停在持锁窗口内，再发通道写入：
// 有锁 -> 通道写入必须等到合并完成；无锁 -> 它会立即成功，随后合并基于旧快照覆盖它。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_apply_and_channel_edit_serialize_without_losing_either_write() {
    let state = support::TempStateDir::new("solve-merged-rollback-channel-race");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 合并 apply 的 commit op 会被闸门停住；此时它已经持有 FLOW_LOCK 且 model 还是旧版本。
    let gate = support::host_link_fake::OpGate::new();
    transport.gate_next_op("commit", std::sync::Arc::clone(&gate));
    let merged_body = json!({ "job": job_id }).to_string();
    let edit_body = json!({ "level_db": -3.0 }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let polled = tokio::time::timeout(std::time::Duration::from_millis(80), &mut merged_fut).await;
    assert!(
        polled.is_err(),
        "merged apply + channel edit FLOW_LOCK: merged apply unexpectedly completed before the commit gate: {:?}",
        polled.map(|response| (response.status, response.body_text()))
    );
    let waiter = std::sync::Arc::clone(&gate);
    tokio::task::spawn_blocking(move || waiter.wait_until_reached())
        .await
        .expect("gate waiter must not panic");

    let edit_fut = support::request_json(&server, "PUT", "/api/channels/motu:0", &edit_body);
    tokio::pin!(edit_fut);
    let edit_during_hold =
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut edit_fut).await;
    // 先只记录是否提前完成，立刻放行闸门；等待中的 edit_fut 只能在放行后再 await（否则有锁路径会自锁）。
    let early_edit = edit_during_hold.ok();
    let edit_finished_early = early_edit
        .as_ref()
        .map(|response| (response.status, response.body_text()));

    gate.release();
    let merged = merged_fut.await;
    let edited = match early_edit {
        Some(response) => response,
        None => edit_fut.await,
    };
    assert_eq!(
        merged.status,
        200,
        "merged apply failed after gate release: {}",
        merged.body_text()
    );
    assert_eq!(
        edited.status,
        200,
        "channel edit failed: {}",
        edited.body_text()
    );
    assert!(
        edit_finished_early.is_none(),
        "channel edit completed while merged apply still held the flow lock (lost-update window): {edit_finished_early:?}"
    );

    let final_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("final model"))
            .expect("final model JSON");
    assert_eq!(
        final_model["version"],
        json!(5),
        "merged apply + channel edit must serialize into two increments, not overwrite at v4: {final_model}"
    );
    assert_eq!(
        final_model["channels"][0]["hot"]["level_db"],
        json!(-3.0),
        "the channel edit must survive the concurrent merged apply: {final_model}"
    );
    assert!(
        state.path().join("calibration/apply-plan.json").exists(),
        "the merged calibration artifact must also survive: final model={final_model}"
    );

    // 确定的顺序：合并先落 v4，通道编辑随后落 v5；旧合并快照已过期，回滚必须 409 且不动盘。
    let snapshot_dir = state
        .path()
        .join("calibration/merged-rollback")
        .join(&job_id);
    let record: Value = serde_json::from_slice(
        &fs::read(snapshot_dir.join("record.json")).expect("merged snapshot record"),
    )
    .expect("merged snapshot record JSON");
    assert_eq!(record["model_before_version"], json!(3), "{record}");
    assert_eq!(record["model_after_version"], json!(4), "{record}");
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rollback.status,
        409,
        "rollback must refuse when a channel edit advanced the model after merged apply: {}",
        rollback.body_text()
    );
    let body = rollback.json();
    assert_eq!(
        body["error"]["code"],
        json!("rollback_unavailable"),
        "{body}"
    );
    let after_model: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after refused rollback"),
    )
    .expect("model after refused rollback JSON");
    assert_eq!(after_model["version"], json!(5), "{after_model}");
    assert_eq!(
        after_model["channels"][0]["hot"]["level_db"],
        json!(-3.0),
        "{after_model}"
    );
    assert!(
        state.path().join("calibration/apply-plan.json").exists(),
        "refused rollback must leave the merged artifact in place"
    );
    assert!(
        snapshot_dir.exists(),
        "refused rollback must keep the snapshot"
    );
    let after = get_job(&server, &job_id).await;
    assert_eq!(after["job"]["apply_state"], json!("not_applied"), "{after}");
}

// 合并 apply 与 PUT /api/aes67/input 的内容通道对齐（sync_content_from_runtime）共用 FLOW_LOCK。
// 合并 apply 的 commit 被闸门停在持锁窗口内；此时保存 AES67 设置。
// 有锁 -> 内容对齐必须等合并完成，再读新快照并保留 merged 现场（model v4，4 原有内容声道 + 2 新声道）；
// 无锁 -> 对齐读旧快照先落盘，随后被合并写入覆盖，新声道丢失。
// 另外：对齐只改结构、不涨 model.version，回滚快照必须靠 model_after_sha256 识别“合并后模型已变”并拒绝。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_apply_and_aes67_input_sync_serialize_without_losing_either_write() {
    let state = support::TempStateDir::new("solve-merged-rollback-aes67-race");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let gate = support::host_link_fake::OpGate::new();
    transport.gate_next_op("commit", std::sync::Arc::clone(&gate));
    let merged_body = json!({ "job": job_id }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let polled = tokio::time::timeout(std::time::Duration::from_millis(80), &mut merged_fut).await;
    assert!(
        polled.is_err(),
        "AES67 input change vs merged apply FLOW_LOCK: merged apply unexpectedly completed before the commit gate: {:?}",
        polled.map(|response| (response.status, response.body_text()))
    );
    let waiter = std::sync::Arc::clone(&gate);
    tokio::task::spawn_blocking(move || waiter.wait_until_reached())
        .await
        .expect("gate waiter must not panic");

    // 模拟保存 AES67 设置后运行期报告的新内容总线宽度（4 条旧 + 2 条新流声道）。
    let mut after_sync = merged_rollback_channels_status();
    after_sync["current"]["content_channels"] = json!(6);
    after_sync["current"]["aes67_channels"] = json!(6);
    transport.set_channels_status(after_sync);
    let aes67_body = json!({
        "config": {
            "schema": "khaen-aes67-input/v1",
            "streams": [
                {"group": "239.69.67.29", "port": 5004, "payload_type": 96, "channels": 2, "map": [0, 1]}
            ]
        },
        "apply": false
    })
    .to_string();
    let put_fut = support::request_json(&server, "PUT", "/api/aes67/input", &aes67_body);
    tokio::pin!(put_fut);
    let put_during_hold =
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut put_fut).await;
    let early_put = put_during_hold.ok();
    let put_finished_early = early_put
        .as_ref()
        .map(|response| (response.status, response.body_text()));

    gate.release();
    let merged = merged_fut.await;
    let put = match early_put {
        Some(response) => response,
        None => put_fut.await,
    };
    assert_eq!(
        merged.status,
        200,
        "merged apply failed after gate release: {}",
        merged.body_text()
    );
    assert_eq!(
        put.status,
        200,
        "AES67 settings save failed after gate release: {} (finished early: {:?})",
        put.body_text(),
        put_finished_early
    );
    assert!(
        !put_finished_early.is_some(),
        "PUT /api/aes67/input must wait for the merged apply FLOW_LOCK; it finished early: {:?}",
        put_finished_early
    );
    let put_body = put.json();
    assert_eq!(put_body["saved"], json!(true), "{put_body}");
    assert_eq!(put_body["applied"], json!(false), "{put_body}");
    assert_eq!(
        put_body["content_channels"]["persisted"],
        json!(true),
        "{put_body}"
    );
    assert_eq!(
        put_body["content_channels"]["added"],
        json!(2),
        "{put_body}"
    );
    assert_eq!(
        put_body["content_channels"]["total"],
        json!(6),
        "{put_body}"
    );

    let stored: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("final model"))
            .expect("model json");
    assert_eq!(stored["version"], json!(4), "{stored}");
    let content = stored["content_channels"].as_array().expect("content");
    assert_eq!(content.len(), 6, "{stored}");
    assert_eq!(
        stored["cells"].as_array().map(Vec::len),
        Some(4),
        "{stored}"
    );
    assert!(
        content.iter().any(|channel| channel["id"]
            .as_str()
            .is_some_and(|id| id.contains("239.69.67.29"))),
        "new AES67 stream channels must survive the merged apply: {stored}"
    );
    let model_before = fs::read(state.path().join("model.json")).expect("model before rollback");
    let artifact_path = state.path().join("calibration/apply-plan.json");
    let artifact_before = fs::read(&artifact_path).expect("merged artifact must exist");
    let snapshot_dir = state
        .path()
        .join("calibration/merged-rollback")
        .join(&job_id);
    let snapshot_before = fs::read(snapshot_dir.join("record.json")).expect("rollback record");

    // 对齐不改 version：回滚快照必须靠 model_after_sha256 发现模型已变，拒绝覆盖 6 条内容声道。
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rollback.status,
        409,
        "rollback after non-versioned content sync must be refused: {} (early PUT: {:?})",
        rollback.body_text(),
        put_finished_early
    );
    assert_eq!(
        rollback.json()["error"]["code"],
        json!("rollback_unavailable"),
        "{}",
        rollback.body_text()
    );
    assert_eq!(
        fs::read(state.path().join("model.json")).expect("model after refused rollback"),
        model_before,
        "refused rollback must not change model.json (6 content channels + merged cells)"
    );
    assert_eq!(
        fs::read(&artifact_path).expect("artifact after refused rollback"),
        artifact_before,
        "refused rollback must keep the merged calibration artifact"
    );
    assert_eq!(
        fs::read(snapshot_dir.join("record.json")).expect("record after refused rollback"),
        snapshot_before,
        "refused rollback must keep the snapshot untouched"
    );
    let job_after = get_job(&server, &job_id).await;
    assert_eq!(
        job_after["job"]["apply_state"],
        json!("not_applied"),
        "{job_after}"
    );
    assert_eq!(job_after["job"]["applied"], json!(false), "{job_after}");
}

use std::sync::{Condvar, Mutex};

use khaen_daemon::system::{DeviceInfo, ServiceSnapshot, SystemProbe};

/// 可卡住 `restart_service` 的闸门；用来证明 AES67 apply 在重启期间仍持有 FLOW_LOCK。
#[derive(Debug, Default)]
struct RestartGate {
    state: Mutex<RestartGateState>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct RestartGateState {
    entered: bool,
    released: bool,
}

impl RestartGate {
    fn enter_and_wait(&self) {
        let mut state = self.state.lock().expect("restart gate lock");
        state.entered = true;
        self.cv.notify_all();
        while !state.released {
            state = self.cv.wait(state).expect("restart gate wait");
        }
    }

    fn wait_until_entered(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().expect("restart gate lock");
        loop {
            if state.entered {
                return true;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, wait) = self
                .cv
                .wait_timeout(state, remaining)
                .expect("restart gate wait");
            state = next;
            if wait.timed_out() {
                return state.entered;
            }
        }
    }

    fn release(&self) {
        self.state.lock().expect("restart gate lock").released = true;
        self.cv.notify_all();
    }
}

/// 只记录 systemctl 动作的假系统探针；不碰本机真实服务。
#[derive(Debug)]
struct RecordingSystemProbe {
    calls: Arc<Mutex<Vec<String>>>,
    restart_gate: Option<Arc<RestartGate>>,
}

impl RecordingSystemProbe {
    fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: Arc::clone(&calls),
                restart_gate: None,
            },
            calls,
        )
    }

    fn with_restart_gate(restart_gate: Arc<RestartGate>) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_gate: Some(restart_gate),
        }
    }

    fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("probe calls lock").clone()
    }
}

impl SystemProbe for RecordingSystemProbe {
    fn hostname(&self) -> Result<String, String> {
        Ok("test-host".into())
    }
    fn kernel(&self) -> Result<String, String> {
        Ok("test-kernel".into())
    }
    fn os(&self) -> Result<String, String> {
        Ok("test-os".into())
    }
    fn devices(&self) -> Result<Vec<DeviceInfo>, String> {
        Ok(Vec::new())
    }
    fn service(&self, _unit: &str) -> ServiceSnapshot {
        ServiceSnapshot::default()
    }
    fn logs(&self, _unit: &str, _lines: usize) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    fn restart_service(&self, unit: &str) -> Result<(), String> {
        self.calls
            .lock()
            .expect("probe calls lock")
            .push(format!("restart:{unit}"));
        if let Some(gate) = &self.restart_gate {
            gate.enter_and_wait();
        }
        Ok(())
    }
    fn start_service(&self, unit: &str) -> Result<(), String> {
        self.calls
            .lock()
            .expect("probe calls lock")
            .push(format!("start:{unit}"));
        Ok(())
    }
    fn stop_service(&self, unit: &str) -> Result<(), String> {
        self.calls
            .lock()
            .expect("probe calls lock")
            .push(format!("stop:{unit}"));
        Ok(())
    }
}

// `POST /api/system/engine`（启停 rt-host）与 `POST /api/system/restart`（重启 rt-host）
// 会替换/中止 rt-host 进程；必须与合并校准 apply/rollback 共用 FLOW_LOCK，不能在合并持锁的
// prepare→commit 窗口内执行 systemctl。无锁时两个端点会提前 200 并调用假探针。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_apply_blocks_system_lifecycle_endpoints() {
    let state = support::TempStateDir::new("solve-merged-system-flow-lock");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let (probe, _calls) = RecordingSystemProbe::new();
    let probe = Arc::new(probe);
    let probe_dyn: Arc<dyn SystemProbe> = probe.clone();
    let backend = JobManagerCalibration::new(state.path()).expect("calibration backend");
    let link: Arc<HostLink> = support::injected_link(Arc::clone(&transport));
    let mut server = support::spawn_at_with_service_link_and_system(
        state.path(),
        Arc::new(backend),
        link,
        probe_dyn,
        khaen_daemon::system::RestartPolicy::enabled(),
        khaen_daemon::system::engine_policy_from_value(Some("1")),
    )
    .await;
    server.sign_in().await;
    let job_id = run_solve_job(&server, &curve).await;

    let gate = support::host_link_fake::OpGate::new();
    transport.gate_next_op("commit", Arc::clone(&gate));
    let merged_body = json!({ "job": job_id }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let polled = tokio::time::timeout(Duration::from_millis(80), &mut merged_fut).await;
    assert!(
        polled.is_err(),
        "system endpoint FLOW_LOCK: merged apply unexpectedly completed before the commit gate: {:?}",
        polled.map(|response| (response.status, response.body_text()))
    );
    let waiter = Arc::clone(&gate);
    tokio::task::spawn_blocking(move || waiter.wait_until_reached())
        .await
        .expect("gate waiter must not panic");

    // 合并 apply 正卡在持有 FLOW_LOCK 的 commit 上；system 生命周期端点必须等锁。
    let engine_fut = support::request_json(
        &server,
        "POST",
        "/api/system/engine",
        r#"{"action":"stop"}"#,
    );
    tokio::pin!(engine_fut);
    let engine_early = tokio::time::timeout(Duration::from_millis(300), &mut engine_fut)
        .await
        .ok()
        .map(|response| (response.status, response.body_text()));
    let restart_fut = support::request_json(
        &server,
        "POST",
        "/api/system/restart",
        r#"{"target":"rt-host"}"#,
    );
    tokio::pin!(restart_fut);
    let restart_early = tokio::time::timeout(Duration::from_millis(300), &mut restart_fut)
        .await
        .ok()
        .map(|response| (response.status, response.body_text()));
    let early_calls = probe.recorded();
    // 无论红绿都先放行闸门，避免断言失败时把合并 apply 永远留在 commit 闸门上。
    gate.release();
    let merged = merged_fut.await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed after gate release: {}",
        merged.body_text()
    );
    assert!(
        engine_early.is_none() && restart_early.is_none() && early_calls.is_empty(),
        "system endpoint(s) executed inside merged apply FLOW_LOCK: engine={engine_early:?} restart={restart_early:?} calls={early_calls:?}"
    );
    let engine = engine_fut.await;
    assert_eq!(
        engine.status,
        200,
        "engine control failed after FLOW_LOCK was released: {}",
        engine.body_text()
    );
    let restart = restart_fut.await;
    assert_eq!(
        restart.status,
        200,
        "restart failed after FLOW_LOCK was released: {}",
        restart.body_text()
    );
    let mut final_calls = probe.recorded();
    final_calls.sort_unstable();
    assert_eq!(
        final_calls,
        vec![
            "restart:khaen-rt-host".to_string(),
            "stop:khaen-rt-host".to_string()
        ],
        "both system operations must run once after the merged apply completes"
    );
    let after: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("model after"))
            .expect("model after JSON");
    assert_eq!(
        after["version"],
        json!(4),
        "model after system endpoints: {after}"
    );
    assert_eq!(after["cells"].as_array().map(Vec::len), Some(4), "{after}");
}

// AES67 `PUT /api/aes67/input` 的 `apply=true` 会在内容对齐后 `systemctl restart`；
// 该重启必须仍在 FLOW_LOCK 内。无锁时（旧实现把 guard move 进同步闭包，闭包结束即释放），
// 合并 apply 可以在重启尚未返回时完成并改写 model。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aes67_apply_restart_holds_flow_lock_against_merged_apply() {
    let state = support::TempStateDir::new("solve-merged-aes67-apply-restart-lock");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let restart_gate = Arc::new(RestartGate::default());
    let probe = Arc::new(RecordingSystemProbe::with_restart_gate(Arc::clone(
        &restart_gate,
    )));
    let probe_dyn: Arc<dyn SystemProbe> = probe.clone();
    let backend = JobManagerCalibration::new(state.path()).expect("calibration backend");
    let link: Arc<HostLink> = support::injected_link(Arc::clone(&transport));
    let mut server = support::spawn_at_with_service_link_and_system(
        state.path(),
        Arc::new(backend),
        link,
        probe_dyn,
        khaen_daemon::system::RestartPolicy::enabled(),
        khaen_daemon::system::engine_policy_from_value(None),
    )
    .await;
    server.sign_in().await;
    let job_id = run_solve_job(&server, &curve).await;

    let aes67_body = json!({
        "config": {
            "schema": "khaen-aes67-input/v1",
            "streams": [
                {"group": "239.69.1.1", "port": 5004, "payload_type": 96, "channels": 2, "map": [0, 1]}
            ]
        },
        "apply": true
    })
    .to_string();
    let put_fut = support::request_json(&server, "PUT", "/api/aes67/input", &aes67_body);
    tokio::pin!(put_fut);
    let gate_waiter = Arc::clone(&restart_gate);
    let waiter =
        tokio::task::spawn_blocking(move || gate_waiter.wait_until_entered(Duration::from_secs(8)));
    let entered = tokio::select! {
        response = &mut put_fut => {
            panic!(
                "AES67 PUT completed before its restart gate: {} {}",
                response.status,
                response.body_text()
            );
        }
        entered = waiter => entered.expect("restart gate waiter must not panic"),
    };
    assert!(entered, "AES67 apply did not reach restart while gate held");
    let after_sync_model: Value = serde_json::from_slice(
        &fs::read(state.path().join("model.json")).expect("model after sync"),
    )
    .expect("model after sync JSON");
    let version_after_sync = after_sync_model["version"]
        .as_u64()
        .expect("model version after AES67 sync");

    // PUT 正卡在 restart_rt_host（同步闭包已完成）；若锁已释放，合并 apply 可抢先完成。
    let merged_body = json!({ "job": job_id }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let merged_early = tokio::time::timeout(Duration::from_millis(300), &mut merged_fut)
        .await
        .ok()
        .map(|response| (response.status, response.body_text()));
    // 无论红绿都先放行重启闸门，避免把 AES67 PUT 永远卡在重启里。
    restart_gate.release();
    let put = put_fut.await;
    assert_eq!(
        put.status,
        200,
        "AES67 apply failed after restart gate release: {}",
        put.body_text()
    );
    let merged = if merged_early.is_some() {
        None
    } else {
        Some(merged_fut.await)
    };
    assert!(
        merged_early.is_none(),
        "merged apply finished while AES67 apply restart still held FLOW_LOCK: {merged_early:?}"
    );
    let merged = merged.expect("merged future must remain pending until gate release");
    assert_eq!(
        merged.status,
        422,
        "stale merged plan must be rejected only after AES67 apply (incl. restart) finishes: {}",
        merged.body_text()
    );
    // M1-07：最终合并编译复核把底层 compile/admission 拒绝包装为稳定码，
    // 同时保留 compile_code 与原字段，仍必须在 prepare/写盘前拒绝。
    assert_eq!(
        merged.json()["error"]["code"],
        json!("final_graph_compile_rejected"),
        "{}",
        merged.body_text()
    );
    assert_eq!(
        merged.json()["error"]["details"]["compile_code"],
        json!("invalid_range")
    );
    assert_eq!(
        merged.json()["error"]["details"]["prepare_called"],
        json!(false)
    );
    let final_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("final model"))
            .expect("final model JSON");
    assert_eq!(
        final_model["version"].as_u64(),
        Some(version_after_sync),
        "refused merged apply must not overwrite the AES67 sync result: {final_model}"
    );
    assert_eq!(
        final_model["cells"].as_array().map(Vec::len),
        Some(4),
        "AES67 sync result must keep its four model cells: {final_model}"
    );
    assert_eq!(
        probe.recorded(),
        vec!["restart:khaen-rt-host".to_string()],
        "AES67 apply must restart rt-host exactly once"
    );
}

// 旧的两阶段控制面写入（/api/prepare /api/commit /api/abort /api/surface /api/format /api/rollback）
// 也直接改 rt-host 草稿；必须与合并 apply/rollback 共用 FLOW_LOCK。否则在合并 apply 持有草稿到 commit 的窗口里，
// 这些请求可以覆盖或消费掉合并流程的草稿（commit/abort 甚至会让合并的 commit 拿到 token_invalid）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_apply_blocks_legacy_control_draft_endpoints() {
    use futures_util::stream::{FuturesUnordered, StreamExt};

    let state = support::TempStateDir::new("solve-merged-legacy-draft-flow-lock");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let gate = support::host_link_fake::OpGate::new();
    transport.gate_next_op("commit", std::sync::Arc::clone(&gate));
    let merged_body = json!({ "job": job_id }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let polled = tokio::time::timeout(Duration::from_millis(80), &mut merged_fut).await;
    assert!(
        polled.is_err(),
        "legacy control draft FLOW_LOCK: merged apply unexpectedly completed before the commit gate: {:?}",
        polled.map(|response| (response.status, response.body_text()))
    );
    let waiter = std::sync::Arc::clone(&gate);
    tokio::task::spawn_blocking(move || waiter.wait_until_reached())
        .await
        .expect("gate waiter must not panic");

    // 合并 apply 正卡在持有 FLOW_LOCK 的 commit 上；六个旧控制面写入必须全部等锁。
    let legacy: Vec<(&str, &str, &str, &str)> = vec![
        (
            "surface",
            "POST",
            "/api/surface",
            r#"{"surface":"format","data":{}}"#,
        ),
        ("format", "POST", "/api/format", r#"{"sample_rate":48000}"#),
        ("rollback", "POST", "/api/rollback", r#"{"target":1}"#),
        (
            "prepare",
            "POST",
            "/api/prepare",
            r#"{"plan_path":"/tmp/khaen-legacy-control.plan","plan_sha256":"deadbeef"}"#,
        ),
        (
            "commit",
            "POST",
            "/api/commit",
            r#"{"engine_token":"legacy-token"}"#,
        ),
        (
            "abort",
            "POST",
            "/api/abort",
            r#"{"engine_token":"legacy-token"}"#,
        ),
    ];
    let server_ref = &server;
    let mut pending = FuturesUnordered::new();
    for (name, method, path, body) in legacy {
        pending.push(async move {
            let response = support::request_json(server_ref, method, path, body).await;
            (name, response)
        });
    }
    let mut early = Vec::new();
    while let Ok(Some((name, response))) =
        tokio::time::timeout(Duration::from_millis(300), pending.next()).await
    {
        early.push((name, response.status, response.body_text()));
    }
    // 无论红绿都先放行闸门，避免断言失败时把合并 apply 永远留在 commit 闸门上。
    gate.release();
    assert!(
        early.is_empty(),
        "legacy control draft endpoint(s) completed while merged apply still held FLOW_LOCK: {early:?}"
    );
    let merged = merged_fut.await;
    assert_eq!(
        merged.status,
        200,
        "merged apply failed after gate release: {}",
        merged.body_text()
    );
    let mut completed = Vec::new();
    while let Some((name, response)) = pending.next().await {
        assert_eq!(
            response.status,
            200,
            "legacy {name} failed after FLOW_LOCK was released: {}",
            response.body_text()
        );
        completed.push(name);
    }
    completed.sort_unstable();
    assert_eq!(
        completed,
        vec!["abort", "commit", "format", "prepare", "rollback", "surface"],
        "every locked legacy control draft endpoint must complete after merged apply"
    );
    let after: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("model after"))
            .expect("model after JSON");
    assert_eq!(
        after["version"],
        json!(4),
        "merged apply result must survive: {after}"
    );
    assert_eq!(after["cells"].as_array().map(Vec::len), Some(4), "{after}");
}

// 总音量/静音意图与通道编辑一样直接写 model（不涨 version）；必须与合并 apply 共用
// FLOW_LOCK。无锁时 volume/mute 在合并持锁窗口内完成，随后被合并基于旧快照的 save 覆盖。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_apply_and_volume_mute_serialize_without_losing_model_fields() {
    let state = support::TempStateDir::new("solve-merged-rollback-volume-mute-race");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    let gate = support::host_link_fake::OpGate::new();
    transport.gate_next_op("commit", std::sync::Arc::clone(&gate));
    let merged_body = json!({ "job": job_id }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let polled = tokio::time::timeout(std::time::Duration::from_millis(80), &mut merged_fut).await;
    assert!(
        polled.is_err(),
        "volume/mute vs merged apply FLOW_LOCK: merged apply unexpectedly completed before the commit gate: {:?}",
        polled.map(|response| (response.status, response.body_text()))
    );
    let waiter = std::sync::Arc::clone(&gate);
    tokio::task::spawn_blocking(move || waiter.wait_until_reached())
        .await
        .expect("gate waiter must not panic");

    let volume_fut = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-12.0}"#);
    tokio::pin!(volume_fut);
    let early_volume = tokio::time::timeout(std::time::Duration::from_millis(300), &mut volume_fut)
        .await
        .ok();
    let volume_finished_early = early_volume
        .as_ref()
        .map(|response| (response.status, response.body_text()));

    let mute_fut = support::request_json(&server, "POST", "/api/mute", r#"{"mute":true}"#);
    tokio::pin!(mute_fut);
    let early_mute = tokio::time::timeout(std::time::Duration::from_millis(300), &mut mute_fut)
        .await
        .ok();
    let mute_finished_early = early_mute
        .as_ref()
        .map(|response| (response.status, response.body_text()));

    gate.release();
    let merged = merged_fut.await;
    let volume = match early_volume {
        Some(response) => response,
        None => volume_fut.await,
    };
    let muted = match early_mute {
        Some(response) => response,
        None => mute_fut.await,
    };
    assert_eq!(
        merged.status,
        200,
        "merged apply failed after gate release: {}",
        merged.body_text()
    );
    assert_eq!(
        volume.status,
        200,
        "volume write failed: {}",
        volume.body_text()
    );
    assert_eq!(
        muted.status,
        200,
        "mute write failed: {}",
        muted.body_text()
    );
    assert!(
        volume_finished_early.is_none(),
        "volume write completed while merged apply still held the flow lock (lost-update window): {volume_finished_early:?}"
    );
    assert!(
        mute_finished_early.is_none(),
        "mute write completed while merged apply still held the flow lock (lost-update window): {mute_finished_early:?}"
    );

    let final_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("final model"))
            .expect("final model JSON");
    assert_eq!(
        final_model["version"],
        json!(4),
        "volume/mute must not bump the plan version: {final_model}"
    );
    assert_eq!(
        final_model["master_volume_db"],
        json!(-12.0),
        "the volume write must survive the concurrent merged apply: {final_model}"
    );
    assert_eq!(
        final_model["desired_mute"],
        json!(true),
        "the mute intent must survive the concurrent merged apply: {final_model}"
    );
    assert_eq!(
        final_model["cells"].as_array().map(Vec::len),
        Some(4),
        "merged routing cells must survive: {final_model}"
    );
    let artifact_path = state.path().join("calibration/apply-plan.json");
    let artifact_before = fs::read(&artifact_path).expect("merged artifact must exist");

    // model_after_sha256：音量/静音不涨 version 但改变 model 字节，旧快照回滚必须拒绝。
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rollback.status,
        409,
        "rollback after volume/mute writes must be refused: {}",
        rollback.body_text()
    );
    assert_eq!(
        rollback.json()["error"]["code"],
        json!("rollback_unavailable"),
        "{}",
        rollback.body_text()
    );
    let model_after: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("model after"))
            .expect("model after JSON");
    assert_eq!(
        model_after["master_volume_db"],
        json!(-12.0),
        "refused rollback must keep the volume write: {model_after}"
    );
    assert_eq!(
        model_after["desired_mute"],
        json!(true),
        "refused rollback must keep the mute intent: {model_after}"
    );
    assert_eq!(
        model_after["cells"].as_array().map(Vec::len),
        Some(4),
        "refused rollback must keep the merged routing cells: {model_after}"
    );
    assert_eq!(
        fs::read(&artifact_path).expect("artifact after refused rollback"),
        artifact_before,
        "refused rollback must keep the merged calibration artifact"
    );
    let job_after = get_job(&server, &job_id).await;
    assert_eq!(
        job_after["job"]["apply_state"],
        json!("not_applied"),
        "{job_after}"
    );
    assert_eq!(job_after["job"]["applied"], json!(false), "{job_after}");
}

// 音频档案 commit 会读 model 快照、同步角色再保存（失败还可能回滚整份 model）；
// 必须与合并 apply 共用 FLOW_LOCK，不能把合并刚写入的 model/快照覆盖成操作前版本。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_merged_apply_and_audio_profile_commit_serialize_without_losing_roles() {
    let state = support::TempStateDir::new("solve-merged-rollback-profile-race");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let seeded = serde_json::to_vec_pretty(&merged_rollback_model()).expect("model json");
    fs::write(state.path().join("model.json"), &seeded).expect("seed model");

    let mut rt_status = support::host_link_fake::rt_status_document();
    rt_status["actual_version"] = json!(7);
    let transport = support::host_link_fake::FakeTransport::with_rt_status_and_channels(
        rt_status,
        merged_rollback_channels_status(),
    );
    let server = spawn_solve_apply_daemon(&state, std::sync::Arc::clone(&transport)).await;
    let job_id = run_solve_job(&server, &curve).await;

    // 默认 profile（22 行，只启用 DAC0/1）提交时会把 DAC2/3 的模型角色从 C/Sub 清成 None。
    // prepare 纯内存、不碰 model；先把 token 拿到，随后在合并持锁窗口内发 commit。
    let profile = khaen_daemon::audio_profile::AudioProfile::default().to_json();
    let prepared = support::request_json(
        &server,
        "PUT",
        "/api/audio-profile",
        &json!({ "stage": "prepare", "profile": profile }).to_string(),
    )
    .await;
    assert_eq!(
        prepared.status,
        200,
        "audio-profile prepare failed: {}",
        prepared.body_text()
    );
    let token = prepared.json()["token"]
        .as_str()
        .expect("profile prepare token")
        .to_string();

    let gate = support::host_link_fake::OpGate::new();
    transport.gate_next_op("commit", std::sync::Arc::clone(&gate));
    let merged_body = json!({ "job": job_id }).to_string();
    let merged_fut = support::request_json(&server, "POST", "/api/model/calibration", &merged_body);
    tokio::pin!(merged_fut);
    let polled = tokio::time::timeout(std::time::Duration::from_millis(80), &mut merged_fut).await;
    assert!(
        polled.is_err(),
        "audio-profile commit vs merged apply FLOW_LOCK: merged apply unexpectedly completed before the commit gate: {:?}",
        polled.map(|response| (response.status, response.body_text()))
    );
    let waiter = std::sync::Arc::clone(&gate);
    tokio::task::spawn_blocking(move || waiter.wait_until_reached())
        .await
        .expect("gate waiter must not panic");

    let commit_body = json!({ "stage": "commit", "token": token }).to_string();
    let commit_fut = support::request_json(&server, "PUT", "/api/audio-profile", &commit_body);
    tokio::pin!(commit_fut);
    let early_commit = tokio::time::timeout(std::time::Duration::from_millis(300), &mut commit_fut)
        .await
        .ok();
    let commit_finished_early = early_commit
        .as_ref()
        .map(|response| (response.status, response.body_text()));

    gate.release();
    let merged = merged_fut.await;
    let committed = match early_commit {
        Some(response) => response,
        None => commit_fut.await,
    };
    assert_eq!(
        merged.status,
        200,
        "merged apply failed after gate release: {}",
        merged.body_text()
    );
    assert_eq!(
        committed.status,
        200,
        "audio-profile commit failed: {}",
        committed.body_text()
    );
    assert!(
        commit_finished_early.is_none(),
        "audio-profile commit completed while merged apply still held the flow lock (lost-update window): {commit_finished_early:?}"
    );
    assert_eq!(
        committed.json()["revision"],
        json!(1),
        "{}",
        committed.body_text()
    );
    assert_eq!(
        committed.json()["model_sync"]["roles_written"],
        json!(2),
        "the profile commit must write the two role changes: {}",
        committed.body_text()
    );
    assert!(
        state.path().join("audio-profile.json").exists(),
        "audio-profile.json must be saved after the serialized commit"
    );

    let final_model: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("final model"))
            .expect("final model JSON");
    assert_eq!(
        final_model["version"],
        json!(4),
        "audio-profile commit must not bump the plan version: {final_model}"
    );
    assert_eq!(
        final_model["channels"][2]["role"],
        Value::Null,
        "the profile role sync (C -> None) must survive the concurrent merged apply: {final_model}"
    );
    assert_eq!(
        final_model["channels"][3]["role"],
        Value::Null,
        "the profile role sync (Sub -> None) must survive the concurrent merged apply: {final_model}"
    );
    assert_eq!(
        final_model["cells"].as_array().map(Vec::len),
        Some(4),
        "audio-profile commit: merged routing cells must survive: {final_model}"
    );
    let artifact_path = state.path().join("calibration/apply-plan.json");
    let artifact_before = fs::read(&artifact_path).expect("merged artifact must exist");

    // 角色同步不涨 version 但改变 model 字节：hash 校验必须让旧合并快照回滚 409。
    let rollback =
        support::request_json(&server, "POST", &format!("{JOBS}/{job_id}/rollback"), "{}").await;
    assert_eq!(
        rollback.status,
        409,
        "rollback after profile role sync must be refused: {}",
        rollback.body_text()
    );
    assert_eq!(
        rollback.json()["error"]["code"],
        json!("rollback_unavailable"),
        "{}",
        rollback.body_text()
    );
    assert_eq!(
        fs::read(&artifact_path).expect("artifact after refused rollback"),
        artifact_before,
        "refused rollback must keep the merged calibration artifact"
    );
    let after: Value =
        serde_json::from_slice(&fs::read(state.path().join("model.json")).expect("model after"))
            .expect("model after JSON");
    assert_eq!(after["version"], json!(4), "{after}");
    assert_eq!(after["channels"][2]["role"], Value::Null, "{after}");
    let job_after = get_job(&server, &job_id).await;
    assert_eq!(
        job_after["job"]["apply_state"],
        json!("not_applied"),
        "{job_after}"
    );
    assert_eq!(job_after["job"]["applied"], json!(false), "{job_after}");
}

// ---------------------------------------------------------------------------
// M2-03: solve job detail exposes the real multi-group mapping preview
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn solve_job_detail_exposes_real_dedicated_override_mapping_preview_through_http() {
    let state = support::TempStateDir::new("solve-job-group-preview");
    let (_layout, front_curve) = prepare_solve_project(state.path(), "demo");
    let project_dir = state.path().join("projects").join("demo");
    let layout = derivation().layout.expect("2.0 layout");
    let all_curve = default_curve_group(&project_dir, "all", &layout);
    let server = spawn_solve_daemon(&state).await;
    let mut body = solve_body("demo", "front", &front_curve);
    body["inputs"]["group_curves"] = json!({
        "front": front_curve,
        "all": all_curve,
    });
    let created = create_solve_job(&server, &body).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let detail = wait_solve_terminal(&server, &job_id).await;
    assert_eq!(detail["job"]["status"], json!("succeeded"), "{detail}");
    // 旧字段仍在：detail.solve 的 verdict/solution/plan 不因加法字段被替换。
    assert!(detail["solve"]["verdict"].is_string(), "{detail}");
    assert_eq!(detail["solve"]["solution"]["name"], json!("solution.json"));
    let preview = &detail["solve"]["group_mapping_preview"];
    assert_eq!(
        preview["declared_groups"],
        json!(["all", "front"]),
        "{detail}"
    );
    let channels = preview["channels"]
        .as_array()
        .unwrap_or_else(|| panic!("preview channels array missing: {detail}"));
    assert_eq!(channels.len(), 2, "{detail}");
    for (index, channel) in channels.iter().enumerate() {
        let dac = u16::try_from(index).expect("small DAC");
        assert_eq!(
            channel,
            &json!({
                "dac": dac,
                "name": format!("CH{dac}"),
                "assigned_group": "front",
                "curve_id": front_curve,
                "fit_executed": true,
                "selection_reason": "explicit_specific",
                "is_dedicated_override": true,
                "overrides_all": true,
            }),
            "both measured channels are in front and all; dedicated front overrides all: {detail}"
        );
    }
    assert_eq!(preview["unprocessed_channels"], json!([]), "{detail}");
}

// ---------------------------------------------------------------------------
// 5) 单点 + 总延迟预算 → 预算驱动混合相位 FIR（D-62）
// ---------------------------------------------------------------------------

/// 逐座位报告里每条 BandMetrics 必须是 4 个标准频带且所有数值字段有限
/// （非有限值会序列化为 null，`as_f64` 即为 None）。
fn assert_position_band_metrics_finite(position: &Value, context: &str) {
    let metrics = position["metrics"]
        .as_array()
        .unwrap_or_else(|| panic!("{context}: position_reports[].metrics 必须是数组：{position}"));
    assert_eq!(
        metrics.len(),
        4,
        "{context}: evaluate_system 必须给出 4 个标准频带：{position}"
    );
    let expected_names = ["LF 25-150", "Xover 150-250", "HF 250-16k", "Full 25-16k"];
    for (band, expected) in metrics.iter().zip(expected_names) {
        assert_eq!(
            band["name"],
            json!(expected),
            "{context}: 频带顺序/名称必须稳定：{position}"
        );
        let f_lo = band["f_lo_hz"]
            .as_f64()
            .unwrap_or_else(|| panic!("{context}: {expected}.f_lo_hz 必须是有限数值：{band}"));
        let f_hi = band["f_hi_hz"]
            .as_f64()
            .unwrap_or_else(|| panic!("{context}: {expected}.f_hi_hz 必须是有限数值：{band}"));
        assert!(
            f_lo.is_finite() && f_hi.is_finite() && f_lo < f_hi,
            "{context}: {expected} 频带边界必须有限且递增：{band}"
        );
        for field in [
            "rms_complex_err_db",
            "ref_rms_complex_err_db",
            "avg_mag_dev_mean_db",
            "avg_mag_dev_max_db",
            "mag_mean_abs_dev_db",
            "mag_max_abs_dev_db",
            "phase_rms_err_deg",
            "spatial_std_mean_db",
            "spatial_std_max_db",
            "mean_group_delay_ms",
            "max_group_delay_ms",
        ] {
            let value = band[field].as_f64().unwrap_or_else(|| {
                panic!("{context}: {expected}.{field} 必须是有限数值（非有限值应为 null）：{band}")
            });
            assert!(
                value.is_finite(),
                "{context}: {expected}.{field} 必须是有限数值：{band}"
            );
        }
    }
}

/// 取一条 position_report 指定频带的 rms_complex_err_db（必须存在且有限）。
fn position_band_rms(position: &Value, band_name: &str) -> f64 {
    position["metrics"]
        .as_array()
        .expect("metrics array")
        .iter()
        .find(|band| band["name"] == json!(band_name))
        .unwrap_or_else(|| panic!("频带 {band_name} 缺失：{position}"))["rms_complex_err_db"]
        .as_f64()
        .unwrap_or_else(|| panic!("{band_name}.rms_complex_err_db 必须是有限数值：{position}"))
}

/// 逐测点逐频带的单行审计输出（测试加 --nocapture 可见）。
fn position_reports_audit_line(reports: &[Value]) -> String {
    let mut line = String::from("position_reports:");
    for report in reports {
        let bands = report["metrics"]
            .as_array()
            .expect("metrics array")
            .iter()
            .map(|band| {
                format!(
                    "{}: rms_complex_err_db={} avg_mag_dev_mean_db={} phase_rms_err_deg={}",
                    band["name"].as_str().unwrap_or("?"),
                    band["rms_complex_err_db"],
                    band["avg_mag_dev_mean_db"],
                    band["phase_rms_err_deg"]
                )
            })
            .collect::<Vec<String>>()
            .join("; ");
        line.push_str(&format!(
            " | id={} label={:?} role={} optimization_role={} is_reference={} weight={} [{}]",
            report["position_id"],
            report["label"].as_str().unwrap_or("?"),
            report["role"].as_str().unwrap_or("?"),
            report["optimization_role"].as_str().unwrap_or("?"),
            report["is_reference"],
            report["weight"],
            bands
        ));
    }
    line
}

/// 断言浮点汇总字段与基准值一致（同一 f64 写入再读出，允许极小打印误差）。
fn assert_close(actual: &Value, expected: f64, context: &str) {
    let value = actual
        .as_f64()
        .unwrap_or_else(|| panic!("{context}: 期望数值，得到 {actual}"));
    assert!(
        (value - expected).abs() <= 1e-9,
        "{context}: 实际 {value} 与期望 {expected} 不一致"
    );
}

/// 只读增益/求解器余量披露：逐 HF lane scale→dB 对齐、上限/容差与解释性边界字段必须如实存在。
fn assert_gain_headroom_disclosure(design: &Value, expected_hf_lanes: usize) {
    let disclosure = &design["gain_headroom_disclosure"];
    assert!(
        disclosure.is_object(),
        "design.gain_headroom_disclosure 必须是对象：{design}"
    );
    let scales = disclosure["hf_lane_scales_linear"]
        .as_array()
        .unwrap_or_else(|| panic!("hf_lane_scales_linear 必须是数组：{disclosure}"));
    let gains = disclosure["hf_lane_gain_db"]
        .as_array()
        .unwrap_or_else(|| panic!("hf_lane_gain_db 必须是数组：{disclosure}"));
    assert_eq!(
        scales.len(),
        expected_hf_lanes,
        "逐 HF lane 线性增益数量必须等于 HF lane 数：{disclosure}"
    );
    assert_eq!(
        gains.len(),
        expected_hf_lanes,
        "逐 HF lane dB 增益数量必须等于 HF lane 数：{disclosure}"
    );
    for (lane, (scale, gain)) in scales.iter().zip(gains.iter()).enumerate() {
        let scale = scale
            .as_f64()
            .unwrap_or_else(|| panic!("lane {lane} scale 不是数值：{disclosure}"));
        assert!(
            scale.is_finite() && scale > 0.0,
            "lane {lane} 线性增益必须有限且为正：{scale}"
        );
        let gain = gain
            .as_f64()
            .unwrap_or_else(|| panic!("lane {lane} dB 增益不是数值：{disclosure}"));
        assert!(gain.is_finite(), "lane {lane} dB 增益必须有限：{gain}");
        let expected_db = 20.0 * scale.log10();
        assert!(
            (gain - expected_db).abs() <= 1e-9,
            "lane {lane} dB 增益 {gain} 必须等于 20log10({scale})={expected_db}"
        );
        let margin = disclosure["hf_lane_gain_margin_db"]
            .as_array()
            .and_then(|m| m.get(lane))
            .and_then(Value::as_f64)
            .unwrap_or_else(|| {
                panic!("lane {lane} hf_lane_gain_margin_db 必须是数值：{disclosure}")
            });
        assert!(
            (margin - (18.0 - gain)).abs() <= 1e-9,
            "lane {lane} 余量 {margin} 必须等于 hf_max_gain_db_cap - gain = {}",
            18.0 - gain
        );
    }
    assert_eq!(
        disclosure["hf_over_solver_cap_lanes"],
        json!([]),
        "所有 lane 在 HF 求解器上限内时越界 lane 列表必须为空：{disclosure}"
    );
    assert_eq!(
        disclosure["hf_max_gain_db_cap"],
        json!(18.0),
        "hf_max_gain_db_cap 必须来自 Weights::default_for 的 18 dB：{disclosure}"
    );
    assert_eq!(
        disclosure["hf_lanes_within_solver_cap"],
        json!(true),
        "所有 lane scale 必须落在 HF 求解器 18 dB 上限内：{disclosure}"
    );
    assert_eq!(
        disclosure["lf_max_gain_db_cap"],
        json!(24.0),
        "lf_max_gain_db_cap 必须来自 Weights::default_for 的 24 dB：{disclosure}"
    );
    let lf_gain = disclosure["lf_mimo_max_gain_db"]
        .as_f64()
        .unwrap_or_else(|| {
            panic!("有效预算设计必须记录 lf_mimo_max_gain_db 有限数值：{disclosure}")
        });
    assert!(
        lf_gain.is_finite(),
        "lf_mimo_max_gain_db 必须有限：{lf_gain}"
    );
    assert!(
        lf_gain <= 24.0 + 0.2 + 1e-6,
        "lf_mimo_max_gain_db {lf_gain} 不得超过 24 + 0.2 dB 硬约束容差"
    );
    assert_eq!(
        disclosure["lf_cap_tolerance_db"],
        json!(0.2),
        "lf_cap_tolerance_db 必须披露 lf_mimo 硬约束的 0.2 dB 容差：{disclosure}"
    );
    assert_eq!(
        disclosure["lf_within_solver_cap"],
        json!(true),
        "最终 LF 解必须落在求解器上限 + 0.2 dB 内：{disclosure}"
    );
    let lf_margin = disclosure["lf_mimo_gain_margin_db"]
        .as_f64()
        .unwrap_or_else(|| panic!("lf_mimo_gain_margin_db 必须是数值：{disclosure}"));
    assert!(
        (lf_margin - (24.2 - lf_gain)).abs() <= 1e-9 && lf_margin >= 0.0,
        "LF MIMO 余量 {lf_margin} 必须等于 24 + 0.2 - {lf_gain} 且非负"
    );
    assert_eq!(
        disclosure["lf_over_solver_cap"],
        json!(false),
        "上限内 LF 解 lf_over_solver_cap 必须为 false：{disclosure}"
    );
    let source = disclosure["source"]
        .as_str()
        .unwrap_or_else(|| panic!("source 必须是字符串：{disclosure}"));
    assert!(
        source.contains("single_point_budget")
            && source.contains("1 kHz")
            && source.contains("HF FIR")
            && source.contains("LF MIMO")
            && source.contains("0.2"),
        "source 必须说明数据来源、1 kHz 归零缩放、导出 FIR 与 0.2 dB 硬约束容差：{source}"
    );
    let interpretation = disclosure["interpretation"]
        .as_str()
        .unwrap_or_else(|| panic!("interpretation 必须是字符串：{disclosure}"));
    assert!(
        interpretation.contains("非实测")
            && interpretation.contains("不是 SPL")
            && interpretation.contains("驱动余量")
            && interpretation.contains("不能证明")
            && interpretation.contains("不过载")
            && interpretation.contains("不改变优化目标、候选排序或门控")
            && interpretation.contains("不是 Dirac"),
        "interpretation 必须说明非实测、不是 SPL/驱动余量、不能证明不过载、不改变优化/排序/门控、不是 Dirac：{interpretation}"
    );
    assert_eq!(
        design["hf_lane_gain_db"], disclosure["hf_lane_gain_db"],
        "design 顶层 hf_lane_gain_db 必须与 gain_headroom_disclosure 一致：{design}"
    );
    assert_eq!(
        design["lf_mimo_max_gain_db"], disclosure["lf_mimo_max_gain_db"],
        "design 顶层 lf_mimo_max_gain_db 必须与 gain_headroom_disclosure 一致：{design}"
    );
}

/// 参考位显式标记的公共断言：design 顶层 reference_position_id /
/// reference_position_design_index / reference_position_definition 与
/// position_reports[].is_reference 必须一致，validation/holdout 永不获得参考位标记。
fn assert_reference_position_markers(design: &Value, expected_id: &str, expected_index: usize) {
    assert_eq!(
        design["reference_position_id"],
        json!(expected_id),
        "design.reference_position_id 必须指向参考 design 位置 id：{design}"
    );
    assert_eq!(
        design["reference_position_design_index"],
        json!(expected_index),
        "design.reference_position_design_index 必须为参考位在 design 位置中的 0-based 序号：{design}"
    );
    let definition = design["reference_position_definition"]
        .as_str()
        .expect("design.reference_position_definition 必须是字符串");
    assert!(
        definition.contains("highest-weight design position")
            && definition.contains("ties broken by earliest order")
            && definition.contains("zero-weight design positions first")
            && definition.contains("validation/holdout positions never receive reference status"),
        "reference_position_definition 必须准确说明参考位口径与 validation/holdout 永不获得参考位：{definition}"
    );
    let reports = design["position_reports"]
        .as_array()
        .expect("design.position_reports 必须是数组");
    let mut reference_ids: Vec<&str> = Vec::new();
    for report in reports {
        assert!(
            report["is_reference"].is_boolean(),
            "position_reports[].is_reference 必须是布尔：{report}"
        );
        if report["is_reference"] == json!(true) {
            reference_ids.push(
                report["position_id"]
                    .as_str()
                    .expect("position_reports[].position_id 必须是字符串"),
            );
        }
        if report["role"] == json!("validation")
            || report["optimization_role"] == json!("validation_holdout")
        {
            assert_eq!(
                report["is_reference"],
                json!(false),
                "validation/holdout 测点永不获得参考位标记：{report}"
            );
        }
        if report["position_id"] == json!(expected_id) {
            assert_eq!(
                report["optimization_role"],
                json!("design"),
                "参考位必须是 design 位置：{report}"
            );
        }
    }
    assert_eq!(
        reference_ids,
        vec![expected_id],
        "position_reports 中必须恰好一个测点 is_reference=true 且等于 reference_position_id：{design}"
    );
}

/// 单点路径：design.position_reports 恰好 1 条 single-point（optimization_role=design），
/// 4 频带指标有限；无 validation holdout 时汇总字段必须如实为 null。
/// Dirac 峰前预响应基线只读披露：角色窗口取自 ChannelRole 真值；实际应用窗口/内部阈值/
/// 最差预响应必须与 design.gate 逐字段一致；语义是时间窗约束/评价基线，不是总延迟档，
/// 内部阈值不是 Dirac 认证，全部为模型预测/合成夹具而非实测。
fn assert_support_fallback_disclosure(design: &Value) {
    let support = &design["support_fallback"];
    assert_eq!(support["modeled"], json!(false));
    assert_eq!(support["withdrawable_support_lanes_wired"], json!(false));
    assert_eq!(support["pressure_redistribution_modeled"], json!(false));
    assert_eq!(support["headroom_overload_check_modeled"], json!(false));
    let disclosure = support["disclosure"]
        .as_str()
        .expect("support_fallback.disclosure 必须是字符串");
    assert!(
        disclosure.contains("NOT_WIRED")
            && disclosure.contains("不宣称")
            && disclosure.contains("不改变优化/排序/预算/门控"),
        "support_fallback.disclosure 必须如实说明未接线边界：{disclosure}"
    );
}

fn assert_dirac_baseline_reference(design: &Value) {
    let reference = &design["dirac_baseline_reference"];
    assert!(
        reference.is_object(),
        "design.dirac_baseline_reference 必须是对象：{reference}"
    );
    let role_windows = &reference["role_pre_ringing_windows_ms"];
    assert_eq!(
        role_windows.as_object().map(|windows| windows.len()),
        Some(3),
        "role_pre_ringing_windows_ms 必须恰好含 main/support/sub 三个键：{role_windows}"
    );
    assert_eq!(
        role_windows["main"],
        json!(ChannelRole::Main.dirac_pre_ringing_window_ms()),
        "role_pre_ringing_windows_ms.main 必须来自 ChannelRole::Main 真值：{role_windows}"
    );
    assert_eq!(
        role_windows["support"],
        json!(ChannelRole::Support.dirac_pre_ringing_window_ms()),
        "role_pre_ringing_windows_ms.support 必须来自 ChannelRole::Support 真值：{role_windows}"
    );
    assert_eq!(
        role_windows["sub"],
        json!(ChannelRole::Sub.dirac_pre_ringing_window_ms()),
        "role_pre_ringing_windows_ms.sub 必须来自 ChannelRole::Sub 真值：{role_windows}"
    );
    assert_eq!(
        role_windows["main"],
        json!(2.0),
        "Main 前振铃时间窗必须为 2 ms：{role_windows}"
    );
    assert_eq!(
        role_windows["support"],
        json!(5.0),
        "Support 前振铃时间窗必须为 5 ms：{role_windows}"
    );
    assert_eq!(
        role_windows["sub"],
        json!(15.0),
        "Sub 前振铃时间窗必须为 15 ms：{role_windows}"
    );

    let gate = &design["gate"];
    let lane_gates = gate["lane_gates"]
        .as_array()
        .unwrap_or_else(|| panic!("design.gate.lane_gates 必须是数组：{gate}"));
    assert!(!lane_gates.is_empty(), "lane_gates 不能为空：{gate}");
    let target_hf_lanes = design["target_mapping"]["hf_lanes"]
        .as_array()
        .unwrap_or_else(|| panic!("target_mapping.hf_lanes 必须是数组：{design}"));
    assert_eq!(
        target_hf_lanes.len(),
        lane_gates.len(),
        "dirac 逐 lane 数组顺序必须与 target_mapping.hf_lanes 的 HF lane 数一致：{reference}"
    );
    let roles_by_lane: Vec<String> = lane_gates
        .iter()
        .map(|g| {
            g["role"]
                .as_str()
                .unwrap_or_else(|| panic!("lane_gate.role 必须是字符串：{g}"))
                .to_string()
        })
        .collect();
    let windows_by_lane: Vec<f64> = lane_gates
        .iter()
        .map(|g| {
            g["window_ms"]
                .as_f64()
                .unwrap_or_else(|| panic!("lane_gate.window_ms 必须是数值：{g}"))
        })
        .collect();
    for (lane, g) in lane_gates.iter().enumerate() {
        let expected = match roles_by_lane[lane].as_str() {
            "main" => ChannelRole::Main.dirac_pre_ringing_window_ms(),
            "support" => ChannelRole::Support.dirac_pre_ringing_window_ms(),
            "sub" => ChannelRole::Sub.dirac_pre_ringing_window_ms(),
            other => panic!("未知 lane 角色 {other}: {g}"),
        };
        assert_eq!(
            windows_by_lane[lane], expected,
            "lane_gate.window_ms 必须等于该 lane 角色窗口真值：{g}"
        );
    }
    assert_eq!(
        reference["applied_design_roles_by_hf_lane"],
        json!(roles_by_lane),
        "applied_design_roles_by_hf_lane 必须逐 lane 等于 gate.lane_gates[].role（顺序同 target_mapping.hf_lanes）：{reference}"
    );
    assert_eq!(
        reference["applied_pre_ringing_window_ms_by_hf_lane"],
        json!(windows_by_lane),
        "applied_pre_ringing_window_ms_by_hf_lane 必须逐 lane 等于 gate.lane_gates[].window_ms：{reference}"
    );
    let all_roles_same = roles_by_lane.iter().all(|role| role == &roles_by_lane[0]);
    let all_windows_same = windows_by_lane
        .iter()
        .all(|window| (window - windows_by_lane[0]).abs() <= 1e-9);
    if all_roles_same {
        assert_eq!(
            reference["applied_design_role"],
            json!(roles_by_lane[0]),
            "所有 HF lane 角色相同时 applied_design_role 必须等于该标签：{reference}"
        );
    } else {
        assert_eq!(
            reference["applied_design_role"],
            json!("per_lane"),
            "HF lane 角色混合时 applied_design_role 必须为 per_lane：{reference}"
        );
    }
    if all_windows_same {
        assert_eq!(
            reference["applied_pre_ringing_window_ms"],
            json!(windows_by_lane[0]),
            "所有 HF lane 窗口相同时 applied_pre_ringing_window_ms 必须等于该数值：{reference}"
        );
    } else {
        assert!(
            reference["applied_pre_ringing_window_ms"].is_null(),
            "HF lane 窗口混合时 applied_pre_ringing_window_ms 必须为 null（不得把单一窗口误报为全局实际）：{reference}"
        );
    }
    let report_role = design["selected_candidate"]["report"]["role"]
        .as_str()
        .expect("selected_candidate.report.role 必须是字符串");
    assert!(
        report_role == reference["applied_design_role"]
            || report_role == "per_lane",
        "selected_candidate.report.role 必须为 applied_design_role 或 per_lane：{reference} / report={report_role}"
    );
    assert_eq!(
        gate["window_ms"],
        json!(2.0),
        "design.gate.window_ms 仍是候选名义 Main 窗口 2 ms（逐 lane 实际窗口见 lane_gates）：{gate}"
    );
    if all_windows_same {
        assert_eq!(
            reference["applied_pre_ringing_window_ms"], gate["window_ms"],
            "单窗口时 applied_pre_ringing_window_ms 必须等于 design.gate.window_ms：{reference} / {gate}"
        );
    }
    let group_role_mapping = &reference["group_role_mapping"];
    assert!(
        group_role_mapping.is_object(),
        "group_role_mapping 必须是对象：{reference}"
    );
    for key in [
        "front",
        "surround",
        "height",
        "sub",
        "custom",
        "all",
        "unknown_or_unassigned",
    ] {
        assert!(
            group_role_mapping[key].as_str().is_some(),
            "group_role_mapping.{key} 必须是非空字符串文案：{group_role_mapping}"
        );
    }
    let front_mapping = group_role_mapping["front"].as_str().unwrap();
    assert!(
        front_mapping.contains("main") && front_mapping.contains("2"),
        "front 必须映射 main 2 ms：{front_mapping}"
    );
    for key in ["surround", "height"] {
        let mapping = group_role_mapping[key].as_str().unwrap();
        assert!(
            mapping.contains("support") && mapping.contains("5"),
            "{key} 必须映射 support 5 ms：{mapping}"
        );
    }
    let sub_mapping = group_role_mapping["sub"].as_str().unwrap();
    assert!(
        sub_mapping.contains("sub")
            && (sub_mapping.contains("not in HF") || sub_mapping.contains("LF-only")),
        "sub 必须披露为 LF-only / 不在 HF 门：{sub_mapping}"
    );
    for key in ["custom", "all", "unknown_or_unassigned"] {
        let mapping = group_role_mapping[key].as_str().unwrap();
        assert!(
            mapping.contains("main") && mapping.contains("conservative"),
            "{key} 必须披露为保守回退 main：{mapping}"
        );
    }
    assert_eq!(
        reference["solver_pre_ringing_threshold_db"],
        gate["pre_ringing_threshold_db"],
        "solver_pre_ringing_threshold_db 必须等于 design.gate.pre_ringing_threshold_db：{reference} / {gate}"
    );
    assert_eq!(
        reference["solver_pre_ringing_threshold_db"],
        json!(-40.0),
        "当前内部前振铃阈值必须为 -40 dB：{reference}"
    );
    for key in [
        "worst_pre_peak_db",
        "worst_pre_energy_db",
        "worst_pre_margin_db",
    ] {
        assert_eq!(
            reference[key], gate[key],
            "dirac_baseline_reference.{key} 必须与 design.gate.{key} 一致（同为 null 或数值）：{reference} / {gate}"
        );
    }
    assert_eq!(
        reference["met_gate"], gate["met_gate"],
        "dirac_baseline_reference.met_gate 必须与 design.gate.met_gate 一致：{reference} / {gate}"
    );
    assert_eq!(
        reference["gate_is_internal_only"],
        json!(true),
        "dirac_baseline_reference.gate_is_internal_only 必须为 true：{reference}"
    );
    assert_eq!(
        reference["dirac_qualified"],
        json!(false),
        "dirac_baseline_reference.dirac_qualified 必须为 false（未认证 Dirac）：{reference}"
    );
    assert_eq!(
        reference["windows_are_time_windows_not_latency_presets"],
        json!(true),
        "dirac_baseline_reference.windows_are_time_windows_not_latency_presets 必须为 true：{reference}"
    );

    let applies_to = reference["applies_to"]
        .as_str()
        .expect("dirac_baseline_reference.applies_to 必须是字符串");
    assert!(
        applies_to.contains("HF")
            && applies_to.contains("per-lane role selection now implemented")
            && applies_to.contains("front -> Main 2 ms")
            && applies_to.contains("surround/height -> Support 5 ms")
            && applies_to.contains("LF MIMO")
            && applies_to.contains("Bass Control")
            && applies_to.contains("custom/all")
            && !applies_to.contains("per-lane role selection not implemented")
            && applies_to.contains("只读披露")
            && applies_to.contains("不改变优化/门控/候选排序"),
        "applies_to 必须说明逐 lane 角色窗口已实现（front main 2 ms、surround/height support 5 ms）、sub 只走 LF MIMO/Bass Control、custom/all 保守回退且只读：{applies_to}"
    );

    let interpretation = reference["interpretation"]
        .as_str()
        .expect("dirac_baseline_reference.interpretation 必须是字符串");
    assert!(
        interpretation.contains("Dirac")
            && interpretation.contains("时间窗")
            && interpretation.contains("不是总延迟档")
            && interpretation.contains("not total-latency presets")
            && interpretation.contains("内部阈值")
            && interpretation.contains("internal threshold")
            && interpretation.contains("非实测")
            && interpretation.contains("not measurements")
            && interpretation.contains("不是 Dirac 认证")
            && interpretation.contains("不表示整体效果超过 Dirac")
            && interpretation.contains("未做真实 Dirac 对照")
            && interpretation.contains("不改变优化、门控或候选排序"),
        "interpretation 必须区分时间窗约束与总延迟档、说明内部阈值仅披露/候选评价、不认证 Dirac、未对照真实 Dirac、全部非实测且不改变优化/门控/排序：{interpretation}"
    );

    println!(
        "dirac_baseline_reference evidence: applied_design_role={} applied_pre_ringing_window_ms={} applied_design_roles_by_hf_lane={} applied_pre_ringing_window_ms_by_hf_lane={} solver_pre_ringing_threshold_db={} worst_pre_peak_db={} worst_pre_energy_db={} worst_pre_margin_db={} met_gate={} gate_is_internal_only={} dirac_qualified={} windows_are_time_windows_not_latency_presets={}",
        reference["applied_design_role"],
        reference["applied_pre_ringing_window_ms"],
        reference["applied_design_roles_by_hf_lane"],
        reference["applied_pre_ringing_window_ms_by_hf_lane"],
        reference["solver_pre_ringing_threshold_db"],
        reference["worst_pre_peak_db"],
        reference["worst_pre_energy_db"],
        reference["worst_pre_margin_db"],
        reference["met_gate"],
        reference["gate_is_internal_only"],
        reference["dirac_qualified"],
        reference["windows_are_time_windows_not_latency_presets"],
    );
}

fn assert_single_point_position_reports(design: &Value) {
    let reports = design["position_reports"]
        .as_array()
        .unwrap_or_else(|| panic!("design.position_reports 必须是数组：{design}"));
    assert_eq!(
        reports.len(),
        1,
        "单点路径必须恰好 1 条 position_report：{design}"
    );
    let report = &reports[0];
    assert_eq!(report["position_id"], json!("single-point"), "{report}");
    assert_eq!(report["label"], json!("single-point"), "{report}");
    assert_eq!(report["role"], json!("design"), "{report}");
    assert_eq!(report["weight"], json!(1.0), "{report}");
    assert_eq!(
        report["optimization_role"],
        json!("design"),
        "单点路径的 optimization_role 必须是 design：{report}"
    );
    assert_eq!(
        report["is_reference"],
        json!(true),
        "单点路径唯一 position_report（single-point）必须标记 is_reference=true：{report}"
    );
    assert_reference_position_markers(design, "single-point", 0);
    assert_position_band_metrics_finite(report, "single-point");
    let full_rms = position_band_rms(report, "Full 25-16k");
    assert_close(
        &design["design_full_rms_complex_err_db"],
        full_rms,
        "单点 design_full_rms_complex_err_db 必须等于唯一测点 Full 25-16k 的 rms_complex_err_db",
    );
    assert!(
        design["holdout_full_rms_complex_err_db"].is_null(),
        "单点路径没有 validation holdout，holdout_full_rms_complex_err_db 必须为 null：{design}"
    );
    let summary = &design["position_report_summary"];
    assert_eq!(summary["design_positions_reported"], json!(1), "{summary}");
    assert_eq!(summary["holdout_positions_reported"], json!(0), "{summary}");
    assert_eq!(summary["evaluation_errors"], json!([]), "{summary}");
    let risk = &design["holdout_risk"];
    assert_eq!(
        risk["evaluated"],
        json!(false),
        "单点路径没有 holdout，holdout_risk 必须 evaluated=false：{design}"
    );
    assert!(
        risk["delta_db"].is_null(),
        "单点 holdout_risk.delta_db 必须为 null：{risk}"
    );
    assert!(
        risk["level"].is_null(),
        "单点 holdout_risk.level 必须为 null：{risk}"
    );
    // 输出可审计：--nocapture 时逐测点逐频带打印模型预测值。
    println!("{}", position_reports_audit_line(reports));
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("模型预测")
            && disclosure.contains("不是实测")
            && disclosure.contains("holdout")
            && disclosure.contains("position_reports"),
        "disclosure 必须说明逐座位指标是最终滤波包的模型预测（非实测），并交代单点无 holdout：{design}"
    );
    assert!(
        disclosure.contains("holdout_risk"),
        "disclosure 必须交代 holdout_risk 未评估：{design}"
    );
    // 多点折中报告在单点路径必须为 null（不伪造）；固定说明仍存在并声明 display-only。
    assert!(
        design["multipoint_compromise"].is_null(),
        "单点路径 design.multipoint_compromise 必须为 null：{design}"
    );
    let compromise_disclosure = design["multipoint_compromise_disclosure"]
        .as_str()
        .expect("multipoint_compromise_disclosure 必须是字符串");
    assert!(
        compromise_disclosure.contains("多点折中报告与多点候选排序")
            && compromise_disclosure.contains("模型预测")
            && compromise_disclosure.contains("声学时域风险")
            && compromise_disclosure.contains("不是 Dirac 认证")
            && compromise_disclosure.contains("design 位置")
            && compromise_disclosure.contains("validation/holdout")
            && compromise_disclosure.contains("position_reports")
            && compromise_disclosure.contains("reference_position")
            && compromise_disclosure.contains("emphasis")
            && compromise_disclosure.contains("多设计位置候选排序")
            && compromise_disclosure.contains("内部质量门仍为第一排序条件")
            && compromise_disclosure.contains("不改变内部质量门/资格判断")
            && compromise_disclosure.contains("不是 Dirac 合格结论")
            && compromise_disclosure.contains("不是实测"),
        "multipoint_compromise_disclosure 必须完整说明只读口径与限制：{compromise_disclosure}"
    );
    println!(
        "single-point multipoint_compromise=null; disclosure len={}",
        compromise_disclosure.chars().count()
    );
    // 单点路径同样核对最终导出的声学时域风险（single-point 单测点；multipoint_acoustic_risk 仍为 null）。
    let all_risk = &design["position_acoustic_risk"];
    assert_eq!(all_risk["scope"], json!("all_measurement_positions"));
    assert_eq!(all_risk["position_mode"], json!("single_point"));
    assert_eq!(all_risk["position_count"], json!(1));
    let single_positions = all_risk["positions"]
        .as_array()
        .unwrap_or_else(|| panic!("单点 position_acoustic_risk.positions 必须是数组：{all_risk}"));
    assert_eq!(single_positions.len(), 1);
    let single_risk = &single_positions[0];
    assert_eq!(single_risk["position_id"], json!("single-point"));
    assert_eq!(single_risk["label"], json!("single-point"));
    assert_eq!(single_risk["optimization_role"], json!("design"));
    assert_eq!(single_risk["weight"], json!(1.0));
    let single_channels = single_risk["channels"].as_array().unwrap_or_else(|| {
        panic!("单点 position_acoustic_risk.channels 必须是数组：{single_risk}")
    });
    assert!(!single_channels.is_empty());
    let mut single_max_peak = f64::NEG_INFINITY;
    let mut single_max_energy = f64::NEG_INFINITY;
    for channel in single_channels {
        let window = channel["pre_window_samples"]
            .as_u64()
            .unwrap_or_else(|| panic!("单点 channels[].pre_window_samples 必须存在：{channel}"));
        assert!(matches!(window, 96 | 240 | 720));
        let role = channel["role"]
            .as_str()
            .unwrap_or_else(|| panic!("单点 channels[].role 必须存在：{channel}"));
        assert!(matches!(role, "main" | "support" | "sub"));
        let peak = channel["pre_peak_db"].as_f64().expect("single pre_peak_db");
        let energy = channel["pre_energy_db"]
            .as_f64()
            .expect("single pre_energy_db");
        single_max_peak = single_max_peak.max(peak);
        single_max_energy = single_max_energy.max(energy);
    }
    assert_eq!(
        all_risk["worst_pre_peak_db"]
            .as_f64()
            .expect("worst_pre_peak_db"),
        single_max_peak
    );
    assert_eq!(
        all_risk["worst_pre_energy_db"]
            .as_f64()
            .expect("worst_pre_energy_db"),
        single_max_energy
    );
    assert_eq!(
        all_risk["worst_pre_peak_position_id"],
        json!("single-point")
    );
    assert_eq!(
        all_risk["worst_pre_energy_position_id"],
        json!("single-point")
    );
    assert_eq!(all_risk["limits_are_internal_only"], json!(true));
    let single_limit_peak = single_risk["limit_pre_peak_db"]
        .as_f64()
        .expect("single limit_pre_peak_db");
    let single_limit_energy = single_risk["limit_pre_energy_db"]
        .as_f64()
        .expect("single limit_pre_energy_db");
    let single_within =
        single_max_peak <= single_limit_peak && single_max_energy <= single_limit_energy;
    assert_eq!(single_risk["within_internal_limit"], json!(single_within));
    assert_eq!(
        all_risk["positions_within_internal_limit"],
        json!(usize::from(single_within))
    );
    assert_eq!(
        all_risk["positions_exceeding_internal_limit"],
        json!(usize::from(!single_within))
    );
    assert_eq!(
        all_risk["design_within_internal_limit_position_count"],
        json!(usize::from(single_within))
    );
    assert_eq!(
        all_risk["design_exceeding_internal_limit_position_count"],
        json!(usize::from(!single_within))
    );
    assert_eq!(
        all_risk["holdout_within_internal_limit_position_count"],
        json!(0)
    );
    assert_eq!(
        all_risk["holdout_exceeding_internal_limit_position_count"],
        json!(0)
    );
    let single_risk_disclosure = all_risk["disclosure"]
        .as_str()
        .expect("单点 position_acoustic_risk.disclosure 必须是字符串");
    assert!(
        single_risk_disclosure.contains("single-point")
            && single_risk_disclosure.contains("position_mode")
            && single_risk_disclosure.contains("不是实测")
            && single_risk_disclosure.contains("不是 Dirac 合格结论"),
        "单点风险披露必须说明 single-point/position_mode/非实测/非 Dirac：{single_risk_disclosure}"
    );
    assert!(
        design["multipoint_acoustic_risk"].is_null(),
        "单点路径 multipoint_acoustic_risk 必须保持 null：{design}"
    );
    assert!(
        design["multipoint_acoustic_risk_worst"].is_null(),
        "单点路径 multipoint_acoustic_risk_worst 必须保持 null：{design}"
    );
    assert_position_spread(design, 1, 1, 0);
    assert_support_fallback_disclosure(design);
    assert_dirac_baseline_reference(design);
}

fn assert_position_spread(
    design: &Value,
    expected_total: u64,
    expected_design: u64,
    expected_holdout: u64,
) {
    let spread = &design["position_spread"];
    assert_eq!(spread["scope"], json!("all_reported_positions"));
    assert_eq!(spread["positions_reported"], json!(expected_total));
    assert_eq!(spread["positions_failed"], json!(0));
    assert_eq!(spread["design_positions_reported"], json!(expected_design));
    assert_eq!(
        spread["holdout_positions_reported"],
        json!(expected_holdout)
    );
    let worst_id = spread["worst_full_rms_position_id"]
        .as_str()
        .expect("position_spread.worst_full_rms_position_id 必须是字符串");
    let worst_db = spread["worst_full_rms_db"]
        .as_f64()
        .expect("position_spread.worst_full_rms_db 必须是有限数值");
    assert!(worst_db.is_finite());
    let reports = design["position_reports"]
        .as_array()
        .expect("position_reports 必须是数组");
    assert!(
        reports
            .iter()
            .any(|r| r["position_id"].as_str() == Some(worst_id)),
        "worst_full_rms_position_id={worst_id} 必须在 position_reports 中"
    );
    let bands = spread["bands"]
        .as_array()
        .expect("position_spread.bands 必须是数组");
    assert!(!bands.is_empty());
    let full = bands
        .iter()
        .find(|b| {
            b["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("Full"))
        })
        .expect("position_spread.bands 必须含 Full 频带");
    assert_eq!(full["count"], json!(expected_total));
    assert_eq!(full["design_count"], json!(expected_design));
    assert_eq!(full["holdout_count"], json!(expected_holdout));
    let all = &full["rms_complex_err_db"];
    assert_eq!(all["count"], json!(expected_total));
    let min = all["min"].as_f64().expect("min");
    let max = all["max"].as_f64().expect("max");
    let mean = all["mean"].as_f64().expect("mean");
    let std = all["std"].as_f64().expect("std");
    assert!(min <= mean && mean <= max && std >= 0.0);
    if expected_total == 1 {
        assert_eq!(std, 0.0, "单测点跨位置 std 必须为 0");
    }
    if expected_holdout == 0 {
        assert!(full["holdout_rms_complex_err_db"].is_null());
    } else {
        assert_eq!(
            full["holdout_rms_complex_err_db"]["count"],
            json!(expected_holdout)
        );
    }
    for metric in [
        "avg_mag_dev_mean_db",
        "phase_rms_err_deg",
        "spatial_std_mean_db",
        "mean_group_delay_ms",
        "max_group_delay_ms",
    ] {
        assert_eq!(
            full[metric]["count"],
            json!(expected_total),
            "{metric} 全部统计计数"
        );
        for field in ["min", "max", "mean", "std"] {
            let value = full[metric][field]
                .as_f64()
                .unwrap_or_else(|| panic!("{metric}.{field} 必须是有限数值：{}", full[metric]));
            assert!(value.is_finite(), "{metric}.{field} 必须是有限数值");
        }
        assert!(
            full[metric]["min"].as_f64().expect("min")
                <= full[metric]["mean"].as_f64().expect("mean")
                && full[metric]["mean"].as_f64().expect("mean")
                    <= full[metric]["max"].as_f64().expect("max")
                && full[metric]["std"].as_f64().expect("std") >= 0.0,
            "{metric} 统计量必须满足 min <= mean <= max 且 std >= 0"
        );
        assert_eq!(
            full[format!("design_{metric}")]["count"],
            json!(expected_design),
            "{metric} design 统计计数"
        );
        if expected_holdout == 0 {
            assert!(
                full[format!("holdout_{metric}")].is_null(),
                "{metric} 无 holdout 时必须为 null"
            );
        } else {
            assert_eq!(
                full[format!("holdout_{metric}")]["count"],
                json!(expected_holdout),
                "{metric} holdout 统计计数"
            );
        }
    }
    let disclosure = design["position_spread_disclosure"]
        .as_str()
        .expect("position_spread_disclosure 必须是字符串");
    assert!(
        disclosure.contains("模型预测")
            && disclosure.contains("群延迟")
            && disclosure.contains("mean_group_delay_ms")
            && disclosure.contains("max_group_delay_ms")
            && disclosure.contains("不是实测")
            && disclosure.contains("不是 Dirac 合格结论")
            && disclosure.contains("不改变优化/候选排序/预算/门控"),
        "position_spread_disclosure 必须完整披露模型预测边界：{disclosure}"
    );
}

/// 显式断言逐 HF lane 角色/窗口（顺序 = target_mapping.hf_lanes / gate.lane_gates）。
fn assert_per_lane_dirac_roles(design: &Value, expected_roles: &[&str], expected_windows: &[f64]) {
    assert_eq!(
        expected_roles.len(),
        expected_windows.len(),
        "夹具角色/窗口数必须一致"
    );
    let reference = &design["dirac_baseline_reference"];
    let roles: Vec<String> = expected_roles.iter().map(|role| role.to_string()).collect();
    assert_eq!(
        reference["applied_design_roles_by_hf_lane"],
        json!(roles),
        "applied_design_roles_by_hf_lane 必须与目标夹具一致：{reference}"
    );
    assert_eq!(
        reference["applied_pre_ringing_window_ms_by_hf_lane"],
        json!(expected_windows),
        "applied_pre_ringing_window_ms_by_hf_lane 必须与目标夹具一致：{reference}"
    );
    let all_same_role = expected_roles.iter().all(|role| *role == expected_roles[0]);
    let all_same_window = expected_windows
        .iter()
        .all(|window| (*window - expected_windows[0]).abs() <= 1e-9);
    if all_same_role {
        assert_eq!(
            reference["applied_design_role"],
            json!(expected_roles[0]),
            "全 lane 角色相同时 applied_design_role 应为该标签：{reference}"
        );
    } else {
        assert_eq!(
            reference["applied_design_role"],
            json!("per_lane"),
            "混合角色时 applied_design_role 必须为 per_lane：{reference}"
        );
    }
    if all_same_window {
        assert_eq!(
            reference["applied_pre_ringing_window_ms"],
            json!(expected_windows[0]),
            "全 lane 窗口相同时 applied_pre_ringing_window_ms 应为该值：{reference}"
        );
    } else {
        assert!(
            reference["applied_pre_ringing_window_ms"].is_null(),
            "混合窗口时 applied_pre_ringing_window_ms 必须为 null：{reference}"
        );
    }
    let gate_lanes = design["gate"]["lane_gates"]
        .as_array()
        .expect("gate.lane_gates 数组");
    assert_eq!(
        gate_lanes.len(),
        expected_roles.len(),
        "gate.lane_gates 数量必须等于 HF lane 数：{design}"
    );
    for (lane, gate) in gate_lanes.iter().enumerate() {
        assert_eq!(
            gate["role"],
            json!(expected_roles[lane]),
            "gate.lane_gates[{lane}].role"
        );
        assert_eq!(
            gate["window_ms"],
            json!(expected_windows[lane]),
            "gate.lane_gates[{lane}].window_ms"
        );
    }
}

/// 多点路径：design.position_reports 恰好 3 条（2 design + 1 validation holdout），
/// id/label/role/weight/optimization_role 与输入一致，4 频带指标有限，汇总字段与逐条指标一致。
fn assert_multipoint_position_reports(design: &Value) {
    let reports = design["position_reports"]
        .as_array()
        .unwrap_or_else(|| panic!("design.position_reports 必须是数组：{design}"));
    assert_eq!(
        reports.len(),
        3,
        "多点路径必须为 3 个测点各 1 条 position_report（2 design + 1 validation）：{design}"
    );
    let expected = [
        ("main", "Main seat", "design", 1.0, "design", true),
        ("second", "Second seat", "design", 0.5, "design", false),
        (
            "holdout",
            "Holdout seat",
            "validation",
            0.6,
            "validation_holdout",
            false,
        ),
    ];
    // position_reports 保持调用方传入的 positions 顺序（当前为按 id 排序），测试按 id 查找，不依赖顺序。
    let find = |id: &str| -> &Value {
        reports
            .iter()
            .find(|report| report["position_id"] == json!(id))
            .unwrap_or_else(|| panic!("缺少测点 {id} 的 position_report：{design}"))
    };
    let mut ids: Vec<&str> = reports
        .iter()
        .map(|report| report["position_id"].as_str().expect("position_id 字符串"))
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec!["holdout", "main", "second"],
        "position_reports 必须覆盖全部 3 个测点且无重复：{design}"
    );
    for (id, label, role, weight, optimization_role, is_reference) in expected {
        let report = find(id);
        assert_eq!(report["position_id"], json!(id), "{report}");
        assert_eq!(report["label"], json!(label), "{report}");
        assert_eq!(report["role"], json!(role), "{report}");
        assert_eq!(report["weight"], json!(weight), "{report}");
        assert_eq!(
            report["optimization_role"],
            json!(optimization_role),
            "测点 {id} 的 optimization_role 必须如实披露：{report}"
        );
        assert_eq!(
            report["is_reference"],
            json!(is_reference),
            "测点 {id} 的 is_reference 必须如实标记：{report}"
        );
        assert_position_band_metrics_finite(report, id);
    }
    let main_full = position_band_rms(find("main"), "Full 25-16k");
    let second_full = position_band_rms(find("second"), "Full 25-16k");
    let holdout_full = position_band_rms(find("holdout"), "Full 25-16k");
    assert_close(
        &design["holdout_full_rms_complex_err_db"],
        holdout_full,
        "holdout_full_rms_complex_err_db 必须等于 validation 测点 holdout 的 Full 25-16k rms_complex_err_db",
    );
    assert_close(
        &design["design_full_rms_complex_err_db"],
        main_full.max(second_full),
        "design_full_rms_complex_err_db 必须等于 design 测点 Full 25-16k rms_complex_err_db 的最大值",
    );
    let summary = &design["position_report_summary"];
    assert_eq!(summary["design_positions_reported"], json!(2), "{summary}");
    assert_eq!(summary["holdout_positions_reported"], json!(1), "{summary}");
    assert_eq!(summary["evaluation_errors"], json!([]), "{summary}");
    let risk = &design["holdout_risk"];
    assert_eq!(
        risk["evaluated"],
        json!(true),
        "多点路径有 validation holdout，holdout_risk 必须 evaluated=true：{design}"
    );
    let risk_delta = risk["delta_db"]
        .as_f64()
        .unwrap_or_else(|| panic!("holdout_risk.delta_db 必须是有限数：{risk}"));
    assert_close(
        &risk["delta_db"],
        holdout_full - main_full.max(second_full),
        "holdout_risk.delta_db 必须等于 holdout Full rms - design 最差 Full rms",
    );
    assert!(
        (risk_delta).is_finite(),
        "holdout_risk.delta_db 必须有限：{risk}"
    );
    let risk_level = risk["level"]
        .as_str()
        .unwrap_or_else(|| panic!("holdout_risk.level 必须是字符串：{risk}"));
    assert!(
        matches!(risk_level, "low" | "elevated" | "high"),
        "holdout_risk.level 必须是 low/elevated/high：{risk}"
    );
    assert_eq!(risk["thresholds_db"]["low_max"], json!(0.5), "{risk}");
    assert_eq!(risk["thresholds_db"]["elevated_max"], json!(1.5), "{risk}");
    assert!(
        risk["definition"]
            .as_str()
            .expect("risk definition")
            .contains("not a Dirac qualification"),
        "holdout_risk 必须声明阈值只是内部风险披露而非 Dirac 合格标准：{risk}"
    );
    // 输出可审计：--nocapture 时逐测点逐频带打印模型预测值。
    println!("{}", position_reports_audit_line(reports));
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("模型预测")
            && disclosure.contains("不是实测")
            && disclosure.contains("post-hoc holdout")
            && disclosure.contains("不参与优化")
            && disclosure.contains("二次优化")
            && disclosure.contains("position_reports"),
        "disclosure 必须说明逐座位指标是最终滤波包模型预测、validation 仅 post-hoc holdout 且不参与优化/二次优化：{design}"
    );
    assert!(
        disclosure.contains("holdout_risk") && disclosure.contains("不是 Dirac 合格标准"),
        "disclosure 必须交代 holdout_risk 与内部阈值口径（非 Dirac 合格标准）：{design}"
    );

    // 多点折中只读报告：非 null，仅覆盖参与优化的 design 位置（不含 validation/holdout），
    // reference_position 为权重最大的 design 位置，emphasis 为固定报告权重，逐座位指标有限。
    let compromise = &design["multipoint_compromise"];
    assert!(
        compromise.is_object(),
        "多点路径 design.multipoint_compromise 必须是非空对象：{compromise}"
    );
    let optimization = design["optimization_positions"]
        .as_array()
        .expect("design.optimization_positions 必须是数组");
    let compromise_positions = compromise["positions"]
        .as_array()
        .unwrap_or_else(|| panic!("multipoint_compromise.positions 必须是数组：{compromise}"));
    assert_eq!(
        compromise_positions.len(),
        optimization.len(),
        "multipoint_compromise 必须只覆盖参与优化的 design 位置（不含 validation/holdout）：{compromise}"
    );
    assert_eq!(
        compromise_positions.len(),
        2,
        "夹具应含 2 个 design 位置：{compromise}"
    );
    let mut compromise_names: Vec<&str> = compromise_positions
        .iter()
        .map(|pos| {
            pos["name"].as_str().unwrap_or_else(|| {
                panic!("multipoint_compromise.positions[].name 必须为字符串：{pos}")
            })
        })
        .collect();
    compromise_names.sort_unstable();
    let mut design_ids: Vec<&str> = optimization
        .iter()
        .map(|pos| {
            pos["id"]
                .as_str()
                .unwrap_or_else(|| panic!("optimization_positions[].id 必须为字符串：{pos}"))
        })
        .collect();
    design_ids.sort_unstable();
    assert_eq!(
        compromise_names, design_ids,
        "multipoint_compromise 位置集合必须等于 design 位置集合（不含 holdout）：{compromise}"
    );
    assert!(
        !compromise_names.contains(&"holdout"),
        "validation/holdout 测点不得进入 multipoint_compromise：{compromise}"
    );
    // reference_position = design 位置中权重最大者（并列取下标最小）。
    let design_weights: Vec<f64> = optimization
        .iter()
        .map(|pos| {
            pos["weight"]
                .as_f64()
                .unwrap_or_else(|| panic!("optimization_positions[].weight 必须为数值：{pos}"))
        })
        .collect();
    let mut expected_ref = 0usize;
    for (idx, weight) in design_weights.iter().enumerate() {
        if *weight > design_weights[expected_ref] {
            expected_ref = idx;
        }
    }
    assert_eq!(
        compromise["reference_position"],
        json!(expected_ref),
        "reference_position 必须等于权重最大的 design 位置下标：{compromise}"
    );
    assert_eq!(
        compromise["reference_position"],
        json!(0),
        "夹具中 main（权重 1.0）应为参考位：{compromise}"
    );
    // 显式参考位标记：design 顶层 reference_position_* 与 position_reports[].is_reference
    // 必须与 multipoint_compromise.reference_position 指向同一 design 位置（design 位置顺序一致）。
    let expected_ref_id = optimization[expected_ref]["id"]
        .as_str()
        .expect("optimization_positions[].id 必须是字符串");
    assert_eq!(
        expected_ref_id, "main",
        "夹具中 main（权重 1.0）应为权重最大的唯一 design 位置：{design}"
    );
    let unique_max_design_positions = design_weights
        .iter()
        .filter(|weight| **weight == design_weights[expected_ref])
        .count();
    assert_eq!(
        unique_max_design_positions, 1,
        "夹具中参考 design 位置权重必须唯一最大：{design}"
    );
    assert_reference_position_markers(design, expected_ref_id, expected_ref);
    assert_eq!(
        design["reference_position_id"],
        json!("main"),
        "reference_position_id 必须等于权重最大的 design 位置 id：{design}"
    );
    assert_eq!(
        design["reference_position_design_index"],
        json!(0),
        "夹具 design 位置顺序为 main(0)/second(1)，参考位序号必须为 0：{design}"
    );
    assert_eq!(
        compromise["reference_position"],
        design["reference_position_design_index"],
        "multipoint_compromise.reference_position 必须与 reference_position_design_index 一致：{design}"
    );
    assert_eq!(
        compromise_positions[expected_ref]["name"],
        json!(expected_ref_id),
        "multipoint_compromise.positions 顺序必须与 design 位置顺序一致（同一参考位）：{compromise}"
    );
    for (idx, position) in compromise_positions.iter().enumerate() {
        assert_eq!(
            position["is_reference"],
            json!(idx == expected_ref),
            "multipoint_compromise.positions[{idx}].is_reference 必须只有参考位为 true：{compromise}"
        );
    }
    // 夹具里 validation holdout 权重 0.6 大于第二 design 位置权重 0.5，仍不得获得参考位标记。
    assert!(
        find("holdout")["weight"].as_f64().expect("holdout weight") > 0.5,
        "夹具 holdout 权重要大于 second(0.5) 才能证明 validation 即使权重更大也不获得参考位：{design}"
    );
    assert_eq!(find("holdout")["is_reference"], json!(false), "{design}");
    for (idx, pos) in compromise_positions.iter().enumerate() {
        assert_eq!(pos["position_index"], json!(idx), "{pos}");
        assert_eq!(
            pos["is_reference"],
            json!(idx == expected_ref),
            "逐座位 is_reference 必须与 reference_position 一致：{pos}"
        );
        for key in [
            "magnitude_mean_abs_dev_db",
            "magnitude_max_abs_dev_db",
            "magnitude_mean_signed_dev_db",
            "phase_rms_err_deg",
            "complex_rms_err_db",
            "mean_group_delay_ms",
            "max_group_delay_ms",
        ] {
            let value = pos[key].as_f64().unwrap_or_else(|| {
                panic!("multipoint_compromise.positions[{idx}].{key} 必须为数值：{pos}")
            });
            assert!(
                value.is_finite(),
                "multipoint_compromise.positions[{idx}].{key} 必须有限：{pos}"
            );
        }
        assert!(
            pos["max_group_delay_ms"].as_f64().expect("max_group_delay_ms")
                >= pos["mean_group_delay_ms"].as_f64().expect("mean_group_delay_ms") - 1e-12,
            "multipoint_compromise.positions[{idx}].max_group_delay_ms 必须不小于 mean_group_delay_ms：{pos}"
        );
        assert!(
            pos["magnitude_samples"].as_u64().unwrap_or(0) > 0,
            "multipoint_compromise.positions[{idx}].magnitude_samples 必须 > 0：{pos}"
        );
    }
    for key in [
        "reference_error_db",
        "other_weighted_average_error_db",
        "worst_other_error_db",
        "worst_other_excess_over_reference_db",
        "weighted_cost_db",
        "reference_mean_group_delay_ms",
        "reference_max_group_delay_ms",
        "other_weighted_average_mean_group_delay_ms",
        "other_weighted_average_max_group_delay_ms",
        "worst_other_mean_group_delay_ms",
        "worst_other_max_group_delay_ms",
    ] {
        let value = compromise[key]
            .as_f64()
            .unwrap_or_else(|| panic!("multipoint_compromise.{key} 必须为数值：{compromise}"));
        assert!(
            value.is_finite(),
            "multipoint_compromise.{key} 必须有限：{compromise}"
        );
    }
    for key in [
        "reference_phase_error_deg",
        "other_weighted_average_phase_error_deg",
        "worst_other_phase_error_deg",
        "weighted_phase_cost_deg",
        "weighted_total_score",
    ] {
        let value = compromise[key]
            .as_f64()
            .unwrap_or_else(|| panic!("multipoint_compromise.{key} 必须为数值：{compromise}"));
        assert!(
            value.is_finite(),
            "multipoint_compromise.{key} 必须有限：{compromise}"
        );
    }
    let phase_cost = compromise["weighted_phase_cost_deg"]
        .as_f64()
        .expect("weighted_phase_cost_deg");
    assert!(phase_cost >= 0.0, "相位加权代价必须非负：{compromise}");
    let expected_total = compromise["weighted_cost_db"]
        .as_f64()
        .expect("weighted_cost_db")
        + phase_cost / 5.0;
    let actual_total = compromise["weighted_total_score"]
        .as_f64()
        .expect("weighted_total_score");
    assert!(
        (actual_total - expected_total).abs() < 1e-9,
        "weighted_total_score 必须等于 weighted_cost_db + weighted_phase_cost_deg/5：actual={actual_total} expected={expected_total}"
    );
    let candidates = design["candidates"]
        .as_array()
        .unwrap_or_else(|| panic!("design.candidates 必须是数组：{design}"));
    let mut ranked_candidates = 0usize;
    for candidate in candidates {
        let Some(total_score) = candidate["multipoint_ranking_score"].as_f64() else {
            continue;
        };
        ranked_candidates += 1;
        let magnitude = candidate["multipoint_compromise_cost_db"]
            .as_f64()
            .unwrap_or_else(|| panic!("启用多点排序的候选必须有幅度折中代价：{candidate}"));
        let phase = candidate["multipoint_compromise_phase_cost_deg"]
            .as_f64()
            .unwrap_or_else(|| panic!("启用多点排序的候选必须有相位加权代价：{candidate}"));
        assert!(phase >= 0.0, "相位加权代价必须非负：{candidate}");
        assert!(
            (total_score - (magnitude + phase / 5.0)).abs() < 1e-9,
            "候选 multipoint_ranking_score 必须等于幅度代价 + 相位代价/5：{candidate}"
        );
        let objective = candidate["objective_score"]
            .as_f64()
            .expect("objective_score 必须是数值");
        assert!(
            (objective - total_score).abs() < 1e-12,
            "多点排序启用时 objective_score 必须等于混合相位总分：{candidate}"
        );
        if let Some(acoustic) = candidate["acoustic_risk_worst"].as_object() {
            let excess = candidate["multipoint_acoustic_risk_excess_db"]
                .as_f64()
                .unwrap_or_else(|| panic!("有风险摘要的候选必须有超出量：{candidate}"));
            let peak = acoustic["worst_pre_peak_db"]
                .as_f64()
                .expect("worst_pre_peak_db");
            let energy = acoustic["worst_pre_energy_db"]
                .as_f64()
                .expect("worst_pre_energy_db");
            let limit_peak = acoustic["limit_pre_peak_db"]
                .as_f64()
                .expect("limit_pre_peak_db");
            let limit_energy = acoustic["limit_pre_energy_db"]
                .as_f64()
                .expect("limit_pre_energy_db");
            let expected_excess = (peak - limit_peak).max(energy - limit_energy).max(0.0);
            assert!(excess.is_finite() && excess >= 0.0);
            assert!(
                (excess - expected_excess).abs() < 1e-9,
                "候选 multipoint_acoustic_risk_excess_db 必须等于最大峰/能量超出量：{candidate}"
            );
            assert_eq!(
                candidate["multipoint_acoustic_risk_within_internal_line"],
                json!(expected_excess <= 0.0),
                "候选内部线判定必须与超出量一致：{candidate}"
            );
        }
    }
    assert!(
        ranked_candidates > 0,
        "多点夹具至少应有一个预算内候选启用混合相位折中排序：{design}"
    );
    assert_eq!(
        compromise["band_hz"],
        json!([20.0, 20_000.0]),
        "multipoint_compromise 频带必须为 20-20k：{compromise}"
    );
    let emphasis = &compromise["emphasis"];
    assert_eq!(
        emphasis["reference"],
        json!(2.0),
        "报告权重必须显式：{emphasis}"
    );
    assert_eq!(
        emphasis["other_weighted_average"],
        json!(0.5),
        "报告权重必须显式：{emphasis}"
    );
    assert_eq!(
        emphasis["worst_other"],
        json!(0.25),
        "报告权重必须显式：{emphasis}"
    );
    let compromise_disclosure = design["multipoint_compromise_disclosure"]
        .as_str()
        .expect("multipoint_compromise_disclosure 必须是字符串");
    assert!(
        compromise_disclosure.contains("多点折中报告与多点候选排序")
            && compromise_disclosure.contains("模型预测")
            && compromise_disclosure.contains("声学时域风险")
            && compromise_disclosure.contains("不是 Dirac 认证")
            && compromise_disclosure.contains("design 位置")
            && compromise_disclosure.contains("validation/holdout")
            && compromise_disclosure.contains("position_reports")
            && compromise_disclosure.contains("reference_position")
            && compromise_disclosure.contains("emphasis")
            && compromise_disclosure.contains("多设计位置候选排序")
            && compromise_disclosure.contains("内部质量门仍为第一排序条件")
            && compromise_disclosure.contains("不改变内部质量门/资格判断")
            && compromise_disclosure.contains("不是 Dirac 合格结论")
            && compromise_disclosure.contains("不是实测"),
        "multipoint_compromise_disclosure 必须完整说明只读口径与限制：{compromise_disclosure}"
    );
    println!(
        "multipoint_compromise: design_positions={} reference_position={} emphasis=({},{},{}) band_hz={} reference_error_db={} other_weighted_average_error_db={} worst_other_error_db={} worst_other_position={} weighted_cost_db={}",
        compromise_positions.len(),
        compromise["reference_position"],
        emphasis["reference"],
        emphasis["other_weighted_average"],
        emphasis["worst_other"],
        compromise["band_hz"],
        compromise["reference_error_db"],
        compromise["other_weighted_average_error_db"],
        compromise["worst_other_error_db"],
        compromise["worst_other_position"],
        compromise["weighted_cost_db"]
    );
    let acoustic_risk = design["multipoint_acoustic_risk"]
        .as_array()
        .unwrap_or_else(|| panic!("多点路径 design.multipoint_acoustic_risk 必须是数组：{design}"));
    assert_eq!(
        acoustic_risk.len(),
        optimization.len(),
        "multipoint_acoustic_risk 必须为每个 design 位置各一份：{design}"
    );
    for (index, risk) in acoustic_risk.iter().enumerate() {
        assert_eq!(risk["reference_position"], json!(index));
        let channels = risk["channels"].as_array().unwrap_or_else(|| {
            panic!("multipoint_acoustic_risk[{index}].channels 必须是数组：{risk}")
        });
        assert!(!channels.is_empty(), "channels 必须非空：{risk}");
        for channel in channels {
            let window = channel["pre_window_samples"]
                .as_u64()
                .unwrap_or_else(|| panic!("channels[].pre_window_samples 必须存在：{channel}"));
            assert!(
                matches!(window, 96 | 240 | 720),
                "角色预响应窗必须为 48k 下的 2/5/15 ms = 96/240/720 samples，实际 {window}"
            );
            assert!(channel["pre_peak_db"]
                .as_f64()
                .expect("pre_peak_db")
                .is_finite());
            assert!(channel["pre_energy_db"]
                .as_f64()
                .expect("pre_energy_db")
                .is_finite());
        }
        assert!(risk["max_pre_peak_db"]
            .as_f64()
            .expect("max_pre_peak_db")
            .is_finite());
        assert!(risk["max_pre_energy_db"]
            .as_f64()
            .expect("max_pre_energy_db")
            .is_finite());
        assert_eq!(risk["limit_pre_peak_db"], json!(-40.0));
    }
    let design_only_worst = &design["multipoint_acoustic_risk_worst"];
    let mut max_peak = f64::NEG_INFINITY;
    let mut max_peak_position = 0usize;
    let mut max_peak_input = 0u64;
    let mut max_peak_role = String::new();
    let mut max_energy = f64::NEG_INFINITY;
    for (position, risk) in acoustic_risk.iter().enumerate() {
        for channel in risk["channels"].as_array().expect("channels") {
            let peak = channel["pre_peak_db"].as_f64().expect("pre_peak_db");
            let energy = channel["pre_energy_db"].as_f64().expect("pre_energy_db");
            if peak > max_peak {
                max_peak = peak;
                max_peak_position = position;
                max_peak_input = channel["input"].as_u64().expect("input");
                max_peak_role = channel["role"].as_str().expect("role").to_string();
            }
            if energy > max_energy {
                max_energy = energy;
            }
        }
    }
    assert_eq!(
        design_only_worst["worst_pre_peak_db"]
            .as_f64()
            .expect("worst_pre_peak_db"),
        max_peak,
        "multipoint_acoustic_risk_worst 必须等于 design 报告最差峰前幅度"
    );
    assert_eq!(
        design_only_worst["worst_pre_peak_position"],
        json!(max_peak_position)
    );
    assert_eq!(
        design_only_worst["worst_pre_peak_input"],
        json!(max_peak_input)
    );
    assert_eq!(
        design_only_worst["worst_pre_peak_role"],
        json!(max_peak_role)
    );
    assert_eq!(
        design_only_worst["worst_pre_energy_db"]
            .as_f64()
            .expect("worst_pre_energy_db"),
        max_energy
    );
    assert_eq!(design_only_worst["limit_pre_peak_db"], json!(-40.0));
    assert_eq!(design_only_worst["limit_pre_energy_db"], json!(-40.0));
    assert_eq!(
        design_only_worst["worst_pre_peak_exceeds_internal_limit"],
        json!(max_peak > -40.0)
    );
    let expected_worst_excess = (max_peak + 40.0).max(max_energy + 40.0).max(0.0);
    assert_eq!(
        design_only_worst["worst_excess_db"],
        json!(expected_worst_excess),
        "design_worst.worst_excess_db 必须等于最差峰/能量相对内部线的最大超出量"
    );
    let hard_risk_disclosure = design["multipoint_acoustic_risk_disclosure"]
        .as_str()
        .expect("multipoint_acoustic_risk_disclosure 必须是字符串");
    assert!(
        hard_risk_disclosure.contains("模型预测")
            && hard_risk_disclosure.contains("不是实测")
            && hard_risk_disclosure.contains("不是 Dirac 合格结论")
            && hard_risk_disclosure.contains("sub 输入使用 15 ms 窗")
            && hard_risk_disclosure.contains("未按单只扬声器隔离输出")
            && hard_risk_disclosure.contains("96")
            && hard_risk_disclosure.contains("240")
            && hard_risk_disclosure.contains("720")
            && hard_risk_disclosure.contains("multipoint_acoustic_risk_worst")
            && hard_risk_disclosure.contains("validation/holdout"),
        "multipoint_acoustic_risk_disclosure 必须完整披露风险口径与限制：{hard_risk_disclosure}"
    );
    let all_risk = &design["position_acoustic_risk"];
    assert_eq!(
        all_risk["scope"],
        json!("all_measurement_positions"),
        "position_acoustic_risk 必须标注覆盖全部测点：{all_risk}"
    );
    assert_eq!(
        all_risk["position_mode"],
        json!("multipoint"),
        "多点 position_acoustic_risk 必须标 position_mode=multipoint：{all_risk}"
    );
    let all_risk_positions = all_risk["positions"]
        .as_array()
        .unwrap_or_else(|| panic!("position_acoustic_risk.positions 必须是数组：{all_risk}"));
    assert_eq!(
        all_risk_positions.len(),
        3,
        "position_acoustic_risk 必须覆盖 design 2 个 + validation 1 个测点：{all_risk}"
    );
    assert_eq!(all_risk["design_worst_position_count"], json!(2));
    assert_eq!(all_risk["holdout_worst_position_count"], json!(1));
    for (key, expect_holdout) in [("design_worst", false), ("holdout_worst", true)] {
        let summary = &all_risk[key];
        assert!(
            summary.is_object(),
            "position_acoustic_risk.{key} 必须是对象：{all_risk}"
        );
        for field in ["worst_pre_peak_position_id", "worst_pre_energy_position_id"] {
            let position_id = summary[field]
                .as_str()
                .unwrap_or_else(|| panic!("{key}.{field} 必须是字符串：{summary}"));
            let item = all_risk_positions
                .iter()
                .find(|item| item["position_id"] == json!(position_id))
                .unwrap_or_else(|| panic!("{key}.{field}={position_id} 必须存在于 positions"));
            let is_holdout = item["optimization_role"] == json!("validation_holdout");
            assert_eq!(
                is_holdout, expect_holdout,
                "{key}.{field}={position_id} 汇总范围与 optimization_role 不一致"
            );
        }
    }
    let mut design_within_count = 0usize;
    let mut design_exceed_count = 0usize;
    let mut holdout_within_count = 0usize;
    let mut holdout_exceed_count = 0usize;
    let mut design_max_excess = 0.0f64;
    let mut holdout_max_excess = 0.0f64;
    for (id, _, _, _, optimization_role, _) in &expected {
        let item = all_risk_positions
            .iter()
            .find(|item| item["position_id"] == json!(id))
            .unwrap_or_else(|| panic!("position_acoustic_risk 缺测点 {id}：{all_risk}"));
        assert_eq!(item["optimization_role"], json!(optimization_role));
        let channels = item["channels"]
            .as_array()
            .unwrap_or_else(|| panic!("position_acoustic_risk[{id}].channels 必须是数组：{item}"));
        assert!(!channels.is_empty());
        for channel in channels {
            let window = channel["pre_window_samples"]
                .as_u64()
                .unwrap_or_else(|| panic!("channels[].pre_window_samples 必须存在：{channel}"));
            assert!(matches!(window, 96 | 240 | 720));
            let role = channel["role"]
                .as_str()
                .unwrap_or_else(|| panic!("channels[].role 必须存在：{channel}"));
            assert!(matches!(role, "main" | "support" | "sub"));
            assert!(channel["pre_peak_db"]
                .as_f64()
                .expect("pre_peak_db")
                .is_finite());
            assert!(channel["pre_energy_db"]
                .as_f64()
                .expect("pre_energy_db")
                .is_finite());
        }
        assert!(item["max_pre_peak_db"]
            .as_f64()
            .expect("max_pre_peak_db")
            .is_finite());
        assert!(item["max_pre_energy_db"]
            .as_f64()
            .expect("max_pre_energy_db")
            .is_finite());
        assert_eq!(item["limit_pre_peak_db"], json!(-40.0));
        let within = item["within_internal_limit"].as_bool().unwrap_or_else(|| {
            panic!("position_acoustic_risk[{id}].within_internal_limit 必须是布尔：{item}")
        });
        let expect_within = item["max_pre_peak_db"].as_f64().expect("max_pre_peak_db")
            <= item["limit_pre_peak_db"]
                .as_f64()
                .expect("limit_pre_peak_db")
            && item["max_pre_energy_db"]
                .as_f64()
                .expect("max_pre_energy_db")
                <= item["limit_pre_energy_db"]
                    .as_f64()
                    .expect("limit_pre_energy_db");
        assert_eq!(
            within, expect_within,
            "within_internal_limit 与峰/能量内部线不一致"
        );
        let expected_excess = (item["max_pre_peak_db"].as_f64().expect("max_pre_peak_db")
            - item["limit_pre_peak_db"]
                .as_f64()
                .expect("limit_pre_peak_db"))
        .max(
            item["max_pre_energy_db"]
                .as_f64()
                .expect("max_pre_energy_db")
                - item["limit_pre_energy_db"]
                    .as_f64()
                    .expect("limit_pre_energy_db"),
        )
        .max(0.0);
        if item["optimization_role"] == json!("validation_holdout") {
            holdout_max_excess = holdout_max_excess.max(expected_excess);
            if within {
                holdout_within_count += 1;
            } else {
                holdout_exceed_count += 1;
            }
        } else {
            design_max_excess = design_max_excess.max(expected_excess);
            if within {
                design_within_count += 1;
            } else {
                design_exceed_count += 1;
            }
        }
    }
    assert_eq!(
        all_risk["worst_excess_db"],
        json!(design_max_excess.max(holdout_max_excess)),
        "position_acoustic_risk 顶层 worst_excess_db 必须等于全部测点最大超出量"
    );
    assert_eq!(
        all_risk["design_worst"]["worst_excess_db"],
        json!(design_max_excess),
        "design_worst.worst_excess_db 必须等于 design 测点最大超出量"
    );
    assert_eq!(
        all_risk["holdout_worst"]["worst_excess_db"],
        json!(holdout_max_excess),
        "holdout_worst.worst_excess_db 必须等于 holdout 测点最大超出量"
    );
    assert_eq!(
        all_risk["positions_within_internal_limit"],
        json!(design_within_count + holdout_within_count)
    );
    assert_eq!(
        all_risk["positions_exceeding_internal_limit"],
        json!(design_exceed_count + holdout_exceed_count)
    );
    assert_eq!(
        all_risk["design_within_internal_limit_position_count"],
        json!(design_within_count)
    );
    assert_eq!(
        all_risk["design_exceeding_internal_limit_position_count"],
        json!(design_exceed_count)
    );
    assert_eq!(
        all_risk["holdout_within_internal_limit_position_count"],
        json!(holdout_within_count)
    );
    assert_eq!(
        all_risk["holdout_exceeding_internal_limit_position_count"],
        json!(holdout_exceed_count)
    );
    let all_risk_disclosure = all_risk["disclosure"]
        .as_str()
        .expect("position_acoustic_risk.disclosure 必须是字符串");
    assert!(
        all_risk_disclosure.contains("全测点声学时域风险报告")
            && all_risk_disclosure.contains("validation/holdout")
            && all_risk_disclosure.contains("sub 输入使用 15 ms")
            && all_risk_disclosure.contains("未按单只扬声器隔离输出")
            && all_risk_disclosure.contains("worst_pre_peak_db / worst_pre_energy_db")
            && all_risk_disclosure.contains("channels[].role")
            && all_risk_disclosure.contains("不是实测")
            && all_risk_disclosure.contains("within_internal_limit")
            && all_risk_disclosure.contains("positions_within_internal_limit")
            && all_risk_disclosure.contains("不是 Dirac 合格结论"),
        "position_acoustic_risk.disclosure 必须披露全测点风险口径：{all_risk_disclosure}"
    );
    assert_eq!(all_risk["position_count"], json!(3));
    let mut max_peak = f64::NEG_INFINITY;
    let mut max_peak_position = String::new();
    let mut max_peak_input = 0u64;
    let mut max_peak_role = String::new();
    let mut max_energy = f64::NEG_INFINITY;
    for item in all_risk_positions {
        let id = item["position_id"].as_str().expect("position_id");
        for channel in item["channels"].as_array().expect("channels") {
            let peak = channel["pre_peak_db"].as_f64().expect("pre_peak_db");
            let energy = channel["pre_energy_db"].as_f64().expect("pre_energy_db");
            if peak > max_peak {
                max_peak = peak;
                max_peak_position = id.to_string();
                max_peak_input = channel["input"].as_u64().expect("input");
                max_peak_role = channel["role"].as_str().expect("role").to_string();
            }
            if energy > max_energy {
                max_energy = energy;
            }
        }
    }
    assert_eq!(
        all_risk["worst_pre_peak_db"]
            .as_f64()
            .expect("worst_pre_peak_db"),
        max_peak,
        "worst_pre_peak_db 必须等于全部测点全部输入声道最大值"
    );
    assert_eq!(
        all_risk["worst_pre_peak_position_id"],
        json!(max_peak_position)
    );
    assert_eq!(all_risk["worst_pre_peak_input"], json!(max_peak_input));
    assert_eq!(all_risk["worst_pre_peak_role"], json!(max_peak_role));
    assert_eq!(
        all_risk["worst_pre_energy_db"]
            .as_f64()
            .expect("worst_pre_energy_db"),
        max_energy,
        "worst_pre_energy_db 必须等于全部测点全部输入声道最大值"
    );
    assert_eq!(all_risk["limit_pre_peak_db"], json!(-40.0));
    assert_eq!(all_risk["limit_pre_energy_db"], json!(-40.0));
    assert_eq!(
        all_risk["worst_pre_peak_exceeds_internal_limit"],
        json!(max_peak > -40.0)
    );
    assert_eq!(
        all_risk["worst_pre_energy_exceeds_internal_limit"],
        json!(max_energy > -40.0)
    );
    assert_eq!(all_risk["limits_are_internal_only"], json!(true));
    let total_positions = design["position_reports"]
        .as_array()
        .expect("position_reports 必须是数组")
        .len() as u64;
    let design_positions = design["optimization_positions"]
        .as_array()
        .expect("optimization_positions 必须是数组")
        .len() as u64;
    let holdout_positions = design["validation_positions"]
        .as_array()
        .expect("validation_positions 必须是数组")
        .len() as u64;
    assert_eq!(total_positions, design_positions + holdout_positions);
    assert_position_spread(design, total_positions, design_positions, holdout_positions);
    assert_support_fallback_disclosure(design);
    assert_dirac_baseline_reference(design);
}

fn budget_request(
    project: &str,
    group_curves: BTreeMap<String, String>,
    budget_ms: f64,
) -> SolveRequest {
    let mut req = request(project, group_curves);
    req.total_latency_budget_ms = Some(budget_ms);
    req
}

fn solve_budget_fixture(tag: &str, budget_ms: f64) -> (TempProject, SolveOutcome) {
    let project = TempProject::new(tag);
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let req = budget_request("demo", curves(&[("front", &curve)]), budget_ms);
    let outcome = solve_project(project.path(), &req, &group).expect("budget solve");
    (project, outcome)
}

#[test]
fn budget_hybrid_without_all_group_uses_declared_group_curve_with_disclosed_fallback() {
    let (project, solution) = solve_budget_fixture("budget-no-all-group-fallback", 120.0);
    let on_disk: Value = read_json(&solution.solution_path);
    let design = &on_disk["design"];
    let target_source = design["target_source"]
        .as_str()
        .unwrap_or_else(|| panic!("design.target_source 必须存在：{design}"));
    assert!(
        target_source.starts_with("fallback_project_group_curve:front:"),
        "项目只声明 front 分组曲线时，预算设计必须使用该曲线并标为 fallback，不能退回 default_flat_0db：{target_source}"
    );
    assert!(
        target_source.contains("no all group declared")
            && target_source.contains("per-group targets not individually mapped"),
        "fallback 目标来源必须明确说明单曲线模型与未逐组映射：{target_source}"
    );
    assert!(
        !target_source.contains("default_flat_0db"),
        "不得静默退回 default_flat_0db：{target_source}"
    );
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("HF 卫星 lane 与低音炮（sub）输入均已按所属项目分组曲线逐 lane / 逐 sub 映射")
            && disclosure.contains("卫星 LF 分支目标按 T_i·C_LP/(C_LP+C_HP) 逐 lane 拆分")
            && disclosure.contains("sub 输入（只 LF）的 LF 分支与系统目标均为 S_j·C_LP")
            && disclosure.contains("非完整逐输入/逐组联合目标、非跨输入联合优化"),
        "disclosure 必须如实说明逐 lane/逐 sub 映射已贯通 LF MIMO/joint、基础 target 仍作回退、非跨输入联合优化：{design}"
    );
    assert_eq!(on_disk["inputs"]["design_mode"], json!("budget_hybrid"));
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须为布尔：{design}"
    );
    let _ = project;
}

#[test]
fn budget_hybrid_single_point_is_budget_driven_and_keeps_identity() {
    let (project, solution) = solve_budget_fixture("budget-hybrid-120", 120.0);
    let plan = Plan::decode(&solution.plan_bytes).expect("ABI v3 decode");
    assert_eq!(plan.sample_rate, RATE);
    assert!(
        plan.post_fir.is_none(),
        "预算混合相位方案必须保持 ABI v3（不产生 post_fir）"
    );
    assert!(plan.crossover.is_some(), "预算方案必须含分频段");
    let matrix = plan.matrix.as_ref().expect("预算方案必须含 lane 矩阵段");
    assert!(matrix.rows > 0 && matrix.cols > 0, "矩阵段必须非空");

    let on_disk: Value = read_json(&solution.solution_path);
    assert_eq!(on_disk["schema"], json!("khaen-calibration-solution/v1"));
    assert_eq!(on_disk["inputs"]["design_mode"], json!("budget_hybrid"));
    let design = &on_disk["design"];
    assert_eq!(design["mode"], json!("budget_hybrid"));
    // 2 通道夹具按现有布局规则把最后一只当低音炮，n_hf_speakers=1（见下方断言），
    // 因此逐 HF lane 增益披露长度必须是 1 而不是通道数 2。
    assert_gain_headroom_disclosure(design, 1);
    assert!(
        design["status"].is_string(),
        "design.status 必须存在：{design}"
    );
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须如实披露：{design}"
    );
    let iterations = design["hf_refine_iterations"]
        .as_u64()
        .expect("design.hf_refine_iterations 必须存在");
    assert!(
        iterations <= 2,
        "外层 HF/LF 迭代最多 2 次（多点受控二次迭代）：{design}"
    );
    let refine_notes = design["hf_refine_notes"]
        .as_array()
        .expect("design.hf_refine_notes 必须是数组");
    assert!(
        refine_notes
            .iter()
            .filter_map(Value::as_str)
            .any(|n| n.contains("采用条件") || n.contains("未采用")),
        "design.hf_refine_notes 必须披露复合判据与采用/未采用原因：{design}"
    );
    let actual_ms = design["budget_ledger"]["actual_total_delay_ms"]
        .as_f64()
        .expect("budget_ledger.actual_total_delay_ms");
    let host_admission = khaen_host::admission::admit(
        &plan,
        &khaen_host::admission::AdmissionLimits {
            max_latency_samples: 5760,
            ..Default::default()
        },
    );
    let host_latency_samples = host_admission.budget.latency_samples;
    assert!(
        host_latency_samples <= 5760,
        "导出方案经 host admission 的真实图延迟 {host_latency_samples} samples 必须 ≤ 用户 120 ms 预算 5760 samples"
    );
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"].as_u64(),
        Some(host_latency_samples),
        "design.budget_ledger.actual_total_delay_samples 必须报告 host admission 复核的真实图延迟，而不是名义 D_sys"
    );
    assert_eq!(
        design["plan_host_latency_samples"].as_u64(),
        Some(host_latency_samples),
        "design.plan_host_latency_samples 必须与 host admission 一致"
    );
    let breakdown = &design["plan_latency_breakdown"];
    let modeled = breakdown["crossover_samples"]
        .as_u64()
        .expect("crossover_samples")
        + breakdown["matrix_samples"]
            .as_u64()
            .expect("matrix_samples")
        + breakdown["post_fir_samples"]
            .as_u64()
            .expect("post_fir_samples")
        + breakdown["protection_samples"]
            .as_u64()
            .expect("protection_samples");
    assert_eq!(
        breakdown["post_fir_samples"].as_u64(),
        Some(0),
        "预算混合相位方案不得含 post_fir 延迟"
    );
    assert_eq!(breakdown["modeled_samples"].as_u64(), Some(modeled));
    assert_eq!(
        breakdown["total_samples"].as_u64(),
        Some(host_latency_samples),
        "plan_latency_breakdown.total_samples 必须等于 host admission 真实图延迟"
    );
    assert_eq!(
        breakdown["whole_graph_impulse_peak_samples"].as_u64(),
        Some(host_latency_samples),
        "整图脉冲峰应记录实测峰而非 None"
    );
    assert_eq!(
        breakdown["impulse_excess_samples"].as_u64(),
        Some(host_latency_samples - modeled),
        "脉冲超额必须单独列为 total - modeled，不摊进任何单项"
    );
    let ledger_stages = design["plan_latency_ledger"]["stages"]
        .as_array()
        .expect("plan_latency_ledger.stages");
    let ledger_sum: u64 = ledger_stages
        .iter()
        .map(|stage| stage["samples"].as_u64().expect("ledger stage samples"))
        .sum();
    assert_eq!(
        ledger_sum, host_latency_samples,
        "khaen-core 延迟账本合计必须等于 host admission 图延迟"
    );
    assert!(
        ledger_stages.iter().any(|stage| {
            stage["kind"] == json!("crossover") && stage["source"] == json!("plan_derived")
        }) && ledger_stages
            .iter()
            .any(|stage| stage["kind"] == json!("matrix")
                && stage["source"] == json!("plan_derived")),
        "账本必须包含 plan_derived 的 crossover/matrix 阶段"
    );
    if host_latency_samples > modeled {
        assert!(
            ledger_stages.iter().any(|stage| {
                stage["kind"] == json!("other") && stage["source"] == json!("measured")
            }),
            "整图脉冲峰超过建模和时，账本必须含一条 measured 的 other 阶段"
        );
    }
    assert!(
        actual_ms <= 120.0 + 1e-9,
        "实际总延迟 {actual_ms} ms 不得超过用户预算 120 ms"
    );
    assert_eq!(design["n_hf_speakers"], json!(1));
    assert_eq!(
        design["subwoofer_source"],
        json!("fallback_assumed_last_measured_no_measured_sub"),
        "2 通道布局无 sub 组时必须如实披露回退假设：{design}"
    );
    assert!(
        design["channel_mapping_assumption"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "必须披露通道映射假设：{design}"
    );
    assert!(
        design["target_source"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "必须披露目标曲线来源：{design}"
    );
    assert!(
        design["disclosure"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "必须带 disclosure：{design}"
    );
    // 2ch 回退：唯一 HF 卫星 lane（front DAC 0）保守/常规 Main 2 ms；sub（DAC 1，最后一只回退）不在 HF 门。
    assert_per_lane_dirac_roles(design, &["main"], &[2.0]);
    let reference = &design["dirac_baseline_reference"];
    assert_eq!(reference["applied_design_role"], json!("main"));
    assert_eq!(reference["applied_pre_ringing_window_ms"], json!(2.0));
    // 2ch 单点：逐座位响应报告 1 条 single-point（design），4 频带指标有限。
    assert_single_point_position_reports(design);
    // 方案身份与磁盘字节、manifest 对账一致（apply 的 verify 入口）。
    assert_eq!(solution.plan_sha256, sha256_hex(&solution.plan_bytes));
    assert_eq!(solution.plan_graph_id, plan.graph_id_hex());
    let verified = verify_solve_plan(
        project.path(),
        "budget-hybrid-job",
        &SolvePlanExpectation::default(),
    )
    .expect("verify_solve_plan 必须接受预算方案");
    assert_eq!(verified.plan_sha256, solution.plan_sha256);
    assert_eq!(verified.plan_graph_id, solution.plan_graph_id);
    assert_eq!(verified.plan_bytes, solution.plan_bytes.len() as u64);

    // 同一测量走无预算旧路径：方案字节必须与新路径不同，且旧路径不写 design。
    let legacy_project = TempProject::new("budget-legacy-control");
    write_two_channel_measurement(legacy_project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(legacy_project.path(), "front", &layout);
    let legacy_req = request("demo", curves(&[("front", &curve)]));
    let legacy = solve_project(legacy_project.path(), &legacy_req, &group).expect("legacy solve");
    let legacy_plan = Plan::decode(&legacy.plan_bytes).expect("legacy ABI v3 decode");
    assert!(legacy_plan.post_fir.is_none());
    assert!(legacy_plan.protection.is_some(), "旧 PEQ 路径仍产出保护段");
    assert!(
        legacy.solution["design"].is_null(),
        "旧 PEQ 路径不写 design：{}",
        legacy.solution
    );
    assert!(
        legacy.solution["inputs"]["design_mode"].is_null(),
        "旧 PEQ 路径不写 inputs.design_mode：{}",
        legacy.solution
    );
    assert_ne!(
        solution.plan_bytes, legacy.plan_bytes,
        "预算混合相位方案必须与旧 PEQ 方案不同"
    );
}

#[test]
fn budget_value_changes_the_design_and_fir() {
    let (_p120, first) = solve_budget_fixture("budget-hybrid-a", 120.0);
    let (_p220, second) = solve_budget_fixture("budget-hybrid-b", 220.0);
    let d120 = &first.solution["design"];
    let d220 = &second.solution["design"];
    let l120 = d120["budget_ledger"]["total_budget_samples_floor"]
        .as_u64()
        .expect("120ms ledger");
    let l220 = d220["budget_ledger"]["total_budget_samples_floor"]
        .as_u64()
        .expect("220ms ledger");
    assert_eq!(l120, 5_760, "120 ms @48k = 5760 samples");
    assert_eq!(l220, 10_560, "220 ms @48k = 10560 samples");
    assert_ne!(
        first.plan_bytes, second.plan_bytes,
        "不同预算必须驱动出不同的方案字节"
    );
    let a120 = d120["budget_ledger"]["actual_total_delay_ms"]
        .as_f64()
        .expect("actual 120");
    let a220 = d220["budget_ledger"]["actual_total_delay_ms"]
        .as_f64()
        .expect("actual 220");
    assert!(a120 <= 120.0 + 1e-9 && a220 <= 220.0 + 1e-9);
    let taps120 = d120["selected_candidate"]["report"]["hf_taps"]
        .as_u64()
        .or_else(|| d120["selected_candidate"]["report"]["taps"].as_u64());
    let taps220 = d220["selected_candidate"]["report"]["hf_taps"]
        .as_u64()
        .or_else(|| d220["selected_candidate"]["report"]["taps"].as_u64());
    assert!(
        a220 != a120 || taps120 != taps220,
        "预算变化必须反映在实际延迟或 FIR 抽头上（允许较大预算选出更优但延迟更低的候选）：120ms={a120} taps={taps120:?}; 220ms={a220} taps={taps220:?}"
    );
}

#[test]
fn budget_too_tight_fails_structurally_with_minimum_required() {
    let project = TempProject::new("budget-too-tight");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let req = budget_request("demo", curves(&[("front", &curve)]), 0.5);
    let error = solve_project(project.path(), &req, &group)
        .expect_err("0.5 ms 无法容纳任何合法 FIR 候选，必须结构化失败而不是 panic");
    assert_eq!(error.code(), E_SOLVE_ADMISSION, "{error}");
    assert_eq!(error.stage(), STAGE_COMPILE, "{error}");
    assert!(
        error.message().contains("minimum required"),
        "失败信息必须附最小所需延迟：{error}"
    );
    assert!(
        error.message().contains("total_latency_budget_ms"),
        "失败信息必须指出预算字段：{error}"
    );
    assert!(
        error.message().contains("available for FIR 0 samples"),
        "0.5 ms 预算扣除重采样侧延迟后可用 FIR 必须如实报 0（不能把侧延迟排除后高报）：{error}"
    );
    assert!(
        error.message().contains("重采样器侧延迟 255 samples"),
        "最小所需总延迟必须与 available_for_fir 一致地计入重采样器侧延迟 255 samples：{error}"
    );
    assert!(
        !project.path().join("plan/plan.bin").exists(),
        "预算不足不得写出假方案"
    );
}

#[test]
fn runtime_stage_delays_too_large_fails_structurally_with_minimum_required() {
    let project = TempProject::new("runtime-stage-budget-too-tight");
    write_two_channel_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let curve = default_curve_group(project.path(), "front", &layout);
    let mut req = budget_request("demo", curves(&[("front", &curve)]), 120.0);
    // 120 ms 预算被 200 ms 的运行时阶段占满：剩余预算无法容纳任何合法 FIR，必须结构化失败。
    req.runtime_stage_delays_ms = Some(RuntimeStageDelaysInput {
        input_jitter_buffer: Some(200.0),
        asrc: None,
        block_scheduling: None,
        device_buffer: None,
    });
    let error = solve_project(project.path(), &req, &group)
        .expect_err("运行时阶段延迟超过总预算必须结构化失败而不是 panic 或写出假方案");
    assert_eq!(error.code(), E_SOLVE_ADMISSION, "{error}");
    assert_eq!(error.stage(), STAGE_COMPILE, "{error}");
    assert!(
        error.message().contains("minimum required"),
        "失败信息必须附最小所需延迟（含运行时阶段）：{error}"
    );
    assert!(
        error.message().contains("total_latency_budget_ms"),
        "失败信息必须指出预算字段：{error}"
    );
    assert!(
        error.message().contains("200") || error.message().contains("runtime"),
        "失败信息必须让运行时阶段延迟的占用可审计：{error}"
    );
    assert!(
        error.message().contains("205.33") && error.message().contains("9856"),
        "失败信息的最小所需总延迟必须包含 200 ms 运行时阶段预留与 255 samples 重采样器侧延迟（9856 samples = 205.3333 ms）：{error}"
    );
    assert!(
        error.message().contains("重采样器侧延迟 255 samples"),
        "失败信息必须说明最小所需总延迟已计入重采样器侧延迟 255 samples：{error}"
    );
    assert!(
        !project.path().join("plan/plan.bin").exists(),
        "运行时阶段预算不足不得写出假方案"
    );
}

#[test]
fn budget_hybrid_seven_channel_single_point_maps_all_channels() {
    let project = TempProject::new("budget-hybrid-7ch-120");
    write_seven_channel_measurement(project.path());
    let group = derivation_412();
    let layout = group.layout.clone().expect("4.1.2 derived layout");
    assert_eq!(layout, "4.1.2", "7 通道布局必须派生为 4.1.2");
    let curve = default_curve_group(project.path(), "all", &layout);
    let mut req = budget_request("demo", curves(&[("all", &curve)]), 120.0);
    req.channels = Some(7);
    let solution = solve_project(project.path(), &req, &group).expect("7ch budget solve");

    // 方案 ABI v3：可解码、无 post_fir、矩阵宽度 = 7 输入 × 7 DAC、路由 7 路 [0..=6]。
    let plan = Plan::decode(&solution.plan_bytes).expect("7ch ABI v3 decode");
    assert_eq!(plan.sample_rate, RATE, "方案采样率必须等于测量采样率");
    assert!(
        plan.post_fir.is_none(),
        "预算混合相位方案必须保持 ABI v3（不产生 post_fir）"
    );
    let crossover = plan.crossover.as_ref().expect("7ch 预算方案必须含分频段");
    // 分频后 lane = 7 只扬声器的 LF 路 + 前 6 只卫星的 HF 路 = 13；矩阵 cols 必须等于分频 lane 数，
    // rows 必须等于 7 个 DAC 输出 lane。
    assert_eq!(crossover.lanes, 13, "分频 lane 数必须为 7 LF + 6 HF = 13");
    let matrix = plan.matrix.as_ref().expect("7ch 方案必须含 lane 矩阵段");
    assert_eq!(matrix.rows, 7, "矩阵行数（DAC lane）必须为 7");
    assert_eq!(
        matrix.cols, 13,
        "矩阵列数（分频后 lane）必须等于 7 LF + 6 HF = 13"
    );
    let routing = plan.routing.as_ref().expect("7ch 方案必须含 routing 段");
    assert_eq!(routing.dac_channels, 7, "routing.dac_channels 必须为 7");
    assert_eq!(
        routing.routes,
        (0u16..7).map(|lane| (lane, lane)).collect::<Vec<_>>(),
        "routing 必须把 lane 0..=6 逐路接到 DAC 0..=6"
    );

    // 求解摘要与 design 诊断。
    assert_eq!(
        solution.solution["inputs"]["design_mode"],
        json!("budget_hybrid"),
        "solution.inputs.design_mode 必须为 budget_hybrid"
    );
    let design = &solution.solution["design"];
    assert_eq!(
        design["n_hf_speakers"],
        json!(6),
        "7 只中最后一只为低音炮：n_hf_speakers=6"
    );
    assert_eq!(
        design["dac_routes"],
        json!([0, 1, 2, 3, 4, 5, 6]),
        "design.dac_routes 必须为 7 个实测通道升序"
    );
    assert_eq!(
        design["subwoofer_dac"],
        json!(6),
        "4.1.2 布局 sub 组低音炮为 DAC 6"
    );
    assert_eq!(
        design["subwoofer_source"],
        json!("group_sub"),
        "低音炮必须来自布局 sub 组而非假定：{design}"
    );
    assert_eq!(
        design["input_channels"],
        json!(7),
        "design.input_channels 必须为 7"
    );
    assert_eq!(
        design["fold_src"],
        json!([0, 1, 2, 3, 4, 5, 6]),
        "design.fold_src 必须为 0..6"
    );
    assert_eq!(
        design["mode"],
        json!("budget_hybrid"),
        "design.mode 必须为 budget_hybrid"
    );
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须如实存在（布尔）"
    );
    assert_eq!(
        design["lf_mimo_enabled"],
        json!(true),
        "预算设计必须如实披露 LF MIMO 已开启"
    );

    // host admission 延迟 ≤ 120 ms = 5760 samples，且账本与 admission 一致。
    let host_latency_samples = design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples 必须存在");
    assert!(
        host_latency_samples <= 5760,
        "7ch 方案经 host admission 的真实图延迟 {host_latency_samples} samples 必须 ≤ 120 ms 预算 5760 samples"
    );
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host_latency_samples),
        "design.budget_ledger.actual_total_delay_samples 必须等于 host admission 图延迟"
    );
    assert!(
        !solution.plan_bytes.is_empty() && project.path().join("plan/plan.bin").exists(),
        "7ch 预算求解必须落盘 plan/plan.bin"
    );
    // 逐 HF lane 角色窗口：4.1.2 的 6 个 HF 卫星 lane（DAC 0..=5，非低音炮升序）：
    // front(0,1) -> main 2 ms；surround(2,3)/height(4,5) -> support 5 ms；sub(6) 不在 HF 门。
    assert_per_lane_dirac_roles(
        design,
        &["main", "main", "support", "support", "support", "support"],
        &[2.0, 2.0, 5.0, 5.0, 5.0, 5.0],
    );
    let reference = &design["dirac_baseline_reference"];
    assert_eq!(reference["applied_design_role"], json!("per_lane"));
    assert!(reference["applied_pre_ringing_window_ms"].is_null());
    // 7ch 单点：逐座位响应报告 1 条 single-point（design），4 频带指标有限。
    assert_single_point_position_reports(design);
}

#[test]
fn budget_hybrid_subwoofer_follows_layout_sub_group_not_max_channel() {
    let project = TempProject::new("budget-hybrid-sub-middle-120");
    write_five_channel_sub_not_last_measurement(project.path());
    let group = derivation_41_sub_middle();
    let layout = group.layout.clone().expect("4.1 derived layout");
    let curve = default_curve_group(project.path(), "all", &layout);
    let mut req = budget_request("demo", curves(&[("all", &curve)]), 120.0);
    req.channels = Some(5);
    let solution = solve_project(project.path(), &req, &group).expect("5ch budget solve");

    let plan = Plan::decode(&solution.plan_bytes).expect("5ch ABI v3 decode");
    assert!(
        plan.post_fir.is_none(),
        "预算方案必须保持 ABI v3 无 post_fir"
    );
    let crossover = plan.crossover.as_ref().expect("5ch 预算方案必须含分频段");
    assert_eq!(crossover.lanes, 9, "5 LF + 4 HF = 9 条分频 lane");
    let matrix = plan.matrix.as_ref().expect("5ch 方案必须含 lane 矩阵段");
    assert_eq!((matrix.rows, matrix.cols), (5, 9), "矩阵必须为 5 行 × 9 列");
    let routing = plan.routing.as_ref().expect("5ch 方案必须含 routing 段");
    assert_eq!(routing.dac_channels, 5);
    assert_eq!(
        routing.routes,
        vec![(0, 0), (1, 1), (2, 2), (3, 4), (4, 3)],
        "布局低音炮 DAC 3 必须作为最后一只扬声器（lane 4）路由，最大通道 DAC 4 是卫星"
    );

    let design = &solution.solution["design"];
    assert_eq!(
        design["dac_routes"],
        json!([0, 1, 2, 4, 3]),
        "低音炮不在最大通道时 dac_routes 必须把 sub 排最后：{design}"
    );
    assert_eq!(design["subwoofer_dac"], json!(3));
    assert_eq!(design["subwoofer_source"], json!("group_sub"));
    assert_eq!(design["n_hf_speakers"], json!(4));
    assert_eq!(design["input_channels"], json!(5));
    assert!(
        design["channel_mapping_assumption"]
            .as_str()
            .unwrap_or_default()
            .contains("subwoofer_dac=Some(3) last"),
        "映射假设必须写明 subwoofer_dac=3 排在最后：{design}"
    );
    let host_latency_samples = design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples 必须存在");
    assert!(host_latency_samples <= 5760);
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host_latency_samples)
    );
    // 逐 HF lane 角色窗口：4.1 的 4 个 HF 卫星 lane（非低音炮升序 DAC 0,1,2,4）：
    // front(0,1) -> main 2 ms；surround(2,4) -> support 5 ms；sub(3) 不在 HF 门（扬声器顺序最后）。
    assert_per_lane_dirac_roles(
        design,
        &["main", "main", "support", "support"],
        &[2.0, 2.0, 5.0, 5.0],
    );
    let reference = &design["dirac_baseline_reference"];
    assert_eq!(reference["applied_design_role"], json!("per_lane"));
    assert!(reference["applied_pre_ringing_window_ms"].is_null());
    println!(
        "5ch dirac per-lane evidence: roles={} windows={} applied_design_role={} applied_pre_ringing_window_ms={} worst_pre_peak_db={} worst_pre_energy_db={} worst_pre_margin_db={} met_gate={}",
        reference["applied_design_roles_by_hf_lane"],
        reference["applied_pre_ringing_window_ms_by_hf_lane"],
        reference["applied_design_role"],
        reference["applied_pre_ringing_window_ms"],
        reference["worst_pre_peak_db"],
        reference["worst_pre_energy_db"],
        reference["worst_pre_margin_db"],
        reference["met_gate"],
    );
    // 5ch 单点：逐座位响应报告 1 条 single-point（design），4 频带指标有限。
    assert_single_point_position_reports(design);
}

/// 预算混合相位：HF 卫星 lane 逐 lane 使用所属项目分组目标曲线（front → L/R，surround → Ls/Rs），
/// 低音炮不占 HF lane；HF 稳健残差目标、LF MIMO 种子/重解（联合校准与固定预算 HF 下的 LF
/// 重优化）、联合目标/阶段指标、system_metrics/内部质量门/position_reports 的 HF 输入均按
/// 逐 lane 目标评估（卫星 LF 分支目标按 T_i 拆分；sub 输入仍用单一系统目标 T·C_LP，
/// 无 all 时 base 回退到主组 front），边界在 design.target_mapping 中如实披露。
/// 合成夹具上的模型预测，不是实测、不是 Dirac 合格结论。
#[test]
fn budget_hybrid_hf_lanes_use_per_lane_group_target_curves() {
    let project = TempProject::new("budget-hybrid-per-lane-hf-groups");
    write_five_channel_sub_not_last_measurement(project.path());
    let group = derivation_41_sub_middle();
    let layout = group.layout.clone().expect("4.1 derived layout");
    let front_id = write_curve(
        project.path(),
        curve_content("front", &layout, |hz| if hz < 200.0 { -2.0 } else { 0.0 }),
    );
    let surround_id = write_curve(
        project.path(),
        curve_content(
            "surround",
            &layout,
            |hz| {
                if hz >= 4_000.0 {
                    -6.0
                } else {
                    0.0
                }
            },
        ),
    );
    let sub_id = default_curve_group(project.path(), "sub", &layout);
    assert_ne!(front_id, surround_id, "front/surround 必须是两条不同曲线");
    let mut req = budget_request(
        "demo",
        curves(&[
            ("front", &front_id),
            ("surround", &surround_id),
            ("sub", &sub_id),
        ]),
        120.0,
    );
    req.channels = Some(5);
    let solution =
        solve_project(project.path(), &req, &group).expect("per-lane HF group target budget solve");

    let plan = Plan::decode(&solution.plan_bytes).expect("5ch ABI v3 decode");
    assert!(
        plan.post_fir.is_none(),
        "预算方案必须保持 ABI v3 无 post_fir"
    );
    let design = &solution.solution["design"];
    let mapping = &design["target_mapping"];
    assert_eq!(
        mapping["mode"],
        json!("per_lane_hf_group_curves"),
        "必须声明逐 HF lane 分组目标映射：{mapping}"
    );
    let lanes = mapping["hf_lanes"]
        .as_array()
        .unwrap_or_else(|| panic!("target_mapping.hf_lanes 必须是数组：{mapping}"));
    assert_eq!(lanes.len(), 4, "4 个 HF 卫星 lane（低音炮不计）：{mapping}");
    let expected = [
        (0u16, "front", front_id.as_str()),
        (1, "front", front_id.as_str()),
        (2, "surround", surround_id.as_str()),
        (4, "surround", surround_id.as_str()),
    ];
    for (lane_index, (lane, (expected_dac, group_id, curve_id))) in
        lanes.iter().zip(expected).enumerate()
    {
        assert_eq!(lane["hf_lane"], json!(lane_index), "{lane}");
        assert_eq!(
            lane["dac"],
            json!(expected_dac),
            "HF lane 顺序按非 sub 升序：{lane}"
        );
        assert_eq!(lane["group"], json!(group_id), "{lane}");
        assert_eq!(lane["curve"], json!(curve_id), "{lane}");
        assert!(
            lane["target_points_count"].as_u64().unwrap_or(0) > 1,
            "目标控制点必须实际来自项目分组曲线：{lane}"
        );
    }
    assert!(
        lanes.iter().all(|lane| lane["dac"] != json!(3)),
        "低音炮 DAC 3 不承载 HF lane：{mapping}"
    );
    // 低音炮（sub）输入同样按所属项目分组曲线逐 sub 映射（sub lane 0 = DAC 3 = sub 组）。
    let sub_lanes = mapping["sub_lanes"]
        .as_array()
        .unwrap_or_else(|| panic!("target_mapping.sub_lanes 必须是数组：{mapping}"));
    assert_eq!(
        sub_lanes.len(),
        1,
        "1 个 sub lane（低音炮 DAC 3）：{mapping}"
    );
    assert_eq!(sub_lanes[0]["sub_lane"], json!(0), "{mapping}");
    assert_eq!(sub_lanes[0]["dac"], json!(3), "{mapping}");
    assert_eq!(sub_lanes[0]["group"], json!("sub"), "{mapping}");
    assert_eq!(sub_lanes[0]["curve"], json!(sub_id), "{mapping}");
    assert!(
        sub_lanes[0]["target_points_count"].as_u64().unwrap_or(0) > 1,
        "sub 目标控制点必须实际来自项目分组曲线：{mapping}"
    );
    assert_eq!(
        mapping["sub_target_mapping"],
        json!("per_lane_sub_group_curves"),
        "必须声明逐 sub lane 分组目标映射：{mapping}"
    );
    let target_source = design["target_source"]
        .as_str()
        .unwrap_or_else(|| panic!("design.target_source 必须存在：{design}"));
    assert!(
        target_source.starts_with("fallback_project_group_curve:front:"),
        "无 all 时 LF/系统目标必须 fallback 到主组 front：{target_source}"
    );
    assert_eq!(
        mapping["lf_target_curve"],
        json!("per_lane_hf_group_curves_for_satellite_lf_inputs + per_lane_sub_group_curves_for_sub_inputs"),
        "target_mapping 必须披露 LF 目标：卫星按逐 HF lane 分组目标拆分、sub 按逐 sub 分组目标：{mapping}"
    );
    let lf_mimo_mapping = mapping["lf_mimo_target_mapping"]
        .as_str()
        .unwrap_or_else(|| panic!("target_mapping.lf_mimo_target_mapping 必须存在：{mapping}"));
    assert!(
        lf_mimo_mapping.contains("per_lane_hf_group_curves_for_satellite_lf_inputs")
            && lf_mimo_mapping.contains("per_lane_sub_group_curves_for_sub_inputs")
            && lf_mimo_mapping.contains("T_LF_i")
            && lf_mimo_mapping.contains("T_sub_j = S_j*C_LP")
            && !lf_mimo_mapping.contains("single_system_target_for_sub"),
        "target_mapping 必须披露 LF MIMO 逐 lane 目标（卫星 T_LF_i）+ 逐 sub 目标（S_j*C_LP），不再声称 sub 单一系统目标：{mapping}"
    );
    assert_eq!(
        mapping["system_metrics_target_mapping"],
        json!("per_lane_hf_group_curves + per_lane_sub_group_curves"),
        "target_mapping 必须披露系统指标/内部质量门按逐 HF lane + 逐 sub lane 目标评估：{mapping}"
    );
    assert_eq!(
        mapping["system_gate_target_curve"], mapping["system_metrics_target_mapping"],
        "系统质量门目标映射必须与 system_metrics 口径一致：{mapping}"
    );
    let boundary = mapping["boundary"]
        .as_str()
        .unwrap_or_else(|| panic!("target_mapping.boundary 必须存在：{mapping}"));
    assert!(
        boundary.contains("per-lane declared group target curves")
            && boundary.contains("sub inputs use per-lane declared sub group target curves (S_j*C_LP)")
            && boundary.contains("robust HF residual targets")
            && boundary.contains("LF MIMO seed/reopt")
            && boundary.contains("run_joint_calibration_with_lane_targets_and_sub_targets")
            && boundary.contains("optimize_lf_with_fixed_hf_with_lane_targets_and_sub_targets")
            && boundary.contains("joint objective/stage metrics")
            && boundary.contains("system_metrics/evaluate_system_with_lane_and_sub_targets/internal gate")
            && boundary.contains("position_reports")
            && boundary.contains("satellite LF branch targets are split per lane")
            && boundary.contains("T_LF_i=T_i*C_LP/(C_LP+C_HP)")
            && boundary.contains("sub LF branch targets are S_j*C_LP")
            && boundary.contains("base scalar target/TargetCurve still applies where no lane curve is assigned")
            && boundary.contains("not full per-input/per-group cross-input joint optimization")
            && !boundary.contains("sub inputs against the single system target curve"),
        "边界必须诚实说明 HF 逐 lane 与 sub 逐 sub 目标已贯通 LF MIMO/joint、卫星 LF 按 T_i 拆分、sub 用 S_j*C_LP、仍非完整跨输入联合映射：{boundary}"
    );
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须为布尔：{design}"
    );
    let host_latency_samples = design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples 必须存在");
    assert!(host_latency_samples <= 5760);
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host_latency_samples),
        "budget ledger 与 host admission 延迟必须一致"
    );
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("逐 lane / 逐 sub 映射")
            && disclosure.contains("target_mapping")
            && disclosure.contains("LF MIMO 种子/重解")
            && disclosure.contains("卫星 LF 分支目标")
            && disclosure.contains("sub 输入（只 LF）的 LF 分支与系统目标均为 S_j·C_LP")
            && disclosure.contains("不再使用单一系统目标 T_sub=T·C_LP")
            && disclosure.contains("基础 target/TargetCurve 字段仍保留")
            && disclosure.contains("非完整逐输入/逐组联合目标、非跨输入联合优化")
            && !disclosure.contains("sub 输入（只 LF）仍使用项目单一系统目标"),
        "disclosure 必须说明 HF 逐 lane 与 sub 逐 sub 映射已贯通 LF MIMO/joint、卫星 LF 按 T_i 拆分、sub 用 S_j*C_LP、保留基础 target 回退与非跨输入联合优化边界：{design}"
    );
    // position_reports 逐频带指标必须有限；design/holdout 汇总与 holdout_risk 与逐条指标一致。
    assert_gain_headroom_disclosure(design, 4);
    println!(
        "gain_headroom_disclosure (5ch, 4 HF lanes): hf_lane_gain_db={} lf_mimo_max_gain_db={}",
        design["gain_headroom_disclosure"]["hf_lane_gain_db"],
        design["gain_headroom_disclosure"]["lf_mimo_max_gain_db"]
    );
    // 同一 4.1 夹具：逐 HF lane 角色窗口仍按布局分组（front main / surround support）。
    assert_per_lane_dirac_roles(
        design,
        &["main", "main", "support", "support"],
        &[2.0, 2.0, 5.0, 5.0],
    );
    let reference = &design["dirac_baseline_reference"];
    println!(
        "5ch per-lane-target dirac roles/windows: roles={} windows={} worst_pre_peak_db={} worst_pre_energy_db={} worst_pre_margin_db={}",
        reference["applied_design_roles_by_hf_lane"],
        reference["applied_pre_ringing_window_ms_by_hf_lane"],
        reference["worst_pre_peak_db"],
        reference["worst_pre_energy_db"],
        reference["worst_pre_margin_db"],
    );
    assert_single_point_position_reports(design);
}

/// 预算变化必须重新联合设计整套滤波器（同一 3ch L/R/Lfe 夹具 / 同一逐 HF·sub lane 分组目标
/// 曲线 / 同一单点位置，仅改 `total_latency_budget_ms`）：80 ms 与 120 ms 两预算分别求解并读回
/// solution.json/plan.bin，预算账本（total_budget_samples_floor/available_for_fir_samples）必须随
/// 预算变化；host admission 的真实链延迟必须各自落在预算内，ABI v3 无 post_fir；逐 lane 目标映射
/// 与角色窗口必须与预算无关保持一致；而方案字节、所选候选/D_sys/taps/实际链延迟必须随预算
/// 真正重新求解（不能写死档位）。注意：旧默认候选只有 taps=2048（D_sys<2048）时两预算都饱和在
/// 相同 D_sys、输出相同，本测试按新预期断言二者必须不同（默认候选网格按可用 FIR 预算补齐更大
/// taps/延迟候选后应通过）。选 3ch 夹具是为控制测试耗时（5ch 4.1 两预算实测 ~108s）。
/// 合成夹具上的模型预测，不是实测、不是 Dirac 合格结论。
#[test]
fn budget_change_redesigns_per_lane_group_target_design() {
    struct BudgetSnapshot {
        budget_ms: f64,
        budget_floor: u64,
        status: String,
        met_gate: bool,
        selected_index: u64,
        selected_label: String,
        selected_taps: u64,
        selected_delay_fraction: f64,
        available_for_fir_samples: u64,
        d_sys: Option<u64>,
        actual_samples: u64,
        actual_ms: f64,
        plan_sha256: String,
        plan_bytes: Vec<u8>,
        elapsed: Duration,
        design: Value,
    }

    let total_started = Instant::now();
    let project = TempProject::new("budget-change-per-lane-redesign");
    // 3 通道（L/R/Lfe）合成测量：DAC 0/1 为 front 卫星、DAC 2 为低音炮（延时反相）。
    let stimulus = stimulus();
    let mut captures = Vec::new();
    for channel in 0..3u32 {
        let ir = if channel == 2 {
            delta_ir(512, 300, -0.5)
        } else {
            delta_ir(512, 240, 0.5)
        };
        let samples = synthetic_capture(&stimulus, &ir);
        captures.push(write_capture(project.path(), channel, &samples));
    }
    write_measurement_index(project.path(), captures);
    seal_measurement_manifest(project.path());
    let group = derive_groups(&[
        SpeakerRow {
            channel: 0,
            role: SpeakerRole::L,
        },
        SpeakerRow {
            channel: 1,
            role: SpeakerRole::R,
        },
        SpeakerRow {
            channel: 2,
            role: SpeakerRole::Lfe,
        },
    ]);
    let layout = group.layout.clone().expect("derived layout");
    let front_id = write_curve(
        project.path(),
        curve_content("front", &layout, |hz| if hz < 200.0 { -2.0 } else { 0.0 }),
    );
    let sub_id = default_curve_group(project.path(), "sub", &layout);
    let group_curves = curves(&[("front", &front_id), ("sub", &sub_id)]);

    let mut snapshots = Vec::new();
    for budget_ms in [80.0_f64, 120.0_f64] {
        let budget_floor = (budget_ms / 1000.0 * RATE as f64).floor() as u64;
        let mut req = budget_request("demo", group_curves.clone(), budget_ms);
        req.channels = Some(3);
        let started = Instant::now();
        let outcome = solve_project(project.path(), &req, &group)
            .unwrap_or_else(|error| panic!("{budget_ms} ms 预算求解失败：{error:?}"));
        let elapsed = started.elapsed();

        // 同一个项目目录里后一次求解覆盖 solution.json/plan.bin：读回磁盘核对这就是当前预算的设计。
        let on_disk: Value = read_json(&outcome.solution_path);
        let design = &outcome.solution["design"];
        assert_eq!(
            design, &on_disk["design"],
            "{budget_ms} ms 预算：返回 design 必须与磁盘 solution.json 一致"
        );
        assert_eq!(
            on_disk["design"]["budget_ledger"]["total_budget_samples_floor"].as_u64(),
            Some(budget_floor),
            "{budget_ms} ms 预算：solution.json 预算账本必须记录当前总预算"
        );
        assert_eq!(
            design["mode"],
            json!("budget_hybrid"),
            "{budget_ms} ms 预算：必须走 budget_hybrid 分支"
        );
        let status = design["status"]
            .as_str()
            .unwrap_or_else(|| panic!("{budget_ms} ms 预算：design.status 必须是字符串：{design}"))
            .to_string();
        assert_ne!(
            status, "budget_insufficient",
            "{budget_ms} ms 预算不足（最小所需：{} ms）：{design}",
            design["budget_ledger"]["minimum_required_total_delay_ms"]
        );
        let met_gate = design["met_gate"]
            .as_bool()
            .unwrap_or_else(|| panic!("{budget_ms} ms 预算：design.met_gate 必须为布尔：{design}"));

        let plan = Plan::decode(&outcome.plan_bytes)
            .unwrap_or_else(|error| panic!("{budget_ms} ms 预算：ABI v3 解码失败：{error:?}"));
        assert!(
            plan.post_fir.is_none(),
            "{budget_ms} ms 预算：必须保持 ABI v3 无 post_fir"
        );
        let crossover = plan.crossover.as_ref().expect("3ch 预算方案必须含分频段");
        assert_eq!(
            crossover.lanes, 5,
            "{budget_ms} ms：3 LF + 2 HF = 5 条分频 lane"
        );
        let matrix = plan
            .matrix
            .as_ref()
            .expect("3ch 预算方案必须含 lane 矩阵段");
        assert_eq!(
            (matrix.rows, matrix.cols),
            (3, 5),
            "{budget_ms} ms：矩阵必须为 3 行 × 5 列"
        );

        let ledger = &design["budget_ledger"];
        assert_eq!(
            ledger["total_budget_samples_floor"].as_u64(),
            Some(budget_floor),
            "{budget_ms} ms：total_budget_samples_floor 必须 = floor(ms * 48k)"
        );
        assert_eq!(
            ledger["total_latency_budget_ms"].as_f64(),
            Some(budget_ms),
            "{budget_ms} ms：账本必须记录请求的总预算"
        );
        let host_admission = khaen_host::admission::admit(
            &plan,
            &khaen_host::admission::AdmissionLimits {
                max_latency_samples: budget_floor,
                ..Default::default()
            },
        );
        let host_latency_samples = host_admission.budget.latency_samples;
        assert!(
            host_latency_samples <= budget_floor,
            "{budget_ms} ms 预算：host admission 实际链延迟 {host_latency_samples} samples 必须 ≤ 总预算 {budget_floor} samples"
        );
        assert_eq!(
            ledger["actual_total_delay_samples"].as_u64(),
            Some(host_latency_samples),
            "{budget_ms} ms：budget ledger 实际延迟必须报告 host admission 复核值"
        );
        assert_eq!(
            ledger["plan_host_latency_samples"].as_u64(),
            Some(host_latency_samples),
            "{budget_ms} ms：plan_host_latency_samples 必须与 host admission 一致"
        );
        assert_eq!(
            design["plan_host_latency_samples"].as_u64(),
            Some(host_latency_samples),
            "{budget_ms} ms：design.plan_host_latency_samples 必须与 host admission 一致"
        );
        let actual_ms = ledger["actual_total_delay_ms"]
            .as_f64()
            .unwrap_or_else(|| panic!("{budget_ms} ms：actual_total_delay_ms 必须存在：{design}"));
        assert!(
            actual_ms.is_finite() && actual_ms <= budget_ms + 1e-9,
            "{budget_ms} ms：实际链延迟 {actual_ms} ms 必须有限且 ≤ 总预算"
        );
        assert_eq!(
            design["plan_sha256"].as_str(),
            Some(outcome.plan_sha256.as_str()),
            "{budget_ms} ms：design.plan_sha256 必须与 plan.bin 身份一致"
        );
        assert_eq!(
            sha256_hex(&outcome.plan_bytes),
            outcome.plan_sha256,
            "{budget_ms} ms：plan.bin 字节 sha256 必须与 outcome 身份一致"
        );

        // 系统指标（模型预测）必须是 4 个标准频带且全部有限。
        let system_metrics = design["system_metrics"].as_array().unwrap_or_else(|| {
            panic!("{budget_ms} ms：design.system_metrics 必须是数组：{design}")
        });
        let expected_bands = ["LF 25-150", "Xover 150-250", "HF 250-16k", "Full 25-16k"];
        assert_eq!(
            system_metrics.len(),
            4,
            "{budget_ms} ms：system_metrics 必须给出 4 个标准频带：{design}"
        );
        for (band, expected_name) in system_metrics.iter().zip(expected_bands) {
            assert_eq!(
                band["name"],
                json!(expected_name),
                "{budget_ms} ms：system_metrics 频带顺序/名称必须稳定：{band}"
            );
            for field in [
                "f_lo_hz",
                "f_hi_hz",
                "rms_complex_err_db",
                "ref_rms_complex_err_db",
                "avg_mag_dev_mean_db",
                "avg_mag_dev_max_db",
                "mag_mean_abs_dev_db",
                "mag_max_abs_dev_db",
                "phase_rms_err_deg",
                "spatial_std_mean_db",
                "spatial_std_max_db",
                "mean_group_delay_ms",
                "max_group_delay_ms",
            ] {
                let value = band[field].as_f64().unwrap_or_else(|| {
                    panic!("{budget_ms} ms：system_metrics.{expected_name}.{field} 必须是有限数值：{band}")
                });
                assert!(
                    value.is_finite(),
                    "{budget_ms} ms：system_metrics.{expected_name}.{field} 必须是有限数值：{band}"
                );
            }
        }
        let system_band_rms = |name: &str| -> f64 {
            system_metrics
                .iter()
                .find(|band| band["name"] == json!(name))
                .unwrap_or_else(|| panic!("{budget_ms} ms：system_metrics 缺频带 {name}"))
                ["rms_complex_err_db"]
                .as_f64()
                .expect("system band rms")
        };

        let selected = &design["selected_candidate"];
        let report = &selected["report"];
        let selected_index = selected["index"].as_u64().unwrap_or_else(|| {
            panic!("{budget_ms} ms：selected_candidate.index 必须存在：{selected}")
        });
        let selected_label = report["label"]
            .as_str()
            .unwrap_or_else(|| {
                panic!("{budget_ms} ms：selected_candidate.report.label 必须存在：{report}")
            })
            .to_string();
        let selected_taps = report["taps"].as_u64().unwrap_or_else(|| {
            panic!("{budget_ms} ms：selected_candidate.report.taps 必须存在：{report}")
        });
        let selected_delay_fraction = report["delay_fraction"].as_f64().unwrap_or_else(|| {
            panic!("{budget_ms} ms：selected_candidate.report.delay_fraction 必须存在：{report}")
        });
        let d_sys = report["system_target_delay_samples"].as_u64();
        assert!(selected_taps > 0, "{budget_ms} ms：taps 必须 > 0：{report}");
        assert!(
            selected_delay_fraction > 0.0 && selected_delay_fraction <= 1.0,
            "{budget_ms} ms：delay_fraction 必须在 (0,1]：{report}"
        );
        assert!(
            d_sys.unwrap_or(0) > 0,
            "{budget_ms} ms：D_sys 必须 > 0：{report}"
        );
        assert_eq!(
            ledger["system_target_delay_samples"].as_u64(),
            d_sys,
            "{budget_ms} ms：账本 D_sys 必须与所选候选一致"
        );
        let available_for_fir_samples = ledger["available_for_fir_samples"]
            .as_u64()
            .unwrap_or_else(|| {
                panic!("{budget_ms} ms：available_for_fir_samples 必须存在：{ledger}")
            });

        // 逐 lane 分组目标映射与角色/窗口按布局分组（3ch：DAC 0/1 为 front main，DAC 2 为 sub），与预算无关。
        let mapping = &design["target_mapping"];
        assert_eq!(
            mapping["mode"],
            json!("per_lane_hf_group_curves"),
            "{budget_ms} ms：必须声明逐 HF lane 分组目标映射：{mapping}"
        );
        assert_eq!(
            mapping["sub_target_mapping"],
            json!("per_lane_sub_group_curves"),
            "{budget_ms} ms：必须声明逐 sub lane 分组目标映射：{mapping}"
        );
        let hf_lanes = mapping["hf_lanes"].as_array().unwrap_or_else(|| {
            panic!("{budget_ms} ms：target_mapping.hf_lanes 必须是数组：{mapping}")
        });
        let sub_lanes = mapping["sub_lanes"].as_array().unwrap_or_else(|| {
            panic!("{budget_ms} ms：target_mapping.sub_lanes 必须是数组：{mapping}")
        });
        assert_eq!(
            hf_lanes.len(),
            2,
            "{budget_ms} ms：2 个 HF 卫星 lane：{mapping}"
        );
        assert_eq!(
            sub_lanes.len(),
            1,
            "{budget_ms} ms：1 个 sub lane：{mapping}"
        );
        assert_eq!(
            hf_lanes
                .iter()
                .map(|lane| lane["group"].as_str().expect("hf lane group"))
                .collect::<Vec<_>>(),
            vec!["front", "front"],
            "{budget_ms} ms：HF lane 分组必须按布局 front/front：{mapping}"
        );
        assert_eq!(
            hf_lanes
                .iter()
                .map(|lane| lane["dac"].as_u64().expect("hf lane dac"))
                .collect::<Vec<_>>(),
            vec![0, 1],
            "{budget_ms} ms：HF lane 顺序按非 sub 升序：{mapping}"
        );
        assert_eq!(
            sub_lanes[0]["dac"],
            json!(2),
            "{budget_ms} ms：sub lane DAC 2：{mapping}"
        );
        assert_eq!(
            sub_lanes[0]["group"],
            json!("sub"),
            "{budget_ms} ms：sub lane 必须映射 sub 分组曲线：{mapping}"
        );
        assert_per_lane_dirac_roles(design, &["main", "main"], &[2.0, 2.0]);
        assert_gain_headroom_disclosure(design, 2);
        assert_single_point_position_reports(design);

        println!(
            "budget_redesign: budget={budget_ms}ms floor={budget_floor} elapsed_ms={} status={status} met_gate={met_gate} selected_index={selected_index} label={selected_label} taps={selected_taps} delay_fraction={selected_delay_fraction} D_sys={d_sys:?} available_for_fir={available_for_fir_samples} actual_chain_samples={host_latency_samples} actual_chain_ms={:.3} plan_sha256={} full_rms_db={:.4} hf_rms_db={:.4} lf_rms_db={:.4}",
            elapsed.as_millis(),
            actual_ms,
            &outcome.plan_sha256[..16.min(outcome.plan_sha256.len())],
            system_band_rms("Full 25-16k"),
            system_band_rms("HF 250-16k"),
            system_band_rms("LF 25-150"),
        );

        snapshots.push(BudgetSnapshot {
            budget_ms,
            budget_floor,
            status,
            met_gate,
            selected_index,
            selected_label,
            selected_taps,
            selected_delay_fraction,
            available_for_fir_samples,
            d_sys,
            actual_samples: host_latency_samples,
            actual_ms,
            plan_sha256: outcome.plan_sha256.clone(),
            plan_bytes: outcome.plan_bytes.clone(),
            elapsed,
            design: design.clone(),
        });
    }

    assert_eq!(snapshots.len(), 2, "必须分别求出两个预算的方案");
    let (small, large) = (&snapshots[0], &snapshots[1]);
    assert_eq!(small.budget_ms, 80.0);
    assert_eq!(large.budget_ms, 120.0);
    assert_eq!(small.budget_floor, 3_840, "80 ms @48k = 3840 samples");
    assert_eq!(large.budget_floor, 5_760, "120 ms @48k = 5760 samples");
    assert!(
        large.available_for_fir_samples > small.available_for_fir_samples,
        "总预算扩大后可用 FIR 预算必须扩大：80ms={} 120ms={}",
        small.available_for_fir_samples,
        large.available_for_fir_samples
    );

    // 预算变化必须由账本真实驱动：总预算 floor 与可用 FIR 预算必须随请求变化（不是写死的固定档位）。
    assert_ne!(
        small.design["budget_ledger"]["total_budget_samples_floor"],
        large.design["budget_ledger"]["total_budget_samples_floor"],
        "budget_ledger.total_budget_samples_floor 必须随总预算变化：80ms={} 120ms={}",
        small.budget_floor,
        large.budget_floor
    );
    assert_ne!(
        small.design["budget_ledger"]["available_for_fir_samples"],
        large.design["budget_ledger"]["available_for_fir_samples"],
        "available_for_fir_samples 必须随总预算扩大"
    );
    assert_ne!(
        small.design, large.design,
        "预算变化必须让 design 结果（至少预算账本）实际不同"
    );

    // 预算变化必须真正重新联合设计：方案字节 + (D_sys / 所选候选 label/taps/delay_fraction /
    // 实际链延迟) 至少一项不同。旧实现只有 taps=2048 默认候选时两预算都饱和在 D_sys=1440、输出
    // 相同；默认候选网格按可用 FIR 预算加入更大 taps/延迟候选后，120ms 必须选出不同设计。
    assert_ne!(
        small.plan_bytes, large.plan_bytes,
        "同一夹具不同总预算必须重新求解出不同方案字节（不能写死档位）：80ms_sha={} 120ms_sha={}",
        small.plan_sha256, large.plan_sha256
    );
    let redesign_fields_differ = small.d_sys != large.d_sys
        || small.selected_taps != large.selected_taps
        || (small.selected_delay_fraction - large.selected_delay_fraction).abs() > 1e-12
        || small.selected_label != large.selected_label
        || small.actual_samples != large.actual_samples;
    assert!(
        redesign_fields_differ,
        "预算变化必须实际改变所选候选/D_sys/taps/delay_fraction/实际链延迟中至少一项：\
         80ms index={} label={} taps={} delay_fraction={} D_sys={:?} actual={}；\
         120ms index={} label={} taps={} delay_fraction={} D_sys={:?} actual={}",
        small.selected_index,
        small.selected_label,
        small.selected_taps,
        small.selected_delay_fraction,
        small.d_sys,
        small.actual_samples,
        large.selected_index,
        large.selected_label,
        large.selected_taps,
        large.selected_delay_fraction,
        large.d_sys,
        large.actual_samples,
    );

    // 与预算无关的披露/目标映射/角色窗口必须跨预算保持一致。
    assert_eq!(
        small.design["target_mapping"]["hf_lanes"], large.design["target_mapping"]["hf_lanes"],
        "逐 HF lane 分组目标映射必须与总预算无关保持一致"
    );
    assert_eq!(
        small.design["target_mapping"]["sub_lanes"], large.design["target_mapping"]["sub_lanes"],
        "逐 sub lane 分组目标映射必须与总预算无关保持一致"
    );
    assert_eq!(
        small.design["target_mapping"]["lf_target_curve"],
        large.design["target_mapping"]["lf_target_curve"],
        "LF 目标映射披露必须与总预算无关保持一致"
    );
    assert_eq!(
        small.design["dirac_baseline_reference"]["applied_design_roles_by_hf_lane"],
        large.design["dirac_baseline_reference"]["applied_design_roles_by_hf_lane"],
        "逐 HF lane Dirac 角色必须与总预算无关保持一致"
    );
    assert_eq!(
        small.design["dirac_baseline_reference"]["applied_pre_ringing_window_ms_by_hf_lane"],
        large.design["dirac_baseline_reference"]["applied_pre_ringing_window_ms_by_hf_lane"],
        "逐 HF lane 预响应时间窗必须与总预算无关保持一致"
    );
    assert_eq!(
        small.design["multipoint_compromise"],
        Value::Null,
        "单点夹具没有多点折中报告"
    );
    assert_eq!(
        large.design["multipoint_compromise"],
        Value::Null,
        "单点夹具没有多点折中报告"
    );
    println!(
        "budget_redesign summary: 80ms(floor={} elapsed_ms={} status={} met_gate={} selected_index={} label={} taps={} delay_fraction={} D_sys={:?} actual={} samples/{:.3}ms sha16={}) vs 120ms(floor={} elapsed_ms={} status={} met_gate={} selected_index={} label={} taps={} delay_fraction={} D_sys={:?} actual={} samples/{:.3}ms sha16={}) redesign_fields_differ={redesign_fields_differ} total_elapsed_ms={}",
        small.budget_floor,
        small.elapsed.as_millis(),
        small.status,
        small.met_gate,
        small.selected_index,
        small.selected_label,
        small.selected_taps,
        small.selected_delay_fraction,
        small.d_sys,
        small.actual_samples,
        small.actual_ms,
        &small.plan_sha256[..16.min(small.plan_sha256.len())],
        large.budget_floor,
        large.elapsed.as_millis(),
        large.status,
        large.met_gate,
        large.selected_index,
        large.selected_label,
        large.selected_taps,
        large.selected_delay_fraction,
        large.d_sys,
        large.actual_samples,
        large.actual_ms,
        &large.plan_sha256[..16.min(large.plan_sha256.len())],
        total_started.elapsed().as_millis(),
    );
}

/// 预算混合相位：项目声明 front/surround 分组曲线但缺少 sub 分组曲线时，
/// HF 卫星 lane 仍逐 lane 映射；全部预算 sub DAC 都没有可用的已声明分组曲线时，
/// sub_lane_targets 整体留空并回退到单一系统目标 T·C_LP
/// （target_mapping.sub_target_mapping=single_system_target_for_sub），不伪造部分 sub 顺序。
/// 合成夹具上的模型预测，不是实测、不是 Dirac 合格结论。
#[test]
fn budget_hybrid_missing_sub_group_curve_falls_back_to_single_target_for_sub() {
    let project = TempProject::new("budget-hybrid-missing-sub-group-curve");
    write_five_channel_sub_not_last_measurement(project.path());
    let group = derivation_41_sub_middle();
    let layout = group.layout.clone().expect("4.1 derived layout");
    let front_id = write_curve(
        project.path(),
        curve_content("front", &layout, |hz| if hz < 200.0 { -2.0 } else { 0.0 }),
    );
    let surround_id = write_curve(
        project.path(),
        curve_content(
            "surround",
            &layout,
            |hz| {
                if hz >= 4_000.0 {
                    -6.0
                } else {
                    0.0
                }
            },
        ),
    );
    // 不声明 sub 分组曲线，也不声明 all 曲线：低音炮 DAC 3 没有任何可用的分组曲线。
    let mut req = budget_request(
        "demo",
        curves(&[("front", &front_id), ("surround", &surround_id)]),
        120.0,
    );
    req.channels = Some(5);
    let solution =
        solve_project(project.path(), &req, &group).expect("missing sub group curve budget solve");

    let design = &solution.solution["design"];
    let mapping = &design["target_mapping"];
    assert_eq!(
        mapping["mode"],
        json!("per_lane_hf_group_curves"),
        "HF 卫星 lane 仍应逐 lane 映射：{mapping}"
    );
    let lanes = mapping["hf_lanes"]
        .as_array()
        .unwrap_or_else(|| panic!("target_mapping.hf_lanes 必须是数组：{mapping}"));
    assert_eq!(lanes.len(), 4, "4 个 HF 卫星 lane（低音炮不计）：{mapping}");
    let expected = [
        (0u16, "front"),
        (1, "front"),
        (2, "surround"),
        (4, "surround"),
    ];
    for (lane_index, (lane, (expected_dac, group_id))) in lanes.iter().zip(expected).enumerate() {
        assert_eq!(lane["hf_lane"], json!(lane_index), "{lane}");
        assert_eq!(lane["dac"], json!(expected_dac), "{lane}");
        assert_eq!(lane["group"], json!(group_id), "{lane}");
    }
    assert_eq!(
        mapping["sub_lanes"].as_array().map(Vec::len),
        Some(0),
        "缺少 sub 分组曲线时不得伪造 sub_lanes：{mapping}"
    );
    assert_eq!(
        mapping["sub_target_mapping"],
        json!("single_system_target_for_sub"),
        "sub 目标必须如实标记回退单一系统目标：{mapping}"
    );
    assert_eq!(
        mapping["lf_target_curve"],
        json!("per_lane_hf_group_curves_for_satellite_lf_inputs + single_system_target_for_sub"),
        "{mapping}"
    );
    let boundary = mapping["boundary"].as_str().unwrap_or_default();
    assert!(
        boundary.contains("sub inputs against the single system target curve")
            && boundary.contains("T_sub=T*C_LP"),
        "boundary 必须如实说明 sub 仍用单一系统目标：{boundary}"
    );
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("sub 输入（只 LF）仍使用项目单一系统目标")
            && disclosure.contains("项目按组目标未覆盖 sub 输入"),
        "disclosure 必须如实披露 sub 回退单一系统目标：{design}"
    );
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须为布尔：{design}"
    );
}

/// 单点但带 position_id 的布局单点：预算设计必须仍报 single_point，不冒充多点。
/// 合成夹具上的模型预测，不是实测、不是 Dirac 合格结论。
#[test]
fn budget_hybrid_single_positioned_capture_reports_single_point_not_multipoint() {
    let project = TempProject::new("budget-hybrid-single-positioned-120");
    write_single_positioned_budget_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let all_curve = default_curve_group(project.path(), "all", &layout);
    let front_curve = default_curve_group(project.path(), "front", &layout);
    let req = budget_request(
        "demo",
        curves(&[("all", &all_curve), ("front", &front_curve)]),
        120.0,
    );
    let solution =
        solve_project(project.path(), &req, &group).expect("single positioned budget solve");
    let design = &solution.solution["design"];
    assert_eq!(design["mode"], json!("budget_hybrid"), "{design}");
    assert_eq!(
        design["position_mode"],
        json!("single_point"),
        "仅 1 个带 position_id 的 design 测点必须报 single_point，不冒充多点：{design}"
    );
    assert_eq!(design["position_count"], json!(1), "{design}");
    assert!(
        design["multipoint_compromise"].is_null(),
        "单测点不得生成多点折中报告：{design}"
    );
    assert!(
        design["multipoint_acoustic_risk"].is_null(),
        "单测点不得生成多点声学风险报告：{design}"
    );
    let position_risk = &design["position_acoustic_risk"];
    assert_eq!(position_risk["position_mode"], json!("single_point"));
    let risk_positions = position_risk["positions"]
        .as_array()
        .expect("position_acoustic_risk.positions");
    assert_eq!(risk_positions.len(), 1);
    assert_eq!(risk_positions[0]["position_id"], json!("main"));
    assert_eq!(position_risk["design_worst_position_count"], json!(1));
    assert!(position_risk["holdout_worst"].is_null());
    let optimization = design["optimization_positions"]
        .as_array()
        .expect("optimization_positions");
    assert_eq!(optimization.len(), 1);
    assert_eq!(optimization[0]["id"], json!("main"));
    assert_eq!(optimization[0]["weight"], json!(0.75));
    assert!(design["validation_positions"]
        .as_array()
        .is_some_and(Vec::is_empty));
    let reports = design["position_reports"]
        .as_array()
        .expect("position_reports");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["position_id"], json!("main"));
    assert_eq!(reports[0]["weight"], json!(0.75));
    assert_eq!(design["position_spread"]["positions_reported"], json!(1));
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("position_mode=single_point") && disclosure.contains("不冒充多点"),
        "单点 positioned 披露必须明确 single_point 且不冒充多点：{disclosure}"
    );
    assert_support_fallback_disclosure(design);
}

/// 多点预算混合相位端到端：2 个 design 测点（权重 1.0/0.5）加权优化 + 1 个 validation
/// holdout 只披露不参与；合成夹具上的模型预测，不是实测、不是 Dirac 合格结论。
#[test]
fn budget_hybrid_multipoint_weighted_design_discloses_validation_holdout() {
    let project = TempProject::new("budget-hybrid-multipoint-120");
    write_multipoint_budget_measurement(project.path());
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let all_curve = default_curve_group(project.path(), "all", &layout);
    let front_curve = default_curve_group(project.path(), "front", &layout);
    let req = budget_request(
        "demo",
        curves(&[("all", &all_curve), ("front", &front_curve)]),
        120.0,
    );
    let solution = solve_project(project.path(), &req, &group).expect("multipoint budget solve");

    assert_eq!(
        solution.solution["inputs"]["design_mode"],
        json!("budget_hybrid"),
        "多点预算方案必须走 budget_hybrid 分支，而不是旧 PEQ 路径"
    );
    let plan = Plan::decode(&solution.plan_bytes).expect("multipoint ABI v3 decode");
    assert!(
        plan.post_fir.is_none(),
        "多点预算方案必须保持 ABI v3（不产生 post_fir）"
    );
    assert!(plan.crossover.is_some(), "预算方案必须含分频段");
    let matrix = plan.matrix.as_ref().expect("预算方案必须含 lane 矩阵段");
    assert!(matrix.rows > 0 && matrix.cols > 0, "矩阵段必须非空");

    let design = &solution.solution["design"];
    assert_eq!(design["mode"], json!("budget_hybrid"), "{design}");
    assert_eq!(
        design["position_mode"],
        json!("multipoint"),
        "多点预算设计不得冒充单点：{design}"
    );
    assert_eq!(design["position_count"], json!(3), "{design}");
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须如实披露为布尔：{design}"
    );

    let optimization = design["optimization_positions"]
        .as_array()
        .expect("design.optimization_positions 必须是数组");
    assert_eq!(
        optimization.len(),
        2,
        "优化 PlantSet 只能包含 2 个 design 测点，validation 不得进入优化：{design}"
    );
    let opt_summary: Vec<(&str, f64, &str)> = optimization
        .iter()
        .map(|position| {
            (
                position["id"].as_str().expect("optimization id"),
                position["weight"].as_f64().expect("optimization weight"),
                position["role"].as_str().expect("optimization role"),
            )
        })
        .collect();
    assert_eq!(
        opt_summary,
        vec![("main", 1.0, "design"), ("second", 0.5, "design")],
        "design 测点身份与权重必须原样保留：{design}"
    );
    assert!(
        optimization
            .iter()
            .all(|position| position["id"] != json!("holdout")),
        "validation 测点 holdout 不得出现在 optimization_positions：{design}"
    );

    let validation = design["validation_positions"]
        .as_array()
        .expect("design.validation_positions 必须是数组");
    assert_eq!(
        validation.len(),
        1,
        "必须恰好披露 1 个 validation holdout：{design}"
    );
    assert_eq!(validation[0]["id"], json!("holdout"), "{design}");
    assert_eq!(validation[0]["role"], json!("validation"), "{design}");
    assert_eq!(validation[0]["weight"], json!(0.6), "{design}");
    assert!(
        validation[0]["excluded"]
            .as_str()
            .is_some_and(|reason| reason.contains("holdout")),
        "validation 必须披露 holdout/不参与优化原因：{design}"
    );
    let disclosure_text = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure_text.contains("multipoint")
            && disclosure_text.contains("holdout")
            && !disclosure_text.is_empty(),
        "disclosure 必须说明多点加权折中与 validation 仅 holdout：{design}"
    );

    let host_latency_samples = design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples 必须存在");
    assert!(
        host_latency_samples <= 5760,
        "导出方案经 host admission 的真实图延迟 {host_latency_samples} samples 必须 ≤ 120 ms 预算 5760 samples"
    );
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host_latency_samples),
        "预算账本 actual_total_delay_samples 必须等于 host admission 复核延迟：{design}"
    );

    // plan/plan.bin 落盘且与返回身份对账一致。
    assert_eq!(solution.plan_sha256, sha256_hex(&solution.plan_bytes));
    assert_eq!(solution.plan_graph_id, plan.graph_id_hex());
    let plan_path = project.path().join("plan").join("plan.bin");
    let disk = fs::read(&plan_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", plan_path.display()));
    assert_eq!(
        disk, solution.plan_bytes,
        "plan/plan.bin 必须落盘且与返回字节一致"
    );
    let solution_path = project.path().join("solution").join("solution.json");
    let on_disk: Value = serde_json::from_slice(
        &fs::read(&solution_path).expect("solution/solution.json must be written"),
    )
    .expect("solution json");
    assert_eq!(
        on_disk, solution.solution,
        "solution.json 落盘内容必须与返回一致"
    );
    // 2 通道多点（front 卫星 + 回退 sub）：唯一 HF lane 仍为 Main 2 ms，不因多点变成 per_lane 混合。
    assert_per_lane_dirac_roles(&on_disk["design"], &["main"], &[2.0]);
    // 多点：3 条逐座位报告（main/second 为 design，holdout 为 validation_holdout），
    // 同一最终滤波包对每个位置独立评估；指标有限且与汇总字段一致。
    assert_multipoint_position_reports(&on_disk["design"]);
}

/// 多点参考位规则：validation/holdout 权重（2.0）高于所有 design 位置时，
/// 参考位仍是权重最大的 design 位置 main；holdout 永不获得 is_reference=true。
/// 只标记与披露，不改优化目标/候选排序/门控；合成夹具、模型预测，不是实测、不是 Dirac。
#[test]
fn budget_hybrid_multipoint_reference_ignores_heavier_validation_position() {
    let project = TempProject::new("budget-hybrid-multipoint-heavier-holdout-120");
    write_multipoint_budget_measurement_with_holdout_weight(project.path(), 2.0);
    let group = derivation();
    let layout = group.layout.clone().expect("derived layout");
    let all_curve = default_curve_group(project.path(), "all", &layout);
    let front_curve = default_curve_group(project.path(), "front", &layout);
    let req = budget_request(
        "demo",
        curves(&[("all", &all_curve), ("front", &front_curve)]),
        120.0,
    );
    let solution = solve_project(project.path(), &req, &group)
        .expect("multipoint heavier-holdout budget solve");
    let design = &solution.solution["design"];
    assert_eq!(
        design["position_mode"],
        json!("multipoint"),
        "多点预算设计不得冒充单点：{design}"
    );
    assert_eq!(
        design["reference_position_id"],
        json!("main"),
        "validation 权重再大也不能成为参考位；参考位必须是权重最大的 design 位置 main：{design}"
    );
    assert_eq!(
        design["reference_position_design_index"],
        json!(0),
        "design 位置顺序为 main(0)/second(1)：{design}"
    );
    assert_reference_position_markers(design, "main", 0);
    let reports = design["position_reports"]
        .as_array()
        .expect("design.position_reports 必须是数组");
    let report_for = |id: &str| -> &Value {
        reports
            .iter()
            .find(|report| report["position_id"] == json!(id))
            .unwrap_or_else(|| panic!("缺少测点 {id} 的 position_report：{design}"))
    };
    let holdout = report_for("holdout");
    assert_eq!(holdout["role"], json!("validation"), "{holdout}");
    assert_eq!(
        holdout["optimization_role"],
        json!("validation_holdout"),
        "{holdout}"
    );
    assert_eq!(holdout["weight"], json!(2.0), "{holdout}");
    assert_eq!(
        holdout["is_reference"],
        json!(false),
        "validation holdout 权重 2.0 高于所有 design 位置（main 1.0）也不得获得参考位标记：{holdout}"
    );
    assert_eq!(report_for("main")["is_reference"], json!(true), "{design}");
    assert_eq!(
        report_for("second")["is_reference"],
        json!(false),
        "{design}"
    );
    let optimization = design["optimization_positions"]
        .as_array()
        .expect("design.optimization_positions 必须是数组");
    let design_weights: Vec<f64> = optimization
        .iter()
        .map(|position| {
            position["weight"]
                .as_f64()
                .expect("optimization_positions[].weight 必须是数值")
        })
        .collect();
    assert!(
        design_weights.iter().all(|weight| *weight < 2.0),
        "夹具中 validation 权重必须高于所有 design 位置权重：{design}"
    );
    assert!(
        optimization
            .iter()
            .all(|position| position["id"] != json!("holdout")),
        "validation holdout 不得进入优化 PlantSet：{design}"
    );
    let compromise = &design["multipoint_compromise"];
    assert_eq!(
        compromise["reference_position"],
        design["reference_position_design_index"],
        "multipoint_compromise.reference_position 必须与 reference_position_design_index 一致：{design}"
    );
    let compromise_positions = compromise["positions"]
        .as_array()
        .expect("multipoint_compromise.positions 必须是数组");
    assert_eq!(compromise_positions.len(), 2, "{compromise}");
    assert_eq!(
        compromise_positions[0]["name"],
        json!("main"),
        "{compromise}"
    );
    assert_eq!(
        compromise_positions[0]["is_reference"],
        json!(true),
        "{compromise}"
    );
    assert_eq!(
        compromise_positions[1]["is_reference"],
        json!(false),
        "{compromise}"
    );
    assert!(
        compromise_positions
            .iter()
            .all(|position| position["name"] != json!("holdout")),
        "validation holdout 不得进入 multipoint_compromise：{compromise}"
    );
}

/// 6 通道 4.2 双低音炮端到端：两只已实测 sub（DAC 1 与 5，均不是升序最大的那只）必须
/// 全部排到扬声器顺序最后、各自 LF-only；design 暴露双 sub 列表，旧标量字段为 null。
#[test]
fn budget_hybrid_two_subwoofers_map_all_subs_last_and_lf_only() {
    let project = TempProject::new("budget-hybrid-6ch-2sub-120");
    write_six_channel_two_sub_measurement(project.path());
    let group = derivation_42_two_subs();
    let layout = group.layout.clone().expect("4.2 derived layout");
    assert_eq!(layout, "4.2", "6 通道布局必须派生为 4.2");
    let sub_channels: Vec<u16> = group
        .group(GROUP_SUB)
        .map(|view| view.channels.clone())
        .expect("4.2 布局必须有 sub 组");
    assert_eq!(sub_channels, vec![1, 5], "sub 组必须含两只低音炮通道");
    let curve = default_curve_group(project.path(), "all", &layout);
    let mut req = budget_request("demo", curves(&[("all", &curve)]), 120.0);
    req.channels = Some(6);
    let solution = solve_project(project.path(), &req, &group).expect("6ch 2sub budget solve");

    // 方案 ABI v3：可解码、无 post_fir；分频 lane = 6 LF + 4 HF = 10，矩阵 6 行 × 10 列。
    let plan = Plan::decode(&solution.plan_bytes).expect("6ch 2sub ABI v3 decode");
    assert_eq!(plan.sample_rate, RATE, "方案采样率必须等于测量采样率");
    assert!(
        plan.post_fir.is_none(),
        "预算混合相位方案必须保持 ABI v3（不产生 post_fir）"
    );
    let crossover = plan.crossover.as_ref().expect("6ch 预算方案必须含分频段");
    assert_eq!(crossover.lanes, 10, "分频 lane 数必须为 6 LF + 4 HF = 10");
    let matrix = plan.matrix.as_ref().expect("6ch 方案必须含 lane 矩阵段");
    assert_eq!(matrix.rows, 6, "矩阵行数（DAC lane）必须为 6");
    assert_eq!(
        matrix.cols, 10,
        "矩阵列数（分频后 lane）必须等于 6 LF + 4 HF = 10"
    );
    let routing = plan.routing.as_ref().expect("6ch 方案必须含 routing 段");
    assert_eq!(routing.dac_channels, 6, "routing.dac_channels 必须为 6");
    assert_eq!(
        routing.routes,
        vec![(0, 0), (1, 2), (2, 3), (3, 4), (4, 1), (5, 5)],
        "routing 必须按 speaker_order=[0,2,3,4,1,5]（非sub升序+sub升序）把 lane 接到 DAC"
    );

    assert_eq!(
        solution.solution["inputs"]["design_mode"],
        json!("budget_hybrid"),
        "solution.inputs.design_mode 必须为 budget_hybrid"
    );
    let design = &solution.solution["design"];
    assert_eq!(
        design["mode"],
        json!("budget_hybrid"),
        "design.mode 必须为 budget_hybrid"
    );
    assert_eq!(
        design["n_hf_speakers"],
        json!(4),
        "6 通道 2 只低音炮：n_hf_speakers=4"
    );
    assert_eq!(
        design["subwoofer_count"],
        json!(2),
        "必须披露 subwoofer_count=2"
    );
    assert_eq!(
        design["subwoofer_dacs"],
        json!([1, 5]),
        "subwoofer_dacs 必须为两只低音炮 DAC 升序：{design}"
    );
    assert!(
        design["subwoofer_dac"].is_null(),
        "多 sub 时旧标量字段必须为 null：{design}"
    );
    assert_eq!(
        design["subwoofer_source"],
        json!("group_sub_multiple"),
        "多 sub 来源必须披露为 group_sub_multiple：{design}"
    );
    assert_eq!(
        design["dac_routes"],
        json!([0, 2, 3, 4, 1, 5]),
        "dac_routes 必须为非 sub 升序 + sub 升序：{design}"
    );
    assert_eq!(
        design["input_channels"],
        json!(6),
        "design.input_channels 必须为 6"
    );
    assert_eq!(
        design["fold_src"],
        json!([0, 1, 2, 3, 4, 5]),
        "design.fold_src 必须为 0..6"
    );
    assert!(
        design["met_gate"].is_boolean(),
        "design.met_gate 必须如实存在（布尔）"
    );
    let mapping = design["channel_mapping_assumption"]
        .as_str()
        .expect("必须披露通道映射假设");
    assert!(
        mapping.contains("subwoofer_dacs=[1, 5] last") && mapping.contains("n_hf_speakers=4"),
        "映射假设必须写明双 sub 排在最后且 n_hf=4：{mapping}"
    );
    let disclosure = serde_json::to_string(&design["disclosure"]).expect("disclosure json");
    assert!(
        disclosure.contains("subwoofer_dacs=[1, 5]") && disclosure.contains("LF-only"),
        "disclosure 必须披露双低音炮独立 LF-only：{disclosure}"
    );

    // host admission 延迟 ≤ 120 ms = 5760 samples，且账本与 admission 一致。
    let host_latency_samples = design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples 必须存在");
    assert!(
        host_latency_samples <= 5760,
        "6ch 2sub 方案经 host admission 的真实图延迟 {host_latency_samples} samples 必须 ≤ 120 ms 预算 5760 samples"
    );
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host_latency_samples),
        "design.budget_ledger.actual_total_delay_samples 必须等于 host admission 图延迟"
    );
    assert!(
        !solution.plan_bytes.is_empty() && project.path().join("plan/plan.bin").exists(),
        "6ch 2sub 预算求解必须落盘 plan/plan.bin"
    );
    // 4.2 双 sub：HF 卫星顺序 [0,2,3,4]（非低音炮升序；sub 1/5 排最后且不在 HF 门）：
    // front(0,2) -> main 2 ms；surround(3,4) -> support 5 ms。
    assert_per_lane_dirac_roles(
        design,
        &["main", "main", "support", "support"],
        &[2.0, 2.0, 5.0, 5.0],
    );
    let reference = &design["dirac_baseline_reference"];
    assert_eq!(reference["applied_design_role"], json!("per_lane"));
    assert!(reference["applied_pre_ringing_window_ms"].is_null());
    // 6ch 双 sub 单点：逐座位响应报告 1 条 single-point（design），4 频带指标有限。
    assert_single_point_position_reports(design);
}

// ---------------------------------------------------------------------------
// 1c) 运行时阶段显式输入（solve_inputs.runtime_stage_delays_ms）：
//     冻结回显 → 设计期预留 → host admission 预算复核 → 整链账本/chain_latency_ledger。
//     值是调用方配置输入（非实测、非自动采集）；未提供时 NOT_WIRED 如实披露。
// ---------------------------------------------------------------------------

/// 以 120 ms 预算求解一次 demo/front，可选附带 runtime_stage_delays_ms；
/// 返回 (solution.json, 终态 job body)。
async fn solve_demo_with_120ms_budget(
    server: &support::TestServer,
    state_dir: &Path,
    runtime: Option<Value>,
) -> (Value, Value) {
    let group = derivation();
    let layout = group.layout.clone().expect("2.0 layout");
    let curve = default_curve_group(&state_dir.join("projects/demo"), "front", &layout);
    let mut body = solve_body("demo", "front", &curve);
    body["inputs"]["total_latency_budget_ms"] = json!(120.0);
    if let Some(runtime) = runtime {
        body["inputs"]["runtime_stage_delays_ms"] = runtime;
    }
    let created = create_solve_job(server, &body).await;
    assert_eq!(created.status, 202, "{}", created.body_text());
    let job_id = created.json()["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let terminal = wait_solve_terminal(server, &job_id).await;
    assert_eq!(terminal["job"]["status"], json!("succeeded"), "{terminal}");
    let solution = download(server, &job_id, "solution.json").await;
    assert_eq!(solution.status, 200, "{}", solution.body_text());
    let solution_json = serde_json::from_slice::<Value>(&solution.body).expect("solution json");
    (solution_json, terminal)
}

#[tokio::test(flavor = "current_thread")]
async fn budget_runtime_stage_delays_are_frozen_budgeted_and_in_the_chain_ledger() {
    let state = support::TempStateDir::new("solve-job-runtime-stage-delays");
    prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;

    // ---------- 对照：未提供 runtime_stage_delays_ms（行为不变，NOT_WIRED） ----------
    let (baseline_solution, baseline_terminal) =
        solve_demo_with_120ms_budget(&server, state.path(), None).await;
    assert!(
        baseline_solution["inputs"]
            .get("runtime_stage_delays_ms")
            .is_none(),
        "未提供时 solution.inputs 不写该字段（旧快照/旧回显不变）：{baseline_solution}"
    );
    assert!(
        baseline_terminal["inputs_solve"]
            .get("runtime_stage_delays_ms")
            .is_none(),
        "未提供时 job inputs_solve 不写该字段：{baseline_terminal}"
    );
    let baseline_design = &baseline_solution["design"];
    assert_eq!(baseline_design["mode"], json!("budget_hybrid"));
    assert!(baseline_design["met_gate"].is_boolean());
    let baseline_runtime = &baseline_design["runtime_stage_delays"];
    assert_eq!(
        baseline_runtime["provided"],
        json!(false),
        "{baseline_design}"
    );
    assert_eq!(baseline_runtime["source"], json!("not_provided"));
    let baseline_accounting = baseline_runtime["accounting"].as_str().unwrap_or("");
    assert!(
        baseline_accounting.contains("NOT_WIRED"),
        "未提供时 accounting 必须如实披露 NOT_WIRED：{baseline_accounting}"
    );
    let baseline_host = baseline_design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples");
    assert_eq!(
        baseline_design["budget_ledger"]["actual_total_delay_samples"],
        json!(baseline_host),
        "未提供运行时阶段时 actual_total == plan host latency（旧语义不变）"
    );
    assert_eq!(
        baseline_design["budget_ledger"]["total_chain_latency_samples"],
        json!(baseline_host)
    );
    assert_eq!(
        baseline_design["chain_latency_ledger"], baseline_design["plan_latency_ledger"],
        "未提供运行时阶段时整链账本与 plan 账本相同"
    );
    let baseline_reserved = baseline_design["other_stages_delay_ms"]
        .as_f64()
        .expect("design.other_stages_delay_ms");

    // ---------- 提供运行时阶段：6.75 ms，@48 kHz 逐阶段 ceil 后相加 = 324 samples ----------
    let runtime_input = json!({
        "input_jitter_buffer": 4.0,
        "asrc": 0.5,
        "block_scheduling": 0.25,
        "device_buffer": 2.0
    });
    let (solution, terminal) =
        solve_demo_with_120ms_budget(&server, state.path(), Some(runtime_input.clone())).await;

    // 1) 冻结回显：job inputs_solve 与 solution.inputs 都原样回显输入对象。
    assert_eq!(
        terminal["inputs_solve"]["runtime_stage_delays_ms"], runtime_input,
        "job inputs_solve 必须回显冻结的运行时阶段输入：{terminal}"
    );
    assert_eq!(
        solution["inputs"]["runtime_stage_delays_ms"], runtime_input,
        "solution.inputs 必须回显冻结的运行时阶段输入：{solution}"
    );

    let design = &solution["design"];
    assert_eq!(design["mode"], json!("budget_hybrid"));
    assert!(
        design["met_gate"].is_boolean(),
        "met_gate 必须如实存在（布尔）"
    );
    // ABI v3：预算路径不产生 post_fir（字段缺失或 null）。
    assert!(
        solution["plan"]["post_fir"].is_null(),
        "预算混合相位方案保持 ABI v3、不产生 post_fir：{}",
        solution["plan"]
    );

    // 2) design.runtime_stage_delays：provided/stages/stage_samples/total/accounting。
    let runtime = &design["runtime_stage_delays"];
    assert_eq!(runtime["provided"], json!(true), "{runtime}");
    assert_eq!(
        runtime["source"],
        json!("solve_inputs.runtime_stage_delays_ms (configured, not measured)")
    );
    assert_eq!(
        runtime["stages"],
        json!({
            "input_jitter_buffer_ms": 4.0,
            "asrc_ms": 0.5,
            "block_scheduling_ms": 0.25,
            "device_buffer_ms": 2.0,
        })
    );
    // 4.0→192、0.5→24、0.25→12、2.0→96 samples（48 kHz，逐阶段 ceil 后相加）。
    assert_eq!(
        runtime["stage_samples"],
        json!({
            "input_jitter_buffer": 192,
            "asrc": 24,
            "block_scheduling": 12,
            "device_buffer": 96,
        })
    );
    assert_eq!(runtime["total_samples"], json!(324));
    assert!(
        (runtime["total_ms"].as_f64().expect("total_ms") - 6.75).abs() < 1e-9,
        "total_ms 必须等于配置输入之和 6.75：{runtime}"
    );
    assert_eq!(
        runtime["accounting"],
        json!("included_in_budget_and_ledger")
    );
    let disclosure = design["disclosure"].to_string();
    assert!(
        disclosure.contains("configured") || disclosure.contains("非设备实测"),
        "disclosure 必须说明运行时阶段是调用方配置输入、非设备实测：{disclosure}"
    );

    // 3) 预算约束与账本：整链 = plan host latency + 324 samples <= 5760。
    let host = design["plan_host_latency_samples"]
        .as_u64()
        .expect("design.plan_host_latency_samples 必须存在");
    assert_eq!(
        design["budget_ledger"]["plan_host_latency_samples"],
        json!(host),
        "plan_host_latency_samples 仍为 plan-only 口径"
    );
    assert_eq!(design["budget_ledger"]["runtime_stage_samples"], json!(324));
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host + 324),
        "budget_ledger.actual_total_delay_samples 必须是整链 = plan host {host} + runtime 324"
    );
    assert!(
        host + 324 <= 5760,
        "整链数字延迟 {} samples 必须 <= 120 ms @48k = 5760 samples",
        host + 324
    );
    assert_eq!(
        design["budget_ledger"]["total_chain_latency_samples"],
        json!(host + 324)
    );
    assert_eq!(design["total_chain_latency_samples"], json!(host + 324));
    let expected_ms = (host + 324) as f64 / 48_000.0 * 1000.0;
    assert!(
        (design["budget_ledger"]["actual_total_delay_ms"]
            .as_f64()
            .expect("actual_total_delay_ms")
            - expected_ms)
            .abs()
            < 1e-9,
        "budget_ledger.actual_total_delay_ms 必须按整链 samples 换算"
    );
    assert!(
        (design["total_chain_latency_ms"]
            .as_f64()
            .expect("total_chain_latency_ms")
            - expected_ms)
            .abs()
            < 1e-9
    );
    // plan-only 字段不破坏：plan_latency_breakdown / plan_latency_ledger 仍是 plan 图延迟。
    assert_eq!(
        design["plan_latency_breakdown"]["total_samples"],
        json!(host),
        "plan_latency_breakdown 仍只描述 plan 图：{design}"
    );

    // 4) chain_latency_ledger = plan_latency_ledger + 4 个 Configured 运行时阶段；
    //    阶段合计 == 整链 actual_total。
    let plan_stages = design["plan_latency_ledger"]["stages"]
        .as_array()
        .expect("plan_latency_ledger.stages");
    let chain_stages = design["chain_latency_ledger"]["stages"]
        .as_array()
        .expect("chain_latency_ledger.stages");
    assert_eq!(
        design["chain_latency_ledger"]["sample_rate_hz"],
        json!(48_000)
    );
    assert_eq!(
        chain_stages.len(),
        plan_stages.len() + 4,
        "整链账本必须 = plan 阶段 + 4 个运行时阶段：{}",
        design["chain_latency_ledger"]
    );
    for (index, plan_stage) in plan_stages.iter().enumerate() {
        assert_eq!(
            &chain_stages[index], plan_stage,
            "chain_latency_ledger 前段必须保留 plan_latency_ledger 的阶段（index {index}）"
        );
    }
    let stage_sum = |stages: &[Value]| -> u64 {
        stages
            .iter()
            .map(|stage| stage["samples"].as_u64().expect("stage samples"))
            .sum()
    };
    assert_eq!(
        stage_sum(plan_stages),
        host,
        "plan 账本合计 == plan host latency"
    );
    assert_eq!(
        stage_sum(chain_stages),
        host + 324,
        "整链账本阶段合计必须 == budget_ledger.actual_total_delay_samples"
    );
    let runtime_stages: Vec<&Value> = chain_stages
        .iter()
        .filter(|stage| stage["source"] == json!("configured"))
        .collect();
    assert_eq!(runtime_stages.len(), 4);
    for (kind, samples, label_fragment) in [
        ("jitter_buffer", 192u64, "input_jitter_buffer"),
        ("asrc", 24, "runtime:asrc"),
        ("block_schedule", 12, "block_scheduling"),
        ("device_buffer", 96, "device_buffer"),
    ] {
        let stage = runtime_stages
            .iter()
            .find(|stage| stage["kind"] == json!(kind))
            .unwrap_or_else(|| {
                panic!("chain_latency_ledger 缺少运行时阶段 {kind}：{chain_stages:?}")
            });
        assert_eq!(stage["samples"], json!(samples), "运行时阶段 {kind} 样本数");
        assert_eq!(
            stage["sample_rate_hz"],
            json!(48_000),
            "运行时阶段 {kind} 采样率"
        );
        assert_eq!(stage["source"], json!("configured"));
        let label = stage["label"].as_str().unwrap_or("");
        assert!(
            label.contains(label_fragment),
            "运行时阶段 {kind} label 必须可辨识：{label}"
        );
    }

    // 5) 与未提供该字段的同一夹具对照：设计期 other_stages 预留增加 >= 6.75 ms，
    //    plan host latency 不增；整链账本必然不同（+324 samples）。
    let reserved = design["other_stages_delay_ms"]
        .as_f64()
        .expect("design.other_stages_delay_ms");
    assert!(
        reserved >= baseline_reserved + 6.75 - 1e-9,
        "设计期 other_stages 预留必须包含运行时阶段 6.75 ms：runtime {reserved} vs baseline {baseline_reserved}"
    );
    assert!(
        host <= baseline_host,
        "运行时阶段占用预算后 plan host latency 不应增加：runtime {host} vs baseline {baseline_host}"
    );
    assert_ne!(
        design["budget_ledger"]["actual_total_delay_samples"],
        baseline_design["budget_ledger"]["actual_total_delay_samples"],
        "整链账本必须体现运行时阶段（baseline plan-only {baseline_host} vs runtime chain {}）",
        host + 324
    );
    assert_eq!(
        baseline_design["budget_ledger"]["actual_total_delay_samples"],
        json!(baseline_host),
        "对照侧 actual_total 保持 plan-only"
    );
    eprintln!(
        "runtime-stage solve numbers: baseline_plan_host={baseline_host} baseline_reserved_ms={baseline_reserved:.6} runtime_plan_host={host} runtime_chain={} runtime_reserved_ms={reserved:.6} chain_ms={expected_ms:.6}",
        host + 324
    );
}

// ---------------------------------------------------------------------------
// 1d) 运行时阶段延迟的 rt-host status 自动填充：
//     显式输入 > 自动填充；自动值来自 fresh status 文件顶层 latency（配置值非实测）；
//     缺失/过期继续 NOT_WIRED。
// ---------------------------------------------------------------------------

/// 写一份 fresh 的 rt-host status 文件（khaen-rt-status/v1 + 顶层 latency 配置值）。
fn write_rt_host_status_with_latency(path: &Path) {
    let document = json!({
        "schema": "khaen-rt-status/v1",
        "latency": {
            "source": "rt_host_runtime_config (configured, not measured)",
            "sample_rate_hz": 48_000,
            "input_streams_considered": 1,
            "input_jitter_target_frames": 384,
            "asrc_target_fill_frames": 384,
            "asrc_output_delay_frames": 48,
            "block_frames": 128,
            "device_buffer_frames": 512,
            "reasons": [],
        },
    });
    fs::write(
        path,
        serde_json::to_vec(&document).expect("serialize rt status"),
    )
    .expect("write rt-host status file");
}

/// 起一个注入生产校准 backend 与自定义 rt-host 状态文件路径的 daemon（用于自动填充用例）。
async fn spawn_solve_daemon_with_rt_status_file(
    state: &support::TempStateDir,
    rt_status_file: &Path,
) -> support::TestServer {
    let backend = JobManagerCalibration::new(state.path()).expect("offline calibration backend");
    let mut server = support::spawn_at_with_service_and_rt_status_file(
        state.path(),
        Arc::new(backend),
        rt_status_file.to_path_buf(),
    )
    .await;
    server.sign_in().await;
    server
}

#[tokio::test(flavor = "current_thread")]
async fn budget_runtime_stage_delays_auto_filled_from_fresh_rt_host_status() {
    let state = support::TempStateDir::new("solve-job-runtime-stage-auto-fill");
    prepare_solve_project(state.path(), "demo");
    let rt_status_file = state.path().join("rt-host-status.json");
    let server = spawn_solve_daemon_with_rt_status_file(&state, &rt_status_file).await;
    // 登录完成后再落盘：read_rt_status 的新鲜度窗口是 2 s（FRESH_MS）。
    write_rt_host_status_with_latency(&rt_status_file);

    let (solution, terminal) = solve_demo_with_120ms_budget(&server, state.path(), None).await;

    // 1) 自动填充并冻结回显：384/384/48/128/512 帧 @48 kHz -> 8.0/1.0/2.666../10.666.. ms。
    let delays = &solution["inputs"]["runtime_stage_delays_ms"];
    assert!(
        delays.is_object(),
        "未显式提供时从 fresh rt-host status 自动填充并冻结回显：{solution}"
    );
    let assert_close = |key: &str, expected: f64| {
        let actual = delays[key]
            .as_f64()
            .unwrap_or_else(|| panic!("runtime_stage_delays_ms.{key} missing: {delays}"));
        assert!(
            (actual - expected).abs() < 1e-9,
            "runtime_stage_delays_ms.{key}: {actual} != {expected}"
        );
    };
    assert_close("input_jitter_buffer", 8.0);
    assert_close("asrc", 1.0);
    assert_close("block_scheduling", 128.0 / 48.0);
    assert_close("device_buffer", 512.0 / 48.0);
    assert_eq!(
        terminal["inputs_solve"]["runtime_stage_delays_ms"], *delays,
        "job inputs_solve 必须回显自动填充后的冻结输入：{terminal}"
    );

    // 2) design.runtime_stage_delays 来源披露：rt_host_status_file.latency（配置、非实测）。
    let design = &solution["design"];
    let runtime = &design["runtime_stage_delays"];
    assert_eq!(runtime["provided"], json!(true), "{design}");
    assert_eq!(runtime["origin"], json!("rt_host_status_file"));
    let source = runtime["source"].as_str().unwrap_or("");
    assert!(
        source.contains("rt_host_status_file.latency"),
        "source 必须披露 rt_host_status_file.latency 来源：{source}"
    );
    assert!(
        !source.contains("solve_inputs"),
        "自动填充不得标成显式 solve_inputs 来源：{source}"
    );
    assert_eq!(
        runtime["accounting"],
        json!("included_in_budget_and_ledger")
    );
    // 逐阶段 ceil(ms/1000*fs)：384 + 48 + 128 + 512 = 1072 samples。
    assert_eq!(
        runtime["stage_samples"],
        json!({
            "input_jitter_buffer": 384,
            "asrc": 48,
            "block_scheduling": 128,
            "device_buffer": 512,
        })
    );
    assert_eq!(runtime["total_samples"], json!(1072));
    let disclosure = runtime["disclosure"].as_str().unwrap_or("");
    assert!(
        disclosure.contains("rt-host status file"),
        "disclosure 必须说明来自 rt-host status 文件：{disclosure}"
    );
    assert!(
        disclosure.contains("NOT device-measured"),
        "disclosure 必须说明配置值非实测：{disclosure}"
    );
    assert!(
        disclosure.contains("one block"),
        "disclosure 必须说明 block_scheduling 是一块保守预留：{disclosure}"
    );
    assert!(
        disclosure.contains("hw_params"),
        "disclosure 必须说明 device_buffer 是请求配置值而非 hw_params 实测：{disclosure}"
    );
    assert!(
        disclosure.contains("requested_buffer_periods")
            || disclosure.contains("requested configuration value"),
        "disclosure 必须说明 device_buffer 是配置请求值：{disclosure}"
    );

    // 3) 预算/账本：actual_total = plan host + 1072 ≤ 5760（120 ms @48 kHz）。
    assert_eq!(design["mode"], json!("budget_hybrid"));
    assert!(
        design["met_gate"].is_boolean(),
        "met_gate 必须如实存在（布尔）"
    );
    assert!(
        solution["plan"]["post_fir"].is_null(),
        "预算混合相位方案保持 ABI v3、不产生 post_fir：{}",
        solution["plan"]
    );
    let host = design["budget_ledger"]["plan_host_latency_samples"]
        .as_u64()
        .expect("budget_ledger.plan_host_latency_samples");
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host + 1072),
        "actual_total_delay_samples == plan_host_latency_samples + 1072"
    );
    assert!(
        host + 1072 <= 5760,
        "整链延迟必须在 120 ms @48 kHz 预算内：{} samples > 5760",
        host + 1072
    );
    assert_eq!(
        design["budget_ledger"]["total_chain_latency_samples"],
        json!(host + 1072)
    );

    // 4) chain_latency_ledger 阶段合计 == actual_total，且含 4 个 Configured 运行时阶段。
    let chain_stages = design["chain_latency_ledger"]["stages"]
        .as_array()
        .expect("chain_latency_ledger.stages");
    let chain_sum: u64 = chain_stages
        .iter()
        .map(|stage| stage["samples"].as_u64().expect("stage samples"))
        .sum();
    assert_eq!(
        chain_sum,
        host + 1072,
        "chain_latency_ledger 阶段合计必须 == budget_ledger.actual_total_delay_samples"
    );
    for (kind, samples) in [
        ("jitter_buffer", 384u64),
        ("asrc", 48),
        ("block_schedule", 128),
        ("device_buffer", 512),
    ] {
        let stage = chain_stages
            .iter()
            .find(|stage| stage["kind"] == json!(kind) && stage["source"] == json!("configured"))
            .unwrap_or_else(|| {
                panic!("chain_latency_ledger 缺少运行时阶段 {kind}：{chain_stages:?}")
            });
        assert_eq!(stage["samples"], json!(samples), "运行时阶段 {kind} 样本数");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn budget_runtime_stage_delays_explicit_input_wins_over_rt_host_status() {
    let state = support::TempStateDir::new("solve-job-runtime-stage-explicit-wins");
    prepare_solve_project(state.path(), "demo");
    let rt_status_file = state.path().join("rt-host-status.json");
    let server = spawn_solve_daemon_with_rt_status_file(&state, &rt_status_file).await;
    write_rt_host_status_with_latency(&rt_status_file);

    let runtime_input = json!({
        "input_jitter_buffer": 0.125,
        "asrc": 0.125,
        "block_scheduling": 0.125,
        "device_buffer": 0.125,
    });
    let (solution, terminal) =
        solve_demo_with_120ms_budget(&server, state.path(), Some(runtime_input.clone())).await;
    assert_eq!(
        solution["inputs"]["runtime_stage_delays_ms"], runtime_input,
        "显式输入原样回显，不被 rt-host status 覆盖：{solution}"
    );
    assert_eq!(
        terminal["inputs_solve"]["runtime_stage_delays_ms"], runtime_input,
        "job inputs_solve 回显显式输入：{terminal}"
    );
    let design = &solution["design"];
    let runtime = &design["runtime_stage_delays"];
    assert_eq!(runtime["provided"], json!(true));
    assert_eq!(runtime["origin"], json!("solve_inputs"));
    let source = runtime["source"].as_str().unwrap_or("");
    assert!(
        source.contains("solve_inputs.runtime_stage_delays_ms"),
        "显式输入 source 必须披露 solve_inputs：{source}"
    );
    assert!(
        !source.contains("rt_host_status_file"),
        "显式输入不得标成 rt_host_status_file 自动来源：{source}"
    );
    assert_eq!(
        runtime["accounting"],
        json!("included_in_budget_and_ledger")
    );
    // 0.125 ms @48 kHz 每阶段 ceil(6) = 6 samples，共 24。
    assert_eq!(
        runtime["stage_samples"],
        json!({
            "input_jitter_buffer": 6,
            "asrc": 6,
            "block_scheduling": 6,
            "device_buffer": 6,
        })
    );
    assert_eq!(runtime["total_samples"], json!(24));
    let host = design["budget_ledger"]["plan_host_latency_samples"]
        .as_u64()
        .expect("budget_ledger.plan_host_latency_samples");
    assert_eq!(
        design["budget_ledger"]["actual_total_delay_samples"],
        json!(host + 24)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn budget_runtime_stage_delays_missing_or_stale_rt_host_status_stays_not_wired() {
    for stale in [false, true] {
        let state = support::TempStateDir::new(if stale {
            "solve-job-runtime-stage-stale"
        } else {
            "solve-job-runtime-stage-missing"
        });
        prepare_solve_project(state.path(), "demo");
        let rt_status_file = state.path().join("rt-host-status.json");
        let server = spawn_solve_daemon_with_rt_status_file(&state, &rt_status_file).await;
        let label = if stale {
            write_rt_host_status_with_latency(&rt_status_file);
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&rt_status_file)
                .expect("open rt status file");
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
                .expect("set stale mtime");
            drop(file);
            "stale rt-host status"
        } else {
            "missing rt-host status"
        };
        let (solution, _terminal) = solve_demo_with_120ms_budget(&server, state.path(), None).await;
        assert!(
            solution["inputs"].get("runtime_stage_delays_ms").is_none(),
            "{label} 不得自动注入：{solution}"
        );
        let design = &solution["design"];
        let runtime = &design["runtime_stage_delays"];
        assert_eq!(runtime["provided"], json!(false), "{label}: {design}");
        assert_eq!(runtime["source"], json!("not_provided"), "{label}");
        let accounting = runtime["accounting"].as_str().unwrap_or("");
        assert!(
            accounting.starts_with("NOT_WIRED"),
            "{label}: accounting 必须保持 NOT_WIRED：{accounting}"
        );
        let host = design["budget_ledger"]["plan_host_latency_samples"]
            .as_u64()
            .expect("budget_ledger.plan_host_latency_samples");
        assert_eq!(
            design["budget_ledger"]["actual_total_delay_samples"],
            json!(host),
            "{label}: actual_total 必须保持 plan host latency"
        );
        assert_eq!(
            design["budget_ledger"]["total_chain_latency_samples"],
            json!(host),
            "{label}"
        );
        assert_eq!(
            design["chain_latency_ledger"], design["plan_latency_ledger"],
            "{label}: 整链账本必须等于 plan 账本"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn budget_runtime_stage_delays_input_validation_rejects_malformed_inputs() {
    let state = support::TempStateDir::new("solve-job-runtime-stage-delays-validation");
    let (_layout, curve) = prepare_solve_project(state.path(), "demo");
    let server = spawn_solve_daemon(&state).await;

    let bodies = [
        (
            json!({ "asrc": -0.5 }),
            "inputs.runtime_stage_delays_ms.asrc",
            "负数必须拒绝",
        ),
        (
            json!({ "input_jitter_buffer": "NaN" }),
            "inputs.runtime_stage_delays_ms.input_jitter_buffer",
            "非数值（非有限）必须拒绝",
        ),
        (
            json!({ "device_buffer": null }),
            "inputs.runtime_stage_delays_ms.device_buffer",
            "null 不允许冒充数值",
        ),
        (
            json!({ "asrc": 0.5, "bogus": 1.0 }),
            "inputs.runtime_stage_delays_ms.bogus",
            "未知键必须拒绝",
        ),
    ];
    for (runtime, field, why) in bodies {
        let mut body = solve_body("demo", "front", &curve);
        body["inputs"]["total_latency_budget_ms"] = json!(120.0);
        body["inputs"]["runtime_stage_delays_ms"] = runtime.clone();
        let response = create_solve_job(&server, &body).await;
        assert_eq!(
            response.status,
            400,
            "{why}：必须 400（不排队假 job），实际 {} {}",
            response.status,
            response.body_text()
        );
        assert_eq!(
            response.json()["error"]["details"]["field"],
            json!(field),
            "{why}：字段必须指向 {field}：{}",
            response.body_text()
        );
    }
    // 非对象（数组）同样拒绝。
    let mut body = solve_body("demo", "front", &curve);
    body["inputs"]["total_latency_budget_ms"] = json!(120.0);
    body["inputs"]["runtime_stage_delays_ms"] = json!([4.0, 0.5]);
    let response = create_solve_job(&server, &body).await;
    assert_eq!(response.status, 400, "{}", response.body_text());
    assert_eq!(
        response.json()["error"]["details"]["field"],
        json!("inputs.runtime_stage_delays_ms")
    );
}
