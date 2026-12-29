//! 控制面通道模型（model）：WebUI 新契约的唯一真相。
//!
//! # 为什么有这一层
//!
//! ABI v3 的 crossover 段只存系数、不存 hpf_hz/hpf_type，protection 段只存样本延迟，
//! content 段只有 (src, dst, 线性增益)。因此“低切 80 Hz / LR4”这类**设计参数**只能由
//! daemon 自己保存（API-SPEC §3.14）。本模块持有：
//!
//! - 内容声道（content channels，id = s:<stream_key>/<ch>）：来自当前 AES67 流表的流内通道；
//! - 输出通道（output channels，id = motu:0..）：每 DAC 一条，含热参数与结构参数；
//! - 路由格子（cells）：内容声道 -> 输出通道的显式增益表，**没有隐式推导**；
//! - 低音分配关系与按角色的分频设计；
//! - 版本号（config_version）、fingerprint（流表/格式指纹）、24h 幂等表。
//!
//! # 写入语义
//!
//! 所有写接口走同一条管线：校验 -> 乐观锁（expected_version）-> 幂等（request_id）->
//! 改候选模型 -> 编译（model::compile）-> 落盘 -> 既有 prepare/commit 下发；下发失败
//! 回滚 model.json 并返回 apply_failed。校验失败不做任何部分写入。
//!
//! # 读语义
//!
//! 读不到的数据一律 null + reasons，不编数值：模型缺失/损坏时 GET 仍 200（结构化降级），
//! 写请求则 fail-closed（不会覆盖读不懂的文件）。
//!
//! # 结构补齐与种子（新装路由矩阵从零可建）
//!
//! 背景：全新状态目录里 `content` 只能由手写 model.json 才有，于是 GET /api/routing 的
//! inputs 是 `[]`、PUT 任何格子都 422 `unknown content channel`，新装根本建不起路由矩阵
//! （N150 真机实测）。根因是 `seed_model` 是死代码、`ensure_structure` 只补 channels。
//!
//! 选择：控制面能知道的“有哪些输入/输出”全部来自**运行期快照**（rt-host channels_status
//! 与 AES67 流表），所以
//!
//! - [`ensure_structure`]：内存里补 DAC 骨架，并把 `content` 与**当前**运行期流表按稳定 id
//!   **合并**（[merge_content_from_runtime]）：新增缺失通道、更新元数据、被 cell 引用的孤儿
//!   保留并标记、没有引用的回收。**不再只在空表时补一次**——0.2.4 现场（2026-12-12）：
//!   模型里已有 2 条旧声道之后再加 8ch 流，矩阵里永远不出现它的通道，根因就是“只补空表”；
//! - [`seed_model_at_startup`]：model.json 不存在时用同一份运行期快照生成初始模型并落盘；
//!   已存在但缺内容声道时补齐后落盘（版本号不动）；
//! - 启动下发（`startup_apply`）与校准 apply（[apply_calibration_artifact]）走同一次合并：
//!   模型 2 条旧声道 + 运行期 2ch/8ch 两路流 = 10 条（旧的 id 与内容原样，新增的用稳定 id）；
//! - PUT /api/aes67/input 成功后也合并一次并**随整份模型落盘**（[sync_content_from_runtime]）：
//!   用户改完设置立刻能看到新通道，不用等 rt-host 重启；
//! - 读路径（GET /api/routing）只在内存里做**同一次**合并/推导，绝不写 model.json。
//!
//! 两者都**只补“有哪些输入/输出”，不补任何连接**：`cells` 恒为空 = 全部静音，不存在路由
//! 兜底/默认连接。运行期拿不到时宁可留空 + reasons，也不编造通道。
//!
//! 被否掉的备选：① 前端自己编 c0..cN（真相分叉，且与流表脱节）；② 启动时阻塞等 rt-host
//! （daemon 起不来）；③ content 为空时给一条默认连接（违反“空 cells = 静音”铁律）。

use std::collections::BTreeMap;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::host_link::{Target, WireReply};
use crate::DaemonState;

pub mod calibration;
pub mod compile;
pub mod store;

pub use compile::{
    compile, latency_of_model, latency_of_model_with_post_fir, CompileConfig, CompileError,
    Compiled, Latency, Note,
};
pub use store::{ModelStore, StoreError};

/// model.json 的 schema。
pub const MODEL_SCHEMA: &str = "khaen-model/v1";
/// 输出源（DAC 设备）在通道 id 里的 sink 前缀。
pub const DEFAULT_SINK_ID: &str = "motu";
/// 输入通道上限（admission 默认 max_input_channels）。
pub const MAX_INPUT_CHANNELS: u16 = 256;
/// DAC 通道上限（admission 默认 max_dac_channels）。
pub const MAX_DAC_CHANNELS: u16 = 64;
/// lane 上限（admission 默认 max_lanes）。
pub const MAX_LANES: u16 = 32;
/// 引擎实际支持的输出通道数（khaen_core::rt::MAX_OUTPUT_CHANNELS）。
pub const MAX_OUTPUT_CHANNELS: u16 = khaen_core::rt::MAX_OUTPUT_CHANNELS as u16;
/// 方案文件上限（admission 默认 max_plan_bytes）。
pub const MAX_PLAN_BYTES: u64 = 4 * 1024 * 1024;
/// 用户延迟上限（ms，契约 §2）。
pub const MAX_DELAY_MS: f64 = 50.0;
/// 电平范围（dB，契约 §2）。
pub const MIN_LEVEL_DB: f64 = -30.0;
/// 电平范围上限（dB，契约 §2）。
pub const MAX_LEVEL_DB: f64 = 10.0;
/// 单格增益范围（dB，契约 §2：-60 只是“静音但连接”）。
pub const MIN_CELL_GAIN_DB: f64 = -60.0;
/// 单格增益上限（dB）。
pub const MAX_CELL_GAIN_DB: f64 = 0.0;
/// 主箱低切上限（Hz，契约 §3.7）。
pub const MAIN_HPF_MAX_HZ: f64 = 200.0;
/// 炮低通上限（Hz，契约 §3.7）。
pub const SUB_LPF_MAX_HZ: f64 = 300.0;
/// 幂等键存活时间（24h，契约 §3.3）。
pub const IDEMPOTENCY_TTL_SECS: u64 = 24 * 60 * 60;
/// 内容声道 id 的旧编码方案：c<槽位>（槽位派生；T318b 之前写出的 model.json）。
///
/// 槽位会随前面流的通道数变化而整体平移，所以这种 id 不能作为接线身份。
pub const CONTENT_ID_SCHEME_LEGACY: &str = "slot-v1";
/// 内容声道 id 的稳定编码方案：s:<stream_key>/<channel_in_stream>（T318b 起；T318c 把分隔符
/// 从 `:` 收口成 `/`，方案名不变 —— 两者都是稳定身份，没有已发布的旧数据要迁移）。
pub const CONTENT_ID_SCHEME_STABLE: &str = "stable-v2";

/// 参数来源（契约 §2 的 Source）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// 出厂/默认。
    #[default]
    Default,
    /// 校准写入。
    Calibration,
    /// 用户手改。
    Manual,
}

impl Source {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Calibration => "calibration",
            Self::Manual => "manual",
        }
    }
}

/// 分频滤波器族（契约 `2 的 hpf_type/lpf_type）。
///
/// **类型域直接取自 designer**（khaen_designer::crossover::CrossoverType）：
/// LR2/LR4/LR6/LR8 与 BW1..BW8，阶数指总阶。族/阶的判断（是否 LR、是否偶数阶、
/// 在 fc 抬高多少 dB、HP 支要不要反相）一律问 designer，本模块不另存一张表。
///
/// **没有 "linear" 类型**：线性相位由 `mode = fir` 表达（SPEC v10）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterType {
    /// Linkwitz-Riley 2 阶。
    #[serde(rename = "LR2")]
    Lr2,
    /// Linkwitz-Riley 4 阶。
    #[serde(rename = "LR4")]
    Lr4,
    /// Linkwitz-Riley 6 阶。
    #[serde(rename = "LR6")]
    Lr6,
    /// Linkwitz-Riley 8 阶。
    #[serde(rename = "LR8")]
    Lr8,
    /// Butterworth 1 阶。
    #[serde(rename = "BW1")]
    Bw1,
    /// Butterworth 2 阶。
    #[serde(rename = "BW2")]
    Bw2,
    /// Butterworth 3 阶。
    #[serde(rename = "BW3")]
    Bw3,
    /// Butterworth 4 阶。
    #[serde(rename = "BW4")]
    Bw4,
    /// Butterworth 5 阶。
    #[serde(rename = "BW5")]
    Bw5,
    /// Butterworth 6 阶。
    #[serde(rename = "BW6")]
    Bw6,
    /// Butterworth 7 阶。
    #[serde(rename = "BW7")]
    Bw7,
    /// Butterworth 8 阶。
    #[serde(rename = "BW8")]
    Bw8,
}

impl FilterType {
    /// IIR 模式允许的类型：biquad 级联能表达的族/阶（LR2/LR4/BW2/BW4）。
    ///
    /// LR6/LR8 与奇数阶 BW 需要一阶节或更多级联，当前 IIR 引擎只按 biquad 级联实现，
    /// 所以**在 IIR 下拒绝**（SPEC v22）；要更高阶请切 mode=fir（designer 的幅频原型）。
    pub const IIR_TYPES: [Self; 4] = [Self::Lr2, Self::Lr4, Self::Bw2, Self::Bw4];

    /// FIR 模式允许的类型：designer 的完整幅频原型域（LR2/LR4/LR6/LR8 + BW1..BW8）。
    pub const FIR_TYPES: [Self; 12] = Self::ALL;

    /// 全部合法类型（顺序与 designer 的 ALL 一致）。
    pub const ALL: [Self; 12] = [
        Self::Lr2,
        Self::Lr4,
        Self::Lr6,
        Self::Lr8,
        Self::Bw1,
        Self::Bw2,
        Self::Bw3,
        Self::Bw4,
        Self::Bw5,
        Self::Bw6,
        Self::Bw7,
        Self::Bw8,
    ];

    /// 对应的 designer 类型（族/阶语义的唯一真相）。
    pub fn designer(self) -> khaen_designer::crossover::CrossoverType {
        use khaen_designer::crossover::CrossoverType;
        match self {
            Self::Lr2 => CrossoverType::Lr2,
            Self::Lr4 => CrossoverType::Lr4,
            Self::Lr6 => CrossoverType::Lr6,
            Self::Lr8 => CrossoverType::Lr8,
            Self::Bw1 => CrossoverType::Bw1,
            Self::Bw2 => CrossoverType::Bw2,
            Self::Bw3 => CrossoverType::Bw3,
            Self::Bw4 => CrossoverType::Bw4,
            Self::Bw5 => CrossoverType::Bw5,
            Self::Bw6 => CrossoverType::Bw6,
            Self::Bw7 => CrossoverType::Bw7,
            Self::Bw8 => CrossoverType::Bw8,
        }
    }

    /// 从 designer 类型反查。
    pub fn from_designer(kind: khaen_designer::crossover::CrossoverType) -> Self {
        use khaen_designer::crossover::CrossoverType;
        match kind {
            CrossoverType::Lr2 => Self::Lr2,
            CrossoverType::Lr4 => Self::Lr4,
            CrossoverType::Lr6 => Self::Lr6,
            CrossoverType::Lr8 => Self::Lr8,
            CrossoverType::Bw1 => Self::Bw1,
            CrossoverType::Bw2 => Self::Bw2,
            CrossoverType::Bw3 => Self::Bw3,
            CrossoverType::Bw4 => Self::Bw4,
            CrossoverType::Bw5 => Self::Bw5,
            CrossoverType::Bw6 => Self::Bw6,
            CrossoverType::Bw7 => Self::Bw7,
            CrossoverType::Bw8 => Self::Bw8,
        }
    }

    /// 解析类型字符串（大小写不敏感、去空白）；未知返回 None（调用方报 422）。
    pub fn parse(text: &str) -> Option<Self> {
        let norm = text.trim().to_ascii_uppercase();
        Self::ALL.into_iter().find(|kind| kind.as_str() == norm)
    }

    /// 阶数（总阶：LR4 = 4、BW3 = 3）。
    pub fn order(self) -> u32 {
        self.designer().order() as u32
    }

    /// 是否 Linkwitz-Riley 族。
    pub fn is_lr(self) -> bool {
        self.designer().is_linkwitz_riley()
    }

    /// 是否 Butterworth 族。
    pub fn is_butterworth(self) -> bool {
        self.designer().is_butterworth()
    }

    /// HP 支是否要整体反相（designer 的家族极性裁决：LR2/LR6、BW 奇数阶、BW2/BW6 反相）。
    pub fn inverts_highpass(self) -> bool {
        !self.designer().analytic_polarity().is_same()
    }

    /// fc 处两支相加的理论抬高（dB；偶数阶 BW = +3.0103，其余 0）。
    pub fn sum_bump_at_fc_db(self) -> f64 {
        self.designer().analytic_sum_bump_at_fc_db()
    }

    /// 字符串（响应里用）。
    pub fn as_str(self) -> &'static str {
        self.designer().as_str()
    }

    /// 写进 plan `FoldFilter.label` 的数值（只用于显示/审计，不参与计算）。
    ///
    /// 顺序就是 [`FilterType::ALL`]（与 designer 的 ALL 一致）：
    /// LR2=0、LR4=1、LR6=2、LR8=3、BW1=4 … BW8=11。`filter_type_labels_are_stable`
    /// 锁定这张表，改顺序会立刻红。
    pub fn label_u8(self) -> u8 {
        Self::ALL
            .iter()
            .position(|kind| *kind == self)
            .expect("FilterType::ALL lists every variant") as u8
    }
}

/// 分频实现模式（§v8：IIR 默认，FIR 可选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CrossoverMode {
    /// biquad 级联（写 protection.peq，无群延迟预算）。
    #[default]
    Iir,
    /// 线性相位 FIR（写 crossover 段，D=(taps-1)/2 要补偿）。
    Fir,
}

impl CrossoverMode {
    /// 全部合法模式（顺序固定：IIR 默认、FIR 可选；线性相位由 FIR 表达，不是独立 mode）。
    pub const ALL: [Self; 2] = [Self::Iir, Self::Fir];

    /// 该模式允许的分频类型（校验与 /api/limits 的 crossover_types_by_mode 同源）。
    pub fn allowed_types(self) -> &'static [FilterType] {
        match self {
            Self::Iir => &FilterType::IIR_TYPES,
            Self::Fir => &FilterType::FIR_TYPES,
        }
    }

    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Iir => "iir",
            Self::Fir => "fir",
        }
    }

    /// 解析模式字符串（大小写不敏感、去空白）；未知返回 None（调用方报 400）。
    pub fn parse(text: &str) -> Option<Self> {
        let normalized = text.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == normalized)
    }
}

/// 热参数（将来可走 L2 参数块；改它不需要重算系数）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hot {
    /// 用户/校准设定的极性，**统一用 ±1**（+1 正相 / -1 反相；没有 0/1 编码）。
    #[serde(default = "one_i8")]
    pub polarity: i8,
    /// 分频/自动补偿产生的极性因子（+1 / -1；与 polarity 分开存，测量页要看 effective）。
    #[serde(default = "one_i8")]
    pub polarity_crossover: i8,
    /// 延迟（ms，0..=50）。
    #[serde(default)]
    pub delay_ms: f64,
    /// 电平（dB，-30..=10）。
    #[serde(default)]
    pub level_db: f64,
    /// 参数来源。
    #[serde(default)]
    pub source: Source,
}

fn one_i8() -> i8 {
    1
}

impl Default for Hot {
    fn default() -> Self {
        Self {
            polarity: 1,
            polarity_crossover: 1,
            delay_ms: 0.0,
            level_db: 0.0,
            source: Source::Default,
        }
    }
}

impl Hot {
    /// 用户极性（规范化到 ±1；0 或越界值按正相处理）。
    pub fn polarity_user(&self) -> i8 {
        if self.polarity < 0 {
            -1
        } else {
            1
        }
    }

    /// 有效极性（= polarity_user * polarity_crossover）。
    pub fn polarity_effective(&self) -> i8 {
        self.polarity_user() * self.polarity_crossover
    }
}

/// 结构参数（分频/PEQ/FIR；改它要重算系数并换图）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Design {
    /// 低切截止（Hz；0 = 关）。
    pub hpf_hz: f64,
    /// 低切滤波器族。
    pub hpf_type: FilterType,
    /// 低通截止（Hz；0 = 关）。
    pub lpf_hz: f64,
    /// 低通滤波器族。
    pub lpf_type: FilterType,
    /// FIR 抽头数（IIR 忽略；None = 未填，落盘时按默认 1024）。
    #[serde(default)]
    pub taps: Option<u32>,
    /// 实现模式。
    #[serde(default)]
    pub mode: CrossoverMode,
    /// 参数来源。
    #[serde(default)]
    pub source: Source,
    /// 炮通道自动 DC blocker（默认开）。
    #[serde(default = "default_true")]
    pub dc_blocker_enabled: bool,
    /// DC blocker 截止（Hz；None = 默认 15 Hz）。
    #[serde(default)]
    pub dc_blocker_hz: Option<f64>,
    /// 关闭 LR 自动反相（默认开 = 自动）。
    #[serde(default)]
    pub auto_invert_disabled: bool,
    /// 这份设计是按哪一版 IIR 系数生成规则写下的（当前 = 2）。
    ///
    /// v34 之前的 LR4 系数用错了 Q 表（0.7071 + 0.5，fc 处 −9 dB 而不是 −6 dB），
    /// 所以**老数据一律算 rev 1**：缺失该字段时 serde 回落到 1，不是 0、不是 null。
    /// 任何落盘的重算（apply_model）都会把带设计的通道置成 2。
    #[serde(default = "one_u8")]
    pub iir_coeffs_rev: u8,
}

fn one_u8() -> u8 {
    1
}

fn default_true() -> bool {
    true
}

impl Design {
    /// 当前 IIR 系数生成规则的版本号（写入/重算后落盘的值）。
    pub const CURRENT_IIR_COEFFS_REV: u8 = 2;

    /// 是否有任何分频（hpf 或 lpf 非 0）。
    pub fn is_active(&self) -> bool {
        self.hpf_hz > 0.0 || self.lpf_hz > 0.0
    }
}

/// 一个输出通道（DAC）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    /// 通道 id（motu:<index>）。
    pub id: String,
    /// 输出源 id。
    pub sink_id: String,
    /// DAC 下标。
    pub index: u16,
    /// 角色（L / C / SW-A / 自定义；可以为 null）。
    #[serde(default)]
    pub role: Option<String>,
    /// 显示名。
    #[serde(default)]
    pub name: String,
    /// 热参数。
    #[serde(default)]
    pub hot: Hot,
    /// 结构参数（None = 未配置分频）。
    #[serde(default)]
    pub design: Option<Design>,
}

impl Channel {
    /// 构造一条默认通道。
    pub fn new(index: u16, sink_id: &str) -> Self {
        Self {
            id: format!("{sink_id}:{index}"),
            sink_id: sink_id.to_string(),
            index,
            role: None,
            name: String::new(),
            hot: Hot::default(),
            design: None,
        }
    }
}

/// 一个内容声道（输入侧）。
///
/// # 身份 = (stream_key, channel_in_stream)，不是槽位
///
/// 槽位只是**运行期摆放**（由当前流表的 map 决定；某条流变宽/变窄/被删，后面的槽位会整体
/// 平移）。身份必须跟着流走，否则用户改了前面流的通道数之后，后面流的接线会**静默落到别的
/// 信号上**（界面看着正常、声音接错），这是本模块最贵的一类 bug（T318b）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentChannel {
    /// 稳定 id：s:<stream_key>/<channel_in_stream>（例 s:239.69.69.1:5004/2）。
    ///
    /// - stream_key 是流的稳定标识（group:port；运行期合成输入总线的 id 是 bus），
    ///   **既不用数组下标、也不用槽位**（两者都会随配置漂移）；
    /// - 旧模型里的 c<槽位> 由 [`migrate_content_ids`] 一次性迁移；解析不到（槽位已空）的
    ///   保留原 id 并标 orphaned，绝不改指到别的通道。
    pub id: String,
    /// 显示名（可读标签，不参与身份）。
    #[serde(default)]
    pub label: String,
    /// 所属 AES67 流 id（流表里的稳定标识；编译/指纹用）。
    pub stream_id: String,
    /// 流内通道下标（RTP 声道号）。
    pub channel_in_stream: u16,
    /// 是否已成为「孤儿」：当前 AES67 配置里已没有这个槽位，但仍有矩阵 cell 在引用它。
    ///
    /// 不静默删除被引用的声道：删了等于偷偷改用户的矩阵语义。
    /// 用户把引用它的 cell 全部清掉后，下一次派生才会回收。
    #[serde(default)]
    pub orphaned: bool,
}

/// AES67 流（运行期真实流表的投影；fingerprint 用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    /// 稳定 id（settings 的 name，缺省 aes67-<group>）。
    pub id: String,
    /// 组播组 / 单播地址。
    pub group: String,
    /// RTP 端口。
    pub port: u16,
    /// RTP payload type。
    pub payload_type: u8,
    /// RTP 声道数。
    pub channels: u16,
    /// RTP 声道 -> 输入总线槽位。
    pub map: Vec<u16>,
}

/// 路由格子滤波的种类（前端契约：`low_cut` = 低切/高通，`high_cut` = 高切/低通）。
///
/// 与 [`CellFilter::filter_type`]/[`CellFilter::mode`] 一起构成 `cells[].filter` 的全部
/// 设计参数；编译时设计成系数（`khaen_core::plan::FoldFilter`），**方案里只存系数**。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellFilterKind {
    /// 低切：切掉低频（高通）。
    LowCut,
    /// 高切：切掉高频（低通）。
    HighCut,
}

impl CellFilterKind {
    /// 全部合法种类（顺序固定）。
    pub const ALL: [Self; 2] = [Self::LowCut, Self::HighCut];

    /// 稳定字符串（API / model.json 的 `kind`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LowCut => "low_cut",
            Self::HighCut => "high_cut",
        }
    }

    /// 是否高通（低切 = 保留高频，编译时 highpass = true）。
    pub fn is_highpass(self) -> bool {
        matches!(self, Self::LowCut)
    }

    /// 从字符串解析（只接受契约里的两个值，大小写不敏感、去空白）；未知返回 None。
    pub fn parse(text: &str) -> Option<Self> {
        let normalized = text.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == normalized)
    }
}

/// 一条路由格子上的可选滤波器（设计参数，存 model.json；编译时才设计成系数）。
///
/// 契约（2026-12-11）：`filter: null` 或字段缺失 = 无滤波；`taps` 只对 `mode = fir`
/// 有意义（IIR 忽略）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellFilter {
    /// 低切 / 高切。
    pub kind: CellFilterKind,
    /// 设计截止频率（Hz；必须 > 0 且 < 采样率/2）。
    pub hz: f64,
    /// 滤波器族/阶（IIR 只允许 LR2/LR4/BW2/BW4；FIR 是幅频原型标签）。
    pub filter_type: FilterType,
    /// IIR（biquad 级联）或 FIR（抽头）。
    pub mode: CrossoverMode,
    /// FIR 抽头数（None = 编译默认 1024；IIR 忽略）。
    #[serde(default)]
    pub taps: Option<u32>,
}

impl CellFilter {
    /// JSON 形状（GET/PUT 回执里的 `cells[].filter`；无滤波由调用方给 `null`）。
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "hz": self.hz,
            "filter_type": self.filter_type.as_str(),
            "mode": self.mode.as_str(),
            "taps": self.taps,
        })
    }
}

/// 一条路由格子（内容声道 -> 输出通道）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cell {
    /// 内容声道 id（cN）。
    pub in_channel: String,
    /// 输出通道 id（motu:N）。
    pub out_channel: String,
    /// 增益（dB，-60..0）。
    pub gain_db: f64,
    /// 是否连接（唯一断开语义）。
    #[serde(default = "default_true")]
    pub connected: bool,
    /// 最后一次 connected:true 的增益（断开时保留，重连原样恢复）。
    #[serde(default)]
    pub last_connected_gain_db: Option<f64>,
    /// 连接建立时的配置版本。
    #[serde(default)]
    pub connected_at_version: Option<u64>,
    /// 该格子的可选滤波器（None = 无滤波；老 model.json 缺字段读成 None）。
    #[serde(default)]
    pub filter: Option<CellFilter>,
}

impl Cell {
    /// 读回时展示的增益：断开时用最后连接值（§3.3 定稿）。
    pub fn display_gain_db(&self) -> f64 {
        if self.connected {
            self.gain_db
        } else {
            self.last_connected_gain_db.unwrap_or(self.gain_db)
        }
    }
}

/// 低音分配关系（from_role -> to_sub）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BassRelation {
    /// 源角色。
    pub from_role: String,
    /// 目标炮角色。
    pub to_sub: String,
    /// 是否启用。
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// 按角色的分频设计（没有对应通道时暂存；GET 时合并到 crossovers）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleCrossover {
    /// 角色名。
    pub role: String,
    /// 低切（Hz；0 = 关）。
    pub hpf_hz: f64,
    /// 低切类型。
    pub hpf_type: FilterType,
    /// 低通（Hz；0 = 关）。
    pub lpf_hz: f64,
    /// 低通类型。
    pub lpf_type: FilterType,
    /// FIR 抽头。
    #[serde(default)]
    pub taps: Option<u32>,
    /// 实现模式。
    #[serde(default)]
    pub mode: CrossoverMode,
    /// 参数来源。
    #[serde(default)]
    pub source: Source,
}

/// 低音分配。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Bass {
    /// 分配关系。
    #[serde(default)]
    pub relations: Vec<BassRelation>,
    /// 没有对应通道的角色级分频。
    #[serde(default)]
    pub crossovers: Vec<RoleCrossover>,
}

/// 流表指纹里的一路流。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamFingerprint {
    /// 稳定 id。
    pub id: String,
    /// 组播组。
    pub group: String,
    /// 端口。
    pub port: u16,
    /// payload type。
    pub payload_type: u8,
    /// 声道数。
    pub channels: u16,
    /// 总线槽位映射。
    pub map: Vec<u16>,
}

/// 编译前置指纹（流表/顺序 + 输入宽度 + 格式）。不一致 -> 409/422，不静默重编。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// 流表（顺序敏感）。
    #[serde(default)]
    pub streams: Vec<StreamFingerprint>,
    /// 输入总线宽度。
    #[serde(default)]
    pub input_channels: u16,
    /// 块长。
    #[serde(default)]
    pub block_frames: u32,
    /// 采样率。
    #[serde(default)]
    pub sample_rate: u32,
    /// 摘要（sha256 十六进制；比较用）。
    #[serde(default)]
    pub digest: String,
}

/// 通道模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// schema。
    #[serde(default = "default_schema")]
    pub schema: String,
    /// 配置版本（commit 成功后 +1）。
    #[serde(default)]
    pub version: u64,
    /// DAC 通道数（= lanes）。
    #[serde(default)]
    pub dac_channels: u16,
    /// 内容声道。
    #[serde(default, rename = "content_channels")]
    pub content: Vec<ContentChannel>,
    /// 内容声道 id 的编码方案（CONTENT_ID_SCHEME_LEGACY / CONTENT_ID_SCHEME_STABLE）。
    ///
    /// 字段缺失按旧方案 slot-v1 读：加载时由 [`migrate_content_ids`] 按当前流表把 c<槽位>
    /// 一次性迁移成稳定 id（幂等；已写 stable-v2 的模型直接跳过）。
    #[serde(default = "default_content_id_scheme")]
    pub content_id_scheme: String,
    /// 输出通道。
    #[serde(default)]
    pub channels: Vec<Channel>,
    /// 路由格子。
    #[serde(default)]
    pub cells: Vec<Cell>,
    /// 低音分配。
    #[serde(default)]
    pub bass: Bass,
    /// 编译前置指纹。
    #[serde(default)]
    pub fingerprint: Option<Fingerprint>,
    /// 最近一次校准时刻（RFC3339；没有就是 null）。
    #[serde(default)]
    pub calibrated_at: Option<String>,
    /// 最近一次修改时刻（RFC3339）。
    #[serde(default)]
    pub updated_at: Option<String>,
    /// 种子来源（seeded / profile / manual）。
    #[serde(default)]
    pub seeded_from: Option<String>,
    /// 软件总音量（dB；D-030：范围 −60…0，上限恒为 0，−60 及以下 = 静音）。
    ///
    /// 加法字段：老 model.json 没有它 → `None`（= 0 dB，不改电平）。这是**daemon 侧的用户设置**，
    /// 只在重启/引擎重启后用于把值重新下发给输出级；**不参与方案编译**（不改 graph_id / config_version）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_volume_db: Option<f32>,
    /// 用户期望的静音开关（T42；Some(false) = 用户明确要“不静音”，Some(true) = 要静音，
    /// None = 用户从没表过态）。
    ///
    /// 加法字段：老 model.json 没有它 → None（= 没有用户意图，重启后保持 rt-host 的 fail-closed
    /// 启动静音，**不**自动解除）。它只记**用户意图**，不记“引擎因保护/设备缺失自动静音”的结果
    /// ——两者语义不同（见 crate::mute_restore）；不参与方案编译（不改 graph_id / config_version）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_mute: Option<bool>,
    /// 用户可配置总延迟预算（ms；整条链路全部数字处理延迟合计，不含声传播）。
    ///
    /// 加法字段：老 model.json 没有它 → None（沿用 host 默认上限，旧编译字节不变）；
    /// Some 时由编译/准入与求解按用户预算收紧或重优化，不得静默截断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_latency_budget_ms: Option<f64>,
}

fn default_schema() -> String {
    MODEL_SCHEMA.to_string()
}

/// 缺 content_id_scheme 的老 model.json 一律按旧方案读（= 需要迁移）。
fn default_content_id_scheme() -> String {
    CONTENT_ID_SCHEME_LEGACY.to_string()
}

impl Default for Model {
    fn default() -> Self {
        Self::empty(0)
    }
}

impl Model {
    /// 空模型（指定 DAC 数；通道自动补齐 motu:0..N-1）。
    pub fn empty(dac_channels: u16) -> Self {
        let mut model = Self {
            schema: MODEL_SCHEMA.to_string(),
            version: 0,
            dac_channels,
            content: Vec::new(),
            // 新建的模型一开始就是稳定方案：派生出来的 id 天生是 s:...。
            content_id_scheme: CONTENT_ID_SCHEME_STABLE.to_string(),
            channels: Vec::new(),
            cells: Vec::new(),
            bass: Bass::default(),
            fingerprint: None,
            calibrated_at: None,
            updated_at: None,
            seeded_from: None,
            master_volume_db: None,
            desired_mute: None,
            total_latency_budget_ms: None,
        };
        model.ensure_channels();
        model
    }

    /// 补齐/清理输出通道（0..dac_channels，id 与 sink 固定）。
    pub fn ensure_channels(&mut self) {
        self.channels.sort_by_key(|channel| channel.index);
        let mut rebuilt: Vec<Channel> = Vec::with_capacity(usize::from(self.dac_channels));
        for index in 0..self.dac_channels {
            let mut channel = self
                .channels
                .iter()
                .find(|channel| channel.index == index)
                .cloned()
                .unwrap_or_else(|| Channel::new(index, DEFAULT_SINK_ID));
            if channel.id.is_empty() {
                channel.id = format!("{DEFAULT_SINK_ID}:{index}");
            }
            channel.sink_id = DEFAULT_SINK_ID.to_string();
            rebuilt.push(channel);
        }
        self.channels = rebuilt;
    }

    /// 按 id 找输出通道。
    pub fn channel(&self, id: &str) -> Option<&Channel> {
        self.channels.iter().find(|channel| channel.id == id)
    }

    /// 按 index 找输出通道。
    pub fn channel_at(&self, index: u16) -> Option<&Channel> {
        self.channels.iter().find(|channel| channel.index == index)
    }

    /// 角色 -> 通道列表。
    pub fn channels_with_role(&self, role: &str) -> Vec<&Channel> {
        self.channels
            .iter()
            .filter(|channel| channel.role.as_deref() == Some(role))
            .collect()
    }

    /// 写入前把模型整理成规范形态（通道补齐、极性编码、内容声道 id 规范化）。
    pub fn normalize(&mut self) {
        self.ensure_channels();
        // 极性统一 ±1（旧文件里的 0 表示正相，这里升级；越界值一律按正相）。
        for channel in &mut self.channels {
            channel.hot.polarity = if channel.hot.polarity < 0 { -1 } else { 1 };
            channel.hot.polarity_crossover = if channel.hot.polarity_crossover < 0 {
                -1
            } else {
                1
            };
        }
        // 内容声道 id 是**稳定身份**（s:<stream_key>/<ch>）：不按位置、不按槽位重排。
        // 迁移需要当前流表，normalize 不猜：这里只把已经是稳定形态的 id 规范化，旧 id（c<N>）
        // 原样留给 ensure_structure / merge_content_from_runtime 用流表迁移。
        let mut legacy_live = false;
        for content in &mut self.content {
            let parsed =
                parse_content_id(&content.id).map(|(key, channel)| (key.to_string(), channel));
            match parsed {
                Some((key, channel_in_stream)) => {
                    content.id = content_id(&key, channel_in_stream);
                    // id 是身份：流内通道号与 id 不一致时以 id 为准（旧数据/手改数据的规范化）。
                    content.channel_in_stream = channel_in_stream;
                }
                None => {
                    // 旧 id：**孤儿**的那些是迁移已经放弃的（保留原 id = 保留用户接线），
                    // 不再反复重试（重试会偷偷改指通道）；没标孤儿的说明迁移还没跑过。
                    legacy_live |= !content.orphaned;
                }
            }
            if content.label.is_empty() {
                content.label = format!("{}/{}", content.stream_id, content.channel_in_stream);
            }
        }
        // 格子指向的同样是内容声道 id：id 被规范化（旧冒号形态 -> 斜杠）时格子必须跟着改，
        // 否则下面「去掉指向不存在内容声道的格子」会把用户的接线当成垃圾丢掉。
        for cell in &mut self.cells {
            let canonical =
                parse_content_id(&cell.in_channel).map(|(key, channel)| content_id(key, channel));
            if let Some(canonical) = canonical {
                cell.in_channel = canonical;
            }
        }
        // 方案字段必须如实描述**文件里真正写着的 id**：只要还有“没迁移过的”旧 id 就记回
        // slot-v1（下次加载再迁一次，迁移本身幂等），绝不把旧 id 冒充成已迁移。
        self.content_id_scheme = if legacy_live {
            CONTENT_ID_SCHEME_LEGACY.to_string()
        } else {
            CONTENT_ID_SCHEME_STABLE.to_string()
        };
        // 去掉指向不存在通道/内容声道的格子（防御；正常不会产生）。
        let content_ids: Vec<String> = self
            .content
            .iter()
            .map(|content| content.id.clone())
            .collect();
        let channel_ids: Vec<String> = self
            .channels
            .iter()
            .map(|channel| channel.id.clone())
            .collect();
        self.cells.retain(|cell| {
            content_ids.contains(&cell.in_channel) && channel_ids.contains(&cell.out_channel)
        });
        self.cells.sort_by(|left, right| {
            (left.in_channel.as_str(), left.out_channel.as_str())
                .cmp(&(right.in_channel.as_str(), right.out_channel.as_str()))
        });
        self.cells.dedup_by(|left, right| {
            left.in_channel == right.in_channel && left.out_channel == right.out_channel
        });
    }

    /// 当前单元格子的规范键。
    pub fn cell_key(cell: &Cell) -> (String, String) {
        (cell.in_channel.clone(), cell.out_channel.clone())
    }
}
// ---------------------------------------------------------------------------
// 错误 envelope（API-SPEC §1：{error:{code,message,field,details}}）
// ---------------------------------------------------------------------------

/// 新契约端点的统一错误（错误码表见 API-SPEC §1）。
#[derive(Debug, Clone)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    field: Option<String>,
    details: Value,
}

impl ApiError {
    /// 构造（无 field / 无 details）。
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            field: None,
            details: Value::Null,
        }
    }

    /// 追加字段路径（§1 的 error.field）。
    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    /// 追加结构化 details。
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    /// 422 invalid_range（数值/范围/关系不合法）。
    pub fn invalid_range(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_range", message).with_field(field)
    }

    /// 422 invalid_crossover（低切/低通关系非法）。
    pub fn invalid_crossover(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_crossover",
            message,
        )
        .with_field(field)
    }

    /// 422 role_conflict（同一角色分配给多个通道）。
    pub fn role_conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "role_conflict", message)
    }

    /// 409 version_conflict（乐观锁）。
    pub fn version_conflict(expected: u64, actual: u64) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "version_conflict",
            format!("expected_version {expected} does not match the current config_version {actual}; reload and retry"),
        )
        .with_details(json!({ "expected_version": expected, "config_version": actual }))
    }

    /// 404 not_found。
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// 409 conflict_busy（校准任务在跑）。
    pub fn conflict_busy(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict_busy", message)
    }

    /// 409 format_changing（采样率/块长正在切换，重试即可；不是重启 rt-host）。
    pub fn format_changing(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "format_changing", message)
    }

    /// 500 apply_failed（块边界写入失败，已回滚）。
    pub fn apply_failed(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "apply_failed", message)
    }

    /// 503 device_offline（rt-host/设备不可达）。
    pub fn device_offline(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "device_offline", message)
    }

    /// 500 internal_error。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
    }

    /// 稳定错误码（测试断言用）。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 字段路径（测试断言用；没有就是 None）。
    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// 人读说明（测试断言用；顺便让“不编造通道”这类文案可被测试钉住）。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// HTTP 状态（测试断言用）。
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "ok": false,
            "error": {
                "code": self.code,
                "message": self.message,
                "field": self.field,
                "details": self.details,
            }
        });
        (self.status, Json(body)).into_response()
    }
}

/// 拒绝未知顶层字段（契约漂移的防线）。
///
/// 今天最贵的坑不是某个值错了，而是**契约样例多写了一个字段、服务端静默忽略**：
/// 客户端以为在打补丁，服务端在整表覆盖，两边都不报错。所以允许集合之外的 key 一律 422，
/// field 指向那个 key，message 列出允许集合——宁可拒绝，也不要静默接受。
///
/// 语义等价于 serde 的 `deny_unknown_fields`，但这两个端点是**手写 Value 解析**（不是 serde
/// 结构体）：为了这条去改解析方式会把现有的错误体与 field 路径全换掉，风险远大于收益，
/// 所以在手写入口做白名单。检查**放在解析最前面**，保证“字段名拼错”永远先被报出来。
///
/// 取舍（代码注释层面记着，不写进接口文档）：**以后给写接口加字段是破坏性变更**——老客户端
/// 带新字段会被 422。这是有意的：宁可 422，也不要“拼错了却成功”。
/// 读接口相反，保持宽松：GET 响应多出字段不校验、不报错（加字段不是破坏性变更）。
pub fn reject_unknown_fields(
    object: &Map<String, Value>,
    allowed: &[&str],
    endpoint: &str,
    hint: &str,
) -> Result<(), ApiError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::invalid_range(
                key.clone(),
                format!(
                    "unknown field {key:?}: {endpoint} accepts only {{{}}} and {hint}",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 写路径：编译 -> 下发（prepare/commit）-> 版本 +1
// ---------------------------------------------------------------------------

/// 模型从未配置过输出通道时的**结构**初始化：按运行期 DAC 数建 motu:0..N-1 骨架，
/// 并把 `content` 与**当前** AES67 流表对齐（[merge_content_from_runtime]：按稳定 id 合并、
/// 新增缺失通道、被 cell 引用的孤儿保留）。
///
/// 这不是路由兜底，也不违反“空 cells 就是静音”：cells 仍然为空（静音），只是让通道 id
/// 与 attr 有地方可写、GET 能列出真实 DAC 数与真实内容声道。已经配过通道
/// （dac_channels > 0 / channels 非空）的模型**不会被改通道**，但**内容声道每次都与当前
/// 流表对齐**：加/删 AES67 流之后，写路径一次点击就把矩阵的输入通道补齐/回收。
///
/// 运行期快照拿不到（rt-host 还没起来 / 探测失败）时**什么都不补**：宁可留空 + reasons，
/// 也不编造通道。本函数只改内存、不落盘（GET 是只读路径）；写路径补完之后随整份模型落盘。
pub fn ensure_structure(state: &DaemonState, model: &mut Model) {
    // 内容声道**每次都跟当前 AES67 配置对齐**，不再只在空表时补一次：
    // 以前加流之后矩阵里不会出现新通道，用户没法接（现场 2026-12-11）。
    // 合并规则见 [`merge_content_from_runtime`]：按稳定 id 合并，被引用的孤儿保留不删。
    let (runtime, _) = probe_runtime(state);
    let Some(runtime) = runtime else { return };
    ensure_structure_with(model, runtime.dac_channels);
    merge_content_from_runtime(model, &runtime);
}

/// 同上，但 DAC 数由调用方给（已经取过一次运行期快照的路径用它，避免重复探测）。
pub fn ensure_structure_with(model: &mut Model, dac_channels: u16) {
    if !model.channels.is_empty() || model.dac_channels > 0 || dac_channels == 0 {
        return;
    }
    model.dac_channels = dac_channels;
    model.ensure_channels();
}

/// 用运行期快照**填**内容声道（只补空表；不落盘、不补任何连接）。
///
/// 返回是否真的补上了。流表为空、或折算不出落在输入总线宽度内的槽位时保持空表：
/// 调用方据此写 reasons —— 内容声道不是猜出来的，宁可空也不编造。
///
/// **只在“模型里一条内容声道都没有”时用**（启动种子的填充分支）：模型已经有内容声道时
/// 必须走 [`merge_content_from_runtime`]（按稳定 id 合并、新增缺失通道、保留被引用的孤儿）。
/// 启动下发（`startup_apply`）与校准 apply（[apply_calibration_artifact]）都已改走那条路：
/// 0.2.4 现场「加了 AES67 流之后矩阵里不出现它的通道」就是本函数只补空表造成的。
pub fn fill_content_from_runtime(model: &mut Model, runtime: &Runtime) -> bool {
    migrate_content_ids(model, runtime);
    if !model.content.is_empty() {
        return false;
    }
    let content = content_from_streams(&runtime.streams, runtime.input_channels);
    if content.is_empty() {
        return false;
    }
    model.content = content;
    true
}

/// 一次成功落地后的结果（PUT 响应要用的字段）。
#[derive(Debug, Clone)]
pub struct Applied {
    /// 已生效并落盘的模型（version 已 +1）。
    pub model: Model,
    /// 方案 graph_id。
    pub graph_id: String,
    /// 控制面回执的**运行图版本**（控制面自己的递增计数，不等于 model.json 的 config_version）。
    /// 只有块边界实际换图后，status.actual_version 才应等于它；回执缺失则 None，不编造。
    pub runtime_version: Option<u64>,
    /// 块边界说明（取 commit 回执的 applied_block，拿不到给稳定字符串）。
    pub apply_at: Value,
    /// 延迟派生对象（与 GET 同口径，采样率取同一份运行期快照）。
    pub latency: Value,
    /// 本次编译对校准产物的取舍与追溯（用了哪次校准 session_id / 指纹，或为什么没用 + 原因）。
    ///
    /// 写接口把它原样放进响应（加法字段）；apply 校准的回执也用它（再补延迟写入与产物安装信息）。
    /// plan 文件（ABI v3）没有放元数据的段，所以追溯信息只能走回执这一侧。
    pub calibration: Value,
}

/// 把候选模型编译成方案并在块边界落地，成功后 config_version +1。
///
/// 顺序（失败不留半截状态）：
/// 1. 读校准产物并做模态 EQ 取舍（读不到 = 没有模态 EQ，不报错、不编数据）；
/// 2. 编译（纯校验 + 生成字节，不改变任何状态）；
/// 3. 内容寻址落盘 + prepare（草稿，不改变正在跑的音频）；
/// 4. 写 model.json（版本不变）；
/// 5. commit（块边界换图）；
/// 6. 成功 -> 版本 +1 再写一次；失败 -> 把 model.json 恢复成提交前的模型。
///
/// 任何一步失败都返回结构化 ApiError，绝不假装成功。
pub fn apply_model(state: &DaemonState, candidate: Model) -> Result<Applied, ApiError> {
    apply_model_inner(state, candidate, None)
}

/// 启动下发专用（T303）：只有 model 的 `config_version` 仍是 `expected_version` 时才落地。
///
/// 启动下发在后台线程里跑，可能与用户写请求并发：候选模型是启动瞬间从磁盘读的快照，
/// 如果用户在这期间提交了新的编辑（版本已经变了），直接落盘就会把用户刚提交的模型盖掉。
/// 所以编译前先比对版本，不一致直接返回 409 `version_conflict`，由启动路径记进
/// `/api/status.startup_apply.reason`：不覆盖用户编辑，也不假装成功。
///
/// 边界：检查与落盘之间仍有毫秒级窗口（写路径本身也是“读快照 -> 编译 -> 落盘”，
/// 没有全局事务）；启动下发另有“写事务在途就跳过”的守卫降低命中概率。
pub fn apply_model_if_version(
    state: &DaemonState,
    candidate: Model,
    expected_version: u64,
) -> Result<Applied, ApiError> {
    apply_model_inner(state, candidate, Some(expected_version))
}

/// [`apply_model`] 的公共实现：`expected_version` 为 `Some` 时做版本 CAS（启动下发）。
fn apply_model_inner(
    state: &DaemonState,
    candidate: Model,
    expected_version: Option<u64>,
) -> Result<Applied, ApiError> {
    // 任何一次落盘都会用**当前**系数规则重编整份方案，所以带设计的通道一律升到当前 rev
    // （老 model.json 里缺失的字段按 1 读，第一次写入后变 2）。
    let mut candidate = candidate;
    for channel in &mut candidate.channels {
        if let Some(design) = &mut channel.design {
            design.iir_coeffs_rev = Design::CURRENT_IIR_COEFFS_REV;
        }
    }
    let runtime = require_runtime(state)?;
    let mut config = runtime.compile_config();
    config.total_latency_budget_ms = candidate.total_latency_budget_ms;
    // 编译时读校准产物：读不到/读不懂 -> 模态 EQ 关闭 + notes 里写原因（不报错、不编数据）。
    // 指纹/采样率不符 -> 同样关闭（不静默套旧 EQ）；产物自相矛盾 -> 编译报错（fail-closed）。
    let store = calibration::CalibrationStore::new(state.state_dir());
    config.calibration = Some(calibration::resolve_for_compile(
        &store,
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    ));
    config.post_fir = calibration::resolve_post_fir_for_compile(
        &store,
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    );
    apply_candidate(state, candidate, &config, None, expected_version)
}

/// 校准产物原子 apply：延迟写入 + 产物落盘是**一次动作**。
///
/// 顺序（任一失败整体回退，不留半截）：
/// 1. 解析 + 校验产物（schema/指纹前缀/band 系数）；坏产物 422，不动任何状态；
/// 2. 在内存里准备两份写入：候选 model（延迟写入）与产物字节（暂存临时文件）；
/// 3. 编译（模态 EQ 用**这一份**产物做取舍；自相矛盾/超限 -> 422，什么都不写）；
/// 4. prepare；
/// 5. 写 model.json（版本不变）；
/// 6. commit；
/// 7. 成功 -> 版本 +1 落盘，再把暂存的产物 rename 到正式路径
///    （<state_dir>/calibration/apply-plan.json）；产物安装失败 -> model.json 退回提交前
///    （旧产物原样保留，与新回退的 model 描述同一套配置）。
///
/// “commit 成功后才真正落盘产物”是这里的关键：临时文件在编译前就写好（失败即删），
/// 正式路径只有块边界换图成功之后才会出现新内容；任一失败都不会留下半截。
pub fn apply_calibration_artifact(state: &DaemonState, bytes: &[u8]) -> Result<Applied, ApiError> {
    let artifact = calibration::CalibrationArtifact::parse(bytes).map_err(|problem| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_calibration",
            format!(
                "the calibration artifact is unusable ({}: {}); nothing was written",
                problem.kind, problem.message
            ),
        )
    })?;
    let runtime = require_runtime(state)?;
    let snapshot = state.model().snapshot();
    let mut candidate = snapshot.model.clone();
    ensure_structure_with(&mut candidate, runtime.dac_channels);
    // 与写路径同一条规则：按稳定 id 合并当前 AES67 流表（新增缺失通道、保留被引用的孤儿）。
    // 只补空表会让“模型里已有旧声道”的现场永远看不到新流的通道（见 fill_content_from_runtime）。
    merge_content_from_runtime(&mut candidate, &runtime);
    let delay_plan = calibration::plan_delay_writes(&candidate, &artifact).map_err(|problem| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_calibration",
            format!(
                "the calibration artifact cannot be applied ({}: {}); nothing was written",
                problem.kind, problem.message
            ),
        )
        .with_field("delay.channels")
    })?;
    calibration::apply_delay_plan(&mut candidate, &delay_plan);
    candidate.normalize();
    // 模态 EQ 用**这一份**产物做取舍（它还没落盘；判据与编译时读盘完全相同）。
    let store = calibration::CalibrationStore::new(state.state_dir());
    let artifact_path = store.path();
    let artifact_sha256 = khaen_host::sha256_hex(bytes);
    let outcome = calibration::resolve_artifact(
        &artifact,
        Some(artifact_path.as_path()),
        Some(artifact_sha256.clone()),
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    );
    let mut config = runtime.compile_config();
    config.calibration = Some(outcome);
    config.total_latency_budget_ms = candidate.total_latency_budget_ms;
    config.post_fir = calibration::resolve_post_fir_artifact(
        &artifact,
        &candidate,
        runtime.dac_channels,
        Some(runtime.sample_rate),
    );
    // 先暂存产物（commit 成功后才安装；失败时 Drop 删临时文件，正式路径不变）。
    let mut pending = store.stage(bytes).map_err(|error| {
        ApiError::internal(format!(
            "cannot stage the calibration artifact (nothing was applied): {error}"
        ))
    })?;
    let applied = apply_candidate(state, candidate, &config, Some(&mut pending), None)?;
    // 回执：把“这次用了哪次校准/指纹、写了哪些延迟、产物落在哪”一次给出。
    let mut calibration = applied.calibration.clone();
    if let Some(object) = calibration.as_object_mut() {
        object.insert(
            "artifact_install".to_string(),
            json!({
                "path": pending.path().display().to_string(),
                "sha256": artifact_sha256,
                "persisted": true,
            }),
        );
        object.insert("delay_writes".to_string(), delay_plan.to_json());
    }
    let mut applied = applied;
    applied.calibration = calibration;
    Ok(applied)
}

/// 探运行期格式；拿不到就是 503 device_offline（与既有写路径同一份语义）。
fn require_runtime(state: &DaemonState) -> Result<Runtime, ApiError> {
    let (runtime, probe_reasons) = probe_runtime(state);
    match runtime {
        Some(runtime) => Ok(runtime),
        None => {
            let detail = probe_reasons
                .get("runtime")
                .cloned()
                .unwrap_or_else(|| "runtime format is unknown".to_string());
            Err(ApiError::device_offline(format!(
                "the runtime format (block_frames/sample_rate/channels) is unknown, so the model cannot be compiled: {detail}"
            )))
        }
    }
}

/// 候选模型 -> 编译 -> prepare -> 落盘 -> commit 的公共事务。
///
/// pending 是校准 apply 的暂存产物：commit 成功后才会在正式路径出现；安装失败时把
/// model.json（磁盘 + 内存）退回提交前，不留下“model 新、产物旧”的半截状态。
fn apply_candidate(
    state: &DaemonState,
    candidate: Model,
    config: &CompileConfig,
    pending: Option<&mut calibration::PendingArtifact>,
    expected_version: Option<u64>,
) -> Result<Applied, ApiError> {
    // 在途标记：启动下发据此判断“用户编辑正在进行中”（有就跳过，绝不抢跑）。
    let _write_in_flight = state.model().begin_write();
    // 启动下发的版本 CAS：候选模型是启动瞬间的快照，用户在这期间提交过编辑就不能落盘。
    if let Some(expected) = expected_version {
        let actual = state.model().snapshot().version();
        if actual != expected {
            return Err(ApiError::version_conflict(expected, actual));
        }
    }
    let compiled = compile(&candidate, config).map_err(compile_error)?;
    let previous = state.model().snapshot().model;
    let now = crate::status::rfc3339_utc(std::time::SystemTime::now());
    let (record, _fresh) = state
        .plans()
        .store_upload(&compiled.bytes, &now)
        .map_err(|error| ApiError::internal(error.message()))?;
    let Some(plan_path) = record.path.clone() else {
        return Err(ApiError::internal(
            "the compiled plan has no local path: prepare needs a file the control plane can read",
        ));
    };
    let token = prepare_plan(state, &plan_path, &record.sha256)?;

    // 下发前的状态先落盘（版本不变）：这时音频还没换图。
    let mut staged = candidate.clone();
    staged.updated_at = Some(now.clone());
    state
        .model()
        .save(staged.clone())
        .map_err(|error| ApiError::internal(error.message()))?;

    let receipt = match commit_plan(state, &token) {
        Ok(receipt) => receipt,
        Err(error) => {
            // 回滚：磁盘与内存都回到提交前的模型（版本不变）。
            let _ = state.model().save(previous.clone());
            return Err(error);
        }
    };

    let mut applied = staged;
    applied.version = previous.version.saturating_add(1);
    let applied = state
        .model()
        .save(applied)
        .map_err(|error| ApiError::apply_failed(error.message()))?;

    if let Some(pending) = pending {
        if let Err(error) = pending.install() {
            // 块边界已经换图，但“两份写入”里的产物没落成：把 model.json 退回提交前，
            // 旧产物文件保持原样——两份文件仍然描述同一套配置，不掉进半截状态。
            let _ = state.model().save(previous);
            return Err(ApiError::apply_failed(format!(
                "the calibration artifact could not be installed after commit ({error}); model.json was rolled back and the previous artifact was left in place"
            )));
        }
    }

    // 记下“最后一次成功下发的方案”：引擎重启后看门狗（`crate::plan_watch`）据此把同一份方案推回去。
    // 优先用 commit 回执里的 graph_id（引擎确认生效的那份）；回执没带时用方案自身的 graph_id。
    // 放在最后一行：任何一步失败（含校准产物安装失败的回滚）都不会记下一个引擎其实没跑的方案。
    let confirmed = receipt
        .get("graph_id")
        .and_then(Value::as_str)
        .unwrap_or(record.graph_id.as_str());
    state.record_applied_plan(confirmed);

    let apply_at = receipt
        .get("applied_block")
        .or_else(|| receipt.get("block"))
        .cloned()
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| json!("next-block-boundary"));
    let latency = latency_of_model_with_post_fir(
        &applied,
        applied.dac_channels,
        config.sample_rate,
        config.post_fir.as_ref(),
    )
    .to_json();
    Ok(Applied {
        model: applied,
        graph_id: record.graph_id,
        runtime_version: receipt.get("version").and_then(Value::as_u64),
        apply_at,
        latency,
        calibration: config
            .calibration
            .as_ref()
            .map(|calibration| calibration.to_json())
            .unwrap_or(Value::Null),
    })
}

/// 编译错误 -> 422（模型/格式自洽问题，不是服务器故障）。
fn compile_error(error: CompileError) -> ApiError {
    let mut api = ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        error.code,
        error.message.clone(),
    );
    if let Some(field) = &error.field {
        api = api.with_field(field.clone());
    }
    api
}

/// 第一阶段：prepare（草稿；process 目标走进程内控制面，rt-host 走控制 socket）。
fn prepare_plan(
    state: &DaemonState,
    plan_path: &std::path::Path,
    sha256: &str,
) -> Result<String, ApiError> {
    let path = plan_path.to_string_lossy().to_string();
    match state.host_link().target() {
        Target::Process => {
            let body = state
                .control()
                .prepare_json(&path, sha256)
                .map_err(|error| {
                    ApiError::device_offline(format!("prepare rejected: {error:?}"))
                })?;
            token_of(&body)
                .ok_or_else(|| ApiError::internal("prepare answered ok without an engine_token"))
        }
        Target::RtHost => {
            if let Err(reason) = crate::plan_abi::ensure_plan_abi_supported(state, &path) {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    crate::plan_abi::PLAN_ABI_UNSUPPORTED,
                    reason,
                ));
            }
            let reply = state.host_link().call(json!({
                "op": "prepare",
                "plan_path": path,
                "plan_sha256": sha256,
            }));
            match reply {
                Ok(WireReply::Success(body)) => token_of(&body).ok_or_else(|| {
                    ApiError::internal("rt-host prepare answered ok without an engine_token")
                }),
                Ok(WireReply::Failure {
                    code,
                    message,
                    body,
                    ..
                }) => Err(control_failure(&code, &message, &body, "prepare")),
                Err(error) => Err(ApiError::device_offline(format!(
                    "rt-host control socket is unavailable for prepare: {}",
                    error.message
                ))),
            }
        }
    }
}

/// 第二阶段：commit（块边界换图）。
fn commit_plan(state: &DaemonState, token: &str) -> Result<Value, ApiError> {
    match state.host_link().target() {
        Target::Process => state
            .control()
            .commit_json(token)
            .map_err(|error| ApiError::apply_failed(format!("commit rejected: {error:?}"))),
        Target::RtHost => match state
            .host_link()
            .call(json!({ "op": "commit", "engine_token": token }))
        {
            Ok(WireReply::Success(body)) => Ok(body),
            Ok(WireReply::Failure {
                code,
                message,
                body,
                ..
            }) => Err(control_failure(&code, &message, &body, "commit")),
            Err(error) => Err(ApiError::device_offline(format!(
                "rt-host control socket is unavailable for commit: {}",
                error.message
            ))),
        },
    }
}

/// 一次“重下发”的结果（看门狗用）。
#[derive(Debug, Clone)]
pub struct Repushed {
    /// 引擎回执确认的 graph_id（回执没带时用方案自身的 graph_id）。
    pub graph_id: String,
    /// commit 回执原文（调用方据此记方案历史与 channels 镜像）。
    pub receipt: Value,
}

/// 看门狗的“重下发”（T318x）：把**已经编译好**的方案再 prepare + commit 一次。
///
/// 与写路径的区别：不重编译、不写 model.json、不动 `config_version` —— 引擎重启不是配置变更，
/// 配置版本不该因此跳号。方案字节与 sha256 用方案库记录里那一份（内容寻址），引擎得到的是同一个
/// graph_id，所以看门狗下一轮比较立刻收敛，不会互相打架。
///
/// 失败如实返回结构化 ApiError（调用方按退避重试并在 `/api/status.plan_watch` 上报），不假装成功。
///
/// 边界：方案文件必须还在（prepare 是让引擎自己按路径读文件）；状态目录被清过时返回 409
/// `plan_unavailable`，调用方退回“编译当前 model 下发”。
pub fn repush_plan(
    state: &DaemonState,
    record: &crate::plan_store::PlanRecord,
) -> Result<Repushed, ApiError> {
    // T474：看门狗重推走控制面 prepare+commit；必须与合并/回滚的 FLOW_LOCK 串行，否则它可能在
    // HTTP merged apply 的 prepare 与 commit 之间抢走 engine_token 草稿，或与回滚 commit 交错。
    let _flow = crate::calibration::merged_rollback::lock_flow_blocking();
    let Some(path) = record.path.clone() else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "plan_unavailable",
            format!(
                "the daemon has no local plan file for graph_id {}: prepare needs a file the control plane can read",
                record.graph_id
            ),
        ));
    };
    if !path.is_file() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "plan_unavailable",
            format!(
                "the plan file {} for graph_id {} no longer exists (state dir cleaned?): nothing was pushed",
                path.display(),
                record.graph_id
            ),
        ));
    }
    let token = prepare_plan(state, &path, &record.sha256)?;
    let receipt = commit_plan(state, &token)?;
    let graph_id = receipt
        .get("graph_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| record.graph_id.clone());
    // 与 apply_candidate 一致：commit 成功才更新“引擎应该跑的方案”这个基准。
    state.record_applied_plan(&graph_id);
    Ok(Repushed { graph_id, receipt })
}

fn token_of(body: &Value) -> Option<String> {
    body.get("engine_token")
        .or_else(|| body.get("token"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// 控制面业务失败 -> 结构化 ApiError（状态码按既有错误码表映射）。
fn control_failure(code: &str, message: &str, body: &Value, phase: &str) -> ApiError {
    let (status, api_code) = match code {
        "admission_rejected" => (StatusCode::CONFLICT, "admission_rejected"),
        "engine_token_invalid" | "no_draft" => (StatusCode::CONFLICT, "engine_token_invalid"),
        "bad_request" => (StatusCode::BAD_REQUEST, "bad_request"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "apply_failed"),
    };
    ApiError::new(status, api_code, message.to_string()).with_details(json!({
        "phase": phase,
        "control_code": code,
        "control_body": body,
    }))
}

// ---------------------------------------------------------------------------
// 运行期格式 / 流表探测
// ---------------------------------------------------------------------------

/// 运行期真实格式与流表（写路径的编译输入；读路径的 reasons 来源）。
#[derive(Debug, Clone)]
pub struct Runtime {
    /// 块长（帧）。
    pub block_frames: u32,
    /// 采样率。
    pub sample_rate: u32,
    /// 输入总线宽度。
    pub input_channels: u16,
    /// DAC 通道数。
    pub dac_channels: u16,
    /// AES67 流表（顺序即总线顺序）。
    pub streams: Vec<StreamInfo>,
    /// 来源（process-engine / rt-host-channels-status / rt-host-control-status）。
    pub source: &'static str,
    /// rt-host 报的 AES67 接收通道数（拿不到为 None）。
    pub aes67_channels: Option<u16>,
    /// 运行期输入模式（aes67 / alsa_capture；拿不到为 None）。
    pub input_mode: Option<String>,
}

impl Runtime {
    /// 编译配置。
    pub fn compile_config(&self) -> CompileConfig {
        CompileConfig {
            block_frames: self.block_frames,
            sample_rate: self.sample_rate,
            input_channels: self.input_channels,
            dac_channels: self.dac_channels,
            streams: self.streams.clone(),
            // 校准产物由写路径（apply_model / apply_calibration_artifact）单独解析后填入：
            // 探测运行期格式的地方不该顺带读状态目录。
            calibration: None,
            post_fir: None,
            total_latency_budget_ms: None,
        }
    }
}

/// 探一次运行期格式（process 目标用进程内引擎配置；rt-host 目标用 channels_status）。
pub fn probe_runtime(state: &DaemonState) -> (Option<Runtime>, BTreeMap<String, String>) {
    if state.host_link().target() == Target::Process {
        let config = state.engine_config();
        let mut reasons = BTreeMap::new();
        let (streams, streams_reason) = streams_for(state, config.input_channels as u16);
        if let Some(reason) = streams_reason {
            reasons.insert("streams".to_string(), reason);
        }
        let runtime = Runtime {
            block_frames: config.block_frames as u32,
            sample_rate: config.sample_rate,
            input_channels: config.input_channels as u16,
            dac_channels: config.output_channels as u16,
            streams,
            source: "process-engine",
            aes67_channels: None,
            input_mode: Some("aes67".to_string()),
        };
        return (Some(runtime), reasons);
    }
    let Some(document) = channels_status_document(state) else {
        let mut reasons = BTreeMap::new();
        reasons.insert(
            "runtime".to_string(),
            "the rt-host channels status is unavailable (control socket down or older rt-host): the runtime format and AES67 stream list are unknown".to_string(),
        );
        return (None, reasons);
    };
    runtime_from_channels_status(state, &document)
}

/// 由**一份** channels_status 文档构造运行期（格式 + AES67 流表）。
///
/// 已经拿到文档的读路径（GET /api/routing）用它：内容声道的只读推导与 DAC 骨架共用
/// 这一份快照，不再发第二次控制请求（一次响应只用一个来源，来源也只有一个时间点的值）。
/// 拿不到可用的 content_channels/channels/sample_rate/block_frames 时返回 None + 原因，
/// 调用方据此写 reasons（绝不编运行期格式）。
pub fn runtime_from_channels_status(
    state: &DaemonState,
    document: &Value,
) -> (Option<Runtime>, BTreeMap<String, String>) {
    let mut reasons = BTreeMap::new();
    let current = document.get("current");
    let format = document.get("format");
    let input_channels = current
        .and_then(|current| current.get("content_channels"))
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok());
    let dac_channels = current
        .and_then(|current| current.get("channels"))
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok());
    let sample_rate = format
        .and_then(|format| format.get("sample_rate"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let block_frames = format
        .and_then(|format| format.get("block_frames"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let aes67_channels = current
        .and_then(|current| current.get("aes67_channels"))
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok());
    let input_mode = document
        .get("input_mode")
        .and_then(Value::as_str)
        .map(str::to_string);
    match (input_channels, dac_channels, sample_rate, block_frames) {
        (Some(input_channels), Some(dac_channels), Some(sample_rate), Some(block_frames)) => {
            let (streams, streams_reason) =
                streams_for(state, aes67_channels.unwrap_or(input_channels));
            if let Some(reason) = streams_reason {
                reasons.insert("streams".to_string(), reason);
            }
            let runtime = Runtime {
                block_frames,
                sample_rate,
                input_channels,
                dac_channels,
                streams,
                source: "rt-host-channels-status",
                aes67_channels,
                input_mode,
            };
            (Some(runtime), reasons)
        }
        _ => {
            reasons.insert(
                "runtime".to_string(),
                "the rt-host channels status does not report a usable content_channels/channels/sample_rate/block_frames set".to_string(),
            );
            (None, reasons)
        }
    }
}

/// 取一次 channels_status（rt-host 目标；失败返回 None，原因由 caller 统一给）。
fn channels_status_document(state: &DaemonState) -> Option<Value> {
    match state.host_link().call(json!({ "op": "channels_status" })) {
        Ok(WireReply::Success(body)) => Some(body),
        _ => None,
    }
}

/// 当前 AES67 流表（settings 文件）或退回“运行期输入总线”这一条合成流。
fn streams_for(state: &DaemonState, width: u16) -> (Vec<StreamInfo>, Option<String>) {
    let path = state.aes67().settings_path();
    match khaen_host::aes67_settings::InputSettings::from_file(path) {
        Ok(settings) => {
            // 槽位可能是自动分配（map 缺失）：派生/显示都必须用**分配后的全局槽位**，
            // 否则 content channel 会对不上总线。宽度校验归 rt-host，这里不设上限。
            let Ok(maps) = settings.resolve_maps(usize::MAX) else {
                return {
                    let width = width.max(1);
                    let streams = vec![StreamInfo {
                        id: "bus".to_string(),
                        group: "runtime-input-bus".to_string(),
                        port: 0,
                        payload_type: 0,
                        channels: width,
                        map: (0..width).collect(),
                    }];
                    (
                        streams,
                        Some(format!(
                            "the AES67 input settings file {} has an ambiguous slot assignment (mixing auto and explicit map); content channels fall back to the runtime input bus slots",
                            path.display()
                        )),
                    )
                };
            };
            let streams = settings
                .streams
                .iter()
                .zip(maps)
                .map(|(stream, slots)| StreamInfo {
                    id: stream
                        .name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| format!("aes67-{}", stream.group)),
                    group: stream.group.clone(),
                    port: stream.port,
                    payload_type: stream.payload_type,
                    channels: stream.channels as u16,
                    map: slots,
                })
                .collect();
            (streams, None)
        }
        Err(error) => {
            let width = width.max(1);
            let streams = vec![StreamInfo {
                id: "bus".to_string(),
                group: "runtime-input-bus".to_string(),
                port: 0,
                payload_type: 0,
                channels: width,
                map: (0..width).collect(),
            }];
            (
                streams,
                Some(format!(
                    "the AES67 input settings file {} is unreadable ({error}); content channels fall back to the runtime input bus slots (id bus, slots 0..{width})",
                    path.display()
                )),
            )
        }
    }
}

/// 由运行期格式 + 流表生成编译指纹（顺序敏感）。
pub fn fingerprint_of(runtime: &Runtime) -> Fingerprint {
    let streams: Vec<StreamFingerprint> = runtime
        .streams
        .iter()
        .map(|stream| StreamFingerprint {
            id: stream.id.clone(),
            group: stream.group.clone(),
            port: stream.port,
            payload_type: stream.payload_type,
            channels: stream.channels,
            map: stream.map.clone(),
        })
        .collect();
    let mut canonical = String::new();
    canonical.push_str(&format!(
        "in={}|bf={}|sr={}|",
        runtime.input_channels, runtime.block_frames, runtime.sample_rate
    ));
    for stream in &streams {
        canonical.push_str(&format!(
            "{}|{}|{}|{}|{}|{:?};",
            stream.id, stream.group, stream.port, stream.payload_type, stream.channels, stream.map
        ));
    }
    Fingerprint {
        streams,
        input_channels: runtime.input_channels,
        block_frames: runtime.block_frames,
        sample_rate: runtime.sample_rate,
        digest: khaen_host::sha256_hex(canonical.as_bytes()),
    }
}

/// 指纹比较：不一致时返回人读原因（调用方决定 409/422）。
pub fn fingerprint_mismatch(model: &Model, runtime: &Runtime) -> Option<String> {
    let Some(recorded) = &model.fingerprint else {
        return None;
    };
    let live = fingerprint_of(runtime);
    if recorded.digest == live.digest {
        return None;
    }
    Some(format!(
        "the AES67 stream layout or runtime format changed since the content mapping was built (recorded digest {}, live digest {}): recorded streams {:?} / in_channels {} / {} Hz / block {} vs live streams {:?} / in_channels {} / {} Hz / block {}; rebuild the content mapping instead of silently re-mapping",
        recorded.digest,
        live.digest,
        recorded.streams.iter().map(|stream| stream.id.clone()).collect::<Vec<_>>(),
        recorded.input_channels,
        recorded.sample_rate,
        recorded.block_frames,
        live.streams,
        live.input_channels,
        live.sample_rate,
        live.block_frames
    ))
}
// ---------------------------------------------------------------------------
// 种子（model.json 不存在时）
// ---------------------------------------------------------------------------

/// 由运行期格式生成初始模型：通道按 DAC 补齐、内容声道按当前流表展开、**路由表为空**。
///
/// 空表是刻意选择（用户裁决）：新控制面里路由矩阵是唯一真相，不存在隐式推导；
/// 空表编译出来的就是“所有 lane 无输入”（静音），GET 返回空 cells + reasons。
pub fn seed_model(runtime: &Runtime) -> Model {
    let mut model = Model::empty(runtime.dac_channels);
    model.content = content_from_streams(&runtime.streams, runtime.input_channels);
    model.fingerprint = Some(fingerprint_of(runtime));
    model.seeded_from = Some("runtime".to_string());
    model
}

/// 启动种子 / 结构补齐的结果（main 只打印一行；测试直接断言）。
///
/// 为什么单独列结果：启动路径**不允许**为了种子阻塞或失败 —— rt-host 可能还没起来、
/// 状态目录可能不可写。这几种情况都必须如实报出来，而且绝不覆盖读不懂的 model.json。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedOutcome {
    /// model.json 已存在且内容声道齐备：一个字都不改。
    Kept {
        /// 现有内容声道数。
        content: usize,
        /// 现有输出通道数。
        channels: usize,
    },
    /// model.json 已存在但缺内容声道：按运行期补齐并落盘（cells 与版本号不动）。
    Filled {
        /// 补齐后的内容声道数。
        content: usize,
        /// 输出通道数（没动）。
        channels: usize,
    },
    /// model.json 已存在、内容声道齐备，但 id 还是旧方案（`c<槽位>`）：按当前流表迁移成稳定
    /// id 并落盘一次（cells 跟着改写、版本号不动）。
    Migrated {
        /// 迁移后的内容声道数。
        content: usize,
        /// 输出通道数（没动）。
        channels: usize,
        /// 改写成稳定 id 的声道数。
        renamed: usize,
        /// 解析不到槽位、保留原 id 并标孤儿的声道数。
        orphaned: usize,
    },
    /// model.json 不存在：按运行期生成初始模型并落盘（骨架 + 内容声道 + 指纹，cells 恒空）。
    Seeded {
        /// 内容声道数。
        content: usize,
        /// 输出通道数。
        channels: usize,
    },
    /// 运行期快照不可用：不落盘、不阻塞启动（稍后由第一次写路由补齐并落盘）。
    Deferred {
        /// 拿不到运行期的原因。
        reason: String,
    },
    /// 磁盘层面不可用（model.json 读不懂 / 写不进）：如实报告，绝不覆盖。
    Failed {
        /// 失败原因。
        reason: String,
    },
}

impl SeedOutcome {
    /// 启动日志的一行（与 main 其它 `khaen-daemon ...` 行同风格）。
    pub fn line(&self) -> String {
        match self {
            Self::Kept { content, channels } => format!(
                "model seed skipped: model.json already has {content} content channel(s) and {channels} output channel(s); nothing was changed"
            ),
            Self::Filled { content, channels } => format!(
                "model seed filled content channels from the live runtime: content={content} channels={channels} (cells and config_version unchanged)"
            ),
            Self::Migrated {
                content,
                channels,
                renamed,
                orphaned,
            } => format!(
                "model content ids migrated to stable identities: renamed={renamed} orphaned={orphaned} content={content} channels={channels} (cells remapped, config_version unchanged)"
            ),
            Self::Seeded { content, channels } => format!(
                "model seeded from the live runtime: content={content} channels={channels} cells=0 (an empty table means silence; no connection is added)"
            ),
            Self::Deferred { reason } => format!(
                "model seed deferred (the routing matrix is still rebuilt from the runtime on the first write): {reason}"
            ),
            Self::Failed { reason } => format!("model seed failed: {reason}"),
        }
    }
}

/// 启动种子 / 结构补齐：model.json 不存在时按运行期快照生成初始模型，缺内容声道时补齐。
///
/// 幂等；三种情形（全部只补“有哪些输入/输出”，`cells` 一律不动 —— 空表就是静音）：
///
/// 1. 没有 model.json：生成初始模型（DAC 骨架 + 内容声道 + 指纹）并落盘，版本号仍是 0
///    （没有 commit 过），`cells` 为空；
/// 2. 有 model.json 但 `content` 为空（新装现场）：按运行期流表补齐后落盘，
///    channels / cells / 版本号一行都不动；
/// 3. 有 model.json、内容齐备但 id 还是旧方案（`c<槽位>`）：按当前流表迁移成稳定 id 并落盘
///    一次（cells 的 `in_channel` 跟着改写，版本号不动）；
/// 4. 有 model.json 且内容齐备、id 已是稳定方案：什么都不做（绝不覆盖用户模型）。
///
/// 运行期拿不到 -> [`SeedOutcome::Deferred`]：不落盘、不阻塞启动。稍后第一次写路由
/// （PUT /api/routing、通道、低音等写路径）时的 [`ensure_structure`] 会补上内容声道，
/// 并由那次写随整份模型落盘。这是**唯一**允许“延后落盘”的路径：读路径永远不写 model.json
/// （GET /api/routing 只做只读推导 + reasons.inputs）。
pub fn seed_model_at_startup(state: &DaemonState) -> SeedOutcome {
    let snapshot = state.model().snapshot();
    if snapshot.exists {
        if let Some(error) = &snapshot.error {
            // fail-closed：读不懂的文件绝不覆盖（与写路径同一条防线）。
            return SeedOutcome::Failed {
                reason: format!(
                    "{} ({} was left untouched)",
                    error.message(),
                    state.model().path().display()
                ),
            };
        }
        if !snapshot.model.content.is_empty() {
            let content = snapshot.model.content.len();
            let channels = snapshot.model.channels.len();
            // 老 model.json（内容声道 id 还是 `c<槽位>`）：**加载时**按当前流表迁移一次并落盘。
            // 这是唯一会改写 id 的地方；迁移后 content_id_scheme 记成 stable-v2，后续加载直接跳过。
            if snapshot.model.content_id_scheme == CONTENT_ID_SCHEME_LEGACY {
                let Ok(runtime) = seed_runtime(state) else {
                    // 运行期拿不到：不猜槽位（只读路径仍会在内存里迁移给前端看）。
                    return SeedOutcome::Kept { content, channels };
                };
                let mut model = snapshot.model.clone();
                let migration = migrate_content_ids(&mut model, &runtime);
                if migration.renamed > 0 || migration.orphaned > 0 {
                    return match state.model().save(model) {
                        Ok(saved) => SeedOutcome::Migrated {
                            content: saved.content.len(),
                            channels: saved.channels.len(),
                            renamed: migration.renamed,
                            orphaned: migration.orphaned,
                        },
                        Err(error) => SeedOutcome::Failed {
                            reason: error.message(),
                        },
                    };
                }
            }
            return SeedOutcome::Kept { content, channels };
        }
        let runtime = match seed_runtime(state) {
            Ok(runtime) => runtime,
            Err(outcome) => return outcome,
        };
        let mut model = snapshot.model.clone();
        // 文件里连输出通道骨架也没有（半截模型）时同样按运行期补齐：只补结构，不补连接。
        ensure_structure_with(&mut model, runtime.dac_channels);
        if !fill_content_from_runtime(&mut model, &runtime) {
            return SeedOutcome::Deferred {
                reason: "the runtime stream table yields no content channel inside the input bus; nothing was written (no channel is invented)".to_string(),
            };
        }
        if model.fingerprint.is_none() {
            model.fingerprint = Some(fingerprint_of(&runtime));
        }
        if model.seeded_from.is_none() {
            model.seeded_from = Some("runtime".to_string());
        }
        return match state.model().save(model) {
            Ok(saved) => SeedOutcome::Filled {
                content: saved.content.len(),
                channels: saved.channels.len(),
            },
            Err(error) => SeedOutcome::Failed {
                reason: error.message(),
            },
        };
    }
    let runtime = match seed_runtime(state) {
        Ok(runtime) => runtime,
        Err(outcome) => return outcome,
    };
    let seeded = seed_model(&runtime);
    if seeded.channels.is_empty() && seeded.content.is_empty() {
        // 运行期没有任何可记录的结构：不写空文件（写了反而挡住后续种子）。
        return SeedOutcome::Deferred {
            reason:
                "the runtime reports neither output channels nor input streams; nothing was written"
                    .to_string(),
        };
    }
    match state.model().save(seeded) {
        Ok(saved) => SeedOutcome::Seeded {
            content: saved.content.len(),
            channels: saved.channels.len(),
        },
        Err(error) => SeedOutcome::Failed {
            reason: error.message(),
        },
    }
}

/// 种子的运行期来源（拿不到 -> `Deferred`，原因取自探测）。
fn seed_runtime(state: &DaemonState) -> Result<Runtime, SeedOutcome> {
    let (runtime, reasons) = probe_runtime(state);
    match runtime {
        Some(runtime) => Ok(runtime),
        None => Err(SeedOutcome::Deferred {
            reason: reasons.get("runtime").cloned().unwrap_or_else(|| {
                "the runtime format (block_frames/sample_rate/channels) is unknown".to_string()
            }),
        }),
    }
}

/// 流在内容声道 id 里的稳定键（**不用数组下标、也不用槽位**）。
///
/// - 首选 `group:port`：AES67 设置文件保证 `group:port` 端点唯一（多路流可以写同一组槽位，
///   但端点不重复），所以它是流的真实身份；用户改流名（只是 UI 标签）不会动摇接线；
/// - 运行期合成输入总线（AES67 设置不可读时的回退流）用 `bus`。
pub fn stream_key(stream: &StreamInfo) -> String {
    if stream.group == "runtime-input-bus" || stream.id == "bus" {
        return "bus".to_string();
    }
    format!("{}:{}", stream.group, stream.port)
}

/// 内容声道的稳定 id：`s:<stream_key>/<channel_in_stream>`（例 `s:239.69.69.1:5004/2`）。
///
/// 分隔符是 `/`：`stream_key` 自身含 `:`（`group:port`），用 `:` 分隔时**无法从右侧确定
/// 哪一段是端口**（`s:239.69.69.1:5004:2` 的切法只能靠约定，不靠语法）；`/` 从右侧切一次
/// 即可，没有歧义（T318c 裁决：统一成斜杠形式）。
pub fn content_id(stream_key: &str, channel_in_stream: u16) -> String {
    format!("s:{stream_key}/{channel_in_stream}")
}

/// 解析稳定 id（规范形式 `s:<stream_key>/<channel>`）。
///
/// 顺序固定：**先按 `/` 切**（规范形式优先）；切不出来再退回 0.2.3 之前的旧形式
/// `s:<stream_key>:<channel>`（按**最后一个** `:` 切）—— 旧形式只为兼容保留，绝不反向优先。
///
/// # 为什么容错，而不是直接拒绝冒号
///
/// 0.2.4 尚未发布，设备上不存在冒号形态的已部署 model，所以**不写迁移**；但真的**读到**旧形态时
/// 按旧规则解析一次、交给 [`Model::normalize`] 规范成 `/` 就够了：拒绝会让用户的接线变成孤儿。
/// 解析不了（旧 id `c0`、空串、通道号不是数字）返回 None —— 不猜，调用方保留原 id 并标孤儿，
/// **不 panic**。
pub fn parse_content_id(id: &str) -> Option<(&str, u16)> {
    let rest = id.strip_prefix("s:")?;
    if let Some((key, channel)) = rest.rsplit_once('/') {
        if !key.is_empty() {
            if let Ok(channel) = channel.parse::<u16>() {
                return Some((key, channel));
            }
        }
    }
    // 旧形式（`:` 分隔）：仅为兼容保留，规范形式始终优先。
    let (key, channel) = rest.rsplit_once(':')?;
    if key.is_empty() {
        return None;
    }
    let channel = channel.parse::<u16>().ok()?;
    Some((key, channel))
}

/// 旧 id（`c<槽位>`）里的槽位号；不是这个形态返回 None（不猜）。
pub fn legacy_content_slot(id: &str) -> Option<u16> {
    id.strip_prefix('c')
        .and_then(|digits| digits.parse::<u16>().ok())
}

/// 当前流表下每个内容声道的总线槽位（id -> 槽位）。
///
/// 槽位**只用于运行期摆放与展示**（矩阵行顺序、`inputs[].slot`），**不参与 id**：某条流变宽/
/// 变窄/被删，后面的槽位会整体平移，接线仍然指向原来那条流的同一路（T318b）。
/// 解析不出槽位（流已删、通道已砍、旧 id）的声道不在表里 = `slot: null`。
pub fn content_slots(
    content: &[ContentChannel],
    streams: &[StreamInfo],
    input_channels: u16,
) -> BTreeMap<String, u16> {
    let mut slots = BTreeMap::new();
    for channel in content {
        if let Ok(slot) = compile::content_slot(channel, streams, input_channels) {
            slots.insert(channel.id.clone(), slot);
        }
    }
    slots
}

/// 槽位 -> (stream_key, 流 id, 流内通道)：老 daemon 的槽位语义（迁移兜底用）。
fn slot_sources(
    streams: &[StreamInfo],
    input_channels: u16,
) -> BTreeMap<u16, (String, String, u16)> {
    let width = input_width_for_streams(streams, input_channels);
    let mut by_slot: BTreeMap<u16, (String, String, u16)> = BTreeMap::new();
    for stream in streams {
        let key = stream_key(stream);
        for channel in 0..stream.channels {
            let slot = stream
                .map
                .get(usize::from(channel))
                .copied()
                .unwrap_or(channel);
            if slot >= width {
                continue;
            }
            by_slot
                .entry(slot)
                .or_insert_with(|| (key.clone(), stream.id.clone(), channel));
        }
    }
    by_slot
}

/// 内容声道记录的 (流 id, 流内通道) 是否还在当前流表里；在就给 (stream_key, 流 id, 通道)。
fn resolve_content_source(
    streams: &[StreamInfo],
    stream_id: &str,
    channel_in_stream: u16,
) -> Option<(String, String, u16)> {
    let stream = streams.iter().find(|stream| stream.id == stream_id)?;
    if channel_in_stream >= stream.channels {
        return None;
    }
    Some((stream_key(stream), stream.id.clone(), channel_in_stream))
}

/// 按流表把内容声道展开成 `s:<stream_key>/<ch>`（只取落在输入总线宽度内的槽位）。
///
/// **id 只由 (流, 流内通道) 决定，与槽位无关**：槽位是运行期摆放（`map`），会随前面流的通道数
/// 变化整体平移；用它派生 id 会让后面流的接线静默落到别的信号上（界面正常、声音接错）。
/// 承载这些流所需的输入总线宽度：至少 `input_channels`，且不小于「用到过的最大槽位 + 1」。
///
/// 派生与建 plan 都用它，避免「配置里合法的槽位被静默丢弃」这类现场问题。
pub fn input_width_for_streams(streams: &[StreamInfo], input_channels: u16) -> u16 {
    let max_slot = streams
        .iter()
        .flat_map(|stream| stream.map.iter().copied())
        .max();
    match max_slot {
        Some(slot) => input_channels.max(slot.saturating_add(1)),
        None => input_channels,
    }
}

pub fn content_from_streams(streams: &[StreamInfo], input_channels: u16) -> Vec<ContentChannel> {
    let mut by_slot: BTreeMap<u16, ContentChannel> = BTreeMap::new();
    // 宽度只作参考，**不当过滤器**：现场（2026-12-11）输入总线只有 2 格宽，而 8ch 流的
    // map 用到槽位 3..10；若按 `slot >= input_channels` 静默丢弃，矩阵里就只剩 2 条，
    // 用户根本没有格子可接。这里按**实际用到的最大槽位**派生，超宽事实由调用方决定
    // 是否扩宽输入总线（[`input_width_for_streams`]），不在此处无声吞掉。
    let width = input_width_for_streams(streams, input_channels);
    for stream in streams {
        let key = stream_key(stream);
        for channel in 0..stream.channels {
            let slot = stream
                .map
                .get(usize::from(channel))
                .copied()
                .unwrap_or(channel);
            if slot >= width {
                continue;
            }
            // 标签只给人看：有名字用名字，没名字用 group:port（同组多端口也分得清）。
            let label = if stream.group == "runtime-input-bus" {
                format!("input bus {slot}")
            } else if stream.id.starts_with("aes67-") {
                format!("{}:{} ch{}", stream.group, stream.port, channel)
            } else {
                format!("{} ch{}", stream.id, channel)
            };
            by_slot.insert(
                slot,
                ContentChannel {
                    id: content_id(&key, channel),
                    label,
                    stream_id: stream.id.clone(),
                    channel_in_stream: channel,
                    orphaned: false,
                },
            );
        }
    }
    by_slot.into_values().collect()
}

/// 一次派生的结果（给日志/状态/reasons 用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentMerge {
    /// 新增的声道数。
    pub added: usize,
    /// 元数据被更新的声道数。
    pub updated: usize,
    /// 被标成孤儿（仍被 cell 引用，保留）的声道数。
    pub orphaned: usize,
    /// 回收（无引用、配置里也没有）的声道数。
    pub removed: usize,
}

/// 把模型里的内容声道与**当前** AES67 配置对齐（单一来源：运行期流表）。
///
/// 与 [`content_from_streams`] 的区别：这里按**稳定 id** 合并，不是重建。
/// - 仍在用的 (流, 通道)：更新 label / stream_id / channel_in_stream / 清掉 orphaned；
/// - 配置里已没有、但被 cell 引用的：保留原 id 并标 `orphaned`（**绝不改指到别的通道**）；
/// - 配置里已没有、也没人引用的：回收。
///
/// 迁移（[`migrate_content_ids`]）先跑：老模型的 `c<槽位>` 先换成稳定 id，再按 id 对齐，
/// 否则「按 id 合并」会把旧槽位 id 当成一条新声道，用户的接线就断在半路。
pub fn merge_content_from_runtime(model: &mut Model, runtime: &Runtime) -> ContentMerge {
    migrate_content_ids(model, runtime);
    let desired = content_from_streams(&runtime.streams, runtime.input_channels);
    let mut referenced: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for cell in &model.cells {
        referenced.insert(cell.in_channel.as_str());
    }
    let mut outcome = ContentMerge::default();
    let mut kept: Vec<ContentChannel> = Vec::with_capacity(desired.len().max(model.content.len()));
    let mut present: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for wanted in &desired {
        present.insert(wanted.id.clone());
        match model
            .content
            .iter()
            .find(|existing| existing.id == wanted.id)
        {
            Some(existing) => {
                let mut updated = existing.clone();
                if updated.label != wanted.label
                    || updated.stream_id != wanted.stream_id
                    || updated.channel_in_stream != wanted.channel_in_stream
                    || updated.orphaned
                {
                    outcome.updated += 1;
                }
                updated.label = wanted.label.clone();
                updated.stream_id = wanted.stream_id.clone();
                updated.channel_in_stream = wanted.channel_in_stream;
                updated.orphaned = false;
                kept.push(updated);
            }
            None => {
                outcome.added += 1;
                kept.push(wanted.clone());
            }
        }
    }
    for existing in &model.content {
        if present.contains(&existing.id) {
            continue;
        }
        if referenced.contains(existing.id.as_str()) {
            // 有人还在用它：保留 + 标记，不静默改用户的矩阵语义。
            let mut orphan = existing.clone();
            if !orphan.orphaned {
                outcome.orphaned += 1;
            }
            orphan.orphaned = true;
            kept.push(orphan);
        } else {
            outcome.removed += 1;
        }
    }
    // 摆放顺序：先按当前槽位（孤儿没有槽位，排最后），再按稳定 id/流内通道 —— 确定性、可复现。
    let slots = content_slots(&kept, &runtime.streams, runtime.input_channels);
    kept.sort_by_key(|channel| sort_key(channel, &slots));
    if kept != model.content {
        model.content = kept;
    }
    outcome
}

impl ContentMerge {
    /// 有没有任何改动（计数全 0 = 已经对齐）。
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// 一次「内容声道按当前 AES67 配置对齐并落盘」的结果（PUT /api/aes67/input 的回执用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentSync {
    /// 是否真的写了 model.json（false = 无需改动或运行期/磁盘不可用，见 `reason`）。
    pub persisted: bool,
    /// 落盘后的内容声道总数（没落盘时给当前模型里的条数）。
    pub content: usize,
    /// 合并明细（没跑合并时全 0）。
    pub merge: ContentMerge,
    /// 落盘后的配置版本（对齐不是一次 commit：版本号不动）。
    pub version: u64,
    /// 没落盘时的人读原因。
    pub reason: Option<String>,
}

impl ContentSync {
    /// 什么都没做的结果（带原因：不写盘，也不假装写过）。
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// 回执 JSON（加法字段，绝不删既有字段）。
    pub fn to_json(&self) -> Value {
        json!({
            "persisted": self.persisted,
            "total": self.content,
            "added": self.merge.added,
            "updated": self.merge.updated,
            "orphaned": self.merge.orphaned,
            "removed": self.merge.removed,
            "version": self.version,
            "reason": self.reason,
        })
    }
}

/// 把模型里的内容声道与**当前** AES67 配置对齐，并随整份模型落盘（写路径；GET 不调用）。
///
/// # 为什么需要
///
/// PUT /api/aes67/input 只写设置文件（数据面要重启 rt-host 才换流），但**矩阵里的输入通道**
/// 应当立刻按新配置出现：0.2.4 现场（2026-12-12）保存了 2ch + 8ch 两路流之后 inputs 仍然
/// 只有 2 条，用户接不上那 8 条。
///
/// # 为什么**不**走编译 + prepare/commit
///
/// 内容声道只描述“有哪些输入”，改它不改变任何连接（`cells` 一条都不动，空表仍然是静音）：
/// 套用写路径的“编译 -> 落盘 -> prepare -> commit”会白白换一次图，还会因为运行期格式对不上
/// 而失败。这里与启动种子/旧 id 迁移同一口径：**只改结构、版本号不动**。
///
/// # 边界（fail-closed）
///
/// model.json 读不懂、运行期格式/流表拿不到、写盘失败时**不写**并给出原因：宁可让用户
/// 重启后再对齐，也不编造通道；任何情况下都不静默成功。
pub fn sync_content_from_runtime(state: &DaemonState) -> ContentSync {
    let snapshot = state.model().snapshot();
    if let Some(error) = &snapshot.error {
        return ContentSync {
            content: snapshot.model.content.len(),
            version: snapshot.model.version,
            ..ContentSync::skipped(format!(
                "model.json 不可用（{}）：内容声道未对齐、文件也未改动（先修好/删掉它再保存 AES67 设置）",
                error.message()
            ))
        };
    }
    let (runtime, reasons) = probe_runtime(state);
    let Some(runtime) = runtime else {
        let reason = reasons
            .get("runtime")
            .cloned()
            .unwrap_or_else(|| "the runtime format is unknown".to_string());
        return ContentSync {
            content: snapshot.model.content.len(),
            version: snapshot.model.version,
            ..ContentSync::skipped(format!(
                "运行期格式/流表拿不到（{reason}）：内容声道未对齐，也不落盘（不编造通道；运行期恢复后重新保存一次即可）"
            ))
        };
    };
    // 在途标记：启动下发据此跳过，避免它拿启动瞬间的快照盖掉这次对齐（与写路径同一守卫）。
    let _write_in_flight = state.model().begin_write();
    let mut model = snapshot.model.clone();
    let scheme_before = model.content_id_scheme.clone();
    let merge = merge_content_from_runtime(&mut model, &runtime);
    let scheme_changed = model.content_id_scheme != scheme_before;
    if merge.is_empty() && !scheme_changed {
        return ContentSync {
            content: model.content.len(),
            version: model.version,
            merge,
            ..ContentSync::skipped(
                "内容声道已经与当前 AES67 配置一致（没有新增/更新/孤儿/回收），未写 model.json",
            )
        };
    }
    let version = model.version;
    match state.model().save(model) {
        Ok(saved) => ContentSync {
            persisted: true,
            content: saved.content.len(),
            merge,
            version: saved.version,
            reason: None,
        },
        Err(error) => ContentSync {
            content: snapshot.model.content.len(),
            version,
            merge,
            ..ContentSync::skipped(format!(
                "内容声道合并完成，但写 model.json 失败（未落盘）：{}",
                error.message()
            ))
        },
    }
}

/// 内容声道的摆放顺序键（槽位优先；孤儿没有槽位排最后）。
fn sort_key(content: &ContentChannel, slots: &BTreeMap<String, u16>) -> (u16, String, u16) {
    (
        slots.get(&content.id).copied().unwrap_or(u16::MAX),
        content.id.clone(),
        content.channel_in_stream,
    )
}

/// 一次内容声道 id 迁移的结果（给日志/状态/reasons 用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentMigration {
    /// 改写成稳定 id 的声道数。
    pub renamed: usize,
    /// 解析不到（槽位已空/流已删）而保留原 id 并标成孤儿的声道数。
    pub orphaned: usize,
    /// 是否根本没跑（模型已经是 stable-v2，幂等）。
    pub skipped: bool,
}

/// 把旧模型里的 `c<槽位>` id 一次性迁移成稳定 id（T318b；加载/对齐时跑，幂等）。
///
/// 规则：
/// - `content_id_scheme` 已是 [`CONTENT_ID_SCHEME_STABLE`] -> 什么都不做（`skipped`）；
/// - 否则每条内容声道先按**它自己记录的 (stream_id, channel_in_stream)** 解析身份：这对字段
///   就是旧模型对“这条声道属于哪个流的第几路”的记录，比槽位号更接近用户的本意（槽位只是
///   当时的摆放）。流还在、通道还在 -> 改写成 `s:<stream_key>/<ch>`；
/// - 记录的流/通道已不在当前流表里 -> 退回**当前流表的槽位映射**，把 `c<N>` 的 N 解析成
///   (stream, channel)（老 daemon 的槽位语义）；
/// - 两者都解析不到（槽位已空）-> **保留原 id 并标孤儿**，绝不改指到别的通道；
/// - `cells[].in_channel` 按「旧 id -> 新 id」的表原地重写：cell 与内容声道的对应关系不变，
///   所以即使某条流变宽导致槽位平移，接线也不会串到别的信号上；
/// - 跑过就记成 `stable-v2`（**只做一次**）：解析不到的旧 id 会带着孤儿标记留在模型里，
///   等用户清掉引用后由 [`merge_content_from_runtime`] 回收，而不是每次加载都重新猜一遍
///   （重猜会偷偷改指通道）。
pub fn migrate_content_ids(model: &mut Model, runtime: &Runtime) -> ContentMigration {
    let mut outcome = ContentMigration::default();
    if model.content_id_scheme == CONTENT_ID_SCHEME_STABLE {
        outcome.skipped = true;
        return outcome;
    }
    let streams = &runtime.streams;
    let by_slot = slot_sources(streams, runtime.input_channels);
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    for content in &mut model.content {
        if parse_content_id(&content.id).is_some() {
            // 已经是稳定 id（混合数据：只处理旧的那部分）。
            continue;
        }
        let resolved =
            resolve_content_source(streams, &content.stream_id, content.channel_in_stream).or_else(
                || legacy_content_slot(&content.id).and_then(|slot| by_slot.get(&slot).cloned()),
            );
        match resolved {
            Some((key, stream_id, channel_in_stream)) => {
                let new_id = content_id(&key, channel_in_stream);
                if new_id != content.id {
                    remap.insert(content.id.clone(), new_id.clone());
                    outcome.renamed += 1;
                }
                content.id = new_id;
                content.stream_id = stream_id;
                content.channel_in_stream = channel_in_stream;
                content.orphaned = false;
            }
            None => {
                // 槽位已空 / 流已删：id 原样保留（带稳定键的孤儿 id 还能反推出流与通道）。
                content.orphaned = true;
                outcome.orphaned += 1;
            }
        }
    }
    for cell in &mut model.cells {
        if let Some(new_id) = remap.get(&cell.in_channel) {
            cell.in_channel = new_id.clone();
        }
    }
    // 坏数据可能让两条旧声道迁移到同一个稳定 id（同一个流的同一路）：保留第一条即可，
    // id 相同 = 身份相同，指向它的 cell 仍然落在同一条声道上，不会丢接线。
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    model
        .content
        .retain(|content| seen.insert(content.id.clone()));
    model.content_id_scheme = CONTENT_ID_SCHEME_STABLE.to_string();
    outcome
}

// ---------------------------------------------------------------------------
// 视图（GET 响应片段）
// ---------------------------------------------------------------------------

/// 一个通道的 attr（§3.4）+ 缺失原因（§3.5.1）。
///
/// `sample_rate` 是当前 plan 的采样率（拿不到传 `None`）：FIR 的 `latency_ms` 要用它换算。
/// **IIR 的 `latency_ms` 恒为 `0.0`**（SPEC v26：biquad 级联没有线性相位延迟）；
/// FIR 是 `(taps-1)/2 / fs * 1000`，拿不到采样率时才 null + 原因。
pub fn attr_json(channel: &Channel, sample_rate: Option<u32>) -> (Value, Map<String, Value>) {
    let mut missing = Map::new();
    let design = channel.design.as_ref();
    let (hpf_hz, hpf_type, lpf_hz, lpf_type, taps, mode) = match design {
        Some(design) => (
            json!(design.hpf_hz),
            json!(design.hpf_type.as_str()),
            json!(design.lpf_hz),
            json!(design.lpf_type.as_str()),
            json!(design.taps),
            json!(design.mode.as_str()),
        ),
        None => {
            let reason = json!("no crossover design parameters are stored for this channel in model.json (ABI v3 only carries coefficients, so hpf/lpf cannot be reconstructed from the plan); null means unknown - 0 would mean off");
            missing.insert("hpf_hz".to_string(), reason.clone());
            missing.insert("hpf_type".to_string(), reason.clone());
            missing.insert("lpf_hz".to_string(), reason.clone());
            missing.insert("lpf_type".to_string(), reason.clone());
            missing.insert("latency_ms".to_string(), reason.clone());
            (
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
            )
        }
    };
    // FIR 的群延迟（D=(taps-1)/2 样本）；IIR 恒 null（v11）。
    let latency_ms = match design {
        Some(design) => match design.mode {
            // SPEC v26：IIR 的群延迟是 0.0（biquad 级联没有 FIR 的线性相位延迟），不是 null。
            CrossoverMode::Iir => json!(0.0),
            CrossoverMode::Fir => match sample_rate {
                Some(rate) => {
                    let samples =
                        compile::group_delay(compile::fir_lane_length(design).unwrap_or(0));
                    json!(compile::round1(samples as f64 * 1000.0 / f64::from(rate)))
                }
                None => {
                    missing.insert(
                        "latency_ms".to_string(),
                        json!("the current plan sample rate is unknown, so the FIR group delay cannot be converted to milliseconds (the daemon does not assume 48000 Hz)"),
                    );
                    Value::Null
                }
            },
        },
        None => Value::Null,
    };
    // LR2 高通分支在分频点与低通相差 180 度，编译期自动取反（只读派生，v10）。
    let polarity_auto_inverted = design
        .map(|design| {
            design.mode == CrossoverMode::Iir
                && design.hpf_hz > 0.0
                && design.hpf_type.inverts_highpass()
        })
        .unwrap_or(false);
    let source = design
        .map(|design| design.source)
        .unwrap_or(channel.hot.source);
    let attr = json!({
        // 极性全部用 ±1（+1 正相 / -1 反相）：polarity = 用户设定，polarity_crossover =
        // 分频自动取反因子，polarity_effective = 两者相乘（只读派生）。
        "polarity": channel.hot.polarity_user(),
        "polarity_user": channel.hot.polarity_user(),
        "polarity_crossover": channel.hot.polarity_crossover,
        "polarity_effective": channel.hot.polarity_effective(),
        "polarity_auto_inverted": polarity_auto_inverted,
        "delay_ms": compile::round1(channel.hot.delay_ms),
        "level_db": compile::round1(channel.hot.level_db),
        "hpf_hz": hpf_hz,
        "hpf_type": hpf_type,
        "lpf_hz": lpf_hz,
        "lpf_type": lpf_type,
        "taps": taps,
        "mode": mode,
        "latency_ms": latency_ms,
        // 这份设计是按哪一版 IIR 系数规则写的（老数据 = 1，重算后 = 2）。
        // 没有分频设计的通道给 null（“没有系数”不等于“旧系数”）。
        "iir_coeffs_rev": design.map(|design| json!(design.iir_coeffs_rev)),
        "source": source.as_str(),
    });
    (attr, missing)
}

/// 路由格子数组（PUT /api/routing 的回执与 GET 的 cells 共用同一形状）。
pub fn cells_json(model: &Model) -> Value {
    Value::Array(
        model
            .cells
            .iter()
            .map(|cell| {
                json!({
                    "in_channel": cell.in_channel,
                    "out_channel": cell.out_channel,
                    // 断开时返回最后一次连接值（不是 null，也不是 -60 假值）。
                    "gain_db": compile::round1(cell.display_gain_db()),
                    "connected": cell.connected,
                    // filter: null = 明确无滤波（与缺键等价）；有滤波时原样回显设计参数
                    // （hz 不取整：前端读回要比对用户输入的原值）。
                    "filter": cell
                        .filter
                        .as_ref()
                        .map(CellFilter::to_json)
                        .unwrap_or(Value::Null),
                })
            })
            .collect(),
    )
}

/// GET /api/channels 的 channels 数组 + 缺失原因（reasons 用 attr.<id>.<field> 键）。
pub fn channels_array(
    model: &Model,
    sample_rate: Option<u32>,
) -> (Value, BTreeMap<String, String>) {
    let mut reasons = BTreeMap::new();
    let mut channels = Vec::with_capacity(model.channels.len());
    for channel in &model.channels {
        let (attr, missing) = attr_json(channel, sample_rate);
        let mut attr_missing = Map::new();
        for (field, reason) in missing {
            if let Some(reason) = reason.as_str() {
                reasons.insert(format!("attr.{}.{field}", channel.id), reason.to_string());
                attr_missing.insert(field, json!(reason));
            }
        }
        channels.push(json!({
            "id": channel.id,
            "sink_id": channel.sink_id,
            "index": channel.index,
            "role": channel.role,
            "name": channel.name,
            "attr": attr,
            "attr_missing_reason": Value::Object(attr_missing),
        }));
    }
    (Value::Array(channels), reasons)
}

/// GET /api/routing 的契约字段（latency 由调用方算好传入）。
///
/// `slots` = 当前流表下的 content id -> 总线槽位（[`content_slots`]）；调用方拿不到运行期流表
/// 时给 `None`：此时 `inputs[].slot` 一律 null（不编造槽位），孤儿判定退回模型里的标记。
pub fn routing_view(
    model: &Model,
    graph_id: Option<&str>,
    latency: Option<Value>,
    slots: Option<&BTreeMap<String, u16>>,
) -> Value {
    let inputs: Vec<Value> = model
        .content
        .iter()
        .map(|content| {
            // 身份从 id 反推（旧 id 反推不出来 = null，不猜）；槽位只用于摆放/展示。
            let stream_key = parse_content_id(&content.id).map(|(key, _)| key.to_string());
            let slot = slots.and_then(|slots| slots.get(&content.id).copied());
            // 有流表时可以判定“这条声道当前没有槽位喂它”（= 孤儿）；没有流表时不猜。
            let orphaned = match slots {
                Some(_) => content.orphaned || slot.is_none(),
                None => content.orphaned,
            };
            json!({
                "id": content.id,
                // 旧字段（加法保留）：`<流 id>:<流内通道>`，老前端/老测试仍在读。
                "source": format!("{}:{}", content.stream_id, content.channel_in_stream),
                "label": content.label,
                "stream_key": stream_key,
                "channel_in_stream": content.channel_in_stream,
                "slot": slot,
                "orphaned": orphaned,
            })
        })
        .collect();
    let outputs: Vec<Value> = model
        .channels
        .iter()
        .map(|channel| json!(channel.id))
        .collect();
    let cells = cells_json(model);
    json!({
        "graph_id": graph_id,
        "version": model.version,
        "config_version": model.version,
        "inputs": inputs,
        "outputs": outputs,
        "cells": cells,
        "pending_draft": Value::Null,
        "latency": latency,
    })
}

/// GET /api/bass 的契约字段。
pub fn bass_view(model: &Model, sample_rate: u32) -> Value {
    // 契约 v29：crossovers 是**通道对**（低通侧 + 高通侧），fc 相同且两侧都配了分频才成对。
    let crossovers = crossover_pairs(model);
    // 按角色的分频（没有对应通道时的暂存）放在单独字段，不混进通道对数组。
    let role_crossovers: Vec<Value> = model
        .bass
        .crossovers
        .iter()
        .map(|role_crossover| role_crossover_json(role_crossover, sample_rate))
        .collect();
    let relations: Vec<Value> = model
        .bass
        .relations
        .iter()
        .map(|relation| {
            json!({
                "from_role": relation.from_role,
                "to_sub": relation.to_sub,
                "enabled": relation.enabled,
            })
        })
        .collect();
    json!({
        "relations": relations,
        "crossovers": crossovers,
        "role_crossovers": role_crossovers,
        "calibration_suggestion": Value::Null,
        "version": model.version,
        "config_version": model.version,
    })
}

/// 通道对：低通侧 lpf_hz == 高通侧 hpf_hz（两者都 > 0）才配对。
///
/// 形状（SPEC v29 定死）：
/// `{"id":"motu:2|motu:3","fc_hz":80.0,"low":{...},"high":{...}}`，分支里
/// `family ∈ LR|BW`、`order`、`mode ∈ iir|fir`、`taps`（fir 为整数、iir 必须 null）。
fn crossover_pairs(model: &Model) -> Value {
    let mut pairs: Vec<Value> = Vec::new();
    for low in &model.channels {
        let Some(low_design) = &low.design else {
            continue;
        };
        if !low_design.is_active() || low_design.lpf_hz <= 0.0 {
            continue;
        }
        let fc_hz = low_design.lpf_hz;
        for high in &model.channels {
            if high.index <= low.index {
                continue;
            }
            let Some(high_design) = &high.design else {
                continue;
            };
            if !high_design.is_active() || (high_design.hpf_hz - fc_hz).abs() > 1e-6 {
                continue;
            }
            pairs.push(json!({
                // 前端拿 id 当 key：low|high 的稳定拼法。
                "id": format!("{}|{}", low.id, high.id),
                "fc_hz": compile::round1(fc_hz),
                "low": crossover_branch(low, low_design, low_design.lpf_type),
                "high": crossover_branch(high, high_design, high_design.hpf_type),
            }));
        }
    }
    Value::Array(pairs)
}

/// 分频对的一侧。
fn crossover_branch(channel: &Channel, design: &Design, filter_type: FilterType) -> Value {
    json!({
        "channel": channel.id,
        "family": if filter_type.is_lr() { "LR" } else { "BW" },
        "order": filter_type.order(),
        "mode": design.mode.as_str(),
        // fir 给整数 taps（缺省是工程默认值），iir 必须 null（不是 0）。
        "taps": match design.mode {
            CrossoverMode::Fir => json!(design.taps.unwrap_or(compile::DEFAULT_CROSSOVER_TAPS)),
            CrossoverMode::Iir => Value::Null,
        },
    })
}

fn role_crossover_json(role_crossover: &RoleCrossover, sample_rate: u32) -> Value {
    let design = Design {
        hpf_hz: role_crossover.hpf_hz,
        hpf_type: role_crossover.hpf_type,
        lpf_hz: role_crossover.lpf_hz,
        lpf_type: role_crossover.lpf_type,
        taps: role_crossover.taps,
        mode: role_crossover.mode,
        source: role_crossover.source,
        dc_blocker_enabled: true,
        dc_blocker_hz: None,
        auto_invert_disabled: false,
        // 角色级分频是旧口径的暂存设计：按老数据读成 rev 1，写入时由 apply_model 升级。
        iir_coeffs_rev: 1,
    };
    let mut value = crossover_json_owned(&design, sample_rate);
    if let Some(object) = value.as_object_mut() {
        object.insert("channel_id".to_string(), Value::Null);
        object.insert("role".to_string(), json!(role_crossover.role));
    }
    value
}

fn crossover_json_owned(design: &Design, sample_rate: u32) -> Value {
    let taps = match design.mode {
        CrossoverMode::Fir => Some(design.taps.unwrap_or(compile::DEFAULT_CROSSOVER_TAPS)),
        CrossoverMode::Iir => None,
    };
    let latency_ms = taps.map(|taps| {
        let samples = compile::group_delay(taps as usize);
        if sample_rate == 0 {
            0.0
        } else {
            compile::round1(samples as f64 * 1000.0 / f64::from(sample_rate))
        }
    });
    json!({
        "channel_id": Value::Null,
        "role": Value::Null,
        "hpf_hz": design.hpf_hz,
        "hpf_type": design.hpf_type.as_str(),
        "lpf_hz": design.lpf_hz,
        "lpf_type": design.lpf_type.as_str(),
        "mode": design.mode.as_str(),
        "taps": taps,
        "latency_ms": latency_ms,
        "source": design.source.as_str(),
        "dc_blocker_hz": design.dc_blocker_hz,
        "auto_invert": !design.auto_invert_disabled,
    })
}

/// GET /api/limits（上限唯一来源；前端不写死数值）。
pub fn limits_json(runtime: Option<&Runtime>) -> Value {
    let admission = khaen_host::admission::AdmissionLimits::default();
    let sample_rate = runtime.map(|runtime| runtime.sample_rate).unwrap_or(48_000);
    let mut crossover_latency = Map::new();
    for taps in [512usize, 1024, 2048, 4096] {
        let samples = compile::group_delay(taps);
        let hz = runtime.map(|runtime| runtime.sample_rate).unwrap_or(48_000);
        crossover_latency.insert(
            taps.to_string(),
            json!(compile::round1(samples as f64 * 1000.0 / f64::from(hz))),
        );
    }
    json!({
        "ok": true,
        "schema": "khaen-limits/v1",
        "lanes_max": admission.max_lanes,
        "input_channels_max": admission.max_input_channels,
        "dac_channels_max": admission.max_dac_channels,
        "plan_bytes_max": admission.max_plan_bytes,
        "coefficients_max": admission.max_coefficients,
        "matrix_cells_max": admission.max_matrix_cells,
        "matrix_taps_per_cell_max": admission.max_matrix_taps_per_cell,
        "latency_samples_max": admission.max_latency_samples,
        "crossover_taps_min": compile::MIN_CROSSOVER_TAPS,
        "crossover_taps_max": compile::MAX_CROSSOVER_TAPS,
        "crossover_taps_default": compile::DEFAULT_CROSSOVER_TAPS,
        "crossover_latency_ms": Value::Object(crossover_latency),
        "crossover_modes": ["iir", "fir"],
        "crossover_types": ["LR2", "LR4", "LR8", "BW2", "BW4", "linear"],
        "block_frames": runtime.map(|runtime| runtime.block_frames),
        "sample_rate": sample_rate,
        "delay_ms_max": MAX_DELAY_MS,
        "level_db_min": MIN_LEVEL_DB,
        "level_db_max": MAX_LEVEL_DB,
        "cell_gain_db_min": MIN_CELL_GAIN_DB,
        "cell_gain_db_max": MAX_CELL_GAIN_DB,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cells[].filter` 的 JSON 形状是前端契约（kind/hz/filter_type/mode/taps）；
    /// `filter` 缺字段或 null 都读成 None（老 model.json 不受影响）。
    #[test]
    fn cell_filter_serde_matches_the_frontend_contract() {
        let cell: Cell = serde_json::from_value(serde_json::json!({
            "in_channel": "c0",
            "out_channel": "motu:0",
            "gain_db": -6.0,
            "filter": { "kind": "low_cut", "hz": 63.5, "filter_type": "LR4", "mode": "iir" }
        }))
        .expect("a filtered cell");
        let filter = cell.filter.as_ref().expect("filter");
        assert_eq!(filter.kind, CellFilterKind::LowCut);
        assert_eq!(filter.hz, 63.5);
        assert_eq!(filter.filter_type, FilterType::Lr4);
        assert_eq!(filter.mode, CrossoverMode::Iir);
        assert_eq!(filter.taps, None);
        assert_eq!(
            filter.to_json(),
            serde_json::json!({
                "kind": "low_cut",
                "hz": 63.5,
                "filter_type": "LR4",
                "mode": "iir",
                "taps": null
            })
        );
        // 反向取值：high_cut + fir + taps。
        let cell: Cell = serde_json::from_value(serde_json::json!({
            "in_channel": "c0",
            "out_channel": "motu:0",
            "gain_db": 0.0,
            "filter": { "kind": "high_cut", "hz": 100.0, "filter_type": "BW4", "mode": "fir", "taps": 2048 }
        }))
        .expect("an FIR cell");
        let filter = cell.filter.as_ref().expect("filter");
        assert_eq!(filter.kind, CellFilterKind::HighCut);
        assert_eq!(filter.filter_type, FilterType::Bw4);
        assert_eq!(filter.mode, CrossoverMode::Fir);
        assert_eq!(filter.taps, Some(2048));
        // 缺字段与 null 等价。
        for cell_json in [
            serde_json::json!({ "in_channel": "c0", "out_channel": "motu:0", "gain_db": 0.0 }),
            serde_json::json!({ "in_channel": "c0", "out_channel": "motu:0", "gain_db": 0.0, "filter": null }),
        ] {
            let cell: Cell = serde_json::from_value(cell_json).expect("an unfiltered cell");
            assert!(cell.filter.is_none());
        }
    }

    /// `FoldFilter.label` 的数值表（只用于显示/审计）：改动 FilterType 顺序会立刻红。
    #[test]
    fn filter_type_labels_are_stable() {
        let labels: Vec<u8> = FilterType::ALL.iter().map(|kind| kind.label_u8()).collect();
        assert_eq!(labels, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(FilterType::Lr2.label_u8(), 0);
        assert_eq!(FilterType::Lr4.label_u8(), 1);
        assert_eq!(FilterType::Bw8.label_u8(), 11);
        // as_str / parse 往返（API 与 model.json 用同一套字符串）。
        for kind in FilterType::ALL {
            assert_eq!(FilterType::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(
            CellFilterKind::parse(" low_cut "),
            Some(CellFilterKind::LowCut)
        );
        assert_eq!(CellFilterKind::parse("BANDPASS"), None);
        assert_eq!(CrossoverMode::parse("FIR"), Some(CrossoverMode::Fir));
        assert_eq!(CrossoverMode::parse("hybrid"), None);
    }
}
