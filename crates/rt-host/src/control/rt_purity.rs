//! RT 纯度自检（T21 / D-037）：控制面 op rt_purity 的实测来源。
//!
//! 为什么需要：rt-host 的实时性以前只能靠"看日志估计"——SCHED_FIFO 有没有生效、mlockall 有没有
//! 成功、块线程有没有被拉长到爆缓冲、xrun 到底几次，都没有机器可读的口径。这个 op 把这几件事
//! 变成一次查询：daemon/CI/现场脚本可以直接读，不靠人猜。
//!
//! 口径（拒绝编数）：
//! - 调度策略/优先级：Linux 读 /proc/self/task/<音频线程 tid>/stat（policy / rt_priority / nice）。
//!   音频线程在启动时把自己的 tid 写进来（Linux: readlink /proc/thread-self）。
//! - mlockall：写"请求过没有 + 调用结果"（来自 khaen_core::realtime 的返回值），另给实时读数
//!   /proc/self/status 的 VmLck（真正被锁的 KB）。没请求过就是 false，不假装。
//! - 线程栈大小：音频线程启动时用 /proc/self/maps 里包含自身栈指针的那段映射量一次
//!   （含 guard page，如实标注 source）。
//! - 最近一分钟最长阻塞：块线程每块写一次原子量（无锁、无分配、无时钟额外读取——时长来自
//!   块循环已有的 Instant），60 个 1 秒桶取最大值；covered_ms 说出这一分钟里真正被观测到
//!   多少秒（刚启动时不足一分钟就如实变小）。
//! - xrun：来自块线程发布的状态快照（output.xruns / input.underruns / output_errors）；
//!   没有快照就是 null + 原因。
//!
//! 平台隔离：/proc 相关全部 #[cfg(target_os = "linux")]；非 Linux（Windows 本机开发/CI）
//! 返回 supported=false + 原因，字段一律 null，绝不填假数值。块阻塞窗口是平台无关的纯原子量，
//! 在 Windows 上同样有真实读数。

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::time::Duration;

use serde_json::{json, Map, Value};

/// 本 op 的名字（status.wired 里如实列出）。
pub const RT_PURITY_OPS: &[&str] = &["rt_purity"];
/// 阻塞窗口长度（秒）。
pub const WINDOW_SLOTS: usize = 60;
/// 窗口长度（毫秒，给报告用）。
pub const WINDOW_MS: u64 = (WINDOW_SLOTS as u64) * 1_000;

/// 音频线程调度设置的结果（来自 khaen_core::realtime 的返回值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedOutcome {
    /// 没配置（KHAEN_RT_PRIORITY 未设置/0/off）。
    NotRequested,
    /// 请求过并且 sched_setscheduler 成功。
    Applied,
    /// 请求过但失败（通常是缺 CAP_SYS_NICE；原因见启动日志）。
    Denied,
}

impl SchedOutcome {
    fn code(self) -> u8 {
        match self {
            SchedOutcome::NotRequested => 0,
            SchedOutcome::Applied => 1,
            SchedOutcome::Denied => 2,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => SchedOutcome::Applied,
            2 => SchedOutcome::Denied,
            _ => SchedOutcome::NotRequested,
        }
    }
}

/// 进程内存锁（mlockall）的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlockOutcome {
    /// 没请求（KHAEN_MLOCK 未设置/0/off）。
    NotRequested,
    /// 请求过并且 mlockall 成功。
    Applied,
    /// 请求过但失败（RLIMIT_MEMLOCK 不够等；原因见启动日志）。
    Failed,
}

impl MlockOutcome {
    fn code(self) -> u8 {
        match self {
            MlockOutcome::NotRequested => 0,
            MlockOutcome::Applied => 1,
            MlockOutcome::Failed => 2,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => MlockOutcome::Applied,
            2 => MlockOutcome::Failed,
            _ => MlockOutcome::NotRequested,
        }
    }
}

/// 音频线程启动时上报的事实（块线程写一次，控制线程只读）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioThreadFacts {
    /// 线程 id（Linux tid；非 Linux 为 None）。
    pub tid: Option<u32>,
    /// 线程栈大小（字节；量不到为 None）。
    pub stack_bytes: Option<u64>,
    /// 请求的 RT 优先级（KHAEN_RT_PRIORITY 的解析结果）。
    pub requested_priority: Option<i32>,
    /// 调度设置结果。
    pub sched: SchedOutcome,
    /// 内存锁结果。
    pub mlock: MlockOutcome,
    /// 名义块周期（微秒；块时长超出它就算 over budget）。
    pub nominal_block_us: u64,
}

/// xrun 读数（来自块线程发布的状态快照）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XrunCounts {
    /// 输出设备 xrun 计数。
    pub output: Option<u64>,
    /// 输入欠载计数。
    pub input_underruns: Option<u64>,
    /// 输出错误计数。
    pub output_errors: Option<u64>,
}

/// 一个 1 秒桶里的最大值（块时长 / 块边界时长）与观测戳。
struct WindowCounters {
    block_us: [AtomicU64; WINDOW_SLOTS],
    boundary_us: [AtomicU64; WINDOW_SLOTS],
    stamp_sec: [AtomicU64; WINDOW_SLOTS],
    blocks: AtomicU64,
    blocks_over_budget: AtomicU64,
    last_block_us: AtomicU64,
    lifetime_max_us: AtomicU64,
    lifetime_boundary_max_us: AtomicU64,
    nominal_us: AtomicU64,
    now_ms: AtomicU64,
}

impl WindowCounters {
    fn new() -> Self {
        Self {
            block_us: std::array::from_fn(|_| AtomicU64::new(0)),
            boundary_us: std::array::from_fn(|_| AtomicU64::new(0)),
            stamp_sec: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            blocks: AtomicU64::new(0),
            blocks_over_budget: AtomicU64::new(0),
            last_block_us: AtomicU64::new(0),
            lifetime_max_us: AtomicU64::new(0),
            lifetime_boundary_max_us: AtomicU64::new(0),
            nominal_us: AtomicU64::new(0),
            now_ms: AtomicU64::new(0),
        }
    }

    /// 块线程每块一次：写当前秒桶的最大值（单写者 + Release/Acquire 戳，无锁）。
    fn record(&self, now_ms: u64, block_us: u64, boundary_us: u64) {
        self.now_ms.store(now_ms, Ordering::Relaxed);
        self.blocks.fetch_add(1, Ordering::Relaxed);
        self.last_block_us.store(block_us, Ordering::Relaxed);
        self.lifetime_max_us.fetch_max(block_us, Ordering::Relaxed);
        self.lifetime_boundary_max_us
            .fetch_max(boundary_us, Ordering::Relaxed);
        let nominal = self.nominal_us.load(Ordering::Relaxed);
        if nominal != 0 && block_us > nominal {
            self.blocks_over_budget.fetch_add(1, Ordering::Relaxed);
        }
        let sec = now_ms / 1_000;
        let slot = (sec % WINDOW_SLOTS as u64) as usize;
        if self.stamp_sec[slot].load(Ordering::Acquire) != sec {
            // 新的一秒：先把桶清零再盖章（读者看到新戳时读到的一定是 0 或本秒的值）。
            self.block_us[slot].store(0, Ordering::Relaxed);
            self.boundary_us[slot].store(0, Ordering::Relaxed);
            self.stamp_sec[slot].store(sec, Ordering::Release);
        }
        self.block_us[slot].fetch_max(block_us, Ordering::Relaxed);
        self.boundary_us[slot].fetch_max(boundary_us, Ordering::Relaxed);
    }

    /// 最近一分钟窗口（按最后一个块的 now_ms 取时间基准）。
    fn window(&self) -> WindowView {
        let now_ms = self.now_ms.load(Ordering::Relaxed);
        let now_sec = now_ms / 1_000;
        let oldest = now_sec.saturating_sub(WINDOW_SLOTS as u64 - 1);
        let mut view = WindowView {
            now_ms,
            covered_secs: 0,
            max_block_us: 0,
            max_boundary_us: 0,
            blocks: 0,
            nominal_us: self.nominal_us.load(Ordering::Relaxed),
            last_block_us: self.last_block_us.load(Ordering::Relaxed),
            lifetime_max_us: self.lifetime_max_us.load(Ordering::Relaxed),
            lifetime_boundary_max_us: self.lifetime_boundary_max_us.load(Ordering::Relaxed),
            blocks_over_budget: self.blocks_over_budget.load(Ordering::Relaxed),
        };
        for slot in 0..WINDOW_SLOTS {
            let stamp = self.stamp_sec[slot].load(Ordering::Acquire);
            if stamp == u64::MAX || stamp > now_sec || stamp < oldest {
                continue;
            }
            view.covered_secs += 1;
            view.max_block_us = view
                .max_block_us
                .max(self.block_us[slot].load(Ordering::Relaxed));
            view.max_boundary_us = view
                .max_boundary_us
                .max(self.boundary_us[slot].load(Ordering::Relaxed));
        }
        view.blocks = self.blocks.load(Ordering::Relaxed);
        view
    }
}

/// 窗口视图（控制线程读出来的快照）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowView {
    /// 时间基准（最后一个块写下的单调毫秒）。
    pub now_ms: u64,
    /// 窗口里真正被观测到的秒数。
    pub covered_secs: u64,
    /// 窗口内最长块时长（微秒；0 = 没有块）。
    pub max_block_us: u64,
    /// 窗口内最长块边界时长（微秒）。
    pub max_boundary_us: u64,
    /// 累计块数。
    pub blocks: u64,
    /// 名义块周期（微秒）。
    pub nominal_us: u64,
    /// 最近一块的时长（微秒）。
    pub last_block_us: u64,
    /// 进程生命周期内最长块时长（微秒）。
    pub lifetime_max_us: u64,
    /// 进程生命周期内最长边界时长（微秒）。
    pub lifetime_boundary_max_us: u64,
    /// 累计超预算块数。
    pub blocks_over_budget: u64,
}

/// 音频线程自检的共享状态：块线程写、控制线程读。
///
/// 全部字段是原子量：块线程侧只有原子 load/store/fetch_max（无锁、无分配、无 IO），
/// 控制线程侧做 /proc 读取与 JSON 组装（允许分配）。
pub struct RtPurityState {
    captured: AtomicBool,
    tid: AtomicU32,
    stack_bytes: AtomicU64,
    requested_priority: AtomicI32,
    sched: AtomicU8,
    mlock: AtomicU8,
    window: WindowCounters,
}

impl std::fmt::Debug for RtPurityState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtPurityState")
            .field("captured", &self.captured.load(Ordering::Relaxed))
            .field("blocks", &self.window.blocks.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for RtPurityState {
    fn default() -> Self {
        Self::new()
    }
}

impl RtPurityState {
    /// 新建（控制面装配；块线程稍后 install_audio_thread）。
    pub fn new() -> Self {
        Self {
            captured: AtomicBool::new(false),
            tid: AtomicU32::new(0),
            stack_bytes: AtomicU64::new(0),
            requested_priority: AtomicI32::new(-1),
            sched: AtomicU8::new(SchedOutcome::NotRequested.code()),
            mlock: AtomicU8::new(MlockOutcome::NotRequested.code()),
            window: WindowCounters::new(),
        }
    }

    /// 块线程启动时调一次：登记 tid / 栈大小 / 调度与内存锁结果 / 名义块周期。
    ///
    /// **调用点必须在块（音频）线程上**：`facts.tid` / `facts.stack_bytes` 为 None 时这里会
    /// 登记**调用线程自身**的 tid 与栈（Linux 读 /proc/thread-self 与 /proc/self/maps）。
    /// 若从控制线程调用，报告会把控制线程的调度策略当成音频线程的——那就是假能力上报。
    ///
    /// 在块循环开始之前调用（不是 RT 路径）；Linux 上这里会 readlink + 读一次 /proc/self/maps，
    /// 因此不在每块路径上重复。
    pub fn install_audio_thread(&self, mut facts: AudioThreadFacts) {
        if facts.tid.is_none() {
            facts.tid = current_tid();
        }
        if facts.stack_bytes.is_none() {
            facts.stack_bytes = current_stack_bytes();
        }
        self.tid.store(facts.tid.unwrap_or(0), Ordering::Relaxed);
        self.stack_bytes
            .store(facts.stack_bytes.unwrap_or(0), Ordering::Relaxed);
        self.requested_priority
            .store(facts.requested_priority.unwrap_or(-1), Ordering::Relaxed);
        self.sched.store(facts.sched.code(), Ordering::Relaxed);
        self.mlock.store(facts.mlock.code(), Ordering::Relaxed);
        self.window
            .nominal_us
            .store(facts.nominal_block_us, Ordering::Relaxed);
        self.captured.store(true, Ordering::Release);
    }

    /// 块线程每块一次：记录本块耗时与块边界耗时（纯原子量，RT 安全）。
    pub fn record_block(&self, now_ms: u64, block: Duration, boundary: Duration) {
        self.window.record(now_ms, micros(block), micros(boundary));
    }

    /// 音频线程是否已登记事实。
    pub fn captured(&self) -> bool {
        self.captured.load(Ordering::Acquire)
    }

    /// 生成 op 响应（控制线程调用：允许 /proc 读取与分配）。
    pub fn report(&self, xruns: XrunCounts) -> Value {
        let sched = probe_scheduler(self.tid.load(Ordering::Relaxed));
        let mlock = probe_memory_lock();
        self.report_with(xruns, &sched, &mlock)
    }

    /// 报告组装（探针结果注入，便于在非 Linux 主机上测\"支持时的形状\"）。
    fn report_with(&self, xruns: XrunCounts, sched: &SchedRead, mlock: &MlockRead) -> Value {
        let view = self.window.window();
        let captured = self.captured();
        let mut reasons = Map::new();
        let audio_thread = self.audio_thread_json(captured, sched, mlock, &mut reasons);
        let blocking = blocking_json(&view, captured, &mut reasons);
        let xruns_json = xruns_json(xruns, &mut reasons);
        json!({
            "ok": true,
            "op": "rt_purity",
            "platform": std::env::consts::OS,
            "window_ms": WINDOW_MS,
            "audio_thread": audio_thread,
            "blocking": blocking,
            "xruns": xruns_json,
            "reasons": Value::Object(reasons),
        })
    }

    fn audio_thread_json(
        &self,
        captured: bool,
        sched: &SchedRead,
        mlock: &MlockRead,
        reasons: &mut Map<String, Value>,
    ) -> Value {
        let tid = self.tid.load(Ordering::Relaxed);
        let stack_bytes = self.stack_bytes.load(Ordering::Relaxed);
        let requested = self.requested_priority.load(Ordering::Relaxed);
        let sched_outcome = SchedOutcome::from_code(self.sched.load(Ordering::Relaxed));
        let mlock_outcome = MlockOutcome::from_code(self.mlock.load(Ordering::Relaxed));
        if !captured {
            reasons.insert(
                "audio_thread".to_string(),
                json!("the block loop has not reported its audio-thread facts yet; retry after the first block"),
            );
        }
        let scheduling = match sched {
            SchedRead::Measured {
                policy,
                policy_code,
                priority,
                nice,
            } => json!({
                "supported": true,
                "reason": Value::Null,
                "policy": policy,
                "policy_code": policy_code,
                "priority": priority,
                "nice": nice,
                "requested_priority": optional_i32(requested),
                "applied": *policy_code != 0,
                "source": format!("/proc/self/task/{tid}/stat"),
            }),
            SchedRead::Unsupported { reason } | SchedRead::Unavailable { reason } => json!({
                "supported": false,
                "reason": reason,
                "policy": Value::Null,
                "policy_code": Value::Null,
                "priority": Value::Null,
                "nice": Value::Null,
                "requested_priority": optional_i32(requested),
                "applied": matches!(sched_outcome, SchedOutcome::Applied),
                "source": Value::Null,
            }),
        };
        let memory_lock = match mlock {
            MlockRead::Measured { vmlck_kb } => json!({
                "supported": true,
                "reason": Value::Null,
                "requested": !matches!(mlock_outcome, MlockOutcome::NotRequested),
                "applied": matches!(mlock_outcome, MlockOutcome::Applied),
                "vmlck_kb": vmlck_kb,
                "locked": *vmlck_kb > 0,
                "source": "/proc/self/status (VmLck)",
            }),
            MlockRead::Unsupported { reason } | MlockRead::Unavailable { reason } => json!({
                "supported": false,
                "reason": reason,
                "requested": !matches!(mlock_outcome, MlockOutcome::NotRequested),
                "applied": matches!(mlock_outcome, MlockOutcome::Applied),
                "vmlck_kb": Value::Null,
                "locked": Value::Null,
                "source": Value::Null,
            }),
        };
        let stack = if stack_bytes == 0 {
            json!({
                "supported": false,
                "reason": stack_unsupported_reason(),
                "bytes": Value::Null,
                "source": Value::Null,
            })
        } else {
            json!({
                "supported": true,
                "reason": Value::Null,
                "bytes": stack_bytes,
                "source": stack_source(),
            })
        };
        json!({
            "supported": captured,
            "reason": if captured { Value::Null } else { json!("the block loop has not reported yet") },
            "tid": if tid == 0 { Value::Null } else { json!(tid) },
            "scheduling": scheduling,
            "memory_lock": memory_lock,
            "stack": stack,
        })
    }
}

fn optional_i32(value: i32) -> Value {
    if value < 0 {
        Value::Null
    } else {
        json!(value)
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn millis_f64(micros: u64) -> f64 {
    (micros as f64) / 1_000.0
}

fn blocking_json(view: &WindowView, captured: bool, reasons: &mut Map<String, Value>) -> Value {
    let has_blocks = view.covered_secs > 0 && view.blocks > 0;
    if !has_blocks {
        reasons.insert(
            "blocking".to_string(),
            json!("no block has run in the last minute: the block loop is not running blocks (device absent or loop not started)"),
        );
    }
    json!({
        "supported": captured,
        "reason": if has_blocks { Value::Null } else { json!("no block has run in the last minute") },
        "window_ms": WINDOW_MS,
        "covered_ms": view.covered_secs.saturating_mul(1_000),
        "max_block_ms": if has_blocks { json!(millis_f64(view.max_block_us)) } else { Value::Null },
        "max_boundary_ms": if has_blocks { json!(millis_f64(view.max_boundary_us)) } else { Value::Null },
        "lifetime_max_block_ms": json!(millis_f64(view.lifetime_max_us)),
        "lifetime_max_boundary_ms": json!(millis_f64(view.lifetime_boundary_max_us)),
        "last_block_ms": if has_blocks { json!(millis_f64(view.last_block_us)) } else { Value::Null },
        "nominal_block_ms": json!(millis_f64(view.nominal_us)),
        "blocks": view.blocks,
        "blocks_over_budget": view.blocks_over_budget,
    })
}

fn xruns_json(xruns: XrunCounts, reasons: &mut Map<String, Value>) -> Value {
    let missing = xruns.output.is_none() && xruns.input_underruns.is_none();
    if missing {
        reasons.insert(
            "xruns".to_string(),
            json!("the block loop has not published a runtime snapshot yet, so xrun counters are unknown"),
        );
    }
    let value = |v: Option<u64>| match v {
        Some(v) => json!(v),
        None => Value::Null,
    };
    json!({
        "output": value(xruns.output),
        "input_underruns": value(xruns.input_underruns),
        "output_errors": value(xruns.output_errors),
        "source": if missing { Value::Null } else { json!("runtime snapshot (block loop)") },
        "reason": if missing { json!("no runtime snapshot yet") } else { Value::Null },
    })
}

// ===========================================================================
// 平台探针，Linux 真实读取，其它平台如实 Unsupported
// ===========================================================================

/// 调度读数。
#[derive(Debug, Clone, PartialEq, Eq)]
enum SchedRead {
    /// 真实读数。
    Measured {
        policy: &'static str,
        policy_code: i32,
        priority: i32,
        nice: i32,
    },
    /// 本平台没有这个数据来源。
    ///
    /// Windows 走这里；Linux 上 /proc 总是可读，所以本变体在 Linux 永远不会被构造——
    /// 只在 Linux 抑制 dead_code：否则 -D warnings 在 CI（Linux）红、而 Windows 本机绿。
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unsupported { reason: String },
    /// 有数据来源但这次读失败（如 tid 未知）。
    Unavailable { reason: String },
}

/// 内存锁读数。
#[derive(Debug, Clone, PartialEq, Eq)]
enum MlockRead {
    /// 真实读数（被锁内存 KB）。
    Measured { vmlck_kb: u64 },
    /// 本平台没有这个数据来源。
    ///
    /// 同 SchedRead::Unsupported：Linux 上不会构造，只在 Linux 抑制 dead_code。
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unsupported { reason: String },
    /// 有数据来源但这次读失败。
    Unavailable { reason: String },
}

/// 调度策略码 -> 名字。
fn policy_name(code: i32) -> &'static str {
    match code {
        0 => "SCHED_OTHER",
        1 => "SCHED_FIFO",
        2 => "SCHED_RR",
        3 => "SCHED_BATCH",
        5 => "SCHED_IDLE",
        6 => "SCHED_DEADLINE",
        _ => "UNKNOWN",
    }
}

/// 解析 /proc/<pid>/task/<tid>/stat 的 (policy, rt_priority, nice)。
///
/// 字段位置（proc(5)）：comm 在第 2 列但可能含空格，所以从最后一个 ')' 之后数：
/// state(3) ... priority(18) nice(19) ... rt_priority(40) policy(41)。
pub fn parse_task_stat(text: &str) -> Option<(i32, i32, i32)> {
    let close = text.rfind(')')?;
    let rest = text.get(close + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // rest 从 state 开始（对应第 3 列）：priority = 第 18 列 -> 索引 15；nice -> 16；
    // rt_priority = 第 40 列 -> 索引 37；policy = 第 41 列 -> 索引 38。
    let priority = fields.get(15)?.parse::<i32>().ok()?;
    let nice = fields.get(16)?.parse::<i32>().ok()?;
    let policy = fields.get(38)?.parse::<i32>().ok()?;
    let _rt_priority = fields.get(37)?.parse::<i32>().ok()?;
    Some((policy, priority, nice))
}

/// 解析 /proc/self/status 的 VmLck（KB）。
pub fn parse_vmlck_kb(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmLck:") {
            let value = rest.trim().trim_end_matches("kB").trim();
            return value.parse::<u64>().ok();
        }
    }
    None
}

fn stack_source() -> &'static str {
    "/proc/self/maps: the mapping that contains the audio thread stack pointer (includes the guard page)"
}

fn stack_unsupported_reason() -> &'static str {
    "the audio thread has not reported its stack size (the block loop has not started, or this platform has no /proc/self/maps)"
}

#[cfg(target_os = "linux")]
fn current_tid() -> Option<u32> {
    // Linux 3.17+：/proc/thread-self 指向当前线程（<pid>/task/<tid>）。块线程启动时读一次。
    let link = std::fs::read_link("/proc/thread-self").ok()?;
    let text = link.to_string_lossy().to_string();
    text.rsplit('/').next()?.parse::<u32>().ok()
}

#[cfg(not(target_os = "linux"))]
fn current_tid() -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn current_stack_bytes() -> Option<u64> {
    // 用栈上一个局部变量的地址定位自己所在的映射：线程栈是匿名映射（主线程是 [stack]），
    // 区间长度就是栈大小（含 guard page）。块线程启动时量一次，不进每块路径。
    let marker = 0u8;
    let addr = std::ptr::addr_of!(marker) as usize;
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let range = parts.next()?;
        let (start, end) = range.split_once('-')?;
        let start = usize::from_str_radix(start, 16).ok()?;
        let end = usize::from_str_radix(end, 16).ok()?;
        if addr >= start && addr < end {
            return Some((end - start) as u64);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn current_stack_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn probe_scheduler(tid: u32) -> SchedRead {
    if tid == 0 {
        return SchedRead::Unavailable {
            reason: "the audio thread has not reported its tid yet; start the block loop first"
                .to_string(),
        };
    }
    let path = format!("/proc/self/task/{tid}/stat");
    match std::fs::read_to_string(&path) {
        Ok(text) => match parse_task_stat(&text) {
            Some((policy, priority, nice)) => SchedRead::Measured {
                policy: policy_name(policy),
                policy_code: policy,
                priority,
                nice,
            },
            None => SchedRead::Unavailable {
                reason: format!("cannot parse {path}: unexpected /proc stat format"),
            },
        },
        Err(error) => SchedRead::Unavailable {
            reason: format!("cannot read {path}: {error}"),
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_scheduler(_tid: u32) -> SchedRead {
    SchedRead::Unsupported {
        reason: format!(
            "scheduler policy/priority is read from /proc on Linux only; this build runs on {} and has no such data source",
            std::env::consts::OS
        ),
    }
}

#[cfg(target_os = "linux")]
fn probe_memory_lock() -> MlockRead {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(text) => match parse_vmlck_kb(&text) {
            Some(vmlck_kb) => MlockRead::Measured { vmlck_kb },
            None => MlockRead::Unavailable {
                reason: "cannot parse /proc/self/status: VmLck is missing".to_string(),
            },
        },
        Err(error) => MlockRead::Unavailable {
            reason: format!("cannot read /proc/self/status: {error}"),
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_memory_lock() -> MlockRead {
    MlockRead::Unsupported {
        reason: format!(
            "locked memory (VmLck) is read from /proc/self/status on Linux only; this build runs on {}",
            std::env::consts::OS
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实 /proc/<pid>/task/<tid>/stat 样本（comm 带空格/短横线也要能解析）。
    const STAT: &str = "1234 (khaen-rt host) S 1 1234 1234 0 -1 4194560 100 0 0 0 5 5 0 0 20 0 1 0 12345 100000000 4000 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 0 0 80 1 0 0";

    #[test]
    fn parse_task_stat_reads_policy_priority_and_nice() {
        assert_eq!(parse_task_stat(STAT), Some((1, 20, 0)));
        assert_eq!(parse_task_stat("garbage"), None);
    }

    #[test]
    fn policy_codes_have_human_names() {
        assert_eq!(policy_name(0), "SCHED_OTHER");
        assert_eq!(policy_name(1), "SCHED_FIFO");
        assert_eq!(policy_name(2), "SCHED_RR");
        assert_eq!(policy_name(42), "UNKNOWN");
    }

    #[test]
    fn parse_vmlck_reads_locked_kilobytes() {
        let status =
            "Name:\tkhaen-rt-host\nVmPeak:\t 1024 kB\nVmLck:\t    2048 kB\nVmPin:\t 0 kB\n";
        assert_eq!(parse_vmlck_kb(status), Some(2048));
        assert_eq!(parse_vmlck_kb("Name: x\n"), None);
    }

    #[test]
    fn window_keeps_the_worst_block_of_the_last_minute() {
        let state = RtPurityState::new();
        state.install_audio_thread(AudioThreadFacts {
            tid: Some(7),
            stack_bytes: Some(8 * 1024 * 1024),
            requested_priority: Some(80),
            sched: SchedOutcome::Applied,
            mlock: MlockOutcome::Applied,
            nominal_block_us: 2_667,
        });
        state.record_block(
            1_000,
            Duration::from_micros(2_700),
            Duration::from_micros(100),
        );
        state.record_block(
            2_000,
            Duration::from_micros(9_500),
            Duration::from_micros(120),
        );
        let view = state.window.window();
        assert_eq!(view.covered_secs, 2);
        assert_eq!(view.max_block_us, 9_500);
        assert_eq!(view.max_boundary_us, 120);
        assert_eq!(view.blocks, 2);
        // 2 700 µs 与 9 500 µs 都超过名义块周期 2 667 µs。
        assert_eq!(view.blocks_over_budget, 2);
        // 一分钟后旧桶不再计入窗口（防"上周的卡顿"混进最近一分钟）。
        state.record_block(
            70_000,
            Duration::from_micros(2_800),
            Duration::from_micros(90),
        );
        let view = state.window.window();
        assert_eq!(view.covered_secs, 1);
        assert_eq!(view.max_block_us, 2_800);
        assert_eq!(view.lifetime_max_us, 9_500);
    }

    #[test]
    fn window_reuses_a_slot_after_a_full_minute() {
        let state = RtPurityState::new();
        state.install_audio_thread(AudioThreadFacts {
            tid: None,
            stack_bytes: None,
            requested_priority: None,
            sched: SchedOutcome::NotRequested,
            mlock: MlockOutcome::NotRequested,
            nominal_block_us: 0,
        });
        state.record_block(0, Duration::from_micros(3_000), Duration::from_micros(0));
        state.record_block(
            60_000,
            Duration::from_micros(4_000),
            Duration::from_micros(0),
        );
        let view = state.window.window();
        assert_eq!(view.covered_secs, 1, "同一个桶必须被新的一秒覆盖");
        assert_eq!(view.max_block_us, 4_000);
    }

    #[test]
    fn report_is_honest_when_nothing_was_captured() {
        let state = RtPurityState::new();
        let report = state.report(XrunCounts::default());
        assert_eq!(report["platform"], json!(std::env::consts::OS));
        assert_eq!(report["audio_thread"]["supported"], json!(false));
        assert_eq!(
            report["audio_thread"]["scheduling"]["priority"],
            Value::Null
        );
        assert_eq!(report["blocking"]["max_block_ms"], Value::Null);
        assert_eq!(report["xruns"]["output"], Value::Null);
        assert!(report["reasons"]
            .as_object()
            .map(|m| !m.is_empty())
            .unwrap_or(false));
    }

    #[test]
    fn report_exposes_measured_values_once_captured() {
        let state = RtPurityState::new();
        state.install_audio_thread(AudioThreadFacts {
            tid: Some(4321),
            stack_bytes: Some(2 * 1024 * 1024),
            requested_priority: Some(80),
            sched: SchedOutcome::Applied,
            mlock: MlockOutcome::Applied,
            nominal_block_us: 2_667,
        });
        state.record_block(
            1_000,
            Duration::from_micros(3_100),
            Duration::from_micros(80),
        );
        let sched = SchedRead::Measured {
            policy: policy_name(1),
            policy_code: 1,
            priority: 19,
            nice: 0,
        };
        let mlock = MlockRead::Measured { vmlck_kb: 12_288 };
        let report = state.report_with(
            XrunCounts {
                output: Some(2),
                input_underruns: Some(0),
                output_errors: Some(3),
            },
            &sched,
            &mlock,
        );
        assert_eq!(report["audio_thread"]["supported"], json!(true));
        assert_eq!(report["audio_thread"]["tid"], json!(4321));
        assert_eq!(
            report["audio_thread"]["scheduling"]["policy"],
            json!("SCHED_FIFO")
        );
        assert_eq!(report["audio_thread"]["scheduling"]["priority"], json!(19));
        assert_eq!(
            report["audio_thread"]["scheduling"]["requested_priority"],
            json!(80)
        );
        assert_eq!(report["audio_thread"]["scheduling"]["applied"], json!(true));
        assert_eq!(
            report["audio_thread"]["memory_lock"]["vmlck_kb"],
            json!(12_288)
        );
        assert_eq!(
            report["audio_thread"]["memory_lock"]["applied"],
            json!(true)
        );
        assert_eq!(
            report["audio_thread"]["stack"]["bytes"],
            json!(2 * 1024 * 1024)
        );
        assert_eq!(report["blocking"]["max_block_ms"], json!(3.1));
        // 只写了一个块、一秒桶：covered_ms 是真正被观测到的长度，不冒充整分钟。
        assert_eq!(report["blocking"]["covered_ms"], json!(1_000));
        assert_eq!(report["blocking"]["nominal_block_ms"], json!(2.667));
        assert_eq!(report["xruns"]["output"], json!(2));
        assert_eq!(report["xruns"]["input_underruns"], json!(0));
    }

    #[test]
    fn unsupported_platform_reports_reason_not_numbers() {
        let state = RtPurityState::new();
        state.install_audio_thread(AudioThreadFacts {
            tid: None,
            stack_bytes: None,
            requested_priority: Some(80),
            sched: SchedOutcome::Denied,
            mlock: MlockOutcome::Failed,
            nominal_block_us: 2_667,
        });
        let sched = SchedRead::Unsupported {
            reason: "linux only".to_string(),
        };
        let mlock = MlockRead::Unsupported {
            reason: "linux only".to_string(),
        };
        let report = state.report_with(XrunCounts::default(), &sched, &mlock);
        assert_eq!(
            report["audio_thread"]["scheduling"]["supported"],
            json!(false)
        );
        assert_eq!(
            report["audio_thread"]["scheduling"]["priority"],
            Value::Null
        );
        assert_eq!(
            report["audio_thread"]["scheduling"]["applied"],
            json!(false)
        );
        assert_eq!(
            report["audio_thread"]["scheduling"]["requested_priority"],
            json!(80)
        );
        assert_eq!(
            report["audio_thread"]["memory_lock"]["vmlck_kb"],
            Value::Null
        );
        assert!(report["audio_thread"]["scheduling"]["reason"]
            .as_str()
            .map(|reason| !reason.is_empty())
            .unwrap_or(false));
        // stack 由 install_audio_thread 在调用线程上取（Linux 读 /proc/self/maps），
        // 与 scheduling/mlock 是否 Unsupported 无关：Linux 上永远是 supported=true。
        #[cfg(target_os = "linux")]
        assert_eq!(report["audio_thread"]["stack"]["supported"], json!(true));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(report["audio_thread"]["stack"]["supported"], json!(false));
    }

    #[test]
    fn platform_probe_never_fabricates_numbers() {
        let state = RtPurityState::new();
        let report = state.report(XrunCounts::default());
        let scheduling = &report["audio_thread"]["scheduling"];
        let memory_lock = &report["audio_thread"]["memory_lock"];
        if cfg!(target_os = "linux") {
            // 没有 tid 时必须报 Unavailable + 原因，而不是编一个优先级。
            assert_eq!(scheduling["supported"], json!(false));
            assert!(scheduling["reason"].as_str().is_some());
            assert_eq!(memory_lock["supported"], json!(true));
        } else {
            assert_eq!(scheduling["supported"], json!(false));
            assert_eq!(scheduling["priority"], Value::Null);
            assert!(scheduling["reason"].as_str().is_some());
            assert_eq!(memory_lock["supported"], json!(false));
            assert_eq!(memory_lock["vmlck_kb"], Value::Null);
        }
    }
}
