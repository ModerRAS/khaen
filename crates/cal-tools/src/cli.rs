//! `khaen-cal-tools` 组入口：把 13 个离线校准 CLI 收在一个 `khaen dev cal-tools <工具>` 下。
//!
//! 每个工具的实现都在 `crate::tools::*`（旧 `khaen-*` 二进制只是同一份实现的薄壳）；
//! `khaen dev cal-tools <工具> [参数…]` 把 `<工具>` 之后的 argv **逐字**交给对应实现，
//! 输出、退出码与原二进制一致。工具名可写全名（`khaen-sweep`）或去掉 `khaen-` 前缀
//! （`sweep`）。它们全部是离线计算，不打开声卡、不发声。

use std::sync::Mutex;

/// 进程内的 argv 覆盖（由 [`set_args`] 设置；只在单线程 CLI 分派里使用）。
static ARGV_OVERRIDE: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// 当前子工具的参数（不含程序名/工具名）。没有覆盖时回落到真实进程参数。
pub fn argv() -> Vec<String> {
    if let Ok(guard) = ARGV_OVERRIDE.lock() {
        if let Some(args) = guard.as_ref() {
            return args.clone();
        }
    }
    std::env::args().skip(1).collect()
}

/// 设置当前子工具的参数。
pub fn set_args(args: &[String]) {
    if let Ok(mut guard) = ARGV_OVERRIDE.lock() {
        *guard = Some(args.to_vec());
    }
}

/// 清除覆盖（测试/重复分派时用）。
pub fn clear_args() {
    if let Ok(mut guard) = ARGV_OVERRIDE.lock() {
        *guard = None;
    }
}

/// `(旧可执行名, 短名)` 的完整工具表（顺序即 `list` 输出顺序）。
pub const TOOLS: &[(&str, &str)] = &[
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

fn usage() -> String {
    let mut text = String::new();
    text.push_str(
        "khaen dev cal-tools —— 离线校准 CLI 组入口（13 个工具；纯离线，不打开声卡、不发声）\n\n",
    );
    text.push_str("用法：\n  khaen dev cal-tools <工具> [参数…]\n  khaen dev cal-tools list\n  khaen dev cal-tools help\n\n");
    text.push_str("工具（全名 / 短名）：\n");
    for (full, short) in TOOLS {
        text.push_str(&format!("  {full:<24} {short}\n"));
    }
    text.push_str("\n<工具> 后面的参数与该工具旧可执行逐字一致（例如 `khaen dev cal-tools sweep --help`）。\n");
    text
}

/// `khaen dev cal-tools …`：返回工具自己的退出码；组入口自身的用法错误返回 2。
pub fn run(args: &[String]) -> i32 {
    let Some(head) = args.first().map(String::as_str) else {
        print!("{}", usage());
        return 0;
    };
    if matches!(head, "help" | "-h" | "--help") {
        print!("{}", usage());
        return 0;
    }
    if head == "list" {
        for (full, short) in TOOLS {
            println!("{full}\t{short}");
        }
        return 0;
    }
    let rest = &args[1..];
    let short = match head {
        "khaen-single-point" | "single-point" => Some("single-point"),
        "khaen-closed-loop" | "closed-loop" => Some("closed-loop"),
        "khaen-closed-loop-run" | "closed-loop-run" => Some("closed-loop-run"),
        "khaen-plan-levels" | "plan-levels" => Some("plan-levels"),
        "khaen-band-levels" | "band-levels" => Some("band-levels"),
        "khaen-fir-plan" | "fir-plan" => Some("fir-plan"),
        "khaen-scene-plan" | "scene-plan" => Some("scene-plan"),
        "khaen-sweep" | "sweep" => Some("sweep"),
        "khaen-cal-step" | "cal-step" => Some("cal-step"),
        "khaen-cal-metrics" | "cal-metrics" => Some("cal-metrics"),
        "khaen-cal-plant" | "cal-plant" => Some("cal-plant"),
        "khaen-level-ramp" | "level-ramp" => Some("level-ramp"),
        "khaen-render-levels" | "render-levels" => Some("render-levels"),
        _ => None,
    };
    let Some(short) = short else {
        eprintln!("khaen dev cal-tools: 不认识的工具 {head:?}\n");
        eprint!("{}", usage());
        return 2;
    };
    let code: u8 = match short {
        "single-point" => crate::tools::single_point::run(rest),
        "closed-loop" => crate::tools::closed_loop::run(rest),
        "closed-loop-run" => crate::tools::closed_loop_run::run(rest),
        "plan-levels" => crate::tools::plan_levels::run(rest),
        "band-levels" => crate::tools::band_levels::run(rest),
        "fir-plan" => crate::tools::fir_plan::run(rest),
        "scene-plan" => crate::tools::scene_plan::run(rest),
        "sweep" => crate::tools::sweep::run(rest),
        "cal-step" => crate::tools::cal_step_tool::run(rest),
        "cal-metrics" => crate::tools::cal_metrics::run(rest),
        "cal-plant" => crate::tools::cal_plant::run(rest),
        "level-ramp" => crate::tools::level_ramp::run(rest),
        "render-levels" => crate::tools::render_levels::run(rest),
        _ => unreachable!("短名来自上面的匹配"),
    };
    i32::from(code)
}
