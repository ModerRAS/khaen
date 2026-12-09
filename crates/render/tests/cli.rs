//! 端到端（走真正的二进制）：spec → WAV → 回读核对。
//!
//! 单元测试只覆盖各自模块；这里要回答的是"把 CLI 跑起来，磁盘上那个文件对不对"——
//! 2026-12-09 的事故不是某个函数算错，而是"脚本跑完了、文件看起来正常、实际不能测"。

use std::path::{Path, PathBuf};
use std::process::Command;

use khaen_render::wav;

const BIN: &str = env!("CARGO_BIN_EXE_khaen-render");
const FS: u32 = 48_000;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("khaen_render_cli_{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 一段 63 Hz 正弦（落在 50/63/80 Hz 校准点上），样本直接内联进 spec，测试不依赖外部文件。
fn tone_json(seconds: f64) -> String {
    let n = (seconds * FS as f64).round() as usize;
    let body: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "{:.6}",
                0.9 * (2.0 * std::f64::consts::PI * 63.0 * i as f64 / FS as f64).sin()
            )
        })
        .collect();
    body.join(",")
}

fn spec_json(target_spl: f64, ceiling: f64, wake_seconds: f64) -> String {
    format!(
        r#"{{
  "sample_rate": {FS},
  "output_channels": 22,
  "target_spl_db": {target_spl},
  "target_band_hz": [50, 200],
  "spl_tolerance_db": 0.5,
  "peak_ceiling_dbfs": {ceiling},
  "sweep": {{"samples": [{}]}},
  "filters": {{"mode": "none"}},
  "speakers": [
    {{"speaker": 0, "channel": 0, "role": "lf",
      "bands": [{{"hz": 50, "spl_db": 60.0, "reference_dbfs": -30.0}},
                {{"hz": 63, "spl_db": 61.0, "reference_dbfs": -30.0}},
                {{"hz": 80, "spl_db": 62.0, "reference_dbfs": -30.0}}]}},
    {{"speaker": 1, "channel": 7, "role": "sub",
      "bands": [{{"hz": 50, "spl_db": 70.0, "reference_dbfs": -30.0}},
                {{"hz": 63, "spl_db": 71.0, "reference_dbfs": -30.0}},
                {{"hz": 80, "spl_db": 72.0, "reference_dbfs": -30.0}}]}}
  ],
  "wake": {{"enabled": true, "seconds": {wake_seconds}, "band_hz": [25, 90],
            "level_dbfs": {ceiling}, "gap_seconds": 0.1, "channels": [7]}}
}}"#,
        tone_json(0.2)
    )
}

fn write_spec(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("spec.json");
    std::fs::write(&path, text).expect("写 spec");
    path
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(BIN)
        .args(args)
        .output()
        .expect("运行 khaen-render");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn render_writes_22ch_s24_3le_wav_with_wake_before_signal() {
    let dir = tmp_dir("render_ok");
    let spec = write_spec(&dir, &spec_json(80.0, -6.0, 0.2));
    let out = dir.join("play.wav");
    let (code, stdout, stderr) = run(&[
        "render",
        spec.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "应成功退出。stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("全部达到目标 SPL"),
        "报告应给出结论：\n{stdout}"
    );

    // 1) 头：22 声道 / 48000 Hz / 24 bit / PCM
    let bytes = std::fs::read(&out).expect("产物应存在");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 22);
    assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), FS);
    assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 24);
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
    assert_eq!(data_len % (22 * 3), 0, "数据区必须是整帧");
    let frames = data_len / (22 * 3);
    // 唤醒 0.2 s + 间隔 0.1 s + 扫频 0.2 s（+ FIR 尾巴，flat 模式没有尾巴）
    let expect = ((0.2 + 0.1 + 0.2) * FS as f64).round() as usize;
    assert_eq!(frames, expect, "帧数应等于 唤醒+间隔+扫频");

    // 2) 内容：唤醒段只在声道 7，且在正式信号之前；其余声道在正式信号之前全静音
    let w = wav::read(&out).expect("回读");
    assert_eq!(w.channels, 22);
    assert_eq!(w.bits, 24);
    assert_eq!(w.frames, frames);
    let wake_frames = (0.2 * FS as f64) as usize;
    let gap = (0.1 * FS as f64) as usize;
    let main_start = wake_frames + gap;
    let any_active =
        |ch: usize, from: usize, to: usize| (from..to).any(|f| w.sample(f, ch).abs() > 1e-5);
    assert!(any_active(7, 0, wake_frames), "低音炮应有唤醒段");
    assert!(
        !any_active(7, wake_frames, main_start),
        "唤醒段之后必须有静音间隔"
    );
    assert!(
        !any_active(0, 0, main_start),
        "非唤醒声道在正式信号前必须静音"
    );
    assert!(
        any_active(0, main_start, frames),
        "声道 0 的正式信号应从 main_start 开始"
    );
    assert!(any_active(7, main_start, frames));
    for ch in 0..22 {
        if ch == 0 || ch == 7 {
            continue; // 这两个是方案里真的有喇叭的声道
        }
        assert!(!any_active(ch, 0, frames), "声道 {ch} 不该有信号");
    }

    // 3) 峰值不越过上限（没有削顶/绕圈）
    let peak = (0..22).map(|c| w.channel_peak(c)).fold(0.0f64, f64::max);
    let ceiling = 10f64.powf(-6.0 / 20.0);
    assert!(peak <= ceiling + 1e-4, "峰值 {peak} 越过上限 {ceiling}");
}

#[test]
fn render_exits_3_when_ceiling_blocks_the_target() {
    let dir = tmp_dir("render_short");
    // 目标 100 dB + 上限 -30 dBFS：物理上不可能同时满足，必须失败而不是假成功
    let spec = write_spec(&dir, &spec_json(100.0, -30.0, 0.05));
    let out = dir.join("play.wav");
    let (code, stdout, stderr) = run(&[
        "render",
        spec.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(
        code, 3,
        "未达目标必须退出码 3。stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("不可用于测量"),
        "报告要明确说不可用：\n{stdout}"
    );
    assert!(
        stdout.contains("已触发"),
        "报告要写清限幅已触发：\n{stdout}"
    );
    assert!(
        stderr.contains("未达目标 SPL"),
        "stderr 要给出原因：\n{stderr}"
    );
    // 文件仍然写出来（便于诊断），但脚本能靠退出码拦住
    assert!(out.exists(), "诊断用文件仍应写出");

    // --allow-shortfall 时退出码变 0，但警告必须出现在 stderr
    let (code2, _, stderr2) = run(&[
        "render",
        spec.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--allow-shortfall",
    ]);
    assert_eq!(code2, 0, "显式允许欠额时退出码 0");
    assert!(stderr2.contains("警告"), "必须仍然警告：\n{stderr2}");
}

#[test]
fn dry_run_computes_but_writes_nothing() {
    let dir = tmp_dir("render_dry");
    let spec = write_spec(&dir, &spec_json(80.0, -6.0, 0.1));
    let out = dir.join("play.wav");
    let (code, stdout, _) = run(&[
        "render",
        spec.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--dry-run",
    ]);
    assert_eq!(code, 0);
    assert!(!out.exists(), "--dry-run 不应写文件");
    assert!(stdout.contains("--dry-run"), "应说明没写文件：\n{stdout}");
    assert!(
        stdout.contains("预计SPL"),
        "仍然要给出逐声道明细：\n{stdout}"
    );
}

#[test]
fn inspect_reads_back_the_bytes_and_shows_the_two_segments() {
    let dir = tmp_dir("inspect");
    let spec = write_spec(&dir, &spec_json(80.0, -6.0, 0.2));
    let out = dir.join("play.wav");
    let (code, _, stderr) = run(&[
        "render",
        spec.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "render 应成功：{stderr}");

    let (code, stdout, stderr) = run(&["inspect", out.to_str().unwrap(), "--channel", "7"]);
    assert_eq!(code, 0, "inspect 应成功：{stderr}");
    assert!(stdout.contains("22 声道"), "应报出声道数：\n{stdout}");
    assert!(stdout.contains("24 bit"), "应报出位深：\n{stdout}");
    // 声道 7 的第一段活动从 0 开始（唤醒段），活动止于文件末尾（正式信号）
    let line = stdout
        .lines()
        .find(|l| l.split_whitespace().next() == Some("7"))
        .unwrap_or_else(|| panic!("inspect 输出里应有声道 7 的行：\n{stdout}"));
    let cols: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(cols[0], "7");
    assert_eq!(
        cols[2], "0.000",
        "声道 7 的活动应从 0 s 开始（唤醒段）：{line}"
    );
}

#[test]
fn bands_measures_the_tone_in_the_right_third_octave() {
    let dir = tmp_dir("bands");
    // spec 里给正数唤醒时长（spec 本身要合法），再用 --no-wake 把它关掉
    let spec = write_spec(&dir, &spec_json(80.0, -6.0, 0.1));
    let out = dir.join("play.wav");
    let (code, _, stderr) = run(&[
        "render",
        spec.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--no-wake",
    ]);
    assert_eq!(code, 0, "render 应成功：{stderr}");

    let (code, stdout, stderr) = run(&["bands", out.to_str().unwrap(), "--channel", "7", "--grid"]);
    assert_eq!(code, 0, "bands 应成功：{stderr}");
    // 17 个标准 1/3 倍频程各一行
    let rows: Vec<&str> = stdout
        .lines()
        .filter(|l| {
            l.split_whitespace()
                .next()
                .map(|f| f.parse::<f64>().is_ok())
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(rows.len(), 17, "应输出 17 行：\n{stdout}");
    // 63 Hz（以及被窗函数主瓣覆盖的 50/80 Hz）应是最大电平，1 kHz 处应低得多
    let level_at = |center: &str| -> f64 {
        stdout
            .lines()
            .find(|l| l.split_whitespace().next() == Some(center))
            .and_then(|l| l.split_whitespace().last())
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("找不到 {center} 那一行：\n{stdout}"))
    };
    let l63 = level_at("63");
    let l1000 = level_at("1000");
    assert!(l63 > -40.0, "63 Hz 电平应明显有声：{l63}");
    assert!(l1000 < l63 - 20.0, "1 kHz 应远低于 63 Hz：{l1000} vs {l63}");
}

#[test]
fn help_documents_the_required_keys() {
    let (code, stdout, _) = run(&["help"]);
    assert_eq!(code, 0);
    assert!(
        stdout.contains("peak_ceiling_dbfs"),
        "用法里要点出必填的峰值上限"
    );
    assert!(stdout.contains("reference_dbfs"), "用法里要点出校准口径");
}
