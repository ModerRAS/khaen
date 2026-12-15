//! 收包侧 socket 缓冲 / 排空 / 内核丢弃（T322）。
//!
//! 覆盖：
//! - 收包循环按「这次可用的包数」连续排空：一次 4 包的突发全部入队、零丢弃；
//! - 环小于突发时如实计数 `queue_full_drops`（不静默丢）；
//! - `KHAEN_RCVBUF_BYTES` 的纯解析与优先级（显式配置 > env > 默认 8 MiB）；
//! - Linux 上 `SO_RCVBUFFORCE`/`SO_RCVBUF` 的实际回读值（非 Linux 如实 None）；
//! - `/proc/net/snmp` 的 Udp `RcvbufErrors` 按**列名**解析（列序变化也读对；缺列不猜 0）；
//! - `RuntimeStatus.receiver` 把上面的值原样带到状态出口（读不到 = null + 原因码）。
//!
//! 真实网卡/组播/root 提权场景仍是 NOT_RUN（本机 Windows；Linux 由 CI 覆盖）：
//! loopback 绑定只验证 socket 选项与回读，不验证真实收包突发。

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
    parse_rcvbuf_env_value, parse_udp_rcvbuf_errors, read_udp_rcvbuf_errors, socket_drop_codes,
    Aes67Receiver, PacketSource, ReceiverConfig, Runtime, RuntimeConfig, SupervisorOptions,
    UdpPacketSource, UnloadedPolicy, DEFAULT_RCVBUF_BYTES, MAX_RCVBUF_BYTES, RCVBUF_ENV,
};
use khaen_host::safety::SafetyPolicy;

const SAMPLE_RATE: u32 = 48_000;
const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const BLOCK: usize = 128;

// ---------------------------------------------------------------------------
// 假包源：可控队列，测试决定"这一刻有几个包可用"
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

/// 合成 RTP/L24 包（2ch × BLOCK 帧）。
fn packet(sequence: u16, timestamp: u32) -> Vec<u8> {
    let samples = BLOCK * 2;
    let mut out = vec![0u8; 12 + samples * 3];
    out[0] = 0x80;
    out[1] = PT;
    out[2..4].copy_from_slice(&sequence.to_be_bytes());
    out[4..8].copy_from_slice(&timestamp.to_be_bytes());
    out[8..12].copy_from_slice(&SSRC.to_be_bytes());
    out
}

// ---------------------------------------------------------------------------
// 假 PCM 设备（只有状态出口测试需要）
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FakePcm {
    config: Option<DeviceConfig>,
}

impl PcmOutput for FakePcm {
    fn open(config: &DeviceConfig) -> Result<Self, BackendError> {
        Ok(Self {
            config: Some(config.clone()),
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<usize, PcmError> {
        let config = self
            .config
            .as_ref()
            .ok_or(PcmError::Fatal("fake pcm not open"))?;
        let bytes_per_frame = config.output_channels * BYTES_PER_SAMPLE;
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

fn runtime_config() -> RuntimeConfig {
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
            adaptive: false,
            adaptive_min_frames: 0,
        },
        engine: EngineConfig {
            block_frames: BLOCK,
            sample_rate: SAMPLE_RATE,
            input_channels: 2,
            output_channels: 2,
        },
        device: DeviceConfig {
            device: DeviceId::new("fake-rcvbuf-pcm"),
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

// ---------------------------------------------------------------------------
// 排空：4 包突发不丢
// ---------------------------------------------------------------------------

/// 每轮注入 4 个包（= 一次调度延迟后 socket 里通常会有的突发量），等它们全部入队
/// 再消费；环容量 8 足够，断言**零丢弃**、顺序与字节数都对。
///
/// 这就是「按块内可用包数连续排空」的回归门禁：如果收包循环退回"每轮只取一个包"，
/// 突发仍能靠多次循环吃下（因为 recv 是立即返回的），所以这里同时断言：
/// - `queue_full_drops == 0`（不静默丢）；
/// - `packets_received` 与注入数严格相等（没有漏收）。
#[test]
fn four_packet_bursts_are_drained_without_drops() {
    let (source, handle) = fake_source();
    let config = ReceiverConfig {
        pending_packets: 8,
        ..ReceiverConfig::default()
    };
    let mut receiver = Aes67Receiver::spawn(source, &config).expect("receiver");
    let mut buf = vec![0u8; 2048];
    let mut received = 0usize;
    for round in 0..50u16 {
        let base = round * 4;
        for offset in 0..4u16 {
            handle.send(packet(
                base + offset,
                u32::from(base + offset) * BLOCK as u32,
            ));
        }
        // 等这 4 个包真的进了 SPSC（计数在 push 之后更新）。
        let deadline = Instant::now() + Duration::from_secs(5);
        while receiver.stats().packets_received < u64::from(base) + 4 {
            assert!(
                Instant::now() < deadline,
                "收包线程没有排空这一轮突发：round={round} received={}",
                receiver.stats().packets_received
            );
            thread::sleep(Duration::from_millis(1));
        }
        // 消费这 4 个包，保持环里有空位（模拟块线程每块取走一块的量）。
        for _ in 0..4 {
            let (len, arrival_ns) = receiver.next_packet_at(&mut buf).expect("queued packet");
            assert_eq!(len, 12 + BLOCK * 2 * 3);
            assert!(arrival_ns > 0, "到达时刻必须是单调钟真值");
            received += 1;
        }
    }
    let stats = receiver.stats();
    assert_eq!(stats.packets_received, 200, "200 个包必须全部收到");
    assert_eq!(received, 200, "消费端也必须拿到 200 个");
    assert_eq!(
        stats.queue_full_drops, 0,
        "突发 4 包 < 环容量 8，不允许丢包"
    );
    assert_eq!(stats.recv_errors, 0);
}

/// 突发远大于环容量：如实计数 `queue_full_drops`，且「收到 + 丢弃 == 注入」——
/// 不允许既没收到也没记丢弃（那才是真正的静默丢包）。
#[test]
fn backlog_bigger_than_the_ring_is_counted_not_silently_dropped() {
    let (source, handle) = fake_source();
    let config = ReceiverConfig {
        pending_packets: 4,
        ..ReceiverConfig::default()
    };
    let mut receiver = Aes67Receiver::spawn(source, &config).expect("receiver");
    for index in 0..16u16 {
        handle.send(packet(index, u32::from(index) * BLOCK as u32));
    }
    // 先让收包线程把 16 个包都处理掉（环只有 4 格，其余必须计丢弃），再消费。
    thread::sleep(Duration::from_millis(200));
    let mut buf = vec![0u8; 2048];
    while receiver.next_packet_at(&mut buf).is_some() {}
    let stats = receiver.stats();
    assert!(
        stats.queue_full_drops > 0,
        "环只有 4 格，16 个包必须出现丢弃计数"
    );
    assert_eq!(
        stats.packets_received + stats.queue_full_drops,
        16,
        "收到 + 丢弃必须等于注入（不许静默丢）"
    );
    assert!(stats.packets_received >= 4, "至少环容量那么多个包要进去");
}

// ---------------------------------------------------------------------------
// rcvbuf 配置：env 解析 + 优先级
// ---------------------------------------------------------------------------

/// 默认请求值 8 MiB、上限 256 MiB、env 名固定（状态/部署脚本按这个名字配）。
#[test]
fn rcvbuf_defaults_and_env_name_are_stable() {
    assert_eq!(DEFAULT_RCVBUF_BYTES, 8 << 20);
    assert_eq!(MAX_RCVBUF_BYTES, 256 << 20);
    assert_eq!(RCVBUF_ENV, "KHAEN_RCVBUF_BYTES");
    // 默认配置 = 未显式指定（绑定 socket 时才按 env / 默认值解析）。
    assert_eq!(ReceiverConfig::default().rcvbuf_bytes, None);
}

/// env 值解析：数字、下划线、空白容忍；`0`/`off`/`none` = 不设置；非法值必须是 Err。
#[test]
fn rcvbuf_env_values_parse_strictly() {
    assert_eq!(parse_rcvbuf_env_value("8388608"), Ok(Some(8 << 20)));
    assert_eq!(parse_rcvbuf_env_value("8_388_608"), Ok(Some(8 << 20)));
    assert_eq!(parse_rcvbuf_env_value("  1048576  "), Ok(Some(1 << 20)));
    for off in ["0", "off", "OFF", " none ", "false", "no"] {
        assert_eq!(parse_rcvbuf_env_value(off), Ok(None), "input {off:?}");
    }
    assert!(parse_rcvbuf_env_value("").is_err());
    assert!(parse_rcvbuf_env_value("   ").is_err());
    assert!(parse_rcvbuf_env_value("8MiB").is_err());
    assert!(parse_rcvbuf_env_value("-1").is_err());
    // 上限：等于上限可以，超过必须拒绝（防配置写错把内存吃光）。
    assert_eq!(
        parse_rcvbuf_env_value(&MAX_RCVBUF_BYTES.to_string()),
        Ok(Some(MAX_RCVBUF_BYTES))
    );
    assert!(parse_rcvbuf_env_value(&(MAX_RCVBUF_BYTES + 1).to_string()).is_err());
}

/// 显式配置优先于环境变量（`effective_rcvbuf_bytes` 不再读 env 就已经把值定死）。
#[test]
fn explicit_rcvbuf_config_wins_over_env() {
    let config = ReceiverConfig {
        rcvbuf_bytes: Some(1 << 20),
        ..ReceiverConfig::default()
    };
    assert_eq!(config.effective_rcvbuf_bytes(), Some(1 << 20));
}

// ---------------------------------------------------------------------------
// 真实 socket：请求值 vs 回读值
// ---------------------------------------------------------------------------

/// loopback 单播绑定 → 设置 SO_RCVBUF → **回读**实际值。
///
/// Linux：`SO_RCVBUFFORCE`（无 CAP_NET_ADMIN 时回落 `SO_RCVBUF`）至少一个成功，回读值 > 0；
/// 其它平台：如实 None / false（没有 setsockopt 路径，不假装设置成功）。
/// 真实网卡 + 组播 + rmem_max 调优仍是 NOT_RUN（需要设备与 root）。
#[test]
fn udp_packet_source_reports_requested_and_actual_rcvbuf() {
    let input = Aes67InputConfig {
        multicast_addr: Ipv4Addr::LOCALHOST,
        // port 0 = 让内核分配一个空闲端口（loopback 单播绑定，不需要组播）。
        port: 0,
        ..Aes67InputConfig::default()
    };
    let receiver = ReceiverConfig {
        rcvbuf_bytes: Some(1 << 20),
        ..ReceiverConfig::default()
    };
    let source = UdpPacketSource::bind(&input, &receiver).expect("bind loopback udp");
    assert_eq!(source.rcvbuf_requested_bytes(), Some(1 << 20));
    if cfg!(target_os = "linux") {
        assert!(
            source.rcvbuf_applied(),
            "Linux 上 SO_RCVBUFFORCE/SO_RCVBUF 至少要成功一个"
        );
        let actual = source.rcvbuf_bytes().expect("Linux 必须能 getsockopt 回读");
        assert!(actual > 0, "回读值必须为正，实际 {actual}");
    } else {
        assert!(!source.rcvbuf_applied(), "非 Linux 没有 setsockopt 路径");
        assert_eq!(source.rcvbuf_bytes(), None);
    }
}

// ---------------------------------------------------------------------------
// 内核 socket 层丢弃：/proc/net/snmp
// ---------------------------------------------------------------------------

/// 按**列名**取 Udp RcvbufErrors：列序换了也读对；缺列返回 None（不猜 0）。
#[test]
fn udp_rcvbuferrors_is_parsed_by_column_name() {
    // 真实内核的列序（InDatagrams ... RcvbufErrors ... IgnoredMulti）。
    let standard = concat!(
        "Ip: Forwarding DefaultTTL InReceives\n",
        "Ip: 1 64 100\n",
        "Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors\n",
        "Udp: 10223 0 7 900 48536 0\n",
    );
    assert_eq!(parse_udp_rcvbuf_errors(standard), Some(48_536));
    // 列序不同（新内核把新列插在中间）：仍按名字读到同一个字段。
    let reordered = concat!(
        "Udp: Leftover InDatagrams RcvbufErrors InErrors\n",
        "Udp: 0 55 42 3\n",
    );
    assert_eq!(parse_udp_rcvbuf_errors(reordered), Some(42));
    // 缺列：None（调用方给原因码，不填 0）。
    let missing = concat!("Udp: InDatagrams NoPorts InErrors\n", "Udp: 10 0 0\n",);
    assert_eq!(parse_udp_rcvbuf_errors(missing), None);
    assert_eq!(parse_udp_rcvbuf_errors(""), None);
}

/// 平台真值：Linux 读得到（Ok），其它平台必须给 `LINUX_ONLY` 原因码而不是 0。
#[test]
fn socket_drops_reader_reports_platform_truth() {
    let result = read_udp_rcvbuf_errors();
    #[cfg(target_os = "linux")]
    {
        match result {
            // 数值取决于这台机器，只要求"读到了"（不是 0 也不是编的）。
            Ok(_) => {}
            // 受限容器里 /proc 可能读不到或缺列：必须是稳定原因码之一。
            Err(reason) => assert!(
                reason == socket_drop_codes::PROC_UNAVAILABLE
                    || reason == socket_drop_codes::FIELD_MISSING,
                "意外原因码 {reason}"
            ),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(result, Err(socket_drop_codes::NOT_LINUX));
    }
}

/// 状态出口：`receiver` 里必须有回读 rcvbuf 与 socket 丢弃（或 null + 原因码）。
///
/// 假包源不设置 socket 选项 → rcvbuf 两个字段都是 null；socket_drops 取决于平台。
#[test]
fn runtime_status_exposes_socket_rcvbuf_and_drops() {
    let (source, handle) = fake_source();
    let runtime =
        Runtime::<FakePcm>::with_source(runtime_config(), source).expect("runtime with source");
    handle.send(packet(0, 0));
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.receiver().stats().packets_received < 1 {
        assert!(Instant::now() < deadline, "收包线程没有推进");
        thread::sleep(Duration::from_millis(1));
    }
    let status = runtime.status();
    assert_eq!(
        status.receiver.rcvbuf_requested_bytes,
        Some(DEFAULT_RCVBUF_BYTES),
        "假包源没有绑定 socket，但请求值来自默认配置"
    );
    assert_eq!(
        status.receiver.socket_rcvbuf_bytes, None,
        "假包源不实现 setsockopt，回读值必须是 null"
    );
    // SO_RXQ_OVFL 的两份口径：假包源没有 socket，必须 null + 原因码（不编 0）。
    assert_eq!(status.receiver.lost_socket, None);
    assert_eq!(status.receiver.socket_rxq_ovfl, None);
    assert_eq!(
        status.receiver.lost_socket_reason,
        Some(socket_drop_codes::RXQ_OVFL_UNSUPPORTED),
        "非 Linux/假源必须给稳定原因码"
    );
    match (
        status.receiver.socket_drops,
        status.receiver.socket_drops_reason,
    ) {
        (Some(_), None) => {}
        (None, Some(reason)) => assert!(
            reason == socket_drop_codes::NOT_LINUX
                || reason == socket_drop_codes::PROC_UNAVAILABLE
                || reason == socket_drop_codes::FIELD_MISSING,
            "意外原因码 {reason}"
        ),
        other => panic!("socket_drops/原因码必须成对出现，实际 {other:?}"),
    }
}
