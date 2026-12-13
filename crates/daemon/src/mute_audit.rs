//! 静音状态审计（T47）：**每一次真的改了静音**都留一条可追溯记录——谁改的、改成什么、为什么。
//!
//! # 为什么需要（2026-12-13 现场，实测）
//!
//! 用户点网页「保存并重启」后没声音，之后在网页解除静音也像没反应；带外取证只能看到
//! `status` 每秒又变回 `mute=true`，翻 journal **无法确定是谁改的**（候选：rt-host 启动
//! fail-closed 静音、daemon 轮询的强制静音、mute_restore 看门狗、某次 plan/commit、校准…）。
//! 没有审计就只能猜，而猜是不允许的：本模块把“静音变化”变成一条带稳定 `source` 的记录。
//!
//! # 设计（与其它看门狗一致的三条纪律）
//!
//! 1. **只在真的变化时记**：调用方拿回执里的 `idempotent` 判断（引擎没变就不记），
//!    `poll_device` 每 500 ms 都会重新下发静的请求，不许把 journal 刷满。
//! 2. **source 是稳定机器码**，不是人读散文：`user:/api/mute`、`user:/api/volume`、
//!    `mute_restore`、`poll_device:requires_mute`、`poll_device:intent_priority`。
//!    用 `journalctl -u khaen-daemon | grep mute-audit` 就能定案。
//! 3. **两条出口**：一条 stdout 行（systemd 收进 journal）＋进程内环形缓冲
//!    （`GET /api/status.mute_audit` 最近 `MAX_EVENTS` 条）。测试用可注入 sink 收事件，
//!    不去断言 stderr/stdout 文本。
//!
//! # 违背信号（后续出现这些做法说明偏离原目的）
//!
//! - 把“没变化”的下发也逐条记（刷屏，等于没有审计）；
//! - 记“结果”却编一个来源（source 必须是真实调用点）；
//! - 用 `detail` 里的散文代替稳定 `source`（机器不可判）。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::{json, Value};

/// 进程内保留多少条最近事件（`/api/status.mute_audit`；状态对象不宜无界增长）。
pub const MAX_EVENTS: usize = 32;

/// 可注入的日志出口（测试用它收事件，不去抓 stdout）。
pub type MuteAuditSink = Arc<dyn Fn(&MuteAuditEvent) + Send + Sync>;

/// 一条静音审计记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuteAuditEvent {
    at: String,
    source: &'static str,
    target: Option<bool>,
    observed: Option<bool>,
    outcome: &'static str,
    detail: Option<String>,
}

impl MuteAuditEvent {
    /// 构造一条记录。`target` 是下发的目标值，`observed` 是回执/回读到的实际值
    /// （拿不到就是 `None`——不许拿目标值冒充回读）。
    pub fn new(
        source: &'static str,
        target: Option<bool>,
        observed: Option<bool>,
        outcome: &'static str,
        detail: Option<String>,
    ) -> Self {
        Self {
            at: crate::status::rfc3339_utc(SystemTime::now()),
            source,
            target,
            observed,
            outcome,
            detail,
        }
    }

    /// 触发时刻（RFC3339 UTC）。
    pub fn at(&self) -> &str {
        &self.at
    }

    /// 稳定来源码（真实调用点）。
    pub fn source(&self) -> &'static str {
        self.source
    }

    /// 目标值（下发的 `mute` 字段）。
    pub fn target(&self) -> Option<bool> {
        self.target
    }

    /// 回执/回读到的实际值（`None` = 没拿到，不编）。
    pub fn observed(&self) -> Option<bool> {
        self.observed
    }

    /// 结论码：`applied` / `idempotent` / `failed` / `blocked` / `latch_cleared`。
    pub fn outcome(&self) -> &'static str {
        self.outcome
    }

    /// 人读补充（失败原因、清锁存说明等）；没有就是 `None`。
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    /// 一行机器可判的文本（stdout/journal 用）。
    pub fn line(&self) -> String {
        fn value(input: Option<bool>) -> &'static str {
            match input {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            }
        }
        let mut line = format!(
            "mute-audit at={} source={} target={} observed={} outcome={}",
            self.at,
            self.source,
            value(self.target),
            value(self.observed),
            self.outcome
        );
        if let Some(detail) = &self.detail {
            line.push_str(&format!(" detail={detail:?}"));
        }
        line
    }

    /// `/api/status.mute_audit.events[]` 的条目。
    pub fn to_json(&self) -> Value {
        json!({
            "at": self.at,
            "source": self.source,
            "target": self.target,
            "observed": self.observed,
            "outcome": self.outcome,
            "detail": self.detail,
        })
    }
}

/// 静音审计（进程内环形缓冲 + 一条 stdout 行 + 可选注入 sink）。
pub struct MuteAudit {
    events: Mutex<VecDeque<MuteAuditEvent>>,
    total: AtomicU64,
    sink: Option<MuteAuditSink>,
    echo: bool,
}

impl std::fmt::Debug for MuteAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MuteAudit")
            .field("total", &self.total.load(Ordering::Relaxed))
            .field("sink", &self.sink.is_some())
            .field("echo", &self.echo)
            .finish()
    }
}

impl Default for MuteAudit {
    fn default() -> Self {
        Self::production()
    }
}

impl MuteAudit {
    /// 生产用：保留最近事件并打一行 stdout（systemd 收进 journal）。
    pub fn production() -> Self {
        Self {
            events: Mutex::new(VecDeque::with_capacity(MAX_EVENTS)),
            total: AtomicU64::new(0),
            sink: None,
            echo: true,
        }
    }

    /// 只保留进程内事件、不打 stdout（测试默认用它，避免污染测试输出）。
    pub fn silent() -> Self {
        Self {
            echo: false,
            ..Self::production()
        }
    }

    /// 注入日志出口（测试用：收事件断言“每个变化都有 source”，不去抓 stdout）。
    pub fn with_sink(sink: MuteAuditSink) -> Self {
        Self {
            sink: Some(sink),
            ..Self::silent()
        }
    }

    /// 记一条（环形缓冲 + stdout 行 + sink；`total` 是进程启动以来的总条数）。
    pub fn record(&self, event: MuteAuditEvent) {
        self.total.fetch_add(1, Ordering::Relaxed);
        if self.echo {
            println!("khaen-daemon {}", event.line());
        }
        if let Some(sink) = &self.sink {
            sink(&event);
        }
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if events.len() == MAX_EVENTS {
            events.pop_front();
        }
        events.push_back(event);
    }

    /// 最近的事件（旧 -> 新）。
    pub fn events(&self) -> Vec<MuteAuditEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// 进程启动以来一共记了多少条（环形缓冲只留最近 `MAX_EVENTS` 条）。
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// `/api/status.mute_audit`：最近事件 + 总数（空时不是错误，如实给空数组）。
    pub fn to_json(&self) -> Value {
        let events: Vec<Value> = self.events().iter().map(MuteAuditEvent::to_json).collect();
        json!({
            "total": self.total(),
            "limit": MAX_EVENTS,
            "events": events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_keeps_only_the_latest_events_but_counts_all_of_them() {
        let audit = MuteAudit::silent();
        for index in 0..(MAX_EVENTS + 3) {
            audit.record(MuteAuditEvent::new(
                "test:ring",
                Some(index % 2 == 0),
                Some(true),
                "applied",
                None,
            ));
        }
        assert_eq!(audit.total() as usize, MAX_EVENTS + 3);
        let events = audit.events();
        assert_eq!(events.len(), MAX_EVENTS, "the ring must stay bounded");
        // 留下的是最近的那些（旧的被挤掉）。
        assert!(audit.to_json()["events"].as_array().is_some_and(|list| {
            list.len() == MAX_EVENTS && list[0]["source"] == json!("test:ring")
        }));
    }

    #[test]
    fn the_injected_sink_sees_every_event_with_its_source() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let audit = MuteAudit::with_sink(Arc::new(move |event: &MuteAuditEvent| {
            captured
                .lock()
                .unwrap()
                .push(format!("{}:{}", event.source(), event.outcome()));
        }));
        audit.record(MuteAuditEvent::new(
            "poll_device:requires_mute",
            Some(true),
            Some(true),
            "applied",
            Some("the device supervisor latched a safety fault".into()),
        ));
        audit.record(MuteAuditEvent::new(
            "user:/api/mute",
            Some(false),
            Some(false),
            "applied",
            None,
        ));
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "poll_device:requires_mute:applied".to_string(),
                "user:/api/mute:applied".to_string()
            ]
        );
        assert_eq!(audit.total(), 2);
    }

    #[test]
    fn the_line_carries_the_stable_source_and_both_values() {
        let event = MuteAuditEvent::new(
            "mute_restore",
            Some(false),
            Some(true),
            "idempotent",
            Some("receipt confirmed".into()),
        );
        let line = event.line();
        assert!(line.starts_with("mute-audit at="), "{line}");
        assert!(line.contains("source=mute_restore"), "{line}");
        assert!(line.contains("target=false"), "{line}");
        assert!(line.contains("observed=true"), "{line}");
        assert!(line.contains("outcome=idempotent"), "{line}");
        assert!(line.contains("receipt confirmed"), "{line}");
        // 没拿到回读时写 null，不用目标值冒充回读（D-008）。
        let unknown = MuteAuditEvent::new("user:/api/mute", Some(false), None, "failed", None);
        assert!(
            unknown.line().contains("observed=null"),
            "{}",
            unknown.line()
        );
    }
}
