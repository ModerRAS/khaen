//! `khaen-render` 命令行：render（生成测量 WAV）/ inspect（回读自检）/ bands（量频段电平）。
//!
//! 为什么要有 inspect 和 bands：这份文件是要拿去出声测数据的，
//! "生成了文件"不等于"文件是对的"。inspect 从写出来的字节回读，核对声道数/位深/峰值/
//! 活动段顺序；bands 量的是"某个 WAV 在某频段有多少 dBFS"，正是校准产物里
//! `reference_dbfs` 的来源（口径与 render 完全一致，都用 crate::band）。

use std::path::PathBuf;

use khaen_render::band::{self, Spectrum};
use khaen_render::plan::Plan;
use khaen_render::render::{self, WakeStatus};
use khaen_render::wav;

/// 退出码：0 成功；2 用法/输入错误；3 渲染完成但未达目标 SPL（那份文件不可用于测量）。
const EXIT_OK: i32 = 0;
const EXIT_ERROR: i32 = 2;
const EXIT_SHORTFALL: i32 = 3;

enum CliError {
    /// 用法错误：除了信息还要打一遍用法。
    Usage(String),
    /// 运行期错误（读文件失败、计划非法、渲染拒绝……）。
    Fail(String),
}

impl From<String> for CliError {
    fn from(s: String) -> Self {
        CliError::Fail(s)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match dispatch(&args) {
        Ok(code) => code,
        Err(CliError::Usage(msg)) => {
            eprintln!("khaen-render: {msg}\n");
            eprint!("{}", usage());
            EXIT_ERROR
        }
        Err(CliError::Fail(msg)) => {
            eprintln!("khaen-render: {msg}");
            EXIT_ERROR
        }
    };
    std::process::exit(code);
}

fn dispatch(args: &[String]) -> Result<i32, CliError> {
    let Some(cmd) = args.first() else {
        println!("{}", usage());
        return Ok(EXIT_OK);
    };
    let rest = &args[1..];
    match cmd.as_str() {
        "render" => run_render(rest),
        "inspect" => run_inspect(rest),
        "bands" => run_bands(rest),
        "help" | "-h" | "--help" => {
            println!("{}", usage());
            Ok(EXIT_OK)
        }
        other => Err(CliError::Usage(format!("不认识的子命令 {other}"))),
    }
}

fn usage() -> String {
    let mut s = String::new();
    s.push_str(concat!(
        "khaen-render —— 22 声道测量播放文件渲染器（S24_3LE / 整数 PCM）\n",
        "\n",
        "用法：\n",
        "  khaen-render render <spec.json> [-o <out.wav>] [选项]\n",
        "  khaen-render inspect <file.wav> [--band lo,hi] [--channel N]...\n",
        "  khaen-render bands <file.wav> --channel N [--grid] [--band lo,hi]\n",
        "  khaen-render help\n",
        "\n",
        "render 选项：\n",
        "  -o, --out <path>      输出 WAV（默认把 spec 的扩展名换成 .wav）\n",
        "      --dry-run         只算、只打报告，不写文件\n",
        "      --allow-shortfall 未达目标 SPL 也返回 0（默认返回 3）；文件仍然会写\n",
        "      --wake-seconds N  覆盖唤醒段时长（秒），并强制启用\n",
        "      --wake-channels L 覆盖唤醒目标声道，逗号分隔，例如 7 或 6,7\n",
        "      --no-wake         关闭唤醒段\n",
        "\n",
        "inspect：从写出的字节回读，报每声道峰值/活动段/最长连续发声/频段电平。\n",
        "bands  ：量某声道在 1/3 倍频程（或 --band 指定频段）的电平 dBFS；\n",
        "         这个数字就是校准产物里的 reference_dbfs。\n",
        "\n",
        "spec.json 必填：sample_rate、output_channels、target_spl_db、target_band_hz、\n",
        "  peak_ceiling_dbfs（**必填，不给默认值**）、sweep、speakers（每只喇叭的\n",
        "  channel/role 与每 1/3 倍频程的 {hz, spl_db, reference_dbfs}）。\n",
        "  可选：spl_tolerance_db（默认 0.5）、max_gain_db（默认 30）、filters、wake。\n",
        "  完整 schema 见 crates/render/README.md。\n",
    ));
    s
}

fn take_value(args: &[String], i: usize, flag: &str) -> Result<String, CliError> {
    args.get(i)
        .cloned()
        .ok_or_else(|| CliError::Usage(format!("{flag} 后面缺少值")))
}

fn parse_num(text: &str, what: &str) -> Result<f64, CliError> {
    text.parse::<f64>()
        .map_err(|_| CliError::Usage(format!("{what} 不是数字：{text}")))
}

fn parse_channel_list(text: &str) -> Result<Vec<usize>, CliError> {
    let mut out = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let n: usize = part
            .parse()
            .map_err(|_| CliError::Usage(format!("声道号不是非负整数：{part}")))?;
        out.push(n);
    }
    if out.is_empty() {
        return Err(CliError::Usage("声道列表为空".to_string()));
    }
    Ok(out)
}

fn parse_band(text: &str) -> Result<(f64, f64), CliError> {
    let (lo, hi) = text
        .split_once(',')
        .ok_or_else(|| CliError::Usage(format!("频段要写成 lo,hi：{text}")))?;
    let lo = parse_num(lo.trim(), "频段下限")?;
    let hi = parse_num(hi.trim(), "频段上限")?;
    if !(lo > 0.0 && hi > lo) {
        return Err(CliError::Usage(format!("频段不合法：{lo}-{hi}")));
    }
    Ok((lo, hi))
}

fn run_render(args: &[String]) -> Result<i32, CliError> {
    let mut spec: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut allow_shortfall = false;
    let mut no_wake = false;
    let mut wake_seconds: Option<f64> = None;
    let mut wake_channels: Option<Vec<usize>> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                out = Some(PathBuf::from(take_value(args, i, "--out")?));
            }
            "--dry-run" => dry_run = true,
            "--allow-shortfall" => allow_shortfall = true,
            "--no-wake" => no_wake = true,
            "--wake-seconds" => {
                i += 1;
                let v = take_value(args, i, "--wake-seconds")?;
                let n = parse_num(&v, "唤醒时长")?;
                if n.is_nan() || n <= 0.0 {
                    return Err(CliError::Usage("唤醒时长必须为正".to_string()));
                }
                wake_seconds = Some(n);
            }
            "--wake-channels" | "--wake-channel" => {
                i += 1;
                let v = take_value(args, i, "--wake-channels")?;
                wake_channels = Some(parse_channel_list(&v)?);
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("不认识的选项 {other}")));
            }
            path => {
                if spec.is_some() {
                    return Err(CliError::Usage(format!("多余的参数 {path}")));
                }
                spec = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let spec = spec.ok_or_else(|| CliError::Usage("缺少 <spec.json>".to_string()))?;
    let mut plan = Plan::load(&spec)?;
    // CLI 覆盖 spec：显式给的选项优先（--no-wake 先应用，随后显式的时长/声道再打开）
    if no_wake {
        plan.wake.enabled = false;
    }
    if let Some(secs) = wake_seconds {
        plan.wake.enabled = true;
        plan.wake.seconds = secs;
    }
    if let Some(list) = wake_channels {
        plan.wake.enabled = true;
        plan.wake.channels = Some(list);
    }
    // 覆盖之后必须重新校验：覆盖同样能把计划改坏（比如指到静音声道）。
    plan.validate()?;

    let mut rendered = render::render(&plan)?;
    let out_path = out.unwrap_or_else(|| spec.with_extension("wav"));
    if !dry_run {
        rendered
            .write(&out_path)
            .map_err(|e| CliError::Fail(format!("写 WAV 失败：{e}")))?;
    }
    print!("{}", rendered.report.to_text(&plan));
    if dry_run {
        println!("\n--dry-run：只计算，未写文件。");
    } else {
        println!("\n已写出：{}", out_path.display());
    }
    match &rendered.report.wake {
        WakeStatus::Enabled(w) if !dry_run => {
            println!(
                "提醒：唤醒段在前 {:.2} s（声道 {:?}），随后 {:.2} s 静音，正式信号以此分隔。",
                w.seconds, w.channels, w.gap_seconds
            );
        }
        _ => {}
    }
    if rendered.report.ok() {
        Ok(EXIT_OK)
    } else if allow_shortfall {
        eprintln!(
            "khaen-render: 警告 —— 有 {} 个声道未达目标 SPL，因为给了 --allow-shortfall 返回 0；\
             这份文件不能用于测量（详见上面的结论）。",
            rendered.report.shortfalls.len()
        );
        Ok(EXIT_OK)
    } else {
        eprintln!(
            "khaen-render: 失败 —— 有 {} 个声道未达目标 SPL：{}",
            rendered.report.shortfalls.len(),
            rendered
                .report
                .shortfalls
                .iter()
                .map(|f| format!("声道 {}（差 {:.2} dB）", f.channel, f.deficit_db))
                .collect::<Vec<_>>()
                .join("，")
        );
        Ok(EXIT_SHORTFALL)
    }
}

fn run_inspect(args: &[String]) -> Result<i32, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut band_hz = (50.0f64, 200.0f64);
    let mut only: Option<Vec<usize>> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--band" => {
                i += 1;
                band_hz = parse_band(&take_value(args, i, "--band")?)?;
            }
            "--channel" => {
                i += 1;
                let list = parse_channel_list(&take_value(args, i, "--channel")?)?;
                only.get_or_insert_with(Vec::new).extend(list);
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("不认识的选项 {other}")));
            }
            p => {
                if path.is_some() {
                    return Err(CliError::Usage(format!("多余的参数 {p}")));
                }
                path = Some(PathBuf::from(p));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| CliError::Usage("缺少 <file.wav>".to_string()))?;
    let w = wav::read(&path).map_err(|e| CliError::Fail(format!("读 WAV 失败：{e}")))?;

    println!("文件：{}", path.display());
    println!(
        "格式：{} 声道 / {} Hz / {} bit 整数 PCM / {} 帧 / {:.3} s",
        w.channels,
        w.sample_rate,
        w.bits,
        w.frames,
        w.frames as f64 / w.sample_rate as f64
    );
    println!(
        "最长连续发声（20 ms 包络，门限 -60 dBFS）：{:.3} s",
        w.longest_run_s(0.02, -60.0)
    );
    println!(
        "声道  峰值dBFS  活动起(s)  活动止(s)  最长连续(s)  {:.0}–{:.0} Hz dBFS",
        band_hz.0, band_hz.1
    );
    let channels: Vec<usize> = match only {
        Some(list) => list,
        None => (0..w.channels).collect(),
    };
    for ch in channels {
        if ch >= w.channels {
            return Err(CliError::Fail(format!(
                "声道 {ch} 超出文件声道数 {}",
                w.channels
            )));
        }
        let peak = w.channel_peak(ch);
        if peak == 0.0 {
            // 整段数字静音：没必要为它算频谱和连续段（22 路里常有一大半是静音）
            println!(
                "{ch:>4}  {:>8}  {:>9}  {:>9}  {:>11.3}  {:>8}",
                "-inf", "-", "-", 0.0, "-inf"
            );
            continue;
        }
        let peak_db = format!("{:.2}", 20.0 * peak.log10());
        let x = w.channel_samples(ch);
        let spectrum = Spectrum::of(&x, w.sample_rate as f64);
        let (start, end) = match w.active_span(ch, 1e-4) {
            Some((a, b)) => (
                format!("{:.3}", a as f64 / w.sample_rate as f64),
                format!("{:.3}", (b + 1) as f64 / w.sample_rate as f64),
            ),
            None => ("-".to_string(), "-".to_string()),
        };
        let band_db = band::ms_to_dbfs(spectrum.band_ms(band_hz.0, band_hz.1));
        let band_text = if band_db.is_finite() {
            format!("{band_db:.2}")
        } else {
            "-inf".to_string()
        };
        println!(
            "{:>4}  {:>8}  {:>9}  {:>9}  {:>11.3}  {:>8}",
            ch,
            peak_db,
            start,
            end,
            w.channel_longest_run_s(ch, 0.02, -60.0),
            band_text
        );
    }
    Ok(EXIT_OK)
}

fn run_bands(args: &[String]) -> Result<i32, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut channel: Option<usize> = None;
    let mut band_hz: Option<(f64, f64)> = None;
    let mut grid = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--channel" => {
                i += 1;
                let list = parse_channel_list(&take_value(args, i, "--channel")?)?;
                if list.len() != 1 {
                    return Err(CliError::Usage("bands 一次只量一个声道".to_string()));
                }
                channel = Some(list[0]);
            }
            "--band" => {
                i += 1;
                band_hz = Some(parse_band(&take_value(args, i, "--band")?)?);
            }
            "--grid" => grid = true,
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("不认识的选项 {other}")));
            }
            p => {
                if path.is_some() {
                    return Err(CliError::Usage(format!("多余的参数 {p}")));
                }
                path = Some(PathBuf::from(p));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| CliError::Usage("缺少 <file.wav>".to_string()))?;
    let channel = channel.ok_or_else(|| CliError::Usage("缺少 --channel N".to_string()))?;
    let w = wav::read(&path).map_err(|e| CliError::Fail(format!("读 WAV 失败：{e}")))?;
    if channel >= w.channels {
        return Err(CliError::Fail(format!(
            "声道 {channel} 超出文件声道数 {}",
            w.channels
        )));
    }
    let x = w.channel_samples(channel);
    let spectrum = Spectrum::of(&x, w.sample_rate as f64);
    println!(
        "文件：{}  声道 {} / {} Hz",
        path.display(),
        channel,
        w.sample_rate
    );
    println!("中心Hz  下限Hz  上限Hz  电平dBFS");
    let list: Vec<f64> = if grid {
        band::THIRD_OCTAVE_CENTERS.to_vec()
    } else {
        let (lo, hi) = band_hz.ok_or_else(|| {
            CliError::Usage("要么给 --band lo,hi，要么给 --grid 走标准 1/3 倍频程".to_string())
        })?;
        band::third_octave_centers(lo, hi)
    };
    if list.is_empty() {
        return Err(CliError::Usage(
            "这个频段里没有标准 1/3 倍频程中心频率；请用 --band 指定一个具体频段".to_string(),
        ));
    }
    for fc in list {
        let (lo, hi) = band::band_edges(fc);
        let db = spectrum.band_dbfs(lo, hi);
        println!(
            "{fc:>7} {lo:>7.2} {hi:>7.2}  {}",
            if db.is_finite() {
                format!("{db:>8.2}")
            } else {
                "    -inf".to_string()
            }
        );
    }
    Ok(EXIT_OK)
}
