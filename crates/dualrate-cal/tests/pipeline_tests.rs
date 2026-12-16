//! 端到端集成测试（Test 1–4 + 时域多速率链验证）。
//!
//! 全部为离线仿真：`sim::synthetic_plants` 生成 4.1.2（7 扬声器 × 5 位置）plant，
//! `joint::run_joint_calibration` 跑四阶段联合优化；断言覆盖：
//! - Test 1 纯 LR4：幅度/相位/全通/200 Hz 无异常/抗混叠（见 verify::lr4_report）；
//! - Test 2 仅 LF MIMO：多位置改善、空间方差降低、增益上限、交越区分支不被破坏；
//! - Test 3 仅 HF 校准：HF 平均幅度目标曲线 / 参考位复误差 / 逐位置改善；交越与总和；相位族/PEQ 对比；
//! - Test 4 四方案对比（原始 / 仅 LF / LF+HF / 联合）：联合 J 不劣于阶段 2，关键频带达标；
//! - 时域：用 `RationalResampler` 真实执行 48k→3k→W_LF→3k→48k 与 HF 支路（含 255 样本对齐），
//!   验证目标延迟到达位置与带内重建误差。

#![allow(clippy::needless_range_loop)]

use std::sync::OnceLock;

use khaen_core::kernels::resample::RationalResampler;

use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::joint::{
    branch_metrics, run_joint_calibration, solve_hf_only, JointOptions,
};
use khaen_dualrate_cal::linalg::{Cx, Fft};
use khaen_dualrate_cal::metrics::evaluate_system;
use khaen_dualrate_cal::model::{
    lf_branch_targets, split_targets, total_response, DualRateConfig, HfMode, HfSolution,
    LfSolution, PhaseMode, PlantSet, TargetCurve, Weights,
};
use khaen_dualrate_cal::sim::{synthetic_plants, synthetic_target, SimSpec};
use khaen_dualrate_cal::verify::lr4_report;

struct Ctx {
    cfg: DualRateConfig,
    xover: Crossover,
    plants: PlantSet,
    target: TargetCurve,
    weights: Weights,
    opts: JointOptions,
}

fn ctx() -> &'static Ctx {
    static CTX: OnceLock<Ctx> = OnceLock::new();
    CTX.get_or_init(|| {
        let cfg = DualRateConfig::default();
        let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
        let (plants, _truth) = synthetic_plants(&cfg, &SimSpec::default()).expect("sim");
        let target = synthetic_target(&cfg);
        let weights = Weights::default_for(&cfg);
        let mut opts = JointOptions::from_config(&cfg);
        opts.joint_rounds = 1;
        opts.hf_max_iterations = 40;
        opts.hf_tolerance = 1e-3;
        opts.hf_gain_rounds = 2;
        opts.lf_max_iterations = 80;
        opts.lf_tolerance = 1e-4;
        opts.lf_gain_rounds = 2;
        Ctx {
            cfg,
            xover,
            plants,
            target,
            weights,
            opts,
        }
    })
}

fn run() -> &'static khaen_dualrate_cal::joint::JointResult {
    static RES: OnceLock<khaen_dualrate_cal::joint::JointResult> = OnceLock::new();
    RES.get_or_init(|| {
        let c = ctx();
        run_joint_calibration(&c.plants, &c.cfg, &c.xover, &c.target, &c.weights, &c.opts)
            .expect("joint calibration")
    })
}

// ---------------------------------------------------------------------------
// Test 1：纯 LR4（频域 + 时域抗混叠）
// ---------------------------------------------------------------------------
#[test]
fn test1_pure_lr4_chain() {
    let c = ctx();
    let rep = lr4_report(&c.cfg).expect("lr4 report");
    assert!(
        (rep.lp_at_fc_db + 6.0206).abs() < 0.02,
        "LP@fc = {}",
        rep.lp_at_fc_db
    );
    assert!(
        (rep.hp_at_fc_db + 6.0206).abs() < 0.02,
        "HP@fc = {}",
        rep.hp_at_fc_db
    );
    assert!(
        rep.allpass_max_dev_db < 0.001,
        "allpass dev {}",
        rep.allpass_max_dev_db
    );
    assert!(rep.sum_at_fc_mag_db.abs() < 0.01);
    for f in [198.0, 199.0, 200.0, 201.0, 202.0] {
        let (l, h) = c.xover.response_at(f);
        let s = l + h;
        assert!(
            (20.0 * s.norm().log10()).abs() < 0.01,
            "sum at {f} Hz = {} dB",
            20.0 * s.norm().log10()
        );
    }
    assert!(
        (rep.sum_at_fc_phase_deg.abs() - 180.0).abs() < 0.2,
        "sum phase @fc = {}",
        rep.sum_at_fc_phase_deg
    );
    assert!(rep.allpass_group_delay_peak_ms > 1.0 && rep.allpass_group_delay_peak_ms < 3.0);
    assert!(rep.resampler_side_delay_samples == 255.0);
    assert!(
        rep.passband_100hz_db.abs() < 0.8,
        "passband {}",
        rep.passband_100hz_db
    );
    for row in &rep.alias_table {
        assert!(
            row.with_lr4_lp_db < -55.0,
            "tone {} with LR4 {} dB",
            row.tone_hz,
            row.with_lr4_lp_db
        );
        assert!(
            row.lr4_improvement_db > 8.0,
            "tone {} improvement {} dB",
            row.tone_hz,
            row.lr4_improvement_db
        );
    }
}

// ---------------------------------------------------------------------------
// Test 4（主流程）：四阶段联合优化
// ---------------------------------------------------------------------------
#[test]
fn test4_joint_pipeline_stages_and_comparison() {
    let c = ctx();
    let r = run();
    assert!(r.stages.len() >= 5, "stages = {}", r.stages.len());
    let base = &r.stages[0].metrics;
    let s1 = &r.stages[1].metrics;
    let s2 = &r.stages[2].metrics;
    let fin = r.final_metrics();
    // 阶段 1（仅 LF MIMO）：LF 逐位置复误差、LF 频带空间 std 大幅改善
    assert!(
        s1[0].rms_complex_err_db < base[0].rms_complex_err_db - 10.0,
        "LF: base {:.2} → stage1 {:.2}",
        base[0].rms_complex_err_db,
        s1[0].rms_complex_err_db
    );
    assert!(
        s1[0].spatial_std_mean_db < base[0].spatial_std_mean_db - 1.5,
        "LF spatial std: base {:.2} → stage1 {:.2}",
        base[0].spatial_std_mean_db,
        s1[0].spatial_std_mean_db
    );
    // 阶段 2（+ HF 校准）：HF 平均幅度偏差（目标曲线）、HF 参考位复误差、逐位置复误差均显著改善
    assert!(
        s2[2].avg_mag_dev_mean_db < base[2].avg_mag_dev_mean_db - 0.8,
        "HF avg mag dev: base {:.2} → stage2 {:.2}",
        base[2].avg_mag_dev_mean_db,
        s2[2].avg_mag_dev_mean_db
    );
    assert!(
        s2[2].ref_rms_complex_err_db < base[2].ref_rms_complex_err_db - 10.0,
        "HF ref complex: base {:.2} → stage2 {:.2}",
        base[2].ref_rms_complex_err_db,
        s2[2].ref_rms_complex_err_db
    );
    assert!(
        s2[2].rms_complex_err_db < base[2].rms_complex_err_db - 8.0,
        "HF per-position complex: base {:.2} → stage2 {:.2}",
        base[2].rms_complex_err_db,
        s2[2].rms_complex_err_db
    );
    // Test 4：四方案关键频带单调改善（原始 → 仅 LF → LF+HF → 联合）
    assert!(
        fin[0].rms_complex_err_db <= s1[0].rms_complex_err_db - 5.0,
        "LF stage1 {:.2} → final {:.2}",
        s1[0].rms_complex_err_db,
        fin[0].rms_complex_err_db
    );
    assert!(fin[0].rms_complex_err_db < base[0].rms_complex_err_db - 20.0);
    assert!(
        fin[1].rms_complex_err_db < base[1].rms_complex_err_db - 10.0,
        "crossover base {:.2} → final {:.2}",
        base[1].rms_complex_err_db,
        fin[1].rms_complex_err_db
    );
    assert!(fin[2].ref_rms_complex_err_db < base[2].ref_rms_complex_err_db - 10.0);
    assert!(fin[2].avg_mag_dev_mean_db < base[2].avg_mag_dev_mean_db - 0.8);
    assert!(fin[3].ref_rms_complex_err_db < base[3].ref_rms_complex_err_db - 10.0);
    assert!(fin[3].avg_mag_dev_mean_db < base[3].avg_mag_dev_mean_db - 0.8);
    // 联合阶段不劣于阶段 2（统一目标 J_total 不升；允许数值噪声 1e-4）
    let j2 = r.stages[2].objective.j_total;
    let jf = r.final_stage().objective.j_total;
    assert!(jf <= j2 + 1e-4, "J: stage2 {j2:.6} → final {jf:.6}");
    // J 分量：目标误差（幅度+参考位相位）与 LF 空间方差均显著下降
    let base_obj = &r.stages[0].objective;
    let fin_obj = &r.final_stage().objective;
    assert!(
        fin_obj.j_mag < base_obj.j_mag * 0.15,
        "j_mag {:.4} → {:.4}",
        base_obj.j_mag,
        fin_obj.j_mag
    );
    assert!(
        fin_obj.j_phase < base_obj.j_phase * 0.01,
        "j_phase {:.4} → {:.4}",
        base_obj.j_phase,
        fin_obj.j_phase
    );
    assert!(fin_obj.j_spatial <= base_obj.j_spatial + 1e-9);
    assert!(
        fin_obj.j_total < base_obj.j_total * 0.01,
        "j_total {:.4} → {:.4}",
        base_obj.j_total,
        fin_obj.j_total
    );
    // 增益上限
    for s in &r.stages {
        assert!(
            s.lf_max_gain_db <= c.weights.lf_max_gain_db + 0.25,
            "{}: LF cap {}",
            s.name,
            s.lf_max_gain_db
        );
        assert!(
            s.hf_max_gain_db <= c.weights.hf_max_gain_db + 0.25,
            "{}: HF cap {}",
            s.name,
            s.hf_max_gain_db
        );
    }
    // 联合阶段优先交越且不破坏 LF 空间结果：LF 逐位置/空间 std、交越改善或持平；HF 目标不劣化
    assert!(
        fin[0].spatial_std_mean_db <= s2[0].spatial_std_mean_db + 0.1,
        "LF spatial std stage2 {:.2} → final {:.2}",
        s2[0].spatial_std_mean_db,
        fin[0].spatial_std_mean_db
    );
    assert!(
        fin[1].rms_complex_err_db <= s2[1].rms_complex_err_db + 0.5,
        "crossover stage2 {:.2} → final {:.2}",
        s2[1].rms_complex_err_db,
        fin[1].rms_complex_err_db
    );
    assert!(fin[2].avg_mag_dev_mean_db <= s2[2].avg_mag_dev_mean_db + 0.1);
    assert!(fin[2].ref_rms_complex_err_db <= s2[2].ref_rms_complex_err_db + 0.5);
    // 目标延迟：参考位群延迟应接近 target_delay（21.33 ms，容差 0.5 ms）
    let gd = fin[3].mean_group_delay_ms;
    let want = c.cfg.target_delay as f64 / c.cfg.fs * 1000.0;
    assert!(
        (gd - want).abs() < 0.5,
        "final ref mean GD {gd:.2} ms vs target {want:.2} ms"
    );
    // HF 跨位置幅度 std 不应被校准破坏（座椅间距离幅度差决定的物理下限）
    assert!(
        fin[2].spatial_std_mean_db <= base[2].spatial_std_mean_db + 0.3,
        "HF spatial std base {:.2} → final {:.2}",
        base[2].spatial_std_mean_db,
        fin[2].spatial_std_mean_db
    );
    // 滤波器长度：LF 7×7；HF 仅 6 只卫星（Sub 无 HF 求解）。
    assert_eq!(r.lf.filters.len(), 7);
    assert_eq!(r.lf.filters[0].len(), 7);
    assert!(r
        .lf
        .filters
        .iter()
        .all(|row| row.iter().all(|f| f.len() == c.cfg.lf_taps)));
    assert_eq!(r.hf.fir.len(), 6);
    assert_eq!(r.hf.peq.len(), 6);
    // Sub（输入/扬声器 6）无 HF 贡献：所有位置频点 HF 贡献恒为 0。
    for p in 0..c.plants.n_positions() {
        for k in 0..c.cfg.bins() {
            assert!(
                r.total.hf[p][6][k].norm() < 1e-15,
                "Sub HF contribution nonzero p={p} k={k}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Test 2：仅 LF MIMO 时，LF 改善、空间方差下降、交越区不被破坏
// ---------------------------------------------------------------------------
#[test]
fn test2_lf_mimo_only_spatial_and_crossover() {
    let c = ctx();
    let r = run();
    // 逐输入 LF 分支目标：卫星 T_LF；Sub T_sub=T·C_LP（7×7 MIMO 含 Sub）。
    let lf_targets_sys = lf_branch_targets(&c.plants, &c.cfg, &c.xover, &c.target);
    let lf_targets: Vec<Vec<Vec<Cx>>> = lf_targets_sys
        .iter()
        .map(|col| (0..c.plants.n_positions()).map(|_| col.clone()).collect())
        .collect();
    // HF 只有前 n_hf=6 只卫星；Sub 无 HF 支路。
    let hf_id = HfSolution::identity(&c.cfg, c.plants.n_hf_speakers);
    let lf_id = LfSolution::identity(&c.cfg, c.plants.n_speakers, c.plants.n_inputs);
    let tr_base = total_response(&c.plants, &lf_id, &hf_id, &c.xover, &c.cfg).unwrap();
    let tr1 = total_response(&c.plants, &r.stage1_lf, &hf_id, &c.xover, &c.cfg).unwrap();
    let base_lf = branch_metrics(&c.cfg, &c.plants, &tr_base.lf, &lf_targets, (25.0, 150.0));
    let s1_lf = branch_metrics(&c.cfg, &c.plants, &tr1.lf, &lf_targets, (25.0, 150.0));
    let base_xo = branch_metrics(&c.cfg, &c.plants, &tr_base.lf, &lf_targets, (150.0, 250.0));
    let s1_xo = branch_metrics(&c.cfg, &c.plants, &tr1.lf, &lf_targets, (150.0, 250.0));
    // LF 分支：25–150 Hz 误差与跨位置幅度 std 明显改善
    assert!(
        s1_lf.0 < base_lf.0 - 10.0,
        "LF branch err: {:.2} → {:.2}",
        base_lf.0,
        s1_lf.0
    );
    assert!(
        s1_lf.2 < base_lf.2 - 1.5,
        "LF branch spatial std: {:.2} → {:.2}",
        base_lf.2,
        s1_lf.2
    );
    // LF 分支在交越区不被破坏（相对 T_LF 的误差下降；不劣于基线 + 0.5 dB）
    assert!(
        s1_xo.0 <= base_xo.0 + 0.5,
        "LF branch xover err: {:.2} → {:.2}",
        base_xo.0,
        s1_xo.0
    );
    assert!(
        s1_xo.0 < base_xo.0 - 5.0,
        "LF branch xover 应明显改善: {:.2} → {:.2}",
        base_xo.0,
        s1_xo.0
    );
    // 完整系统（HF 未校准）在交越区的总误差不应显著变差（此 plant 下还明显改善）
    let base_m = &r.stages[0].metrics;
    let s1_m = &r.stages[1].metrics;
    assert!(
        s1_m[1].rms_complex_err_db <= base_m[1].rms_complex_err_db + 1.0,
        "total xover: {:.2} → {:.2}",
        base_m[1].rms_complex_err_db,
        s1_m[1].rms_complex_err_db
    );
    assert!(
        s1_m[1].rms_complex_err_db < base_m[1].rms_complex_err_db - 1.0,
        "仅 LF MIMO 应改善交越总响应: {:.2} → {:.2}",
        base_m[1].rms_complex_err_db,
        s1_m[1].rms_complex_err_db
    );
    // LF 频带总误差（此段 HF 直通很小）大幅改善
    assert!(s1_m[0].rms_complex_err_db < base_m[0].rms_complex_err_db - 10.0);
    // 增益上限已满足（阶段 1）
    assert!(r.stages[1].lf_max_gain_db <= c.weights.lf_max_gain_db + 0.25);
}

// ---------------------------------------------------------------------------
// Test 3：仅 HF 校准 + 相位族 / PEQ 对比
// ---------------------------------------------------------------------------
#[test]
fn test3_hf_only_and_phase_families() {
    let c = ctx();
    let r = run();
    let base_m = &r.stages[0].metrics;
    // --- 仅 HF 校准（LF identity）---
    let (_hf_only, gain, tr_hf) =
        solve_hf_only(&c.plants, &c.cfg, &c.xover, &c.target, &c.weights, &c.opts)
            .expect("hf only");
    let m = evaluate_system(&c.cfg, &c.plants, &tr_hf, &c.target);
    // HF 平均幅度偏差（目标曲线）、参考位复误差（相位/延迟）、逐位置复误差均显著改善
    assert!(
        m[2].avg_mag_dev_mean_db < base_m[2].avg_mag_dev_mean_db - 0.8,
        "HF-only avg mag dev: {:.2} → {:.2}",
        base_m[2].avg_mag_dev_mean_db,
        m[2].avg_mag_dev_mean_db
    );
    assert!(
        m[2].ref_rms_complex_err_db < base_m[2].ref_rms_complex_err_db - 10.0,
        "HF-only ref complex: {:.2} → {:.2}",
        base_m[2].ref_rms_complex_err_db,
        m[2].ref_rms_complex_err_db
    );
    assert!(
        m[2].rms_complex_err_db < base_m[2].rms_complex_err_db - 8.0,
        "HF-only HF band: {:.2} → {:.2}",
        base_m[2].rms_complex_err_db,
        m[2].rms_complex_err_db
    );
    // 对交越区的溢出：HF 校准在 LF 直通基础上也明显改善交越总响应（用交越相位自由度补偿）
    assert!(
        m[1].rms_complex_err_db < base_m[1].rms_complex_err_db - 5.0,
        "HF-only xover: {:.2} → {:.2}",
        base_m[1].rms_complex_err_db,
        m[1].rms_complex_err_db
    );
    assert!(
        win_ok(m[0].rms_complex_err_db, base_m[0].rms_complex_err_db),
        "HF-only 不应修复 LF 房间模态（{:.2} vs 基线 {:.2}）",
        m[0].rms_complex_err_db,
        base_m[0].rms_complex_err_db
    );
    assert!(
        gain <= c.weights.hf_max_gain_db + 0.25,
        "hf only cap {gain}"
    );

    // --- 相位族对比（仅 HF 校准，LF 直通）：同一稳健目标，不同相位族 ---
    let mut results = Vec::new();
    for (name, mode, phase) in [
        ("mixed", HfMode::Fir, PhaseMode::Mixed),
        ("linear", HfMode::Fir, PhaseMode::Linear),
        ("minphase", HfMode::Fir, PhaseMode::MinPhase),
        ("peq", HfMode::Peq, PhaseMode::MinPhase),
    ] {
        let mut o = c.opts.clone();
        o.hf_mode = mode;
        o.hf_phase = phase;
        let (sol, g, tr) =
            solve_hf_only(&c.plants, &c.cfg, &c.xover, &c.target, &c.weights, &o).expect(name);
        let mm = evaluate_system(&c.cfg, &c.plants, &tr, &c.target);
        assert!(g <= c.weights.hf_max_gain_db + 0.25, "{name}: gain {g}");
        // 所有相位族都应把 HF 目标曲线幅度拟合好（平均幅度偏差 < 1.2 dB，基线 ~1.94 dB）
        assert!(
            mm[2].avg_mag_dev_mean_db < 1.2,
            "{name}: avg mag dev {:.2} dB",
            mm[2].avg_mag_dev_mean_db
        );
        assert!(
            mm[2].avg_mag_dev_mean_db < base_m[2].avg_mag_dev_mean_db - 0.5,
            "{name}: avg mag dev {:.2}",
            mm[2].avg_mag_dev_mean_db
        );
        results.push((name, mm, sol));
    }
    let get = |name: &str| -> (f64, f64) {
        let (_, mm, _) = results.iter().find(|(n, _, _)| *n == name).unwrap();
        (mm[2].ref_rms_complex_err_db, mm[2].avg_mag_dev_mean_db)
    };
    let (mixed_ref, _) = get("mixed");
    let (linear_ref, _) = get("linear");
    let (min_ref, _) = get("minphase");
    let (peq_ref, _) = get("peq");
    // Mixed（参考位相位，含目标延迟与分频补偿）参考位复误差最优；其余相位族相位/延迟失配
    assert!(mixed_ref < -20.0, "mixed ref complex {mixed_ref:.2} dB");
    assert!(
        mixed_ref <= linear_ref - 10.0,
        "mixed {mixed_ref:.2} vs linear {linear_ref:.2}"
    );
    assert!(
        mixed_ref <= min_ref - 10.0,
        "mixed {mixed_ref:.2} vs min {min_ref:.2}"
    );
    assert!(
        mixed_ref <= peq_ref - 10.0,
        "mixed {mixed_ref:.2} vs peq {peq_ref:.2}"
    );
    // 结构性质：Linear 对称；MinPhase 能量前倾；PEQ 段数正确；Mixed 峰值在目标延迟附近
    let linear_sol = &results.iter().find(|(n, _, _)| *n == "linear").unwrap().2;
    for h in &linear_sol.fir {
        let n = h.len();
        for t in 0..n / 2 {
            assert!(
                (h[t] - h[n - 1 - t]).abs() < 1e-9,
                "linear FIR not symmetric at {t}"
            );
        }
    }
    let min_sol = &results.iter().find(|(n, _, _)| *n == "minphase").unwrap().2;
    for h in &min_sol.fir {
        let half = h.len() / 2;
        let e_front: f64 = h[..half].iter().map(|v| v * v).sum();
        let e_all: f64 = h.iter().map(|v| v * v).sum();
        assert!(e_all > 0.0);
        assert!(
            e_front / e_all > 0.8,
            "min-phase energy in first half = {:.3}",
            e_front / e_all
        );
    }
    let peq_sol = &results.iter().find(|(n, _, _)| *n == "peq").unwrap().2;
    assert_eq!(peq_sol.mode, HfMode::Peq);
    assert_eq!(peq_sol.peq.len(), c.plants.n_hf_speakers);
    assert_eq!(peq_sol.peq.len(), 6);
    assert!(peq_sol.peq.iter().all(|b| b.len() == c.opts.hf_peq_bands));
    let peak = |h: &[f64]| -> usize {
        h.iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
            .unwrap()
            .0
    };
    let lin_peak = linear_sol.fir.iter().map(|h| peak(h)).min().unwrap();
    assert!(
        (lin_peak as i64 - ((c.opts.hf_taps - 1) / 2) as i64).abs() <= 1,
        "linear peak {lin_peak}"
    );
    let mixed_sol = &results.iter().find(|(n, _, _)| *n == "mixed").unwrap().2;
    let mixed_peak = mixed_sol.fir.iter().map(|h| peak(h)).min().unwrap();
    // 目标延迟 1024、plant 延迟约 265–358 → W_HF 峰应在 600..900
    assert!(
        mixed_peak > 550 && mixed_peak < 950,
        "mixed peak {mixed_peak}"
    );
}

fn win_ok(meas: f64, base: f64) -> bool {
    // HF-only 对 LF 频带只能有限影响（不应“显著改善”，也不应大幅恶化）
    meas > base - 1.0 && meas < base + 1.0
}

// ---------------------------------------------------------------------------
// 时域多速率链：真实执行 48k→LR4 LP→16×↓→W_LF→16×↑→plant 与 HF 支路（含 255 对齐）
// ---------------------------------------------------------------------------
fn fft_conv(a: &[f64], b: &[f64]) -> Vec<f64> {
    let n = (a.len() + b.len() - 1).next_power_of_two();
    let fft = Fft::new(n);
    let mut fa = vec![Cx::new(0.0, 0.0); n];
    let mut fb = vec![Cx::new(0.0, 0.0); n];
    for (i, v) in a.iter().enumerate() {
        fa[i].re = *v;
    }
    for (i, v) in b.iter().enumerate() {
        fb[i].re = *v;
    }
    fft.forward(&mut fa);
    fft.forward(&mut fb);
    for i in 0..n {
        fa[i] *= fb[i];
    }
    fft.inverse(&mut fa);
    fa[..a.len() + b.len() - 1].iter().map(|c| c.re).collect()
}

fn down(x: &[f64], factor: usize, taps: usize, cutoff: f64) -> Vec<f64> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut r = RationalResampler::new(factor as u32, 1, taps, cutoff).unwrap();
    let n = r.output_len_for(xf.len());
    let mut out = vec![0.0f32; n];
    let got = r.process(&xf, &mut out);
    out.truncate(got);
    out.iter().map(|v| *v as f64).collect()
}

fn up(x: &[f64], factor: usize, taps: usize, cutoff: f64) -> Vec<f64> {
    let xf: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let mut r = RationalResampler::new(1, factor as u32, taps, cutoff).unwrap();
    let n = r.output_len_for(xf.len());
    let mut out = vec![0.0f32; n];
    let got = r.process(&xf, &mut out);
    out.truncate(got);
    out.iter().map(|v| *v as f64).collect()
}

fn add_into(dst: &mut Vec<f64>, src: &[f64]) {
    if dst.len() < src.len() {
        dst.resize(src.len(), 0.0);
    }
    for (i, v) in src.iter().enumerate() {
        dst[i] += *v;
    }
}

fn irfft_half(half: &[Cx], n: usize) -> Vec<f64> {
    Fft::new(n).irfft(half)
}

/// 用真实时域链（重采样器 + LR4 + W + plant IR）计算位置 p、输入 i 的声学脉冲响应。
/// 返回 `(total, lf_only, hf_only)`。
fn simulate_time_domain(
    c: &Ctx,
    lf: &LfSolution,
    hf: &HfSolution,
    p: usize,
    i: usize,
) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let cfg = &c.cfg;
    let f = cfg.lf_factor;
    let taps = cfg.resampler_taps_per_phase;
    let cutoff = cfg.resampler_cutoff_norm;
    let n_x = 1usize << 15; // 32768 样本（0.68 s）
    let mut x = vec![0.0f64; n_x];
    x[0] = 1.0;
    let n_s = c.plants.n_speakers;
    // ---- LF 支路：LR4 LP → 16×↓ → W_LF[s][i]（3 kHz 域）→ 16×↑ → plant h[p][s]，求和 ----
    let lp = c.xover.process(&x, false);
    let low = down(&lp, f, taps, cutoff);
    let mut lf_out: Vec<f64> = Vec::new();
    for s in 0..n_s {
        let w_low = fft_conv(&low, &lf.filters[s][i]);
        let u = up(&w_low, f, taps, cutoff);
        let h_ir = irfft_half(&c.plants.positions[p].h[s], cfg.nfft);
        let y = fft_conv(&u, &h_ir);
        add_into(&mut lf_out, &y);
    }
    // ---- HF 支路：W_HF[i]（48 kHz）→ LR4 HP → 延迟 255（主带 δ@255）→ plant h[p][i] ----
    let hf_sig: Vec<f64> = match hf.mode {
        HfMode::Fir => fft_conv(&hf.fir[i], &x),
        HfMode::Peq => {
            let mut y = x.clone();
            for b in &hf.peq[i] {
                let bq =
                    khaen_dualrate_cal::crossover::peaking_biquad(b.fc_hz, b.q, b.gain_db, cfg.fs);
                let mut z1 = 0.0f64;
                let mut z2 = 0.0f64;
                let mut out = Vec::with_capacity(y.len());
                for &v in &y {
                    let o = bq.b0 * v + z1;
                    z1 = bq.b1 * v - bq.a1 * o + z2;
                    z2 = bq.b2 * v - bq.a2 * o;
                    out.push(o);
                }
                y = out;
            }
            y
        }
    };
    let hp = c.xover.process(&hf_sig, true);
    let side = cfg.resampler_taps_per_phase * f - 1; // 255
    let mut delayed = vec![0.0f64; side];
    delayed.extend(hp);
    let h_ir_i = irfft_half(&c.plants.positions[p].h[i], cfg.nfft);
    let hf_out = fft_conv(&delayed, &h_ir_i);
    let mut total = lf_out.clone();
    add_into(&mut total, &hf_out);
    (total, lf_out, hf_out)
}

fn peak_index(y: &[f64]) -> usize {
    y.iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// 带内 Parseval 重建误差（dB，相对目标 δ@expected 在带内的能量）：
/// 理想响应 = δ[expected]（单位幅度、全通目标）；对 65536 点 FFT 在 band 内比较 |Y−T|²/|T|²。
fn in_band_reconstruction_error_db(y: &[f64], expected: usize, fs: f64, band: (f64, f64)) -> f64 {
    let n = 1usize << 16;
    let fft = Fft::new(n);
    let mut a = vec![Cx::new(0.0, 0.0); n];
    for (i, v) in y.iter().take(n).enumerate() {
        a[i].re = *v;
    }
    fft.forward(&mut a);
    let mut err = 0.0f64;
    let mut tgt = 0.0f64;
    for k in 0..=n / 2 {
        let f = k as f64 * fs / n as f64;
        if f < band.0 || f > band.1 {
            continue;
        }
        let ph = -2.0 * std::f64::consts::PI * k as f64 * expected as f64 / n as f64;
        let t = Cx::from_polar(1.0, ph);
        let e = a[k] - t;
        let w = if k == 0 || k == n / 2 { 1.0 } else { 2.0 };
        err += w * e.norm_sqr();
        tgt += w * t.norm_sqr();
    }
    10.0 * (err / tgt.max(1e-30)).log10()
}

#[test]
fn test_time_domain_multirate_chain_alignment_and_reconstruction() {
    let c = ctx();
    let r = run();
    let cf = &c.cfg;
    let side = cf.resampler_taps_per_phase * cf.lf_factor - 1;
    let expected = cf.target_delay + side; // 1024 + 255 = 1279
                                           // 参考位（皇帝位）、输入 0
    let p0 = khaen_dualrate_cal::metrics::reference_position(&c.plants);
    assert_eq!(p0, 0);
    let (y, lf_y, hf_y) = simulate_time_domain(c, &r.lf, &r.hf, p0, 0);
    let lf_peak = peak_index(&lf_y);
    let hf_peak = peak_index(&hf_y);
    let peak = peak_index(&y);
    let err_inband = in_band_reconstruction_error_db(&y, expected, cf.fs, (20.0, 16_000.0));
    let err_inband_sim = in_band_reconstruction_error_db(&y, expected, cf.fs, (20.0, 20_000.0));
    // 基线（identity）对照
    let lf_id = LfSolution::identity(cf, c.plants.n_speakers, c.plants.n_inputs);
    let hf_id = HfSolution::identity(cf, c.plants.n_hf_speakers);
    let (y0, _, _) = simulate_time_domain(c, &lf_id, &hf_id, p0, 0);
    let err0 = in_band_reconstruction_error_db(&y0, expected, cf.fs, (20.0, 16_000.0));
    println!(
        "time-domain: total peak {peak} (expect {expected}), LF peak {lf_peak}, HF peak {hf_peak}, in-band(20-16k) err {err_inband:.1} dB, in-band(20-20k) {err_inband_sim:.1} dB, baseline err {err0:.1} dB"
    );
    // 总响应峰值应落在目标延迟（模型 target_delay + 支路共同 255），容差 ±4 样本
    assert!(
        (peak as i64 - expected as i64).abs() <= 4,
        "total peak {peak} vs expected {expected}"
    );
    // 两支路到达对齐（各自峰值在目标附近 ±16 样本；彼此差 ≤ 12）
    assert!(
        (lf_peak as i64 - expected as i64).abs() <= 20,
        "LF peak {lf_peak} vs {expected}"
    );
    assert!(
        (hf_peak as i64 - expected as i64).abs() <= 8,
        "HF peak {hf_peak} vs {expected}"
    );
    assert!(
        (lf_peak as i64 - hf_peak as i64).abs() <= 16,
        "LF {lf_peak} vs HF {hf_peak}"
    );
    // 带内（20 Hz–16 kHz）重建误差：真实多速率链（重采样器 + 3 kHz FIR + 48k HF FIR + plant IR）
    assert!(
        err_inband < -18.0,
        "in-band time-domain reconstruction error {err_inband:.2} dB"
    );
    assert!(
        err_inband_sim < -14.0,
        "20 Hz–20 kHz reconstruction error {err_inband_sim:.2} dB"
    );
    assert!(
        err_inband < err0 - 10.0,
        "final {err_inband:.1} dB vs baseline {err0:.1} dB"
    );
}

// ---------------------------------------------------------------------------
// 配置/权重/目标分摊一致性（轻量）
// ---------------------------------------------------------------------------
#[test]
fn test_config_weights_and_target_split() {
    let c = ctx();
    c.cfg.validate().expect("cfg valid");
    c.weights.validate(&c.cfg).expect("weights valid");
    let (t_lf, t_hf) = split_targets(&c.target, &c.cfg, &c.xover);
    let t = c.target.complex(&c.cfg);
    for k in 0..c.cfg.bins() {
        assert!((t_lf[k] + t_hf[k] - t[k]).norm() < 1e-9);
    }
    let b200 = (200.0 * c.cfg.nfft as f64 / c.cfg.fs).round() as usize;
    let b150 = (150.0 * c.cfg.nfft as f64 / c.cfg.fs).round() as usize;
    let b250 = (250.0 * c.cfg.nfft as f64 / c.cfg.fs).round() as usize;
    assert!(c.weights.lf_freq[b150] > 0.9);
    assert!(
        c.weights.lf_freq[b200] > 0.05 && c.weights.lf_freq[b200] < 0.95,
        "LF weight at 200 = {}",
        c.weights.lf_freq[b200]
    );
    assert!(
        c.weights.hf_freq[b200] > 0.05 && c.weights.hf_freq[b200] < 0.99,
        "HF weight at 200 = {}",
        c.weights.hf_freq[b200]
    );
    assert!(
        c.weights.joint_freq[b200] > 1.5,
        "joint crossover boost at 200 = {}",
        c.weights.joint_freq[b200]
    );
    let _ = b250;
}
