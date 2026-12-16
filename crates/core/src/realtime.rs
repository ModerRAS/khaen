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

/// 把当前线程绑到指定 CPU（仅 Linux；`sched_setaffinity(0, ...)`）。
///
/// 只供控制面显式创建的辅助线程调用（例如 T404 content worker 绑 CPU2）；
/// 主实时线程的绑核由 systemd `CPUAffinity`/部署层负责，不在块循环里调用。
/// 失败返回 Err（调用方应 fail-closed 或不启用辅助线程），不静默当已绑定。
#[cfg(target_os = "linux")]
pub fn pin_current_thread_to_cpu(cpu: u32) -> Result<(), String> {
    // SAFETY: sysconf 只读系统参数。
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if online > 0 && cpu as i64 >= online {
        return Err(format!("CPU {cpu} out of range for {online} online CPU(s)"));
    }
    // SAFETY: cpu_set_t 是 POD；先清零再设置单个 bit。
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: set 是本地有效指针；cpu 已做范围检查（若 sysconf 失败则交由内核校验）。
    unsafe {
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu as usize, &mut set);
    }
    // SAFETY: 0 = 当前线程；set 生命周期覆盖调用；size 为 libc 定义的集合大小。
    let rc = unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "sched_setaffinity(CPU {cpu}) failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(target_os = "linux"))]
pub fn pin_current_thread_to_cpu(_cpu: u32) -> Result<(), String> {
    Err("thread CPU affinity is only implemented on Linux".to_string())
}

/// 打开本线程的 x86/SSE flush-to-zero（FTZ）与 denormals-are-zero（DAZ）。
///
/// 为什么必须有（2026-12-15 N150 实测，`HANDOFF/20261215-khaen-rt-input-loss-spin/`）：
/// 输入是**非零信号中途断流**时，58 段 PEQ/biquad 的状态从 ~1e-2 按指数衰减进 f32 次正规
/// 区（~1e-38 以下）；x86 SSE 处理次正规数会慢约 100 倍——块线程从 2.66 ms/块涨到 6.4 ms/块、
/// 单核 100%，`KHAEN_RT_PRIORITY=60` 时还会饿死同 CPU 的 `rcuc`/IRQ 线程导致整机 RCU stall；
/// 全零输入（状态恒 0）不触发，所以冷启动无输入/喂全零包都看不出来。
///
/// 语义：DAZ 把次正规输入当 0、FTZ 把下溢结果冲成 0；只影响调用线程（MXCSR 是 per-thread），
/// 所以**必须在真正跑块循环的线程上调用**（`rt-host` 在 `drive_loop_with_control` 入口调）。
/// 门限：`|x| < 2^-126` 的样本被清零，对音频（最低有效位也远高于 1e-38）无可测影响。
///
/// 返回 `Ok(true)` = 已置位（含原本已置位）；`Ok(false)` = 非 x86_64 平台（no-op，按平台如实报告）；
/// `Err` 保留给未来平台实现。未调用时保持 IEEE 默认（行为不变）。
pub fn enable_denormal_flush() -> Result<bool, String> {
    #[cfg(target_arch = "x86_64")]
    {
        const FTZ_BIT: u32 = 1 << 15;
        const DAZ_BIT: u32 = 1 << 6;
        write_mxcsr(read_mxcsr() | FTZ_BIT | DAZ_BIT);
        Ok(true)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        Ok(false)
    }
}

/// 读本线程 MXCSR（x86_64：`stmxcsr`）。
///
/// 为什么不直接用 `_mm_getcsr`：新版本 rustc 已把它标成 deprecated（提示改用内联汇编）；
/// `-D warnings` 门禁下会红。内联汇编只碰本栈槽，不触碰其它内存。
#[cfg(target_arch = "x86_64")]
fn read_mxcsr() -> u32 {
    let mut csr: u32 = 0;
    // SAFETY: `stmxcsr` 只写 `csr` 这个本栈槽；不访问其它内存；不改 EFLAGS。
    unsafe {
        std::arch::asm!(
            "stmxcsr [{0}]",
            in(reg) core::ptr::addr_of_mut!(csr),
            options(nostack, preserves_flags)
        );
    }
    csr
}

/// 写本线程 MXCSR（x86_64：`ldmxcsr`）；只影响当前线程的 SSE 控制状态。
#[cfg(target_arch = "x86_64")]
fn write_mxcsr(csr: u32) {
    // SAFETY: `ldmxcsr` 只读 `csr` 这个本栈槽；不访问其它内存；不改 EFLAGS。
    unsafe {
        std::arch::asm!(
            "ldmxcsr [{0}]",
            in(reg) core::ptr::addr_of!(csr),
            options(nostack, preserves_flags)
        );
    }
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

    /// 非 x86_64 平台如实返回 no-op；x86_64 的置位/行为测试见下一个 #[cfg] 块。
    #[cfg(not(target_arch = "x86_64"))]
    #[test]
    fn denormal_flush_is_noop_off_x86_64() {
        assert_eq!(enable_denormal_flush(), Ok(false));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn denormal_flush_sets_ftz_daz_and_flushes_subnormals() {
        const FTZ_DAZ: u32 = (1 << 15) | (1 << 6);
        // 先清位，确保断言测的是 enable 的效果而不是残留状态；测试线程私有。
        write_mxcsr(read_mxcsr() & !FTZ_DAZ);
        assert!(enable_denormal_flush().unwrap());
        assert_eq!(read_mxcsr() & FTZ_DAZ, FTZ_DAZ, "FTZ/DAZ 位必须已置");
        // 行为（不依赖计时）：最小次正规数乘 1.0，DAZ/FTZ 下必须变成 +0.0；
        // 清回普通 IEEE 时应仍是次正规数（非零），证明上面的 0 不是常量折叠/巧合。
        let sub = std::hint::black_box(f32::from_bits(1));
        let one = std::hint::black_box(1.0f32);
        assert_eq!(std::hint::black_box(sub * one).to_bits(), 0);
        // 二阶滤波器的衰减递推也验证一遍：次正规状态 y <- 0.5*y 应被冲成 0。
        let mut y = sub;
        for _ in 0..4 {
            y = std::hint::black_box(std::hint::black_box(y) * std::hint::black_box(0.5f32));
        }
        assert_eq!(y.to_bits(), 0);
        write_mxcsr(read_mxcsr() & !FTZ_DAZ);
        let sub_ieee = std::hint::black_box(f32::from_bits(1));
        let one_ieee = std::hint::black_box(1.0f32);
        assert_ne!(std::hint::black_box(sub_ieee * one_ieee).to_bits(), 0);
    }
}
