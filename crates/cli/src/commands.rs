//! 产品命令的实现：`status` / `volume` / 未实现占位（`doctor` 在 [`crate::doctor`]）。
//!
//! 纪律：能直连就直连（rt-host 控制 socket、daemon `/healthz`）；拿不到就如实报
//! 「不可用 + 原因」，返回非 0，**不打印编造的成功**。

use std::time::Duration;

use serde_json::{json, Value};

use crate::args::{ProductCommand, VolumeCommand};
use crate::http;
use crate::rt;
use crate::{EXIT_FAILURE, EXIT_NOT_IMPLEMENTED, EXIT_OK, EXIT_USAGE};

/// 软件总音量允许范围（与 rt-host `master_volume` op 的 `[MASTER_VOLUME_MIN_DB, MASTER_VOLUME_MAX_DB]` 一致）。
pub const MASTER_VOLUME_MIN_DB: f64 = -60.0;
/// 软件总音量上限（0 dB = 不衰减）。
pub const MASTER_VOLUME_MAX_DB: f64 = 0.0;
/// daemon 基地址环境变量（daemon 默认只绑 `127.0.0.1:8730`）。
pub const DAEMON_URL_ENV: &str = "KHAEN_DAEMON_URL";
/// daemon 默认基地址。
pub const DEFAULT_DAEMON_URL: &str = "http://127.0.0.1:8730";
/// 探活超时（毫秒）：本机 socket，2 s 足够；超时如实报不可达，不静默重试。
pub const HEALTHZ_TIMEOUT_MS: u64 = 2_000;

/// daemon 基地址（环境变量优先）。
pub fn daemon_url() -> String {
    match std::env::var(DAEMON_URL_ENV) {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => DEFAULT_DAEMON_URL.to_string(),
    }
}

/// 读 daemon `/healthz`（匿名只读；daemon 只要活着就一定应答）。
pub fn healthz() -> Result<Value, String> {
    http::get_json(
        &daemon_url(),
        "/healthz",
        Duration::from_millis(HEALTHZ_TIMEOUT_MS),
    )
    .map_err(|error| error.to_string())
}

/// `khaen status [--json]`。
///
/// 主数据源是 rt-host 控制 socket 的 `status` op（数据面的真实状态）；daemon `/healthz`
/// 只用来回答「控制面进程还活着吗」。退出码只看主数据源：拿不到 rt-host 状态就是失败
/// （`volume` / `doctor` 同理，不假装成功）。
pub fn status(json: bool) -> i32 {
    let socket = rt::socket_path();
    let rt_reply = rt::call(&rt::status_request());
    let daemon = healthz();

    if json {
        let document = json!({
            "rt_host_socket": socket.display().to_string(),
            "rt_host": match &rt_reply {
                Ok(reply) => reply.clone(),
                Err(error) => json!({ "ok": false, "reason": error.to_string() }),
            },
            "daemon_url": daemon_url(),
            "daemon": match &daemon {
                Ok(reply) => reply.clone(),
                Err(reason) => json!({ "ok": false, "reason": reason }),
            },
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&document).unwrap_or_else(|_| document.to_string())
        );
    } else {
        match &rt_reply {
            Ok(reply) => print_status(reply),
            Err(error) => eprintln!("rt-host 控制通道不可用（{}）：{error}", socket.display()),
        }
        match &daemon {
            Ok(reply) => println!(
                "daemon    ok version={} uptime_s={}（{}）",
                text(reply, "version"),
                number(reply, "uptime_s"),
                daemon_url()
            ),
            Err(reason) => eprintln!("daemon 探活失败（{}）：{reason}", daemon_url()),
        }
        if rt_reply.is_err() {
            eprintln!("提示：`khaen doctor` 会逐项说明哪里不通。");
        }
    }

    if rt_reply.is_ok() {
        EXIT_OK
    } else {
        EXIT_FAILURE
    }
}

fn print_status(reply: &Value) {
    println!("rt-host");
    println!(
        "  运行      runtime_state={} mode={} safe_mode={} stale={}",
        text(reply, "runtime_state"),
        text(reply, "mode"),
        text(reply, "safe_mode"),
        text(reply, "stale")
    );
    println!(
        "  方案      graph_id={} actual_version={} plan_rate={}",
        text(reply, "graph_id"),
        text(reply, "actual_version"),
        text(reply, "plan_rate")
    );
    println!(
        "  计数      blocks={} xruns={} underruns={} faults={}",
        number(reply, "blocks"),
        number(reply, "xruns"),
        number(reply, "underruns"),
        number(reply, "faults")
    );
    println!(
        "  静音      mute={} silent={} program_mute={}",
        text(reply, "mute"),
        text(reply, "silent"),
        text(reply, "program_mute")
    );
    println!(
        "  软件音量  master_volume_db={} requested={} gain={}",
        db_text(reply, "master_volume_db"),
        db_text(reply, "master_volume_requested_db"),
        number(reply, "master_volume_gain")
    );
    println!(
        "  设备      state={} plan_rate={} device_rate={} wired={}",
        nested_text(reply, "device", "state"),
        nested_text(reply, "device", "plan_rate"),
        nested_text(reply, "device", "device_rate"),
        text(reply, "device_state")
    );
    println!(
        "  快照      age_ms={} snapshot_interval_ms={}",
        number(reply, "age_ms"),
        number(reply, "snapshot_interval_ms")
    );
}

/// `khaen volume …`。
pub fn volume(command: &VolumeCommand) -> i32 {
    match command {
        VolumeCommand::Show { json } => match rt::call(&rt::status_request()) {
            Ok(reply) => {
                if *json {
                    let document = json!({
                        "master_volume_db": reply.get("master_volume_db").cloned().unwrap_or(Value::Null),
                        "master_volume_requested_db": reply.get("master_volume_requested_db").cloned().unwrap_or(Value::Null),
                        "master_volume_gain": reply.get("master_volume_gain").cloned().unwrap_or(Value::Null),
                        "master_volume_applied_block": reply.get("master_volume_applied_block").cloned().unwrap_or(Value::Null),
                        "master_volume_silent": reply.get("master_volume_silent").cloned().unwrap_or(Value::Null),
                        "program_mute": reply.get("program_mute").cloned().unwrap_or(Value::Null),
                    });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&document)
                            .unwrap_or_else(|_| document.to_string())
                    );
                } else {
                    println!("软件总音量（rt-host 回读，不编数值）");
                    println!(
                        "  当前       {}   requested={}   gain={}",
                        db_text(&reply, "master_volume_db"),
                        db_text(&reply, "master_volume_requested_db"),
                        number(&reply, "master_volume_gain")
                    );
                    println!(
                        "  静音       program_mute={}   silent={}",
                        text(&reply, "program_mute"),
                        text(&reply, "master_volume_silent")
                    );
                    println!(
                        "  生效块     master_volume_applied_block={}",
                        number(&reply, "master_volume_applied_block")
                    );
                    println!("  范围       [{MASTER_VOLUME_MIN_DB}, {MASTER_VOLUME_MAX_DB}] dB（0 dB = 不衰减）");
                }
                EXIT_OK
            }
            Err(error) => {
                eprintln!("读软件总音量失败：{error}");
                eprintln!("提示：`khaen doctor` 看控制通道与 daemon 的状态。");
                EXIT_FAILURE
            }
        },
        VolumeCommand::Set { db, dry_run } => {
            if !db.is_finite() || *db < MASTER_VOLUME_MIN_DB || *db > MASTER_VOLUME_MAX_DB {
                eprintln!(
                    "khaen volume set: {db} dB 超出允许范围 [{MASTER_VOLUME_MIN_DB}, {MASTER_VOLUME_MAX_DB}] dB"
                );
                return EXIT_USAGE;
            }
            send(&rt::master_volume_request(*db), *dry_run, "master_volume")
        }
        VolumeCommand::Mute { muted, dry_run } => send(&rt::mute_request(*muted), *dry_run, "mute"),
    }
}

/// 发一条控制请求并打印回执（`--dry-run` 只打印请求行，不发送）。
fn send(request: &str, dry_run: bool, label: &str) -> i32 {
    if dry_run {
        println!("（--dry-run）将发送：{request}");
        return EXIT_OK;
    }
    match rt::call(request) {
        Ok(reply) => {
            println!("{label}: ok（回执原样如下，没有二次解读）");
            println!(
                "{}",
                serde_json::to_string_pretty(&reply).unwrap_or_else(|_| reply.to_string())
            );
            EXIT_OK
        }
        Err(error) => {
            eprintln!("{label} 失败：{error}");
            eprintln!("（rt-host 控制 socket：{}）", rt::socket_path().display());
            EXIT_FAILURE
        }
    }
}

/// 还没实现的产品命令：明说 + 非 0，不假装做到了。
pub fn not_implemented(product: ProductCommand) -> i32 {
    eprintln!("khaen {}: 未实现", product.name());
    eprintln!("  {}", product.reason());
    eprintln!("  已实现的产品命令：status / doctor / volume（`khaen --help` 看全表）。");
    EXIT_NOT_IMPLEMENTED
}

/// 字符串字段（`null`/缺失 → `null`，不编）。
fn text(reply: &Value, key: &str) -> String {
    match reply.get(key) {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Null) | None => "null".to_string(),
        Some(other) => other.to_string(),
    }
}

/// 数字字段（`null`/缺失 → `null`）。
fn number(reply: &Value, key: &str) -> String {
    match reply.get(key) {
        Some(Value::Null) | None => "null".to_string(),
        Some(other) => other.to_string(),
    }
}

/// dB 字段：带上单位，缺失时说明「rt-host 未上报」而不补 0。
fn db_text(reply: &Value, key: &str) -> String {
    match reply.get(key).and_then(Value::as_f64) {
        Some(value) => format!("{value:.2} dB"),
        None => "null（rt-host 未上报）".to_string(),
    }
}

fn nested_text(reply: &Value, object: &str, key: &str) -> String {
    match reply.get(object) {
        Some(inner) => text(inner, key),
        None => "null".to_string(),
    }
}
