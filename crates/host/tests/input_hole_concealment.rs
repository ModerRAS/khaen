//! 输入空洞容忍（2026-12-13 N150 产品缺陷）：瞬时空洞只补静音、不锁整机，恢复要快。
//!
//! 现场证据：两路 RTP 最大到达间隔 6 ms / 3 ms（tcpdump 60 s 无 100 ms 以上空洞），
//! 但旧实现「连续 3 块无输入 → 锁存欠载」+「锁存后要 1875 个干净块才自动恢复」把一次
//! 6 ms 抖动放大成约 5 s 的整机 fail-closed 静音（state 在 running/faulted 之间跳，
//! journal 反复打 "safety requires mute"）。
//!
//! 这里锁住产品口径（详见 crates/host/src/safety.rs 模块文档），数字都写死：
//! - 一块空洞：本块整块静音（fail-closed），但不进 Faulted、不产生待上报故障、
//!   不动用户静音，下一块输入回来逐位恢复；
//! - 连续空洞到容忍阈值（48 kHz/128 帧下 250 ms = 94 块）才 note_fault(Underrun)；
//! - 锁存后连续 188 个干净块（约 0.5 s）自动恢复，保留 last_fault 作为"已恢复"显示；
//! - 空洞块不算干净块：输入仍缺失时不得"假恢复"（否则又是 running/faulted 反复跳）；
//! - 用户静音与空洞互不干扰；处理器等非自动恢复故障仍必须人工确认（只放宽输入欠载）。
//!
//! 全部使用假包源 + 假 PCM 设备，Windows 本机可跑。
//! 真机听感（N150 + 真实 AES67 两路输入）由 lead 验收，这里标 NOT_RUN。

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
    codes, PacketSource, ReceiverConfig, Runtime, RuntimeConfig, SupervisorOptions, UnloadedPolicy,
};
use khaen_host::safety::{FaultReason, RuntimeState, SafetyPolicy, SafetySupervisor};

// ===========================================================================
// 测试常量 / 假 PCM 设备 / 假包源（与 tests/runtime.rs 同口径，独立实现）
// ===========================================================================

const SAMPLE_RATE: u32 = 48_000;
/// 128 帧 @48 kHz = 2.667 ms/块 → 250 ms 容忍 = 94 块（产品口径的换算基准）。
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

fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        additional_inputs: Vec::new(),
        capture: None,
        input: Aes67InputConfig {
            multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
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
        },
        engine: EngineConfig {
            block_frames: BLOCK_FRAMES,
            sample_rate: SAMPLE_RATE,
            input_channels: CHANNELS,
            output_channels: CHANNELS,
        },
        device: DeviceConfig {
            device: DeviceId::new("fake-input-hole-pcm"),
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
        Runtime::<FakePcm>::with_source(runtime_config(), source).expect("input hole runtime");
    (runtime, handle)
}

/// 组一个 RTP 包（12 字节基础头 + L24 payload）。
fn packet(sequence: u16, timestamp: u32, samples: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + samples.len() * 3);
    out.push(0x80);
    out.push(PT);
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

/// 等待收包线程把注入的包推进 SPSC（看到计数即槽位可见）。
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

/// 跑一块"没有新输入"的块（输入空洞）。
fn run_hole_block(runtime: &mut Runtime<FakePcm>) -> Vec<f32> {
    runtime.run_block().expect("hole block").to_vec()
}

fn assert_silent(block: &[f32], what: &str) {
    assert!(
        block.iter().all(|sample| sample.to_bits() == 0),
        "{what}: fail-closed 块必须是整块数字静音"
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

/// 连续跑 count 块"无输入"的空洞块。
fn run_holes(runtime: &mut Runtime<FakePcm>, count: u32) {
    for _ in 0..count {
        let block = run_hole_block(runtime);
        assert_silent(&block, "hole block");
    }
}

/// 连续跑 count 块干净输入（媒体时间轴从 next_timestamp 起每块 +BLOCK_FRAMES）。
fn run_clean_blocks(
    runtime: &mut Runtime<FakePcm>,
    handle: &FakeSourceHandle,
    start_sequence: u16,
    start_timestamp: u32,
    expected_packets_before: u64,
    count: u32,
) {
    let mut timestamp = start_timestamp;
    for index in 0..count {
        // 锁存期间安全硬静音会把这些块的输出清零（fail-closed），所以这里不检查有声：
        // 输入真的填上了就够（块路径据此调 note_block_ok 推进 clean 计数）。
        run_filled_block(
            runtime,
            handle,
            start_sequence.wrapping_add(index as u16),
            timestamp,
            1_000,
            expected_packets_before + u64::from(index) + 1,
        );
        timestamp = timestamp.saturating_add(BLOCK_FRAMES as u32);
    }
}

// ===========================================================================
// 策略数字（产品口径钉死）
// ===========================================================================

#[test]
fn policy_numbers_are_pinned_to_product_definition() {
    // 默认恢复窗口：188 块约 0.5 s @48 kHz/128 帧（旧的 1875 = 5 s 是缺陷的一部分）。
    let policy = SafetyPolicy::default();
    assert_eq!(policy.auto_clear_clean_blocks, 188);
    assert_eq!(
        policy.auto_clear_clean_blocks,
        SafetyPolicy::AUTO_CLEAR_CLEAN_BLOCKS_48K_128
    );

    // 空洞容忍：250 ms，按真实采样率/块长向上取整。
    assert_eq!(SafetyPolicy::INPUT_HOLE_TOLERANCE_MS, 250);
    assert_eq!(
        SafetyPolicy::input_hole_tolerance_blocks(48_000, 128),
        SafetyPolicy::INPUT_HOLE_TOLERANCE_BLOCKS_48K_128
    );
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(48_000, 128), 94);
    // 换块长/速率行为仍是 250 ms（不是固定块数）。
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(48_000, 256), 47);
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(44_100, 128), 87);
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(96_000, 128), 188);
    // 0 帧的畸形输入不 panic（除零防护；配置校验会先拒绝这种配置）。
    assert_eq!(SafetyPolicy::input_hole_tolerance_blocks(48_000, 0), 12_000);

    // 块路径阈值 = max(配置阈值, 产品空洞容忍)：默认 3 被 94 覆盖，运维调大仍尊重。
    assert_eq!(policy.input_hole_latch_blocks(48_000, 128), 94);
    let wide = SafetyPolicy {
        max_consecutive_underruns: 10_000,
        ..SafetyPolicy::default()
    };
    assert_eq!(wide.input_hole_latch_blocks(48_000, 128), 10_000);
    let narrow = SafetyPolicy {
        max_consecutive_underruns: 2,
        ..SafetyPolicy::default()
    };
    assert_eq!(
        narrow.input_hole_latch_blocks(48_000, 128),
        94,
        "产品空洞容忍是下界，任何老配置都不能把它压回 8 ms"
    );

    // 默认策略的 note_underrun 语义不变（监督器 API），仍然 3 次锁存。
    let mut supervisor = SafetySupervisor::new(SafetyPolicy::default());
    supervisor.start();
    assert!(!supervisor.note_underrun());
    assert!(!supervisor.note_underrun());
    assert!(supervisor.note_underrun());
    assert_eq!(supervisor.state(), RuntimeState::Faulted);
}

// ===========================================================================
// ① 单块空洞：补静音、不锁存、下一块恢复
// ===========================================================================

#[test]
fn single_block_input_hole_is_concealed_without_faulting() {
    let (mut runtime, handle) = runtime();
    assert_eq!(runtime.input_hole_tolerance_blocks(), 94);
    assert_eq!(runtime.input_hole_latch_blocks(), 94);

    // 一块正常输入：未加载方案时 UnloadedPolicy::Passthrough 逐位直通。
    let filled = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    assert_bits(&filled, 1_000, "first filled block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert_eq!(status.last_error, None);
    assert!(status.fault.is_none());
    assert!(!status.fault_latched);

    // 一个块的输入空洞：本块输出静音（fail-closed），但不许锁整机。
    let hole = run_hole_block(&mut runtime);
    assert_silent(&hole, "single hole block");
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Running,
        "单块空洞不许把整机锁成 Faulted"
    );
    assert!(status.fault.is_none(), "不许有现役故障记录");
    assert!(!status.fault_latched);
    assert!(
        !runtime.has_pending_fault(),
        "单块空洞不许产生待上报故障（否则控制路径 poll 就锁存了）"
    );
    assert_eq!(
        status.last_error,
        Some(codes::UNDERRUN),
        "最近的输入空洞要可见：复用 last_error，不新造状态字段"
    );
    assert!(status.output_stage.hard_muted, "本块必须是硬静音");
    assert!(
        status.input.underruns >= 1,
        "既有累计口径（input.underruns）也要记到这次空洞：{}",
        status.input.underruns
    );

    // 下一块输入回来：逐位恢复（说明只补了一块静音，没有锁死整机、也没有淡入吞掉开头）。
    let recovered = run_filled_block(&mut runtime, &handle, 1, BLOCK_FRAMES as u32, -2_000, 2);
    assert_bits(&recovered, -2_000, "block after the hole");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(status.fault.is_none());
    assert!(!status.fault_latched);
    assert!(!status.muted, "空洞不许顺手动用户静音");
}

// ===========================================================================
// ② 连续空洞到容忍阈值（94 块）才锁存
// ===========================================================================

#[test]
fn holes_latch_only_after_the_250ms_tolerance() {
    let (mut runtime, handle) = runtime();
    let _first = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    assert_eq!(runtime.status().state, RuntimeState::Running);

    // 93 块空洞（< 250 ms）：仍然 running，没有待上报故障。
    run_holes(&mut runtime, 93);
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Running,
        "250 ms 以内不许锁存（93 块）"
    );
    assert!(!runtime.has_pending_fault(), "93 块空洞不许产生待上报故障");

    // 第 94 块（= 250 ms）越过容忍时长：块路径报一次 Underrun 待上报故障。
    let block = run_hole_block(&mut runtime);
    assert_silent(&block, "threshold-crossing hole block");
    assert!(
        runtime.has_pending_fault(),
        "连续 94 块无输入（250 ms）必须上报 Underrun"
    );
    assert_ne!(
        runtime.status().state,
        RuntimeState::Faulted,
        "块路径只置 pending，锁存由控制路径 poll 完成"
    );

    // 控制路径 poll（与 rt-host 同一条路径）→ 真正 fail-closed 锁存。
    runtime.poll_device();
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Faulted);
    assert!(status.fault_latched);
    let fault = status.fault.expect("latched fault record");
    assert_eq!(fault.reason, FaultReason::Underrun);
    assert_eq!(
        status.fault_auto_clear_blocks_left, 188,
        "锁存瞬间自动恢复还差 188 个干净块（0.5 s）"
    );

    // 锁存期间输出照旧整块静音。
    assert_silent(&run_hole_block(&mut runtime), "latched hole block");
}

// ===========================================================================
// ③ 锁存后 188 个干净块自动恢复（数字写死）
// ===========================================================================

#[test]
fn latched_hole_fault_auto_clears_after_188_clean_blocks() {
    let (mut runtime, handle) = runtime();
    let _first = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    run_holes(&mut runtime, 94);
    runtime.poll_device();
    assert_eq!(runtime.status().state, RuntimeState::Faulted);
    assert_eq!(runtime.status().fault_auto_clear_blocks_left, 188);

    // 前 186 个干净块（输入已经回来，但锁存还在，输出被安全硬静音）。
    let resume_timestamp = BLOCK_FRAMES as u32;
    run_clean_blocks(&mut runtime, &handle, 1, resume_timestamp, 1, 186);

    // 第 187 个干净块：状态仍是 Faulted，倒计时剩 1（旧的 1875 块要等 5 s，这里锁 188）。
    let b187 = run_filled_block(
        &mut runtime,
        &handle,
        187,
        resume_timestamp + (186 * BLOCK_FRAMES as u32),
        3_000,
        188,
    );
    assert_silent(&b187, "block 187 (still latched)");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Faulted, "187 块还不够恢复");
    assert!(status.fault_latched);
    assert_eq!(status.fault_auto_clear_blocks_left, 1);

    // 第 188 个干净块：同一块上先按 fail-closed 静音、块尾 note_block_ok 触发自动恢复
    // （恢复后的下一块真正出声，最多多一块 ≈2.7 ms 的静音）。
    let b188 = run_filled_block(
        &mut runtime,
        &handle,
        188,
        resume_timestamp + (187 * BLOCK_FRAMES as u32),
        3_000,
        189,
    );
    assert_silent(&b188, "block 188 (auto-clear happens at its end)");
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Running,
        "第 188 个干净块后必须自动恢复（0.5 s）"
    );
    assert!(!status.fault_latched);
    assert_eq!(status.fault_auto_clear_blocks_left, 0);

    // 恢复后的下一块恢复出声，且逐位直通。
    let audible = run_filled_block(
        &mut runtime,
        &handle,
        189,
        resume_timestamp + (188 * BLOCK_FRAMES as u32),
        5_000,
        190,
    );
    assert_bits(&audible, 5_000, "first audible block after auto-clear");
    let status = runtime.status();
    assert!(
        status.fault.is_none(),
        "已恢复后不再报现役故障（历史记录在安全监督器里）"
    );
    assert_eq!(
        status.last_error,
        Some(codes::UNDERRUN),
        "已恢复仍能看到最近的输入空洞（last_error 是最近一次错误语义）"
    );
    let safety = runtime.safety().status();
    assert_eq!(safety.total_faults, 1, "只锁存过一次");
    assert_eq!(
        safety.last_fault.map(|fault| fault.reason),
        Some(FaultReason::Underrun),
        "故障记录保留 = 界面能显示「曾发生、已自动恢复」"
    );
    assert!(!safety.fault_latched);
}

// ===========================================================================
// ④ 空洞块不算干净块：输入仍缺失时不得"假恢复"
// ===========================================================================

#[test]
fn hole_blocks_do_not_fake_recover_a_latched_fault() {
    let (mut runtime, handle) = runtime();
    let _first = run_filled_block(&mut runtime, &handle, 0, 0, 1_000, 1);
    run_holes(&mut runtime, 94);
    runtime.poll_device();
    assert_eq!(runtime.status().state, RuntimeState::Faulted);
    assert_eq!(runtime.status().fault_auto_clear_blocks_left, 188);

    // 输入一直缺失：再跑 500 个空洞块，恢复进度必须是 0（不许"假恢复"成 running）。
    run_holes(&mut runtime, 500);
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Faulted,
        "输入仍缺失时空洞块不许把状态恢复成 running"
    );
    assert!(status.fault_latched);
    assert_eq!(
        status.fault_auto_clear_blocks_left, 188,
        "空洞块不推进 clean 计数（否则就是 2026-12-13 现场那种 running/faulted 反复跳）"
    );

    // 非自动恢复的故障（处理器）连自动恢复都不适用：空洞块同样不推进。
    let mut supervisor = SafetySupervisor::new(SafetyPolicy::default());
    supervisor.start();
    supervisor.note_processor_fault("injected processor fault");
    for _ in 0..500 {
        supervisor.note_dirty_block();
    }
    let safety = supervisor.status();
    assert_eq!(safety.state, RuntimeState::Faulted);
    assert_eq!(safety.auto_clear_blocks_left, 0);
    assert_eq!(safety.blocks, 500, "已处理块计数照常推进");
}

// ===========================================================================
// ⑤ 用户静音与空洞互不干扰
// ===========================================================================

#[test]
fn user_mute_and_input_holes_are_independent() {
    let (mut runtime, handle) = runtime();
    // 先跑一块正常输入（监督器进 Running；rt-host 的静音请求也总是在运行中到来）。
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

    // 空洞：输出仍静音，但不锁存；用户静音保持（空洞不解除用户静音）。
    let hole = run_hole_block(&mut runtime);
    assert_silent(&hole, "user-muted hole block");
    let status = runtime.status();
    assert_eq!(
        status.state,
        RuntimeState::Muted,
        "空洞不许把用户静音状态顶掉"
    );
    assert!(status.muted);
    assert!(status.output_stage.program_mute_applied);
    assert!(status.fault.is_none());
    assert!(!runtime.has_pending_fault());
    assert!(runtime.safety().user_mute_requested(), "用户意图仍被记住");

    // 输入恢复后仍是用户静音（静音不会被空洞/恢复顺手解开）。
    let recovered = run_filled_block(&mut runtime, &handle, 2, 2 * BLOCK_FRAMES as u32, 2_000, 3);
    assert_silent(&recovered, "recovered but user-muted block");
    assert_eq!(runtime.status().state, RuntimeState::Muted);

    // 解除用户静音 → 恢复出声，安全状态是 Running（空洞没有留下故障）。
    runtime.request_mute(false);
    let audible = run_filled_block(&mut runtime, &handle, 3, 3 * BLOCK_FRAMES as u32, 4_000, 4);
    assert_bits(&audible, 4_000, "unmuted block");
    let status = runtime.status();
    assert_eq!(status.state, RuntimeState::Running);
    assert!(!status.muted);
    assert!(status.fault.is_none());

    // 监督器层：输入欠载自动恢复后回到 Muted（不是 Running），用户静音不被顺手解除。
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
