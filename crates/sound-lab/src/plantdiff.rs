//! plantdiff.rs —— `lab plant-diff`：比较两次 `lab plant` 采集，判定 plant 复现性（plant复现性，2026-12-15 真机窗口用）。
//!
//! 为什么要有这个子命令
//! --------------------
//! 2026-12-14 的实测里 joint 方案的预测比实测乐观 **7–10 dB**，而 baseline 的预测只差 0.59 dB
//! （见 HANDOFF/20261214-ship-plan/REPORT.md 第 2 节、HANDOFF/20261214-window-1500/RESULT-1543.md）。
//! 这 7–10 dB 要么来自 **plant 本身不稳定**（同一 lane 两次采集的 plant 就不一样），要么来自
//! **模型假设**（plant 卷积 ≠ 真实声学）。12-15 15:00 窗口的第一项就是「同一 lane 连测两次、
//! 各自提取 plant，看两次是否一致」。在此之前没有任何工具能比较两个 plant 目录，只能人肉看峰值。
//!
//! 读什么、不做什么
//! ----------------
//! * 只读 `<data-dir>/plants/<tag>/plant_<lane>.f64`（裸 little-endian f64，与 `lab plant` 产物同格式）
//!   和同目录的 `measure.json`（只读激励账本 `plant_scale.play_gain_db` / `drive_dbfs`，以及一路一文件
//!   布局的 `runs[].stim`）；
//! * **不重算 plant、不改 plant 数值、不写任何文件**、不开音频设备、不出声。
//!
//! 逐 lane 比什么
//! --------------
//! 两侧都先过 45–230 Hz 带通（与 design / bench 的设计带同口径；线性相位 FIR，两侧补零消掉边缘
//! 截断），再算：
//!   * 带内峰值差、带内 RMS 差（dB，A − B）；
//!   * 归一化互相关（Pearson，时域，±2 ms 对齐搜索；正时移 = B 比 A 晚）。
//!
//! 互相关对整体幅度不敏感（两侧各自去均值、按自身能量归一），所以幅度差由 ΔRMS 列负责判。
//!
//! 激励账本不一致时先按 D-55 归一：
//!   `plant_norm = plant × 10^(−(target_peak_dbfs + play_gain_db − REF)/20) = plant × 10^(−(drive_dbfs − REF)/20)`，
//! REF 任取（这里用 −24.5 dBFS，两侧同用，差分里消掉），并把 `normalized=true` 打出来。
//! 只记了 play_gain、target 未知时退回按 play_gain 之差归一（需要「两次 stim 目标电平相同」这个
//! 前提，输出里会写明）；一侧有账本另一侧没有 ⇒ **不可比**（不猜，D-55 的违背信号正是裸比幅度）。
//!
//! 判据（写死，见 `Verdict::of`）
//! ----------------------------
//! * `stable`：|ΔRMS| ≤ 1.0 dB **且** corr ≥ 0.98；
//! * `marginal`：|ΔRMS| ≤ 3.0 dB **且** corr ≥ 0.90；
//! * `unstable`：其余。
//!
//! 关于「且」与任务原文的「或」
//! --------------------------
//! 任务原文写的是「marginal：差 ≤ 3.0 dB **或** 互相关 ≥ 0.90」。这里按**两项都落在放宽区间**
//! （且）判，因为单项宽松说明不了「可复现」：同一账本下整幅 ×2（+6.02 dB）时 corr 仍是 1.0、
//! 时基错 50 ms 时幅度仍几乎相等 —— 按「或」这两种都会被判成 marginal，而验收明确要求它们是
//! unstable。四个**阈值本身**没有改动（1.0 dB / 0.98 / 3.0 dB / 0.90），只把 marginal 的连词
//! 从「或」收成「且」，理由写在这里和 HANDOFF 报告里。
//!
//! 退出码
//! ------
//! * **0**：至少一条 lane 完成比较（verdict 见表格；unstable 不是工具失败）；
//! * **1**：没有任何 lane 可比（例如两侧激励账本只有一侧可读、fs 不同、带内全零）；
//! * **2**：缺输入（tag 目录 / plant_<lane>.f64 缺失或为空）——缺的 lane 标 NOT_RUN，其余照算。

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::cfg::{LabParams, LANE_PHYS};
use crate::cli::FIR_TAPS;
use crate::dsp::bandpass;
use crate::io;

/// 判据频带默认值：与 design / bench 的设计带同口径（45–230 Hz）。
const DEFAULT_BAND: (f64, f64) = (45.0, 230.0);
/// 对齐搜索窗口（秒）：两次采集的时基差只该来自播放/录音启动抖动，±2 ms 足够覆盖。
const ALIGN_S: f64 = 0.002;
/// stable 的带内 RMS 差上限（dB）。
const RMS_STABLE_DB: f64 = 1.0;
/// stable 的归一化互相关下限。
const CORR_STABLE: f64 = 0.98;
/// marginal 的带内 RMS 差上限（dB）。
const RMS_MARGINAL_DB: f64 = 3.0;
/// marginal 的归一化互相关下限。
const CORR_MARGINAL: f64 = 0.90;
/// D-55 归一公式的参考电平（dBFS）。任取：两侧同用 REF，差分里会消掉。
const REF_DBFS: f64 = -24.5;
/// 「账本一致」的容差（dB）：浮点写法差异（0.1+0.2）不该被当成账本不同。
const LEDGER_TOL_DB: f64 = 1e-6;

// ---------------------------------------------------------------- 判据

/// 一条 lane 的复现性判定（判据写死，见模块文档）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// |ΔRMS| ≤ 1.0 dB 且 corr ≥ 0.98。
    Stable,
    /// |ΔRMS| ≤ 3.0 dB 且 corr ≥ 0.90（两项都需落在放宽区间）。
    Marginal,
    /// 其余。
    Unstable,
}

impl Verdict {
    fn of(rms_diff_db: f64, corr: f64) -> Verdict {
        let d = rms_diff_db.abs();
        if d <= RMS_STABLE_DB && corr >= CORR_STABLE {
            Verdict::Stable
        } else if d <= RMS_MARGINAL_DB && corr >= CORR_MARGINAL {
            Verdict::Marginal
        } else {
            Verdict::Unstable
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Verdict::Stable => "stable",
            Verdict::Marginal => "marginal",
            Verdict::Unstable => "unstable",
        }
    }
}

/// 一行（一条 lane）在报告里的状态：算完了 / 不可比 / 缺输入。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowStatus {
    Compared,
    Incomparable,
    NotRun,
}

impl RowStatus {
    fn as_str(self) -> &'static str {
        match self {
            RowStatus::Compared => "ok",
            RowStatus::Incomparable => "不可比",
            RowStatus::NotRun => "NOT_RUN",
        }
    }
}

// ---------------------------------------------------------------- 激励账本（measure.json）

/// 一侧 plant 目录的激励账本。只读、只记账，不参与任何数值改写。
#[derive(Clone, Debug, Default)]
struct Ledger {
    meta_present: bool,
    has_runs: bool,
    runs: usize,
    layout: Option<String>,
    fs: Option<f64>,
    /// 顶层 `plant_scale.play_gain_db`（一路一文件布局里 = 最后写入那一路）
    play_gain_db: Option<f64>,
    /// 顶层 `plant_scale.drive_dbfs` = target_peak_dbfs + play_gain_db
    drive_dbfs: Option<f64>,
    /// 逐 lane 的播放增益（`runs[].play_gain_db` / `lanes[].play_gain_db`）
    lane_play: Vec<Option<f64>>,
    /// 逐 lane 的真实驱动电平（`runs[].stim.drive_dbfs`，或 target + play）
    lane_drive: Vec<Option<f64>>,
    /// 账本为什么不可用（缺文件 / 解析失败），写给读者，不猜数
    note: Option<String>,
}

/// 归一用的标度：优先用真实驱动电平，退而求其次只用播放增益。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Scale {
    /// target_peak_dbfs + play_gain_db（dBFS）：D-55 的完整口径。
    Drive(f64),
    /// 只知道 play_gain_db：target 未知，只能按 play_gain 之差归一（隐含两次 stim 目标电平相同）。
    Play(f64),
}

impl Ledger {
    fn load(dir: &Path) -> Ledger {
        let mut l = Ledger::default();
        let path = dir.join("measure.json");
        if !path.exists() {
            l.note = Some(format!("{} 不存在：激励账本未知", path.display()));
            return l;
        }
        match std::fs::read_to_string(&path) {
            Ok(t) => match serde_json::from_str::<Value>(&t) {
                Ok(v) => l.fill(&v),
                Err(e) => {
                    l.note = Some(format!("{} 解析失败（{e}）：激励账本未知", path.display()))
                }
            },
            Err(e) => l.note = Some(format!("{} 读不了（{e}）：激励账本未知", path.display())),
        }
        l
    }

    fn fill(&mut self, v: &Value) {
        self.meta_present = true;
        self.layout = v.get("layout").and_then(Value::as_str).map(str::to_string);
        self.fs = f64_at(v, "fs").filter(|x| *x > 0.0);
        let play = f64_path(v, &["plant_scale", "play_gain_db"])
            .or_else(|| f64_path(v, &["stim", "play_gain_db"]));
        self.play_gain_db = play;
        let mut drive = f64_path(v, &["plant_scale", "drive_dbfs"])
            .or_else(|| f64_path(v, &["stim", "drive_dbfs"]));
        if drive.is_none() {
            if let (Some(t), Some(p)) = (f64_path(v, &["stim", "target_peak_dbfs"]), play) {
                drive = Some(t + p);
            }
        }
        self.drive_dbfs = drive;

        self.lane_play = vec![None; LANE_PHYS.len()];
        self.lane_drive = vec![None; LANE_PHYS.len()];
        let runs: &[Value] = v
            .get("runs")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        self.has_runs = !runs.is_empty();
        self.runs = runs.len();
        for r in runs {
            let Some(k) = lane_index(r) else { continue };
            let run_play =
                f64_at(r, "play_gain_db").or_else(|| f64_path(r, &["stim", "play_gain_db"]));
            let run_drive = f64_path(r, &["stim", "drive_dbfs"]).or_else(|| {
                let t = f64_path(r, &["stim", "target_peak_dbfs"])?;
                let p = run_play?;
                Some(t + p)
            });
            if self.lane_play[k].is_none() {
                self.lane_play[k] = run_play;
            }
            if self.lane_drive[k].is_none() {
                self.lane_drive[k] = run_drive;
            }
        }
        let lanes: &[Value] = v
            .get("lanes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for l in lanes {
            let Some(k) = lane_index(l) else { continue };
            if self.lane_play[k].is_none() {
                self.lane_play[k] = f64_at(l, "play_gain_db");
            }
        }
    }

    /// 这一路 plant 的真实驱动电平。
    ///
    /// 一路一文件布局下**顶层 `plant_scale` 只是最后写入那一路的值**（见 measure.json 的
    /// `play_gain_note`），所以有 `runs` 时只认 `runs[].stim`，绝不拿顶层值往别的 lane 上套——
    /// 那样会把「5 次独立运行」当成「一次播放」。
    fn lane_drive(&self, k: usize) -> Option<f64> {
        if let Some(d) = self.lane_drive.get(k).copied().flatten() {
            return Some(d);
        }
        if self.has_runs {
            return None;
        }
        self.drive_dbfs
    }

    fn lane_play(&self, k: usize) -> Option<f64> {
        if let Some(p) = self.lane_play.get(k).copied().flatten() {
            return Some(p);
        }
        if self.has_runs {
            return None;
        }
        self.play_gain_db
    }

    fn lane_scale(&self, k: usize) -> Option<Scale> {
        self.lane_drive(k)
            .map(Scale::Drive)
            .or_else(|| self.lane_play(k).map(Scale::Play))
    }

    /// 头部一行：这份账本说了什么（缺什么也直说，不猜）。
    fn summary(&self) -> String {
        let mut s = match &self.layout {
            Some(l) => format!("layout={l}"),
            None => "layout=?".to_string(),
        };
        s.push_str(if self.meta_present {
            "，measure.json ✓"
        } else {
            "，measure.json 缺"
        });
        s.push_str(&format!(
            "，plant_scale: play_gain_db={}，drive_dbfs={}",
            fmt_opt(self.play_gain_db, |v| format!("{v:+.2} dB")),
            fmt_opt(self.drive_dbfs, |v| format!("{v:+.2} dBFS"))
        ));
        if self.runs > 0 {
            s.push_str(&format!(
                "，runs={}（逐 lane 账本见 runs[].stim）",
                self.runs
            ));
        }
        if let Some(n) = &self.note {
            s.push_str(&format!("；⚠ {n}"));
        }
        s
    }
}

fn lane_index(v: &Value) -> Option<usize> {
    let k = v.get("lane").and_then(Value::as_u64)? as usize;
    (k < LANE_PHYS.len()).then_some(k)
}

fn f64_at(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64).filter(|x| x.is_finite())
}

fn f64_path(v: &Value, keys: &[&str]) -> Option<f64> {
    let mut cur = v;
    for k in keys {
        cur = cur.get(*k)?;
    }
    cur.as_f64().filter(|x| x.is_finite())
}

// ---------------------------------------------------------------- 报告

/// 一条 lane 的比较结果（状态 + 数值 + 账本，缺的项就是 None，不拿 0 冒充）。
#[derive(Clone, Debug)]
struct LaneRow {
    lane: usize,
    status: RowStatus,
    /// NOT_RUN / 不可比的原因
    reason: Option<String>,
    /// 归一说明（D-55）
    note: Option<String>,
    n_a: usize,
    n_b: usize,
    peak_diff_db: Option<f64>,
    rms_diff_db: Option<f64>,
    corr: Option<f64>,
    lag_samples: Option<isize>,
    normalized: bool,
    ledger_unknown: bool,
    play_a: Option<f64>,
    play_b: Option<f64>,
    drive_a: Option<f64>,
    drive_b: Option<f64>,
    /// 两侧 play_gain_db 与 drive_dbfs 是否**都**一致；None = 账本不全，无法断言
    ledger_match: Option<bool>,
    verdict: Option<Verdict>,
}

impl LaneRow {
    fn blank(lane: usize) -> LaneRow {
        LaneRow {
            lane,
            status: RowStatus::Incomparable,
            reason: None,
            note: None,
            n_a: 0,
            n_b: 0,
            peak_diff_db: None,
            rms_diff_db: None,
            corr: None,
            lag_samples: None,
            normalized: false,
            ledger_unknown: false,
            play_a: None,
            play_b: None,
            drive_a: None,
            drive_b: None,
            ledger_match: None,
            verdict: None,
        }
    }
}

/// 一次 plant-diff 的完整结果。
struct Report {
    tag_a: String,
    tag_b: String,
    dir_a: PathBuf,
    dir_b: PathBuf,
    fs: f64,
    band: (f64, f64),
    align_ms: f64,
    ledger_a: Ledger,
    ledger_b: Ledger,
    fs_mismatch: Option<String>,
    rows: Vec<LaneRow>,
    missing_input: bool,
}

impl Report {
    fn compared(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.status == RowStatus::Compared)
            .count()
    }

    /// 0 = 至少一条 lane 比较完成；1 = 全部不可比；2 = 缺输入（优先级最高）。
    fn exit_code(&self) -> i32 {
        if self.missing_input {
            2
        } else if self.compared() == 0 {
            1
        } else {
            0
        }
    }
}

// ---------------------------------------------------------------- 入口

/// `lab plant-diff` 的用法/口径帮助。
pub fn usage() -> String {
    [
        "khaen-sound lab plant-diff —— 比较两次 plant 采集，判定复现性（只读，不重算 plant、不出声）",
        "",
        "为什么：2026-12-14 的实测里 joint 预测比实测乐观 7–10 dB（baseline 只差 0.59 dB）。",
        "        同一 lane 连测两次、各自提取 plant 再比，能把差距归因到「plant 噪声」还是「模型假设」。",
        "",
        "用法:",
        "  khaen-sound lab plant-diff --a <tagA> --b <tagB> [--band 45:230] [--data-dir <DIR>]",
        "",
        "  读 <data-dir>/plants/<tagA|tagB>/plant_<lane>.f64 与同目录 measure.json（lab plant 的产物，格式不变）。",
        "  只读：不改任何文件、不重算 plant、不开音频设备。",
        "",
        "逐 lane 输出:",
        "  n_a / n_b   两侧 plant 的样本数",
        "  Δ峰值 dB    带内（默认 45–230 Hz）峰值差（A − B）",
        "  ΔRMS dB     带内 RMS 差（A − B）",
        "  corr        归一化互相关（Pearson，时域；±2 ms 对齐搜索）",
        "  时移 ms     corr 取最大时的时移（正 = B 比 A 晚）",
        "  play/drive  两侧 measure.json 的 plant_scale.play_gain_db / drive_dbfs 是否一致",
        "  normalized  账本不同 ⇒ 已按 D-55 归一 plant × 10^(−(target+play_gain−REF)/20)，REF=−24.5 dBFS",
        "",
        "判据（写死）:",
        "  stable    |ΔRMS| ≤ 1.0 dB 且 corr ≥ 0.98",
        "  marginal  |ΔRMS| ≤ 3.0 dB 且 corr ≥ 0.90",
        "  unstable  其余",
        "",
        "退出码:",
        "  0  至少一条 lane 完成比较（verdict 见表格；unstable ≠ 工具失败）",
        "  1  没有任何 lane 可比（两侧账本只有一侧可读 / fs 不同 / 带内全零）",
        "  2  用法错误或缺输入（tag 目录、plant_<lane>.f64 缺失或为空）——缺的 lane 标 NOT_RUN",
        "",
        "共同参数: --data-dir <DIR>（默认 /var/lib/khaen-sound/lab，或环境变量 KHAEN_SOUND_LAB）",
        "边界: 只读已有 plant 文件；不改 plant 数值、不改 measure.json、不写任何文件、不出声。",
    ]
    .join("\n")
}

/// 子命令入口（由 `cli.rs` 的 `run` 分发）。
pub fn run(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", usage());
        return Ok(0);
    }
    let (tag_a, tag_b, band) = parse_args(rest)?;
    let rep = diff(data_dir, &tag_a, &tag_b, band)?;
    print_report(&rep);
    Ok(rep.exit_code())
}

// ---------------------------------------------------------------- 参数

fn need_value(rest: &[String], i: usize, name: &str) -> Result<String> {
    match rest.get(i + 1) {
        Some(v) if !v.is_empty() && !v.starts_with("--") => Ok(v.clone()),
        _ => bail!("{name} 缺值（例：{name} 20261215-a）"),
    }
}

fn parse_hz(raw: &str) -> Result<f64> {
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => bail!("--band 的 {raw:?} 不是有限数值（例：--band 45:230）"),
    }
}

fn parse_band(raw: &str) -> Result<(f64, f64)> {
    let segs: Vec<&str> = raw.split(':').collect();
    if segs.len() != 2 {
        bail!("--band {raw:?}：需要正好两段 <lo_hz>:<hi_hz>（例：--band 45:230）");
    }
    let (lo, hi) = (parse_hz(segs[0])?, parse_hz(segs[1])?);
    if lo < 0.0 {
        bail!("--band {raw:?}：下限必须 >= 0 Hz（收到 {lo}）");
    }
    if lo >= hi {
        bail!("--band {raw:?}：要求 lo < hi（收到 lo={lo} >= hi={hi}）");
    }
    Ok((lo, hi))
}

fn parse_args(rest: &[String]) -> Result<(String, String, (f64, f64))> {
    let mut a: Option<String> = None;
    let mut b: Option<String> = None;
    let mut band = DEFAULT_BAND;
    let mut i = 0usize;
    while i < rest.len() {
        match rest[i].as_str() {
            "--a" => {
                a = Some(need_value(rest, i, "--a")?);
                i += 2;
            }
            "--b" => {
                b = Some(need_value(rest, i, "--b")?);
                i += 2;
            }
            "--band" => {
                band = parse_band(&need_value(rest, i, "--band")?)?;
                i += 2;
            }
            other => bail!(
                "plant-diff 不认参数 {other:?}（只认 --a <tagA> --b <tagB> --band <lo>:<hi> --data-dir <DIR>）\n\n{}",
                usage()
            ),
        }
    }
    let a = a.ok_or_else(|| anyhow!("缺 --a <tagA>（A 组 plant 的 tag 目录名）\n\n{}", usage()))?;
    let b = b.ok_or_else(|| anyhow!("缺 --b <tagB>（B 组 plant 的 tag 目录名）\n\n{}", usage()))?;
    Ok((a, b, band))
}

// ---------------------------------------------------------------- 读 plant

enum PlantFile {
    Loaded(Vec<f64>),
    Missing(String),
}

fn plant_path(dir: &Path, lane: usize) -> PathBuf {
    dir.join(format!("plant_{lane}.f64"))
}

/// 读一路 plant；**不存在 / 空文件**算「缺输入」（NOT_RUN + 退出码 2），读坏了算硬错误。
fn read_plant(path: &Path, tag: &str) -> Result<PlantFile> {
    if !path.exists() {
        return Ok(PlantFile::Missing(format!("{tag} 缺 {}", path.display())));
    }
    let x = io::read_f64(path)?;
    if x.is_empty() {
        return Ok(PlantFile::Missing(format!(
            "{tag} 的 {} 是空文件",
            path.display()
        )));
    }
    Ok(PlantFile::Loaded(x))
}

// ---------------------------------------------------------------- 主比较

fn diff(data_dir: &Path, tag_a: &str, tag_b: &str, band: (f64, f64)) -> Result<Report> {
    let dir_a = data_dir.join("plants").join(tag_a);
    let dir_b = data_dir.join("plants").join(tag_b);
    let ledger_a = Ledger::load(&dir_a);
    let ledger_b = Ledger::load(&dir_b);

    let fs = ledger_a
        .fs
        .or(ledger_b.fs)
        .unwrap_or_else(|| LabParams::default().fs);
    if !(fs.is_finite() && fs > 0.0) {
        bail!("measure.json 的 fs={fs} 不是正数：无法按时间口径比较");
    }
    let nyq = fs / 2.0;
    if band.1 >= nyq {
        bail!(
            "--band {:.0}:{:.0} 的上限 {:.0} Hz 不低于 Nyquist {:.0} Hz（fs={:.0}）",
            band.0,
            band.1,
            band.1,
            nyq,
            fs
        );
    }
    let fs_mismatch = match (ledger_a.fs, ledger_b.fs) {
        (Some(a), Some(b)) if (a - b).abs() > 1e-6 => Some(format!(
            "两侧 measure.json 的 fs 不同（{a:.0} vs {b:.0} Hz）：样本时基不同，不能逐样本比"
        )),
        _ => None,
    };
    let max_lag = ((ALIGN_S * fs).round() as isize).max(1);

    let mut rows = Vec::with_capacity(LANE_PHYS.len());
    let mut missing_input = false;
    for lane in 0..LANE_PHYS.len() {
        let mut row = LaneRow::blank(lane);
        row.play_a = ledger_a.lane_play(lane);
        row.play_b = ledger_b.lane_play(lane);
        row.drive_a = ledger_a.lane_drive(lane);
        row.drive_b = ledger_b.lane_drive(lane);
        row.ledger_match = ledger_match(&ledger_a, &ledger_b, lane);

        let (pa, pb) = (plant_path(&dir_a, lane), plant_path(&dir_b, lane));
        let (fa, fb) = (read_plant(&pa, "A")?, read_plant(&pb, "B")?);
        if let PlantFile::Loaded(x) = &fa {
            row.n_a = x.len();
        }
        if let PlantFile::Loaded(x) = &fb {
            row.n_b = x.len();
        }
        let (xa, xb) = match (fa, fb) {
            (PlantFile::Loaded(a), PlantFile::Loaded(b)) => (a, b),
            (fa, fb) => {
                let reason = match (fa, fb) {
                    (PlantFile::Missing(r), _) | (_, PlantFile::Missing(r)) => r,
                    // 上面已匹配 Loaded/Loaded，这里只为穷尽
                    _ => "plant 文件不可用".to_string(),
                };
                row.status = RowStatus::NotRun;
                row.reason = Some(reason);
                missing_input = true;
                rows.push(row);
                continue;
            }
        };

        if let Some((side, idx)) = first_non_finite(&xa, &xb) {
            row.status = RowStatus::Incomparable;
            row.reason = Some(format!(
                "{side} 的 plant 第 {idx} 个样本不是有限数（NaN/inf）：不能比"
            ));
            rows.push(row);
            continue;
        }
        if let Some(m) = &fs_mismatch {
            row.status = RowStatus::Incomparable;
            row.reason = Some(m.clone());
            rows.push(row);
            continue;
        }
        let min_len = (max_lag as usize) * 2 + 16;
        if xa.len() < min_len || xb.len() < min_len {
            row.status = RowStatus::Incomparable;
            row.reason = Some(format!(
                "样本太少（A {} / B {}，对齐搜索本身就要 {} 点）：相关系数没有意义",
                xa.len(),
                xb.len(),
                min_len
            ));
            rows.push(row);
            continue;
        }

        // 激励账本：两侧都可归一到同一 REF 才能比幅度（D-55）。
        let scale_a = ledger_a.lane_scale(lane);
        let scale_b = ledger_b.lane_scale(lane);
        let (ga, gb, normalized, note) = match (scale_a, scale_b) {
            (Some(Scale::Drive(da)), Some(Scale::Drive(db))) => {
                if (da - db).abs() <= LEDGER_TOL_DB {
                    (1.0, 1.0, false, None)
                } else {
                    (
                        db_to_scale(da, REF_DBFS),
                        db_to_scale(db, REF_DBFS),
                        true,
                        Some(format!(
                            "已按 D-55 归一：drive_dbfs A {da:+.2} / B {db:+.2} ⇒ REF {REF_DBFS:+.1} dBFS"
                        )),
                    )
                }
            }
            (Some(Scale::Play(pa)), Some(Scale::Play(pb))) => {
                if (pa - pb).abs() <= LEDGER_TOL_DB {
                    (1.0, 1.0, false, None)
                } else {
                    (
                        db_to_scale(pa, 0.0),
                        db_to_scale(pb, 0.0),
                        true,
                        Some(format!(
                            "只知播放增益（target 未知）：play_gain_db A {pa:+.2} / B {pb:+.2}，按之差归一（前提：两次 stim 目标电平相同）"
                        )),
                    )
                }
            }
            (None, None) => (
                1.0,
                1.0,
                false,
                Some(
                    "两侧都没有激励账本：绝对标度未知（D-55），只能裸比——判据只在两次采集用同一激励时成立"
                        .to_string(),
                ),
            ),
            _ => {
                row.status = RowStatus::Incomparable;
                row.reason = Some(
                    "两侧激励账本对不齐（只有一侧可读，或一侧是 drive_dbfs、另一侧只有 play_gain_db）：无法归一，不猜"
                        .to_string(),
                );
                rows.push(row);
                continue;
            }
        };
        row.normalized = normalized;
        row.ledger_unknown = scale_a.is_none() && scale_b.is_none();
        row.note = note;

        let ya = band_limited(&scale_signal(&xa, ga), band, fs);
        let yb = band_limited(&scale_signal(&xb, gb), band, fs);
        let (Some(peak_a), Some(peak_b)) = (peak_db(&ya), peak_db(&yb)) else {
            row.status = RowStatus::Incomparable;
            row.reason = Some("带内信号全零（峰值 = 0）：无量可算".to_string());
            rows.push(row);
            continue;
        };
        let (Some(rms_a), Some(rms_b)) = (rms_db(&ya), rms_db(&yb)) else {
            row.status = RowStatus::Incomparable;
            row.reason = Some("带内能量为零：无量可算".to_string());
            rows.push(row);
            continue;
        };
        let Some((corr, lag)) = best_corr(&ya, &yb, max_lag) else {
            row.status = RowStatus::Incomparable;
            row.reason = Some("对齐搜索窗口内重叠不足：算不出互相关".to_string());
            rows.push(row);
            continue;
        };

        row.status = RowStatus::Compared;
        row.peak_diff_db = Some(peak_a - peak_b);
        row.rms_diff_db = Some(rms_a - rms_b);
        row.corr = Some(corr);
        row.lag_samples = Some(lag);
        row.verdict = Some(Verdict::of(rms_a - rms_b, corr));
        rows.push(row);
    }

    Ok(Report {
        tag_a: tag_a.to_string(),
        tag_b: tag_b.to_string(),
        dir_a,
        dir_b,
        fs,
        band,
        align_ms: max_lag as f64 * 1e3 / fs,
        ledger_a,
        ledger_b,
        fs_mismatch,
        rows,
        missing_input,
    })
}

/// 两侧 play_gain_db 与 drive_dbfs 是否**都**一致（None = 账本不全，无法断言）。
fn ledger_match(a: &Ledger, b: &Ledger, lane: usize) -> Option<bool> {
    let (pa, pb) = (a.lane_play(lane), b.lane_play(lane));
    let (da, db) = (a.lane_drive(lane), b.lane_drive(lane));
    match (pa, pb, da, db) {
        (Some(pa), Some(pb), Some(da), Some(db)) => {
            Some((pa - pb).abs() <= LEDGER_TOL_DB && (da - db).abs() <= LEDGER_TOL_DB)
        }
        _ => None,
    }
}

fn first_non_finite(a: &[f64], b: &[f64]) -> Option<(&'static str, usize)> {
    if let Some(i) = a.iter().position(|v| !v.is_finite()) {
        return Some(("A", i));
    }
    b.iter().position(|v| !v.is_finite()).map(|i| ("B", i))
}

/// 把 plant 乘上 `10^(−(db − ref)/20)`（D-55 归一；ref 同样的两侧会消掉）。
fn db_to_scale(db: f64, ref_db: f64) -> f64 {
    10f64.powf(-(db - ref_db) / 20.0)
}

fn scale_signal(x: &[f64], g: f64) -> Vec<f64> {
    if g == 1.0 {
        return x.to_vec();
    }
    x.iter().map(|v| v * g).collect()
}

// ---------------------------------------------------------------- 带内量

/// 带通（复用测量链的线性相位 FIR，两侧各补 FIR 长度零，消掉 `fft_conv_same` 的边缘截断）。
fn band_limited(x: &[f64], band: (f64, f64), fs: f64) -> Vec<f64> {
    let pad = FIR_TAPS;
    let mut padded = vec![0.0f64; x.len() + 2 * pad];
    padded[pad..pad + x.len()].copy_from_slice(x);
    let y = bandpass(&padded, band.0, band.1, FIR_TAPS, fs);
    y[pad..pad + x.len()].to_vec()
}

fn peak_db(x: &[f64]) -> Option<f64> {
    let m = x.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
    if m > 0.0 && m.is_finite() {
        Some(20.0 * m.log10())
    } else {
        None
    }
}

fn rms_db(x: &[f64]) -> Option<f64> {
    if x.is_empty() {
        return None;
    }
    let ms = x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64;
    if ms > 0.0 && ms.is_finite() {
        Some(10.0 * ms.log10())
    } else {
        None
    }
}

/// 归一化互相关（Pearson，时域）：在 ±`max_lag` 内找最佳对齐，返回 `(corr, lag)`。
///
/// 口径：`x[i] ≈ y[i + lag]`（正 lag = B 比 A 晚）。重叠区各自去均值、按自身能量归一，
/// 所以对**整体幅度不敏感**（幅度差由 ΔRMS 列判）；对时移敏感，这正是 ±2 ms 搜索要处理的。
fn best_corr(x: &[f64], y: &[f64], max_lag: isize) -> Option<(f64, isize)> {
    let mut best: Option<(f64, isize)> = None;
    for lag in -max_lag..=max_lag {
        let lo = if lag < 0 { (-lag) as usize } else { 0 };
        let hi = {
            let t = y.len() as isize - lag;
            if t <= 0 {
                0
            } else {
                (t as usize).min(x.len())
            }
        };
        if hi <= lo + 1 {
            continue;
        }
        let (mut sx, mut sy, mut sxx, mut syy, mut sxy) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for i in lo..hi {
            let a = x[i];
            let b = y[(i as isize + lag) as usize];
            sx += a;
            sy += b;
            sxx += a * a;
            syy += b * b;
            sxy += a * b;
        }
        let m = (hi - lo) as f64;
        let vx = m * sxx - sx * sx;
        let vy = m * syy - sy * sy;
        if vx <= 0.0 || vy <= 0.0 {
            continue;
        }
        let r = (m * sxy - sx * sy) / (vx * vy).sqrt();
        if !r.is_finite() {
            continue;
        }
        // 同分取 |lag| 小的：别把噪声级的并列当成「有 2 ms 时移」
        let better = match best {
            None => true,
            Some((br, bs)) => r > br + 1e-12 || ((r - br).abs() <= 1e-12 && lag.abs() < bs.abs()),
        };
        if better {
            best = Some((r, lag));
        }
    }
    best
}

// ---------------------------------------------------------------- 输出

fn fmt_opt(v: Option<f64>, f: impl Fn(f64) -> String) -> String {
    v.map(f).unwrap_or_else(|| "未知（不猜）".to_string())
}

fn fmt_diff(v: Option<f64>) -> String {
    v.map(|x| {
        // -0.00 / +0.00 这种噪声级差异统一显示成 +0.00（否则一眼像「有 0.005 dB 差」）
        let x = if x.abs() < 0.005 { 0.0 } else { x };
        format!("{x:+.2}")
    })
    .unwrap_or_else(|| "—".to_string())
}

fn fmt_corr(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.4}"))
        .unwrap_or_else(|| "—".to_string())
}

fn fmt_pair(a: Option<f64>, b: Option<f64>) -> String {
    match (a, b) {
        (Some(x), Some(y)) => format!("{x:+.2}/{y:+.2}"),
        (Some(x), None) => format!("{x:+.2}/?"),
        (None, Some(y)) => format!("?/{y:+.2}"),
        (None, None) => "?/?".to_string(),
    }
}

fn fmt_lag(s: Option<isize>, fs: f64) -> String {
    s.map(|v| format!("{:+.2}", v as f64 * 1e3 / fs))
        .unwrap_or_else(|| "—".to_string())
}

fn n_text(n: usize) -> String {
    if n == 0 {
        "—".to_string()
    } else {
        n.to_string()
    }
}

fn print_report(rep: &Report) {
    outln!("khaen-sound lab plant-diff —— 比较两次 plant 采集（只读；不重算 plant、不改 measure.json、不出声）");
    outln!("  A {}", rep.dir_a.display());
    outln!("    {}", rep.ledger_a.summary());
    outln!("  B {}", rep.dir_b.display());
    outln!("    {}", rep.ledger_b.summary());
    outln!(
        "  带 {:.0}–{:.0} Hz；对齐搜索 ±{:.1} ms（±{} 采样 @ {:.0} Hz）；D-55 参考电平 REF={:+.1} dBFS",
        rep.band.0,
        rep.band.1,
        rep.align_ms,
        (rep.align_ms * 1e-3 * rep.fs).round(),
        rep.fs,
        REF_DBFS
    );
    if let Some(m) = &rep.fs_mismatch {
        outln!("  ⚠ {m}");
    }
    if rep.tag_a == rep.tag_b {
        outln!(
            "  ⚠ A 与 B 是同一个 tag（{}）：读的是同一份文件，stable 是必然的",
            rep.tag_a
        );
    }
    outln!();
    outln!(
        "{:<5} {:>7} {:>7} {:>9} {:>9} {:>8} {:>8}  {:<17} {:<19} {:>4} {:>6} {:>10}",
        "lane",
        "n_a",
        "n_b",
        "Δ峰值dB",
        "ΔRMSdB",
        "corr",
        "时移ms",
        "play A/B dB",
        "drive A/B dBFS",
        "账本",
        "归一",
        "verdict"
    );
    for r in &rep.rows {
        let verdict = r
            .verdict
            .map(Verdict::as_str)
            .unwrap_or_else(|| r.status.as_str());
        outln!(
            "{:<5} {:>7} {:>7} {:>9} {:>9} {:>8} {:>8}  {:<17} {:<19} {:>4} {:>6} {:>10}",
            r.lane,
            n_text(r.n_a),
            n_text(r.n_b),
            fmt_diff(r.peak_diff_db),
            fmt_diff(r.rms_diff_db),
            fmt_corr(r.corr),
            fmt_lag(r.lag_samples, rep.fs),
            fmt_pair(r.play_a, r.play_b),
            fmt_pair(r.drive_a, r.drive_b),
            match r.ledger_match {
                Some(true) => "✓",
                Some(false) => "✗",
                None => "?",
            },
            if r.normalized { "true" } else { "false" },
            verdict
        );
    }
    outln!();
    for r in &rep.rows {
        match r.status {
            RowStatus::Compared => {
                let mut line = format!(
                    "lane{}: RMS 差 {:.2} dB / corr {:.4}",
                    r.lane,
                    r.rms_diff_db.unwrap_or(0.0).abs(),
                    r.corr.unwrap_or(0.0)
                );
                if let Some(n) = &r.note {
                    line.push_str(&format!("（{n}）"));
                }
                line.push_str(&format!(
                    " → {}",
                    r.verdict.map(Verdict::as_str).unwrap_or("?")
                ));
                outln!("  {line}");
            }
            _ => outln!(
                "  lane{}: {} —— {}",
                r.lane,
                r.status.as_str(),
                r.reason.as_deref().unwrap_or("（无原因）")
            ),
        }
    }
    outln!();
    outln!(
        "判据：stable = |ΔRMS| ≤ {RMS_STABLE_DB:.1} dB 且 corr ≥ {CORR_STABLE:.2}；marginal = |ΔRMS| ≤ {RMS_MARGINAL_DB:.1} dB 且 corr ≥ {CORR_MARGINAL:.2}；其余 unstable。"
    );
    let count = |v: Verdict| rep.rows.iter().filter(|r| r.verdict == Some(v)).count();
    let not_run = rep
        .rows
        .iter()
        .filter(|r| r.status == RowStatus::NotRun)
        .count();
    let incomparable = rep
        .rows
        .iter()
        .filter(|r| r.status == RowStatus::Incomparable)
        .count();
    outln!(
        "结论：stable {} / marginal {} / unstable {} / NOT_RUN {} / 不可比 {}（共 {} lane）",
        count(Verdict::Stable),
        count(Verdict::Marginal),
        count(Verdict::Unstable),
        not_run,
        incomparable,
        rep.rows.len()
    );
    if rep.compared() > 0 {
        let worst_rms = rep
            .rows
            .iter()
            .filter(|r| r.rms_diff_db.is_some())
            .max_by(|a, b| {
                a.rms_diff_db
                    .unwrap_or(0.0)
                    .abs()
                    .total_cmp(&b.rms_diff_db.unwrap_or(0.0).abs())
            });
        let min_corr = rep
            .rows
            .iter()
            .filter(|r| r.corr.is_some())
            .min_by(|a, b| a.corr.unwrap_or(0.0).total_cmp(&b.corr.unwrap_or(0.0)));
        if let (Some(w), Some(m)) = (worst_rms, min_corr) {
            outln!(
                "汇总：最大 |ΔRMS| {:.2} dB（lane{}）、最小 corr {:.4}（lane{}）",
                w.rms_diff_db.unwrap_or(0.0).abs(),
                w.lane,
                m.corr.unwrap_or(0.0),
                m.lane
            );
        }
    }
    let unknown_ledger = rep.rows.iter().filter(|r| r.ledger_unknown).count();
    if unknown_ledger > 0 {
        outln!(
            "提示：{unknown_ledger} 个 lane 两侧都没有激励账本（D-55）：绝对标度不可比，裸比只在「两次采集同一激励」的前提下成立。"
        );
    }
    if rep.missing_input {
        outln!("缺输入：NOT_RUN 是缺文件，不是判据不通过——其余 lane 照算，缺失不拿 0 冒充。");
    }
    match rep.exit_code() {
        0 => {}
        1 => outln!("退出码 1：没有任何 lane 完成比较（全部不可比，见各行原因）。"),
        _ => outln!("退出码 2：缺输入（tag 目录或 plant_<lane>.f64 缺失/为空）。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ------------------------------------------------------------ 合成 f64 文件

    fn case_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("khaen-plant-diff-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建临时根目录");
        root
    }

    fn tag_dir(root: &Path, tag: &str) -> PathBuf {
        root.join("plants").join(tag)
    }

    /// 合成「像 plant 的一小段」：80 Hz 高斯包络脉冲（带内 45–230 Hz，衰减快、尾巴短）。
    fn burst(fs: f64) -> Vec<f64> {
        const N: usize = 4096;
        let two_pi = 2.0 * std::f64::consts::PI;
        (0..N)
            .map(|i| {
                let t = i as f64 / fs;
                let env = (-((t - 0.010) / 0.006).powi(2)).exp();
                (two_pi * 80.0 * t).sin() * env
            })
            .collect()
    }

    fn shift(x: &[f64], k: usize) -> Vec<f64> {
        let mut y = vec![0.0f64; x.len()];
        for (i, v) in y.iter_mut().enumerate() {
            if i >= k {
                *v = x[i - k];
            }
        }
        y
    }

    fn write_plants(root: &Path, tag: &str, plants: &[Option<Vec<f64>>]) {
        let dir = tag_dir(root, tag);
        io::ensure_dir(&dir).expect("建 tag 目录");
        for (k, p) in plants.iter().enumerate() {
            if let Some(x) = p {
                io::write_f64(dir.join(format!("plant_{k}.f64")), x).expect("写 plant");
            }
        }
    }

    fn write_meta(root: &Path, tag: &str, meta: &Value) {
        let dir = tag_dir(root, tag);
        io::ensure_dir(&dir).expect("建 tag 目录");
        io::write_text(
            dir.join("measure.json"),
            &serde_json::to_string_pretty(meta).expect("序列化 measure.json"),
        )
        .expect("写 measure.json");
    }

    /// 完整 tag：5 路 plant + 一份带完整账本的 measure.json（multi_offset 口径）。
    fn write_tag(
        root: &Path,
        tag: &str,
        plants: &[Option<Vec<f64>>],
        play_gain_db: f64,
        target_dbfs: f64,
    ) {
        write_plants(root, tag, plants);
        let drive = target_dbfs + play_gain_db;
        let meta = json!({
            "schema": "khaen-sound-lab/plant/v1",
            "layout": "multi_offset",
            "tag": tag,
            "fs": 48000.0,
            "plant_scale": {"play_gain_db": play_gain_db, "drive_dbfs": drive},
            "stim": {
                "target_peak_dbfs": target_dbfs,
                "play_gain_db": play_gain_db,
                "drive_dbfs": drive,
            },
            "lanes": (0..plants.len())
                .map(|k| json!({"lane": k, "play_gain_db": play_gain_db}))
                .collect::<Vec<_>>(),
        });
        write_meta(root, tag, &meta);
    }

    /// 5 路各写同一段波形（乘个逐 lane 系数，模拟「每路不同」）。
    fn lanes_from(base: &[f64]) -> Vec<Option<Vec<f64>>> {
        (0..LANE_PHYS.len())
            .map(|k| {
                let g = 0.6 + 0.1 * k as f64;
                Some(base.iter().map(|v| v * g).collect())
            })
            .collect()
    }

    fn scaled(plants: &[Option<Vec<f64>>], g: f64) -> Vec<Option<Vec<f64>>> {
        plants
            .iter()
            .map(|p| p.as_ref().map(|x| x.iter().map(|v| v * g).collect()))
            .collect()
    }

    fn shifted(plants: &[Option<Vec<f64>>], k: usize) -> Vec<Option<Vec<f64>>> {
        plants
            .iter()
            .map(|p| p.as_ref().map(|x| shift(x, k)))
            .collect()
    }

    const FS: f64 = 48000.0;

    // ------------------------------------------------------------ 验收 1：复制两份

    #[test]
    fn identical_plants_are_stable_for_every_lane() {
        let root = case_root("identical");
        let plants = lanes_from(&burst(FS));
        write_tag(&root, "a", &plants, 0.0, -24.5);
        write_tag(&root, "b", &plants, 0.0, -24.5);

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 0);
        assert_eq!(rep.compared(), LANE_PHYS.len());
        for r in &rep.rows {
            assert_eq!(r.status, RowStatus::Compared);
            assert_eq!(r.verdict, Some(Verdict::Stable), "lane{}: {r:?}", r.lane);
            assert_eq!(r.n_a, 4096);
            assert_eq!(r.n_b, 4096);
            let d = r.rms_diff_db.expect("有 RMS 差");
            assert!(d.abs() < 1e-9, "RMS 差应 < 1e-9 dB，实际 {d:e}");
            assert!(r.corr.expect("有 corr") >= 0.9999);
            assert!(!r.normalized, "账本相同不该归一");
            assert_eq!(r.ledger_match, Some(true));
            assert_eq!(r.lag_samples, Some(0));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------- 验收 2：×2 但账本差 6.02 dB ⇒ 归一后 stable

    #[test]
    fn gain_times_two_normalizes_away_with_matching_ledger_delta() {
        let root = case_root("gain-normalized");
        let base = lanes_from(&burst(FS));
        let play_a = 0.0;
        let play_b = 6.020_599_9; // +6.02 dB：整幅 ×2 正好是它的标度
        write_tag(&root, "a", &base, play_a, -24.5);
        // B 的 plant 整幅 ×2 = drive 高 6.02 dB ⇒ 账本必须也高 6.02 dB，归一后应重合
        write_tag(&root, "b", &scaled(&base, 2.0), play_b, -24.5);

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 0);
        for r in &rep.rows {
            assert!(r.normalized, "lane{}: 账本不同应标 normalized=true", r.lane);
            assert_eq!(r.verdict, Some(Verdict::Stable), "lane{}: {r:?}", r.lane);
            let d = r.rms_diff_db.expect("有 RMS 差");
            assert!(d.abs() < 1e-6, "归一后 RMS 差应 ≈ 0，实际 {d:e}");
            assert!(r.corr.expect("有 corr") > 0.9999);
            let dp = r.play_b.unwrap() - r.play_a.unwrap();
            assert!((dp - 6.020_599_9).abs() < 1e-6, "play_gain 差 {dp}");
            assert!(
                r.ledger_match == Some(false),
                "数值不同但账本两边齐全 ⇒ false"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------- 验收 2b：×2 且账本相同 ⇒ unstable

    #[test]
    fn gain_times_two_with_same_ledger_is_unstable() {
        let root = case_root("gain-unstable");
        let base = lanes_from(&burst(FS));
        write_tag(&root, "a", &base, 0.0, -24.5);
        write_tag(&root, "b", &scaled(&base, 2.0), 0.0, -24.5);

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 0);
        for r in &rep.rows {
            assert!(!r.normalized, "账本相同不该归一");
            let d = r.rms_diff_db.expect("有 RMS 差");
            assert!(
                (d.abs() - 6.020_599_9).abs() < 1e-6,
                "即 ±20log10(2) dB，实际 {d}"
            );
            // 互相关对幅度不敏感（仍是 1），所以「必须 unstable」只能靠 ΔRMS
            assert!(r.corr.expect("有 corr") > 0.9999);
            assert_eq!(r.verdict, Some(Verdict::Unstable), "lane{}: {r:?}", r.lane);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ 验收 3：时移

    #[test]
    fn one_millisecond_shift_aligns_and_stays_stable() {
        let root = case_root("shift-1ms");
        let base = lanes_from(&burst(FS));
        // 48 采样 @48 kHz = 1 ms
        write_tag(&root, "a", &base, 0.0, -24.5);
        write_tag(&root, "b", &shifted(&base, 48), 0.0, -24.5);

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 0);
        for r in &rep.rows {
            assert_eq!(r.verdict, Some(Verdict::Stable), "lane{}: {r:?}", r.lane);
            assert_eq!(r.lag_samples, Some(48), "对齐搜索应找到 1 ms");
            assert!(r.corr.expect("有 corr") >= 0.9999);
            // 平移把最后 48 个样本挤出了窗口：带通 FIR 的尾部振铃在那里还有约 2e-4 dB 的能量，
            // 所以 RMS 差不是 0，但远小于 1.0 dB 判据（实测 ≈ −2.2e-4 dB）。
            let d = r.rms_diff_db.expect("有 RMS 差");
            assert!(d.abs() < 0.01, "1 ms 平移后 RMS 差应可忽略，实际 {d:e}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fifty_millisecond_shift_is_unstable() {
        let root = case_root("shift-50ms");
        let base = lanes_from(&burst(FS));
        // 2400 采样 @48 kHz = 50 ms，远在 ±2 ms 搜索窗之外
        write_tag(&root, "a", &base, 0.0, -24.5);
        write_tag(&root, "b", &shifted(&base, 2400), 0.0, -24.5);

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 0);
        for r in &rep.rows {
            let corr = r.corr.expect("有 corr");
            assert!(
                corr < 0.5,
                "lane{}: 50 ms 错位后 corr 应很低，实际 {corr}",
                r.lane
            );
            // 幅度几乎不变（能量都在），所以「不稳定」这个结论只能来自 corr
            assert!(
                r.rms_diff_db.expect("有 RMS 差").abs() < 0.1,
                "lane{}: RMS 差应很小",
                r.lane
            );
            assert_eq!(r.verdict, Some(Verdict::Unstable), "lane{}: {r:?}", r.lane);
            assert!(
                r.lag_samples.expect("有 lag").abs() <= 96,
                "对齐只在 ±2 ms 内找"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ 验收 4：缺 lane ⇒ NOT_RUN + 2

    #[test]
    fn missing_lane_is_not_run_and_exit_code_two() {
        let root = case_root("missing-lane");
        let base = lanes_from(&burst(FS));
        write_tag(&root, "a", &base, 0.0, -24.5);
        let mut partial = base.clone();
        partial[3] = None;
        write_tag(&root, "b", &partial, 0.0, -24.5);

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 2, "缺文件是缺输入（2）");
        assert!(rep.missing_input);
        assert_eq!(rep.compared(), LANE_PHYS.len() - 1);
        assert_eq!(rep.rows[3].status, RowStatus::NotRun);
        assert!(rep.rows[3]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("plant_3.f64"));
        assert!(rep.rows[3].verdict.is_none(), "NOT_RUN 不能编 verdict");
        for k in [0usize, 1, 2, 4] {
            assert_eq!(rep.rows[k].status, RowStatus::Compared);
            assert_eq!(rep.rows[k].verdict, Some(Verdict::Stable));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_tag_is_all_not_run_and_exit_code_two() {
        let root = case_root("missing-tag");
        let base = lanes_from(&burst(FS));
        write_tag(&root, "a", &base, 0.0, -24.5);
        // B 目录整个不存在
        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 2);
        assert_eq!(rep.compared(), 0);
        assert!(rep
            .rows
            .iter()
            .all(|r| r.status == RowStatus::NotRun && r.verdict.is_none()));
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ 全部不可比 ⇒ 1

    #[test]
    fn one_sided_ledger_is_incomparable_and_exit_code_one() {
        let root = case_root("incomparable");
        let base = lanes_from(&burst(FS));
        write_tag(&root, "a", &base, 0.0, -24.5);
        // B 有文件、只能读到 play_gain（drive 未知）⇒ A 是 Drive、B 是 Play ⇒ 对不齐，不猜
        write_plants(&root, "b", &base);
        write_meta(
            &root,
            "b",
            &json!({
                "schema": "khaen-sound-lab/plant/v1",
                "layout": "multi_offset",
                "fs": 48000.0,
                "plant_scale": {"play_gain_db": 0.0},
            }),
        );

        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 1, "全部不可比是 1（不是缺输入）");
        assert!(!rep.missing_input);
        assert_eq!(rep.compared(), 0);
        assert!(rep
            .rows
            .iter()
            .all(|r| r.status == RowStatus::Incomparable && r.verdict.is_none()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_ledger_on_either_side_compares_raw_with_warning() {
        let root = case_root("no-ledger");
        let base = lanes_from(&burst(FS));
        write_plants(&root, "a", &base);
        write_plants(&root, "b", &base);
        let rep = diff(&root, "a", "b", DEFAULT_BAND).expect("比较应成功");
        assert_eq!(rep.exit_code(), 0);
        assert_eq!(rep.compared(), LANE_PHYS.len());
        for r in &rep.rows {
            assert!(r.ledger_unknown, "两侧都无账本要标出来");
            assert!(r.note.as_deref().unwrap_or("").contains("D-55"));
            assert_eq!(r.verdict, Some(Verdict::Stable));
            assert!(!r.normalized);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ 判据 & 参数

    #[test]
    fn verdict_thresholds_are_inclusive_and_conjunctive() {
        assert_eq!(Verdict::of(0.0, 1.0), Verdict::Stable);
        assert_eq!(Verdict::of(1.0, 0.98), Verdict::Stable, "边界含等号");
        assert_eq!(Verdict::of(1.0, 0.9799), Verdict::Marginal);
        assert_eq!(Verdict::of(1.4, 0.95), Verdict::Marginal);
        assert_eq!(Verdict::of(3.0, 0.90), Verdict::Marginal, "边界含等号");
        assert_eq!(Verdict::of(3.000_1, 0.95), Verdict::Unstable);
        assert_eq!(Verdict::of(0.2, 0.89), Verdict::Unstable);
        // 同一账本下整幅 ×2：corr 仍是 1，单看 corr 会放过 ⇒ 必须 unstable
        assert_eq!(Verdict::of(6.020_599_9, 1.0), Verdict::Unstable);
        // 50 ms 错位：ΔRMS 几乎为 0，单看 ΔRMS 会放过 ⇒ 也必须 unstable
        assert_eq!(Verdict::of(0.0, 0.2), Verdict::Unstable);
    }

    #[test]
    fn band_option_parsing() {
        assert_eq!(parse_band("45:230").unwrap(), (45.0, 230.0));
        assert_eq!(parse_band(" 45 : 230 ").unwrap(), (45.0, 230.0));
        for bad in [
            "45", "45:", ":230", "230:45", "abc:def", "45:45", "-1:230", "45:inf",
        ] {
            let e = parse_band(bad).expect_err("必须拒绝");
            assert!(e.to_string().contains("--band"), "{bad:?}: {e}");
        }
        assert_eq!(DEFAULT_BAND, (45.0, 230.0));
    }

    #[test]
    fn args_require_a_and_b() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(parse_args(&v(&["--a", "x"])).is_err());
        assert!(parse_args(&v(&["--b", "y"])).is_err());
        assert!(parse_args(&v(&["--a", "x", "--b", "y"])).is_ok());
        assert_eq!(
            parse_args(&v(&["--a", "x", "--b", "y", "--band", "50:200"])).unwrap(),
            ("x".to_string(), "y".to_string(), (50.0, 200.0))
        );
        // 缺值 / 不认识的参数都不能静默当默认
        assert!(parse_args(&v(&["--a", "--b", "y"])).is_err());
        assert!(parse_args(&v(&["--a", "x", "--b", "y", "--json"])).is_err());
    }

    #[test]
    fn usage_documents_subcommand_criteria_and_exit_codes() {
        let u = usage();
        for needle in [
            "plant-diff",
            "--a <tagA>",
            "--b <tagB>",
            "--band 45:230",
            "stable",
            "marginal",
            "unstable",
            "normalized",
            "退出码",
            "D-55",
        ] {
            assert!(u.contains(needle), "用法里缺 {needle:?}");
        }
    }

    /// 端到端：`run` 把缺 lane 的退出码如实传出去（2），且 --help 不读任何文件。
    #[test]
    fn run_propagates_exit_code_and_help() {
        let root = case_root("run");
        let base = lanes_from(&burst(FS));
        write_tag(&root, "a", &base, 0.0, -24.5);
        let mut partial = base.clone();
        partial[0] = None;
        write_tag(&root, "b", &partial, 0.0, -24.5);

        let args: Vec<String> = ["--a", "a", "--b", "b"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(run(&root, &args).expect("run 应返回退出码"), 2);
        let help: Vec<String> = ["--help"].iter().map(|s| s.to_string()).collect();
        assert_eq!(run(&root, &help).expect("--help 应成功"), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
