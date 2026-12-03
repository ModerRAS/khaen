//! khaen-cal-step l2 集成测试：扫频 -> 反卷积 IR -> PEQ 拟合 -> 残差判定 / 阈值边界 / 产物。
//!
//! 全部用合成扫频 + 已知 IR（频域设计 + 线性卷积），不读真实录音、不碰设备。

mod common;

use std::path::{Path, PathBuf};

use common::{
    assert_artifacts, convolve, fir_from_magnitude, normalize, read_json, run, sine, temp_dir,
    white_noise, write_wav_i16,
};

const RATE: u32 = 48_000;
const SWEEP_SECONDS: f64 = 0.5;

/// 典型房间测量响应：低频 4 个窄模态峰 + 宽带轻微起伏（都是"能切"的方向）。
fn room_magnitude_db(freq: f64) -> f64 {
    const MODES: [(f64, f64, f64); 2] = [(45.0, 6.0, 8.0), (90.0, 5.0, 6.0)];
    let mut db = 0.0;
    for (center, q, gain) in MODES {
        let ratio = freq / center;
        db += gain / (1.0 + q * q * (ratio - 1.0 / ratio).powi(2));
    }
    db
}

fn synth_sweep() -> Vec<f64> {
    khaen_cal_tools::cal_step::analysis::synthesize_sweep(SWEEP_SECONDS, 20.0, 20_000.0, RATE)
        .expect("synthesize sweep")
}

/// 用给定幅度响应（dB 函数）造一条 IR，再和扫频卷积成"采集录音"。
fn capture_from_magnitude(
    dir: &Path,
    name: &str,
    magnitude_db: impl Fn(f64) -> f64,
    onset_seconds: f64,
) -> PathBuf {
    let ir = fir_from_magnitude(
        |freq| 10.0f64.powf(magnitude_db(freq) / 20.0),
        f64::from(RATE),
        8192,
        1024.0,
    );
    let sweep = synth_sweep();
    let mut capture = convolve(&sweep, &ir);
    normalize(&mut capture, 0.25);
    let mut samples = vec![0.0f64; (onset_seconds * f64::from(RATE)) as usize];
    samples.extend(capture);
    let noise = white_noise(0x1E2_0001, samples.len(), 1e-5);
    for (index, value) in samples.iter_mut().enumerate() {
        *value += noise[index];
    }
    let path = dir.join(name);
    write_wav_i16(&path, RATE, &samples);
    path
}

fn run_l2(dir: &Path, wav: &Path, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
    let out = dir.join("out");
    let out_text = out.display().to_string();
    let wav_text = wav.display().to_string();
    let mut args: Vec<String> = vec![
        "l2".to_string(),
        "--out".to_string(),
        out_text,
        "--wav".to_string(),
        wav_text,
        "--sweep-seconds".to_string(),
        format!("{SWEEP_SECONDS}"),
        "--tail-s".to_string(),
        "0.3".to_string(),
    ];
    for item in extra {
        args.push((*item).to_string());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run(&refs);
    let report = read_json(&out.join("l2.json"));
    (output.status.code(), report)
}

#[test]
fn passes_on_cuttable_low_shelf() {
    let dir = temp_dir("l2-pass");
    // 低频 +5 dB 的缓起缓落（只用切就能压平）：PEQ 拟合后残差应当很小。
    let wav = capture_from_magnitude(&dir, "capture.wav", room_magnitude_db, 0.2);
    let (code, report) = run_l2(&dir, &wav, &[]);
    assert_eq!(code, Some(0), "pass case should exit 0: {report}");
    assert_eq!(report["schema"], "khaen-cal-step/v1");
    assert_eq!(report["step"], "l2");
    assert_eq!(report["pass"], true);
    let residual = report["measurements"]["residual"]["residual_db"]
        .as_f64()
        .expect("residual_db");
    assert!(residual <= 1.5, "residual {residual} should be <= 1.5 dB");
    assert_eq!(
        report["measurements"]["reference"]["source"], "synthesized",
        "no --ref-wav -> synthesized reference"
    );
    assert!(report["measurements"]["ir"]["peak_index"]
        .as_u64()
        .is_some());
    assert_artifacts(&report["artifacts"]);
    let out = dir.join("out");
    for name in [
        "l2.json",
        "l2.md",
        "l2_ir.csv",
        "l2_residual.csv",
        "l2_peq.json",
        "l2_fit_report.json",
    ] {
        assert!(out.join(name).is_file(), "missing artifact {name}");
    }
    let peq = read_json(&out.join("l2_peq.json"));
    assert_eq!(peq["schema"], "khaen-modal-peq/v1");
    let fit = read_json(&out.join("l2_fit_report.json"));
    assert_eq!(fit["schema"], "khaen-peq-fit/v1");
    let ir_csv = std::fs::read_to_string(out.join("l2_ir.csv")).expect("ir csv");
    assert!(ir_csv.lines().count() > 100, "IR csv should have samples");
    assert!(ir_csv.starts_with("index,time_ms,amplitude"));
    let residual_csv = std::fs::read_to_string(out.join("l2_residual.csv")).expect("residual csv");
    assert!(residual_csv.lines().count() > 10);
}

#[test]
fn fails_on_deep_unboostable_dip() {
    let dir = temp_dir("l2-fail");
    // 1.2 kHz 深谷 -18 dB（cuts-only 救不回来）：残差必然超 1.5 dB。
    let wav = capture_from_magnitude(
        &dir,
        "capture.wav",
        |freq| {
            let ratio = freq / 1_200.0;
            -18.0 / (1.0 + (ratio - 1.0 / ratio).powi(2) * 4.0)
        },
        0.2,
    );
    let (code, report) = run_l2(&dir, &wav, &[]);
    assert_eq!(code, Some(1), "deep dip must fail the residual criterion");
    assert_eq!(report["pass"], false);
    let residual = report["measurements"]["residual"]["residual_db"]
        .as_f64()
        .expect("residual_db");
    assert!(residual > 1.5, "residual {residual} should exceed 1.5 dB");
    // 失败也要留证据。
    assert!(dir.join("out").join("l2.json").is_file());
    assert_artifacts(&report["artifacts"]);
}

#[test]
fn uses_ref_wav_when_given() {
    let dir = temp_dir("l2-ref");
    let wav = capture_from_magnitude(&dir, "capture.wav", room_magnitude_db, 0.2);
    // 参考 WAV：前后各带静音，验证工具会裁掉静音再反卷积。
    let sweep = synth_sweep();
    let mut reference = vec![0.0f64; (0.5 * f64::from(RATE)) as usize];
    reference.extend_from_slice(&sweep);
    reference.extend(sine(0.0, 0.0, 1.5, f64::from(RATE)));
    let ref_path = dir.join("sweep.wav");
    write_wav_i16(&ref_path, RATE, &reference);
    let ref_text = ref_path.display().to_string();
    let (code, report) = run_l2(&dir, &wav, &["--ref-wav", &ref_text]);
    assert_eq!(code, Some(0), "ref-wav case should pass: {report}");
    assert_eq!(report["measurements"]["reference"]["source"], "wav");
    let sha = report["measurements"]["reference"]["sha256"]
        .as_str()
        .expect("reference sha256");
    assert_eq!(sha.len(), 64);
    let samples = report["measurements"]["reference"]["samples"]
        .as_u64()
        .expect("reference samples");
    // 静音裁掉后应等于扫频长度（允许 ±10 ms：2 ms fade pad + 16-bit 量化把尾巴抬出阈值）。
    let expected = (SWEEP_SECONDS * f64::from(RATE)) as u64;
    let tolerance = (0.01 * f64::from(RATE)) as u64;
    assert!(
        samples.abs_diff(expected) <= tolerance,
        "trimmed reference {samples} vs sweep {expected}"
    );
}

#[test]
fn residual_threshold_boundary() {
    let dir = temp_dir("l2-boundary");
    let wav = capture_from_magnitude(&dir, "capture.wav", room_magnitude_db, 0.2);
    let (code, report) = run_l2(&dir, &wav, &[]);
    assert_eq!(code, Some(0), "baseline should pass: {report}");
    let residual = report["measurements"]["residual"]["residual_db"]
        .as_f64()
        .expect("residual_db");
    let above = format!("{:.4}", residual + 0.001);
    let below = format!("{:.4}", residual - 0.001);
    let (code_above, report_above) = run_l2(&dir, &wav, &["--residual-max-db", &above]);
    assert_eq!(code_above, Some(0), "residual <= limit must pass");
    assert_eq!(report_above["pass"], true);
    let (code_below, report_below) = run_l2(&dir, &wav, &["--residual-max-db", &below]);
    assert_eq!(code_below, Some(1), "residual > limit must fail");
    assert_eq!(report_below["pass"], false);
}

#[test]
fn rejects_usage_and_input_errors() {
    let dir = temp_dir("l2-bad");
    let out = dir.join("never");
    let out_text = out.display().to_string();
    let missing = dir.join("missing.wav").display().to_string();
    // 比扫频短得多的采集：应在反卷积前被拒（E_INPUT / exit 2）。
    let short = dir.join("short.wav");
    write_wav_i16(&short, RATE, &vec![0.01f64; 4_000]);
    let short_text = short.display().to_string();
    let good = dir.join("good.wav");
    write_wav_i16(&good, RATE, &sine(1_000.0, 0.1, 1.0, f64::from(RATE)));
    let good_text = good.display().to_string();
    let cases: Vec<Vec<&str>> = vec![
        vec!["l2", "--out", &out_text],
        vec!["l2", "--out", &out_text, "--wav", &missing],
        vec!["l2", "--out", &out_text, "--wav", &short_text],
        vec![
            "l2", "--out", &out_text, "--wav", &good_text, "--target", "bogus",
        ],
        vec![
            "l2", "--out", &out_text, "--wav", &good_text, "--wav", &good_text,
        ],
        vec!["l2", "--wav", &good_text],
    ];
    for args in cases {
        let output = run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {args:?} should exit 2, stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(
        std::fs::metadata(out).is_err(),
        "no artifacts on usage error"
    );
}
