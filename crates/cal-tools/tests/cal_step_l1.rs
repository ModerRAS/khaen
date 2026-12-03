//! khaen-cal-step l1 集成测试：本底噪声 / 1 kHz 电平 / 多文件重复性 / 阈值边界 / 产物。
//!
//! 全部用合成 WAV（正弦 + 确定性白噪声），不读真实录音、不碰设备。

mod common;

use std::path::Path;

use common::{assert_artifacts, read_json, run, temp_dir, white_noise, write_wav_i16, Rng};

/// "先录静音、再放 1 kHz 激励"的 L1 录音：全程有 -84 dBFS 左右的自噪声，0.6 s 后加正弦。
///
/// 本底噪声判据只在安静段取（最安静的 5% 块），所以这种文件既能测本底、也能测 1 kHz 电平。
fn baseline_tone(seconds: f64, rate: f64, tone_db: f64) -> Vec<f64> {
    let amplitude = 10.0f64.powf(tone_db / 20.0);
    let frames = (seconds * rate) as usize;
    let tone_start = (0.6 * rate) as usize;
    let mut rng = Rng::new(0x5EED_1001);
    let mut samples = Vec::with_capacity(frames);
    for index in 0..frames {
        let time = index as f64 / rate;
        let noise = 3e-5 * rng.normal();
        let tone = if index >= tone_start {
            amplitude * (2.0 * std::f64::consts::PI * 1_000.0 * time).sin()
        } else {
            0.0
        };
        samples.push(tone + noise);
    }
    samples
}

#[test]
fn passes_on_quiet_capture_with_tone() {
    let dir = temp_dir("l1-pass");
    let out = dir.join("out");
    let mut paths = Vec::new();
    for index in 0..3 {
        let path = dir.join(format!("quiet{index}.wav"));
        write_wav_i16(&path, 48_000, &baseline_tone(2.4, 48_000.0, -20.0));
        paths.push(path);
    }
    let mut args: Vec<String> = vec![
        "l1".to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];
    for path in &paths {
        args.push("--wav".to_string());
        args.push(path.display().to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let stdout = common::run_ok(&arg_refs);
    assert!(stdout.contains("verdict: PASS"), "stdout: {stdout}");
    assert!(
        stdout.contains("[write]"),
        "stdout must print artifact paths"
    );
    let report = read_json(&out.join("l1.json"));
    assert_eq!(report["schema"], "khaen-cal-step/v1");
    assert_eq!(report["step"], "l1");
    assert_eq!(report["pass"], true);
    let files = report["measurements"]["files"].as_array().expect("files");
    assert_eq!(files.len(), 3);
    for file in files {
        let noise = file["noise_floor_dbfs_a"].as_f64().expect("noise");
        assert!(noise < -70.0, "noise floor {noise} should pass -70");
        let level = file["level_1k_dbfs"].as_f64().expect("level");
        assert!(
            (level + 20.0).abs() < 0.5,
            "1 kHz level {level} vs -20 dBFS"
        );
    }
    let repeat = &report["measurements"]["repeatability"];
    assert_eq!(repeat["method"], "xcorr");
    assert!(repeat["drift_samples"].as_f64().expect("drift") <= 1.0);
    assert_artifacts(&report["artifacts"]);
    assert!(out.join("l1.md").is_file());
    assert!(out.join("l1_bands.csv").is_file());
}

#[test]
fn fails_on_loud_noise_but_still_writes_artifacts() {
    let dir = temp_dir("l1-noise");
    let out = dir.join("out");
    let path = dir.join("noisy.wav");
    // -40 dBFS RMS 白噪声：远高于 -70 dBFS 本底上限。
    let mut rng = Rng::new(0xBAD_5EED);
    let noise: Vec<f64> = (0..(48_000.0f64 * 1.2) as usize)
        .map(|_| 0.02 * rng.normal())
        .collect();
    write_wav_i16(&path, 48_000, &noise);
    let out_text = out.display().to_string();
    let path_text = path.display().to_string();
    let output = run(&["l1", "--out", &out_text, "--wav", &path_text]);
    assert_eq!(output.status.code(), Some(1), "criteria fail -> exit 1");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("verdict: FAIL"), "stdout: {stdout}");
    let report = read_json(&out.join("l1.json"));
    assert_eq!(report["pass"], false);
    let noise_floor = report["measurements"]["files"][0]["noise_floor_dbfs_a"]
        .as_f64()
        .expect("noise");
    assert!(
        noise_floor > -70.0,
        "noise floor {noise_floor} should exceed -70"
    );
    assert_artifacts(&report["artifacts"]);
}

#[test]
fn drift_threshold_boundary() {
    let dir = temp_dir("l1-drift");
    // 两段相同的噪声，第二段整体后移 3 个样本：互相关峰位差 = 3。
    let rate = 48_000.0;
    let base = white_noise(0xD81F_7001, (1.2 * rate) as usize, 0.02);
    let delay = 3usize;
    let mut delayed = vec![0.0f64; delay];
    delayed.extend_from_slice(&base);
    let first = dir.join("a.wav");
    let second = dir.join("b.wav");
    write_wav_i16(&first, 48_000, &base);
    write_wav_i16(&second, 48_000, &delayed);

    let case = |tag: &str, limit: &str| -> (i32, serde_json::Value) {
        let out = dir.join(tag);
        let out_text = out.display().to_string();
        let first_text = first.display().to_string();
        let second_text = second.display().to_string();
        // 这两个文件是响噪声，只测漂移判据：把本底阈值放宽到 0 dBFS。
        let output = run(&[
            "l1",
            "--out",
            &out_text,
            "--wav",
            &first_text,
            "--wav",
            &second_text,
            "--drift-max-samples",
            limit,
            "--noise-max-dbfs",
            "0",
        ]);
        let report = read_json(&out.join("l1.json"));
        (output.status.code().unwrap_or(-1), report)
    };

    let (code_default, report) = case("default", "1");
    let _ = &report;
    assert_eq!(code_default, 1, "drift 3 > 1 must fail");
    let drift = report["measurements"]["repeatability"]["drift_samples"]
        .as_f64()
        .expect("drift");
    assert!(
        (drift - 3.0).abs() < 0.2,
        "measured drift {drift} != 3 samples"
    );

    let (code_tight, _) = case("tight", "2.5");
    assert_eq!(code_tight, 1, "drift 3 > 2.5 must fail");

    // 边界：用实测漂移值做 ±1e-6 的两个限值，等价 <= 的边界语义（浮点安全）。
    let measured = report["measurements"]["repeatability"]["drift_samples"]
        .as_f64()
        .expect("drift");
    let above = format!("{:.9}", measured + 1e-6);
    let equal = format!("{:.9}", measured);
    let below = format!("{:.9}", measured - 1e-6);
    let (code_above, _) = case("above", &above);
    assert_eq!(code_above, 0, "drift <= measured+1e-6 must pass");
    let (code_above2, _) = case("above2", &equal);
    assert_eq!(code_above2, 0, "drift <= measured must pass (<= semantics)");
    let (code_below, _) = case("below", &below);
    assert_eq!(code_below, 1, "drift > measured must fail");
}

#[test]
fn noise_threshold_boundary_uses_measured_value() {
    let dir = temp_dir("l1-noise-boundary");
    let path = dir.join("quiet.wav");
    write_wav_i16(&path, 48_000, &baseline_tone(2.0, 48_000.0, -20.0));
    let path_text = path.display().to_string();

    let out_first = dir.join("first");
    let out_first_text = out_first.display().to_string();
    common::run_ok(&["l1", "--out", &out_first_text, "--wav", &path_text]);
    let measured = read_json(&out_first.join("l1.json"))["measurements"]["files"][0]
        ["noise_floor_dbfs_a"]
        .as_f64()
        .expect("noise");

    let just_above = format!("{:.4}", measured + 0.001);
    let just_below = format!("{:.4}", measured - 0.001);
    for (tag, limit, expected_code, expected_pass) in [
        ("above", just_above.as_str(), 0, true),
        ("below", just_below.as_str(), 1, false),
    ] {
        let out = dir.join(tag);
        let out_text = out.display().to_string();
        let output = run(&[
            "l1",
            "--out",
            &out_text,
            "--wav",
            &path_text,
            "--noise-max-dbfs",
            limit,
        ]);
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "limit {limit}: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = read_json(&out.join("l1.json"));
        assert_eq!(report["pass"], expected_pass, "limit {limit}");
        assert_eq!(
            report["criteria"]["noise_max_dbfs"],
            limit.parse::<f64>().unwrap()
        );
    }
}

#[test]
fn rejects_usage_and_input_errors_without_artifacts() {
    let dir = temp_dir("l1-bad");
    let out = dir.join("never");
    let out_text = out.display().to_string();
    let missing = dir.join("missing.wav").display().to_string();
    let short = dir.join("short.wav");
    write_wav_i16(&short, 48_000, &vec![0.0f64; 100]);
    let short_text = short.display().to_string();
    let cases: Vec<Vec<&str>> = vec![
        vec!["l1", "--out", &out_text],
        vec!["l1", "--out", &out_text, "--wav", &missing],
        vec!["l1", "--out", &out_text, "--wav", &short_text],
        vec!["l1", "--out", &out_text, "--wav", &short_text, "--bogus"],
        vec![
            "l1",
            "--out",
            &out_text,
            "--wav",
            &short_text,
            "--record-seconds",
            "2",
        ],
        vec!["l4"],
        vec![],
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

#[test]
fn runs_record_command_only_when_explicitly_given() {
    let dir = temp_dir("l1-record");
    let out = dir.join("out");
    let path = dir.join("quiet.wav");
    write_wav_i16(&path, 48_000, &baseline_tone(1.8, 48_000.0, -20.0));
    let out_text = out.display().to_string();
    let path_text = path.display().to_string();
    // 用无害的 shell 命令验证"显式给才执行"这条接线（不碰声卡）。
    let stdout = common::run_ok(&[
        "l1",
        "--out",
        &out_text,
        "--wav",
        &path_text,
        "--record-seconds",
        "1",
        "--cmd",
        "exit 0",
    ]);
    assert!(stdout.contains("[record] "), "stdout: {stdout}");
    assert!(out.join("l1.json").is_file());

    // 录音命令失败 -> E_RECORD / exit 2，且不写产物。
    let out_fail = dir.join("fail");
    let out_fail_text = out_fail.display().to_string();
    let output = run(&[
        "l1",
        "--out",
        &out_fail_text,
        "--wav",
        &path_text,
        "--record-seconds",
        "1",
        "--cmd",
        "exit 3",
    ]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "failed record command -> exit 2"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("E_RECORD"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(std::fs::metadata(out_fail).is_err());
}

#[test]
fn prints_artifact_paths_in_write_order() {
    let dir = temp_dir("l1-write-order");
    let out = dir.join("out");
    let path = dir.join("quiet.wav");
    write_wav_i16(&path, 48_000, &baseline_tone(1.8, 48_000.0, -20.0));
    let out_text = out.display().to_string();
    let path_text = path.display().to_string();
    let stdout = common::run_ok(&["l1", "--out", &out_text, "--wav", &path_text]);
    let write_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("[write] "))
        .collect();
    assert_eq!(write_lines.len(), 3, "csv + md + json: {write_lines:?}");
    let names = ["l1_bands.csv", "l1.md", "l1.json"];
    for (line, name) in write_lines.iter().zip(names.iter()) {
        assert!(line.ends_with(name), "line {line} should end with {name}");
    }
    assert!(Path::new(&out_text).join("l1.json").is_file());
}
