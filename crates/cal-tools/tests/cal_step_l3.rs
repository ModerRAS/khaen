//! khaen-cal-step l3 集成测试：交叉点电平差 / 两侧斜率 / 群延迟恒定 / 阈值边界 / 产物。
//!
//! 支路用频域设计的巴特沃斯 IR（零相位/线性相位），写 float32 WAV 当输入，全离线。

mod common;

use std::path::{Path, PathBuf};

use common::{
    assert_artifacts, fir_from_magnitude, fir_with_phase, read_json, run, temp_dir, write_wav_f32,
};

const RATE: u32 = 48_000;
const NFFT: usize = 16_384;
const DELAY: f64 = 8_192.0;

fn butterworth(cutoff_hz: f64, order: u32, lowpass: bool) -> Vec<f64> {
    let exponent = 2.0 * f64::from(order);
    fir_from_magnitude(
        |freq| {
            let ratio = if freq > 0.0 { freq / cutoff_hz } else { 1e-6 };
            if lowpass {
                1.0 / (1.0 + ratio.powf(exponent)).sqrt()
            } else {
                1.0 / (1.0 + (1.0 / ratio).powf(exponent)).sqrt()
            }
        },
        f64::from(RATE),
        NFFT,
        DELAY,
    )
}

fn write_band(dir: &Path, name: &str, samples: &[f64]) -> PathBuf {
    let path = dir.join(name);
    write_wav_f32(&path, RATE, samples);
    path
}

fn run_l3(dir: &Path, args: &[&str]) -> (Option<i32>, serde_json::Value) {
    let out = dir.join("out");
    let out_text = out.display().to_string();
    let mut full: Vec<String> = vec!["l3".to_string(), "--out".to_string(), out_text];
    for item in args {
        full.push((*item).to_string());
    }
    let refs: Vec<&str> = full.iter().map(String::as_str).collect();
    let output = run(&refs);
    let report = read_json(&out.join("l3.json"));
    (output.status.code(), report)
}

#[test]
fn passes_on_matched_lr4_crossover() {
    let dir = temp_dir("l3-pass");
    let low = write_band(&dir, "low.wav", &butterworth(80.0, 4, true));
    let high = write_band(&dir, "high.wav", &butterworth(80.0, 4, false));
    let low_text = low.display().to_string();
    let high_text = high.display().to_string();
    let (code, report) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
        ],
    );
    assert_eq!(code, Some(0), "matched crossover should pass: {report}");
    assert_eq!(report["schema"], "khaen-cal-step/v1");
    assert_eq!(report["step"], "l3");
    assert_eq!(report["pass"], true);
    assert_eq!(report["measurements"]["mode"], "two_band");
    let level_diff = report["measurements"]["crossover_level_diff_db"]
        .as_f64()
        .expect("level diff");
    assert!(level_diff <= 1.0, "level diff {level_diff} <= 1 dB");
    for band in report["measurements"]["bands"].as_array().expect("bands") {
        let slope = band["slope_db_oct"].as_f64().expect("slope");
        if band["role"] == "low" {
            assert!((slope + 24.0).abs() < 2.0, "low slope {slope}");
        } else {
            assert!((slope - 24.0).abs() < 2.0, "high slope {slope}");
        }
        let variation = band["group_delay_variation_ms"].as_f64().expect("gd");
        assert!(variation <= 0.2, "group delay variation {variation} ms");
        let median = band["group_delay_median_ms"].as_f64().expect("gd median");
        let expected = DELAY / f64::from(RATE) * 1000.0;
        assert!(
            (median - expected).abs() < 0.05,
            "group delay {median} ms vs linear-phase {expected} ms"
        );
    }
    assert_artifacts(&report["artifacts"]);
    let out = dir.join("out");
    for name in ["l3.json", "l3.md", "l3_response.csv"] {
        assert!(out.join(name).is_file(), "missing artifact {name}");
    }
    let csv = std::fs::read_to_string(out.join("l3_response.csv")).expect("csv");
    assert!(csv.starts_with("freq_hz,mag_low_db,gd_low_ms,mag_high_db,gd_high_ms"));
    assert!(csv.lines().count() > 100);
}

#[test]
fn fails_on_crossover_level_imbalance() {
    let dir = temp_dir("l3-level");
    let low = write_band(&dir, "low.wav", &butterworth(80.0, 4, true));
    // 高音支路整体 +3 dB：交叉点处手递不平。
    let mut high_samples = butterworth(80.0, 4, false);
    let gain = 10.0f64.powf(3.0 / 20.0);
    for value in high_samples.iter_mut() {
        *value *= gain;
    }
    let high = write_band(&dir, "high.wav", &high_samples);
    let low_text = low.display().to_string();
    let high_text = high.display().to_string();
    let (code, report) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
        ],
    );
    assert_eq!(code, Some(1), "3 dB imbalance must fail");
    assert_eq!(report["pass"], false);
    let level_diff = report["measurements"]["crossover_level_diff_db"]
        .as_f64()
        .expect("level diff");
    assert!(
        (level_diff - 3.0).abs() < 0.5,
        "level diff {level_diff} should be ~3 dB"
    );
    assert_artifacts(&report["artifacts"]);
}

#[test]
fn fails_on_first_order_slope() {
    let dir = temp_dir("l3-slope");
    let low = write_band(&dir, "low.wav", &butterworth(80.0, 1, true));
    let high = write_band(&dir, "high.wav", &butterworth(80.0, 1, false));
    let low_text = low.display().to_string();
    let high_text = high.display().to_string();
    let (code, report) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
        ],
    );
    assert_eq!(code, Some(1), "1st-order slope vs LR4 target must fail");
    assert_eq!(report["pass"], false);
    let deviations = report["measurements"]["slope_deviation_db_oct"]
        .as_array()
        .expect("deviations");
    assert!(deviations[0].as_f64().expect("low") > 10.0);
}

#[test]
fn fails_on_group_delay_drift() {
    let dir = temp_dir("l3-gd");
    let low = write_band(&dir, "low.wav", &butterworth(80.0, 4, true));
    // 高音支路加二次相位：GD 在 80..640 Hz 内漂 ~1 ms。
    let coefficient = std::f64::consts::PI * 0.001 / 560.0;
    let high_samples = fir_with_phase(
        |freq| {
            let ratio = if freq > 0.0 { 80.0 / freq } else { 1e6 };
            1.0 / (1.0 + ratio.powf(8.0)).sqrt()
        },
        |freq| {
            -2.0 * std::f64::consts::PI * freq * DELAY / f64::from(RATE) + coefficient * freq * freq
        },
        f64::from(RATE),
        NFFT,
    );
    let high = write_band(&dir, "high.wav", &high_samples);
    let low_text = low.display().to_string();
    let high_text = high.display().to_string();
    let (code, report) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
        ],
    );
    assert_eq!(code, Some(1), "non-constant group delay must fail");
    assert_eq!(report["pass"], false);
    let variations = report["measurements"]["group_delay_variation_ms"]
        .as_array()
        .expect("variations");
    assert!(
        variations[1].as_f64().expect("high gd") > 0.2,
        "high band group delay variation should exceed 0.2 ms"
    );
}

#[test]
fn full_range_single_file_mode() {
    let dir = temp_dir("l3-full");
    // 平坦全频：交叉点两侧连续、群延迟恒定。
    let full = fir_from_magnitude(|_freq| 1.0, f64::from(RATE), NFFT, DELAY);
    let full_path = write_band(&dir, "full.wav", &full);
    let full_text = full_path.display().to_string();
    let (code, report) = run_l3(&dir, &["--wav", &full_text, "--crossover-hz", "80"]);
    assert_eq!(code, Some(0), "flat full-range should pass: {report}");
    assert_eq!(report["measurements"]["mode"], "full_range");
    let diff = report["measurements"]["crossover_level_diff_db"]
        .as_f64()
        .expect("balance");
    assert!(diff < 0.5, "full-range balance {diff} dB");
    assert!(report["measurements"]["slope_deviation_db_oct"][0].is_null());
}

#[test]
fn threshold_boundary_uses_measured_level_diff() {
    let dir = temp_dir("l3-boundary");
    let low = write_band(&dir, "low.wav", &butterworth(80.0, 4, true));
    let mut high_samples = butterworth(80.0, 4, false);
    for value in high_samples.iter_mut() {
        *value *= 10.0f64.powf(0.6 / 20.0);
    }
    let high = write_band(&dir, "high.wav", &high_samples);
    let low_text = low.display().to_string();
    let high_text = high.display().to_string();
    let (code, report) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
        ],
    );
    assert_eq!(code, Some(0), "0.6 dB imbalance should pass: {report}");
    let diff = report["measurements"]["crossover_level_diff_db"]
        .as_f64()
        .expect("diff");
    let above = format!("{:.4}", diff + 0.001);
    let below = format!("{:.4}", diff - 0.001);
    let (code_above, _) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
            "--level-tolerance-db",
            &above,
        ],
    );
    assert_eq!(code_above, Some(0), "diff <= limit must pass");
    let (code_below, _) = run_l3(
        &dir,
        &[
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "80",
            "--level-tolerance-db",
            &below,
        ],
    );
    assert_eq!(code_below, Some(1), "diff > limit must fail");
}

#[test]
fn rejects_usage_and_input_errors() {
    let dir = temp_dir("l3-bad");
    let out = dir.join("never");
    let out_text = out.display().to_string();
    let missing = dir.join("missing.wav").display().to_string();
    let low = dir.join("low.wav");
    let high = dir.join("high.wav");
    write_wav_f32(&low, RATE, &butterworth(80.0, 4, true));
    write_wav_f32(&high, RATE, &butterworth(80.0, 4, false));
    let low_text = low.display().to_string();
    let high_text = high.display().to_string();
    let empty_role = "high=";
    let cases: Vec<Vec<&str>> = vec![
        vec!["l3", "--out", &out_text],
        vec!["l3", "--out", &out_text, "--wav", &missing],
        vec![
            "l3", "--out", &out_text, "--wav", &low_text, "--wav", &high_text, "--wav", &low_text,
        ],
        vec![
            "l3",
            "--out",
            &out_text,
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "5",
        ],
        vec![
            "l3",
            "--out",
            &out_text,
            "--wav",
            &low_text,
            "--wav",
            &high_text,
            "--crossover-hz",
            "30000",
        ],
        vec!["l3", "--out", &out_text, "--wav", empty_role],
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
