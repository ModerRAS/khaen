//! 设备状态快照 —— **只读**，永不写设备。
//!
//! 移植自 run_p5.py 的 DeviceState（行 352-497），但**有意删掉了全部写入路径**：
//! Python 版带一条 --allow-writes + --unmute-before-run 的 CueMix 单属性写入，
//! 以及结束时的 restore_and_report 写回。按工作区 AGENTS.md 5.1（用户 2026-11-25 立）：
//! - 未经用户明确授权不得写设备状态（CueMix/ALSA 音量/采样率/路由/任何 kCUEMIX 类属性）；
//! - 禁止批量写 CueMix（当日实测：批量写数百个属性后 MOTU 的 USB-CDC 控制网口失联，
//!   只能重新插拔或重绑 cdc_ether）；
//! - 只读诊断（快照 / 状态查询）允许。
//!
//! 自动恢复就是自动写入，所以本模块**不提供恢复**：快照只用来"记录并报告当前静音/音量/采样率
//! 状态"，测量前后各拍一次做比对，需要恢复由人决定。少一条能坏设备的路径。
//!
//! 因此本文件里没有任何 --set / --yes / 写属性调用；read_command 生成的命令行有测试盯着
//! （见 tests::readonly_command_never_contains_write_flags）。
//!
//! 开发机（Windows，无 cuemix_client.py / amixer）上优雅降级：快照记为不可用 + 原因，
//! 不 panic、不影响测量主体。

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::json::Json;

/// 会随"有没有 ALSA 流在跑"变化的属性：不参与"我改没改设置"的比对。
///
/// 与 run_p5.py 的 VOLATILE_KEYS 逐项一致。把它们算进差异会让每一轮测量都报"设备被改了"，
/// 从而让真正的差异被噪声淹没。
pub const VOLATILE_KEYS: [&str; 9] = [
    "kSampleRate",
    "kFPGALocked",
    "kPLLLocked",
    "kNetControlEnable",
    "kHostOutMixMode",
    "kDeviceMAC",
    "kDevUID",
    "kDevVersion",
    "kAPIVersion",
];

/// CueMix 只读客户端的配置。
#[derive(Clone, Debug, PartialEq)]
pub struct CuemixConfig {
    /// 客户端脚本路径（设备上是 /usr/local/lib/khaen/cuemix_client.py）
    pub client: PathBuf,
    /// 解释器
    pub python: String,
    /// MOTU 控制面地址（USB-CDC 网口）
    pub host: String,
    /// 控制面端口
    pub port: u16,
    /// 读多少秒后收工
    pub read_s: u64,
    /// 子进程超时（秒）
    pub timeout_s: u64,
}

impl Default for CuemixConfig {
    fn default() -> CuemixConfig {
        CuemixConfig {
            client: PathBuf::from("/usr/local/lib/khaen/cuemix_client.py"),
            python: "python3".to_string(),
            host: "169.254.111.126".to_string(),
            port: 1280,
            read_s: 8,
            timeout_s: 38,
        }
    }
}

/// 只读快照命令（纯函数，方便断言"绝不含写标志"）。
pub fn read_command(config: &CuemixConfig, out_path: &Path) -> Vec<String> {
    vec![
        config.python.clone(),
        config.client.display().to_string(),
        "--transport".to_string(),
        "ws".to_string(),
        "--host".to_string(),
        config.host.clone(),
        "--port".to_string(),
        config.port.to_string(),
        "--read".to_string(),
        config.read_s.to_string(),
        "--save".to_string(),
        out_path.display().to_string(),
    ]
}

/// CueMix 快照。
#[derive(Clone, Debug, PartialEq)]
pub struct CuemixSnapshot {
    /// 是否拿到快照
    pub available: bool,
    /// 快照文件
    pub file: Option<PathBuf>,
    /// 不可用原因（可用时为空串）
    pub reason: String,
    /// values 里的键值（保序）
    pub values: Vec<(String, Json)>,
}

impl CuemixSnapshot {
    /// 取某个属性。
    pub fn value(&self, key: &str) -> Option<&Json> {
        self.values
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// 一行摘要（对应 Python 的 kSampleRate/kClockSource/k48V/kiGain/kMuteEnable 打印）。
    pub fn summary_line(&self) -> String {
        if !self.available {
            return format!("CueMix 快照不可用：{}", self.reason);
        }
        let show = |key: &str| match self.value(key) {
            Some(Json::Num(value)) => format!("{value}"),
            Some(Json::Str(value)) => value.clone(),
            Some(Json::Bool(value)) => format!("{value}"),
            Some(other) => other.to_compact(),
            None => "?".to_string(),
        };
        format!(
            "CueMix 快照 OK（只读）：kSampleRate={} kClockSource={} k48V={} kiGain={} kMuteEnable={}",
            show("kSampleRate"),
            show("kClockSource"),
            show("k48V"),
            show("kiGain"),
            show("kMuteEnable")
        )
    }
}

/// 读一次 CueMix 快照并落成 JSON（只读；设备不在时降级）。
pub fn read_cuemix(config: &CuemixConfig, out_path: &Path) -> CuemixSnapshot {
    if !config.client.exists() {
        return CuemixSnapshot {
            available: false,
            file: None,
            reason: format!(
                "找不到 {}，跳过 CueMix 快照（只读诊断，不影响测量主体）",
                config.client.display()
            ),
            values: Vec::new(),
        };
    }
    let command = read_command(config, out_path);
    let output = Command::new(&command[0]).args(&command[1..]).output();
    match output {
        Err(error) => CuemixSnapshot {
            available: false,
            file: None,
            reason: format!("CueMix 客户端起不来：{error}"),
            values: Vec::new(),
        },
        Ok(output) => {
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let tail: String = stderr
                    .chars()
                    .rev()
                    .take(200)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                return CuemixSnapshot {
                    available: false,
                    file: None,
                    reason: format!(
                        "CueMix 读失败 rc={} {}",
                        output.status.code().unwrap_or(-1),
                        tail.trim()
                    ),
                    values: Vec::new(),
                };
            }
            match parse_snapshot_file(out_path) {
                Ok(values) => CuemixSnapshot {
                    available: true,
                    file: Some(out_path.to_path_buf()),
                    reason: String::new(),
                    values,
                },
                Err(error) => CuemixSnapshot {
                    available: false,
                    file: None,
                    reason: format!("CueMix 快照解析失败：{error}"),
                    values: Vec::new(),
                },
            }
        }
    }
}

fn parse_snapshot_file(path: &Path) -> Result<Vec<(String, Json)>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("读 {}: {error}", path.display()))?;
    let value = Json::parse(&text).map_err(|error| error.to_string())?;
    let values = value
        .get("values")
        .and_then(Json::as_obj)
        .ok_or_else(|| "快照里没有 values 对象".to_string())?;
    Ok(values.clone())
}

/// ALSA 控件快照（amixer -c N contents，只读）。
pub fn read_amixer(card: u32) -> Result<String, String> {
    let output = Command::new("amixer")
        .args(["-c", &card.to_string(), "contents"])
        .output()
        .map_err(|error| format!("起不了 amixer：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "amixer -c {card} 退出码 {}",
            output.status.code().unwrap_or(-1)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// 快照配置。
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotConfig {
    /// 快照文件落盘目录（通常 outdir/captures）
    pub capture_dir: PathBuf,
    /// 要拍的 ALSA 卡（默认 0、1）
    pub cards: Vec<u32>,
    /// CueMix 客户端配置；None = 不拍
    pub cuemix: Option<CuemixConfig>,
    /// 是否拍 ALSA
    pub amixer_enabled: bool,
}

impl SnapshotConfig {
    /// 只读默认：拍 card0/card1 + CueMix。
    pub fn new(capture_dir: impl Into<PathBuf>) -> SnapshotConfig {
        SnapshotConfig {
            capture_dir: capture_dir.into(),
            cards: vec![0, 1],
            cuemix: Some(CuemixConfig::default()),
            amixer_enabled: true,
        }
    }
}

/// 一次完整快照（只读）。
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceSnapshot {
    /// 拍摄时刻（Unix 秒，便于事后对日志）
    pub taken_epoch_s: i64,
    /// 每张卡的 amixer 输出（Err = 该卡不可用 + 原因）
    pub amixer: Vec<(u32, Result<String, String>)>,
    /// CueMix 快照
    pub cuemix: CuemixSnapshot,
}

impl DeviceSnapshot {
    /// 拍一次快照。任何一项失败都只记录原因，不中断。
    pub fn take(config: &SnapshotConfig) -> DeviceSnapshot {
        let mut amixer = Vec::new();
        if config.amixer_enabled {
            for card in &config.cards {
                amixer.push((*card, read_amixer(*card)));
            }
        }
        let cuemix = match &config.cuemix {
            Some(cuemix) => {
                let _ = std::fs::create_dir_all(&config.capture_dir);
                let path = config.capture_dir.join("cuemix_snapshot.json");
                read_cuemix(cuemix, &path)
            }
            None => CuemixSnapshot {
                available: false,
                file: None,
                reason: "按参数跳过 CueMix 快照（--no-cuemix）".to_string(),
                values: Vec::new(),
            },
        };
        DeviceSnapshot {
            taken_epoch_s: now_epoch_s(),
            amixer,
            cuemix,
        }
    }

    /// 日志/报告里的多行描述。
    pub fn describe(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for (card, result) in &self.amixer {
            match result {
                Ok(text) => {
                    let _ = writeln!(out, "  AMIX card{card} 快照 {} 字节（只读）", text.len());
                }
                Err(error) => {
                    let _ = writeln!(out, "  AMIX card{card} 不可用：{error}");
                }
            }
        }
        if self.amixer.is_empty() {
            let _ = writeln!(out, "  AMIX 快照：按参数跳过（--no-amixer）");
        }
        let _ = writeln!(out, "  {}", self.cuemix.summary_line());
        out
    }
}

/// 测量前后比对结果（只报告，不写回）。
#[derive(Clone, Debug, PartialEq)]
pub struct StateComparison {
    /// ALSA 是否逐字节相同
    pub amixer_same: bool,
    /// 有差异的卡
    pub amixer_diffs: Vec<u32>,
    /// CueMix 设置类属性是否相同（None = 至少一侧不可用，无法判定）
    pub cuemix_same: Option<bool>,
    /// 设置类属性的差异 (key, before, after)
    pub changed: Vec<(String, Option<Json>, Option<Json>)>,
    /// 随流变化、忽略的差异
    pub volatile: Vec<(String, Option<Json>, Option<Json>)>,
}

impl StateComparison {
    /// 整体是否「没有可疑差异」。
    pub fn ok(&self) -> bool {
        self.amixer_same && self.cuemix_same.unwrap_or(true)
    }

    /// 多行报告。
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        if self.amixer_same {
            let _ = writeln!(out, "  ALSA：与测量前一致（未改动）");
        } else {
            let cards: Vec<String> = self.amixer_diffs.iter().map(u32::to_string).collect();
            let _ = writeln!(out, "  ALSA：card{} 与测量前不同！", cards.join(", card"));
        }
        match self.cuemix_same {
            Some(true) => {
                let _ = writeln!(
                    out,
                    "  CueMix：设置类属性与测量前完全一致（未改动；随流变化项 {} 个已忽略）",
                    self.volatile.len()
                );
            }
            Some(false) => {
                let _ = writeln!(out, "  CueMix：{} 个设置属性变化：", self.changed.len());
                for (key, before, after) in self.changed.iter().take(12) {
                    let _ = writeln!(
                        out,
                        "    {key}: {} -> {}",
                        before.as_ref().map(Json::to_compact).unwrap_or_default(),
                        after.as_ref().map(Json::to_compact).unwrap_or_default()
                    );
                }
            }
            None => {
                let _ = writeln!(
                    out,
                    "  CueMix：无可比快照（只读诊断；需要人工确认静音/音量）"
                );
            }
        }
        if !self.volatile.is_empty() {
            let keys: Vec<&str> = self
                .volatile
                .iter()
                .map(|(key, _, _)| key.as_str())
                .collect();
            let _ = writeln!(out, "  随流变化（不算设置写入）：{}", keys.join(", "));
        }
        out
    }
}

/// 比对两次快照（纯函数）。
pub fn compare(before: &DeviceSnapshot, after: &DeviceSnapshot) -> StateComparison {
    let mut amixer_diffs = Vec::new();
    for (card, before_text) in &before.amixer {
        let after_text = after
            .amixer
            .iter()
            .find(|(other, _)| other == card)
            .map(|(_, result)| result);
        // 两侧都读不到（同一条错误）算"同一个状态"：不能把"读不到"当成"被改过"，
        // 否则开发机/拔线场景会永远报差异，真正的差异反而被淹没。
        let same = match (before_text, after_text) {
            (Ok(left), Some(Ok(right))) => left == right,
            (Err(left), Some(Err(right))) => left == right,
            _ => false,
        };
        if !same {
            amixer_diffs.push(*card);
        }
    }
    let amixer_same = amixer_diffs.is_empty();

    let (cuemix_same, changed, volatile) = if !before.cuemix.available || !after.cuemix.available {
        (None, Vec::new(), Vec::new())
    } else {
        let mut changed = Vec::new();
        let mut volatile = Vec::new();
        for (key, before_value) in &before.cuemix.values {
            let after_value = after.cuemix.value(key);
            if Some(before_value) != after_value {
                let entry = (
                    key.clone(),
                    Some(before_value.clone()),
                    after_value.cloned(),
                );
                if VOLATILE_KEYS.contains(&key.as_str()) {
                    volatile.push(entry);
                } else {
                    changed.push(entry);
                }
            }
        }
        // 新出现的键也算变化（除非是 volatile）
        for (key, after_value) in &after.cuemix.values {
            if before.cuemix.value(key).is_none() {
                let entry = (key.clone(), None, Some(after_value.clone()));
                if VOLATILE_KEYS.contains(&key.as_str()) {
                    volatile.push(entry);
                } else {
                    changed.push(entry);
                }
            }
        }
        (Some(changed.is_empty()), changed, volatile)
    };

    StateComparison {
        amixer_same,
        amixer_diffs,
        cuemix_same,
        changed,
        volatile,
    }
}

/// 残留音频进程（只读；非 Linux 平台返回 Err）。
pub fn leftover_audio_processes() -> Result<Vec<String>, String> {
    let output = Command::new("pgrep")
        .args(["-fa", "aplay|arecord"])
        .output()
        .map_err(|error| format!("起不了 pgrep（非 Linux 平台正常）：{error}"))?;
    if !output.status.success() {
        // pgrep 没匹配到任何进程时退出码是 1，这不是错误。
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .filter(|line| !line.contains("pgrep") && !line.trim().is_empty())
        .map(str::to_string)
        .collect())
}

/// 当前 Unix 秒。
pub fn now_epoch_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_with(values: &[(&str, Json)]) -> DeviceSnapshot {
        DeviceSnapshot {
            taken_epoch_s: 0,
            amixer: Vec::new(),
            cuemix: CuemixSnapshot {
                available: true,
                file: None,
                reason: String::new(),
                values: values
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.clone()))
                    .collect(),
            },
        }
    }

    #[test]
    fn readonly_command_never_contains_write_flags() {
        // 这条测试是本模块的"不许写设备"证据：命令行里出现 --set/--yes 就是违规。
        let config = CuemixConfig::default();
        let command = read_command(&config, Path::new("/tmp/x.json"));
        let joined = command.join(" ");
        for forbidden in ["--set", "--yes", "--unmute", "--mute"] {
            assert!(
                !joined.contains(forbidden),
                "只读命令里出现了写标志 {forbidden}: {joined}"
            );
        }
        for required in ["--read", "--save", "--transport"] {
            assert!(joined.contains(required), "缺少 {required}: {joined}");
        }
    }

    #[test]
    fn missing_client_degrades_instead_of_panicking() {
        let config = CuemixConfig {
            client: PathBuf::from("/definitely/not/here/cuemix_client.py"),
            ..CuemixConfig::default()
        };
        let dir = std::env::temp_dir().join(format!("khaen-measure-cuemix-{}", std::process::id()));
        let snapshot = read_cuemix(&config, &dir.join("before.json"));
        assert!(!snapshot.available);
        assert!(snapshot.values.is_empty());
        assert!(snapshot.reason.contains("找不到"), "{}", snapshot.reason);
        // 摘要行也必须说明不可用，而不是装作拿到了
        assert!(snapshot.summary_line().contains("不可用"));
    }

    #[test]
    fn full_snapshot_on_a_machine_without_devices_is_still_safe() {
        // 开发机（无 amixer / 无 cuemix 客户端）：所有项都不可用，但不 panic、不返回 Result
        let dir =
            std::env::temp_dir().join(format!("khaen-measure-snapshot-{}", std::process::id()));
        let config = SnapshotConfig {
            capture_dir: dir.clone(),
            cards: vec![0, 1],
            cuemix: Some(CuemixConfig {
                client: PathBuf::from("/definitely/not/here/cuemix_client.py"),
                ..CuemixConfig::default()
            }),
            amixer_enabled: true,
        };
        let snapshot = DeviceSnapshot::take(&config);
        assert_eq!(snapshot.amixer.len(), 2);
        for (_, result) in &snapshot.amixer {
            assert!(result.is_err(), "开发机上 amixer 不应可用");
        }
        let text = snapshot.describe();
        assert!(text.contains("AMIX card0 不可用"), "{text}");
        assert!(text.contains("CueMix 快照不可用"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identical_snapshots_report_no_change() {
        let before = snapshot_with(&[("kMuteEnable", Json::Num(1.0)), ("kiGain", Json::Num(0.0))]);
        let after = before.clone();
        let comparison = compare(&before, &after);
        assert!(comparison.ok());
        assert_eq!(comparison.cuemix_same, Some(true));
        assert!(comparison.amixer_same);
        assert!(comparison.changed.is_empty());
        assert!(comparison.render().contains("完全一致"));
    }

    #[test]
    fn volatile_only_changes_are_reported_but_not_counted_as_edits() {
        let before = snapshot_with(&[
            ("kSampleRate", Json::Num(48000.0)),
            ("kMuteEnable", Json::Num(1.0)),
        ]);
        let after = snapshot_with(&[
            ("kSampleRate", Json::Num(176400.0)),
            ("kMuteEnable", Json::Num(1.0)),
        ]);
        let comparison = compare(&before, &after);
        assert!(comparison.ok(), "volatile 差异不应判成「改了设备」");
        assert_eq!(comparison.cuemix_same, Some(true));
        assert_eq!(comparison.volatile.len(), 1);
        assert!(comparison.changed.is_empty());
        let text = comparison.render();
        assert!(text.contains("随流变化"), "{text}");
        assert!(text.contains("kSampleRate"), "{text}");
    }

    #[test]
    fn real_setting_change_is_flagged() {
        let before = snapshot_with(&[("kMuteEnable", Json::Num(1.0)), ("k48V", Json::Num(0.0))]);
        let after = snapshot_with(&[("kMuteEnable", Json::Num(0.0)), ("k48V", Json::Num(0.0))]);
        let comparison = compare(&before, &after);
        assert!(!comparison.ok());
        assert_eq!(comparison.cuemix_same, Some(false));
        assert_eq!(comparison.changed.len(), 1);
        assert_eq!(comparison.changed[0].0, "kMuteEnable");
        let text = comparison.render();
        assert!(text.contains("kMuteEnable: 1 -> 0"), "{text}");
    }

    #[test]
    fn one_sided_snapshot_yields_unknown_not_a_false_all_clear() {
        let before = snapshot_with(&[("kMuteEnable", Json::Num(1.0))]);
        let mut after = before.clone();
        after.cuemix.available = false;
        after.cuemix.values.clear();
        let comparison = compare(&before, &after);
        // 不可判定必须是 None，不能说"一致"（那会把没读到当成没变化）
        assert_eq!(comparison.cuemix_same, None);
        assert!(comparison.ok(), "不可判定不应判成失败");
        assert!(comparison.render().contains("无可比快照"));
    }

    #[test]
    fn amixer_difference_is_detected() {
        let mut before = snapshot_with(&[]);
        before.amixer = vec![
            (
                0,
                Ok("Simple mixer control 'A',0\n  Mono: Playback 10 [50%]".to_string()),
            ),
            (1, Err("amixer 不可用".to_string())),
        ];
        let mut after = before.clone();
        after.amixer[0] = (
            0,
            Ok("Simple mixer control 'A',0\n  Mono: Playback 20 [80%]".to_string()),
        );
        let comparison = compare(&before, &after);
        assert!(!comparison.amixer_same);
        assert_eq!(comparison.amixer_diffs, vec![0]);
        assert!(!comparison.ok());
        assert!(comparison.render().contains("card0 与测量前不同"));
    }

    #[test]
    fn leftover_process_probe_never_panics() {
        // 非 Linux 平台上这里必然是 Err（起不了 pgrep），Linux 上是 Ok(vec)
        match leftover_audio_processes() {
            Ok(processes) => {
                assert!(processes.iter().all(|line| !line.is_empty()));
            }
            Err(error) => assert!(error.contains("pgrep"), "{error}"),
        }
    }

    #[test]
    fn now_epoch_is_plausible() {
        // 2026-01-01 之后、2100 年之前；防止把秒/毫秒搞混
        let now = now_epoch_s();
        assert!(now > 1_767_225_600, "{now}");
        assert!(now < 4_102_444_800, "{now}");
    }
}
