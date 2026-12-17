//! `khaen dev render`：离线测量 WAV 渲染/回读在 `khaen` 进程内走库入口（D-040）。
//! 只读/写临时 WAV；不碰 ALSA、不播放。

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

/// 最小 16-bit PCM 单声道 48 kHz 正弦 WAV（0.25 s，1 kHz，幅度 0.25）。
fn write_tone_wav(path: &Path) {
    const RATE: u32 = 48_000;
    const FRAMES: usize = 12_000;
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
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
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
fn dev_render_help_and_inspect_are_forwarded_to_the_render_library() {
    let help = run(&["dev", "render", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    let stdout = text(&help.stdout);
    assert!(stdout.contains("khaen-render"), "stdout: {stdout}");
    assert!(stdout.contains("render <spec.json>"), "stdout: {stdout}");
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");

    let bare = run(&["dev", "render"]);
    assert_eq!(bare.status.code(), Some(0));
    assert!(
        text(&bare.stdout).contains("khaen-render"),
        "stdout: {}",
        text(&bare.stdout)
    );

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("khaen-dev-render-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let wav = dir.join("tone.wav");
    write_tone_wav(&wav);
    let wav_s = wav.to_string_lossy().into_owned();
    let inspect = run(&["dev", "render", "inspect", &wav_s, "--channel", "0"]);
    let stdout = text(&inspect.stdout);
    let stderr = text(&inspect.stderr);
    assert_eq!(
        inspect.status.code(),
        Some(0),
        "stdout: {stdout}; stderr: {stderr}"
    );
    assert!(stdout.contains("1 声道"), "stdout: {stdout}");
    assert!(stdout.contains("16 bit"), "stdout: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dev_render_unknown_matches_the_old_exit_codes() {
    let unknown = run(&["dev", "render", "bogus-subcommand"]);
    assert_eq!(unknown.status.code(), Some(2));
    let err = text(&unknown.stderr);
    assert!(
        err.contains("khaen-render: 不认识的子命令 bogus-subcommand"),
        "stderr: {err}"
    );
    assert!(err.contains("用法："), "stderr: {err}");
    assert!(!err.contains("未迁移"), "stderr: {err}");

    let missing = run(&["dev", "render", "render"]);
    assert_eq!(missing.status.code(), Some(2));
    let err = text(&missing.stderr);
    assert!(err.contains("khaen-render:"), "stderr: {err}");
    assert!(!err.contains("未迁移"), "stderr: {err}");
}

#[test]
fn dev_list_reports_render_as_migrated() {
    let output = run(&["dev", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("已接入口：参数与 khaen-render 逐字一致"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("khaen dev render"), "stdout: {stdout}");
    assert!(
        !stdout.contains("原工具 khaen-render         未迁移"),
        "stdout: {stdout}"
    );
}
