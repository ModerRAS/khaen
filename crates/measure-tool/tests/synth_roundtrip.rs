//! 端到端：合成真值 -> 生产分析路径 -> 回收 H 并与真值比对。
//!
//! 这是本 crate 在没有设备时最接近"真测"的验证：走的是同一条 run() 循环、同一份门禁判定、
//! 同一份 H 组装与流偏移估计，只有出声道换成 SynthEmitter（写假采集，不发声）。
//! Python 版对应 dryrun_synth（run_p5.py 行 934-1091）。
//!
//! 判据（比 Python 宽松处只有"没有噪声量级要求"，见下）：
//! - 12 组全部过门禁；
//! - 峰位与注入的到达时刻一致（+-2 样本）；
//! - 20-200 Hz 相对幅度误差中位数 < 5e-2（Python 用的是同一口径）；
//! - 注入的采集流偏移能估回来（motu 相对 umik 约 -173 样本）；
//! - 产物齐全（H_measured.bin 尺寸、meta schema、failures 为空）。

use std::path::{Path, PathBuf};

use khaen_measure::emit::Emitter;
use khaen_measure::json::Json;
use khaen_measure::log::Log;
use khaen_measure::plan::{Plan, PlanOptions};
use khaen_measure::run::{self, RunConfig};
use khaen_measure::sweep::SweepSpec;
use khaen_measure::synth::{SynthConfig, SynthEmitter, SynthTruth};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "khaen-measure-e2e-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// 2 只喇叭 x 5 个测点 x 3 只麦、默认两次摆位（12 组）。
fn test_plan() -> Plan {
    let config =
        Json::parse(r#"{"speakers": [{"name": "ch0", "ch": 0}, {"name": "ch2", "ch": 2}]}"#)
            .expect("json");
    Plan::build(&PlanOptions {
        config: Some(config),
        ..PlanOptions::default()
    })
    .expect("plan")
}

fn sweep() -> SweepSpec {
    SweepSpec {
        f1: 20.0,
        f2: 8_000.0,
        seconds: 0.2,
        fade_s: 0.005,
        amp_db: -24.0,
    }
}

fn run_config(outdir: &Path) -> RunConfig {
    RunConfig {
        outdir: outdir.to_path_buf(),
        sweep: sweep(),
        // lead 必须大于噪声窗（max(0.2, lead*0.8)），否则"噪声"窗里就是扫频本身
        lead_s: 0.3,
        tail_s: 0.05,
        // 测试里不真的等 2 s 静音间隔；间隔逻辑在 run::GapKeeper 另有实现（真测用 2 s）
        min_gap_s: 0.0,
        max_burst_s: 10.0,
        nfft: 32_768,
        f_max_hz: 500.0,
        keep_raw: false,
        // 唤醒阶段单独测（wakeup 单测 + dry-run 端到端）；这一轮只验 H 往返，
        // 开着它会让「发声次数/可听时长」的断言多出 8 s 前奏，与本测试目的无关。
        wakeup: khaen_measure::wakeup::WakeupConfig {
            enabled: false,
            ..khaen_measure::wakeup::WakeupConfig::default()
        },
    }
}

#[test]
fn synth_roundtrip_recovers_the_known_response() {
    let outdir = temp_dir("ok");
    let plan = test_plan();
    let config = run_config(&outdir);
    let mut emitter = SynthEmitter::new(
        &plan,
        &config.sweep,
        SynthConfig {
            lead_s: config.lead_s,
            tail_s: config.tail_s,
            noise_sigma: 1e-6,
            ..SynthConfig::default()
        },
    );
    let truth: SynthTruth = emitter.truth().clone();
    let mut log = Log::memory();
    let measurement = run::run(&plan, &config, &mut emitter, &mut log).expect("run");

    // 1) 组数与门禁
    assert_eq!(measurement.groups.len(), 12, "2 setup x 2 喇叭 x 3 麦");
    assert_eq!(
        measurement.passed_groups(),
        12,
        "全部门禁都应通过:\n{}",
        {
            let failed: Vec<String> = measurement
                .failed_groups()
                .iter()
                .map(|group| {
                    format!(
                        "{}@{} {}: {:?}",
                        group.mic, group.position, group.speaker, group.reasons
                    )
                })
                .collect();
            failed.join("\n")
        }
    );
    assert_eq!(measurement.bursts, 4, "2 setup x 2 喇叭 = 4 次发声");
    assert!((measurement.audible_total_s - 4.0 * config.sweep.burst_s()).abs() < 1e-6);

    // 2) 峰位与真值到达时刻一致；H 与真值频谱一致（只挑单麦覆盖的组合比对）
    let nfft = config.nfft;
    let f_step = measurement.f_step_hz;
    let mut compared = 0usize;
    for position in 0..measurement.n_positions {
        for speaker in 0..measurement.n_speakers {
            let mics: Vec<usize> = (0..measurement.n_mics)
                .filter(|mic| measurement.valid[measurement.index3(position, speaker, *mic)])
                .collect();
            // P0 被两只麦测到（UMIK-1 在 setup1、MOTU-in2 在 setup2），H 是两只麦的平均，
            // 与单只麦的真值不可比 —— 这类组合跳过，只比单麦覆盖的。
            if mics.len() != 1 {
                assert_eq!(mics.len(), 2, "P0 之外的组合应当只有一只麦");
                continue;
            }
            let mic = mics[0];
            let arrival = truth.arrival_of(position, speaker, mic);
            let recovered = measurement.peak_idx[measurement.index3(position, speaker, mic)];
            assert!(
                (recovered - arrival).abs() <= 2,
                "峰位 {recovered} 与真值 {arrival} 差太多（pos{position} spk{speaker} mic{mic}）"
            );

            let true_spectrum = truth.true_spectrum(position, speaker, mic, nfft);
            let mut errors: Vec<f64> = Vec::new();
            for (bin, expected) in true_spectrum.iter().enumerate().take(measurement.n_bins()) {
                let frequency = bin as f64 * f_step;
                if !(20.0..=200.0).contains(&frequency) {
                    continue;
                }
                let recovered = measurement.h_at(position, speaker, bin);
                let expected = *expected;
                let numerator = ((recovered.re - expected.re).powi(2)
                    + (recovered.im - expected.im).powi(2))
                .sqrt();
                let denominator = (expected.re.powi(2) + expected.im.powi(2))
                    .sqrt()
                    .max(1e-12);
                errors.push(numerator / denominator);
            }
            errors.sort_by(|left, right| left.partial_cmp(right).unwrap());
            let median = errors[errors.len() / 2];
            assert!(
                median < 5e-2,
                "20-200 Hz 相对幅度误差中位 {median:.3e} 太大（pos{position} spk{speaker} mic{mic}）"
            );
            compared += 1;
        }
    }
    assert_eq!(
        compared, 8,
        "P1..P4 各由一只麦测（4 个位置 x 2 只喇叭），P0 是两麦平均"
    );

    // 3) 流偏移：注入 motu 173 样本，UMIK 为基准。
    //
    // 这里只能做"量级/符号"断言，不能像单元测试那样要求精确：估计量是「各麦自己那几组
    // peak_idx 的中位数」，而每只麦测的是不同位置/不同喇叭，直达声到达时刻本身就随
    // (位置, 喇叭) 差出上百样本（仿真里 base_arrival 600..960）。所以端到端的残差是
    // 位置差 + 流延迟的混合；精确恢复由 offsets 单元测试用受控数据覆盖。
    assert_eq!(measurement.offsets.relative[0], 0);
    for mic in 1..measurement.n_mics {
        let estimated = measurement.offsets.relative[mic];
        assert!(estimated < 0, "mic {mic} 应当比基准更早（{estimated}）");
        assert!(
            (estimated + 173).abs() <= 200,
            "mic {mic} 估计 {estimated}，注入 -173（残差主要是位置差）"
        );
    }

    // 4) 产物
    let bin_path = outdir.join("H_measured.bin");
    let bytes = std::fs::metadata(&bin_path).expect("H_measured.bin").len();
    let expected =
        (measurement.n_positions * measurement.n_speakers * measurement.n_bins() * 8) as u64;
    assert_eq!(
        bytes, expected,
        "H 文件必须是 pos x spk x bin x (f32 re, f32 im)"
    );

    let meta_text = std::fs::read_to_string(outdir.join("H_measured.meta.json")).expect("meta");
    let meta = Json::parse(&meta_text).expect("meta json");
    assert_eq!(meta.get_str("schema"), Some("khaen-measure/H/v1"));
    assert_eq!(meta.get_f64("n_bins"), Some(measurement.n_bins() as f64));
    assert_eq!(meta.get_f64("bursts"), Some(4.0));
    assert_eq!(
        meta.get_str("h_layout"),
        Some("pos, speaker, bin -> (f32 re, f32 im) little-endian")
    );

    let failures_text = std::fs::read_to_string(outdir.join("failures.json")).expect("failures");
    let failures = Json::parse(&failures_text).expect("failures json");
    assert_eq!(failures.get_f64("n_failed"), Some(0.0));

    let groups_text = std::fs::read_to_string(outdir.join("groups.json")).expect("groups");
    let groups = Json::parse(&groups_text).expect("groups json");
    assert_eq!(groups.get_f64("n_groups"), Some(12.0));
    assert_eq!(groups.get_f64("n_passed"), Some(12.0));

    // 5) 采集文件已按 keep_raw=false 清掉（不留 100 MB 垃圾）
    let leftovers: Vec<String> = std::fs::read_dir(outdir.join("captures"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .filter(|name| name.ends_with(".raw"))
                .collect()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "残留采集：{leftovers:?}");

    let _ = std::fs::remove_dir_all(&outdir);
}

#[test]
fn too_quiet_synth_fails_the_gates_but_the_run_completes() {
    // 目标峰值 0.01 < peak_min 0.05：每组都必须 FAILED，但整轮必须跑完并留下失败清单。
    let outdir = temp_dir("quiet");
    let plan = test_plan();
    let config = run_config(&outdir);
    let mut emitter = SynthEmitter::new(
        &plan,
        &config.sweep,
        SynthConfig {
            lead_s: config.lead_s,
            tail_s: config.tail_s,
            target_cap_peak: 0.01,
            noise_sigma: 0.0,
            ..SynthConfig::default()
        },
    );
    let mut log = Log::memory();
    let measurement = run::run(&plan, &config, &mut emitter, &mut log).expect("run");
    assert_eq!(measurement.groups.len(), 12);
    assert_eq!(measurement.passed_groups(), 0);
    for group in &measurement.groups {
        assert!(
            group
                .reasons
                .iter()
                .any(|reason| format!("{reason}").contains("capture_peak")),
            "{}: {:?}",
            group.mic,
            group.reasons
        );
    }
    let failures =
        Json::parse(&std::fs::read_to_string(outdir.join("failures.json")).expect("failures"))
            .expect("json");
    assert_eq!(failures.get_f64("n_failed"), Some(12.0));
    let _ = std::fs::remove_dir_all(&outdir);
}

#[test]
fn emitter_that_returns_nothing_is_recorded_as_failure_not_a_crash() {
    // 采集文件缺失（流不在输出里）-> 该组记为 empty_capture，整轮继续。
    struct EmptyEmitter;
    impl Emitter for EmptyEmitter {
        fn emit(
            &mut self,
            request: &khaen_measure::emit::EmitRequest,
        ) -> Result<khaen_measure::emit::EmitOutput, khaen_measure::emit::EmitError> {
            Ok(khaen_measure::emit::EmitOutput {
                captures: Vec::new(),
                planned_s: request.burst_s,
            })
        }
        fn describe(&self) -> String {
            "空出口（测试用）".to_string()
        }
        fn makes_sound(&self) -> bool {
            false
        }
    }
    let outdir = temp_dir("empty");
    let plan = test_plan();
    let config = run_config(&outdir);
    let mut emitter = EmptyEmitter;
    let mut log = Log::memory();
    let measurement = run::run(&plan, &config, &mut emitter, &mut log).expect("run");
    assert_eq!(measurement.passed_groups(), 0);
    for group in &measurement.groups {
        assert!(
            group
                .reasons
                .iter()
                .any(|reason| format!("{reason}").contains("empty_capture")),
            "{:?}",
            group.reasons
        );
    }
    let _ = std::fs::remove_dir_all(&outdir);
}
