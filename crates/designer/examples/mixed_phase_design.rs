//! mixed_phase_design —— T403a 离线设计核 CLI：测量 IR + 幅度目标 → 因果混合相位校正 FIR。
//!
//! 核心算法在 `khaen_designer::mixed_phase`（库 API，便于后续 ABI v4/求解器复用）；本文件只做参数解析、
//! 文件读写与 JSON/CSV/系数输出。不接生产计划、不碰设备。
//!
//! 用法：
//!   mixed_phase_design --ir ch0.f32 --target target.csv --taps 2048 --band 200,16000 --delay-ms 10
//!               [--phase-policy zero|budget] [--budget-frac 1.0] [--budget-frac-lo X]
//!               [--smooth-oct 0.333] [--eval-smooth-oct X] [--boost-db 6] [--cut-db 12]
//!               [--band-cap 45,180,3] [--limits max_mag,max_phase,rms]
//!               [--coeffs out.csv] [--pred-csv pred.csv] [--dump-target target.json] [--out out.json]
//! --target：CSV，`freq_hz,mag_db`（表头可选；按 log-f 线性插值；自动在 1 kHz 归零）。
//! 输出：一行 JSON（参数、设计器验证、预测室内响应残差、预振铃、错误码）。

use khaen_designer::mixed_phase::{
    build_target_json, design_mixed_phase, find_peak, MixedPhaseError, MixedPhaseSpec, PhasePolicy,
    TargetPoint, FS_48K,
};

const FS: f64 = FS_48K;

struct Args {
    ir: String,
    target: String,
    taps: usize,
    band_lo: f64,
    band_hi: f64,
    delay_ms: f64,
    smooth_oct: f64,
    eval_smooth_oct: Option<f64>,
    boost_db: f64,
    cut_db: f64,
    band_cap: Option<(f64, f64, f64)>,
    limits: Option<(f64, f64, f64)>,
    phase_policy: String,
    budget_frac: f64,
    budget_frac_lo: Option<f64>,
    coeffs: Option<String>,
    pred_csv: Option<String>,
    out: Option<String>,
    dump_target: Option<String>,
}

fn usage() -> String {
    "用法: mixed_phase_design --ir <ir.f32> --target <target.csv> --taps N --band lo,hi --delay-ms X [--phase-policy zero|budget] [--budget-frac 1.0] [--budget-frac-lo X] [--smooth-oct 0.333] [--eval-smooth-oct X] [--boost-db 6] [--cut-db 12] [--band-cap lo,hi,db] [--limits max_mag,max_phase,rms] [--coeffs out.csv] [--pred-csv pred.csv] [--dump-target target.json] [--out out.json]".to_string()
}

fn parse_f64(s: &str, what: &str) -> Result<f64, String> {
    s.trim()
        .parse::<f64>()
        .map_err(|_| format!("{what} 不是数字: {s:?}"))
}

fn parse_pair(s: &str, what: &str) -> Result<(f64, f64), String> {
    let mut it = s.split(',');
    let a = parse_f64(it.next().unwrap_or(""), what)?;
    let b = parse_f64(it.next().ok_or_else(|| format!("{what} 需要两个数"))?, what)?;
    if it.next().is_some() {
        return Err(format!("{what} 只接受两个数（lo,hi）"));
    }
    Ok((a, b))
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        ir: String::new(),
        target: String::new(),
        taps: 2048,
        band_lo: 200.0,
        band_hi: 16_000.0,
        delay_ms: 10.0,
        smooth_oct: 1.0 / 3.0,
        eval_smooth_oct: None,
        boost_db: 6.0,
        cut_db: 12.0,
        band_cap: None,
        limits: None,
        phase_policy: "zero".to_string(),
        budget_frac: 1.0,
        budget_frac_lo: None,
        coeffs: None,
        pred_csv: None,
        out: None,
        dump_target: None,
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        let key = raw[i].clone();
        let take = |idx: &mut usize| -> Result<String, String> {
            *idx += 1;
            raw.get(*idx)
                .cloned()
                .ok_or_else(|| format!("{key} 缺少参数"))
        };
        match key.as_str() {
            "--ir" => args.ir = take(&mut i)?,
            "--target" => args.target = take(&mut i)?,
            "--taps" => {
                args.taps = take(&mut i)?
                    .parse()
                    .map_err(|_| "--taps 不是整数".to_string())?
            }
            "--band" => {
                let (lo, hi) = parse_pair(&take(&mut i)?, "--band")?;
                args.band_lo = lo;
                args.band_hi = hi;
            }
            "--delay-ms" => args.delay_ms = parse_f64(&take(&mut i)?, "--delay-ms")?,
            "--smooth-oct" => args.smooth_oct = parse_f64(&take(&mut i)?, "--smooth-oct")?,
            "--eval-smooth-oct" => {
                args.eval_smooth_oct = Some(parse_f64(&take(&mut i)?, "--eval-smooth-oct")?)
            }
            "--boost-db" => args.boost_db = parse_f64(&take(&mut i)?, "--boost-db")?,
            "--cut-db" => args.cut_db = parse_f64(&take(&mut i)?, "--cut-db")?,
            "--band-cap" => {
                let v = take(&mut i)?;
                let parts: Vec<&str> = v.split(',').collect();
                if parts.len() != 3 {
                    return Err("--band-cap 需要 lo,hi,db".to_string());
                }
                args.band_cap = Some((
                    parse_f64(parts[0], "--band-cap.lo")?,
                    parse_f64(parts[1], "--band-cap.hi")?,
                    parse_f64(parts[2], "--band-cap.db")?,
                ));
            }
            "--limits" => {
                let v = take(&mut i)?;
                let parts: Vec<&str> = v.split(',').collect();
                if parts.len() != 3 {
                    return Err("--limits 需要 max_mag_db,max_phase_deg,rms_db".to_string());
                }
                args.limits = Some((
                    parse_f64(parts[0], "--limits.mag")?,
                    parse_f64(parts[1], "--limits.phase")?,
                    parse_f64(parts[2], "--limits.rms")?,
                ));
            }
            "--phase-policy" => {
                let v = take(&mut i)?;
                if v != "zero" && v != "budget" {
                    return Err(format!("--phase-policy 只支持 zero 或 budget，实际 {v:?}"));
                }
                args.phase_policy = v;
            }
            "--budget-frac" => {
                let v = parse_f64(&take(&mut i)?, "--budget-frac")?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(format!("--budget-frac 必须在 0..=1，实际 {v}"));
                }
                args.budget_frac = v;
            }
            "--budget-frac-lo" => {
                let v = parse_f64(&take(&mut i)?, "--budget-frac-lo")?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(format!("--budget-frac-lo 必须在 0..=1，实际 {v}"));
                }
                args.budget_frac_lo = Some(v);
            }
            "--coeffs" => args.coeffs = Some(take(&mut i)?),
            "--pred-csv" => args.pred_csv = Some(take(&mut i)?),
            "--dump-target" => args.dump_target = Some(take(&mut i)?),
            "--out" => args.out = Some(take(&mut i)?),
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("未知参数 {other}; {}", usage())),
        }
        i += 1;
    }
    if args.ir.is_empty() || args.target.is_empty() {
        return Err(usage());
    }
    if args.band_lo < 20.0 || args.band_hi > 20_000.0 || args.band_lo >= args.band_hi {
        return Err(format!(
            "--band 必须在 20..=20000 且 lo<hi，实际 {},{}",
            args.band_lo, args.band_hi
        ));
    }
    if args.taps < 8 || args.taps > 16_384 {
        return Err(format!("--taps 必须在 8..=16384，实际 {}", args.taps));
    }
    if args.delay_ms < 0.0 || args.delay_ms > 200.0 {
        return Err(format!("--delay-ms 必须在 0..=200，实际 {}", args.delay_ms));
    }
    if args.smooth_oct < 0.05 || args.smooth_oct > 2.0 {
        return Err(format!(
            "--smooth-oct 必须在 0.05..=2，实际 {}",
            args.smooth_oct
        ));
    }
    if let Some(ev) = args.eval_smooth_oct {
        if !(0.05..=2.0).contains(&ev) {
            return Err(format!("--eval-smooth-oct 必须在 0.05..=2，实际 {ev}"));
        }
    }
    Ok(args)
}

fn load_target_csv(path: &str) -> Result<Vec<TargetPoint>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读不到目标 CSV {path}: {e}"))?;
    let mut pts = Vec::new();
    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 2 {
            continue;
        }
        match (cols[0].trim().parse::<f64>(), cols[1].trim().parse::<f64>()) {
            (Ok(f), Ok(db)) => pts.push(TargetPoint::new(f, db)),
            _ => {
                if lineno == 0 {
                    continue;
                }
                return Err(format!("目标 CSV 第 {} 行无法解析: {line:?}", lineno + 1));
            }
        }
    }
    pts.sort_by(|a, b| {
        a.freq_hz
            .partial_cmp(&b.freq_hz)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if pts.len() < 2 {
        return Err("目标 CSV 至少需要 2 个点".to_string());
    }
    Ok(pts)
}

fn load_ir(path: &str) -> Result<(Vec<f64>, usize), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读不到 IR {path}: {e}"))?;
    if bytes.len() % 4 != 0 || bytes.is_empty() {
        return Err(format!("IR {path} 不是非空 f32le（{} 字节）", bytes.len()));
    }
    let x: Vec<f64> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c) as f64)
        .collect();
    let pk = find_peak(&x);
    Ok((x, pk))
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    }
}

fn run() -> Result<i32, String> {
    let args = parse_args()?;
    let target_pts = load_target_csv(&args.target)?;
    let (ir, peak) = load_ir(&args.ir)?;
    let delay_samples = (args.delay_ms / 1000.0 * FS).round() as u32;
    let eval_smooth = args.eval_smooth_oct.unwrap_or(args.smooth_oct);
    let phase_policy = if args.phase_policy == "budget" {
        PhasePolicy::Budget {
            frac: args.budget_frac,
            frac_lo: args.budget_frac_lo,
        }
    } else {
        PhasePolicy::Zero
    };
    let spec = MixedPhaseSpec {
        fs: FS,
        taps: args.taps,
        band_hz: [args.band_lo, args.band_hi],
        delay_samples,
        smooth_oct: args.smooth_oct,
        eval_smooth_oct: eval_smooth,
        boost_db: args.boost_db,
        cut_db: args.cut_db,
        band_cap: args.band_cap,
        phase_policy,
        limits: args.limits,
    };
    if let Some(path) = &args.dump_target {
        let json = build_target_json(&ir, peak, &target_pts, &spec)
            .map_err(|e| format!("{}: {}", e.code(), e.message()))?;
        std::fs::write(path, &json).map_err(|e| format!("写目标 JSON 失败 {path}: {e}"))?;
    }
    match design_mixed_phase(&ir, peak, &target_pts, &spec) {
        Err(MixedPhaseError::TargetImport { code, message }) => {
            let out = format!(
                "{{\"ok\":false,\"stage\":\"target_import\",\"error\":\"{}\",\"message\":\"{}\"}}",
                escape(&code),
                escape(&message)
            );
            emit(&out, &args.out)?;
            Ok(1)
        }
        Err(MixedPhaseError::Design { code, message }) => {
            let out = format!(
                "{{\"ok\":false,\"stage\":\"design\",\"error\":\"{}\",\"message\":\"{}\"}}",
                escape(&code),
                escape(&message)
            );
            emit(&out, &args.out)?;
            Ok(0)
        }
        Err(e) => Err(format!("{}: {}", e.code(), e.message())),
        Ok(d) => {
            if let Some(path) = &args.coeffs {
                let mut text = String::from("n,coeff\n");
                for (n, h) in d.coeffs.iter().enumerate() {
                    text.push_str(&format!("{n},{h:.12}\n"));
                }
                std::fs::write(path, text).map_err(|e| format!("写系数失败 {path}: {e}"))?;
            }
            if let Some(path) = &args.pred_csv {
                let mut text = String::from("freq_hz,mag_err_db,phase_err_deg\n");
                for r in &d.predicted.rows {
                    text.push_str(&format!(
                        "{:.6},{:.6},{:.6}\n",
                        r.freq_hz, r.mag_err_db, r.phase_err_deg
                    ));
                }
                std::fs::write(path, text).map_err(|e| format!("写预测 CSV 失败 {path}: {e}"))?;
            }
            let ring = &d.ringing;
            let budget_json = match &d.budget {
                Some(b) => format!(
                    "\"budget_hi_samples\":{:.1},\"budget_lo_samples\":{:.1},\"budget_frac\":{:.2},\"budget_frac_lo\":{:.2},\"safety_frac\":{:.2},\"clamped_points\":{},\"max_uncorrected_gd_samples\":{:.2},\"min_fir_gd_samples\":{:.2}",
                    b.budget_hi_samples,
                    b.budget_lo_samples,
                    b.frac_hi,
                    b.frac_lo,
                    khaen_designer::mixed_phase::PHASE_BUDGET_SAFETY,
                    b.clamped_points,
                    b.max_uncorrected_gd_samples,
                    b.min_fir_gd_samples
                ),
                None => "\"mode\":\"zero\"".to_string(),
            };
            let p = &d.predicted;
            let out = format!(
                concat!(
                    "{{\"ok\":true,\"taps\":{},\"band\":[{},{}],\"delay_samples\":{},\"delay_ms\":{:.3},\"peak_index\":{},\"phase_policy\":\"{}\",",
                    "\"designer\":{{\"accepted\":{},\"passed\":{},\"max_mag_error_db\":{:.4},\"max_phase_error_deg\":{},\"rms_error_db\":{:.4},\"failures\":{},",
                    "\"ringing\":{{\"peak_index\":{},\"peak_abs\":{:.6},\"pre_db\":{},\"post_db\":{},\"pre_energy_db\":{},\"post_energy_db\":{}}},",
                    "\"effective_support\":[{},{},{}],\"onset_ms\":{:.3},\"coeffs_peak\":{:.6},\"coeffs_sum\":{:.6}}},",
                    "\"predicted\":{{\"band_mag_rms_db\":{:.3},\"band_mag_max_abs_db\":{:.3},\"band_phase_rms_deg\":{:.2},\"band_phase_max_abs_deg\":{:.2},\"points\":{}}},",
                    "\"params\":{{\"ir\":\"{}\",\"target\":\"{}\",\"boost_db\":{:.2},\"cut_db\":{:.2},\"band_cap\":\"{}\",\"smooth_oct\":{:.3},\"eval_smooth_oct\":{:.3}}},\"budget\":{{{}}}}}"
                ),
                d.coeffs.len(),
                d.spec.band_hz[0],
                d.spec.band_hz[1],
                d.applied_delay_samples,
                d.delay_ms,
                d.ir_peak_index,
                d.spec.phase_policy.label(),
                d.accepted,
                d.passed,
                d.max_mag_error_db,
                fmt_opt(d.max_phase_error_deg, 4),
                d.rms_error_db,
                failures_json(&d.failures),
                ring.peak_index,
                ring.peak_abs,
                fmt_opt(ring.pre_db, 2),
                fmt_opt(ring.post_db, 2),
                fmt_opt(ring.pre_energy_db, 2),
                fmt_opt(ring.post_energy_db, 2),
                d.effective_support.0,
                d.effective_support.1,
                d.effective_support.2,
                d.onset_ms,
                d.peak_abs,
                d.sum_coeffs,
                p.band_mag_rms_db,
                p.band_mag_max_abs_db,
                p.band_phase_rms_deg,
                p.band_phase_max_abs_deg,
                p.points,
                escape(&args.ir),
                escape(&args.target),
                d.spec.boost_db,
                d.spec.cut_db,
                d.spec
                    .band_cap
                    .map(|(a, b, c)| format!("{a},{b},{c}"))
                    .unwrap_or_default(),
                d.spec.smooth_oct,
                d.spec.eval_smooth_oct,
                budget_json
            );
            emit(&out, &args.out)?;
            Ok(if d.accepted { 0 } else { 1 })
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn fmt_opt(v: Option<f64>, prec: usize) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{:.*}", prec, x),
        _ => "null".to_string(),
    }
}

fn failures_json(items: &[String]) -> String {
    let parts: Vec<String> = items.iter().map(|s| format!("\"{}\"", escape(s))).collect();
    format!("[{}]", parts.join(","))
}

fn emit(line: &str, out: &Option<String>) -> Result<(), String> {
    if let Some(path) = out {
        std::fs::write(path, format!("{line}\n")).map_err(|e| format!("写输出失败 {path}: {e}"))?;
    }
    println!("{line}");
    Ok(())
}
