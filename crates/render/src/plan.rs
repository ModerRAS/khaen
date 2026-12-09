//! 渲染计划（spec JSON）：一次测量要放什么、每声道多少增益的依据在哪。
//!
//! # 输入格式
//!
//! ```json
//! {
//!   "sample_rate": 48000,
//!   "output_channels": 22,
//!   "target_spl_db": 80.0,
//!   "target_band_hz": [50, 200],
//!   "spl_tolerance_db": 0.5,
//!   "peak_ceiling_dbfs": -24.0,
//!   "max_gain_db": 30.0,
//!   "sweep": {"path": "sweep_3s.f64", "format": "f64le", "sample_rate": 48000,
//!             "normalize_peak": false},
//!   "filters": {"mode": "none"},
//!   "speakers": [
//!     {"speaker": 0, "channel": 0, "role": "lf",
//!      "bands": [{"hz": 50, "spl_db": 63.2, "reference_dbfs": -24.0}]}
//!   ],
//!   "wake": {"enabled": true, "seconds": 8.0, "band_hz": [25, 90],
//!            "level_dbfs": -24.0, "gap_seconds": 0.5, "channels": [7]}
//! }
//! ```
//!
//! 关键约定（每一条都是为事故买单换来的）：
//!
//! 1. **电平只认校准产物**：每个声道必须给每 1/3 倍频程的实测 dB SPL 与那次播放对应的
//!    数字电平 `reference_dbfs`。没有它们就没有增益——本工具拒绝用"数字峰值归一化"凑数，
//!    那正是 2026-12-09 七只喇叭差 13 dB 的成因。
//! 2. **峰值上限是必填项**：不写 `peak_ceiling_dbfs` 直接报错，不给默认值。
//!    理由同上：那天没有上限，MOTU 输入被打到满量程（137 个样本顶住）。
//! 3. **唤醒段只给低音炮**：`wake.channels` 省略时取 role=`sub` 的声道；
//!    显式给别的声道也行，但必须是本方案里真有信号的声道（否则静音 DAC 上白放一段噪声）。
//! 4. 相对路径一律相对 **spec 文件所在目录** 解析，不相对当前工作目录——从别的目录跑
//!    工具时不该把文件读错。
//!
//! 不解析 npz/npy：numpy 容器要多引依赖，而导出成 raw(f64le)/json 只要一行 numpy 命令
//! （转换脚本不必进仓库）。

use std::path::{Path, PathBuf};

use crate::json::{self, Json};

/// 喇叭角色。只影响"唤醒段默认打给谁"，不参与电平计算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 低频单元（工作带内普通驱动）。
    Lf,
    /// 低音炮：带自动唤醒，才需要前置唤醒段。
    Sub,
    /// 高频单元。
    Hf,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "lf" => Some(Role::Lf),
            "sub" => Some(Role::Sub),
            "hf" => Some(Role::Hf),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Lf => "lf",
            Role::Sub => "sub",
            Role::Hf => "hf",
        }
    }
}

/// 外部样本文件的二进制格式（JSON 走另一条路）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    F64Le,
    F32Le,
}

impl SampleFormat {
    pub fn parse(s: &str) -> Option<SampleFormat> {
        match s {
            "f64le" | "f64" | "float64" => Some(SampleFormat::F64Le),
            "f32le" | "f32" | "float32" => Some(SampleFormat::F32Le),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SampleFormat::F64Le => "f64le",
            SampleFormat::F32Le => "f32le",
        }
    }
}

/// 一条校准记录：某个 1/3 倍频程中心频率上的实测声压级，以及校准那次播放的该频段数字电平。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Band {
    /// 1/3 倍频程中心频率（Hz）。
    pub hz: f64,
    /// 校准实测的 dB SPL（**唯一权威电平来源**）。
    pub spl_db: f64,
    /// 校准播放文件在该频段的数字电平（dBFS，口径见 crate::band）。
    pub reference_dbfs: f64,
}

impl Band {
    /// 灵敏度：dB SPL / dBFS。数字电平抬 1 dB，声压级抬多少。
    pub fn sensitivity_db(&self) -> f64 {
        self.spl_db - self.reference_dbfs
    }
}

/// 一路扬声器：设计产物里的第几只、接到第几个输出声道、校准数据。
#[derive(Debug, Clone)]
pub struct Speaker {
    pub speaker: usize,
    pub channel: usize,
    pub role: Role,
    pub bands: Vec<Band>,
}

/// FIR 集合：只给有滤波的喇叭（key = speaker 索引）。
#[derive(Debug, Clone, Default)]
pub struct Filters {
    taps: Vec<(usize, Vec<f64>)>,
}

impl Filters {
    pub fn new(taps: Vec<(usize, Vec<f64>)>) -> Filters {
        Filters { taps }
    }

    pub fn taps_for(&self, speaker: usize) -> Option<&[f64]> {
        self.taps
            .iter()
            .find(|(s, _)| *s == speaker)
            .map(|(_, t)| t.as_slice())
    }

    /// 有几路滤波器（报告里如实写）。
    pub fn len(&self) -> usize {
        self.taps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.taps.is_empty()
    }

    /// 该组里最长的 taps 数（报告用）。
    pub fn max_taps(&self) -> usize {
        self.taps.iter().map(|(_, t)| t.len()).max().unwrap_or(0)
    }
}

/// 低音炮前置唤醒段。
#[derive(Debug, Clone)]
pub struct Wake {
    pub enabled: bool,
    /// 唤醒时长（秒）。
    pub seconds: f64,
    /// 唤醒噪声频带（默认 25–90 Hz：低音炮自动唤醒电路认这个范围的持续能量）。
    pub band_hz: (f64, f64),
    /// 唤醒噪声峰值电平（dBFS）。None = 用峰值上限（允许范围内尽量响，但绝不越过上限）。
    pub level_dbfs: Option<f64>,
    /// 唤醒段与正式信号之间的静音间隔（秒）。
    ///
    /// 为什么要留间隔：不留的话"唤醒+扫频"是一段连续发声，khaen-sound 的 10 秒连续发声
    /// 闸门会把它判成一段超长发声；而且测量端靠这段静音分离两段，互不污染。
    pub gap_seconds: f64,
    /// 唤醒目标声道。None = 取 role=sub 的声道。
    pub channels: Option<Vec<usize>>,
    /// 噪声种子：固定种子保证同一份 spec 每次渲染出的文件逐字节相同（可复现）。
    pub seed: u64,
}

/// 一份渲染计划。
#[derive(Debug, Clone)]
pub struct Plan {
    pub sample_rate: u32,
    pub output_channels: usize,
    pub target_spl_db: f64,
    pub target_band_hz: (f64, f64),
    pub spl_tolerance_db: f64,
    pub peak_ceiling_dbfs: f64,
    pub max_gain_db: f64,
    pub sweep: Vec<f64>,
    pub sweep_normalize_peak: bool,
    pub filters: Option<Filters>,
    pub speakers: Vec<Speaker>,
    pub wake: Wake,
}

impl Plan {
    /// 从文件读（相对路径相对该文件所在目录解析）。
    pub fn load(path: &Path) -> Result<Plan, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        Plan::parse(&text, base).map_err(|e| format!("{}：{e}", path.display()))
    }

    /// 从 JSON 文本解析。`base_dir` 用来解析 `sweep.path` / `taps.path`。
    pub fn parse(text: &str, base_dir: &Path) -> Result<Plan, String> {
        let root = json::parse(text)?;
        let root = need_obj(&root, "顶层")?;

        let sample_rate = need_u32_field(root, "sample_rate", "顶层")?;
        let output_channels = need_usize_field(root, "output_channels", "顶层")?;
        let target_spl_db = need_num_field(root, "target_spl_db", "顶层")?;
        let target_band_hz = need_range(root, "target_band_hz", "顶层")?;
        let spl_tolerance_db = opt_num_field(root, "spl_tolerance_db", "顶层")?.unwrap_or(0.5);
        let peak_ceiling_dbfs = need_num_field(root, "peak_ceiling_dbfs", "顶层")?;
        let max_gain_db = opt_num_field(root, "max_gain_db", "顶层")?.unwrap_or(30.0);

        let sweep_json = root
            .get("sweep")
            .ok_or_else(|| "缺少必填项 sweep（扫频信号：path 或 samples）".to_string())?;
        let sweep_obj = need_obj(sweep_json, "sweep")?;
        let normalize_peak = match sweep_obj.get("normalize_peak") {
            None => false,
            Some(v) => need_bool(v, "sweep.normalize_peak")?,
        };
        let (sweep, declared_rate) =
            read_signal(sweep_json, &["samples", "data"], "sweep", base_dir)?;
        if let Some(rate) = declared_rate {
            if rate != sample_rate {
                return Err(format!(
                    "sweep.sample_rate={rate} 与顶层 sample_rate={sample_rate} 不一致"
                ));
            }
        }

        let filters = match root.get("filters") {
            None => None,
            Some(v) => parse_filters(v, base_dir)?,
        };

        let speakers_json = root
            .get("speakers")
            .ok_or_else(|| "缺少必填项 speakers（每只喇叭的声道号与校准数据）".to_string())?;
        let speakers_arr = need_arr(speakers_json, "speakers")?;
        if speakers_arr.is_empty() {
            return Err("speakers 不能为空".to_string());
        }
        let mut speakers = Vec::with_capacity(speakers_arr.len());
        for (i, item) in speakers_arr.iter().enumerate() {
            speakers.push(parse_speaker(item, i)?);
        }

        let wake = match root.get("wake") {
            None => Wake {
                enabled: true,
                seconds: 8.0,
                band_hz: (25.0, 90.0),
                level_dbfs: None,
                gap_seconds: 0.5,
                channels: None,
                seed: 20_261_209,
            },
            Some(v) => parse_wake(v)?,
        };

        let plan = Plan {
            sample_rate,
            output_channels,
            target_spl_db,
            target_band_hz,
            spl_tolerance_db,
            peak_ceiling_dbfs,
            max_gain_db,
            sweep,
            sweep_normalize_peak: normalize_peak,
            filters,
            speakers,
            wake,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// 唤醒段生效的声道：显式列表优先，否则取 role=sub 的声道。
    pub fn wake_channels(&self) -> Vec<usize> {
        match &self.wake.channels {
            Some(list) => list.clone(),
            None => self
                .speakers
                .iter()
                .filter(|s| s.role == Role::Sub)
                .map(|s| s.channel)
                .collect(),
        }
    }

    /// 唤醒噪声的电平（dBFS 峰值）：默认与峰值上限对齐，但绝不越过上限。
    pub fn wake_level_dbfs(&self) -> f64 {
        let want = self.wake.level_dbfs.unwrap_or(self.peak_ceiling_dbfs);
        want.min(self.peak_ceiling_dbfs)
    }

    /// 目标频段内、该喇叭的校准频段下标（按中心频率落在 [lo, hi] 里选）。
    pub fn band_indices(&self, speaker: &Speaker) -> Vec<usize> {
        let (lo, hi) = self.target_band_hz;
        speaker
            .bands
            .iter()
            .enumerate()
            .filter(|(_, b)| b.hz >= lo && b.hz <= hi)
            .map(|(i, _)| i)
            .collect()
    }

    /// 目标频段里实际参与的 1/3 倍频程中心频率（报告用）。
    pub fn target_band_centers(&self) -> Vec<f64> {
        self.speakers
            .first()
            .map(|sp| {
                self.band_indices(sp)
                    .into_iter()
                    .map(|i| sp.bands[i].hz)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 全量校验。parse 结束时调用一次；render 开头再调用一次，
    /// 这样"手工构造 Plan"的调用方（测试、将来别的 crate）也拿不到半有效的计划。
    pub fn validate(&self) -> Result<(), String> {
        if self.sample_rate < 8_000 || self.sample_rate > 768_000 {
            return Err(format!(
                "sample_rate={} 超出合理范围（8000–768000）",
                self.sample_rate
            ));
        }
        if self.output_channels == 0 || self.output_channels > 1024 {
            return Err(format!(
                "output_channels={} 超出合理范围（1–1024）",
                self.output_channels
            ));
        }
        let nyquist = self.sample_rate as f64 / 2.0;
        let (lo, hi) = self.target_band_hz;
        if !(lo > 0.0 && hi > lo) {
            return Err(format!("target_band_hz=[{lo}, {hi}] 不是合法频段"));
        }
        if hi > nyquist {
            return Err(format!(
                "target_band_hz 上限 {hi} Hz 超过 Nyquist（{nyquist} Hz）"
            ));
        }
        if !self.target_spl_db.is_finite() {
            return Err("target_spl_db 必须是有限数值".to_string());
        }
        if self.spl_tolerance_db.is_nan() || self.spl_tolerance_db < 0.0 {
            return Err("spl_tolerance_db 不能为负".to_string());
        }
        // 上限必须 ≤ 0 dBFS：正的上限等于允许数字削顶，跟事故同一个坑。
        if !self.peak_ceiling_dbfs.is_finite() || self.peak_ceiling_dbfs > 0.0 {
            return Err(format!(
                "peak_ceiling_dbfs={} 必须是 ≤ 0 dBFS 的有限值（上限为正等于允许削顶）",
                self.peak_ceiling_dbfs
            ));
        }
        if self.max_gain_db.is_nan() || self.max_gain_db <= 0.0 {
            return Err("max_gain_db 必须为正".to_string());
        }
        if self.sweep.is_empty() {
            return Err("sweep 样本为空".to_string());
        }
        if self.sweep.iter().any(|x| !x.is_finite()) {
            return Err("sweep 里含 NaN/inf".to_string());
        }
        let sweep_peak = self.sweep.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        if sweep_peak <= 0.0 {
            return Err("sweep 峰值必须 > 0（全都是 0 就没有可放的内容）".to_string());
        }
        if self.speakers.is_empty() {
            return Err("speakers 不能为空".to_string());
        }
        let mut seen_speaker: Vec<usize> = Vec::new();
        let mut seen_channel: Vec<usize> = Vec::new();
        for (i, sp) in self.speakers.iter().enumerate() {
            let ctx = format!("speakers[{i}]");
            if sp.channel >= self.output_channels {
                return Err(format!(
                    "{ctx}.channel={} 超出 output_channels={}",
                    sp.channel, self.output_channels
                ));
            }
            if seen_speaker.contains(&sp.speaker) {
                return Err(format!("{ctx}.speaker={} 重复", sp.speaker));
            }
            if seen_channel.contains(&sp.channel) {
                return Err(format!(
                    "{ctx}.channel={} 重复（一个声道不能放两只喇叭）",
                    sp.channel
                ));
            }
            seen_speaker.push(sp.speaker);
            seen_channel.push(sp.channel);
            if sp.bands.is_empty() {
                return Err(format!("{ctx}.bands 为空：没有校准数据就没有电平依据"));
            }
            let mut prev = f64::NEG_INFINITY;
            for (j, b) in sp.bands.iter().enumerate() {
                if b.hz.is_nan()
                    || b.hz <= 0.0
                    || !b.spl_db.is_finite()
                    || !b.reference_dbfs.is_finite()
                {
                    return Err(format!(
                        "{ctx}.bands[{j}] 数值非法（hz 必须 > 0，spl_db / reference_dbfs 必须有限）"
                    ));
                }
                if b.hz <= prev {
                    return Err(format!("{ctx}.bands[{j}].hz={} 必须严格递增", b.hz));
                }
                prev = b.hz;
            }
            if self.band_indices(sp).is_empty() {
                return Err(format!(
                    "{ctx} 在目标频段 [{lo}, {hi}] Hz 里没有任何 1/3 倍频程校准点；无法算增益"
                ));
            }
        }
        if let Some(f) = &self.filters {
            for (i, sp) in self.speakers.iter().enumerate() {
                let Some(taps) = f.taps_for(sp.speaker) else {
                    return Err(format!(
                        "filters 模式为 fir，但 speakers[{i}]（speaker={}）没有对应 taps",
                        sp.speaker
                    ));
                };
                if taps.is_empty() {
                    return Err(format!("speakers[{i}] 的 taps 为空"));
                }
                if taps.iter().any(|x| !x.is_finite()) {
                    return Err(format!("speakers[{i}] 的 taps 含 NaN/inf"));
                }
                if taps.iter().fold(0.0f64, |m, x| m.max(x.abs())) <= 0.0 {
                    return Err(format!("speakers[{i}] 的 taps 全为 0"));
                }
            }
        }
        let w = &self.wake;
        if w.enabled {
            if !w.seconds.is_finite() || w.seconds <= 0.0 {
                return Err("wake.seconds 必须为正".to_string());
            }
            if !w.gap_seconds.is_finite() || w.gap_seconds < 0.0 {
                return Err("wake.gap_seconds 不能为负".to_string());
            }
            let (wlo, whi) = w.band_hz;
            if !(wlo.is_finite() && whi.is_finite() && wlo > 0.0 && whi > wlo) || whi > nyquist {
                return Err(format!("wake.band_hz=[{wlo}, {whi}] 不是合法频段"));
            }
            if let Some(level) = w.level_dbfs {
                if !level.is_finite() || level > 0.0 {
                    return Err("wake.level_dbfs 必须是 ≤ 0 dBFS 的有限值".to_string());
                }
            }
            for ch in self.wake_channels() {
                if !seen_channel.contains(&ch) {
                    return Err(format!(
                        "wake 目标声道 {ch} 不在本次方案的声道表 {seen_channel:?} 里：\
                         唤醒段不该打在静音 DAC 上"
                    ));
                }
            }
        }
        Ok(())
    }
}

fn parse_speaker(v: &Json, idx: usize) -> Result<Speaker, String> {
    let ctx = format!("speakers[{idx}]");
    let obj = need_obj(v, &ctx)?;
    let speaker = need_usize_field(obj, "speaker", &ctx)?;
    let channel = need_usize_field(obj, "channel", &ctx)?;
    let role = match obj.get("role") {
        None => Role::Lf,
        Some(v) => {
            let s = need_str(v, &format!("{ctx}.role"))?;
            Role::parse(s)
                .ok_or_else(|| format!("{ctx}.role=\"{s}\" 不认识（只接受 lf / sub / hf）"))?
        }
    };
    let bands_json = obj
        .get("bands")
        .ok_or_else(|| format!("{ctx}.bands 缺失（校准数据是电平和增益的唯一来源）"))?;
    let bands_arr = need_arr(bands_json, &format!("{ctx}.bands"))?;
    let mut bands = Vec::with_capacity(bands_arr.len());
    for (j, b) in bands_arr.iter().enumerate() {
        let bctx = format!("{ctx}.bands[{j}]");
        let bo = need_obj(b, &bctx)?;
        bands.push(Band {
            hz: need_num_field(bo, "hz", &bctx)?,
            spl_db: need_num_field(bo, "spl_db", &bctx)?,
            reference_dbfs: need_num_field(bo, "reference_dbfs", &bctx)?,
        });
    }
    Ok(Speaker {
        speaker,
        channel,
        role,
        bands,
    })
}

fn parse_filters(v: &Json, base: &Path) -> Result<Option<Filters>, String> {
    let obj = need_obj(v, "filters")?;
    let mode = match obj.get("mode") {
        None => "none",
        Some(v) => need_str(v, "filters.mode")?,
    };
    match mode {
        "none" => Ok(None),
        "fir" => {
            let arr = obj
                .get("speakers")
                .ok_or_else(|| "filters.mode=fir 时必须给 filters.speakers".to_string())?;
            let arr = need_arr(arr, "filters.speakers")?;
            let mut taps: Vec<(usize, Vec<f64>)> = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let ctx = format!("filters.speakers[{i}]");
                let io = need_obj(item, &ctx)?;
                let speaker = need_usize_field(io, "speaker", &ctx)?;
                if taps.iter().any(|(s, _)| *s == speaker) {
                    return Err(format!("{ctx}.speaker={speaker} 重复"));
                }
                let (samples, _) = read_signal(item, &["taps", "samples", "data"], &ctx, base)?;
                taps.push((speaker, samples));
            }
            if taps.is_empty() {
                return Err("filters.speakers 为空".to_string());
            }
            Ok(Some(Filters::new(taps)))
        }
        other => Err(format!(
            "filters.mode=\"{other}\" 不认识（只接受 none / fir）"
        )),
    }
}

fn parse_wake(v: &Json) -> Result<Wake, String> {
    let obj = need_obj(v, "wake")?;
    let enabled = match obj.get("enabled") {
        None => true,
        Some(v) => need_bool(v, "wake.enabled")?,
    };
    let seconds = opt_num_field(obj, "seconds", "wake")?.unwrap_or(8.0);
    let band_hz = match obj.get("band_hz") {
        None => (25.0, 90.0),
        Some(v) => need_range_value(v, "wake.band_hz")?,
    };
    let level_dbfs = opt_num_field(obj, "level_dbfs", "wake")?;
    let gap_seconds = opt_num_field(obj, "gap_seconds", "wake")?.unwrap_or(0.5);
    let channels = match obj.get("channels") {
        None => None,
        Some(v) => {
            let arr = need_arr(v, "wake.channels")?;
            if arr.is_empty() {
                return Err(
                    "wake.channels 给了空数组（要么省略走 role=sub，要么列出声道）".to_string(),
                );
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                list.push(need_usize(item, &format!("wake.channels[{i}]"))?);
            }
            Some(list)
        }
    };
    let seed = match obj.get("seed") {
        None => 20_261_209,
        Some(v) => {
            let n = need_num(v, "wake.seed")?;
            if !(n >= 0.0 && n.fract() == 0.0) {
                return Err("wake.seed 必须是非负整数".to_string());
            }
            n as u64
        }
    };
    Ok(Wake {
        enabled,
        seconds,
        band_hz,
        level_dbfs,
        gap_seconds,
        channels,
        seed,
    })
}

/// 读一段信号：`path`（外置文件）或 `inline_keys` 里的某个（内联数组，
/// 也允许 `{"taps": {"path": ...}}` 这种"内联键套外置文件"的写法）。
fn read_signal(
    v: &Json,
    inline_keys: &[&str],
    ctx: &str,
    base: &Path,
) -> Result<(Vec<f64>, Option<u32>), String> {
    let obj = need_obj(v, ctx)?;
    if let Some(path_json) = obj.get("path") {
        let rel = need_str(path_json, &format!("{ctx}.path"))?;
        let format = match obj.get("format") {
            None => None,
            Some(f) => {
                let s = need_str(f, &format!("{ctx}.format"))?;
                Some(SampleFormat::parse(s).ok_or_else(|| {
                    format!("{ctx}.format=\"{s}\" 不认识（只接受 f64le / f32le）")
                })?)
            }
        };
        let full = resolve(base, rel);
        return read_samples_file(&full, format).map_err(|e| format!("{ctx}：{e}"));
    }
    for key in inline_keys {
        let Some(sub) = obj.get(key) else { continue };
        if let Json::Obj(_) = sub {
            return read_signal(sub, inline_keys, &format!("{ctx}.{key}"), base);
        }
        let arr = need_arr(sub, &format!("{ctx}.{key}"))?;
        let mut samples = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            samples.push(need_num(item, &format!("{ctx}.{key}[{i}]"))?);
        }
        if samples.is_empty() {
            return Err(format!("{ctx}.{key} 是空数组"));
        }
        let rate = match obj.get("sample_rate") {
            None => None,
            Some(r) => Some(need_u32(r, &format!("{ctx}.sample_rate"))?),
        };
        return Ok((samples, rate));
    }
    Err(format!(
        "{ctx} 必须给 path（外置文件）或 {}（内联数组）",
        inline_keys.join(" / ")
    ))
}

/// 相对路径按 spec 文件目录解析（绝对路径原样用）。
fn resolve(base: &Path, rel: &str) -> PathBuf {
    let p = Path::new(rel);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

/// 读样本文件。`format` 为 None 时按扩展名判断；`.raw` 这种含糊扩展名要求显式指定。
pub fn read_samples_file(
    path: &Path,
    format: Option<SampleFormat>,
) -> Result<(Vec<f64>, Option<u32>), String> {
    let format = match format {
        Some(f) => Some(f),
        None => infer_format(path)?,
    };
    match format {
        None => {
            // JSON：既接受 {"samples": [...]} / {"taps": [...]} / {"data": [...]}，也接受裸数组
            let root = json::parse_file(path)?;
            let (arr, rate) = match &root {
                Json::Arr(a) => (a.as_slice(), None),
                Json::Obj(_) => {
                    let rate = match root.get("sample_rate") {
                        None => None,
                        Some(v) => Some(need_u32(v, &format!("{}.sample_rate", path.display()))?),
                    };
                    let a = ["samples", "taps", "data"]
                        .iter()
                        .find_map(|k| root.get(k))
                        .ok_or_else(|| {
                            format!("{} 里既没有 samples 也没有 taps/data 数组", path.display())
                        })?;
                    (need_arr(a, &path.display().to_string())?, rate)
                }
                other => {
                    return Err(format!(
                        "{} 顶层应是数组或对象，实际是{}",
                        path.display(),
                        other.kind()
                    ))
                }
            };
            let mut out = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                out.push(need_num(item, &format!("{}[{}]", path.display(), i))?);
            }
            if out.is_empty() {
                return Err(format!("{} 是空的", path.display()));
            }
            Ok((out, rate))
        }
        Some(SampleFormat::F64Le) => {
            let bytes =
                std::fs::read(path).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
            if !bytes.len().is_multiple_of(8) {
                return Err(format!(
                    "{} 长度 {} 不是 8 的倍数（f64le 要求整样本）",
                    path.display(),
                    bytes.len()
                ));
            }
            let out = bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| f64::from_le_bytes(*c))
                .collect();
            Ok((out, None))
        }
        Some(SampleFormat::F32Le) => {
            let bytes =
                std::fs::read(path).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
            if !bytes.len().is_multiple_of(4) {
                return Err(format!(
                    "{} 长度 {} 不是 4 的倍数（f32le 要求整样本）",
                    path.display(),
                    bytes.len()
                ));
            }
            let out = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c) as f64)
                .collect();
            Ok((out, None))
        }
    }
}

/// 按扩展名推断格式；推断不出来就报错（不猜：格式读错的后果是电平完全不对）。
fn infer_format(path: &Path) -> Result<Option<SampleFormat>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "json" => Ok(None),
        "f64" | "f64le" => Ok(Some(SampleFormat::F64Le)),
        "f32" | "f32le" => Ok(Some(SampleFormat::F32Le)),
        "raw" => Err(format!(
            "{}：.raw 是含糊扩展名，请显式给 format（f64le / f32le）",
            path.display()
        )),
        other => Err(format!(
            "{}：无法从扩展名 .{other} 判断样本格式，请显式给 format",
            path.display()
        )),
    }
}

fn need_obj<'a>(v: &'a Json, ctx: &str) -> Result<&'a Json, String> {
    if matches!(v, Json::Obj(_)) {
        Ok(v)
    } else {
        Err(format!("{ctx} 应为对象，实际是{}", v.kind()))
    }
}

fn need_arr<'a>(v: &'a Json, ctx: &str) -> Result<&'a [Json], String> {
    v.as_arr()
        .ok_or_else(|| format!("{ctx} 应为数组，实际是{}", v.kind()))
}

fn need_num(v: &Json, ctx: &str) -> Result<f64, String> {
    v.as_f64()
        .ok_or_else(|| format!("{ctx} 应为数值，实际是{}", v.kind()))
}

fn need_bool(v: &Json, ctx: &str) -> Result<bool, String> {
    v.as_bool()
        .ok_or_else(|| format!("{ctx} 应为 true/false，实际是{}", v.kind()))
}

fn need_str<'a>(v: &'a Json, ctx: &str) -> Result<&'a str, String> {
    v.as_str()
        .ok_or_else(|| format!("{ctx} 应为字符串，实际是{}", v.kind()))
}

fn need_usize(v: &Json, ctx: &str) -> Result<usize, String> {
    let x = need_num(v, ctx)?;
    if !(x >= 0.0 && x.fract() == 0.0 && x <= 1_000_000.0) {
        return Err(format!("{ctx} 应为非负整数，实际是 {x}"));
    }
    Ok(x as usize)
}

fn need_u32(v: &Json, ctx: &str) -> Result<u32, String> {
    let n = need_usize(v, ctx)?;
    u32::try_from(n).map_err(|_| format!("{ctx} 超出 u32 范围"))
}

fn need_num_field(obj: &Json, key: &str, ctx: &str) -> Result<f64, String> {
    let v = obj
        .get(key)
        .ok_or_else(|| format!("{ctx}.{key} 缺失（必填）"))?;
    need_num(v, &format!("{ctx}.{key}"))
}

fn opt_num_field(obj: &Json, key: &str, ctx: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(Json::Null) => Ok(None),
        Some(v) => Ok(Some(need_num(v, &format!("{ctx}.{key}"))?)),
    }
}

fn need_usize_field(obj: &Json, key: &str, ctx: &str) -> Result<usize, String> {
    let v = obj
        .get(key)
        .ok_or_else(|| format!("{ctx}.{key} 缺失（必填）"))?;
    need_usize(v, &format!("{ctx}.{key}"))
}

fn need_u32_field(obj: &Json, key: &str, ctx: &str) -> Result<u32, String> {
    let v = obj
        .get(key)
        .ok_or_else(|| format!("{ctx}.{key} 缺失（必填）"))?;
    need_u32(v, &format!("{ctx}.{key}"))
}

fn need_range_value(v: &Json, ctx: &str) -> Result<(f64, f64), String> {
    let arr = need_arr(v, ctx)?;
    if arr.len() != 2 {
        return Err(format!("{ctx} 应为 [lo, hi] 两个数，实际{}个", arr.len()));
    }
    Ok((
        need_num(&arr[0], &format!("{ctx}[0]"))?,
        need_num(&arr[1], &format!("{ctx}[1]"))?,
    ))
}

fn need_range(obj: &Json, key: &str, ctx: &str) -> Result<(f64, f64), String> {
    let v = obj
        .get(key)
        .ok_or_else(|| format!("{ctx}.{key} 缺失（必填）"))?;
    need_range_value(v, &format!("{ctx}.{key}"))
}

/// 把目标频段翻译成报告里的一行说明（含实际参与的 1/3 倍频程个数）。
pub fn band_range_text(lo: f64, hi: f64, centers: &[f64]) -> String {
    if centers.is_empty() {
        format!("{lo}–{hi} Hz")
    } else {
        format!(
            "{lo}–{hi} Hz（{} 个 1/3 倍频程：{}）",
            centers.len(),
            centers
                .iter()
                .map(|f| format!("{f}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_plan_json() -> String {
        r#"{
          "sample_rate": 48000,
          "output_channels": 22,
          "target_spl_db": 80.0,
          "target_band_hz": [50, 200],
          "peak_ceiling_dbfs": -24.0,
          "sweep": {"samples": [1.0, -1.0, 0.5, -0.5]},
          "filters": {"mode": "fir", "speakers": [{"speaker": 0, "taps": [1.0, 0.0]}]},
          "speakers": [
            {"speaker": 0, "channel": 7, "role": "sub",
             "bands": [
               {"hz": 50, "spl_db": 63.2, "reference_dbfs": -24.0},
               {"hz": 63, "spl_db": 64.0, "reference_dbfs": -24.0},
               {"hz": 80, "spl_db": 62.5, "reference_dbfs": -24.0}
             ]}
          ]
        }"#
        .to_string()
    }

    #[test]
    fn parses_minimal_plan() {
        let plan = Plan::parse(&base_plan_json(), Path::new(".")).unwrap();
        assert_eq!(plan.sample_rate, 48_000);
        assert_eq!(plan.output_channels, 22);
        assert_eq!(plan.sweep, vec![1.0, -1.0, 0.5, -0.5]);
        assert_eq!(plan.spl_tolerance_db, 0.5);
        assert_eq!(plan.max_gain_db, 30.0);
        assert_eq!(plan.speakers.len(), 1);
        assert_eq!(plan.speakers[0].role, Role::Sub);
        assert_eq!(plan.speakers[0].channel, 7);
        assert_eq!(plan.band_indices(&plan.speakers[0]), vec![0, 1, 2]);
        assert_eq!(plan.target_band_centers(), vec![50.0, 63.0, 80.0]);
        // wake 没写：默认开启、8 s、25–90 Hz、0.5 s 间隔，目标 = role=sub 的声道
        assert!(plan.wake.enabled);
        assert_eq!(plan.wake.seconds, 8.0);
        assert_eq!(plan.wake.band_hz, (25.0, 90.0));
        assert_eq!(plan.wake.gap_seconds, 0.5);
        assert_eq!(plan.wake_channels(), vec![7]);
        assert_eq!(plan.wake_level_dbfs(), -24.0);
        let f = plan.filters.as_ref().unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f.max_taps(), 2);
        assert_eq!(f.taps_for(0).unwrap(), &[1.0, 0.0]);
        assert!(f.taps_for(1).is_none());
        assert!(!f.is_empty());
    }

    #[test]
    fn peak_ceiling_is_required() {
        let json = base_plan_json().replace("          \"peak_ceiling_dbfs\": -24.0,\n", "");
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("peak_ceiling_dbfs"), "错误应点出缺的键：{err}");
    }

    #[test]
    fn positive_ceiling_is_rejected() {
        let json = base_plan_json().replacen(
            "\"peak_ceiling_dbfs\": -24.0",
            "\"peak_ceiling_dbfs\": 6.0",
            1,
        );
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("peak_ceiling_dbfs"), "应为上限非法：{err}");
    }

    #[test]
    fn band_must_be_covered_by_calibration() {
        let json = base_plan_json().replace(
            "\"target_band_hz\": [50, 200]",
            "\"target_band_hz\": [500, 1000]",
        );
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("没有任何 1/3 倍频程校准点"), "实际错误：{err}");
    }

    #[test]
    fn duplicate_channel_is_rejected() {
        let json = base_plan_json().replace(
            r#"{"speaker": 0, "channel": 7, "role": "sub","#,
            r#"{"speaker": 1, "channel": 7, "role": "lf",
                 "bands": [{"hz": 100, "spl_db": 60.0, "reference_dbfs": -24.0}]},
                {"speaker": 0, "channel": 7, "role": "sub","#,
        );
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("重复"), "实际错误：{err}");
    }

    #[test]
    fn unsorted_bands_are_rejected() {
        let json = base_plan_json().replace(
            r#"{"hz": 50, "spl_db": 63.2, "reference_dbfs": -24.0}"#,
            r#"{"hz": 63, "spl_db": 63.2, "reference_dbfs": -24.0}"#,
        );
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("严格递增"), "实际错误：{err}");
    }

    #[test]
    fn fir_mode_requires_taps_for_every_speaker() {
        let json = base_plan_json().replace(r#""speaker": 0, "taps""#, r#""speaker": 5, "taps""#);
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("没有对应 taps"), "实际错误：{err}");
    }

    #[test]
    fn wake_channel_must_be_a_speaker_channel() {
        let json = base_plan_json().replace(
            r#""target_band_hz": [50, 200],"#,
            r#""target_band_hz": [50, 200], "wake": {"enabled": true, "channels": [3]},"#,
        );
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("唤醒"), "实际错误：{err}");
    }

    #[test]
    fn unknown_role_mode_and_format_are_rejected() {
        let bad_role = base_plan_json().replace(r#""role": "sub""#, r#""role": "woofer""#);
        let err = Plan::parse(&bad_role, Path::new(".")).unwrap_err();
        assert!(err.contains("role"), "实际错误：{err}");

        let bad_mode = base_plan_json().replace(r#""mode": "fir""#, r#""mode": "iir""#);
        assert!(Plan::parse(&bad_mode, Path::new(".")).is_err());

        let bad_format = base_plan_json().replace(
            r#""sweep": {"samples": [1.0, -1.0, 0.5, -0.5]}"#,
            r#""sweep": {"path": "x.raw", "format": "int16"}"#,
        );
        let err = Plan::parse(&bad_format, Path::new(".")).unwrap_err();
        assert!(err.contains("format"), "实际错误：{err}");
    }

    #[test]
    fn unknown_key_is_tolerated_but_typos_show_up_as_missing() {
        // 不认识的键不报错（向前兼容），但把必填键打错会直接暴露"缺失"。
        let json = base_plan_json().replace(r#""target_spl_db""#, r#""target_spl""#);
        let err = Plan::parse(&json, Path::new(".")).unwrap_err();
        assert!(err.contains("target_spl_db 缺失"), "实际错误：{err}");
    }

    #[test]
    fn loads_external_samples_relative_to_spec_dir() {
        let dir = std::env::temp_dir().join("khaen_render_plan_ext");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let samples = [0.25f64, -0.5, 0.75];
        let mut raw = Vec::new();
        for s in samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(dir.join("sweep.f64"), &raw).unwrap();
        std::fs::write(dir.join("fir.json"), r#"{"taps": [0.5, 0.5]}"#).unwrap();
        let spec = r#"{
          "sample_rate": 48000,
          "output_channels": 22,
          "target_spl_db": 80,
          "target_band_hz": [50, 200],
          "peak_ceiling_dbfs": -24,
          "sweep": {"path": "sweep.f64", "format": "f64le"},
          "filters": {"mode": "fir", "speakers": [{"speaker": 0, "taps": {"path": "fir.json"}}]},
          "speakers": [{"speaker": 0, "channel": 0,
            "bands": [{"hz": 100, "spl_db": 60, "reference_dbfs": -30}]}]
        }"#;
        std::fs::write(dir.join("spec.json"), spec).unwrap();
        let plan = Plan::load(&dir.join("spec.json")).unwrap();
        assert_eq!(plan.sweep, samples.to_vec());
        assert_eq!(plan.filters.unwrap().taps_for(0).unwrap(), &[0.5, 0.5]);

        // .raw 不给 format 必须报错（不猜格式）
        std::fs::write(dir.join("s.raw"), &raw).unwrap();
        let err = read_samples_file(&dir.join("s.raw"), None).unwrap_err();
        assert!(err.contains("含糊"), "实际错误：{err}");

        // 裸 JSON 数组也接受
        std::fs::write(dir.join("bare.json"), "[0.1, 0.2]").unwrap();
        let (v, rate) = read_samples_file(&dir.join("bare.json"), None).unwrap();
        assert_eq!(v, vec![0.1, 0.2]);
        assert!(rate.is_none());

        // JSON 里声明采样率要与顶层一致
        std::fs::write(
            dir.join("r.json"),
            r#"{"sample_rate": 44100, "samples": [0.1]}"#,
        )
        .unwrap();
        let spec2 = spec.replace(
            r#""path": "sweep.f64", "format": "f64le""#,
            r#""path": "r.json""#,
        );
        std::fs::write(dir.join("spec2.json"), spec2).unwrap();
        let err = Plan::load(&dir.join("spec2.json")).unwrap_err();
        assert!(err.contains("不一致"), "实际错误：{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn band_range_text_is_honest_about_count() {
        let cs = crate::band::third_octave_centers(50.0, 200.0);
        let t = band_range_text(50.0, 200.0, &cs);
        assert!(t.contains("7 个 1/3 倍频程"), "实际：{t}");
        assert!(t.contains("50, 63, 80"), "实际：{t}");
        // 没有中心频率时退化成纯范围，不谎报个数
        let t2 = band_range_text(50.0, 200.0, &[]);
        assert_eq!(t2, "50–200 Hz");
    }

    #[test]
    fn sensitivity_is_spl_minus_reference() {
        let b = Band {
            hz: 100.0,
            spl_db: 63.2,
            reference_dbfs: -24.0,
        };
        assert!((b.sensitivity_db() - 87.2).abs() < 1e-12);
    }
}
