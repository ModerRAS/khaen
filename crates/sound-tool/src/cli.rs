//! `khaen-sound` 的命令行实现（库形态）：一份代码、两个入口。
//!
//! # 为什么在库里（D-040）
//!
//! 发布件 `/opt/khaen/current/bin` 只装 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个
//! 可执行（D-040），`khaen-sound` 不再分发；但它那 17 个子命令仍是工作区 AGENTS.md §5.1 出声
//! 四步的契约名。于是实现搬进库：`khaen dev sound …` 在 **`khaen` 进程内**直接调用本模块
//! （`crates/cli/src/dev.rs`），发布件里不新增第 4 个可执行；旧 `khaen-sound` bin 变成薄壳
//! （`src/main.rs`），两个入口共用这一份代码，不存在「发布件与工作区行为漂移」的第二真相源。
//!
//! **行为逐字不变**：参数表、输出文本、退出码、闸门判定与审计行都由旧 `src/main.rs` 原文
//! 搬迁而来，只多了一层 [`run`] / [`exit_code`] 包装和子命令表 [`SUBCOMMANDS`]。
//!
//! # 为什么要有这个工具（2026-12-09）
//!
//! 那天 13:32，一次本想「不出声」的自检实际把 39 s 文件（其中扫频 21 s）推给了功放。
//! 根因是设备上跑的是旧脚本、模块级直接 `sys.exit(main())`，调用方用字符串替换去
//! 「禁用入口」没命中，等于原样执行。脚本层的守卫靠自觉，靠不住。
//!
//! 所以把关卡做进二进制：任何要开 ALSA 播放设备的动作都必须先过 [`gate::check`]，判定常量
//! 编译进程序，不接受环境变量放宽，也不提供 `--force`。
//! 每一次尝试（允许或拒绝）都写进审计日志，事后能直接回答「什么时候响过、响了多久」。
//!
//! # 子命令
//!
//! `gate` `inspect` `status` `log` `play` `measure` `campaign` `music` `decay`
//! `banddecay` `abkick` `modelerr` `music-ab` `lab`，以及 `help` / `-h` / `--help`。

use crate::gate::{self, Audit, Deny};
use crate::wav;
use std::process::Command;

/// 库实现覆盖的子命令名（含帮助名）：**名字一个都不许改**——工作区 AGENTS.md §5.1 的出声
/// 四步按这些名字写死，改名即失效。
///
/// `crates/cli` 用它判断一条 `khaen dev sound …` 该走库（进程内）还是退回外部
/// `khaen-sound` 二进制；发布件里没有那个二进制，因此库不认识的名字只能如实报未迁移（4）。
///
/// 这张表与 `execute` 的 `match` 必须一致：测试
/// `every_known_subcommand_is_dispatched` 逐个名字跑 bin，断言没有任何一个落进
/// 「未知子命令」分支。
pub const SUBCOMMANDS: &[&str] = &[
    "gate",
    "inspect",
    "status",
    "log",
    "play",
    "measure",
    "campaign",
    "music",
    "decay",
    "banddecay",
    "abkick",
    "modelerr",
    "music-ab",
    "lab",
    "help",
    "-h",
    "--help",
];

/// 本库是否实现该子命令（`khaen dev sound` 的库/外部两条路的分界）。
pub fn implements(sub: &str) -> bool {
    SUBCOMMANDS.contains(&sub)
}

/// 执行一次命令行，返回退出码（0 成功 / 1 运行失败 / 2 用法错误 / 3 闸门拒绝）。
///
/// 与旧 `khaen-sound` bin 的退出码逐字一致。`khaen dev sound …` 需要的是 `i32`
/// （CLI 的 `dispatch` 返回 `i32`），所以单独留这个入口，不强迫调用方再包一层。
pub fn exit_code<I>(args: I) -> i32
where
    I: IntoIterator<Item = String>,
{
    execute(&args.into_iter().collect::<Vec<_>>())
}

/// 执行一次命令行，返回 [`std::process::ExitCode`]（`src/main.rs` 薄壳的入口）。
pub fn run<I>(args: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = String>,
{
    // execute 的每条路径都只返回 0..=3；越界只可能是新代码写错，按用法错误收口。
    std::process::ExitCode::from(u8::try_from(exit_code(args)).unwrap_or(2))
}

const DEFAULT_OUT_DEV: &str = "hw:CARD=UltraLitemk5";
const DEFAULT_MIC_DEV: &str = "hw:CARD=U18dB";
/// 包络窗口：20 ms（50 Hz 正好一个周期，RMS 平稳）。
const ENV_WINDOW_S: f64 = 0.02;
/// 包络门限：**相对本文件峰值** −40 dB。低于它算静音。
///
/// 2026-12-12 修正：原来是相对满量程的 0.01（−37 dBFS），
/// 于是被 `--gain-db` 压到 −52 dBFS 的文件整段被判成静音，run_s = 0，
/// 连续时长与日配额一起失效。判据必须相对内容，不能相对满量程。
const ENV_THRESHOLD_REL_DB: f64 = -40.0;
/// 渲染电平上限（dBFS）。
///
/// 2026-12-09 教训：那天我把播放文件归一化到峰值 0.90（-0.9 dBFS），
/// 比用户惯用的电平高了二十多 dB，MOTU 输入直接被打到满量程（137 个样本顶住），
/// 现场听得见削波。用户明确：正常应该设 -24 或 -30 dBFS。
/// 所以把上限做进闸门，超过就拒绝，不依赖每次记得。
const MAX_PEAK_DBFS: f64 = -24.0;

/// 声压级校准：数字峰值 dBFS + 本常数 = 麦克风峰值 dB SPL。
///
/// 标定（2026-12-12，N150 + MOTU + Umik-1，五路 [0,1,2,3,7]，同一天三次一致）：
///   −52.0 dBFS → 79.7 dB SPL；−56.5 dBFS → 75.5 dB SPL ⇒ 131.7 / 132.0
/// 取 131.9。**不确定度 ±5 dB**：同一天 09:04 与 09:11 之间同一条基线差过 5.5 dB
/// （模拟侧状态变化），所以这个数只用于"播放前预警"，不参与闸门判定。
/// 校准变了就重测这两个点再改这个数，别拍脑袋。
const CHAIN_GAIN_DB: f64 = 131.9;

/// 文件数字峰值（dBFS）→ 预测麦克风峰值（dB SPL）。
fn predict_spl(peak_dbfs: f64) -> f64 {
    peak_dbfs + CHAIN_GAIN_DB
}

fn usage() {
    eprintln!(
        "khaen-sound —— 设备出声唯一入口（受时间窗、连续时长、日配额三重限制）

用法:
  khaen-sound gate                             检查现在能不能出声（不出声，退出码 0/3）
  khaen-sound inspect <WAV>                    看文件响多久、最长连续几秒（不播放）
  khaen-sound status                           看今日已用配额
  khaen-sound play <WAV> [--device DEV] [--dry-run]
  khaen-sound measure --wav <WAV> --out <DIR> --tag <NAME>
                      [--lead 2.5] [--tail 3.5] [--gain-db 0] [--dry-run]
  khaen-sound campaign [--wav-dir DIR] [--out DIR] [--schemes a,b,c]
                       [--gain-db 0] [--pause 3] [--runsheet JSON]
                       （一次跑完整套方案：逐条 measure + 末尾自动 bench-compare）
  khaen-sound log [--since YYYY-MM-DD] [--last N]

规则（编译进二进制，无法用环境变量放宽）:
  时段  工作日 09:00-11:00、15:00-17:00（UTC+8）；周末全天禁止
  连续  单次播放最长连续有声 {:.0} 秒（按包络判定，不是文件时长）
  日额  每天累计 {:.0} 秒
审计  $KHAEN_SOUND_AUDIT，默认 /var/lib/khaen-sound/audit.jsonl",
        gate::MAX_CONTINUOUS_S,
        gate::DAILY_BUDGET_S
    );
}

fn execute(args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        return 2;
    };
    match cmd {
        "gate" => cmd_gate(),
        "inspect" => cmd_inspect(&args[1..]),
        "status" => cmd_status(),
        "log" => cmd_log(&args[1..]),
        "play" => cmd_play(&args[1..]),
        "measure" => cmd_measure(&args[1..]),
        "campaign" => cmd_campaign(&args[1..]),
        "music" => cmd_music(&args[1..]),
        "decay" => cmd_decay(&args[1..]),
        "banddecay" => cmd_banddecay(&args[1..]),
        "abkick" => cmd_abkick(&args[1..]),
        "modelerr" => cmd_modelerr(&args[1..]),
        "music-ab" => cmd_music_ab(&args[1..]),
        "lab" => khaen_sound_lab::run(&args[1..]),
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        _ => {
            eprintln!("未知子命令: {cmd}");
            usage();
            2
        }
    }
}

fn opt_f64_opt(args: &[String], name: &str) -> Option<f64> {
    opt(args, name).and_then(|v| v.parse::<f64>().ok())
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn positional(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with("--") {
            // 无值开关只占一个位置，否则会把后面的参数一起吃掉
            let takes_value = !matches!(a, "--dry-run");
            i += if takes_value { 2 } else { 1 };
            continue;
        }
        out.push(a);
        i += 1;
    }
    out
}

fn opt_f64(args: &[String], name: &str, default: f64) -> f64 {
    opt(args, name)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// 打印判定结论。返回 0 允许 / 3 拒绝。
fn cmd_gate() -> i32 {
    let now = gate::now_epoch();
    let audit = Audit::from_env();
    let used = audit.used_today_s();
    let head = format!(
        "现在 {}，今日已用 {:.0}/{:.0} 秒",
        gate::fmt_local(now),
        used,
        gate::DAILY_BUDGET_S
    );
    match gate::check_window(now) {
        Ok(()) => {
            println!("ALLOW  {head}");
            let _ = audit.append("gate", "-", &extra("allowed", "-", 0.0, ""));
            0
        }
        Err(d) => {
            println!("DENY   {head}");
            println!("       原因: {d}");
            let _ = audit.append("gate", "-", &extra("denied", "-", 0.0, &d.to_string()));
            3
        }
    }
}

/// 只读分析：不播放、不录音，因此不过闸门，随时可跑。
fn cmd_inspect(args: &[String]) -> i32 {
    let pos = positional(args);
    let Some(path) = pos.first() else {
        eprintln!("用法: khaen-sound inspect <WAV>");
        return 2;
    };
    let w = match wav::read(std::path::Path::new(path)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s_rel(ENV_WINDOW_S, ENV_THRESHOLD_REL_DB);
    println!("文件        {path}");
    println!(
        "格式        {} 声道 / {} bit / {} Hz",
        w.channels, w.bits, w.sample_rate
    );
    println!("文件时长    {:.2} s", w.duration_s());
    println!(
        "预测声压    峰值 {:.1} dB SPL   （数字峰值 {:.1} dBFS + 链路 {:.1} dB；±5 dB）",
        predict_spl(20.0 * (w.peak_abs() as f64).max(1e-12).log10()),
        20.0 * (w.peak_abs() as f64).max(1e-12).log10(),
        CHAIN_GAIN_DB
    );
    println!(
        "最长连续    {:.2} s   （{:.0} ms RMS 包络 / 门限 峰值{:.0} dB / 上限 {:.0} s）",
        run_s,
        ENV_WINDOW_S * 1000.0,
        ENV_THRESHOLD_REL_DB,
        gate::MAX_CONTINUOUS_S
    );
    if run_s > gate::MAX_CONTINUOUS_S {
        println!("判定        不合规：连续发声太长");
        3
    } else {
        println!("判定        时长合规（还要看时间窗与日配额）");
        0
    }
}

fn cmd_status() -> i32 {
    let now = gate::now_epoch();
    let audit = Audit::from_env();
    let used = audit.used_today_s();
    println!("日期      {}", gate::local_day_key(now));
    println!("当前时间  {}", gate::fmt_local(now));
    println!("今日已用  {:.0} / {:.0} 秒", used, gate::DAILY_BUDGET_S);
    println!("剩余额度  {:.0} 秒", (gate::DAILY_BUDGET_S - used).max(0.0));
    println!("审计日志  {}", audit.path().display());
    match gate::check_window(now) {
        Ok(()) => println!("时间窗    开"),
        Err(d) => println!("时间窗    关（{d}）"),
    }
    0
}

fn cmd_log(args: &[String]) -> i32 {
    let audit = Audit::from_env();
    let Ok(text) = std::fs::read_to_string(audit.path()) else {
        eprintln!("还没有审计日志: {}", audit.path().display());
        return 0;
    };
    let since = opt(args, "--since");
    let last: Option<usize> = opt(args, "--last").and_then(|v| v.parse().ok());
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|l| match since {
            Some(s) => l.contains(s),
            None => true,
        })
        .collect();
    if let Some(n) = last {
        if lines.len() > n {
            lines = lines[lines.len() - n..].to_vec();
        }
    }
    for l in lines {
        println!("{l}");
    }
    0
}

fn extra(status: &str, reason: &str, planned_s: f64, note: &str) -> String {
    let now = gate::now_epoch();
    let mut s = format!(
        ",\"status\":\"{status}\",\"day\":\"{}\",\"planned_s\":{planned_s:.3}",
        gate::local_day_key(now)
    );
    if !reason.is_empty() && reason != "-" {
        s.push_str(&format!(",\"reason\":\"{}\"", esc(reason)));
    }
    if !note.is_empty() {
        s.push_str(&format!(",\"note\":\"{}\"", esc(note)));
    }
    s
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn deny(target: &str, d: &Deny) -> i32 {
    let audit = Audit::from_env();
    let _ = audit.append("play", target, &extra("denied", "-", 0.0, &d.to_string()));
    eprintln!("REFUSED  {d}");
    eprintln!("         目标: {target}");
    eprintln!("         没有绕过开关：这个限制编译在二进制里。");
    3
}

fn cmd_play(args: &[String]) -> i32 {
    let pos = positional(args);
    let Some(path) = pos.first() else {
        eprintln!("用法: khaen-sound play <WAV> [--device DEV] [--dry-run]");
        return 2;
    };
    let dev = opt(args, "--device").unwrap_or(DEFAULT_OUT_DEV);
    let dry = flag(args, "--dry-run");

    let w = match wav::read(std::path::Path::new(path)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s_rel(ENV_WINDOW_S, ENV_THRESHOLD_REL_DB);
    let peak_db = 20.0 * (w.peak_abs() as f64).log10();
    let now = gate::now_epoch();
    let audit = Audit::from_env();
    let used = audit.used_today_s();

    println!(
        "文件 {} ：{} 声道 / {} bit / {} Hz / 时长 {:.2} s / 最长连续有声 {:.2} s / 峰值 {:.1} dBFS",
        path,
        w.channels,
        w.bits,
        w.sample_rate,
        w.duration_s(),
        run_s,
        peak_db
    );
    if peak_db > MAX_PEAK_DBFS {
        let msg = format!(
            "电平 {peak_db:.1} dBFS 超过上限 {MAX_PEAK_DBFS:.0} dBFS（重新渲染到 -24 或更低）"
        );
        if dry {
            println!("DRY-RUN 真的跑的话会被拒绝: {msg}");
            return 3;
        }
        let _ = audit.append("play", path, &extra("denied", "-", 0.0, &msg));
        eprintln!("REFUSED  {msg}");
        return 3;
    }

    let verdict = gate::check(now, run_s, used);
    // --dry-run 只做评估、不碰设备，所以不因窗口提前退出：它要把"会不会被拒"也报出来。
    if dry {
        let _ = audit.append("play", path, &extra("dry_run", "-", 0.0, "dry-run"));
        return match &verdict {
            Ok(()) => {
                println!("DRY-RUN 全部检查通过，未播放（不出声）");
                0
            }
            Err(d) => {
                println!("DRY-RUN 真的跑的话会被拒绝: {d}");
                3
            }
        };
    }
    if let Err(d) = verdict {
        return deny(path, &d);
    }

    let _ = audit.append(
        "play",
        path,
        &format!(
            ",\"status\":\"allowed\",\"day\":\"{}\",\"planned_s\":{:.3}",
            gate::local_day_key(now),
            run_s
        ),
    );
    println!("播放中 -> {dev}");
    let st = Command::new("aplay").arg("-D").arg(dev).arg(path).status();
    match st {
        Ok(s) if s.success() => {
            let _ = audit.append("play", path, &extra("done", "-", run_s, "ok"));
            println!("完成");
            0
        }
        Ok(s) => {
            let _ = audit.append(
                "play",
                path,
                &extra(
                    "failed",
                    "-",
                    0.0,
                    &format!("aplay rc={}", s.code().unwrap_or(-1)),
                ),
            );
            eprintln!("aplay 退出码 {:?}", s.code());
            1
        }
        Err(e) => {
            let _ = audit.append("play", path, &extra("failed", "-", 0.0, &e.to_string()));
            eprintln!("起不了 aplay: {e}");
            1
        }
    }
}

fn cmd_measure(args: &[String]) -> i32 {
    let Some(wavp) = opt(args, "--wav") else {
        eprintln!("用法: khaen-sound measure --wav <WAV> --out <DIR> --tag <NAME>");
        return 2;
    };
    let Some(outdir) = opt(args, "--out") else {
        eprintln!("缺 --out");
        return 2;
    };
    let Some(tag) = opt(args, "--tag") else {
        eprintln!("缺 --tag");
        return 2;
    };
    let lead = opt_f64(args, "--lead", 2.5);
    let tail = opt_f64(args, "--tail", 3.5);
    let dry = flag(args, "--dry-run");
    let out_dev = opt(args, "--device").unwrap_or(DEFAULT_OUT_DEV);
    let mic_dev = opt(args, "--mic").unwrap_or(DEFAULT_MIC_DEV);
    // 播放增益：负值衰减。放在这里而不是让调用方另外生成文件——
    // 2026-12-12 那次用 Python 改文件，既算错过也进不了审计。
    let gain_db = opt_f64(args, "--gain-db", 0.0);

    let w = match wav::read(std::path::Path::new(wavp)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s_rel(ENV_WINDOW_S, ENV_THRESHOLD_REL_DB);
    let now = gate::now_epoch();
    let audit = Audit::from_env();
    let used = audit.used_today_s();
    let verdict = gate::check(now, run_s, used);
    let total = lead + w.duration_s() + tail;
    println!(
        "measure tag={tag} 文件 {:.2} s 最长连续 {:.2} s 总录 {:.2} s",
        w.duration_s(),
        run_s,
        total
    );
    if dry {
        let _ = audit.append("measure", tag, &extra("dry_run", "-", 0.0, "dry-run"));
        return match &verdict {
            Ok(()) => {
                println!("DRY-RUN 检查通过，未录音未播放");
                0
            }
            Err(d) => {
                println!("DRY-RUN 真的跑的话会被拒绝: {d}");
                3
            }
        };
    }
    if let Err(d) = verdict {
        return deny(wavp, &d);
    }
    let _ = std::fs::create_dir_all(outdir);
    let tmp_play = std::path::Path::new(outdir).join(format!(".gain_{tag}.wav"));
    let play_path: String = if gain_db.abs() > 1e-9 {
        if let Err(e) = w.write_with_gain(&tmp_play, gain_db) {
            eprintln!("写不了带增益的播放文件: {e}");
            return 2;
        }
        tmp_play.display().to_string()
    } else {
        wavp.to_string()
    };
    let eff_peak_dbfs = 20.0 * (w.peak_abs() as f64).max(1e-12).log10() + gain_db;
    println!("  播放增益 {gain_db:+.2} dB");
    println!(
        "  预测声压 峰值 {:.1} dB SPL（数字 {:.1} dBFS + 链路 {:.1} dB；±5 dB）",
        predict_spl(eff_peak_dbfs),
        eff_peak_dbfs,
        CHAIN_GAIN_DB
    );
    let mic_path = std::path::Path::new(outdir).join(format!("{tag}_umik.raw"));
    let out_path = std::path::Path::new(outdir).join(format!("{tag}_motu.raw"));

    let _ = audit.append(
        "measure",
        tag,
        &format!(
            ",\"status\":\"allowed\",\"day\":\"{}\",\"planned_s\":{:.3}",
            gate::local_day_key(now),
            run_s
        ),
    );

    // arecord 的 -d 只吃整数秒，传 "45.00" 会被拒；向上取整。
    let dur = format!("{}", total.ceil() as u64);
    let mut recs = Vec::new();
    for (name, dev, ch, path) in [
        ("mic", mic_dev, "2", &mic_path),
        ("out", out_dev, "20", &out_path),
    ] {
        let r = Command::new("arecord")
            .args([
                "-D", dev, "-f", "S24_3LE", "-c", ch, "-r", "48000", "-t", "raw", "-d", &dur,
            ])
            .arg(path)
            .spawn();
        match r {
            Ok(child) => recs.push((name, child, path.clone())),
            Err(e) => {
                eprintln!("起不了 arecord({name}): {e}");
                for (_, mut c, _) in recs {
                    let _ = c.kill();
                }
                let _ = audit.append("measure", tag, &extra("failed", "-", 0.0, "arecord"));
                return 1;
            }
        }
    }
    std::thread::sleep(std::time::Duration::from_secs_f64(lead));
    let play = Command::new("aplay")
        .args([
            "-D",
            out_dev,
            "-f",
            "S24_3LE",
            "-c",
            "22",
            "-r",
            "48000",
            play_path.as_str(),
        ])
        .status();
    let mut ok = matches!(&play, Ok(s) if s.success());
    let mut files = Vec::new();
    for (name, mut child, path) in recs {
        let st = child.wait();
        if !matches!(&st, Ok(s) if s.success()) {
            ok = false;
        }
        files.push((name.to_string(), path));
    }

    println!("{{");
    println!("  \"tag\": \"{tag}\",");
    println!("  \"ok\": {ok},");
    for (name, p) in &files {
        match raw_peak(p) {
            Ok((peak, clip)) => println!(
                "  \"{name}\": {{\"path\": \"{}\", \"peak\": {peak:.5}, \"clipped\": {clip}}},",
                p.display()
            ),
            Err(e) => println!("  \"{name}\": {{\"error\": \"{e}\"}},"),
        }
    }
    println!("  \"gain_db\": {gain_db},");
    if let Ok((peak, _clip, noise)) = raw_stats(&mic_path, lead) {
        let pk = norm_to_dbfs(peak);
        println!("  \"mic_peak_dbfs\": {pk:.2},");
        println!("  \"mic_peak_spl\": {:.1},", dbfs_to_spl(pk));
        println!(
            "  \"mic_noise_spl\": {:.1},",
            dbfs_to_spl(norm_to_dbfs(noise))
        );
    }
    println!("  \"planned_s\": {run_s:.3}");
    println!("}}");
    if gain_db.abs() > 1e-9 {
        let _ = std::fs::remove_file(&tmp_play);
    }
    let _ = audit.append(
        "measure",
        tag,
        &extra(if ok { "done" } else { "failed" }, "-", run_s, "measure"),
    );
    if ok {
        0
    } else {
        2
    }
}

/// 用户要的那个实验，一条命令跑完：立体声渲染两版 → 放 + 录 → 逐带逐 kick 对比。
///
/// 为什么要合成一条（2026-12-12）：上午用 Bash 循环 + Python 做同样的事，
/// 变量名写错连错 7 次、衰减算错一档。整条流程必须在二进制里，失败要明确报错。
fn cmd_music_ab(args: &[String]) -> i32 {
    let Some(inp) = opt(args, "--in") else {
        eprintln!(
            "用法: khaen-sound music-ab --in <立体声WAV> [--plants DIR] [--out DIR]
       [--start 60] [--dur 60] [--peak-dbfs -52] [--drop 20] [--free-device]"
        );
        return 2;
    };
    let plants = opt(args, "--plants")
        .unwrap_or("/var/lib/khaen-sound/lab/v1-linear-look100/plants")
        .to_string();
    let out = opt(args, "--out")
        .unwrap_or("/tmp/khaen-music-ab")
        .to_string();
    let start_s = opt_f64(args, "--start", 60.0);
    let dur_s = opt_f64(args, "--dur", 60.0);
    let peak_dbfs = opt_f64(args, "--peak-dbfs", -52.0);
    let drop_db = opt_f64(args, "--drop", 20.0);
    let free_device = flag(args, "--free-device");
    let _ = std::fs::create_dir_all(std::path::Path::new(&out).join("rec"));

    let mut files = Vec::new();
    let mut ref_band: Option<f64> = None;
    for support in [false, true] {
        let tag = if support { "on" } else { "off" };
        let wav = format!("{out}/music_{tag}.wav");
        // 支援版对齐到不支援版的**预测带内电平**：处理完音量不能明显变大变小。
        let target = if support { ref_band } else { None };
        match khaen_sound_lab::music::render(
            std::path::Path::new(inp),
            std::path::Path::new(&plants),
            support,
            start_s,
            dur_s,
            peak_dbfs,
            100.0,
            target,
            std::path::Path::new(&wav),
        ) {
            Ok(r) => {
                println!(
                    "渲染 {}: {:.1} s，峰值 {:.1} dBFS，预测带内电平 {:.1} dBFS",
                    tag, r.seconds, r.peak_dbfs, r.pred_band_rms_dbfs
                );
                if !support {
                    ref_band = Some(r.pred_band_rms_dbfs);
                }
            }
            Err(e) => {
                eprintln!("渲染 {tag} 失败: {e}");
                return 1;
            }
        }
        files.push((tag.to_string(), wav));
    }

    if free_device {
        println!("停 khaen-daemon / khaen-rt-host 让出 MOTU");
        let _ = Command::new("systemctl")
            .args(["stop", "khaen-daemon", "khaen-rt-host"])
            .status();
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    let mut ok = true;
    for (tag, wav) in &files {
        println!("播放+录音 {tag}");
        let sub: Vec<String> = vec![
            "--wav".into(),
            wav.clone(),
            "--out".into(),
            format!("{out}/rec"),
            "--tag".into(),
            format!("music-{tag}"),
            "--lead".into(),
            "1.0".into(),
            "--tail".into(),
            "4.0".into(),
        ];
        if cmd_measure(&sub) != 0 {
            ok = false;
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
    }

    if free_device {
        let _ = Command::new("systemctl")
            .args(["start", "khaen-rt-host", "khaen-daemon"])
            .status();
    }

    // 逐带对比：同一个 kick 在 OFF/ON 下的尾巴
    let mut per: Vec<(String, Vec<khaen_sound_lab::bands::BandRow>)> = Vec::new();
    for (tag, _) in &files {
        let raw = format!("{out}/rec/music-{tag}_umik.raw");
        match raw_mono(std::path::Path::new(&raw)) {
            Ok(x) => per.push((
                tag.clone(),
                khaen_sound_lab::bands::analyse(&x, 48_000.0, drop_db),
            )),
            Err(e) => {
                eprintln!("读不了 {raw}: {e}");
                ok = false;
            }
        }
    }
    if per.len() == 2 {
        println!(
            "
带Hz    OFF掉{:.0}dB   ON掉{:.0}dB    差(ms)   OFF事件/ON事件",
            drop_db, drop_db
        );
        for (a, b) in per[0].1.iter().zip(per[1].1.iter()) {
            println!(
                "{:>6.0}  {:>10.0}  {:>9.0}  {:>8.0}   {}/{}",
                a.center_hz,
                a.t20_ms,
                b.t20_ms,
                a.t20_ms - b.t20_ms,
                a.events,
                b.events
            );
        }
        println!(
            "
差为负 = 支援开后尾巴更短（鼓点更干净）"
        );
        // 按原音频校正：源文件自己在这个带里衰减本来就要多久，多出来的才是房间拖的。
        if let Ok(chs) = khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(inp)) {
            let n = chs.first().map(|c| c.len()).unwrap_or(0);
            let skip = ((start_s * 48_000.0) as usize).min(n);
            let want = ((dur_s * 48_000.0) as usize).min(n.saturating_sub(skip));
            let mix: Vec<f64> = (skip..skip + want)
                .map(|i| chs.iter().map(|c| c[i]).sum::<f64>() / chs.len().max(1) as f64)
                .collect();
            let rr = khaen_sound_lab::bands::analyse(&mix, 48_000.0, drop_db);
            println!(
                "
带Hz    源文件t20   OFF房间拖尾   ON房间拖尾"
            );
            for ((a, b), s) in per[0].1.iter().zip(per[1].1.iter()).zip(rr.iter()) {
                println!(
                    "{:>6.0}  {:>8.0} ms {:>9.0} ms {:>10.0} ms",
                    s.center_hz,
                    s.t20_ms,
                    a.t20_ms - s.t20_ms,
                    b.t20_ms - s.t20_ms
                );
            }
            println!(
                "
拖尾 = 录音 t20 − 源文件 t20；越接近 0 越好"
            );
        }
    }
    if ok {
        0
    } else {
        2
    }
}

/// 模型误差：实测录音 vs 按 plant 预测的麦克风信号，逐带给增益/相位/相干（只读文件）。
///
/// 2026-12-13 重做：先用包络互相关自动对齐（写入偏移与置信度）、再拟合全局复数
/// 增益 g（实测 ≈ g·预测），逐带误差报的是「除掉对齐与 g 之后」的残留；SNR 距本底
/// 不足 --min-snr 的带标不可用、不进结论，也不参与 g 的拟合。
fn cmd_modelerr(args: &[String]) -> i32 {
    let (Some(wav), Some(rec), Some(plants)) = (
        opt(args, "--wav"),
        opt(args, "--rec"),
        opt(args, "--plants"),
    ) else {
        eprintln!("用法: khaen-sound modelerr --wav <22ch播放文件> --rec <umik.raw> --plants <DIR> [--rec-skip 1.0] [--max-lag 0.25] [--min-snr 20]");
        return 2;
    };
    let skip = opt_f64(args, "--rec-skip", 1.0);
    let cfg = khaen_sound_lab::bands::ModelErrConfig {
        fs: 48_000.0,
        max_lag_s: opt_f64(args, "--max-lag", 0.25),
        min_snr_db: opt_f64(args, "--min-snr", 20.0),
    };
    let chs = match khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(wav)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {wav}: {e}");
            return 2;
        }
    };
    let lanes = [0usize, 1, 2, 3, 7];
    let drives: Vec<Vec<f64>> = lanes.iter().filter_map(|c| chs.get(*c).cloned()).collect();
    if drives.len() != 5 {
        eprintln!("播放文件缺 lane 通道（需要 ch0/1/2/3/7）");
        return 2;
    }
    let mut ps = Vec::new();
    for j in 0..5 {
        let cand = [
            format!("{plants}/plants/plant_{j}.f64"),
            format!("{plants}/plant_{j}.f64"),
        ];
        let p = cand
            .iter()
            .map(std::path::PathBuf::from)
            .find(|p| p.exists());
        match p.and_then(|p| khaen_sound_lab::io::read_f64(&p).ok()) {
            Some(v) => ps.push(v),
            None => {
                eprintln!("读不到 plant_{j}");
                return 2;
            }
        }
    }
    let mut r = match raw_mono(std::path::Path::new(rec)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {rec}: {e}");
            return 2;
        }
    };
    let sk = ((skip * 48_000.0) as usize).min(r.len());
    r = r[sk..].to_vec();
    let rep = khaen_sound_lab::bands::model_error(&drives, &ps, &r, &cfg);
    if rep.rows.is_empty() {
        eprintln!(
            "录音只剩 {} 采样，做不了模型误差（至少需要两倍分析窗 {:.0} ms）",
            r.len(),
            khaen_sound_lab::bands::MODEL_WIN_S * 1e3
        );
        return 3;
    }
    println!(
        "对齐: 偏移 {:+.0} 样本 ({:+.2} ms)  粗相关 {:.2}  次峰/主峰 {:.2}",
        rep.lag_samples, rep.lag_ms, rep.lag_corr, rep.lag_ambiguity
    );
    if rep.lag_ambiguity > 0.9 {
        println!(
            "  注意: 次峰/主峰 {:.2} 接近 1，偏移可能有歧义（周期性内容/录音太短/SNR 不够），先确认对齐再看误差",
            rep.lag_ambiguity
        );
    }
    println!(
        "全局增益: g = {:+.2} dB（相位 {:+.1}°）—— 已从逐带误差里除掉；g 只由可用带拟合",
        rep.gain_db, rep.gain_phase_deg
    );
    match rep.noise_source {
        khaen_sound_lab::bands::NoiseFloorSource::PredSilence => println!(
            "本底: 预测静音段 {} 帧（起播前 lead 与乐句间隙）",
            rep.noise_frames
        ),
        khaen_sound_lab::bands::NoiseFloorSource::QuietDecile => println!(
            "本底: 预测静音段不足（{} 帧），退化到实测最低十分位——偏保守",
            rep.noise_frames
        ),
    }
    println!(
        "{:>7} {:>10} {:>10} {:>8} {:>12} {:>11} {:>7} {:>5}",
        "带Hz", "实测dB", "本底dB", "SNRdB", "增益误差dB", "相位误差°", "相干", "可用"
    );
    for x in &rep.rows {
        println!(
            "{:>7.1} {:>10.1} {:>10.1} {:>8.1} {:>12.2} {:>11.1} {:>7.2} {:>5}",
            x.center_hz,
            x.level_db,
            x.noise_db,
            x.snr_db,
            x.gain_err_db,
            x.phase_err_deg,
            x.coherence,
            if x.usable { "是" } else { "否" }
        );
    }
    let usable = rep.rows.iter().filter(|x| x.usable).count();
    let bad: Vec<String> = rep
        .rows
        .iter()
        .filter(|x| !x.usable)
        .map(|x| format!("{:.0} Hz(SNR {:.1} dB)", x.center_hz, x.snr_db))
        .collect();
    println!(
        "可用 {usable}/{} 带；SNR 门限 {:.0} dB",
        rep.rows.len(),
        cfg.min_snr_db
    );
    if !bad.is_empty() {
        println!("不可用: {} —— 本底太近，这些带不参与结论", bad.join(", "));
    }
    println!("增益误差>0 = 除掉 g 后实测仍比预测响；相位误差大 = 抵消会变成反相加能量；相干低 = 模型结构不对");
    0
}

/// 源文件触发的 A/B 拖尾对比：同一批 kick 在 OFF/ON 两版录音里的衰减（只读文件）。
fn cmd_abkick(args: &[String]) -> i32 {
    let (Some(src), Some(off), Some(on)) =
        (opt(args, "--src"), opt(args, "--off"), opt(args, "--on"))
    else {
        eprintln!("用法: khaen-sound abkick --src <源WAV> --off <off录音.raw> --on <on录音.raw> [--drop 20]");
        return 2;
    };
    let drop = opt_f64(args, "--drop", 20.0);
    let mk_src = |p: &str| -> Result<Vec<f64>, String> {
        let chs = khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(p))
            .map_err(|e| e.to_string())?;
        let n = chs.first().map(|c| c.len()).unwrap_or(0);
        Ok((0..n)
            .map(|i| chs.iter().map(|c| c[i]).sum::<f64>() / chs.len().max(1) as f64)
            .collect())
    };
    let s = match mk_src(src) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {src}: {e}");
            return 2;
        }
    };
    let (a, b) = match (
        raw_mono(std::path::Path::new(off)),
        raw_mono(std::path::Path::new(on)),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            eprintln!("读不了录音");
            return 2;
        }
    };
    let rows = khaen_sound_lab::bands::triggered(&s, &a, &b, 48_000.0, drop);
    println!(
        "{:>6} {:>6} {:>9} {:>9} {:>9} {:>11} {:>11} {:>9}",
        "带Hz", "kick", "源t20", "OFF t20", "ON t20", "OFFΔ(配对)", "ONΔ(配对)", "ON优势"
    );
    for r in rows {
        println!(
            "{:>6.0} {:>6} {:>6.0}ms {:>6.0}ms {:>6.0}ms {:>8.0}ms {:>8.0}ms {:>6.0}ms",
            r.center_hz,
            r.events,
            r.src_ms,
            r.off_ms,
            r.on_ms,
            r.d_off_ms,
            r.d_on_ms,
            r.d_off_ms - r.d_on_ms
        );
    }
    println!(
        "Δ(配对) = 同一次 kick 的「录音 t20 − 源 t20」中位数；ON优势 >0 表示支援后房间少拖了这么多"
    );
    0
}

/// 逐频带、逐次 kick 的衰减时间：支援开没开，鼓点尾巴差多少（只读文件，不出声）。
fn cmd_banddecay(args: &[String]) -> i32 {
    let Some(raw) = opt(args, "--raw") else {
        eprintln!("用法: khaen-sound banddecay --raw <录音.raw> [--drop 20]");
        return 2;
    };
    let drop = opt_f64(args, "--drop", 20.0);
    let x = match raw_mono(std::path::Path::new(raw)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {raw}: {e}");
            return 2;
        }
    };
    let rows = khaen_sound_lab::bands::analyse(&x, 48_000.0, drop);
    // --ref 原音频：同一个 kick 在源文件里本来就衰减了多久，
    // 录音里多出来的那部分才是房间拖的尾巴（用户 2026-12-12 的口径）。
    let ref_rows = opt(args, "--ref").and_then(|p| {
        khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(p))
            .ok()
            .map(|chs| {
                let n = chs.first().map(|c| c.len()).unwrap_or(0);
                let skip = ((opt_f64(args, "--ref-start", 0.0) * 48_000.0) as usize).min(n);
                let mix: Vec<f64> = (skip..n)
                    .map(|i| chs.iter().map(|c| c[i]).sum::<f64>() / chs.len().max(1) as f64)
                    .collect();
                khaen_sound_lab::bands::analyse(&mix, 48_000.0, drop)
            })
    });
    match &ref_rows {
        None => {
            println!(
                "{:>7} {:>6} {:>12} {:>12} {:>14}",
                "带Hz", "事件数", "峰值dB SPL", "中位电平", "掉20dB用时"
            );
            for r in rows {
                println!(
                    "{:>7.0} {:>6} {:>12.1} {:>12.1} {:>11.0} ms",
                    r.center_hz, r.events, r.peak_spl, r.level_spl, r.t20_ms
                );
            }
        }
        Some(rr) => {
            println!(
                "{:>7} {:>12} {:>12} {:>13}",
                "带Hz", "录音t20", "源文件t20", "房间拖尾"
            );
            for (a, b) in rows.iter().zip(rr.iter()) {
                println!(
                    "{:>7.0} {:>9.0} ms {:>9.0} ms {:>10.0} ms",
                    a.center_hz,
                    a.t20_ms,
                    b.t20_ms,
                    a.t20_ms - b.t20_ms
                );
            }
        }
    }
    0
}

/// 录音的带内余振衰减：停止发声后房间到底被按住了多少（只读文件，不出声）。
fn cmd_decay(args: &[String]) -> i32 {
    let Some(raw) = opt(args, "--raw") else {
        eprintln!(
            "用法: khaen-sound decay --raw <录音.raw> [--at <秒>] [--band 50 200] [--target-db 30]"
        );
        return 2;
    };
    let at = opt_f64(args, "--at", 0.0);
    let band = (opt_f64(args, "--lo", 50.0), opt_f64(args, "--hi", 200.0));
    let target = opt_f64(args, "--target-db", 30.0);
    let x = match raw_mono(std::path::Path::new(raw)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {raw}: {e}");
            return 2;
        }
    };
    let x: Vec<f64> = if at > 0.0 {
        let i0 = ((at * 48_000.0) as usize).min(x.len().saturating_sub(1));
        x[i0..].to_vec()
    } else {
        x
    };
    if flag(args, "--profile") {
        // 每 50 ms 一个窗，打印带内 RMS（dB SPL），用来看"声音到底在哪一刻停的、余振多长"。
        let win = (0.05 * 48_000.0) as usize;
        let bl = khaen_sound_lab::decay::band_limit_pub(&x, 48_000.0, band);
        let mut i = 0;
        while i + win <= bl.len() {
            let rms = (bl[i..i + win].iter().map(|v| v * v).sum::<f64>() / win as f64).sqrt();
            println!(
                "{:7.2} s  {:7.1} dB SPL",
                i as f64 / 48_000.0,
                20.0 * rms.max(1e-300).log10() + 112.2 - 0.011
            );
            i += win;
        }
        return 0;
    }
    let r = khaen_sound_lab::decay::analyse(&x, 48_000.0, 0.0, band, target);
    println!(
        "带内 {:.0}–{:.0} Hz：EDC50 {:+.2} dB，EDT {:.1} ms，掉 {} dB 用时 {:.3} s，带内电平 {:.1} dB SPL",
        r.band.0, r.band.1, r.edc50_db, r.edt_s * 1e3, target, r.t_30db_s, r.band_spl_db
    );
    0
}

/// 24 bit 小端裸录音 → 第 0 声道（单声道）。
fn raw_mono(path: &std::path::Path) -> Result<Vec<f64>, String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    let n = b.len() / 6;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let o = i * 6;
        let u = (b[o] as u32) | ((b[o + 1] as u32) << 8) | ((b[o + 2] as u32) << 16);
        let s = if u & 0x0080_0000 != 0 {
            (u | 0xFF00_0000) as i32
        } else {
            u as i32
        };
        out.push(f64::from(s) / 8_388_608.0);
    }
    Ok(out)
}

/// 立体声音乐 → MIMO 五路 → 22 声道播放文件（只写文件，不出声）。
fn cmd_music(args: &[String]) -> i32 {
    let Some(inp) = opt(args, "--in") else {
        eprintln!(
            "用法: khaen-sound music --in <立体声WAV> [--plants DIR] [--support on|off]
       [--start 0] [--dur 60] [--peak-dbfs -52] [--lookahead 100] [--out <WAV>]"
        );
        return 2;
    };
    let plants = opt(args, "--plants")
        .unwrap_or("/var/lib/khaen-sound/lab/v1-linear-look100/plants")
        .to_string();
    let support =
        !matches!(opt(args, "--support"), Some(v) if v.trim().eq_ignore_ascii_case("off"));
    let start_s = opt_f64(args, "--start", 0.0);
    let dur_s = opt_f64(args, "--dur", 60.0);
    let peak_dbfs = opt_f64(args, "--peak-dbfs", -52.0);
    let lookahead = opt_f64(args, "--lookahead", 100.0);
    let tag = if support { "support-on" } else { "support-off" };
    let out = opt(args, "--out")
        .map(String::from)
        .unwrap_or_else(|| format!("music_{tag}.wav"));
    match khaen_sound_lab::music::render(
        std::path::Path::new(inp),
        std::path::Path::new(&plants),
        support,
        start_s,
        dur_s,
        peak_dbfs,
        lookahead,
        opt_f64_opt(args, "--match-band-rms"),
        std::path::Path::new(&out),
    ) {
        Ok(r) => {
            println!(
                "music: {} 秒，峰值 {:.1} dBFS（目标 {:.1}），support={}",
                r.seconds, r.peak_dbfs, peak_dbfs, tag
            );
            println!(
                "  滤波器长度 {} 抽头 / 前视 {} ms",
                r.filter_len, r.lookahead_ms
            );
            for (j, pk) in r.lane_peak_dbfs.iter().enumerate() {
                println!("  路 {j}: 峰值 {pk:.1} dBFS");
            }
            println!("  写出 {}", r.out);
            0
        }
        Err(e) => {
            eprintln!("music 失败: {e}");
            1
        }
    }
}

/// 一次跑完整套方案：逐条 measure，末尾自动 bench-compare。
///
/// 存在理由（2026-12-12）：窗口里靠 Bash 循环调 measure，变量名写错（`$s_q27`）
/// 就连错 7 次、一条录音都没落地；而脚本失败时看起来像"跑过了"。
/// 整条测量链放进二进制：方案列表、增益、间隔、汇总和对比表都由 Rust 负责。
fn cmd_campaign(args: &[String]) -> i32 {
    let wav_dir = opt(args, "--wav-dir").unwrap_or("/var/lib/khaen/lab");
    let out = opt(args, "--out").unwrap_or("/var/lib/khaen/lab/rec");
    let gain_db = opt_f64(args, "--gain-db", 0.0);
    let pause = opt_f64(args, "--pause", 3.0);
    let default_order =
        "baseline-nosupport,joint-pl-100,joint-global-100,joint-pl-200,joint-pl-partial,joint-pl-4lane,joint-pl-64";
    let schemes: Vec<String> = opt(args, "--schemes")
        .unwrap_or(default_order)
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let runsheet = opt(args, "--runsheet")
        .map(String::from)
        .unwrap_or_else(|| format!("{wav_dir}/runsheet.json"));

    println!(
        "campaign: {} 个方案，增益 {gain_db:+.2} dB，录音 → {out}",
        schemes.len()
    );
    let mut rows: Vec<(String, f64, f64, f64)> = Vec::new();
    let mut failed = 0;
    for (i, s) in schemes.iter().enumerate() {
        let wav = format!("{wav_dir}/play_{s}.wav");
        if !std::path::Path::new(&wav).exists() {
            eprintln!("  [{}/{}] {s}: 缺文件 {wav}", i + 1, schemes.len());
            failed += 1;
            continue;
        }
        println!("  [{}/{}] {s}", i + 1, schemes.len());
        let sub: Vec<String> = vec![
            "--wav".into(),
            wav,
            "--out".into(),
            out.to_string(),
            "--tag".into(),
            s.clone(),
            "--gain-db".into(),
            format!("{gain_db}"),
        ];
        if cmd_measure(&sub) != 0 {
            failed += 1;
            continue;
        }
        let mic = std::path::Path::new(out).join(format!("{s}_umik.raw"));
        if let Ok((peak, _c, noise)) = raw_stats(&mic, 2.4) {
            rows.push((
                s.clone(),
                norm_to_dbfs(peak),
                norm_to_dbfs(noise),
                peak as f64,
            ));
        }
        if (i + 1) < schemes.len() && pause > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(pause));
        }
    }
    println!("\n方案                       麦克风峰值     峰值 SPL    底噪 SPL");
    for (s, pk, ns, _) in &rows {
        println!(
            "{s:26} {pk:9.1} dBFS {:.1} dB {:.1} dB",
            dbfs_to_spl(*pk),
            dbfs_to_spl(*ns)
        );
    }
    // 末尾给对比表：缺录音的步骤会标 NOT_RUN，不猜不插值。
    let cmp_args: Vec<String> = vec![
        "bench-compare".into(),
        "--runsheet".into(),
        runsheet,
        "--dir".into(),
        out.to_string(),
    ];
    let rc = khaen_sound_lab::run(&cmp_args);
    if failed > 0 {
        eprintln!("{failed} 个方案没跑成");
        return 2;
    }
    rc
}

/// 声压级口径：SPL = dBFS + 112.2 + SensFactor（同 khaen-calibration::measure，
/// 本机 UMIK SensFactor = −0.011；两处常数改动必须同步）。
const SPL_OFFSET_DB: f64 = 112.2;
const UMIK_SENS_FACTOR_DB: f64 = -0.011;

fn dbfs_to_spl(dbfs: f64) -> f64 {
    dbfs + SPL_OFFSET_DB + UMIK_SENS_FACTOR_DB
}

fn norm_to_dbfs(v: f32) -> f64 {
    20.0 * (v.max(1e-20) as f64).log10()
}

/// 裸 24bit 小端（2 声道）的峰值、是否削顶、以及前导静音段的 RMS。
///
/// 底噪是判断"这个电平下 EDC 还能不能测"的唯一依据：
/// 2026-12-12 用 Python 算过一次，用户要求这类统计也留在 Rust 里。
fn raw_stats(path: &std::path::Path, lead_s: f64) -> Result<(f32, bool, f32), String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    let n = b.len() / 3 * 3;
    let lead_bytes = ((lead_s * 48_000.0) as usize * 2 * 3).min(n);
    let mut peak: i32 = 0;
    let mut clip = 0usize;
    let mut acc = 0f64;
    let mut cnt = 0usize;
    let mut i = 0;
    while i < n {
        let raw = (b[i] as i32) | ((b[i + 1] as i32) << 8) | ((b[i + 2] as i32) << 16);
        let v = if raw & 0x80_0000 != 0 {
            raw - (1 << 24)
        } else {
            raw
        };
        let a = v.abs();
        if a > peak {
            peak = a;
        }
        if a >= 8_380_000 {
            clip += 1;
        }
        if i < lead_bytes {
            let x = v as f64 / 8_388_608.0;
            acc += x * x;
            cnt += 1;
        }
        i += 3;
    }
    let rms = if cnt > 0 {
        (acc / cnt as f64).sqrt()
    } else {
        0.0
    };
    Ok((peak as f32 / 8_388_608.0, clip > 0, rms as f32))
}

/// 裸 24bit 小端的峰值与是否削顶（只用于 measure 的快速自检）。
fn raw_peak(path: &std::path::Path) -> Result<(f32, bool), String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    let n = b.len() / 3 * 3;
    let mut peak: i32 = 0;
    let mut clip = 0usize;
    let mut i = 0;
    while i < n {
        let raw = (b[i] as i32) | ((b[i + 1] as i32) << 8) | ((b[i + 2] as i32) << 16);
        let v = if raw & 0x80_0000 != 0 {
            raw - (1 << 24)
        } else {
            raw
        };
        let a = v.abs();
        if a > peak {
            peak = a;
        }
        if a >= 8_380_000 {
            clip += 1;
        }
        i += 3;
    }
    Ok((peak as f32 / 8_388_608.0, clip > 0))
}
