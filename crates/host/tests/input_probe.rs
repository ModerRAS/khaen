//! 输入事件探针（T319）行为与零分配门禁。
//!
//! 覆盖：
//! - 开关默认关闭：不记录、不分配环、快照 enabled=false；
//! - 关闭时 feed/fill 零分配（与既有零分配门禁同一手法：全局 allocator 计数）；
//! - 开启时 feed/fill 零分配（环在构造期一次分配，热路径只写预分配槽位）；
//! - 七类事件逐项：重锚（late/future）、环满溢出、乱序丢弃、预填完成、ASRC 状态、欠载、连续无数据块；
//! - 事件按时间顺序给出、带单调时刻 ns；
//! - 探针开/关对音频输出**逐样本一致**（探针不改数据面）。

#![allow(clippy::missing_const_for_thread_local)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::Ipv4Addr;

use khaen_host::aes67_bus::Aes67InputBus;
use khaen_host::aes67_input::{
    Aes67Input, Aes67InputConfig, BlockStatus, FeedOutcome, L24_SAMPLE_BYTES,
};
use khaen_host::input_probe::{
    ProbeEvent, ReanchorTrigger, PROBE_RING_CAPACITY, PROBE_STATUS_EVENTS,
};

struct CountingAllocator;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn allocation_count() -> usize {
    ALLOCATIONS.with(Cell::get)
}

const PT: u8 = 96;
const SSRC: u32 = 0x0bad_cafe;

fn config() -> Aes67InputConfig {
    Aes67InputConfig {
        multicast_addr: Ipv4Addr::new(239, 69, 0, 1),
        port: 5004,
        payload_type: PT,
        sample_rate: 48_000,
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: 128,
        jitter_target_frames: 0,
        expected_ssrc: None,
        adaptive: false,
        adaptive_min_frames: 0,
    }
}

fn stream(output_channels: usize, map: &[u16], port: u16) -> Aes67InputConfig {
    Aes67InputConfig {
        output_channels,
        channels_map: map.to_vec(),
        port,
        ..config()
    }
}

/// 组一个 RTP/L24 包（frames = samples.len() / channels）。
fn packet(sequence: u16, timestamp: u32, samples: &[f32]) -> Vec<u8> {
    let mut bytes = vec![0u8; 12 + samples.len() * L24_SAMPLE_BYTES];
    bytes[0] = 0x80;
    bytes[1] = PT;
    bytes[2..4].copy_from_slice(&sequence.to_be_bytes());
    bytes[4..8].copy_from_slice(&timestamp.to_be_bytes());
    bytes[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for (index, &sample) in samples.iter().enumerate() {
        let raw = ((sample * 8_388_608.0) as i32 as u32) & 0x00ff_ffff;
        let offset = 12 + index * L24_SAMPLE_BYTES;
        bytes[offset] = (raw >> 16) as u8;
        bytes[offset + 1] = (raw >> 8) as u8;
        bytes[offset + 2] = raw as u8;
    }
    bytes
}

fn silent_packet(sequence: u16, timestamp: u32) -> Vec<u8> {
    packet(sequence, timestamp, &[0.0f32; 256])
}

fn input(probe: bool) -> Aes67Input {
    Aes67Input::new_with_asrc_and_probe(config(), None, probe).expect("input")
}

fn probe_events(input: &Aes67Input) -> Vec<ProbeEvent> {
    let snapshot = input.adaptive_snapshot();
    assert_eq!(
        snapshot.input_probe.enabled,
        input.probe_enabled(),
        "快照里的 enabled 必须与构造期开关一致"
    );
    snapshot.input_probe.events.as_slice().to_vec()
}

fn kinds(events: &[ProbeEvent]) -> Vec<&'static str> {
    events.iter().map(|event| event.kind()).collect()
}

fn reanchors(events: &[ProbeEvent]) -> Vec<ProbeEvent> {
    events
        .iter()
        .filter(|event| matches!(event, ProbeEvent::Reanchor { .. }))
        .copied()
        .collect()
}

// ---- 开关：关闭就是“不存在” ----

#[test]
fn probe_off_by_default_records_nothing() {
    let mut input = input(false);
    assert!(!input.probe_enabled());
    let mut out = vec![0.0f32; input.samples_per_block()];
    input.feed_packet(&silent_packet(0, 0)).expect("feed");
    input.fill_block_at(&mut out, 5_000, 0);
    let snapshot = input.adaptive_snapshot();
    assert!(!snapshot.input_probe.enabled);
    assert_eq!(snapshot.input_probe.dropped, 0);
    assert!(
        snapshot.input_probe.events.is_empty(),
        "关闭时必须一条记录都不产生"
    );
}

#[test]
fn probe_on_reports_enabled_and_keeps_events_ordered() {
    let mut input = input(true);
    assert!(input.probe_enabled());
    let mut out = vec![0.0f32; input.samples_per_block()];
    input
        .feed_packet_at(&silent_packet(0, 0), 1_000)
        .expect("feed");
    assert_eq!(
        input.fill_block_at(&mut out, 2_000, 0).status,
        BlockStatus::Filled
    );
    // 过期包（帧号低于播放游标）→ 乱序丢弃。
    input
        .feed_packet_at(&silent_packet(1, 0), 3_000)
        .expect("late");
    let events = probe_events(&input);
    assert_eq!(
        kinds(&events),
        vec!["prefill_done", "late_drop"],
        "预填完成在前、乱序丢弃在后"
    );
    assert_eq!(events[0].at_ns(), 2_000);
    assert_eq!(events[1].at_ns(), 3_000);
    match events[0] {
        ProbeEvent::PrefillDone { fill_frames, .. } => assert_eq!(fill_frames, 128),
        other => panic!("first event must be prefill_done, got {other:?}"),
    }
    match events[1] {
        ProbeEvent::LateDrop { seq, frames, .. } => {
            assert_eq!(seq, 1);
            assert_eq!(frames, 128);
        }
        other => panic!("second event must be late_drop, got {other:?}"),
    }
}

/// 墙钟：每条记录带 Unix 毫秒（把事件对到发送端/其它主机的秒级时间轴）。
///
/// `at_ns` 只有进程内单调基准、跨主机不可比；墙钟只在**探针开启**的记录写入路径上取一次，
/// 每包热路径不取（所以这里同时断言关闭探针时连一条记录都没有）。
#[test]
fn probe_events_carry_wall_clock_ms() {
    let mut input = input(true);
    let mut out = vec![0.0f32; input.samples_per_block()];
    input
        .feed_packet_at(&silent_packet(0, 0), 1_000)
        .expect("feed");
    input.fill_block_at(&mut out, 2_000, 0);
    let snapshot = input.adaptive_snapshot();
    let wall = snapshot.input_probe.events.wall_ms();
    assert_eq!(
        wall.len(),
        snapshot.input_probe.events.len(),
        "墙钟数组必须与事件一一对应"
    );
    assert!(!wall.is_empty(), "开了探针就必须有记录");
    for value in wall {
        // 2020-09-13 之后、2100 之前：证明是真实 Unix 毫秒，不是 0/单调 ns 混进来。
        assert!(*value >= 1_600_000_000_000, "墙钟毫秒不合法：{value}");
        assert!(*value <= 4_102_444_800_000, "墙钟毫秒超出 2100 年：{value}");
    }
    assert!(
        wall.windows(2).all(|pair| pair[0] <= pair[1]),
        "同一进程内多次取 SystemTime 必须单调不减"
    );
}

// ---- 七类事件 ----

/// Late 自愈重锚：游标越过阈值后连续 4 个旧时间戳包，第 4 个重锚；
/// 事件必须说清“谁、差多远（相对写游标）、当时游标/水位/容量”。
#[test]
fn probe_records_late_reanchor_with_trigger_and_distance() {
    let mut input = input(true);
    let mut out = vec![0.0f32; input.samples_per_block()];
    // 预填：4 包 × 128 帧 = 512 帧（容量 512）。
    for index in 0..4u16 {
        input
            .feed_packet_at(&silent_packet(index, u32::from(index) * 128), 1_000)
            .expect("prefill feed");
    }
    assert_eq!(
        input.fill_block_at(&mut out, 2_000, 0).status,
        BlockStatus::Filled
    );
    // 把环里剩余的 3 块真的播完（预填 4 块 = 512 帧，上面已播 1 块 → 游标 512，环空）。
    for _ in 0..3 {
        assert_eq!(
            input.fill_block_at(&mut out, 3_000, 0).status,
            BlockStatus::Filled
        );
    }
    // T343：欠载不再推进游标，所以「游标跑过时间轴」要用**真的播过的媒体**造：
    // 再喂 4 包（媒体帧 512..1024，正好接在已播的 256..512 之后）并播完。
    for index in 4..8u16 {
        assert_eq!(
            input
                .feed_packet_at(&silent_packet(index, u32::from(index) * 128), 4_000)
                .expect("second round feed"),
            FeedOutcome::Accepted { frames: 128 }
        );
    }
    for _ in 0..4 {
        assert_eq!(
            input.fill_block_at(&mut out, 5_000, 0).status,
            BlockStatus::Filled
        );
    }
    let (read_before, written_before, _) = input.cursor_state();
    assert!(
        read_before > 512,
        "游标必须越过重锚阈值，read={read_before}"
    );

    // 时间戳退回 0（游标 1024 > 4 块阈值）：前 3 个按 late 丢弃，第 4 个触发重锚。
    for sequence in 8..11u16 {
        let outcome = input
            .feed_packet_at(&silent_packet(sequence, 0), 10_000)
            .expect("late feed");
        assert!(matches!(outcome, FeedOutcome::Late { .. }), "{outcome:?}");
    }
    let outcome = input
        .feed_packet_at(&silent_packet(11, 0), 10_000)
        .expect("reanchor feed");
    assert!(
        matches!(outcome, FeedOutcome::Reanchored { .. }),
        "{outcome:?}"
    );

    let events = probe_events(&input);
    let drops: Vec<ProbeEvent> = events
        .iter()
        .filter(|event| matches!(event, ProbeEvent::LateDrop { .. }))
        .copied()
        .collect();
    assert_eq!(drops.len(), 3, "前 3 个旧包必须是 late_drop");
    let reanchors = reanchors(&events);
    assert_eq!(reanchors.len(), 1);
    match reanchors[0] {
        ProbeEvent::Reanchor {
            at_ns,
            trigger,
            seq,
            frame_start,
            read,
            written,
            distance_to_write_cursor,
            capacity,
            prev_seq,
        } => {
            assert_eq!(at_ns, 10_000);
            assert_eq!(trigger, ReanchorTrigger::Late);
            assert_eq!(seq, 11);
            // 现场三分靠它：seq 与 prev_seq 差多少（这里差 1 = 紧跟上一个包）。
            assert_eq!(prev_seq, Some(10));
            assert_eq!(frame_start, 0);
            assert_eq!(read, read_before, "记录的是重锚那一刻的播放游标");
            assert_eq!(written, written_before, "记录的是那一刻的写入水位");
            // distance_to_write_cursor = 包起点(0) − 写入水位：负 = 包落在写游标之前。
            assert_eq!(
                distance_to_write_cursor,
                -(written_before as i64),
                "包起点 0 − 写入水位 {written_before}"
            );
            assert_eq!(capacity, 512);
        }
        other => panic!("expected reanchor, got {other:?}"),
    }
    assert_eq!(
        events.last().map(|event| event.kind()),
        Some("reanchor"),
        "重锚是最后一条（重锚后的接受不产生事件）"
    );
}

/// 前向时间戳跳变：先按“环满”丢一包（overrun），第二个越界包触发 Future 重锚。
#[test]
fn probe_records_overrun_then_future_reanchor() {
    let mut input = input(true);
    input
        .feed_packet_at(&silent_packet(0, 0), 1_000)
        .expect("anchor");
    // 跳到窗口外一个容量以上：第一次只记 overflow，第二次重锚。
    let first = input
        .feed_packet_at(&silent_packet(1, 2_000), 2_000)
        .expect("overflow");
    assert!(matches!(first, FeedOutcome::Overflow { .. }), "{first:?}");
    let second = input
        .feed_packet_at(&silent_packet(2, 2_128), 3_000)
        .expect("reanchor");
    assert!(
        matches!(second, FeedOutcome::Reanchored { .. }),
        "{second:?}"
    );

    let events = probe_events(&input);
    assert_eq!(kinds(&events), vec!["overrun", "reanchor"]);
    match events[0] {
        ProbeEvent::Overrun {
            at_ns,
            seq,
            frame_start,
            read,
            written,
            distance_to_write_cursor,
            capacity,
        } => {
            assert_eq!(at_ns, 2_000);
            assert_eq!(seq, 1);
            assert_eq!(frame_start, 2_000);
            assert_eq!(read, 0);
            assert_eq!(written, 128);
            assert_eq!(
                distance_to_write_cursor, 1_872,
                "空洞 = 包位置 − 已写入水位"
            );
            assert_eq!(capacity, 512);
        }
        other => panic!("expected overrun, got {other:?}"),
    }
    match events[1] {
        ProbeEvent::Reanchor {
            trigger,
            seq,
            frame_start,
            distance_to_write_cursor,
            at_ns,
            ..
        } => {
            assert_eq!(trigger, ReanchorTrigger::Future);
            assert_eq!(seq, 2);
            assert_eq!(frame_start, 2_128);
            assert_eq!(distance_to_write_cursor, 2_000);
            assert_eq!(at_ns, 3_000);
        }
        other => panic!("expected reanchor, got {other:?}"),
    }
}

/// 欠载 + 连续无数据块：每次欠载一条 Underrun，BlockStall 按 1/2/4/8… 记录。
#[test]
fn probe_records_underrun_and_block_stall_growth() {
    let mut input = input(true);
    let mut out = vec![0.0f32; input.samples_per_block()];
    input
        .feed_packet_at(&silent_packet(0, 0), 1_000)
        .expect("feed");
    assert_eq!(
        input.fill_block_at(&mut out, 1_000, 0).status,
        BlockStatus::Filled
    );
    // 之后连续 8 块没有新数据。
    for step in 0..8u64 {
        assert_eq!(
            input.fill_block_at(&mut out, 2_000 + step, 1).status,
            BlockStatus::Underrun
        );
    }
    let events = probe_events(&input);
    let underruns: Vec<ProbeEvent> = events
        .iter()
        .filter(|event| matches!(event, ProbeEvent::Underrun { .. }))
        .copied()
        .collect();
    assert_eq!(underruns.len(), 8, "每次欠载一条（不合并）");
    for (index, event) in underruns.iter().enumerate() {
        match *event {
            ProbeEvent::Underrun { stream, at_ns, .. } => {
                assert_eq!(stream, 1, "流下标原样带出来（总线用）");
                assert_eq!(at_ns, 2_000 + index as u64);
            }
            other => panic!("expected underrun, got {other:?}"),
        }
    }
    let stalls: Vec<(u32, u64)> = events
        .iter()
        .filter_map(|event| match *event {
            ProbeEvent::BlockStall { blocks, at_ns, .. } => Some((blocks, at_ns)),
            _ => None,
        })
        .collect();
    assert_eq!(
        stalls,
        vec![(1, 2_000), (2, 2_001), (4, 2_003), (8, 2_007)],
        "BlockStall 按 2 的幂记录，写入有界且增长可读"
    );
}

/// 环满滑动：包位置在窗口内但尾部放不下 → 丢最旧帧让位。
///
/// 探针字段统一成 distance_to_write_cursor（本包起点 − 写入水位），滑动丢掉的帧数
/// 只在 KHAEN_FEED_TRACE 的 khaen-overrun 行里；这里断言的是相对写游标的位置。
#[test]
fn probe_records_overrun_when_the_ring_slides() {
    let mut input = input(true);
    // 连续写满窗口（512 帧）：4 包 × 128 帧，水位 = 512、游标 = 0。
    for index in 0..4u16 {
        input
            .feed_packet_at(&silent_packet(index, u32::from(index) * 128), 1_000)
            .expect("feed");
    }
    // 触发“滑动”：包起点在窗口内（448 < 512）、终点越界（448 + 128 = 576 > 512），
    // 于是丢最旧 64 帧让位，本包被接受 —— 这是 overrun 的第二种来源。
    let straddling = packet(9, 448, &[0.0f32; 256]); // 128 帧 × 2 声道
    let outcome = input
        .feed_packet_at(&straddling, 2_000)
        .expect("slide feed");
    // 滑动是“丢最旧帧让位、本包照收”，所以结果仍是 Accepted（损失记在 overrun 与探针里）。
    assert!(
        matches!(outcome, FeedOutcome::Accepted { frames: 128 }),
        "{outcome:?}"
    );

    let events = probe_events(&input);
    let overruns: Vec<ProbeEvent> = events
        .iter()
        .filter(|event| matches!(event, ProbeEvent::Overrun { .. }))
        .copied()
        .collect();
    assert_eq!(overruns.len(), 1, "events={:?}", kinds(&events));
    match overruns[0] {
        ProbeEvent::Overrun {
            at_ns,
            seq,
            frame_start,
            distance_to_write_cursor,
            capacity,
            ..
        } => {
            assert_eq!(at_ns, 2_000);
            assert_eq!(seq, 9);
            assert_eq!(frame_start, 448);
            // 起点 448 − 写入水位 512 = −64（负 = 在写游标之前）；滑动正是丢了这 64 帧。
            assert_eq!(distance_to_write_cursor, -64);
            assert_eq!(capacity, 512);
        }
        other => panic!("expected overrun, got {other:?}"),
    }
}

/// ASRC 状态：每秒最多一条（不是每块一条），带整数 ppm 与 fill。
#[test]
fn probe_records_asrc_state_at_most_once_per_second() {
    let mut input = Aes67Input::new_with_asrc_and_probe(
        config(),
        Some(khaen_host::aes67_input::Interpolation::Poly),
        true,
    )
    .expect("asrc input");
    let mut out = vec![0.0f32; input.samples_per_block()];
    let mut sequence = 0u16;
    // 预填到 ASRC 目标水位（2 块 = 256 帧）。
    for _ in 0..4 {
        input
            .feed_packet_at(&silent_packet(sequence, u32::from(sequence) * 128), 1_000)
            .expect("prefill feed");
        sequence = sequence.wrapping_add(1);
    }
    let mut at_ns = 1_000u64;
    for _ in 0..2_500u64 {
        // 时间戳紧跟已写入水位：既不造空洞也不造重复，环一直有数据可消费
        // （前期会因环满滑动 → 顺带覆盖 overrun 事件，不影响 ASRC 状态记录）。
        let (_, written, _) = input.cursor_state();
        input
            .feed_packet_at(&silent_packet(sequence, written as u32), at_ns)
            .expect("feed");
        sequence = sequence.wrapping_add(1);
        let _ = input.fill_block_at(&mut out, at_ns, 0);
        at_ns += 1_000_000; // 1 ms / 块，2.5 s 总跨度
    }
    let events = probe_events(&input);
    let states: Vec<ProbeEvent> = events
        .iter()
        .filter(|event| matches!(event, ProbeEvent::AsrcState { .. }))
        .copied()
        .collect();
    assert!(
        (2..=4).contains(&states.len()),
        "2.5 s 内应记 2–4 条（每秒 ≤1），实际 {}",
        states.len()
    );
    let mut times = Vec::new();
    for event in &states {
        match *event {
            ProbeEvent::AsrcState {
                at_ns, fill_frames, ..
            } => {
                assert!(at_ns > 0, "有真实块时刻就必须带上");
                assert!(fill_frames <= 512);
                times.push(at_ns);
            }
            other => panic!("expected asrc_state, got {other:?}"),
        }
    }
    for pair in times.windows(2) {
        assert!(
            pair[1] - pair[0] >= 1_000_000_000,
            "两条 ASRC 状态之间至少 1 s: {pair:?}"
        );
    }
}

/// 总线：每路事件带自己的流下标（欠载/断流能指认是哪一路）。
#[test]
fn bus_probe_events_carry_the_stream_index() {
    let mut bus = Aes67InputBus::new_with_asrc_and_probe(
        vec![stream(4, &[0, 1], 5004), stream(4, &[2, 3], 5006)],
        None,
        true,
    )
    .expect("bus");
    assert!(bus.probe_enabled());
    let mut out = vec![0.0f32; bus.samples_per_block()];
    // 只喂第 0 路：第 1 路没有任何包（暖机 = 没有数据）。
    bus.feed_packet_at(0, &silent_packet(0, 0), 1_000)
        .expect("feed stream 0");
    bus.fill_block_at(&mut out, 5_000).expect("fill");
    let stream0 = bus.stream_input(0).expect("stream 0").adaptive_snapshot();
    let stream1 = bus.stream_input(1).expect("stream 1").adaptive_snapshot();
    assert!(stream0.input_probe.enabled);
    assert!(
        stream0
            .input_probe
            .events
            .iter()
            .any(|event| matches!(event, ProbeEvent::PrefillDone { .. })),
        "被喂的那一路必须有 prefill_done"
    );
    let stream1_stalls: Vec<u32> = stream1
        .input_probe
        .events
        .iter()
        .filter_map(|event| match *event {
            ProbeEvent::BlockStall { stream, blocks, .. } => {
                assert_eq!(stream, 1, "第 1 路的事件必须带 stream=1");
                Some(blocks)
            }
            _ => None,
        })
        .collect();
    assert_eq!(stream1_stalls, vec![1], "第 1 路从第一块就没有数据");

    // 第二块：第 0 路没新数据 → 欠载事件带 stream=0。
    bus.fill_block_at(&mut out, 6_000).expect("fill 2");
    let stream0 = bus.stream_input(0).expect("stream 0").adaptive_snapshot();
    let underruns: Vec<u16> = stream0
        .input_probe
        .events
        .iter()
        .filter_map(|event| match *event {
            ProbeEvent::Underrun { stream, .. } => Some(stream),
            _ => None,
        })
        .collect();
    assert_eq!(underruns, vec![0]);
}

// ---- 零分配门禁（两种模式）----

/// 预分配 300 个包再计量：计量窗口内只做“喂 + 取块”，不得有任何堆分配。
fn assert_feed_fill_zero_alloc(probe: bool) {
    let mut input = Aes67Input::new_with_asrc_and_probe(config(), None, probe).expect("input");
    assert_eq!(input.probe_enabled(), probe);
    let mut out = vec![0.0f32; input.samples_per_block()];
    let packets: Vec<Vec<u8>> = (0..300u16)
        .map(|index| silent_packet(index, u32::from(index) * 128))
        .collect();
    // 预热：让首次触碰（含探针环首次写入）发生在计量窗口之外。
    input.feed_packet_at(&packets[0], 1_000).expect("warmup");
    let _ = input.fill_block_at(&mut out, 1_000, 0);
    let before = allocation_count();
    for (index, packet) in packets.iter().enumerate().skip(1) {
        let at_ns = 2_000 + index as u64 * 1_000_000;
        input.feed_packet_at(packet, at_ns).expect("feed");
        let _ = input.fill_block_at(&mut out, at_ns, 0);
    }
    assert_eq!(
        allocation_count(),
        before,
        "RT feed/fill 不得分配（probe={probe}）"
    );
}

#[test]
fn feed_and_fill_do_not_allocate_with_probe_off() {
    assert_feed_fill_zero_alloc(false);
}

#[test]
fn feed_and_fill_do_not_allocate_with_probe_on() {
    assert_feed_fill_zero_alloc(true);
}

// ---- 探针不改数据面 ----

/// 同一串包在探针开/关下输出逐样本一致（探针只读游标数字，不碰环内容与游标）。
#[test]
fn probe_on_does_not_change_the_audio_output() {
    let mut off = Aes67Input::new_with_asrc_and_probe(config(), None, false).expect("off");
    let mut on = Aes67Input::new_with_asrc_and_probe(config(), None, true).expect("on");
    let mut out_off = vec![0.0f32; off.samples_per_block()];
    let mut out_on = vec![0.0f32; on.samples_per_block()];
    for index in 0..40u16 {
        let packet = packet(index, u32::from(index) * 128, &[index as f32 * 1.0e-3; 256]);
        let at_ns = 1_000 + u64::from(index) * 1_000_000;
        off.feed_packet_at(&packet, at_ns).expect("off feed");
        on.feed_packet_at(&packet, at_ns).expect("on feed");
        let status_off = off.fill_block_at(&mut out_off, at_ns, 0).status;
        let status_on = on.fill_block_at(&mut out_on, at_ns, 0).status;
        assert_eq!(status_off, status_on);
        assert_eq!(out_off, out_on, "第 {index} 块输出必须逐样本一致");
    }
    assert_eq!(on.stats().frames_filled, off.stats().frames_filled);
}

/// 环形缓冲写满后：新事件覆盖最旧、dropped 只加 1，状态快照最多给 32 条。
#[test]
fn probe_ring_keeps_the_newest_events_and_counts_evictions() {
    let mut input = input(true);
    // 过期包每包一条 late_drop：喂 300 个（先锚定，再全部用旧时间戳丢）。
    input
        .feed_packet_at(&silent_packet(0, 10_000), 1_000)
        .expect("anchor");
    let mut out = vec![0.0f32; input.samples_per_block()];
    assert_eq!(
        input.fill_block_at(&mut out, 2_000, 0).status,
        BlockStatus::Filled,
        "一包正好够预填门与一块"
    );
    for sequence in 1..=300u16 {
        input
            .feed_packet_at(&silent_packet(sequence, 10_000), 3_000)
            .expect("late");
    }
    let snapshot = input.adaptive_snapshot();
    let events = snapshot.input_probe.events.as_slice();
    assert_eq!(events.len(), PROBE_STATUS_EVENTS);
    // 1 条 prefill_done + 300 条 late_drop = 301 条；环容量 256 → 45 条旧记录被覆盖。
    assert_eq!(
        snapshot.input_probe.dropped,
        301 - PROBE_RING_CAPACITY as u64,
        "写满后被覆盖的旧记录数（不是音频丢帧）"
    );
    let times: Vec<u64> = events.iter().map(|event| event.at_ns()).collect();
    assert!(times.windows(2).all(|pair| pair[0] <= pair[1]), "旧 → 新");
}
