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
            [0, 1, 2, 3, 6].contains(&code),
            "{sub}: 退出码 {code} 不在 {{0,1,2,3,6}}（4 保留给「未实现」，5 未使用）"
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

/// 写一个峰值**恰好**是 `peak_dbfs` 的 24 bit 单声道 WAV（48 kHz，±A 交替采样）。
///
/// 声压闸门的口径是「数字峰值 + 链路增益」，峰值必须准：用 ±A 方波让最大样本正好等于
/// 目标幅度，避免正弦采样点不在峰上带来的 0.01 dB 抖动（那会让「建议增益 −27.4」的断言变脆）。
fn write_peak_wav(dir: &Path, peak_dbfs: f64) -> PathBuf {
    const RATE: u32 = 48_000;
    let amp = 10f64.powf(peak_dbfs / 20.0);
    let q = (amp * 8_388_608.0).round() as i32;

    let mut samples: Vec<i32> = Vec::with_capacity(4_800);
    for i in 0..4_800 {
        samples.push(if i % 2 == 0 { q } else { -q });
    }

    let data_len = samples.len() * 3;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 3).to_le_bytes());
    bytes.extend_from_slice(&3u16.to_le_bytes());
    bytes.extend_from_slice(&24u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in &samples {
        bytes.extend_from_slice(&sample.to_le_bytes()[0..3]);
    }

    let path = dir.join("peak.wav");
    std::fs::write(&path, &bytes).expect("write the peak WAV fixture");
    path
}

/// 声压闸门（2026-12-14，T379 / T379b）：−24.5 dBFS + 默认增益 0 ⇒ 预测 107.4 dB SPL ⇒ 退出码 6。
///
/// 这条用例能在任何钟点跑：声压判定排在时间窗判定**之前**，而且拒绝发生在 spawn
/// aplay/arecord 之前——既不出声，也不受「测试几点跑」影响（所以不用注入时钟也能断言退出码）。
#[test]
fn loud_file_is_refused_with_exit_code_6() {
    let dir = temp_dir("spl-denied");
    let wav = write_peak_wav(&dir, -24.5);
    let wavp = wav.to_str().expect("utf-8 path");
    let out = dir.join("out");
    let outp = out.to_str().expect("utf-8 path");

    // measure：真跑（不带 --dry-run）也必须在开设备前拒绝，并且说清该填什么增益。
    for extra in [&[][..], &["--gain-db", "0"][..]] {
        let mut args = vec!["measure", "--wav", wavp, "--out", outp, "--tag", "spl"];
        args.extend_from_slice(extra);
        let output = run(&args);
        assert_eq!(
            output.status.code(),
            Some(khaen_sound::cli::EXIT_SPL_CEILING),
            "声压 107.4 dB SPL 必须退出 6（参数 {extra:?}）"
        );
        assert!(
            [3, 4].iter().all(|c| output.status.code() != Some(*c)),
            "不能与 3（策略拒绝）或 4（未实现）混码"
        );
        let stderr = text(&output.stderr);
        for needle in ["107.4", "80.0", "--gain-db -27.4", "--allow-loud"] {
            assert!(stderr.contains(needle), "拒绝说明缺 {needle}：{stderr}");
        }
    }
    assert!(!out.exists(), "被拒绝时不该建输出目录");

    // play 与 khaen dev sound play 走同一条实现：同样拒绝。
    let play = run(&["play", wavp]);
    assert_eq!(
        play.status.code(),
        Some(khaen_sound::cli::EXIT_SPL_CEILING),
        "play 也必须拒绝（退出码 6）"
    );
    let stderr = text(&play.stderr);
    assert!(
        stderr.contains("107.4") && stderr.contains("--allow-loud"),
        "play 的拒绝说明不完整：{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--allow-loud`：越权时输出必须写明「用户显式越权」，且声压判据不再拦（退出码不再是 6）。
///
/// 干跑跑：真的越权播放要出声，本机 NOT_RUN；这里的断言只覆盖「闸门放行 + 留痕」。
#[test]
fn allow_loud_is_reported_as_an_explicit_override() {
    let dir = temp_dir("spl-allow-loud");
    let wav = write_peak_wav(&dir, -24.5);
    let output = run(&[
        "play",
        wav.to_str().expect("utf-8 path"),
        "--dry-run",
        "--allow-loud",
    ]);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("用户显式越权"),
        "越权必须写在输出里：{stdout}"
    );
    assert!(
        stdout.contains("107.4"),
        "越权输出要带上当时的预测声压：{stdout}"
    );
    assert_ne!(
        output.status.code(),
        Some(khaen_sound::cli::EXIT_SPL_CEILING),
        "allow-loud 之后不该再被声压闸门拒"
    );
    match output.status.code() {
        Some(0) => assert!(stdout.contains("DRY-RUN 全部检查通过"), "{stdout}"),
        Some(3) => assert!(stdout.contains("真的跑的话会被拒绝"), "{stdout}"),
        other => panic!("allow-loud 干跑只该 0 或 3（后者=窗口拒绝），实际 {other:?}：{stdout}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
