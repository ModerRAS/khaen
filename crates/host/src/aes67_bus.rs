//! 多路 AES67 输入总线（IO I3a）：每路独立抖动环/ASRC，按各自的 channels_map 稀疏混入
//! 同一条帧交错输入总线。
//!
//! # 混音语义（与总方案 IO/混音段一致）
//!
//! - 每路只写自己 `channels_map` 指定的槽位，未映射槽位是 0；
//! - 多个流写到同一槽位时按样本相加（f64 累加，最后转 f32），**不是** last-wins；
//! - 断流/欠载的流照常混入**本块已到位的媒体**（块内先放实际可用媒体、其余补零，T343 口径），
//!   并在媒体结束处做 1 ms 淡出（[`FADE_MS`]）；包恢复时做 1 ms 淡入。输入缺数据**不许硬切**
//!   （D-049：补零就行，但补零不是"咔一下"）；冷启动（从未出过声）不做淡入，保持逐位直通；
//! - 未锚定/预热（Warmup）的流贡献 0：不 gate 其它流，也不断开总线；
//! - 不自动归一化、不加 limiter；|sum| > 1.0 的样本计数上报（供上层 headroom/clip meter），
//!   写入值保持未缩放，由调用方决定增益/保护；
//! - 所有缓冲在构造期分配，`feed_packet` / `fill_block` 不分配、不加锁、不做 IO、不 panic。
//!
//! 本模块只做“多流 → 一条输入总线”；把总线接到 Runtime/rt-host/daemon 的配置面属于后续切片。

use std::sync::Arc;

use crate::aes67_input::{
    AdaptiveSnapshot, AdaptiveSnapshotCell, Aes67Input, Aes67InputConfig, Aes67InputStats,
    BlockStatus, FeedOutcome, InputError,
};
use crate::input_probe::probe_enabled_from_env;
use khaen_asrc::Interpolation;

/// 一条输入总线最多容纳的 AES67 流数（内存/诊断预算；不是协议上限）。
pub const MAX_BUS_STREAMS: usize = 16;

/// 输入缺数据/恢复时的淡出淡入时长（毫秒）。
///
/// 为什么是 1 ms：PLC（`aes67_input`）的丢包补位尾巴/恢复十字淡化用同一口径（`PLC_FADE_MS`），
/// 1 ms @48 kHz = 48 帧，足够把"上一块最后一个样本 → 0"和"0 → 恢复媒体"这两个台阶抹成
/// 听感上的连续过渡，又短到不影响节拍/延迟（不引入可闻的起音延迟）。
///
/// 为什么在总线做：`Aes67Input` 的 PLC 只给**丢包空洞**写衰减尾巴，真正的"没数据"（欠载/
/// 预热）帧它按设计保持数字 0 —— 于是块边界就是硬切。总线是最后一道"多流 → 一条输入块"的
/// 汇合点，在这里给每路补 1 ms 淡出/淡入，既不动输入的媒体游标，也不 gate 其它流。
pub const FADE_MS: u32 = 1;

/// 一路输入的 1 ms 淡出/淡入状态（构造期分配；块路径只做运算）。
#[derive(Debug)]
struct StreamFade {
    /// 每输出声道的"最后实际写出样本"：淡出从这里开始；全 0 = 已经静音。
    last: Vec<f32>,
    /// 淡出已写帧数（== `fade_frames` = 空闲/已完成）。
    out_pos: usize,
    /// 淡入已写帧数（== `fade_frames` = 不淡入）。
    in_pos: usize,
    /// 上一块是否"没填满"（用于识别 缺 → 有 的恢复沿）。
    was_incomplete: bool,
    /// 是否出过声：冷启动的第一段媒体不做淡入（保持逐位直通契约）。
    ever_filled: bool,
}

impl StreamFade {
    fn new(channels: usize, fade_frames: usize) -> Self {
        Self {
            last: vec![0.0; channels],
            out_pos: fade_frames,
            in_pos: fade_frames,
            was_incomplete: false,
            ever_filled: false,
        }
    }
}

/// 1 ms 对应的帧数（至少 1；采样率来自流配置）。
fn fade_frames_for(sample_rate: u32) -> usize {
    let frames = u64::from(sample_rate.max(1)) * u64::from(FADE_MS) / 1_000;
    usize::try_from(frames).unwrap_or(usize::MAX).max(1)
}

/// 淡出包络（1 → 0）与淡入包络（0 → 1），半汉宁：端点连续、首尾都不带台阶。
fn fade_envelopes(fade_frames: usize) -> (Vec<f32>, Vec<f32>) {
    let step = core::f32::consts::PI / fade_frames as f32;
    let mut out = Vec::with_capacity(fade_frames);
    let mut into = Vec::with_capacity(fade_frames);
    for index in 1..=fade_frames {
        let phase = step * index as f32;
        out.push(0.5 * (1.0 + phase.cos()));
        into.push(0.5 * (1.0 - phase.cos()));
    }
    (out, into)
}

/// 多流输入总线错误（稳定名字供证据/日志；不参与 RT 决策）。
///
/// T320c：**不**是 `Copy` —— `InputError::BadConfig` 改成携带 `String`（配置原因要带具体数字），
/// `Stream { error: InputError }` 因此也不再 `Copy`。改 `InputError` 的 payload 前先看这里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusError {
    /// 总线配置不自洽（空流表/宽度不一致/块长不一致/超流数上限）。
    BadConfig(&'static str),
    /// 流数超过总线上限（带数字）。
    TooManyStreams {
        /// 实际流数。
        count: usize,
        /// 总线上限。
        limit: usize,
    },
    /// 某一路的输出宽度与总线不一致（带流下标与两个数字）。
    StreamWidthMismatch {
        /// 流下标。
        index: usize,
        /// 该流声明的输出宽度。
        got: u16,
        /// 主流（总线）宽度。
        expected: u16,
    },
    /// 某一路的块长与总线不一致（带流下标与两个数字）。
    StreamBlockFramesMismatch {
        /// 流下标。
        index: usize,
        /// 该流声明的块长。
        got: usize,
        /// 主流（总线）块长。
        expected: usize,
    },
    /// 输出缓冲长度不符（带两个数字）。
    BufferLength {
        /// 调用方给的长度。
        got: usize,
        /// 期望长度。
        expected: usize,
    },
    /// 流下标越界。
    StreamOutOfRange {
        /// 请求的流下标。
        index: usize,
        /// 总线里的流数。
        streams: usize,
    },
    /// 某一路的 Aes67Input 错误（配置/feed）。
    Stream {
        /// 流下标。
        index: usize,
        /// 原始错误。
        error: InputError,
    },
}

impl std::fmt::Display for BusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadConfig(message) => write!(f, "input bus config: {message}"),
            Self::TooManyStreams { count, limit } => write!(
                f,
                "input bus has {count} streams, limit {limit}"
            ),
            Self::StreamWidthMismatch {
                index,
                got,
                expected,
            } => write!(
                f,
                "input bus stream {index} declares output_channels {got}, but the bus is {expected} channels wide"
            ),
            Self::StreamBlockFramesMismatch {
                index,
                got,
                expected,
            } => write!(
                f,
                "input bus stream {index} declares block_frames {got}, but the bus uses {expected}"
            ),
            Self::BufferLength { got, expected } => write!(
                f,
                "output buffer has {got} samples, expected {expected} (block_frames * output_channels)"
            ),
            Self::StreamOutOfRange { index, streams } => {
                write!(
                    f,
                    "input bus stream index {index} is out of range ({streams} streams)"
                )
            }
            // 打印**消息**而不是错误名：错误名不含数字，用户看不出合法范围。
            Self::Stream { index, error } => write!(f, "input bus stream {index}: {error}"),
        }
    }
}

impl std::error::Error for BusError {}

impl BusError {
    /// 稳定错误名。
    ///
    /// 接 `&self`：`BusError` 不再是 `Copy`（见类型文档），按值取会从借用里移出去。
    pub fn name(&self) -> &'static str {
        match self {
            Self::BadConfig(_)
            | Self::TooManyStreams { .. }
            | Self::StreamWidthMismatch { .. }
            | Self::StreamBlockFramesMismatch { .. }
            | Self::BufferLength { .. } => "bad_config",
            Self::StreamOutOfRange { .. } => "stream_out_of_range",
            Self::Stream { .. } => "stream",
        }
    }
}

/// 一条总线的块输出结果（Copy；每块返回，不分配）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BusBlockOutcome {
    /// 总线流数。
    pub streams: usize,
    /// 本块真正有数据的流数。
    pub filled_streams: usize,
    /// 本块处于预热（未锚定/未达预填水位）的流数。
    pub warmup_streams: usize,
    /// 本块处于欠载的流数。
    pub underrun_streams: usize,
    /// 本块有效媒体帧数（至少一路 Filled 时 = block_frames，否则 0）。
    pub frames: usize,
    /// 本块 |sum| > 1.0 的样本数（未缩放写入）。
    pub over_range_samples: usize,
}

/// 总线累计统计（控制面快照；会分配 Vec，不能在 RT 路径调用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aes67InputBusStats {
    /// 已 fill 的块数。
    pub blocks: u64,
    /// 至少一路有数据的块数。
    pub filled_blocks: u64,
    /// 全静音块数（所有流 warmup/underrun）。
    pub silent_blocks: u64,
    /// 累计 |sum| > 1.0 的样本数。
    pub over_range_samples: u64,
    /// 每路 Aes67Input 的累计统计（长度 = 流数）。
    pub streams: Vec<Aes67InputStats>,
}

/// 多路 AES67 输入总线。
#[derive(Debug)]
pub struct Aes67InputBus {
    /// 输入宽度（帧交错声道数）；所有流一致。
    output_channels: usize,
    /// 块长（帧）；所有流一致。
    block_frames: usize,
    /// 每路独立抖动环。
    inputs: Vec<Aes67Input>,
    /// 单路 fill_block 的暂存块（复用；长度 = block_frames × output_channels）。
    scratch: Vec<f32>,
    /// f64 累加器（长度 = block_frames × output_channels）。
    mix: Vec<f64>,
    /// 累计计数（只在块路径做原子般的普通 u64 自增；由唯一所有者串行调用）。
    blocks: u64,
    filled_blocks: u64,
    silent_blocks: u64,
    over_range_samples: u64,
    /// 取块侧诊断开关（`KHAEN_FEED_TRACE=1`）：**构造期读一次**存 bool。
    ///
    /// 为什么不在 `fill_block` 里惰性查 env：那是 RT 路径，`std::env::var` 会分配 `String`，
    /// 让"首次 fill_block"分配（eeb5415 引入的缺陷，被 `tests/aes67_bus.rs` 的零分配门禁抓到）。
    /// 代价：改环境变量要重建总线/重启进程才生效——诊断开关本来就该在启动配置期定下来。
    trace: bool,
    /// 输入事件探针开关（`KHAEN_INPUT_PROBE=1`）：**构造期读一次**存 bool。
    ///
    /// 关闭时块路径只多这一次可预测的 bool 判断：不读时钟、不写事件、零分配。
    probe_enabled: bool,
    /// 每路 1 ms 淡出/淡入状态（构造期分配；[`FADE_MS`]）。
    stream_fades: Vec<StreamFade>,
    /// 淡出包络（1 → 0；长度 = `fade_frames`）。
    fade_out_env: Vec<f32>,
    /// 淡入包络（0 → 1；长度 = `fade_frames`）。
    fade_in_env: Vec<f32>,
    /// 淡出/淡入帧数（[`FADE_MS`] 按采样率折算）。
    fade_frames: usize,
}

impl Aes67InputBus {
    /// 每块调用一次：把每一路的自适应延迟轮询推进一步。
    ///
    /// `now_ns` 是**与收包到达时刻同一个单调钟**的时刻（ns）：块路径每块取一次，
    /// 全路共用。返回本轮是否发生了任何调整（只用于计数，不参与控制）。
    pub fn poll_adaptive_at(&mut self, block_ns: u64, now_ns: u64) -> bool {
        let block_frames = self.block_frames as u64;
        let mut adjusted = false;
        for input in &mut self.inputs {
            adjusted |= input.poll_adaptive_at(block_frames, block_ns, now_ns);
        }
        adjusted
    }

    /// 同 [Self::poll_adaptive_at]，但没有时钟时刻：各路按 `block_ns` 自己累计。
    /// **没有配置自适应时零成本**（每路第一行返回）。
    pub fn poll_adaptive(&mut self, block_ns: u64) -> bool {
        self.poll_adaptive_at(block_ns, 0)
    }

    /// 是否至少有一路启用了自适应（false 时块路径连时钟都不读）。
    pub fn adaptive_enabled(&self) -> bool {
        self.inputs.iter().any(Aes67Input::adaptive_enabled)
    }

    /// 用默认 ASRC 策略（读 `KHAEN_ASRC`，与单路输入一致）构造总线。
    ///
    /// 输入事件探针开关按 `KHAEN_INPUT_PROBE` 在**构造期**读一次（全部流共用一个开关）。
    pub fn new(streams: Vec<Aes67InputConfig>) -> Result<Self, BusError> {
        let probe = probe_from_env()?;
        let inputs = streams
            .iter()
            .enumerate()
            .map(|(index, config)| {
                Aes67Input::new_with_probe(config.clone(), probe)
                    .map_err(|error| BusError::Stream { index, error })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_inputs(streams, inputs, probe)
    }

    /// 显式指定 ASRC 插值方式构造总线（测试/需要绕过环境变量的接线用）。
    ///
    /// 探针开关仍按 `KHAEN_INPUT_PROBE` 读一次；要确定性开关用
    /// [`Self::new_with_asrc_and_probe`]。
    pub fn new_with_asrc(
        streams: Vec<Aes67InputConfig>,
        interp: Option<Interpolation>,
    ) -> Result<Self, BusError> {
        let probe = probe_from_env()?;
        Self::new_with_asrc_and_probe(streams, interp, probe)
    }

    /// 显式指定 ASRC 插值方式 + 探针开关（测试不碰进程环境变量；构造期一次分配事件环）。
    pub fn new_with_asrc_and_probe(
        streams: Vec<Aes67InputConfig>,
        interp: Option<Interpolation>,
        probe: bool,
    ) -> Result<Self, BusError> {
        let inputs = streams
            .iter()
            .enumerate()
            .map(|(index, config)| {
                Aes67Input::new_with_asrc_and_probe(config.clone(), interp, probe)
                    .map_err(|error| BusError::Stream { index, error })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_inputs(streams, inputs, probe)
    }

    fn from_inputs(
        streams: Vec<Aes67InputConfig>,
        inputs: Vec<Aes67Input>,
        probe_enabled: bool,
    ) -> Result<Self, BusError> {
        let Some(first) = streams.first() else {
            return Err(BusError::BadConfig("input bus needs at least one stream"));
        };
        if streams.len() > MAX_BUS_STREAMS {
            return Err(BusError::TooManyStreams {
                count: streams.len(),
                limit: MAX_BUS_STREAMS,
            });
        }
        let output_channels = first.output_channels;
        let block_frames = first.block_frames;
        for (index, config) in streams.iter().enumerate() {
            if config.output_channels != output_channels {
                return Err(BusError::StreamWidthMismatch {
                    index,
                    got: config.output_channels as u16,
                    expected: output_channels as u16,
                });
            }
            if config.block_frames != block_frames {
                return Err(BusError::StreamBlockFramesMismatch {
                    index,
                    got: config.block_frames,
                    expected: block_frames,
                });
            }
            // Aes67Input::new 已逐路校验；这里再保证 map 的槽位不越界（防御未来配置来源绕过）。
            if let Some(&slot) = config
                .channels_map
                .iter()
                .find(|slot| usize::from(**slot) >= output_channels)
            {
                return Err(BusError::Stream {
                    index,
                    // 带上具体槽位与总线宽度：界面上原样显示，必须能自己看懂。
                    error: InputError::ChannelsMapSlotOutOfRange {
                        slot,
                        output_channels: output_channels as u16,
                    },
                });
            }
        }
        let samples = output_channels
            .checked_mul(block_frames)
            .ok_or(BusError::BadConfig("input bus block size overflows usize"))?;
        // 诊断开关在构造期读一次：`fill_block` 是 RT 路径，不能在那里查 env（会分配）。
        let trace = std::env::var("KHAEN_FEED_TRACE")
            .map(|value| value == "1")
            .unwrap_or(false);
        // D-049：每路 1 ms 淡出/淡入（构造期分配包络与状态，块路径零分配）。
        let fade_frames = fade_frames_for(first.sample_rate);
        let (fade_out_env, fade_in_env) = fade_envelopes(fade_frames);
        let stream_fades = (0..streams.len())
            .map(|_| StreamFade::new(output_channels, fade_frames))
            .collect();
        Ok(Self {
            output_channels,
            block_frames,
            inputs,
            scratch: vec![0.0; samples],
            mix: vec![0.0; samples],
            blocks: 0,
            filled_blocks: 0,
            silent_blocks: 0,
            over_range_samples: 0,
            trace,
            probe_enabled,
            stream_fades,
            fade_out_env,
            fade_in_env,
            fade_frames,
        })
    }

    /// 1 ms 淡出/淡入的帧数（测试/文档口径；构造期固定）。
    pub fn fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 输入事件探针是否开启（构造期固定；块路径据此决定要不要读时钟）。
    pub fn probe_enabled(&self) -> bool {
        self.probe_enabled
    }

    /// 输入总线宽度（帧交错声道数）。
    pub fn output_channels(&self) -> usize {
        self.output_channels
    }

    /// 块长（帧）。
    pub fn block_frames(&self) -> usize {
        self.block_frames
    }

    /// 每块样本数 = block_frames × output_channels。
    pub fn samples_per_block(&self) -> usize {
        self.blocks_frames_samples()
    }

    fn blocks_frames_samples(&self) -> usize {
        self.block_frames * self.output_channels
    }

    /// 流数。
    pub fn stream_count(&self) -> usize {
        self.inputs.len()
    }

    /// 某一路的只读输入视图（诊断/测试；不要与块线程并发访问）。
    pub fn stream_input(&self, index: usize) -> Option<&Aes67Input> {
        self.inputs.get(index)
    }

    /// 喂一个 RTP 包给指定流，并带上**到达时刻**（`arrival_ns`，单调钟，ns）。
    ///
    /// `arrival_ns` 必须是收包处取的真实时钟，**不得**用块计数/块时长合成：
    /// 合成出来的到达序列会让自适应控制器把"假抖动"当成真抖动。
    /// `arrival_ns == 0` 等价于不带时刻（不采样探针）。
    ///
    /// 实时约束：不分配、不加锁、不做 IO、不 panic。
    pub fn feed_packet_at(
        &mut self,
        stream: usize,
        packet: &[u8],
        arrival_ns: u64,
    ) -> Result<FeedOutcome, BusError> {
        let Some(input) = self.inputs.get_mut(stream) else {
            return Err(BusError::StreamOutOfRange {
                index: stream,
                streams: self.inputs.len(),
            });
        };
        input
            .feed_packet_at(packet, arrival_ns)
            .map_err(|error| BusError::Stream {
                index: stream,
                error,
            })
    }

    /// 喂一个 RTP 包给指定流（不带到达时刻；探针不采样）。
    ///
    /// 实时约束：不分配、不加锁、不做 IO、不 panic。
    pub fn feed_packet(&mut self, stream: usize, packet: &[u8]) -> Result<FeedOutcome, BusError> {
        self.feed_packet_at(stream, packet, 0)
    }

    /// 某一路的自适应非 RT 快照（不分配、不加锁；越界返回 `None`）。
    pub fn adaptive_snapshot(&self, stream: usize) -> Option<AdaptiveSnapshot> {
        self.inputs.get(stream).map(Aes67Input::adaptive_snapshot)
    }

    /// 某一路的快照单元（可 clone 给状态线程；越界返回 `None`）。
    pub fn adaptive_snapshot_cell(&self, stream: usize) -> Option<&Arc<AdaptiveSnapshotCell>> {
        self.inputs
            .get(stream)
            .map(Aes67Input::adaptive_snapshot_cell)
    }

    /// 输出一块混音后的帧交错 f32（长度必须 = samples_per_block）。
    ///
    /// 每个流先独立 fill_block（未映射槽为 0，欠载/预热整块为 0），再按样本相加。
    /// 所有流都无数据时输出静音但照常返回（不 gate、不 panic）。
    pub fn fill_block(&mut self, out: &mut [f32]) -> Result<BusBlockOutcome, BusError> {
        self.fill_block_at(out, 0)
    }

    /// 同 [Self::fill_block]，但带上**块时刻**（`now_ns`，单调钟 ns）。
    ///
    /// 这个参数只服务输入事件探针（T319）：探针关闭时不读取（各流只多一次赋值），
    /// 由 `runtime` 在探针开启时才读一次时钟。每路事件带自己的流下标。
    pub fn fill_block_at(
        &mut self,
        out: &mut [f32],
        now_ns: u64,
    ) -> Result<BusBlockOutcome, BusError> {
        let expected = self.blocks_frames_samples();
        if out.len() != expected {
            return Err(BusError::BufferLength {
                got: out.len(),
                expected,
            });
        }
        self.mix.fill(0.0);
        let mut filled = 0usize;
        let mut warmup = 0usize;
        let mut underrun = 0usize;
        let block_frames = self.block_frames;
        let stream_count = self.inputs.len();
        for index in 0..stream_count {
            let stream = u16::try_from(index).unwrap_or(u16::MAX);
            let outcome = {
                let input = &mut self.inputs[index];
                let outcome = input.fill_block_at(&mut self.scratch, now_ns, stream);
                bus_fill_trace(
                    self.trace,
                    index,
                    &outcome.status,
                    input.cursor_state(),
                    input.jitter_fill(),
                    input.stats(),
                );
                outcome
            };
            // 块内**已到位的媒体帧数**：Filled = 整块（含 PLC 等长补位尾巴）；
            // Underrun = 块内先放的实际可用媒体（T343：游标不越过没到的媒体）；Warmup = 0。
            let media_frames = match outcome.status {
                BlockStatus::Filled => block_frames,
                BlockStatus::Underrun => outcome.frames.min(block_frames),
                BlockStatus::Warmup => 0,
                BlockStatus::WrongOutputLength { .. } => {
                    // scratch 长度由构造期固定，不可能走到这里；按配置错误上报而不是静默。
                    return Err(BusError::Stream {
                        index,
                        error: InputError::config(
                            "stream fill_block reported a wrong output length",
                        ),
                    });
                }
            };
            let complete = media_frames == block_frames;
            if complete {
                filled += 1;
            } else if outcome.status == BlockStatus::Underrun {
                underrun += 1;
            } else {
                warmup += 1;
            }
            self.mix_stream(index, media_frames, complete);
        }
        let mut over = 0usize;
        for (slot, sum) in out.iter_mut().zip(self.mix.iter()) {
            let value = *sum as f32;
            if value.abs() > 1.0 {
                over += 1;
            }
            *slot = value;
        }
        self.blocks = self.blocks.saturating_add(1);
        if filled > 0 {
            self.filled_blocks = self.filled_blocks.saturating_add(1);
        } else {
            self.silent_blocks = self.silent_blocks.saturating_add(1);
        }
        self.over_range_samples = self.over_range_samples.saturating_add(over as u64);
        Ok(BusBlockOutcome {
            streams: self.inputs.len(),
            filled_streams: filled,
            warmup_streams: warmup,
            underrun_streams: underrun,
            frames: if filled > 0 { self.block_frames } else { 0 },
            over_range_samples: over,
        })
    }

    /// 把一路的 `scratch`（本块已到位媒体 + 淡出/淡入）混入 `mix`。
    ///
    /// D-049：输入缺数据**不许硬切**。Aes67Input 的 PLC 只给丢包空洞写衰减尾巴，
    /// 真正的"没数据"帧保持数字 0；因此这里在媒体结束后补 1 ms 淡出，并在这路从
    /// "没填满"回到"填满"时给媒体加 1 ms 淡入（冷启动第一段媒体不淡入：逐位直通契约）。
    ///
    /// 实时约束：零分配、无锁、无 IO、不 panic（包络/状态都在构造期分配）。
    fn mix_stream(&mut self, index: usize, media_frames: usize, complete: bool) {
        let channels = self.output_channels;
        let block_frames = self.block_frames;
        let fade_frames = self.fade_frames;
        let fade = &mut self.stream_fades[index];
        // 恢复沿：这一路上一块没填满、这一块填满了 → 从 0 淡入（冷启动除外）。
        if complete && fade.was_incomplete && fade.ever_filled {
            fade.in_pos = 0;
        }
        let fade_in = fade.in_pos < fade_frames;
        let mut gain_pos = fade.in_pos;
        let mut last_gain = 1.0f32;
        for frame in 0..media_frames {
            let gain = if fade_in {
                self.fade_in_env[gain_pos.min(fade_frames - 1)]
            } else {
                1.0
            };
            last_gain = gain;
            let source = frame * channels;
            let destination = source;
            for channel in 0..channels {
                self.mix[destination + channel] += f64::from(self.scratch[source + channel] * gain);
            }
            if fade_in && gain_pos < fade_frames {
                gain_pos += 1;
            }
        }
        fade.in_pos = if fade_in {
            gain_pos.min(fade_frames)
        } else {
            fade_frames
        };
        if complete {
            // 填满了：记下最后实际写出的样本（下一次淡出的起点），淡出回到空闲。
            let last = (block_frames - 1) * channels;
            for channel in 0..channels {
                fade.last[channel] = self.scratch[last + channel] * last_gain;
            }
            fade.out_pos = fade_frames;
            fade.was_incomplete = false;
            fade.ever_filled = true;
            return;
        }
        // 没填满：媒体之后（或整块）从最后一个媒体样本 1 ms 淡出到 0。
        if media_frames > 0 {
            let last = (media_frames - 1) * channels;
            for channel in 0..channels {
                fade.last[channel] = self.scratch[last + channel] * last_gain;
            }
            fade.out_pos = 0;
        } else if fade.out_pos >= fade_frames && fade.ever_filled {
            // 上一块有声、这一块整块没媒体：从这里开始淡出。
            fade.out_pos = 0;
        }
        if fade.out_pos < fade_frames && fade.last.iter().any(|sample| *sample != 0.0) {
            let mut frame = media_frames;
            let mut written = fade.out_pos;
            while frame < block_frames && written < fade_frames {
                let envelope = f64::from(self.fade_out_env[written]);
                let destination = frame * channels;
                for channel in 0..channels {
                    self.mix[destination + channel] += f64::from(fade.last[channel]) * envelope;
                }
                written += 1;
                frame += 1;
            }
            fade.out_pos = written;
            if fade.out_pos >= fade_frames {
                // 淡出完成：归零，后续块不再重复从旧样本淡出。
                fade.last.fill(0.0);
            }
        }
        fade.was_incomplete = true;
    }

    /// 累计统计快照（分配 Vec；控制面/测试用，不能在 RT 路径调用）。
    pub fn stats(&self) -> Aes67InputBusStats {
        Aes67InputBusStats {
            blocks: self.blocks,
            filled_blocks: self.filled_blocks,
            silent_blocks: self.silent_blocks,
            over_range_samples: self.over_range_samples,
            streams: self.inputs.iter().map(Aes67Input::stats).collect(),
        }
    }
}

/// 读 `KHAEN_INPUT_PROBE`：总线级开关（bus 的 `BadConfig` 带点名原因，不静默回退）。
fn probe_from_env() -> Result<bool, BusError> {
    probe_enabled_from_env().map_err(BusError::BadConfig)
}

/// 取块侧诊断（`KHAEN_FEED_TRACE=1`，构造期已读进 `Aes67InputBus::trace`）：
/// 每 500 块打印每流的 status 与游标，用于判定 fill_block 是否真的进了消费分支。
///
/// 实时约束：`trace == false` 时只做一次 bool 判断就返回；`trace == true` 也只有
/// 一个原子自增（打印只在每 500 块发生）。**这里不查 env、不分配、不加锁。**
fn bus_fill_trace(
    trace: bool,
    index: usize,
    status: &BlockStatus,
    cursor: (u64, u64, bool),
    jitter_fill: usize,
    stats: Aes67InputStats,
) {
    if !trace {
        return;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    if !n.is_multiple_of(500) {
        return;
    }
    eprintln!(
        "khaen-busfill: stream={} status={:?} read={} written={} prefill_done={} jitter_fill={} packets={} late={} ov={} un={} re={}",
        index, status, cursor.0, cursor.1, cursor.2, jitter_fill, stats.packets, stats.late, stats.overruns, stats.underruns, stats.reanchors
    );
}
