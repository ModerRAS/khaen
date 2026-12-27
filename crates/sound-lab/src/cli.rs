//! cli.rs —— khaen-sound lab 的全部子命令。
//!
//!   khaen-sound lab list
//!   khaen-sound lab design --version <id> --algo <linear|magonly|minphase|cancelonly>
//!                           --lookahead-ms <f> --tail <n>
//!   khaen-sound lab stim --version <id>
//!   khaen-sound lab plant --wav <path> --tag <t>
//!   khaen-sound lab verify --version <id> --wav <path>
//!   khaen-sound lab compare <verA> <verB>
//!   khaen-sound lab nbd --scheme <id> --seed <N>（5 路独立内容同时播放：NBD）
//!   khaen-sound lab nbd-compare [--runsheet <json>] [--dir <录音目录>]
//!
//! 共同参数：--data-dir <DIR>（默认 /var/lib/khaen-sound/lab，也可用环境变量 KHAEN_SOUND_LAB）。
//!
//! 边界：这里一行都不会打开音频设备（无 aplay / arecord / ALSA）。
//! 任何要发声的动作都必须回到 khaen-sound 的 gate（crates/sound-tool/src/gate.rs）。

use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use khaen_mimo_joint::{Allocation, Budget, JointConfig};

use crate::cfg::{default_data_dir, Algo, LabParams, Target, LANE_PHYS, N_CHANNELS};
use crate::design::{design_column, load_plants, predict};
use crate::dsp::{bandpass, deconvolve, next_pow2, Cx, Fft};
use crate::io;
use crate::metrics::evaluate;
use crate::report;

/// 激励扫频带（log sweep 的起止）。
pub const SWEEP_BAND: (f64, f64) = (40.0, 1100.0);
/// 反卷积带（与 lowlab measure.cfg 的 deconv_band 一致）。
pub const DECONV_BAND: (f64, f64) = (38.0, 1100.0);
/// 被控对象估计的带通（与 lowlab measure.cfg 的 band 一致）。
pub const PLANT_BAND: (f64, f64) = (35.0, 230.0);
/// 测量链路 FIR 长度（与 lowlab measure.cfg 的 fir_taps 一致）。
pub const FIR_TAPS: usize = 8193;
/// 5 段激励的起始时刻（秒），段间 0.5 s 余量。
pub const SEQ_OFFSETS: [f64; 5] = [0.0, 6.5, 13.0, 19.5, 26.0];
/// 单段扫频时长（秒）。
pub const SWEEP_S: f64 = 6.0;
/// 默认渲染电平（dBFS 峰值）。khaen-sound play 的上限是 -24 dBFS，这里留 0.5 dB 余量。
pub const DEFAULT_LEVEL_DBFS: f64 = -24.5;
/// 多段布局的段电平散布告警门限（dB）：超过它说明有段基本是静音/尾巴，布局大概率不符。
///
/// 为什么需要这个告警（2026-12-14）：逐路标度改动 之后 seq 变成"一路一个文件、每文件只含 0 s 起
/// 一段"，但 plant 仍按旧的 5 段偏移切。录音只有 12 s、偏移排到 26 s，后三段切到的是零填充
/// 尾巴，静默产出全零 plant（lane4 段正好全零），设计/预测全部失真。段电平散布是最直接的
/// "布局不符"信号：正常五段（同一房间、同一录音、同一电平）不会差 40 dB。
pub const LEVEL_SPREAD_WARN_DB: f64 = 40.0;

/// 验收基线（lane 4 = 物理 ch7 低音炮；已在低实验室验证过，容差 0.1 dB）。
pub const BASELINE_SPREAD: (f64, f64) = (12.14, 1.12);
pub const BASELINE_EDC50: (f64, f64) = (-17.38, -30.52);
pub const BASELINE_TOL: f64 = 0.1;

// ---------------------------------------------------------------- 参数小工具

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn opt_f64(args: &[String], name: &str, def: f64) -> f64 {
    opt(args, name).and_then(|v| v.parse().ok()).unwrap_or(def)
}

fn opt_usize(args: &[String], name: &str, def: usize) -> usize {
    opt(args, name).and_then(|v| v.parse().ok()).unwrap_or(def)
}

fn opt_str(args: &[String], name: &str, def: &str) -> String {
    opt(args, name).unwrap_or(def).to_string()
}

/// 严格取一个 f64 选项（唤醒前导修订）：**没出现** ⇒ None；出现了但**缺值**或**不是有限数** ⇒ Err。
///
/// 与 `opt_f64` 的区别就是"不静默"：`opt_f64(rest, "--x", 0.0)` 会把 `--x abc` 悄悄当成默认值，
/// 于是"我明明设了参数"与"根本没设"在产物里长得一模一样（播放增益账本 的 `--play-gain-db` 就是为此写了
/// 专用解析）。这里做成通用版：值以 `--` 开头一律当"缺值"报——`opt` 式解析会把下一个参数当值吃掉。
/// 上层 `run()` 把 Err 映射成**退出码 2**（用法错误）。
fn strict_f64_opt(args: &[String], name: &str) -> Result<Option<f64>> {
    let Some(i) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    let Some(raw) = args.get(i + 1) else {
        bail!("{name} 缺值：后面需要一个数值");
    };
    if raw.starts_with("--") {
        bail!("{name} 缺值：紧跟的 {raw:?} 像是另一个参数");
    }
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(Some(v)),
        _ => bail!("{name} {raw:?} 不是有限数值（不允许 NaN/inf）"),
    }
}

// ---------------------------------------------------------------- 逐频段预算
//
// `--band-cap <lo_hz>:<hi_hz>:<cap_db>`（可重复）是求解器
// `Allocation::band_caps` 的唯一 CLI 入口。**解析只写这一份**，`lab design` 与
// `lab bench` 都调它（T375）：两条链路必须同一口径，历史教训是 `--budget-dbfs`
// 在两边各解析一份，参数语义一漂移就再也对不上账。
//
// 语义由求解器定义，这里只做校验，不改写：
//   * `cap_db` 是该频段内**每只喇叭**的复合增益上限，与
//     `--budget-dbfs`/`--content-dbfs` 推出的「允许复合增益」**同一基准**
//     （相对内容电平的 dB），不是绝对 dBFS；
//   * 对所有喇叭生效，与每路预算取更紧者；比全局预算更松则不起作用；
//   * 可重复：每个频段各自一个上限，多个频段取最紧。

/// 把重复的 `--band-cap <lo>:<hi>:<cap_db>` 解析成 `Vec<(f64, f64, f64)>`。
///
/// 同时接受 `--band-cap=45:60:32` 写法。非法值一律 `Err`（上层 `lab` 入口把它
/// 映射成**退出码 2**）：段数不对、不是有限数、`lo < 0`、`lo >= hi`。
///
/// **绝不静默跳过坏值**：静默跳过会让人以为设了频段上限，实际一个都没生效。
pub(crate) fn parse_band_caps(args: &[String]) -> Result<Vec<(f64, f64, f64)>> {
    let mut caps = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let raw: &str = if args[i] == "--band-cap" {
            match args.get(i + 1) {
                Some(v) => {
                    i += 2;
                    v.as_str()
                }
                None => bail!(
                    "--band-cap 缺值：需要 <lo_hz>:<hi_hz>:<cap_db>（例：--band-cap 45:60:32）"
                ),
            }
        } else if let Some(v) = args[i].strip_prefix("--band-cap=") {
            i += 1;
            v
        } else {
            i += 1;
            continue;
        };
        caps.push(parse_one_band_cap(raw)?);
    }
    Ok(caps)
}

/// 单个 `lo:hi:cap_db`：三段都必须是可解析的有限 f64，且 `0 <= lo < hi`。
fn parse_one_band_cap(raw: &str) -> Result<(f64, f64, f64)> {
    let segs: Vec<&str> = raw.split(':').collect();
    if segs.len() != 3 {
        bail!(
            "--band-cap {raw:?}：需要正好 3 段 <lo_hz>:<hi_hz>:<cap_db>（例：45:60:32），收到 {} 段",
            segs.len()
        );
    }
    let mut v = [0.0f64; 3];
    for (k, s) in segs.iter().enumerate() {
        let t = s.trim();
        v[k] = match t.parse::<f64>() {
            Ok(x) if x.is_finite() => x,
            _ => bail!("--band-cap {raw:?}：第 {} 段 {t:?} 不是有限数值", k + 1),
        };
    }
    let (lo, hi, cap) = (v[0], v[1], v[2]);
    if lo < 0.0 {
        bail!("--band-cap {raw:?}：下限必须 >= 0 Hz（收到 {lo}）");
    }
    if lo >= hi {
        bail!("--band-cap {raw:?}：要求 lo < hi（收到 lo={lo} >= hi={hi}）");
    }
    Ok((lo, hi, cap))
}

/// 频段上限的紧凑写法（表格列用）：`45–60:32`；没给 = `—`。
pub(crate) fn band_caps_compact(caps: &[(f64, f64, f64)]) -> String {
    if caps.is_empty() {
        return "—".to_string();
    }
    caps.iter()
        .map(|(lo, hi, c)| format!("{}–{}:{}", num(*lo), num(*hi), num_signed(*c)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 频段上限的长写法（控制台 / 报告正文用）：`45–60 Hz <= +32 dB`。
pub(crate) fn band_caps_text(caps: &[(f64, f64, f64)]) -> String {
    if caps.is_empty() {
        return "无（不加频段上限）".to_string();
    }
    caps.iter()
        .map(|(lo, hi, c)| format!("{}–{} Hz <= {} dB", num(*lo), num(*hi), num_signed(*c)))
        .collect::<Vec<_>>()
        .join("；")
}

/// 频段上限 → JSON（bench.json 每个方案 / version.json 的 joint 段都要记）。
pub(crate) fn band_caps_json(caps: &[(f64, f64, f64)]) -> Value {
    Value::Array(
        caps.iter()
            .map(|(lo, hi, c)| json!({ "lo_hz": lo, "hi_hz": hi, "cap_db": c }))
            .collect(),
    )
}

/// 数值的紧凑写法：整数不带小数点，其余保留必要小数（不把 45.5 打印成 46）。
fn num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{v:.0}")
    } else {
        format!("{v}")
    }
}

/// 同 [`num`]，但正数带 + 号（dB 值用，一眼看出是提升还是衰减）。
fn num_signed(v: f64) -> String {
    if v > 0.0 {
        format!("+{}", num(v))
    } else {
        num(v)
    }
}

/// 位置参数（跳过带值选项的值）。
fn positional(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with("--") {
            i += 2;
            continue;
        }
        out.push(a);
        i += 1;
    }
    out
}

/// 把 --data-dir 从任意位置拿掉，剩下的交给子命令。
fn split_data_dir(args: &[String]) -> (PathBuf, Vec<String>) {
    let mut dd = default_data_dir();
    let mut rest = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--data-dir" {
            if let Some(v) = args.get(i + 1) {
                dd = PathBuf::from(v);
            }
            i += 2;
            continue;
        }
        rest.push(args[i].clone());
        i += 1;
    }
    (dd, rest)
}

// ---------------------------------------------------------------- 入口

pub fn usage() -> String {
    [
        "khaen-sound lab —— 低频支援实验链路（只算与落盘，永不自己打开设备）",
        "",
        "用法:",
        "  khaen-sound lab list [--status candidate|adopted|rejected]",
        "  khaen-sound lab design --version <id> --algo <linear|magonly|minphase|cancelonly|joint>",
        "                        [--lookahead-ms 100] [--tail 20480] [--plants <DIR>]",
        "                        [--status candidate|adopted|rejected] [--reject-reason <s>] [--note <s>]",
        "                        [--band-cap <lo>:<hi>:<cap_db>]…（可重复；仅 --algo joint 生效）",
        "  khaen-sound lab stim --mode seq --version <id> [--solo | --cancel] [--level -24.5] [--sweep-s 6]",
        "  khaen-sound lab stim --mode allsum --support <on|off> --version <id>",
        "                        （五路同播：峰值需求/撞顶/预算余量，详见 lab stim --help）",
        "  khaen-sound lab plant --wav <path> --tag <t> --single-lane <lane>        （逐路标度改动 之后：一路一文件）",
        "  khaen-sound lab plant --wav <path> --tag <t> [--sweep <path>] [--offsets 0,6.5,13,19.5,26]（旧：5 段一份录音）",
        "        两种布局都可加 [--play-gain-db <dB>]：当次 measure 用的 --gain-db（负值=衰减，写进账本）",
        "  khaen-sound lab plant-diff --a <tagA> --b <tagB> [--band 45:230]",
        "        （比较两次 plant 采集：带内峰值/RMS 差 + 归一化互相关 → stable/marginal/unstable）",
        "  khaen-sound lab verify --version <id> --wav <path> [--tol 3.0]",
        "  khaen-sound lab compare <verA> <verB>",
        "  khaen-sound lab bench-compare [--runsheet <json>] [--dir <录音目录>]",
        "        （读 runsheet.json + 同名录音，出 预测/实测/差 表；缺录音标 NOT_RUN）",
        "  khaen-sound lab bench [--plants <DIR>] [--out <DIR>] [--only <id>] [--render]",
        "                        [--band-cap <lo>:<hi>:<cap_db>]…（可重复）",
        "  khaen-sound lab nbd --scheme <id|baseline-nosupport|系数目录> --seed <N>",
        "                        [--plants <DIR>] [--out <DIR>] [--burst-s 5] [--silence-s 3]",
        "                        [--gain-db -40] [--level-dbfs -24.5] [--noise-floor-dbfs -70.5]",
        "        （NBD：5 路独立内容同时播放 + baseline 对照；落盘前过声压/信噪比双闸门）",
        "  khaen-sound lab nbd-compare [--runsheet <json>] [--dir <录音目录>]",
        "        （NBD 预测/实测/差 三列；缺录音标 NOT_RUN）",
        "",
        "共同参数: --data-dir <DIR>（默认 /var/lib/khaen-sound/lab，或环境变量 KHAEN_SOUND_LAB）",
        "",
        "逐频段预算: --band-cap <lo_hz>:<hi_hz>:<cap_db>（可重复，例：--band-cap 45:60:32）",
        "        cap_db = 该频段内每只喇叭的复合增益上限，与 --budget-dbfs/--content-dbfs 的",
        "        「允许复合增益」同一基准（相对内容电平的 dB），不是绝对 dBFS。",
        "        与每路预算取更紧者；比全局预算更松就不起作用。可重复 = 多个频段各一个上限。",
        "        校验：lo < hi、lo >= 0、cap_db 有限；非法值退出码 2（不静默跳过）。",
        "",
        "产物: <data-dir>/<version>/{version.json, metrics.json, report.md, coeff/, pred/, stim/, plants/}",
        "边界: lab 不出声；要出声必须走 khaen-sound 的 gate（时段/连续时长/日配额/审计）。",
    ]
    .join("\n")
}

pub fn run(args: &[String]) -> i32 {
    let (data_dir, rest) = split_data_dir(args);
    let code = match rest.first().map(String::as_str) {
        None => {
            eprintln!("{}", usage());
            Ok(2)
        }
        Some("-h") | Some("--help") | Some("help") => {
            outln!("{}", usage());
            Ok(0)
        }
        Some("list") => cmd_list(&data_dir, &rest[1..]),
        Some("design") => cmd_design(&data_dir, &rest[1..]),
        Some("stim") => cmd_stim(&data_dir, &rest[1..]),
        Some("plant") => cmd_plant(&data_dir, &rest[1..]),
        Some("plant-diff") => crate::plantdiff::run(&data_dir, &rest[1..]),
        Some("verify") => cmd_verify(&data_dir, &rest[1..]),
        Some("compare") => cmd_compare(&data_dir, &rest[1..]),
        Some("bench") => crate::bench::run(&data_dir, &rest[1..]),
        Some("bench-compare") => crate::bench::compare(&data_dir, &rest[1..]),
        Some("nbd") => crate::nbd::run(&data_dir, &rest[1..]),
        Some("nbd-compare") => crate::nbd::compare(&data_dir, &rest[1..]),
        Some(other) => {
            eprintln!("未知 lab 子命令: {other}");
            eprintln!("{}", usage());
            Ok(2)
        }
    };
    match code {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lab 失败: {e:#}");
            2
        }
    }
}

fn require_version(rest: &[String]) -> Result<String> {
    match opt(rest, "--version") {
        Some(v) if !v.is_empty() => Ok(v.to_string()),
        _ => bail!("缺 --version <id>（例如 v1-linear-look100）"),
    }
}

// ---------------------------------------------------------------- list

fn cmd_list(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let mut vs = report::list_versions(data_dir)?;
    if let Some(st) = opt(rest, "--status") {
        vs.retain(|v| v.get("status").and_then(|x| x.as_str()) == Some(st));
    }
    outln!("lab 数据目录：{}", data_dir.display());
    if vs.is_empty() {
        outln!("（还没有登记任何版本）");
        return Ok(0);
    }
    outln!("\n{}", report::version_table(&vs));
    outln!("共 {} 个版本。", vs.len());
    Ok(0)
}

// ---------------------------------------------------------------- design

fn copy_plants(src: &Path, dst: &Path) -> Result<()> {
    io::ensure_dir(dst)?;
    for i in 0..LANE_PHYS.len() {
        let name = format!("plant_{}.f64", i);
        let s = src.join(&name);
        let d = dst.join(&name);
        if s == d {
            continue;
        }
        std::fs::copy(&s, &d)
            .with_context(|| format!("复制 plant 失败：{} -> {}", s.display(), d.display()))?;
    }
    Ok(())
}

fn find_plants(vdir: &Path, data_dir: &Path, explicit: Option<&str>) -> Result<PathBuf> {
    if let Some(e) = explicit {
        return Ok(io::resolve(e));
    }
    let own = vdir.join("plants");
    if own.join("plant_0.f64").exists() {
        return Ok(own);
    }
    let shared = data_dir.join("plants");
    if shared.join("plant_0.f64").exists() {
        return Ok(shared);
    }
    bail!(
        "找不到 plant_0..4.f64：请给 --plants <DIR>，或先把被测对象放到 {}",
        shared.display()
    )
}

/// EDT（T10）：从 idx 起反向能量衰减 10 dB 所需时间（ms）。
fn edt_ms(seg: &[f64], idx: usize, fs: f64) -> f64 {
    let n = seg.len();
    let mut back = vec![0.0f64; n + 1];
    for i in (0..n).rev() {
        back[i] = back[i + 1] + seg[i] * seg[i];
    }
    let i0 = idx.min(n);
    let e0 = back[i0].max(1e-300);
    let target = e0 * 0.1; // -10 dB 能量
    for i in i0..n {
        if back[i] <= target {
            return (i - i0) as f64 * 1e3 / fs;
        }
    }
    (n - i0) as f64 * 1e3 / fs
}

/// 联合求解设计（v3-joint-budget）：调用 khaen-mimo-joint，输出 5×5 矩阵与报告。
///
/// 与逐列设计的区别：对角线不再是隐含的单位脉冲，而是「直通 + 修正」的 FIR；
/// 预算按「五路同播时每只喇叭的复合峰值」判定，而不是逐列各自归一。
#[allow(clippy::too_many_lines)]
fn cmd_design_joint(
    data_dir: &Path,
    rest: &[String],
    p: &LabParams,
    band_caps: &[(f64, f64, f64)],
    id: &str,
    status: &str,
    reject_reason: Option<String>,
    note: &str,
) -> Result<i32> {
    let budget_db = opt_f64(rest, "--budget-dbfs", -14.0);
    let content_db = opt_f64(rest, "--content-dbfs", -14.0);
    let compare_budget: Option<f64> = match opt(rest, "--compare-budget-dbfs") {
        Some("none") | Some("off") => None,
        Some(v) => v.parse().ok(),
        None => Some(-6.0),
    };
    let iters = opt_usize(rest, "--joint-iters", 24);
    let step = opt_f64(rest, "--joint-step", 0.7);
    let reg = opt_f64(rest, "--joint-reg", 1e-3);
    // 逐频段上限只动 `Allocation`，不动 `JointConfig`：预算口径保持原样，
    // 频段上限是「与全局预算取更紧者」的附加约束（求解器 matrix.rs 的 step 6 会按
    // 最紧频点整体回退电平，所以频段内每路复合增益一定不超 cap）。
    let alloc = Allocation {
        band_caps: band_caps.to_vec(),
        ..Allocation::default()
    };
    // 声级约束（硬要求）：预测麦克风电平不得高于原始单路同内容电平。
    // 超过上限就按原始电平重解（联合解对电平是线性的，重解只改整体缩放，形状不变）。
    let level_cap_vs_raw = opt_f64(rest, "--level-cap-vs-raw", 0.0);
    let vdir = report::version_dir(data_dir, id);
    io::ensure_dir(&vdir)?;
    let plants_src = find_plants(&vdir, data_dir, opt(rest, "--plants"))?;
    let plants_dir = vdir.join("plants");
    copy_plants(&plants_src, &plants_dir)?;

    let design_fft = Fft::new(p.nf);
    let seg_fft = Fft::new(p.seg);
    let conv_n = next_pow2(p.nf + p.filter_len());
    let conv_fft = Fft::new(conv_n);
    let plants = load_plants(&design_fft, &plants_dir, LANE_PHYS.len())?;
    let pre = p.pre();
    let d0 = p.lookahead_samples();
    let band = p.eval_band();
    let n_lane = LANE_PHYS.len();

    let make_cfg = |budget: f64, level: Option<f64>| JointConfig {
        fs: p.fs,
        n_fft: p.nf,
        filter_len: p.filter_len(),
        lookahead: d0,
        band_lo: p.band_lo,
        band_hi: p.band_hi,
        ramp_lo: p.ramp_lo,
        ramp_hi: p.ramp_hi,
        eval_lo: p.eval_lo,
        eval_hi: p.eval_hi,
        budget: Budget {
            max_peak_dbfs: budget,
            content_peak_dbfs: content_db,
            per_lane_dbfs: None,
        },
        level_db: level,
        iterations: iters,
        step,
        reg,
    };

    outln!(
        "lab design 版本 {}（算法 joint_budget：联合求解 + 每路预算）",
        id
    );
    outln!(
        "  预算 数字峰值 ≤ {:.1} dBFS，内容 {:.1} dBFS → 允许复合增益 {:+.1} dB（0 dB = 不允许任何提升）",
        budget_db,
        content_db,
        budget_db - content_db
    );
    outln!(
        "  逐频段上限 {}（cap_db 与「允许复合增益」同一基准；比全局预算更紧才起作用）",
        band_caps_text(band_caps)
    );
    outln!(
        "  前视 {:.1} ms（{} 采样），tail {}，滤波长度 {}，nf {}，seg {}，联合迭代 {} 轮",
        p.lookahead_ms,
        d0,
        p.tail,
        p.filter_len(),
        p.nf,
        p.seg,
        iters
    );
    outln!("  plant 来源 {}（已登记指纹）", plants_src.display());

    let sol = khaen_mimo_joint::solve_joint_with(&plants.time, &make_cfg(budget_db, None), &alloc)
        .map_err(|e| anyhow::anyhow!("联合求解失败: {e}"))?;
    // 声级上限：超出「原始单路 + 上限」就按该电平重解（形状不变，只少 12 dB 之类的电平）。
    let capped = sol.level_vs_raw_db > level_cap_vs_raw + 1e-9;
    let sol = if capped {
        let target = sol.raw_level_db + level_cap_vs_raw;
        khaen_mimo_joint::solve_joint_with(&plants.time, &make_cfg(budget_db, Some(target)), &alloc)
            .map_err(|e| anyhow::anyhow!("联合求解（声级上限重解）失败: {e}"))?
    } else {
        sol
    };
    let loudness_ok = sol.level_vs_raw_db <= level_cap_vs_raw + 1e-9;
    let used_gain_db = sol.lane_gain_db.iter().cloned().fold(f64::MIN, f64::max);
    let sens = match compare_budget {
        Some(b) if (b - budget_db).abs() > 1e-9 => Some((
            b,
            khaen_mimo_joint::solve_joint_with(&plants.time, &make_cfg(b, None), &alloc),
        )),
        _ => None,
    };

    // ---- 产物：25 条系数 + 5 条预测 ----
    io::ensure_dir(vdir.join("coeff"))?;
    io::ensure_dir(vdir.join("pred"))?;
    let mut coeff_refs: Vec<Value> = Vec::new();
    for i in 0..n_lane {
        for j in 0..n_lane {
            let name = format!("coeff/c_{}_{}.f64", i, j);
            let path = vdir.join(&name);
            io::write_f64(&path, &sol.filters[j][i])?;
            coeff_refs.push(report::file_ref(&path, &name));
        }
    }

    let mut lanes: Vec<Value> = Vec::new();
    let mut ripple_bad = false;
    let mut edc_bad = false;
    let mut edt_worst = 0.0f64;
    let mut rows: Vec<(usize, f64, f64, f64, f64, f64)> = Vec::new(); // (src, spread, edc50, edc100, edt, peak)
    for i in 0..n_lane {
        let mut pred = vec![0.0f64; p.seg];
        for j in 0..n_lane {
            let y = conv_fft.convolve(&sol.filters[j][i], &plants.time[j], p.seg);
            for (t, v) in y.iter().enumerate().take(p.seg) {
                pred[t] += *v;
            }
        }
        io::write_f64(vdir.join(format!("pred/pred_{}.f64", i)), &pred)?;
        let before = evaluate(&plants.time[i], pre, &seg_fft, p.fs, band);
        let after = evaluate(&pred, pre + d0, &seg_fft, p.fs, band);
        let edt = edt_ms(&pred, pre + d0, p.fs);
        let peak = pred.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        ripple_bad |= after.spread > 3.0;
        edc_bad |= after.edc[1] > -25.0;
        edt_worst = edt_worst.max(edt);
        rows.push((i, after.spread, after.edc[1], after.edc[2], edt, peak));
        lanes.push(json!({
            "lane": i,
            "phys": LANE_PHYS[i],
            "before": before.to_json(),
            "after": after.to_json(),
            "edt_ms": edt,
            "peak_response": peak,
            "peak_gain_db": sol.lane_gain_db[i],
            "peak_dbfs": sol.lane_peak_dbfs[i],
            "margin_db": sol.lane_margin_db[i],
        }));
    }
    let budget_ok = sol.feasible && sol.lane_margin_db.iter().all(|m| *m >= -0.05);
    let acceptance_ok = budget_ok && !ripple_bad && !edc_bad && loudness_ok;

    outln!();
    outln!(
        "  可达目标电平 {:.2} dB（原始单路带内中位 {:.2} dB → {:+.2} dB）",
        sol.level_db,
        sol.raw_level_db,
        sol.level_vs_raw_db
    );
    outln!(
        "  声级约束：预测电平相对原始单路 {:+.2} dB（上限 {:+.1} dB）→ {}；{}",
        sol.level_vs_raw_db,
        level_cap_vs_raw,
        if loudness_ok {
            "PASS（没有加响度）"
        } else {
            "FAIL（加响度，不合格）"
        },
        if capped {
            format!(
                "已按原始电平重解：{:+.1} dB 预算里只用 {:+.1} dB（余 {:+.1} dB 作余量）",
                budget_db - content_db,
                used_gain_db,
                (budget_db - content_db) - used_gain_db
            )
        } else {
            format!(
                "预算 {:+.1} dB，实际用 {:+.1} dB",
                budget_db - content_db,
                used_gain_db
            )
        }
    );
    outln!("  每只喇叭（五路内容同播时）的复合峰值：");
    outln!(
        "  {:<4} {:>4} {:>12} {:>12} {:>10}",
        "喇叭",
        "ch",
        "峰值增益dB",
        "需求dBFS",
        "余量dB"
    );
    for j in 0..n_lane {
        outln!(
            "  {:<4} {:>4} {:>12.2} {:>12.2} {:>10.2}",
            j,
            LANE_PHYS[j],
            sol.lane_gain_db[j],
            sol.lane_peak_dbfs[j],
            sol.lane_margin_db[j]
        );
    }
    outln!();
    outln!(
        "  {:<4} {:>10} {:>10} {:>10} {:>9} {:>12}",
        "源",
        "起伏dB",
        "EDC50",
        "EDC100",
        "EDTms",
        "响应峰值"
    );
    for (i, sp, e50, e100, edt, peak) in &rows {
        outln!(
            "  {:<4} {:>10.2} {:>10.2} {:>10.2} {:>9.1} {:>12.2e}",
            i,
            sp,
            e50,
            e100,
            edt,
            peak
        );
    }
    outln!();
    outln!(
        "  验收：预算 {}（每路余量 ≥ 0），起伏 ≤ 3 dB {}，EDC50 ≤ -25 dB {}，EDT 最差 {:.1} ms",
        if budget_ok { "PASS" } else { "FAIL" },
        if ripple_bad { "FAIL" } else { "PASS" },
        if edc_bad { "FAIL" } else { "PASS" },
        edt_worst
    );
    if let Some((b, s)) = &sens {
        match s {
            Ok(s) => outln!(
                "  放宽预算到 {:.1} dBFS（允许 {:+.1} dB）：可达电平 {:+.2} dB（比 -14 预算高 {:+.2} dB），响应形状不变",
                b,
                b - content_db,
                s.level_db,
                s.level_db - sol.level_db
            ),
            Err(e) => outln!("  放宽预算到 {:.1} dBFS：求解失败（{e}）", b),
        }
    }

    let sensitivity = match &sens {
        Some((b, Ok(s))) => json!([{
            "budget_dbfs": b,
            "content_dbfs": content_db,
            "allowed_gain_db": b - content_db,
            "level_db": s.level_db,
            "level_gain_vs_main_db": s.level_db - sol.level_db,
        }]),
        _ => json!([]),
    };
    let joint_json = json!({
        "budget_dbfs": budget_db,
        "content_dbfs": content_db,
        "allowed_gain_db": budget_db - content_db,
        // 逐频段上限：与 budget_dbfs / allowed_gain_db 同一基准（相对内容电平的 dB），
        // 空数组 = 没给 --band-cap（未加频段约束）。
        "band_caps": band_caps_json(band_caps),
        "feasible": sol.feasible,
        "level_db": sol.level_db,
        "max_level_db": sol.max_level_db,
        "level_vs_raw_db": sol.level_vs_raw_db,
        "raw_level_db": sol.raw_level_db,
        "iterations": sol.iterations,
        "lane_gain_db": sol.lane_gain_db,
        "lane_peak_dbfs": sol.lane_peak_dbfs,
        "lane_margin_db": sol.lane_margin_db,
        "response_dev_db": sol.response_dev_db,
        "response_dev_rms_db": sol.response_dev_rms_db,
        "level_cap_vs_raw_db": level_cap_vs_raw,
        "loudness_ok": loudness_ok,
        "used_gain_db": used_gain_db,
        "sensitivity": sensitivity,
        "acceptance": {
            "budget_ok": budget_ok,
            "ripple_ok": !ripple_bad,
            "edc50_ok": !edc_bad,
            "loudness_ok": loudness_ok,
            "edt_worst_ms": edt_worst,
            "ok": acceptance_ok,
        },
    });

    let mut plant_refs = Vec::new();
    for i in 0..n_lane {
        let name = format!("plants/plant_{}.f64", i);
        plant_refs.push(report::file_ref(&vdir.join(&name), &name));
    }
    let mut cmdline = String::from("khaen-sound lab design");
    for a in rest {
        cmdline.push(' ');
        cmdline.push_str(a);
    }
    let v = json!({
        "schema": report::SCHEMA,
        "id": id,
        "algo": p.algo.as_str(),
        "status": status,
        "reject_reason": reject_reason,
        "note": note,
        "created": report::now_string(),
        "host": report::hostname(),
        "cmdline": cmdline,
        "params": p.to_json(),
        "plants": plant_refs,
        "coeffs": coeff_refs,
        "metrics": { "lanes": lanes, "selfcheck": Value::Null, "joint": joint_json },
        "verify": Value::Null,
    });
    report::write_metrics_json(&vdir, &v)?;
    report::write_version_json(&vdir, &v)?;
    io::write_text(vdir.join("report.md"), &report::report_md(&v))?;
    outln!();
    outln!("产物目录 {}", vdir.display());
    outln!(
        "  version.json / metrics.json / report.md / coeff/（{} 条 5×5）/ pred/（{} 条）/ plants/",
        n_lane * n_lane,
        n_lane
    );
    Ok(if acceptance_ok { 0 } else { 4 })
}

#[allow(clippy::too_many_lines)]
fn cmd_design(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let id = require_version(rest)?;
    let mut p = LabParams::default();
    p.algo = Algo::parse(&opt_str(rest, "--algo", "linear"))?;
    p.target = Target::parse(&opt_str(rest, "--target", "impulse"))?;
    p.lookahead_ms = opt_f64(rest, "--lookahead-ms", p.lookahead_ms);
    p.tail = opt_usize(rest, "--tail", p.tail);
    p.band_lo = opt_f64(rest, "--band-lo", p.band_lo);
    p.band_hi = opt_f64(rest, "--band-hi", p.band_hi);
    p.eval_lo = opt_f64(rest, "--eval-lo", p.eval_lo);
    p.eval_hi = opt_f64(rest, "--eval-hi", p.eval_hi);
    p.nf = opt_usize(rest, "--nf", p.nf);
    p.seg = opt_usize(rest, "--seg", p.seg);
    p.lambda = opt_f64(rest, "--lambda", p.lambda);
    p.pre_ms = opt_f64(rest, "--pre-ms", p.pre_ms);
    p.validate()?;

    // 逐频段预算（T375）：在这里解析一次，joint 与非 joint 都经过同一处校验。
    // 非 joint 算法不过联合求解器，频段上限没有落点——必须报错，不能静默忽略
    // （命令行写着上限、解里却没有，是比报错更坏的失败）。
    let band_caps = parse_band_caps(rest)?;
    if !band_caps.is_empty() && p.algo != Algo::Joint {
        bail!(
            "--band-cap 只对 --algo joint 有效（当前 --algo {}）：linear/magonly/minphase/cancelonly 走逐列设计，不过联合求解器，频段上限没有落点；不做静默忽略",
            p.algo.as_str()
        );
    }

    let status = opt_str(
        rest,
        "--status",
        if id.starts_with('x') {
            "rejected"
        } else {
            "candidate"
        },
    );
    if !["candidate", "adopted", "rejected"].contains(&status.as_str()) {
        bail!(
            "--status 只能是 candidate | adopted | rejected（收到 {}）",
            status
        );
    }
    let reject_reason = opt(rest, "--reject-reason").map(str::to_string);
    if status == "rejected" && reject_reason.is_none() {
        bail!("status=rejected 必须同时给 --reject-reason（版本登记要求）");
    }
    let note = opt_str(rest, "--note", "");

    if p.algo == Algo::Joint {
        return cmd_design_joint(
            data_dir,
            rest,
            &p,
            &band_caps,
            &id,
            &status,
            reject_reason.clone(),
            &note,
        );
    }

    let vdir = report::version_dir(data_dir, &id);
    io::ensure_dir(&vdir)?;
    let plants_src = find_plants(&vdir, data_dir, opt(rest, "--plants"))?;
    let plants_dir = vdir.join("plants");
    copy_plants(&plants_src, &plants_dir)?;

    let nf = p.nf;
    let design_fft = Fft::new(nf);
    let conv_n = next_pow2(nf + p.filter_len());
    let conv_fft = Fft::new(conv_n);
    let seg_fft = Fft::new(p.seg);
    let plants = load_plants(&design_fft, &plants_dir, LANE_PHYS.len())?;
    let pre = p.pre();
    let d0 = p.lookahead_samples();
    let band = p.eval_band();

    outln!("lab design 版本 {}", id);
    outln!(
        "  算法 {}（{}），target {}，前视 {:.1} ms（{} 采样），tail {}，滤波长度 {}",
        p.algo.as_str(),
        p.algo.describe(),
        p.target.as_str(),
        p.lookahead_ms,
        d0,
        p.tail,
        p.filter_len()
    );
    outln!(
        "  设计带 {:.0}-{:.0} Hz（过渡 {:.0}/{:.0}），评价带 {:.0}-{:.0} Hz，nf {}，seg {}，PRE {} 采样，conv {}",
        p.band_lo, p.band_hi, p.ramp_lo, p.ramp_hi, p.eval_lo, p.eval_hi, p.nf, p.seg, pre, conv_n
    );
    outln!("  plant 来源 {}（已登记指纹）", plants_src.display());
    io::ensure_dir(vdir.join("coeff"))?;
    io::ensure_dir(vdir.join("pred"))?;

    // 行和（五路内容同播时的复合）峰值增益：S_j(f) = 1 + Σ_{k≠j} C_kj(f)。
    // 这是「今天真机撞顶」的那个数——每次设计都报，不再事后才发现。
    let budget_db = opt_f64(rest, "--budget-dbfs", -14.0);
    let content_db = opt_f64(rest, "--content-dbfs", -14.0);
    let nbin = nf / 2 + 1;
    let mut row_spec: Vec<Vec<Cx>> = vec![vec![Cx::new(1.0, 0.0); nbin]; LANE_PHYS.len()];

    let mut lanes: Vec<Value> = Vec::new();
    let mut coeff_refs: Vec<Value> = Vec::new();
    for k in 0..LANE_PHYS.len() {
        let col = design_column(&design_fft, &plants, k, &p)
            .with_context(|| format!("设计第 {} 列失败", k))?;
        for (j, f) in col.filters.iter().enumerate() {
            if let Some(c) = f {
                let name = format!("coeff/c_{}_{}.f64", k, j);
                let path = vdir.join(&name);
                io::write_f64(&path, c)?;
                coeff_refs.push(report::file_ref(&path, &name));
                let mut spec = vec![Cx::new(0.0, 0.0); nf];
                for (t, v) in c.iter().enumerate() {
                    spec[t].re = *v;
                }
                design_fft.forward(&mut spec);
                for b in 0..nbin {
                    row_spec[j][b] += spec[b];
                }
            }
        }
        let pred = predict(&conv_fft, &plants, k, &col, p.seg);
        io::write_f64(vdir.join(format!("pred/pred_{}.f64", k)), &pred)?;

        let before = evaluate(&plants.time[k], pre, &seg_fft, p.fs, band);
        let after = evaluate(&pred, pre + d0, &seg_fft, p.fs, band);
        outln!(
            "  lane {} ch{}: 起伏 {:6.2} -> {:6.2} dB   EDC50 {:7.2} -> {:7.2} dB   EDC100 {:7.2} -> {:7.2} dB",
            k,
            LANE_PHYS[k],
            before.spread,
            after.spread,
            before.edc[1],
            after.edc[1],
            before.edc[2],
            after.edc[2]
        );
        lanes.push(json!({
            "lane": k,
            "phys": LANE_PHYS[k],
            "before": before.to_json(),
            "after": after.to_json(),
        }));
    }

    // ---- 增益需求（一等公民）----
    let mut gain_lanes: Vec<Value> = Vec::new();
    let mut worst_gain = 0.0f64;
    let mut worst_demand = f64::NEG_INFINITY;
    let mut worst_margin = f64::INFINITY;
    outln!();
    outln!(
        "增益需求（五路同播、内容 {:.1} dBFS 时，每只喇叭的复合峰值）：",
        content_db
    );
    outln!(
        "  {:<4} {:>4} {:>12} {:>12} {:>10}",
        "喇叭",
        "ch",
        "峰值增益dB",
        "需求dBFS",
        "余量dB"
    );
    for (j, row) in row_spec.iter().enumerate() {
        let g = row.iter().fold(0.0f64, |m, v| m.max(v.norm()));
        let gain_db = 20.0 * g.max(1e-300).log10();
        let demand_db = content_db + gain_db;
        let margin_db = budget_db - demand_db;
        worst_gain = worst_gain.max(gain_db);
        worst_demand = worst_demand.max(demand_db);
        worst_margin = worst_margin.min(margin_db);
        outln!(
            "  {:<4} {:>4} {:>12.2} {:>12.2} {:>10.2}",
            j,
            LANE_PHYS[j],
            gain_db,
            demand_db,
            margin_db
        );
        gain_lanes.push(json!({
            "lane": j, "phys": LANE_PHYS[j],
            "peak_gain_db": gain_db, "demand_dbfs": demand_db, "margin_db": margin_db,
        }));
    }
    let gain_budget = json!({
        "budget_dbfs": budget_db,
        "content_dbfs": content_db,
        "allowed_gain_db": budget_db - content_db,
        "lanes": gain_lanes,
        "worst_gain_db": worst_gain,
        "worst_demand_dbfs": worst_demand,
        "worst_margin_db": worst_margin,
        "within_budget": worst_margin >= -0.05,
    });
    if worst_margin < -0.05 {
        outln!(
            "  ⚠ 超预算：最差需求 {:.2} dBFS 比预算 {:.1} dBFS 高 {:.2} dB（五路同播会削顶）",
            worst_demand,
            budget_db,
            -worst_margin
        );
    } else {
        outln!("  预算内：最差余量 {:+.2} dB", worst_margin);
    }

    // ---- 自检（只在完全命中验收基线参数时做）----
    let baseline = is_baseline(&p);
    let mut selfcheck = json!(null);
    let mut self_ok = true;
    if baseline {
        let Some(m) = lanes.get(4) else {
            bail!("lane 4 缺失，无法自检");
        };
        let sb = m["before"]["spread_db"].as_f64().unwrap_or(f64::NAN);
        let sa = m["after"]["spread_db"].as_f64().unwrap_or(f64::NAN);
        let eb = m["before"]["edc50_db"].as_f64().unwrap_or(f64::NAN);
        let ea = m["after"]["edc50_db"].as_f64().unwrap_or(f64::NAN);
        let dsb = (sb - BASELINE_SPREAD.0).abs();
        let dsa = (sa - BASELINE_SPREAD.1).abs();
        let deb = (eb - BASELINE_EDC50.0).abs();
        let dea = (ea - BASELINE_EDC50.1).abs();
        let ok = dsb <= BASELINE_TOL
            && dsa <= BASELINE_TOL
            && deb <= BASELINE_TOL
            && dea <= BASELINE_TOL;
        self_ok = ok;
        outln!();
        outln!("=== 自检（验收基线：lane 4 = 物理 ch7 低音炮）===");
        outln!(
            "  起伏  期望 {:.2} -> {:.2} dB，实测 {:.2} -> {:.2} dB，Δ = {:.3} / {:.3} dB（容差 {:.2}）：{}",
            BASELINE_SPREAD.0, BASELINE_SPREAD.1, sb, sa, dsb, dsa, BASELINE_TOL,
            if dsb <= BASELINE_TOL && dsa <= BASELINE_TOL { "OK" } else { "FAIL" }
        );
        outln!(
            "  EDC50 期望 {:.2} -> {:.2} dB，实测 {:.2} -> {:.2} dB，Δ = {:.3} / {:.3} dB（容差 {:.2}）：{}",
            BASELINE_EDC50.0, BASELINE_EDC50.1, eb, ea, deb, dea, BASELINE_TOL,
            if deb <= BASELINE_TOL && dea <= BASELINE_TOL { "OK" } else { "FAIL" }
        );
        outln!("自检结论：{}", if ok { "PASS" } else { "FAIL" });
        selfcheck = json!({
            "enabled": true,
            "lane": 4,
            "spread_before": sb, "spread_after": sa,
            "edc50_before": eb, "edc50_after": ea,
            "expected": {
                "spread_before": BASELINE_SPREAD.0, "spread_after": BASELINE_SPREAD.1,
                "edc50_before": BASELINE_EDC50.0, "edc50_after": BASELINE_EDC50.1,
            },
            "tol": BASELINE_TOL,
            "delta": {"spread_before": dsb, "spread_after": dsa, "edc50_before": deb, "edc50_after": dea},
            "ok": ok,
        });
    }

    let mut plant_refs = Vec::new();
    for i in 0..LANE_PHYS.len() {
        let name = format!("plants/plant_{}.f64", i);
        plant_refs.push(report::file_ref(&vdir.join(&name), &name));
    }

    let mut cmdline = String::from("khaen-sound lab design");
    for a in rest {
        cmdline.push(' ');
        cmdline.push_str(a);
    }

    let v = json!({
        "schema": report::SCHEMA,
        "id": id,
        "algo": p.algo.as_str(),
        "status": status,
        "reject_reason": reject_reason,
        "note": note,
        "created": report::now_string(),
        "host": report::hostname(),
        "cmdline": cmdline,
        "params": p.to_json(),
        "plants": plant_refs,
        "coeffs": coeff_refs,
        "metrics": { "lanes": lanes, "selfcheck": selfcheck, "gain_budget": gain_budget },
        "verify": Value::Null,
    });
    report::write_metrics_json(&vdir, &v)?;
    report::write_version_json(&vdir, &v)?;
    io::write_text(vdir.join("report.md"), &report::report_md(&v))?;

    outln!();
    outln!("产物目录 {}", vdir.display());
    outln!(
        "  version.json / metrics.json / report.md / coeff/（{} 个）/ pred/（{} 个）/ plants/",
        v.get("coeffs")
            .and_then(|x| x.as_array())
            .map(|a| a.len())
            .unwrap_or(0),
        LANE_PHYS.len()
    );
    if !baseline {
        outln!("  （参数不是验收基线组合，没跑 lane 4 自检）");
    }
    Ok(if self_ok { 0 } else { 4 })
}

fn is_baseline(p: &LabParams) -> bool {
    p.algo == Algo::Linear
        && p.target == Target::Impulse
        && (p.lookahead_ms - 100.0).abs() < 1e-9
        && p.tail == 20480
        && (p.band_lo - 45.0).abs() < 1e-9
        && (p.band_hi - 230.0).abs() < 1e-9
        && (p.eval_lo - 50.0).abs() < 1e-9
        && (p.eval_hi - 200.0).abs() < 1e-9
        && p.nf == 1 << 16
        && p.seg == 1 << 15
}

// ---------------------------------------------------------------- 扫频

/// 对数扫频（ESS），峰值归一化到 1.0，两端 10 ms 半余弦淡入淡出。
pub fn make_sweep(fs: f64, f1: f64, f2: f64, dur_s: f64, fade_ms: f64) -> Vec<f64> {
    let n = (dur_s * fs).round().max(2.0) as usize;
    let k = (f2 / f1).ln() / dur_s;
    let mut x: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / fs;
            let ph = 2.0 * PI * f1 * ((k * t).exp() - 1.0) / k;
            ph.sin()
        })
        .collect();
    let f = ((fade_ms * 1e-3 * fs).round() as usize).min(n / 2);
    for i in 0..f {
        let w = 0.5 - 0.5 * (PI * i as f64 / f as f64).cos();
        x[i] *= w;
        x[n - 1 - i] *= w;
    }
    let pk = x.iter().fold(0.0f64, |a, v| a.max(v.abs())).max(1e-30);
    for v in x.iter_mut() {
        *v /= pk;
    }
    x
}

/// 一个多声道缓冲的峰值绝对值。
fn peak_abs(chans: &[Vec<f64>]) -> f64 {
    let mut mx = 0.0f64;
    for c in chans.iter() {
        for v in c.iter() {
            let a = v.abs();
            if a > mx {
                mx = a;
            }
        }
    }
    mx
}

/// 线性幅度 -> dB；0 或负值给 null（避免 JSON 里出现 -inf）。
fn db_value(v: f64) -> Value {
    if v > 0.0 {
        json!(20.0 * v.log10())
    } else {
        Value::Null
    }
}

/// 线性幅度 -> dB（f64 版）：账本内部比较用；0/负值夹到 1e-300，保证是有限数。
fn db_f64(v: f64) -> f64 {
    20.0 * v.max(1e-300).log10()
}

/// 单个声道（切片）的峰值绝对值。
fn peak_abs_slice(x: &[f64]) -> f64 {
    x.iter().fold(0.0f64, |a, v| a.max(v.abs()))
}

/// 按 `io::write_wav24_multi` 的 ±0.9999 夹断口径折算峰值。
///
/// 账本必须与 WAV 实测一致：按目标通道归一后抵消项会被一起抬起来，可能撞上 0 dBFS，
/// 那时 WAV 里真实存在的是夹断后的波形。
fn wav_ceiling(v: f64) -> f64 {
    v.min(SEQ_WAV_CEILING)
}

/// seq 激励的两种布局。
///
/// 为什么要有两种（2026-12-14，双布局对比）：逐目标通道归一 把每个 lane 文件按**目标通道**归一，目标通道的
/// 扫频确实到了 -24.5 dBFS；可同一文件里替它抵消的那四路信号比目标高 +27..+31 dB，整文件峰值
/// 需求 +2.5..+6.8 dBFS ⇒ WAV 被 io::write_wav24_multi 的 ±0.9999 夹断，khaen-sound play 的
/// -24 dBFS 峰值闸门也会拒绝。「目标电平」与「可播」在 cancel 布局下互斥。
///
/// plant 采集要的只是「第 k 只单独发声时麦克风听到什么」，根本不需要抵消通道 ⇒ **默认 solo**：
/// 文件峰值 = 目标峰值，可播且不夹断。cancel 布局保留给 allsum 类联调，必须显式 --cancel。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StimLayout {
    /// 每个 lane{k}.wav 只有 LANE_PHYS[k] 发目标信号，其余 21 个声道逐样本为 0。
    Solo,
    /// 逐目标通道归一 布局：目标通道 + 另外四路的抵消信号。
    Cancel,
}

impl StimLayout {
    fn as_str(self) -> &'static str {
        match self {
            StimLayout::Solo => "solo",
            StimLayout::Cancel => "cancel",
        }
    }

    fn is_solo(self) -> bool {
        matches!(self, StimLayout::Solo)
    }
}

/// --solo（默认）/ --cancel：两者互斥，都不给就是 solo。
fn parse_stim_layout(rest: &[String]) -> Result<StimLayout> {
    let solo = rest.iter().any(|a| a == "--solo");
    let cancel = rest.iter().any(|a| a == "--cancel");
    match (solo, cancel) {
        (true, true) => {
            bail!("--solo 与 --cancel 互斥：solo 只有目标通道发声，cancel 是目标 + 四路抵消")
        }
        (_, true) => Ok(StimLayout::Cancel),
        _ => Ok(StimLayout::Solo),
    }
}

/// 一个 seq 文件的缩放账本：**按目标通道归一**（2026-12-14 修）。
///
/// 为什么按目标通道、而不是整文件峰值：逐路标度改动 让五个文件共用同一个 g，取的是**整文件**最大
/// 峰值；可 seq 文件里最响的通常不是被测的那一路，而是替它抵消的另外四路。实测
/// （2026-12-14 真机，stim.json 的 scale 段）原始峰值 22.3..36.7，即抵消项比目标通道的扫频
/// 高 +27..+31 dB ⇒ g 被压到 -55.8 dBFS：**每个文件里目标 lane 自己的扫频只有 -55.8 dBFS**，
/// 而同一只喇叭在别的文件里当抵消通道时被 -25..-28 dBFS 驱动。目标激励比抵消激励低约 31 dB。
/// 真机后果：ch7 低音炮（Neumann KH 750 DSP，自动待机）收到这么弱的信号基本不出力，plant_4
/// 比旧集低约 33 dB（其中约 25 dB 是记账电平变化、约 8 dB 是这一路真的没出声）。
///
/// 现在的语义：`lane{k}.wav` 的 g_k 让**第 k 个通道（LANE_PHYS[k]）的测量段峰值**
/// 落在 target_dbfs（默认 -24.5）⇒ 五个文件的目标激励完全相同，plant 的驱动标度已知且一致。
/// 同一文件内所有声道乘同一个 g_k，所以通道之间的相对关系与未缩放信号逐点一致（抵消项跟着
/// 目标按原比例走——这是对的：抵消量本来就相对目标定义）。注意五个文件的 g_k **不必相同**：
/// 逐列解的目标通道是单位扫频（g_k 相同），联合解（joint）的对角线是 FIR，每个文件不同。
///
/// 代价必须记账、不许藏：抵消项的绝对电平跟着抬起来，当前系数集下文件峰值会超过 0 dBFS。
/// 所以账本同时记 required_peak_dbfs（夹断前）与 global_peak_dbfs（WAV 实测 = 夹断后），
/// clipped 标出是否撞上 io::write_wav24_multi 的 ±0.9999。
///
/// 两种布局共用本账本（2026-12-14，双布局对比）：solo 布局里整文件峰值就等于目标通道峰值
/// （raw_file_peak == raw_target_peak ⇒ cancel_over_target_db = 0、永不夹断）；只有 cancel 布局
/// 才会出现抵消项抬高整文件峰值。见 StimLayout。
#[derive(Clone, Debug, PartialEq)]
struct StimLaneScale {
    /// lane 序号（0..LANE_PHYS.len()）：目标通道是 LANE_PHYS[lane]
    lane: usize,
    /// 缩放前：目标通道（LANE_PHYS[lane]）测量段峰值（线性）
    raw_target_peak: f64,
    /// 缩放前：整文件（全部声道）峰值（线性）
    raw_file_peak: f64,
    /// 本文件的缩放系数 g_k = 目标线性幅度 / 目标通道原始峰值（目标全零时退化为 1）
    gain: f64,
    /// 缩放（含唤醒前导）后：目标通道测量段峰值（dBFS，按 WAV 夹断口径）
    target_peak_dbfs: f64,
    /// 缩放（含唤醒前导）后：整文件峰值（dBFS，按 WAV 夹断口径 = 与 WAV 实测一致）
    global_peak_dbfs: f64,
    /// 缩放后、夹断前的整文件峰值（dBFS）：> global_peak_dbfs 就说明文件真的被夹断了
    required_peak_dbfs: f64,
    /// 整文件峰值是否撞上 WAV 的 ±0.9999 夹断
    clipped: bool,
    /// 测量段在文件里的起点（秒）= 唤醒前导长度
    measure_offset_s: f64,
}

impl StimLaneScale {
    /// 从**未缩放**信号算出本文件的 g_k：只让目标通道的测量段峰值落在 target_dbfs，
    /// 不碰任何通道之间的相对关系（整文件乘同一个 g_k）。
    fn from_raw(
        lane: usize,
        target_dbfs: f64,
        chans: &[Vec<f64>],
        measure_offset_s: f64,
    ) -> StimLaneScale {
        let raw_target_peak = peak_abs_slice(&chans[LANE_PHYS[lane]]);
        let raw_file_peak = peak_abs(chans);
        let gain = if raw_target_peak > 0.0 {
            10f64.powf(target_dbfs / 20.0) / raw_target_peak
        } else {
            1.0
        };
        StimLaneScale {
            lane,
            raw_target_peak,
            raw_file_peak,
            gain,
            target_peak_dbfs: db_f64(wav_ceiling(raw_target_peak * gain)),
            global_peak_dbfs: db_f64(wav_ceiling(raw_file_peak * gain)),
            required_peak_dbfs: db_f64(raw_file_peak * gain),
            clipped: raw_file_peak * gain > SEQ_WAV_CEILING,
            measure_offset_s,
        }
    }

    /// 乘本文件的系数：整文件同一个 g_k，文件内相对关系一点不变。
    fn apply_to(&self, chans: &mut [Vec<f64>]) {
        for c in chans.iter_mut() {
            for v in c.iter_mut() {
                *v *= self.gain;
            }
        }
    }

    /// 缩放 + 前置唤醒前导之后，按**真正写盘的样本**重记峰值（含 24 bit 前的 ±0.9999 夹断）。
    ///
    /// 账本要与 WAV 实测一致，所以这里宁可重扫一遍缓冲，也不拿"应然值"。
    fn finish(mut self, chans: &[Vec<f64>], measure_offset: usize) -> StimLaneScale {
        let len = chans.first().map(|c| c.len()).unwrap_or(0);
        let seg = &chans[LANE_PHYS[self.lane]][measure_offset.min(len)..];
        self.target_peak_dbfs = db_f64(wav_ceiling(peak_abs_slice(seg)));
        let file_peak = peak_abs(chans);
        self.global_peak_dbfs = db_f64(wav_ceiling(file_peak));
        self.required_peak_dbfs = db_f64(file_peak);
        self.clipped = file_peak > SEQ_WAV_CEILING;
        self
    }

    fn gain_db(&self) -> f64 {
        20.0 * self.gain.max(1e-300).log10()
    }

    /// 本文件里"整文件峰值比目标通道峰值高多少 dB"= 抵消项相对目标通道的抬升。
    /// 当前系数集下就是它把文件峰值顶到 0 dBFS 以上。
    fn cancel_over_target_db(&self) -> f64 {
        db_f64(self.raw_file_peak) - db_f64(self.raw_target_peak)
    }

    /// 单个文件的账本行（stim.json 的 scale.files[k]）。
    fn to_json(&self, file: &str) -> Value {
        json!({
            "lane": self.lane,
            "phys": LANE_PHYS[self.lane],
            "file": file,
            "target_peak_dbfs": self.target_peak_dbfs,
            "global_peak_dbfs": self.global_peak_dbfs,
            "required_peak_dbfs": self.required_peak_dbfs,
            "clipped": self.clipped,
            "g_k": self.gain,
            "gain_db": self.gain_db(),
            "raw_target_peak": self.raw_target_peak,
            "raw_target_peak_dbfs": db_value(self.raw_target_peak),
            "raw_file_peak": self.raw_file_peak,
            "raw_file_peak_dbfs": db_value(self.raw_file_peak),
            "cancel_over_target_db": self.cancel_over_target_db(),
            "measure_offset_s": self.measure_offset_s,
        })
    }
}

/// 五个 seq 文件的缩放账本：每个文件自己的 g_k + 实测峰值。
///
/// to_json 写进 stim.json 的 scale 段：cmd_plant / 复核脚本据此还原每个文件真实的驱动电平
/// （目标通道 = target_peak_dbfs，整文件 = global_peak_dbfs），不许再"猜"。
#[derive(Clone, Debug, PartialEq)]
struct StimLedger {
    /// 目标峰值电平（dBFS）：每个文件目标通道的测量段峰值都落在这里
    target_dbfs: f64,
    /// 测量段在文件里的起点（秒）= 唤醒前导长度
    measure_offset_s: f64,
    /// 本次生成用的布局（solo / cancel）：决定文件峰值是否等于目标峰值
    layout: StimLayout,
    /// 每个文件一行（顺序与 lane 一致）
    files: Vec<StimLaneScale>,
}

impl StimLedger {
    /// 五个文件里最坏的"抵消项比目标通道高多少 dB"。
    fn worst_cancel_over_target_db(&self) -> f64 {
        self.files
            .iter()
            .map(StimLaneScale::cancel_over_target_db)
            .fold(f64::NEG_INFINITY, f64::max)
    }

    /// 任一文件撞上 WAV 夹断？
    fn any_clipped(&self) -> bool {
        self.files.iter().any(|f| f.clipped)
    }

    /// 最坏文件的夹断前峰值（dBFS）。
    fn worst_required_peak_db(&self) -> f64 {
        self.files
            .iter()
            .map(|f| f.required_peak_dbfs)
            .fold(f64::NEG_INFINITY, f64::max)
    }

    /// 不撞 WAV 夹断（±0.9999）的最高目标电平（dBFS）：再高就得夹断抵消项。
    fn max_target_without_clipping_db(&self) -> f64 {
        db_f64(SEQ_WAV_CEILING) - self.worst_cancel_over_target_db()
    }

    /// stim.json 的 scale 段。
    fn to_json(&self, files: &[String]) -> Value {
        let rows: Vec<Value> = self
            .files
            .iter()
            .enumerate()
            .map(|(k, f)| f.to_json(files.get(k).map(String::as_str).unwrap_or("")))
            .collect();
        // 两种布局的 note 必须说清「文件峰值为什么等于 / 不等于目标峰值」——这决定文件能不能播。
        let note = if self.layout.is_solo() {
            "layout=solo（默认，2026-12-14 双布局对比）：每个 lane{k}.wav 只有目标通道（phys = LANE_PHYS[k]）发声，其余 21 个声道逐样本为 0。于是文件峰值 = 目标通道测量段峰值 = target_peak_dbfs（默认 -24.5 dBFS）⇒ 不会被 khaen-sound play 的 -24 dBFS 峰值闸门拒绝，也不会撞 WAV 夹断。plant 采集要的只是「第 k 只单独发声时麦克风听到什么」，不需要抵消通道。"
        } else {
            "layout=cancel（--cancel，逐目标通道归一 布局）：每个 lane{k}.wav = 目标通道发目标信号 + 另外四路发扫频⊛c_{k,j} 抵消项。文件内所有声道乘同一个 g_k，使第 k 个通道（phys = LANE_PHYS[k]）的测量段峰值 = target_peak_dbfs（默认 -24.5 dBFS），而不是整文件峰值（旧实现 逐路标度改动 mode=common 按整文件峰值归一，抵消项比目标高 +27..+31 dB，把目标通道的激励压到 -55.8 dBFS，2026-12-14 真机 ch7 低音炮因此基本不出力）。代价：抵消项被同一个 g_k 一起抬起来，整文件峰值需求会超过 0 dBFS 并撞上 WAV 夹断——clipped=true 时本命令以退出码 5 报错，不再静默产出被夹断的激励文件。"
        };
        json!({
            "mode": "per_target_lane",
            "layout": self.layout.as_str(),
            "note": note,
            "target_peak_dbfs": self.target_dbfs,
            "measure_offset_s": self.measure_offset_s,
            "worst_cancel_over_target_db": self.worst_cancel_over_target_db(),
            "worst_required_peak_dbfs": self.worst_required_peak_db(),
            "max_target_without_clipping_dbfs": self.max_target_without_clipping_db(),
            "any_clipped": self.any_clipped(),
            "wav_ceiling": SEQ_WAV_CEILING,
            "files": rows,
        })
    }
}

/// seq 渲染的内存预算（字节）：五个文件全放内存的估算值超过它就改走两遍磁盘法。
///
/// 估算 = 5 文件 × 22 声道 × total 采样 × 8 B；默认参数（48 kHz / 6 s 扫频 / 25280 tap）
/// 约 279 MB，在预算内。超过预算时内存法不可靠（设备上还有别的进程），改用磁盘法。
const STIM_MEM_BUDGET_BYTES: usize = 400 * 1024 * 1024;

/// 一路要播的信号（未缩放）：None = 原始扫频；Some = 扫频 ⊛ 系数（抵消项 / 联合解的对角线）。
fn lane_signal(cell: Option<&(Vec<f64>, String)>, sweep: &[f64]) -> Vec<f64> {
    match cell {
        None => sweep.to_vec(),
        Some((c, _)) => {
            let n = next_pow2(sweep.len() + c.len());
            Fft::new(n).convolve(sweep, c, sweep.len() + c.len() - 1)
        }
    }
}

/// 渲染一个 **cancel** 布局文件的未缩放 22 声道信号：
/// 目标 lane 放 sweep，其余四路放 sweep ⊛ c_{k,j}（抵消项）。
fn render_seq_lane(
    row: &[Option<(Vec<f64>, String)>],
    sweep: &[f64],
    total: usize,
) -> Vec<Vec<f64>> {
    let mut chans = vec![vec![0.0f64; total]; N_CHANNELS];
    for (j, cell) in row.iter().enumerate() {
        let sig = lane_signal(cell.as_ref(), sweep);
        let ch = LANE_PHYS[j];
        for (t, val) in sig.iter().enumerate() {
            if t < total {
                chans[ch][t] += *val;
            }
        }
    }
    chans
}

/// 渲染一个 **solo** 布局文件的未缩放 22 声道信号：只有目标通道 LANE_PHYS[lane] 发声，
/// 其余 21 个声道恒为 0（不是「很小」——逐样本严格 0，24 bit 落盘后仍是 0）。
/// 目标通道的信号与 cancel 布局里同一路完全一样（逐列解 = 原始扫频；联合解 = 扫频 ⊛ 对角线），
/// 所以两种布局测出的 plant 可以直接对比。
fn render_solo_lane(
    target: Option<&(Vec<f64>, String)>,
    sweep: &[f64],
    total: usize,
    lane: usize,
) -> Vec<Vec<f64>> {
    let mut chans = vec![vec![0.0f64; total]; N_CHANNELS];
    let sig = lane_signal(target, sweep);
    let ch = LANE_PHYS[lane];
    for (t, val) in sig.iter().enumerate() {
        if t < total {
            chans[ch][t] += *val;
        }
    }
    chans
}

/// 唤醒前导的默认频率（Hz）：**100 Hz**（用户 2026-12-14 裁定，工作区 AGENTS.md §8.2）。
///
/// 为什么不是 45 Hz：2026-12-14 15:00 真机实测，45 Hz 前导把 lane4（ch7 = Neumann KH 750）
/// 的麦克风峰值推到 **90.5 dB SPL**，远超用户 80 dB 上限——低频效率高的低音炮在 45 Hz 最"响"。
/// 100 Hz 仍在 KH 750 自动待机的唤醒带内，且不必靠抬电平才听得见。
pub const WAKE_LEAD_FREQ_HZ: f64 = 100.0;
/// 唤醒前导相对**目标通道测量段峰值**的电平（dB，默认 **−47.4 dB** = 比测量段低 47.4 dB）。
///
/// 推导（工作区 AGENTS.md §8.1 口径 `SPL_peak ≈ 文件峰值dBFS + gain_db + 131.9`，与测量段同一 gain）：
///   * 测量段文件峰值 −24.5 dBFS ⇒ 单元增益下 107.4 dB SPL（= −24.5 + 131.9）；
///   * 前导要落在 **60 dB SPL** ⇒ 绝对电平 = 60 − 131.9 = **−71.9 dBFS**；
///   * 相对测量段 = −71.9 − (−24.5) = **−47.4 dB**。
///
/// 旧值 −30 dB（45 Hz 时代）作废：它把前导抬到 −54.5 dBFS（单元增益 76.4 dB SPL、真机实测 90.5），
/// 正是 2026-12-14 那次事故；用户裁定「不要比测量段更响」，所以本值必须为负。
pub const WAKE_LEAD_REL_DB: f64 = -47.4;
/// 唤醒前导的默认时长（秒）：6 s；`--wake-lead-s 0` 关闭。
///
/// 为什么默认开（2026-12-14 真机）：ch7 是 Neumann KH 750 DSP 低音炮，自动待机要 **>5 s 持续
/// 信号**才醒（用户 2026-12-14 裁定：时长 > 5 s，默认 6 s）。关掉就回到"文件 0 s 起即测量段"
/// 的旧布局；plant 按 stim.json 的 measure_offset_s 切段，两种布局都不会猜。
pub const WAKE_LEAD_DEFAULT_S: f64 = 6.0;
/// 链路常数（dB）：0 dBFS 文件峰值 ⇒ **131.9 dB SPL**（单元增益，标定不确定度 ±5 dB）。
///
/// 与 crates/sound-tool/src/cli.rs 的 `CHAIN_GAIN_DB = 131.9` 同一口径（工作区 AGENTS.md §8.1）。
/// 这里只用于账本里的**预测**（wake_lead.predicted_spl_db），不参与任何闸门：
/// 「预测 > 80 dB SPL 拒绝执行、退出码 6」的判定在 sound-tool。
pub const SPL_CHAIN_GAIN_DB: f64 = 131.9;
/// 唤醒前导时长上限（秒）：再长只是白占播放时长预算（gate 按连续时长/日配额审计）。
pub const WAKE_LEAD_MAX_S: f64 = 10.0;
/// `io::write_wav24_multi` 的采样夹断上限（±0.9999，见 io.rs）。
///
/// 账本里的峰值必须按这个口径记：按目标通道归一后抵消项会被一起抬起来，可能撞上 0 dBFS；
/// 那时写进 WAV 的真实波形就是夹断后的，stim.json 要与 WAV 实测一致，不能记"应然值"。
pub const SEQ_WAV_CEILING: f64 = 0.9999;

/// 唤醒前导：auto-standby 的低音炮需要先被叫醒，一段**持续 >5 s** 的弱正弦才有人应答。
///
/// 为什么（用户 2026-12-14 裁定，工作区 AGENTS.md §8.2）：唤醒信号 = **100 Hz、60 dB SPL**，
/// 时长 > 5 s（Neumann KH 750 自动待机要持续信号才醒），默认 6 s。与测量段同一 gain 下，
/// 60 dB SPL 对应文件峰值 −71.9 dBFS，即比测量段（−24.5 dBFS）低 47.4 dB（见 WAKE_LEAD_REL_DB）。
/// 2026-12-14 15:00 真机实测的旧口径（45 Hz、−30 dB、−54.5 dBFS）把 lane4 推到 **90.5 dB SPL**，
/// 是这次改口径的直接原因；前导**绝不许**成为文件里最响的部分。
/// 做法：每个 seq 文件开头放 dur_s 秒 freq_hz 正弦（默认 6 s / 100 Hz / 比**目标通道测量段峰值**
/// 低 47.4 dB），只送一个声道（solo 布局：该文件的目标通道；cancel 布局：ch7 低音炮）；
/// 其余声道在同一段时间补静音，保证文件长度与测量段起点一致。两端各 50 ms 淡入淡出。
/// 代价：文件长 dur_s 秒；plant 必须按 stim.json 的 measure_offset_s 切段（不靠猜），
/// khaen-sound measure 也会按它算「测量段预测声压」。
fn make_wake_lead(fs: f64, seconds: f64, level_dbfs: f64, freq_hz: f64) -> Vec<f64> {
    if seconds <= 0.0 {
        return Vec::new();
    }
    let n = (seconds * fs).round() as usize;
    let amp = 10f64.powf(level_dbfs / 20.0);
    let fade = ((0.05 * fs) as usize).min(n / 2);
    (0..n)
        .map(|i| {
            let t = i as f64 / fs;
            let mut g = 1.0;
            if fade > 0 && i < fade {
                g = i as f64 / fade as f64;
            } else if fade > 0 && i + fade > n {
                g = (n - i) as f64 / fade as f64;
            }
            g * amp * (2.0 * PI * freq_hz * t).sin()
        })
        .collect()
}

/// 把唤醒前导拼到每个 seq 文件开头（只送 wake_ch，其余声道补等长静音）。
fn prepend_wake(chans: &mut [Vec<f64>], wake: &[f64], wake_ch: usize) {
    if wake.is_empty() {
        return;
    }
    for (c, ch) in chans.iter_mut().enumerate() {
        let mut v = vec![0.0f64; wake.len()];
        if c == wake_ch {
            v.copy_from_slice(wake);
        }
        v.extend_from_slice(ch);
        *ch = v;
    }
}

/// 唤醒前导的参数（用户 2026-12-14 裁定：**100 Hz、60 dB SPL**、时长 >5 s；工作区 AGENTS.md §8.2）。
///
/// 三个数各有一个覆盖入口，非法值一律退出码 2（见 `parse_wake_lead`）：
///   * `dur_s`   ← `--wake-lead-s <秒>`（0 = 关；上限 `WAKE_LEAD_MAX_S`）
///   * `freq_hz` ← `--wake-lead-freq-hz <Hz>`（必须 0 < f < fs/2）
///   * `rel_db`  ← `--wake-lead-rel-db <dB>`（相对目标通道测量段峰值，必须 ≤ 0）
///
/// 为什么要有这个结构、而不是在 `cmd_stim_seq` 里散着算：前导的**绝对电平**与**预测声压**要同时
/// 出现在 stdout 摘要、stim.json 账本与单测里，三处必须同一个推导；散着算迟早漂。
#[derive(Clone, Copy, Debug, PartialEq)]
struct WakeLeadSpec {
    /// 时长（秒）；≤ 0 = 关闭（不写前导、`measure_offset_s` = 0）
    dur_s: f64,
    /// 频率（Hz）
    freq_hz: f64,
    /// 相对目标通道测量段峰值的电平（dB，负值 = 更轻；> 0 被拒——不许比测量段更响）
    rel_db: f64,
}

impl Default for WakeLeadSpec {
    /// 默认口径：6 s / 100 Hz / −47.4 dB（⇒ −71.9 dBFS ⇒ 预测 60.0 dB SPL @单元增益）。
    fn default() -> Self {
        Self {
            dur_s: WAKE_LEAD_DEFAULT_S,
            freq_hz: WAKE_LEAD_FREQ_HZ,
            rel_db: WAKE_LEAD_REL_DB,
        }
    }
}

impl WakeLeadSpec {
    /// 前导的**绝对**电平（dBFS）= 目标通道测量段的目标电平 + 相对值。
    ///
    /// 默认：−24.5 + (−47.4) = **−71.9 dBFS**。
    fn level_dbfs(&self, target_dbfs: f64) -> f64 {
        target_dbfs + self.rel_db
    }

    /// 前导的**预测**声压（dB SPL，单元增益、±5 dB）= 绝对电平 + 链路常数 131.9。
    ///
    /// 默认：−71.9 + 131.9 = **60.0 dB SPL**。这只是按单元增益的预测，**不是保证**：
    /// 单只实测偏差可达 +8…+20 dB（工作区 AGENTS.md §8.1），出声前必须先做短促试点核验。
    fn predicted_spl_db(&self, target_dbfs: f64) -> f64 {
        self.level_dbfs(target_dbfs) + SPL_CHAIN_GAIN_DB
    }

    /// 渲染前导波形（电平已经含在幅度里）。
    fn render(&self, fs: f64, target_dbfs: f64) -> Vec<f64> {
        make_wake_lead(fs, self.dur_s, self.level_dbfs(target_dbfs), self.freq_hz)
    }

    /// stim.json 的 `wake_lead` 段（只含前导自身的参数）。
    ///
    /// 文件布局字段（seconds / channel / on_target_lane / file_len / file_s）由调用方补——
    /// 只有它知道实际落盘的样本数与布局。**生成出去的是什么就记什么**，复核与预测都不必再猜。
    fn to_json(self, target_dbfs: f64) -> Value {
        json!({
            "freq_hz": self.freq_hz,
            "dur_s": self.dur_s,
            "rel_db": self.rel_db,
            // 前导绝对电平 = 目标通道测量段电平 + rel_db（默认 −24.5 − 47.4 = −71.9 dBFS）
            "level_dbfs": self.level_dbfs(target_dbfs),
            // 预测声压 = level_dbfs + 131.9（单元增益、±5 dB）。不是保证，出声前必须试点核验。
            "predicted_spl_db": self.predicted_spl_db(target_dbfs),
            "spl_basis": "level_dbfs + SPL_CHAIN_GAIN_DB(131.9)：0 dBFS ≈ 131.9 dB SPL @单元增益、±5 dB（工作区 AGENTS.md §8.1）",
        })
    }
}

/// 解析三个 `--wake-lead-*` 覆盖项（唤醒前导修订，用户 2026-12-14 裁定）。
///
/// 规则（同 播放增益账本 的 `parse_play_gain_db`：**不静默**）：
///   1. 参数没出现 ⇒ 默认值（6 s / 100 Hz / −47.4 dB）；
///   2. 出现但没有值（在末尾，或后面紧跟另一个 `--xxx`）⇒ Err ⇒ 退出码 2；
///   3. 值不是有限数（`abc` / `NaN` / `inf`）⇒ Err ⇒ 退出码 2；
///   4. `--wake-lead-s` 夹到 `[0, WAKE_LEAD_MAX_S]`：0 = 关，上限是"白占播放时长预算"，历史行为保留；
///   5. `--wake-lead-freq-hz` 必须落在 `(0, fs/2)`：Nyquist 以上发不出来；
///   6. `--wake-lead-rel-db` 必须 **≤ 0**：用户裁定「不要比测量段更响」。正值直接拒而不是夹到 0，
///      否则账本上的 rel_db 会是假的（写 −40 实际按 0 播，比报错难查得多）。
fn parse_wake_lead(rest: &[String], fs: f64) -> Result<WakeLeadSpec> {
    let mut spec = WakeLeadSpec::default();
    if let Some(s) = strict_f64_opt(rest, "--wake-lead-s")? {
        spec.dur_s = s.clamp(0.0, WAKE_LEAD_MAX_S);
    }
    if let Some(f) = strict_f64_opt(rest, "--wake-lead-freq-hz")? {
        if !(f > 0.0 && f < fs / 2.0) {
            bail!(
                "--wake-lead-freq-hz {f} 超出可发范围：必须 0 < f < fs/2（fs = {fs:.0} Hz ⇒ f < {:.0}）",
                fs / 2.0
            );
        }
        spec.freq_hz = f;
    }
    if let Some(r) = strict_f64_opt(rest, "--wake-lead-rel-db")? {
        if r > 0.0 {
            bail!(
                "--wake-lead-rel-db {r} 不能为正：用户 2026-12-14 裁定唤醒前导必须**比测量段轻**（默认 {WAKE_LEAD_REL_DB} dB = 60 dB SPL @单元增益）；前导比测量段更响就是 2026-12-14 那次 90.5 dB SPL 事故的成因"
            );
        }
        spec.rel_db = r;
    }
    Ok(spec)
}

/// 生成 nseg 个 seq 激励文件，返回（文件名列表，缩放账本）。
///
/// 关键语义 1：**每个文件按自己的目标通道归一**——g_k 只让 LANE_PHYS[k] 的测量段峰值落在
/// target_dbfs；整文件乘同一个 g_k，所以文件内各通道的相对关系与未缩放信号逐点一致。这正是
/// 2026-12-14 "目标通道激励比抵消通道低 30 dB" 的修法（见 StimLaneScale 的注释）。
///
/// 关键语义 2：**布局只管「谁在发声」**（见 StimLayout）。solo（默认）下每个文件只有目标通道，
/// 文件峰值 = 目标峰值 ⇒ 可播；cancel 下另有四路抵消，整文件峰值可能夹断（账本如实记 clipped，
/// cmd_stim_seq 据此以退出码 5 报错）。
///
/// 内存不足（估算 > mem_budget_bytes）时走两遍磁盘法：第一遍逐个渲染、记录目标通道/整文件
/// 原始峰值、把未缩放样本写成临时裸 f64；第二遍读回乘 g_k、前置唤醒前导、写 WAV、删临时文件。
fn render_seq_stim(
    stim_dir: &Path,
    fs: f64,
    level_dbfs: f64,
    sweep: &[f64],
    coeffs: &[Vec<Option<(Vec<f64>, String)>>],
    total: usize,
    mem_budget_bytes: usize,
    layout: StimLayout,
    wake: Option<&[f64]>,
) -> Result<(Vec<String>, StimLedger)> {
    let nseg = coeffs.len();
    // 测量段在文件里的起点：唤醒前导（前置）长度。账本与 plant 切段都用它，不靠猜。
    let measure_offset = wake.map(|w| w.len()).unwrap_or(0);
    let measure_offset_s = measure_offset as f64 / fs;
    let est_bytes = nseg
        .saturating_mul(N_CHANNELS)
        .saturating_mul(total)
        .saturating_mul(std::mem::size_of::<f64>());
    let mut paths = Vec::with_capacity(nseg);
    let mut scales: Vec<StimLaneScale> = Vec::with_capacity(nseg);
    let sub = LANE_PHYS[LANE_PHYS.len() - 1];
    // 唤醒前导送谁：solo 布局里每个文件只有目标通道，前导必须跟着目标通道走（否则会破坏
    // 「非目标通道逐样本 0」）；cancel 布局沿用 逐目标通道归一：只送 ch7 低音炮。
    let wake_ch = |lane: usize| {
        if layout.is_solo() {
            LANE_PHYS[lane]
        } else {
            sub
        }
    };
    // 渲染一个 lane 的未缩放信号：solo 只放目标通道，cancel 放整行（目标 + 四路抵消）。
    let render = |k: usize, row: &Vec<Option<(Vec<f64>, String)>>| -> Vec<Vec<f64>> {
        match layout {
            StimLayout::Solo => {
                render_solo_lane(row.get(k).and_then(|c| c.as_ref()), sweep, total, k)
            }
            StimLayout::Cancel => render_seq_lane(row, sweep, total),
        }
    };
    if est_bytes <= mem_budget_bytes {
        // 五个文件全在内存：约 nseg × 22 × total × 8 B。
        let mut files: Vec<Vec<Vec<f64>>> = Vec::with_capacity(nseg);
        for (k, row) in coeffs.iter().enumerate() {
            files.push(render(k, row));
        }
        // 先算全部 g_k（每个文件只归一自己的目标通道），再统一缩放/前置前导/写盘。
        let raw: Vec<StimLaneScale> = files
            .iter()
            .enumerate()
            .map(|(k, chans)| StimLaneScale::from_raw(k, level_dbfs, chans, measure_offset_s))
            .collect();
        for (k, chans) in files.iter_mut().enumerate() {
            raw[k].apply_to(chans);
            if let Some(w) = wake {
                prepend_wake(chans, w, wake_ch(k));
            }
            let name = format!("lane{k}.wav");
            io::write_wav24_multi(stim_dir.join(&name), chans, fs as u32)?;
            scales.push(raw[k].clone().finish(chans, measure_offset));
            paths.push(name);
        }
    } else {
        // 两遍磁盘法：第一遍内存里只有一个文件（+ 一个交错缓冲）。
        let mut raw: Vec<StimLaneScale> = Vec::with_capacity(nseg);
        let mut tmp: Vec<PathBuf> = Vec::with_capacity(nseg);
        for (k, row) in coeffs.iter().enumerate() {
            let chans = render(k, row);
            raw.push(StimLaneScale::from_raw(
                k,
                level_dbfs,
                &chans,
                measure_offset_s,
            ));
            let mut inter = Vec::with_capacity(N_CHANNELS * total);
            for c in &chans {
                inter.extend_from_slice(c);
            }
            let p = stim_dir.join(format!(".lane{k}.raw.f64"));
            io::write_f64(&p, &inter)?;
            tmp.push(p);
        }
        for (k, p) in tmp.iter().enumerate() {
            let inter = io::read_f64(p)?;
            if inter.len() != N_CHANNELS * total {
                bail!(
                    "临时文件 {} 有 {} 个 f64，应为 {}",
                    p.display(),
                    inter.len(),
                    N_CHANNELS * total
                );
            }
            let mut chans = vec![vec![0.0f64; total]; N_CHANNELS];
            for (c, ch) in chans.iter_mut().enumerate() {
                ch.copy_from_slice(&inter[c * total..(c + 1) * total]);
            }
            raw[k].apply_to(&mut chans);
            if let Some(w) = wake {
                prepend_wake(&mut chans, w, wake_ch(k));
            }
            let name = format!("lane{k}.wav");
            io::write_wav24_multi(stim_dir.join(&name), &chans, fs as u32)?;
            scales.push(raw[k].clone().finish(&chans, measure_offset));
            paths.push(name);
            let _ = std::fs::remove_file(p);
        }
    }
    Ok((
        paths,
        StimLedger {
            target_dbfs: level_dbfs,
            measure_offset_s,
            layout,
            files: scales,
        },
    ))
}

// ---------------------------------------------------------------- stim

fn cmd_stim(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", stim_usage());
        return Ok(0);
    }
    let mode = opt_str(rest, "--mode", "seq");
    match mode.as_str() {
        "seq" => cmd_stim_seq(data_dir, rest),
        "allsum" => cmd_stim_allsum(data_dir, rest),
        other => bail!("未知 --mode {:?}；可选: seq | allsum", other),
    }
}

/// seq 模式：5 段分列测试，产物是 5 个 22 声道 WAV。
///
/// 布局（2026-12-14，双布局对比）：默认 --solo，每个文件只有目标通道发声（其余四路逐样本 0），
/// 文件峰值 = 目标峰值，可播且不夹断；--cancel 是 逐目标通道归一 的「目标 + 四路抵消」，只用于 allsum 类
/// 联调，账本 clipped=true 时以退出码 5 报错（不再静默产出被夹断的文件）。
fn cmd_stim_seq(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let id = require_version(rest)?;
    let vdir = report::version_dir(data_dir, &id);
    let v = report::read_version_json(&vdir)?;
    let p = params_from_json(&v)?;
    let level = opt_f64(rest, "--level", DEFAULT_LEVEL_DBFS);
    let sweep_s = opt_f64(rest, "--sweep-s", SWEEP_S);
    // 唤醒前导（用户 2026-12-14 裁定，工作区 AGENTS.md §8.2）：**100 Hz、60 dB SPL**，
    // 与测量段同一 gain 下即比测量段低 47.4 dB；时长默认 6 s（KH 750 要 >5 s 持续信号才醒）。
    // 三个 --wake-lead-* 可覆盖，非法值退出码 2（不静默取默认）。
    // 打开后 stim.json 会写 measure_offset_s，plant 按它切段，不靠猜。
    let wake_spec = parse_wake_lead(rest, p.fs)?;
    // 布局：默认 solo（可播）；--cancel 才生成抵消通道。两者互斥。
    let layout = parse_stim_layout(rest)?;
    let nseg = LANE_PHYS.len();

    let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, sweep_s, 10.0);
    let stim_dir = vdir.join("stim");
    io::ensure_dir(&stim_dir)?;
    io::write_f64(stim_dir.join("sweep.f64"), &sweep)?;
    // 也放一份到 data_dir 根，方便 plant 在没有 --sweep 时找到
    let _ = io::write_f64(data_dir.join("sweep.f64"), &sweep);

    // 联合解（v3-joint-budget）的对角线也是 FIR（直通 + 修正），必须一起读；
    // 逐列解的对角线是隐含的单位脉冲（播放原扫频）。
    let joint = v.get("metrics").and_then(|m| m.get("joint")).is_some();
    // solo 布局只播目标通道：非对角线的抵消系数一条都不读（plant 不需要抵消通道，
    // 逐列解下连对角线都不需要）。cancel 布局沿用 逐目标通道归一：非对角线全读，联合解再读对角线。
    let mut coeffs: Vec<Vec<Option<(Vec<f64>, String)>>> = Vec::with_capacity(nseg);
    for k in 0..nseg {
        let mut row: Vec<Option<(Vec<f64>, String)>> = vec![None; nseg];
        for j in 0..nseg {
            let need = match layout {
                StimLayout::Solo => j == k && joint,
                StimLayout::Cancel => !(j == k && !joint),
            };
            if !need {
                continue;
            }
            let name = format!("coeff/c_{}_{}.f64", k, j);
            let path = vdir.join(&name);
            let c = io::read_f64(&path)
                .with_context(|| format!("读不到系数 {}（先跑 lab design）", path.display()))?;
            row[j] = Some((c, name));
        }
        coeffs.push(row);
    }

    let max_c = coeffs
        .iter()
        .flatten()
        .flatten()
        .map(|(c, _)| c.len())
        .max()
        .unwrap_or(0);
    let total = sweep.len() + max_c + 4096;
    let wake = wake_spec.render(p.fs, level);
    let wake_arg = if wake.is_empty() {
        None
    } else {
        Some(wake.as_slice())
    };
    // 每个文件按**自己的目标通道**归一（g_k），五个文件的目标激励因此完全相同——见
    // StimLaneScale 的注释；整文件乘同一个 g_k，文件内通道相对关系不变。
    let (paths, ledger) = render_seq_stim(
        &stim_dir,
        p.fs,
        level,
        &sweep,
        &coeffs,
        total,
        STIM_MEM_BUDGET_BYTES,
        layout,
        wake_arg,
    )?;
    // 顺便把 sweep 峰值、参数与缩放账本写进 stim.json
    let stim_meta = json!({
        "schema": "khaen-sound-lab/stim/v1",
        "version": v.get("id"),
        "fs": p.fs,
        "channels": N_CHANNELS,
        "bits": 24,
        "level_dbfs": level,
        // 本次生成的布局（solo = 默认，只有目标通道；cancel = 逐目标通道归一 的目标 + 四路抵消）。
        "layout": layout.as_str(),
        // 每个文件自己的 g_k + 实测峰值（目标通道/整文件）+ 测量段起点：plant 侧/复核脚本
        // 据此还原真实驱动电平，不再靠猜。scale.layout 与这里同值。
        "scale": ledger.to_json(&paths),
        "sweep_band": [SWEEP_BAND.0, SWEEP_BAND.1],
        "sweep_s": sweep_s,
        "sweep_len": sweep.len(),
        "seq_offsets_s": SEQ_OFFSETS,
        "segment_len": total,
        "segment_s": total as f64 / p.fs,
        // 测量段在**文件里**的起点（秒）：唤醒前导长度。plant 按这个切段，不靠猜。
        "measure_offset_s": ledger.measure_offset_s,
        // 唤醒前导账本（唤醒前导修订）：freq_hz / dur_s / rel_db / level_dbfs（绝对 dBFS）/ predicted_spl_db
        // 全部落盘——生成出去的是什么就记什么，复核与预测都不必再从 --level 反推。
        "wake_lead": if wake.is_empty() { Value::Null } else {
            let mut m = wake_spec.to_json(level);
            let o = m.as_object_mut().expect("WakeLeadSpec::to_json 必须是对象");
            // seconds = dur_s 的旧键（逐目标通道归一 起就有），保留给已有读者；
            // 若 dur_s·fs 不是整数，落盘的真实时长以这里/measure_offset_s 为准。
            o.insert("seconds".into(), json!(ledger.measure_offset_s));
            // solo：前导跟着每个文件的目标通道走（channel 固定不了，记 null + on_target_lane）；
            // cancel：逐目标通道归一 只送 ch7 低音炮。
            o.insert("channel".into(), if layout.is_solo() { Value::Null } else { json!(LANE_PHYS[LANE_PHYS.len() - 1]) });
            o.insert("on_target_lane".into(), json!(layout.is_solo()));
            o.insert("file_len".into(), json!(wake.len() + total));
            o.insert("file_s".into(), json!((wake.len() + total) as f64 / p.fs));
            m
        },
        "lanes": (0..nseg).map(|k| json!({
            "lane": k, "phys": LANE_PHYS[k],
            "file": format!("stim/lane{}.wav", k),
            "sha256": io::file_ref(&stim_dir.join(format!("lane{}.wav", k))).1,
            "len": io::file_ref(&stim_dir.join(format!("lane{}.wav", k))).0,
        })).collect::<Vec<_>>(),
        "sweep_sha256": io::file_ref(&stim_dir.join("sweep.f64")).1,
        "mode": if joint { "joint_matrix_5x5" } else { "per_column" },
        "coeff_per_lane": if joint { nseg } else { nseg - 1 },
    });
    io::write_text(
        stim_dir.join("stim.json"),
        &serde_json::to_string_pretty(&stim_meta)?,
    )?;

    outln!(
        "lab stim 版本 {}（{} 声道 / 24 bit / {:.0} Hz）",
        id,
        N_CHANNELS,
        p.fs
    );
    outln!(
        "  扫频 {:.0}-{:.0} Hz，{:.2} s（{} 采样），反卷积带 {:.0}-{:.0} Hz",
        SWEEP_BAND.0,
        SWEEP_BAND.1,
        sweep_s,
        sweep.len(),
        DECONV_BAND.0,
        DECONV_BAND.1
    );
    outln!(
        "  每段 {:.2} s；目标通道测量段峰值 {:.1} dBFS（按目标通道归一{}）",
        total as f64 / p.fs,
        level,
        if layout.is_solo() {
            "；solo ⇒ 整文件峰值 = 该值"
        } else {
            "；cancel ⇒ 另有四路抵消"
        }
    );
    outln!(
        "  布局：{}（{}）",
        layout.as_str(),
        if layout.is_solo() {
            "默认：每文件只有目标通道发声，文件峰值 = 目标峰值，可播、不夹断"
        } else {
            "--cancel：逐目标通道归一 的目标 + 四路抵消，仅供 allsum 类联调"
        }
    );
    if wake.is_empty() {
        outln!(
            "  唤醒前导：无（--wake-lead-s 0）。ch{} 低音炮自动待机时可能叫不醒——用户口径是 {:.0} Hz / {:.0} s / {:.0} dB SPL（工作区 AGENTS.md §8.2）",
            LANE_PHYS[LANE_PHYS.len() - 1],
            WAKE_LEAD_FREQ_HZ,
            WAKE_LEAD_DEFAULT_S,
            WakeLeadSpec::default().predicted_spl_db(DEFAULT_LEVEL_DBFS)
        );
    } else {
        let who = if layout.is_solo() {
            "每个文件的目标通道（solo 布局）".to_string()
        } else {
            format!("ch{}（cancel 布局）", LANE_PHYS[LANE_PHYS.len() - 1])
        };
        // 2026-12-14 用户裁定口径：100 Hz / 60 dB SPL（默认值下就是 −71.9 dBFS）。
        outln!(
            "  唤醒前导 {} Hz {:.1} s → {:.1} dBFS（预测 {:.1} dB SPL @单元增益；比测量段低 {:.1} dB）送{}；测量段自文件内 {:.2} s 起（stim.json 的 measure_offset_s）",
            wake_spec.freq_hz,
            ledger.measure_offset_s,
            wake_spec.level_dbfs(level),
            wake_spec.predicted_spl_db(level),
            -wake_spec.rel_db,
            who,
            ledger.measure_offset_s
        );
    }
    outln!(
        "  缩放：每个文件按自己的目标通道归一（g_k 见 stim.json 的 scale 段），五个文件的目标激励都是 {:.1} dBFS",
        level
    );
    outln!();
    outln!("已生成 {} 个激励文件（不出声，只是文件）：", paths.len());
    for (k, name) in paths.iter().enumerate() {
        let f = &ledger.files[k];
        outln!(
            "  lane {} ch{}  ->  {}",
            k,
            LANE_PHYS[k],
            stim_dir.join(name).display()
        );
        outln!(
            "      目标通道 {:+.1} dBFS / 整文件 {:+.1} dBFS（夹断前 {:+.1}）/ g_k = {:.6}（{:+.1} dB）{}",
            f.target_peak_dbfs,
            f.global_peak_dbfs,
            f.required_peak_dbfs,
            f.gain,
            f.gain_db(),
            if f.clipped { "  ⚠ 已夹断" } else { "" }
        );
    }
    if ledger.any_clipped() {
        // 夹断不是「提示」是「失败」（2026-12-14，双布局对比）：被夹断的 WAV 会失真、khaen-sound play
        // 也会拒，把它当成功返回等于把问题藏到测量结果里。账本已经写盘（便于诊断），退出码 5。
        let clipped = ledger.files.iter().filter(|f| f.clipped).count();
        outln!();
        outln!(
            "  ⚠ {clipped}/{} 个文件的整文件峰值超过 WAV 的 ±{:.4} 夹断（最坏需 {:+.1} dBFS）：抵消项被抬到目标通道之上 {:.1} dB。",
            ledger.files.len(),
            SEQ_WAV_CEILING,
            ledger.worst_required_peak_db(),
            ledger.worst_cancel_over_target_db()
        );
        outln!(
            "     WAV 里被夹断的抵消波形会失真，khaen-sound play 的 {:.0} dBFS 上限也会拒绝这些文件。",
            PLAY_PEAK_CAP_DBFS
        );
        outln!(
            "     要不夹断：用默认 --solo（只有目标通道，文件峰值 = 目标峰值），或目标电平 ≤ {:.1} dBFS，或重新设计抵消系数。",
            ledger.max_target_without_clipping_db()
        );
        eprintln!();
        eprintln!(
            "FAIL  {} 个 seq 文件的整文件峰值超过 WAV 的 ±{:.4} 夹断（最坏需 {:+.1} dBFS / WAV 实测 {:+.1} dBFS）：",
            clipped,
            SEQ_WAV_CEILING,
            ledger.worst_required_peak_db(),
            ledger.files.iter().map(|f| f.global_peak_dbfs).fold(f64::NEG_INFINITY, f64::max)
        );
        eprintln!(
            "      这些 WAV 已被夹断，不能当测量激励用（账本已写 stim.json，layout = {}）。用默认 --solo 重生成。",
            layout.as_str()
        );
        return Ok(5);
    }
    outln!();
    outln!("播放用：khaen-sound play <上面的 WAV>（会先过 gate：时段 / 连续时长 / 日配额 / 审计）");
    Ok(0)
}

// ---------------------------------------------------------------- stim: allsum 模式
//
// 五路同播总响应测试（2026-12-11 真机发现的"结构性不可实现"就出在这里）：
//   五只喇叭同时播放同一段 40–240 Hz 带通扫频，
//   支援开时第 j 只放 δ + Σ_{i≠j} c_{i→j}（同时替另外四路抵消），支援关时五只都放原始扫频。
// 逐列独立设计的 c_{i→j} 是"第 i 列单独发声、其余四只抵消"时解出来的；
// 五路同播时每只喇叭要同时承担四列抵消量，于是**每只的峰值需求**可能超过 0 dBFS，
// 也就是数字域根本放不下——文件只能压低出声级，A/B 两边压的量还不一样。
// 所以这里把"峰值需求 / 是否撞顶 / 被压低多少 dB"作为**主产物**打印并写进 version.json，
// 而不是默默生成一个不能用的 WAV。

/// 唤醒前导时长（秒）：0–6 s。
pub const ALLSUM_LEAD_S: f64 = 6.0;
/// 测量段前的静音（秒）：6–9 s。
pub const ALLSUM_GAP_S: f64 = 3.0;
/// 测量段起点（秒）。
pub const ALLSUM_START_S: f64 = ALLSUM_LEAD_S + ALLSUM_GAP_S;
/// allsum 的扫频时长（秒）：留出滤波器尾巴后总长仍压在 15 s 内。
pub const ALLSUM_SWEEP_S: f64 = 5.0;
/// 播放带（Hz）：40–240 带通（与参考实现 run_mkallsum 同口径）。
pub const ALLSUM_BAND: (f64, f64) = (40.0, 240.0);
/// 播放带的 FIR 长度（与参考实现同口径）。
pub const ALLSUM_FIR_TAPS: usize = 8193;
/// 预测麦克风峰值对齐目标（dBFS）：两版必须用同一判据。
pub const ALLSUM_TARGET_PRED_DBFS: f64 = -28.0;
/// 声卡输出的固定增益（dB）：数字 -14 dBFS 就等于输出满刻度 0 dBFS。
pub const ALLSUM_OUTPUT_GAIN_DB: f64 = 14.0;
/// 数字峰值上限（dBFS）：声卡输出有 +14 dB 增益，超过就是削顶。
pub const ALLSUM_DIGITAL_LIMIT_DBFS: f64 = -14.0;
/// 唤醒前导电平：相对测量段峰值 -30 dB。
pub const ALLSUM_LEAD_LEVEL_DB: f64 = -30.0;
/// 文件总时长上限（秒）。
pub const ALLSUM_MAX_TOTAL_S: f64 = 15.0;
/// 单次连续发身上限（秒）：与 gate::MAX_CONTINUOUS_S 同值，这里只做生成期自检。
pub const ALLSUM_MAX_CONTINUOUS_S: f64 = 10.0;
/// khaen-sound play 自身的电平上限（gate 里编译死的 MAX_PEAK_DBFS）。生成期只做提示，不代替判定。
pub const PLAY_PEAK_CAP_DBFS: f64 = -24.0;

/// allsum 的生成参数。
#[derive(Clone, Debug)]
pub struct AllSumParams {
    pub fs: f64,
    pub support: bool,
    pub target_pred_dbfs: f64,
    pub digital_limit_dbfs: f64,
    pub lead_s: f64,
    pub gap_s: f64,
    pub lead_level_db: f64,
    pub lead_f0: f64,
    pub lead_f1: f64,
    /// 每只播放通道的固定增益（dB），对应测量时的刻度差；缺省全 0。
    pub calib_db: Vec<f64>,
}

impl Default for AllSumParams {
    fn default() -> Self {
        AllSumParams {
            fs: 48000.0,
            support: true,
            target_pred_dbfs: ALLSUM_TARGET_PRED_DBFS,
            digital_limit_dbfs: ALLSUM_DIGITAL_LIMIT_DBFS,
            lead_s: ALLSUM_LEAD_S,
            gap_s: ALLSUM_GAP_S,
            lead_level_db: ALLSUM_LEAD_LEVEL_DB,
            lead_f0: 50.0,
            lead_f1: 100.0,
            calib_db: vec![0.0; LANE_PHYS.len()],
        }
    }
}

/// allsum 的生成报告（峰值需求 / 撞顶 / 声级与时间预算）。
#[derive(Clone, Debug)]
pub struct AllSumReport {
    pub support: bool,
    /// 每只喇叭信号自身峰值（dB，未含对齐增益）
    pub lane_signal_peak_db: Vec<f64>,
    /// 每只喇叭的峰值需求（数字 dBFS）：对齐到目标预测声级时该通道必须达到的数字峰值
    pub lane_peak_demand_db: Vec<f64>,
    /// 每只喇叭的峰值需求（声卡输出口径 dBFS = 数字 + 14 dB）：> 0 就是物理上放不下
    pub lane_peak_demand_out_db: Vec<f64>,
    pub max_peak_demand_db: f64,
    pub max_peak_demand_out_db: f64,
    /// 是否撞顶（最大峰值需求超过数字上限）
    pub clipped: bool,
    /// 为防削顶整体压低了多少 dB（= 声级被压低的量）
    pub clamp_reduction_db: f64,
    pub target_pred_mic_db: f64,
    pub achieved_pred_mic_db: f64,
    pub digital_peak_dbfs: f64,
    pub digital_limit_dbfs: f64,
    pub segment_s: f64,
    pub total_s: f64,
    pub continuous_s: f64,
    pub start_s: f64,
    pub lane_order: Vec<usize>,
    /// 与「支援关」同判据相比多要的峰值（dB，输出口径）——多路同播的结构成本。
    pub support_peak_cost_db: Option<f64>,
}

impl AllSumReport {
    /// 与声级预算的余量：达标时为正，撞顶压低时为负。
    pub fn level_margin_db(&self) -> f64 {
        self.achieved_pred_mic_db - self.target_pred_mic_db
    }
    /// 时间预算余量（总长 / 单次连续）。
    pub fn total_margin_s(&self) -> f64 {
        ALLSUM_MAX_TOTAL_S - self.total_s
    }
    pub fn continuous_margin_s(&self) -> f64 {
        ALLSUM_MAX_CONTINUOUS_S - self.continuous_s
    }
    fn lane_user(&self, j: usize) -> usize {
        self.lane_order.get(j).copied().unwrap_or(j)
    }
    pub fn to_json(&self) -> Value {
        json!({
            "support": if self.support { "on" } else { "off" },
            "align_criterion": "predicted_mic_peak",
            "target_pred_mic_db": self.target_pred_mic_db,
            "achieved_pred_mic_db": self.achieved_pred_mic_db,
            "lane_signal_peak_db": self.lane_signal_peak_db,
            "lane_peak_demand_db": self.lane_peak_demand_db,
            "lane_peak_demand_out_db": self.lane_peak_demand_out_db,
            "output_gain_db": ALLSUM_OUTPUT_GAIN_DB,
            "lane_phys": LANE_PHYS,
            "max_peak_demand_db": self.max_peak_demand_db,
            "max_peak_demand_out_db": self.max_peak_demand_out_db,
            "any_lane_over_0dbfs_out": self
                .lane_peak_demand_out_db
                .iter()
                .any(|d| *d > 0.0),
            "clipped": self.clipped,
            "clamp_reduction_db": self.clamp_reduction_db,
            "digital_peak_dbfs": self.digital_peak_dbfs,
            "digital_limit_dbfs": self.digital_limit_dbfs,
            // 物理上放不下的判据：声卡输出口径的峰值需求 > 0 dBFS
            "unrealizable": self.max_peak_demand_out_db > 0.0,
            "layout": {
                "lead_s": ALLSUM_LEAD_S,
                "gap_s": ALLSUM_GAP_S,
                "start_s": self.start_s,
                "segment_s": self.segment_s,
                "total_s": self.total_s,
                "continuous_s": self.continuous_s,
            },
            "support_peak_cost_db": self.support_peak_cost_db,
            "budget": {
                "level": {
                    "target_pred_mic_db": self.target_pred_mic_db,
                    "achieved_pred_mic_db": self.achieved_pred_mic_db,
                    "margin_db": self.level_margin_db(),
                },
                "time": {
                    "total_s": self.total_s,
                    "total_limit_s": ALLSUM_MAX_TOTAL_S,
                    "total_margin_s": self.total_margin_s(),
                    "continuous_s": self.continuous_s,
                    "continuous_limit_s": ALLSUM_MAX_CONTINUOUS_S,
                    "continuous_margin_s": self.continuous_margin_s(),
                },
            },
        })
    }
}

fn dbfs(x: f64) -> f64 {
    20.0 * x.max(1e-300).log10()
}

/// 唤醒前导：50–100 Hz 对数扫频，淡入 2 s / 淡出 0.5 s，峰值归一到 1。
fn lead_sweep(fs: f64, dur_s: f64, f0: f64, f1: f64, fade_in_s: f64, fade_out_s: f64) -> Vec<f64> {
    let n = ((dur_s * fs).round() as usize).max(2);
    let kk = (f1 / f0).ln() / dur_s;
    let mut x: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / fs;
            (2.0 * PI * f0 * ((kk * t).exp() - 1.0) / kk).sin()
        })
        .collect();
    let nfi = ((fade_in_s * fs).round() as usize).min(n / 2);
    let nfo = ((fade_out_s * fs).round() as usize).min(n / 2);
    for i in 0..nfi {
        x[i] *= 0.5 - 0.5 * (PI * i as f64 / nfi as f64).cos();
    }
    for i in 0..nfo {
        let idx = n - 1 - i;
        x[idx] *= 0.5 - 0.5 * (PI * i as f64 / nfo as f64).cos();
    }
    let pk = x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    if pk > 0.0 {
        for v in x.iter_mut() {
            *v /= pk;
        }
    }
    x
}

/// 从每只喇叭的信号（不含 plant）生成 22 声道 allsum 激励，并给出峰值需求报告。
///
/// sigs[j] = 第 j 只（= LANE_PHYS[j] 通道）要播的信号，单位驱动；
/// plants[j] = 该通道到麦克风的 plant；
/// 电平判据：预测麦克风峰值对齐到 target_pred_dbfs（两版同一判据）；
/// 若任一路的峰值需求超过 digital_limit_dbfs，整体压低并把压低量写进报告。
pub fn plan_allsum(
    sigs: &[Vec<f64>],
    plants: &[Vec<f64>],
    p: &AllSumParams,
) -> Result<(Vec<Vec<f64>>, AllSumReport)> {
    let n = LANE_PHYS.len();
    if sigs.len() != n || plants.len() != n {
        bail!(
            "allsum 需要 {} 路信号与 plant（收到 {} / {}）",
            n,
            sigs.len(),
            plants.len()
        );
    }
    let gain = |j: usize| 10f64.powf(p.calib_db.get(j).copied().unwrap_or(0.0) / 20.0);
    let segmax = sigs.iter().map(|s| s.len()).max().unwrap_or(0);
    if segmax == 0 {
        bail!("信号为空，无法生成 allsum 激励");
    }

    // 1) 预测麦克风：每路信号与对应 plant 卷积后求和，取最大
    let plen = plants.iter().map(|h| h.len()).max().unwrap_or(0);
    let mut acc = vec![0.0f64; segmax + plen];
    for (j, sig) in sigs.iter().enumerate() {
        let s: Vec<f64> = sig.iter().map(|v| v * gain(j)).collect();
        let nfft = next_pow2(s.len() + plants[j].len());
        let y = Fft::new(nfft).convolve(&s, &plants[j], s.len() + plants[j].len() - 1);
        for (t, v) in y.iter().enumerate() {
            if t < acc.len() {
                acc[t] += v;
            }
        }
    }
    let pred = acc.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    if pred <= 0.0 {
        bail!("预测麦克风信号全零：plant 或系数为空");
    }

    // 2) 对齐到目标的公共增益（两版同一判据）
    let k_align = 10f64.powf(p.target_pred_dbfs / 20.0) / pred;

    // 3) 每只喇叭的峰值需求
    let mut lane_sig_peak_db = Vec::with_capacity(n);
    let mut lane_peak_demand_db = Vec::with_capacity(n);
    for (j, sig) in sigs.iter().enumerate() {
        let pk = sig.iter().fold(0.0f64, |a, v| a.max(v.abs())) * gain(j);
        lane_sig_peak_db.push(dbfs(pk));
        lane_peak_demand_db.push(dbfs(pk * k_align));
    }
    let max_peak_demand_db = lane_peak_demand_db
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    // 声卡输出有 +14 dB 固定增益：数字 -14 dBFS 已经是输出满刻度
    let lane_peak_demand_out_db: Vec<f64> = lane_peak_demand_db
        .iter()
        .map(|d| d + ALLSUM_OUTPUT_GAIN_DB)
        .collect();
    let max_peak_demand_out_db = max_peak_demand_db + ALLSUM_OUTPUT_GAIN_DB;

    // 4) 撞顶判定：超过数字上限就整体压低（公共增益不破坏设计关系，但降声级）
    let over = (max_peak_demand_db - p.digital_limit_dbfs).max(0.0);
    let clipped = over > 1e-9;
    let k = k_align * 10f64.powf(-over / 20.0);
    let achieved_pred_mic_db = p.target_pred_dbfs - over;

    // 5) 拼 22 声道：唤醒前导 -> 静音 -> 测量段
    let lead_n = (p.lead_s * p.fs).round() as usize;
    let gap_n = (p.gap_s * p.fs).round() as usize;
    let start = lead_n + gap_n;
    let total = start + segmax;
    let mut chans = vec![vec![0.0f64; total]; N_CHANNELS];

    let mut meas_peak = 0.0f64;
    for (j, sig) in sigs.iter().enumerate() {
        let g = gain(j) * k;
        for v in sig.iter() {
            if (v * g).abs() > meas_peak {
                meas_peak = (v * g).abs();
            }
        }
    }
    let lead_amp = meas_peak * 10f64.powf(p.lead_level_db / 20.0);
    let max_gain = (0..n).map(gain).fold(0.0f64, f64::max).max(1e-300);
    let pre = lead_sweep(p.fs, p.lead_s, p.lead_f0, p.lead_f1, 2.0, 0.5);
    for j in 0..n {
        let ch = LANE_PHYS[j];
        let g_lead = lead_amp * gain(j) / max_gain;
        for (t, v) in pre.iter().enumerate() {
            if t < total {
                chans[ch][t] += v * g_lead;
            }
        }
        let g_sig = gain(j) * k;
        for (t, v) in sigs[j].iter().enumerate() {
            if start + t < total {
                chans[ch][start + t] += v * g_sig;
            }
        }
    }

    let digital_peak = chans
        .iter()
        .flat_map(|c| c.iter())
        .fold(0.0f64, |a, v| a.max(v.abs()));

    let rep = AllSumReport {
        support: p.support,
        lane_signal_peak_db: lane_sig_peak_db,
        lane_peak_demand_db,
        lane_peak_demand_out_db,
        max_peak_demand_db,
        max_peak_demand_out_db,
        clipped,
        clamp_reduction_db: over,
        target_pred_mic_db: p.target_pred_dbfs,
        achieved_pred_mic_db,
        digital_peak_dbfs: dbfs(digital_peak),
        digital_limit_dbfs: p.digital_limit_dbfs,
        segment_s: segmax as f64 / p.fs,
        total_s: total as f64 / p.fs,
        continuous_s: (lead_n.max(segmax)) as f64 / p.fs,
        start_s: start as f64 / p.fs,
        lane_order: LANE_PHYS.to_vec(),
        support_peak_cost_db: None,
    };
    Ok((chans, rep))
}

fn print_allsum_report(rep: &AllSumReport) {
    outln!();
    outln!(
        "{:<5} {:>4} {:>14} {:>16} {:>18}",
        "路",
        "ch",
        "信号峰值dB",
        "峰值需求dBFS",
        "等效输出dBFS"
    );
    for (j, (sp, dm)) in rep
        .lane_signal_peak_db
        .iter()
        .zip(rep.lane_peak_demand_db.iter())
        .enumerate()
    {
        outln!(
            "{:<5} {:>4} {:>14.1} {:>16.1} {:>18.1}",
            j,
            rep.lane_user(j),
            sp,
            dm,
            rep.lane_peak_demand_out_db[j]
        );
    }
    outln!(
        "      （峰值需求dBFS = 数字域峰值；等效输出dBFS = 数字 + {:.0} dB 声卡增益，> 0 就是物理上放不下）",
        ALLSUM_OUTPUT_GAIN_DB
    );
    outln!();
    outln!(
        "预测麦克风峰值：目标 {:.1} dBFS（判据：各路信号与 plant 卷积后求和取最大）",
        rep.target_pred_mic_db
    );
    outln!(
        "数字峰值上限 {:.1} dBFS（声卡输出 +14 dB 增益，超过就会削顶）",
        rep.digital_limit_dbfs
    );
    if rep.clipped {
        outln!(
            "⚠ 撞顶：最大峰值需求 {:+.1} dBFS 超过上限 {:+.1} dBFS → 整体压低 {:.1} dB",
            rep.max_peak_demand_db,
            rep.digital_limit_dbfs,
            rep.clamp_reduction_db
        );
        outln!(
            "   实得预测麦克风峰值 {:.1} dBFS（比目标低 {:.1} dB，声级被压低的就是这个数）",
            rep.achieved_pred_mic_db,
            rep.clamp_reduction_db
        );
        if rep.max_peak_demand_out_db > 0.0 {
            outln!(
                "   绝对声级不可达：峰值需求 {:+.1} dBFS（输出口径）> 0 dBFS，即每只喇叭都要超过满刻度 {:+.1} dB",
                rep.max_peak_demand_out_db, rep.max_peak_demand_out_db
            );
        }
        if let Some(cost) = rep.support_peak_cost_db {
            if cost > 0.0 {
                outln!(
                    "   结构性问题：多路同播比「支援关」多要 {:.1} dB 峰值——逐列独立设计（每列只按自己那一路解）\n   在五路同播时不可实现；这不是文件大小问题，是设计方法本身不成立",
                    cost
                );
            }
        }
    } else {
        outln!(
            "未撞顶：最大峰值需求 {:+.1} dBFS，数字峰值 {:.1} dBFS",
            rep.max_peak_demand_db,
            rep.digital_peak_dbfs
        );
    }
    outln!(
        "预算余量：声级 {:+.1} dB（负=被压低）；总长 {:.2}/{:.0} s（余 {:.2} s）；单次连续 {:.2}/{:.0} s（余 {:.2} s）",
        rep.level_margin_db(),
        rep.total_s,
        ALLSUM_MAX_TOTAL_S,
        rep.total_margin_s(),
        rep.continuous_s,
        ALLSUM_MAX_CONTINUOUS_S,
        rep.continuous_margin_s()
    );
}

fn stim_usage() -> String {
    [
        "khaen-sound lab stim —— 生成激励 WAV（只写文件，绝不出声）",
        "",
        "用法:",
        "  khaen-sound lab stim --mode seq --version <id> [--solo | --cancel]",
        "      一路一文件，输出 stim/lane0..4.wav（22ch/24bit/48k），每文件按目标通道归一：",
        "      lane{k}.wav 里 ch=LANE_PHYS[k] 的测量段峰值 = --level（默认 -24.5 dBFS）。",
        "      --solo（默认）：只有目标通道发声，其余四路逐样本 0 ⇒ 文件峰值 = 目标峰值，可播、",
        "              不会被 play 的 -24 dBFS 峰值闸门拒绝、不会夹断。plant 采集用这个。",
        "      --cancel：逐目标通道归一 布局（目标 + 其余四路抵消），抵消项比目标高 27..31 dB，整文件峰值会",
        "              超过 0 dBFS 而夹断；仅供 allsum 类联调，账本 clipped=true 时退出码 5。",
        "      可选: --level <dBFS> 目标通道测量段峰值（默认 -24.5）  --sweep-s <秒>（默认 6）",
        "            --wake-lead-s <秒>（唤醒前导，默认 6；0=关。打开后文件内 measure_offset_s 起才是测量段）",
        "            --wake-lead-freq-hz <Hz>（默认 100）  --wake-lead-rel-db <dB>（相对目标通道测量段峰值，",
        "                    默认 -47.4 = 同一 gain 下 60 dB SPL @单元增益；必须 ≤0，不许比测量段更响）",
        "            前导只送一个声道（solo 送该文件的目标通道，cancel 只送 ch7 低音炮）；账本写 stim.json 的",
        "            wake_lead 段（freq_hz / dur_s / rel_db / level_dbfs / predicted_spl_db）。非法值退出码 2。",
        "            口径来源：用户 2026-12-14 裁定「100 Hz、60 dB SPL、时长 >5 s」（工作区 AGENTS.md §8.2）。",
        "",
        "  khaen-sound lab stim --mode allsum --support <on|off> --version <id>",
        "      五路同播总响应测试：五只同时播同一段 40–240 Hz 带通扫频",
        "        --support on  : 第 j 只 = 扫频 + Σ_{i≠j} c_{i→j} ⊛ 扫频（同时替另外四路抵消）",
        "        --support off : 五只都播原始扫频",
        "      结构：0–6 s 唤醒前导（50–100 Hz，测量段 -30 dB）→ 6–9 s 静音 → 9 s 起播放",
        "      可选: --sweep-s <秒>（默认 5.0，保证总长 ≤15 s）",
        "            --target-pred-dbfs <dB>（预测麦克风峰值对齐目标，默认 -28）",
        "            --digital-limit-dbfs <dB>（数字峰值上限，默认 -14，对应声卡 +14 dB 增益）",
        "            --calib <文件>（5 个 f64 = 每路固定增益 dB，缺省全 0）",
        "            --data-dir <DIR>",
        "",
        "产物: <data-dir>/<id>/stim/（WAV + stim.json + allsum*.json）",
        "      allsum 的峰值需求 / 撞顶 / 压低量 / 预算余量同时写进 version.json 的 allsum 段",
        "",
        "边界: lab 不出声；要出声必须走 khaen-sound play 的 gate（时段/连续时长/日配额/审计）。",
    ]
    .join("\n")
}

pub(crate) fn load_allsum_plants(vdir: &Path) -> Result<Vec<Vec<f64>>> {
    let mut plants = Vec::with_capacity(LANE_PHYS.len());
    for j in 0..LANE_PHYS.len() {
        // 两种目录布局都认：<dir>/plants/plant_j.f64（版本目录）与 <dir>/plant_j.f64（裸 plant 目录）。
        let p = if vdir.join(format!("plants/plant_{}.f64", j)).exists() {
            vdir.join(format!("plants/plant_{}.f64", j))
        } else {
            vdir.join(format!("plant_{}.f64", j))
        };
        plants.push(io::read_f64(&p).with_context(|| {
            format!(
                "读不到 {}（先跑 lab design，它会把 plant 复制进版本目录）",
                p.display()
            )
        })?);
    }
    Ok(plants)
}

/// 支援开时第 j 只的等效滤波：δ + Σ_{i≠j} c_{i→j}（c 取自逐列独立设计）。
fn support_filter(coeffs: &[Vec<Option<Vec<f64>>>], j: usize) -> Result<Vec<f64>> {
    let mut len = 1usize;
    for (i, row) in coeffs.iter().enumerate() {
        if i == j {
            continue;
        }
        if let Some(c) = &row[j] {
            len = len.max(c.len());
        }
    }
    let mut acc = vec![0.0f64; len];
    acc[0] = 1.0;
    for (i, row) in coeffs.iter().enumerate() {
        if i == j {
            continue;
        }
        let Some(c) = &row[j] else {
            bail!("缺系数 c_{}_{}（支援开需要全部 20 条）", i, j);
        };
        for (t, v) in c.iter().enumerate() {
            acc[t] += *v;
        }
    }
    Ok(acc)
}

fn cmd_stim_allsum(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let id = require_version(rest)?;
    let support = match opt_str(rest, "--support", "on").as_str() {
        "on" | "1" | "true" | "yes" => true,
        "off" | "0" | "false" | "no" => false,
        other => bail!("--support 只能是 on | off（收到 {:?}）", other),
    };
    let vdir = report::version_dir(data_dir, &id);
    let mut v = report::read_version_json(&vdir)?;
    let p = params_from_json(&v)?;
    let sweep_s = opt_f64(rest, "--sweep-s", ALLSUM_SWEEP_S);
    let mut ap = AllSumParams {
        fs: p.fs,
        support,
        target_pred_dbfs: opt_f64(rest, "--target-pred-dbfs", ALLSUM_TARGET_PRED_DBFS),
        digital_limit_dbfs: opt_f64(rest, "--digital-limit-dbfs", ALLSUM_DIGITAL_LIMIT_DBFS),
        ..Default::default()
    };
    let mut calib_ref = Value::Null;
    if let Some(cpath) = opt(rest, "--calib") {
        let cp = io::resolve(cpath);
        let c = io::read_f64(&cp).with_context(|| format!("读不到 calib {}", cp.display()))?;
        if c.len() < LANE_PHYS.len() {
            bail!(
                "calib 需要 {} 个值，{} 只有 {}",
                LANE_PHYS.len(),
                cp.display(),
                c.len()
            );
        }
        ap.calib_db = c[..LANE_PHYS.len()].to_vec();
        calib_ref = json!({
            "path": cp.display().to_string(),
            "sha256": io::file_ref(&cp).1,
            "db": ap.calib_db,
        });
    }

    // 播放扫频：40–1100 对数扫频 -> 40–240 带通（与参考实现 run_mkallsum 同口径）
    let raw = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, sweep_s, 10.0);
    let sweep = bandpass(&raw, ALLSUM_BAND.0, ALLSUM_BAND.1, ALLSUM_FIR_TAPS, p.fs);

    // 逐列独立设计的 20 条系数
    let nseg = LANE_PHYS.len();
    let mut coeffs: Vec<Vec<Option<Vec<f64>>>> = Vec::with_capacity(nseg);
    for i in 0..nseg {
        let mut row = Vec::with_capacity(nseg);
        for j in 0..nseg {
            if i == j {
                row.push(None);
                continue;
            }
            let path = vdir.join(format!("coeff/c_{}_{}.f64", i, j));
            row.push(Some(io::read_f64(&path).with_context(|| {
                format!("读不到系数 {}（先跑 lab design）", path.display())
            })?));
        }
        coeffs.push(row);
    }

    // 每只的播放信号
    let mut sigs: Vec<Vec<f64>> = Vec::with_capacity(nseg);
    for j in 0..nseg {
        if !support {
            sigs.push(sweep.clone());
            continue;
        }
        let acc = support_filter(&coeffs, j)?;
        let nfft = next_pow2(sweep.len() + acc.len());
        sigs.push(Fft::new(nfft).convolve(&sweep, &acc, sweep.len() + acc.len() - 1));
    }

    let plants = load_allsum_plants(&vdir)?;
    let (chans, mut rep) = plan_allsum(&sigs, &plants, &ap)?;

    // 支援开时顺带算一遍「支援关」的同判据基线，量化多路同播的结构成本
    if support {
        let sigs_off: Vec<Vec<f64>> = (0..nseg).map(|_| sweep.clone()).collect();
        let mut ap_off = ap.clone();
        ap_off.support = false;
        if let Ok((_, rep_off)) = plan_allsum(&sigs_off, &plants, &ap_off) {
            rep.support_peak_cost_db =
                Some(rep.max_peak_demand_out_db - rep_off.max_peak_demand_out_db);
        }
    }

    if rep.total_s > ALLSUM_MAX_TOTAL_S + 1e-9 {
        bail!(
            "总时长 {:.2} s 超过 {:.0} s 上限，请减小 --sweep-s",
            rep.total_s,
            ALLSUM_MAX_TOTAL_S
        );
    }
    if rep.continuous_s > ALLSUM_MAX_CONTINUOUS_S + 1e-9 {
        bail!(
            "单次连续发声 {:.2} s 超过 {:.0} s 上限",
            rep.continuous_s,
            ALLSUM_MAX_CONTINUOUS_S
        );
    }

    let stim_dir = vdir.join("stim");
    io::ensure_dir(&stim_dir)?;
    io::write_f64(stim_dir.join("sweep_allsum.f64"), &sweep)?;
    let name = format!("allsum_support_{}.wav", if support { "on" } else { "off" });
    let wav_path = stim_dir.join(&name);
    io::write_wav24_multi(&wav_path, &chans, p.fs as u32)?;

    outln!(
        "lab stim --mode allsum 版本 {}（support={}）",
        id,
        if support { "on" } else { "off" }
    );
    outln!(
        "  扫频 {:.0}–{:.0} Hz 带通（FIR {}），{:.2} s；五只同播同一段扫频",
        ALLSUM_BAND.0,
        ALLSUM_BAND.1,
        ALLSUM_FIR_TAPS,
        sweep_s
    );
    outln!(
        "  结构：0–{:.0} s 唤醒前导（{:.0}–{:.0} Hz，测量段 {:.0} dB）→ {:.0}–{:.0} s 静音 → {:.0} s 起播放测量段",
        ALLSUM_LEAD_S,
        ap.lead_f0,
        ap.lead_f1,
        ap.lead_level_db,
        ALLSUM_LEAD_S,
        ALLSUM_START_S,
        ALLSUM_START_S
    );
    print_allsum_report(&rep);
    outln!();
    outln!(
        "  已写 {}（{:.2} s，{} 声道 / 24 bit / {:.0} Hz）",
        wav_path.display(),
        rep.total_s,
        N_CHANNELS,
        p.fs
    );
    outln!(
        "  播放前记得过 gate：khaen-sound play {}",
        wav_path.display()
    );
    if rep.digital_peak_dbfs > PLAY_PEAK_CAP_DBFS {
        outln!(
            "  ⚠ 注意：本文件数字峰值 {:.1} dBFS 高于 khaen-sound play 的 {:.0} dBFS 电平上限，\n    play 会直接拒绝（gate 里的 MAX_PEAK_DBFS）。要能播就得用 --digital-limit-dbfs {:.0} 重新生成，\n    或由 lead 决定这条上限是否适用于 allsum 测试。",
            rep.digital_peak_dbfs, PLAY_PEAK_CAP_DBFS, PLAY_PEAK_CAP_DBFS
        );
    }

    // ---- 写进 version.json ----
    let entry = {
        let mut e = rep.to_json();
        e["wav"] = json!({
            "name": format!("stim/{}", name),
            "len": io::file_ref(&wav_path).0,
            "sha256": io::file_ref(&wav_path).1,
        });
        e["sweep"] = json!({
            "name": "stim/sweep_allsum.f64",
            "band_hz": [ALLSUM_BAND.0, ALLSUM_BAND.1],
            "fir_taps": ALLSUM_FIR_TAPS,
            "sweep_s": sweep_s,
            "sha256": io::file_ref(&stim_dir.join("sweep_allsum.f64")).1,
        });
        e["calib"] = calib_ref;
        e["created"] = json!(report::now_string());
        e
    };
    let key = if support { "on" } else { "off" };
    if !v.get("allsum").map(|x| x.is_object()).unwrap_or(false) {
        v["allsum"] = json!({});
    }
    v["allsum"][key] = entry.clone();
    let _ = io::write_text(
        stim_dir.join(format!("allsum_{}.json", key)),
        &serde_json::to_string_pretty(&entry)?,
    );
    report::write_version_json(&vdir, &v)?;
    io::write_text(vdir.join("report.md"), &report::report_md(&v))?;
    outln!("  已记入 {}", vdir.join("version.json").display());
    Ok(if rep.clipped { 5 } else { 0 })
}

// ---------------------------------------------------------------- plant

fn params_from_json(v: &Value) -> Result<LabParams> {
    let pj = v.get("params").context("version.json 里没有 params")?;
    let mut p = LabParams::default();
    let f = |k: &str, d: f64| pj.get(k).and_then(|x| x.as_f64()).unwrap_or(d);
    let u = |k: &str, d: usize| {
        pj.get(k)
            .and_then(|x| x.as_u64())
            .map(|x| x as usize)
            .unwrap_or(d)
    };
    p.fs = f("fs", p.fs);
    p.nf = u("nf", p.nf);
    p.seg = u("seg", p.seg);
    p.pre_ms = f("pre_ms", p.pre_ms);
    p.band_lo = f("band_lo", p.band_lo);
    p.band_hi = f("band_hi", p.band_hi);
    p.ramp_lo = f("ramp_lo", p.ramp_lo);
    p.ramp_hi = f("ramp_hi", p.ramp_hi);
    p.eval_lo = f("eval_lo", p.eval_lo);
    p.eval_hi = f("eval_hi", p.eval_hi);
    p.lambda = f("lambda", p.lambda);
    p.lookahead_ms = f("lookahead_ms", p.lookahead_ms);
    p.tail = u("tail", p.tail);
    if let Some(a) = pj.get("target").and_then(|x| x.as_str()) {
        p.target = Target::parse(a)?;
    }
    if let Some(a) = v.get("algo").and_then(|x| x.as_str()) {
        p.algo = Algo::parse(a)?;
    }
    Ok(p)
}

struct Measured {
    segs: Vec<Vec<f64>>,
    base: usize,
    first_peak: usize,
    onsets: Vec<usize>,
    levels_db: Vec<f64>,
    ir_len: usize,
    mic_peak_db: f64,
}

/// 一份录音分析出来的「共同时基 + 带通 IR」。
///
/// 为什么单独拆出来（2026-12-14）：逐路标度改动 之后 seq 是**一路一个文件、每文件只含 0 s 起一段**，
/// 而 plant 原来只认「一份录音里 5 段分列」。拆成"分析录音 → 切段"两步后，多段布局与单路
/// 布局共用同一套反卷积/时基口径，不会出现两套数值行为。
struct RecIr {
    /// 反卷积 + 带通后的 IR；长度是 FFT 长度（≥ 2^19 → 21.8 s），**不是**录音长度。
    hb: Vec<f64>,
    /// 真实录音长度（采样）：切段是否落在录音里只能看它——见 check_segments_fit。
    rec_len: usize,
    /// 共同时基 = 第一段直达声峰值 - pre
    base: usize,
    first_peak: usize,
    ir_len: usize,
    mic_peak_db: f64,
}

/// 录音样本 -> 反卷积 -> 带通 -> 找共同时基（anchor_s 起 3 s 内的最强峰）。
fn analyse_samples(
    mic: &[f64],
    sweep: &[f64],
    fs: f64,
    anchor_s: f64,
    deconv_band: (f64, f64),
    plant_band: (f64, f64),
    fir_taps: usize,
    pre: usize,
) -> Result<RecIr> {
    if mic.is_empty() || sweep.is_empty() {
        bail!("录音或扫频为空");
    }
    // NOTE(drive-scale): 这里的 plant 是相对**参考 sweep 的峰值**反卷积出来的。
    // lab stim 现在让**每个 seq 文件按自己的目标通道归一**（cmd_stim_seq 的 StimLaneScale，
    // 账本写在 stim.json 的 "scale" 段：g_k / target_peak_dbfs / global_peak_dbfs）：
    // 每个文件里被测的那一路（LANE_PHYS[k]）的测量段峰值都等于目标电平，于是 plant_0..4 是
    // **同一驱动标度**、可以互相比较/直接进设计。
    // 2026-12-12 之前是逐文件按**整文件峰值**归一（每个文件一个 g_k 且没落盘），那批 plant 带
    // 未知逐路标度（实测 lane4/ch7 比 plant 强 +10.8 dB、其余四路 -2.7..-4.7 dB，见
    // HANDOFF/20261212-gap-7db/SCALE-CORRECTED.md），必须用新 stim 重测；
    // 历史 plant 不可逆，**不要**在这里按猜测系数重标定。
    let h = deconvolve(mic, sweep, fs, deconv_band);
    let hb = bandpass(&h, plant_band.0, plant_band.1, fir_taps, fs);

    let w0 = (anchor_s * fs) as usize;
    let w1 = (w0 + (3.0 * fs) as usize).min(hb.len());
    let mut first = w0.min(hb.len().saturating_sub(1));
    let mut pv = 0.0f64;
    for i in w0..w1 {
        if hb[i].abs() > pv {
            pv = hb[i].abs();
            first = i;
        }
    }
    let base = first.saturating_sub(pre);
    let mic_pk = mic.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    Ok(RecIr {
        hb,
        rec_len: mic.len(),
        base,
        first_peak: first,
        ir_len: h.len(),
        mic_peak_db: 20.0 * mic_pk.max(1e-300).log10(),
    })
}

/// 读录音文件 + analyse_samples。
fn analyse_recording(
    rec: &Path,
    sweep: &[f64],
    p: &LabParams,
    anchor_s: f64,
    deconv_band: (f64, f64),
    plant_band: (f64, f64),
    fir_taps: usize,
    pre: usize,
) -> Result<RecIr> {
    let mic = io::read_audio(rec).with_context(|| format!("读录音 {}", rec.display()))?;
    analyse_samples(
        &mic,
        sweep,
        p.fs,
        anchor_s,
        deconv_band,
        plant_band,
        fir_taps,
        pre,
    )
}

/// 从共同时基切一段：起点 = base + off_s·fs，长度 seg（超出 hb 的部分补零）。
fn cut_segment(hb: &[f64], base: usize, off_s: f64, seg: usize, fs: f64) -> Vec<f64> {
    let off = (off_s * fs) as usize + base;
    let mut out = vec![0.0f64; seg];
    let take = seg.min(hb.len().saturating_sub(off));
    if take > 0 {
        out[..take].copy_from_slice(&hb[off..off + take]);
    }
    out
}

/// 段电平（dBFS，均方根）：与 lowlab measure 的 seg 电平同口径。
fn seg_level_db(seg: &[f64]) -> f64 {
    let e: f64 = seg.iter().map(|v| v * v).sum();
    20.0 * ((e / seg.len().max(1) as f64).sqrt() + 1e-300).log10()
}

/// 每段都必须完整落在**真实录音**内，否则切出来的是 FFT 零填充尾巴。
///
/// 为什么必须查（2026-12-14 故障）：hb 的长度是 FFT 长度（≥ 2^19 → 21.8 s），远长于录音；
/// 只按 hb 切，超出录音的偏移不会报错，而是静默切出全零/尾巴，产出 −126 dB / 全零 plant，
/// 直到设计/预测全错才被发现。这里宁可失败也不给假数据。
fn check_segments_fit(
    offsets: &[f64],
    base: usize,
    seg: usize,
    rec_len: usize,
    fs: f64,
) -> Result<()> {
    for (k, off_s) in offsets.iter().enumerate() {
        let off = ((off_s * fs) as usize).saturating_add(base);
        if off.saturating_add(seg) > rec_len {
            bail!(
                "第 {} 段（偏移 {:.2} s + 基准 {:.3} s + 段长 {:.2} s）超出录音（只有 {:.2} s）：切出来只能是零填充尾巴。\n                   --offsets {:?} 是「一份录音里 5 段分列」的旧 seq 布局；逐路标度改动 之后 seq 是**一路一个文件**\n                   （每个文件只含 0 s 起的一段），那种录音请加 --single-lane <lane>（0..{}）。",
                k,
                off_s,
                base as f64 / fs,
                seg as f64 / fs,
                rec_len as f64 / fs,
                offsets,
                LANE_PHYS.len() - 1
            );
        }
    }
    Ok(())
}

/// 段电平的散布（dB）：返回（最弱 lane、最强 lane、散布）。用于提示布局可能不符。
fn level_spread_db(levels: &[f64]) -> Option<(usize, usize, f64)> {
    if levels.len() < 2 {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = 0usize;
    for (i, v) in levels.iter().enumerate() {
        if *v < levels[lo] {
            lo = i;
        }
        if *v > levels[hi] {
            hi = i;
        }
    }
    Some((lo, hi, levels[hi] - levels[lo]))
}

/// 录音 -> 反卷积 -> 带通 -> 共同时基切 5 段（与 lowlab flow::measure 同一口径）。
fn measure_segs(
    rec: &Path,
    sweep: &[f64],
    p: &LabParams,
    offsets: &[f64],
    deconv_band: (f64, f64),
    plant_band: (f64, f64),
    fir_taps: usize,
    pre: usize,
) -> Result<Measured> {
    if offsets.is_empty() {
        bail!("offsets 为空（至少要一段）");
    }
    let ir = analyse_recording(
        rec,
        sweep,
        p,
        offsets[0],
        deconv_band,
        plant_band,
        fir_taps,
        pre,
    )?;
    // 先验证录音真的装得下这些段，再切——否则会静默产出全零 plant。
    check_segments_fit(offsets, ir.base, p.seg, ir.rec_len, p.fs)?;
    let mut segs = Vec::with_capacity(offsets.len());
    let mut onsets = Vec::new();
    let mut levels = Vec::new();
    for off_s in offsets {
        let seg = cut_segment(&ir.hb, ir.base, *off_s, p.seg, p.fs);
        levels.push(seg_level_db(&seg));
        onsets.push(crate::dsp::onset(&seg));
        segs.push(seg);
    }
    Ok(Measured {
        segs,
        base: ir.base,
        first_peak: ir.first_peak,
        onsets,
        levels_db: levels,
        ir_len: ir.ir_len,
        mic_peak_db: ir.mic_peak_db,
    })
}

/// 一路一文件布局切出来的一段。
struct OneLane {
    seg: Vec<f64>,
    base: usize,
    first_peak: usize,
    ir_len: usize,
    mic_peak_db: f64,
    onset: usize,
    level_db: f64,
}

/// 一路一文件（逐路标度改动 之后）布局：录音只含一段测量段 + 可能存在的唤醒前导。
fn measure_one_lane(
    rec: &Path,
    sweep: &[f64],
    p: &LabParams,
    measure_offset_s: f64,
    deconv_band: (f64, f64),
    plant_band: (f64, f64),
    fir_taps: usize,
    pre: usize,
) -> Result<OneLane> {
    // 测量段在录音里从 measure_offset_s 起（唤醒前导之后）。时基锚点仍在测量段里
    // 找（窗口 [offset, offset+3 s] 内的最强峰 = 直达声），再切 base 起的一段。
    let anchor = measure_offset_s.max(0.0);
    let ir = analyse_recording(
        rec,
        sweep,
        p,
        anchor,
        deconv_band,
        plant_band,
        fir_taps,
        pre,
    )?;
    check_segments_fit(&[0.0], ir.base, p.seg, ir.rec_len, p.fs)?;
    let seg = cut_segment(&ir.hb, ir.base, 0.0, p.seg, p.fs);
    Ok(OneLane {
        onset: crate::dsp::onset(&seg),
        level_db: seg_level_db(&seg),
        seg,
        base: ir.base,
        first_peak: ir.first_peak,
        ir_len: ir.ir_len,
        mic_peak_db: ir.mic_peak_db,
    })
}

fn parse_offsets(rest: &[String]) -> Vec<f64> {
    match opt(rest, "--offsets") {
        None => SEQ_OFFSETS.to_vec(),
        Some(s) => {
            let v: Vec<f64> = s
                .split(',')
                .filter_map(|x| x.trim().parse::<f64>().ok())
                .collect();
            if v.len() == LANE_PHYS.len() {
                v
            } else {
                SEQ_OFFSETS.to_vec()
            }
        }
    }
}

/// --single-lane 的取值：0..4 的整数（越界就报清楚，而不是静默回退到旧布局）。
fn parse_single_lane(s: &str) -> Result<usize> {
    let t = s.trim();
    let Ok(k) = t.parse::<usize>() else {
        bail!(
            "--single-lane 需要 lane 序号（0..{} 的整数），收到 {:?}",
            LANE_PHYS.len() - 1,
            s
        );
    };
    if k >= LANE_PHYS.len() {
        bail!(
            "--single-lane {} 越界：lane 只有 0..{}（物理 ch {:?}）",
            k,
            LANE_PHYS.len() - 1,
            LANE_PHYS
        );
    }
    Ok(k)
}

/// 扫频指纹（与 stim.json 的 sweep_sha256 同口径：对 f64 小端字节做 sha256）。
fn sweep_sha256(sweep: &[f64]) -> String {
    io::sha256_hex(
        &sweep
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<u8>>(),
    )
}

fn plant_usage() -> String {
    [
        "khaen-sound lab plant —— 从已有录音反卷积出被控对象（plant），只解析、不出声",
        "",
        "两种录音布局：",
        "  1) 一路一文件（逐路标度改动 之后 lab stim --mode seq 的布局，推荐）",
        "     每个文件只含一段：目标 lane 的扫频自 0 s 起。每路跑一次，写进同一个 --tag 目录：",
        "       khaen-sound lab plant --wav lane0.wav --tag mimo5 --single-lane 0",
        "       … 5 次之后该目录里 plant_0..4.f64 齐了，可直接 lab design --plants <dir>",
        "  2) 一份录音里 5 段分列（旧布局，默认）",
        "       khaen-sound lab plant --wav rec.wav --tag old --offsets 0,6.5,13,19.5,26",
        "     每段起点 = offsets[k] + 共同时基；录音必须真的装得下 5 段，否则报错而不是静默切零",
        "",
        "测量段起点: 给了 --version 时自动读该版本 stim.json 的 measure_offset_s（唤醒前导长度），",
        "           也可用 --measure-offset-s <秒> 直接指定；没账本按 0（2026-12-14 那次录音的布局）",
        "",
        "播放增益: [--play-gain-db <dB>]（默认 0.0，负值 = 衰减）。**必须与 measure 时用的 --gain-db 一致**。",
        "           反卷积不除驱动电平，真实驱动电平 = target_peak_dbfs + play_gain_db；声压闸门 的声压闸门",
        "           （预测 > 80 dB SPL 拒绝、退出码 6）之后，−24.5 dBFS 的 stim 文件在 --gain-db 0 下会被拒，",
        "           所以真实 plant 采集一律带负增益（现场用的 −37 ⇒ plant_scale.drive_dbfs ≈ −61.5）。",
        "           本参数只**记账**，不改 plant 的数值：写进 measure.json 的 plant_scale.play_gain_db /",
        "           plant_scale.drive_dbfs，以及每条 lanes[].play_gain_db（同一录音里的多 lane 同一值，但",
        "           一路一文件布局是 5 次独立运行，**不假设**五路相同）。不给 = 0.0（旧脚本行为）。",
        "           非法值（\"abc\" / NaN / inf / 该参数后面没有值）⇒ 退出码 2，不静默当 0——把 −37 dB 的",
        "           采集记成 0 dB 会让归一看起来做过了、实际差 37 dB，比不记账更难发现。",
        "",
        "绝对标度: 反卷积只除掉扫频形状、**不除驱动电平** ⇒ plant ∝ 当次激励电平。measure.json 的",
        "           stim.target_peak_dbfs / stim.play_gain_db / stim.measure_offset_s 记当次采集的激励账本",
        "           （target 来自 --version 的 stim.json 的 scale 段，play 增益来自 --play-gain-db）。",
        "           跨会话比幅度前必须归一：",
        "           plant_norm = plant × 10^(−(target_peak_dbfs + play_gain_db − REF)/20)",
        "                        = plant × 10^(−(drive_dbfs − REF)/20)（REF 任取，建议 −24.5；drive_dbfs 也落盘）",
        "           旧 stim 的 g_k 未落盘 ⇒ 不可比。账本不在手边时用 --target-peak-dbfs <dBFS> 显式给出（不猜）。",
        "",
        "用法:",
        "  khaen-sound lab plant --wav <录音> --tag <目录名> [--single-lane <0..4>]",
        "                         [--sweep <sweep.f64> | --version <id>] [--offsets a,b,c,d,e]",
        "                         [--measure-offset-s <秒>] [--target-peak-dbfs <dBFS>]",
        "                         [--play-gain-db <dB>]",
        "",
        "共同参数: --data-dir <DIR>（默认 /var/lib/khaen-sound/lab，或环境变量 KHAEN_SOUND_LAB）",
        "产物: <data-dir>/plants/<tag>/plant_<lane>.f64 + measure.json（含 stim / plant_scale 账本）",
        "边界: 只解析已有录音，不出声、不打开任何音频设备。",
    ]
    .join("\n")
}

/// 解析 `--play-gain-db <dB>`：当次采集时播放端实际用的增益（负值 = 衰减）。
///
/// 存在理由（2026-12-14，声压闸门/播放增益账本 的缺口）：声压闸门 的声压闸门（预测 > 80 dB SPL 即拒绝、退出码 6）
/// 让**任何真实 plant 采集都必须带负增益**——−24.5 dBFS 的 stim 文件在 `--gain-db 0` 下预测
/// 107.4 dB SPL，必被拒。而 `dsp::deconvolve` 只除掉扫频形状、**不除驱动电平**，于是 plant 的绝对
/// 标度 = `target_peak_dbfs + play_gain_db` 这个**和**：只记 target 的话，归一公式只对上前半截，
/// 剩下那半截（现场是 −37 dB）仍然留在 plant 里，跨会话照样不可比。
///
/// 三种情况必须分开（不能用 `opt_f64(rest, "--play-gain-db", 0.0)` 一把糊过去）：
///   1. 参数**没出现** ⇒ 0.0（旧脚本不加参数时账本仍写 0.0，与 旧账本口径 之前的产物同解）；
///   2. 参数出现但**没有值**（是最后一个 token，或后面紧跟另一个 `--xxx`）⇒ 报错，退出码 2；
///   3. 值不是有限数（`abc` / `NaN` / `inf`）⇒ 报错，退出码 2。
///
/// 2、3 报错而不是默认 0.0：把 −37 dB 的采集静默记成 0 dB 会让"归一做过了"看起来成立、实际差 37 dB，
/// 比不记账更难发现（这与 旧账本口径 的「不猜」同一条原则）。正的增益**允许**（不拦），但账本会如实写下，
/// 归一公式照样成立；本机不判安全，声压安全仍由 sound-tool 的闸门管。
fn parse_play_gain_db(args: &[String]) -> Result<f64> {
    let Some(i) = args.iter().position(|a| a == "--play-gain-db") else {
        return Ok(0.0);
    };
    let Some(raw) = args.get(i + 1) else {
        bail!(
            "--play-gain-db 缺值：需要 <dB>（例：--play-gain-db -37；必须与 measure 时的 --gain-db 一致）"
        );
    };
    // `opt` 式解析会把后面的另一个参数当值吃掉（例如 `--play-gain-db --version v1`），
    // 那种情况报"缺值"比报"不是数值"更接近人犯的错。
    if raw.starts_with("--") {
        bail!(
            "--play-gain-db 缺值：紧跟的 {raw:?} 像是另一个参数（例：--play-gain-db -37 --version v1）"
        );
    }
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => bail!(
            "--play-gain-db {raw:?} 不是有限数值（例：--play-gain-db -37；不允许 NaN/inf；必须与 measure 时的 --gain-db 一致）"
        ),
    }
}

/// 一次 plant 采集的激励账本：plant 的**绝对标度**由当次激励电平决定，必须与 plant 一起落盘。
///
/// 为什么（2026-12-14 审计，与 12-12 的「7 dB 假缺口」同源）：`dsp::deconvolve` 只除掉参考
/// 扫频（`stim/sweep.f64`，峰值归一 1.0）的**形状与相位**，不除驱动**电平**，所以
/// `plant ∝ 10^(target_peak_dbfs/20)`（还要再乘 play 的 `--gain-db` 与录音链增益）。
/// 12-11 的 plant 带着"当次激励有多响"的印记，跨会话直接比幅度就得到 7 dB 假缺口。
/// `stim.json` 早就有 `scale.target_peak_dbfs`，但 plant 产物 `measure.json` 从来没抄过来，
/// 于是"两批 plant 能不能比"只能靠人记。这里把当次激励电平与测量段起点写进 measure.json。
///
/// 语义边界：本结构只**记录**，不参与反卷积——`plant_*.f64` 的数值一个字节都不改
/// （守它的是 tests::plant_measure_ledger_adds_fields_without_changing_plant_values）。
#[derive(Clone, Debug, Default, PartialEq)]
struct PlantDrive {
    /// 当次目标通道的激励电平（dBFS，峰值口径）；None = 不可知（不猜）
    target_peak_dbfs: Option<f64>,
    /// 测量段在录音文件里的起点（秒）= 唤醒前导长度
    measure_offset_s: f64,
    /// 账本来源，供读者判断能不能信：stim.json.scale / stim.json / args / none
    source: String,
    /// stim 版本号（给了 --version 且读到 stim.json 时）
    version: Option<String>,
    /// 布局：solo / cancel
    layout: Option<String>,
    /// per_column / joint_matrix_5x5（joint 的 plant 还含目标通道自己的对角 FIR）
    mode: Option<String>,
    /// stim.json 的 scale.mode：per_target_lane（逐目标通道归一+，可用来读电平）/ common（逐路标度改动/旧common口径 旧口径，读不得）
    scale_mode: Option<String>,
    /// 本 lane 文件的 g_k（只有 stim.json 的 scale 段有）
    g_k: Option<f64>,
    /// 当次采集的播放增益（dB，`--play-gain-db`，负值 = 衰减）。默认 0.0 = 旧脚本/旧产物的口径
    play_gain_db: f64,
    /// target_peak_dbfs / g_k 为什么是 null（不许让读者去猜）
    note: Option<String>,
}

impl PlantDrive {
    /// 目标通道的**真实驱动电平** = `target_peak_dbfs + play_gain_db`（dBFS，峰值口径）。
    ///
    /// 为什么是加法：`lab stim` 写进 WAV 的测量段峰值就是 `10^(target_peak_dbfs/20)`；
    /// 播放端再乘 `10^(play_gain_db/20)`（负值 = 衰减，声压闸门 声压闸门后是常态），录到的录音、
    /// 进而反卷积出的 plant 都带着这个乘积。目标电平未知（老 stim / 没有 --version）时返回
    /// None——**不猜**，也不拿 0.0 冒充。
    fn drive_dbfs(&self) -> Option<f64> {
        self.target_peak_dbfs.map(|t| t + self.play_gain_db)
    }

    fn to_json(&self) -> Value {
        json!({
            "target_peak_dbfs": self.target_peak_dbfs,
            // 播放增益是驱动电平的后半截（2026-12-14，播放增益账本）：只记 target 的话，跨会话归一
            // 只能归一前半截，后半截仍留在 plant 里。
            "play_gain_db": self.play_gain_db,
            "drive_dbfs": self.drive_dbfs(),
            "measure_offset_s": self.measure_offset_s,
            "source": self.source,
            "stim_version": self.version,
            "layout": self.layout,
            "mode": self.mode,
            "scale_mode": self.scale_mode,
            "g_k": self.g_k,
            "note": self.note,
        })
    }
}

/// plant 绝对标度的定义与「跨会话能不能比」的判据（文档性字段，写进 measure.json）。
///
/// 为什么把这几行字写进产物：12-12 的 7 dB 缺口不是算错的，是**口径没写下来**——谁看到
/// `plant_4.f64` 都不会知道它带着 −24.5 dBFS 的激励刻度。字段只加不改，老读者不受影响。
///
/// `play_gain_db` / `drive_dbfs`（2026-12-14，播放增益账本）：声压闸门 的声压闸门让真实 plant 采集**必须**带负
/// 播放增益（−24.5 dBFS 的 stim 在 0 dB 下预测 107.4 dB SPL、退出码 6 拒绝），而 plant 的绝对标度
/// 是 `target_peak_dbfs + play_gain_db` 这个**和**。只记 target 的话归一公式只对了一半——剩下那半截
/// （现场是 −37 dB）仍然留在 plant 里，跨会话照样不可比。于是把两个数都落盘：`play_gain_db` 就是
/// 本次 `--play-gain-db`（没给 = 0.0，与 旧账本口径 之前的行为同解），`drive_dbfs` = 两者之和（目标电平
/// 未知时 null，不猜）。
fn plant_scale_json(play_gain_db: f64, drive_dbfs: Option<f64>) -> Value {
    json!({
        "includes_drive_level": true,
        "reference_sweep_peak": 1.0,
        "definition": "plant = ifft(FFT(rec)·conj(FFT(sweep)) / (|FFT(sweep)|² + 1e-3·max|S|²)) 后过 PLANT_BAND 带通：只除掉参考扫频的形状与相位，**不除**驱动电平",
        "drive_ratio": "plant ≈ 10^(target_peak_dbfs/20) · 10^(play_gain_db/20) · H = 10^(drive_dbfs/20) · H（drive_dbfs = target_peak_dbfs + play_gain_db；H = 真实路径，含功放/麦克风/接口增益）",
        // 两个新字段就是归一公式的自变量：读者拿到 plant_*.f64 时不必再去猜那次播放用了多少衰减。
        "play_gain_db": play_gain_db,
        "drive_dbfs": drive_dbfs,
        "cross_session": "跨会话比幅度前必须归一：plant_norm = plant × 10^(−(target_peak_dbfs + play_gain_db − REF_dbfs)/20) = plant × 10^(−(drive_dbfs − REF_dbfs)/20)（REF 任取，建议 −24.5）；并要求录音链增益不变、stim 的 mode/系数集相同（joint 解的 plant 还含目标通道自己的对角 FIR，换系数集就不可比）。play 增益**不再要求为 0**：它已随本次产物落盘（play_gain_db），但必须与 measure 时实际用的 --gain-db 一致，不一致就按两者之差修正后再归一",
        "not_comparable": "逐路标度改动 之前的 stim（逐文件按整文件峰值归一、g_k 从未落盘）与任何新集：逐路标度未知 ⇒ 不可比，只能重测。因此 stim.json 的 scale 段只认 mode=per_target_lane；逐路标度改动/旧common口径 的 mode=common 里 target_peak_dbfs 是**整文件峰值**（当年目标通道比它低 cancel_over_target，12-14 实测 +27..+31 dB），不是目标通道电平",
        "ab_note": "solo 与 cancel 两种布局里目标通道的驱动逐样本相同，所以两种布局测出的 plant 可以直接比（见 render_solo_lane 的注释）",
        // 顶层这两个数的**归属**必须写下来：single_lane_per_file 布局是 5 次独立运行 upsert 出来的，
        // 顶层只是"最后一次写入的那一路"（与 stim 段同口径）；跨会话归一必须逐 lane 用自己那份。
        "play_gain_note": "play_gain_db / drive_dbfs 是**本次写入这份 measure.json 的那次运行**的值（与顶层 stim 段同口径）。single_lane_per_file 布局是 5 次独立运行凑齐的（每次一路，可能来自不同 stim 版本、也可能用了不同播放增益）⇒ 逐 lane 各自的账本见 runs[].stim.{play_gain_db,drive_dbfs} 与 lanes[].play_gain_db，归一必须逐 lane 用自己那两个数；multi_offset 布局（一份录音 5 段）的五段共用一次播放 ⇒ 顶层就是全部 lane 的值",
    })
}

/// 收集当次采集的激励账本：`--version` 读该版本 `stim.json` 的 scale 段
/// （target_peak_dbfs / g_k）与 measure_offset_s；显式 `--measure-offset-s` /
/// `--target-peak-dbfs` 优先于账本（解析历史录音时账本可能根本不在手边）。
///
/// 优先级必须与旧行为一致：measure_offset_s 原来是「--measure-offset-s > stim.json > 0」。
/// 账本缺失时 target_peak_dbfs 记 null + note，**不猜**（猜系数重标定正是 12-12 的教训）。
///
/// 2026-12-14（播放增益账本）：多一个 `--play-gain-db`，它是**唯一**不能从 stim.json 抄到的半截驱动电平
/// （`measure --gain-db` 只出现在 sound-tool 的 stdout JSON 与审计行里，没有可读的账本文件），
/// 所以只能显式给；非法值一律 Err（上层映射成退出码 2），绝不静默当 0。
fn plant_drive(data_dir: &Path, rest: &[String], lane: Option<usize>) -> Result<PlantDrive> {
    let mut d = PlantDrive {
        source: "none".to_string(),
        play_gain_db: parse_play_gain_db(rest)?,
        ..PlantDrive::default()
    };
    if let Some(id) = opt(rest, "--version") {
        let p = report::version_dir(data_dir, id).join("stim/stim.json");
        let parsed = std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        match parsed {
            Some(v) => {
                d.version = Some(id.to_string());
                d.layout = v.get("layout").and_then(Value::as_str).map(str::to_string);
                d.mode = v.get("mode").and_then(Value::as_str).map(str::to_string);
                d.measure_offset_s = v
                    .get("measure_offset_s")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .max(0.0);
                let scale = v.get("scale");
                d.scale_mode = scale
                    .and_then(|s| s.get("mode"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // 只认 per_target_lane 口径（逐目标通道归一 起）：那时 scale.target_peak_dbfs 才是**目标通道**
                // 的测量段峰值。逐路标度改动/旧common口径 的 scale 段是同名字段的旧口径（mode=common，target 是
                // **整文件**峰值的目标），拿它当目标通道电平会差 cancel_over_target（12-14 实测
                // +27..+31 dB）——比没记账更糟，所以宁可不采用、只记 null + note。
                let per_target = d.scale_mode.as_deref() == Some("per_target_lane");
                if per_target {
                    d.target_peak_dbfs = scale
                        .and_then(|s| s.get("target_peak_dbfs"))
                        .and_then(Value::as_f64);
                    if let Some(k) = lane {
                        d.g_k = scale
                            .and_then(|s| s.get("files"))
                            .and_then(Value::as_array)
                            .and_then(|f| f.get(k))
                            .and_then(|r| r.get("g_k"))
                            .and_then(Value::as_f64);
                    }
                }
                if d.target_peak_dbfs.is_some() {
                    d.source = "stim.json.scale".to_string();
                } else {
                    d.source = "stim.json".to_string();
                    let why = if scale.is_none() {
                        "该 stim.json 没有 scale 段（2026-12-14 之前按整文件峰值归一的那批）"
                            .to_string()
                    } else if !per_target {
                        format!(
                            "该 stim.json 的 scale 段是旧口径（mode={}：target_peak_dbfs 是**整文件峰值**的目标，不是目标通道的激励电平）",
                            d.scale_mode.as_deref().unwrap_or("缺")
                        )
                    } else {
                        "该 stim.json 的 scale 段没有 target_peak_dbfs".to_string()
                    };
                    d.note = Some(format!(
                        "{why}：当次目标通道的真实激励电平没有落盘 ⇒ 跨会话不可归一、不可比，只能重测（不拿同名字段猜）"
                    ));
                }
            }
            None => {
                d.note = Some(format!(
                    "读不到激励账本 {}：target_peak_dbfs 未知（不猜；可用 --target-peak-dbfs 显式给出）",
                    p.display()
                ));
            }
        }
    }
    if let Some(o) = opt(rest, "--measure-offset-s").and_then(|s| s.parse::<f64>().ok()) {
        d.measure_offset_s = o.max(0.0);
        if !d.source.starts_with("stim.json") {
            d.source = "args".to_string();
        }
    }
    if let Some(lv) = opt(rest, "--target-peak-dbfs").and_then(|s| s.parse::<f64>().ok()) {
        d.target_peak_dbfs = Some(lv);
        d.note = None;
        d.source = if d.version.is_some() {
            "args(over stim.json)".to_string()
        } else {
            "args".to_string()
        };
    }
    Ok(d)
}

/// 解释「plant 的绝对标度凭什么」的一行：先说电平与来源，再说跨会话怎么归一。
///
/// 2026-12-14（播放增益账本）起三个数一起说：target（stim 写的）、play 增益（播放端衰减的）、以及两者
/// 之和 = 真实驱动电平。只报 target 会让「−61.5 dB 的 plant」看起来像「−24.5 dB 的采集」。
fn plant_drive_line(d: &PlantDrive) -> String {
    let level = match d.target_peak_dbfs {
        Some(v) => format!("{v:.2} dBFS"),
        None => "未知（不猜）".to_string(),
    };
    let drive = match d.drive_dbfs() {
        Some(v) => format!("{v:.2} dBFS"),
        None => "未知（不猜）".to_string(),
    };
    format!(
        "激励电平账本：target_peak_dbfs={level}（来源 {}）+ play_gain_db={:+.2} dB = drive_dbfs={drive}—— plant 的绝对标度 = 真实驱动电平 × 真实路径，跨会话比幅度前必须归一 plant × 10^(−(target+play_gain−REF)/20) = plant × 10^(−(drive−REF)/20)（判据见 measure.json 的 plant_scale）",
        d.source, d.play_gain_db
    )
}

fn find_sweep(data_dir: &Path, rest: &[String]) -> Result<Vec<f64>> {
    if let Some(s) = opt(rest, "--sweep") {
        return io::read_f64(io::resolve(s));
    }
    if let Some(id) = opt(rest, "--version") {
        let p = report::version_dir(data_dir, id).join("stim/sweep.f64");
        if p.exists() {
            return io::read_f64(&p);
        }
    }
    let p = data_dir.join("sweep.f64");
    if p.exists() {
        return io::read_f64(&p);
    }
    bail!(
        "找不到扫频：给 --sweep <path>，或先跑 khaen-sound lab stim --version <id>（会写 {}）",
        p.display()
    )
}

fn cmd_plant(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", plant_usage());
        return Ok(0);
    }
    let Some(wav) = opt(rest, "--wav") else {
        bail!("缺 --wav\n\n{}", plant_usage());
    };
    let Some(tag) = opt(rest, "--tag") else {
        bail!("缺 --tag（产物目录名）");
    };
    let wav = io::resolve(wav);
    let sweep = find_sweep(data_dir, rest)?;
    let p = LabParams::default();

    // 一路一文件（逐路标度改动 之后 lab stim --mode seq 的布局）：录音只含一段，段自 0 s 起。
    // 每路跑一次、写进同一个 --tag 目录，凑成 design 需要的 plant_0..4.f64。
    if let Some(spec) = opt(rest, "--single-lane") {
        let k = parse_single_lane(spec)?;
        if opt(rest, "--offsets").is_some() {
            outln!("提示：--single-lane 时 --offsets 不参与（一路一文件的录音只有 0 s 起的一段）");
        }
        // 激励账本（target_peak_dbfs / measure_offset_s）与切段起点同源：都给 --version 时
        // 一次读 stim.json，避免"切段按 A 版本、记账按 B 版本"这种口径漂移。
        let drive = plant_drive(data_dir, rest, Some(k))?;
        return plant_single_lane(data_dir, &wav, tag, &sweep, &p, k, &drive);
    }

    // 旧布局：一份录音里 5 段分列。
    let offsets = parse_offsets(rest);
    let drive = plant_drive(data_dir, rest, None)?;
    let pre = p.pre();
    let m = measure_segs(
        &wav,
        &sweep,
        &p,
        &offsets,
        DECONV_BAND,
        PLANT_BAND,
        FIR_TAPS,
        pre,
    )?;

    let out = data_dir.join("plants").join(tag);
    io::ensure_dir(&out)?;
    let mut plant_refs = Vec::new();
    outln!(
        "lab plant tag={} 布局=一份录音 5 段分列（不出声，只解析已有录音）",
        tag
    );
    outln!(
        "  录音 {}（IR {} 点 @{:.0} Hz，麦克风峰值 {:.1} dBFS）",
        wav.display(),
        m.ir_len,
        p.fs,
        m.mic_peak_db
    );
    outln!(
        "  反卷积带 {:.0}-{:.0} Hz，带通 {:.0}-{:.0} Hz（FIR {}），段长 {}，PRE {} 采样",
        DECONV_BAND.0,
        DECONV_BAND.1,
        PLANT_BAND.0,
        PLANT_BAND.1,
        FIR_TAPS,
        p.seg,
        pre
    );
    outln!(
        "  驱动标度：按参考 sweep 峰值折算；新 stim 每个文件按目标通道归一（stim.json 的 scale 段有 g_k / target_peak_dbfs / global_peak_dbfs）。旧 stim 的 plant 带未知逐路标度，需用新 stim 重测（不事后猜系数重标定）"
    );
    outln!("  {}", plant_drive_line(&drive));
    outln!(
        "  共同时基：第一段直达声 {:.1} ms，基准 base = {} 采样",
        m.first_peak as f64 * 1e3 / p.fs,
        m.base
    );
    outln!();
    outln!(
        "{:<5} {:>4} {:>10} {:>10} {:>12} {:>12}",
        "lane",
        "ch",
        "起点s",
        "起振ms",
        "带内dBFS",
        "文件"
    );
    for (k, seg) in m.segs.iter().enumerate() {
        let name = format!("plant_{}.f64", k);
        io::write_f64(out.join(&name), seg)?;
        plant_refs.push(report::file_ref(&out.join(&name), &name));
        outln!(
            "{:<5} {:>4} {:>10.2} {:>10.1} {:>12.2} {:>12}",
            k,
            LANE_PHYS[k],
            offsets[k],
            m.onsets[k] as f64 * 1e3 / p.fs,
            m.levels_db[k],
            name
        );
    }
    // 段电平散布太大 = 布局不符的强信号（同一房间/同一电平的正常五段不会差 40 dB）。
    if let Some((lo, hi, spread)) = level_spread_db(&m.levels_db) {
        if spread > LEVEL_SPREAD_WARN_DB {
            outln!();
            outln!(
                "⚠ 段电平散布 {:.1} dB（最强 lane {} / 最弱 lane {}）：最弱段基本是静音或尾巴，布局很可能不符。",
                spread, hi, lo
            );
            outln!(
                "  逐路标度改动 之后 lab stim 是一路一个文件（每文件只含 0 s 起一段），这种录音请改用 --single-lane <lane>。"
            );
        }
    }
    let meta = json!({
        "schema": "khaen-sound-lab/plant/v1",
        "layout": "multi_offset",
        "tag": tag,
        "created": report::now_string(),
        "host": report::hostname(),
        "recording": wav.display().to_string(),
        "fs": p.fs,
        "seg": p.seg,
        "pre": pre,
        "base": m.base,
        "first_peak": m.first_peak,
        "mic_peak_dbfs": m.mic_peak_db,
        "ir_len": m.ir_len,
        "deconv_band": [DECONV_BAND.0, DECONV_BAND.1],
        "plant_band": [PLANT_BAND.0, PLANT_BAND.1],
        "fir_taps": FIR_TAPS,
        "offsets_s": offsets,
        "sweep_sha256": sweep_sha256(&sweep),
        // 绝对标度账本（只加不改）：plant 带着当次激励电平与播放增益，跨会话比幅度必须按
        // target_peak_dbfs + play_gain_db（= drive_dbfs）归一。
        "stim": drive.to_json(),
        "plant_scale": plant_scale_json(drive.play_gain_db, drive.drive_dbfs()),
        "plants": plant_refs,
        "lanes": (0..m.segs.len()).map(|k| json!({
            "lane": k, "phys": LANE_PHYS[k], "offset_s": offsets[k],
            "onset_ms": m.onsets[k] as f64 * 1e3 / p.fs,
            "level_dbfs": m.levels_db[k],
            // 同一份录音的五段共用一次播放（一次 --play-gain-db），但**逐 lane 写明**而不是让
            // 读者从顶层 plant_scale 猜：一路一文件布局下这五条来自 5 次独立运行。
            "play_gain_db": drive.play_gain_db,
        })).collect::<Vec<_>>(),
    });
    io::write_text(
        out.join("measure.json"),
        &serde_json::to_string_pretty(&meta)?,
    )?;
    outln!();
    outln!("已写 {} 个 plant 到 {}", m.segs.len(), out.display());
    outln!(
        "下一步：khaen-sound lab design --version <id> --plants {}",
        out.display()
    );
    Ok(0)
}

/// 一路一文件布局：解析一盘录音里唯一的一段，写到 <data_dir>/plants/<tag>/plant_<k>.f64。
///
/// 为什么要 5 次运行写同一个 --tag 目录：design 只认 <dir>/plant_0..4.f64（design.rs 的
/// load_plants），而一路一文件的录音天然是 5 个独立录音，所以按 lane 做 upsert 累积。
fn plant_single_lane(
    data_dir: &Path,
    wav: &Path,
    tag: &str,
    sweep: &[f64],
    p: &LabParams,
    k: usize,
    drive: &PlantDrive,
) -> Result<i32> {
    let pre = p.pre();
    let measure_offset_s = drive.measure_offset_s;
    let m = measure_one_lane(
        wav,
        sweep,
        p,
        measure_offset_s,
        DECONV_BAND,
        PLANT_BAND,
        FIR_TAPS,
        pre,
    )?;
    let out = data_dir.join("plants").join(tag);
    io::ensure_dir(&out)?;
    let name = format!("plant_{}.f64", k);
    io::write_f64(out.join(&name), &m.seg)?;
    let (len, sha) = io::file_ref(out.join(&name));
    let run = json!({
        "lane": k,
        "phys": LANE_PHYS[k],
        "recording": wav.display().to_string(),
        "created": report::now_string(),
        "host": report::hostname(),
        "base": m.base,
        "first_peak": m.first_peak,
        "mic_peak_dbfs": m.mic_peak_db,
        "ir_len": m.ir_len,
        "onset_ms": m.onset as f64 * 1e3 / p.fs,
        "level_dbfs": m.level_db,
        // 播放在这一路产身上实际用的增益（播放增益账本）。单独放在 run 顶层（stim 里也有一份）是因为
        // lanes[] 是按 run 拼的：读 lanes[].play_gain_db 的人不必知道 stim 段的结构。
        "play_gain_db": drive.play_gain_db,
        // 绝对标度账本（只加不改）：这一路的 plant 带着当次激励电平 + 播放增益，跨会话比幅度必须按它归一。
        "stim": drive.to_json(),
        "plant": {"name": name, "len": len, "sha256": sha},
    });
    let meta = upsert_lane_measure(&out, tag, p, pre, &sweep_sha256(sweep), run, drive)?;

    outln!(
        "lab plant tag={} 布局=一路一文件（单段自 0 s；不出声，只解析已有录音）",
        tag
    );
    outln!(
        "  录音 {}（IR {} 点 @{:.0} Hz，麦克风峰值 {:.1} dBFS）",
        wav.display(),
        m.ir_len,
        p.fs,
        m.mic_peak_db
    );
    outln!(
        "  反卷积带 {:.0}-{:.0} Hz，带通 {:.0}-{:.0} Hz（FIR {}），段长 {}，PRE {} 采样",
        DECONV_BAND.0,
        DECONV_BAND.1,
        PLANT_BAND.0,
        PLANT_BAND.1,
        FIR_TAPS,
        p.seg,
        pre
    );
    outln!(
        "  驱动标度：按参考 sweep 峰值折算；新 stim 每个文件按目标通道归一（stim.json 的 scale 段有 g_k / target_peak_dbfs / global_peak_dbfs）。旧 stim 的 plant 带未知逐路标度，需用新 stim 重测（不事后猜系数重标定）"
    );
    outln!("  {}", plant_drive_line(drive));
    outln!(
        "  共同时基：直达声 {:.1} ms，基准 base = {} 采样；本录音只认测量段（文件内 {:.2} s 起）的一段",
        m.first_peak as f64 * 1e3 / p.fs,
        m.base,
        measure_offset_s
    );
    outln!();
    outln!(
        "{:<5} {:>4} {:>10} {:>10} {:>12} {:>12}",
        "lane",
        "ch",
        "起点s",
        "起振ms",
        "带内dBFS",
        "文件"
    );
    outln!(
        "{:<5} {:>4} {:>10.2} {:>10.1} {:>12.2} {:>12}",
        k,
        LANE_PHYS[k],
        0.0,
        m.onset as f64 * 1e3 / p.fs,
        m.level_db,
        name
    );
    let ready: Vec<usize> = meta["ready_lanes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_u64().map(|x| x as usize))
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<usize> = meta["missing_lanes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_u64().map(|x| x as usize))
                .collect()
        })
        .unwrap_or_default();
    outln!();
    outln!("已写 {} 到 {}", name, out.display());
    if missing.is_empty() {
        outln!("5 路已齐（lane {:?}）", ready);
        outln!(
            "下一步：khaen-sound lab design --version <id> --plants {}",
            out.display()
        );
    } else {
        outln!(
            "已就绪 lane {:?}（{}/{}）；还缺 lane {:?}",
            ready,
            ready.len(),
            LANE_PHYS.len(),
            missing
        );
        outln!(
            "一路一文件布局要 5 次运行（同一 --tag 目录、每次 --single-lane <lane>）才凑得齐 plant_0..4.f64"
        );
    }
    Ok(0)
}

/// 单路布局：把一路的结果 upsert 进 <out>/measure.json（按 lane 键），返回整份账本。
///
/// 为什么是 upsert 而不是覆盖：一路一文件的录音天然是 5 次独立运行，产物要落到同一个
/// --tag 目录才能凑成 design 需要的 plant_0..4.f64；同 lane 重跑覆盖自己的旧记录，别路保留。
fn upsert_lane_measure(
    out: &Path,
    tag: &str,
    p: &LabParams,
    pre: usize,
    sweep_sha: &str,
    run: Value,
    drive: &PlantDrive,
) -> Result<Value> {
    let path = out.join("measure.json");
    let mut runs: Vec<Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("runs").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let k = run.get("lane").and_then(Value::as_u64).unwrap_or(u64::MAX);
    // 顶层 stim = 本次写入那一路的账本（每路各自的见 runs[].stim：5 次运行可能来自不同 stim 版本）。
    let stim = run.get("stim").cloned().unwrap_or(Value::Null);
    runs.retain(|r| r.get("lane").and_then(Value::as_u64) != Some(k));
    runs.push(run);
    runs.sort_by_key(|r| r.get("lane").and_then(Value::as_u64).unwrap_or(u64::MAX));

    let n = LANE_PHYS.len();
    let plants: Vec<Value> = (0..n)
        .map(|i| {
            let name = format!("plant_{}.f64", i);
            let (len, sha) = io::file_ref(out.join(&name));
            json!({"lane": i, "name": name, "len": len, "sha256": sha, "present": len > 0})
        })
        .collect();
    let ready_lanes: Vec<usize> = plants
        .iter()
        .filter(|x| x["present"].as_bool().unwrap_or(false))
        .filter_map(|x| x["lane"].as_u64().map(|v| v as usize))
        .collect();
    let missing_lanes: Vec<usize> = (0..n).filter(|i| !ready_lanes.contains(i)).collect();
    let meta = json!({
        "schema": "khaen-sound-lab/plant/v1",
        "layout": "single_lane_per_file",
        "tag": tag,
        "created": report::now_string(),
        "fs": p.fs,
        "seg": p.seg,
        "pre": pre,
        "deconv_band": [DECONV_BAND.0, DECONV_BAND.1],
        "plant_band": [PLANT_BAND.0, PLANT_BAND.1],
        "fir_taps": FIR_TAPS,
        "sweep_sha256": sweep_sha,
        "ready_lanes": ready_lanes,
        "missing_lanes": missing_lanes,
        // 绝对标度账本（只加不改）：顶层是本次写入那一路的，每路各自见 runs[].stim。
        "stim": stim,
        "plant_scale": plant_scale_json(drive.play_gain_db, drive.drive_dbfs()),
        // 兼容字段：老读者按 plants / lanes 取（旧多段布局也是这两个键）。
        "plants": plants,
        "lanes": runs.iter().map(|r| json!({
            "lane": r["lane"], "phys": r["phys"], "offset_s": 0.0,
            "onset_ms": r["onset_ms"], "level_dbfs": r["level_dbfs"],
            "recording": r["recording"],
            // 每条 lane 自己的播放增益（播放增益账本）：同一 tag 目录是 5 次独立运行凑的，甚至可能来自
            // 不同 stim 版本，所以**不假设**五路相同；播放增益账本 之前写的 run 没有这个字段 ⇒ null（不猜）。
            "play_gain_db": r.get("play_gain_db").cloned().unwrap_or(Value::Null),
        })).collect::<Vec<_>>(),
        "runs": runs,
    });
    io::write_text(&path, &serde_json::to_string_pretty(&meta)?)?;
    Ok(meta)
}

// ---------------------------------------------------------------- verify

fn cmd_verify(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let id = require_version(rest)?;
    let Some(wav) = opt(rest, "--wav") else {
        bail!("用法: khaen-sound lab verify --version <id> --wav <录音>");
    };
    let tol = opt_f64(rest, "--tol", 3.0);
    let wav = io::resolve(wav);
    let vdir = report::version_dir(data_dir, &id);
    let mut v = report::read_version_json(&vdir)?;
    let p = params_from_json(&v)?;
    let sweep_path = vdir.join("stim/sweep.f64");
    let sweep = io::read_f64(&sweep_path)
        .with_context(|| format!("读不到扫频 {}（先跑 lab stim）", sweep_path.display()))?;
    let offsets = parse_offsets(rest);
    let pre = p.pre();
    let seg_fft = Fft::new(p.seg);
    let band = p.eval_band();
    let m = measure_segs(
        &wav,
        &sweep,
        &p,
        &offsets,
        DECONV_BAND,
        PLANT_BAND,
        FIR_TAPS,
        pre,
    )?;

    outln!("lab verify 版本 {}（不出声，只解析已有录音）", id);
    outln!("  录音 {}", wav.display());
    outln!(
        "  实测时基：第一段直达声 {:.1} ms，base = {} 采样",
        m.first_peak as f64 * 1e3 / p.fs,
        m.base
    );
    outln!(
        "  评价带 {:.0}-{:.0} Hz；预测与实测各自按峰值对齐后再比（两边时基可能差一个前视延迟）",
        band.0,
        band.1
    );
    outln!();

    let mut rows: Vec<(usize, usize, f64, f64, f64, f64, bool)> = Vec::new();
    let mut rowsv: Vec<Value> = Vec::new();
    let mut all_ok = true;
    for k in 0..LANE_PHYS.len() {
        let ppath = vdir.join(format!("pred/pred_{}.f64", k));
        let pred = io::read_f64(&ppath)
            .with_context(|| format!("读不到预测 {}（先跑 lab design）", ppath.display()))?;
        let meas = &m.segs[k];
        let peak_m = crate::dsp::argmax_abs(meas);
        let peak_p = crate::dsp::argmax_abs(&pred);
        let rm = evaluate(meas, peak_m, &seg_fft, p.fs, band);
        let rp = evaluate(&pred, peak_p, &seg_fft, p.fs, band);
        let (before_spread, before_edc50) = match report::lane_metrics(&v, k) {
            Some(mj) => (
                mj["before"]["spread_db"].as_f64().unwrap_or(f64::NAN),
                mj["before"]["edc50_db"].as_f64().unwrap_or(f64::NAN),
            ),
            None => (f64::NAN, f64::NAN),
        };
        let dspread = rm.spread - rp.spread;
        let dedc50 = rm.edc[1] - rp.edc[1];
        // 判定口径（与 lowlab run_verify 一致）：实测不比不处理更差，且不比预测差超过 tol
        let no_gain = rm.edc[1] >= before_edc50 + 1.0;
        let (ok, verdict) = if no_gain {
            (false, "失败（实测还不如不处理）")
        } else if dspread > tol || dedc50 > tol {
            (false, "预测过于乐观")
        } else {
            (true, "预测成立")
        };
        all_ok &= ok;
        outln!(
            "  lane {} ch{}: 峰值 实测 {:5} / 预测 {:5}，起伏 预测 {:6.2} -> 实测 {:6.2} dB（Δ {:+.2}），EDC50 预测 {:7.2} -> 实测 {:7.2} dB（Δ {:+.2}）  {}",
            k,
            LANE_PHYS[k],
            peak_m,
            peak_p,
            rp.spread,
            rm.spread,
            dspread,
            rp.edc[1],
            rm.edc[1],
            dedc50,
            verdict
        );
        rows.push((
            k,
            LANE_PHYS[k],
            rp.spread,
            rm.spread,
            rp.edc[1],
            rm.edc[1],
            ok,
        ));
        rowsv.push(json!({
            "lane": k, "phys": LANE_PHYS[k],
            "peak_measured": peak_m, "peak_predicted": peak_p,
            "predicted_spread_db": rp.spread, "measured_spread_db": rm.spread, "delta_spread_db": dspread,
            "predicted_edc50_db": rp.edc[1], "measured_edc50_db": rm.edc[1], "delta_edc50_db": dedc50,
            "before_spread_db": before_spread, "before_edc50_db": before_edc50,
            "verdict": verdict, "ok": ok,
        }));
    }

    let table = report::verify_table(&rows);
    outln!();
    out!("{}", table);
    outln!();
    outln!("（判定：实测与预测各自峰值对齐后比较；起伏容差 {:.1} dB、EDC50 容差 {:.1} dB，且实测不得比不处理更差）", tol, tol);
    outln!("结论：{}", if all_ok { "PASS" } else { "FAIL" });

    let verify = json!({
        "wav": wav.display().to_string(),
        "created": report::now_string(),
        "tol": tol,
        "ok": all_ok,
        "table": table,
        "rows": rowsv,
    });
    v["verify"] = verify;
    report::write_version_json(&vdir, &v)?;
    io::write_text(vdir.join("report.md"), &report::report_md(&v))?;
    outln!("\n已写回 {}", vdir.join("report.md").display());
    Ok(if all_ok { 0 } else { 4 })
}

// ---------------------------------------------------------------- compare

fn cmd_compare(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let pos = positional(rest);
    if pos.len() < 2 {
        bail!("用法: khaen-sound lab compare <verA> <verB>");
    }
    let a = report::read_version_json(&report::version_dir(data_dir, pos[0]))
        .with_context(|| format!("读不到版本 {}", pos[0]))?;
    let b = report::read_version_json(&report::version_dir(data_dir, pos[1]))
        .with_context(|| format!("读不到版本 {}", pos[1]))?;
    let table = report::compare_table(&a, &b);
    out!("{}", table);
    let out = data_dir.join(format!(
        "compare_{}_vs_{}.md",
        pos[0].replace('/', "_"),
        pos[1].replace('/', "_")
    ));
    io::write_text(&out, &format!("# {} vs {}\n\n{}\n", pos[0], pos[1], table))?;
    outln!("\n已写 {}", out.display());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_is_normalised_and_bandlimited() {
        let x = make_sweep(48000.0, 40.0, 1100.0, 0.5, 5.0);
        assert_eq!(x.len(), 24000);
        let pk = x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        assert!((pk - 1.0).abs() < 1e-12);
        // 淡入淡出端点应为 0
        assert!(x[0].abs() < 1e-12);
        assert!(x[x.len() - 1].abs() < 1e-12);
        assert!(x.iter().all(|v| v.is_finite()));
    }

    // ---------------------------------- stim 按目标通道归一（2026-12-14 目标激励过低）

    /// 合成系数：文件 k 的抵消项整体比目标通道大 cancel_ratio[k] 倍（真机 +27..+31 dB 的缩比
    /// 版），于是"按整文件峰值归一"会把目标通道压到 level − 20log10(ratio)。
    /// diag[k] > 0 时目标通道自己走一条 FIR（模拟联合解的对角线），否则是单位扫频。
    fn synth_coeffs(
        nseg: usize,
        cancel_ratio: &[f64],
        diag: &[f64],
    ) -> Vec<Vec<Option<(Vec<f64>, String)>>> {
        (0..nseg)
            .map(|k| {
                (0..nseg)
                    .map(|j| {
                        if j == k {
                            if diag[k] > 0.0 {
                                Some((vec![diag[k]; 8], format!("coeff/c_{k}_{j}.f64")))
                            } else {
                                None
                            }
                        } else {
                            // /32 让卷积峰值与 cancel_ratio 同量级，测试文件不至于全撞夹断。
                            let amp = 0.1 * cancel_ratio[k] * (j as f64 + 1.0) / 32.0;
                            Some((vec![amp; 32], format!("coeff/c_{k}_{j}.f64")))
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// 一个声道（切片）的峰值（dB）。
    fn peak_db(x: &[f64]) -> f64 {
        20.0 * x
            .iter()
            .fold(0.0f64, |a, v| a.max(v.abs()))
            .max(1e-300)
            .log10()
    }

    /// 用**过零率**估一段准正弦的频率（Hz）：两端各掐掉 5%（淡入淡出段），
    /// 用**首末过零之间的跨度**换算，而不是用窗口长度。
    ///
    /// 为什么不用 FFT：前导频率的验收点是"100 Hz 而不是 45 Hz"，而 100 Hz @48 kHz 正好
    /// 480 采样/周期（80 Hz 正好 600）——过零在这类窄带正弦上又稳又便宜，不存在窗函数泄漏的
    /// 歧义。跨度法把整数过零的 ±0.5 采样误差摊到整段上（6 s 前导上约 0.01 Hz），
    /// 而"数个数 / 窗口长度"在 0.05 s 的段上会差 ±11 Hz。
    fn zero_cross_freq(x: &[f64], fs: f64) -> f64 {
        let skip = x.len() / 20;
        assert!(
            x.len() > 4 * skip.max(1),
            "估频的段太短（{} 采样）",
            x.len()
        );
        let w = &x[skip..x.len() - skip];
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        let mut n = 0usize;
        for i in 0..w.len() - 1 {
            if (w[i] < 0.0) != (w[i + 1] < 0.0) {
                if first.is_none() {
                    first = Some(i);
                }
                last = i;
                n += 1;
            }
        }
        assert!(n >= 3, "过零太少（{n} 次），不像正弦");
        let span = (last - first.unwrap()) as f64;
        0.5 * (n - 1) as f64 * fs / span
    }

    fn temp_stim_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("khaen-sound-lab-stim-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        dir
    }

    /// 核心验收 1：五个文件里**目标通道**的测量段峰值都 = 目标电平（±0.1 dB），
    /// 且旧口径（整文件峰值归一）在这些文件上必然把目标通道压低 >3 dB——这就是 2026-12-14
    /// 真机"目标激励比抵消激励低约 30 dB"的复现条件。
    #[test]
    fn seq_files_normalise_target_channel_not_whole_file() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[1.0, 2.0, 3.0, 6.0, 9.0], &[0.0; 5]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir = temp_stim_dir("target-norm");
        let wake = make_wake_lead(fs, 0.25, level + WAKE_LEAD_REL_DB, WAKE_LEAD_FREQ_HZ);
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Cancel,
            Some(&wake),
        )
        .expect("生成失败");

        assert_eq!(paths.len(), nseg);
        assert_eq!(ledger.files.len(), nseg);
        assert_eq!(ledger.target_dbfs, level);
        let offset = wake.len();
        let raw_max = ledger
            .files
            .iter()
            .map(|f| f.raw_file_peak)
            .fold(0.0f64, f64::max);
        for (k, name) in paths.iter().enumerate() {
            let chans = io::read_wav24_multi(dir.join(name)).expect("读 WAV 失败");
            assert_eq!(chans.len(), N_CHANNELS);
            assert_eq!(chans[0].len(), total + offset);
            // 目标通道（LANE_PHYS[k]）的测量段峰值 = level ±0.1（从 WAV 实测）
            let db = peak_db(&chans[LANE_PHYS[k]][offset..]);
            assert!(
                (db - level).abs() < 0.1,
                "lane {} 目标通道（ch{}）测量段峰值 {:.2} dBFS，应 {:.1}",
                k,
                LANE_PHYS[k],
                db,
                level
            );
            // 账本与 WAV 实测一致
            let f = &ledger.files[k];
            assert!(
                (f.target_peak_dbfs - db).abs() < 0.05,
                "lane {} 账本 {:.2} 与 WAV 实测 {:.2} 不一致",
                k,
                f.target_peak_dbfs,
                db
            );
            assert!(f.gain > 0.0 && f.gain.is_finite());
            assert_eq!(f.lane, k);
            assert!((f.measure_offset_s - offset as f64 / fs).abs() < 1e-12);
            // 旧口径（整文件峰值归一）会把目标通道压到 level − 20log10(整文件/目标)
            let old_gain = 10f64.powf(level / 20.0) / raw_max;
            let old_target_db = 20.0 * (old_gain * f.raw_target_peak).log10();
            assert!(
                old_target_db < level - 3.0,
                "用例前提：整文件峰值归一必须明显压低目标通道（旧 {:.1} vs 新 {:.1}）",
                old_target_db,
                level
            );
        }
        // 逐列解：目标通道是单位扫频 ⇒ 五个文件的 g_k 相同（"同一驱动标度"）
        let g0 = ledger.files[0].gain;
        for f in &ledger.files {
            assert!((f.gain - g0).abs() < 1e-12, "逐列解五个文件应共用同一 g_k");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 核心验收 2：同一文件内 抵消/目标 的幅度比与**未缩放信号**逐通道一致（±0.01 dB）。
    #[test]
    fn per_file_scale_preserves_within_file_channel_ratios() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[1.0, 2.0, 3.0, 6.0, 9.0], &[0.0; 5]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir = temp_stim_dir("ratios");
        let wake = make_wake_lead(fs, 0.25, level + WAKE_LEAD_REL_DB, WAKE_LEAD_FREQ_HZ);
        let (paths, _) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Cancel,
            Some(&wake),
        )
        .expect("生成失败");
        let offset = wake.len();
        for (k, name) in paths.iter().enumerate() {
            let raw = render_seq_lane(&coeffs[k], &sweep, total);
            let got = io::read_wav24_multi(dir.join(name)).expect("读 WAV 失败");
            let t_raw = peak_db(&raw[LANE_PHYS[k]]);
            let t_got = peak_db(&got[LANE_PHYS[k]][offset..]);
            assert!(
                (t_got - t_raw).abs() > 1.0,
                "lane {} 的目标通道应被缩放（{:.1} → {:.1} dB）",
                k,
                t_raw,
                t_got
            );
            for j in 0..nseg {
                let c_raw = peak_db(&raw[LANE_PHYS[j]]) - t_raw;
                let c_got = peak_db(&got[LANE_PHYS[j]][offset..]) - t_got;
                assert!(
                    (c_got - c_raw).abs() < 0.01,
                    "lane {} 里 ch{} 相对目标通道的比例被改动了：{:.4} vs {:.4} dB",
                    k,
                    LANE_PHYS[j],
                    c_got,
                    c_raw
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 联合解：目标通道自己走对角线 FIR ⇒ g_k 逐文件不同，但每个文件的目标通道测量段
    /// 峰值仍等于目标电平。
    #[test]
    fn joint_diagonal_gives_per_file_gain_but_same_target_level() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[1.0; 5], &[0.2, 0.4, 0.6, 0.8, 1.0]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir = temp_stim_dir("joint-diag");
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Cancel,
            None,
        )
        .expect("生成失败");
        let mut gains: Vec<f64> = Vec::new();
        for (k, name) in paths.iter().enumerate() {
            let chans = io::read_wav24_multi(dir.join(name)).expect("读 WAV 失败");
            let db = peak_db(&chans[LANE_PHYS[k]]);
            assert!(
                (db - level).abs() < 0.1,
                "lane {} 目标通道测量段峰值 {:.2} dBFS，应 {:.1}",
                k,
                db,
                level
            );
            gains.push(ledger.files[k].gain);
        }
        for w in gains.windows(2) {
            assert!(
                (w[0] - w[1]).abs() > 1e-6,
                "对角线幅度不同 ⇒ g_k 必须逐文件不同（{:?}）",
                gains
            );
        }
        assert_eq!(ledger.measure_offset_s, 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 核心验收 3：stim.json 账本字段齐全（target_peak_dbfs / global_peak_dbfs / g_k /
    /// measure_offset_s），且与 WAV 实测峰值一致。
    #[test]
    fn stim_ledger_matches_wav_peaks_and_carries_required_fields() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[1.0, 1.5, 2.0, 3.0, 4.0], &[0.0; 5]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir = temp_stim_dir("ledger");
        let wake = make_wake_lead(fs, 0.25, level + WAKE_LEAD_REL_DB, WAKE_LEAD_FREQ_HZ);
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Cancel,
            Some(&wake),
        )
        .expect("生成失败");
        let offset = wake.len();
        let j = ledger.to_json(&paths);
        assert_eq!(j["mode"], "per_target_lane");
        // 本用例走 cancel 布局：账本必须自报布局（plant 侧据此判断文件峰值含义）。
        assert_eq!(j["layout"], "cancel");
        assert_eq!(j["target_peak_dbfs"].as_f64().unwrap(), level);
        assert!((j["measure_offset_s"].as_f64().unwrap() - offset as f64 / fs).abs() < 1e-12);
        assert_eq!(j["files"].as_array().unwrap().len(), nseg);
        for (k, name) in paths.iter().enumerate() {
            let chans = io::read_wav24_multi(dir.join(name)).expect("读 WAV 失败");
            let target_db = peak_db(&chans[LANE_PHYS[k]][offset..]);
            let mut file_pk = 0.0f64;
            for c in &chans {
                for v in c {
                    file_pk = file_pk.max(v.abs());
                }
            }
            let file_db = 20.0 * file_pk.log10();
            let row = &j["files"][k];
            let f = &ledger.files[k];
            assert!(
                (row["target_peak_dbfs"].as_f64().unwrap() - target_db).abs() < 0.05,
                "lane {} 账本 target_peak_dbfs 与 WAV 实测不一致",
                k
            );
            assert!(
                (row["global_peak_dbfs"].as_f64().unwrap() - file_db).abs() < 0.05,
                "lane {} 账本 global_peak_dbfs 与 WAV 实测不一致",
                k
            );
            assert!((row["g_k"].as_f64().unwrap() - f.gain).abs() < 1e-15);
            assert_eq!(row["lane"].as_u64().unwrap() as usize, k);
            assert_eq!(row["phys"].as_u64().unwrap() as usize, LANE_PHYS[k]);
            assert_eq!(row["file"].as_str().unwrap(), paths[k]);
            assert!((row["measure_offset_s"].as_f64().unwrap() - offset as f64 / fs).abs() < 1e-12);
            assert!(
                (target_db - level).abs() < 0.1,
                "lane {} 目标通道 {:.2} dBFS",
                k,
                target_db
            );
            // 这些合成文件不该夹断：夹断前峰值 = 实测峰值
            assert!(!f.clipped, "合成用例不应夹断（lane {}）", k);
            assert!((f.required_peak_dbfs - file_db).abs() < 0.05);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 核心验收 4（唤醒前导修订，用户 2026-12-14 裁定）：唤醒前导 = **100 Hz、60 dB SPL**。
    ///
    /// 一起守这些：
    ///   1. 默认 6 s / 100 Hz（过零率估频）/ 峰值 = 测量段 −47.4 dB（±0.1）= 绝对 −71.9 dBFS；
    ///   2. 预测声压 60.0 dB SPL @单元增益（−71.9 + 131.9），账本里也是这个数；
    ///   3. **前导不是文件里最响的部分**（lead_peak < measurement_peak）——直接守 2026-12-14
    ///      45 Hz 前导把 lane4 推到 90.5 dB SPL 的那次事故；
    ///   4. 五个 lane 文件（默认 solo）的前导段只在自己的目标通道上、其余 21 声道逐样本严格 0；
    ///      另验 cancel 布局仍只送 ch7（逐目标通道归一 的形状不变）。
    ///
    /// `--wake-lead-s 0` 时没有前导、测量段自 0 s 起。
    #[test]
    fn wake_lead_defaults_to_100hz_60dbspl() {
        let fs = 48000.0;
        let level = -24.5;
        let spec = WakeLeadSpec::default();
        // 常量就是用户裁定的三个数（改口径必须先改这条测试）
        assert_eq!(WAKE_LEAD_DEFAULT_S, 6.0);
        assert_eq!(WAKE_LEAD_FREQ_HZ, 100.0);
        assert_eq!(WAKE_LEAD_REL_DB, -47.4);
        assert_eq!(
            spec,
            WakeLeadSpec {
                dur_s: 6.0,
                freq_hz: 100.0,
                rel_db: -47.4
            }
        );
        // KH 750 要 >5 s 持续信号才醒（用户裁定：时长 > 5 s）
        assert!(spec.dur_s > 5.0, "唤醒时长必须 >5 s（KH 750 自动待机）");
        // 上限必须容得下默认值（编译期检查，避免以后把 clamp 改回 5 s 又静默截断）
        const { assert!(WAKE_LEAD_MAX_S >= WAKE_LEAD_DEFAULT_S) };
        // 电平推导：−24.5 − 47.4 = −71.9 dBFS；−71.9 + 131.9 = 60.0 dB SPL
        assert!((spec.level_dbfs(level) - -71.9).abs() < 1e-9);
        assert!((spec.predicted_spl_db(level) - 60.0).abs() < 1e-9);
        // 账本段：freq_hz / dur_s / rel_db / level_dbfs（绝对 dBFS）/ predicted_spl_db
        let j = spec.to_json(level);
        assert_eq!(j["freq_hz"], json!(100.0));
        assert_eq!(j["dur_s"], json!(6.0));
        assert_eq!(j["rel_db"], json!(-47.4));
        assert!((j["level_dbfs"].as_f64().unwrap() - -71.9).abs() < 1e-9);
        assert!((j["predicted_spl_db"].as_f64().unwrap() - 60.0).abs() < 1e-9);
        assert!(j["spl_basis"].as_str().unwrap().contains("131.9"));

        // 波形本身：6 s、100 Hz、峰值 −71.9 dBFS
        let w = spec.render(fs, level);
        assert_eq!(w.len(), (6.0 * fs) as usize);
        assert!(
            (peak_db(&w) - -71.9).abs() < 0.05,
            "前导峰值 {:.2} dBFS，应 −71.9",
            peak_db(&w)
        );
        let f = zero_cross_freq(&w, fs);
        assert!(
            (f - 100.0).abs() < 0.5,
            "前导应是 100 Hz 正弦（过零率估 {f:.2} Hz）"
        );

        let nseg = LANE_PHYS.len();
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[1.0, 1.5, 2.0, 3.0, 4.0], &[0.0; 5]);
        let total = sweep.len() + 32 - 1 + 16;
        let off = w.len();

        // 默认布局（solo）：五个文件逐个验
        let dir = temp_stim_dir("wake-100hz");
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Solo,
            Some(&w),
        )
        .expect("生成失败");
        assert!((ledger.measure_offset_s - 6.0).abs() < 1e-12);
        for (k, name) in paths.iter().enumerate() {
            let chans = io::read_wav24_multi(dir.join(name)).expect("读 WAV 失败");
            assert_eq!(chans[0].len(), total + off);
            let tgt = LANE_PHYS[k];
            // 1) 前导段只有目标通道发声：其余 21 声道逐样本严格 0
            for (c, ch) in chans.iter().enumerate() {
                if c == tgt {
                    continue;
                }
                assert!(
                    ch[..off].iter().all(|v| *v == 0.0),
                    "lane {k} 的 ch{c} 前导段必须逐样本为 0"
                );
            }
            // 2) 频率 = 100 Hz（不是旧的 45 Hz）
            let f = zero_cross_freq(&chans[tgt][..off], fs);
            assert!(
                (f - WAKE_LEAD_FREQ_HZ).abs() < 0.5,
                "lane {k} 前导 {f:.2} Hz，应 {WAKE_LEAD_FREQ_HZ:.0} Hz"
            );
            // 3) 电平：比测量段低 47.4 dB（±0.1）、绝对 −71.9 dBFS（±0.1）
            let lead_pk = peak_db(&chans[tgt][..off]);
            let seg_pk = peak_db(&chans[tgt][off..]);
            assert!(
                (lead_pk - -71.9).abs() < 0.1,
                "lane {k} 前导峰值 {lead_pk:.2} dBFS，应 −71.9"
            );
            assert!(
                ((seg_pk - lead_pk) - -WAKE_LEAD_REL_DB).abs() < 0.1,
                "lane {k} 前导应比测量段低 {:.1} dB（实测 {:.2}）",
                -WAKE_LEAD_REL_DB,
                seg_pk - lead_pk
            );
            // 4) **前导不是文件里最响的部分**：2026-12-14 事故的直接哨兵
            assert!(
                lead_pk < seg_pk,
                "lane {k}：前导 {lead_pk:.2} dBFS 必须比测量段 {seg_pk:.2} dBFS 轻"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);

        // cancel 布局：逐目标通道归一 的形状不变——前导只送 ch7，其余声道前导段严格 0
        let dir_c = temp_stim_dir("wake-cancel");
        let (paths_c, ledger_c) = render_seq_stim(
            &dir_c,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Cancel,
            Some(&w),
        )
        .expect("生成失败");
        assert!((ledger_c.measure_offset_s - 6.0).abs() < 1e-12);
        let sub = LANE_PHYS[LANE_PHYS.len() - 1];
        let cc = io::read_wav24_multi(dir_c.join(&paths_c[4])).expect("读 WAV 失败");
        for (c, ch) in cc.iter().enumerate() {
            if c == sub {
                continue;
            }
            assert!(
                ch[..off].iter().all(|v| *v == 0.0),
                "cancel 布局 ch{c} 的前导段应严格 0"
            );
        }
        assert!(
            (peak_db(&cc[sub][..off]) - -71.9).abs() < 0.1,
            "cancel 布局前导峰值应 −71.9 dBFS"
        );
        let _ = std::fs::remove_dir_all(&dir_c);

        // --wake-lead-s 0：无前导，测量段自 0 s 起
        let dir0 = temp_stim_dir("wake-off");
        let (paths0, ledger0) = render_seq_stim(
            &dir0,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Solo,
            None,
        )
        .expect("生成失败");
        assert_eq!(ledger0.measure_offset_s, 0.0);
        let c0 = io::read_wav24_multi(dir0.join(&paths0[0])).expect("读 WAV 失败");
        assert_eq!(c0[0].len(), total, "--wake-lead-s 0 时文件里没有前导");
        let _ = std::fs::remove_dir_all(&dir0);
    }

    /// 抵消项大到按目标通道归一后整文件超 0 dBFS 时：必须如实记账（clipped / required），
    /// global_peak_dbfs 与 WAV 实测（夹断后）一致，且目标通道本身仍 = 目标电平。
    /// 这条守的是"不许藏"：真机当前系数集正是这种情形（文件峰值需求 +2.4..+6.8 dBFS）。
    #[test]
    fn over_ceiling_files_are_flagged_and_ledger_matches_clamped_wav() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[2000.0; 5], &[0.0; 5]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir = temp_stim_dir("clip");
        // mem_budget = 0 ⇒ 走两遍磁盘法，顺带守住磁盘法也要记账
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            0,
            StimLayout::Cancel,
            None,
        )
        .expect("生成失败");
        let f = &ledger.files[0];
        assert!(
            f.clipped,
            "应标记夹断（夹断前峰值 {:+.1} dBFS）",
            f.required_peak_dbfs
        );
        assert!(f.required_peak_dbfs > 0.0);
        assert!((f.global_peak_dbfs - 20.0 * SEQ_WAV_CEILING.log10()).abs() < 0.01);
        assert!(ledger.any_clipped());
        assert_eq!(ledger.layout, StimLayout::Cancel);
        assert!(
            f.cancel_over_target_db() > 0.0,
            "cancel 布局必须记下抵消项比目标高多少 dB（{:+.1}）",
            f.cancel_over_target_db()
        );
        let j = ledger.to_json(&paths);
        assert_eq!(j["layout"], "cancel");
        assert!(j["worst_cancel_over_target_db"].as_f64().unwrap() > 0.0);
        assert_eq!(j["any_clipped"], true);
        assert!(ledger.max_target_without_clipping_db() < level);
        let chans = io::read_wav24_multi(dir.join(&paths[0])).expect("读 WAV 失败");
        let mut pk = 0.0f64;
        for c in &chans {
            for v in c {
                pk = pk.max(v.abs());
            }
        }
        assert!(
            (pk - SEQ_WAV_CEILING).abs() < 1e-6,
            "WAV 峰值应为夹断值 {:.4}，实测 {:.6}",
            SEQ_WAV_CEILING,
            pk
        );
        assert!(
            (peak_db(&chans[LANE_PHYS[0]]) - level).abs() < 0.1,
            "目标通道本身不应被夹断"
        );
        let left = std::fs::read_dir(&dir).expect("读目录失败").count();
        assert_eq!(left, nseg, "磁盘法应清掉临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 核心验收（双布局对比）：默认 solo 布局下五个文件里**非目标通道逐样本严格 0**、目标通道测量段
    /// 峰值 = -24.5±0.1 dBFS、文件峰值 = 目标峰值（因此可播、clipped=false）。
    ///
    /// 这守的就是 逐目标通道归一 暴露的互斥：cancel 布局里抵消项比目标高 27..31 dB，按目标归一后整文件峰值
    /// 需求 +2.5..+6.8 dBFS ⇒ 夹断 + play 闸门拒。solo 把其余四路关掉，两件事同时成立。
    #[test]
    fn seq_solo_layout_is_playable_and_mutes_other_lanes() {
        assert_eq!(parse_stim_layout(&Vec::new()).unwrap(), StimLayout::Solo);
        let one = |s: &str| vec![s.to_string()];
        assert_eq!(parse_stim_layout(&one("--solo")).unwrap(), StimLayout::Solo);
        assert_eq!(
            parse_stim_layout(&one("--cancel")).unwrap(),
            StimLayout::Cancel
        );
        assert!(
            parse_stim_layout(&["--solo".to_string(), "--cancel".to_string()]).is_err(),
            "--solo 与 --cancel 必须互斥（不许静默选一个）"
        );

        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        // 抵消项故意取得很大（真机 cancel 会夹断的那种）：solo 布局必须完全不碰它们。
        let coeffs = synth_coeffs(nseg, &[2000.0; 5], &[0.0; 5]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir = temp_stim_dir("solo-playable");
        let wake = WakeLeadSpec::default().render(fs, level);
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Solo,
            Some(&wake),
        )
        .expect("生成失败");
        let offset = wake.len();
        assert_eq!(ledger.layout, StimLayout::Solo);
        assert!(!ledger.any_clipped(), "solo 布局不应夹断");
        let j = ledger.to_json(&paths);
        assert_eq!(j["layout"], "solo");
        assert_eq!(j["files"].as_array().unwrap().len(), nseg);
        for (k, name) in paths.iter().enumerate() {
            let chans = io::read_wav24_multi(dir.join(name)).expect("读 WAV 失败");
            assert_eq!(chans.len(), N_CHANNELS);
            assert_eq!(chans[0].len(), total + offset);
            // 1) 非目标通道逐样本严格 0（整文件，含唤醒前导段）
            for (c, ch) in chans.iter().enumerate() {
                if c == LANE_PHYS[k] {
                    continue;
                }
                assert!(
                    ch.iter().all(|v| *v == 0.0),
                    "solo lane {k} 的 ch{c} 必须逐样本为 0（plant 只看目标通道）"
                );
            }
            // 2) 目标通道测量段峰值 = level ±0.1
            let target_db = peak_db(&chans[LANE_PHYS[k]][offset..]);
            assert!(
                (target_db - level).abs() < 0.1,
                "lane {k} 目标通道测量段 {target_db:.2} dBFS，应 {level:.1}"
            );
            // 3) 文件峰值 = 目标峰值（同一电平）：不会被 play 的 -24 dBFS 闸门拒，也没有夹断
            let mut file_pk = 0.0f64;
            for ch in &chans {
                for v in ch {
                    file_pk = file_pk.max(v.abs());
                }
            }
            let file_db = 20.0 * file_pk.log10();
            assert!(
                (file_db - target_db).abs() < 0.01,
                "lane {k} 文件峰值 {file_db:.2} dBFS 应等于目标峰值 {target_db:.2} dBFS"
            );
            assert!(
                file_db <= PLAY_PEAK_CAP_DBFS,
                "lane {k} 文件峰值 {file_db:.2} dBFS 超过 play 闸门 {PLAY_PEAK_CAP_DBFS:.0} dBFS，播不了"
            );
            // 4) 唤醒前导仍在目标通道上（唤醒前导修订：100 Hz、比测量段低 47.4 dB）
            let lead_db = peak_db(&chans[LANE_PHYS[k]][..offset]);
            assert!(
                ((target_db - lead_db) - -WAKE_LEAD_REL_DB).abs() < 0.1,
                "lane {k} 前导应在目标通道上、比测量段低 {:.1} dB（实测 {:.2}）",
                -WAKE_LEAD_REL_DB,
                target_db - lead_db
            );
            // 前导频率 100 Hz（不是旧的 45 Hz）
            let f = zero_cross_freq(&chans[LANE_PHYS[k]][..offset], fs);
            assert!(
                (f - WAKE_LEAD_FREQ_HZ).abs() < 1.0,
                "lane {k} 前导 {f:.1} Hz，应 {WAKE_LEAD_FREQ_HZ:.0} Hz"
            );
            // 5) 账本与 WAV 实测一致、不夹断、抵消抬升为 0
            let f = &ledger.files[k];
            assert!((f.target_peak_dbfs - target_db).abs() < 0.05);
            assert!((f.global_peak_dbfs - file_db).abs() < 0.05);
            assert!((f.global_peak_dbfs - f.target_peak_dbfs).abs() < 0.05);
            assert_eq!(f.cancel_over_target_db(), 0.0, "solo 没有抵消项");
            assert!(!f.clipped);
            assert!(f.required_peak_dbfs <= level + 0.1);
            let row = &j["files"][k];
            assert_eq!(row["clipped"], false);
            for key in ["target_peak_dbfs", "global_peak_dbfs", "g_k"] {
                assert!(row.get(key).is_some_and(|v| !v.is_null()), "账本缺 {key}");
            }
            assert!((row["measure_offset_s"].as_f64().unwrap() - offset as f64 / fs).abs() < 1e-12);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 联合解的对角线也是 FIR：solo 只去掉别的路，**不改目标通道自己的驱动**——
    /// 否则两种布局测出的 plant 不可比。
    #[test]
    fn seq_solo_layout_keeps_the_target_lanes_designed_drive() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        // 对角线上 6 tap 的修正（非平凡 FIR），模拟 v3-joint-budget。
        let coeffs = synth_coeffs(nseg, &[1.0; 5], &[0.6; 5]);
        let total = sweep.len() + 8 + 16;
        let dir = temp_stim_dir("solo-diag");
        let (paths, ledger) = render_seq_stim(
            &dir,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Solo,
            None,
        )
        .expect("生成失败");
        for k in [0, nseg - 1] {
            let want_raw = lane_signal(coeffs[k][k].as_ref(), &sweep);
            let g = 10f64.powf(level / 20.0) / peak_abs_slice(&want_raw);
            let got = io::read_wav24_multi(dir.join(&paths[k])).expect("读 WAV 失败");
            for (t, want) in want_raw.iter().enumerate().take(total) {
                let want = want * g;
                let have = got[LANE_PHYS[k]][t];
                assert!(
                    (have - want).abs() < 3e-6,
                    "lane {k} 目标通道 t={t}：solo 必须沿用设计的驱动（{have:.8} vs {want:.8}）"
                );
            }
            assert!((peak_db(&got[LANE_PHYS[k]]) - level).abs() < 0.1);
        }
        assert_eq!(ledger.layout, StimLayout::Solo);
        assert!(!ledger.any_clipped());
        for f in &ledger.files {
            assert!((f.target_peak_dbfs - level).abs() < 0.1);
            assert!(!f.clipped);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 端到端（双布局对比）：`lab stim --mode seq` 默认 solo 成功且账本 layout=solo；`--cancel` 在
    /// 账本 clipped=true 时**以退出码 5 报错**（账本仍写盘），不再静默产出被夹断的激励文件。
    #[test]
    fn seq_stim_cli_defaults_to_solo_and_fails_loudly_when_cancel_clips() {
        let data = temp_stim_dir("cli-e2e");
        let vdir = data.join("v1-test");
        std::fs::create_dir_all(vdir.join("coeff")).expect("建系数目录失败");
        io::write_text(
            vdir.join("version.json"),
            &serde_json::to_string(&json!({
                "id": "v1-test",
                "algo": "linear",
                "params": { "fs": 48000.0 },
            }))
            .unwrap(),
        )
        .expect("写 version.json 失败");
        let args = |extra: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = [
                "--version",
                "v1-test",
                "--sweep-s",
                "0.02",
                "--wake-lead-s",
                "0.05",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let read_meta = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(vdir.join("stim/stim.json")).expect("读不到 stim.json"),
            )
            .expect("stim.json 不是合法 JSON")
        };

        // 默认 = solo：不需要任何抵消系数，应成功；文件可播、不夹断、非目标通道为 0。
        assert_eq!(
            cmd_stim_seq(&data, &args(&[])).expect("solo 生成失败"),
            0,
            "solo 是默认布局，应成功"
        );
        let meta = read_meta();
        assert_eq!(meta["layout"], "solo");
        assert_eq!(meta["scale"]["layout"], "solo");
        assert_eq!(meta["scale"]["any_clipped"], false);
        assert!((meta["measure_offset_s"].as_f64().unwrap() - 0.05).abs() < 1e-9);
        assert_eq!(meta["wake_lead"]["on_target_lane"], true);
        assert_eq!(meta["wake_lead"]["channel"], Value::Null);
        for (k, row) in meta["scale"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_eq!(row["lane"].as_u64().unwrap() as usize, k);
            for key in ["target_peak_dbfs", "global_peak_dbfs", "g_k", "clipped"] {
                assert!(row.get(key).is_some_and(|v| !v.is_null()), "账本缺 {key}");
            }
            assert_eq!(row["clipped"], false);
            assert!((row["target_peak_dbfs"].as_f64().unwrap() - DEFAULT_LEVEL_DBFS).abs() < 0.1);
            assert!(
                (row["target_peak_dbfs"].as_f64().unwrap()
                    - row["global_peak_dbfs"].as_f64().unwrap())
                .abs()
                    < 1e-6
            );
            let chans =
                io::read_wav24_multi(vdir.join(format!("stim/lane{k}.wav"))).expect("读 WAV 失败");
            let mut file_pk = 0.0f64;
            for (c, ch) in chans.iter().enumerate() {
                for v in ch {
                    file_pk = file_pk.max(v.abs());
                }
                if c != LANE_PHYS[k] {
                    assert!(ch.iter().all(|v| *v == 0.0), "solo lane{k} 的 ch{c} 不是 0");
                }
            }
            assert!(
                20.0 * file_pk.log10() <= PLAY_PEAK_CAP_DBFS,
                "solo 文件必须可播"
            );
        }

        // 写 20 条大抵消系数 ⇒ cancel 布局整文件峰值需求爆表：必须退出码 5。
        for k in 0..LANE_PHYS.len() {
            for j in 0..LANE_PHYS.len() {
                if j != k {
                    io::write_f64(vdir.join(format!("coeff/c_{k}_{j}.f64")), &vec![50.0; 32])
                        .expect("写系数失败");
                }
            }
        }
        assert_eq!(
            cmd_stim_seq(&data, &args(&["--cancel"])).expect("cancel 生成失败"),
            5,
            "账本 clipped=true 时必须以退出码 5 报错，而不是静默夹断"
        );
        let meta = read_meta();
        assert_eq!(meta["layout"], "cancel");
        assert_eq!(meta["scale"]["layout"], "cancel");
        assert_eq!(meta["scale"]["any_clipped"], true);
        assert!(
            meta["scale"]["worst_cancel_over_target_db"]
                .as_f64()
                .unwrap()
                > 0.0
        );
        for row in meta["scale"]["files"].as_array().unwrap() {
            assert_eq!(row["clipped"], true);
            assert!(row["cancel_over_target_db"].as_f64().unwrap() > 0.0);
            assert!(
                row["global_peak_dbfs"].as_f64().unwrap()
                    < row["required_peak_dbfs"].as_f64().unwrap(),
                "夹断后 WAV 实测峰值必须低于夹断前需求"
            );
            // 目标通道本身仍是目标电平（逐目标通道归一 行为不变）
            assert!((row["target_peak_dbfs"].as_f64().unwrap() - DEFAULT_LEVEL_DBFS).abs() < 0.1);
        }

        // 互斥：--solo --cancel 必须报错（不是静默选一个）
        assert!(
            cmd_stim_seq(&data, &args(&["--solo", "--cancel"])).is_err(),
            "--solo 与 --cancel 必须互斥"
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 唤醒前导修订 端到端：`lab stim --mode seq` 的 stim.json 记下用户裁定的唤醒前导
    /// （100 Hz / −47.4 dB / 60 dB SPL），且 `--wake-lead-freq-hz` / `--wake-lead-rel-db` 能覆盖。
    ///
    /// 为什么要在 CLI 层验一遍：单测验的是 `WakeLeadSpec`，而口径最终是**写进 stim.json 的那几个数**——
    /// 复核脚本与 plant 侧只看账本。账本与真正生成的波形漂了，真机上就是"以为 60 dB SPL、实际 90"。
    #[test]
    fn seq_stim_ledger_records_100hz_60dbspl_wake_lead_and_overrides() {
        let data = temp_stim_dir("wake-ledger");
        let vdir = data.join("v1-wake");
        std::fs::create_dir_all(&vdir).expect("建版本目录失败");
        io::write_text(
            vdir.join("version.json"),
            &serde_json::to_string(&json!({
                "id": "v1-wake",
                "algo": "linear",
                "params": { "fs": 48000.0 },
            }))
            .unwrap(),
        )
        .expect("写 version.json 失败");
        // 用 0.5 s 前导验电平/频率：默认 6 s 的数值口径由 WakeLeadSpec 的单测覆盖，这里不必写大文件
        let args = |extra: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = ["--version", "v1-wake", "--sweep-s", "0.02"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let read_meta = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(vdir.join("stim/stim.json")).expect("读不到 stim.json"),
            )
            .expect("stim.json 不是合法 JSON")
        };
        let read_lead = |k: usize, off: usize| -> Vec<f64> {
            io::read_wav24_multi(vdir.join(format!("stim/lane{k}.wav"))).expect("读 WAV 失败")
                [LANE_PHYS[k]][..off]
                .to_vec()
        };
        let read_seg = |k: usize, off: usize| -> f64 {
            let chans =
                io::read_wav24_multi(vdir.join(format!("stim/lane{k}.wav"))).expect("读 WAV 失败");
            peak_db(&chans[LANE_PHYS[k]][off..])
        };
        let off = 24_000usize; // 0.5 s @ 48 kHz

        // ① 默认口径：100 Hz / −47.4 dB / −71.9 dBFS / 预测 60.0 dB SPL
        assert_eq!(
            cmd_stim_seq(&data, &args(&["--wake-lead-s", "0.5"])).expect("生成失败"),
            0
        );
        let meta = read_meta();
        let w = &meta["wake_lead"];
        assert_eq!(w["freq_hz"], json!(100.0));
        assert_eq!(w["dur_s"], json!(0.5));
        assert_eq!(w["rel_db"], json!(-47.4));
        assert!((w["level_dbfs"].as_f64().unwrap() - -71.9).abs() < 1e-9);
        assert!((w["predicted_spl_db"].as_f64().unwrap() - 60.0).abs() < 1e-9);
        assert!(w["spl_basis"].as_str().unwrap().contains("131.9"));
        assert_eq!(w["on_target_lane"], true);
        assert_eq!(w["channel"], Value::Null);
        assert!((w["seconds"].as_f64().unwrap() - 0.5).abs() < 1e-12);
        assert!((meta["measure_offset_s"].as_f64().unwrap() - 0.5).abs() < 1e-12);
        for k in 0..LANE_PHYS.len() {
            let lead = read_lead(k, off);
            let f = zero_cross_freq(&lead, 48000.0);
            assert!(
                (f - 100.0).abs() < 0.5,
                "lane {k} 前导 {f:.1} Hz，应 100 Hz"
            );
            let lead_pk = peak_db(&lead);
            assert!(
                (lead_pk - -71.9).abs() < 0.1,
                "lane {k} 前导 {lead_pk:.2} dBFS，应 −71.9"
            );
            assert!(
                lead_pk < read_seg(k, off),
                "lane {k}：前导必须比测量段轻（2026-12-14 事故哨兵）"
            );
        }

        // ② 覆盖频率：80 Hz 生效（账本 + WAV 都要变），电平口径不变
        assert_eq!(
            cmd_stim_seq(
                &data,
                &args(&["--wake-lead-s", "0.5", "--wake-lead-freq-hz", "80"])
            )
            .expect("生成失败"),
            0
        );
        let meta = read_meta();
        assert_eq!(meta["wake_lead"]["freq_hz"], json!(80.0));
        let f = zero_cross_freq(&read_lead(0, off), 48000.0);
        assert!(
            (f - 80.0).abs() < 0.5,
            "--wake-lead-freq-hz 80 没生效（实测 {f:.1} Hz）"
        );
        assert_eq!(meta["wake_lead"]["rel_db"], json!(-47.4));

        // ③ 覆盖相对电平：−40 dB ⇒ −64.5 dBFS ⇒ 预测 67.4 dB SPL
        assert_eq!(
            cmd_stim_seq(
                &data,
                &args(&["--wake-lead-s", "0.5", "--wake-lead-rel-db", "-40"])
            )
            .expect("生成失败"),
            0
        );
        let meta = read_meta();
        assert_eq!(meta["wake_lead"]["rel_db"], json!(-40.0));
        assert!((meta["wake_lead"]["level_dbfs"].as_f64().unwrap() - -64.5).abs() < 1e-9);
        assert!((meta["wake_lead"]["predicted_spl_db"].as_f64().unwrap() - 67.4).abs() < 1e-9);
        assert!((peak_db(&read_lead(0, off)) - -64.5).abs() < 0.1);
        assert_eq!(meta["wake_lead"]["freq_hz"], json!(100.0));

        // ④ --wake-lead-s 0：账本 wake_lead = null、文件里没有前导
        assert_eq!(
            cmd_stim_seq(&data, &args(&["--wake-lead-s", "0"])).expect("生成失败"),
            0
        );
        let meta = read_meta();
        assert_eq!(meta["wake_lead"], Value::Null);
        assert_eq!(meta["measure_offset_s"], json!(0.0));
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 唤醒前导修订：非法的 `--wake-lead-*` 必须是**退出码 2**（用法错误），不能静默取默认。
    ///
    /// 为什么这条重要：唤醒前导是唯一会额外朝着低音炮出声的信号。把 `--wake-lead-rel-db -40` 写成
    /// `abc` 而静默回落默认，产物看起来"按我说的生成了"、实际是另一回事——与 播放增益账本 的
    /// `--play-gain-db` 同一条"不静默"原则。频率越界（0 / 负数 / ≥fs/2）与"比测量段更响"（正值）
    /// 也必须拒，而不是夹一个值后照播。
    #[test]
    fn bad_wake_lead_args_exit_with_code_2() {
        let data = temp_stim_dir("wake-bad");
        let vdir = data.join("v1-wake-bad");
        std::fs::create_dir_all(&vdir).expect("建版本目录失败");
        io::write_text(
            vdir.join("version.json"),
            &serde_json::to_string(&json!({
                "id": "v1-wake-bad",
                "algo": "linear",
                "params": { "fs": 48000.0 },
            }))
            .unwrap(),
        )
        .expect("写 version.json 失败");
        let code = |extra: &[&str]| -> i32 {
            let mut a: Vec<String> = [
                "--data-dir",
                data.to_str().unwrap(),
                "stim",
                "--mode",
                "seq",
                "--version",
                "v1-wake-bad",
                "--sweep-s",
                "0.02",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            a.extend(extra.iter().map(|s| s.to_string()));
            run(&a)
        };
        for extra in [
            // 值不是数 / 不是有限数
            &["--wake-lead-freq-hz", "abc"][..],
            &["--wake-lead-rel-db", "abc"][..],
            &["--wake-lead-s", "abc"][..],
            &["--wake-lead-rel-db", "NaN"][..],
            &["--wake-lead-freq-hz", "inf"][..],
            // 缺值：参数在末尾
            &["--wake-lead-freq-hz"][..],
            &["--wake-lead-rel-db"][..],
            // 缺值：后面紧跟另一个参数（opt 式解析会把下一个参数当值吃掉）
            &["--wake-lead-freq-hz", "--sweep-s"][..],
            &["--wake-lead-rel-db", "--version"][..],
            // 频率必须落在 (0, fs/2)：48 kHz 下 24000 Hz 已经发不出来
            &["--wake-lead-freq-hz", "0"][..],
            &["--wake-lead-freq-hz", "-20"][..],
            &["--wake-lead-freq-hz", "24000"][..],
            // 不许比测量段更响（用户 2026-12-14 裁定）
            &["--wake-lead-rel-db", "3"][..],
        ] {
            assert_eq!(code(extra), 2, "{extra:?} 必须退出码 2（用法错误）");
        }
        // 对照：合法值必须放行（负值、0 = 关），证明上面拒的是值不是参数本身
        assert_eq!(
            code(&[
                "--wake-lead-s",
                "0.05",
                "--wake-lead-freq-hz",
                "80",
                "--wake-lead-rel-db",
                "-40",
            ]),
            0
        );
        assert_eq!(code(&["--wake-lead-s", "0"]), 0);
        let _ = std::fs::remove_dir_all(&data);
    }

    /// 内存法与两遍磁盘法必须写出同样的文件、同样的账本（逐字节 + 逐字段）。
    #[test]
    fn seq_render_memory_and_disk_strategies_agree() {
        let nseg = LANE_PHYS.len();
        let fs = 48000.0;
        let level = -24.5;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.05, 2.0);
        let coeffs = synth_coeffs(nseg, &[1.0, 1.5, 2.0, 3.0, 4.0], &[0.2, 0.4, 0.6, 0.8, 1.0]);
        let total = sweep.len() + 32 - 1 + 16;
        let dir_mem = temp_stim_dir("mem2");
        let dir_disk = temp_stim_dir("disk2");
        let wake = make_wake_lead(fs, 0.25, level + WAKE_LEAD_REL_DB, WAKE_LEAD_FREQ_HZ);
        let (paths_mem, ledger_mem) = render_seq_stim(
            &dir_mem,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            usize::MAX,
            StimLayout::Cancel,
            Some(&wake),
        )
        .expect("内存法生成失败");
        let (paths_disk, ledger_disk) = render_seq_stim(
            &dir_disk,
            fs,
            level,
            &sweep,
            &coeffs,
            total,
            0,
            StimLayout::Cancel,
            Some(&wake),
        )
        .expect("磁盘法生成失败");
        assert_eq!(paths_mem, paths_disk);
        assert_eq!(ledger_mem, ledger_disk);
        for name in &paths_mem {
            let a = std::fs::read(dir_mem.join(name)).expect("读内存法 WAV 失败");
            let b = std::fs::read(dir_disk.join(name)).expect("读磁盘法 WAV 失败");
            assert_eq!(a, b, "两种策略写出的 {} 必须逐字节一致", name);
        }
        // 联合解对角线幅度不同 ⇒ g_k 也不同；两种策略都要一致（上面 assert_eq 已覆盖）
        assert!(
            ledger_mem.files[0].gain != ledger_mem.files[4].gain,
            "用例前提：对角线/抵消不同应产生不同 g_k"
        );
        let left = std::fs::read_dir(&dir_disk).expect("读目录失败").count();
        assert_eq!(
            left, nseg,
            "磁盘法应清掉临时文件，目录里应只剩 {} 个 WAV",
            nseg
        );
        let _ = std::fs::remove_dir_all(&dir_mem);
        let _ = std::fs::remove_dir_all(&dir_disk);
    }

    #[test]
    fn option_parsing_works() {
        let a: Vec<String> = ["--version", "v1-linear-look100", "--lookahead-ms", "100"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(opt(&a, "--version"), Some("v1-linear-look100"));
        assert_eq!(opt_f64(&a, "--lookahead-ms", 0.0), 100.0);
        assert_eq!(opt_f64(&a, "--tail", 7.0), 7.0);
        let (dd, rest) = split_data_dir(
            &["--data-dir", "/tmp/x", "list"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        );
        assert_eq!(dd, PathBuf::from("/tmp/x"));
        assert_eq!(rest, vec!["list".to_string()]);
    }

    #[test]
    fn positional_skips_option_values() {
        let a: Vec<String> = ["--tol", "3", "v1", "v2"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(positional(&a), vec!["v1", "v2"]);
    }

    #[test]
    fn usage_lists_every_subcommand() {
        let u = usage();
        for c in ["list", "design", "stim", "plant", "verify", "compare"] {
            assert!(u.contains(c), "用法里缺 {}", c);
        }
    }

    // ------------------------------------------------------------ plant 录音布局（2026-12-14）

    fn temp_plant_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "khaen-sound-lab-plant-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        dir
    }

    /// 切段只看共同时基：段起点 = base + off·fs；越界部分补零。
    #[test]
    fn cut_segment_uses_common_base_and_pads_tail() {
        let hb: Vec<f64> = (0..1000).map(|i| i as f64).collect();
        assert_eq!(
            cut_segment(&hb, 100, 2.0, 4, 8.0),
            vec![116.0, 117.0, 118.0, 119.0]
        );
        // 段尾超过 hb：补零而不是 panic / 借位
        assert_eq!(
            cut_segment(&hb, 990, 1.0, 4, 8.0),
            vec![998.0, 999.0, 0.0, 0.0]
        );
        // 起点整个越界：全零（由 check_segments_fit 负责在真实流程里报错）
        assert_eq!(cut_segment(&hb, 990, 100.0, 3, 8.0), vec![0.0, 0.0, 0.0]);
    }

    /// 2026-12-14 的故障形态：12 s 的一路一文件录音配默认 5 段偏移 → 必须报错并指向
    /// --single-lane，而不是静默切出零填充尾巴（lane4 曾经正好全零）。
    #[test]
    fn multi_offset_layout_requires_recording_long_enough() {
        let fs = 48000.0;
        let base = 52_369; // 12-14 实测：录音比播放早 1.09 s
        let seg = 32_768;
        let err = check_segments_fit(&SEQ_OFFSETS, base, seg, 12 * 48_000, fs)
            .expect_err("12 s 录音装不下 26 s 起的段")
            .to_string();
        assert!(
            err.contains("--single-lane"),
            "报错必须指向 --single-lane：{}",
            err
        );
        assert!(err.contains("超出录音"), "{}", err);
        // 旧式 30 s 五段录音：装得下
        assert!(check_segments_fit(&SEQ_OFFSETS, base, seg, 30 * 48_000, fs).is_ok());
        // 单路布局（0 s 起一段）：12 s 录音足够
        assert!(check_segments_fit(&[0.0], base, seg, 12 * 48_000, fs).is_ok());
    }

    /// 段电平散布是"布局不符"的直接信号：正常五段不会差 40 dB。
    #[test]
    fn level_spread_db_finds_silent_segments() {
        assert!(level_spread_db(&[-100.0]).is_none());
        let (lo, hi, spread) =
            level_spread_db(&[-100.0, -101.0, -6000.0, -99.0, -100.5]).expect("应有散布");
        assert_eq!((lo, hi), (2, 3));
        assert!(spread > LEVEL_SPREAD_WARN_DB);
        let (_, _, ok_spread) = level_spread_db(&[-100.0, -104.0, -101.0, -99.0, -100.5]).unwrap();
        assert!(ok_spread < LEVEL_SPREAD_WARN_DB);
    }

    #[test]
    fn parse_single_lane_rejects_out_of_range() {
        assert_eq!(parse_single_lane("0").unwrap(), 0);
        assert_eq!(parse_single_lane(" 4 ").unwrap(), 4);
        for bad in ["5", "-1", "x", ""] {
            let e = parse_single_lane(bad).expect_err("必须拒绝");
            assert!(
                e.to_string().contains("--single-lane"),
                "{:?} 的报错要指向 --single-lane：{}",
                bad,
                e
            );
        }
    }

    /// 合成 plant：150 采样延时 + 100 Hz 衰减（幅度与实测同量级）。
    fn synth_plant(amp: f64) -> Vec<f64> {
        let fs = 48000.0;
        let mut h = vec![0.0f64; 150 + 400];
        for i in 0..400 {
            let t = i as f64 / fs;
            h[150 + i] = amp * (-t / 0.05).exp() * (2.0 * PI * 100.0 * t).sin();
        }
        h
    }

    /// 扫频 ⊛ plant（= 录音里该段的内容）。
    fn sweep_conv(sweep: &[f64], h: &[f64]) -> Vec<f64> {
        let n = sweep.len() + h.len() - 1;
        Fft::new(next_pow2(n)).convolve(sweep, h, n)
    }

    fn test_sweep() -> Vec<f64> {
        make_sweep(48000.0, SWEEP_BAND.0, SWEEP_BAND.1, 0.25, 2.0)
    }

    /// 合成"一路一文件"录音：录音比播放早 lead 采样，测量段自 0 s 起。
    /// 返回（录音样本、真 plant）。
    fn synth_single_lane_rec(lead: usize, amp: f64) -> (Vec<f64>, Vec<f64>) {
        let h = synth_plant(amp);
        let conv = sweep_conv(&test_sweep(), &h);
        // 录音要比"段长"长：base 在直达声处，切一段 32768 采样必须落在录音内。
        let mut rec = vec![0.0f64; lead + conv.len() + 40_000];
        rec[lead..lead + conv.len()].copy_from_slice(&conv);
        (rec, h)
    }

    fn write_mono_wav(dir: &Path, name: &str, rec: &[f64]) -> PathBuf {
        let p = dir.join(name);
        io::write_wav24_multi(&p, &[rec.to_vec()], 48_000).expect("写 WAV 失败");
        p
    }

    /// 单路录音（段自 0 s）必须切出它自己的 plant：
    /// 起振落在 pre，带内幅度与真 plant 同量级——而不是像旧实现那样从 6.5 s 之后去切。
    #[test]
    fn single_lane_recording_recovers_its_own_plant() {
        let p = LabParams::default();
        let lead = (0.2 * p.fs) as usize; // 录音比播放早 0.2 s
        let (rec, _) = synth_single_lane_rec(lead, 1e-4);
        let dir = temp_plant_dir("single");
        let wav = write_mono_wav(&dir, "lane1.wav", &rec);

        let m = measure_one_lane(
            &wav,
            &make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.25, 2.0),
            &p,
            0.0,
            DECONV_BAND,
            PLANT_BAND,
            FIR_TAPS,
            p.pre(),
        )
        .expect("单路解析失败");
        // 真 plant 的峰落在 lead + 270 采样（h[150..] 里 |h| 的最大点）→ 段内应在 pre 附近
        let peak = crate::dsp::argmax_abs(&m.seg);
        assert!(
            (peak as isize - p.pre() as isize).abs() <= 120,
            "段内峰应在 PRE={} 附近，实测 {}",
            p.pre(),
            peak
        );
        // 幅度：与"真 plant 放在段内 pre 处"的 RMS 一致（容差 1 dB）
        let mut want = vec![0.0f64; p.seg];
        let (_, h) = synth_single_lane_rec(lead, 1e-4);
        let rel = p.pre().saturating_sub(peak); // 真 plant 的起点相对段起点
        for (i, v) in h.iter().enumerate() {
            if rel + i < want.len() {
                want[rel + i] = *v;
            }
        }
        let d = seg_level_db(&m.seg) - seg_level_db(&want);
        assert!(d.abs() < 1.0, "带内幅度差 {:.2} dB（应 <1 dB）", d);
        // 电平必须是个有限负数，不是 -6000（全零）那种假数据
        assert!(m.level_db.is_finite() && m.level_db > -300.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一盘录音用旧的 5 段布局去切必须失败（这就是 2026-12-14 的故障）；
    /// 用 --single-lane 的切法才拿到正确的段。
    #[test]
    fn multi_offset_on_single_lane_recording_is_refused() {
        let p = LabParams::default();
        let lead = (0.2 * p.fs) as usize;
        let (rec, _) = synth_single_lane_rec(lead, 1e-4);
        let dir = temp_plant_dir("refuse");
        let wav = write_mono_wav(&dir, "lane0.wav", &rec);
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.25, 2.0);
        let err = measure_segs(
            &wav,
            &sweep,
            &p,
            &SEQ_OFFSETS,
            DECONV_BAND,
            PLANT_BAND,
            FIR_TAPS,
            p.pre(),
        )
        .err()
        .expect("0.55 s 的录音装不下 5 段")
        .to_string();
        assert!(err.contains("--single-lane"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧式"一份录音 5 段分列"仍要能用：两段落在各自偏移上，段内起振都在 PRE，
    /// 电平比 = plant 幅度比。
    #[test]
    fn multi_offset_recording_cuts_each_segment_at_its_offset() {
        let p = LabParams::default();
        let fs = p.fs;
        let lead = (0.2 * fs) as usize;
        let gap = (0.15 * fs) as usize; // 第二段比第一段晚 0.15 s
        let second_off_s = gap as f64 / fs;
        let sweep = test_sweep();
        let c1 = sweep_conv(&sweep, &synth_plant(1e-4));
        let c2 = sweep_conv(&sweep, &synth_plant(3e-5)); // 比第一段低 10.46 dB
        let mut rec = vec![0.0f64; lead + gap + c2.len() + 40_000];
        rec[lead..lead + c1.len()].copy_from_slice(&c1);
        rec[lead + gap..lead + gap + c2.len()].copy_from_slice(&c2);
        let dir = temp_plant_dir("multi");
        let wav = write_mono_wav(&dir, "rec.wav", &rec);
        let m = measure_segs(
            &wav,
            &sweep,
            &p,
            &[0.0, second_off_s],
            DECONV_BAND,
            PLANT_BAND,
            FIR_TAPS,
            p.pre(),
        )
        .expect("旧式 2 段录音解析失败");
        assert_eq!(m.segs.len(), 2);
        for (k, seg) in m.segs.iter().enumerate() {
            let peak = crate::dsp::argmax_abs(seg);
            assert!(
                (peak as isize - p.pre() as isize).abs() <= 120,
                "第 {} 段峰应在 PRE 附近，实测 {}",
                k,
                peak
            );
        }
        let d = m.levels_db[0] - m.levels_db[1];
        assert!(
            (d - 20.0 * (1.0f64 / 0.3).log10()).abs() < 1.0,
            "两段电平差 {:.2} dB（应 ≈ {:.2}）",
            d,
            20.0 * (1.0f64 / 0.3).log10()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 单路布局的账本按 lane 做 upsert：5 次运行凑齐 plant_0..4，同 lane 重跑覆盖自己。
    #[test]
    fn lane_measure_upsert_accumulates_five_lanes() {
        let p = LabParams::default();
        let dir = temp_plant_dir("upsert");
        io::write_f64(dir.join("plant_0.f64"), &[1.0, 2.0, 3.0]).unwrap();
        // 本次运行用的账本：stim 写 −24.5 dBFS、播放端 −37 dB（声压闸门 闸门后的真实形态）
        let drive = PlantDrive {
            play_gain_db: -37.0,
            target_peak_dbfs: Some(-24.5),
            ..PlantDrive::default()
        };
        let mk = |k: usize, rec: &str| {
            json!({
                "lane": k, "phys": LANE_PHYS[k], "recording": rec,
                "onset_ms": 1.0, "level_dbfs": -100.0,
                "play_gain_db": drive.play_gain_db,
            })
        };
        let meta =
            upsert_lane_measure(&dir, "t", &p, p.pre(), "sha", mk(0, "a.wav"), &drive).unwrap();
        assert_eq!(meta["ready_lanes"], json!([0]));
        assert_eq!(meta["missing_lanes"], json!([1, 2, 3, 4]));
        assert_eq!(meta["layout"], "single_lane_per_file");
        // 播放增益账本（播放增益账本）：顶层 plant_scale 与逐 lane 都要写
        assert_eq!(meta["plant_scale"]["play_gain_db"], json!(-37.0));
        assert_eq!(meta["plant_scale"]["drive_dbfs"], json!(-61.5));
        assert_eq!(meta["lanes"][0]["play_gain_db"], json!(-37.0));

        // 再跑 lane 0（新录音）应覆盖而不是追加
        let meta =
            upsert_lane_measure(&dir, "t", &p, p.pre(), "sha", mk(0, "b.wav"), &drive).unwrap();
        assert_eq!(meta["runs"].as_array().unwrap().len(), 1);
        assert_eq!(meta["runs"][0]["recording"], "b.wav");

        io::write_f64(dir.join("plant_1.f64"), &[1.0]).unwrap();
        let meta =
            upsert_lane_measure(&dir, "t", &p, p.pre(), "sha", mk(1, "c.wav"), &drive).unwrap();
        assert_eq!(meta["ready_lanes"], json!([0, 1]));
        assert_eq!(meta["missing_lanes"], json!([2, 3, 4]));

        // 播放增益账本 之前写的 run 没有 play_gain_db ⇒ lanes[] 记 null，不拿本次的值冒充
        let old = json!({
            "lane": 2, "phys": LANE_PHYS[2], "recording": "old.wav",
            "onset_ms": 1.0, "level_dbfs": -100.0,
        });
        let meta = upsert_lane_measure(&dir, "t", &p, p.pre(), "sha", old, &drive).unwrap();
        let lane2 = meta["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["lane"] == json!(2))
            .cloned()
            .expect("lanes 里应有 lane 2");
        assert!(
            lane2["play_gain_db"].is_null(),
            "老 run 的播放增益未知，不许拿本次的值冒充：{lane2}"
        );
        // 兼容字段：plants 固定 5 项、present 标出谁在
        let plants = meta["plants"].as_array().unwrap();
        assert_eq!(plants.len(), LANE_PHYS.len());
        assert_eq!(plants[0]["present"], json!(true));
        assert_eq!(plants[2]["present"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------ plant 绝对标度 vs 激励电平（2026-12-14 审计）

    /// 一段已知 plant `h` 按给定激励电平（dBFS；参考 sweep 峰值归一 1.0）录音：
    /// 录音内容 = 10^(drive_db/20) · (sweep ⊛ h)。
    fn synth_lane_rec_at_drive(lead: usize, h: &[f64], drive_db: f64) -> Vec<f64> {
        let a = 10f64.powf(drive_db / 20.0);
        let conv = sweep_conv(&test_sweep(), h);
        let mut rec = vec![0.0f64; lead + conv.len() + 40_000];
        for (i, v) in conv.iter().enumerate() {
            rec[lead + i] = a * v;
        }
        rec
    }

    /// 把已知 plant 按段内峰值对齐塞进一个段长缓冲，返回它的段内 RMS 电平（dB）——
    /// 用来和反卷积结果比绝对幅度（与 single_lane_recording_recovers_its_own_plant 同口径）。
    fn placed_plant_level(p: &LabParams, seg: &[f64], h: &[f64]) -> f64 {
        let peak = crate::dsp::argmax_abs(seg);
        let rel = p.pre().saturating_sub(peak);
        let mut want = vec![0.0f64; p.seg];
        for (i, v) in h.iter().enumerate() {
            if rel + i < want.len() {
                want[rel + i] = *v;
            }
        }
        seg_level_db(&want)
    }

    /// 问题 1/3 的合成判据：反卷积只除掉扫频**形状**、**不除**驱动**电平**。
    ///
    /// 同一个真 plant `h`，用 −24.5 与 −30.5 dBFS 两种激励各录一次：
    /// ① 每次恢复值都必须 ≈ 10^(drive/20)·h（不是 h 本身）；
    /// ② 两次 plant 的幅度差必须 ≈ 激励电平差 6.00 dB —— 这就是"跨会话直接比 plant 会得到
    ///   假路径差"的量化形式，也是先归一 plant × 10^(−(target−REF)/20) 的依据。
    #[test]
    fn plant_keeps_the_stimulus_level_so_cross_session_needs_normalisation() {
        let p = LabParams::default();
        let sweep = test_sweep();
        let h = synth_plant(1e-4);
        let mut levels = Vec::new();
        for (idx, drive_db) in [-24.5f64, -30.5].iter().enumerate() {
            let lead = (0.2 * p.fs) as usize;
            let rec = synth_lane_rec_at_drive(lead, &h, *drive_db);
            let dir = temp_plant_dir(&format!("drive-{idx}"));
            let wav = write_mono_wav(&dir, "lane0.wav", &rec);
            let m = measure_one_lane(
                &wav,
                &sweep,
                &p,
                0.0,
                DECONV_BAND,
                PLANT_BAND,
                FIR_TAPS,
                p.pre(),
            )
            .expect("单路解析失败");
            let a = 10f64.powf(*drive_db / 20.0);
            let scaled: Vec<f64> = h.iter().map(|v| v * a).collect();
            let d = seg_level_db(&m.seg) - placed_plant_level(&p, &m.seg, &scaled);
            assert!(
                d.abs() < 1.0,
                "激励 {drive_db:.1} dBFS：恢复的 plant 应 = 10^(drive/20)×h（差 {d:.2} dB）"
            );
            levels.push(seg_level_db(&m.seg));
            let _ = std::fs::remove_dir_all(&dir);
        }
        let d = levels[0] - levels[1];
        assert!(
            (d - 6.0).abs() < 0.5,
            "两种激励电平的 plant 差 {d:.2} dB（应 ≈ 6.00 dB = 电平差；跨会话比 plant 必须先归一）"
        );
    }

    /// 播放增益账本 验收：归一公式自洽——两次采集**只差 play_gain_db**（−24.5 dBFS 直采 vs −61.5 dBFS
    /// = 同一 stim 加 −37 dB 播放增益），按产物账本归一后 plant 峰值相对差 < 1e-9。
    ///
    /// 账本里的两个数不是手写的：`--play-gain-db` 与 stim.json 经 [`plant_drive`] 解析，再由
    /// [`plant_scale_json`] 写成 measure.json 的 `play_gain_db` / `drive_dbfs`——与 `cmd_plant`
    /// 写产物同一条路径。数值部分走真实 `deconvolve` + `bandpass`。
    ///
    /// 为什么不经 WAV：24 bit PCM 在 −61.5 dBFS 上的量化噪声相对幅度约 1e-4，足以把 1e-9 判据
    /// 淹掉——那是**测试夹具**的限制，不是库的限制（WAV 全链路与"数值一字节不改"由
    /// plant_records_play_gain_and_drive_level_in_the_ledger 守）。
    #[test]
    fn normalising_by_the_recorded_ledger_cancels_play_gain() {
        let dir = temp_plant_dir("norm");
        let vdir = dir.join("v1");
        std::fs::create_dir_all(vdir.join("stim")).expect("建 stim 目录失败");
        io::write_text(
            vdir.join("stim/stim.json"),
            &serde_json::to_string(&json!({
                "layout": "solo",
                "mode": "per_column",
                "measure_offset_s": 0.0,
                "scale": {
                    "mode": "per_target_lane",
                    "target_peak_dbfs": -24.5,
                    "files": [{"lane": 0, "g_k": 1.0}],
                },
            }))
            .unwrap(),
        )
        .expect("写 stim.json 失败");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        // 两次采集的唯一差别：播放端增益（声压闸门 闸门后真实采集的形态）
        let d0 = plant_drive(&dir, &s(&["--version", "v1"]), None).expect("plant_drive 失败");
        let d1 = plant_drive(
            &dir,
            &s(&["--version", "v1", "--play-gain-db", "-37"]),
            None,
        )
        .expect("plant_drive 失败");
        assert_eq!(d0.drive_dbfs(), Some(-24.5));
        assert_eq!(d1.drive_dbfs(), Some(-61.5));

        let fs = LabParams::default().fs;
        let sweep = test_sweep();
        let h = synth_plant(1e-4);
        let conv = sweep_conv(&sweep, &h);
        let ref_dbfs = -24.5;
        let mut raw = Vec::new();
        let mut norm = Vec::new();
        for d in [&d0, &d1] {
            // 录音 = 10^(真实驱动/20)·(sweep ⊛ h)：反卷积照样只除扫频形状、不除电平
            let a = 10f64.powf(d.drive_dbfs().unwrap() / 20.0);
            let rec: Vec<f64> = conv.iter().map(|v| a * v).collect();
            let plant = bandpass(
                &deconvolve(&rec, &sweep, fs, DECONV_BAND),
                PLANT_BAND.0,
                PLANT_BAND.1,
                FIR_TAPS,
                fs,
            );
            raw.push(plant[crate::dsp::argmax_abs(&plant)]);
            // 账本口径：REF 任取（这里取建议值 −24.5）
            let ledger = plant_scale_json(d.play_gain_db, d.drive_dbfs());
            let drive = ledger["drive_dbfs"].as_f64().expect("drive_dbfs 必须落盘");
            let n: Vec<f64> = plant
                .iter()
                .map(|v| v * 10f64.powf(-(drive - ref_dbfs) / 20.0))
                .collect();
            norm.push(n[crate::dsp::argmax_abs(&n)]);
        }
        let rel = (norm[0] - norm[1]).abs() / norm[0].abs().max(norm[1].abs()).max(1e-300);
        assert!(
            rel < 1e-9,
            "账本归一后两次 plant 仍差 {rel:e}（应 < 1e-9；{:.6e} vs {:.6e}）",
            norm[0],
            norm[1]
        );
        // 不归一就差 −37 dB：这正是"后半截没落盘"时跨会话看到的假缺口
        let gap = 20.0 * (raw[1] / raw[0]).log10();
        assert!(
            (gap - -37.0).abs() < 1e-6,
            "未归一时两次 plant 差 {gap:.6} dB（应 ≈ −37 = 播放增益，即以前漏记的那半截）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 问题 2/4：measure.json 必须记下当次采集的激励账本（target_peak_dbfs / measure_offset_s），
    /// 且**只加字段、不改数值**——给不给账本，plant_*.f64 逐字节一致。
    #[test]
    fn plant_measure_ledger_adds_fields_without_changing_plant_values() {
        let p = LabParams::default();
        let dir = temp_plant_dir("ledger");
        let sweep = test_sweep();
        io::write_f64(dir.join("sweep.f64"), &sweep).expect("写 sweep 失败");
        // 版本目录：stim.json 的 scale 段 = 当次采集真实的驱动电平账本
        let vdir = dir.join("v1");
        std::fs::create_dir_all(vdir.join("stim")).expect("建 stim 目录失败");
        io::write_text(
            vdir.join("stim/stim.json"),
            &serde_json::to_string(&json!({
                "schema": "khaen-sound-lab/stim/v1",
                "layout": "solo",
                "mode": "per_column",
                "level_dbfs": -24.5,
                "measure_offset_s": 0.0,
                "scale": {
                    // 逐目标通道归一 起的口径：target_peak_dbfs = 目标通道测量段峰值（读它才不差 30 dB）
                    "mode": "per_target_lane",
                    "target_peak_dbfs": -24.5,
                    "measure_offset_s": 0.0,
                    "files": [{"lane": 0, "g_k": 0.0596402}],
                },
            }))
            .unwrap(),
        )
        .expect("写 stim.json 失败");
        let lead = (0.2 * p.fs) as usize;
        let rec = synth_lane_rec_at_drive(lead, &synth_plant(1e-4), -24.5);
        let wav = write_mono_wav(&dir, "lane0.wav", &rec);
        let sweep_path = dir.join("sweep.f64");
        let args = |tag: &str, extra: &[&str]| -> Vec<String> {
            let mut a: Vec<String> = vec![
                "--wav".to_string(),
                wav.display().to_string(),
                "--tag".to_string(),
                tag.to_string(),
                "--single-lane".to_string(),
                "0".to_string(),
                "--sweep".to_string(),
                sweep_path.display().to_string(),
            ];
            a.extend(extra.iter().map(|s| s.to_string()));
            a
        };
        assert_eq!(
            cmd_plant(&dir, &args("with-ledger", &["--version", "v1"])).expect("plant 失败"),
            0
        );
        assert_eq!(
            cmd_plant(&dir, &args("no-ledger", &[])).expect("plant 失败"),
            0
        );

        let read = |tag: &str| -> Value {
            let t = std::fs::read_to_string(dir.join("plants").join(tag).join("measure.json"))
                .expect("读 measure.json 失败");
            serde_json::from_str(&t).expect("measure.json 不是合法 JSON")
        };
        let j = read("with-ledger");
        // 当次激励电平与测量段起点都落盘（问题 2 的答案：现在能据 measure.json 归一）
        assert!(
            (j["stim"]["target_peak_dbfs"].as_f64().unwrap() - -24.5).abs() < 1e-12,
            "measure.json 缺 stim.target_peak_dbfs：{j}"
        );
        assert_eq!(j["stim"]["measure_offset_s"].as_f64().unwrap(), 0.0);
        assert_eq!(j["stim"]["source"], "stim.json.scale");
        assert_eq!(j["stim"]["stim_version"], "v1");
        assert_eq!(j["stim"]["layout"], "solo");
        assert_eq!(j["stim"]["mode"], "per_column");
        // 只认 per_target_lane 口径：逐路标度改动/旧common口径 的 scale 段同名字段是"整文件峰值"口径
        assert_eq!(j["stim"]["scale_mode"], "per_target_lane");
        assert!((j["stim"]["g_k"].as_f64().unwrap() - 0.0596402).abs() < 1e-12);
        // 每路各自的账本也在（5 次运行可能来自不同 stim 版本）
        assert!((j["runs"][0]["stim"]["target_peak_dbfs"].as_f64().unwrap() - -24.5).abs() < 1e-12);
        // 判据随产物走：plant 含激励电平、跨会话必须归一
        assert_eq!(j["plant_scale"]["includes_drive_level"], true);
        assert!(j["plant_scale"]["cross_session"]
            .as_str()
            .unwrap()
            .contains("plant_norm"));

        // 只加字段、不改数值：有账本 / 没账本的 plant_0.f64 必须逐字节一致
        let with_ledger = std::fs::read(dir.join("plants/with-ledger/plant_0.f64"))
            .expect("读 plant_0 失败（有账本）");
        let no_ledger = std::fs::read(dir.join("plants/no-ledger/plant_0.f64"))
            .expect("读 plant_0 失败（无账本）");
        assert_eq!(with_ledger, no_ledger, "写账本字段不许改 plant 的数值");

        // 没有账本时 target_peak_dbfs 记 null，不猜
        let j2 = read("no-ledger");
        assert!(j2["stim"]["target_peak_dbfs"].is_null());
        assert_eq!(j2["stim"]["source"], "none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 播放增益账本 验收：`--play-gain-db` 必须落进 measure.json 的账本，且**一个字节都不改 plant 数值**。
    ///
    /// 现场数字：stim 的 target 是 −24.5 dBFS，声压闸门 的声压闸门逼出 −37 dB 播放增益 ⇒ 真实驱动
    /// = −61.5 dBFS。旧账本口径 的账本只记了 target，归一公式只对上前半截，剩下 37 dB 仍留在 plant 里。
    #[test]
    fn plant_records_play_gain_and_drive_level_in_the_ledger() {
        let p = LabParams::default();
        let dir = temp_plant_dir("play-gain");
        let sweep = test_sweep();
        io::write_f64(dir.join("sweep.f64"), &sweep).expect("写 sweep 失败");
        let vdir = dir.join("v1");
        std::fs::create_dir_all(vdir.join("stim")).expect("建 stim 目录失败");
        io::write_text(
            vdir.join("stim/stim.json"),
            &serde_json::to_string(&json!({
                "schema": "khaen-sound-lab/stim/v1",
                "layout": "solo",
                "mode": "per_column",
                "level_dbfs": -24.5,
                "measure_offset_s": 0.0,
                "scale": {
                    "mode": "per_target_lane",
                    "target_peak_dbfs": -24.5,
                    "measure_offset_s": 0.0,
                    "files": [{"lane": 0, "g_k": 0.0596402}],
                },
            }))
            .unwrap(),
        )
        .expect("写 stim.json 失败");
        let lead = (0.2 * p.fs) as usize;
        let rec = synth_lane_rec_at_drive(lead, &synth_plant(1e-4), -24.5);
        let wav = write_mono_wav(&dir, "lane0.wav", &rec);
        let sweep_path = dir.join("sweep.f64");
        let args = |tag: &str, extra: &[&str]| -> Vec<String> {
            let mut a: Vec<String> = vec![
                "--wav".to_string(),
                wav.display().to_string(),
                "--tag".to_string(),
                tag.to_string(),
                "--single-lane".to_string(),
                "0".to_string(),
                "--sweep".to_string(),
                sweep_path.display().to_string(),
            ];
            a.extend(extra.iter().map(|s| s.to_string()));
            a
        };
        // 同一份录音、同一个 stim，只差播放增益：账本必须记下后者
        assert_eq!(
            cmd_plant(
                &dir,
                &args("gain-37", &["--version", "v1", "--play-gain-db", "-37"])
            )
            .expect("plant 失败"),
            0
        );
        assert_eq!(
            cmd_plant(&dir, &args("gain-0", &["--version", "v1"])).expect("plant 失败"),
            0
        );

        let read = |tag: &str| -> Value {
            let t = std::fs::read_to_string(dir.join("plants").join(tag).join("measure.json"))
                .expect("读 measure.json 失败");
            serde_json::from_str(&t).expect("measure.json 不是合法 JSON")
        };
        let j = read("gain-37");
        // ① plant_scale 两个新字段（验收数字：−37 与 −61.5）
        assert_eq!(j["plant_scale"]["play_gain_db"], json!(-37.0));
        assert!(
            (j["plant_scale"]["drive_dbfs"].as_f64().unwrap() - -61.5).abs() < 1e-12,
            "drive_dbfs 应 = target(−24.5) + play(−37) = −61.5，实际 {}",
            j["plant_scale"]["drive_dbfs"]
        );
        // ② 激励账本实体（stim）也带上，否则 runs[] 里的历史记录读不到（顶层只存本次）
        assert_eq!(j["stim"]["play_gain_db"], json!(-37.0));
        assert!((j["stim"]["drive_dbfs"].as_f64().unwrap() - -61.5).abs() < 1e-12);
        assert_eq!(j["runs"][0]["play_gain_db"], json!(-37.0));
        // ③ 每条 lane 也记（一路一文件布局是 5 次独立运行，不假设相同）
        assert_eq!(j["lanes"][0]["play_gain_db"], json!(-37.0));
        // ④ 归一公式随产物走：必须出现 play_gain_db 与 drive_dbfs 两处口径
        let cs = j["plant_scale"]["cross_session"].as_str().unwrap();
        assert!(cs.contains("target_peak_dbfs + play_gain_db"), "{cs}");
        assert!(cs.contains("drive_dbfs"), "{cs}");
        assert!(cs.contains("plant_norm"), "{cs}");
        // ⑤ 顶层这两个数归属于"本次写入的那一路"——一路一文件是 5 次运行凑的，必须写明
        let pg = j["plant_scale"]["play_gain_note"].as_str().unwrap();
        assert!(pg.contains("lanes[].play_gain_db"), "{pg}");

        // 不给参数 ⇒ 0.0，drive 就是 target 本身（与 旧账本口径 的产物同解）
        let j0 = read("gain-0");
        assert_eq!(j0["plant_scale"]["play_gain_db"], json!(0.0));
        assert!(
            (j0["plant_scale"]["drive_dbfs"].as_f64().unwrap() - -24.5).abs() < 1e-12,
            "不传 --play-gain-db 时 drive_dbfs 应 = −24.5"
        );
        assert_eq!(j0["stim"]["play_gain_db"], json!(0.0));
        assert_eq!(j0["lanes"][0]["play_gain_db"], json!(0.0));

        // 只加账本字段、不改反卷积：两个 tag 的 plant_0.f64 必须逐字节一致
        let a = std::fs::read(dir.join("plants/gain-37/plant_0.f64")).expect("读 plant（−37）失败");
        let b = std::fs::read(dir.join("plants/gain-0/plant_0.f64")).expect("读 plant（0 dB）失败");
        assert_eq!(a, b, "--play-gain-db 只许记账，不许改 plant 的数值");
        assert_eq!(j["sweep_sha256"], j0["sweep_sha256"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 非法 `--play-gain-db` 必须是**退出码 2**（用法错误），不能静默当 0 dB。
    ///
    /// 为什么这条重要：把 −37 dB 的采集记成 0 dB，产物看起来"有账本、可归一"，实际差 37 dB——
    /// 比没记账更难发现（旧账本口径 的「不猜」同一原则）。所以非法值走 `bail!` ⇒ `run()` 的 2。
    #[test]
    fn bad_play_gain_db_exits_with_code_2() {
        let p = LabParams::default();
        let dir = temp_plant_dir("play-gain-bad");
        io::write_f64(dir.join("sweep.f64"), &test_sweep()).expect("写 sweep 失败");
        let rec = synth_lane_rec_at_drive((0.2 * p.fs) as usize, &synth_plant(1e-4), -24.5);
        let wav = write_mono_wav(&dir, "lane0.wav", &rec);
        let sweep_path = dir.join("sweep.f64");
        let code = |extra: &[&str]| -> i32 {
            let mut a: Vec<String> = vec![
                "--data-dir".to_string(),
                dir.display().to_string(),
                "plant".to_string(),
                "--wav".to_string(),
                wav.display().to_string(),
                "--tag".to_string(),
                "bad".to_string(),
                "--single-lane".to_string(),
                "0".to_string(),
                "--sweep".to_string(),
                sweep_path.display().to_string(),
            ];
            a.extend(extra.iter().map(|s| s.to_string()));
            run(&a)
        };
        for extra in [
            &["--play-gain-db", "abc"][..],
            &["--play-gain-db", ""][..],
            &["--play-gain-db", "NaN"][..],
            &["--play-gain-db", "inf"][..],
            // 缺参：参数在末尾
            &["--play-gain-db"][..],
            // 缺参：紧跟另一个参数（不能被当成值吃掉）
            &["--play-gain-db", "--version"][..],
        ] {
            assert_eq!(code(extra), 2, "{extra:?} 必须退出码 2（用法错误）");
        }
        // 对照：合法值（含负值）必须放行，证明上面拒的是值不是参数本身
        assert_eq!(code(&["--play-gain-db", "-37"]), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧布局（一份录音 5 段分列）也要**逐 lane** 记播放增益：同一份录音只有一次播放、五段同值，
    /// 但仍然逐条写明，不靠读者从顶层 plant_scale 推；目标电平未知时 drive_dbfs 记 null 而
    /// play_gain_db 照样有值（未知的是 target，不是增益）。
    #[test]
    fn multi_offset_layout_records_play_gain_per_lane() {
        let p = LabParams::default();
        let dir = temp_plant_dir("play-gain-multi");
        let sweep = test_sweep();
        // 2 s 扫频 + 0.2 s 余量：五段互不重叠，装进 10 s 录音（与旧 seq 布局同形，只是更短）
        let offsets = [0.0f64, 2.2, 4.4, 6.6, 8.8];
        let lead = (0.2 * p.fs) as usize;
        let conv = sweep_conv(&sweep, &synth_plant(1e-4));
        // 五段逐段降 10%：真实五路的响应本来就不一样；而**完全相同的副本会让共同时基落在哪一段**
        // 由 FFT 舍入决定（实测 0.2 s 与 2.4 s 两段只差 1e-5 相对幅度，基线就飘到第二段）。
        let mut rec = vec![0.0f64; (10.0 * p.fs) as usize];
        for (k, off) in offsets.iter().enumerate() {
            let start = lead + (off * p.fs) as usize;
            let a = 1.0 - 0.1 * k as f64;
            for (i, v) in conv.iter().enumerate() {
                rec[start + i] += a * v;
            }
        }
        let wav = write_mono_wav(&dir, "rec.wav", &rec);
        io::write_f64(dir.join("sweep.f64"), &sweep).expect("写 sweep 失败");
        let offsets_arg = offsets
            .iter()
            .map(|v| format!("{v}"))
            .collect::<Vec<_>>()
            .join(",");
        let code = |extra: &[&str]| -> i32 {
            let mut a: Vec<String> = vec![
                "--data-dir".to_string(),
                dir.display().to_string(),
                "plant".to_string(),
                "--wav".to_string(),
                wav.display().to_string(),
                "--tag".to_string(),
                "multi".to_string(),
                "--sweep".to_string(),
                dir.join("sweep.f64").display().to_string(),
                "--offsets".to_string(),
                offsets_arg.clone(),
            ];
            a.extend(extra.iter().map(|s| s.to_string()));
            run(&a)
        };
        // ① 目标电平显式给出 ⇒ drive = −24.5 + (−37) = −61.5
        assert_eq!(
            code(&["--target-peak-dbfs", "-24.5", "--play-gain-db", "-37"]),
            0
        );
        let read = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(dir.join("plants/multi/measure.json"))
                    .expect("读 measure.json 失败"),
            )
            .expect("measure.json 不是合法 JSON")
        };
        let j = read();
        assert_eq!(j["layout"], "multi_offset");
        assert_eq!(j["plant_scale"]["play_gain_db"], json!(-37.0));
        assert!(
            (j["plant_scale"]["drive_dbfs"].as_f64().unwrap() - -61.5).abs() < 1e-12,
            "drive_dbfs 应 = −61.5，实际 {}",
            j["plant_scale"]["drive_dbfs"]
        );
        let lanes = j["lanes"].as_array().expect("lanes 必须是数组");
        assert_eq!(lanes.len(), LANE_PHYS.len());
        for (k, lane) in lanes.iter().enumerate() {
            assert_eq!(
                lane["play_gain_db"],
                json!(-37.0),
                "lane {k} 没记播放增益（多 lane 也逐条写）"
            );
        }
        // ② 目标电平未知（没 --version / --target-peak-dbfs）⇒ drive null，但增益照样记
        assert_eq!(code(&["--play-gain-db", "-37"]), 0);
        let j = read();
        assert!(j["plant_scale"]["drive_dbfs"].is_null(), "{j}");
        assert_eq!(j["plant_scale"]["play_gain_db"], json!(-37.0));
        assert!(j["stim"]["target_peak_dbfs"].is_null());
        assert_eq!(j["stim"]["play_gain_db"], json!(-37.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 账本收集的优先级与"不猜"：显式参数 > stim.json；老 stim.json（没有 scale 段）不拿
    /// level_dbfs 冒充目标通道电平，只记 null + note（12-12 的教训是"猜系数重标定"）。
    #[test]
    fn plant_drive_ledger_prefers_explicit_args_and_never_guesses() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let dir = temp_plant_dir("drive-ledger");
        // 1) 什么都没有：offset 0、电平未知、来源 none
        let d = plant_drive(&dir, &s(&[]), Some(0)).expect("plant_drive 失败");
        assert_eq!(d.measure_offset_s, 0.0);
        // 没给 --play-gain-db ⇒ 0.0（旧脚本行为）；目标电平未知 ⇒ drive_dbfs 也 null（不猜）
        assert_eq!(d.play_gain_db, 0.0);
        assert!(d.drive_dbfs().is_none());
        assert!(d.to_json()["drive_dbfs"].is_null());
        assert!(d.target_peak_dbfs.is_none());
        assert_eq!(d.source, "none");
        assert!(d.to_json()["target_peak_dbfs"].is_null());

        // 2) --version 读到 scale 段：电平 / offset / g_k / layout / mode 全抄过来
        let vdir = dir.join("v2");
        std::fs::create_dir_all(vdir.join("stim")).expect("建 stim 目录失败");
        io::write_text(
            vdir.join("stim/stim.json"),
            &serde_json::to_string(&json!({
                "layout": "solo",
                "mode": "joint_matrix_5x5",
                "measure_offset_s": 6.0,
                "scale": {"mode": "per_target_lane", "target_peak_dbfs": -24.5, "files": [
                    {"lane": 0, "g_k": 0.5}, {"lane": 1, "g_k": 0.25}
                ]},
            }))
            .unwrap(),
        )
        .expect("写 stim.json 失败");
        let d = plant_drive(&dir, &s(&["--version", "v2"]), Some(1)).expect("plant_drive 失败");
        assert!((d.target_peak_dbfs.unwrap() - -24.5).abs() < 1e-12);
        // 目标电平已知 + 没给播放增益 ⇒ drive_dbfs = target + 0
        assert_eq!(d.play_gain_db, 0.0);
        assert!((d.drive_dbfs().unwrap() - -24.5).abs() < 1e-12);
        assert_eq!(d.measure_offset_s, 6.0);
        assert!((d.g_k.unwrap() - 0.25).abs() < 1e-12);
        assert_eq!(d.layout.as_deref(), Some("solo"));
        assert_eq!(d.mode.as_deref(), Some("joint_matrix_5x5"));
        assert_eq!(d.source, "stim.json.scale");
        // 多段布局没有"本 lane 的 g_k"：不许拿第一路冒充
        assert!(plant_drive(&dir, &s(&["--version", "v2"]), None)
            .expect("plant_drive 失败")
            .g_k
            .is_none());

        // 3) 显式参数优先于账本（解析历史录音时账本可能不在手边）
        let d = plant_drive(
            &dir,
            &s(&[
                "--version",
                "v2",
                "--measure-offset-s",
                "1.5",
                "--target-peak-dbfs",
                "-30.5",
            ]),
            Some(0),
        )
        .expect("plant_drive 失败");
        assert_eq!(d.measure_offset_s, 1.5);
        assert!((d.target_peak_dbfs.unwrap() - -30.5).abs() < 1e-12);
        assert_eq!(d.source, "args(over stim.json)");

        // 4) 老 stim.json（没有 scale 段）：电平 null + note 写清"不可比，只能重测"
        let vdir = dir.join("v3");
        std::fs::create_dir_all(vdir.join("stim")).expect("建 stim 目录失败");
        io::write_text(
            vdir.join("stim/stim.json"),
            &serde_json::to_string(&json!({
                "layout": "solo",
                "level_dbfs": -24.5,
                "measure_offset_s": 0.0,
            }))
            .unwrap(),
        )
        .expect("写 stim.json 失败");
        let d = plant_drive(&dir, &s(&["--version", "v3"]), Some(0)).expect("plant_drive 失败");
        assert!(
            d.target_peak_dbfs.is_none(),
            "没有 scale 段就不许拿 level_dbfs 冒充目标通道电平"
        );
        assert!(
            d.note.as_deref().unwrap().contains("不可比"),
            "{:?}",
            d.note
        );
        assert_eq!(d.source, "stim.json");

        // 5) 逐路标度改动/旧common口径 形态：scale 段有 mode=common + target_peak_dbfs，但那个数是**整文件峰值**
        //    的目标（当年目标通道被压到 -55.8 dBFS）。拿它当目标通道电平会差 cancel_over_target
        //    （12-14 实测 +27..+31 dB）——比没记账更糟，所以必须拒绝。
        let vdir = dir.join("v4");
        std::fs::create_dir_all(vdir.join("stim")).expect("建 stim 目录失败");
        io::write_text(
            vdir.join("stim/stim.json"),
            &serde_json::to_string(&json!({
                "layout": "multi_offset",
                "measure_offset_s": 0.0,
                "scale": {
                    "mode": "common",
                    "target_peak_dbfs": -24.5,
                    "global_peak_raw": 22.3,
                    "files": [{"lane": 0, "raw_peak": 1.0, "rendered_peak_dbfs": -24.5}],
                },
            }))
            .unwrap(),
        )
        .expect("写 stim.json 失败");
        let d = plant_drive(&dir, &s(&["--version", "v4"]), Some(0)).expect("plant_drive 失败");
        assert!(
            d.target_peak_dbfs.is_none(),
            "旧口径（mode=common）的 target_peak_dbfs 是整文件峰值，不许当成目标通道电平"
        );
        assert_eq!(d.scale_mode.as_deref(), Some("common"));
        assert!(d.g_k.is_none(), "旧口径没有目标通道的 g_k");
        let note = d.note.as_deref().unwrap();
        assert!(note.contains("旧口径") && note.contains("不可比"), "{note}");

        // 6) 播放增益（播放增益账本）：--play-gain-db 与 target 相加才是真实驱动电平。
        //    现场数字：stim 写 −24.5 dBFS、声压闸门 闸门逼出的播放增益 −37 ⇒ drive = −61.5 dBFS。
        let d = plant_drive(
            &dir,
            &s(&["--version", "v2", "--play-gain-db", "-37"]),
            Some(0),
        )
        .expect("plant_drive 失败");
        assert_eq!(d.play_gain_db, -37.0);
        assert!((d.drive_dbfs().unwrap() - -61.5).abs() < 1e-12);
        let j = d.to_json();
        assert_eq!(j["play_gain_db"], json!(-37.0));
        assert_eq!(j["drive_dbfs"], json!(-61.5));
        // 正增益也如实记（本机不判安全；声压安全归 sound-tool 的闸门）
        let d = plant_drive(
            &dir,
            &s(&["--version", "v2", "--play-gain-db", "6.5"]),
            Some(0),
        )
        .expect("plant_drive 失败");
        assert_eq!(d.play_gain_db, 6.5);
        assert!((d.drive_dbfs().unwrap() - -18.0).abs() < 1e-12);

        // 7) 非法值必须报错（退出码 2 由 run() 映射），绝不静默当 0：把 −37 记成 0 会假装归一成功。
        for bad in [
            vec!["--play-gain-db", "abc"],
            vec!["--play-gain-db", "NaN"],
            vec!["--play-gain-db", "inf"],
            vec!["--play-gain-db", ""],
            // 缺值：参数在末尾
            vec!["--play-gain-db"],
            // 缺值：后面紧跟另一个参数（opt 式解析会把它当值吃掉）
            vec!["--play-gain-db", "--version", "v2"],
        ] {
            let e = plant_drive(&dir, &s(&bad), Some(0))
                .expect_err(&format!("{bad:?} 必须被拒绝"))
                .to_string();
            assert!(
                e.contains("--play-gain-db"),
                "{bad:?} 的报错要指向 --play-gain-db：{e}"
            );
        }
        // 允许带空白的合法值（"--play-gain-db \" -37 \""）
        let d = plant_drive(
            &dir,
            &s(&["--version", "v2", "--play-gain-db", " -37 "]),
            Some(0),
        )
        .expect("plant_drive 失败");
        assert_eq!(d.play_gain_db, -37.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 唤醒前导（唤醒前导修订）：100 Hz、只送一个声道（cancel 布局是 ch7）；空前导不改变任何东西。
    #[test]
    fn wake_lead_is_quiet_100hz_on_sub_channel_only() {
        let fs = 48000.0;
        assert!(make_wake_lead(fs, 0.0, -71.9, WAKE_LEAD_FREQ_HZ).is_empty());
        let w = make_wake_lead(fs, 0.5, -71.9, WAKE_LEAD_FREQ_HZ);
        assert_eq!(w.len(), 24_000);
        let pk = w.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        assert!(
            (20.0 * pk.log10() - (-71.9)).abs() < 0.05,
            "前导峰值 {:.2} dBFS（应 -71.9）",
            20.0 * pk.log10()
        );
        // 100 Hz：周期 fs/100 = 480 采样（60 dB SPL 口径下比旧的 45 Hz 高一个倍频程）
        assert!((zero_cross_freq(&w, fs) - 100.0).abs() < 0.5);
        let mut chans = vec![vec![0.1f64; 8]; N_CHANNELS];
        let sub = LANE_PHYS[LANE_PHYS.len() - 1];
        prepend_wake(&mut chans, &w, sub);
        assert_eq!(chans[0].len(), 8 + w.len());
        assert!(chans[0][..w.len()].iter().all(|v| *v == 0.0));
        assert_eq!(&chans[sub][..w.len()], w.as_slice());
        assert!(chans[sub][w.len()..].iter().all(|v| *v == 0.1));
        for (c, ch) in chans.iter().enumerate() {
            if c != sub {
                assert!(
                    ch[..w.len()].iter().all(|v| *v == 0.0),
                    "ch{} 前导段应静音",
                    c
                );
            }
        }
        // 空前导：不动
        let mut c2 = vec![vec![0.0f64; 3]; N_CHANNELS];
        prepend_wake(&mut c2, &[], sub);
        assert_eq!(c2[0].len(), 3);
    }

    /// 有唤醒前导时必须按 measure_offset_s 切段：前导比测量段响时，按 0 切会切到前导。
    #[test]
    fn single_lane_cut_uses_measure_offset_not_zero() {
        let p = LabParams::default();
        let lead = (0.2 * p.fs) as usize;
        let (rec, _) = synth_single_lane_rec(lead, 1e-4);
        let ref_m = measure_one_lane(
            &scratch_wav(&rec, "ref"),
            &make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 0.25, 2.0),
            &p,
            0.0,
            DECONV_BAND,
            PLANT_BAND,
            FIR_TAPS,
            p.pre(),
        )
        .expect("无前导解析失败");

        // 前导段放一段**更响的**扫频响应（3e-4 vs 1e-4）：按 0 切时锚点会落在前导上。
        let wake_s = 0.3;
        let sweep = test_sweep();
        let fake = sweep_conv(&sweep, &synth_plant(3e-4));
        assert!(fake.len() < (wake_s * p.fs) as usize);
        let mut rec2 = vec![0.0f64; (wake_s * p.fs) as usize];
        rec2[..fake.len()].copy_from_slice(&fake);
        rec2.extend_from_slice(&rec);
        let good = measure_one_lane(
            &scratch_wav(&rec2, "withwake"),
            &sweep,
            &p,
            wake_s,
            DECONV_BAND,
            PLANT_BAND,
            FIR_TAPS,
            p.pre(),
        )
        .expect("带前导解析失败");
        let bad = measure_one_lane(
            &scratch_wav(&rec2, "withwake0"),
            &sweep,
            &p,
            0.0,
            DECONV_BAND,
            PLANT_BAND,
            FIR_TAPS,
            p.pre(),
        )
        .expect("按 0 解析失败");
        // 正确切法：起振落在 PRE、带内幅度与无前导时一致
        let peak = crate::dsp::argmax_abs(&good.seg);
        assert!(
            (peak as isize - p.pre() as isize).abs() <= 120,
            "带前导时段内峰应在 PRE 附近，实测 {}",
            peak
        );
        assert!(
            (good.level_db - ref_m.level_db).abs() < 1.0,
            "带前导时电平 {:.2} dB 与无前导 {:.2} dB 应差 <1 dB",
            good.level_db,
            ref_m.level_db
        );
        // 按 0 切：锚点落在前导上，切出来的是前导（电平高得多）
        assert!(
            bad.level_db - ref_m.level_db > 5.0,
            "不按 measure_offset_s 切应切到前导（电平 {:.1} vs {:.1}）",
            bad.level_db,
            ref_m.level_db
        );
    }

    /// 写一个临时单声道 WAV（录音样本）供 measure_one_lane 读。
    fn scratch_wav(rec: &[f64], tag: &str) -> PathBuf {
        let dir = temp_plant_dir(&format!("wav-{tag}"));
        write_mono_wav(&dir, "rec.wav", rec)
    }

    // ------------------------------------------------------------ allsum（五路同播）

    /// 合成 plant：各 lane 延迟不同、幅度与实测同量级（~1e-4）。
    fn synth_plants(nf: usize, amp: f64) -> Vec<Vec<f64>> {
        (0..LANE_PHYS.len())
            .map(|j| {
                let mut h = vec![0.0f64; nf / 2];
                let delay = 200 + 37 * j;
                for i in 0..4096.min(h.len().saturating_sub(delay)) {
                    let t = i as f64 / 48000.0;
                    h[delay + i] = amp
                        * (-t / 0.12).exp()
                        * (2.0 * PI * 55.0 * t).sin()
                        * (1.0 + 0.3 * j as f64);
                }
                h
            })
            .collect()
    }

    fn plants_struct(plants: Vec<Vec<f64>>, nf: usize) -> crate::design::Plants {
        let fft = Fft::new(nf);
        let mut spec = Vec::with_capacity(plants.len());
        for h in &plants {
            let mut buf = vec![crate::dsp::Cx::new(0.0, 0.0); nf];
            for (i, v) in h.iter().enumerate().take(nf) {
                buf[i].re = *v;
            }
            fft.forward(&mut buf);
            spec.push(buf);
        }
        crate::design::Plants { time: plants, spec }
    }

    /// 逐列独立设计：coeffs[i][j] = 第 i 列发声时给第 j 只的校正 FIR。
    fn design_coeffs(
        ps: &crate::design::Plants,
        nf: usize,
        p: &LabParams,
    ) -> Vec<Vec<Option<Vec<f64>>>> {
        let fft = Fft::new(nf);
        (0..LANE_PHYS.len())
            .map(|i| design_column(&fft, ps, i, p).expect("逐列设计失败").filters)
            .collect()
    }

    /// 按 allsum 的语义拼每只喇叭的信号。
    fn allsum_sigs(
        sweep: &[f64],
        coeffs: &[Vec<Option<Vec<f64>>>],
        support: bool,
    ) -> Vec<Vec<f64>> {
        (0..LANE_PHYS.len())
            .map(|j| {
                if !support {
                    return sweep.to_vec();
                }
                let acc = support_filter(coeffs, j).expect("支援滤波失败");
                let nfft = next_pow2(sweep.len() + acc.len());
                Fft::new(nfft).convolve(sweep, &acc, sweep.len() + acc.len() - 1)
            })
            .collect()
    }

    #[test]
    fn allsum_support_costs_peak_and_flags_clipping() {
        let fs = 48000.0;
        let nf = 1 << 14;
        let plants_time = synth_plants(nf, 1e-4);
        let ps = plants_struct(plants_time.clone(), nf);
        let lp = LabParams {
            nf,
            seg: 1 << 12,
            fs,
            lookahead_ms: 20.0,
            tail: 1024,
            ..Default::default()
        };
        let coeffs = design_coeffs(&ps, nf, &lp);
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, 1.0, 5.0);

        let on = AllSumParams {
            support: true,
            fs,
            ..Default::default()
        };
        let off = AllSumParams {
            support: false,
            fs,
            ..Default::default()
        };
        let (_, rep_on) = plan_allsum(&allsum_sigs(&sweep, &coeffs, true), &plants_time, &on)
            .expect("支援开生成失败");
        let (_, rep_off) = plan_allsum(&allsum_sigs(&sweep, &coeffs, false), &plants_time, &off)
            .expect("支援关生成失败");

        // 支援路必须更费峰值：每只都在替另外四路抵消
        for j in 0..LANE_PHYS.len() {
            assert!(
                rep_on.lane_signal_peak_db[j] > rep_off.lane_signal_peak_db[j] + 6.0,
                "lane {} 支援信号峰值没有显著变大：{:.1} vs {:.1}",
                j,
                rep_on.lane_signal_peak_db[j],
                rep_off.lane_signal_peak_db[j]
            );
        }
        // 结构性现象：plant 只有 1e-4 量级，对齐到 -28 dBFS 预测声级时数字域装不下
        assert!(
            rep_on.max_peak_demand_db > 0.0,
            "峰值需求应超过 0 dBFS，实测 {:.1}",
            rep_on.max_peak_demand_db
        );
        assert!(rep_on.clipped, "超过数字上限必须报撞顶");
        // 撞顶报告必须自洽：压低量 = 需求 - 上限；实得声级 = 目标 - 压低量
        let expect_reduction = rep_on.max_peak_demand_db - ALLSUM_DIGITAL_LIMIT_DBFS;
        assert!(
            (rep_on.clamp_reduction_db - expect_reduction).abs() < 1e-9,
            "压低量 {:.2} 应为 {:.2}",
            rep_on.clamp_reduction_db,
            expect_reduction
        );
        assert!(
            (rep_on.achieved_pred_mic_db - (ALLSUM_TARGET_PRED_DBFS - rep_on.clamp_reduction_db))
                .abs()
                < 1e-9
        );
        assert!(
            rep_on.digital_peak_dbfs <= ALLSUM_DIGITAL_LIMIT_DBFS + 0.2,
            "压低后数字峰值 {:.2} 仍高于上限",
            rep_on.digital_peak_dbfs
        );
        // 每只喇叭都背着四列抵消量
        for d in &rep_on.lane_peak_demand_db {
            assert!(d.is_finite());
        }
    }

    #[test]
    fn allsum_layout_fits_budgets_and_lead_is_30db_down() {
        let fs = 48000.0;
        let sweep = make_sweep(fs, SWEEP_BAND.0, SWEEP_BAND.1, ALLSUM_SWEEP_S, 10.0);
        let plants = synth_plants(4096, 1e-4);
        let sigs = vec![sweep; LANE_PHYS.len()];
        let ap = AllSumParams::default();
        let (chans, rep) = plan_allsum(&sigs, &plants, &ap).expect("生成失败");

        // 结构：0–6 s 前导、6–9 s 静音、9 s 起测量段
        assert!((rep.start_s - ALLSUM_START_S).abs() < 1e-9);
        assert!(
            rep.total_s <= ALLSUM_MAX_TOTAL_S,
            "总长 {:.2} s 超 15 s",
            rep.total_s
        );
        assert!(rep.total_margin_s() >= 0.0);
        assert!(
            rep.continuous_s < ALLSUM_MAX_CONTINUOUS_S,
            "单次连续 {:.2} s 超 10 s",
            rep.continuous_s
        );
        assert!(rep.continuous_margin_s() > 0.0);

        // 6–9 s 必须真的是静音
        let g0 = (ALLSUM_LEAD_S * fs) as usize;
        let g1 = (ALLSUM_START_S * fs) as usize;
        for c in &chans {
            for v in &c[g0..g1] {
                assert_eq!(*v, 0.0, "静音段不静音");
            }
        }
        // 前导电平应比测量段低 30 dB（容差 1 dB）
        let pk = |a: usize, b: usize| -> f64 {
            let mut m = 0.0f64;
            for c in &chans {
                for v in &c[a..b] {
                    if v.abs() > m {
                        m = v.abs();
                    }
                }
            }
            20.0 * m.max(1e-300).log10()
        };
        let lead_db = pk(0, g0);
        let meas_db = pk(g1, chans[0].len());
        assert!(
            (lead_db - meas_db - ALLSUM_LEAD_LEVEL_DB).abs() < 1.0,
            "前导 {:.1} dB vs 测量段 {:.1} dB，差 {:.1} dB（应 -30）",
            lead_db,
            meas_db,
            lead_db - meas_db
        );
    }

    /// 真实 plant 的可选目录：环境变量优先，否则用本机约定路径。
    fn real_plant_dir() -> Option<std::path::PathBuf> {
        if let Ok(p) = std::env::var("KHAEN_LAB_PLANTS") {
            let p = std::path::PathBuf::from(p);
            if p.join("plant_0.f64").exists() {
                return Some(p);
            }
        }
        let d = std::path::PathBuf::from("lab-data/out");
        if d.join("plant_0.f64").exists() {
            return Some(d);
        }
        None
    }

    /// 回归测试：今天真机上失败的那个现象必须能被测出来——
    /// 用 out/ 的真实 plant + 逐列独立设计生成 allsum 激励，断言每只喇叭的峰值需求 > 0 dBFS。
    #[test]
    fn allsum_real_plants_demand_over_0dbfs() {
        let Some(dir) = real_plant_dir() else {
            eprintln!("跳过：没有真实 plant（设 KHAEN_LAB_PLANTS 指向含 plant_0..4.f64 的目录）");
            return;
        };
        let p = LabParams::default();
        let fft = Fft::new(p.nf);
        let plants = load_plants(&fft, &dir, LANE_PHYS.len()).expect("读 plant 失败");
        let coeffs = design_coeffs(&plants, p.nf, &p);
        let raw = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, ALLSUM_SWEEP_S, 10.0);
        let sweep = bandpass(&raw, ALLSUM_BAND.0, ALLSUM_BAND.1, ALLSUM_FIR_TAPS, p.fs);
        let sigs = allsum_sigs(&sweep, &coeffs, true);
        let ap = AllSumParams::default();
        let (_, rep) = plan_allsum(&sigs, &plants.time, &ap).expect("生成失败");

        eprintln!(
            "真实 plant allsum：峰值需求 {:?}，最大 {:.1} dBFS，压低 {:.1} dB，实得 {:.1} dBFS",
            rep.lane_peak_demand_db,
            rep.max_peak_demand_db,
            rep.clamp_reduction_db,
            rep.achieved_pred_mic_db
        );
        // 核心断言（今天真机失败的那个现象）：五只同时播时，每只喇叭的峰值需求都超过
        // 输出满刻度 0 dBFS —— 即 +14 dB 声卡增益下数字 -14 dBFS 都装不下。
        for (j, d) in rep.lane_peak_demand_out_db.iter().enumerate() {
            assert!(
                *d > 0.0,
                "lane {} 的峰值需求（输出口径）应 > 0 dBFS，实测 {:.1}",
                j,
                d
            );
        }
        assert!(
            rep.max_peak_demand_out_db > 0.0,
            "逐列独立设计 + 真实 plant：峰值需求（输出口径）应 > 0 dBFS（实测 {:.1}）",
            rep.max_peak_demand_out_db
        );
        assert!(
            rep.max_peak_demand_db > ALLSUM_DIGITAL_LIMIT_DBFS,
            "数字峰值需求 {:.1} 应超过 -14 dBFS 上限",
            rep.max_peak_demand_db
        );
        assert!(rep.clipped, "必须报撞顶");
        assert!(rep.clamp_reduction_db > 0.0, "必须给出压低量");
        // 结论必须落进 JSON（version.json 的 allsum 段就是这个结构）
        let j = rep.to_json();
        assert_eq!(j["clipped"], serde_json::json!(true));
        assert!(
            j["max_peak_demand_db"].as_f64().unwrap() > ALLSUM_DIGITAL_LIMIT_DBFS,
            "数字峰值需求必须超过 -14 dBFS 上限"
        );
        assert_eq!(j["any_lane_over_0dbfs_out"], serde_json::json!(true));
        assert!(j["max_peak_demand_out_db"].as_f64().unwrap() > 0.0);
        assert!(j["budget"]["level"]["margin_db"].as_f64().unwrap() < 0.0);
        assert!(j["layout"]["total_s"].as_f64().unwrap() <= ALLSUM_MAX_TOTAL_S);
    }

    #[test]
    fn params_roundtrip_from_json() {
        let p = LabParams::default();
        let v = json!({"algo": "linear_target", "params": p.to_json()});
        let q = params_from_json(&v).unwrap();
        assert_eq!(q.lookahead_samples(), 4800);
        assert_eq!(q.filter_len(), 25280);
        assert_eq!(q.algo, Algo::Linear);
        assert!(is_baseline(&q));
    }
}

// ---------------------------------------------------------------- 逐频段预算判据（T375）

#[cfg(test)]
mod band_cap_tests {
    //! `--band-cap` 的两条判据：
    //!
    //! 1) **解析**：重复写法与 `--band-cap=` 写法都能累加；段数不对、非有限数、
    //!    `lo < 0`、`lo >= hi` 一律 `Err`（`lab` 入口把它映射成退出码 2）。
    //! 2) **生效**：给了频段上限后，该频段内每只喇叭的复合增益确实被压到 cap 以下，
    //!    而**其它频段不变差超过 0.5 dB**。
    //!
    //! 为什么必须有 2)：求解器早就有 `Allocation::band_caps`，但 CLI 一直没有入口
    //! （objective 第 1 项要求的逐频段预算在工具层不可达）。光加参数解析不算接通——
    //! 参数写进结构体、结构体没被求解器用上，命令行照样「成功」。这里用合成 plant
    //! 直接量解里的频响，**不依赖真机 plant 文件**（那套 f64 只在 lead 的 tmp 目录里）。
    use super::*;
    use khaen_mimo_joint::{Allocation, Budget, JointConfig};

    const T_FS: f64 = 48_000.0;
    const T_NF: usize = 1 << 13;
    const T_SEG: usize = 4096;

    /// 5 条合成 plant：三个模态（62 / 118 / 168 Hz）+ 每只喇叭延时与幅度不同，
    /// 让各喇叭的增益需求天然拉开（与 mimo-joint tests/allocation.rs 同一构造口径）。
    fn plants() -> Vec<Vec<f64>> {
        let n = T_NF / 4 + 128;
        (0..5)
            .map(|j| {
                let delay = 20 + 7 * j;
                let amp = 0.2 + 0.05 * j as f64;
                let mut h = vec![0.0f64; n];
                for i in 0..T_NF / 4 {
                    let t = i as f64 / T_FS;
                    let damp = (-t / 0.20).exp();
                    let mut v = 0.0;
                    for (k, fq) in [62.0f64, 118.0, 168.0].iter().enumerate() {
                        v += (0.5 + 0.25 * k as f64) * (2.0 * PI * fq * t).sin();
                    }
                    h[delay + i] = amp * damp * v;
                }
                h
            })
            .collect()
    }

    /// 小尺寸联合求解配置（允许复合增益 +20 dB），跑得快、不碰真机数据。
    fn cfg() -> JointConfig {
        JointConfig {
            fs: T_FS,
            n_fft: T_NF,
            filter_len: 1024,
            lookahead: 256,
            iterations: 16,
            budget: Budget {
                max_peak_dbfs: 0.0,
                content_peak_dbfs: -20.0,
                per_lane_dbfs: None,
            },
            level_db: None,
            ..JointConfig::default()
        }
    }

    /// 每只喇叭的复合（行和）幅度响应，dB re 单位内容：20·log10|Σ_i H_ji(f)|。
    fn lane_gain_db(filters: &[Vec<Vec<f64>>]) -> Vec<Vec<f64>> {
        let fft = Fft::new(T_NF);
        let bins = T_NF / 2 + 1;
        filters
            .iter()
            .map(|cols| {
                let mut acc = vec![Cx::new(0.0, 0.0); bins];
                for f in cols {
                    let buf = fft.forward_real(f);
                    for b in 0..bins {
                        acc[b] += buf[b];
                    }
                }
                acc.iter()
                    .map(|c| 20.0 * c.norm().max(1e-300).log10())
                    .collect()
            })
            .collect()
    }

    /// [lo, hi] Hz 内的最大复合增益（dB）。
    fn band_max(gain_db: &[f64], lo: f64, hi: f64) -> f64 {
        let mut m = f64::NEG_INFINITY;
        for (b, g) in gain_db.iter().enumerate() {
            let f = b as f64 * T_FS / T_NF as f64;
            if f >= lo && f <= hi && *g > m {
                m = *g;
            }
        }
        m
    }

    /// 五路同播的预测总响应 y[t] = Σ_j conv(plant_j, row_j)[t]（与 `lab bench` 同口径）。
    fn total_response(pl: &[Vec<f64>], filters: &[Vec<Vec<f64>>]) -> Vec<f64> {
        let n_lane = pl.len();
        let max_plant = pl.iter().map(|p| p.len()).max().unwrap_or(0);
        let max_row = filters
            .iter()
            .flat_map(|cols| cols.iter())
            .map(|f| f.len())
            .max()
            .unwrap_or(0);
        let fft = Fft::new(next_pow2(max_plant + max_row));
        let mut y = vec![0.0f64; T_SEG];
        for j in 0..n_lane {
            let mut row = vec![0.0f64; max_row];
            for f in &filters[j] {
                for (t, v) in f.iter().enumerate() {
                    row[t] += *v;
                }
            }
            let c = fft.convolve(&pl[j], &row, T_SEG);
            for (t, v) in c.iter().enumerate() {
                y[t] += *v;
            }
        }
        y
    }

    /// 频带能量（dB）：[lo, hi] Hz 内 |Y(f)|² 的平均值。
    fn band_energy_db(y: &[f64], lo: f64, hi: f64) -> f64 {
        let fft = Fft::new(y.len());
        let spec = fft.forward_real(y);
        let df = T_FS / y.len() as f64;
        let mut acc = 0.0f64;
        let mut n = 0usize;
        for (b, c) in spec.iter().enumerate().take(y.len() / 2 + 1) {
            let f = b as f64 * df;
            if f >= lo && f <= hi {
                acc += c.norm_sqr();
                n += 1;
            }
        }
        10.0 * (acc / n.max(1) as f64).max(1e-300).log10()
    }

    /// 解析：重复 + 等号写法都累加；没给就是空；别的参数不会被误吞。
    #[test]
    fn band_cap_parses_repeated_and_equals_form() {
        let args: Vec<String> = [
            "--plants",
            "/tmp/x",
            "--band-cap",
            "45:60:32",
            "--only",
            "joint-pl-100",
            "--band-cap=70.5:90:-3.5",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let caps = parse_band_caps(&args).expect("合法 --band-cap 必须解析成功");
        assert_eq!(caps, vec![(45.0, 60.0, 32.0), (70.5, 90.0, -3.5)]);
        assert!(parse_band_caps(&[]).expect("没给也成功").is_empty());
        // 紧凑/长写法是给人看的，至少要带上三个数、别把 45.5 打成 46。
        assert_eq!(band_caps_compact(&caps), "45–60:+32 70.5–90:-3.5");
        assert!(band_caps_text(&caps).contains("45–60 Hz <= +32 dB"));
        assert_eq!(band_caps_compact(&[]), "—");
    }

    /// 解析：所有非法值都必须 Err（否则 CLI 会静默不生效）。
    #[test]
    fn band_cap_rejects_bad_values() {
        for bad in [
            "45:60",
            "45:60:32:9",
            "x:60:32",
            "45:x:32",
            "45:60:nan",
            "45:60:inf",
            "45:60:-inf",
            "-1:60:32",
            "60:60:32",
            "70:60:32",
        ] {
            let args: Vec<String> = vec!["--band-cap".to_string(), bad.to_string()];
            assert!(
                parse_band_caps(&args).is_err(),
                "--band-cap {bad:?} 必须被拒（否则会静默不生效）"
            );
        }
        assert!(
            parse_band_caps(&["--band-cap".to_string()]).is_err(),
            "缺值必须被拒"
        );
        assert!(
            parse_band_caps(&["--band-cap".to_string(), "".to_string()]).is_err(),
            "空值必须被拒"
        );
    }

    /// 生效：频段内每路压到 cap 以下；其它频段形状/EDC 不变差超过 0.5 dB。
    #[test]
    fn band_cap_binds_in_band_and_keeps_other_bands() {
        let pl = plants();
        let c = cfg();
        let open = khaen_mimo_joint::solve_joint_with(&pl, &c, &Allocation::default())
            .expect("无频段上限的求解");
        // 频段上限只给 0 dB（全局允许 +20 dB，实际可达约 +7 dB），一定最紧。
        let caps = parse_band_caps(&["--band-cap".to_string(), "55:72:0".to_string()])
            .expect("解析 --band-cap 55:72:0");
        let capped = khaen_mimo_joint::solve_joint_with(
            &pl,
            &c,
            &Allocation {
                band_caps: caps.clone(),
                ..Allocation::default()
            },
        )
        .expect("带频段上限的求解");

        let gain_open = lane_gain_db(&open.filters);
        let gain_capped = lane_gain_db(&capped.filters);
        let cap_db = 0.0;
        for j in 0..pl.len() {
            let m_open = band_max(&gain_open[j], 55.0, 72.0);
            let m_cap = band_max(&gain_capped[j], 55.0, 72.0);
            eprintln!(
                "  lane {j}: 55–72 Hz 最大复合增益 无上限 {m_open:+.2} dB / 有上限 {m_cap:+.2} dB（cap {cap_db:+.1}）"
            );
            assert!(
                m_cap <= cap_db + 0.05,
                "lane {j} 频段内仍然超过 cap：{m_cap:+.2} > {cap_db:+.1} dB"
            );
        }
        let worst_open = (0..pl.len())
            .map(|j| band_max(&gain_open[j], 55.0, 72.0))
            .fold(f64::NEG_INFINITY, f64::max);
        eprintln!(
            "  可达电平：无上限 {:+.2} dB（上限 {:+.2} dB）/ 有上限 {:+.2} dB（上限 {:+.2} dB）",
            open.level_db, open.max_level_db, capped.level_db, capped.max_level_db
        );
        assert!(
            worst_open > cap_db + 3.0,
            "cap 没起作用：无上限时频段内最大也只有 {worst_open:+.2} dB"
        );
        // 最差那一路必须真的被压下来（不是「本来就没超」）。
        let (worst_lane, m_open_worst) = (0..pl.len())
            .map(|j| (j, band_max(&gain_open[j], 55.0, 72.0)))
            .fold(
                (0usize, f64::NEG_INFINITY),
                |a, b| if b.1 > a.1 { b } else { a },
            );
        let m_cap_worst = band_max(&gain_capped[worst_lane], 55.0, 72.0);
        assert!(
            m_cap_worst < m_open_worst - 3.0,
            "最差 lane {worst_lane} 只被压了 {:.2} dB（{m_open_worst:+.2} -> {m_cap_worst:+.2}），cap 没真的生效",
            m_open_worst - m_cap_worst
        );
        assert!(
            capped.level_db < open.level_db - 1.0,
            "频段上限应当压低整体可达电平：capped {:+.2} vs open {:+.2} dB",
            capped.level_db,
            open.level_db
        );

        // 「其它频段不变差」：先扣掉整体电平变化，再看形状有没有被改坏。
        let y_open = total_response(&pl, &open.filters);
        let y_cap = total_response(&pl, &capped.filters);
        let level_delta = capped.level_db - open.level_db;
        for (lo, hi) in [(90.0f64, 130.0), (140.0, 200.0)] {
            let d =
                (band_energy_db(&y_cap, lo, hi) - band_energy_db(&y_open, lo, hi)) - level_delta;
            eprintln!(
                "  {lo:.0}–{hi:.0} Hz：扣掉整体电平 {level_delta:+.2} dB 后形状差 {d:+.3} dB"
            );
            assert!(
                d.abs() <= 0.5,
                "{lo:.0}–{hi:.0} Hz 形状被频段上限改坏了 {d:+.3} dB（> 0.5）"
            );
        }
        let edc_open =
            crate::metrics::edc_at(&y_open, crate::dsp::argmax_abs(&y_open), &[50.0], T_FS)[0];
        let edc_cap =
            crate::metrics::edc_at(&y_cap, crate::dsp::argmax_abs(&y_cap), &[50.0], T_FS)[0];
        eprintln!("  EDC50：无上限 {edc_open:+.2} dB / 有上限 {edc_cap:+.2} dB");
        assert!(
            (edc_cap - edc_open).abs() <= 0.5,
            "频段上限让衰减变差 {:.3} dB（> 0.5）",
            edc_cap - edc_open
        );
    }
}
