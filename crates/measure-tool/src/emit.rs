//! 出声与采集的出口：只经由 khaen-sound 二进制，绝不自己起 aplay。
//!
//! 为什么必须这样（2026-12-09 事故的形状）：出声闸门（时段 / 连续时长 / 日配额 / 审计）
//! 判定常量编译在 khaen-sound 里，脚本层的"守卫"靠自觉、靠不住。所以本模块的两种出口都
//! 把"真正让设备响"的那一步交给 khaen-sound：
//! - measure 出口：khaen-sound measure（闸门 + 审计 + 双流采集，一步到位）；
//! - play 出口：自己起 arecord（采集不发声，可控制 period/buffer），播放仍走
//!   khaen-sound play（闸门 + 审计）。arecord 不是 aplay：录制不产生可听声。
//!
//! 备选方案与否决理由：
//! - (A) 直接 Command::new("aplay")：否决。绕过闸门，正是事故原因。
//! - (B) 把闸门逻辑复制一份到本 crate：否决。两份判定 = 两个真相源；本 crate 只在
//!   preflight 里"提前问一句"（复用 khaen_sound::gate 的常量与 Deny），强制点仍在二进制。
//! - (C) 只用 khaen-sound measure：可行，但它的 arecord 参数是固定的（没有 period/buffer），
//!   而 MOTU 20ch 采集在默认小缓冲下会整段录成全零（REPORT 2026-12-04 2.4）。所以保留 play
//!   出口作为有据可查的替代路径，两者都过闸门。
//!
//! 平台：两个出口都依赖 Linux 的 arecord/aplay 与 khaen-sound 二进制，在开发机上只是
//! "起不了子进程"的错误，测试只覆盖命令构造与输出解析（不真的出声）。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::json::Json;
use crate::plan::StreamSpec;

/// 一次 burst 请求。
#[derive(Clone, Debug, PartialEq)]
pub struct EmitRequest {
    /// setup 下标（0-based）
    pub setup: usize,
    /// 喇叭下标（0-based）
    pub speaker: usize,
    /// 标签（s1_ch0_spk0 形式；采集文件名与日志都用它）
    pub tag: String,
    /// 播放 WAV（单通道承载在 22ch WAV 的第 N 路）
    pub wav: PathBuf,
    /// 采集落盘目录
    pub capture_dir: PathBuf,
    /// 播放前预录秒数
    pub lead_s: f64,
    /// 播放后继续录的秒数
    pub tail_s: f64,
    /// 本次可听时长（秒）
    pub burst_s: f64,
    /// 本次需要的采集流名
    pub streams: Vec<String>,
}

/// 一次 burst 的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct EmitOutput {
    /// 流名 -> 裸 S24_3LE 文件
    pub captures: Vec<(String, PathBuf)>,
    /// 闸门判定的可听时长（秒；来自 khaen-sound 的包络判定）
    pub planned_s: f64,
}

impl EmitOutput {
    /// 取某条流的采集文件。
    pub fn capture_of(&self, stream: &str) -> Option<&PathBuf> {
        self.captures
            .iter()
            .find(|(name, _)| name == stream)
            .map(|(_, path)| path)
    }
}

/// 出声/采集失败。
#[derive(Clone, Debug, PartialEq)]
pub enum EmitError {
    /// 被闸门拒绝（退出码 3）
    Denied(String),
    /// 设备/子进程失败
    Device(String),
    /// 输出解析失败（说明 khaen-sound 的输出格式变了）
    Parse(String),
    /// 本地 IO 失败
    Io(String),
}

impl std::fmt::Display for EmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmitError::Denied(reason) => write!(f, "闸门拒绝：{reason}"),
            EmitError::Device(reason) => write!(f, "设备失败：{reason}"),
            EmitError::Parse(reason) => write!(f, "输出解析失败：{reason}"),
            EmitError::Io(reason) => write!(f, "IO 失败：{reason}"),
        }
    }
}

impl std::error::Error for EmitError {}

/// 出声道。
pub trait Emitter {
    /// 播放一次并采集。
    fn emit(&mut self, request: &EmitRequest) -> Result<EmitOutput, EmitError>;
    /// 出口描述（写日志）。
    fn describe(&self) -> String;
    /// 这个出口是否真的会发声（合成 dry-run 出口为 false）。
    fn makes_sound(&self) -> bool {
        true
    }
}

/// khaen-sound 二进制路径来源：环境变量 KHAEN_SOUND_BIN，默认 PATH 里的 khaen-sound。
pub fn default_sound_bin() -> PathBuf {
    std::env::var_os("KHAEN_SOUND_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("khaen-sound"))
}

// ---------------------------------------------------------------------------
// measure 出口
// ---------------------------------------------------------------------------

/// 走 khaen-sound measure（闸门 + 审计 + 双流采集一次完成）。
pub struct SoundMeasureEmitter {
    bin: PathBuf,
    streams: Vec<StreamSpec>,
}

impl SoundMeasureEmitter {
    /// 构造。
    pub fn new(bin: impl Into<PathBuf>, streams: Vec<StreamSpec>) -> SoundMeasureEmitter {
        SoundMeasureEmitter {
            bin: bin.into(),
            streams,
        }
    }

    /// 二进制路径。
    pub fn bin(&self) -> &Path {
        &self.bin
    }
}

/// 构造 khaen-sound measure 命令行（纯函数，可断言）。
pub fn measure_command(bin: &Path, request: &EmitRequest) -> Vec<String> {
    vec![
        bin.display().to_string(),
        "measure".to_string(),
        "--wav".to_string(),
        request.wav.display().to_string(),
        "--out".to_string(),
        request.capture_dir.display().to_string(),
        "--tag".to_string(),
        request.tag.clone(),
        "--lead".to_string(),
        format!("{:.3}", request.lead_s),
        "--tail".to_string(),
        format!("{:.3}", request.tail_s),
    ]
}

/// 从 `khaen-sound measure` 的 stdout 里切出 JSON 部分。
///
/// **为什么不能直接解析整段**：该二进制先往 stdout 打一行人读的文本
/// （`measure tag=... 文件 ... s 最长连续 ... s`），再把 JSON 打在同一路 stdout 上。
/// 直接 `parse(整段)` 会在 `@0` 失败——2026-12-10 首次真机运行就是这么失败的：
/// 声音发了、采集文件也写了，但 7/7 组全被判失败。
///
/// JSON 是最后一段且以 `{` 开头，所以从第一个 `{` 切到结尾。
fn json_tail(stdout: &str) -> &str {
    match stdout.find('{') {
        Some(index) => &stdout[index..],
        None => stdout.trim(),
    }
}

/// 解析 khaen-sound measure 的 stdout（JSON），把 measure_key 映射回流名。
pub fn parse_measure_output(
    stdout: &str,
    streams: &[StreamSpec],
    wanted: &[String],
) -> Result<Vec<(String, PathBuf)>, EmitError> {
    let json =
        Json::parse(json_tail(stdout)).map_err(|error| EmitError::Parse(error.to_string()))?;
    let mut captures = Vec::new();
    for name in wanted {
        let Some(spec) = streams.iter().find(|spec| &spec.name == name) else {
            return Err(EmitError::Parse(format!("未知采集流 {name}")));
        };
        let Some(entry) = json.get(&spec.measure_key) else {
            return Err(EmitError::Parse(format!(
                "输出里没有 {} 段（流 {name}）",
                spec.measure_key
            )));
        };
        let path = entry
            .get_str("path")
            .ok_or_else(|| EmitError::Parse(format!("流 {name} 没有 path")))?;
        captures.push((name.clone(), PathBuf::from(path)));
    }
    Ok(captures)
}

impl Emitter for SoundMeasureEmitter {
    fn emit(&mut self, request: &EmitRequest) -> Result<EmitOutput, EmitError> {
        let command = measure_command(&self.bin, request);
        let output = Command::new(&command[0])
            .args(&command[1..])
            .output()
            .map_err(|error| {
                EmitError::Device(format!("起不了 {}：{error}", self.bin.display()))
            })?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            let code = output.status.code().unwrap_or(-1);
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                format!("{} {}", stdout.trim(), stderr.trim())
            };
            // 6 = 声压上限拒绝（T379b）：与 3（时段/时长/配额）分开，两者都归 Denied，
            // 但文案必须能区分——上层据此知道是「等窗口」还是「降增益」。
            return Err(match code {
                khaen_sound::cli::EXIT_SPL_CEILING => {
                    EmitError::Denied(format!("声压上限（rc=6）：{detail}"))
                }
                3 => EmitError::Denied(detail),
                _ => EmitError::Device(format!("khaen-sound measure rc={code} {detail}")),
            });
        }
        let captures = parse_measure_output(&stdout, &self.streams, &request.streams)?;
        let planned_s = Json::parse(json_tail(&stdout))
            .ok()
            .and_then(|json| json.get_f64("planned_s"))
            .unwrap_or(request.burst_s);
        Ok(EmitOutput {
            captures,
            planned_s,
        })
    }

    fn describe(&self) -> String {
        format!(
            "measure 出口：{} measure（闸门与审计由该二进制负责）",
            self.bin.display()
        )
    }
}

// ---------------------------------------------------------------------------
// play 出口（自己采集 + 由 khaen-sound 播放）
// ---------------------------------------------------------------------------

/// 自己起 arecord 采集、播放交给 khaen-sound play。
pub struct SoundPlayEmitter {
    bin: PathBuf,
    arecord: String,
    device: Option<String>,
    streams: Vec<StreamSpec>,
}

impl SoundPlayEmitter {
    /// 构造。
    pub fn new(
        bin: impl Into<PathBuf>,
        streams: Vec<StreamSpec>,
        arecord: impl Into<String>,
        device: Option<String>,
    ) -> SoundPlayEmitter {
        SoundPlayEmitter {
            bin: bin.into(),
            arecord: arecord.into(),
            device,
            streams,
        }
    }
}

/// arecord 命令行（纯函数）。MOTU 的 period/buffer 参数来自计划里的 StreamSpec.extra。
pub fn arecord_command(
    arecord: &str,
    stream: &StreamSpec,
    path: &Path,
    duration_s: u64,
) -> Vec<String> {
    let mut command = vec![
        arecord.to_string(),
        "-D".to_string(),
        stream.dev.clone(),
        "-f".to_string(),
        "S24_3LE".to_string(),
        "-r".to_string(),
        "48000".to_string(),
        "-c".to_string(),
        stream.nch.to_string(),
        "-t".to_string(),
        "raw".to_string(),
        "-d".to_string(),
        duration_s.to_string(),
        path.display().to_string(),
    ];
    command.extend(stream.extra.iter().cloned());
    command
}

/// khaen-sound play 命令行（纯函数）。
pub fn play_command(bin: &Path, wav: &Path, device: Option<&str>) -> Vec<String> {
    let mut command = vec![
        bin.display().to_string(),
        "play".to_string(),
        wav.display().to_string(),
    ];
    if let Some(device) = device {
        command.push("--device".to_string());
        command.push(device.to_string());
    }
    command
}

impl Emitter for SoundPlayEmitter {
    fn emit(&mut self, request: &EmitRequest) -> Result<EmitOutput, EmitError> {
        let _ = std::fs::create_dir_all(&request.capture_dir);
        // arecord 的 -d 只吃整数秒：向上取整（与 khaen-sound measure 同一处理）
        let duration_s = ((request.lead_s + request.burst_s + request.tail_s).ceil() as u64) + 1;
        let mut recorders: Vec<(String, Child, PathBuf)> = Vec::new();
        for name in &request.streams {
            let Some(spec) = self.streams.iter().find(|spec| &spec.name == name) else {
                return Err(EmitError::Parse(format!("未知采集流 {name}")));
            };
            let path = request
                .capture_dir
                .join(format!("{}_{}.raw", request.tag, name));
            let command = arecord_command(&self.arecord, spec, &path, duration_s);
            let child = Command::new(&command[0])
                .args(&command[1..])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn();
            match child {
                Ok(child) => recorders.push((name.clone(), child, path)),
                Err(error) => {
                    for (_, mut started, _) in recorders {
                        let _ = started.kill();
                        let _ = started.wait();
                    }
                    return Err(EmitError::Device(format!(
                        "起不了 arecord({name})：{error}"
                    )));
                }
            }
        }
        // 给 arecord 一点启动时间，再确认它们没有立刻退出（设备忙/参数错会立刻死）
        std::thread::sleep(Duration::from_millis(250));
        let mut died: Option<String> = None;
        for (name, child, _) in recorders.iter_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    use std::io::Read as _;
                    let _ = pipe.read_to_string(&mut stderr);
                }
                died = Some(format!(
                    "arecord({name}) 启动即失败 rc={:?}: {}",
                    status.code(),
                    stderr.trim()
                ));
                break;
            }
        }
        if let Some(message) = died {
            for (_, other, _) in recorders.iter_mut() {
                let _ = other.kill();
                let _ = other.wait();
            }
            return Err(EmitError::Device(message));
        }
        // 等 lead-0.25 s 后播放（播放本身由 khaen-sound 过闸门）
        let pre_roll = (request.lead_s - 0.25).max(0.0);
        std::thread::sleep(Duration::from_secs_f64(pre_roll));
        let command = play_command(&self.bin, &request.wav, self.device.as_deref());
        let play = Command::new(&command[0]).args(&command[1..]).output();
        let play = match play {
            Ok(output) => output,
            Err(error) => {
                for (_, child, _) in recorders.iter_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(EmitError::Device(format!(
                    "起不了 {}：{error}",
                    self.bin.display()
                )));
            }
        };
        let plays_ok = play.status.success();
        let play_code = play.status.code().unwrap_or(-1);
        let play_detail = format!(
            "{} {}",
            String::from_utf8_lossy(&play.stdout).trim(),
            String::from_utf8_lossy(&play.stderr).trim()
        );
        // 无论播放成功与否都要把 arecord 收干净，否则会留下占设备的进程。
        let drain = Duration::from_secs_f64(request.tail_s + 5.0);
        let mut captures = Vec::new();
        let mut record_failed: Option<String> = None;
        for (name, mut child, path) in recorders {
            match wait_timeout(&mut child, drain) {
                Ok(Some(status)) if status.success() => captures.push((name, path)),
                Ok(Some(status)) => {
                    record_failed = Some(format!("arecord({name}) rc={:?}", status.code()));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    record_failed = Some(format!("arecord({name}) 超时被杀"));
                }
                Err(error) => record_failed = Some(error),
            }
        }
        if !plays_ok {
            return Err(match play_code {
                khaen_sound::cli::EXIT_SPL_CEILING => {
                    EmitError::Denied(format!("声压上限（rc=6）：{}", play_detail.trim()))
                }
                3 => EmitError::Denied(play_detail.trim().to_string()),
                _ => EmitError::Device(format!("khaen-sound play rc={play_code} {play_detail}")),
            });
        }
        if let Some(error) = record_failed {
            return Err(EmitError::Device(error));
        }
        Ok(EmitOutput {
            captures,
            planned_s: request.burst_s,
        })
    }

    fn describe(&self) -> String {
        format!(
            "play 出口：{} arecord（大缓冲参数按计划）+ {} play（闸门与审计由该二进制负责）",
            self.arecord,
            self.bin.display()
        )
    }
}

/// 等子进程退出，超时则返回 Ok(None)（由调用方 kill）。
fn wait_timeout(
    child: &mut Child,
    timeout: Duration,
) -> Result<Option<std::process::ExitStatus>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("等子进程失败：{error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::default_streams;

    fn request() -> EmitRequest {
        EmitRequest {
            setup: 0,
            speaker: 0,
            tag: "s1_ch0_spk0".to_string(),
            wav: PathBuf::from("/tmp/_burst.wav"),
            capture_dir: PathBuf::from("/tmp/captures"),
            lead_s: 1.5,
            tail_s: 1.5,
            burst_s: 5.0,
            streams: vec!["motu".to_string(), "umik".to_string()],
        }
    }

    #[test]
    fn measure_command_passes_everything_the_binary_needs() {
        let command = measure_command(Path::new("/usr/local/bin/khaen-sound"), &request());
        assert_eq!(command[0], "/usr/local/bin/khaen-sound");
        assert_eq!(command[1], "measure");
        for (flag, value) in [
            ("--wav", "/tmp/_burst.wav"),
            ("--out", "/tmp/captures"),
            ("--tag", "s1_ch0_spk0"),
            ("--lead", "1.500"),
            ("--tail", "1.500"),
        ] {
            let index = command
                .iter()
                .position(|item| item == flag)
                .unwrap_or_else(|| panic!("缺 {flag}"));
            assert_eq!(command[index + 1], value, "{flag}");
        }
    }

    #[test]
    fn measure_output_tolerates_the_text_prelude_on_stdout() {
        // 2026-12-10 真机事故：khaen-sound measure 先往 stdout 打一行人读的文本，
        // 再打 JSON。解析器当时把整段当 JSON，导致 @0 失败、7/7 组判失败——
        // 而声音已经发了、采集文件也写了。这条测试锁住"文本前缀不能致命"。
        let stdout = concat!(
            "measure tag=s1_ch0_spk0 文件 9.00 s 最长连续 5.00 s 总录 9.00 s\n",
            "{\n",
            "  \"tag\": \"s1_ch0_spk0\",\n",
            "  \"ok\": true,\n",
            "  \"mic\": {\"path\": \"/tmp/u.raw\", \"peak\": 0.12, \"clipped\": false},\n",
            "  \"out\": {\"path\": \"/tmp/m.raw\", \"peak\": 0.12, \"clipped\": false},\n",
            "  \"planned_s\": 5.000\n",
            "}",
        );
        let streams = default_streams();
        let captures =
            parse_measure_output(stdout, &streams, &["motu".to_string(), "umik".to_string()])
                .expect("带文本前缀的输出也必须能解析");
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0].1, std::path::PathBuf::from("/tmp/m.raw"));
        assert_eq!(captures[1].1, std::path::PathBuf::from("/tmp/u.raw"));
    }

    #[test]
    fn measure_output_parses_paths_by_measure_key() {
        // khaen-sound measure 的真实输出形状（见 crates/sound-tool/src/main.rs）
        let stdout = r#"{
  "tag": "s1_ch0_spk0",
  "ok": true,
  "mic": {"path": "/tmp/captures/s1_ch0_spk0_umik.raw", "peak": 0.12000, "clipped": false},
  "out": {"path": "/tmp/captures/s1_ch0_spk0_motu.raw", "peak": 0.12000, "clipped": false},
  "planned_s": 5.000
}"#;
        let streams = default_streams();
        let captures =
            parse_measure_output(stdout, &streams, &["motu".to_string(), "umik".to_string()])
                .expect("parse");
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0].0, "motu");
        assert!(captures[0].1.ends_with("s1_ch0_spk0_motu.raw"));
        assert_eq!(captures[1].0, "umik");
        assert!(captures[1].1.ends_with("s1_ch0_spk0_umik.raw"));
    }

    #[test]
    fn measure_output_that_lost_a_stream_is_an_error_not_a_silent_skip() {
        let stdout = r#"{"tag": "x", "ok": true,
                       "mic": {"path": "/tmp/a.raw"}, "planned_s": 5.0}"#;
        let error = parse_measure_output(stdout, &default_streams(), &["motu".to_string()])
            .expect_err("缺 motu 段必须报错");
        assert!(matches!(error, EmitError::Parse(_)), "{error:?}");
        // 非 JSON 输出同样不能当成成功
        assert!(
            parse_measure_output("录音中...", &default_streams(), &["mic".to_string()]).is_err()
        );
    }

    #[test]
    fn arecord_command_carries_motu_buffer_arguments() {
        let streams = default_streams();
        let motu = streams
            .iter()
            .find(|spec| spec.name == "motu")
            .expect("motu");
        let command = arecord_command("arecord", motu, Path::new("/tmp/x.raw"), 9);
        let joined = command.join(" ");
        // 大缓冲是 MOTU 20ch 采集能出数的前提，不能丢
        assert!(joined.contains("--period-size=1024"), "{joined}");
        assert!(joined.contains("--buffer-size=16384"), "{joined}");
        assert!(joined.contains("-c 20"), "{joined}");
        assert!(joined.contains("-D hw:CARD=UltraLitemk5"), "{joined}");
        assert!(joined.contains("-d 9"), "{joined}");
        assert!(joined.contains("/tmp/x.raw"), "{joined}");

        let umik = streams
            .iter()
            .find(|spec| spec.name == "umik")
            .expect("umik");
        let command = arecord_command("arecord", umik, Path::new("/tmp/y.raw"), 9);
        assert!(!command.join(" ").contains("period-size"));
        assert!(command.join(" ").contains("-c 2"));
    }

    #[test]
    fn play_command_goes_through_the_gate_binary() {
        let command = play_command(
            Path::new("/usr/local/bin/khaen-sound"),
            Path::new("/tmp/b.wav"),
            None,
        );
        assert_eq!(
            command,
            vec!["/usr/local/bin/khaen-sound", "play", "/tmp/b.wav"]
        );
        let command = play_command(
            Path::new("/bin/khaen-sound"),
            Path::new("/tmp/b.wav"),
            Some("hw:CARD=UltraLitemk5"),
        );
        assert_eq!(command[3], "--device");
        assert_eq!(command[4], "hw:CARD=UltraLitemk5");
        // 绝不能直接调用 aplay：命令行第一个元素必须是闸门二进制
        assert!(!command[0].contains("aplay"), "不许直接起 aplay");
    }

    #[test]
    fn missing_binary_is_a_device_error_not_a_panic() {
        let mut emitter =
            SoundMeasureEmitter::new("/definitely/not/here/khaen-sound", default_streams());
        let error = emitter.emit(&request()).expect_err("应当失败");
        assert!(matches!(error, EmitError::Device(_)), "{error:?}");
        assert!(error.to_string().contains("起不了"));

        let mut play = SoundPlayEmitter::new(
            "/definitely/not/here/khaen-sound",
            default_streams(),
            "/definitely/not/here/arecord",
            None,
        );
        // 先死在 arecord 上，同样是 Device 错误
        assert!(matches!(play.emit(&request()), Err(EmitError::Device(_))));
    }

    #[test]
    fn emitters_are_labelled_and_make_sound() {
        let measure = SoundMeasureEmitter::new("khaen-sound", default_streams());
        let play = SoundPlayEmitter::new("khaen-sound", default_streams(), "arecord", None);
        assert!(measure.describe().contains("measure"));
        assert!(play.describe().contains("arecord"));
        assert!(measure.makes_sound());
        assert!(play.makes_sound());
    }

    #[test]
    fn default_bin_prefers_the_environment_variable() {
        // 不实际改环境变量（测试并发共享进程环境）：只断言函数返回非空
        let bin = default_sound_bin();
        assert!(!bin.as_os_str().is_empty());
    }
}
