//! budget 与 Python 原型 `budget/blib.py` 的对拍。
//!
//! 运行：
//! ```
//! cargo run -p khaen-budget --offline --example parity -- <budget_ref.json> <filt_ir.npy>
//! ```
//!
//! 参考数据由 `tmp/_lead/parity/budget_ref.py` 用 `blib.py` 本身在真实测得的
//! `decay/filt_ir.npy`（432000 点、48 kHz）上跑出来，所以比的是同一份输入上的数值行为。

#[path = "shared/parity_common.rs"]
mod common;

use common::{load, num, nums, tol, Report};
use khaen_budget::{
    bandpass_linear,
    curve::{realfft_freqs, Designer, Target},
    realise::{design_complex, fir_response_db, group_delay_ms, measure, realise},
    rfft_complex, third_octave_levels, FC,
};

/// 读一个 float64 的 `.npy`（v1.0，小端，C 序，无 fortran 序、无结构化 dtype）。
///
/// 只支持本仓库用得到的子集；读不了就明确报错而不是猜。
fn load_npy_f64(path: &str) -> Result<Vec<f64>, String> {
    let raw = std::fs::read(path).map_err(|err| format!("read {path}: {err}"))?;
    if raw.len() < 10 || &raw[..6] != b"\x93NUMPY" {
        return Err("不是 .npy".to_string());
    }
    let major = raw[6];
    let header_len = if major == 1 {
        u16::from_le_bytes([raw[8], raw[9]]) as usize
    } else {
        u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize
    };
    let start = if major == 1 { 10 } else { 12 };
    let header = std::str::from_utf8(&raw[start..start + header_len])
        .map_err(|err| format!("header 非 UTF-8: {err}"))?;
    if !header.contains("<f8") {
        return Err(format!("只支持 <f8，实际 header = {header}"));
    }
    if header.contains("'fortran_order': True") {
        return Err("不支持 fortran_order".to_string());
    }
    let body = &raw[start + header_len..];
    if body.len() % 8 != 0 {
        return Err("数据长度不是 8 的倍数".to_string());
    }
    Ok(body
        .as_chunks::<8>()
        .0
        .iter()
        .map(|chunk| f64::from_le_bytes(*chunk))
        .collect())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ref_path = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "budget_ref.json".to_string());
    let ir_path = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| r"C:/WorkSpace/Audio/tmp/_lead/decay/filt_ir.npy".to_string());
    let root = load(&ref_path).expect("load reference");
    let hc = load_npy_f64(&ir_path).expect("load IR");
    let mut report = Report::new();
    // 与 blib.band_levels 逐项等价的本地实现：bandlimit 时先做 8193 抽头线性带限，
    // 再在 nfft=2^19 的功率谱上按 7 个 1/3 倍频程中心求均值。
    let band_levels = |ir: &[f64], bandlimit: bool| -> Vec<f64> {
        let shaped = if bandlimit {
            bandpass_linear(ir, khaen_budget::BAND.0, khaen_budget::BAND.1)
        } else {
            ir.to_vec()
        };
        let nfft = 1 << 19;
        let spectrum = rfft_complex(&shaped, nfft);
        let power: Vec<f64> = spectrum.iter().map(|v| v.norm_sqr()).collect();
        let freqs = realfft_freqs(nfft, khaen_budget::FS);
        third_octave_levels(&power, &freqs, &FC)
    };

    report.exact(
        "ir.len",
        hc.len() == num(&root, "ir_len") as usize,
        format!("got {} want {}", hc.len(), num(&root, "ir_len")),
    );
    report.relative("ir.head", &hc[..8], &nums(&root, "ir_head"), tol::REL);

    // ---- 设计器：平滑曲线 + 目标裁切 ----
    let designer_node = root.get("designer").expect("designer");
    let designer = Designer::new(&hc, 6.0, 900);
    let fgrid = designer.curve.fgrid.clone();
    let sm_db = designer.curve.sm_db.clone();
    report.relative(
        "designer.fgrid",
        &fgrid,
        &nums(designer_node, "fgrid"),
        tol::REL,
    );
    report.series(
        "designer.sm_db",
        &sm_db,
        &nums(designer_node, "sm_db"),
        tol::DB,
    );

    for (key, cap, target) in [
        ("gain_cap12.0_median", 12.0, Target::Median),
        ("gain_cap6.0_median", 6.0, Target::Median),
        ("gain_cap12.0_p90", 12.0, Target::P90),
        ("gain_cap12.0_p75", 12.0, Target::P75),
    ] {
        let got = designer.gain(cap, -24.0, target, 0.0);
        report.series(&format!("gain.{key}"), &got, &nums(&root, key), tol::DB);
    }

    // ---- 实现：最小相位 / 线性相位 ----
    let g = designer.gain(12.0, -24.0, Target::Median, 0.0);
    report.series("gain.used", &g, &nums(&root, "gain_used"), tol::DB);

    for (kind, rust_kind) in [("min", "min"), ("lin", "lin")] {
        let key = format!("realize_{kind}");
        let node = root.get(&key).expect("realize case");
        let realised = realise(&fgrid, &g, rust_kind, 4096).expect("realise");
        report.relative(
            &format!("{key}.fir"),
            &realised.fir,
            &nums(node, "fir"),
            tol::REL,
        );
        let (freq, resp) = fir_response_db(&realised.fir, 1 << 17);
        report.series(
            &format!("{key}.resp_db"),
            &resp,
            &nums(node, "resp_db"),
            tol::DB,
        );
        let (_fg, gd) = group_delay_ms(&realised.fir, 1 << 18);
        report.series(
            &format!("{key}.group_delay_ms"),
            &gd,
            &nums(node, "group_delay_ms"),
            tol::MS,
        );
        let _ = freq;
        report.scalar(
            &format!("{key}.actual_max_db"),
            realised.actual_max_db,
            num(node, "actual_max_db"),
            tol::DB,
        );
        report.scalar(
            &format!("{key}.energy_lost"),
            realised.energy_lost,
            num(node, "energy_lost"),
            tol::UNIT,
        );
        // 延迟是结构量：min 相位取 |g| 峰位，lin 相位是 taps/2。
        report.exact(
            &format!("{key}.delay"),
            realised.delay == num(node, "delay") as usize,
            format!("got {} want {}", realised.delay, num(node, "delay")),
        );
    }

    // ---- 复相位受限逆滤波 ----
    let dc = root.get("design_complex").expect("design_complex");
    let (freq, spectrum, info) = design_complex(&hc, 12.0, -24.0, None, 1 << 18);
    report.relative("design_complex.f", &freq, &nums(dc, "f"), tol::REL);
    let got_re: Vec<f64> = spectrum.iter().map(|v| v.re).collect();
    let got_im: Vec<f64> = spectrum.iter().map(|v| v.im).collect();
    report.relative("design_complex.G.re", &got_re, &nums(dc, "G_re"), tol::REL);
    report.relative("design_complex.G.im", &got_im, &nums(dc, "G_im"), tol::REL);
    let info_want = dc.get("info").expect("info");
    report.scalar(
        "design_complex.info.target_db",
        info.target_db,
        num(info_want, "target_db"),
        tol::DB,
    );
    report.scalar(
        "design_complex.info.max_db",
        info.design_max_db,
        num(info_want, "design_max_db"),
        tol::DB,
    );
    report.scalar(
        "design_complex.info.min_db",
        info.design_min_db,
        num(info_want, "design_min_db"),
        tol::DB,
    );
    report.scalar(
        "design_complex.info.mean_db",
        info.design_mean_db,
        num(info_want, "design_mean_db"),
        tol::DB,
    );

    // ---- 逐点指标 ----
    let pk = hc
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(index, _)| index)
        .unwrap();
    let row = measure(&hc, pk, Some(pk));
    let want = root.get("measure").expect("measure");
    report.scalar("measure.B_raw", row.b_raw, num(want, "B_raw"), tol::DB);
    report.scalar("measure.B_band", row.b_band, num(want, "B_band"), tol::DB);
    report.scalar("measure.t10_ms", row.t10_ms, num(want, "t10_ms"), tol::MS);
    report.scalar(
        "measure.peak_ms",
        row.peak_ms,
        num(want, "peak_ms"),
        tol::MS,
    );
    report.scalar("measure.late50", row.late50, num(want, "late50"), 1e-9);
    report.scalar(
        "measure.late50_fixed",
        row.late50_fixed,
        num(want, "late50_fixed"),
        1e-9,
    );

    // ---- 1/3 倍频程电平 ----
    let bl = root.get("band_levels").expect("band_levels");
    let got = band_levels(&hc, true);
    report.series(
        "band_levels.bandlimit",
        &got,
        &nums(bl, "bandlimit"),
        tol::DB,
    );
    let got_raw = band_levels(&hc, false);
    report.series("band_levels.raw", &got_raw, &nums(bl, "raw"), tol::DB);

    let failed = report.finish();
    std::process::exit(if failed == 0 { 0 } else { 1 });
}
