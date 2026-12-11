//! 多路 AES67 输入总线（IO I3a）：每路独立抖动环/ASRC，按各自的 channels_map 稀疏混入
//! 同一条帧交错输入总线。
//!
//! # 混音语义（与总方案 IO/混音段一致）
//!
//! - 每路只写自己 `channels_map` 指定的槽位，未映射槽位是 0；
//! - 多个流写到同一槽位时按样本相加（f64 累加，最后转 f32），**不是** last-wins；
//! - 断流/欠载/未锚定的流按贡献 0 处理：不 gate 其它流，也不断开总线；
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
        })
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
        for (index, input) in self.inputs.iter_mut().enumerate() {
            let stream = u16::try_from(index).unwrap_or(u16::MAX);
            let outcome = input.fill_block_at(&mut self.scratch, now_ns, stream);
            bus_fill_trace(
                self.trace,
                index,
                &outcome.status,
                input.cursor_state(),
                input.jitter_fill(),
                input.stats(),
            );
            match outcome.status {
                BlockStatus::Filled => {
                    filled += 1;
                    for (mix, sample) in self.mix.iter_mut().zip(self.scratch.iter()) {
                        *mix += f64::from(*sample);
                    }
                }
                BlockStatus::Warmup => warmup += 1,
                BlockStatus::Underrun => underrun += 1,
                BlockStatus::WrongOutputLength { .. } => {
                    // scratch 长度由构造期固定，不可能走到这里；按配置错误上报而不是静默。
                    return Err(BusError::Stream {
                        index,
                        error: InputError::config(
                            "stream fill_block reported a wrong output length",
                        ),
                    });
                }
            }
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
