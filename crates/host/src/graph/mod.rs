//! 方案图执行器：把方案 ABI v3/v4 编译成可执行的实时处理图。
//!
//! 链序严格固定为 content -> crossover -> matrix -> post_fir -> protection -> routing（见
//! `docs/DESIGN.md` 第 3 节的运行时数据面）：
//!
//! 1. **content**：容器通道到 lane 的静态映射与折叠增益；运行期不做动态混音。
//! 2. **crossover**：每 lane 一条全采样率 FIR。taps <= `CROSSOVER_PARTITIONED_MIN_TAPS`（96）
//!    时复用 `khaen_core::kernels::direct` 直算；taps > 阈值时复用
//!    `khaen_core::kernels::partitioned` 的 UPOLS 分区卷积（共享 FFT + overlap-save，T39b）。
//!    两条路径同一套系数、同一 causal 卷积，只是数值精度不同（f32 FFT 对直算按容差对拍）。
//! 3. **matrix**：跨 lane 满矩阵。`decimation == interpolation == 1` 时走全速率直接卷积（identity
//!    判据下逐位直通）；`decimation == interpolation == F > 1` 时走低速率域：每列抽取到
//!    `fs / F`、在低速率域做满矩阵 FIR、每行插值回全速率（T22；见 `matrix` 模块）。
//!    变比（抽取 ≠ 插值，即 ASRC）在编译期返回 `CompileError::UnsupportedRates`。
//! 4. **post_fir**（ABI v4 可选）：每 lane 一条完整 FIR（混合相位/零相位/最小相位），复用
//!    crossover 的 direct/UPOLS 内核；缺省（v3）时整段不存在。`latency_samples` 是声明对齐目标，
//!    实际冲激峰可晚于它；延迟预算取 `max(声明, 各 lane 峰)`（见 [`post_fir_latency_samples`]）。
//! 5. **protection**：每 lane 延迟 / 极性 / 电平 / PEQ（Direct Form I biquad 级联）。
//! 6. **routing**：lane 到 DAC 通道的静态路由；未映射的 DAC 通道逐样本输出 +0.0。
//!
//! # 实时约束
//!
//! `PlanGraph::compile` 是唯一的分配 / 校验 / 预计算阶段：planar scratch、各段卷积与滤波
//! 状态、延迟线全部在这里分配完毕。`Processor::process` 只读写这些预分配缓冲，零分配、零锁、
//! 无 IO、无 panic 分支；方案越界、尺寸不符、非法系数、超预算全部在编译期 fail-closed 拒绝。
//! 帧交错输入先解交错到 planar scratch，处理完再交错回输出。
//!
//! 块内按不超过 `khaen_core::kernels::direct::DIRECT_MAX_BLOCK` 帧的子块推进；direct 内核与
//! 各段状态都满足块长无关，因此同一图在任意块长切分下输出逐位一致。
//!
//! 例外是走 UPOLS 分区内核的 lane（crossover 段，以及 T404b 起复用同一内核的 content
//! 长 FIR fold）：UPOLS 的 partial 块是**终止性 DRAIN**（内核契约）。生产
//! 路径（`BlockEngine` 固定块长）与"每次调用帧数是子块帧数整数倍"的调用都只产生 full-B 块；
//! 若公开的 `PlanGraph::process` 收到非整块末块，分区 lane 的 valid_frames 内输出仍是正确的，
//! 但之后从新 epoch（零历史）开始，与 direct lane 可拼接 partial 的语义不同。差异与理由见
//! `graph::crossover` 与 `graph::content` 模块文档。
//!
//! # identity 判据
//!
//! 满足以下条件的方案在全链上逐位等于输入（夹具见 `crates/host/tests/graph_executor.rs`）：
//! content `in_channels == lanes` 且每 lane 单 fold(`src == dst`, `gain == 1.0`)；crossover
//! 每 lane `taps == [1.0]`；matrix `rows == cols`、`taps == 1`、`decimation == interpolation == 1`、
//! 系数对角 1.0 其余 0；protection `delay == 0`、`polarity == 1`、`gain_db == 0`、无 PEQ（或每段
//! PEQ `b0 == 1.0` 其余 0）；routing `lane i -> dac i` 且 `dac_channels == lanes`。这些判据在
//! 编译期被折成直通段 / 恒等段，因此逐位相等不依赖浮点舍入。
//!
//! # 延迟上报
//!
//! [`PlanGraph::estimated_latency_samples`] 上报 matrix 段自身的延迟（全采样率样本）加 ABI v4 的
//! post_fir 段延迟，口径是**冲激峰落在第几帧**：矩阵为重采样滤波器群延迟 + 矩阵 FIR **主抽头位置**
//! （× 抽取因子）；post_fir 为 `max(声明 D, 各 lane 峰)`。crossover / protection 的延迟不在内
//! （它们在准入总延迟里）。
//!
//! 计算只有一处——`matrix::latency_samples`，准入 `admission` 也调它（图与准入因此必然同源）。
//! 不要再用 `(taps - 1) / 2`：那是"系数居中"假设下的线性相位中心，对把 δ 放在容器末尾的
//! 部署形态（4081 tap、δ@4080、85 ms 前视）会少报一半（2040 vs 实测 4080）。
//!
//! # T22 / T39b / T56 边界
//!
//! 已实现（T22）：矩阵 3 kHz 低速率域（每列抽取 / 每行插值的有理数重采样）与 matrix 段延迟估算。
//! 已实现（T39b）：crossover 段的分区卷积（UPOLS，按每 lane taps 阈值在编译期选择）。
//! 已实现（T56）：卷积内核的 SIMD 派发接线。crossover 的两条路径（direct 直算 / partitioned
//! 分区卷积，按每 lane taps 阈值划分）都改为调 `khaen_core::kernels::dispatch` 的优化入口；
//! 内核路径在编译期按 [`KernelChoice`] 一次确定（默认 `Auto`：本机有 SIMD 后端就走优化
//! 入口），标量参考内核保留为可显式选择的 bit-exact 口径。本机派发后端与实际路径通过
//! [`PlanGraph::kernel_dispatch`] 暴露（真实探测值，供 status / 日志 / bench 读取）。
//!
//! T56 的覆盖范围只到 crossover：matrix 段的成本几乎全在低速率域重采样器（`kernels::resample`
//! 没有 optimized 入口），全速率矩阵 FIR 又只出现在非生产形态，实测拆分与"暂不接线"的依据
//! 见 `graph::matrix` 模块文档；crossover 分区阈值（96）是按标量内核标定的，SIMD 口径下
//! 交叉点右移约到 300-450 taps，实测与不改的理由见 `graph::crossover` 的
//! [`CROSSOVER_PARTITIONED_MIN_TAPS`] 文档。
//! 未实现（留给后续）：变比重采样（ASRC）、系数在块边界的原子切换、矩阵低速率域的
//! 分区卷积、矩阵段的 SIMD 格子卷积、SIMD 口径的 crossover 阈值重标定。

use khaen_core::kernels::direct::DIRECT_MAX_BLOCK;
use khaen_core::kernels::dispatch::SimdBackend;
use khaen_core::plan::{fir_peak_index, Plan, PostFirSection};

use crate::admission::{admit, Admission, AdmissionLimits};
use crate::engine::{EngineConfig, EngineError, Processor};
use content::ContentWorker;

mod content;
mod crossover;
mod matrix;
pub(crate) use matrix::RESAMPLE_TAPS_PER_PHASE;
mod protection;
mod routing;

/// matrix 段延迟口径（**唯一实现**，见 `matrix::latency_samples`）。
///
/// 准入（`crate::admission`）与图（[`PlanGraph::estimated_latency_samples`]）都从这里取值：
/// 同一份方案只允许有一个延迟数，谁都不许在别处再写一份公式。
pub(crate) use matrix::latency_samples as matrix_latency_samples;

/// post_fir 段的延迟估算（全采样率样本）：`max(声明 latency_samples, 各 lane FIR 冲激峰位置)`。
///
/// **不是** `(taps-1)/2`：ABI v4 的 post_fir 是混合相位/零相位/最小相位 FIR 的容器，抽头居中假设
/// 不成立。声明值 `latency_samples` 是对齐目标；实际冲激峰可能晚于它（T403 实测：零相位主通道峰=D，
/// budget 峰=D+1..2，个别低频/超低 lane 峰=D+68..123）。延迟预算按最慢 lane 的峰位保守计；
/// 准入（`crate::admission`）与图（[`PlanGraph::estimated_latency_samples`]）共用本函数，
/// 与 matrix 延迟一样保持单一来源。
pub fn post_fir_latency_samples(section: &PostFirSection) -> u64 {
    let mut latency = u64::from(section.latency_samples);
    for entry in &section.entries {
        if !entry.coeffs.is_empty() {
            latency = latency.max(fir_peak_index(&entry.coeffs) as u64);
        }
    }
    latency
}

use content::ContentStage;
use crossover::CrossoverStage;
use matrix::MatrixStage;
use protection::ProtectionStage;
use routing::RoutingStage;

/// crossover 段切换到 UPOLS 分区卷积的 taps 阈值（含等于时仍走 direct）。
///
/// 每 lane 独立判定：taps 大于 CROSSOVER_PARTITIONED_MIN_TAPS 的 lane 用分区卷积，其余用
/// direct 直算；identity（taps == [1.0]）继续在编译期折叠为直通。阈值只决定性能/内存取舍，
/// 不改变数值语义（同一系数、同一 causal 卷积）。取值依据与扫描见 graph::crossover 模块
/// 文档与 T39b 报告。
pub const CROSSOVER_PARTITIONED_MIN_TAPS: usize = crossover::PARTITIONED_MIN_TAPS;

/// 卷积内核路径的编译期选择（[`PlanGraph::compile_with_kernel`] 的入参）。
///
/// 运行期**不切换**：direct 内核的标量参考路径与 SIMD 路径 state 长度/偏移相同，但历史方向
/// 相反（见 `khaen_core::kernels::direct_simd` 的「状态表示」），同一 epoch 内混用会读到对方
/// 的镜像历史。因此路径在 `PlanGraph::compile` 时按本机探测结果一次确定，之后只读。
///
/// 两条路径的数值关系：`Scalar` 与 T56 之前的实现逐位一致（bit-exact 口径，保留给对拍与
/// 回退）；`Optimized` 走核心的 SIMD 入口，与标量的差异只有 FMA 融合/累加顺序的舍入，
/// 容差与 core 的对拍口径一致（direct 单样本绝对 ≤ 1e-6 / 相对 L2 ≤ 1e-6；partitioned
/// 单样本绝对 ≤ 1e-4 / 相对 L2 ≤ 1e-5）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum KernelChoice {
    /// 默认：本机探测到可用 SIMD 后端时走优化入口，否则标量参考。
    #[default]
    Auto,
    /// 强制标量参考内核（bit-exact 口径 / 显式回退）。
    Scalar,
    /// 强制核心优化入口；本机无 SIMD 时该入口内部回退标量参考（行为与 Scalar 相同）。
    Optimized,
}

impl KernelChoice {
    /// 稳定名字（报告 / JSON / 日志）。
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Scalar => "scalar",
            Self::Optimized => "optimized",
        }
    }

    /// 按当前本机探测结果解析实际路径（等价于 `KernelDispatch::detect(self).path`）。
    pub fn resolve_path(self) -> KernelPath {
        resolve_kernel_path(self, SimdBackend::detect())
    }
}

/// 解析后实际使用的卷积内核入口（编译期固定）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelPath {
    /// 标量参考内核（`khaen_core::kernels::direct::direct_block_f32` 等）。
    Scalar,
    /// 核心优化入口（`*_block_f32_optimized`：本机有 SIMD 时执行 SIMD 内核）。
    Optimized,
}

impl KernelPath {
    /// 稳定名字（报告 / JSON / 日志）。
    pub const fn name(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::Optimized => "optimized",
        }
    }

    /// 是否走核心优化入口。
    pub const fn is_optimized(self) -> bool {
        matches!(self, Self::Optimized)
    }
}

/// 把编译期选择解析成实际路径：`Auto` 由本机探测后端决定，其余原样。
pub fn resolve_kernel_path(choice: KernelChoice, backend: SimdBackend) -> KernelPath {
    match choice {
        KernelChoice::Scalar => KernelPath::Scalar,
        KernelChoice::Optimized => KernelPath::Optimized,
        KernelChoice::Auto => {
            if backend.is_simd() {
                KernelPath::Optimized
            } else {
                KernelPath::Scalar
            }
        }
    }
}

/// 内核派发状态快照（status / 日志 / bench 读的那份字段）。
///
/// 三个字段都是**本机真实值**：`backend` 来自 `SimdBackend::detect()` 的运行期 CPU 探测，
/// `path` 是本次编译真正接的入口，`choice` 是编译期请求。没有数据来源的字段不要在这里补
/// （例如 xrun 计数不归本层，不属于派发状态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelDispatch {
    /// 本机实际可用的 SIMD 后端（标量 / AVX2+FMA / NEON）。
    pub backend: SimdBackend,
    /// 本图请求的路径选择。
    pub choice: KernelChoice,
    /// 本图实际使用的内核入口。
    pub path: KernelPath,
}

impl KernelDispatch {
    /// 按当前本机探测结果与请求解析出一份派发快照（不依赖已编译的图）。
    pub fn detect(choice: KernelChoice) -> Self {
        let backend = SimdBackend::detect();
        Self {
            backend,
            choice,
            path: resolve_kernel_path(choice, backend),
        }
    }

    /// 后端稳定名字（`scalar` / `avx2+fma` / `neon`）。
    pub fn backend_name(self) -> &'static str {
        self.backend.name()
    }

    /// 路径稳定名字（`scalar` / `optimized`）。
    pub fn path_name(self) -> &'static str {
        self.path.name()
    }

    /// 选择稳定名字（`auto` / `scalar` / `optimized`）。
    pub fn choice_name(self) -> &'static str {
        self.choice.name()
    }

    /// 单行人类可读描述（日志用）。
    pub fn describe(self) -> String {
        format!(
            "backend={} path={} choice={}",
            self.backend_name(),
            self.path_name(),
            self.choice_name()
        )
    }
}

/// 图编译错误。
///
/// 所有错误都在 `PlanGraph::compile` 阶段返回：实时路径不返回错误，也不会因为方案问题中断。
#[derive(Debug, Clone, PartialEq)]
pub enum CompileError {
    /// 引擎配置非法（块长 / 通道 / 采样率）。
    Engine(EngineError),
    /// 准入拒绝：超预算或方案内部不自洽，携带完整拒绝理由（fail-closed）。
    AdmissionRejected(Admission),
    /// 方案声明的块大小与运行时配置不符。
    BlockSizeMismatch {
        /// 方案文件声明的块大小（帧）。
        plan: u32,
        /// 运行时配置的块大小（帧）。
        config: usize,
    },
    /// 方案声明的采样率与运行时配置不符。
    SampleRateMismatch {
        /// 方案文件声明的采样率（Hz）。
        plan: u32,
        /// 运行时配置的采样率（Hz）。
        config: u32,
    },
    /// 通道数不符：`EngineConfig::channels` 必须同时等于方案输入通道数与 DAC 通道数。
    ChannelMismatch {
        /// 出错的段名。
        stage: &'static str,
        /// 运行时配置的通道数。
        expected: usize,
        /// 方案在该段声明的通道数。
        actual: usize,
    },
    /// lane 数在相邻段之间不衔接。
    LaneMismatch {
        /// 出错的段名。
        stage: &'static str,
        /// 上游段给出的 lane 数。
        expected: usize,
        /// 该段声明的 lane 数。
        actual: usize,
    },
    /// 矩阵抽取 / 插值因子不受支持：固定速率图只接受 `decimation == interpolation`（含 1），
    /// 变比（抽取 ≠ 插值，即 ASRC）无法在同等输入 / 输出帧数下表示；超过因子上限的组合同样拒绝。
    /// 0 因子另行按非法区段拒绝（准入先于本段编译）。
    UnsupportedRates {
        /// 方案声明的抽取因子。
        decimation: u8,
        /// 方案声明的插值因子。
        interpolation: u8,
    },
    /// 滤波器抽头数超过 direct 内核上限。
    TapsTooLong {
        /// 出错的段名。
        stage: &'static str,
        /// 方案声明的抽头数。
        taps: usize,
        /// direct 内核允许的上限。
        limit: usize,
    },
    /// 区段内容不自洽（零 taps、重复 lane、重复 DAC、引用越界等）。
    InvalidSection(&'static str),
    /// 系数含 NaN / ±inf。
    NonFiniteCoefficient(&'static str),
    /// 可选 content worker 线程无法创建（控制面/编译期错误，不是 RT 路径错误）。
    ContentWorkerSpawn(String),
}

impl core::fmt::Display for CompileError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CompileError::Engine(err) => write!(f, "engine config: {err}"),
            CompileError::AdmissionRejected(admission) => {
                write!(f, "admission rejected: {}", admission.summary())
            }
            CompileError::BlockSizeMismatch { plan, config } => {
                write!(f, "plan block_size {plan} != config block_frames {config}")
            }
            CompileError::SampleRateMismatch { plan, config } => {
                write!(f, "plan sample_rate {plan} != config sample_rate {config}")
            }
            CompileError::ChannelMismatch {
                stage,
                expected,
                actual,
            } => write!(
                f,
                "{stage} channel mismatch: config {expected}, plan {actual}"
            ),
            CompileError::LaneMismatch {
                stage,
                expected,
                actual,
            } => write!(f, "{stage} lane mismatch: upstream {expected}, plan {actual}"),
            CompileError::UnsupportedRates {
                decimation,
                interpolation,
            } => write!(
                f,
                "matrix decimation {decimation} / interpolation {interpolation} unsupported (fixed-rate graph needs decimation == interpolation; ASRC is not implemented)"
            ),
            CompileError::TapsTooLong { stage, taps, limit } => {
                write!(f, "{stage} taps {taps} exceed direct kernel limit {limit}")
            }
            CompileError::InvalidSection(message) => write!(f, "invalid plan section: {message}"),
            CompileError::NonFiniteCoefficient(stage) => {
                write!(f, "{stage} has a non-finite coefficient")
            }
            CompileError::ContentWorkerSpawn(message) => {
                write!(f, "{message}")
            }
        }
    }
}

impl std::error::Error for CompileError {}

/// 编译后的方案图，实现 `Processor`。
///
/// 构造见 `PlanGraph::compile`；构造完成后 `process` 只读写预分配缓冲，零分配、零锁、无 IO。
#[derive(Debug)]
pub struct PlanGraph {
    /// 帧交错输入通道数（= content.in_channels 或 EngineConfig.input_channels）。
    input_channels: usize,
    /// 帧交错输出通道数（= routing.dac_channels 或 matrix.rows）。
    output_channels: usize,
    /// 子块帧数上限：`min(config.block_frames, DIRECT_MAX_BLOCK)`。
    chunk_frames: usize,
    /// 解交错后的输入平面（`channels * chunk_frames`）。
    planes_in: Vec<f32>,
    /// content 输出 / crossover 输入平面（`lanes * chunk_frames`）。
    planes_a: Vec<f32>,
    /// crossover 输出 / matrix 输入平面（`lanes * chunk_frames`）。
    planes_b: Vec<f32>,
    /// matrix 输出 / protection 输入输出 / routing 输入平面（`rows * chunk_frames`）。
    planes_c: Vec<f32>,
    /// post_fir 输出 / protection 输入 / routing 输入平面（`rows * chunk_frames`；无 post_fir 时为空）。
    planes_d: Vec<f32>,
    /// content 段。
    content: ContentStage,
    /// T404 可选单 worker（None = 原单线程路径）。
    content_worker: Option<ContentWorker>,
    /// crossover 段。
    crossover: CrossoverStage,
    /// matrix 段。
    matrix: MatrixStage,
    /// 矩阵后 per-lane FIR（ABI v4；None 表示无该段，图与 v3 完全一致）。
    post_fir: Option<CrossoverStage>,
    /// post_fir 段延迟（声明 D 与各 lane 冲激峰的较大者；无 post_fir 时为 0）。
    post_fir_latency: u64,
    /// protection 段。
    protection: ProtectionStage,
    /// routing 段。
    routing: RoutingStage,
    /// 卷积内核派发状态（编译期确定，运行期只读）。
    kernel: KernelDispatch,
}

impl PlanGraph {
    /// 编译一份方案为可执行图。
    ///
    /// 顺序：引擎配置校验 → 准入 `admit`（超预算或方案不自洽即 fail-closed）→ 方案与运行时
    /// 配置一致性校验（块大小 / 采样率 / 通道数 / lane 链）→ 各段校验与状态分配。返回后
    /// `process` 不再分配、不加锁、不做 IO。
    pub fn compile(
        plan: &Plan,
        config: &EngineConfig,
        limits: &AdmissionLimits,
    ) -> Result<Self, CompileError> {
        Self::compile_with_kernel(plan, config, limits, KernelChoice::Auto)
    }

    /// 编译一份方案为可执行图，并显式指定卷积内核路径（[`KernelChoice`]）。
    ///
    /// 与 [`Self::compile`] 的唯一差别是卷积内核入口的选择：`Scalar` 强制标量参考内核
    /// （与 T56 之前逐位一致，bit-exact 口径）；`Optimized` 强制核心优化入口；`Auto`
    /// 按本机探测后端决定（默认）。选择在编译期一次固定：已编译的图不会在运行期换内核
    /// （direct 标量/SIMD 两条路径的 state 历史方向不同，混用会读错历史，见 [`KernelChoice`]）。
    pub fn compile_with_kernel(
        plan: &Plan,
        config: &EngineConfig,
        limits: &AdmissionLimits,
        kernel_choice: KernelChoice,
    ) -> Result<Self, CompileError> {
        Self::compile_with_kernel_and_workers(plan, config, limits, kernel_choice, 0, None)
    }

    /// T404 原型：与 [`Self::compile_with_kernel`] 相同，但 `content_workers > 0` 时在编译期
    /// （控制路径）为 content 段启动一个 helper 线程。默认 API/生产路径传 0，仍是原单线程。
    ///
    /// 约束：只在 content 有足够 FIR 工作时才会真正起线程（无 FIR/单 lane 返回 None）；
    /// 线程在 `Drop`（控制路径换图/销毁）时 join。RT `process` 只做原子发布/自旋和 lane 拷贝。
    /// `content_worker_cpu`：显式绑核目标（Linux `sched_setaffinity`；`None` 不绑，用于测试/旧平台）。
    /// rt-host opt-in 默认传 `Some(2)`；绑核失败时 worker 在控制路径 join 并让 compile fail-closed
    /// （不静默以未绑状态跑两线程）。不是 RT 线程自己 spawn。
    pub fn compile_with_kernel_and_workers(
        plan: &Plan,
        config: &EngineConfig,
        limits: &AdmissionLimits,
        kernel_choice: KernelChoice,
        content_workers: usize,
        content_worker_cpu: Option<u32>,
    ) -> Result<Self, CompileError> {
        config.validate().map_err(CompileError::Engine)?;
        let admission = admit(plan, limits);
        if !admission.accepted {
            return Err(CompileError::AdmissionRejected(admission));
        }
        if plan.block_size != config.block_frames as u32 {
            return Err(CompileError::BlockSizeMismatch {
                plan: plan.block_size,
                config: config.block_frames,
            });
        }
        if plan.sample_rate != config.sample_rate {
            return Err(CompileError::SampleRateMismatch {
                plan: plan.sample_rate,
                config: config.sample_rate,
            });
        }
        Self::build_without_admission(
            plan,
            config,
            kernel_choice,
            content_workers,
            content_worker_cpu,
        )
    }

    /// 分配并校验各段状态，**不调用准入**。仅供控制路径的实际电延迟测量构造原始图；
    /// 调用方必须自己承担准入责任。公开 `compile*` 仍先在准入通过后才进入这里。
    pub(crate) fn build_without_admission(
        plan: &Plan,
        config: &EngineConfig,
        kernel_choice: KernelChoice,
        content_workers: usize,
        content_worker_cpu: Option<u32>,
    ) -> Result<Self, CompileError> {
        let matrix_section = plan
            .matrix
            .as_ref()
            .ok_or(CompileError::InvalidSection("matrix section is required"))?;
        let input_channels = config.input_channels;
        let output_channels = config.output_channels;

        // lane 链：content -> crossover -> matrix -> post_fir -> protection -> routing；缺段按恒等段处理。
        // 输入宽度（content.in_channels）与输出宽度（routing.dac_channels）分别校验；
        // 中间 lane 宽度由各段自行衔接（D-009：三个宽度不合并成一个数）。
        let (in_channels, lanes_after_content) = match &plan.content {
            Some(content) => (content.in_channels as usize, content.out_lanes as usize),
            None => {
                let lanes = match &plan.crossover {
                    Some(crossover) => crossover.lanes as usize,
                    None => matrix_section.cols as usize,
                };
                (input_channels, lanes)
            }
        };
        if in_channels != input_channels {
            return Err(CompileError::ChannelMismatch {
                stage: "content",
                expected: input_channels,
                actual: in_channels,
            });
        }
        let lanes_after_crossover = match &plan.crossover {
            Some(crossover) => {
                if crossover.lanes as usize != lanes_after_content {
                    return Err(CompileError::LaneMismatch {
                        stage: "crossover",
                        expected: lanes_after_content,
                        actual: crossover.lanes as usize,
                    });
                }
                lanes_after_content
            }
            None => lanes_after_content,
        };
        if matrix_section.cols as usize != lanes_after_crossover {
            return Err(CompileError::LaneMismatch {
                stage: "matrix",
                expected: lanes_after_crossover,
                actual: matrix_section.cols as usize,
            });
        }
        let rows = matrix_section.rows as usize;
        if let Some(post_fir) = &plan.post_fir {
            if post_fir.lanes as usize != rows {
                return Err(CompileError::LaneMismatch {
                    stage: "post_fir",
                    expected: rows,
                    actual: post_fir.lanes as usize,
                });
            }
        }
        if let Some(protection) = &plan.protection {
            if protection.lanes as usize != rows {
                return Err(CompileError::LaneMismatch {
                    stage: "protection",
                    expected: rows,
                    actual: protection.lanes as usize,
                });
            }
        }
        let out_channels = match &plan.routing {
            Some(routing) => routing.dac_channels as usize,
            None => rows,
        };
        if out_channels != output_channels {
            return Err(CompileError::ChannelMismatch {
                stage: "routing",
                expected: output_channels,
                actual: out_channels,
            });
        }

        // 每块最多处理的帧数；低速率域的每块样本数由它除以抽取因子得到（编译期确定）。
        let chunk_frames = config.block_frames.min(DIRECT_MAX_BLOCK);
        // 卷积内核派发：探测 + 解析一次，编译期固定（运行期不再探测/切换）。
        let kernel = KernelDispatch::detect(kernel_choice);
        let content = ContentStage::compile(
            plan.content.as_ref(),
            in_channels,
            lanes_after_content,
            chunk_frames,
            kernel.path,
        )?;
        let content_worker = if content_workers > 0 {
            ContentWorker::spawn(
                plan.content.as_ref(),
                in_channels,
                lanes_after_content,
                chunk_frames,
                content_worker_cpu,
                kernel.path,
            )?
        } else {
            None
        };
        let crossover = CrossoverStage::compile(
            plan.crossover.as_ref(),
            lanes_after_crossover,
            chunk_frames,
            kernel.path,
        )?;
        let matrix =
            MatrixStage::compile(matrix_section, lanes_after_crossover, rows, chunk_frames)?;
        let post_fir = match &plan.post_fir {
            Some(section) => Some(CrossoverStage::compile_post_fir(
                section,
                rows,
                chunk_frames,
                kernel.path,
            )?),
            None => None,
        };
        let post_fir_latency = plan
            .post_fir
            .as_ref()
            .map(post_fir_latency_samples)
            .unwrap_or(0);
        let protection = ProtectionStage::compile(plan.protection.as_ref(), rows)?;
        let routing = RoutingStage::compile(plan.routing.as_ref(), rows, out_channels)?;

        let planes_in = vec![0.0f32; in_channels * chunk_frames];
        let planes_a = vec![0.0f32; lanes_after_content * chunk_frames];
        let planes_b = vec![0.0f32; lanes_after_crossover * chunk_frames];
        let planes_c = vec![0.0f32; rows * chunk_frames];
        let planes_d = if post_fir.is_some() {
            vec![0.0f32; rows * chunk_frames]
        } else {
            Vec::new()
        };
        Ok(Self {
            input_channels,
            output_channels,
            chunk_frames,
            planes_in,
            planes_a,
            planes_b,
            planes_c,
            planes_d,
            content,
            content_worker,
            crossover,
            matrix,
            post_fir,
            post_fir_latency,
            protection,
            routing,
            kernel,
        })
    }

    /// matrix 段的延迟（全采样率样本）：**冲激峰落在第几帧**。
    ///
    /// - 全速率形态（`decimation == interpolation == 1`）：矩阵 FIR 的**主抽头位置**
    ///   （绝对值最大的那个系数；δ 格就是 δ 的下标）——布置在 4081 tap 容器末尾的 δ@4080
    ///   报 4080，实测冲激峰也在第 4080 帧；
    /// - 低速率形态（因子 `F > 1`）：列抽取器群延迟 + 主抽头位置 × `F` + 行插值器群延迟。
    ///
    /// 主轴与各低频带取**最慢**的一条（支路求和，不同延迟会梳状干涉）。
    /// `(taps - 1) / 2` 只对居中设计的 FIR 成立，不能拿来当合同值——它会把上面那条延迟线
    /// 报成 2040（部署方案曾因此同时存在 2040 / 12527 / 实测 4080 三个数）。
    ///
    /// 计算只有一处（`matrix::latency_samples`），准入 `admission` 用同一个函数；本方法只是读
    /// 编译期存下的值。本方法算 matrix 段 + post_fir 段（ABI v4；[`post_fir_latency_samples`]）；
    /// crossover / protection 的延迟仍不在内（它们在准入总延迟里）。无 post_fir 的 v3 方案返回值
    /// 与加 v4 前完全一致。
    pub fn estimated_latency_samples(&self) -> u64 {
        self.matrix.estimated_latency_samples() + self.post_fir_latency
    }

    /// 本图的卷积内核派发状态快照（后端 / 选择 / 实际路径）。
    ///
    /// 三个字段都是真实值：`backend` 是编译时 `SimdBackend::detect()` 的运行期 CPU 探测结果，
    /// `path` 是本图实际接的内核入口。status / 日志 / bench 应从这里读，不要自己再猜一个
    /// 后端名（也不要把"本机有 AVX2"写成"本图在跑 AVX2"——若图里没有卷积 lane 或选择了
    /// `Scalar`，`path` 会如实是 `scalar`）。
    pub fn kernel_dispatch(&self) -> KernelDispatch {
        self.kernel
    }

    /// 本图的编译期选择（`auto` / `scalar` / `optimized`）。
    pub fn kernel_choice(&self) -> KernelChoice {
        self.kernel.choice
    }

    /// 本图实际使用的卷积内核入口（`scalar` / `optimized`）。
    pub fn kernel_path(&self) -> KernelPath {
        self.kernel.path
    }

    /// 本机实际可用的 SIMD 后端（编译时探测值；`scalar` / `avx2+fma` / `neon`）。
    pub fn simd_backend(&self) -> SimdBackend {
        self.kernel.backend
    }
}

impl Processor for PlanGraph {
    fn process(&mut self, input: &[f32], output: &mut [f32]) {
        let input_channels = self.input_channels;
        let output_channels = self.output_channels;
        // 输入块与输出块的样本总数不同（2 输入 / 22 输出时），帧数取两侧都能容纳的最小值。
        let input_frames = input.len() / input_channels;
        let output_frames = output.len() / output_channels;
        let mut frames_left = core::cmp::min(input_frames, output_frames);
        if frames_left == 0 {
            return;
        }
        let stride = self.chunk_frames;
        let mut cursor = 0usize;
        while frames_left > 0 {
            let frames = core::cmp::min(frames_left, stride);
            let in_chunk = &input[cursor * input_channels..(cursor + frames) * input_channels];
            let out_chunk =
                &mut output[cursor * output_channels..(cursor + frames) * output_channels];

            // 先解交错：帧交错输入 -> 每通道一个 planar 平面。
            let mut channel = 0;
            while channel < input_channels {
                let plane = &mut self.planes_in[channel * stride..channel * stride + frames];
                let mut frame = 0;
                while frame < frames {
                    plane[frame] = in_chunk[frame * input_channels + channel];
                    frame += 1;
                }
                channel += 1;
            }

            if let Some(worker) = self.content_worker.as_mut() {
                worker.process(&self.planes_in, &mut self.planes_a, stride, frames);
            } else {
                self.content
                    .process(&self.planes_in, &mut self.planes_a, stride, frames);
            }
            self.crossover
                .process(&self.planes_a, &mut self.planes_b, stride, frames);
            self.matrix
                .process(&self.planes_b, &mut self.planes_c, stride, frames);
            if let Some(post_fir) = self.post_fir.as_mut() {
                post_fir.process(&self.planes_c, &mut self.planes_d, stride, frames);
                self.protection.process(&mut self.planes_d, stride, frames);
                // 再交错回写：routing 直接写帧交错输出块。
                self.routing
                    .process(&self.planes_d, out_chunk, output_channels, stride, frames);
            } else {
                self.protection.process(&mut self.planes_c, stride, frames);
                // 再交错回写：routing 直接写帧交错输出块。
                self.routing
                    .process(&self.planes_c, out_chunk, output_channels, stride, frames);
            }

            cursor += frames;
            frames_left -= frames;
        }
    }
}

/// 测试专用：按默认准入限制编译图。
///
/// 放在 `graph/mod.rs` 是因为本模块已被 `rt-check` 的 `[allow-dep]` 评审登记为
/// 控制面构造入口（`PlanGraph::compile`）；`graph/matrix.rs` 的 RT 模块本身不得
/// 直接 `use crate::admission`，测试也不行（避免依赖方向门禁被测试代码绕过）。
#[cfg(test)]
pub(crate) fn compile_test_graph(
    plan: &Plan,
    config: &EngineConfig,
) -> Result<PlanGraph, CompileError> {
    PlanGraph::compile(plan, config, &AdmissionLimits::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::AdmissionLimits;
    use crate::engine::{EngineConfig, Processor};
    use khaen_core::plan::Plan;

    fn p50_us<T>(blocks: usize, warmup: usize, mut f: impl FnMut() -> T) -> f64 {
        for _ in 0..warmup {
            let _ = std::hint::black_box(f());
        }
        let mut times = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            let start = std::time::Instant::now();
            let out = f();
            times.push(start.elapsed().as_secs_f64() * 1e6);
            let _ = std::hint::black_box(out);
        }
        times.sort_by(f64::total_cmp);
        times[blocks / 2]
    }

    /// T404 真实 plan 分段耗时：content / crossover / matrix / protection / routing / 整图。
    /// 用于判断长 FIR 与 matrix 是否值得并行；只读 plan 文件，不碰设备。
    /// 运行（**必须 --release**）：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_real_plan_stage_breakdown`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_real_plan_stage_breakdown() {
        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let plan_frames = plan.block_size as usize;
        let matrix = plan.matrix.as_ref().expect("plan has matrix");
        let rows = matrix.rows as usize;
        let cols = matrix.cols as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let out_channels = plan
            .routing
            .as_ref()
            .map_or(rows, |r| r.dac_channels as usize);
        let cfg = EngineConfig {
            block_frames: plan_frames,
            sample_rate: plan.sample_rate,
            input_channels: in_channels,
            output_channels: out_channels,
        };
        let mut graph = PlanGraph::compile(&plan, &cfg, &AdmissionLimits::default())
            .expect("compile real plan graph");
        let stride = graph.chunk_frames;
        let frames = stride;
        let chunks = plan_frames.div_ceil(frames);
        let mut inter_in = vec![0.0f32; in_channels * plan_frames];
        let mut inter_out = vec![0.0f32; out_channels * plan_frames];
        for (i, v) in inter_in.iter_mut().enumerate() {
            *v = ((i as f32) * 0.03).sin() * 0.1;
        }
        let blocks = 1200usize;
        let warmup = 100usize;
        let graph_p50 = p50_us(blocks, warmup, || {
            graph.process(&inter_in, &mut inter_out);
            inter_out[0]
        });
        // 用一次完整处理填好各段平面，再分别计时各段（重复输入；只作相对占比）。
        // 注意：各段单独重复跑会继续推进滤波器历史，但系数路径/循环次数不变。
        let content_p50 = p50_us(blocks, warmup, || {
            graph
                .content
                .process(&graph.planes_in, &mut graph.planes_a, stride, frames);
            graph.planes_a[0]
        });
        let crossover_p50 = p50_us(blocks, warmup, || {
            graph
                .crossover
                .process(&graph.planes_a, &mut graph.planes_b, stride, frames);
            graph.planes_b[0]
        });
        let matrix_p50 = p50_us(blocks, warmup, || {
            graph
                .matrix
                .process(&graph.planes_b, &mut graph.planes_c, stride, frames);
            graph.planes_c[0]
        });
        let protection_p50 = p50_us(blocks, warmup, || {
            graph
                .protection
                .process(&mut graph.planes_c, stride, frames);
            graph.planes_c[0]
        });
        let routing_p50 = p50_us(blocks, warmup, || {
            graph.routing.process(
                &graph.planes_c,
                &mut inter_out,
                out_channels,
                stride,
                frames,
            );
            inter_out[0]
        });
        let post_fir_p50 = graph.post_fir.as_mut().map(|stage| {
            p50_us(blocks, warmup, || {
                stage.process(&graph.planes_c, &mut graph.planes_d, stride, frames);
                graph.planes_d[0]
            })
        });
        println!(
                        "stage breakdown {path}: plan_block={plan_frames} chunk={frames} chunks={chunks} in={in_channels} lanes={cols} rows={rows} out={out_channels} graph_block_p50={graph_p50:.2}us graph_chunk_p50={:.2}us content={content_p50:.2}us crossover={crossover_p50:.2}us matrix={matrix_p50:.2}us post_fir={post_fir_p50:?} protection={protection_p50:.2}us routing={routing_p50:.2}us",
            graph_p50 / chunks as f64
        );
    }

    fn worker_test_plan() -> Plan {
        use khaen_core::plan::{
            ContentSection, Fold, FoldFilter, FoldFilterKind, FoldFilterMode, MatrixSection,
            RoutingSection,
        };
        Plan {
            block_size: 128,
            sample_rate: 48_000,
            content: Some(ContentSection {
                in_channels: 1,
                out_lanes: 2,
                folds: vec![
                    Fold::new(0, 0, 1.0),
                    Fold {
                        src: 0,
                        dst: 1,
                        gain: 1.0,
                        filter: Some(FoldFilter {
                            kind: FoldFilterKind::LowCut,
                            mode: FoldFilterMode::Fir,
                            label: 0,
                            hz: 500.0,
                            sections: Vec::new(),
                            taps: vec![0.5, 0.25, 0.125, 0.0625],
                        }),
                    },
                ],
            }),
            crossover: None,
            matrix: Some(MatrixSection::single_band(
                2,
                2,
                1,
                1,
                1,
                vec![1.0, 0.0, 0.0, 1.0],
            )),
            protection: None,
            routing: Some(RoutingSection {
                dac_channels: 2,
                routes: vec![(0, 0), (1, 1)],
            }),
            post_fir: None,
        }
    }

    /// T404 原型：content worker 路径与单线程逐位相同（含多块 FIR 历史与块边界归并）。
    #[test]
    fn content_worker_graph_is_bit_identical_to_single_thread() {
        let plan = worker_test_plan();
        let cfg = EngineConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 1,
            output_channels: 2,
        };
        let limits = AdmissionLimits::default();
        let mut serial = PlanGraph::compile_with_kernel(&plan, &cfg, &limits, KernelChoice::Scalar)
            .expect("serial graph");
        let mut parallel = PlanGraph::compile_with_kernel_and_workers(
            &plan,
            &cfg,
            &limits,
            KernelChoice::Scalar,
            1,
            None,
        )
        .expect("parallel graph");
        let worker = parallel
            .content_worker
            .as_ref()
            .expect("FIR content plan must get a worker");
        assert_eq!(worker.split(), (0..1, 1..2));
        let mut input = vec![0.0f32; 128];
        let mut out_serial = vec![0.0f32; 2 * 128];
        let mut out_parallel = vec![0.0f32; 2 * 128];
        for block in 0..24usize {
            for (i, value) in input.iter_mut().enumerate() {
                let n = block * 128 + i;
                *value = ((n as f32) * 0.071).sin() * 0.3 + ((n as f32) * 0.019).cos() * 0.05;
            }
            serial.process(&input, &mut out_serial);
            parallel.process(&input, &mut out_parallel);
            assert_eq!(
                out_serial, out_parallel,
                "content worker output diverged at block {block}"
            );
        }
    }

    /// T404：显式绑核失败必须 fail-closed，并且已启动的 worker 要能被 stop+unpark 立刻回收
    /// （不能卡在 park 上导致编译/换图挂死）。用不存在的 CPU 号强制 `pin_current_thread_to_cpu` 失败。
    #[test]
    fn content_worker_invalid_pin_fails_closed() {
        let plan = worker_test_plan();
        let cfg = EngineConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 1,
            output_channels: 2,
        };
        let limits = AdmissionLimits::default();
        let started = std::time::Instant::now();
        let result = PlanGraph::compile_with_kernel_and_workers(
            &plan,
            &cfg,
            &limits,
            KernelChoice::Scalar,
            1,
            Some(u32::MAX),
        );
        let error = match result {
            Ok(_) => panic!("worker pin failure must fail the compile closed"),
            Err(error) => error,
        };
        assert!(
            matches!(error, CompileError::ContentWorkerSpawn(ref message) if message.contains("could not be pinned")),
            "unexpected compile error: {error:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "pin-failure teardown must wake a parked worker promptly"
        );
    }

    /// T404 原型：真实 plan 的整图单线程 vs 1 个 content worker（含 dispatch/归并）。
    /// 运行：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_real_plan_with_content_worker`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_real_plan_with_content_worker() {
        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let plan_frames = plan.block_size as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let out_channels = plan
            .routing
            .as_ref()
            .map_or(plan.matrix.as_ref().expect("matrix").rows as usize, |r| {
                r.dac_channels as usize
            });
        let cfg = EngineConfig {
            block_frames: plan_frames,
            sample_rate: plan.sample_rate,
            input_channels: in_channels,
            output_channels: out_channels,
        };
        let limits = AdmissionLimits::default();
        let mut serial = PlanGraph::compile_with_kernel(&plan, &cfg, &limits, KernelChoice::Auto)
            .expect("compile serial graph");
        let mut parallel = PlanGraph::compile_with_kernel_and_workers(
            &plan,
            &cfg,
            &limits,
            KernelChoice::Auto,
            1,
            None,
        )
        .expect("compile graph with content worker");
        let split = parallel
            .content_worker
            .as_ref()
            .map(|w| w.split())
            .unwrap_or((0..0, 0..0));
        let mut input = vec![0.0f32; in_channels * plan_frames];
        for (i, value) in input.iter_mut().enumerate() {
            *value = ((i as f32) * 0.03).sin() * 0.1;
        }
        let mut out_s = vec![0.0f32; out_channels * plan_frames];
        let mut out_p = vec![0.0f32; out_channels * plan_frames];
        for block in 0..8 {
            serial.process(&input, &mut out_s);
            parallel.process(&input, &mut out_p);
            assert_eq!(out_s, out_p, "real plan diverged at block {block}");
        }
        let blocks = 800usize;
        let warmup = 80usize;
        let serial_p50 = p50_us(blocks, warmup, || {
            serial.process(&input, &mut out_s);
            out_s[0]
        });
        let parallel_p50 = p50_us(blocks, warmup, || {
            parallel.process(&input, &mut out_p);
            out_p[0]
        });
        println!(
            "real plan worker {path}: block={plan_frames} split={split:?} serial_p50={serial_p50:.2}us parallel_p50={parallel_p50:.2}us speedup={:.3}x bit_equal=true",
            serial_p50 / parallel_p50
        );
    }
}
