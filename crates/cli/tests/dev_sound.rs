//! `khaen dev sound`（D-040 收口）：发布件里没有 `khaen-sound` 二进制，17 个子命令必须在
//! **`khaen` 进程内**（`khaen_sound::cli` 库）执行——否则那些子命令在设备上等于不存在。
//!
//! 为什么跑真实可执行：`crates/cli/src/dev.rs` 的库优先分派、argv 原样传递、退出码透传，
//! 都只有在真进程里才看得见（单元测试测不到 stdout/stderr 与退出码）。
//! 会出声的子命令（play / measure / campaign 真跑 / music-ab）一律 **NOT_RUN**：2026-12-13 是
//! 周日，全天禁止出声；本测试只用不带设备参数的调用与只读分析。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// cargo 传给集成测试的「本 crate 的 bin」路径（发布件里的唯一入口）。
const BIN: &str = env!("CARGO_BIN_EXE_khaen");

fn unique() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "khaen-cli-dev-sound-{}-{tag}-{}",
        std::process::id(),
        unique()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 跑一次 `khaen …`：审计与 lab 数据目录都指到临时目录，绝不碰 `/var/lib/khaen*`、更不出声。
fn run(args: &[&str]) -> Output {
    let root = std::env::temp_dir().join(format!("khaen-cli-dev-sound-env-{}", std::process::id()));
    Command::new(BIN)
        .args(args)
        .env("KHAEN_SOUND_AUDIT", root.join("audit.jsonl"))
        .env("KHAEN_SOUND_LAB", root.join("lab"))
        .output()
        .expect("spawn the khaen binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 「1 s 静音 + 2 s 满幅 + 3 s 静音」的 24 bit 单声道 WAV（8 kHz）：文件 6 s、最长连续 2 s。
fn write_burst_wav(dir: &Path) -> PathBuf {
    let rate = 8000u32;
    let channels = 1u16;
    let bits = 24u16;
    let nbytes = 3usize;
    let mut samples: Vec<i32> = vec![0; rate as usize];
    samples.extend(std::iter::repeat_n(4_000_000i32, 2 * rate as usize));
    samples.extend(std::iter::repeat_n(0i32, 3 * rate as usize));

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

/// 「子命令被识别」的判据：不是 4（未迁移）、也不报「dev sound 下没有」。
fn assert_recognized(name: &str, output: &Output) {
    let code = output.status.code().expect("子进程要有退出码");
    assert_ne!(
        code, 4,
        "{name}: 落进了「未迁移」（发布件里没有 khaen-sound 二进制）"
    );
    let stderr = text(&output.stderr);
    assert!(!stderr.contains("未迁移"), "{name}: 报未迁移：{stderr}");
    assert!(
        !stderr.contains("dev sound 下没有"),
        "{name}: 未被 dev sound 识别：{stderr}"
    );
}

/// ① 17 个名字都在库路径上被识别并执行（发布件里没有外部 khaen-sound，识别不了就等于不存在）。
///
/// 判据用「退出码不是 4 且不报未迁移」而不是「退出码是 0」：`inspect` / `play` / `measure` 不带
/// 参数时旧工具本来就退出 2（用法错误），行为必须逐字保持。
#[test]
fn every_sound_subcommand_is_recognized_in_process() {
    let library = khaen_sound::cli::SUBCOMMANDS;
    assert_eq!(library.len(), 17, "17 个名字：14 个子命令 + help/-h/--help");
    // CLI 的解析表与库的实现表必须是同一份名字（任何一边多一个都会让那个名字落到 2 或 4）。
    for name in library {
        assert!(
            khaen_cli::args::SOUND_SUBCOMMANDS.contains(name),
            "{name} 在库里实现了，但 CLI 的解析表没有它"
        );
        let output = run(&["dev", "sound", name]);
        assert_recognized(name, &output);
    }
}

/// ① `-h` / `--help` / `help`：退出 0，且用法里点名 gate / inspect / play / measure。
///
/// 这条同时对应 `deploy/verify-deploy.sh` 第 1b 项：设备上**执行** `khaen dev sound -h`，
/// 用法里缺任何一个四步名字就判红（AGENTS.md 的出声四步按这些名字写死）。
#[test]
fn help_flags_exit_zero_and_list_the_four_step_subcommands() {
    for flag in ["-h", "--help", "help"] {
        let output = run(&["dev", "sound", flag]);
        assert_eq!(output.status.code(), Some(0), "dev sound {flag} 必须退出 0");
        let stdout = text(&output.stdout);
        for sub in ["gate", "inspect", "play", "measure"] {
            let mentioned = stdout.lines().any(|line| {
                let trimmed = line.trim_start();
                trimmed
                    .strip_prefix("khaen dev sound ")
                    .and_then(|rest| rest.split_whitespace().next())
                    .is_some_and(|word| word == sub)
            });
            assert!(
                mentioned,
                "{flag}: 用法里缺 `khaen dev sound {sub}`：{stdout}"
            );
        }
        assert!(
            stdout.contains("进程内执行"),
            "{flag}: 用法要说清子命令在进程内执行（发布件没有 khaen-sound 二进制）：{stdout}"
        );
    }
}

/// ② 无参数 / 未知子命令：退出码与旧 `khaen-sound` 一致（2 / 2），并说清是哪个名字不认识。
#[test]
fn bare_and_unknown_subcommands_are_usage_errors() {
    let bare = run(&["dev", "sound"]);
    assert_eq!(
        bare.status.code(),
        Some(2),
        "裸调用 = 旧 bin 裸调用（用法错误）"
    );
    assert!(text(&bare.stdout).contains("khaen dev sound"));

    let unknown = run(&["dev", "sound", "bogus"]);
    assert_eq!(unknown.status.code(), Some(2));
    let stderr = text(&unknown.stderr);
    assert!(stderr.contains("dev sound 下没有"), "{stderr}");
    assert!(stderr.contains("bogus"), "{stderr}");
}

/// ③ `gate`：0=允许 / 3=拒绝，判定词与退出码一致，审计行照写（配额统计不能断）。
#[test]
fn gate_keeps_the_old_exit_codes_and_audit_semantics() {
    let dir = temp_dir("gate");
    let audit = dir.join("audit.jsonl");
    let output = Command::new(BIN)
        .args(["dev", "sound", "gate"])
        .env("KHAEN_SOUND_AUDIT", &audit)
        .output()
        .expect("spawn the khaen binary");
    let stdout = text(&output.stdout);
    match output.status.code() {
        Some(0) => assert!(
            stdout.starts_with("ALLOW  "),
            "允许时必须以 ALLOW 开头：{stdout}"
        ),
        Some(3) => assert!(
            stdout.starts_with("DENY   "),
            "拒绝时必须以 DENY 开头：{stdout}"
        ),
        other => panic!("gate 只该退出 0 或 3，实际 {other:?}：{stdout}"),
    }
    let lines = std::fs::read_to_string(&audit).expect("gate 必须写审计行");
    assert!(
        lines.contains("\"action\":\"gate\""),
        "审计行形状变了：{lines}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ③ `inspect`：只读分析，输出必须与旧 `khaen-sound inspect` **逐字一致**（含 SPL 预测行）。
///
/// 迁移前的「兜底实现」缺 SPL 预测、还多一行「（兜底实现：…）」；发布件现在走库实现，
/// 输出与旧 bin 相同——这条断言就是防它退回去。
#[test]
fn inspect_output_matches_the_old_binary_verbatim() {
    let dir = temp_dir("inspect");
    let wav = write_burst_wav(&dir);
    let path = wav.to_str().expect("utf-8 path");
    let output = run(&["dev", "sound", "inspect", path]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        text(&output.stderr)
    );
    let stdout = text(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 6, "旧 bin 的 inspect 恰好 6 行：{stdout}");
    assert_eq!(lines[0], format!("文件        {path}"));
    assert_eq!(lines[1], "格式        1 声道 / 24 bit / 8000 Hz");
    assert_eq!(lines[2], "文件时长    6.00 s");
    assert_eq!(
        lines[3],
        "预测声压    峰值 125.5 dB SPL   （数字峰值 -6.4 dBFS + 链路 131.9 dB；±5 dB）"
    );
    assert_eq!(
        lines[4],
        "最长连续    2.00 s   （20 ms RMS 包络 / 门限 峰值-40 dB / 上限 600 s）"
    );
    assert_eq!(lines[5], "判定        时长合规（还要看时间窗与日配额）");
    // 判定数与库的包络分析必须同源（不许在这里另算一套）。
    let info = khaen_sound::wav::read(&wav).expect("read the fixture");
    let run_s = info.longest_run_s_rel(0.02, -40.0);
    assert!(
        (run_s - 2.0).abs() < 0.01,
        "库判定的连续时长应为 2 s，实际 {run_s}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ③ `status`：只读打印当日配额与时间窗，退出 0。
#[test]
fn status_reports_the_quota_and_the_window() {
    let output = run(&["dev", "sound", "status"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    for needle in ["今日已用", "剩余额度", "审计日志", "时间窗"] {
        assert!(stdout.contains(needle), "status 缺 {needle}：{stdout}");
    }
}

/// ④ 隐藏子命令 `measure-worker`（D-041）不许被这次改动带进 `khaen --help` 或 dev 输出。
#[test]
fn help_still_hides_the_measure_worker() {
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let stdout = text(&help.stdout);
    assert!(
        !stdout.contains("measure-worker"),
        "measure-worker 是隐藏子命令，不许进 `khaen --help`"
    );
    let list = run(&["dev", "list"]);
    assert_eq!(list.status.code(), Some(0));
    assert!(!text(&list.stdout).contains("measure-worker"));
}
