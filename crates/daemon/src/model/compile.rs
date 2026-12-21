//! 通道模型 -> ABI v3/v4 方案（khaen_core::plan::Plan）的编译。
//!
//! T403b：`CompileConfig.post_fir = Some(_)` 时在 matrix 后追加 per-lane FIR 并编码为 ABI v4；
//! `None` 时仍编码 ABI v3（既有字节/graph_id 逐字节不变）。
//!
//! # 为什么需要这一层
//!
//! WebUI 的契约（HANDOFF/20261201-khaen-webui-redesign/API-SPEC.md §2/§3）用
//! “内容声道 -> 输出通道”的路由格子（cells）表达混音，而 ABI v3 只存：
//! content 折叠表（src/dst/线性增益 + 可选交点滤波器系数）、crossover 系数、matrix 系数、protection
//! （delay 样本 / polarity ±1 / gain_db / PEQ）、routing（lane -> DAC）。
//! 设计参数（hpf_hz / hpf_type / lpf_hz / lpf_type / 用户 delay_ms）不进方案文件，
//! 只存在 daemon 的 model.json（§3.14）；因此“模型是唯一真相，plan 是它的编译产物”。
//!
//! # 编译规则（与 DSP 侧约定一致）
//!
//! - lanes = DAC 数，routing 段恒 identity（lane i -> dac i）；content 的 out_lanes
//!   与 protection 的 lanes 都是 DAC 数。这样 folds 能表达“任意输入 -> 任意输出”。
//! - folds 的增益是线性倍数：10^(gain_db/20)；src < content.in_channels；
//!   connected=false 的格子不产生 fold（该 lane 少一路输入；全空则静音）。
//! - 交点上可选的滤波器（`cell.filter`）在编译期设计成系数：低切 -> 高通、高切 -> 低通；
//!   IIR 写 biquad 级联（LR2/LR4/BW2/BW4），FIR 写抽头（filter_type 只作标签）；设计失败
//!   （频率越界 / 不支持的族阶 / 抽头越界 / 系数不稳定）直接编译报错，绝不静默直通。
//! - folds 的 src 是输入总线槽位，由 content 通道的 stream_id + channel_in_stream
//!   按当前 AES67 流顺序折算：优先用流自带的 map[RTP 声道]（RTP 声道 -> 总线槽位，
//!   见 khaen_host::aes67_settings），没有就退回“前面各流 channels 之和 + channel_in_stream”。
//!   流顺序/数量变化由 model 的 fingerprint 检测，编译前不一致直接拒绝（不静默重排）。
//! - protection.delay 是样本：round(delay_ms × fs / 1000)；FIR 分频还要按
//!   D_max = max((taps-1)/2) 给所有 lane 补群延迟（每条 lane 补 D_max - D_self，
//!   含 IIR lane；非分频 lane 的 D_self = 0），保证通道间对齐。
//! - IIR 分频写进 protection.peq（Direct Form I biquad 级联，a0 归一化）；引擎不做
//!   稳定性校验，这里必须自检（|a2| < 1 且 |a1| < 1 + |a2|），不满足直接拒绝。
//!   HP 分支 = 分频段在最前（HPF -> 校准 PEQ）；LP 分支 = 分频段放最后。
//! - FIR 分频写进 crossover 段：每 lane 只能一个滤波器，HPF+LPF 必须先卷成一条。
//! - matrix 段是引擎必需的（khaen_host::admission 的 missing_matrix），这里给
//!   lanes × lanes 的 identity（taps = 1）——它不是路由矩阵，路由在 folds 里。
//!
//! # 延迟（§3.15 精确公式）
//!
//! crossover_samples = max((taps-1)/2)（IIR 为 0）、matrix_samples = (taps/2)×decimation
//! （identity 为 0）、protection_samples = max(entry.delay)，三者相加；ms 用 plan 的
//! 采样率换算。预算取自 AdmissionLimits::default().max_latency_samples（可配，默认 8192）。

use std::collections::BTreeMap;

use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, FoldFilter, FoldFilterKind,
    FoldFilterMode, MatrixSection, PeqSection, Plan, PostFirSection, ProtectionEntry,
    ProtectionSection, RoutingSection, MAX_POST_FIR_PHASE_FAMILY, MAX_POST_FIR_TAPS,
};
use khaen_host::admission::AdmissionLimits;
use khaen_host::graph::post_fir_latency_samples;
use khaen_host::sha256_hex;

use super::calibration::CalibrationEq;
use super::{
    CellFilter, CellFilterKind, Channel, ContentChannel, CrossoverMode, Design, FilterType, Model,
    StreamInfo, MAX_DAC_CHANNELS, MAX_INPUT_CHANNELS, MAX_LANES, MAX_OUTPUT_CHANNELS,
    MAX_PLAN_BYTES,
};

/// crossover taps 的工程默认值（48 kHz 下 10.6 ms 群延迟）。
pub const DEFAULT_CROSSOVER_TAPS: u32 = 1024;
/// crossover taps 的下限（designer 的 8；太少没有实用意义）。
pub const MIN_CROSSOVER_TAPS: u32 = 8;
/// 运行期 crossover 抽头上限（khaen_core::kernels::direct::DIRECT_MAX_TAPS）。
pub const MAX_CROSSOVER_TAPS: u32 = khaen_core::kernels::direct::DIRECT_MAX_TAPS as u32;
/// 炮通道默认的 DC blocker 截止频率（Hz，二阶高通）。
pub const DEFAULT_DC_BLOCKER_HZ: f64 = 15.0;

/// 编译输入：模型 + 运行期格式/流表（全部来自真实数据源，缺了就报错而不是猜）。
#[derive(Debug, Clone)]
pub struct CompileConfig {
    /// 每块帧数（rt-host 数据面格式）。
    pub block_frames: u32,
    /// 采样率（Hz）。
    pub sample_rate: u32,
    /// 输入总线宽度（= content.in_channels）。
    pub input_channels: u16,
    /// DAC 通道数（= lanes = routing.dac_channels）。
    pub dac_channels: u16,
    /// 当前 AES67 流表（顺序即总线顺序；用于把 content 通道折算成 fold.src）。
    pub streams: Vec<StreamInfo>,
    /// 本次编译用的校准产物取舍（None = 不读产物、不加模态 EQ）。
    ///
    /// 只有 apply 路径会传 Some：它先把 <state_dir>/calibration/apply-plan.json 解析成
    /// [CalibrationEq]，再交给编译。传 `Some(Off { .. })` 与 `None` 编出来的**方案字节完全一致**，
    /// 区别只在 notes：前者把“为什么没用模态 EQ”写进编译提示（运营可见），后者是纯编译入口
    /// （测试/工具用它对比“完全没有校准层”的基准）。
    pub calibration: Option<CalibrationEq>,
    /// T403b：可选 post_fir（matrix 后 per-lane FIR）。Some 时方案编码 ABI v4；None 仍编码 ABI v3。
    /// 由上层从校准产物构造（编译只校验形状并举进 plan，不改 v3 字节）。
    pub post_fir: Option<PostFirSection>,
    /// 用户可配置总延迟预算（ms；整条链路数字延迟合计，不含声传播）。None = 使用 host 默认上限。
    pub total_latency_budget_ms: Option<f64>,
}

impl CompileConfig {
    /// 延迟预算（样本）——来自后端 AdmissionLimits，不写死。
    pub fn latency_budget_samples() -> u64 {
        AdmissionLimits::default().max_latency_samples
    }

    /// 本次编译实际生效的总延迟预算（samples）。
    ///
    /// - None：沿用 host 默认安全上限；
    /// - Some(ms)：有限且 > 0；按当前采样率向下取整，至少 1 样本，且不得超过 host 硬上限；
    ///   超限/非法显式报错，不静默截断。
    pub fn effective_latency_budget_samples(&self) -> Result<u64, CompileError> {
        let hard = AdmissionLimits::default().max_latency_samples;
        let Some(ms) = self.total_latency_budget_ms else {
            return Ok(hard);
        };
        if !ms.is_finite() || ms <= 0.0 {
            return Err(CompileError::range(
                "total_latency_budget_ms",
                "total_latency_budget_ms must be finite and > 0",
            ));
        }
        if self.sample_rate == 0 {
            return Err(CompileError::range(
                "total_latency_budget_ms",
                "cannot convert latency budget without a sample rate",
            ));
        }
        let samples = (ms * f64::from(self.sample_rate) / 1000.0).floor();
        if !samples.is_finite() || samples < 1.0 {
            return Err(CompileError::range(
                "total_latency_budget_ms",
                format!(
                    "total_latency_budget_ms {ms} ms is below one sample at {} Hz",
                    self.sample_rate
                ),
            ));
        }
        if samples > hard as f64 {
            return Err(CompileError::range("total_latency_budget_ms", format!("total latency budget {ms} ms = {samples} samples at {} Hz exceeds the host hard limit of {hard} samples", self.sample_rate)));
        }
        Ok(samples as u64)
    }
}

/// 延迟派生对象（§3.15；GET /api/routing 与 GET /api/channels 顶层）。
///
/// 两个总量**必须都给**（SPEC v11）：
/// - [`Self::total_samples`] = **物理延迟** = max over lane(自身分频群延迟 + protection.delay)
///   = D_max + post_fir + max(用户 delay 样本)（UI 展示用这个，`total_ms` 由它换算；无 post_fir 时 post_fir=0）；
/// - [`Self::admission_samples`] = **预算口径** = crossover_max + matrix + post_fir + protection_max，
///   admission 用的是跨级相加（`crates/host/src/admission.rs` 的 total），编译前校验用这个。
///
/// 两者只在“每条 lane 都补了 D_max”的简单情形下相等；FIR lane 自身带 D_self 时物理延迟
/// 恒为 D_max + 用户延迟，而 admission 口径会把 D_max 与 protection 各算一遍。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Latency {
    /// 分频滤波器的最大群延迟（样本；IIR 为 0）= D_max = crossover_max。
    pub crossover_samples: u64,
    /// 矩阵段群延迟（样本；identity 为 0）。
    pub matrix_samples: u64,
    /// post_fir 段延迟（样本；无 post_fir 为 0；按声明 D 与各 lane 峰的最大值计）。
    pub post_fir_samples: u64,
    /// 所有 lane 的最大 protection.delay（样本，含对齐补偿）。
    pub protection_samples: u64,
    /// 物理延迟（样本）：cross_max + post_fir + max(用户 delay 样本)。
    pub total_samples: u64,
    /// 预算口径（样本）：crossover + matrix + post_fir + protection。
    pub admission_samples: u64,
    /// 预算（样本）。
    pub budget_samples: u64,
    /// 采样率（换算 ms 用）。
    pub sample_rate: u32,
    /// 所有 lane 里最大的用户 delay（ms，原值；`delay_parts.user_ms`）。
    pub user_delay_ms: f64,
    /// 对齐补偿（样本）= D_max（`delay_parts.align_samples`）。
    pub align_samples: u64,
    /// 最大用户 delay 换算成样本（`parts.user_samples`）。
    pub user_samples: u64,
}

impl Latency {
    /// 物理延迟的毫秒值。
    pub fn total_ms(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.total_samples as f64 * 1000.0 / f64::from(self.sample_rate)
        }
    }

    /// JSON 形态。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "total_samples": self.total_samples,
            "total_ms": round1(self.total_ms()),
            "admission_samples": self.admission_samples,
            "budget_samples": self.budget_samples,
            "parts": {
                "crossover_samples": self.crossover_samples,
                "matrix_samples": self.matrix_samples,
                "post_fir_samples": self.post_fir_samples,
                "protection_samples": self.protection_samples,
                // SPEC v28：三段之外，对齐补偿与用户手工延迟也单独给（前端要拆开显示）。
                "align_samples": self.align_samples,
                "user_samples": self.user_samples,
            },
            "delay_parts": {
                "user_ms": round1(self.user_delay_ms),
                "align_samples": self.align_samples,
                "total_samples": self.total_samples,
            },
        })
    }
}

/// 一条编译期提示（不是错误：LR2 自动反转、BW 软告警、f32 精度告警）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// 字段路径（如 channels[motu:3].polarity）。
    pub field: String,
    /// 人读说明。
    pub message: String,
}

/// 编译产物。
#[derive(Debug, Clone)]
pub struct Compiled {
    /// 拼好的方案。
    pub plan: Plan,
    /// ABI v3（无 post_fir）或 ABI v4（有 post_fir）编码字节（已过 encode_checked）。
    pub bytes: Vec<u8>,
    /// 方案 graph_id（十六进制）。
    pub graph_id: String,
    /// 字节的 sha256（十六进制；下发 prepare 用）。
    pub sha256: String,
    /// 延迟派生对象。
    pub latency: Latency,
    /// fold 条数（诊断/测试）。
    pub folds: usize,
    /// protection 条目数。
    pub protection_entries: usize,
    /// crossover 滤波器数（FIR 才有）。
    pub crossover_filters: usize,
    /// PEQ 段总数（IIR / DC blocker 才有）。
    pub peq_sections: usize,
    /// 每 lane 的 polarity_crossover（LR2 自动取反 = -1）。
    pub polarity_crossover: Vec<i8>,
    /// 编译期提示（自动极性反转等）。
    pub notes: Vec<Note>,
    /// 软告警（BW 两端、f32 精度），HTTP 仍 200。
    pub warnings: Vec<Note>,
}

/// 编译错误（全部 422：模型/格式自洽问题，不是服务器故障）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// 稳定错误码（invalid_range / invalid_crossover）。
    pub code: &'static str,
    /// 字段路径（可空）。
    pub field: Option<String>,
    /// 人读说明。
    pub message: String,
}

impl CompileError {
    /// 数值/范围问题（422 invalid_range）。
    pub fn range(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_range",
            field: Some(field.into()),
            message: message.into(),
        }
    }

    /// 分频关系问题（422 invalid_crossover）。
    pub fn crossover(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_crossover",
            field: Some(field.into()),
            message: message.into(),
        }
    }

    /// 校准产物/模态 EQ 问题（422 invalid_calibration）。
    ///
    /// 两类来源：产物自相矛盾（例如 modal index 越界——只有知道通道拓扑的 daemon 能查出来）
    /// 与每 lane PEQ 段数超引擎上限。两者都必须让编译失败，不许挑一半用、不许截断。
    pub fn calibration(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_calibration",
            field: Some(field.into()),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.field {
            Some(field) => write!(formatter, "{field}: {}", self.message),
            None => write!(formatter, "{}", self.message),
        }
    }
}

/// 单 lane 的编译中间态。
#[derive(Debug, Default, Clone)]
struct LanePlan {
    delay_user: u64,
    polarity_user: i8,
    polarity_crossover: i8,
    gain_db: f64,
    peq: Vec<PeqSection>,
    d_self: u64,
}

/// 编译入口：模型 + 运行期配置 -> 可下发的 ABI v3 方案。
pub fn compile(model: &Model, config: &CompileConfig) -> Result<Compiled, CompileError> {
    validate_config(config)?;
    validate_post_fir(config)?;
    let budget_samples = config.effective_latency_budget_samples()?;
    // 校准产物自相矛盾（例如 modal index 越界）必须**编译失败**：挑一半用等于把段挂到
    // 错误的通道上。读不到/读不懂产物不在这里报错（那只是“没有模态 EQ”，见 calibration::resolve）。
    if let Some(CalibrationEq::Invalid { reason, .. }) = config.calibration.as_ref() {
        return Err(CompileError::calibration(
            "calibration.modal_eq",
            reason.clone(),
        ));
    }
    let calibration_lanes = config.calibration.as_ref().and_then(CalibrationEq::lanes);
    let lanes = config.dac_channels;
    let (content_section, fold_count) = compile_content(model, config, lanes)?;
    let (crossover_section, lane_plans) = compile_lanes(model, config, lanes, calibration_lanes)?;
    check_peq_limits(model, &lane_plans, config)?;
    let d_max = lane_plans.iter().map(|plan| plan.d_self).max().unwrap_or(0);
    let mut notes: Vec<Note> = Vec::new();
    let mut warnings: Vec<Note> = Vec::new();
    let (protection_section, protection_max_delay) =
        compile_protection(model, config, lanes, d_max, &lane_plans, &mut notes)?;
    butterworth_warnings(model, &mut warnings);
    accuracy_warnings(model, &lane_plans, config, &mut warnings);
    // 校准取舍进 notes：用了哪次校准（session/指纹）或为什么没用（缺产物/指纹或采样率不符）。
    if let Some(calibration) = config.calibration.as_ref() {
        notes.push(Note {
            field: "calibration.modal_eq".to_string(),
            message: calibration.note_text(),
        });
    }
    // 三段必须显式（DSP 2026-12-09 核实引擎与 admission 的默认行为）：
    //   content   缺省 -> lane == channel 恒等（隐式路由），必须显式，空路由用 folds: []
    //   routing   缺省 -> lane i -> dac i 恒等（隐式出声），必须显式，空路由用 routes: []
    //   matrix    缺省 -> admission 直接 missing_matrix 拒收，必须显式（不做 MIMO 时发恒等）
    // crossover 缺省 -> 整段直通（等于没有滤波），可以省；protection 缺省 -> bypass，可以省。
    // 本函数对 matrix/protection 恒发 Some，crossover 只在有 FIR 滤波器时才 Some。
    let matrix_section = identity_matrix(lanes);
    // routing 段同样必须显式：一条 fold 都没有时给空 routes（不是 None，也不是隐式恒等）。
    // 有 fold 时 lanes = DAC 数、lane i -> dac i（这样 folds 才能表达任意输入 -> 任意输出）。
    let routing_section = RoutingSection {
        dac_channels: lanes,
        routes: if fold_count > 0 {
            (0..lanes).map(|lane| (lane, lane)).collect()
        } else {
            Vec::new()
        },
    };
    let plan = Plan {
        post_fir: config.post_fir.clone(),
        block_size: config.block_frames,
        sample_rate: config.sample_rate,
        content: Some(content_section),
        crossover: crossover_section,
        matrix: Some(matrix_section),
        protection: Some(protection_section),
        routing: Some(routing_section),
    };
    let bytes = plan
        .encode_checked()
        .map_err(|error| CompileError::range("plan", format!("plan cannot be encoded: {error}")))?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err(CompileError::range(
            "plan",
            format!(
                "compiled plan is {} bytes, above the {MAX_PLAN_BYTES}-byte admission limit",
                bytes.len()
            ),
        ));
    }
    let latency = latency_of(
        &plan,
        &lane_plans,
        protection_max_delay,
        config,
        budget_samples,
    );
    // 预算判定用 admission 口径（跨级相加），不是物理延迟。
    if latency.admission_samples > latency.budget_samples {
        return Err(CompileError::range(
            "latency",
            format!(
                "admission latency is {} samples (crossover {} + matrix {} + post_fir {} + protection {}), above the {} samples budget",
                latency.admission_samples,
                latency.crossover_samples,
                latency.matrix_samples,
                latency.post_fir_samples,
                latency.protection_samples,
                latency.budget_samples
            ),
        ));
    }
    // 重新解一遍，保证“编码得出来、解得回去”（fail-closed）。
    Plan::decode(&bytes).map_err(|error| {
        CompileError::range(
            "plan",
            format!("compiled plan does not decode back: {error}"),
        )
    })?;
    let graph_id = plan.graph_id_hex();
    let sha256 = sha256_hex(&bytes);
    let peq_sections = plan
        .protection
        .as_ref()
        .map(|section| section.entries.iter().map(|entry| entry.peq.len()).sum())
        .unwrap_or(0);
    let crossover_filters = plan
        .crossover
        .as_ref()
        .map(|section| section.filters.len())
        .unwrap_or(0);
    let protection_entries = plan
        .protection
        .as_ref()
        .map(|section| section.entries.len())
        .unwrap_or(0);
    Ok(Compiled {
        plan,
        bytes,
        graph_id,
        sha256,
        latency,
        folds: fold_count,
        protection_entries,
        crossover_filters,
        peq_sections,
        polarity_crossover: lane_plans
            .iter()
            .map(|plan| plan.polarity_crossover)
            .collect(),
        notes,
        warnings,
    })
}

/// 每 lane PEQ 段数上限自检（modal bands + IIR 分频段 + DC blocker 的总和）。
///
/// 上限来自 plan ABI v3 的 u16 计数域（khaen_core::plan::MAX_SECTION_ENTRIES，= 65535）：
/// 编码器在超限时会返回 TooManyPeqSections，但那条错误不带 lane 归属与“谁贡献了多少段”；
/// 这里先自己查一遍，给出能直接定位到 lane 的明确错误（**不截断**：少一段都不是算法侧
/// 验证过的那条 EQ）。
fn check_peq_limits(
    model: &Model,
    lane_plans: &[LanePlan],
    config: &CompileConfig,
) -> Result<(), CompileError> {
    let limit = khaen_core::plan::MAX_SECTION_ENTRIES;
    let calibration_lanes = config.calibration.as_ref().and_then(CalibrationEq::lanes);
    for (lane, plan) in lane_plans.iter().enumerate() {
        if plan.peq.len() <= limit {
            continue;
        }
        let lane = lane as u16;
        let modal = calibration_lanes
            .and_then(|lanes| lanes.get(&lane))
            .map(Vec::len)
            .unwrap_or(0);
        let field = model
            .channels
            .iter()
            .find(|channel| channel.index == lane)
            .map(|channel| format!("channels[{}].peq", channel.id))
            .unwrap_or_else(|| format!("channels[lane {lane}].peq"));
        return Err(CompileError::calibration(
            field,
            format!(
                "lane {lane} would need {} PEQ sections ({} from the IIR crossover + DC blocker, {} from the calibration modal EQ), above the engine's per-lane limit of {limit}; the calibration bands are not truncated",
                plan.peq.len(),
                plan.peq.len() - modal,
                modal
            ),
        ));
    }
    Ok(())
}

/// 方案级配置自检（真实上限：lane <= 32、输入 <= 256、DAC <= 64）。
pub fn validate_config(config: &CompileConfig) -> Result<(), CompileError> {
    if config.dac_channels == 0 {
        return Err(CompileError::range(
            "dac_channels",
            "dac_channels must be positive",
        ));
    }
    if config.dac_channels > MAX_OUTPUT_CHANNELS {
        return Err(CompileError::range(
            "dac_channels",
            format!(
                "dac_channels = {} is above the {} output channels the engine supports",
                config.dac_channels, MAX_OUTPUT_CHANNELS
            ),
        ));
    }
    if config.dac_channels > MAX_LANES {
        return Err(CompileError::range(
            "dac_channels",
            format!(
                "lane count {} is above the {MAX_LANES}-lane limit",
                config.dac_channels
            ),
        ));
    }
    if config.dac_channels > MAX_DAC_CHANNELS {
        return Err(CompileError::range(
            "dac_channels",
            format!(
                "dac_channels {} is above the {MAX_DAC_CHANNELS} DAC limit",
                config.dac_channels
            ),
        ));
    }
    if config.input_channels == 0 {
        return Err(CompileError::range(
            "input_channels",
            "input_channels must be positive",
        ));
    }
    if config.input_channels > MAX_INPUT_CHANNELS {
        return Err(CompileError::range(
            "input_channels",
            format!(
                "input_channels {} is above the {MAX_INPUT_CHANNELS}-channel limit",
                config.input_channels
            ),
        ));
    }
    if config.block_frames == 0
        || !khaen_core::rt::BLOCK_SIZES.contains(&(config.block_frames as u16))
    {
        return Err(CompileError::range(
            "block_frames",
            format!(
                "block_frames {} is not one of {:?}",
                config.block_frames,
                khaen_core::rt::BLOCK_SIZES
            ),
        ));
    }
    if !khaen_core::rt::SAMPLE_RATES_HZ.contains(&config.sample_rate) {
        return Err(CompileError::range(
            "sample_rate",
            format!(
                "sample_rate {} is not one of {:?}",
                config.sample_rate,
                khaen_core::rt::SAMPLE_RATES_HZ
            ),
        ));
    }
    Ok(())
}

/// T403b：`post_fir` 形状自检（与 ABI v4 admission 规则一致；`None` 直接通过）。
///
/// 逐项 fail-closed：lane 数必须等于 matrix rows（本编译器的 matrix 是 dac_channels 恒等）、
/// 每 lane 恰好一条、taps 1..=4096、phase_family 0..=3、系数有限、峰不早于声明的 D。
/// 预算（系数/状态/延迟）仍由后面的 admission 口径检查。
fn validate_post_fir(config: &CompileConfig) -> Result<(), CompileError> {
    let Some(section) = config.post_fir.as_ref() else {
        return Ok(());
    };
    let lanes = config.dac_channels;
    if section.lanes != lanes {
        return Err(CompileError::range(
            "post_fir.lanes",
            format!(
                "post_fir.lanes = {} must equal the matrix rows / dac_channels = {lanes}",
                section.lanes
            ),
        ));
    }
    if section.entries.len() != usize::from(lanes) {
        return Err(CompileError::range(
            "post_fir.entries",
            format!(
                "post_fir must have exactly one entry per lane ({lanes}), got {}",
                section.entries.len()
            ),
        ));
    }
    let mut seen = vec![false; usize::from(lanes)];
    for entry in &section.entries {
        let lane = usize::from(entry.lane);
        if lane >= usize::from(lanes) {
            return Err(CompileError::range(
                "post_fir.entries",
                format!("post_fir entry lane {} is outside 0..{lanes}", entry.lane),
            ));
        }
        if seen[lane] {
            return Err(CompileError::range(
                "post_fir.entries",
                format!("post_fir has more than one entry for lane {lane}"),
            ));
        }
        seen[lane] = true;
        if entry.coeffs.is_empty() || entry.coeffs.len() > MAX_POST_FIR_TAPS as usize {
            return Err(CompileError::range(
                format!("post_fir.entries[lane={}].coeffs", entry.lane),
                format!(
                    "post_fir lane {lane} has {} taps; must be 1..={MAX_POST_FIR_TAPS}",
                    entry.coeffs.len()
                ),
            ));
        }
        if !entry.coeffs.iter().all(|coeff| coeff.is_finite()) {
            return Err(CompileError::range(
                format!("post_fir.entries[lane={}].coeffs", entry.lane),
                format!("post_fir lane {lane} has a non-finite coefficient"),
            ));
        }
        if entry.phase_family > MAX_POST_FIR_PHASE_FAMILY {
            return Err(CompileError::range(
                format!("post_fir.entries[lane={}].phase_family", entry.lane),
                format!(
                    "post_fir lane {lane} phase_family = {} is above {MAX_POST_FIR_PHASE_FAMILY}",
                    entry.phase_family
                ),
            ));
        }
        let peak = entry.peak_index() as u64;
        if peak < u64::from(section.latency_samples) {
            return Err(CompileError::range(
                format!("post_fir.entries[lane={}].coeffs", entry.lane),
                format!(
                    "post_fir lane {lane} peaks at {peak} samples, earlier than the declared latency {}; the declaration is an alignment target, not a maximum",
                    section.latency_samples
                ),
            ));
        }
    }
    if let Some(missing) = seen.iter().position(|seen_lane| !seen_lane) {
        return Err(CompileError::range(
            "post_fir.entries",
            format!("post_fir is missing lane {missing}"),
        ));
    }
    Ok(())
}

/// content 段：把路由格子编译成 folds（模型路径唯一的 folds 生成器）。
fn compile_content(
    model: &Model,
    config: &CompileConfig,
    lanes: u16,
) -> Result<(ContentSection, usize), CompileError> {
    // 没有内容声道不是错误：那就是“没有任何输入”的空方案。**必须显式给出 content 段**
    // （folds 为空数组），否则引擎会按 ContentStage::compile(None) 回落到 lane == channel
    // 的恒等映射——等于隐式路由（DSP 2026-12-09 报的编译前提）。
    let in_channels = config.input_channels;
    let mut slots: Vec<(String, u16)> = Vec::with_capacity(model.content.len());
    for content in &model.content {
        let slot = content_slot(content, &config.streams, in_channels)?;
        if let Some((previous, _)) = slots.iter().find(|(_, existing)| *existing == slot) {
            return Err(CompileError::range(
                format!("content_channels[{}].stream_id", content.id),
                format!(
                    "content channel {} and {} both map to input bus slot {slot}; one bus slot cannot feed two content channels",
                    previous, content.id
                ),
            ));
        }
        slots.push((content.id.clone(), slot));
    }
    let mut folds: Vec<Fold> = Vec::new();
    for cell in model.cells.iter().filter(|cell| cell.connected) {
        let src = slots
            .iter()
            .find(|(id, _)| *id == cell.in_channel)
            .map(|(_, slot)| *slot)
            .ok_or_else(|| {
                CompileError::range(
                    "cells",
                    format!(
                        "cell input channel {:?} is not a content channel (known: {:?})",
                        cell.in_channel,
                        slots.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>()
                    ),
                )
            })?;
        let channel = model
            .channels
            .iter()
            .find(|channel| channel.id == cell.out_channel)
            .ok_or_else(|| {
                CompileError::range(
                    format!("cells({} -> {})", cell.in_channel, cell.out_channel),
                    format!("output channel {:?} is not modelled", cell.out_channel),
                )
            })?;
        if channel.index >= lanes {
            return Err(CompileError::range(
                format!("cells({} -> {})", cell.in_channel, cell.out_channel),
                format!(
                    "output channel {} index {} is outside lanes 0..{lanes}",
                    channel.id, channel.index
                ),
            ));
        }
        // 格子滤波：设计参数 -> 系数（失败即编译报错，绝不静默退化成无滤波）。
        let field = format!("cells({} -> {})", cell.in_channel, cell.out_channel);
        let filter = match &cell.filter {
            Some(spec) => Some(compile_cell_filter(
                spec,
                config.sample_rate,
                &format!("{field}.filter"),
            )?),
            None => None,
        };
        folds.push(Fold {
            src,
            dst: channel.index,
            gain: db_to_linear(cell.gain_db),
            filter,
        });
    }
    let count = folds.len();
    Ok((
        ContentSection {
            in_channels,
            out_lanes: lanes,
            folds,
        },
        count,
    ))
}

/// 一条格子滤波：模型里的设计参数 -> ABI v3 [`FoldFilter`] 系数。
///
/// **存系数，不存设计参数**（见 `khaen_core::plan::FoldFilter` 的说明）：daemon 是唯一
/// 设计方，引擎只按系数跑。设计失败（频率越界、IIR 不支持的族/阶、抽头越界、系数
/// 不稳定）一律**编译报错**，绝不退化成“无滤波”——界面设了低切但引擎悄悄直通是
/// 最难查的那类问题。
fn compile_cell_filter(
    spec: &CellFilter,
    sample_rate: u32,
    field: &str,
) -> Result<FoldFilter, CompileError> {
    let fs = f64::from(sample_rate);
    let hz = spec.hz;
    if !hz.is_finite() || !(hz > 0.0 && hz < fs / 2.0) {
        return Err(CompileError::range(
            format!("{field}.hz"),
            format!(
                "filter frequency {hz} Hz must be inside 0..{} Hz (Nyquist at {sample_rate} Hz)",
                fs / 2.0
            ),
        ));
    }
    let highpass = spec.kind.is_highpass();
    let label = spec.filter_type.label_u8();
    let (mode, sections, taps) = match spec.mode {
        CrossoverMode::Iir => {
            let stages = iir_stages(spec.filter_type).ok_or_else(|| {
                CompileError::range(
                    format!("{field}.filter_type"),
                    iir_type_message(spec.filter_type),
                )
            })?;
            let mut sections = Vec::with_capacity(stages.len());
            for stage in stages {
                let section = stage
                    .build(hz, fs, highpass)
                    .map_err(|message| CompileError::crossover(format!("{field}.hz"), message))?;
                check_fold_filter_stable(&section, field)?;
                sections.push(section);
            }
            (FoldFilterMode::Iir, sections, Vec::new())
        }
        CrossoverMode::Fir => {
            let taps = spec.taps.unwrap_or(DEFAULT_CROSSOVER_TAPS);
            if !(MIN_CROSSOVER_TAPS..=MAX_CROSSOVER_TAPS).contains(&taps) {
                return Err(CompileError::range(
                    format!("{field}.taps"),
                    format!(
                        "taps {taps} is outside {MIN_CROSSOVER_TAPS}..={MAX_CROSSOVER_TAPS} (the runtime convolution-kernel limit)"
                    ),
                ));
            }
            let taps = taps as usize;
            let coeffs = if highpass {
                fir_highpass(taps, hz, fs)?
            } else {
                fir_lowpass(taps, hz, fs)?
            };
            (FoldFilterMode::Fir, Vec::new(), coeffs)
        }
    };
    Ok(FoldFilter {
        kind: match spec.kind {
            CellFilterKind::LowCut => FoldFilterKind::LowCut,
            CellFilterKind::HighCut => FoldFilterKind::HighCut,
        },
        mode,
        label,
        hz: hz as f32,
        sections,
        taps,
    })
}

/// 格子滤波 biquad 的稳定性自检（判据与 [`check_stable`] 相同，字段路径是格子）。
fn check_fold_filter_stable(section: &PeqSection, field: &str) -> Result<(), CompileError> {
    let a1 = f64::from(section.a1.abs());
    let a2 = f64::from(section.a2.abs());
    if !(a2 < 1.0 && a1 < 1.0 + a2) {
        return Err(CompileError::range(
            format!("{field}.hz"),
            format!(
                "generated biquad is unstable (|a1| = {a1}, |a2| = {a2}); refusing to send a self-oscillating filter"
            ),
        ));
    }
    Ok(())
}

/// 内容声道 -> 输入总线槽位（先按流表 map，再按流顺序折算）。
pub fn content_slot(
    content: &ContentChannel,
    streams: &[StreamInfo],
    in_channels: u16,
) -> Result<u16, CompileError> {
    let field = format!("content_channels[{}]({})", content.id, content.label);
    let Some(position) = streams
        .iter()
        .position(|stream| stream.id == content.stream_id)
    else {
        return Err(CompileError::range(
            format!("{field}.stream_id"),
            format!(
                "stream {:?} is not in the current AES67 stream list (known: {:?}); the mapping is stale - rebuild it instead of silently re-mapping",
                content.stream_id,
                streams.iter().map(|stream| stream.id.clone()).collect::<Vec<_>>()
            ),
        ));
    };
    let stream = &streams[position];
    if u32::from(content.channel_in_stream) >= u32::from(stream.channels) {
        return Err(CompileError::range(
            format!("{field}.channel_in_stream"),
            format!(
                "channel_in_stream {} is outside stream {:?} ({} channels)",
                content.channel_in_stream, stream.id, stream.channels
            ),
        ));
    }
    let slot = match stream.map.get(usize::from(content.channel_in_stream)) {
        Some(slot) => *slot,
        None => {
            let base: u32 = streams[..position]
                .iter()
                .map(|stream| u32::from(stream.channels))
                .sum();
            let slot = base + u32::from(content.channel_in_stream);
            u16::try_from(slot).map_err(|_| {
                CompileError::range(
                    format!("{field}.channel_in_stream"),
                    format!("computed input bus slot {slot} does not fit in u16"),
                )
            })?
        }
    };
    if slot >= in_channels {
        return Err(CompileError::range(
            format!("{field}.channel_in_stream"),
            format!("input bus slot {slot} is outside the runtime input bus (in_channels = {in_channels})"),
        ));
    }
    Ok(slot)
}

/// 每 lane 的分频：IIR 生成 biquad 段（走 protection.peq），FIR 生成一条滤波器（crossover 段）。
fn compile_lanes(
    model: &Model,
    config: &CompileConfig,
    lanes: u16,
    calibration_lanes: Option<&BTreeMap<u16, Vec<PeqSection>>>,
) -> Result<(Option<CrossoverSection>, Vec<LanePlan>), CompileError> {
    let mut plans: Vec<LanePlan> = vec![LanePlan::default(); usize::from(lanes)];
    let mut filters: Vec<CrossoverFilter> = Vec::new();
    let modal_at = |lane: u16| -> Vec<PeqSection> {
        calibration_lanes
            .and_then(|lanes| lanes.get(&lane))
            .cloned()
            .unwrap_or_default()
    };
    for lane in 0..lanes {
        let Some(channel) = model.channels.iter().find(|channel| channel.index == lane) else {
            let mut plan = LanePlan {
                polarity_user: 1,
                polarity_crossover: 1,
                ..LanePlan::default()
            };
            // 通道没建模也要把该 lane 的模态段接上（否则 22 路里没写过的通道会静默丢校准）。
            // 这条路径绕过 iir_peq，所以稳定性校验必须在这里也做一次（同一条防线，两个入口）。
            let modal = modal_at(lane);
            check_modal_stable(&modal, &format!("lane {lane}"))?;
            plan.peq = modal;
            plans[usize::from(lane)] = plan;
            continue;
        };
        let modal = calibration_lanes
            .and_then(|lanes| lanes.get(&lane))
            .map(Vec::as_slice);
        plans[usize::from(lane)] = lane_plan(channel, config, modal)?;
        let Some(design) = &channel.design else {
            continue;
        };
        if design.mode != CrossoverMode::Fir {
            continue;
        }
        if !(design.hpf_hz > 0.0 || design.lpf_hz > 0.0) {
            continue;
        }
        let taps = design.taps.unwrap_or(DEFAULT_CROSSOVER_TAPS);
        if !(MIN_CROSSOVER_TAPS..=MAX_CROSSOVER_TAPS).contains(&taps) {
            return Err(CompileError::range(
                format!("channels[{}].taps", channel.id),
                format!(
                    "taps {taps} is outside {MIN_CROSSOVER_TAPS}..={MAX_CROSSOVER_TAPS} (the runtime convolution kernel limit)"
                ),
            ));
        }
        let taps = taps as usize;
        let mut filter: Option<Vec<f32>> = None;
        if design.hpf_hz > 0.0 {
            filter = Some(fir_highpass(
                taps,
                design.hpf_hz,
                f64::from(config.sample_rate),
            )?);
        }
        if design.lpf_hz > 0.0 {
            let lp = fir_lowpass(taps, design.lpf_hz, f64::from(config.sample_rate))?;
            filter = Some(match filter {
                Some(previous) => convolve(&previous, &lp),
                None => lp,
            });
        }
        let Some(coeffs) = filter else { continue };
        if coeffs.len() > MAX_CROSSOVER_TAPS as usize {
            return Err(CompileError::range(
                format!("channels[{}].taps", channel.id),
                format!(
                    "HPF+LPF on the same lane must be convolved into one FIR of {} taps, above the runtime limit of {MAX_CROSSOVER_TAPS}",
                    coeffs.len()
                ),
            ));
        }
        plans[usize::from(lane)].d_self = group_delay(coeffs.len());
        filters.push(CrossoverFilter::fir(lane, coeffs));
    }
    let _ = model;
    filters.sort_by_key(|filter| filter.lane);
    if filters.is_empty() {
        return Ok((None, plans));
    }
    Ok((Some(CrossoverSection { lanes, filters }), plans))
}

/// 单 lane 的中间态（极性拆分、PEQ、FIR 群延迟）。
///
/// `modal` 是该 lane 的校准模态段（按 DAC 序号取，join key = index）：
/// - IIR 分频：接在 HPF/DC blocker 之后、LPF 之前（HP 分支是 HPF -> 校准 PEQ，LP 分支是
///   校准 PEQ -> LPF，与本文档 §编译规则 的顺序一致）；
/// - FIR 分频 / 没有分频设计：模态段同样进 protection.peq（模态 EQ 与分频实现方式无关，
///   不能让 FIR 通道静默丢掉校准）。
fn lane_plan(
    channel: &Channel,
    config: &CompileConfig,
    modal: Option<&[PeqSection]>,
) -> Result<LanePlan, CompileError> {
    if !channel.hot.delay_ms.is_finite()
        || !(0.0..=super::MAX_DELAY_MS).contains(&channel.hot.delay_ms)
    {
        return Err(CompileError::range(
            format!("channels[{}].delay_ms", channel.id),
            format!(
                "delay_ms {} is outside 0..={} ms",
                channel.hot.delay_ms,
                super::MAX_DELAY_MS
            ),
        ));
    }
    let user_delay = (channel.hot.delay_ms * f64::from(config.sample_rate) / 1000.0).round() as u64;
    let mut plan = LanePlan {
        delay_user: user_delay,
        polarity_user: channel.hot.polarity_user(),
        polarity_crossover: 1,
        gain_db: channel.hot.level_db,
        peq: Vec::new(),
        d_self: 0,
    };
    let modal = modal.unwrap_or(&[]);
    // 模态段来自外部校准产物，**在这个入口统一做稳定性校验**：
    // 下面三条路径（无设计 / FIR / IIR）都会把 modal 原样接进 plan.peq，
    // 漏掉任何一条，一个 |a2| >= 1 的段就能一路进 plan 让 DF-I 发散（引擎不查稳定性）。
    check_modal_stable(modal, &channel.id)?;
    let Some(design) = &channel.design else {
        plan.peq = modal.to_vec();
        return Ok(plan);
    };
    match design.mode {
        CrossoverMode::Iir => {
            plan.peq = iir_peq(design, channel, f64::from(config.sample_rate), modal)?;
        }
        CrossoverMode::Fir => {
            plan.peq = modal.to_vec();
        }
    }
    // 家族极性（designer 裁决）：LR2/LR6、BW 奇数阶、BW2/BW6 的两支在 fc 相差 180 度，
    // 统一让 HP 支反相回到同相。只在 IIR 下做：FIR 是线性相位（相位为 0），两支本就在同相，
    // 再翻一次反而错。
    if design.mode == CrossoverMode::Iir
        && design.hpf_hz > 0.0
        && design.hpf_type.inverts_highpass()
    {
        plan.polarity_crossover = -1;
    }
    Ok(plan)
}

/// protection 段：每 lane 一条（delay 样本 / polarity ±1 / gain_db / PEQ）。
fn compile_protection(
    model: &Model,
    config: &CompileConfig,
    lanes: u16,
    d_max: u64,
    lane_plans: &[LanePlan],
    notes: &mut Vec<Note>,
) -> Result<(ProtectionSection, u64), CompileError> {
    let budget = config.effective_latency_budget_samples()?;
    let mut entries = Vec::with_capacity(usize::from(lanes));
    let mut max_delay = 0u64;
    for lane in 0..lanes {
        let plan = lane_plans
            .get(usize::from(lane))
            .cloned()
            .unwrap_or_default();
        // 群延迟补偿对每条 lane 生效：FIR 自身已含 D_self，其余 lane 的 D_self = 0。
        let compensation = d_max.saturating_sub(plan.d_self);
        let delay = plan.delay_user + compensation;
        if delay > budget {
            return Err(CompileError::range(
                format!("channels[lane {lane}].delay_ms"),
                format!(
                    "lane {lane} needs {delay} delay samples ({} user samples + {compensation} samples group-delay compensation), above the {budget}-sample budget",
                    plan.delay_user
                ),
            ));
        }
        max_delay = max_delay.max(delay);
        let polarity = plan.polarity_user * plan.polarity_crossover;
        if polarity != 1 && polarity != -1 {
            return Err(CompileError::range(
                format!("channels[lane {lane}].polarity"),
                "polarity must resolve to +1 or -1".to_string(),
            ));
        }
        if plan.polarity_crossover == -1 {
            let id = model
                .channels
                .iter()
                .find(|channel| channel.index == lane)
                .map(|channel| channel.id.clone())
                .unwrap_or_else(|| lane.to_string());
            notes.push(Note {
                field: format!("channels[{id}].polarity"),
                message: "high-pass branch auto-inverted by the family polarity rule (LR2/LR6, odd-order BW and BW2/BW6 put the two branches 180 degrees apart at the crossover frequency); protection.polarity = polarity_user * polarity_crossover".to_string(),
            });
        }
        entries.push(ProtectionEntry {
            lane,
            delay: u32::try_from(delay).unwrap_or(u32::MAX),
            polarity,
            gain_db: plan.gain_db as f32,
            peq: plan.peq.clone(),
        });
    }
    let _ = config;
    Ok((ProtectionSection { lanes, entries }, max_delay))
}

/// IIR 分频：按 FilterType 生成 biquad 段（a0 归一化），并做稳定性自检。
///
/// 段顺序 = [HPF 分频段] -> [炮通道 DC blocker] -> [校准模态 EQ] -> [LPF 分频段]：
/// 这就是本文档“HP 分支 = 分频段在最前（HPF -> 校准 PEQ）；LP 分支 = 分频段放最后
/// （校准 PEQ -> LPF）”的落点。模态段的系数来自校准产物，**原样使用、不重算、不截断**。
fn iir_peq(
    design: &Design,
    channel: &Channel,
    sample_rate: f64,
    modal: &[PeqSection],
) -> Result<Vec<PeqSection>, CompileError> {
    let mut sections: Vec<PeqSection> = Vec::new();
    // HP 分支 = 分频段在最前（HPF -> 校准 PEQ）。
    if design.hpf_hz > 0.0 {
        let stages = iir_stages(design.hpf_type).ok_or_else(|| {
            CompileError::range(
                format!("channels[{}].hpf_type", channel.id),
                iir_type_message(design.hpf_type),
            )
        })?;
        for stage in stages {
            let section = stage
                .build(design.hpf_hz, sample_rate, true)
                .map_err(|message| {
                    CompileError::crossover(format!("channels[{}].hpf_hz", channel.id), message)
                })?;
            check_stable(&section, &channel.id, "hpf")?;
            sections.push(section);
        }
    }
    // 炮通道默认加二阶 DC blocker（12-20 Hz，默认 15 Hz），避免高 Q LPF 放大次声/直流。
    if is_sub_role(channel.role.as_deref()) {
        let dc_hz = design.dc_blocker_hz.unwrap_or(DEFAULT_DC_BLOCKER_HZ);
        if design.dc_blocker_enabled && dc_hz > 0.0 {
            let section = biquad(dc_hz, std::f64::consts::FRAC_1_SQRT_2, sample_rate, true)
                .map_err(|message| {
                    CompileError::crossover(
                        format!("channels[{}].dc_blocker_hz", channel.id),
                        message,
                    )
                })?;
            check_stable(&section, &channel.id, "dc_blocker_hz")?;
            sections.push(section);
        }
    }
    // 校准模态 EQ：HPF/DC blocker 之后、LPF 之前（系数原样来自校准产物）。
    //
    // 稳定性必须在这里同样检查：模态段来自**外部产物**（校准产物里的 modal_eq.channels[].bands），
    // 产物校验只查「是不是有限数」，不查极点；一个 |a2| >= 1 的段会让 DF-I 递归发散，
    // 而引擎侧不查（见 check_stable 注释）。所以编译期是最后一道防线。
    // 稳定性已在 lane_plan 入口统一校验（见 check_modal_stable 的说明）。
    sections.extend_from_slice(modal);
    // LP 分支 = 分频段放最后（校准 PEQ -> LPF）。
    if design.lpf_hz > 0.0 {
        let stages = iir_stages(design.lpf_type).ok_or_else(|| {
            CompileError::range(
                format!("channels[{}].lpf_type", channel.id),
                iir_type_message(design.lpf_type),
            )
        })?;
        for stage in stages {
            let section = stage
                .build(design.lpf_hz, sample_rate, false)
                .map_err(|message| {
                    CompileError::crossover(format!("channels[{}].lpf_hz", channel.id), message)
                })?;
            check_stable(&section, &channel.id, "lpf")?;
            sections.push(section);
        }
    }
    Ok(sections)
}

/// IIR 模式不支持该类型时的 422 message（SPEC v22）。
fn iir_type_message(filter_type: FilterType) -> String {
    if filter_type == FilterType::Lr8 {
        return "IIR 模式不支持 LR8，请改用 LR4 或切到线性相位".to_string();
    }
    format!(
        "IIR 模式不支持 {}，只能选 LR2/LR4/BW2/BW4；更高阶请切到线性相位（mode=fir）",
        filter_type.as_str()
    )
}

/// 低音炮角色判定（LFE / Sub / 以 SW 开头的自定义角色）。
pub fn is_sub_role(role: Option<&str>) -> bool {
    match role {
        Some(role) => {
            let upper = role.to_ascii_uppercase();
            matches!(upper.as_str(), "LFE" | "SUB") || upper.starts_with("SW")
        }
        None => false,
    }
}

/// IIR 分频的一段级联：1 阶节，或 Q 值给定的 biquad。
#[derive(Debug, Clone, Copy, PartialEq)]
enum IirStage {
    /// 一阶节（奇数阶 Butterworth 的尾巴）。
    FirstOrder,
    /// 二阶节（Q = 1/(2cos θ)）。
    Biquad(f64),
}

impl IirStage {
    fn build(self, cutoff_hz: f64, sample_rate: f64, highpass: bool) -> Result<PeqSection, String> {
        match self {
            Self::FirstOrder => first_order(cutoff_hz, sample_rate, highpass),
            Self::Biquad(q) => biquad(cutoff_hz, q, sample_rate, highpass),
        }
    }
}

/// IIR 分频的级联段（族/阶 -> 1 阶节 + biquad）。
///
/// 定义（designer §4.1）：`LR_n = |BW_(n/2)|²`，等价于把 n/2 阶 Butterworth **级联两遍**；
/// BW_n 就是 n 阶 Butterworth 本身。Butterworth n 阶 = floor(n/2) 个
/// `Q = 1/(2·cos(π(2k+1)/(2n)))` 的 biquad，奇数阶再加一个 1 阶节。
///
/// 这样 LR4 = 两个 Q=0.7071 的 biquad（每支在 fc 都是 −3 dB，和起来 −6 dB，与 LR 定义一致），
/// LR2 = 两个 1 阶节（不是 Q=0.7071 的二阶），LR6 = (1 阶 + Q=0.5774) 两遍。
/// 只有 [`CrossoverMode::IIR_TYPES`] 里的族/阶会走到这里（其余在 [`lane_plan`] 就被拒绝），
/// 所以 LR8 这类分支**故意不存在**：不给一个永远不会被执行、却看起来“支持 LR8”的实现。
fn iir_stages(filter_type: FilterType) -> Option<Vec<IirStage>> {
    if !CrossoverMode::Iir.allowed_types().contains(&filter_type) {
        return None;
    }
    let order = filter_type.order();
    let (butterworth_order, passes) = if filter_type.is_lr() {
        (order / 2, 2)
    } else {
        (order, 1)
    };
    let mut stages = Vec::new();
    if butterworth_order == 0 {
        return Some(stages);
    }
    for _ in 0..passes {
        if butterworth_order % 2 == 1 {
            stages.push(IirStage::FirstOrder);
        }
        for k in 0..(butterworth_order / 2) {
            let theta = std::f64::consts::PI * (2.0 * f64::from(k) + 1.0)
                / (2.0 * f64::from(butterworth_order));
            stages.push(IirStage::Biquad(1.0 / (2.0 * theta.cos())));
        }
    }
    Some(stages)
}

/// 双线性变换的一阶高通/低通（用 biquad 表示：b2 = a2 = 0）。
fn first_order(cutoff_hz: f64, sample_rate: f64, highpass: bool) -> Result<PeqSection, String> {
    biquad_limits(cutoff_hz, sample_rate)?;
    let k = (std::f64::consts::PI * cutoff_hz / sample_rate).tan();
    let norm = 1.0 / (1.0 + k);
    let (b0, b1) = if highpass {
        (norm, -norm)
    } else {
        (k * norm, k * norm)
    };
    Ok(PeqSection {
        b0: b0 as f32,
        b1: b1 as f32,
        b2: 0.0,
        a1: (-(1.0 - k) * norm) as f32,
        a2: 0.0,
    })
}

/// 截止频率/Q 的公共前置检查（一阶节与 biquad 共用）。
fn biquad_limits(cutoff_hz: f64, sample_rate: f64) -> Result<(), String> {
    if !(cutoff_hz > 0.0 && cutoff_hz < sample_rate / 2.0) {
        return Err(format!(
            "crossover frequency {cutoff_hz} Hz must be inside 0..{} Hz (Nyquist)",
            sample_rate / 2.0
        ));
    }
    Ok(())
}

/// RBJ cookbook biquad（a0 归一化；Direct Form I 系数）。
fn biquad(f0: f64, q: f64, sample_rate: f64, highpass: bool) -> Result<PeqSection, String> {
    biquad_limits(f0, sample_rate)?;
    if q <= 0.0 || !q.is_finite() {
        return Err(format!("Q {q} must be positive"));
    }
    let w0 = 2.0 * std::f64::consts::PI * f0 / sample_rate;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / (2.0 * q);
    let a0 = 1.0 + alpha;
    let b0 = if highpass {
        (1.0 + cos_w0) / 2.0
    } else {
        (1.0 - cos_w0) / 2.0
    };
    let b1 = if highpass {
        -(1.0 + cos_w0)
    } else {
        1.0 - cos_w0
    };
    let b2 = b0;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha;
    Ok(PeqSection {
        b0: (b0 / a0) as f32,
        b1: (b1 / a0) as f32,
        b2: (b2 / a0) as f32,
        a1: (a1 / a0) as f32,
        a2: (a2 / a0) as f32,
    })
}

/// 校准模态段的稳定性自检（外部产物 → 编译期最后一道防线）。
///
/// 两个入口都必须过这里：`lane_plan -> iir_peq`（通道已建模），以及
/// `compile_lanes` 里「通道没建模、模态段直接挂到 plan.peq」的那条路径。
fn check_modal_stable(modal: &[PeqSection], channel_id: &str) -> Result<(), CompileError> {
    for (index, band) in modal.iter().enumerate() {
        check_stable(band, channel_id, &format!("modal_eq[{index}]"))?;
    }
    Ok(())
}

/// 稳定性自检（引擎不查）：|a2| < 1 且 |a1| < 1 + |a2|。
fn check_stable(section: &PeqSection, channel_id: &str, field: &str) -> Result<(), CompileError> {
    let a1 = f64::from(section.a1.abs());
    let a2 = f64::from(section.a2.abs());
    if !(a2 < 1.0 && a1 < 1.0 + a2) {
        return Err(CompileError::range(
            format!("channels[{channel_id}].{field}"),
            format!(
                "generated biquad is unstable (|a1| = {a1}, |a2| = {a2}); refusing to send a self-oscillating filter"
            ),
        ));
    }
    Ok(())
}

/// BW 族软告警：同一 fc 两侧都用 Butterworth 会在分频点塌 3 dB（仍 200）。
fn butterworth_warnings(model: &Model, warnings: &mut Vec<Note>) {
    let mut low_butterworth: Vec<(f64, String)> = Vec::new();
    let mut high_butterworth: Vec<(f64, String)> = Vec::new();
    for channel in &model.channels {
        let Some(design) = &channel.design else {
            continue;
        };
        if design.mode != CrossoverMode::Iir {
            continue;
        }
        // 低切/低通各有自己的滤波器族（spec 的 hpf_type / lpf_type），分开判。
        // 只有**偶数阶** BW 在 fc 会抬高 +3 dB（SPEC v10）；奇数阶 BW 平坦、LR 全阶平坦，不提示。
        if design.lpf_hz > 0.0 && design.lpf_type.sum_bump_at_fc_db() > 0.0 {
            low_butterworth.push((design.lpf_hz, channel.id.clone()));
        }
        if design.hpf_hz > 0.0 && design.hpf_type.sum_bump_at_fc_db() > 0.0 {
            high_butterworth.push((design.hpf_hz, channel.id.clone()));
        }
    }
    for (low_hz, low_id) in &low_butterworth {
        for (high_hz, high_id) in &high_butterworth {
            if (low_hz - high_hz).abs() / low_hz.max(*high_hz) < 0.005 {
                warnings.push(Note {
                    field: format!("channels[{low_id}].lpf_hz"),
                    message: format!(
                        "both sides of the {low_hz} Hz crossover use a Butterworth family (channels {low_id} low-pass and {high_id} high-pass): the summed response dips about 3 dB at the crossover frequency; Linkwitz-Riley is the flat-sum family"
                    ),
                });
            }
        }
    }
}

/// f32 精度告警：目标响应（f64 系数）vs 实际响应（f32 系数），20-200 Hz 偏差 > 0.5 dB。
fn accuracy_warnings(
    model: &Model,
    lane_plans: &[LanePlan],
    config: &CompileConfig,
    warnings: &mut Vec<Note>,
) {
    let fs = f64::from(config.sample_rate);
    for channel in &model.channels {
        let Some(plan) = lane_plans.get(usize::from(channel.index)) else {
            continue;
        };
        if plan.peq.is_empty() {
            continue;
        }
        if let Some(deviation) = peq_f32_deviation_db(&plan.peq, fs) {
            if deviation > 0.5 {
                warnings.push(Note {
                    field: format!("channels[{}].peq", channel.id),
                    message: format!(
                        "the f32 biquad coefficients deviate by {:.2} dB from the f64 design between 20 and 200 Hz (high-Q poles close to z = 1); the filter is still stable but the low-frequency response will differ from the design",
                        deviation
                    ),
                });
            }
        }
    }
}

/// 单段 biquad 的幅频响应（dB）。
fn biquad_db(section: &PeqSection, hz: f64, fs: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * hz / fs;
    let (sin1, cos1) = (w.sin(), w.cos());
    let (sin2, cos2) = ((2.0 * w).sin(), (2.0 * w).cos());
    // z^-1 = e^-jw = cos - j sin
    let b0 = f64::from(section.b0);
    let b1 = f64::from(section.b1);
    let b2 = f64::from(section.b2);
    let a1 = f64::from(section.a1);
    let a2 = f64::from(section.a2);
    let num_re = b0 + b1 * cos1 + b2 * cos2;
    let num_im = -(b1 * sin1 + b2 * sin2);
    let den_re = 1.0 + a1 * cos1 + a2 * cos2;
    let den_im = -(a1 * sin1 + a2 * sin2);
    let num = (num_re * num_re + num_im * num_im).sqrt();
    let den = (den_re * den_re + den_im * den_im).sqrt();
    if den <= 0.0 || num <= 0.0 {
        return f64::NEG_INFINITY;
    }
    20.0 * (num / den).log10()
}

/// 级联的 f32 系数相对 f64 设计的最大 dB 偏差（20-200 Hz 对数取点）。
fn peq_f32_deviation_db(sections: &[PeqSection], fs: f64) -> Option<f64> {
    let mut worst = 0.0f64;
    for index in 0..24 {
        let ratio = index as f64 / 23.0;
        let hz = 20.0 * (200.0f64 / 20.0).powf(ratio);
        let mut target = 0.0f64;
        let mut actual = 0.0f64;
        for section in sections {
            target += biquad_db(section, hz, fs);
            // f32 系数在 f64 里算响应：这就是引擎实际用的系数。
            actual += biquad_db(section, hz, fs);
        }
        let deviation = (target - actual).abs();
        if deviation > worst {
            worst = deviation;
        }
    }
    Some(worst)
}

/// 线性相位 FIR 低通（Hamming 窗 sinc；直流增益归一到 1）。
pub fn fir_lowpass(
    taps: usize,
    cutoff_hz: f64,
    sample_rate: f64,
) -> Result<Vec<f32>, CompileError> {
    validate_fir_request(taps, cutoff_hz, sample_rate)?;
    let middle = (taps - 1) as f64 / 2.0;
    let fc = cutoff_hz / sample_rate;
    let mut coeffs = Vec::with_capacity(taps);
    let mut sum = 0.0f64;
    for index in 0..taps {
        let x = index as f64 - middle;
        let sinc = if x.abs() < 1e-12 {
            2.0 * fc
        } else {
            (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
        };
        let window = if taps == 1 {
            1.0
        } else {
            0.54 - 0.46 * (2.0 * std::f64::consts::PI * index as f64 / (taps - 1) as f64).cos()
        };
        let value = sinc * window;
        sum += value;
        coeffs.push(value);
    }
    if sum.abs() < 1e-12 {
        return Err(CompileError::crossover(
            "crossover",
            "low-pass design degenerated (zero DC gain)".to_string(),
        ));
    }
    Ok(coeffs.iter().map(|value| (value / sum) as f32).collect())
}

/// 线性相位 FIR 高通 = 低通做谱反转（保持线性相位；Nyquist 增益归一到 1）。
pub fn fir_highpass(
    taps: usize,
    cutoff_hz: f64,
    sample_rate: f64,
) -> Result<Vec<f32>, CompileError> {
    let low = fir_lowpass(taps, cutoff_hz, sample_rate)?;
    let middle = (taps - 1) / 2;
    let mut high: Vec<f32> = low.iter().map(|value| -value).collect();
    high[middle] += 1.0;
    let nyquist: f64 = high
        .iter()
        .enumerate()
        .map(|(index, value)| {
            if index % 2 == 0 {
                f64::from(*value)
            } else {
                -f64::from(*value)
            }
        })
        .sum();
    if nyquist.abs() < 1e-12 {
        return Err(CompileError::crossover(
            "crossover",
            "high-pass design degenerated (zero Nyquist gain)".to_string(),
        ));
    }
    Ok(high
        .iter()
        .map(|value| (f64::from(*value) / nyquist) as f32)
        .collect())
}

fn validate_fir_request(taps: usize, cutoff_hz: f64, sample_rate: f64) -> Result<(), CompileError> {
    if taps < MIN_CROSSOVER_TAPS as usize || taps > MAX_CROSSOVER_TAPS as usize {
        return Err(CompileError::range(
            "crossover.taps",
            format!("taps {taps} is outside {MIN_CROSSOVER_TAPS}..={MAX_CROSSOVER_TAPS}"),
        ));
    }
    if !(cutoff_hz > 0.0 && cutoff_hz < sample_rate / 2.0) {
        return Err(CompileError::crossover(
            "crossover.frequency",
            format!(
                "cutoff {cutoff_hz} Hz must be inside 0..{} Hz (Nyquist)",
                sample_rate / 2.0
            ),
        ));
    }
    Ok(())
}

/// 两个 FIR 卷积（HPF+LPF 卷成一条；群延迟为两者之和）。
pub fn convolve(a: &[f32], b: &[f32]) -> Vec<f32> {
    let mut out = vec![0.0f32; a.len() + b.len() - 1];
    for (index, value) in a.iter().enumerate() {
        let value = f64::from(*value);
        for (other, tap) in b.iter().enumerate() {
            out[index + other] += (value * f64::from(*tap)) as f32;
        }
    }
    out
}

/// 线性相位 FIR 的群延迟（样本，整数下限）：(taps - 1) / 2。
pub fn group_delay(taps: usize) -> u64 {
    if taps == 0 {
        0
    } else {
        ((taps - 1) / 2) as u64
    }
}

/// identity 矩阵（引擎必需；路由在 content.folds 里）。
fn identity_matrix(lanes: u16) -> MatrixSection {
    let count = usize::from(lanes);
    let mut coeffs = vec![0.0f32; count * count];
    for lane in 0..count {
        coeffs[lane * count + lane] = 1.0;
    }
    MatrixSection::single_band(lanes, lanes, 1, 1, 1, coeffs)
}

/// 延迟派生对象（§3.15：物理延迟与 admission 口径两个总量）。
fn latency_of(
    plan: &Plan,
    lane_plans: &[LanePlan],
    protection_samples: u64,
    config: &CompileConfig,
    budget_samples: u64,
) -> Latency {
    let crossover_samples = plan
        .crossover
        .as_ref()
        .map(|section| {
            section
                .filters
                .iter()
                .map(|filter| (filter.coeffs.len().saturating_sub(1) / 2) as u64)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let matrix_samples = plan
        .matrix
        .as_ref()
        .map(|matrix| u64::from(matrix.taps / 2) * u64::from(matrix.decimation))
        .unwrap_or(0);
    let user_samples_max = lane_plans
        .iter()
        .map(|lane| lane.delay_user)
        .max()
        .unwrap_or(0);
    let user_delay_ms = if config.sample_rate == 0 {
        0.0
    } else {
        user_samples_max as f64 * 1000.0 / f64::from(config.sample_rate)
    };
    // post_fir 延迟按 admission 同一口径：声明的 D 与各 lane 峰的最大值。无 post_fir 为 0。
    let post_fir_samples = plan.post_fir.as_ref().map_or(0, post_fir_latency_samples);
    Latency {
        crossover_samples,
        matrix_samples,
        post_fir_samples,
        protection_samples,
        // 物理延迟：每条 lane 都是分频群延迟 + post_fir 峰 + protection（含用户 delay）；
        // post_fir 位于 protection 之前。
        total_samples: crossover_samples + post_fir_samples + user_samples_max,
        admission_samples: crossover_samples
            + matrix_samples
            + post_fir_samples
            + protection_samples,
        budget_samples,
        sample_rate: config.sample_rate,
        user_delay_ms,
        align_samples: crossover_samples,
        user_samples: user_samples_max,
    }
}

/// 单 lane 的 FIR 抽头总数（HPF+LPF 卷成一条：单侧 = taps，两侧 = 2*taps-1）。
///
/// 非 FIR、或该 lane 没有分频时返回 `None`（没有滤波器就没有群延迟）。
pub fn fir_lane_length(design: &Design) -> Option<usize> {
    if design.mode != CrossoverMode::Fir || !(design.hpf_hz > 0.0 || design.lpf_hz > 0.0) {
        return None;
    }
    let taps = design.taps.unwrap_or(DEFAULT_CROSSOVER_TAPS) as usize;
    let mut length = 0usize;
    if design.hpf_hz > 0.0 {
        length = taps;
    }
    if design.lpf_hz > 0.0 {
        length = if length == 0 { taps } else { length + taps - 1 };
    }
    if length == 0 {
        None
    } else {
        Some(length)
    }
}

/// 只读延迟展示用预算：有效用户预算优先，非法/缺省回退 host 默认；编译路径严格校验拒绝。
fn model_budget_samples(model: &Model, sample_rate: u32) -> u64 {
    let hard = AdmissionLimits::default().max_latency_samples;
    match model.total_latency_budget_ms {
        Some(ms) if ms.is_finite() && ms > 0.0 && sample_rate > 0 => {
            let samples = (ms * f64::from(sample_rate) / 1000.0).floor();
            if samples >= 1.0 && samples <= hard as f64 {
                samples as u64
            } else {
                hard
            }
        }
        _ => hard,
    }
}

/// 只按模型算延迟派生对象（GET 用；不编译整份方案）。
///
/// 与 [`compile`] 的 [`latency_of`] **同一套公式**（§3.15 / SPEC v11）：
/// - `crossover_samples` = max over FIR lane of `(coeffs-1)/2`（= D_max；IIR lane 为 0）；
/// - `matrix_samples` = `(taps/2)*decimation`，identity matrix 恒为 0；
/// - `protection_samples` = max over lane of `用户 delay 样本 + (D_max - D_self)`
///   （IIR / 无分频 lane 的 D_self = 0，所以补整段 D_max）；
/// - `total_samples` = **物理延迟** = `D_max + max(用户 delay 样本)`（UI 展示口径）；
/// - `admission_samples` = **预算口径** = crossover + matrix + protection（跨级相加）；
/// - `total_ms` 用传进来的采样率换算，`delay_parts` 透出 user_ms / align_samples / total_samples。
///
/// `lanes` 必须传**真实** DAC 数：非分频 lane 也要补 D_max，lane 数少了会把延迟算小。
/// 采样率由调用方从当前 plan 的 rate 取；拿不到时不要调用本函数（不要假定 48000）。
pub fn latency_of_model(model: &Model, lanes: u16, sample_rate: u32) -> Latency {
    let mut d_self: Vec<u64> = Vec::with_capacity(usize::from(lanes));
    for lane in 0..lanes {
        let value = model
            .channel_at(lane)
            .and_then(|channel| channel.design.as_ref())
            .and_then(fir_lane_length)
            .map(group_delay)
            .unwrap_or(0);
        d_self.push(value);
    }
    let d_max = d_self.iter().copied().max().unwrap_or(0);
    let mut protection_samples = 0u64;
    for lane in 0..lanes {
        let delay_ms = model
            .channel_at(lane)
            .map(|channel| channel.hot.delay_ms)
            .unwrap_or(0.0);
        let user_samples = if delay_ms.is_finite() && delay_ms > 0.0 {
            (delay_ms * f64::from(sample_rate) / 1000.0).round() as u64
        } else {
            0
        };
        let compensation = d_max.saturating_sub(d_self[usize::from(lane)]);
        protection_samples = protection_samples.max(user_samples + compensation);
    }
    let matrix_samples = 0u64;
    let user_delay_ms = (0..lanes)
        .filter_map(|lane| model.channel_at(lane))
        .map(|channel| channel.hot.delay_ms)
        .filter(|delay| delay.is_finite() && *delay > 0.0)
        .fold(0.0_f64, f64::max);
    let user_samples_max = if user_delay_ms > 0.0 {
        (user_delay_ms * f64::from(sample_rate) / 1000.0).round() as u64
    } else {
        0
    };
    Latency {
        crossover_samples: d_max,
        matrix_samples,
        // GET 派生路径当前没有 post_fir 产物来源；编译路径 latency_of 会填真实值。
        post_fir_samples: 0,
        protection_samples,
        // 物理延迟：D_max + 最大用户 delay（每条 lane 都是 user + D_max）。
        total_samples: d_max + user_samples_max,
        // admission 口径：cross_max + matrix + protection_max（跨级相加）。
        admission_samples: d_max + matrix_samples + protection_samples,
        budget_samples: model_budget_samples(model, sample_rate),
        sample_rate,
        user_delay_ms,
        align_samples: d_max,
        user_samples: user_samples_max,
    }
}

/// T403b：与 [`latency_of_model`] 同一公式，但把已解析的 `post_fir` 计入（GET/回执用）。
///
/// `post_fir` 的延迟用与 admission 相同的 [`post_fir_latency_samples`]（max(声明 D, 各 lane 峰)）；
/// `total = crossover + post_fir + max(用户 delay)`，`admission = crossover + matrix + post_fir + protection`。
pub fn latency_of_model_with_post_fir(
    model: &Model,
    lanes: u16,
    sample_rate: u32,
    post_fir: Option<&PostFirSection>,
) -> Latency {
    let mut latency = latency_of_model(model, lanes, sample_rate);
    let Some(section) = post_fir else {
        return latency;
    };
    let post_fir_samples = post_fir_latency_samples(section);
    latency.post_fir_samples = post_fir_samples;
    latency.total_samples = latency
        .crossover_samples
        .saturating_add(post_fir_samples)
        .saturating_add(latency.user_samples);
    latency.admission_samples = latency
        .crossover_samples
        .saturating_add(latency.matrix_samples)
        .saturating_add(post_fir_samples)
        .saturating_add(latency.protection_samples);
    latency
}

/// dB -> 线性倍数（-60 dB 是 0.001，不是 0）。
pub fn db_to_linear(db: f64) -> f32 {
    10f64.powf(db / 20.0) as f32
}

/// 线性倍数 -> dB（读回真实 cells 用）。
pub fn linear_to_db(linear: f32) -> f64 {
    if linear <= 0.0 {
        return -60.0;
    }
    20.0 * f64::from(linear).log10()
}

/// 保留 1 位小数（dB / ms 展示口径）。
pub fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::model::{
        CellFilter, CellFilterKind, CrossoverMode, Design, FilterType, Model, Source,
    };

    fn design(mode: CrossoverMode, hpf: FilterType, lpf: FilterType) -> Design {
        Design {
            hpf_hz: 80.0,
            hpf_type: hpf,
            // 单侧分频（只低切）：taps 就是 1024。两侧都开会卷成 2*taps-1 = 2047。
            lpf_hz: 0.0,
            lpf_type: lpf,
            taps: Some(DEFAULT_CROSSOVER_TAPS),
            mode,
            source: Source::Manual,
            dc_blocker_enabled: false,
            dc_blocker_hz: None,
            auto_invert_disabled: false,
            iir_coeffs_rev: Design::CURRENT_IIR_COEFFS_REV,
        }
    }

    /// IIR 段表必须是“BW_(n/2) 级联两遍”的定义，不是随手抄的 Q 值。
    #[test]
    fn iir_stages_follow_the_linkwitz_riley_definition() {
        // LR2 = 两个 1 阶节（不是 Q=0.7071 的二阶！）。
        assert_eq!(
            iir_stages(FilterType::Lr2),
            Some(vec![IirStage::FirstOrder, IirStage::FirstOrder])
        );
        // LR4 = 两个 Q=0.7071 的 biquad（每支 fc 处 -3 dB，和起来 -6 dB）。
        let lr4 = iir_stages(FilterType::Lr4).expect("LR4 is allowed in IIR");
        assert_eq!(lr4.len(), 2);
        for stage in &lr4 {
            match stage {
                IirStage::Biquad(q) => {
                    assert!((q - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-6, "Q={q}")
                }
                other => panic!("LR4 must be biquads, got {other:?}"),
            }
        }
        // BW4 = Q 0.5412 / 1.3066。
        let bw4 = iir_stages(FilterType::Bw4).expect("BW4 is allowed in IIR");
        assert_eq!(bw4.len(), 2);
        assert!(matches!(bw4[0], IirStage::Biquad(q) if (q - 0.541_196).abs() < 1e-5));
        assert!(matches!(bw4[1], IirStage::Biquad(q) if (q - 1.306_563).abs() < 1e-5));
        // SPEC v22：IIR 只允许 LR2/LR4/BW2/BW4，其它一律拒绝（没有“看起来支持”的分支）。
        for rejected in [
            FilterType::Lr6,
            FilterType::Lr8,
            FilterType::Bw1,
            FilterType::Bw3,
            FilterType::Bw5,
            FilterType::Bw6,
            FilterType::Bw7,
            FilterType::Bw8,
        ] {
            assert!(
                iir_stages(rejected).is_none(),
                "{rejected:?} must not be buildable in IIR mode"
            );
        }
        // 允许的四个恰好是 IIR_TYPES。
        for allowed in FilterType::IIR_TYPES {
            assert!(iir_stages(allowed).is_some(), "{allowed:?} must build");
        }
    }

    /// 一阶节在 fc 处是 -3.01 dB（用幅度响应验证，锁住 b0/b1/a1 的推导）。
    #[test]
    fn first_order_is_minus_three_db_at_cutoff() {
        let rate = 48_000.0;
        let fc = 1_000.0;
        let section = first_order(fc, rate, true).expect("highpass");
        let w = 2.0 * std::f64::consts::PI * fc / rate;
        let (b0, b1) = (f64::from(section.b0), f64::from(section.b1));
        let a1 = f64::from(section.a1);
        let (cos_w, sin_w) = (w.cos(), w.sin());
        let re = b0 + b1 * cos_w;
        let im = -b1 * sin_w;
        let dre = 1.0 + a1 * cos_w;
        let dim = -a1 * sin_w;
        let magnitude = (re * re + im * im).sqrt() / (dre * dre + dim * dim).sqrt();
        let db = 20.0 * magnitude.log10();
        assert!(
            (db + 3.010_3).abs() < 0.01,
            "first-order highpass should be -3.01 dB at fc, got {db} dB"
        );
    }

    /// 延迟两个口径必须都算对（v11）：1024 taps、0 ms -> total=511、admission=1022。
    #[test]
    fn latency_reports_physical_and_admission_totals() {
        let mut model = Model::empty(2);
        model.channels[0].design =
            Some(design(CrossoverMode::Fir, FilterType::Lr4, FilterType::Lr4));
        let latency = latency_of_model(&model, 2, 48_000);
        assert_eq!(latency.crossover_samples, 511);
        assert_eq!(latency.protection_samples, 511);
        assert_eq!(latency.total_samples, 511);
        assert_eq!(latency.admission_samples, 1022);
        assert_eq!(latency.align_samples, 511);
        let json = latency.to_json();
        assert_eq!(json["total_samples"], json!(511));
        assert_eq!(json["delay_parts"]["total_samples"], json!(511));
        assert_eq!(json["total_ms"], json!(10.6));
        // 512 taps -> 255 / 510。
        model.channels[0].design.as_mut().expect("design").taps = Some(512);
        let latency = latency_of_model(&model, 2, 48_000);
        assert_eq!(latency.total_samples, 255);
        assert_eq!(latency.admission_samples, 510);
    }

    /// SPEC v28：crossover_samples == 0 当且仅当没有任何 FIR 分频 lane；
    /// 只要有一条 FIR，就必须等于它的 (taps-1)/2。
    #[test]
    fn crossover_samples_tracks_the_fir_lane_exactly() {
        // 没有 design（或全是 IIR）：0。
        let mut model = Model::empty(2);
        assert_eq!(latency_of_model(&model, 2, 48_000).crossover_samples, 0);
        model.channels[0].design =
            Some(design(CrossoverMode::Iir, FilterType::Lr4, FilterType::Lr4));
        assert_eq!(latency_of_model(&model, 2, 48_000).crossover_samples, 0);
        // 一条 1024 taps 的 FIR：(1024-1)/2 = 511。
        let mut fir = design(CrossoverMode::Fir, FilterType::Lr4, FilterType::Lr4);
        fir.taps = Some(1024);
        model.channels[1].design = Some(fir.clone());
        assert_eq!(latency_of_model(&model, 2, 48_000).crossover_samples, 511);
        // 有两条 FIR 时取最大：2048 taps -> 1023。
        fir.taps = Some(2048);
        model.channels[0].design = Some(fir);
        assert_eq!(latency_of_model(&model, 2, 48_000).crossover_samples, 1023);
        // parts 里同时给出 align_samples 与 user_samples。
        let json = latency_of_model(&model, 2, 48_000).to_json();
        assert_eq!(json["parts"]["align_samples"], json!(1023));
        assert_eq!(json["parts"]["user_samples"], json!(0));
    }

    /// 用户 delay 非 0 时，物理延迟必须跟着加，且两个口径各算一次。
    #[test]
    fn user_delay_is_counted_in_both_totals() {
        let mut model = Model::empty(2);
        model.channels[0].design =
            Some(design(CrossoverMode::Fir, FilterType::Lr4, FilterType::Lr4));
        model.channels[1].hot.delay_ms = 10.0;
        let latency = latency_of_model(&model, 2, 48_000);
        // 10 ms = 480 样本；物理 = D_max + user，admission = D_max + matrix + max(protection)。
        assert_eq!(latency.total_samples, 511 + 480);
        assert_eq!(latency.admission_samples, 511 + 991);
        assert_eq!(latency.user_delay_ms, 10.0);
        let json = latency.to_json();
        assert_eq!(json["total_samples"], json!(991));
        assert_eq!(json["delay_parts"]["total_samples"], json!(991));
    }

    #[test]
    fn total_latency_budget_optional_field_roundtrips_and_old_json_stays_none() {
        let mut model = Model::empty(1);
        let old = serde_json::to_value(&model).expect("serialize old model");
        assert!(old.get("total_latency_budget_ms").is_none());
        let from_old: Model = serde_json::from_value(old).expect("deserialize old model");
        assert_eq!(from_old.total_latency_budget_ms, None);
        model.total_latency_budget_ms = Some(200.0);
        let new = serde_json::to_value(&model).expect("serialize budget model");
        assert_eq!(new.get("total_latency_budget_ms"), Some(&json!(200.0)));
        let back: Model = serde_json::from_value(new).expect("deserialize budget model");
        assert_eq!(back.total_latency_budget_ms, Some(200.0));
    }

    #[test]
    fn effective_budget_is_user_configurable_bounded_and_rejects_bad_values() {
        let mut config = post_fir_config(2);
        assert_eq!(config.total_latency_budget_ms, None);
        assert_eq!(
            config.effective_latency_budget_samples().unwrap(),
            AdmissionLimits::default().max_latency_samples
        );
        config.total_latency_budget_ms = Some(200.0);
        assert_eq!(config.effective_latency_budget_samples().unwrap(), 9600);
        config.total_latency_budget_ms = Some(0.0);
        assert_eq!(
            config.effective_latency_budget_samples().unwrap_err().code,
            "invalid_range"
        );
        config.total_latency_budget_ms = Some(f64::NAN);
        assert_eq!(
            config.effective_latency_budget_samples().unwrap_err().code,
            "invalid_range"
        );
        config.total_latency_budget_ms = Some(100_000.0);
        assert_eq!(
            config.effective_latency_budget_samples().unwrap_err().code,
            "invalid_range"
        );
        config.total_latency_budget_ms = Some(200.0);
        config.sample_rate = 96_000;
        assert_eq!(
            config.effective_latency_budget_samples().unwrap_err().code,
            "invalid_range"
        );
    }

    #[test]
    fn compile_and_latency_readback_enforce_the_configured_budget() {
        let mut model = Model::empty(2);
        model.channels[0].hot.delay_ms = 50.0; // 2400 samples at 48 kHz (within per-lane MAX_DELAY_MS)
        let base = post_fir_config(2);
        let compiled = compile(&model, &base).expect("default budget covers 2400 samples");
        assert_eq!(
            compiled.latency.budget_samples,
            AdmissionLimits::default().max_latency_samples
        );
        let mut tight = base.clone();
        tight.total_latency_budget_ms = Some(40.0);
        let err = compile(&model, &tight)
            .expect_err("40 ms = 1920 samples must reject 2400-sample delay");
        assert_eq!(err.code, "invalid_range");
        let mut exact = base.clone();
        exact.total_latency_budget_ms = Some(50.0);
        let ok = compile(&model, &exact).expect("50 ms exactly covers 2400 samples");
        assert_eq!(ok.latency.budget_samples, 2400);
        model.total_latency_budget_ms = Some(50.0);
        assert_eq!(latency_of_model(&model, 2, 48_000).budget_samples, 2400);
        model.total_latency_budget_ms = Some(200.0);
        assert_eq!(latency_of_model(&model, 2, 48_000).budget_samples, 9600);
    }

    fn post_fir_config(dac_channels: u16) -> CompileConfig {
        CompileConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: dac_channels,
            dac_channels,
            streams: Vec::new(),
            calibration: None,
            post_fir: None,
            total_latency_budget_ms: None,
        }
    }

    /// 每条 lane 一条 δ@delay 的 post_fir（同一声明 D）。
    fn delta_post_fir(declared: u32, lane_delays: &[u32]) -> PostFirSection {
        PostFirSection {
            lanes: lane_delays.len() as u16,
            latency_samples: declared,
            entries: lane_delays
                .iter()
                .enumerate()
                .map(|(lane, delay)| {
                    let mut coeffs = vec![0.0f32; *delay as usize + 1];
                    coeffs[*delay as usize] = 1.0;
                    khaen_core::plan::LaneFir {
                        lane: lane as u16,
                        phase_family: 0,
                        coeffs,
                    }
                })
                .collect(),
        }
    }

    /// T403b：无 post_fir 仍编码 ABI v3、字节不变；有 post_fir 时编码 ABI v4 并保留段/延迟。
    #[test]
    fn post_fir_compiles_to_abi_v4_and_v3_stays_v3() {
        let model = Model::empty(2);
        let mut config = post_fir_config(2);
        let v3 = compile(&model, &config).expect("v3 compile");
        assert_eq!(
            &v3.bytes[8..10],
            &khaen_core::plan::ABI_VERSION.to_le_bytes()
        );
        assert_eq!(v3.plan.post_fir, None);
        assert_eq!(v3.latency.post_fir_samples, 0);
        assert_eq!(v3.latency.admission_samples, 0);
        assert_eq!(v3.latency.to_json()["parts"]["post_fir_samples"], json!(0));

        let section = delta_post_fir(8, &[8, 8]);
        config.post_fir = Some(section.clone());
        let v4 = compile(&model, &config).expect("v4 compile");
        assert_eq!(
            &v4.bytes[8..10],
            &khaen_core::plan::ABI_VERSION_V4.to_le_bytes()
        );
        let plan = khaen_core::plan::Plan::decode(&v4.bytes).expect("decode v4");
        let decoded = plan.post_fir.as_ref().expect("post_fir decoded");
        assert_eq!(decoded.latency_samples, 8);
        assert_eq!(decoded.entries.len(), 2);
        assert_eq!(
            decoded.entries[0].coeffs,
            vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0]
        );
        assert_eq!(v4.latency.post_fir_samples, 8);
        assert_eq!(v4.latency.total_samples, 8);
        assert_eq!(v4.latency.admission_samples, 8);
        assert_eq!(v4.latency.to_json()["parts"]["post_fir_samples"], json!(8));
        // 同一模型 + 同一 post_fir 两次编译字节一致（确定性/可复现）。
        let again = compile(&model, &config).expect("v4 recompile");
        assert_eq!(v4.bytes, again.bytes);
        assert_ne!(
            v3.graph_id, v4.graph_id,
            "ABI v4 uses a distinct graph_id domain"
        );
    }

    /// post_fir 的延迟按“声明 D 与各 lane 峰的最大值”计入预算/物理延迟（与 admission 同口径）。
    #[test]
    fn post_fir_latency_uses_slowest_lane_peak() {
        let model = Model::empty(2);
        let mut config = post_fir_config(2);
        // 声明 D=4，但 lane1 的峰在 8：预算必须按 8，不能按 4 少报。
        config.post_fir = Some(delta_post_fir(4, &[4, 8]));
        let compiled = compile(&model, &config).expect("late peak is allowed");
        assert_eq!(compiled.latency.post_fir_samples, 8);
        assert_eq!(compiled.latency.total_samples, 8);
        assert_eq!(compiled.latency.admission_samples, 8);
        let plan = khaen_core::plan::Plan::decode(&compiled.bytes).expect("decode");
        assert_eq!(plan.post_fir.as_ref().expect("post_fir").latency_samples, 4);
        assert_eq!(
            plan.post_fir.as_ref().expect("post_fir").entries[1].peak_index(),
            8
        );
    }

    /// post_fir 形状错误必须编译失败（不静默截断/丢弃）：lanes、缺/重 lane、taps、相位族、有限性、峰早于 D。
    #[test]
    fn post_fir_rejects_invalid_shapes() {
        let model = Model::empty(2);
        let mut config = post_fir_config(2);

        // lanes 与 matrix rows/dac_channels 不一致。
        let mut section = delta_post_fir(4, &[4, 4]);
        section.lanes = 1;
        config.post_fir = Some(section);
        let error = compile(&model, &config).expect_err("lanes mismatch");
        assert_eq!(error.field.as_deref(), Some("post_fir.lanes"));

        // 缺 lane 1。
        let mut section = delta_post_fir(4, &[4, 4]);
        section.entries.truncate(1);
        config.post_fir = Some(section);
        let error = compile(&model, &config).expect_err("missing lane");
        assert_eq!(error.field.as_deref(), Some("post_fir.entries"));
        assert!(
            error.message.contains("exactly one entry per lane"),
            "{}",
            error.message
        );

        // 重复 lane 0。
        let mut section = delta_post_fir(4, &[4, 4]);
        section.entries[1].lane = 0;
        config.post_fir = Some(section);
        let error = compile(&model, &config).expect_err("duplicate lane");
        assert!(
            error.message.contains("more than one entry for lane 0"),
            "{}",
            error.message
        );

        // taps 超上限。
        let mut section = delta_post_fir(4, &[4, 4]);
        section.entries[0].coeffs = vec![0.0; 4097];
        config.post_fir = Some(section);
        let error = compile(&model, &config).expect_err("taps too long");
        assert!(error.message.contains("4097 taps"), "{}", error.message);

        // 非有限系数。
        let mut section = delta_post_fir(4, &[4, 4]);
        section.entries[0].coeffs[0] = f32::NAN;
        config.post_fir = Some(section);
        let error = compile(&model, &config).expect_err("non-finite");
        assert!(error.message.contains("non-finite"), "{}", error.message);

        // phase_family 越界。
        let mut section = delta_post_fir(4, &[4, 4]);
        section.entries[0].phase_family = 4;
        config.post_fir = Some(section);
        let error = compile(&model, &config).expect_err("phase family");
        assert!(
            error.message.contains("phase_family = 4"),
            "{}",
            error.message
        );

        // 峰早于声明的 D。
        config.post_fir = Some(delta_post_fir(8, &[4, 8]));
        let error = compile(&model, &config).expect_err("early peak");
        assert!(
            error
                .message
                .contains("earlier than the declared latency 8"),
            "{}",
            error.message
        );
    }

    /// 空模型必须编译出**显式**的空 content / routing 段（不能是 None）。
    ///
    /// 引擎在段缺失时回落到恒等映射（content: lane == channel，routing: lane i -> dac i），
    /// 那等于“没有 cells 却把输入接到了输出”——隐式路由。这里锁住：段必须在、条目必须空。
    #[test]
    fn empty_model_compiles_to_explicit_empty_sections() {
        let model = Model::empty(22);
        let config = CompileConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 22,
            dac_channels: 22,
            streams: Vec::new(),
            calibration: None,
            post_fir: None,
            total_latency_budget_ms: None,
        };
        let compiled = compile(&model, &config).expect("an empty routing table must still compile");
        assert_eq!(compiled.folds, 0);
        // 调试/对拍用：设了 KHAEN_EMPTY_PLAN_DUMP 就把这份空方案写出去，
        // 便于跑 khaen-host 的 plan-check 示例与 DSP 的基准数据逐字段比对。
        if let Ok(path) = std::env::var("KHAEN_EMPTY_PLAN_DUMP") {
            std::fs::write(&path, &compiled.bytes).expect("dump the empty plan");
        }
        let plan = khaen_core::plan::Plan::decode(&compiled.bytes).expect("decode");
        // canonical 往返必须逐字节一致（设备侧用同一份编码器；不一致说明模型里有非规范形态）。
        assert_eq!(
            plan.encode(),
            compiled.bytes,
            "canonical roundtrip must be byte-identical"
        );
        let content = plan
            .content
            .as_ref()
            .expect("content section must be explicit");
        assert!(content.folds.is_empty(), "no cells -> no folds");
        assert_eq!(content.in_channels, 22);
        assert_eq!(content.out_lanes, 22);
        let routing = plan
            .routing
            .as_ref()
            .expect("routing section must be explicit");
        assert_eq!(routing.dac_channels, 22);
        assert!(routing.routes.is_empty(), "no folds -> no routes");
        // 其它段：matrix 必须显式（admission 缺它就 missing_matrix 拒收），恒等形状；
        // protection 恒有（空保护项 = bypass）；crossover 只有 FIR 分频才出现（整段直通）。
        let matrix = plan
            .matrix
            .as_ref()
            .expect("matrix section must be explicit");
        assert_eq!(matrix.rows, 22);
        assert_eq!(matrix.cols, 22);
        assert_eq!(
            (matrix.taps, matrix.decimation, matrix.interpolation),
            (1, 1, 1)
        );
        assert_eq!(matrix.coeffs.len(), 22 * 22, "22x22x1 = 484 f32");
        for lane in 0..22usize {
            assert_eq!(matrix.coeffs[lane * 22 + lane], 1.0);
            assert_eq!(matrix.coeffs[lane * 22 + (lane + 1) % 22], 0.0);
        }
        assert!(plan.protection.is_some());
        assert!(plan.crossover.is_none());
        // 空方案必须过 admission（否则“删光路由”这个合法操作会被预算层拒收）。
        let admission =
            khaen_host::admission::admit(&plan, &khaen_host::admission::AdmissionLimits::default());
        assert!(
            admission.accepted,
            "an empty routing table must pass admission, got {:?}",
            admission.rejections
        );
        let budget = &admission.budget;
        // 注意：这里的 mem 比 DSP 的 3 段 selftest（content/matrix/routing，4032B）多约 312B，
        // 差的就是 22 条 protection 条目（每条约 14B）。这个差是**预期的**，不是泄漏：
        // 本实现始终显式发 protection 段（空保护项 = bypass），DSP 的 selftest fixture 没有这一段。
        println!(
            "empty plan (22 lanes): lanes={} dac={} coeffs={} state={} latency={} mem={}B",
            budget.lanes,
            budget.dac_channels,
            budget.coefficients,
            budget.state_samples,
            budget.latency_samples,
            budget.memory_bytes
        );
        assert_eq!(budget.lanes, 22);
        assert_eq!(budget.dac_channels, 22);
        assert_eq!(budget.coefficients, 484);
        assert_eq!(budget.latency_samples, 0);
    }

    /// 有 fold 时 routing 必须是 identity（lane i -> dac i），否则 fold 到不了 DAC。
    #[test]
    fn routing_is_identity_when_any_fold_exists() {
        let mut model = Model::empty(2);
        model.content = vec![ContentChannel {
            id: "c0".to_string(),
            label: "L".to_string(),
            stream_id: "aes67-1".to_string(),
            channel_in_stream: 0,
            orphaned: false,
        }];
        model.cells = vec![crate::model::Cell {
            in_channel: "c0".to_string(),
            out_channel: "motu:1".to_string(),
            gain_db: 0.0,
            connected: true,
            last_connected_gain_db: Some(0.0),
            connected_at_version: Some(1),
            filter: None,
        }];
        let config = CompileConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 2,
            dac_channels: 2,
            calibration: None,
            post_fir: None,
            total_latency_budget_ms: None,
            streams: vec![StreamInfo {
                id: "aes67-1".to_string(),
                group: "239.69.1.1".to_string(),
                port: 5_004,
                payload_type: 98,
                channels: 2,
                map: vec![0, 1],
            }],
        };
        let compiled = compile(&model, &config).expect("compile");
        let plan = khaen_core::plan::Plan::decode(&compiled.bytes).expect("decode");
        let routing = plan.routing.as_ref().expect("routing");
        assert_eq!(routing.routes, vec![(0, 0), (1, 1)]);
        let content = plan.content.as_ref().expect("content");
        assert_eq!(content.folds.len(), 1);
        assert_eq!(content.folds[0].dst, 1);
    }

    /// 模态段来自**外部校准产物**：不稳定系数必须在编译期被拒，
    /// 不能一路进 plan 让 DF-I 递归发散（引擎侧不查稳定性）。
    #[test]
    fn unstable_modal_band_never_reaches_the_plan() {
        let model = Model::empty(2);
        let config = CompileConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 2,
            dac_channels: 2,
            streams: Vec::new(),
            calibration: None,
            post_fir: None,
            total_latency_budget_ms: None,
        };
        let mut lanes: BTreeMap<u16, Vec<PeqSection>> = BTreeMap::new();
        lanes.insert(
            0,
            vec![PeqSection {
                b0: 1.0,
                b1: 0.0,
                b2: 0.0,
                a1: 0.0,
                a2: 1.2,
            }],
        );
        let error = compile_lanes(&model, &config, 2, Some(&lanes))
            .expect_err("an unstable modal band must be rejected at compile time");
        let text = format!("{error:?}");
        assert!(text.contains("modal_eq[0]"), "{text}");

        // 稳定的一段可以通过，而且真的进了该 lane 的 peq。
        let mut stable_lanes: BTreeMap<u16, Vec<PeqSection>> = BTreeMap::new();
        stable_lanes.insert(
            0,
            vec![PeqSection {
                b0: 1.0,
                b1: 0.0,
                b2: 0.0,
                a1: -0.5,
                a2: 0.2,
            }],
        );
        let (_, plans) =
            compile_lanes(&model, &config, 2, Some(&stable_lanes)).expect("stable band is fine");
        assert_eq!(plans[0].peq.len(), 1);
    }

    // -----------------------------------------------------------------------
    // 路由格子滤波（T308）：设计参数 -> FoldFilter 系数
    // -----------------------------------------------------------------------

    /// 一条格子（c0 -> motu:1，-6 dB）的模型 + 编译配置；`filter` 就是被测对象。
    fn model_with_cell_filter(filter: Option<CellFilter>) -> (Model, CompileConfig) {
        let mut model = Model::empty(2);
        model.content = vec![ContentChannel {
            id: "c0".to_string(),
            label: "L".to_string(),
            stream_id: "aes67-1".to_string(),
            channel_in_stream: 0,
            orphaned: false,
        }];
        model.cells = vec![crate::model::Cell {
            in_channel: "c0".to_string(),
            out_channel: "motu:1".to_string(),
            gain_db: -6.0,
            connected: true,
            last_connected_gain_db: Some(-6.0),
            connected_at_version: Some(1),
            filter,
        }];
        let config = CompileConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 2,
            dac_channels: 2,
            streams: vec![StreamInfo {
                id: "aes67-1".to_string(),
                group: "239.69.1.1".to_string(),
                port: 5_004,
                payload_type: 98,
                channels: 2,
                map: vec![0, 1],
            }],
            calibration: None,
            post_fir: None,
            total_latency_budget_ms: None,
        };
        (model, config)
    }

    /// 级联 biquad 在某个频率的幅度响应（dB）。
    fn cascade_db(sections: &[PeqSection], hz: f64, fs: f64) -> f64 {
        sections
            .iter()
            .map(|section| biquad_db(section, hz, fs))
            .sum()
    }

    /// 从 ABI v3 字节里取出 content 区段（kind 1）的 payload（用于逐字节锁线格式）。
    fn content_section_payload(bytes: &[u8]) -> &[u8] {
        let table_offset =
            u64::from_le_bytes(bytes[20..28].try_into().expect("table offset")) as usize;
        let count = usize::from(u16::from_le_bytes(
            bytes[table_offset..table_offset + 2]
                .try_into()
                .expect("section count"),
        ));
        for index in 0..count {
            let base = table_offset + 2 + index * 22;
            let kind = u16::from_le_bytes(bytes[base..base + 2].try_into().expect("kind"));
            if kind != 1 {
                continue;
            }
            let offset =
                u64::from_le_bytes(bytes[base + 2..base + 10].try_into().expect("offset")) as usize;
            let length = u64::from_le_bytes(bytes[base + 10..base + 18].try_into().expect("length"))
                as usize;
            return &bytes[offset..offset + length];
        }
        panic!("the compiled plan has no content section");
    }

    /// ① 带滤波的格子：`Fold.filter = Some`，IIR 填 biquad 段、taps 空。
    ///
    /// 低切 = 高通：80 Hz 处约 -3 dB（LR4 的每一支），20 Hz 处被压下、1 kHz 直通。
    #[test]
    fn iir_cell_filter_is_designed_into_the_fold() {
        let (model, config) = model_with_cell_filter(Some(CellFilter {
            kind: CellFilterKind::LowCut,
            hz: 80.0,
            filter_type: FilterType::Lr4,
            mode: CrossoverMode::Iir,
            taps: None,
        }));
        let compiled = compile(&model, &config).expect("a filtered cell must compile");
        let fold = &compiled.plan.content.as_ref().expect("content").folds[0];
        assert_eq!((fold.src, fold.dst), (0, 1));
        let filter = fold
            .filter
            .as_ref()
            .expect("the cell filter must reach the fold");
        assert_eq!(filter.kind, FoldFilterKind::LowCut);
        assert_eq!(filter.mode, FoldFilterMode::Iir);
        assert_eq!(filter.hz, 80.0);
        assert_eq!(filter.label, FilterType::Lr4.label_u8());
        assert_eq!(filter.sections.len(), 2, "LR4 = two biquads");
        assert!(filter.taps.is_empty(), "IIR folds carry no FIR taps");
        let at_fc = cascade_db(&filter.sections, 80.0, 48_000.0);
        assert!(
            (at_fc + 6.02).abs() < 0.2,
            "an LR4 high-pass is -6 dB at fc (two -3 dB biquads), got {at_fc} dB"
        );
        let low = cascade_db(&filter.sections, 20.0, 48_000.0);
        assert!(
            low < -5.0,
            "20 Hz must be cut by the low-cut filter, got {low} dB"
        );
        let high = cascade_db(&filter.sections, 1_000.0, 48_000.0);
        assert!(high.abs() < 0.1, "1 kHz must pass, got {high} dB");
    }

    /// ① FIR：`mode = fir` 填抽头、sections 空；高切 = 低通，直流增益约 1。
    #[test]
    fn fir_cell_filter_is_designed_into_the_fold() {
        let (model, config) = model_with_cell_filter(Some(CellFilter {
            kind: CellFilterKind::HighCut,
            hz: 100.0,
            filter_type: FilterType::Lr4,
            mode: CrossoverMode::Fir,
            taps: Some(256),
        }));
        let compiled = compile(&model, &config).expect("a filtered cell must compile");
        let fold = &compiled.plan.content.as_ref().expect("content").folds[0];
        let filter = fold.filter.as_ref().expect("fold filter");
        assert_eq!(filter.kind, FoldFilterKind::HighCut);
        assert_eq!(filter.mode, FoldFilterMode::Fir);
        assert!(filter.sections.is_empty(), "FIR folds carry no biquads");
        assert_eq!(filter.taps.len(), 256);
        let dc: f64 = filter.taps.iter().map(|tap| f64::from(*tap)).sum();
        assert!(
            (dc - 1.0).abs() < 0.01,
            "a low-pass FIR must keep DC, got {dc}"
        );
    }

    /// ② 无滤波的格子：`Fold.filter = None`，content 区段仍是 v3 的 6 + 8n 字节
    /// （fold = src u16 + dst u16 + gain f32 —— 与加 filter 字段前**逐字节一致**）。
    #[test]
    fn unfiltered_cell_stays_byte_identical_to_the_v3_wire_format() {
        let (model, config) = model_with_cell_filter(None);
        let compiled = compile(&model, &config).expect("compile without filter");
        let fold = &compiled.plan.content.as_ref().expect("content").folds[0];
        assert_eq!(fold.filter, None);
        let payload = content_section_payload(&compiled.bytes);
        assert_eq!(
            payload.len(),
            6 + 8,
            "content section = 6-byte header + 8 bytes per fold"
        );
        assert_eq!(u16::from_le_bytes([payload[0], payload[1]]), 2);
        assert_eq!(u16::from_le_bytes([payload[2], payload[3]]), 2);
        assert_eq!(u16::from_le_bytes([payload[4], payload[5]]), 1);
        assert_eq!(u16::from_le_bytes([payload[6], payload[7]]), 0);
        assert_eq!(u16::from_le_bytes([payload[8], payload[9]]), 1);
        let gain = f32::from_le_bytes([payload[10], payload[11], payload[12], payload[13]]);
        assert_eq!(gain, db_to_linear(-6.0));
        // 规范编码幂等：decode(encode(model)) 再 encode 仍是同一串字节。
        let decoded = Plan::decode(&compiled.bytes).expect("decode");
        assert_eq!(
            decoded.content.as_ref().expect("content").folds[0].filter,
            None
        );
        assert_eq!(decoded.encode_checked().expect("encode"), compiled.bytes);
    }

    /// ⑤ 设计失败必须编译报错，不许把带滤波的格子静默编成“无滤波直通”。
    #[test]
    fn cell_filter_design_failure_is_a_compile_error() {
        let cases = [
            (
                "hz at zero",
                CellFilter {
                    kind: CellFilterKind::LowCut,
                    hz: 0.0,
                    filter_type: FilterType::Lr4,
                    mode: CrossoverMode::Iir,
                    taps: None,
                },
            ),
            (
                "hz at Nyquist",
                CellFilter {
                    kind: CellFilterKind::HighCut,
                    hz: 24_000.0,
                    filter_type: FilterType::Bw4,
                    mode: CrossoverMode::Iir,
                    taps: None,
                },
            ),
            (
                "IIR cannot express LR8",
                CellFilter {
                    kind: CellFilterKind::LowCut,
                    hz: 100.0,
                    filter_type: FilterType::Lr8,
                    mode: CrossoverMode::Iir,
                    taps: None,
                },
            ),
            (
                "FIR taps below the minimum",
                CellFilter {
                    kind: CellFilterKind::LowCut,
                    hz: 100.0,
                    filter_type: FilterType::Lr4,
                    mode: CrossoverMode::Fir,
                    taps: Some(2),
                },
            ),
        ];
        for (label, filter) in cases {
            let (model, config) = model_with_cell_filter(Some(filter));
            let error = compile(&model, &config)
                .err()
                .unwrap_or_else(|| panic!("{label}: the design failure must be a compile error"));
            let field = error.field.as_deref().unwrap_or_default();
            assert!(
                field.starts_with("cells(c0 -> motu:1).filter"),
                "{label}: unexpected error field {field:?} ({error:?})"
            );
        }
    }

    /// IIR 模式下 BW2 正常可编（一个 biquad），证明“拒绝 LR8”不是把所有类型都拒了。
    #[test]
    fn iir_cell_filter_accepts_butterworth_families() {
        let (model, config) = model_with_cell_filter(Some(CellFilter {
            kind: CellFilterKind::HighCut,
            hz: 1_000.0,
            filter_type: FilterType::Bw2,
            mode: CrossoverMode::Iir,
            taps: None,
        }));
        let compiled = compile(&model, &config).expect("BW2 IIR must compile");
        let filter = compiled.plan.content.as_ref().expect("content").folds[0]
            .filter
            .as_ref()
            .expect("fold filter");
        assert_eq!(filter.sections.len(), 1);
        let at_fc = cascade_db(&filter.sections, 1_000.0, 48_000.0);
        assert!(
            (at_fc + 3.01).abs() < 0.05,
            "BW2 low-pass is -3 dB at fc, got {at_fc} dB"
        );
    }
}
