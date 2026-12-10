//! 测量计划：位置（四面体）/ 喇叭 / 麦 / 采集流 / 摆位（setup），全部纯逻辑。
//!
//! 移植自 run_p5.py 的 tetra_offsets / SPEAKERS_DEFAULT / MICS / STREAMS /
//! SETUPS_DEFAULT / build_plan / print_plan（行 80-130、503-571）。
//!
//! 为什么计划要单独成模块、且完全不含 IO：计划是整轮测量里唯一「错了就会白响一轮」的东西
//! （位置算错 -> 数据不可用；setup 展开错 -> 覆盖率错）。把它做成纯函数，本机没有设备也能
//! 断言几何与计数，是这一层能被信任的前提。
//!
//! 对 Python 的偏离（均为「更严」而非放宽）：
//! - --names 同时检查重名（Python 只检查数量）；
//! - setup 里引用了不存在的麦/位置直接报错（Python 到运行时才 KeyError）；
//! - 未知 config 字段报错而不是静默忽略（静默忽略会让人以为覆盖生效了）。

use crate::json::Json;

/// 采样率（Hz）。与 run_p5.py 的 FS 一致，全套测量固定 48 kHz。
pub const FS: f64 = 48_000.0;

/// 反卷积变换长度（2^19）。与 run_p5.py 的 N_FFT 一致。
pub const N_FFT: usize = 1 << 19;

/// Tikhonov 正则系数（相对 max|S|^2）。
pub const TIKHONOV: f64 = 1e-3;

/// 播放通道数（MOTU 22 通道 WAV）。
pub const NCH_PLAY: usize = 22;

/// 默认播放设备（MOTU UltraLite-mk5）。
pub const PLAY_DEV: &str = "hw:CARD=UltraLitemk5";

/// 四面体棱长（米）：听音位中心 + 正四面体四角。
pub const TETRA_EDGE_M: f64 = 0.30;

/// 听音位绝对坐标默认值（米）：仿真房间 5x6x3 的 LIS=(2.5,3.0,1.2)。
///
/// **实测坐标未验证**，只用于在产物里记录来源，可用 --lis 覆盖。
pub const LIS_DEFAULT: [f64; 3] = [2.5, 3.0, 1.2];

/// 一条采集流 = 一个 arecord 进程 = 一个物理设备。
#[derive(Clone, Debug, PartialEq)]
pub struct StreamSpec {
    /// 流名（计划里引用它）
    pub name: String,
    /// ALSA 设备名
    pub dev: String,
    /// 通道数
    pub nch: usize,
    /// arecord 额外参数（MOTU 20ch 必须大缓冲，否则整段 0）
    pub extra: Vec<String>,
    /// khaen-sound measure 输出里对应的键（mic / out）
    pub measure_key: String,
}

impl StreamSpec {
    /// 构造。
    pub fn new(name: &str, dev: &str, nch: usize, extra: &[&str], measure_key: &str) -> StreamSpec {
        StreamSpec {
            name: name.to_string(),
            dev: dev.to_string(),
            nch,
            extra: extra.iter().map(|item| item.to_string()).collect(),
            measure_key: measure_key.to_string(),
        }
    }
}

/// 默认采集流：UMIK-1（2ch）+ MOTU 采集（20ch，大缓冲）。
pub fn default_streams() -> Vec<StreamSpec> {
    vec![
        StreamSpec::new("umik", "hw:CARD=U18dB", 2, &[], "mic"),
        // MOTU 20ch 必须大缓冲，否则整段录成全零（见 meas_next/REPORT.md 2.4 与 wiki）。
        StreamSpec::new(
            "motu",
            PLAY_DEV,
            20,
            &["--period-size=1024", "--buffer-size=16384"],
            "out",
        ),
    ]
}

/// 一只麦：名字 / 所属采集流 / 流内通道。
#[derive(Clone, Debug, PartialEq)]
pub struct MicSpec {
    /// 名字（计划与报告里用）
    pub name: String,
    /// 所属采集流名
    pub stream: String,
    /// 流内通道号
    pub ch: usize,
}

impl MicSpec {
    /// 构造。
    pub fn new(name: &str, stream: &str, ch: usize) -> MicSpec {
        MicSpec {
            name: name.to_string(),
            stream: stream.to_string(),
            ch,
        }
    }
}

/// 三只麦：UMIK-1 + MOTU in1 + MOTU in2（与 run_p5.py 的 MICS 一致）。
pub fn default_mics() -> Vec<MicSpec> {
    vec![
        MicSpec::new("UMIK-1", "umik", 0),
        MicSpec::new("MOTU-in1", "motu", 0),
        MicSpec::new("MOTU-in2", "motu", 1),
    ]
}

/// 一只喇叭（MOTU 播放通道）。
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerSpec {
    /// 名字
    pub name: String,
    /// 播放通道号
    pub ch: usize,
}

impl SpeakerSpec {
    /// 构造。
    pub fn new(name: &str, ch: usize) -> SpeakerSpec {
        SpeakerSpec {
            name: name.to_string(),
            ch,
        }
    }
}

/// 默认喇叭：实测接线 CHS=[0,1,2,3,4,5,7] 共 7 条。
pub fn default_speakers() -> Vec<SpeakerSpec> {
    [0usize, 1, 2, 3, 4, 5, 7]
        .into_iter()
        .map(|ch| SpeakerSpec::new(format!("ch{ch}").as_str(), ch))
        .collect()
}

/// 一个测点：名字 / 相对听音位的偏移 / 说明。
#[derive(Clone, Debug, PartialEq)]
pub struct PositionSpec {
    /// 名字（P0..P4）
    pub name: String,
    /// 相对听音位的偏移（米）
    pub offset: [f64; 3],
    /// 说明（center / tetra-corner）
    pub desc: String,
}

impl PositionSpec {
    /// 构造。
    pub fn new(name: &str, offset: [f64; 3], desc: &str) -> PositionSpec {
        PositionSpec {
            name: name.to_string(),
            offset,
            desc: desc.to_string(),
        }
    }

    /// 绝对坐标 = 听音位坐标 + 偏移。
    pub fn absolute(&self, lis: [f64; 3]) -> [f64; 3] {
        [
            lis[0] + self.offset[0],
            lis[1] + self.offset[1],
            lis[2] + self.offset[2],
        ]
    }
}

/// 正四面体四角 + 中心，返回 [(name, (dx,dy,dz)), ...]；棱长 = edge。
///
/// 几何（与 run_p5.py 逐字一致，也与 sim_mimo.py 的 PTS 约定一致）：
/// 外接球半径 R = edge*sqrt(6)/4，每轴分量 s = R/sqrt(3) = edge*sqrt(2)/4，
/// 于是任两角间距 = 2*s*sqrt(2) = edge（棱长），且四角质心在原点。
pub fn tetra_offsets(edge: f64) -> Vec<(String, [f64; 3])> {
    let radius = edge * 6.0f64.sqrt() / 4.0;
    let s = radius / 3.0f64.sqrt();
    let verts = [[s, s, s], [s, -s, -s], [-s, s, -s], [-s, -s, s]];
    let mut out = vec![("P0".to_string(), [0.0, 0.0, 0.0])];
    for (index, vert) in verts.iter().enumerate() {
        out.push((format!("P{}", index + 1), *vert));
    }
    out
}

/// 默认测点：中心 + 四面体四角（棱长 30 cm）。
pub fn default_positions(edge: f64) -> Vec<PositionSpec> {
    tetra_offsets(edge)
        .into_iter()
        .map(|(name, offset)| {
            let desc = if name == "P0" {
                "center"
            } else {
                "tetra-corner"
            };
            PositionSpec::new(&name, offset, desc)
        })
        .collect()
}

/// 一个摆位槽：这只麦此刻摆在这个测点。
#[derive(Clone, Debug, PartialEq)]
pub struct SetupSlot {
    /// 麦名
    pub mic: String,
    /// 测点名
    pub pos: String,
}

impl SetupSlot {
    /// 构造。
    pub fn new(mic: &str, pos: &str) -> SetupSlot {
        SetupSlot {
            mic: mic.to_string(),
            pos: pos.to_string(),
        }
    }
}

/// 默认摆位：两次摆位覆盖 5 个测点（3 只麦 -> 每次最多 3 个点）。
pub fn default_setups() -> Vec<Vec<SetupSlot>> {
    vec![
        vec![
            SetupSlot::new("UMIK-1", "P0"),
            SetupSlot::new("MOTU-in1", "P1"),
            SetupSlot::new("MOTU-in2", "P2"),
        ],
        vec![
            SetupSlot::new("UMIK-1", "P3"),
            SetupSlot::new("MOTU-in1", "P4"),
            SetupSlot::new("MOTU-in2", "P0"),
        ],
    ]
}

/// 每组自检门限（任务书口径）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gates {
    /// 采集峰值下限（任务口径「峰值 >= 0.05」，作用在采集峰值上）
    pub peak_min: f64,
    /// SNR 下限（dB）
    pub snr_min: f64,
    /// 削波判定阈值（|sample| >= clip_abs 记一个削波样本）
    pub clip_abs: f64,
    /// IR 峰位窗下界（ms，相对 lead）
    pub peak_pos_lo_ms: f64,
    /// IR 峰位窗上界（ms，相对 lead）
    pub peak_pos_hi_ms: f64,
    /// 噪声 RMS 估计窗（秒；取 min(noise_sec, max(0.2, lead*0.8))）
    pub noise_sec: f64,
}

impl Default for Gates {
    fn default() -> Gates {
        Gates {
            peak_min: 0.05,
            snr_min: 30.0,
            clip_abs: 0.999,
            peak_pos_lo_ms: -2.0,
            peak_pos_hi_ms: 60.0,
            noise_sec: 1.25,
        }
    }
}

/// 一轮测量计划。
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// 喇叭（播放通道）
    pub speakers: Vec<SpeakerSpec>,
    /// 测点
    pub positions: Vec<PositionSpec>,
    /// 摆位（每个摆位一组「麦@测点」）
    pub setups: Vec<Vec<SetupSlot>>,
    /// 麦
    pub mics: Vec<MicSpec>,
    /// 采集流
    pub streams: Vec<StreamSpec>,
    /// 听音位绝对坐标（米）
    pub lis: [f64; 3],
    /// 门限
    pub gates: Gates,
}

/// 计划错误。
#[derive(Clone, Debug, PartialEq)]
pub enum PlanError {
    /// 找不到采集流
    UnknownStream {
        /// 麦名
        mic: String,
        /// 流名
        stream: String,
    },
    /// setup 引用了不存在的麦
    UnknownMic {
        /// setup 序号（1-based）
        setup: usize,
        /// 麦名
        mic: String,
    },
    /// setup 引用了不存在的测点
    UnknownPos {
        /// setup 序号（1-based）
        setup: usize,
        /// 测点名
        pos: String,
    },
    /// --names 数量与喇叭数量不符
    NameCountMismatch {
        /// 给的名字数
        names: usize,
        /// 喇叭数
        speakers: usize,
    },
    /// 喇叭名重复
    DuplicateName {
        /// 重复的名字
        name: String,
    },
    /// 喇叭通道重复
    DuplicateChannel {
        /// 重复的通道
        ch: usize,
    },
    /// 配置字段非法
    BadConfig {
        /// 字段名
        field: String,
        /// 原因
        reason: String,
    },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::UnknownStream { mic, stream } => {
                write!(f, "麦 {mic} 引用了不存在的采集流 {stream}")
            }
            PlanError::UnknownMic { setup, mic } => {
                write!(f, "setup {setup} 引用了不存在的麦 {mic}")
            }
            PlanError::UnknownPos { setup, pos } => {
                write!(f, "setup {setup} 引用了不存在的测点 {pos}")
            }
            PlanError::NameCountMismatch { names, speakers } => {
                write!(f, "--names 给 {names} 个名字，但喇叭有 {speakers} 只")
            }
            PlanError::DuplicateName { name } => write!(f, "喇叭名重复：{name}"),
            PlanError::DuplicateChannel { ch } => write!(f, "喇叭播放通道重复：{ch}"),
            PlanError::BadConfig { field, reason } => write!(f, "配置字段 {field} 非法：{reason}"),
        }
    }
}

impl std::error::Error for PlanError {}

/// 计划覆盖选项（对应 --config/--lis/--channels/--names/--mics/--peak-min/--snr-min）。
#[derive(Clone, Debug, Default)]
pub struct PlanOptions {
    /// 只测这些播放通道（--channels）
    pub channels: Option<Vec<usize>>,
    /// 给喇叭改名（--names，数量必须一致）
    pub names: Option<Vec<String>>,
    /// 只用这些麦（--mics）
    pub mics: Option<Vec<String>>,
    /// 听音位坐标（--lis）
    pub lis: Option<[f64; 3]>,
    /// 配置覆盖（--config 解析结果）
    pub config: Option<Json>,
    /// 采集峰值门限覆盖（--peak-min）
    pub peak_min: Option<f64>,
    /// SNR 门限覆盖（--snr-min）
    pub snr_min: Option<f64>,
}

/// 一个展开后的测量组：setup x 喇叭 x 麦（每只麦各自一个测点）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpandedGroup {
    /// setup 序号（1-based，与日志一致）
    pub setup: usize,
    /// setup 内第几个槽（0-based）
    pub slot: usize,
    /// 喇叭下标（plan.speakers）
    pub speaker: usize,
    /// 麦下标（plan.mics）
    pub mic: usize,
    /// 测点下标（plan.positions）
    pub position: usize,
}

/// 预计量（wall / 发声次数 / 累计可听）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    /// 发声次数 = 组数
    pub bursts: usize,
    /// 单次扫频可听时长（秒）
    pub burst_s: f64,
    /// 每次采集窗（秒）= ceil(lead + burst + tail) + 1
    pub window_s: f64,
    /// 预计 wall 时长（秒）= bursts x (window + min_gap)
    pub wall_s: f64,
    /// 累计可听时长（秒）= bursts x burst_s
    pub audible_total_s: f64,
}

impl Default for Plan {
    fn default() -> Plan {
        Plan {
            speakers: default_speakers(),
            positions: default_positions(TETRA_EDGE_M),
            setups: default_setups(),
            mics: default_mics(),
            streams: default_streams(),
            lis: LIS_DEFAULT,
            gates: Gates::default(),
        }
    }
}

impl Plan {
    /// 按选项构造计划（顺序与 run_p5.py 的 build_plan 一致：config -> lis -> channels -> names -> mics）。
    pub fn build(options: &PlanOptions) -> Result<Plan, PlanError> {
        let mut plan = Plan::default();
        if let Some(config) = &options.config {
            plan.apply_config(config)?;
        }
        if let Some(lis) = options.lis {
            plan.lis = lis;
        }
        if let Some(channels) = &options.channels {
            let known = plan.speakers.clone();
            let mut kept = Vec::new();
            for channel in channels {
                let name = known
                    .iter()
                    .find(|speaker| speaker.ch == *channel)
                    .map(|speaker| speaker.name.clone())
                    .unwrap_or_else(|| format!("ch{channel}"));
                kept.push(SpeakerSpec::new(&name, *channel));
            }
            if kept.is_empty() {
                return Err(PlanError::BadConfig {
                    field: "channels".to_string(),
                    reason: "至少要给一个播放通道".to_string(),
                });
            }
            plan.speakers = kept;
        }
        if let Some(names) = &options.names {
            if names.len() != plan.speakers.len() {
                return Err(PlanError::NameCountMismatch {
                    names: names.len(),
                    speakers: plan.speakers.len(),
                });
            }
            for (speaker, name) in plan.speakers.iter_mut().zip(names.iter()) {
                speaker.name = name.trim().to_string();
            }
        }
        if let Some(wanted) = &options.mics {
            plan.mics
                .retain(|mic| wanted.iter().any(|name| name == &mic.name));
            if plan.mics.is_empty() {
                return Err(PlanError::BadConfig {
                    field: "mics".to_string(),
                    reason: "过滤后一只麦都不剩".to_string(),
                });
            }
        }
        if let Some(peak_min) = options.peak_min {
            plan.gates.peak_min = peak_min;
        }
        if let Some(snr_min) = options.snr_min {
            plan.gates.snr_min = snr_min;
        }
        plan.validate()?;
        Ok(plan)
    }

    /// 用 --config JSON 覆盖默认计划的对应字段。
    pub fn apply_config(&mut self, config: &Json) -> Result<(), PlanError> {
        let Some(object) = config.as_obj() else {
            return Err(PlanError::BadConfig {
                field: "config".to_string(),
                reason: "顶层必须是对象".to_string(),
            });
        };
        for (key, value) in object {
            match key.as_str() {
                "speakers" => self.speakers = parse_speakers(value)?,
                "positions" => self.positions = parse_positions(value)?,
                "setups" => self.setups = parse_setups(value)?,
                "mics" => self.mics = parse_mics(value)?,
                "streams" => self.streams = parse_streams(value)?,
                "lis" => self.lis = parse_vec3(value, "lis")?,
                other => {
                    return Err(PlanError::BadConfig {
                        field: other.to_string(),
                        reason: "未知字段（只支持 speakers/positions/setups/mics/streams/lis）"
                            .to_string(),
                    })
                }
            }
        }
        Ok(())
    }

    /// 校验引用完整性（setup 里的麦/测点必须存在、麦的流必须存在、喇叭名/通道不重复）。
    pub fn validate(&self) -> Result<(), PlanError> {
        for (field, empty) in [
            ("speakers", self.speakers.is_empty()),
            ("positions", self.positions.is_empty()),
            ("mics", self.mics.is_empty()),
            ("setups", self.setups.is_empty()),
        ] {
            if empty {
                return Err(PlanError::BadConfig {
                    field: field.to_string(),
                    reason: "至少要有一个".to_string(),
                });
            }
        }
        for (index, setup) in self.setups.iter().enumerate() {
            for slot in setup {
                let number = index + 1;
                if !self.mics.iter().any(|mic| mic.name == slot.mic) {
                    return Err(PlanError::UnknownMic {
                        setup: number,
                        mic: slot.mic.clone(),
                    });
                }
                if !self.positions.iter().any(|pos| pos.name == slot.pos) {
                    return Err(PlanError::UnknownPos {
                        setup: number,
                        pos: slot.pos.clone(),
                    });
                }
            }
        }
        for mic in &self.mics {
            if !self.streams.iter().any(|stream| stream.name == mic.stream) {
                return Err(PlanError::UnknownStream {
                    mic: mic.name.clone(),
                    stream: mic.stream.clone(),
                });
            }
        }
        let mut seen_names: Vec<&str> = Vec::new();
        let mut seen_channels: Vec<usize> = Vec::new();
        for speaker in &self.speakers {
            if seen_names.contains(&speaker.name.as_str()) {
                return Err(PlanError::DuplicateName {
                    name: speaker.name.clone(),
                });
            }
            if seen_channels.contains(&speaker.ch) {
                return Err(PlanError::DuplicateChannel { ch: speaker.ch });
            }
            seen_names.push(speaker.name.as_str());
            seen_channels.push(speaker.ch);
        }
        Ok(())
    }

    /// 某只麦所属的采集流。
    pub fn stream_of(&self, mic: &MicSpec) -> Option<&StreamSpec> {
        self.streams.iter().find(|stream| stream.name == mic.stream)
    }

    /// 某个 setup 里在位的麦（按 plan.mics 的顺序，与 Python 的 setup_mics 一致）。
    pub fn setup_mics(&self, setup_index: usize) -> Vec<usize> {
        let Some(setup) = self.setups.get(setup_index) else {
            return Vec::new();
        };
        self.mics
            .iter()
            .enumerate()
            .filter(|(_, mic)| setup.iter().any(|slot| slot.mic == mic.name))
            .map(|(index, _)| index)
            .collect()
    }

    /// 某个 setup 里「麦下标 -> 测点下标」。
    pub fn setup_mapping(&self, setup_index: usize) -> Vec<(usize, usize)> {
        let Some(setup) = self.setups.get(setup_index) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for slot in setup {
            let mic = self.mics.iter().position(|mic| mic.name == slot.mic);
            let pos = self.positions.iter().position(|pos| pos.name == slot.pos);
            if let (Some(mic), Some(pos)) = (mic, pos) {
                out.push((mic, pos));
            }
        }
        out
    }

    /// 某个 setup 需要的采集流名（去重后按名字排序，与 Python 的 sorted() 一致）。
    pub fn setup_streams(&self, setup_index: usize) -> Vec<String> {
        let mut names: Vec<String> = self
            .setup_mics(setup_index)
            .into_iter()
            .filter_map(|index| self.mics.get(index))
            .map(|mic| mic.stream.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// 全部测量组（setup x 喇叭 x 该 setup 里的麦），顺序与 run_measure 的循环一致。
    pub fn expand(&self) -> Vec<ExpandedGroup> {
        let mut out = Vec::new();
        for (setup_index, _) in self.setups.iter().enumerate() {
            let mapping = self.setup_mapping(setup_index);
            for speaker in 0..self.speakers.len() {
                for (slot, (mic, position)) in mapping.iter().enumerate() {
                    out.push(ExpandedGroup {
                        setup: setup_index + 1,
                        slot,
                        speaker,
                        mic: *mic,
                        position: *position,
                    });
                }
            }
        }
        out
    }

    /// 每组 (测点, 麦)：哪些麦在哪个测点测过（重复覆盖可接受，P0 默认测两次）。
    pub fn coverage(&self) -> Vec<(usize, Vec<usize>)> {
        let mut out: Vec<(usize, Vec<usize>)> = Vec::new();
        for setup_index in 0..self.setups.len() {
            for (mic, position) in self.setup_mapping(setup_index) {
                match out.iter_mut().find(|(pos, _)| *pos == position) {
                    Some((_, mics)) => {
                        if !mics.contains(&mic) {
                            mics.push(mic);
                        }
                    }
                    None => out.push((position, vec![mic])),
                }
            }
        }
        out
    }

    /// 预计量（与 run_p5.py print_plan 的算法一致）。
    pub fn estimate(&self, sweep_t: f64, lead: f64, tail: f64, min_gap: f64) -> Estimate {
        let bursts = self.expand().len();
        let window_s = (lead + sweep_t + tail).ceil() + 1.0;
        Estimate {
            bursts,
            burst_s: sweep_t,
            window_s,
            wall_s: bursts as f64 * (window_s + min_gap),
            audible_total_s: bursts as f64 * sweep_t,
        }
    }

    /// 计划的文本形式（对应 print_plan 的输出，便于人工核对）。
    pub fn render(&self, estimate: Option<&Estimate>) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "测量计划（{} 只喇叭 x {} 个位置 x {} 只麦）",
            self.speakers.len(),
            self.positions.len(),
            self.mics.len()
        );
        let _ = writeln!(
            out,
            "听音位绝对坐标 LIS = ({:.3}, {:.3}, {:.3})（默认取自仿真房间，实测未验证）",
            self.lis[0], self.lis[1], self.lis[2]
        );
        for position in &self.positions {
            let absolute = position.absolute(self.lis);
            let _ = writeln!(
                out,
                "  位 {:4} {:12} 相对({:+.3},{:+.3},{:+.3}) 绝对({:+.3},{:+.3},{:+.3})",
                position.name,
                position.desc,
                position.offset[0],
                position.offset[1],
                position.offset[2],
                absolute[0],
                absolute[1],
                absolute[2]
            );
        }
        let _ = writeln!(out, "喇叭（MOTU 播放通道）：");
        for speaker in &self.speakers {
            let _ = writeln!(out, "  {:8} -> playback ch {}", speaker.name, speaker.ch);
        }
        let _ = writeln!(out, "麦：");
        for mic in &self.mics {
            match self.stream_of(mic) {
                Some(stream) => {
                    let _ = writeln!(
                        out,
                        "  {:9} <- {}  -c {}  流内 ch {}",
                        mic.name, stream.dev, stream.nch, mic.ch
                    );
                }
                None => {
                    let _ = writeln!(out, "  {:9} <- (未知采集流 {})", mic.name, mic.stream);
                }
            }
        }
        let coverage = self.coverage();
        let _ = writeln!(
            out,
            "摆位（{} 个摆位覆盖 {} 个位置）：",
            self.setups.len(),
            coverage.len()
        );
        for (index, setup) in self.setups.iter().enumerate() {
            let slots: Vec<String> = setup
                .iter()
                .map(|slot| format!("{}@{}", slot.mic, slot.pos))
                .collect();
            let _ = writeln!(out, "  Setup {}: {}", index + 1, slots.join(", "));
        }
        let _ = writeln!(out, "覆盖：");
        for (position, mics) in &coverage {
            let pos_name = self
                .positions
                .get(*position)
                .map(|pos| pos.name.as_str())
                .unwrap_or("?");
            let mic_names: Vec<&str> = mics
                .iter()
                .filter_map(|index| self.mics.get(*index).map(|mic| mic.name.as_str()))
                .collect();
            let _ = writeln!(out, "  {} <- {}", pos_name, mic_names.join(", "));
        }
        if let Some(estimate) = estimate {
            let _ = writeln!(
                out,
                "发声次数 {} 次，每次可听 {:.2} s",
                estimate.bursts, estimate.burst_s
            );
            let _ = writeln!(
                out,
                "  wall 估算：{} 次 x ({:.0} s 采集窗) ≈ {:.1} 分钟；总可听时长 {:.1} s",
                estimate.bursts,
                estimate.window_s,
                estimate.wall_s / 60.0,
                estimate.audible_total_s
            );
        }
        let _ = writeln!(
            out,
            "门禁：capture_peak >= {:.3} | SNR >= {:.1} dB | IR 峰位窗 [{:+.0}, {:+.0}] ms re lead | 削波阈值 {:.3}",
            self.gates.peak_min,
            self.gates.snr_min,
            self.gates.peak_pos_lo_ms,
            self.gates.peak_pos_hi_ms,
            self.gates.clip_abs
        );
        out
    }
}

fn parse_vec3(value: &Json, field: &str) -> Result<[f64; 3], PlanError> {
    let Some(items) = value.as_arr() else {
        return Err(PlanError::BadConfig {
            field: field.to_string(),
            reason: "必须是 [x, y, z]".to_string(),
        });
    };
    if items.len() != 3 {
        return Err(PlanError::BadConfig {
            field: field.to_string(),
            reason: format!("需要 3 个分量，实际 {}", items.len()),
        });
    }
    let mut out = [0.0; 3];
    for (index, item) in items.iter().enumerate() {
        out[index] = item.as_f64().ok_or_else(|| PlanError::BadConfig {
            field: field.to_string(),
            reason: format!("第 {} 个分量不是数字", index + 1),
        })?;
    }
    Ok(out)
}

fn parse_speakers(value: &Json) -> Result<Vec<SpeakerSpec>, PlanError> {
    let Some(items) = value.as_arr() else {
        return Err(PlanError::BadConfig {
            field: "speakers".to_string(),
            reason: "必须是数组".to_string(),
        });
    };
    let mut out = Vec::new();
    for item in items {
        let name = item.get_str("name").ok_or_else(|| PlanError::BadConfig {
            field: "speakers.name".to_string(),
            reason: "缺 name".to_string(),
        })?;
        let ch = item.get_f64("ch").ok_or_else(|| PlanError::BadConfig {
            field: "speakers.ch".to_string(),
            reason: "缺 ch".to_string(),
        })?;
        out.push(SpeakerSpec::new(name, ch as usize));
    }
    Ok(out)
}

fn parse_positions(value: &Json) -> Result<Vec<PositionSpec>, PlanError> {
    let Some(items) = value.as_arr() else {
        return Err(PlanError::BadConfig {
            field: "positions".to_string(),
            reason: "必须是数组".to_string(),
        });
    };
    let mut out = Vec::new();
    for item in items {
        let name = item.get_str("name").ok_or_else(|| PlanError::BadConfig {
            field: "positions.name".to_string(),
            reason: "缺 name".to_string(),
        })?;
        let offset = match item.get("offset") {
            Some(value) => parse_vec3(value, "positions.offset")?,
            None => [0.0, 0.0, 0.0],
        };
        let desc = item.get_str("desc").unwrap_or("");
        out.push(PositionSpec::new(name, offset, desc));
    }
    Ok(out)
}

fn parse_setups(value: &Json) -> Result<Vec<Vec<SetupSlot>>, PlanError> {
    let Some(items) = value.as_arr() else {
        return Err(PlanError::BadConfig {
            field: "setups".to_string(),
            reason: "必须是数组的数组".to_string(),
        });
    };
    let mut out = Vec::new();
    for setup in items {
        let Some(slots) = setup.as_arr() else {
            return Err(PlanError::BadConfig {
                field: "setups[]".to_string(),
                reason: "每个摆位必须是数组".to_string(),
            });
        };
        let mut parsed = Vec::new();
        for slot in slots {
            let mic = slot.get_str("mic").ok_or_else(|| PlanError::BadConfig {
                field: "setups.mic".to_string(),
                reason: "缺 mic".to_string(),
            })?;
            let pos = slot.get_str("pos").ok_or_else(|| PlanError::BadConfig {
                field: "setups.pos".to_string(),
                reason: "缺 pos".to_string(),
            })?;
            parsed.push(SetupSlot::new(mic, pos));
        }
        out.push(parsed);
    }
    Ok(out)
}

fn parse_mics(value: &Json) -> Result<Vec<MicSpec>, PlanError> {
    let Some(items) = value.as_arr() else {
        return Err(PlanError::BadConfig {
            field: "mics".to_string(),
            reason: "必须是数组".to_string(),
        });
    };
    let mut out = Vec::new();
    for item in items {
        let name = item.get_str("name").ok_or_else(|| PlanError::BadConfig {
            field: "mics.name".to_string(),
            reason: "缺 name".to_string(),
        })?;
        let stream = item.get_str("stream").ok_or_else(|| PlanError::BadConfig {
            field: "mics.stream".to_string(),
            reason: "缺 stream".to_string(),
        })?;
        let ch = item.get_f64("ch").ok_or_else(|| PlanError::BadConfig {
            field: "mics.ch".to_string(),
            reason: "缺 ch".to_string(),
        })?;
        out.push(MicSpec::new(name, stream, ch as usize));
    }
    Ok(out)
}

fn parse_streams(value: &Json) -> Result<Vec<StreamSpec>, PlanError> {
    let Some(items) = value.as_arr() else {
        return Err(PlanError::BadConfig {
            field: "streams".to_string(),
            reason: "必须是数组".to_string(),
        });
    };
    let mut out = Vec::new();
    for item in items {
        let name = item.get_str("name").ok_or_else(|| PlanError::BadConfig {
            field: "streams.name".to_string(),
            reason: "缺 name".to_string(),
        })?;
        let dev = item.get_str("dev").ok_or_else(|| PlanError::BadConfig {
            field: "streams.dev".to_string(),
            reason: "缺 dev".to_string(),
        })?;
        let nch = item.get_f64("nch").ok_or_else(|| PlanError::BadConfig {
            field: "streams.nch".to_string(),
            reason: "缺 nch".to_string(),
        })?;
        let extra: Vec<String> = item
            .get_arr("extra")
            .map(|items| {
                items
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let measure_key = item.get_str("measure_key").unwrap_or("mic");
        let mut spec = StreamSpec::new(name, dev, nch as usize, &[], measure_key);
        spec.extra = extra;
        out.push(spec);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    #[test]
    fn tetrahedron_geometry_is_exact() {
        // 每条棱都必须等于 edge；几何错了会让整轮测量白响。
        let edge = TETRA_EDGE_M;
        let offsets = tetra_offsets(edge);
        assert_eq!(offsets.len(), 5);
        assert_eq!(offsets[0].0, "P0");
        assert_eq!(offsets[0].1, [0.0, 0.0, 0.0]);

        let corners: Vec<[f64; 3]> = offsets[1..].iter().map(|(_, v)| *v).collect();
        for i in 0..corners.len() {
            for j in (i + 1)..corners.len() {
                let d = dist(corners[i], corners[j]);
                assert!((d - edge).abs() < 1e-12, "棱长 {i}-{j} = {d}，应为 {edge}");
            }
        }
        // 四角质心在原点（中心测点与四角等距）
        let mut centroid = [0.0; 3];
        for corner in &corners {
            for axis in 0..3 {
                centroid[axis] += corner[axis] / 4.0;
            }
        }
        for axis in 0..3 {
            assert!(centroid[axis].abs() < 1e-15, "质心 {centroid:?}");
        }
        // 每个角到中心的距离 = 外接球半径 = edge*sqrt(6)/4
        let radius = edge * 6.0f64.sqrt() / 4.0;
        for corner in &corners {
            let d = dist(*corner, [0.0, 0.0, 0.0]);
            assert!((d - radius).abs() < 1e-12, "半径 {d} != {radius}");
        }
        // 四角是 (±s,±s,±s) 里的符号组合：负号个数为 0 或 2
        let s = radius / 3.0f64.sqrt();
        for corner in &corners {
            for value in corner {
                assert!((value.abs() - s).abs() < 1e-12);
            }
            let negatives = corner.iter().filter(|value| **value < 0.0).count();
            assert!(
                negatives == 0 || negatives == 2,
                "角 {corner:?} 的符号组合不对"
            );
        }
    }

    #[test]
    fn tetrahedron_scales_with_edge() {
        for edge in [0.1, 0.3, 1.0] {
            let offsets = tetra_offsets(edge);
            let corners: Vec<[f64; 3]> = offsets[1..].iter().map(|(_, v)| *v).collect();
            let d = dist(corners[0], corners[1]);
            assert!((d - edge).abs() < 1e-12, "edge={edge} 实际棱长 {d}");
        }
    }

    #[test]
    fn default_plan_expands_to_setups_times_speakers_times_mics() {
        let plan = Plan::default();
        let expanded = plan.expand();
        // 2 个摆位 x 7 只喇叭 x 每摆位 3 只麦 = 42 组（与 run_p5 的 42/42 组一致）
        assert_eq!(expanded.len(), 42);
        assert_eq!(plan.setups.len(), 2);
        assert_eq!(plan.speakers.len(), 7);
        assert_eq!(plan.mics.len(), 3);

        for setup in 1..=2 {
            let groups: Vec<&ExpandedGroup> = expanded
                .iter()
                .filter(|group| group.setup == setup)
                .collect();
            assert_eq!(groups.len(), 21);
            for speaker in 0..7 {
                let per_speaker = groups
                    .iter()
                    .filter(|group| group.speaker == speaker)
                    .count();
                assert_eq!(per_speaker, 3, "setup{setup} 喇叭{speaker}");
            }
        }
        // 覆盖率：5 个位置全部覆盖，P0 被两只麦测到（Python 默认即如此）
        let coverage = plan.coverage();
        assert_eq!(coverage.len(), 5);
        let p0 = coverage
            .iter()
            .find(|(pos, _)| plan.positions[*pos].name == "P0")
            .expect("P0");
        assert_eq!(p0.1.len(), 2);
        // 展开顺序：同一喇叭内的槽序与 setup 声明顺序一致
        let first_four: Vec<(usize, usize)> = expanded
            .iter()
            .take(3)
            .map(|group| (group.mic, group.position))
            .collect();
        assert_eq!(first_four, vec![(0, 0), (1, 1), (2, 2)]);
    }

    #[test]
    fn estimate_matches_python_wall_arithmetic() {
        let plan = Plan::default();
        // run_p5.py: per = ceil(lead + burst + tail) + 1 = ceil(1.5+5+1.5)+1 = 9
        let estimate = plan.estimate(5.0, 1.5, 1.5, 2.0);
        assert_eq!(estimate.bursts, 42);
        assert!((estimate.window_s - 9.0).abs() < 1e-12);
        assert!((estimate.wall_s - 42.0 * (9.0 + 2.0)).abs() < 1e-9);
        assert!((estimate.audible_total_s - 42.0 * 5.0).abs() < 1e-9);
    }

    #[test]
    fn channel_and_name_overrides_follow_python_order() {
        let options = PlanOptions {
            channels: Some(vec![0, 1, 5]),
            names: Some(vec!["L".to_string(), "R".to_string(), "SUB".to_string()]),
            ..PlanOptions::default()
        };
        let plan = Plan::build(&options).expect("build");
        assert_eq!(plan.speakers.len(), 3);
        assert_eq!(plan.speakers[0].name, "L");
        assert_eq!(plan.speakers[0].ch, 0);
        assert_eq!(plan.speakers[2].name, "SUB");
        assert_eq!(plan.speakers[2].ch, 5);
        // 通道表里没有 6 时用默认名 ch6
        let unknown = PlanOptions {
            channels: Some(vec![6]),
            ..PlanOptions::default()
        };
        let plan = Plan::build(&unknown).expect("build");
        assert_eq!(plan.speakers[0].name, "ch6");
    }

    #[test]
    fn name_count_mismatch_is_rejected() {
        let options = PlanOptions {
            names: Some(vec!["only-one".to_string()]),
            ..PlanOptions::default()
        };
        assert!(matches!(
            Plan::build(&options),
            Err(PlanError::NameCountMismatch {
                names: 1,
                speakers: 7
            })
        ));
    }

    #[test]
    fn duplicate_names_and_channels_are_rejected() {
        let mut plan = Plan::default();
        let duplicate = plan.speakers[0].clone();
        plan.speakers.push(duplicate);
        assert!(matches!(
            plan.validate(),
            Err(PlanError::DuplicateName { .. }) | Err(PlanError::DuplicateChannel { .. })
        ));
    }

    #[test]
    fn mic_filter_that_breaks_setups_is_rejected() {
        let options = PlanOptions {
            mics: Some(vec!["UMIK-1".to_string()]),
            ..PlanOptions::default()
        };
        // 剩下的 setup 仍引用 MOTU-in1/2（已不存在）-> build 内部的 validate 必须报错，
        // 而不是静默产出一个「有 setup 却没有对应麦」的计划。
        assert!(matches!(
            Plan::build(&options),
            Err(PlanError::UnknownMic { .. })
        ));
        // 只保留 UMIK-1 且把 setups 也裁成只用它时，计划应当成立
        let ok = Plan::build(&PlanOptions {
            mics: Some(vec!["UMIK-1".to_string()]),
            config: Some(
                Json::parse(r#"{"setups": [[{"mic": "UMIK-1", "pos": "P0"}]]}"#).expect("json"),
            ),
            ..PlanOptions::default()
        })
        .expect("build");
        assert_eq!(ok.mics.len(), 1);
        assert_eq!(ok.expand().len(), 7);
    }

    #[test]
    fn config_json_overrides_and_validates() {
        let config = Json::parse(
            r#"{"speakers": [{"name": "A", "ch": 0}, {"name": "B", "ch": 1}],
                "lis": [2.0, 3.0, 1.5],
                "positions": [{"name": "P0", "offset": [0, 0, 0], "desc": "center"},
                              {"name": "P1", "offset": [0.1, 0.1, 0.1], "desc": "corner"}],
                "setups": [[{"mic": "UMIK-1", "pos": "P0"}, {"mic": "MOTU-in1", "pos": "P1"}]],
                "mics": [{"name": "UMIK-1", "stream": "umik", "ch": 0},
                         {"name": "MOTU-in1", "stream": "motu", "ch": 0}]}"#,
        )
        .expect("json");
        let plan = Plan::build(&PlanOptions {
            config: Some(config),
            ..PlanOptions::default()
        })
        .expect("build");
        assert_eq!(plan.speakers.len(), 2);
        assert_eq!(plan.lis, [2.0, 3.0, 1.5]);
        assert_eq!(plan.positions.len(), 2);
        assert_eq!(plan.setups.len(), 1);
        assert_eq!(plan.expand().len(), 2 * 2);
        assert_eq!(plan.positions[1].absolute(plan.lis), [2.1, 3.1, 1.6]);
    }

    #[test]
    fn config_with_unknown_field_is_rejected_instead_of_ignored() {
        let config = Json::parse(r#"{"speakerz": []}"#).expect("json");
        assert!(matches!(
            Plan::build(&PlanOptions {
                config: Some(config),
                ..PlanOptions::default()
            }),
            Err(PlanError::BadConfig { .. })
        ));
    }

    #[test]
    fn setup_streams_are_sorted_and_deduplicated() {
        let plan = Plan::default();
        // 每个 setup 里都有 UMIK-1(umik) 与两只 MOTU 麦(motu) -> 两条流，排序后 motu, umik
        assert_eq!(
            plan.setup_streams(0),
            vec!["motu".to_string(), "umik".to_string()]
        );
        assert_eq!(
            plan.setup_streams(1),
            vec!["motu".to_string(), "umik".to_string()]
        );
    }

    #[test]
    fn render_mentions_groups_setups_and_gate() {
        let plan = Plan::default();
        let estimate = plan.estimate(5.0, 1.5, 1.5, 2.0);
        let text = plan.render(Some(&estimate));
        assert!(text.contains("42"), "{text}");
        assert!(text.contains("Setup 1"), "{text}");
        assert!(text.contains("capture_peak >= 0.050"), "{text}");
        assert!(text.contains("hw:CARD=U18dB"), "{text}");
        assert!(text.contains("P4 <- MOTU-in1"), "{text}");
    }
}
