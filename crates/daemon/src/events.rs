//! GET /api/events：服务端推送（SSE）。
//!
//! 每秒推一帧 status 事件，内容是 /api/status 的同一份聚合结果（status::aggregate），
//! 所以不新增数据源、不编数值：推送失败就是该帧里的降级字段。
//!
//! 为什么用 SSE 而不是轮询：界面计数器（xruns/underruns/blocks/fill）要每秒变，
//! 轮询会让每个打开的页面每秒各发一次请求；SSE 一条连接推给所有人，关闭页面即断开。
//!
//! 认证：走既有 cookie（EventSource 会自动带同源 cookie）。GET 不改状态，不需要 CSRF 头。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::Stream;

use crate::{status, DaemonState};

/// 推送间隔：1 秒（足够跟上块计数器，也不至于在 N150 上浪费带宽）。
pub(crate) const PUSH_INTERVAL: Duration = Duration::from_secs(1);

/// GET /api/events：无限事件流，客户端断开即结束。
pub(crate) async fn events(
    State(state): State<Arc<DaemonState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = futures_util::stream::unfold(state, |state| async move {
        tokio::time::sleep(PUSH_INTERVAL).await;
        let worker = Arc::clone(&state);
        // 与 /api/status 完全相同的聚合路径：socket status 可能阻塞，放 blocking 池。
        let body =
            tokio::task::spawn_blocking(move || status::aggregate(&worker, SystemTime::now()))
                .await
                .unwrap_or_else(|_| {
                    serde_json::json!({
                        "schema": "khaen-status/v1",
                        "error": {
                            "code": "internal_error",
                            "message": "status aggregation task failed"
                        }
                    })
                });
        let event = Event::default().event("status").data(body.to_string());
        Some((Ok(event), state))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}
