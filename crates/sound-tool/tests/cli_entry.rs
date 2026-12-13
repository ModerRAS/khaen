//! 冒烟：命令行搬进库之后，旧 `khaen-sound` 可执行（薄壳）仍给出同样的用法、输出与退出码。
//!
//! 为什么要有这条集成测试：发布件的 `khaen dev sound …`（crates/cli）与旧 bin 共用
//! `khaen_sound::cli`，只测库入口不够——还要证明 `src/main.rs` 这个薄壳没把退出码、用法文本
//! 或子命令表弄丢（D-040 的「行为逐字不变」）。真出声的子命令（play / measure / campaign /
//! music-ab）不在本机跑：NOT_RUN（2026-12-13 是周日，全天禁止出声）。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// cargo 传给集成测试的「本 crate 的 bin」路径。
const BIN: &str = env!("CARGO_BIN_EXE_khaen-sound");

/// 跑一次 bin：审计日志指到临时目录，绝不碰 `/var/lib/khaen-sound`（更不出声）。
fn run(args: &[&str]) -> Output {
    let audit = std::env::temp_dir().join(format!(
        "khaen-sound-cli-audit-{}-{}.jsonl",
        std::process::id(),
        unique()
    ));
    Command::new(BIN)
        .args(args)
        .env("KHAEN_SOUND_AUDIT", &audit)
        .output()
        .expect("spawn the khaen-sound binary")
}

fn unique() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "khaen-sound-cli-{}-{tag}-{}",
        std::process::id(),
        unique()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 写一个「1 s 静音 + 2 s 满幅 + 3 s 静音」的 24 bit 单声道 WAV（8 kHz）。
///
/// 取这个形状是因为它正好检验包络判据：文件 6 s，最长连续只有 2 s。
fn write_burst_wav(dir: &Path) -> PathBuf {
    let rate = 8000u32;
    let mut samples: Vec<i32> = vec![0; rate as usize];
    samples.extend(std::iter::repeat_n(4_000_000i32, 2 * rate as usize));
    samples.extend(std::iter::repeat_n(0i32, 3 * rate as usize));

    let channels = 1u16;
    let bits = 24u16;
    let nbytes = 3usize;
    let data_len = samples.len() * nbytes;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * channels as u32 * nbytes as u32).to_le_bytes());
    bytes.extend_from_slice(&(channels * nbytes as u16).to_le_bytes());
    bytes.extend_from_slice(&bits.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in &samples {
        let raw = sample.to_le_bytes();
        bytes.extend_from_slice(&raw[0..3]);
    }
    let path = dir.join("burst.wav");
    std::fs::write(&path, &bytes).expect("write the WAV fixture");
    path
}

fn text(output: &[u8]) -> String {
    String::from_utf8_lossy(output).into_owned()
}

/// `--help` / `-h` / `help`：退出 0，用法走 stderr（旧 bin 一直是 `eprintln!`，不许改到 stdout）。
#[test]
fn help_exits_zero_and_prints_the_usage_on_stderr() {
    for flag in ["--help", "-h", "help"] {
        let output = run(&[flag]);
        assert_eq!(output.status.code(), Some(0), "{flag}: 帮助必须退出 0");
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("khaen-sound gate") && stderr.contains("khaen-sound inspect"),
            "{flag}: 用法文本不全：{stderr}"
        );
        assert!(
            stderr.contains("日额") && stderr.contains("周末"),
            "{flag}: 闸门规则不见了"
        );
        assert!(
            text(&output.stdout).is_empty(),
            "{flag}: 用法必须走 stderr（旧行为），stdout 应空"
        );
    }
}

/// 无参数 / 未知子命令：退出 2（用法错误），且说清是哪个名字不认识。
#[test]
fn no_args_and_unknown_subcommands_are_usage_errors() {
    let bare = run(&[]);
    assert_eq!(bare.status.code(), Some(2));
    assert!(
        text(&bare.stderr).contains("khaen-sound gate"),
        "裸调用要打印用法"
    );

    let unknown = run(&["bogus"]);
    assert_eq!(unknown.status.code(), Some(2));
    let stderr = text(&unknown.stderr);
    assert!(
        stderr.contains("未知子命令") && stderr.contains("bogus"),
        "{stderr}"
    );
}

/// 子命令表与 `execute` 的 `match` 必须一致：每个名字都能被分发，没有一个落进「未知子命令」。
#[test]
fn every_known_subcommand_is_dispatched() {
    assert_eq!(
        khaen_sound::cli::SUBCOMMANDS.len(),
        17,
        "17 个名字：14 个子命令 + help/-h/--help"
    );
    for sub in khaen_sound::cli::SUBCOMMANDS {
        assert!(khaen_sound::cli::implements(sub), "{sub} 必须在库里被实现");
        let output = run(&[sub]);
        let stderr = text(&output.stderr);
        assert!(
            !stderr.contains("未知子命令"),
            "{sub} 落进了未知子命令分支（表与 match 不一致）：{stderr}"
        );
        let code = output.status.code().expect("子进程要有退出码");
        assert!(
            (0..=3).contains(&code),
            "{sub}: 退出码 {code} 不在 0..=3（旧 bin 的口径）"
        );
    }
}

/// `inspect`：不出声的只读分析。文件 6 s、最长连续 2 s，且必须打印 SPL 预测行。
#[test]
fn inspect_reports_the_burst_not_the_file_length() {
    let dir = temp_dir("inspect");
    let wav = write_burst_wav(&dir);
    let output = run(&["inspect", wav.to_str().expect("utf-8 path")]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(stdout.contains("文件时长    6.00 s"), "{stdout}");
    assert!(
        stdout.contains("最长连续    2.00 s"),
        "按包络判定，不是文件时长：{stdout}"
    );
    assert!(
        stdout.contains("预测声压"),
        "旧 bin 会打印 SPL 预测：{stdout}"
    );
    assert!(
        !stdout.contains("兜底实现"),
        "旧 bin 没有「兜底实现」这行：{stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `gate`：退出码 0（ALLOW）/ 3（DENY）与打印的词必须一致，并且真的写了审计行。
#[test]
fn gate_reports_allow_or_deny_and_appends_the_audit_line() {
    let dir = temp_dir("gate");
    let audit = dir.join("audit.jsonl");
    let output = Command::new(BIN)
        .arg("gate")
        .env("KHAEN_SOUND_AUDIT", &audit)
        .output()
        .expect("spawn the khaen-sound binary");
    let stdout = text(&output.stdout);
    match output.status.code() {
        Some(0) => assert!(stdout.starts_with("ALLOW  "), "{stdout}"),
        Some(3) => assert!(stdout.starts_with("DENY   "), "{stdout}"),
        other => panic!("gate 只该退出 0 或 3，实际 {other:?}：{stdout}"),
    }
    let lines = std::fs::read_to_string(&audit).expect("gate 必须写审计行");
    assert!(
        lines.contains("\"action\":\"gate\"") && lines.contains("\"status\":\""),
        "审计行形状变了：{lines}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `status`：只读打印当日配额与时间窗，退出 0。
#[test]
fn status_prints_the_daily_budget() {
    let output = run(&["status"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    for needle in ["今日已用", "剩余额度", "审计日志", "时间窗"] {
        assert!(stdout.contains(needle), "status 缺 {needle}：{stdout}");
    }
}
