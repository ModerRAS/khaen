//! AES67 自适应缓冲的“每一条调整” → daemon journal（T49）。
//!
//! 背景：rt-host 每 ~10.7 s 才落一次 rt-host-status.json，里面 input_buffers[] 的 adjustments[]
//! 只剩每路最近 ≤16 条调整（旧 → 新）。这些记录以前只有 WebUI 读得到：页面被迫把整段历史塞进
//! 前端，journal 里一条都没有，出了问题只能翻页面。
//!
//! 做法：daemon 侧起一个只读轮询线程（[ensure_watcher]，由 status::aggregate 第一次被调用时
//! 启动），每 [POLL_INTERVAL] 读一次状态文件，把**新增**的调整逐条 println! 进 journal
//! （systemd 收 stdout，与 daemon 其它 journal 行同一个出口）。
//!
//! 三条纪律（本模块存在的理由）：
//! - **只打新增**：第一次见到某一路只记基线（daemon 重启后不补打历史）；adjustments_count
//!   变小 = rt-host 重启/计数归零，重记基线且不打印；
//! - **不编**：adjustments_count 拿不到就跳过这一路；deficit_frames 缺失写 unknown；
//!   采样率拿不到就写 unknown（不假定 48 kHz）；丢掉的记录只报个数、不猜内容；
//! - **一行一条、字段值里没有空格**：journalctl -u khaen-daemon | grep khaen-aes67-adapt 直接可用。
//!
//! 日志行格式（字段顺序/拼写是契约，测试逐字锁住）：
//!
//!   khaen-aes67-adapt: stream=<stream_id> channel=<n|unknown> reason=<startup|raise|lower|unknown>
//!     from=<frames>frames/<ms>ms to=<frames>frames/<ms>ms decision_gap=<frames|unknown>
//!
//! 丢记录时额外一行：
//!
//!   khaen-aes67-adapt: stream=<stream_id> channel=unknown reason=unknown from=unknown to=unknown
//!     decision_gap=unknown records_dropped=<n>

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde_json::Value;

/// journal 行前缀（journalctl -u khaen-daemon | grep khaen-aes67-adapt 的锚点，不要改）。
const LINE_PREFIX: &str = "khaen-aes67-adapt:";

/// 轮询周期：状态文件按 KHAEN_STATS_EVERY_BLOCKS（默认 4000 块 ≈ 10.7 s @48k/128）落盘，
/// 1 s 一次读只是“尽快发现新写入”；多读不会重复打印（[observe] 的基线规则保证）。
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// daemon 进程内只允许一个轮询线程（/api/status 与 SSE 都会调 [ensure_watcher]）。
static START: OnceLock<()> = OnceLock::new();

/// 每路流上一次看到的 adjustments_count（stream_id → count）。
///
/// Mutex::new 与 BTreeMap::new 都是 const 构造函数（本仓 MSRV 1.87），静态初始化因此不需要
/// LazyLock、也就没有“首次访问”的竞态；锁只在这一个轮询线程里拿，不碰 RT 路径。
static SEEN: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// 确保 daemon 侧的调整日志轮询线程已经起来（幂等）。
///
/// 为什么由 status::aggregate 触发：那个函数第一次被调用（/api/status 或 SSE 拉流）就说明 daemon
/// 已经能服务了；线程只起一次，之后与有没有客户端连着无关。起线程失败/路径此刻不存在都不 panic：
/// 少了这一路 journal 行，daemon 照常服务。
pub(crate) fn ensure_watcher(status_file: PathBuf) {
    // 只有拿到“第一次”的调用者才起线程；之后每帧聚合的调用在这里直接返回（不刷屏、不重复起线程）。
    if START.set(()).is_err() {
        return;
    }
    // 路径现在可能还不存在（rt-host 还没写过状态文件）：线程每轮重新读，不缓存“不存在”这个结论。
    let spawned = std::thread::Builder::new()
        .name("khaen-aes67-adapt-log".to_string())
        .spawn(move || loop {
            std::thread::sleep(POLL_INTERVAL);
            tick(&status_file, SystemTime::now());
        });
    if let Err(error) = spawned {
        eprintln!("{LINE_PREFIX} watcher thread could not be started: {error}");
    }
}

/// 一轮轮询：读状态文件 → 算出“新增调整”的日志行 → 逐行打印。
///
/// 窗口必须是 [crate::aes67::INPUT_BUFFERS_STALE_MS]（30 s），不是 status 模块的 2 s：状态文件
/// 10.7 s 才写一次，用 2 s 会把正常文件一直判成过期。只有 [crate::status::RtFile::Fresh] 才处理；
/// 其余情况（缺失/损坏/过期/schema 不认识）一律静默——这里不是报错误的地方，也不许编记录。
fn tick(path: &Path, now: SystemTime) {
    let crate::status::RtFile::Fresh { document, .. } =
        crate::status::read_rt_status_with_window(path, now, crate::aes67::INPUT_BUFFERS_STALE_MS)
    else {
        return;
    };
    // Fresh 的 document 是 Map<String, Value>：这里只借用/移入一次，不写回、不落盘。
    let document = Value::Object(document);
    let mut seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for line in observe(&document, &mut seen) {
        println!("{line}");
    }
}

/// 纯函数：比对“这一轮状态文件”与上一次的计数，返回要打印的日志行（每行一条调整）。
///
/// 规则（全部在函数里，不读时钟、不读全局状态，便于单测）：
/// - 遍历 document["input_buffers"]；adjustments_count 缺失/非数值的那一路**跳过**
///   （判断不了新增，不编），也不留基线；
/// - 第一次见到某一路：只记基线，不打印（daemon 重启后不补打历史）；
/// - 计数不变：什么都不打印；
/// - 计数变小：rt-host 重启/计数归零，重记基线且不打印（下一次真实新增照常打）；
/// - 计数变大：新记录 = adjustments[] 的**最后** min(delta, 可读条数) 条（rt-host 契约是旧 → 新，
///   新记录在尾部），逐条一行；不足 delta 时先按可读的打，再额外打一行 records_dropped=<n>
///   说明丢了几个（不猜丢掉的内容）。
fn observe(document: &Value, seen: &mut BTreeMap<String, u64>) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(streams) = document.get("input_buffers").and_then(Value::as_array) else {
        return lines;
    };
    for stream in streams {
        observe_stream(stream, seen, &mut lines);
    }
    lines
}

/// 单路流的新增判定（[observe] 的每路主体；拆出来只为让上面那个循环读起来是一件事）。
fn observe_stream(stream: &Value, seen: &mut BTreeMap<String, u64>, lines: &mut Vec<String>) {
    // 没有计数 = 判断不了“新增”，跳过这一路（不编、也不留基线）。
    let Some(count) = stream.get("adjustments_count").and_then(Value::as_u64) else {
        return;
    };
    // 状态文件按契约给 stream_id（字符串）；缺了就写 unknown，行仍然可 grep、可计数。
    let stream_id = stream
        .get("stream_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let Some(previous) = seen.get(&stream_id).copied() else {
        // 第一次见到（daemon 重启后的基线）：只记基线，不补打历史。
        seen.insert(stream_id, count);
        return;
    };
    if count <= previous {
        if count < previous {
            // rt-host 重启/计数归零：基线跟着归零，这一轮不打印（归零不是一次调整）。
            seen.insert(stream_id, count);
        }
        return;
    }
    seen.insert(stream_id.clone(), count);

    let delta = count - previous;
    // 采样率：rt-host 的 target_ms = latency_frames * 1000 / plan_rate，两个真值都在时反解是精确的
    //（与 webui 的 streamSampleRate 同思路）；拿不到就 None，行里写 unknown，不假定 48 kHz。
    let sample_rate_hz = sample_rate(stream);
    let records = stream.get("adjustments").and_then(Value::as_array);
    let available = records.map_or(0, Vec::len);
    let take = usize::try_from(delta).map_or(available, |delta| delta.min(available));
    if let Some(records) = records {
        // 旧 → 新：新增的那些在尾部；available - take 正好是“这次不用打”的前缀长度。
        for record in records.iter().skip(available - take) {
            lines.push(line_for_adjustment(&stream_id, record, sample_rate_hz));
        }
    }
    // delta 比可读记录多：先按可读的打了，这里如实报丢了几个（不编内容）。
    let dropped = delta.saturating_sub(u64::try_from(take).unwrap_or(delta));
    if dropped > 0 {
        lines.push(format!(
            "{LINE_PREFIX} stream={stream_id} channel=unknown reason=unknown from=unknown to=unknown decision_gap=unknown records_dropped={dropped}"
        ));
    }
}

/// 从这一路自己的 target_ms / latency_frames 反解采样率（Hz，取整）。
///
/// 两个真值同时存在时这个比值是精确的；任一侧缺失/非正就返回 None（不假定 48000）。
fn sample_rate(stream: &Value) -> Option<f64> {
    let frames = stream.get("latency_frames").and_then(Value::as_u64)?;
    let ms = stream.get("target_ms").and_then(Value::as_f64)?;
    if frames == 0 || !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    let rate = (frames as f64 * 1000.0 / ms).round();
    (rate > 0.0).then_some(rate)
}

/// 一条调整 → 一行 journal（字段顺序/拼写是契约）。
fn line_for_adjustment(stream_id: &str, record: &Value, sample_rate_hz: Option<f64>) -> String {
    let reason = record
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| matches!(*reason, "startup" | "raise" | "lower"))
        .unwrap_or("unknown");
    // 状态文件的 adjustments[] 没有声道号（rt-host 只写帧数/方向/依据），有就照用、没有就如实
    // unknown——不拿流序号或 0 冒充。
    let channel = record
        .get("channel")
        .and_then(Value::as_u64)
        .map_or_else(|| "unknown".to_string(), |channel| channel.to_string());
    let from_frames = record.get("before_frames").and_then(Value::as_u64);
    let to_frames = record.get("after_frames").and_then(Value::as_u64);
    let decision_gap = record
        .get("deficit_frames")
        .and_then(Value::as_u64)
        .map_or_else(|| "unknown".to_string(), |deficit| deficit.to_string());
    let from = frames_with_ms(from_frames, sample_rate_hz);
    let to = frames_with_ms(to_frames, sample_rate_hz);
    format!(
        "{LINE_PREFIX} stream={stream_id} channel={channel} reason={reason} from={from} to={to} decision_gap={decision_gap}"
    )
}

/// frames 帧对应的 <frames>frames/<ms>ms 文本；帧数在、速率不在时写 <frames>frames/unknown
/// （帧数本身是真值，不丢）；帧数也没有才写 unknown。
fn frames_with_ms(frames: Option<u64>, sample_rate_hz: Option<f64>) -> String {
    let Some(frames) = frames else {
        return "unknown".to_string();
    };
    match sample_rate_hz {
        Some(rate) => {
            let ms = frames as f64 * 1000.0 / rate;
            format!("{frames}frames/{ms:.2}ms")
        }
        None => format!("{frames}frames/unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    /// 一路 adaptive 流（48 kHz 的真实形状：480 帧 = 10 ms，所以 target_ms/latency_frames 反解出 48 kHz）。
    fn stream_json(count: u64, adjustments: Value) -> Value {
        json!({
            "stream_id": "239.69.16.150:5004",
            "mode": "adaptive",
            "target_ms": 10.0,
            "latency_frames": 480,
            "adjustments_count": count,
            "adjustments": adjustments,
        })
    }

    /// 一份状态文件（只保留本模块关心的部分；schema 与生产同源，不影响纯函数）。
    fn document(streams: Value) -> Value {
        json!({ "schema": "khaen-rt-status/v1", "input_buffers": streams })
    }

    /// 一条调整记录（字段名/类型取自 rt-host 的 write_status_file）。
    fn adjustment(before: u64, after: u64, reason: &str, deficit: Value) -> Value {
        json!({
            "before_frames": before,
            "after_frames": after,
            "reason": reason,
            "cause": "underrun_raise",
            "deficit_frames": deficit,
            "floor_frames": after,
            "at_ns": 1_000,
        })
    }

    /// 临时目录（Drop 不清理：测试进程结束由系统回收，路径唯一不冲突）。
    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "khaen-aes67-adapt-{}-{tag}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// 1) 基线不打、计数不变不打、+1 只打新增那一条，整行字符串完全匹配（含 48 kHz 的 ms 换算）。
    #[test]
    fn baseline_and_unchanged_count_are_silent_then_one_line_per_new_adjustment() {
        let mut seen = BTreeMap::new();
        let first = adjustment(192, 480, "raise", json!(512));
        // 第一次见到这一路：只记基线，不补打历史。
        assert!(
            observe(
                &document(json!([stream_json(1, json!([first]))])),
                &mut seen
            )
            .is_empty(),
            "第一次见到不能打印历史"
        );
        // 计数没变：1 s 轮询再读 10 次也不打印。
        assert!(
            observe(
                &document(json!([stream_json(1, json!([first]))])),
                &mut seen
            )
            .is_empty(),
            "计数不变不能打印"
        );
        // +1：只打新增的那一条（192 帧 = 4.00 ms、640 帧 = 13.33 ms @48 kHz）。
        let second = adjustment(480, 640, "lower", json!(128));
        let lines = observe(
            &document(json!([stream_json(2, json!([first, second]))])),
            &mut seen,
        );
        assert_eq!(lines.len(), 1, "只打新增一条: {lines:?}");
        assert_eq!(
            lines[0],
            "khaen-aes67-adapt: stream=239.69.16.150:5004 channel=unknown reason=lower from=480frames/10.00ms to=640frames/13.33ms decision_gap=128"
        );
    }

    /// 2) 计数 +3 但只有 2 条可读记录：2 行（旧 → 新）+ 1 行 records_dropped=1。
    #[test]
    fn more_new_adjustments_than_readable_records_prints_one_dropped_line() {
        let mut seen = BTreeMap::new();
        assert!(
            observe(&document(json!([stream_json(0, json!([]))])), &mut seen).is_empty(),
            "基线不能打印"
        );
        let a = adjustment(480, 512, "raise", json!(64));
        let b = adjustment(512, 640, "raise", json!(256));
        let lines = observe(&document(json!([stream_json(3, json!([a, b]))])), &mut seen);
        assert_eq!(lines.len(), 3, "2 条记录 + 1 行丢记录说明: {lines:?}");
        // 记录是旧 → 新：新增的那些在尾部，打印顺序与之一致。
        assert!(
            lines[0].contains("from=480frames/10.00ms to=512frames/10.67ms"),
            "先打较早的一条: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("from=512frames/10.67ms to=640frames/13.33ms"),
            "再打较新的一条: {}",
            lines[1]
        );
        // 丢的那条不猜内容，只报丢了几个。
        assert_eq!(
            lines[2],
            "khaen-aes67-adapt: stream=239.69.16.150:5004 channel=unknown reason=unknown from=unknown to=unknown decision_gap=unknown records_dropped=1"
        );
    }

    /// 3) 计数变小（rt-host 重启）：0 行；此后的 +1 能正常打 1 行。
    #[test]
    fn counter_going_backwards_is_a_restart_and_rebaselines_silently() {
        let mut seen = BTreeMap::new();
        let first = adjustment(192, 480, "raise", json!(512));
        assert!(
            observe(
                &document(json!([stream_json(5, json!([first]))])),
                &mut seen
            )
            .is_empty(),
            "基线不能打印"
        );
        // 计数 5 → 0：只重记基线，不打印（归零不是一次调整）。
        assert!(
            observe(&document(json!([stream_json(0, json!([]))])), &mut seen).is_empty(),
            "计数归零不能打印"
        );
        // 归零后的第一次真实新增照常打一行。
        let next = adjustment(192, 480, "raise", json!(512));
        let lines = observe(&document(json!([stream_json(1, json!([next]))])), &mut seen);
        assert_eq!(lines.len(), 1, "归零后的新增必须照常打: {lines:?}");
        assert!(
            lines[0].contains("reason=raise from=192frames/4.00ms to=480frames/10.00ms"),
            "{}",
            lines[0]
        );
    }

    /// 4) input_buffers 缺失/不是数组、adjustments_count 缺失/非数值：0 行、不 panic、不留基线。
    #[test]
    fn missing_or_misshaped_sections_produce_no_lines_and_no_panic() {
        let mut seen = BTreeMap::new();
        for document in [
            json!({ "schema": "khaen-rt-status/v1" }),
            json!({ "schema": "khaen-rt-status/v1", "input_buffers": null }),
            json!({ "schema": "khaen-rt-status/v1", "input_buffers": { "stream_id": "x:5004" } }),
            json!({ "schema": "khaen-rt-status/v1", "input_buffers": [] }),
        ] {
            assert!(observe(&document, &mut seen).is_empty(), "{document}");
        }
        let record = adjustment(192, 480, "raise", json!(512));
        for stream in [
            json!({ "stream_id": "239.69.16.150:5004", "adjustments": [record] }),
            json!({ "stream_id": "239.69.16.150:5004", "adjustments_count": "3" }),
            json!({ "stream_id": "239.69.16.150:5004", "adjustments_count": null }),
            json!(42),
        ] {
            assert!(
                observe(&document(json!([stream])), &mut seen).is_empty(),
                "{stream}"
            );
        }
        assert!(seen.is_empty(), "跳过的一路不能留下基线: {seen:?}");
    }

    /// 5) deficit_frames 缺失、采样率也反解不出来：都写 unknown，不猜。
    #[test]
    fn missing_deficit_and_missing_sample_rate_are_unknown_not_guessed() {
        let mut seen = BTreeMap::new();
        // 这一路没有 latency_frames/target_ms（反解不出速率），记录也缺 deficit_frames。
        let stream = |count: u64, adjustments: Value| {
            json!({
                "stream_id": "239.69.16.151:5004",
                "mode": "adaptive",
                "adjustments_count": count,
                "adjustments": adjustments,
            })
        };
        let first = json!({ "before_frames": 480, "after_frames": 192, "reason": "lower" });
        assert!(
            observe(&document(json!([stream(1, json!([first]))])), &mut seen).is_empty(),
            "基线不能打印"
        );
        let second = json!({ "before_frames": 480, "after_frames": 192, "reason": "lower" });
        let lines = observe(
            &document(json!([stream(2, json!([first, second]))])),
            &mut seen,
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(
            lines[0],
            "khaen-aes67-adapt: stream=239.69.16.151:5004 channel=unknown reason=lower from=480frames/unknown to=192frames/unknown decision_gap=unknown"
        );
    }

    /// 6) adjustments 是 null 但计数变大：只打一行 records_dropped=<delta>（不编逐条内容）。
    #[test]
    fn null_adjustments_with_new_count_only_reports_the_dropped_records() {
        let mut seen = BTreeMap::new();
        assert!(
            observe(&document(json!([stream_json(2, Value::Null)])), &mut seen).is_empty(),
            "基线不能打印"
        );
        let lines = observe(&document(json!([stream_json(4, Value::Null)])), &mut seen);
        assert_eq!(lines.len(), 1, "null 记录只能报个数: {lines:?}");
        assert_eq!(
            lines[0],
            "khaen-aes67-adapt: stream=239.69.16.150:5004 channel=unknown reason=unknown from=unknown to=unknown decision_gap=unknown records_dropped=2"
        );
    }

    /// 7) stream_id 缺失、reason 不在契约里：写 unknown（行仍可 grep/计数），不猜。
    #[test]
    fn missing_stream_id_and_unexpected_reason_fall_back_to_unknown() {
        let mut seen = BTreeMap::new();
        let stream = |count: u64| {
            json!({
                "adjustments_count": count,
                "latency_frames": 192,
                "target_ms": 4.0,
                "adjustments": [
                    {
                        "before_frames": 128,
                        "after_frames": 192,
                        "reason": "surprise",
                        "deficit_frames": 64,
                    }
                ],
            })
        };
        assert!(
            observe(&document(json!([stream(0)])), &mut seen).is_empty(),
            "基线不能打印"
        );
        let lines = observe(&document(json!([stream(1)])), &mut seen);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(
            lines[0],
            "khaen-aes67-adapt: stream=unknown channel=unknown reason=unknown from=128frames/2.67ms to=192frames/4.00ms decision_gap=64"
        );
    }

    /// 8) tick：文件不存在 / 已过期 / 新鲜但没有任何新增，都不 panic、都不打印。
    #[test]
    fn tick_ignores_missing_stale_and_unchanged_status_files() {
        let dir = temp_dir("tick");
        let path = dir.join("rt-host-status.json");
        let now = SystemTime::now();
        // 文件不存在（rt-host 还没启动过）：静默。
        tick(&path, now);
        std::fs::write(
            &path,
            r#"{"schema":"khaen-rt-status/v1","input_buffers":[]}"#,
        )
        .expect("write status file");
        // 过期（超过 INPUT_BUFFERS_STALE_MS 窗口）：同样静默（用 30 s 窗口而不是 status 的 2 s）。
        tick(
            &path,
            now + Duration::from_millis(crate::aes67::INPUT_BUFFERS_STALE_MS + 1_000),
        );
        // 新鲜、但没有流：读到文件也不打印（只有基线，没有新增）。
        tick(&path, SystemTime::now());
        // 新鲜且有一路流：第一次只记基线，仍不打印。
        std::fs::write(
            &path,
            r#"{"schema":"khaen-rt-status/v1","input_buffers":[{"stream_id":"239.69.16.9:5004","latency_frames":480,"target_ms":10.0,"adjustments_count":1,"adjustments":[]}]}"#,
        )
        .expect("write status file");
        tick(&path, SystemTime::now());
    }
}
