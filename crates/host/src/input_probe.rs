//! 输入缓冲到达偏差探针（RT 侧只写原子；窗口由非 RT 线程取走）。
//!
//! 与 `khaen-aoip-aes67::jitter` 的同名探针语义一致（那条属于独立接收器工具，
//! 不是 rt-host 的生产链）。本模块服务生产链 `crate::aes67_input`。
//!
//! 偏差 = (到达时刻 − 锚点) − 按 RTP 时间戳推算的理想时长。**早到为负**，
//! 所以用符号翻位编码后仍可用 `fetch_min` / `fetch_max`，保持 3 次原子操作、零 CAS、零分配。
//!
//! 「衰减」不在这里做：`take_window` 是 swap 语义，调用频率即窗口长度。

use std::sync::atomic::{AtomicU64, Ordering};

/// 一个窗口内的到达偏差统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeWindow {
    /// 窗口内最小偏差（ns，负 = 早到）。
    pub min_ns: i64,
    /// 窗口内最大偏差（ns，正 = 迟到）。
    pub max_ns: i64,
    /// 窗口内样本数（包数）。
    pub samples: u64,
}

/// 到达偏差探针。
#[derive(Debug)]
pub struct LatencyProbe {
    min_ns: AtomicU64,
    max_ns: AtomicU64,
    samples: AtomicU64,
}

impl Default for LatencyProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyProbe {
    /// 构造空探针（启动期一次；热路径不调用）。
    pub fn new() -> Self {
        Self {
            min_ns: AtomicU64::new(u64::MAX),
            max_ns: AtomicU64::new(0),
            samples: AtomicU64::new(0),
        }
    }

    /// 有符号 -> 无符号的保序编码（i64::MIN -> 0，i64::MAX -> u64::MAX）。
    #[inline]
    fn encode(dev_ns: i64) -> u64 {
        (dev_ns as u64) ^ (1u64 << 63)
    }

    #[inline]
    fn decode(raw: u64) -> i64 {
        (raw ^ (1u64 << 63)) as i64
    }

    /// RT 热路径：记一个样本（3 次原子操作，无分支、无分配）。
    #[inline]
    pub fn record(&self, dev_ns: i64) {
        use Ordering::Relaxed;
        let encoded = Self::encode(dev_ns);
        self.min_ns.fetch_min(encoded, Relaxed);
        self.max_ns.fetch_max(encoded, Relaxed);
        self.samples.fetch_add(1, Relaxed);
    }

    /// 非 RT 线程：取走本窗口统计并清零（无样本返回 `None`）。
    ///
    /// 先取最值再取计数：落在两次 swap 之间的包只会进下一个窗口，不会丢失、不会重复。
    pub fn take_window(&self) -> Option<ProbeWindow> {
        use Ordering::Relaxed;
        let min_raw = self.min_ns.swap(u64::MAX, Relaxed);
        let max_raw = self.max_ns.swap(0, Relaxed);
        let samples = self.samples.swap(0, Relaxed);
        if samples == 0 || min_raw == u64::MAX || max_raw == 0 {
            return None;
        }
        Some(ProbeWindow {
            min_ns: Self::decode(min_raw),
            max_ns: Self::decode(max_raw),
            samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_is_order_preserving() {
        for value in [i64::MIN, -1_000_000, -1, 0, 1, 1_000_000, i64::MAX] {
            assert_eq!(LatencyProbe::decode(LatencyProbe::encode(value)), value);
        }
        assert!(LatencyProbe::encode(-5) < LatencyProbe::encode(0));
        assert!(LatencyProbe::encode(0) < LatencyProbe::encode(5));
    }

    #[test]
    fn window_reports_signed_min_and_max_and_then_clears() {
        let probe = LatencyProbe::new();
        assert!(probe.take_window().is_none());
        probe.record(0);
        probe.record(-250_000);
        probe.record(1_500_000);
        let window = probe.take_window().expect("window");
        assert_eq!(window.min_ns, -250_000);
        assert_eq!(window.max_ns, 1_500_000);
        assert_eq!(window.samples, 3);
        assert!(
            probe.take_window().is_none(),
            "window is cleared after take"
        );
    }

    #[test]
    fn successive_windows_are_independent() {
        let probe = LatencyProbe::new();
        probe.record(7);
        assert_eq!(probe.take_window().expect("first").samples, 1);
        probe.record(-9);
        let second = probe.take_window().expect("second");
        assert_eq!(second.samples, 1);
        assert_eq!(second.min_ns, -9);
        assert_eq!(second.max_ns, -9);
    }
}
