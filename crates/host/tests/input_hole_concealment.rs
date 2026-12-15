//! 输入缺失不是故障（D-048/D-049，2026-12-13 产品口径；本文件取代 T52 的过渡断言）。
//!
//! 现场口径（用户原话）：卡就卡了，真没接到、缓冲区也没有了，就补零就行了。本文件锁住：
//!
//! - **输入没凑满块不算故障**：块内补零、图继续前进，永不 Faulted、永不 hard_mute；
//! - **连续无包**只累计饥饿计数（`input.underruns`）并把饥饿事件反馈给自适应控制器；
//!   `state` 保持 running，`fault_latched` 不受影响；
//! - **故障判据在收包侧**：超过 [`STREAM_ABSENT_MS`] 没有任何包才在状态里报
//!   `source_absent=true` + 原因（`no_packet_yet` / `source_silent` / `receiver_stopped`），
//!   它是状态不是故障；
//! - **收包恢复**：下一块立即有真实媒体，没有 188 块的自动恢复窗口；
//! - **冷启动无包**：也只静音（补零），不快速锁存；
//! - 用户静音与输入缺失互不干扰。
//!
//! 全部使用假包源 + 假 PCM 设备，Windows 本机可跑；真机听感由 lead 验收，这里标 NOT_RUN。

use std::collections::VecDeque;
use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use khaen_host::aes67_input::Aes67InputConfig;
use khaen_host::alsa_backend::{PcmError, PcmFault, PcmOutput, BYTES_PER_SAMPLE};
use khaen_host::backend::{BackendError, DeviceConfig};
use khaen_host::engine::EngineConfig;
use khaen_host::owner::DeviceId;
use khaen_host::runtime::{
    codes, source_absence, InputSourceStatus, PacketSource, ReceiverConfig, Runtime, RuntimeConfig,
    SupervisorOptions, UnloadedPolicy, STREAM_ABSENT_MS,
};
use khaen_host::safety::{RuntimeState, SafetyPolicy, SafetySupervisor};

// ===========================================================================
// 测试常量 / 假 PCM 设备 / 假包源（与 tests/runtime.rs 同口径，独立实现）
// ===========================================================================

const SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: usize = 128;
const CHANNELS: usize = 1;
const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const L24_SCALE: f32 = 8_388_608.0;

/// 假 PCM 设备：把每块写进来的 S24_3LE 字节拷进预分配缓冲（零分配、无设备 IO）。
#[derive(Debug)]
struct FakePcm {
    config: Option<DeviceConfig>,
    captured: Vec<u8>,
    writes: u64,
}

impl PcmOutput for FakePcm {
    fn open(config: &DeviceConfig) -> Result<Self, BackendError> {
        Ok(Self {
            config: Some(config.clone()),
            captured: vec![0u8; config.output_samples_per_block() * BYTES_PER_SAMPLE],
            writes: 0,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<usize, PcmError> {
        let bytes_per_frame = match self.config.as_ref() {
            Some(config) => config.output_channels * BYTES_PER_SAMPLE,
            None => return Err(PcmError::Fatal("fake pcm not open")),
        };
        assert_eq!(bytes.len(), self.captured.len(), "fake pcm block size");
        self.captured.copy_from_slice(bytes);
        self.writes += 1;
        Ok(bytes.len() / bytes_per_frame)
    }

    fn prepare(&mut self, _fault: PcmFault) -> Result<(), BackendError> {
        Ok(())
    }

    fn available(&self) -> Result<usize, PcmError> {
        Ok(self
            .config
            .as_ref()
            .map_or(0, |config| config.block_frames * 4))
    }

    fn close(&mut self) {
        self.config = None;
    }
}

#[derive(Clone, Default)]
struct FakeSourceHandle {
    packets: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl FakeSourceHandle {
    fn send(&self, packet: Vec<u8>) {
        self.packets
            .lock()
            .expect("fake source queue")
            .push_back(packet);
    }
}

struct FakeSource {
    handle: FakeSourceHandle,
}

impl PacketSource for FakeSource {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let packet = {
            let mut queue = self.handle.packets.lock().expect("fake source queue");
            queue.pop_front()
        };
        match packet {
            Some(packet) => {
                let len = packet.len().min(buf.len());
                buf[..len].copy_from_slice(&packet[..len]);
                Ok(len)
            }
            None => {
                // 空闲时短暂睡眠后返回 WouldBlock：收包线程能在有限时间内看到停止标志。
                thread::sleep(Duration::from_micros(200));
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
        }
    }
}

// ===========================================================================
// 夹具
// ===========================================================================

fn stream_config(addr: Ipv4Addr) -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: addr,
        port: 5004,
        payload_type: PT,
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        channels_map: (0..CHANNELS as u16).collect(),
        output_channels: CHANNELS,
        block_frames: BLOCK_FRAMES,
        // 0 = 不预填：凑够一块就出（测试要精确控制"哪一块有输入"）。
        jitter_target_frames: 0,
        expected_ssrc: None,
        adaptive: false,
        adaptive_min_frames: 0,
    }
}

fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        additional_inputs: Vec::new(),
        capture: None,
        input: stream_config(Ipv4Addr::new(239, 69, 0, 1)),
        engine: EngineConfig {
            block_frames: BLOCK_FRAMES,
            sample_rate: SAMPLE_RATE,
            input_channels: CHANNELS,
            output_channels: CHANNELS,
        },
        device: DeviceConfig {
            device: DeviceId::new("fake-source-watchdog-pcm"),
            sample_rate: SAMPLE_RATE,
            block_frames: BLOCK_FRAMES,
            input_channels: CHANNELS,
            output_channels: CHANNELS,
        },
        safety: SafetyPolicy::default(),
        receiver: ReceiverConfig::default(),
        supervisor: SupervisorOptions::default(),
        unloaded_policy: UnloadedPolicy::Passthrough,
    }
}

fn runtime() -> (Runtime<FakePcm>, FakeSourceHandle) {
    let handle = FakeSourceHandle::default();
    let source = FakeSource {
        handle: handle.clone(),
    };
    let runtime =
        Runtime::<FakePcm>::with_source(runtime_config(), source).expect("source watchdog runtime");
    (runtime, handle)
}

/// 两路输入：主流 + additional_inputs[0]（各自独立假包源）。
fn runtime_two() -> (Runtime<FakePcm>, FakeSourceHandle, FakeSourceHandle) {
    let primary = FakeSourceHandle::default();
    let second = FakeSourceHandle::default();
    let mut config = runtime_config();
    config.additional_inputs = vec![stream_config(Ipv4Addr::new(239, 69, 0, 2))];
    let runtime = Runtime::<FakePcm>::with_sources(
        config,
        vec![
            Box::new(FakeSource {
                handle: primary.clone(),
            }),
            Box::new(FakeSource {
                handle: second.clone(),
            }),
        ],
    )
    .expect("two-stream runtime");
    (runtime, primary, second)
}

/// 组一个 RTP 包（12 字节基础头 + L24 payload）。
fn packet(sequence: u16, timestamp: u32, samples: &[i32]) -> Vec<u8> {
    packet_with_pt(PT, sequence, timestamp, samples)
}

fn packet_with_pt(pt: u8, sequence: u16, timestamp: u32, samples: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + samples.len() * 3);
    out.push(0x80);
    out.push(pt);
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.extend_from_slice(&SSRC.to_be_bytes());
    for &sample in samples {
        let raw = (sample as u32) & 0x00ff_ffff;
        out.push((raw >> 16) as u8);
        out.push((raw >> 8) as u8);
        out.push(raw as u8);
    }
    out
}

fn decoded(raw: i32) -> f32 {
    raw as f32 / L24_SCALE
}

/// 等待收包线程把注入的包推进 SPSC（看到计数即槽位/看门狗已可见）。
fn wait_for_packets(runtime: &Runtime<FakePcm>, expected: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.receiver().stats().packets_received < expected {
        assert!(
            Instant::now() < deadline,
            "receiver delivered only {} of {expected} packets",
            runtime.receiver().stats().packets_received
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// 送一块输入（一个包 = 一块媒体）+ 等入队 + 跑一块，返回输出块副本。
fn run_filled_block(
    runtime: &mut Runtime<FakePcm>,
    handle: &FakeSourceHandle,
    sequence: u16,
    timestamp: u32,
    value: i32,
    expected_packets: u64,
) -> Vec<f32> {
    let samples = vec![value; BLOCK_FRAMES * CHANNELS];
    handle.send(packet(sequence, timestamp, &samples));
    wait_for_packets(runtime, expected_packets);
    runtime.run_block().expect("filled block").to_vec()
}

/// 跑一块"没有新输入"的块（本块补零）。
fn run_hole_block(runtime: &mut Runtime<FakePcm>) -> Vec<f32> {
    runtime.run_block().expect("starved block").to_vec()
}

fn run_holes(runtime: &mut Runtime<FakePcm>, count: u32) {
    for _ in 0..count {
        assert_starved_tail(&run_hole_block(runtime), "starved block");
    }
}

/// 缺数据块：媒体结束处有 1 ms 淡出（D-049：不许硬切），淡出结束后的补零帧必须逐位为 0。
/// 块长 128 帧 > 1 ms = 48 帧，所以前半块可能带淡出尾巴、后半块必须是数字静音。
fn assert_starved_tail(block: &[f32], what: &str) {
    assert!(
        block[BLOCK_FRAMES / 2..]
            .iter()
            .all(|sample| sample.to_bits() == 0),
        "{what}: 淡出结束后的补零帧必须是整块数字静音"
    );
}

fn assert_silent(block: &[f32], what: &str) {
    assert!(
        block.iter().all(|sample| sample.to_bits() == 0),
        "{what}: 补零块必须是整块数字静音"
    );
}

fn assert_bits(actual: &[f32], value: i32, what: &str) {
    let expected = decoded(value);
    assert_eq!(
        actual.len(),
        BLOCK_FRAMES * CHANNELS,
        "{what}: block length"
    );
    for (index, sample) in actual.iter().enumerate() {
        assert_eq!(
            sample.to_bits(),
            expected.to_bits(),
            "{what}: sample {index} must be bit-exact passthrough"
        );
    }
}

/// 恢复块：PLC 会从静音/补位区淡入（1 ms = 48 帧），因此不要求整块逐位，但必须有真实
/// 媒体、且尾部逐位（证明"下一块就出声"，不是被锁存后还要等恢复窗口）。
fn assert_media_resumed(block: &[f32], value: i32, what: &str) {
    let expected = decoded(value).to_bits();
    let exact = block
        .iter()
        .filter(|sample| sample.to_bits() == expected)
        .count();
    assert!(
        exact >= BLOCK_FRAMES / 2,
        "{what}: at least half of the block must be real media (PLC fade-in allowed), got {exact}"
    );
    assert_eq!(
        block[BLOCK_FRAMES - 1].to_bits(),
        expected,
        "{what}: tail must be bit-exact media"
    );
}

fn source0(runtime: &Runtime<FakePcm>) -> InputSourceStatus {
    *runtime
        .status()
        .input_sources
        .first()
        .expect("AES67 mode always reports one source status")
}

// ===========================================================================
// 策略数字（产品口径钉死）
// ===========================================================================

// 收包侧判据阈值的**编译期**校验（改小会直接编译失败；取值理由见
// runtime::STREAM_ABSENT_MS 文档）：≥10× 实测最大到达间隔 6 ms、> 一次重锚+预热 32 ms、
// 早于 T52 的 250 ms。
const _: () = assert!(STREAM_ABSENT_MS >= 10 * 6);
const _: () = assert!(STREAM_ABSENT_MS > 32);
const _: () = assert!(STREAM_ABSENT_MS < 250);

#[test]
fn policy_numbers_are_pinned_to_product_definition() {
    assert_eq!(STREAM_ABSENT_MS, 200);
    // T52 的两个数字只留统计口径：250 ms 折算仍是 48 kHz/128 帧 = 94 块。
    assert_eq!(SafetyPolicy::INPUT_HOLE_TOLERANCE_MS, 250);
    assert_eq!(
        SafetyPolicy::input_hole_tolerance_blocks(48_000, 128),
        SafetyPolicy::INPUT_HOLE_TOLERANCE_BLOCKS_48K_128
    );
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(48_000, 128), 94);
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(48_000, 256), 47);
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(44_100, 128), 87);
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(96_000, 128), 188);
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(48_000, 0), 12_000);

    // 默认自动恢复窗口不变（188 块 ≈ 0.5 s），只服务历史上锁存的旧路径与其它 Automatic 故障。
    let policy = SafetyPolicy::default();
    assert_eq!(policy.auto_clear_clean_blocks, 188);
    assert_eq!(
        policy.auto_clear_clean_blocks,
        SafetyPolicy::AUTO_CLEAR_CLEAN_BLOCKS_48K_128
    );

    // 监督器 API 语义不变（外部/旧路径入口）：note_underrun 3 次仍锁存。
    let mut supervisor = SafetySupervisor::new(SafetyPolicy::default());
    supervisor.start();
    assert!(!supervisor.note_underrun());
    assert!(!supervisor.note_underrun());
    assert!(supervisor.note_underrun());
    assert_eq!(supervisor.state(), RuntimeState::Faulted);
}

// ===========================================================================
// ① 消费侧没数据（包刚来过）：补零、计饥饿、不故障、不 hard_mute
// ===========================================================================

#[test]
fn three_starved_blocks_with_live_source_do_not_fault_and_are_zero_filled() {
    let (mut runtime, handle) = runtime();

    let filled = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    assert_bits(&filled, 1_000, "first filled block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert_eq!(status.last_error, None);
    assert!(status.fault.is_none());
    assert!(!status.fault_latched);
    let source = status.input_sources[0];
    assert!(!source.source_absent, "包刚到过：源不缺席");
    assert_eq!(source.reason, None);

    // 连续 3 块没有新数据，但包刚刚到过（远小于 STREAM_ABSENT_MS）：
    // 旧实现会在这里开始数"连续无输入"，本实现只补零 + 计饥饿。
    run_holes(&mut runtime, 3);
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Running,
        "消费侧没数据不许把整机锁成 Faulted"
    );
    assert!(status.fault.is_none(), "不许有现役故障记录");
    assert!(!status.fault_latched);
    assert!(
        !runtime.has_pending_fault(),
        "不许产生待上报故障（否则控制路径 poll 就锁存了）"
    );
    assert_eq!(
        status.last_error,
        Some(codes::UNDERRUN),
        "最近的输入缺口仍要可见（last_error 是最近一次错误语义）"
    );
    assert!(
        !status.output_stage.hard_muted,
        "输入缺口不许走安全硬静音：块内是补零，不是 hard_mute"
    );
    assert_eq!(status.output_stage.hard_muted_blocks, 0);
    assert!(
        status.input.underruns >= 3,
        "饥饿计数 must >= 3: {}",
        status.input.underruns
    );
    let source = status.input_sources[0];
    assert!(!source.source_absent, "最近有包就不是源缺席");
    assert!(
        source.absent_ms.is_some_and(|ms| ms < STREAM_ABSENT_MS),
        "最近一次收包仍在阈值内: {:?}",
        source.absent_ms
    );

    // 下一块输入回来：立即出声（PLC 只做 1 ms 淡入，没有锁存/恢复窗口）。
    let recovered = run_filled_block(&mut runtime, &handle, 1, BLOCK_FRAMES as u32, -2_000, 2);
    assert_media_resumed(&recovered, -2_000, "block after the starvation");
    let steady = run_filled_block(&mut runtime, &handle, 2, 2 * BLOCK_FRAMES as u32, -2_000, 3);
    assert_bits(&steady, -2_000, "steady block after the resume fade");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!status.muted, "输入缺口不许顺手动用户静音");
}

// ===========================================================================
// ② 超过 STREAM_ABSENT_MS 没包：状态上报（不是故障）；收包恢复下一块就出声
// ===========================================================================

#[test]
fn source_silent_beyond_threshold_is_reported_not_faulted() {
    let (mut runtime, handle) = runtime();
    let _first = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    assert_eq!(runtime.status().state, RuntimeState::Running);

    // 连续 94 块（T52 的旧锁存点）没有数据：仍然 running、没有 pending。
    run_holes(&mut runtime, 94);
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(!runtime.has_pending_fault());
    assert!(!status.output_stage.hard_muted);

    // 等过阈值：收包侧判据报 source_absent + 原因，但状态/故障标志一动不动。
    thread::sleep(Duration::from_millis(STREAM_ABSENT_MS + 100));
    let hole = run_hole_block(&mut runtime);
    assert_silent(&hole, "absent block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!status.fault_latched);
    assert!(!runtime.has_pending_fault(), "源缺席也不许产生待上报故障");
    assert_eq!(status.fault_auto_clear_blocks_left, 0);
    assert!(
        !status.output_stage.hard_muted,
        "源缺席时输出是补零，不是 hard_mute"
    );
    assert_eq!(status.output_stage.hard_muted_blocks, 0);
    let source = status.input_sources[0];
    assert!(
        source.source_absent,
        "超过 STREAM_ABSENT_MS 没包必须报源缺席"
    );
    assert_eq!(source.reason, Some(source_absence::SOURCE_SILENT));
    assert!(
        source.absent_ms.is_some_and(|ms| ms >= STREAM_ABSENT_MS),
        "absent_ms must be >= {STREAM_ABSENT_MS}: {:?}",
        source.absent_ms
    );
    assert_eq!(
        runtime.safety().status().total_faults,
        0,
        "全程一次故障都没有"
    );

    // 收包恢复：下一块立即有真实媒体（没有 188 块自动恢复窗口，也没有清故障步骤）。
    let recovered = run_filled_block(&mut runtime, &handle, 1, BLOCK_FRAMES as u32, -2_000, 2);
    assert_media_resumed(
        &recovered,
        -2_000,
        "first block after the source comes back",
    );
    let steady = run_filled_block(&mut runtime, &handle, 2, 2 * BLOCK_FRAMES as u32, -2_000, 3);
    assert_bits(&steady, -2_000, "steady block after the resume fade");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert_eq!(status.fault_auto_clear_blocks_left, 0);
    assert_eq!(status.output_stage.hard_muted_blocks, 0);
    let source = status.input_sources[0];
    assert!(!source.source_absent);
    assert_eq!(source.reason, None);
    assert!(source.absent_ms.is_some_and(|ms| ms < STREAM_ABSENT_MS));
}

// ===========================================================================
// ③ 冷启动无包：同样只补零，不快速锁存；首个包到达即出声
// ===========================================================================

#[test]
fn cold_start_without_packets_is_silent_and_not_faulted() {
    let (mut runtime, handle) = runtime();

    // 刚构造：本次会话一个包都没有 → no_packet_yet（还不知道源会不会来）。
    let fresh = runtime.status();
    // 还没跑过块：监督器仍是 Idle（不因为"输入没数据"就进任何故障态）。
    assert_eq!(fresh.state, RuntimeState::Idle);
    assert!(fresh.fault.is_none());
    let source = fresh.input_sources[0];
    assert!(source.source_absent);
    assert_eq!(source.reason, Some(source_absence::NO_PACKET_YET));
    assert_eq!(source.absent_ms, None, "没有参考时刻时不编毫秒数");

    // 持续没包但跑着块：仍然只补零，绝不锁存；超过阈值后原因升级成 source_silent。
    thread::sleep(Duration::from_millis(STREAM_ABSENT_MS + 100));
    run_holes(&mut runtime, 250);
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!status.fault_latched);
    assert!(
        !runtime.has_pending_fault(),
        "冷启动无包不许快速 fail-closed"
    );
    assert_eq!(status.fault_auto_clear_blocks_left, 0);
    assert!(!status.output_stage.hard_muted);
    assert_eq!(status.output_stage.hard_muted_blocks, 0);
    let source = status.input_sources[0];
    assert!(source.source_absent, "一个包都没到 = 无信号");
    assert_eq!(source.reason, Some(source_absence::SOURCE_SILENT));
    assert!(source.absent_ms.is_some_and(|ms| ms >= STREAM_ABSENT_MS));
    assert_eq!(status.last_error, Some(codes::UNDERRUN));

    // 第一个包到达：下一块就能出声，没有任何锁存/恢复等待。
    let first = run_filled_block(&mut runtime, &handle, 0, 0, 1_234, 1);
    assert_bits(&first, 1_234, "first audible block after cold start");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(!status.input_sources[0].source_absent);
    assert_eq!(status.input_sources[0].reason, None);
}

// ===========================================================================
// ④ 判定表：有包/无包 × 本块是否凑满
// ===========================================================================

#[test]
fn decision_table_packets_vs_block_fill() {
    let (mut runtime, handle) = runtime();
    let mut sent = 0u64;

    // 行 1：有包 + 本块凑满 → 有媒体、源不缺席、零故障。
    let block = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    sent += 1;
    assert_bits(&block, 1_000, "row 1: packets arrive, block filled");
    let status = runtime.status();
    assert!(!status.input_sources[0].source_absent);
    assert!(status.fault.is_none());
    assert!(!status.output_stage.hard_muted);

    // 行 2：有包 + 本块没凑满（错误的 payload type：包到了但不产生媒体）
    // → 补零、计饥饿、**源不缺席**（这正是"缓冲/重锚让消费侧没数据"的现场形态）。
    for index in 0..4u16 {
        handle.send(packet_with_pt(
            99,
            index,
            0,
            &vec![0i32; BLOCK_FRAMES * CHANNELS],
        ));
        sent += 1;
        wait_for_packets(&runtime, sent);
        assert_starved_tail(&run_hole_block(&mut runtime), "row 2: starved block");
        thread::sleep(Duration::from_millis(60));
    }
    let source = source0(&runtime);
    assert!(
        !source.source_absent,
        "包还在到（即使不产生媒体）：源没有缺席，不许把消费侧饥饿当故障"
    );
    assert_eq!(source.reason, None);
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!runtime.has_pending_fault());
    assert!(!status.output_stage.hard_muted);
    assert!(status.input.underruns >= 4);

    // 行 3：无包 + 本块没凑满，且已超阈值 → 补零 + 源缺席上报；仍不故障、不 hard_mute。
    thread::sleep(Duration::from_millis(STREAM_ABSENT_MS + 100));
    let absent_block = run_hole_block(&mut runtime);
    assert_silent(&absent_block, "row 3: absent block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!runtime.has_pending_fault());
    assert!(!status.output_stage.hard_muted);
    let source = status.input_sources[0];
    assert!(source.source_absent);
    assert_eq!(source.reason, Some(source_absence::SOURCE_SILENT));

    // 行 4：无包 + 本块凑满 —— 不可能发生（没有包就没有媒体），这里用"包到了但块填满"
    // 的组合验证另一个方向：帧到达后状态立刻回到有信号。
    let block = run_filled_block(
        &mut runtime,
        &handle,
        5,
        BLOCK_FRAMES as u32,
        2_000,
        sent + 1,
    );
    assert_media_resumed(&block, 2_000, "row 4: packets arrive again, block filled");
    let steady = run_filled_block(
        &mut runtime,
        &handle,
        6,
        2 * BLOCK_FRAMES as u32,
        2_000,
        sent + 2,
    );
    assert_bits(&steady, 2_000, "row 4 steady: media continues");
    assert!(!source0(&runtime).source_absent);
    assert!(runtime.status().fault.is_none());
}

// ===========================================================================
// ⑤ 两路里只有一路缺席：逐路报告；另一路照常出声，整机不故障
// ===========================================================================

#[test]
fn only_one_of_two_streams_absent_is_reported_per_stream() {
    let (mut runtime, primary, _second) = runtime_two();
    let samples = vec![1_000i32; BLOCK_FRAMES * CHANNELS];
    primary.send(packet(0, 0, &samples));
    wait_for_packets(&runtime, 1);
    let block = runtime.run_block().expect("one stream filled").to_vec();
    assert_bits(
        &block,
        1_000,
        "primary stream passthrough with the second absent",
    );

    let status = runtime.status();
    assert_eq!(status.input_sources.len(), 2, "两路各一项状态");
    assert!(!status.input_sources[0].source_absent, "主流有包");
    assert!(status.input_sources[1].source_absent, "第二路从没来过包");
    assert_eq!(
        status.input_sources[1].reason,
        Some(source_absence::NO_PACKET_YET)
    );
    assert_eq!(
        status
            .input_sources
            .iter()
            .filter(|source| source.source_absent)
            .count(),
        1
    );
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!runtime.has_pending_fault());
    assert!(!status.output_stage.hard_muted);

    // 主流继续有包、第二路超过阈值缺席：仍然逐路报告、整机 running、输出还是主流媒体。
    thread::sleep(Duration::from_millis(STREAM_ABSENT_MS + 100));
    let samples = vec![2_000i32; BLOCK_FRAMES * CHANNELS];
    primary.send(packet(1, BLOCK_FRAMES as u32, &samples));
    wait_for_packets(&runtime, 2);
    let block = runtime.run_block().expect("primary still filled").to_vec();
    assert_bits(
        &block,
        2_000,
        "primary audio survives the second stream being absent",
    );
    let status = runtime.status();
    assert!(!status.input_sources[0].source_absent);
    assert!(status.input_sources[1].source_absent);
    assert_eq!(
        status.input_sources[1].reason,
        Some(source_absence::SOURCE_SILENT)
    );
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
}

// ===========================================================================
// ⑥ 用户静音与输入缺失互不干扰
// ===========================================================================

#[test]
fn user_mute_and_input_starvation_are_independent() {
    let (mut runtime, handle) = runtime();
    let warm = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    assert_bits(&warm, 1_000, "warm-up block");
    assert_eq!(runtime.status().state, RuntimeState::Running);

    // 用户静音：块边界生效，输出清零。
    let receipt = runtime.request_mute(true);
    assert!(!receipt.idempotent);
    let muted = run_filled_block(&mut runtime, &handle, 1, BLOCK_FRAMES as u32, 1_000, 2);
    assert_silent(&muted, "user-muted block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Muted);
    assert!(status.muted);
    assert!(status.output_stage.program_mute_applied);

    // 输入缺失：输出仍静音，但既不是故障也不是硬静音；用户静音保持。
    let hole = run_hole_block(&mut runtime);
    assert_silent(&hole, "user-muted starved block");
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Muted,
        "输入缺失不许顶掉用户静音状态"
    );
    assert!(status.muted);
    assert!(status.output_stage.program_mute_applied);
    assert!(!status.output_stage.hard_muted, "用户静音不是 hard_mute");
    assert!(status.fault.is_none());
    assert!(!runtime.has_pending_fault());
    assert!(runtime.safety().user_mute_requested(), "用户意图仍被记住");

    // 输入恢复后仍是用户静音（静音不会被输入缺失/恢复顺手解开）。
    let recovered = run_filled_block(&mut runtime, &handle, 2, 2 * BLOCK_FRAMES as u32, 2_000, 3);
    assert_silent(&recovered, "recovered but user-muted block");
    assert_eq!(runtime.status().state, RuntimeState::Muted);

    // 解除用户静音 → 恢复出声，安全状态是 Running（输入缺失没有留下故障）。
    runtime.request_mute(false);
    let audible = run_filled_block(&mut runtime, &handle, 3, 3 * BLOCK_FRAMES as u32, 4_000, 4);
    assert_bits(&audible, 4_000, "unmuted block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(!status.muted);
    assert!(status.fault.is_none());
    assert_eq!(status.output_stage.hard_muted_blocks, 0);

    // 监督器层：note_underrun 的旧 API 语义不变，用户静音不被自动恢复顺手解除。
    let mut supervisor = SafetySupervisor::new(SafetyPolicy::default());
    supervisor.start();
    supervisor.set_user_mute(true);
    assert_eq!(supervisor.state(), RuntimeState::Muted);
    for _ in 0..3 {
        supervisor.note_underrun();
    }
    assert_eq!(supervisor.state(), RuntimeState::Faulted);
    assert!(supervisor.user_mute_requested());
    for _ in 0..188 {
        supervisor.note_block_ok();
    }
    assert_eq!(supervisor.state(), RuntimeState::Muted);
    assert!(supervisor.requires_mute());
    assert!(supervisor.user_mute_requested());
    assert!(!supervisor.fault_requires_mute());
}
