//! `khaen-measure` 的命令行实现（库形态）：一份代码、两个入口。
//!
//! 为什么放进库里（D-041）：发布件只装 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个
//! 可执行（D-040），测量 worker 必须是 **`khaen` 的隐藏子命令**，不能再多出第 4 个可执行。
//! 因此 `khaen measure-worker …` 直接调用本模块，而不是 shell out 一个 `khaen-measure`。
//! 两个入口（旧的 `khaen-measure` bin 与 `khaen measure-worker`）走同一份 argv 解析与
//! 执行代码——不存在「worker 与旧 bin 行为漂移」的第二真相源。
//!
//! **行为逐字不变**（参数、输出、退出码、JSON 都不许改）：本模块由 `src/main.rs` 原文搬迁，
//! 只多了一层 [`run`] / [`exit_code`] 包装；`main.rs` 现在只是薄壳。
//!
//! 子命令：
//!   plan      只打印计划（不碰设备、不发声）
//!   gate      只做闸门前置检查（不发声），退出码 0 允许 / 3 拒绝
//!   snapshot  只读设备状态快照（CueMix / ALSA），写成一个文本文件
//!   run       真正测量。必须显式给 --execute 才会发声；--dry-run synth 用合成数据验证链路
//!   measure   daemon 的测量 worker（D-038/D-041）：独占 ALSA、逐通道播放扫频并录回，
//!             写 capture/ch<ch>.wav + tool-receipt.json。见 [crate::measure]。
//!
//! 为什么 run 要额外要一个 --execute：默认动作是「打印计划 + 闸门结论」。2026-12-09 的事故是
//! 「以为不出声其实出了声」，所以任何会发声的路径都必须显式写出来；多打一个参数比误响一次便宜。
/// 执行一次命令行，返回 `ExitCode`（`main.rs` 与 `khaen measure-worker` 的入口）。
///
/// 为什么不叫 `khaen_measure::run`：crate 根已有 `run::run`（`pub use run::{run, …}`，
/// 真测量流程）。同名会遮蔽那条公共 API，也会让「CLI 入口」和「测量流程」两个概念混在一起；
/// 因此这里用 `cli::run`，语义明确。
pub fn run<I>(args: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = String>,
{
    std::process::ExitCode::from(exit_code(args))
}

/// 执行一次命令行，返回退出码（0..=4；`khaen measure-worker` 需要原样把它交给进程）。
///
/// 与旧 `khaen-measure` bin 的退出码逐字一致：0 全部通过 / 1 有失败组 / 2 用法或配置错误 /
/// 3 被闸门拒绝 / 4 运行错误。
pub fn exit_code<I>(args: I) -> u8
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    let code = execute(&args);
    // execute 的每条路径都只返回 0..=4；越界只可能是新代码写错，按用法错误收口。
    u8::try_from(code).unwrap_or(2)
}

use std::path::PathBuf;

use crate::device::{DeviceSnapshot, SnapshotConfig};
use crate::emit::{default_sound_bin, Emitter, SoundMeasureEmitter, SoundPlayEmitter};
use crate::json::Json;
use crate::log::Log;
use crate::plan::{Plan, PlanOptions};
use crate::preflight;
use crate::run::{self, RunConfig};
use crate::sweep::SweepSpec;
use crate::synth::{SynthConfig, SynthEmitter};

pub const USAGE: &str = "khaen-measure —— 多点多麦测量编排（Python run_p5.py 的 Rust 移植）

用法:
  khaen-measure plan     [计划/扫频选项]                     只打印计划，不碰设备
  khaen-measure gate     [计划/扫频选项] [--used-s N]        只查闸门（0 允许 / 3 拒绝）
  khaen-measure snapshot --out DIR [--no-cuemix] [--no-amixer]
  khaen-measure run      --outdir DIR (--execute | --dry-run synth) [选项]
  khaen-measure measure  --project ID --output-dir DIR --audible [选项]   （daemon 的 worker；见 measure --help）

计划/扫频选项:
  --config FILE         JSON 覆盖 speakers/positions/setups/mics/streams/lis
  --channels 0,1,2      只测这些 MOTU 播放通道
  --names L,R,SUB       给喇叭改显示名（数量必须一致）
  --mics UMIK-1         只用这些麦
  --lis 2.5,3.0,1.2     听音位绝对坐标（米）
  --sweep-T 5.0         扫频时长（秒；上限 10）
  --lead 1.5 --tail 1.5 采集窗前/后静音（秒）
  --min-gap 2.0         两次发声之间的强制静音（秒）
  --f-max 1000          H 的频率上限（Hz；0 = 全带）
  --peak-min 0.05 --snr-min 30
  --no-keep-raw         不保留原始采集

run 的出口:
  --execute             真的发声（必须显式给）
  --emitter measure     走 khaen-sound measure（默认：闸门+审计+双流采集）
  --emitter play        自己 arecord（MOTU 大缓冲）+ khaen-sound play（闸门+审计）
  --sound-bin PATH      khaen-sound 路径（默认 $KHAEN_SOUND_BIN 或 PATH）
  --dry-run synth       用合成真值造假采集，不碰设备
  --device DEV          覆盖播放设备（play 出口用）

退出码: 0 全部通过 / 1 有失败组 / 2 用法或配置错误 / 3 被闸门拒绝 / 4 运行错误
";

fn execute(args: &[String]) -> i32 {
    let Some(command) = args.first().map(String::as_str) else {
        eprint!("{USAGE}");
        return 2;
    };
    match command {
        "plan" => cmd_plan(&args[1..]),
        "gate" => cmd_gate(&args[1..]),
        "snapshot" => cmd_snapshot(&args[1..]),
        "run" => cmd_run(&args[1..]),
        // daemon 的真实测量 worker（D-038/D-041）：实现在 crate::measure（真设备 / fake 后端共用
        // 同一条「采集字节 -> WAV -> 回执」链路）。
        "measure" => crate::measure::cmd(&args[1..]),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            0
        }
        other => {
            eprintln!("未知子命令: {other}\n");
            eprint!("{USAGE}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// 参数解析（手写，零依赖；与 crates/sound-tool 的风格一致）
// ---------------------------------------------------------------------------

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|item| item == name)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|item| item == name)
}

fn opt_f64(args: &[String], name: &str, default: f64) -> Result<f64, String> {
    match opt(args, name) {
        None => Ok(default),
        Some(text) => text
            .parse::<f64>()
            .map_err(|_| format!("{name} 需要数字，实际 {text:?}")),
    }
}

fn opt_usize(args: &[String], name: &str, default: usize) -> Result<usize, String> {
    match opt(args, name) {
        None => Ok(default),
        Some(text) => text
            .parse::<usize>()
            .map_err(|_| format!("{name} 需要整数，实际 {text:?}")),
    }
}

fn list_of(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn list_of_usize(text: &str, name: &str) -> Result<Vec<usize>, String> {
    list_of(text)
        .iter()
        .map(|item| {
            item.parse::<usize>()
                .map_err(|_| format!("{name} 里有非整数 {item:?}"))
        })
        .collect()
}

struct Parsed {
    plan: Plan,
    sweep: SweepSpec,
    run: RunConfig,
    config_path: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let sweep = SweepSpec {
        f1: opt_f64(args, "--f1", 20.0)?,
        f2: opt_f64(args, "--f2", 20_000.0)?,
        seconds: opt_f64(args, "--sweep-T", 5.0)?,
        fade_s: opt_f64(args, "--fade", 0.01)?,
        amp_db: opt_f64(args, "--amp-db", -24.0)?,
    };
    let config_path = opt(args, "--config").map(PathBuf::from);
    let config = match &config_path {
        None => None,
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读不了 {}: {error}", path.display()))?;
            Some(Json::parse(&text).map_err(|error| format!("{}: {error}", path.display()))?)
        }
    };
    let lis = match opt(args, "--lis") {
        None => None,
        Some(text) => {
            let items = list_of(text);
            if items.len() != 3 {
                return Err("--lis 需要 3 个分量（x,y,z）".to_string());
            }
            let mut out = [0.0f64; 3];
            for (index, item) in items.iter().enumerate() {
                out[index] = item
                    .parse::<f64>()
                    .map_err(|_| format!("--lis 分量不是数字：{item:?}"))?;
            }
            Some(out)
        }
    };
    let options = PlanOptions {
        channels: match opt(args, "--channels") {
            None => None,
            Some(text) => Some(list_of_usize(text, "--channels")?),
        },
        names: opt(args, "--names").map(list_of),
        mics: opt(args, "--mics").map(list_of),
        lis,
        config,
        peak_min: match opt(args, "--peak-min") {
            None => None,
            Some(_) => Some(opt_f64(args, "--peak-min", 0.05)?),
        },
        snr_min: match opt(args, "--snr-min") {
            None => None,
            Some(_) => Some(opt_f64(args, "--snr-min", 30.0)?),
        },
    };
    let plan = Plan::build(&options).map_err(|error| error.to_string())?;
    let run = RunConfig {
        outdir: PathBuf::from(opt(args, "--outdir").unwrap_or("khaen-measure-out")),
        sweep,
        lead_s: opt_f64(args, "--lead", 1.5)?,
        tail_s: opt_f64(args, "--tail", 1.5)?,
        min_gap_s: opt_f64(args, "--min-gap", 2.0)?,
        max_burst_s: opt_f64(args, "--max-burst-s", 10.0)?,
        nfft: opt_usize(args, "--nfft", crate::plan::N_FFT)?,
        f_max_hz: opt_f64(args, "--f-max", 1_000.0)?,
        keep_raw: !flag(args, "--no-keep-raw"),
    };
    Ok(Parsed {
        plan,
        sweep,
        run,
        config_path,
    })
}

// ---------------------------------------------------------------------------
// plan
// ---------------------------------------------------------------------------

fn cmd_plan(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let estimate = parsed.plan.estimate(
        parsed.run.sweep.seconds,
        parsed.run.lead_s,
        parsed.run.tail_s,
        parsed.run.min_gap_s,
    );
    print!("{}", parsed.plan.render(Some(&estimate)));
    println!();
    println!(
        "{}",
        preflight::describe(
            preflight::now_epoch(),
            estimate.burst_s,
            estimate.audible_total_s
        )
    );
    if let Some(path) = parsed.config_path {
        println!("配置来源：{}", path.display());
    }
    println!("（只打印计划：未碰设备、未发声、未写任何文件）");
    0
}

// ---------------------------------------------------------------------------
// gate
// ---------------------------------------------------------------------------

fn cmd_gate(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let estimate = parsed.plan.estimate(
        parsed.run.sweep.seconds,
        parsed.run.lead_s,
        parsed.run.tail_s,
        parsed.run.min_gap_s,
    );
    let burst_s = parsed.sweep.burst_s();
    let used_today_s = match opt(args, "--used-s") {
        Some(text) => match text.parse::<f64>() {
            Ok(value) => value,
            Err(_) => {
                eprintln!("--used-s 需要数字");
                return 2;
            }
        },
        None => khaen_sound::gate::Audit::from_env().used_today_s(),
    };
    let now = preflight::now_epoch();
    println!(
        "{}",
        preflight::describe(now, burst_s, estimate.audible_total_s)
    );
    println!("今日已用 {used_today_s:.0} s（审计日志）");
    match preflight::preflight(now, used_today_s, burst_s, estimate.audible_total_s) {
        Ok(()) => {
            println!(
                "ALLOW  整轮 {} 次 x {burst_s:.2} s 现在可以开始",
                estimate.bursts
            );
            0
        }
        Err(deny) => {
            println!("DENY   原因: {deny}");
            3
        }
    }
}

// ---------------------------------------------------------------------------
// snapshot（只读）
// ---------------------------------------------------------------------------

fn cmd_snapshot(args: &[String]) -> i32 {
    let outdir = PathBuf::from(opt(args, "--out").unwrap_or("khaen-measure-out"));
    if let Err(error) = std::fs::create_dir_all(&outdir) {
        eprintln!("建目录 {}: {error}", outdir.display());
        return 2;
    }
    let mut config = SnapshotConfig::new(&outdir);
    if flag(args, "--no-cuemix") {
        config.cuemix = None;
    }
    if flag(args, "--no-amixer") {
        config.amixer_enabled = false;
    }
    if let Some(client) = opt(args, "--cuemix-client") {
        if let Some(cuemix) = config.cuemix.as_mut() {
            cuemix.client = PathBuf::from(client);
        }
    }
    println!("设备状态快照（**只读**，不写任何设备状态）");
    let snapshot = DeviceSnapshot::take(&config);
    print!("{}", snapshot.describe());
    match crate::device::leftover_audio_processes() {
        Ok(processes) if processes.is_empty() => println!("  无 aplay/arecord 残留进程"),
        Ok(processes) => println!("  !! 仍有音频进程残留：{processes:?}"),
        Err(error) => println!("  （残留进程检查跳过：{error}）"),
    }
    let path = outdir.join("device_state.txt");
    let text = format!(
        "khaen-measure snapshot（只读）\ntaken_epoch_s = {}\n{}",
        snapshot.taken_epoch_s,
        snapshot.describe()
    );
    if let Err(error) = std::fs::write(&path, text) {
        eprintln!("写 {}: {error}", path.display());
        return 2;
    }
    println!("已写 {}", path.display());
    0
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

fn cmd_run(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let estimate = parsed.plan.estimate(
        parsed.run.sweep.seconds,
        parsed.run.lead_s,
        parsed.run.tail_s,
        parsed.run.min_gap_s,
    );
    print!("{}", parsed.plan.render(Some(&estimate)));

    let dry_run_synth = match opt(args, "--dry-run") {
        None => false,
        Some("synth") => true,
        Some(other) => {
            eprintln!("--dry-run 只支持 synth（实际 {other:?}）");
            return 2;
        }
    };
    let execute = flag(args, "--execute");
    if !execute && !dry_run_synth {
        println!();
        println!("没有 --execute，也没有 --dry-run synth：只打印计划，不发声。");
        println!(
            "{}",
            preflight::describe(
                preflight::now_epoch(),
                parsed.sweep.burst_s(),
                estimate.audible_total_s
            )
        );
        return 2;
    }

    let outdir = parsed.run.outdir.clone();
    if let Err(error) = std::fs::create_dir_all(&outdir) {
        eprintln!("建目录 {}: {error}", outdir.display());
        return 2;
    }
    let log_path = outdir.join("run_log.txt");
    let mut log = match Log::to_file(&log_path) {
        Ok(log) => log,
        Err(error) => {
            eprintln!("写 {}: {error}", log_path.display());
            return 2;
        }
    };
    log.line(&format!(
        "khaen-measure 启动（{}）",
        if dry_run_synth {
            "合成 dry-run"
        } else {
            "真测"
        }
    ));
    log.line(&format!(
        "计划：{} 只喇叭 x {} 个位置 x {} 只麦；预计发声 {} 次、累计可听 {:.1} s",
        parsed.plan.speakers.len(),
        parsed.plan.positions.len(),
        parsed.plan.mics.len(),
        estimate.bursts,
        estimate.audible_total_s
    ));

    let mut emitter: Box<dyn Emitter> = if dry_run_synth {
        Box::new(SynthEmitter::new(
            &parsed.plan,
            &parsed.sweep,
            SynthConfig {
                lead_s: parsed.run.lead_s,
                tail_s: parsed.run.tail_s,
                ..SynthConfig::default()
            },
        ))
    } else {
        // 真测：先过闸门前置检查（更严，不替代二进制里的闸门）
        let now = preflight::now_epoch();
        let used_today_s = khaen_sound::gate::Audit::from_env().used_today_s();
        let burst_s = parsed.sweep.burst_s();
        if let Err(deny) =
            preflight::preflight(now, used_today_s, burst_s, estimate.audible_total_s)
        {
            log.line(&format!("闸门拒绝：{deny}"));
            eprintln!("闸门拒绝：{deny}");
            return 3;
        }
        log.line(&format!(
            "闸门前置检查通过：{}",
            preflight::describe(now, burst_s, estimate.audible_total_s)
        ));
        let bin = opt(args, "--sound-bin")
            .map(PathBuf::from)
            .unwrap_or_else(default_sound_bin);
        match opt(args, "--emitter").unwrap_or("measure") {
            "measure" => Box::new(SoundMeasureEmitter::new(bin, parsed.plan.streams.clone())),
            "play" => Box::new(SoundPlayEmitter::new(
                bin,
                parsed.plan.streams.clone(),
                "arecord",
                opt(args, "--device").map(str::to_string),
            )),
            other => {
                eprintln!("--emitter 只支持 measure / play（实际 {other:?}）");
                return 2;
            }
        }
    };
    log.line(&format!("出口：{}", emitter.describe()));

    // 设备状态：**测量前**只读快照（没有任何写入路径，快照只用于事后核对）
    let snapshot_config = SnapshotConfig {
        cuemix: if dry_run_synth || flag(args, "--no-cuemix") {
            None
        } else {
            Some(crate::device::CuemixConfig {
                client: opt(args, "--cuemix-client")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/usr/local/lib/khaen/cuemix_client.py")),
                ..crate::device::CuemixConfig::default()
            })
        },
        amixer_enabled: !dry_run_synth && !flag(args, "--no-amixer"),
        ..SnapshotConfig::new(outdir.join("captures"))
    };
    let before = DeviceSnapshot::take(&snapshot_config);
    log.line("测量前设备状态（只读快照）：");
    for line in before.describe().lines() {
        log.line(line);
    }

    let result = run::run(&parsed.plan, &parsed.run, emitter.as_mut(), &mut log);

    // 收尾：再拍一次快照并比对（只报告，不写回任何设备状态）
    let after = DeviceSnapshot::take(&snapshot_config);
    let comparison = crate::device::compare(&before, &after);
    log.line("");
    log.line(&"=".repeat(70));
    log.line("收尾：设备状态比对（只读，不写回）");
    log.line(&"=".repeat(70));
    for line in comparison.render().lines() {
        log.line(line);
    }
    match crate::device::leftover_audio_processes() {
        Ok(processes) if processes.is_empty() => log.line("  无 aplay/arecord 残留进程"),
        Ok(processes) => log.line(&format!("  !! 仍有音频进程残留：{processes:?}")),
        Err(error) => log.line(&format!("  （残留进程检查跳过：{error}）")),
    }
    log.line(&format!(
        "  结论：{}",
        if comparison.ok() {
            "设备状态与测量前一致（未写入）"
        } else {
            "有差异，见上（需要人工确认！）"
        }
    ));

    let measurement = match result {
        Ok(measurement) => measurement,
        Err(error) => {
            log.line(&format!("运行失败：{error}"));
            eprintln!("运行失败：{error}");
            return 4;
        }
    };
    log.line("");
    log.line(&"=".repeat(70));
    log.line("汇总");
    log.line(&"=".repeat(70));
    for line in run::summarize(&parsed.plan, &measurement).lines() {
        log.line(line);
    }
    if !comparison.ok() {
        return 1;
    }
    if measurement.failed_groups().is_empty() {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// 入口契约（旧 bin 的行为，逐字保留）：`--help` = 0；无参数 / 未知子命令 = 2。
    ///
    /// 这条测试是「搬进库时没改行为」的锚：`khaen measure-worker` 走的就是这两个函数。
    #[test]
    fn exit_codes_match_the_legacy_binary() {
        for help in [["--help"], ["-h"], ["help"]] {
            assert_eq!(exit_code(argv(&help)), 0, "{help:?}");
        }
        assert_eq!(exit_code(argv(&[])), 2);
        assert_eq!(exit_code(argv(&["bogus"])), 2);
    }

    /// `run`（ExitCode 形态）与 `exit_code`（u8 形态）必须同源：两个入口不许各算一遍。
    #[test]
    fn run_wraps_the_same_exit_codes() {
        assert_eq!(run(argv(&["--help"])), std::process::ExitCode::SUCCESS);
        assert_eq!(run(argv(&[])), std::process::ExitCode::from(2));
        assert_eq!(run(argv(&["bogus"])), std::process::ExitCode::from(2));
    }

    /// 用法文本要列出全部子命令（搬动代码时最容易丢的那部分）。
    #[test]
    fn usage_lists_every_subcommand() {
        for subcommand in ["plan", "gate", "snapshot", "run", "measure"] {
            assert!(USAGE.contains(subcommand), "用法里缺 {subcommand}");
        }
        assert!(USAGE.contains("退出码"), "用法里要写明退出码");
    }
}
