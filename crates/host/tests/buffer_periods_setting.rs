//! `KHAEN_BUFFER_PERIODS` 的取值边界与全局设定：缺省 4、2..=8 合法、越界拒绝且不改当前值。
//!
//! 该值是进程级原子量（ALSA 适配层 open 时读取）；本测试二进制独占自己的进程，
//! 串行改它不会影响其它测试二进制。Linux 真机打开 PCM 的行为由设备侧实测（见 HANDOFF）。

use khaen_host::alsa_backend::{
    requested_buffer_periods, set_buffer_periods, BUFFER_PERIODS, MAX_BUFFER_PERIODS,
    MIN_BUFFER_PERIODS,
};

#[test]
fn default_is_four_bounds_are_enforced_and_restored() {
    assert_eq!(BUFFER_PERIODS, 4, "缺省必须与旧行为一致（4 个 period）");
    assert_eq!(requested_buffer_periods(), BUFFER_PERIODS);
    assert_eq!((MIN_BUFFER_PERIODS, MAX_BUFFER_PERIODS), (2, 8));

    for periods in MIN_BUFFER_PERIODS..=MAX_BUFFER_PERIODS {
        set_buffer_periods(periods).expect("2..=8 必须接受");
        assert_eq!(requested_buffer_periods(), periods);
    }
    for bad in [0usize, 1, MAX_BUFFER_PERIODS + 1, usize::MAX] {
        let before = requested_buffer_periods();
        let err = set_buffer_periods(bad).expect_err("越界必须拒绝");
        assert!(
            err.contains("KHAEN_BUFFER_PERIODS"),
            "错误文本要点名变量: {err}"
        );
        assert!(err.contains(&bad.to_string()), "错误文本要带实际值: {err}");
        assert!(err.contains("2..=8"), "错误文本要给出合法区间: {err}");
        assert_eq!(requested_buffer_periods(), before, "拒绝后不得改当前值");
    }

    set_buffer_periods(BUFFER_PERIODS).expect("恢复缺省");
    assert_eq!(requested_buffer_periods(), 4);
}
