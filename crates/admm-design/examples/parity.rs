//! admm-design 与 Python 原型 `spike_admm/solver.py` 的对拍。
//!
//! 运行：
//! ```
//! cargo run -p khaen-admm-design --offline --example parity -- <admm_ref.json>
//! ```
//!
//! 参考数据由 `tmp/_lead/parity/admm_ref.py` 用**原型代码本身**跑出来（toy 问题：
//! 11 点频轴 20..30 Hz、3 个点、2 通道、d0=5 ms、lam=1e-3、target_amp=0.05），
//! 所以这里比对的是同一份输入上的数值行为，不是重写的语义近似。

#[path = "shared/parity_common.rs"]
mod common;

use common::{complex, load, num, nums, tol, Report};
use khaen_admm_design::{admm, AdmmConfig, Problem};

/// 与 `solver.py` 的 toy 问题逐项一致：3 个点 × 2 通道 × 11 bin。
fn build_toy() -> Problem {
    let fq: Vec<f64> = (20..31).map(|v| v as f64).collect();
    let bins = fq.len();
    let points = 3usize;
    let channels = 2usize;
    let mut hc_re = vec![0.0f64; points * channels * bins];
    let mut hc_im = vec![0.0f64; points * channels * bins];
    for point in 0..points {
        for channel in 0..channels {
            let delay = 0.004 * (channel + 1) as f64 + 0.001 * point as f64;
            for (bin, &freq) in fq.iter().enumerate() {
                let amplitude = 0.05 / (channel + 1) as f64;
                let phase = -2.0 * std::f64::consts::PI * freq * delay;
                let offset = (point * channels + channel) * bins + bin;
                hc_re[offset] = amplitude * phase.cos();
                hc_im[offset] = amplitude * phase.sin();
            }
        }
    }
    Problem::new(
        points,
        channels,
        bins,
        hc_re,
        hc_im,
        fq,
        vec![0.001, 0.002, 0.003],
        5.0,
        1e-3,
        48_000.0,
        None,
        Some(0.05),
    )
    .expect("toy problem")
}

/// `b = H^H d`（带内），行优先 `l x nidx`。
fn recompute_b(problem: &Problem) -> (Vec<f64>, Vec<f64>) {
    let nidx = problem.idx.len();
    let mut re = vec![0.0f64; problem.channels * nidx];
    let mut im = vec![0.0f64; problem.channels * nidx];
    for position in 0..nidx {
        for channel in 0..problem.channels {
            let mut sr = 0.0f64;
            let mut si = 0.0f64;
            for point in 0..problem.points {
                let base = point * problem.channels * nidx;
                let (hr, hi) = (
                    problem.hb_re[base + channel * nidx + position],
                    problem.hb_im[base + channel * nidx + position],
                );
                let (dr, di) = (
                    problem.db_re[point * nidx + position],
                    problem.db_im[point * nidx + position],
                );
                sr += hr * dr + hi * di;
                si += hr * di - hi * dr;
            }
            re[channel * nidx + position] = sr;
            im[channel * nidx + position] = si;
        }
    }
    (re, im)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "admm_ref.json".to_string());
    let root = load(&path).expect("load reference");
    let mut report = Report::new();
    let problem = build_toy();

    // ---- 算子层：特征分解、beta、Dk、rho_unit ----
    let operators = root.get("operators").expect("operators");
    // 特征值/特征向量/β **不逐元素比**：eigh 的列相位是任意的，
    // 两份实现选出的相位不同，beta 与 evecs 会一起变号而 X 不变。
    // 只钉物理不变量：x_update 的输出 X（以及它退化出的闭式解 g0）。
    let (want_x_re, want_x_im) = complex(root.get("x_update").expect("x_update").get("g").unwrap());
    let l = problem.channels;
    let nidx = problem.idx.len();
    let mut c_re = vec![0.0f64; l * nidx];
    let c_im = vec![0.0f64; l * nidx];
    for channel in 0..l {
        for position in 0..nidx {
            c_re[channel * nidx + position] = 0.01 * (channel + 1) as f64;
        }
    }
    let rho = num(root.get("x_update").unwrap(), "rho");
    let (x_re, x_im) = problem.x_update(rho, Some((&c_re, &c_im)));
    report.relative("operators.x_update.re", &x_re, &want_x_re, tol::REL);
    report.relative("operators.x_update.im", &x_im, &want_x_im, tol::REL);
    report.relative(
        "operators.lamS",
        &problem.lam_s,
        &nums(operators, "lamS"),
        tol::REL,
    );
    report.relative(
        "operators.scale",
        &problem.scale,
        &nums(operators, "scale"),
        tol::REL,
    );
    // b_band = H^H d：Problem 不单独存，从公开的 hb/db 现算，顺带校验这份中间量。
    let (b_re, b_im) = recompute_b(&problem);
    let (b_want_re, b_want_im) = complex(operators.get("b_band").unwrap());
    report.relative("operators.b_band.re", &b_re, &b_want_re, tol::REL);
    report.relative("operators.b_band.im", &b_im, &b_want_im, tol::REL);
    report.scalar(
        "operators.rho_unit",
        problem.rho_unit,
        num(operators, "rho_unit"),
        tol::REL,
    );
    report.exact(
        "operators.N",
        problem.nfft == num(operators, "N") as usize,
        format!("got {} want {}", problem.nfft, num(operators, "N")),
    );
    report.exact(
        "operators.idx_len",
        problem.idx.len() == num(operators, "idx_len") as usize,
        format!("got {}", problem.idx.len()),
    );

    // ---- 闭式解：g0 ----
    let (g0_re, g0_im) = problem.g_closed_form();
    let g0_obj = problem.objective(&g0_re, &g0_im);
    let closed = root.get("closed_form_g").expect("closed_form_g");
    let want_g_re = nums(closed, "re");
    let want_g_im = nums(closed, "im");
    report.relative("closed_form.g.re", &g0_re, &want_g_re, tol::REL);
    report.relative("closed_form.g.im", &g0_im, &want_g_im, tol::REL);
    let want_obj = nums(&root, "g0_obj");
    report.relative(
        "closed_form.obj_data",
        &[g0_obj.0],
        &[want_obj[0]],
        tol::REL,
    );
    report.relative("closed_form.obj_reg", &[g0_obj.1], &[want_obj[1]], tol::REL);

    // ---- ADMM 迭代历史 ----
    for (taps, iters) in [(11usize, 20usize), (512, 20), (512, 60)] {
        let key = format!("taps{taps}_iters{iters}");
        let Some(case) = root.get(&key) else { continue };
        let result = admm(
            &problem,
            &AdmmConfig {
                taps,
                iters,
                diag_every: 1,
                ..Default::default()
            },
        );
        report.relative(
            &format!("{key}.obj"),
            &result.hist.obj,
            &nums(case, "obj"),
            tol::REL,
        );
        report.relative(
            &format!("{key}.reg"),
            &result.hist.reg,
            &nums(case, "reg"),
            tol::REL,
        );
        // 60 步后 g 主体已收敛到 1e-10，剩下的差异纯属舍入噪声；
        // 给 1e-14 绝对下限，否则 2e-16 的差会被纯相对判据放大成"失败"。
        report.relative_with_floor(
            &format!("{key}.g.re"),
            &result.g_re,
            &nums(case.get("g").unwrap(), "re"),
            tol::REL,
            1e-14,
        );
        report.relative_with_floor(
            &format!("{key}.g.im"),
            &result.g_im,
            &nums(case.get("g").unwrap(), "im"),
            tol::REL,
            1e-14,
        );
    }

    let failed = report.finish();
    std::process::exit(if failed == 0 { 0 } else { 1 });
}
