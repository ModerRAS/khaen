//! report.rs —— 版本登记（version.json）、指标表、report.md、A/B 对比表。
//!
//! 版本化要求（2026-12 需求）：version.json 必须含 id、algo、params、
//! plants(sha256+len)、coeffs(sha256+len)、指标、status(candidate/adopted/rejected)、
//! reject_reason。这里就是唯一写这些的地方。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::cfg::LANE_PHYS;
use crate::io;

pub const SCHEMA: &str = "khaen-sound-lab/version/v1";

/// Markdown 代码块围栏（用转义写，源码里不出现裸反引号）。
pub const FENCE: &str = "\u{60}\u{60}\u{60}";

pub fn version_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join(id)
}

/// 一个文件的 {name, len, sha256}（sha256 完整 64 位，便于设备间核对）。
pub fn file_ref(path: &Path, name: &str) -> Value {
    let (len, sha) = io::file_ref(path);
    json!({ "name": name, "len": len, "sha256": sha })
}

pub fn write_version_json(vdir: &Path, v: &Value) -> Result<()> {
    io::ensure_dir(vdir)?;
    io::write_text(vdir.join("version.json"), &serde_json::to_string_pretty(v)?)
}

pub fn read_version_json(vdir: &Path) -> Result<Value> {
    let p = vdir.join("version.json");
    let t = io::read_text(&p)?;
    serde_json::from_str(&t).with_context(|| format!("{} 不是合法 JSON", p.display()))
}

pub fn write_metrics_json(vdir: &Path, v: &Value) -> Result<()> {
    io::ensure_dir(vdir)?;
    let body = json!({
        "schema": "khaen-sound-lab/metrics/v1",
        "id": v.get("id"),
        "algo": v.get("algo"),
        "params": v.get("params"),
        "metrics": v.get("metrics"),
    });
    io::write_text(
        vdir.join("metrics.json"),
        &serde_json::to_string_pretty(&body)?,
    )
}

/// 扫描 data_dir 下所有带 version.json 的目录。
pub fn list_versions(data_dir: &Path) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let rd = match std::fs::read_dir(data_dir) {
        Ok(r) => r,
        Err(_) => return Ok(out),
    };
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_dir() || !p.join("version.json").exists() {
            continue;
        }
        match read_version_json(&p) {
            Ok(v) => out.push(v),
            Err(err) => eprintln!("跳过 {}：{err}", p.display()),
        }
    }
    out.sort_by(|a, b| {
        let ka = (
            version_number(a),
            a.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        );
        let kb = (
            version_number(b),
            b.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        );
        ka.cmp(&kb)
    });
    Ok(out)
}

/// 版本序号：v1 / x3 里的数字部分。
pub fn version_number(v: &Value) -> u32 {
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
    let s = id.trim_start_matches(['v', 'x', 'V', 'X']);
    s.chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(u32::MAX)
}

fn s_of(v: &Value, path: &[&str]) -> String {
    let mut cur = v;
    for k in path {
        match cur.get(k) {
            Some(x) => cur = x,
            None => return "-".to_string(),
        }
    }
    match cur {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_string(),
        other => other.to_string(),
    }
}

fn f_of(v: &Value, path: &[&str]) -> Option<f64> {
    let mut cur = v;
    for k in path {
        cur = cur.get(k)?;
    }
    cur.as_f64()
}

/// 取第 k 条 lane 的指标对象。
pub fn lane_metrics(v: &Value, lane: usize) -> Option<&Value> {
    v.get("metrics")?
        .get("lanes")?
        .as_array()?
        .iter()
        .find(|x| x.get("lane").and_then(|z| z.as_u64()) == Some(lane as u64))
}

fn row_spread(v: &Value, lane: usize) -> (Option<f64>, Option<f64>) {
    match lane_metrics(v, lane) {
        None => (None, None),
        Some(m) => (
            f_of(m, &["before", "spread_db"]),
            f_of(m, &["after", "spread_db"]),
        ),
    }
}

fn row_edc50(v: &Value, lane: usize) -> (Option<f64>, Option<f64>) {
    match lane_metrics(v, lane) {
        None => (None, None),
        Some(m) => (
            f_of(m, &["before", "edc50_db"]),
            f_of(m, &["after", "edc50_db"]),
        ),
    }
}

fn fmt_opt(v: Option<f64>, width: usize, prec: usize) -> String {
    match v {
        Some(x) => format!("{x:width$.prec$}"),
        None => format!("{:>width$}", "-", width = width),
    }
}

fn status_zh(s: &str) -> &'static str {
    match s {
        "candidate" => "候选",
        "adopted" => "已采用",
        "rejected" => "已否决",
        _ => "-",
    }
}

/// lab list 的表（lane 4 = 物理 ch7 低音炮，验收就盯这一列）。
pub fn version_table(vs: &[Value]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<22} {:<14} {:>7} {:>8} {:>10}  {:>20}  {:>22}  {:<10} {:>9}\n",
        "版本",
        "算法",
        "前视ms",
        "tail",
        "滤波长度",
        "起伏 dB(前->后)",
        "EDC50 dB(前->后)",
        "状态",
        "峰值/余量dB"
    ));
    out.push_str(&"-".repeat(160));
    out.push('\n');
    for v in vs {
        let id = s_of(v, &["id"]);
        let algo = s_of(v, &["algo"]);
        let look = f_of(v, &["params", "lookahead_ms"]).unwrap_or(f64::NAN);
        let tail = v
            .get("params")
            .and_then(|p| p.get("tail"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let flen = v
            .get("params")
            .and_then(|p| p.get("filter_len"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let (sb, sa) = row_spread(v, 4);
        let (eb, ea) = row_edc50(v, 4);
        let status = s_of(v, &["status"]);
        let note = s_of(v, &["reject_reason"]);
        // 增益需求：联合解看 metrics.joint，逐列解看 metrics.gain_budget。
        let joint = v.get("metrics").and_then(|m| m.get("joint"));
        let gain = match (joint, v.get("metrics").and_then(|m| m.get("gain_budget"))) {
            (Some(j), _) => j
                .get("lane_margin_db")
                .and_then(|a| a.as_array())
                .and_then(|a| {
                    a.iter()
                        .filter_map(|x| x.as_f64())
                        .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |y| y.min(x))))
                })
                .map(|m| format!("{m:+.2}")),
            (None, Some(gb)) => gb
                .get("worst_margin_db")
                .and_then(|x| x.as_f64())
                .map(|m| format!("{m:+.2}")),
            _ => None,
        };
        out.push_str(&format!(
            "{:<22} {:<14} {:>7.0} {:>8} {:>10}  {:>9} -> {:>8}  {:>9} -> {:>10}  {:<10} {:>9}{}\n",
            id,
            algo,
            look,
            tail,
            flen,
            fmt_opt(sb, 9, 2),
            fmt_opt(sa, 8, 2),
            fmt_opt(eb, 9, 2),
            fmt_opt(ea, 10, 2),
            status_zh(&status),
            gain.unwrap_or_else(|| "-".to_string()),
            if note == "-" || note.is_empty() {
                String::new()
            } else {
                format!("（{}）", note)
            }
        ));
    }
    out
}

/// 一条 lane 的指标行（design / verify 用）。
pub fn lane_table(v: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<5} {:>4} {:>10} {:>10} {:>10} {:>10} {:>12} {:>12}\n",
        "lane", "ch", "起伏前", "起伏后", "EDC50前", "EDC50后", "EDC100前", "EDC100后"
    ));
    let empty = Vec::new();
    let lanes = v
        .get("metrics")
        .and_then(|m| m.get("lanes"))
        .and_then(|l| l.as_array())
        .unwrap_or(&empty);
    for m in lanes {
        out.push_str(&format!(
            "{:<5} {:>4} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>12.2} {:>12.2}\n",
            m.get("lane").and_then(|x| x.as_u64()).unwrap_or(0),
            m.get("phys").and_then(|x| x.as_u64()).unwrap_or(0),
            f_of(m, &["before", "spread_db"]).unwrap_or(f64::NAN),
            f_of(m, &["after", "spread_db"]).unwrap_or(f64::NAN),
            f_of(m, &["before", "edc50_db"]).unwrap_or(f64::NAN),
            f_of(m, &["after", "edc50_db"]).unwrap_or(f64::NAN),
            f_of(m, &["before", "edc_db", "100"]).unwrap_or(f64::NAN),
            f_of(m, &["after", "edc_db", "100"]).unwrap_or(f64::NAN),
        ));
    }
    out
}

fn algo_desc(a: &str) -> &'static str {
    match a {
        "linear_target" => "延迟脉冲目标的全带复逆滤波（拉平 + 加速衰减）",
        "magonly" => "只修幅度（保留原相位，只拉平频响）",
        "cancel_only" => "只抵消尾巴（目标=早期窗口内的主响应）",
        "minphase" => "最小相位目标（零前视、保持音色）",
        "joint_budget" | "joint" => "联合求解 + 每路峰值预算（5×5 矩阵，五路同播不超数字头寸）",
        _ => "-",
    }
}

/// report.md —— 给人看的版本说明（理由、口径、验收、限制都写清）。
pub fn report_md(v: &Value) -> String {
    let id = s_of(v, &["id"]);
    let algo = s_of(v, &["algo"]);
    let status = s_of(v, &["status"]);
    let mut s = String::new();
    s.push_str(&format!("# {} —— 低频支援版本报告\n\n", id));
    s.push_str(&format!("- 算法：{}（{}）\n", algo, algo_desc(&algo)));
    s.push_str(&format!("- 状态：{}（{}）\n", status_zh(&status), status));
    let rr = s_of(v, &["reject_reason"]);
    if rr != "-" {
        s.push_str(&format!("- 否决原因：{}\n", rr));
    }
    let note = s_of(v, &["note"]);
    if note != "-" && !note.is_empty() {
        s.push_str(&format!("- 备注：{}\n", note));
    }
    s.push_str(&format!("- 生成时间：{}\n", s_of(v, &["created"])));
    s.push_str(&format!("- 主机：{}\n", s_of(v, &["host"])));
    s.push_str(&format!("- 命令行：{}\n\n", s_of(v, &["cmdline"])));

    s.push_str("## 参数（数值口径）\n\n");
    if let Some(p) = v.get("params") {
        for k in [
            "fs",
            "nf",
            "seg",
            "pre_ms",
            "lookahead_ms",
            "lookahead_samples",
            "tail",
            "filter_len",
            "band_lo",
            "band_hi",
            "ramp_lo",
            "ramp_hi",
            "eval_lo",
            "eval_hi",
            "lambda",
            "target",
        ] {
            if let Some(x) = p.get(k) {
                s.push_str(&format!("- {} = {}\n", k, x));
            }
        }
    }

    s.push_str("\n## 每条 lane 的预测指标\n\n");
    s.push_str("起伏 = 评价带内 p95-p5（dB）；EDC50 = 相对段起点能量的反向能量衰减（dB）。\n\n");
    s.push_str(FENCE);
    s.push('\n');
    s.push_str(&lane_table(v));
    s.push_str(FENCE);
    s.push_str("\n\n验收看 lane 4（物理 ch7 低音炮）。\n");

    if let Some(gb) = v.get("metrics").and_then(|m| m.get("gain_budget")) {
        s.push_str("\n## 增益需求（每只喇叭，五路内容同播）\n\n");
        s.push_str(&format!(
            "- 预算：数字峰值 ≤ {} dBFS（内容 {} dBFS，允许复合增益 {} dB）\n",
            s_of(gb, &["budget_dbfs"]),
            s_of(gb, &["content_dbfs"]),
            s_of(gb, &["allowed_gain_db"])
        ));
        s.push_str(&format!(
            "- 最差：峰值增益 {} dB，需求 {} dBFS，余量 {} dB，{}预算\n\n",
            s_of(gb, &["worst_gain_db"]),
            s_of(gb, &["worst_demand_dbfs"]),
            s_of(gb, &["worst_margin_db"]),
            if gb
                .get("within_budget")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                "在"
            } else {
                "超出"
            }
        ));
        s.push_str(FENCE);
        s.push('\n');
        s.push_str("喇叭 ch  峰值增益dB  需求dBFS  余量dB\n");
        if let Some(arr) = gb.get("lanes").and_then(|x| x.as_array()) {
            for l in arr {
                s.push_str(&format!(
                    "{:<4} {:<3} {:>10} {:>10} {:>8}\n",
                    s_of(l, &["lane"]),
                    s_of(l, &["phys"]),
                    s_of(l, &["peak_gain_db"]),
                    s_of(l, &["demand_dbfs"]),
                    s_of(l, &["margin_db"]),
                ));
            }
        }
        s.push_str(FENCE);
        s.push('\n');
    }

    if let Some(j) = v.get("metrics").and_then(|m| m.get("joint")) {
        s.push_str("\n## 联合求解（每路预算约束）\n\n");
        s.push_str(&format!(
            "- 预算：数字峰值 ≤ {} dBFS（内容 {} dBFS → 允许复合增益 {} dB）\n",
            s_of(j, &["budget_dbfs"]),
            s_of(j, &["content_dbfs"]),
            s_of(j, &["allowed_gain_db"])
        ));
        s.push_str(&format!(
            "- 可达目标电平：{} dB（预算上限 {} dB；原始单路中位 {} dB → 相对原始 {} dB）\n",
            s_of(j, &["level_db"]),
            s_of(j, &["max_level_db"]),
            s_of(j, &["raw_level_db"]),
            s_of(j, &["level_vs_raw_db"])
        ));
        s.push_str(&format!(
            "- feasible：{}\n",
            if j.get("feasible").and_then(|x| x.as_bool()).unwrap_or(false) {
                "是"
            } else {
                "否"
            }
        ));
        s.push_str("\n每只喇叭（五路同播）的复合峰值：\n\n");
        s.push_str(FENCE);
        s.push('\n');
        s.push_str("喇叭 ch  峰值增益dB  需求dBFS  余量dB\n");
        let g = |k: &str| {
            j.get(k)
                .and_then(|x| x.as_array())
                .cloned()
                .unwrap_or_default()
        };
        let (gains, peaks, margins) = (g("lane_gain_db"), g("lane_peak_dbfs"), g("lane_margin_db"));
        for idx in 0..gains.len() {
            s.push_str(&format!(
                "{:<4} {:<3} {:>10.2} {:>10.2} {:>8.2}\n",
                idx,
                LANE_PHYS.get(idx).copied().unwrap_or(0),
                gains[idx].as_f64().unwrap_or(f64::NAN),
                peaks.get(idx).and_then(|x| x.as_f64()).unwrap_or(f64::NAN),
                margins
                    .get(idx)
                    .and_then(|x| x.as_f64())
                    .unwrap_or(f64::NAN),
            ));
        }
        s.push_str(FENCE);
        s.push('\n');
        if let Some(acc) = j.get("acceptance") {
            s.push_str(&format!(
                "\n- 验收：预算 {}，起伏 ≤3 dB {}，EDC50 ≤-25 dB {}，EDT 最差 {} ms → {}\n",
                if acc
                    .get("budget_ok")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                {
                    "PASS"
                } else {
                    "FAIL"
                },
                if acc
                    .get("ripple_ok")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                {
                    "PASS"
                } else {
                    "FAIL"
                },
                if acc
                    .get("edc50_ok")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                {
                    "PASS"
                } else {
                    "FAIL"
                },
                s_of(acc, &["edt_worst_ms"]),
                if acc.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
                    "PASS"
                } else {
                    "FAIL"
                },
            ));
        }
        if let Some(sens) = j.get("sensitivity").and_then(|x| x.as_array()) {
            for one in sens {
                s.push_str(&format!(
                    "- 放宽预算：{} dBFS（允许 {} dB）→ 可达电平 {} dB（比主预算高 {} dB），响应形状不变\n",
                    s_of(one, &["budget_dbfs"]),
                    s_of(one, &["allowed_gain_db"]),
                    s_of(one, &["level_db"]),
                    s_of(one, &["level_gain_vs_main_db"]),
                ));
            }
        }
        s.push_str("- 口径：每路峰值 = 五路内容相同（最坏相干叠加）时该喇叭复合滤波器的最大频响；需求 = 内容峰值 + 该增益。\n");
        s.push_str("- 缩放不改变起伏/EDC/EDT（尺度无关），只改变绝对电平；因此「预算不够」表现为电平损失，不表现为指标变差。\n");
    }

    if let Some(sc) = v.get("metrics").and_then(|m| m.get("selfcheck")) {
        s.push_str("\n## 自检\n\n");
        let ok = sc.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
        s.push_str(&format!("- 结论：{}\n", if ok { "PASS" } else { "FAIL" }));
        for k in [
            "lane",
            "spread_before",
            "spread_after",
            "edc50_before",
            "edc50_after",
            "tol",
        ] {
            if let Some(x) = sc.get(k) {
                s.push_str(&format!("- {} = {}\n", k, x));
            }
        }
        if let Some(exp) = sc.get("expected") {
            s.push_str(&format!("- 期望 = {}\n", exp));
        }
    }

    if let Some(ver) = v.get("verify") {
        if !ver.is_null() {
            s.push_str("\n## 实测校验（verify）\n\n");
            s.push_str(&format!("- 录音：{}\n", s_of(ver, &["wav"])));
            s.push_str(&format!("- 时间：{}\n", s_of(ver, &["created"])));
            s.push_str(&format!("- 容差：{}\n\n", s_of(ver, &["tol"])));
            s.push_str(FENCE);
            s.push('\n');
            s.push_str(ver.get("table").and_then(|x| x.as_str()).unwrap_or("-"));
            s.push_str(FENCE);
            s.push('\n');
        }
    }

    s.push_str("\n## 文件\n\n");
    for key in ["plants", "coeffs"] {
        if let Some(arr) = v.get(key).and_then(|x| x.as_array()) {
            s.push_str(&format!("### {}\n\n", key));
            for f in arr {
                s.push_str(&format!(
                    "- {}  {} B  sha256 {}\n",
                    s_of(f, &["name"]),
                    f.get("len").and_then(|x| x.as_u64()).unwrap_or(0),
                    s_of(f, &["sha256"])
                ));
            }
            s.push('\n');
        }
    }

    s.push_str("\n## 边界与不做的事\n\n");
    s.push_str("- 本工具不出声：不调 aplay / arecord，不写 ALSA。要出声必须走 khaen-sound 的 gate（时间窗 + 连续时长 + 日配额 + 审计）。\n");
    s.push_str("- 指标是「预测」（plant 卷积），不是实测；实测走 lab verify。\n");
    s.push_str("- 预测假设系统线性时不变；非线性、削波、单元热漂移不在模型内。\n");
    s
}

/// A/B 对比表（以 lane 4 为主，附带每条 lane）。
pub fn compare_table(a: &Value, b: &Value) -> String {
    let ia = s_of(a, &["id"]);
    let ib = s_of(b, &["id"]);
    let mut s = String::new();
    s.push_str(&format!("A = {}     B = {}\n\n", ia, ib));
    s.push_str(&format!(
        "{:<26} {:>14} {:>14} {:>10}\n",
        "指标（lane 4）", "A", "B", "B-A"
    ));
    s.push_str(&"-".repeat(70));
    s.push('\n');
    let rows: [(&str, fn(&Value) -> Option<f64>); 4] = [
        ("起伏 前 (dB)", |v| row_spread(v, 4).0),
        ("起伏 后 (dB)", |v| row_spread(v, 4).1),
        ("EDC50 前 (dB)", |v| row_edc50(v, 4).0),
        ("EDC50 后 (dB)", |v| row_edc50(v, 4).1),
    ];
    for (name, f) in rows {
        let va = f(a);
        let vb = f(b);
        let d = match (va, vb) {
            (Some(x), Some(y)) => format!("{:.2}", y - x),
            _ => "-".to_string(),
        };
        s.push_str(&format!(
            "{:<26} {:>14} {:>14} {:>10}\n",
            name,
            fmt_opt(va, 14, 2),
            fmt_opt(vb, 14, 2),
            d
        ));
    }
    s.push_str(&format!("\n{:<26} {:>14} {:>14}\n", "参数", "A", "B"));
    for k in [
        "algo",
        "lookahead_ms",
        "tail",
        "filter_len",
        "band_lo",
        "band_hi",
        "eval_lo",
        "eval_hi",
    ] {
        let va = match a.get("params").and_then(|p| p.get(k)) {
            Some(x) => x.to_string(),
            None => s_of(a, &[k]),
        };
        let vb = match b.get("params").and_then(|p| p.get(k)) {
            Some(x) => x.to_string(),
            None => s_of(b, &[k]),
        };
        s.push_str(&format!("{:<26} {:>14} {:>14}\n", k, va, vb));
    }
    s.push_str(&format!(
        "\n{:<26} {:>14} {:>14}\n",
        "状态",
        status_zh(&s_of(a, &["status"])),
        status_zh(&s_of(b, &["status"]))
    ));

    s.push_str("\n每条 lane（起伏 前->后 / EDC50 前->后）：\n");
    s.push_str(&format!(
        "{:<5} {:>22} {:>22} {:>22} {:>22}\n",
        "lane", "A 起伏", "B 起伏", "A EDC50", "B EDC50"
    ));
    for lane in 0..LANE_PHYS.len() {
        let (a1, a2) = row_spread(a, lane);
        let (b1, b2) = row_spread(b, lane);
        let (a3, a4) = row_edc50(a, lane);
        let (b3, b4) = row_edc50(b, lane);
        let cell = |x: Option<f64>, y: Option<f64>| match (x, y) {
            (Some(p), Some(q)) => format!("{:.2} -> {:.2}", p, q),
            _ => "-".to_string(),
        };
        s.push_str(&format!(
            "{:<5} {:>22} {:>22} {:>22} {:>22}\n",
            lane,
            cell(a1, a2),
            cell(b1, b2),
            cell(a3, a4),
            cell(b3, b4)
        ));
    }
    s
}

/// verify 的对比表。
pub fn verify_table(rows: &[(usize, usize, f64, f64, f64, f64, bool)]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<5} {:>4} {:>12} {:>12} {:>12} {:>12} {:>8}\n",
        "lane", "ch", "预测起伏", "实测起伏", "预测EDC50", "实测EDC50", "结论"
    ));
    for (lane, ch, ps, ms, pe, me, ok) in rows {
        s.push_str(&format!(
            "{:<5} {:>4} {:>12.2} {:>12.2} {:>12.2} {:>12.2} {:>8}\n",
            lane,
            ch,
            ps,
            ms,
            pe,
            me,
            if *ok { "PASS" } else { "FAIL" }
        ));
    }
    s
}

// ---------------------------------------------------------------- 时间

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((if m <= 2 { y + 1 } else { y }) as i32, m as u32, d as u32)
}

/// 本地时间（UTC+8）ISO8601，与 gate.rs 的口径一致。
pub fn now_string() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 8 * 3600;
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+08:00",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

pub fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_number_parses() {
        assert_eq!(version_number(&json!({"id": "v1-linear-look100"})), 1);
        assert_eq!(version_number(&json!({"id": "x3-f32-conv"})), 3);
        assert_eq!(version_number(&json!({"id": "v2-linear-look42"})), 2);
    }

    #[test]
    fn table_renders_without_panics() {
        let a = json!({
            "id": "v1-linear-look100", "algo": "linear_target", "status": "candidate",
            "params": {"lookahead_ms": 100.0, "tail": 20480, "filter_len": 25280},
            "metrics": {"lanes": [{"lane": 4, "phys": 7,
                "before": {"spread_db": 12.14, "edc50_db": -17.38},
                "after": {"spread_db": 1.12, "edc50_db": -30.52}}]}
        });
        let b = json!({
            "id": "v2-linear-look42", "algo": "linear_target", "status": "candidate",
            "params": {"lookahead_ms": 42.0, "tail": 20480, "filter_len": 22496},
            "metrics": {"lanes": [{"lane": 4, "phys": 7,
                "before": {"spread_db": 12.14, "edc50_db": -17.38},
                "after": {"spread_db": 1.40, "edc50_db": -28.00}}]}
        });
        let t = version_table(&[a.clone(), b.clone()]);
        assert!(t.contains("v1-linear-look100"));
        assert!(t.contains("12.14"));
        let c = compare_table(&a, &b);
        assert!(c.contains("v2-linear-look42"));
    }

    #[test]
    fn now_string_shape() {
        let s = now_string();
        assert_eq!(s.len(), 25, "{}", s);
        assert!(s.ends_with("+08:00"));
    }

    #[test]
    fn report_md_has_sections() {
        let v = json!({
            "id": "v1-linear-look100", "algo": "linear_target", "status": "candidate",
            "created": "2026-12-11T14:00:00+08:00", "host": "x", "cmdline": "khaen-sound lab design",
            "params": {"lookahead_ms": 100.0, "filter_len": 25280},
            "metrics": {"lanes": [], "selfcheck": {"ok": true, "tol": 0.1}},
            "plants": [], "coeffs": []
        });
        let md = report_md(&v);
        assert!(md.contains("# v1-linear-look100"));
        assert!(md.contains("不出声"));
    }
}
