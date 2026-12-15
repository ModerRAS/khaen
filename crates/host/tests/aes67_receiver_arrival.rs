//! 收包线程到达时刻 → SPSC → 块线程探针的端到端接线（T312）。
//!
//! 覆盖：
//! - `Aes67Receiver` 在 `recv` 返回后立刻打单调钟时刻，`next_packet_at` 原样透传；
//! - `Runtime::run_block` 把到达时刻交给 `feed_packet_at`，探针真的采样（fixed 与
//!   adaptive 两种模式都采样；fixed 模式不产生任何调整）；
//! - 非 RT 快照 API 在 Runtime 层可达（`input_adaptive_snapshot` /
//!   `input_adaptive_snapshot_cell`），且 fixed 模式的音频输出仍与旧路径逐位相同。
//!
//! 全部使用假包源/假 PCM，Windows 本机可跑；真实 UDP 与真实 ALSA 通路标 NOT_RUN。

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
    Aes67Receiver, PacketSource, ReceiverConfig, Runtime, RuntimeConfig, SupervisorOptions,
    UnloadedPolicy,
};
use khaen_host::safety::SafetyPolicy;

const SAMPLE_RATE: u32 = 48_000;
const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const BLOCK: usize = 128;
const L24_SCALE: f32 = 8_388_608.0;

// ---------------------------------------------------------------------------
// 假包源（可注入的 PacketSource）
// ---------------------------------------------------------------------------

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
                thread::sleep(Duration::from_micros(200));
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
        }
    }
}

fn fake_source() -> (FakeSource, FakeSourceHandle) {
    let handle = FakeSourceHandle::default();
    (
        FakeSource {
            handle: handle.clone(),
        },
        handle,
    )
}

// ---------------------------------------------------------------------------
// 假 PCM 设备（Runtime 输出端）
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 合成包 / 运行时夹具
// ---------------------------------------------------------------------------

/// 合成 RTP/L24 包：256 个样本（2ch × 128 帧），样本值确定性可预期。
fn packet(sequence: u16, timestamp: u32) -> Vec<u8> {
    let samples = BLOCK * 2;
    let mut out = vec![0u8; 12 + samples * 3];
    out[0] = 0x80;
    out[1] = PT;
    out[2..4].copy_from_slice(&sequence.to_be_bytes());
    out[4..8].copy_from_slice(&timestamp.to_be_bytes());
    out[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for index in 0..samples {
        let raw = (index as u32).wrapping_mul(7).wrapping_add(1) & 0x00ff_ffff;
        let bytes = raw.to_be_bytes();
        let offset = 12 + index * 3;
        out[offset..offset + 3].copy_from_slice(&bytes[1..4]);
    }
    out
}

/// 测试侧独立的 L24 解码公式（先 24-bit 补码符号扩展，再 / 2^23）。
fn decoded(raw: u32) -> f32 {
    let raw = raw & 0x00ff_ffff;
    let signed = if raw >= 0x0080_0000 {
        raw as i32 - 0x0100_0000
    } else {
        raw as i32
    };
    signed as f32 / L24_SCALE
}

fn runtime_config(adaptive: bool) -> RuntimeConfig {
    RuntimeConfig {
        additional_inputs: Vec::new(),
        capture: None,
        input: Aes67InputConfig {
            multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
            port: 5004,
            payload_type: PT,
            sample_rate: SAMPLE_RATE,
            channels: 2,
            channels_map: vec![0, 1],
            output_channels: 2,
            block_frames: BLOCK,
            jitter_target_frames: 0,
            expected_ssrc: None,
            adaptive,
            adaptive_min_frames: 0,
        },
        engine: EngineConfig {
            block_frames: BLOCK,
            sample_rate: SAMPLE_RATE,
            input_channels: 2,
            output_channels: 2,
        },
        device: DeviceConfig {
            device: DeviceId::new("fake-arrival-pcm"),
            sample_rate: SAMPLE_RATE,
            block_frames: BLOCK,
            input_channels: 2,
            output_channels: 2,
        },
        safety: SafetyPolicy::default(),
        receiver: ReceiverConfig::default(),
        supervisor: SupervisorOptions::default(),
        unloaded_policy: UnloadedPolicy::Passthrough,
    }
}

fn wait_for_packets<P: PcmOutput>(runtime: &Runtime<P>, expected: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.receiver().stats().packets_received < expected {
        assert!(
            Instant::now() < deadline,
            "收包线程推进不足（期望 {expected} 个包）"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn receiver_stamps_arrival_time_at_recv() {
    let (source, handle) = fake_source();
    let mut receiver = Aes67Receiver::spawn(source, &ReceiverConfig::default()).expect("receiver");
    handle.send(packet(0, 1000));
    thread::sleep(Duration::from_millis(20));
    handle.send(packet(1, 1000 + BLOCK as u32));
    let deadline = Instant::now() + Duration::from_secs(5);
    while receiver.stats().packets_received < 2 {
        assert!(Instant::now() < deadline, "收包线程没有推进到 2 个包");
        thread::sleep(Duration::from_millis(1));
    }

    let mut buf = vec![0u8; 2048];
    let (first_len, first_arrival) = receiver.next_packet_at(&mut buf).expect("first");
    let (second_len, second_arrival) = receiver.next_packet_at(&mut buf).expect("second");
    assert_eq!(first_len, 12 + BLOCK * 2 * 3);
    assert_eq!(second_len, first_len);
    assert!(
        first_arrival > 0,
        "收包线程必须打单调钟时刻（0 是没有时刻的哨兵）"
    );
    assert!(
        second_arrival > first_arrival,
        "两次发送相隔 20 ms，到达时刻必须递增"
    );
    assert!(
        second_arrival - first_arrival >= 10_000_000,
        "到达时刻单位必须是 ns（20 ms 间隔应 >= 10 ms）"
    );
    assert!(receiver.next_packet_at(&mut buf).is_none());
}

#[test]
fn runtime_feeds_arrival_timestamps_into_the_probe_and_keeps_fixed_output() {
    let (source, handle) = fake_source();
    let mut runtime =
        Runtime::<FakePcm>::with_source(runtime_config(false), source).expect("runtime");
    for index in 0..4u16 {
        handle.send(packet(index, 1000 + u32::from(index) * BLOCK as u32));
    }
    wait_for_packets(&runtime, 4);
    // 包还在 SPSC 里；run_block 的第一步才是 feed_packet_at（探针采样发生在这里）。
    let block = runtime.run_block().expect("block").to_vec();

    let probe = runtime
        .input()
        .peek_probe_window()
        .expect("到达时刻必须让探针真的采样");
    assert_eq!(
        probe.samples, 2,
        "首包不采样、第二包没有参照点，4 包里应有 2 个样本"
    );
    let snapshot = runtime
        .input_adaptive_snapshot(0)
        .expect("主流快照必须存在");
    assert_eq!(snapshot.mode, "fixed");
    assert_eq!(snapshot.adjustments, 0);
    assert_eq!(snapshot.probe.map(|peek| peek.samples), Some(2));
    assert_eq!(
        runtime.input_bus().adaptive_snapshot(0),
        Some(snapshot),
        "总线视图与 Runtime 视图必须是同一份快照"
    );
    let cell = runtime
        .input_adaptive_snapshot_cell(0)
        .expect("快照单元必须可 clone 给状态线程");
    assert_eq!(cell.snapshot(), snapshot);

    // fixed 模式的块输出必须仍是旧路径的逐位结果（到达时刻不参与数据面）。
    assert_eq!(block.len(), BLOCK * 2);
    for frame in 0..BLOCK {
        for channel in 0..2 {
            let index = frame * 2 + channel;
            let raw = (index as u32).wrapping_mul(7).wrapping_add(1) & 0x00ff_ffff;
            assert_eq!(
                block[index].to_bits(),
                decoded(raw).to_bits(),
                "影片 {frame} 声道 {channel} 必须与旧路径逐位相同"
            );
        }
    }
}

#[test]
fn adaptive_runtime_reports_snapshot_and_stays_in_startup() {
    let (source, handle) = fake_source();
    let mut runtime =
        Runtime::<FakePcm>::with_source(runtime_config(true), source).expect("runtime");
    for index in 0..4u16 {
        handle.send(packet(index, 1000 + u32::from(index) * BLOCK as u32));
    }
    wait_for_packets(&runtime, 4);
    let _ = runtime.run_block().expect("block");

    let snapshot = runtime
        .input_adaptive_snapshot(0)
        .expect("主流快照必须存在");
    assert_eq!(snapshot.mode, "adaptive");
    assert_eq!(snapshot.mode_source, "config");
    assert!(snapshot.starting, "3 s 预热窗口内必须报 Starting");
    assert_eq!(snapshot.adjustments, 0);
    assert_eq!(snapshot.probe.map(|peek| peek.samples), Some(2));
    assert!(snapshot.recent_adjustments.is_empty());
}
