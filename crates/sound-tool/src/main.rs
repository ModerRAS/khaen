//! khaen-sound —— 设备出声的唯一入口。
//!
//! 为什么要有这个二进制（2026-12-09）：
//! 那天 13:32，一次本想"不出声"的自检实际把 39 s 文件（其中扫频 21 s）推给了功放。
//! 根因是设备上跑的是旧脚本、模块级直接 sys.exit(main())，调用方用字符串替换去
//! "禁用入口"没命中，等于原样执行。脚本层的守卫靠自觉，靠不住。
//!
//! 所以把关卡做进二进制：任何要开 ALSA 播放设备的动作都必须先过 [`gate::check`]，
//! 判定常量编译进程序，不接受环境变量放宽，也不提供 --force。
//! 每一次尝试（允许或拒绝）都写进审计日志，事后能直接回答"什么时候响过、响了多久"。

use khaen_sound::gate::{self, Audit, Deny};
use khaen_sound::wav;
use std::process::Command;

const DEFAULT_OUT_DEV: &str = "hw:CARD=UltraLitemk5";
const DEFAULT_MIC_DEV: &str = "hw:CARD=U18dB";
/// 包络窗口：20 ms（50 Hz 正好一个周期，RMS 平稳）。
const ENV_WINDOW_S: f64 = 0.02;
/// 包络门限：相对满量程正弦 RMS 的 0.01，约 -37 dBFS。低于它算静音。
/// 用来把"文件多长"和"连续响多久"分开。
const ENV_THRESHOLD_RMS: f32 = 0.01;
/// 渲染电平上限（dBFS）。
///
/// 2026-12-09 教训：那天我把播放文件归一化到峰值 0.90（-0.9 dBFS），
/// 比用户惯用的电平高了二十多 dB，MOTU 输入直接被打到满量程（137 个样本顶住），
/// 现场听得见削波。用户明确：正常应该设 -24 或 -30 dBFS。
/// 所以把上限做进闸门，超过就拒绝，不依赖每次记得。
const MAX_PEAK_DBFS: f64 = -24.0;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&args));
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
                      [--lead 2.5] [--tail 3.5] [--dry-run]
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

fn run(args: &[String]) -> i32 {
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
    let run_s = w.longest_run_s(ENV_WINDOW_S, ENV_THRESHOLD_RMS);
    println!("文件        {path}");
    println!(
        "格式        {} 声道 / {} bit / {} Hz",
        w.channels, w.bits, w.sample_rate
    );
    println!("文件时长    {:.2} s", w.duration_s());
    println!(
        "最长连续    {:.2} s   （{:.0} ms RMS 包络 / 门限 {:.0} dBFS / 上限 {:.0} s）",
        run_s,
        ENV_WINDOW_S * 1000.0,
        20.0 * ENV_THRESHOLD_RMS.log10(),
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
    let run_s = w.longest_run_s(ENV_WINDOW_S, ENV_THRESHOLD_RMS);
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

    let w = match wav::read(std::path::Path::new(wavp)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s(ENV_WINDOW_S, ENV_THRESHOLD_RMS);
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
            "-D", out_dev, "-f", "S24_3LE", "-c", "22", "-r", "48000", wavp,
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
    println!("  \"planned_s\": {run_s:.3}");
    println!("}}");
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
