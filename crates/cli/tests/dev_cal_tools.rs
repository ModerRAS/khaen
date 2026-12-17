//! `khaen dev cal-tools`：13 个离线校准 CLI 收在组入口下，在 `khaen` 进程内走库入口（D-040）。
//! 只跑 help/list、缺参用法与临时 sweep WAV；不打开声卡。

use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_khaen");
const TOOLS: &[(&str, &str)] = &[
    ("khaen-single-point", "single-point"),
    ("khaen-closed-loop", "closed-loop"),
    ("khaen-closed-loop-run", "closed-loop-run"),
    ("khaen-plan-levels", "plan-levels"),
    ("khaen-band-levels", "band-levels"),
    ("khaen-fir-plan", "fir-plan"),
    ("khaen-scene-plan", "scene-plan"),
    ("khaen-sweep", "sweep"),
    ("khaen-cal-step", "cal-step"),
    ("khaen-cal-metrics", "cal-metrics"),
    ("khaen-cal-plant", "cal-plant"),
    ("khaen-level-ramp", "level-ramp"),
    ("khaen-render-levels", "render-levels"),
];

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().expect("spawn khaen")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn dev_cal_tools_group_help_and_list_cover_all_thirteen_tools() {
    let help = run(&["dev", "cal-tools", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    let stdout = text(&help.stdout);
    assert!(stdout.contains("khaen dev cal-tools"), "stdout: {stdout}");
    for (full, short) in TOOLS {
        assert!(
            stdout.contains(full) && stdout.contains(short),
            "missing {full}/{short}: {stdout}"
        );
    }
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");

    let bare = run(&["dev", "cal-tools"]);
    assert_eq!(bare.status.code(), Some(0));
    assert_eq!(text(&bare.stdout), stdout);

    let list = run(&["dev", "cal-tools", "list"]);
    assert_eq!(list.status.code(), Some(0));
    let listing = text(&list.stdout);
    let rows: Vec<&str> = listing.lines().collect();
    assert_eq!(rows.len(), TOOLS.len(), "listing: {listing}");
    for (full, short) in TOOLS {
        assert!(
            rows.contains(&format!("{full}\t{short}").as_str()),
            "missing {full}: {listing}"
        );
    }
}

#[test]
fn dev_cal_tools_forwards_tool_argv_without_rewriting() {
    let short = run(&["dev", "cal-tools", "sweep", "--help"]);
    let full = run(&["dev", "cal-tools", "khaen-sweep", "--help"]);
    assert_eq!(short.status.code(), Some(2));
    assert_eq!(full.status.code(), Some(2));
    assert_eq!(short.stdout, full.stdout);
    assert_eq!(short.stderr, full.stderr);
    let err = text(&short.stderr);
    assert!(err.contains("khaen-sweep: E_USAGE"), "stderr: {err}");
    assert!(!err.contains("未迁移"), "stderr: {err}");

    let step = run(&["dev", "cal-tools", "cal-step", "--help"]);
    assert_eq!(step.status.code(), Some(0));
    assert!(
        text(&step.stdout).contains("khaen-cal-step"),
        "stdout: {}",
        text(&step.stdout)
    );

    let missing = run(&["dev", "cal-tools", "single-point"]);
    assert_eq!(missing.status.code(), Some(2));
    let err = text(&missing.stderr);
    assert!(err.contains("E_USAGE"), "stderr: {err}");
    assert!(err.contains("missing --scene"), "stderr: {err}");
}

#[test]
fn dev_cal_tools_sweep_runs_in_process_and_writes_the_wav() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "khaen-dev-cal-tools-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let out = dir.join("sweep.wav");
    let out_s = out.to_string_lossy().into_owned();
    let result = run(&[
        "dev",
        "cal-tools",
        "sweep",
        "--out",
        &out_s,
        "--rate",
        "48000",
        "--channels",
        "1",
        "--amplitude-db",
        "-12",
        "--lead",
        "0",
        "--gap",
        "0",
        "--tail",
        "0",
        "--segment",
        "0.1:1000:2000",
    ]);
    let stdout = text(&result.stdout);
    let stderr = text(&result.stderr);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stdout: {stdout}; stderr: {stderr}"
    );
    assert!(stdout.contains("\"ok\":true"), "stdout: {stdout}");
    assert!(
        stdout.contains("\"tool\":\"khaen-sweep\""),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("\"frames\":4800"), "stdout: {stdout}");
    let wav = std::fs::read(&out).expect("sweep wav");
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(wav.len(), 14_444, "header 44 + 4800 frames * 3 bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dev_cal_tools_unknown_tool_is_a_usage_error_and_list_reports_migrated() {
    let unknown = run(&["dev", "cal-tools", "bogus-tool"]);
    assert_eq!(unknown.status.code(), Some(2));
    let err = text(&unknown.stderr);
    assert!(err.contains("不认识的工具 \"bogus-tool\""), "stderr: {err}");
    assert!(err.contains("khaen dev cal-tools"), "stderr: {err}");
    assert!(!err.contains("未迁移"), "stderr: {err}");

    let list = run(&["dev", "list"]);
    assert_eq!(list.status.code(), Some(0));
    let stdout = text(&list.stdout);
    assert!(
        stdout.contains("已接入口：`khaen dev cal-tools <工具> [参数…]`"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("未迁移"), "stdout: {stdout}");
}
