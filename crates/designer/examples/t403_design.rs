//! t403_design —— T403a 离线设计核原型：测量 IR + 幅度目标 → 因果混合相位校正 FIR。
//!
//! 目的：给 T403（每输出声道混合相位 FIR 校准）做**离线可行性/决策**实验，不接生产计划、不碰设备。
//! 流程：读测量 IR（f32le）→ 去对齐峰延迟 + 1/3 oct 复数平滑 → 实测复频响 H_m(f)；
//! 与用户幅度目标 T(f) 配平得到复修正目标 C(f) = clip(T/|H_m|)·exp(-j(arg H_m + ωD))（线性相位目标在总延迟 D）；
//! `--phase-policy budget` 时把相位修正限制在 D 的因果预算内：测量超额群延迟 g_m>D 的频段不强行提前，
//! 其未修正的群延迟留在输出相位里（高带仍为线性相位），以低延迟覆盖更低频带；默认 `zero` 为全带零相位目标。
//! 复用 `khaen_designer::corrected` 的 LS 设计器求因果 FIR（带幅度/相位/RMS/因果性质量门），
//! 再算预测室内响应 H_m·H_fir 对目标 T·e^{-jωD} 的幅度/相位残差与预振铃。
//!
//! 用法：
//!   t403_design --ir ch0.f32 --target target.csv --taps 2048 --band 200,16000 --delay-ms 10
//!               [--phase-policy zero|budget] [--smooth-oct 0.333] [--boost-db 6] [--cut-db 12] [--band-cap 45,180,3]
//!               [--coeffs out.csv] [--pred-csv pred.csv] [--out out.json]
//! --target：CSV，`freq_hz,mag_db`（表头可选；按 log-f 线性插值；自动在 1 kHz 归零）。
//! 输出：一行 JSON（参数、设计器验证、预测室内响应残差、预振铃、错误码）。
#![allow(deprecated)]

use khaen_designer::corrected::{design, CorrectedSpec};
use khaen_designer::report::fft_in_place;
use khaen_designer::targets::{import_json_bytes, ImportOptions};

const FS: f64 = 48_000.0;
const PI: f64 = std::f64::consts::PI;
const GRID_POINTS: usize = 480;
/// budget 策略给因果 GD 检查留的相对余量（数值差分误差）。
const PHASE_BUDGET_SAFETY: f64 = 0.03;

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
    "用法: t403_design --ir <ir.f32> --target <target.csv> --taps N --band lo,hi --delay-ms X [--phase-policy zero|budget] [--boost-db 6] [--cut-db 12] [--band-cap lo,hi,db] [--coeffs out.csv] [--pred-csv pred.csv] [--out out.json]".to_string()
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
            "--coeffs" => args.coeffs = Some(take(&mut i)?),
            "--pred-csv" => args.pred_csv = Some(take(&mut i)?),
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
            "--out" => args.out = Some(take(&mut i)?),
            "--dump-target" => args.dump_target = Some(take(&mut i)?),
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
    Ok(args)
}

fn log_grid() -> Vec<f64> {
    (0..GRID_POINTS)
        .map(|i| 20.0 * 1000.0f64.powf(i as f64 / (GRID_POINTS - 1) as f64))
        .collect()
}

fn load_target_csv(path: &str) -> Result<Vec<(f64, f64)>, String> {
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
            (Ok(f), Ok(db)) => pts.push((f, db)),
            _ => {
                if lineno == 0 {
                    continue;
                }
                return Err(format!("目标 CSV 第 {} 行无法解析: {line:?}", lineno + 1));
            }
        }
    }
    pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if pts.len() < 2 {
        return Err("目标 CSV 至少需要 2 个点".to_string());
    }
    Ok(pts)
}

fn target_db(pts: &[(f64, f64)], f: f64) -> f64 {
    let lf = f.log10();
    if lf <= pts[0].0.log10() {
        return pts[0].1;
    }
    for w in pts.windows(2) {
        let (x0, y0) = w[0];
        let (x1, y1) = w[1];
        let l0 = x0.log10();
        let l1 = x1.log10();
        if lf <= l1 {
            let t = if l1 > l0 { (lf - l0) / (l1 - l0) } else { 0.0 };
            return y0 + (y1 - y0) * t;
        }
    }
    pts[pts.len() - 1].1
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
    let (mut pk, mut best) = (0usize, 0.0f64);
    for (i, &v) in x.iter().enumerate() {
        if v.abs() > best {
            best = v.abs();
            pk = i;
        }
    }
    Ok((x, pk))
}

/// 测量 IR → 复频响 H_m（480 点 log 网格；1/3 oct 复数平滑；去峰值延迟；按 1 kHz 幅度归一）。
fn measured_response(x: &[f64], peak: usize, smooth_oct: f64) -> Vec<(f64, f64)> {
    let half = 0.5 * smooth_oct;
    let nfft = x.len().next_power_of_two().max(8192);
    let mut re = vec![0.0f64; nfft];
    let mut im = vec![0.0f64; nfft];
    re[..x.len()].copy_from_slice(x);
    fft_in_place(&mut re, &mut im);
    let df = FS / nfft as f64;
    let grid = log_grid();
    let mut out = Vec::with_capacity(grid.len());
    for &fc in &grid {
        let lo = fc / 2.0f64.powf(half);
        let hi = fc * 2.0f64.powf(half);
        let klo = ((lo / df).floor() as usize).min(nfft / 2);
        let khi = ((hi / df).ceil() as usize).min(nfft / 2);
        let mut sr = 0.0f64;
        let mut si = 0.0f64;
        let mut sw = 0.0f64;
        for k in klo..=khi.max(klo) {
            let ang = 2.0 * PI * (k as f64 * df) * (peak as f64) / FS;
            let (sa, ca) = ang.sin_cos();
            let xr = re[k];
            let xi = im[k];
            let rr = xr * ca - xi * sa;
            let ri = xr * sa + xi * ca;
            let w = xr * xr + xi * xi + 1e-30;
            sr += rr * w;
            si += ri * w;
            sw += w;
        }
        out.push((sr / sw, si / sw));
    }
    let mut best = 0usize;
    let mut bestd = f64::INFINITY;
    for (i, &fc) in grid.iter().enumerate() {
        let d = (fc - 1000.0).abs();
        if d < bestd {
            bestd = d;
            best = i;
        }
    }
    let mag1k = (out[best].0 * out[best].0 + out[best].1 * out[best].1)
        .sqrt()
        .max(1e-30);
    for v in out.iter_mut() {
        v.0 /= mag1k;
        v.1 /= mag1k;
    }
    out
}

fn band_weight(f: f64, lo: f64, hi: f64, oct_taper: f64) -> f64 {
    if f >= lo && f <= hi {
        return 1.0;
    }
    let lo_s = lo / 2.0f64.powf(oct_taper);
    let hi_e = hi * 2.0f64.powf(oct_taper);
    if f >= lo_s && f < lo {
        return 0.5 * (1.0 - (PI * (f / lo_s).log2() / oct_taper).cos());
    }
    if f > hi && f <= hi_e {
        return 0.5 * (1.0 + (PI * (f / hi).log2() / oct_taper).cos());
    }
    0.0
}

/// 测量 H_m 的 unwrap 相位（rad；相对对齐峰）。
fn measured_unwrapped_phase(hm: &[(f64, f64)]) -> Vec<f64> {
    let n = hm.len();
    let mut arg = vec![0.0f64; n];
    let mut prev_raw = hm[0].1.atan2(hm[0].0);
    arg[0] = prev_raw;
    for i in 1..n {
        let raw = hm[i].1.atan2(hm[i].0);
        let mut d = raw - prev_raw;
        while d > PI {
            d -= 2.0 * PI;
        }
        while d <= -PI {
            d += 2.0 * PI;
        }
        arg[i] = arg[i - 1] + d;
        prev_raw = raw;
    }
    arg
}

fn wrap180(mut deg: f64) -> f64 {
    while deg > 180.0 {
        deg -= 360.0;
    }
    while deg <= -180.0 {
        deg += 360.0;
    }
    deg
}

fn rms(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    (v.iter().map(|x| x * x).sum::<f64>() / v.len() as f64).sqrt()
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
    let hm = measured_response(&ir, peak, args.smooth_oct);
    let eval_smooth = args.eval_smooth_oct.unwrap_or(args.smooth_oct);
    let hm_eval = measured_response(&ir, peak, eval_smooth);
    let grid = log_grid();
    let arg_u = measured_unwrapped_phase(&hm);
    let budget_mode = args.phase_policy == "budget";
    let delay_samples = (args.delay_ms / 1000.0 * FS).round() as u32;
    let delay_sec = delay_samples as f64 / FS;
    let budget_samples_hi = delay_samples as f64 * args.budget_frac * (1.0 - PHASE_BUDGET_SAFETY);
    let budget_samples_lo = delay_samples as f64
        * args.budget_frac_lo.unwrap_or(args.budget_frac)
        * (1.0 - PHASE_BUDGET_SAFETY);
    // budget：把相位修正限制在 D 的因果预算内。
    //   逐段用相邻 log 网格点的弦斜率 g_adj（samples）作为该段的修正 GD：
    //   段内 GD_corr = min(g_adj, budget)（带内）；phase_ex 按 GD_corr 积分，故设计器看到的
    //   分段 GD 恰为 D - GD_corr >= D - budget = 0.03·D，天然因果。g_adj>D 的尖峰不被强行提前，
    //   未修正的 GD 变成低/中频的相位残差；最后以 band_hi 为锚把高带残差归零（线性相位）。
    // zero：Δ(f)=-arg H_m(f)（全带零相位目标）。
    let mut phase_ex_budget = vec![0.0f64; grid.len()];
    phase_ex_budget[0] = -arg_u[0];
    let mut clamped_points = 0usize;
    let mut min_fir_gd = f64::INFINITY;
    let mut max_clip_samples = 0.0f64;
    for i in 1..grid.len() {
        let fmid = 0.5 * (grid[i - 1] + grid[i]);
        let df = grid[i] - grid[i - 1];
        // -arg_u 的弦斜率 = 该段 GD（samples）。
        let g_adj = (arg_u[i - 1] - arg_u[i]) / (2.0 * PI / FS * df);
        let in_band = fmid >= args.band_lo && fmid <= args.band_hi;
        let budget_samples = if fmid < 500.0 {
            budget_samples_lo
        } else {
            budget_samples_hi
        };
        let mut gd_c = g_adj;
        if budget_mode && in_band {
            if g_adj > budget_samples {
                gd_c = budget_samples;
                clamped_points += 1;
                max_clip_samples = max_clip_samples.max(g_adj - budget_samples);
            }
            min_fir_gd = min_fir_gd.min(delay_samples as f64 - gd_c);
        }
        phase_ex_budget[i] = phase_ex_budget[i - 1] + 2.0 * PI / FS * gd_c * df;
    }
    if budget_mode {
        // 以 band_hi 及以上为锚：高带相位保持 -arg H_m（输出线性相位），残差只留在更低频。
        let ref_idx = grid
            .iter()
            .position(|&f| f >= args.band_hi)
            .unwrap_or(grid.len() - 1);
        let corr = phase_ex_budget[ref_idx] + arg_u[ref_idx];
        for v in phase_ex_budget.iter_mut() {
            *v -= corr;
        }
    }
    let t1k = target_db(&target_pts, 1000.0);
    let mut points = String::from("[");
    for (i, &f) in grid.iter().enumerate() {
        let (hr, hi) = hm[i];
        let mag_h = (hr * hr + hi * hi).sqrt().max(1e-12);
        let arg_h = hi.atan2(hr);
        let wb = band_weight(f, args.band_lo, args.band_hi, 0.5);
        let t_lin = 10.0f64.powf((target_db(&target_pts, f) - t1k) / 20.0);
        let mut mag_c = (t_lin / mag_h).clamp(
            10.0f64.powf(-args.cut_db / 20.0),
            10.0f64.powf(args.boost_db / 20.0),
        );
        if let Some((cap_lo, cap_hi, cap_db)) = args.band_cap {
            if f >= cap_lo && f <= cap_hi {
                let g = (20.0 * mag_c.log10()).clamp(-cap_db, cap_db);
                mag_c = 10.0f64.powf(g / 20.0);
            }
        }
        // delay_removed 目标：phase_ex 是 FIR 扣掉线性延迟 ωD 后的剩余相位。
        // zero：全带零相位目标（phase_ex=-arg H_m，输出 T·e^{-jωD}，因果要求 D≥带内最大超额 GD）。
        // budget：phase_ex=按限幅弦 GD 积分并高带锚定的相位；FIR 目标 GD=D-gd_c≥0；
        //         幅度仍全带修正（带外 C_ex=1 即纯延迟 D）。
        let phase_ex = if budget_mode {
            phase_ex_budget[i]
        } else {
            -arg_h
        };
        let (sr, cr) = phase_ex.sin_cos();
        let (c_r, c_i) = (mag_c * cr, mag_c * sr);
        let (er, ei) = (1.0 + wb * (c_r - 1.0), wb * c_i);
        let mag_db = 20.0 * (er * er + ei * ei).sqrt().max(1e-30).log10();
        let phase_deg = wrap180(ei.atan2(er).to_degrees());
        if i > 0 {
            points.push(',');
        }
        points.push_str(&format!(
            "{{\"freq_hz\":{f:.6},\"mag_db\":{mag_db:.9},\"phase_deg\":{phase_deg:.9}}}"
        ));
    }
    points.push(']');
    let json = format!(
        "{{\"schema\":\"khaen-target-draft/v1\",\"frequency_unit\":\"Hz\",\"magnitude_unit\":\"dB\",\"phase_unit\":\"deg\",\"phase_ref\":\"delay_removed\",\"target_delay_samples\":{delay_samples},\"unwrap_policy\":\"auto\",\"runtime_rate\":48000,\"normalization\":\"none\",\"reference_gain_db\":0,\"interpolation\":\"log_frequency_linear\",\"edge_policy\":\"hold\",\"note\":\"t403_design measured-derived correction target\",\"points\":{points}}}"
    );
    if let Some(path) = &args.dump_target {
        std::fs::write(path, &json).map_err(|e| format!("写目标 JSON 失败 {path}: {e}"))?;
    }
    let target = match import_json_bytes(json.as_bytes(), &ImportOptions::new(FS)) {
        Ok(t) => t,
        Err(e) => {
            let out = format!(
                "{{\"ok\":false,\"stage\":\"target_import\",\"error\":\"{}\",\"message\":\"{}\"}}",
                e.code_str(),
                escape(&e.detail)
            );
            emit(&out, &args.out)?;
            return Ok(1);
        }
    };
    let mut spec =
        CorrectedSpec::corrected(FS, args.taps, delay_samples, [args.band_lo, args.band_hi]);
    if let Some((m, p, r)) = args.limits {
        spec = spec.with_limits(m, p, r);
    }
    match design(&spec, &target) {
        Err(e) => {
            let out = format!(
                "{{\"ok\":false,\"stage\":\"design\",\"error\":\"{}\",\"message\":\"{}\"}}",
                e.code(),
                escape(e.message())
            );
            emit(&out, &args.out)?;
            Ok(0)
        }
        Ok(d) => {
            if let Some(path) = &args.coeffs {
                let mut text = String::from("n,coeff\n");
                for (n, h) in d.coeffs.iter().enumerate() {
                    text.push_str(&format!("{n},{h:.12}\n"));
                }
                std::fs::write(path, text).map_err(|e| format!("写系数失败 {path}: {e}"))?;
            }
            let mut mag_err = Vec::new();
            let mut ph_err = Vec::new();
            let mut pred_rows: Vec<(f64, f64, f64)> = Vec::new();
            for (i, &f) in grid.iter().enumerate() {
                if f < args.band_lo || f > args.band_hi {
                    continue;
                }
                let w = 2.0 * PI * f / FS;
                let mut fr = 0.0f64;
                let mut fi = 0.0f64;
                for (n, &h) in d.coeffs.iter().enumerate() {
                    let (s, c) = (w * n as f64).sin_cos();
                    fr += h * c;
                    fi -= h * s;
                }
                // 预测用 eval 频响（默认同设计平滑；可设 1/3 oct 看窄模态/细节还剩多少）。
                let (hr, hi) = hm_eval[i];
                let out_r = hr * fr - hi * fi;
                let out_i = hr * fi + hi * fr;
                let t_lin = 10.0f64.powf((target_db(&target_pts, f) - t1k) / 20.0);
                let mag = (out_r * out_r + out_i * out_i).sqrt().max(1e-30);
                let me = 20.0 * (mag / t_lin.max(1e-30)).log10();
                mag_err.push(me);
                let target_phase = -2.0 * PI * f * delay_sec;
                let (sp, cp) = target_phase.sin_cos();
                let diff_r = out_r * cp + out_i * sp;
                let diff_i = out_i * cp - out_r * sp;
                let pe = diff_i.atan2(diff_r).to_degrees();
                ph_err.push(pe);
                pred_rows.push((f, me, pe));
            }
            if let Some(path) = &args.pred_csv {
                let mut text = String::from("freq_hz,mag_err_db,phase_err_deg\n");
                for (f, me, pe) in &pred_rows {
                    text.push_str(&format!("{f:.6},{me:.6},{pe:.6}\n"));
                }
                std::fs::write(path, text).map_err(|e| format!("写预测 CSV 失败 {path}: {e}"))?;
            }
            let ver = &d.verification;
            let ring = &ver.ringing;
            let budget_json = if budget_mode {
                format!(
                    "\"budget_hi_samples\":{:.1},\"budget_lo_samples\":{:.1},\"budget_frac\":{:.2},\"budget_frac_lo\":{:.2},\"safety_frac\":{:.2},\"clamped_points\":{},\"max_uncorrected_gd_samples\":{:.2},\"min_fir_gd_samples\":{:.2}",
                    budget_samples_hi, budget_samples_lo, args.budget_frac, args.budget_frac_lo.unwrap_or(args.budget_frac), PHASE_BUDGET_SAFETY, clamped_points, max_clip_samples, min_fir_gd
                )
            } else {
                "\"mode\":\"zero\"".to_string()
            };
            let out = format!(
                concat!(
                    "{{\"ok\":true,\"taps\":{},\"band\":[{},{}],\"delay_samples\":{},\"delay_ms\":{:.3},\"peak_index\":{},\"phase_policy\":\"{}\",",
                    "\"designer\":{{\"accepted\":{},\"passed\":{},\"max_mag_error_db\":{:.4},\"max_phase_error_deg\":{},\"rms_error_db\":{:.4},\"failures\":{},",
                    "\"ringing\":{{\"peak_index\":{},\"peak_abs\":{:.6},\"pre_db\":{},\"post_db\":{},\"pre_energy_db\":{},\"post_energy_db\":{}}},",
                    "\"effective_support\":[{},{},{}],\"onset_ms\":{:.3},\"coeffs_peak\":{:.6},\"coeffs_sum\":{:.6}}},",
                    "\"predicted\":{{\"band_mag_rms_db\":{:.3},\"band_mag_max_abs_db\":{:.3},\"band_phase_rms_deg\":{:.2},\"band_phase_max_abs_deg\":{:.2},\"points\":{}}},",
                    "\"params\":{{\"ir\":\"{}\",\"target\":\"{}\",\"boost_db\":{:.2},\"cut_db\":{:.2},\"band_cap\":\"{}\",\"smooth_oct\":{:.3},\"eval_smooth_oct\":{:.3}}},\"budget\":{{{}}}}}"
                ),
                d.taps(),
                args.band_lo,
                args.band_hi,
                d.applied_delay_samples,
                d.delay_ms(),
                peak,
                args.phase_policy,
                d.accepted(),
                ver.passed(),
                ver.max_mag_error_db,
                fmt_opt(ver.max_phase_error_deg, 4),
                ver.rms_error_db,
                failures_json(&ver.failures),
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
                rms(&mag_err),
                mag_err.iter().fold(0.0f64, |a, &b| a.max(b.abs())),
                rms(&ph_err),
                ph_err.iter().fold(0.0f64, |a, &b| a.max(b.abs())),
                mag_err.len(),
                escape(&args.ir),
                escape(&args.target),
                args.boost_db,
                args.cut_db,
                args.band_cap.map(|(a, b, c)| format!("{a},{b},{c}")).unwrap_or_default(),
                args.smooth_oct,
                eval_smooth,
                budget_json
            );
            emit(&out, &args.out)?;
            Ok(if d.accepted() { 0 } else { 1 })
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
