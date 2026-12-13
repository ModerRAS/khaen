//! D-030 音量回读收敛回归：`PUT /api/volume` 成功后 `GET` 必须**立刻**回读到新值。
//!
//! 缺陷（N150 真机 0.2.20，`deploy/verify-deploy.sh` 第 7 项实测）：`PUT {db:-12}` 回 200，紧接着的
//! `GET` 回读 0.0；再 `PUT {db:0}` 回读 -12.0 —— GET 永远慢一拍，页面刷新后滑块弹回旧值。
//!
//! 根因：rt-host 的 `status` 读的是**块线程发布的快照**（按 `KHAEN_STATS_EVERY_BLOCKS` 发布，
//! 默认 4000 块 ≈ 10.7 s @128/48k），而控制命令处理完的那次“立即发布”发生在块边界**生效之前**：
//! 快照里的 `master_volume_db` 还停在上一块，`master_volume_requested_db` 才是这次 op 已被受理的值。
//! daemon 侧 GET 本来就是现取控制通道（没有缓存），所以修复点是**回读收敛**：快照慢一拍时用
//! rt-host 自己报的已受理值（`db_source="acknowledged"`），并原样带出 `snapshot_db` 便于诊断。
//!
//! 为什么必须是新文件：既有 `tests/support/host_link_fake.rs::FakeTransport` 在下发后让 status
//! **立刻**报新值（等于快照零延迟），所以老测试一直是绿的——它模拟不了真机上的“慢一拍”。
//! 本文件的假控制通道严格照抄 rt-host 的发布时序（命令后立即发布一次——此时块边界还没生效；
//! 块跑完后只在周期到点时才发布），因此能在 Windows 上锁住真机缺陷，不碰真设备。

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use khaen_daemon::host_link::protocol::WireReply;
use khaen_daemon::host_link::{Transport, TransportError};

/// 假 rt-host 的运行时状态 + 发布快照（两个视角分开，正是真机缺陷的来源）。
#[derive(Debug)]
struct FakeRtHost {
    // 真值（块边界之后）：已生效的总音量、是否还有待生效值、块数。
    applied_db: f64,
    requested_db: f64,
    pending_db: Option<f64>,
    blocks: u64,
    applied_block: u64,
    // 发布快照：status 回的就是这一份（命令后立即发布，此时块边界还没生效）。
    published_applied_db: f64,
    published_requested_db: f64,
    published_applied_block: u64,
    // 静音开关（本文件不测切换，但 status 要如实带，不能编）。
    program_mute: bool,
    // 收到的请求（断言“没有再下发一次”用）。
    calls: Vec<Value>,
}

impl FakeRtHost {
    fn new() -> Self {
        Self {
            applied_db: 0.0,
            requested_db: 0.0,
            pending_db: None,
            blocks: 0,
            applied_block: 0,
            published_applied_db: 0.0,
            published_requested_db: 0.0,
            published_applied_block: 0,
            program_mute: false,
            calls: Vec::new(),
        }
    }

    /// 发布一份快照（rt-host：命令处理完立即发布；本方法只拷真值，不改真值）。
    fn publish(&mut self) {
        self.published_applied_db = self.applied_db;
        self.published_requested_db = self.requested_db;
        self.published_applied_block = self.applied_block;
    }

    /// 一个块跑完：待生效值在块边界生效，**不发布**快照。
    ///
    /// 为什么不能顺手发布：真机上块内的发布是 `maybe_publish`（每 `KHAEN_STATS_EVERY_BLOCKS`
    /// 块一次，默认 4000 ≈ 10.7 s），块边界生效与快照发布**是两件事**——把它们绑在一起就会
    /// 掩盖“快照慢一拍”这个缺陷本身。
    fn run_block(&mut self) {
        self.blocks = self.blocks.saturating_add(1);
        if let Some(db) = self.pending_db.take() {
            self.applied_db = db;
            self.applied_block = self.blocks;
        }
    }

    /// 周期发布到点（`KHAEN_STATS_EVERY_BLOCKS` 块一次）：快照跟上真值。
    fn publish_periodic(&mut self) {
        self.publish();
    }

    /// `master_volume` op：语义照抄 rt-host `OutputStage::request_master_volume`（块边界生效），
    /// 回执之后**立即发布**一次快照——此时 applied 仍旧值、requested 已是新值。
    fn request_master_volume(&mut self, db: f64) -> Value {
        let previous_db = self.applied_db;
        let effective = self.pending_db.unwrap_or(self.applied_db).max(-60.0);
        self.requested_db = db;
        let idempotent = (effective - db).abs() <= f64::from(f32::EPSILON);
        let applied_block = if idempotent {
            if self.pending_db.is_some() {
                self.blocks.saturating_add(1)
            } else {
                self.applied_block
            }
        } else {
            self.pending_db = Some(db);
            self.blocks.saturating_add(1)
        };
        let receipt = json!({
            "ok": true,
            "op": "master_volume",
            "previous_db": previous_db,
            "db": db,
            "applied_block": applied_block,
            "idempotent": idempotent,
            "limit_db": 0.0,
            "mute_floor_db": -60.0,
        });
        // 命令处理完的那次“立即发布”（真机：ControlBridge::poll_commands 之后 publish）。
        self.publish();
        receipt
    }

    /// status 响应：与 rt-host `ControlCore::status` 同形（只留本端点读的字段）。
    fn status_json(&self) -> Value {
        let gain = if self.published_applied_db <= -60.0 {
            0.0
        } else {
            10f64.powf(self.published_applied_db / 20.0)
        };
        json!({
            "ok": true,
            "protocol_version": 1,
            "runtime_state": "running",
            "graph_id": "cafebabe0011",
            "blocks": self.blocks,
            "mute": self.program_mute,
            "program_mute": self.program_mute,
            "silent": self.program_mute,
            // 发布快照里的值（真机上最多慢一个发布周期：默认 KHAEN_STATS_EVERY_BLOCKS=4000 块）。
            "master_volume_db": self.published_applied_db,
            "master_volume_requested_db": self.published_requested_db,
            "master_volume_gain": gain,
            "master_volume_applied_block": self.published_applied_block,
            "master_volume_silent": self.published_applied_db <= -60.0,
            "mode": "aes67",
            "format": { "sample_rate": 48000, "block_size": 128, "channels": 2 },
            "device_state": "present",
            "age_ms": 42,
            "stale": false,
            "reasons": {},
        })
    }
}

/// 严格按 rt-host 发布时序应答的假控制通道。
#[derive(Debug)]
struct PublishingTransport {
    rt_host: Mutex<FakeRtHost>,
}

impl PublishingTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            rt_host: Mutex::new(FakeRtHost::new()),
        })
    }

    /// 让假引擎跑一个块（待生效值在块边界生效；快照不动，真机就是这样）。
    fn run_block(&self) {
        self.rt_host.lock().expect("fake rt-host").run_block();
    }

    /// 发布周期到点（KHAEN_STATS_EVERY_BLOCKS 块一次）：快照跟上真值。
    fn publish_periodic(&self) {
        self.rt_host
            .lock()
            .expect("fake rt-host")
            .publish_periodic();
    }

    /// 某个 op 被调用了几次（断言看门狗没有重复下发用）。
    fn op_count(&self, op: &str) -> usize {
        self.rt_host
            .lock()
            .expect("fake rt-host")
            .calls
            .iter()
            .filter(|call| call.get("op").and_then(Value::as_str) == Some(op))
            .count()
    }
}

impl Transport for PublishingTransport {
    fn exchange(&self, request: &Value, _timeout: Duration) -> Result<WireReply, TransportError> {
        let mut host = self.rt_host.lock().expect("fake rt-host");
        host.calls.push(request.clone());
        match request.get("op").and_then(Value::as_str) {
            Some("status") => Ok(WireReply::Success(host.status_json())),
            Some("master_volume") => {
                let Some(db) = request.get("db").and_then(Value::as_f64) else {
                    return Ok(failure("bad_request", "missing field: db"));
                };
                Ok(WireReply::Success(host.request_master_volume(db)))
            }
            other => Ok(failure(
                "unknown_op",
                &format!("the publishing fake has no canned reply for {other:?}"),
            )),
        }
    }
}

fn failure(code: &str, message: &str) -> WireReply {
    WireReply::Failure {
        code: code.to_string(),
        message: message.to_string(),
        body: json!({ "ok": false, "error": code, "message": message }),
    }
}

/// 建一份 model.json（持久化路径的前置条件：daemon 不为了一个音量值凭空造模型文件）。
fn seed_model(server: &support::TestServer) {
    server
        .state
        .model()
        .save(khaen_daemon::model::Model::empty(2))
        .expect("seed model.json");
}

#[tokio::test]
async fn put_volume_reads_back_the_new_value_immediately_when_the_published_snapshot_lags() {
    let transport = PublishingTransport::new();
    let server =
        support::spawn_with_link(support::injected_link(Arc::clone(&transport)), None).await;
    seed_model(&server);

    // 起点：引擎 0 dB，发布快照也是 0 dB（已跟上）。
    let before = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(before["db"], json!(0.0), "{before}");
    assert_eq!(before["db_source"], json!("snapshot"), "{before}");

    // 门禁第 7 项第一笔：PUT -12 → 紧接着 GET。块还没跑，发布快照仍停在 0 dB，
    // 但 GET 必须回读 -12（老实现回 0.0，页面把滑块弹回去）。
    let put = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-12}"#).await;
    assert_eq!(put.status, 200, "{}", put.body_text());
    let put_body = put.json();
    assert_eq!(put_body["db"], json!(-12.0), "{put_body}");
    assert_eq!(put_body["db_source"], json!("acknowledged"), "{put_body}");
    assert_eq!(put_body["snapshot_db"], json!(0.0), "{put_body}");
    assert_eq!(put_body["receipt"]["db"], json!(-12.0), "{put_body}");

    // 真机上 PUT 与随后的 GET 之间早就跑过若干块（5.3 ms 级），值已在块边界生效；但快照只在
    // 周期到点或命令后发布，所以下面这次 GET 读到的发布快照仍停在 0 dB —— 正是门禁实测的那一笔。
    transport.run_block();

    let read_back = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(
        read_back["db"],
        json!(-12.0),
        "PUT 之后 GET 必须立刻是 -12（真机缺陷：回读 0.0）：{read_back}"
    );
    assert_eq!(read_back["db_source"], json!("acknowledged"), "{read_back}");
    assert_eq!(
        read_back["snapshot_db"],
        json!(0.0),
        "发布快照本身还在上一笔（真机 10 s 级周期）——要原样带出、不冒充当前值：{read_back}"
    );
    assert_eq!(read_back["available"], json!(true), "{read_back}");
    assert_eq!(read_back["persisted_db"], json!(-12.0), "{read_back}");

    // 第二笔（还原）：PUT 0 → 立刻 GET 必须是 0（老实现会回读上一笔的 -12.0）。
    let put = support::request_json(&server, "PUT", "/api/volume", r#"{"db":0}"#).await;
    assert_eq!(put.status, 200, "{}", put.body_text());
    let put_body = put.json();
    assert_eq!(put_body["db"], json!(0.0), "{put_body}");
    assert_eq!(put_body["db_source"], json!("acknowledged"), "{put_body}");
    assert_eq!(put_body["snapshot_db"], json!(-12.0), "{put_body}");

    let read_back = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(
        read_back["db"],
        json!(0.0),
        "还原后 GET 也必须立刻是新值（真机缺陷：回读 -12.0）：{read_back}"
    );
    assert_eq!(read_back["snapshot_db"], json!(-12.0), "{read_back}");

    // 块跑完 + 发布周期到点：快照跟上，回读来源回到 snapshot（不再标 acknowledged）。
    transport.run_block();
    transport.publish_periodic();
    let converged = support::request(&server, "GET", "/api/volume").await.json();
    assert_eq!(converged["db"], json!(0.0), "{converged}");
    assert_eq!(converged["db_source"], json!("snapshot"), "{converged}");
    assert_eq!(converged["snapshot_db"], json!(0.0), "{converged}");
}

#[tokio::test]
async fn the_restore_watchdog_does_not_re_push_a_value_the_engine_already_accepted() {
    let transport = PublishingTransport::new();
    let server =
        support::spawn_with_link(support::injected_link(Arc::clone(&transport)), None).await;
    seed_model(&server);

    let put = support::request_json(&server, "PUT", "/api/volume", r#"{"db":-12}"#).await;
    assert_eq!(put.status, 200, "{}", put.body_text());
    assert_eq!(put.json()["persisted"], json!(true));
    // 值已在块边界生效（真机块 5.3 ms 级），但发布快照还停在 0 dB。
    transport.run_block();
    let pushes = transport.op_count("master_volume");

    // 发布快照还停在 0 dB（块没跑），但引擎已受理 -12：看门狗不能把“快照旧值”当成“值不对”再推一次。
    assert_eq!(
        khaen_daemon::volume::restore_once(&server.state),
        None,
        "the watchdog must see the accepted value, not the lagging snapshot"
    );
    assert_eq!(
        transport.op_count("master_volume"),
        pushes,
        "the watchdog must not push a second master_volume op"
    );
}

#[tokio::test]
async fn get_volume_reports_null_and_the_real_reason_when_the_control_channel_is_down() {
    let server = support::spawn_with_link(
        support::injected_link(Arc::new(support::host_link_fake::DownTransport)),
        None,
    )
    .await;

    let response = support::request(&server, "GET", "/api/volume").await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(body["db"], Value::Null, "{body}");
    assert_eq!(body["db_source"], Value::Null, "{body}");
    assert_eq!(body["snapshot_db"], Value::Null, "{body}");
    assert_eq!(body["muted"], Value::Null, "{body}");
    assert_eq!(body["applied_block"], Value::Null, "{body}");
    assert_eq!(body["available"], json!(false), "{body}");
    let reason = body["reason"].as_str().expect("reason");
    assert!(
        reason.contains("unavailable"),
        "the reason must name the unavailable control channel: {reason}"
    );
}
