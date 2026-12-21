//! 由实测 IR 生成 T403 的「测量保持 / 带限 trim」目标 CSV（T403a-5 sub 分析用）。
//!
//! 用法：
//!   cargo run -p khaen-designer --release --example mixed_phase_auto_target -- \
//!     --ir ch7.f32 --band 45,200 --trim-db 0 --out target_measured_45_200.csv
//!
//! 语义：目标幅度 = 20log10(|H_m(f)|) + trim_db（仅带内，带外不加 trim）；H_m 与 T403 设计器同源
//! （480 点 log 网格、`smooth_oct` 复数平滑、去峰值延迟、1 kHz 归零）。产物交给 `mixed_phase_design --target`：
//! 带内目标 ≈ 现有测量幅度（零 trim 时即「只修相位/不动幅度」），带外目标 = 测量幅度 → 设计器
//! wb taper 把它平滑过渡到 1；适合评估 sub（ch7）/'带限目标' 与 trim 的效果。

use khaen_designer::mixed_phase::{find_peak, log_grid, measured_response};

const FS: f64 = 48_000.0;

struct Args {
    ir: String,
    out: String,
    band_lo: f64,
    band_hi: f64,
    trim_db: f64,
    smooth_oct: f64,
}

fn parse_args() -> Result<Args, String> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut ir = None;
    let mut out = None;
    let mut band_lo = None;
    let mut band_hi = None;
    let mut trim_db = 0.0f64;
    let mut smooth_oct = 0.333f64;
    let mut i = 0usize;
    let take = |i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        raw.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} 需要一个参数"))
    };
    while i < raw.len() {
        match raw[i].as_str() {
            "--ir" => ir = Some(take(&mut i, "--ir")?),
            "--out" => out = Some(take(&mut i, "--out")?),
            "--band" => {
                let v = take(&mut i, "--band")?;
                let Some((lo, hi)) = v.split_once(',') else {
                    return Err(format!("--band 期望 lo,hi，收到 {v:?}"));
                };
                band_lo = Some(lo.parse::<f64>().map_err(|e| format!("--band: {e}"))?);
                band_hi = Some(hi.parse::<f64>().map_err(|e| format!("--band: {e}"))?);
            }
            "--trim-db" => {
                trim_db = take(&mut i, "--trim-db")?
                    .parse()
                    .map_err(|e| format!("--trim-db: {e}"))?;
            }
            "--smooth-oct" => {
                smooth_oct = take(&mut i, "--smooth-oct")?
                    .parse()
                    .map_err(|e| format!("--smooth-oct: {e}"))?;
            }
            other => return Err(format!("未知参数: {other}")),
        }
        i += 1;
    }
    let (Some(ir), Some(out), Some(band_lo), Some(band_hi)) = (ir, out, band_lo, band_hi) else {
        return Err("用法: mixed_phase_auto_target --ir <ir.f32> --band lo,hi --out target.csv [--trim-db X] [--smooth-oct 0.333]".to_string());
    };
    if !(band_lo.is_finite() && band_hi.is_finite() && band_lo > 0.0 && band_hi > band_lo) {
        return Err(format!("--band 非法: {band_lo},{band_hi}"));
    }
    if !trim_db.is_finite() || trim_db.abs() > 24.0 {
        return Err(format!("--trim-db 必须在 -24..=24，实际 {trim_db}"));
    }
    if !(0.05..=2.0).contains(&smooth_oct) {
        return Err(format!("--smooth-oct 必须在 0.05..=2，实际 {smooth_oct}"));
    }
    Ok(Args {
        ir,
        out,
        band_lo,
        band_hi,
        trim_db,
        smooth_oct,
    })
}

fn main() {
    if let Err(message) = run() {
        eprintln!("{message}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let bytes = std::fs::read(&args.ir).map_err(|e| format!("读不到 IR {}: {e}", args.ir))?;
    if bytes.len() % 4 != 0 || bytes.is_empty() {
        return Err(format!(
            "IR {} 不是非空 f32le（{} 字节）",
            args.ir,
            bytes.len()
        ));
    }
    let ir: Vec<f64> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c) as f64)
        .collect();
    let peak = find_peak(&ir);
    let hm = measured_response(&ir, peak, FS, args.smooth_oct);
    let grid = log_grid();
    let mut text = String::from("freq_hz,mag_db\n");
    let mut in_band = 0usize;
    let mut measured_band_db: Vec<f64> = Vec::new();
    for (i, &f) in grid.iter().enumerate() {
        let (re, im) = hm[i];
        let mag = (re * re + im * im).sqrt().max(1e-30);
        let mut mag_db = 20.0 * mag.log10();
        if f >= args.band_lo && f <= args.band_hi {
            mag_db += args.trim_db;
            in_band += 1;
            measured_band_db.push(20.0 * mag.log10());
        }
        text.push_str(&format!("{f:.6},{mag_db:.6}\n"));
    }
    std::fs::write(&args.out, text).map_err(|e| format!("写 {} 失败: {e}", args.out))?;
    let max_band = measured_band_db
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    let min_band = measured_band_db
        .iter()
        .cloned()
        .fold(f64::INFINITY, f64::min);
    println!(
        "写出 {}: {} 点（带内 {} 点）；带内测量幅度 {:+.2}..{:+.2} dB re 1 kHz，trim {:+.2} dB → 目标 {:+.2}..{:+.2} dB",
        args.out,
        grid.len(),
        in_band,
        min_band,
        max_band,
        args.trim_db,
        min_band + args.trim_db,
        max_band + args.trim_db
    );
    Ok(())
}
