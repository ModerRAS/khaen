//! cli.rs —— khaen-sound lab 的全部子命令。
//!
//!   khaen-sound lab list
//!   khaen-sound lab design --version <id> --algo <linear|magonly|minphase|cancelonly>
//!                           --lookahead-ms <f> --tail <n>
//!   khaen-sound lab stim --version <id>
//!   khaen-sound lab plant --wav <path> --tag <t>
//!   khaen-sound lab verify --version <id> --wav <path>
//!   khaen-sound lab compare <verA> <verB>
//!
//! 共同参数：--data-dir <DIR>（默认 /var/lib/khaen-sound/lab，也可用环境变量 KHAEN_SOUND_LAB）。
//!
//! 边界：这里一行都不会打开音频设备（无 aplay / arecord / ALSA）。
//! 任何要发声的动作都必须回到 khaen-sound 的 gate（crates/sound-tool/src/gate.rs）。

use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::cfg::{default_data_dir, Algo, LabParams, Target, LANE_PHYS, N_CHANNELS};
use crate::design::{design_column, load_plants, predict};
use crate::dsp::{bandpass, deconvolve, next_pow2, Fft};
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
        "  khaen-sound lab design --version <id> --algo <linear|magonly|minphase|cancelonly>",
        "                        [--lookahead-ms 100] [--tail 20480] [--plants <DIR>]",
        "                        [--status candidate|adopted|rejected] [--reject-reason <s>] [--note <s>]",
        "  khaen-sound lab stim --version <id> [--level -24.5] [--sweep-s 6]",
        "  khaen-sound lab plant --wav <path> --tag <t> [--sweep <path>] [--offsets 0,6.5,13,19.5,26]",
        "  khaen-sound lab verify --version <id> --wav <path> [--tol 3.0]",
        "  khaen-sound lab compare <verA> <verB>",
        "",
        "共同参数: --data-dir <DIR>（默认 /var/lib/khaen-sound/lab，或环境变量 KHAEN_SOUND_LAB）",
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
            println!("{}", usage());
            Ok(0)
        }
        Some("list") => cmd_list(&data_dir, &rest[1..]),
        Some("design") => cmd_design(&data_dir, &rest[1..]),
        Some("stim") => cmd_stim(&data_dir, &rest[1..]),
        Some("plant") => cmd_plant(&data_dir, &rest[1..]),
        Some("verify") => cmd_verify(&data_dir, &rest[1..]),
        Some("compare") => cmd_compare(&data_dir, &rest[1..]),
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
    println!("lab 数据目录：{}", data_dir.display());
    if vs.is_empty() {
        println!("（还没有登记任何版本）");
        return Ok(0);
    }
    println!("\n{}", report::version_table(&vs));
    println!("共 {} 个版本。", vs.len());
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

    println!("lab design 版本 {}", id);
    println!(
        "  算法 {}（{}），target {}，前视 {:.1} ms（{} 采样），tail {}，滤波长度 {}",
        p.algo.as_str(),
        p.algo.describe(),
        p.target.as_str(),
        p.lookahead_ms,
        d0,
        p.tail,
        p.filter_len()
    );
    println!(
        "  设计带 {:.0}-{:.0} Hz（过渡 {:.0}/{:.0}），评价带 {:.0}-{:.0} Hz，nf {}，seg {}，PRE {} 采样，conv {}",
        p.band_lo, p.band_hi, p.ramp_lo, p.ramp_hi, p.eval_lo, p.eval_hi, p.nf, p.seg, pre, conv_n
    );
    println!("  plant 来源 {}（已登记指纹）", plants_src.display());
    io::ensure_dir(vdir.join("coeff"))?;
    io::ensure_dir(vdir.join("pred"))?;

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
            }
        }
        let pred = predict(&conv_fft, &plants, k, &col, p.seg);
        io::write_f64(vdir.join(format!("pred/pred_{}.f64", k)), &pred)?;

        let before = evaluate(&plants.time[k], pre, &seg_fft, p.fs, band);
        let after = evaluate(&pred, pre + d0, &seg_fft, p.fs, band);
        println!(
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
        println!();
        println!("=== 自检（验收基线：lane 4 = 物理 ch7 低音炮）===");
        println!(
            "  起伏  期望 {:.2} -> {:.2} dB，实测 {:.2} -> {:.2} dB，Δ = {:.3} / {:.3} dB（容差 {:.2}）：{}",
            BASELINE_SPREAD.0, BASELINE_SPREAD.1, sb, sa, dsb, dsa, BASELINE_TOL,
            if dsb <= BASELINE_TOL && dsa <= BASELINE_TOL { "OK" } else { "FAIL" }
        );
        println!(
            "  EDC50 期望 {:.2} -> {:.2} dB，实测 {:.2} -> {:.2} dB，Δ = {:.3} / {:.3} dB（容差 {:.2}）：{}",
            BASELINE_EDC50.0, BASELINE_EDC50.1, eb, ea, deb, dea, BASELINE_TOL,
            if deb <= BASELINE_TOL && dea <= BASELINE_TOL { "OK" } else { "FAIL" }
        );
        println!("自检结论：{}", if ok { "PASS" } else { "FAIL" });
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
        "metrics": { "lanes": lanes, "selfcheck": selfcheck },
        "verify": Value::Null,
    });
    report::write_metrics_json(&vdir, &v)?;
    report::write_version_json(&vdir, &v)?;
    io::write_text(vdir.join("report.md"), &report::report_md(&v))?;

    println!();
    println!("产物目录 {}", vdir.display());
    println!(
        "  version.json / metrics.json / report.md / coeff/（{} 个）/ pred/（{} 个）/ plants/",
        v.get("coeffs")
            .and_then(|x| x.as_array())
            .map(|a| a.len())
            .unwrap_or(0),
        LANE_PHYS.len()
    );
    if !baseline {
        println!("  （参数不是验收基线组合，没跑 lane 4 自检）");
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

/// 把多声道缓冲统一起缩放到目标峰值电平（dBFS）——统一系数，不逐路归一。
fn scale_channels(chans: &mut [Vec<f64>], target_dbfs: f64) {
    let mut mx = 0.0f64;
    for c in chans.iter() {
        for v in c.iter() {
            if v.abs() > mx {
                mx = v.abs();
            }
        }
    }
    if mx <= 0.0 {
        return;
    }
    let g = 10f64.powf(target_dbfs / 20.0) / mx;
    for c in chans.iter_mut() {
        for v in c.iter_mut() {
            *v *= g;
        }
    }
}

// ---------------------------------------------------------------- stim

fn cmd_stim(data_dir: &Path, rest: &[String]) -> Result<i32> {
    let id = require_version(rest)?;
    let vdir = report::version_dir(data_dir, &id);
    let v = report::read_version_json(&vdir)?;
    let p = params_from_json(&v)?;
    let level = opt_f64(rest, "--level", DEFAULT_LEVEL_DBFS);
    let sweep_s = opt_f64(rest, "--sweep-s", SWEEP_S);
    let nseg = LANE_PHYS.len();

    let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, sweep_s, 10.0);
    let stim_dir = vdir.join("stim");
    io::ensure_dir(&stim_dir)?;
    io::write_f64(stim_dir.join("sweep.f64"), &sweep)?;
    // 也放一份到 data_dir 根，方便 plant 在没有 --sweep 时找到
    let _ = io::write_f64(data_dir.join("sweep.f64"), &sweep);

    let mut coeffs: Vec<Vec<Option<(Vec<f64>, String)>>> = Vec::with_capacity(nseg);
    for k in 0..nseg {
        let mut row = Vec::with_capacity(nseg);
        for j in 0..nseg {
            if j == k {
                row.push(None);
                continue;
            }
            let name = format!("coeff/c_{}_{}.f64", k, j);
            let path = vdir.join(&name);
            let c = io::read_f64(&path)
                .with_context(|| format!("读不到系数 {}（先跑 lab design）", path.display()))?;
            row.push(Some((c, name)));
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
    let mut paths = Vec::new();
    let mut seg_peak = Vec::new();
    for k in 0..nseg {
        let mut chans = vec![vec![0.0f64; total]; N_CHANNELS];
        for j in 0..nseg {
            let sig: Vec<f64> = match &coeffs[k][j] {
                None => sweep.clone(),
                Some((c, _)) => {
                    let n = next_pow2(sweep.len() + c.len());
                    Fft::new(n).convolve(&sweep, c, sweep.len() + c.len() - 1)
                }
            };
            let ch = LANE_PHYS[j];
            for (t, val) in sig.iter().enumerate() {
                if t < total {
                    chans[ch][t] += *val;
                }
            }
        }
        // 统一电平（不逐路归一，保持列间关系）
        scale_channels(&mut chans, level);
        let path = stim_dir.join(format!("lane{}.wav", k));
        io::write_wav24_multi(&path, &chans, p.fs as u32)?;
        seg_peak.push(level);
        paths.push(format!("lane{}.wav", k));
    }
    // 顺便把 sweep 峰值与参数写进 stim.json
    let stim_meta = json!({
        "schema": "khaen-sound-lab/stim/v1",
        "version": v.get("id"),
        "fs": p.fs,
        "channels": N_CHANNELS,
        "bits": 24,
        "level_dbfs": level,
        "sweep_band": [SWEEP_BAND.0, SWEEP_BAND.1],
        "sweep_s": sweep_s,
        "sweep_len": sweep.len(),
        "seq_offsets_s": SEQ_OFFSETS,
        "segment_len": total,
        "segment_s": total as f64 / p.fs,
        "lanes": (0..nseg).map(|k| json!({
            "lane": k, "phys": LANE_PHYS[k],
            "file": format!("stim/lane{}.wav", k),
            "sha256": io::file_ref(&stim_dir.join(format!("lane{}.wav", k))).1,
            "len": io::file_ref(&stim_dir.join(format!("lane{}.wav", k))).0,
        })).collect::<Vec<_>>(),
        "sweep_sha256": io::file_ref(&stim_dir.join("sweep.f64")).1,
    });
    io::write_text(
        stim_dir.join("stim.json"),
        &serde_json::to_string_pretty(&stim_meta)?,
    )?;

    println!(
        "lab stim 版本 {}（{} 声道 / 24 bit / {:.0} Hz）",
        id, N_CHANNELS, p.fs
    );
    println!(
        "  扫频 {:.0}-{:.0} Hz，{:.2} s（{} 采样），反卷积带 {:.0}-{:.0} Hz",
        SWEEP_BAND.0,
        SWEEP_BAND.1,
        sweep_s,
        sweep.len(),
        DECONV_BAND.0,
        DECONV_BAND.1
    );
    println!(
        "  每段 {:.2} s，渲染峰值 {:.1} dBFS（khaen-sound play 的上限是 -24 dBFS）",
        total as f64 / p.fs,
        level
    );
    println!();
    println!("已生成 {} 个激励文件（不出声，只是文件）：", paths.len());
    for (k, name) in paths.iter().enumerate() {
        println!(
            "  lane {} ch{}  ->  {}",
            k,
            LANE_PHYS[k],
            stim_dir.join(name).display()
        );
    }
    println!();
    println!(
        "播放用：khaen-sound play <上面的 WAV>（会先过 gate：时段 / 连续时长 / 日配额 / 审计）"
    );
    Ok(0)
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
    let mic = io::read_audio(rec).with_context(|| format!("读录音 {}", rec.display()))?;
    if mic.is_empty() || sweep.is_empty() {
        bail!("录音或扫频为空");
    }
    let h = deconvolve(&mic, sweep, p.fs, deconv_band);
    let hb = bandpass(&h, plant_band.0, plant_band.1, fir_taps, p.fs);

    let w0 = (offsets[0] * p.fs) as usize;
    let w1 = (w0 + (3.0 * p.fs) as usize).min(hb.len());
    let mut first = w0;
    let mut pv = 0.0f64;
    for i in w0..w1 {
        if hb[i].abs() > pv {
            pv = hb[i].abs();
            first = i;
        }
    }
    let base = first.saturating_sub(pre);

    let mut segs = Vec::new();
    let mut onsets = Vec::new();
    let mut levels = Vec::new();
    for off_s in offsets {
        let off = (off_s * p.fs) as usize + base;
        let mut seg = vec![0.0f64; p.seg];
        let take = p.seg.min(hb.len().saturating_sub(off));
        if take > 0 {
            seg[..take].copy_from_slice(&hb[off..off + take]);
        }
        let e: f64 = seg.iter().map(|v| v * v).sum();
        levels.push(20.0 * ((e / p.seg as f64).sqrt() + 1e-300).log10());
        onsets.push(crate::dsp::onset(&seg));
        segs.push(seg);
    }
    let mic_pk = mic.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    Ok(Measured {
        segs,
        base,
        first_peak: first,
        onsets,
        levels_db: levels,
        ir_len: h.len(),
        mic_peak_db: 20.0 * mic_pk.max(1e-300).log10(),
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
    let Some(wav) = opt(rest, "--wav") else {
        bail!("用法: khaen-sound lab plant --wav <录音> --tag <名字>");
    };
    let Some(tag) = opt(rest, "--tag") else {
        bail!("缺 --tag（产物目录名）");
    };
    let wav = io::resolve(wav);
    let sweep = find_sweep(data_dir, rest)?;
    let p = LabParams::default();
    let offsets = parse_offsets(rest);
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
    println!("lab plant tag={} （不出声，只解析已有录音）", tag);
    println!(
        "  录音 {}（IR {} 点 @{:.0} Hz，麦克风峰值 {:.1} dBFS）",
        wav.display(),
        m.ir_len,
        p.fs,
        m.mic_peak_db
    );
    println!(
        "  反卷积带 {:.0}-{:.0} Hz，带通 {:.0}-{:.0} Hz（FIR {}），段长 {}，PRE {} 采样",
        DECONV_BAND.0, DECONV_BAND.1, PLANT_BAND.0, PLANT_BAND.1, FIR_TAPS, p.seg, pre
    );
    println!(
        "  共同时基：第一段直达声 {:.1} ms，基准 base = {} 采样",
        m.first_peak as f64 * 1e3 / p.fs,
        m.base
    );
    println!();
    println!(
        "{:<5} {:>4} {:>10} {:>10} {:>12} {:>12}",
        "lane", "ch", "起点s", "起振ms", "带内dBFS", "文件"
    );
    for (k, seg) in m.segs.iter().enumerate() {
        let name = format!("plant_{}.f64", k);
        io::write_f64(out.join(&name), seg)?;
        plant_refs.push(report::file_ref(&out.join(&name), &name));
        println!(
            "{:<5} {:>4} {:>10.2} {:>10.1} {:>12.2} {:>12}",
            k,
            LANE_PHYS[k],
            offsets[k],
            m.onsets[k] as f64 * 1e3 / p.fs,
            m.levels_db[k],
            name
        );
    }
    let meta = json!({
        "schema": "khaen-sound-lab/plant/v1",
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
        "sweep_sha256": io::sha256_hex(&sweep.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()),
        "plants": plant_refs,
        "lanes": (0..m.segs.len()).map(|k| json!({
            "lane": k, "phys": LANE_PHYS[k], "offset_s": offsets[k],
            "onset_ms": m.onsets[k] as f64 * 1e3 / p.fs,
            "level_dbfs": m.levels_db[k],
        })).collect::<Vec<_>>(),
    });
    io::write_text(
        out.join("measure.json"),
        &serde_json::to_string_pretty(&meta)?,
    )?;
    println!();
    println!("已写 {} 个 plant 到 {}", m.segs.len(), out.display());
    println!(
        "下一步：khaen-sound lab design --version <id> --plants {}",
        out.display()
    );
    Ok(0)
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

    println!("lab verify 版本 {}（不出声，只解析已有录音）", id);
    println!("  录音 {}", wav.display());
    println!(
        "  实测时基：第一段直达声 {:.1} ms，base = {} 采样",
        m.first_peak as f64 * 1e3 / p.fs,
        m.base
    );
    println!(
        "  评价带 {:.0}-{:.0} Hz；预测与实测各自按峰值对齐后再比（两边时基可能差一个前视延迟）",
        band.0, band.1
    );
    println!();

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
        println!(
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
    println!();
    print!("{}", table);
    println!();
    println!("（判定：实测与预测各自峰值对齐后比较；起伏容差 {:.1} dB、EDC50 容差 {:.1} dB，且实测不得比不处理更差）", tol, tol);
    println!("结论：{}", if all_ok { "PASS" } else { "FAIL" });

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
    println!("\n已写回 {}", vdir.join("report.md").display());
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
    print!("{}", table);
    let out = data_dir.join(format!(
        "compare_{}_vs_{}.md",
        pos[0].replace('/', "_"),
        pos[1].replace('/', "_")
    ));
    io::write_text(&out, &format!("# {} vs {}\n\n{}\n", pos[0], pos[1], table))?;
    println!("\n已写 {}", out.display());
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

    #[test]
    fn scaling_to_level_hits_target() {
        let mut ch = vec![vec![0.1, -0.2, 0.4], vec![0.0, 0.0, 0.05]];
        scale_channels(&mut ch, -24.0);
        let mx = ch.iter().flatten().fold(0.0f64, |a, v| a.max(v.abs()));
        let got = 20.0 * mx.log10();
        assert!((got + 24.0).abs() < 1e-9, "{}", got);
        // 通道间的比例不变
        assert!((ch[0][2] / ch[1][2] - 8.0).abs() < 1e-9);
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
