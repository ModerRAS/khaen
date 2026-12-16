//! T403 设计核 → 分频后 HF 支路：真实入口 `t403_hf::design_t403_hf` 的接线探针。
//!
//! 用 `dualrate-cal` 的合成 plant 取 `C_HP·H[p][s]`，逆 FFT 回 IR，再按 500–20k /
//! 20 ms / 4096 taps 设计；验证 6 只卫星都产出可放进 `HfSolution.fir` 的系数，
//! 并且不产生 `post_fir`。合成 plant 的数值不是房间实测结论。

use khaen_core::plan::FoldFilterMode;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{build_plan, PlanExportOptions};
use khaen_dualrate_cal::model::{DualRateConfig, LfSolution};
use khaen_dualrate_cal::sim::{synthetic_plants, SimSpec};
use khaen_dualrate_cal::t403_hf::{design_t403_hf, T403HfOptions};

#[test]
fn t403_designs_all_six_hf_branches_with_500_to_20k_20ms_spec() {
    let cfg = DualRateConfig::default();
    let (plants, _truth) = synthetic_plants(&cfg, &SimSpec::default()).expect("synthetic plants");
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let opts = T403HfOptions::default();
    let result = design_t403_hf(&plants, &cfg, &xover, &opts).expect("T403 HF design");
    assert_eq!(result.lanes.len(), plants.n_hf_speakers);
    assert_eq!(result.solution.fir.len(), plants.n_hf_speakers);
    assert_eq!(result.solution.peq.len(), plants.n_hf_speakers);
    assert_eq!(result.solution.mode, khaen_dualrate_cal::HfMode::Fir);
    assert_eq!(result.solution.phase, khaen_dualrate_cal::PhaseMode::Mixed);
    for (i, lane) in result.lanes.iter().enumerate() {
        assert_eq!(lane.speaker, i);
        assert_eq!(lane.design.coeffs.len(), 4096);
        assert_eq!(lane.design.applied_delay_samples, 960);
        assert_eq!(result.solution.fir[i], lane.design.coeffs);
        assert!(lane.design.coeffs.iter().all(|v| v.is_finite()));
        assert!(lane.design.ringing.peak_index >= 960);
        println!(
            "lane={} accepted={} passed={} maxM={:.3}dB maxP={:.3}deg predP={:.3}deg",
            i,
            lane.design.accepted,
            lane.design.passed,
            lane.design.max_mag_error_db,
            lane.design.max_phase_error_deg.unwrap_or(f64::NAN),
            lane.design.predicted.band_phase_rms_deg
        );
    }
    // 合成 plant 的支路响应较干净：6/6 应过 1 dB/5° 门；若未来设计核回归会在此暴露。
    assert!(
        result
            .lanes
            .iter()
            .all(|l| l.design.accepted && l.design.passed),
        "synthetic branch T403 should pass the default 1 dB/5 deg gate"
    );
}

#[test]
fn t403_hf_goes_into_abi_v3_hf_fold_fir_without_post_fir() {
    let cfg = DualRateConfig::default();
    let (plants, _truth) = synthetic_plants(&cfg, &SimSpec::default()).expect("synthetic plants");
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    let result =
        design_t403_hf(&plants, &cfg, &xover, &T403HfOptions::default()).expect("T403 HF design");
    let lf = LfSolution::identity(&cfg, plants.n_speakers, plants.n_inputs);
    let plan = build_plan(
        &cfg,
        &xover,
        &lf,
        &result.solution,
        &PlanExportOptions::default(),
    )
    .expect("build ABI v3 plan");
    assert!(
        plan.post_fir.is_none(),
        "T403 branch FIR must not use post_fir"
    );
    let bytes = plan.encode_checked().expect("encode plan");
    assert_eq!(
        u16::from_le_bytes([bytes[8], bytes[9]]),
        3,
        "plan ABI must stay v3"
    );
    let back = khaen_core::plan::Plan::decode(&bytes).expect("decode plan");
    assert!(back.post_fir.is_none());
    let content = back.content.as_ref().expect("content");
    assert_eq!(
        content.folds.len(),
        plants.n_speakers + plants.n_hf_speakers
    );
    for s in 0..plants.n_hf_speakers {
        let fold = &content.folds[plants.n_speakers + s];
        assert_eq!(fold.src, s as u16);
        assert_eq!(fold.dst, (plants.n_speakers + s) as u16);
        let ff = fold.filter.as_ref().expect("HF fold filter");
        assert_eq!(ff.mode, FoldFilterMode::Fir);
        assert_eq!(ff.taps.len(), 4096);
        let want = &result.solution.fir[s];
        for (t, w) in want.iter().enumerate() {
            assert_eq!(ff.taps[t], *w as f32, "lane {s} tap {t}");
        }
    }
    // 成本估计必须按实际 4096 taps 计，而不是 cfg.hf_taps=1536。
    let (_, cost) =
        khaen_dualrate_cal::export::alignment_and_cost(&cfg, &xover, &lf, &result.solution)
            .expect("alignment and cost");
    let want_hf_mac = (plants.n_hf_speakers * 4096) as f64 * cfg.fs;
    assert!((cost.hf_fir_mac_per_sec - want_hf_mac).abs() < 1e-6);
}
