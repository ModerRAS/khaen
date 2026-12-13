//! 收包侧输入源看门狗（D-048/D-049）：判据是「包有没有到」，不是「消费侧凑没凑满块」。
//!
//! 本文件只测看门狗本身（纯函数、合成时刻，确定性、微秒级）与阈值口径；
//! 端到端的块路径语义（补零、永不 Faulted、恢复出声）在 `input_hole_concealment.rs`。

use khaen_host::runtime::source_absence;
use khaen_host::runtime::{InputSourceStatus, InputSourceWatch, STREAM_ABSENT_MS};

/// 毫秒 → 纳秒（测试里拼合成时刻用）。
fn ms(value: u64) -> u64 {
    value * 1_000_000
}

// 阈值推导的**编译期**校验：常量一旦被改小，测试直接编译失败（写成 assert! 会被
// clippy::assertions_on_constants 判红）：
// - ≥ 10× 实测最大到达间隔（N150：两路 RTP 最大 6 ms / 3 ms，tcpdump 60 s）；
// - > 一次重锚 + 预热代价（实测 10–32 ms，4–12 个 Warmup 块）；
// - 早于 T52 的 250 ms（旧容忍只剩统计口径，两个数字不能互相打架）。
const _: () = assert!(STREAM_ABSENT_MS >= 10 * 6);
const _: () = assert!(STREAM_ABSENT_MS > 32);
const _: () = assert!(STREAM_ABSENT_MS < 250);

#[test]
fn threshold_is_pinned() {
    // 取值理由全文见 runtime::STREAM_ABSENT_MS 文档；上面三条编译期断言钉住下限/上限。
    assert_eq!(STREAM_ABSENT_MS, 200);
}

#[test]
fn recent_packet_is_not_absence_and_threshold_crossing_is() {
    let started = 1_000_000;
    let watch = InputSourceWatch::new(1, started);
    let arrival = started + ms(10);
    watch.note_arrival(0, arrival);

    // 刚到过包：不缺席，absent_ms 是真实的年龄。
    let status = watch.status(0, arrival + ms(1), true);
    assert!(!status.source_absent);
    assert_eq!(status.absent_ms, Some(1));
    assert_eq!(status.reason, None);
    assert_eq!(status.stream, 0);

    // 阈值内（199 ms）：还是"最近有包"，不是缺席。
    let status = watch.status(0, arrival + ms(199), true);
    assert!(
        !status.source_absent,
        "199 ms < {STREAM_ABSENT_MS}: 源不缺席"
    );
    assert_eq!(status.absent_ms, Some(199));
    assert_eq!(status.reason, None);

    // 刚好到阈值（200 ms）：判缺席（判据是 >=，边界写进测试）。
    let status = watch.status(0, arrival + ms(STREAM_ABSENT_MS), true);
    assert!(status.source_absent);
    assert_eq!(status.absent_ms, Some(STREAM_ABSENT_MS));
    assert_eq!(status.reason, Some(source_absence::SOURCE_SILENT));

    // 恢复收包：下一个包立即把它拉回"有信号"（没有恢复窗口）。
    watch.note_arrival(0, arrival + ms(STREAM_ABSENT_MS + 50));
    let status = watch.status(0, arrival + ms(STREAM_ABSENT_MS + 51), true);
    assert!(!status.source_absent);
    assert_eq!(status.reason, None);
}

#[test]
fn never_received_ages_from_session_start() {
    let started = 5_000_000;
    let watch = InputSourceWatch::new(2, started);

    // 会话刚开始：no_packet_yet（冷启动，还不知道源会不会来），不编毫秒数。
    let status = watch.status(0, started + ms(1), true);
    assert!(status.source_absent);
    assert_eq!(status.absent_ms, None);
    assert_eq!(status.reason, Some(source_absence::NO_PACKET_YET));

    // 一个包都没来且已超过阈值：原因升级成 source_silent（"该来的没来"），
    // 但仍然是状态，不是故障（本类型没有任何故障字段）。
    let status = watch.status(0, started + ms(STREAM_ABSENT_MS), true);
    assert!(status.source_absent);
    assert_eq!(status.absent_ms, Some(STREAM_ABSENT_MS));
    assert_eq!(status.reason, Some(source_absence::SOURCE_SILENT));

    // 另一路的状态互不影响。
    watch.note_arrival(1, started + ms(5));
    assert!(!watch.status(1, started + ms(6), true).source_absent);
    assert!(watch.status(0, started + ms(6), true).source_absent);
}

#[test]
fn receiver_stopped_is_not_blamed_on_the_source() {
    let started = 2_000_000;
    let watch = InputSourceWatch::new(1, started);
    watch.note_arrival(0, started + ms(10));

    // 收包线程停了：看不到源是我们自己的事，原因必须区分开。
    let status = watch.status(0, started + ms(20), false);
    assert!(status.source_absent);
    assert_eq!(status.reason, Some(source_absence::RECEIVER_STOPPED));
    assert_eq!(status.absent_ms, Some(10));

    // 从来没有包 + 收包线程停了：同样是 receiver_stopped，不是 source_silent。
    let idle = InputSourceWatch::new(1, started);
    let status = idle.status(0, started + ms(STREAM_ABSENT_MS + 50), false);
    assert_eq!(status.reason, Some(source_absence::RECEIVER_STOPPED));
    assert_eq!(status.absent_ms, None);
}

#[test]
fn reset_starts_a_new_input_session() {
    let started = 3_000_000;
    let watch = InputSourceWatch::new(1, started);
    watch.note_arrival(0, started + ms(10));
    assert!(!watch.status(0, started + ms(11), true).source_absent);

    // 恢复输入 = 新会话：旧会话的到达时刻不许算到新会话头上。
    let resumed = started + ms(500);
    watch.reset(resumed);
    let status = watch.status(0, resumed + ms(1), true);
    assert!(status.source_absent);
    assert_eq!(status.reason, Some(source_absence::NO_PACKET_YET));
    assert_eq!(status.absent_ms, None);
}

#[test]
fn status_default_is_silent_and_reasonless() {
    // 默认值不冒充"有信号"（source_absent=false）也不编原因；真实状态必须由看门狗给。
    let status = InputSourceStatus::default();
    assert_eq!(status.stream, 0);
    assert!(!status.source_absent);
    assert_eq!(status.absent_ms, None);
    assert_eq!(status.reason, None);
}
