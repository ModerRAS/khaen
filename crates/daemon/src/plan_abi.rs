//! T403b / ABI v4 版本门：daemon 在把方案交给 rt-host `prepare` 之前，先确认 rt-host 能解码该方案的 ABI。
//!
//! 背景：ABI v4（`post_fir`）只在较新的 rt-host 上可解码；旧 rt-host（≤0.2.54）收到 v4 会
//! `UnsupportedAbi(4)` fail-closed。为了在转发 prepare 之前就给出稳定错误、并保证“旧 rt-host 上
//! 不产生新草稿、当前方案保持不变”，这里做一层本地检查：
//!
//! 1. 如果本地能读到并解码方案文件，且它带 `post_fir` 或原始头是 ABI v4（旧 rt-host 会拒），则仅当目标为 rt-host 时
//!    读取控制 status 的 `plan_abi_max`；缺失/不足/status 不可得都拒绝（fail-closed）。
//! 2. v3 方案、process 目标、或本地读不到/解不开方案时放行——让既有 prepare 路径按原语义报错，
//!    不改变旧行为（例如转发测试里的假路径、旧 rt-host 对 v4 的实际错误）。
//!
//! 说明：这是**前置检查**，不替代 rt-host 自己的解码/准入；旧 rt-host 仍会在 prepare 阶段拒绝 v4。

use std::path::Path;

use khaen_core::plan::{Plan, ABI_VERSION, ABI_VERSION_V4, PLAN_ABI_MAX};

use crate::host_link::{LinkSnapshot, Target};
use crate::DaemonState;

/// 稳定错误码：当前 rt-host 不支持该方案需要的 plan ABI（v4）。
pub const PLAN_ABI_UNSUPPORTED: &str = "plan_abi_unsupported";

/// 读取本地方案文件并返回它需要的 plan ABI（v3=3；带 post_fir 或原始头 v4 的为 4）。
/// 读不到或解码失败返回 None（交给既有 prepare 路径报真正的错误）。
pub fn required_plan_abi(plan_path: &str) -> Option<u16> {
    let bytes = std::fs::read(Path::new(plan_path)).ok()?;
    let plan = Plan::decode(&bytes).ok()?;
    // 原始头是 v4 但无 post_fir 的方案会被重编码规范化为 v3；旧 rt-host 仍按 v4 头拒绝，
    // 所以按「现有字节的 ABI」而不是「规范化后的段」判能力。
    let raw_abi = bytes
        .get(8..10)
        .map(|raw| u16::from_le_bytes([raw[0], raw[1]]));
    let needs_v4 = plan.post_fir.is_some() || raw_abi == Some(ABI_VERSION_V4);
    Some(if needs_v4 { PLAN_ABI_MAX } else { ABI_VERSION })
}

/// 在转发 prepare 前检查 rt-host 是否能接收这份方案（见模块文档）。
pub fn ensure_plan_abi_supported(state: &DaemonState, plan_path: &str) -> Result<(), String> {
    if state.host_link().target() == Target::Process {
        return Ok(());
    }
    let Some(required) = required_plan_abi(plan_path) else {
        return Ok(());
    };
    if required <= ABI_VERSION {
        return Ok(());
    }
    let status = match state.host_link().status_snapshot() {
        LinkSnapshot::Socket { status, .. } => status,
        LinkSnapshot::Unavailable { reason, .. } => {
            return Err(format!(
                "cannot verify rt-host support for plan ABI v{required} ({plan_path}): control status is unavailable ({reason}); refusing to prepare (the active plan is unchanged)"
            ));
        }
        LinkSnapshot::Process => return Ok(()),
    };
    match status.get("plan_abi_max").and_then(serde_json::Value::as_u64) {
        Some(max) if max >= u64::from(required) => Ok(()),
        Some(max) => Err(format!(
            "rt-host reports plan_abi_max={max} but the plan {plan_path} requires plan ABI v{required}; upgrade rt-host before applying this plan (the active plan is unchanged)"
        )),
        None => Err(format!(
            "rt-host status does not advertise plan_abi_max (an old rt-host supports plan ABI v{ABI_VERSION} only) but the plan {plan_path} requires plan ABI v{required}; upgrade rt-host before applying this plan (the active plan is unchanged)"
        )),
    }
}
