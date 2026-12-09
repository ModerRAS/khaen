//! 与 Python 原型 `mimo/design.py` 的对拍复算（真实数据：`H_sim.npz`）。
//!
//! # 为什么不用 `rust-anything diff` 直接判
//!
//! rust-anything 4.1.0 的 `--float-tolerance` 在 pyo3 单元上**不生效**
//! （`driver.py` 的 `same()` 走 JSON 精确相等）。端到端数值链必然在浮点末位不同，
//! 所以 diff 的 FAIL 不能当移植失败。正确做法：用**同一份真实数据**跑两边，按判据表逐项比。
//!
//! # 数据来源
//!
//! - `C:/WorkSpace/Audio/tmp/_lead/mimo/H_sim.npz`：9 点 x 6 喇叭 x 983 bin，
//!   df = 0.183105 Hz（fs=48 kHz 时 nfft = 2^18）。当天多个脚本共用的仿真 plant。
//! - `C:/WorkSpace/Audio/tmp/_lead/decay/filt_ir.npy`：真实测量的滤波 IR（432000 点 @48 kHz）。
//!
//! 输入 `python_dump.json` 由 `parity/py_dump.py` 生成。
//!
//! 运行：`cargo run -p khaen-mimo-controller --release --example parity -- <dump.json>`

#[path = "shared/parity_common.rs"]
mod common;

use common::{complex, num, nums, tol, usizes, Report};

use khaen_metrics::edc::{band_kernel, band_limit, edc, t20_mode, T20Config};
use khaen_metrics::preringing::preringing_db;
use khaen_metrics::spread::{spread_db, SmoothMode};
use khaen_metrics::tail::tail_ratio;
use khaen_mimo_controller::band::{default_w, make_mask, target_amp};
use khaen_mimo_controller::design::{delay_budget, design, evaluate, DesignOptions, Plant};
fn main() -> Result<(), String> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "python_dump.json".to_string());
    let doc = common::load(&path)?;
    let mut report = Report::new();

    let f = nums(&doc, "f");
    let bins = num(&doc, "bins") as usize;
    let points = num(&doc, "points") as usize;
    let channels = num(&doc, "channels") as usize;
    let d0_ms = num(&doc, "d0_ms");
    let a_npz = num(&doc, "A_npz");
    let delta_s: Vec<f64> = nums(&doc, "delta_ms").iter().map(|v| v * 1e-3).collect();

    // ---- 1. 词汇 ----
    report.series("make_mask", &make_mask(&f), &nums(&doc, "make_mask"), 1e-12);
    report.series(
        "default_W",
        &default_w(&f),
        &nums(&doc, "default_W"),
        tol::REL,
    );
    let design_p9 = doc.get("design_p9").ok_or("dump missing design_p9")?;
    let (plant_re, plant_im) = complex(design_p9.get("plant").ok_or("dump missing plant")?);
    report.scalar(
        "target_amp",
        target_amp(points, channels, bins, &plant_re, &plant_im),
        num(&doc, "target_amp"),
        tol::REL,
    );

    // ---- 2. 主设计 ----
    let plant = Plant::new(
        points,
        channels,
        bins,
        plant_re,
        plant_im,
        f.clone(),
        delta_s.clone(),
    )?;
    let options = DesignOptions {
        d0_ms,
        target_amp: Some(a_npz),
        ..Default::default()
    };
    let r = design(&plant, 16_384, &options)?;
    report.scalar("design.lam", r.lam, num(design_p9, "lam"), tol::UNIT);
    report.scalar(
        "design.gain_max_db",
        r.gain_max_db,
        num(design_p9, "gain_max_db"),
        tol::DB,
    );
    report.scalar("design.A", r.a, num(design_p9, "A"), tol::REL);
    let (want_g_re, want_g_im) = complex(design_p9.get("g").ok_or("dump missing g")?);
    report.relative("design.g.re", &r.g_re, &want_g_re, tol::REL);
    report.relative("design.g.im", &r.g_im, &want_g_im, tol::REL);
    report.relative(
        "design.ir",
        &flatten(&r.ir),
        &nums(design_p9, "ir"),
        tol::REL,
    );
    report.exact(
        "design.idx",
        r.idx == usizes(design_p9, "idx"),
        format!("{} bins", r.idx.len()),
    );
    report.scalar(
        "design.normal_eq_residual",
        r.normal_eq_residual,
        num(design_p9, "normal_eq_residual"),
        1e-12,
    );
    let pred = design_p9.get("pred").ok_or("dump missing pred")?;
    for (name, got, key) in [
        ("pred.rmsdev_db", r.summary.rmsdev_db, "rmsdev_db"),
        (
            "pred.level_dev_rms_db",
            r.summary.level_dev_rms_db,
            "level_dev_rms_db",
        ),
        ("pred.gain_off_db", r.summary.gain_off_db, "gain_off_db"),
        ("pred.sd_mean_db", r.summary.sd_mean_db, "sd_mean_db"),
        ("pred.err_c_db", r.summary.err_c_db, "err_c_db"),
        (
            "pred.err_c_flat_db",
            r.summary.err_c_flat_db,
            "err_c_flat_db",
        ),
    ] {
        report.scalar(name, got, num(pred, key), tol::DB);
    }
    let want_fir = pred.get("fir").ok_or("dump missing fir")?;
    report.series(
        "fir.fold_frac",
        &r.fir.fold_frac,
        &nums(want_fir, "fold_frac"),
        tol::DB,
    );
    report.series(
        "fir.fold_over_main",
        &r.fir.fold_over_main,
        &nums(want_fir, "fold_over_main"),
        tol::DB,
    );
    report.series(
        "fir.taps_99_9",
        &r.fir
            .taps_99_9
            .iter()
            .map(|&v| v as f64)
            .collect::<Vec<f64>>(),
        &nums(want_fir, "taps_99_9"),
        0.0,
    );
    report.series(
        "fir.trunc_energy_lost_frac",
        &r.fir.trunc_energy_lost_frac,
        &nums(want_fir, "trunc_energy_lost_frac"),
        tol::DB,
    );
    // ---- 3. 固定 lambda ----
    let fixed = doc
        .get("design_fixed_lam")
        .ok_or("dump missing design_fixed_lam")?;
    let mut fixed_opts = options.clone();
    fixed_opts.lam = Some(num(fixed, "lam"));
    let rf = design(&plant, 4096, &fixed_opts)?;
    let (fixed_re, fixed_im) = complex(fixed.get("g").ok_or("dump missing fixed g")?);
    report.relative("fixed_lam.g.re", &rf.g_re, &fixed_re, tol::REL);
    report.relative("fixed_lam.g.im", &rf.g_im, &fixed_im, tol::REL);
    report.scalar(
        "fixed_lam.gain_max_db",
        rf.gain_max_db,
        num(fixed, "gain_max_db"),
        tol::DB,
    );
    report.scalar(
        "fixed_lam.rmsdev_db",
        rf.summary.rmsdev_db,
        num(fixed, "pred_rmsdev_db"),
        tol::DB,
    );

    // ---- 4. evaluate ----
    let ev = doc.get("evaluate").ok_or("dump missing evaluate")?;
    let design_ev = evaluate(&plant, &r.g_re, &r.g_im, d0_ms, a_npz)?;
    let want_design_ev = ev.get("design").ok_or("dump missing evaluate.design")?;
    for (name, got, key) in [
        (
            "evaluate.design.rmsdev_db",
            design_ev.rmsdev_db,
            "rmsdev_db",
        ),
        (
            "evaluate.design.level_dev_rms_db",
            design_ev.level_dev_rms_db,
            "level_dev_rms_db",
        ),
        (
            "evaluate.design.sd_mean_db",
            design_ev.sd_mean_db,
            "sd_mean_db",
        ),
        ("evaluate.design.err_c_db", design_ev.err_c_db, "err_c_db"),
    ] {
        report.scalar(name, got, num(want_design_ev, key), tol::DB);
    }

    let holdout = ev.get("holdout").ok_or("dump missing evaluate.holdout")?;
    let (hold_re, hold_im) = complex(holdout.get("plant").ok_or("dump missing holdout plant")?);
    let hold_points = hold_re.len() / (channels * bins);
    let hold_plant = Plant::new(
        hold_points,
        channels,
        bins,
        hold_re,
        hold_im,
        f.clone(),
        nums(holdout, "delta_s"),
    )?;
    let hold_ev = evaluate(&hold_plant, &r.g_re, &r.g_im, d0_ms, a_npz)?;
    for (name, got, key) in [
        ("evaluate.holdout.rmsdev_db", hold_ev.rmsdev_db, "rmsdev_db"),
        (
            "evaluate.holdout.level_dev_rms_db",
            hold_ev.level_dev_rms_db,
            "level_dev_rms_db",
        ),
        (
            "evaluate.holdout.sd_mean_db",
            hold_ev.sd_mean_db,
            "sd_mean_db",
        ),
        ("evaluate.holdout.err_c_db", hold_ev.err_c_db, "err_c_db"),
    ] {
        report.scalar(name, got, num(holdout, key), tol::DB);
    }

    // ---- 5. delay_budget ----
    let mut budget_opts = options.clone();
    budget_opts.lam = Some(1e-3);
    let budget = delay_budget(&plant, &[20.0, 60.0], 4096, &budget_opts)?;
    let want_budget = doc
        .get("delay_budget")
        .and_then(|v| v.as_array())
        .ok_or("dump missing delay_budget")?;
    report.exact(
        "delay_budget.rows",
        budget.len() == want_budget.len(),
        format!("{} rows", budget.len()),
    );
    for (index, (got, want_row)) in budget.iter().zip(want_budget.iter()).enumerate() {
        report.scalar(
            &format!("delay_budget[{index}].fold_frac_min"),
            got.fold_frac_min,
            num(want_row, "fold_frac_min"),
            tol::DB,
        );
        report.scalar(
            &format!("delay_budget[{index}].fold_frac_max"),
            got.fold_frac_max,
            num(want_row, "fold_frac_max"),
            tol::DB,
        );
        let want_min = num(want_row, "taps_99_9_min") as usize;
        let want_max = num(want_row, "taps_99_9_max") as usize;
        report.exact(
            &format!("delay_budget[{index}].taps_99_9_min"),
            got.taps_99_9_min == want_min,
            format!("{} vs {want_min}", got.taps_99_9_min),
        );
        report.exact(
            &format!("delay_budget[{index}].taps_99_9_max"),
            got.taps_99_9_max == want_max,
            format!("{} vs {want_max}", got.taps_99_9_max),
        );
        report.scalar(
            &format!("delay_budget[{index}].trunc_energy_lost_max"),
            got.trunc_energy_lost_max,
            num(want_row, "trunc_energy_lost_max"),
            tol::DB,
        );
    }
    // ---- 6. metrics（真实 IR） ----
    let metrics = doc.get("metrics").ok_or("dump missing metrics")?;
    let curve = doc
        .get("metrics_curve")
        .ok_or("dump missing metrics_curve")?;
    let ir_full = nums(curve, "ir");
    let want_len = num(&doc, "ir_source_len") as usize;
    report.exact(
        "metrics.ir_len",
        ir_full.len() == want_len,
        format!("{} samples vs {want_len}", ir_full.len()),
    );

    for (key, f0) in [("t20_25", 25.0), ("t20_50", 50.0), ("t20_100", 100.0)] {
        let want_t = metrics.get(key).ok_or("dump missing t20 block")?;
        let config = T20Config::default();
        let got = t20_mode(&ir_full, Some(f0), (20.0, 200.0), &config, false);
        // 时间量判据是 1e-6 ms；这里单位是秒，所以是 1e-9 s。
        report.scalar(
            &format!("{key}.T20"),
            got.t20,
            num(want_t, "T20"),
            tol::MS * 1e-3,
        );
        report.scalar(
            &format!("{key}.T30"),
            got.t30,
            num(want_t, "T30"),
            tol::MS * 1e-3,
        );
        report.scalar(
            &format!("{key}.Ttail"),
            got.ttail,
            num(want_t, "Ttail"),
            tol::MS * 1e-3,
        );
        report.scalar(
            &format!("{key}.onset_ms"),
            got.onset_ms,
            num(want_t, "onset_ms"),
            tol::MS,
        );
        report.scalar(
            &format!("{key}.peak_ms"),
            got.peak_ms,
            num(want_t, "peak_ms"),
            tol::MS,
        );
        report.scalar(
            &format!("{key}.loss_db"),
            got.loss_db,
            num(want_t, "loss_db"),
            tol::DB,
        );
        report.scalar(
            &format!("{key}.residual_over_noise_db"),
            got.residual_over_noise_db,
            num(want_t, "residual_over_noise_db"),
            tol::DB,
        );
        report.scalar(
            &format!("{key}.r2_t20"),
            got.r2_t20,
            num(want_t, "r2_t20"),
            tol::UNIT,
        );
        let want_n = num(want_t, "n_t20") as usize;
        report.exact(
            &format!("{key}.n_t20"),
            got.n_t20 == want_n,
            format!("{} vs {want_n}", got.n_t20),
        );
        let want_ok = want_t
            .get("t20_ok")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        report.exact(
            &format!("{key}.t20_ok"),
            got.t20_ok == want_ok,
            format!("{} vs {want_ok}", got.t20_ok),
        );
    }

    // EDC 曲线（前 2000 点）
    let edc_want = metrics.get("edc").ok_or("dump missing edc")?;
    let edc_got = edc(&ir_full, 48_000.0, Some((50.0, 200.0)), None, true, 0.10);
    report.series(
        "edc.edc_db_head",
        &edc_got.edc_db[..2000],
        &nums(edc_want, "edc_db_head"),
        tol::DB,
    );
    report.scalar(
        "edc.onset_ms",
        edc_got.onset_ms,
        num(edc_want, "onset_ms"),
        tol::MS,
    );
    report.scalar(
        "edc.noise_db",
        edc_got.noise_db,
        num(edc_want, "noise_db"),
        tol::DB,
    );
    report.scalar(
        "edc.loss_db",
        edc_got.loss_db,
        num(edc_want, "loss_db"),
        tol::DB,
    );

    let tail = tail_ratio(&ir_full, &Default::default());
    let want_tail = metrics.get("tail_ratio").ok_or("dump missing tail_ratio")?;
    report.scalar(
        "tail_ratio.tail_db",
        tail.tail_db,
        num(want_tail, "tail_db"),
        tol::DB,
    );

    let pre = preringing_db(&ir_full, &[5.0, 10.0, 20.0], &Default::default());
    let want_pre = metrics.get("preringing").ok_or("dump missing preringing")?;
    for (index, key) in ["pre5_db", "pre10_db", "pre20_db"].iter().enumerate() {
        report.scalar(
            &format!("preringing.{key}"),
            pre.levels_db[index],
            num(want_pre, key),
            tol::DB,
        );
    }

    // ---- 7. 带限核 ----
    let kernel = band_kernel(50.0, 200.0, 48_000.0, 0.10, 100.0);
    let want_kernel_len = num(curve, "kernel_len") as usize;
    report.exact(
        "band_kernel.len",
        kernel.len() == want_kernel_len,
        format!("{} vs {want_kernel_len}", kernel.len()),
    );
    report.relative(
        "band_kernel",
        &kernel,
        &nums(curve, "band_kernel_50_200"),
        tol::REL,
    );

    // ---- 8. spread（真实频谱） ----
    let f_band = nums(curve, "f_15_230");
    let lev = nums(curve, "level_15_230");
    report.scalar(
        "spread.1hz",
        spread_db(
            &lev,
            Some(&f_band),
            SmoothMode::OneHz,
            (20.0, 200.0),
            (5.0, 95.0),
        ),
        num(curve, "spread_1hz"),
        tol::DB,
    );
    report.scalar(
        "spread.third_oct",
        spread_db(
            &lev,
            Some(&f_band),
            SmoothMode::ThirdOct,
            (20.0, 200.0),
            (5.0, 95.0),
        ),
        num(curve, "spread_third_oct"),
        tol::DB,
    );
    report.series(
        "third_oct_levels",
        &khaen_metrics::band::third_oct_levels(&lev, &f_band),
        &nums(curve, "third_oct_levels"),
        tol::DB,
    );

    let banded = band_limit(&ir_full, 48_000.0, 20.0, 200.0, 0.10, 100.0);
    let want_banded = nums(curve, "banded_head");
    report.relative(
        "band_limit.head",
        &banded[..4000.min(banded.len())],
        &want_banded[..4000],
        tol::REL,
    );

    let failed = report.finish();
    if failed == 0 {
        Ok(())
    } else {
        Err(format!("{failed} checks failed"))
    }
}

/// 把 `Vec<Vec<f64>>` 拍平（FIR 每通道一段）。
fn flatten(rows: &[Vec<f64>]) -> Vec<f64> {
    let mut out = Vec::with_capacity(rows.iter().map(|r| r.len()).sum());
    for row in rows {
        out.extend_from_slice(row);
    }
    out
}
