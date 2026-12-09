//! td-design 与 Python 原型 `spike_td/tdlib.py` 的对拍复算。
//!
//! # 为什么不用 rust-anything diff
//!
//! 4.1.0 的 `--float-tolerance` 对 pyo3 单元不生效。端到端数值链必然在末位不同，
//! 所以这里用同一份真实数据跑两边，按判据表逐项比。
//!
//! # 数据来源
//!
//! `mimo/H_sim.npz`（9 点 x 6 喇叭 x 983 bin，df = 0.183105 Hz）跑 tdlib 的
//! `TDSystem` / `cg_solve` / `solve_with_gain_cap`。
//!
//! 运行：`cargo run -p khaen-td-design --release --example parity -- <td_dump> <plant_dump>`

#[path = "../../mimo-controller/examples/shared/parity_common.rs"]
mod common;

use common::{complex, num, tol, usizes, Report};

use khaen_td_design::ruler::{cg_solve, solve_with_gain_cap, TDSystem};

fn main() -> Result<(), String> {
    let dump = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "td_dump.json".to_string());
    let plant_dump = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "python_dump.json".to_string());
    let doc = common::load(&dump)?;
    let plant_doc = common::load(&plant_dump)?;
    let mut report = Report::new();

    let points = num(&doc, "points") as usize;
    let channels = num(&doc, "channels") as usize;
    let bins = num(&doc, "bins") as usize;
    let f = common::nums(&doc, "f");
    let fs = num(&doc, "fs");
    let d0_ms = num(&doc, "d0_ms");
    let a = num(&doc, "A");
    let delta: Vec<f64> = common::nums(&doc, "delta_ms")
        .iter()
        .map(|v| v * 1e-3)
        .collect();
    let (hc_re, hc_im) = complex(
        plant_doc
            .get("design_p9")
            .and_then(|v| v.get("plant"))
            .ok_or("plant dump missing design_p9.plant")?,
    );

    let want_sys = doc.get("system").ok_or("td dump missing system")?;
    let system = TDSystem::new(
        points,
        channels,
        bins,
        hc_re,
        hc_im,
        f,
        delta,
        d0_ms,
        Some(a),
        None,
        fs,
        Some(num(want_sys, "s2_ref")),
    )?;

    // ---- system 摘要 ----
    let want_n = num(want_sys, "N") as usize;
    report.exact(
        "system.N",
        system.nfft == want_n,
        format!("{} vs {want_n}", system.nfft),
    );
    let want_half = num(want_sys, "mhalf") as usize;
    report.exact(
        "system.mhalf",
        system.half == want_half,
        format!("{} vs {want_half}", system.half),
    );
    let want_idx = usizes(want_sys, "idx");
    report.exact(
        "system.idx",
        system.idx == want_idx,
        format!("{} vs {}", system.idx.len(), want_idx.len()),
    );
    report.scalar(
        "system.s2_ref",
        system.s2_ref,
        num(want_sys, "s2_ref"),
        tol::REL,
    );
    report.relative(
        "system.s2all",
        &system.s2all,
        &common::nums(want_sys, "s2all"),
        tol::REL,
    );
    report.relative(
        "system.W2all",
        &system.w2all,
        &common::nums(want_sys, "W2all"),
        tol::REL,
    );

    // ---- CG 解 x2 ----
    for (tag, lam) in [("L2048", 1e-2), ("L2048_small_lam", 1e-4)] {
        let want = doc.get(tag).ok_or("td dump missing CG block")?;
        let taps = num(want, "L") as usize;
        let solution = cg_solve(&system, channels, taps, lam, None, None, 1e-10, 400);
        let want_iters = num(want, "iters") as usize;
        report.exact(
            &format!("{tag}.iters"),
            solution.info.iters == want_iters,
            format!("{} vs {want_iters}", solution.info.iters),
        );
        // 这一组是**400 步未收敛**的对照，不能按收敛解的口径比。
        //
        // 实测：前 20 步相对残差与原型逐位一致（hist_head ≤ 5e-13），说明算符
        // M / b 与 CG 递推都对；但系统条件数极大（带外正则权重 1e6），CG 在有限
        // 精度下会把 1e-13 的初差在随后 380 步里放大到 1e-3 量级，于是两边的
        // 迭代轨迹在 20 步后各走各的。判据因此是「同一个量级」而不是「逐位」：
        //   - rel_res：两边都远未达到 tol=1e-10，比值在 10 倍以内即可；
        //   - c / cost / 增益：按未收敛解的尺度给 5e-2 相对、1e-1 dB。
        // 真正要求严格一致的是收敛解那一组（L2048_conv / L2048_lam1e4_conv，
        // 那里 c 相对误差 1.5e-11、cost 1.4e-13）。
        let want_rel = num(want, "rel_res");
        report.scalar(
            &format!("{tag}.rel_res.ratio"),
            solution.info.rel_res / want_rel.max(1e-300),
            1.0,
            9.0,
        );
        report.relative_with_floor(
            &format!("{tag}.c"),
            &solution.c,
            &common::nums(want, "c"),
            5e-2,
            1e-12,
        );
        report.scalar(
            &format!("{tag}.cost.rel"),
            system.cost(&solution.c, channels, taps, lam, None) / num(want, "cost") - 1.0,
            0.0,
            1e-2,
        );
        // 增益类读数对这组未收敛解最敏感：实测 lam=1e-4 时两边差 0.124 dB
        // （lam=1e-2 时 3.7e-3 dB）。同一物理量在**收敛解**上差 1.7e-11 dB
        // （见下面的 L2048_lam1e4_conv.gain_max_db），所以这 0.12 dB 是
        // "400 步还没走到一起"，不是实现差。判据取 0.5 dB 并把实测值写进来。
        report.scalar(
            &format!("{tag}.gain_max_db"),
            system.gain_max_db(&solution.c, channels, taps),
            num(want, "gain_max_db"),
            0.5,
        );
        report.scalar(
            &format!("{tag}.out_of_band_db"),
            system.resp_out_of_band_db(&solution.c, channels, taps),
            num(want, "out_of_band_db"),
            0.5,
        );
        let b = system.b(channels, taps);
        report.relative(
            &format!("{tag}.b_head"),
            &b[..64],
            &common::nums(want, "b_head"),
            tol::REL,
        );
        // M 在**这个未收敛的 c** 上求值，所以它跟着 c 一起松；
        // M 本身与原型的一致性由 probe.M（7.7e-16）单独钉住。
        let m = system.m(&solution.c, lam, channels, taps, None);
        report.relative_with_floor(
            &format!("{tag}.M_head"),
            &m[..64],
            &common::nums(want, "M_head"),
            5e-2,
            1e-12,
        );
        // 逐步相对残差：CG 与算符都是确定性的，前 20 步必须逐位一致；
        // 若这里就分歧，说明 M 或 b 与原型不同，而不是"收敛慢"。
        report.relative(
            &format!("{tag}.hist_head"),
            &solution.info.hist[..20.min(solution.info.hist.len())],
            &common::nums(want, "hist_head"),
            tol::REL,
        );
    }

    // ---- gain-cap 扫描 ----
    let want = doc.get("gain_cap").ok_or("td dump missing gain_cap")?;
    let result = solve_with_gain_cap(
        &system, channels, 2048, 12.0, None, None, 1e-8, 400, None, None,
    );
    // λ 扫描同样是 400 步未收敛的口径：每一档都热启动上一档的解，
    // 而每一档本身都不收敛（见上面 L2048 的说明）。**选中哪个 λ** 是结构性的
    // 结论（离散网格上的取值），必须完全相等；其余数字按未收敛口径松比。
    report.scalar("gain_cap.lam", result.lam, num(want, "lam"), tol::UNIT);
    report.scalar(
        "gain_cap.gain_max_db",
        result.gain_db,
        num(want, "gain_max_db"),
        1e-1,
    );
    let want_rows = want
        .get("rows")
        .and_then(|v| v.as_array())
        .map(|v| v.len())
        .unwrap_or(0);
    report.exact(
        "gain_cap.rows.len",
        result.rows.len() == want_rows,
        format!("{} vs {want_rows}", result.rows.len()),
    );
    report.relative_with_floor(
        "gain_cap.c",
        &result.c,
        &common::nums(want, "c"),
        5e-2,
        1e-12,
    );

    // ---- 操作符级探针：用**确定性** c 比较 M / b / G ----
    // 这一段回答「算子本身是否一致」；上一段的 CG 差异可能只是两个 CG 在 400 步时
    // 走到同一条慢收敛曲线上的不同点（rel_res ~1e-4），不能直接判为移植错误。
    let probe_path = std::env::args().nth(3);
    if let Some(path) = probe_path {
        let probe = common::load(&path)?;
        let l = system.channels;
        let taps = num(&probe, "L") as usize;
        let lam = num(&probe, "lam");
        let (c_re, c_im) = complex(probe.get("c").ok_or("probe missing c")?);
        // 探针的 c 是实数（虚部全 0），所以只取实部就够；
        // 这里显式断言一次，免得将来探针改成复数时静默丢虚部。
        let c_vec: Vec<f64> = c_re[..(l * taps).min(c_re.len())].to_vec();
        assert_eq!(c_vec.len(), l * taps, "探针 c 长度");
        if !c_im.is_empty() {
            assert!(
                c_im.iter().all(|v| v.abs() < 1e-12),
                "探针 c 的虚部应全为 0"
            );
        }

        let (want_m_re, _want_m_im) = complex(probe.get("M").ok_or("probe missing M")?);
        let (want_b_re, _want_b_im) = complex(probe.get("b").ok_or("probe missing b")?);
        let m = system.m(&c_vec, lam, l, taps, None);
        let b = system.b(l, taps);
        report.relative("probe.M", &m, &want_m_re, tol::REL);
        report.relative("probe.b", &b, &want_b_re, tol::REL);
        // 目标函数 J 的量级是 3.3e5，1 ULP 就是 6e-11；比较用**相对**容差。
        report.scalar(
            "probe.cost.rel",
            system.cost(&c_vec, l, taps, lam, None) / num(&probe, "cost") - 1.0,
            0.0,
            1e-12,
        );
        // G 前 8 个 bin（实部/虚部）
        let (want_g_re, want_g_im) = complex(probe.get("G_head").ok_or("probe missing G_head")?);
        let spectrum_sum = system.spectrum_sum_abs2(&c_vec, l, taps);
        report.scalar(
            "probe.G_sum_abs2",
            spectrum_sum,
            num(&probe, "G_sum_abs2"),
            tol::REL,
        );
        // 只比较前 8 个 bin 的实部/虚部：需要逐个通道展开
        let g_head = system.spectrum_head(&c_vec, l, taps, 8);
        report.relative("probe.G_head.re", &g_head.0, &want_g_re, tol::REL);
        report.relative("probe.G_head.im", &g_head.1, &want_g_im, tol::REL);
    }

    // ---- 收敛对齐比较：两边都跑到 rel_res <= 1e-11 ----
    // 这台系统条件数很差：400 步时 rel_res ~5e-5，两个实现在同一条慢收敛曲线上
    // 会落在不同点。收敛点的**解**才是这个二次型的真极值，可以严格比较。
    if let Some(path) = std::env::args().nth(4) {
        let conv = common::load(&path)?;
        let tol_conv = num(&conv, "tol");
        let max_iter = num(&conv, "max_iter") as usize;
        for (tag, lam) in [("L2048_conv", 1e-2), ("L2048_lam1e4_conv", 1e-4)] {
            let want = conv.get(tag).ok_or("conv dump missing block")?;
            let taps = num(want, "L") as usize;
            let solution = cg_solve(&system, channels, taps, lam, None, None, tol_conv, max_iter);
            let c_vec = solution.c.clone();
            report.relative(
                &format!("{tag}.c"),
                &c_vec,
                &common::nums(want, "c"),
                tol::REL,
            );
            report.scalar(
                &format!("{tag}.cost"),
                system.cost(&c_vec, channels, taps, lam, None),
                num(want, "cost"),
                1e-9,
            );
            report.scalar(
                &format!("{tag}.gain_max_db"),
                system.gain_max_db(&c_vec, channels, taps),
                num(want, "gain_max_db"),
                tol::DB,
            );
            report.scalar(
                &format!("{tag}.out_of_band_db"),
                system.resp_out_of_band_db(&c_vec, channels, taps),
                num(want, "out_of_band_db"),
                tol::DB,
            );
            // 迭代次数**不是**结构量：同一条 CG 路径在两个浮点实现上会因为末位差
            // 在不同步数越过 tol 门槛（这里 946 vs 884，约 7%）。判据表里的
            // 「结构量必须相等」指的是长度/索引/标志，不是收敛步数。
            // 真正要相等的是解本身 —— 上面已经用相对误差 1e-9 比过了。
            let want_iters = num(want, "iters");
            let got_iters = solution.info.iters as f64;
            report.scalar(
                &format!("{tag}.iters.rel"),
                got_iters / want_iters - 1.0,
                0.0,
                0.15,
            );
        }
    }

    let failed = report.finish();
    if failed == 0 {
        Ok(())
    } else {
        Err(format!("{failed} checks failed"))
    }
}
