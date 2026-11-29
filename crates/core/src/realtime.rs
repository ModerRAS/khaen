//! Linux 实时线程/内存锁辅助（opt-in）。
//!
//! 这两项不是"加上就实时"：调用方仍需把文件 I/O、控制轮询、状态写盘移出实时线程，
//! 并给收包线程/块线程设置不同优先级。这里只提供最小、可测试的原语：
//!
//! - [parse_priority]：解析 `KHAEN_RT_PRIORITY` / `KHAEN_RX_RT_PRIORITY`，1..=99，0/off 关闭；
//! - [set_current_thread_realtime]：`SCHED_FIFO`（仅 Linux）；
//! - [lock_process_memory]：`mlockall(MCL_CURRENT|MCL_FUTURE)`（仅 Linux）。
//!
//! 默认全部关闭；非 Linux 平台返回 `Err`，不会静默声明实时。
//! 失败由调用方记录并继续，不能让辅助功能阻断数据面启动。

/// 允许的最高 RT 优先级（Linux 通常 1..=99；默认值由调用方通过 env 选择）。
pub const MAX_PRIORITY: i32 = 99;

/// 解析优先级：None/空/0/off -> None；1..=99 -> Some；其余返回错误描述。
pub fn parse_priority(raw: Option<&str>) -> Result<Option<i32>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = raw.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("off") || value == "0" {
        return Ok(None);
    }
    let priority = value
        .parse::<i32>()
        .map_err(|_| format!("invalid RT priority {raw:?}: expected 0..={MAX_PRIORITY}"))?;
    if !(1..=MAX_PRIORITY).contains(&priority) {
        return Err(format!(
            "RT priority {priority} out of range 1..={MAX_PRIORITY}"
        ));
    }
    Ok(Some(priority))
}

/// 解析布尔 env（1/true/on 为真；0/false/off 为假；None 默认回退）。
pub fn parse_flag(raw: Option<&str>, default: bool) -> Result<bool, String> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        other => Err(format!("invalid boolean {other:?}")),
    }
}

/// 从 `var` 读取优先级并设置当前线程；未设置/0 时返回 Ok(None)。
///
/// Linux 上 `SCHED_FIFO` 需要 CAP_SYS_NICE 或 RLIMIT_RTPRIO；失败返回 Err 由调用方记录。
pub fn init_current_thread_from_env(var: &str) -> Result<Option<i32>, String> {
    let raw = std::env::var(var).ok();
    let Some(priority) = parse_priority(raw.as_deref())? else {
        return Ok(None);
    };
    set_current_thread_realtime(priority)?;
    Ok(Some(priority))
}

/// 从 `var` 读取布尔值；为真时锁当前进程内存。未设置时默认不锁。
pub fn init_memory_lock_from_env(var: &str) -> Result<bool, String> {
    let raw = std::env::var(var).ok();
    let locked = parse_flag(raw.as_deref(), false)?;
    if locked {
        lock_process_memory()?;
    }
    Ok(locked)
}

#[cfg(target_os = "linux")]
pub fn set_current_thread_realtime(priority: i32) -> Result<(), String> {
    if !(1..=MAX_PRIORITY).contains(&priority) {
        return Err(format!(
            "RT priority {priority} out of range 1..={MAX_PRIORITY}"
        ));
    }
    let param = libc::sched_param {
        sched_priority: priority,
    };
    // SAFETY: 传 0 表示当前线程；param 的生命周期覆盖调用；SCHED_FIFO 是 Linux 常量。
    let rc = unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "sched_setscheduler(SCHED_FIFO, priority={priority}) failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(target_os = "linux"))]
pub fn set_current_thread_realtime(_priority: i32) -> Result<(), String> {
    Err("realtime scheduling is only implemented on Linux".to_string())
}

#[cfg(target_os = "linux")]
pub fn lock_process_memory() -> Result<(), String> {
    // SAFETY: mlockall 只影响当前进程地址空间；传入标准 MCL_* 标志。
    let rc = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "mlockall(MCL_CURRENT|MCL_FUTURE) failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(target_os = "linux"))]
pub fn lock_process_memory() -> Result<(), String> {
    Err("mlockall is only implemented on Linux".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_parser_accepts_disabled_and_range() {
        assert_eq!(parse_priority(None), Ok(None));
        assert_eq!(parse_priority(Some("")), Ok(None));
        assert_eq!(parse_priority(Some("0")), Ok(None));
        assert_eq!(parse_priority(Some("off")), Ok(None));
        assert_eq!(parse_priority(Some("80")), Ok(Some(80)));
        assert_eq!(parse_priority(Some("99")), Ok(Some(99)));
    }

    #[test]
    fn priority_parser_rejects_bad_values() {
        assert!(parse_priority(Some("100")).is_err());
        assert!(parse_priority(Some("-1")).is_err());
        assert!(parse_priority(Some("high")).is_err());
    }

    #[test]
    fn flag_parser_accepts_common_values() {
        assert_eq!(parse_flag(None, false), Ok(false));
        assert_eq!(parse_flag(Some("1"), false), Ok(true));
        assert_eq!(parse_flag(Some("true"), false), Ok(true));
        assert_eq!(parse_flag(Some("off"), true), Ok(false));
        assert!(parse_flag(Some("maybe"), false).is_err());
    }
}
