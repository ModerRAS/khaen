//! T403 设计核 → 分频后 HF 支路：真实入口 `t403_hf::design_t403_hf` 的接线探针。
//!
//! 用 `dualrate-cal` 的合成 plant 取 `C_HP·H[p][s]`，逆 FFT 回 IR，再按 500–20k /
//! 20 ms / 4096 taps 设计；验证 6 只卫星都产出可放进 `HfSolution.fir` 的系数，
//! 并且不产生 `post_fir`。合成 plant 的数值不是房间实测结论。

use khaen_core::plan::FoldFilterMode;
use khaen_dualrate_cal::crossover::Crossover;
use khaen_dualrate_cal::export::{build_plan, PlanExportOptions};
use khaen_dualrate_cal::linalg::Fft;
use khaen_dualrate_cal::model::{DualRateConfig, LfSolution};
use khaen_dualrate_cal::model::{PlantSet, PositionPlant};
use khaen_dualrate_cal::sim::{synthetic_plants, SimSpec};
use khaen_dualrate_cal::t403_hf::{design_t403_hf, T403HfOptions, T403LatencyProfile};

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

#[test]
#[ignore = "real data: set KHAEN_T403_IR_DIR to analysis/ir (ch0..ch5.f32)"]
#[allow(clippy::chunks_exact_to_as_chunks)]
fn real_t403_ir_hf_branches_design_with_t403() {
    let dir = std::env::var("KHAEN_T403_IR_DIR")
        .expect("set KHAEN_T403_IR_DIR to the real analysis/ir directory");
    let cfg = DualRateConfig::default();
    let fft = Fft::new(cfg.nfft);
    let mut hs = Vec::new();
    for ch in 0..6usize {
        let path = std::path::Path::new(&dir).join(format!("ch{ch}.f32"));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        assert_eq!(bytes.len() % 4, 0);
        let samples: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let mut ir = vec![0.0f64; cfg.nfft];
        for (i, v) in samples.iter().take(cfg.nfft).enumerate() {
            ir[i] = *v as f64;
        }
        hs.push(fft.rfft(&ir));
    }
    // 第 7 只（Sub）只走 LF，不需要 HF；占位为零。
    hs.push(vec![
        khaen_dualrate_cal::linalg::Cx::new(0.0, 0.0);
        cfg.bins()
    ]);
    let plants = PlantSet {
        positions: vec![PositionPlant {
            name: "real-t403-reference".to_string(),
            weight: 1.0,
            h: hs.clone(),
        }],
        n_speakers: 7,
        n_inputs: 7,
        n_hf_speakers: 6,
        freqs: cfg.freqs(),
        fs: cfg.fs,
    };
    let xover = Crossover::lr4(cfg.fc_hz, cfg.fs);
    // 三档都跑：D-59 的低/标准/高；真实 IR 上低/标准可能过不了门，只打印不强制。
    let only_profile = std::env::var("KHAEN_T403_PROFILE").ok();
    for profile in [
        T403LatencyProfile::Low,
        T403LatencyProfile::Standard,
        T403LatencyProfile::High,
    ] {
        if let Some(want) = only_profile.as_deref() {
            if profile.label() != want {
                continue;
            }
        }
        let mut opts = T403HfOptions::for_profile(profile);
        let t403_boost = std::env::var("KHAEN_T403_BOOST_DB")
            .ok()
            .map(|v| v.parse::<f64>().expect("boost"));
        let t403_cut = std::env::var("KHAEN_T403_CUT_DB")
            .ok()
            .map(|v| v.parse::<f64>().expect("cut"));
        if let Some(v) = t403_boost {
            opts.spec.boost_db = v;
        }
        if let Some(v) = t403_cut {
            opts.spec.cut_db = v;
        }
        // 诊断旋钮：真实 IR 上试设计平滑宽度（默认 0.333 oct）；只影响本 ignored 探针。
        if let Ok(v) = std::env::var("KHAEN_T403_SMOOTH_OCT") {
            let v: f64 = v.parse().expect("smooth oct");
            opts.spec.smooth_oct = v;
            opts.spec.eval_smooth_oct = v;
        }
        let result = match design_t403_hf(&plants, &cfg, &xover, &opts) {
            Ok(result) => result,
            Err(e) => {
                // 低档在真实 IR 上会因非因果被拒（整组 fail-closed），这里如实打印。
                println!("real profile={} design_error={e:#}", profile.label());
                continue;
            }
        };
        let want_taps = profile.spec().taps;
        let freqs = cfg.freqs();
        let (_, c_hp) = xover.responses(&freqs);
        let mut passed = 0usize;
        for lane in &result.lanes {
            if lane.design.accepted && lane.design.passed {
                passed += 1;
            }
            // 未平滑实际响应：把设计出的 W_HF 乘到真实 HF 支路 C_HP·H 上，直接算
            // 500–16k 相对平直目标的幅度误差（与 demo 的 evaluate_band 口径一致）。
            let mut taps = vec![0.0f64; cfg.nfft];
            for (i, v) in lane.design.coeffs.iter().take(cfg.nfft).enumerate() {
                taps[i] = *v;
            }
            let w = fft.rfft(&taps);
            // T403 目标按 1 kHz 平滑幅度归一化；真实原始频响在 1 kHz 可能是深谷，
            // 直接按 1 kHz 电平归一化会放大误差。这里只比较 500–16k 的**形状**：
            // 先减去带内平均 dB 偏移，再算起伏 RMS/最大绝对值。
            let mut dbs = Vec::new();
            for k in 0..cfg.bins() {
                if freqs[k] < 500.0 || freqs[k] > 16_000.0 {
                    continue;
                }
                let branch = c_hp[k] * hs[lane.speaker][k];
                let out = branch * w[k];
                dbs.push(20.0 * out.norm().max(1e-12).log10());
            }
            let mean_db = dbs.iter().sum::<f64>() / dbs.len().max(1) as f64;
            let actual_m_rms = (dbs.iter().map(|d| (d - mean_db).powi(2)).sum::<f64>()
                / dbs.len().max(1) as f64)
                .sqrt();
            let max_abs = dbs
                .iter()
                .map(|d| (d - mean_db).abs())
                .fold(0.0f64, f64::max);
            println!(
                "real profile={} lane={} accepted={} passed={} maxM={:.3}dB maxP={:.3}deg predM_rms={:.3}dB predM_max={:.3}dB predP_rms={:.3}deg predP_max={:.3}deg actualM_rms={:.3}dB actualM_max={:.3}dB pre={:?}",
                profile.label(),
                lane.speaker,
                lane.design.accepted,
                lane.design.passed,
                lane.design.max_mag_error_db,
                lane.design.max_phase_error_deg.unwrap_or(f64::NAN),
                lane.design.predicted.band_mag_rms_db,
                lane.design.predicted.band_mag_max_abs_db,
                lane.design.predicted.band_phase_rms_deg,
                lane.design.predicted.band_phase_max_abs_deg,
                actual_m_rms,
                max_abs,
                lane.design.ringing.pre_db
            );
        }
        println!(
            "real profile={} passed_lanes={passed}/6 taps={want_taps}",
            profile.label()
        );
        assert_eq!(result.lanes.len(), 6);
        // 只要求真实数据能跑通并产出系数；门通过数留给报告，不在这里强制全过。
        assert!(result.solution.fir.iter().all(|f| f.len() == want_taps));
    }
}
