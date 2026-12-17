//! `khaen dev analyze`：离线 WAV 分析在 `khaen` 进程内走库入口（D-040）。
//! 只读/写临时 WAV/JSON；不碰设备。

use std::path::Path;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_khaen");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().expect("spawn khaen")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 最小 16-bit PCM 单声道 48 kHz 正弦 WAV（1 s，1 kHz，幅度 0.25）。
fn write_tone_wav(path: &Path) {
    const RATE: u32 = 48_000;
    const FRAMES: usize = 48_000;
    let mut data = Vec::with_capacity(FRAMES * 2);
    for i in 0..FRAMES {
        let x = (2.0 * std::f64::consts::PI * 1_000.0 * i as f64 / RATE as f64).sin();
        let sample = (x * 0.25 * i16::MAX as f64).round() as i16;
        data.extend_from_slice(&sample.to_le_bytes());
    }
    let mut wav = Vec::with_capacity(44 + data.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    std::fs::write(path, &wav).expect("write wav");
}

#[test]
fn dev_analyze_help_and_spectrum_are_forwarded_to_the_analyze_library() {
    let help = run(&["dev", "analyze", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    let stdout = text(&help.stdout);
    assert!(stdout.contains("khaen-analyze"), "stdout: {stdout}");
    assert!(stdout.contains("spectrum --wav"), "stdout: {stdout}");
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("khaen-dev-analyze-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let wav = dir.join("tone.wav");
    let out = dir.join("spectrum.json");
    write_tone_wav(&wav);
    let wav_s = wav.to_string_lossy().into_owned();
    let out_s = out.to_string_lossy().into_owned();
    let spectrum = run(&[
        "dev", "analyze", "spectrum", "--wav", &wav_s, "--out", &out_s,
    ]);
    let stdout = text(&spectrum.stdout);
    assert_eq!(
        spectrum.status.code(),
        Some(0),
        "stdout: {stdout}; stderr: {}",
        text(&spectrum.stderr)
    );
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    assert!(stdout.contains("\"ok\":true"), "stdout: {stdout}");
    assert!(
        stdout.contains("\"command\":\"spectrum\""),
        "stdout: {stdout}"
    );
    let doc = std::fs::read_to_string(&out).expect("read spectrum json");
    assert!(doc.contains("\"bands\""), "doc: {doc}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dev_analyze_bare_and_unknown_match_the_old_exit_codes() {
    let bare = run(&["dev", "analyze"]);
    assert_eq!(bare.status.code(), Some(2));
    let err = text(&bare.stderr);
    assert!(
        err.contains("khaen-analyze: E_USAGE: missing subcommand"),
        "stderr: {err}"
    );
    let unknown = run(&["dev", "analyze", "bogus-subcommand"]);
    assert_eq!(unknown.status.code(), Some(2));
    let err = text(&unknown.stderr);
    assert!(
        err.contains("khaen-analyze: E_USAGE: unknown subcommand"),
        "stderr: {err}"
    );
    assert!(!err.contains("未迁移"), "stderr: {err}");
}

#[test]
fn dev_list_reports_analyze_as_migrated() {
    let output = run(&["dev", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("已接入口：参数与 khaen-analyze 逐字一致"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("khaen dev analyze"), "stdout: {stdout}");
    assert!(
        !stdout.contains("原工具 khaen-analyze        未迁移"),
        "stdout: {stdout}"
    );
}
