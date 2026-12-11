//! profile ⇄ 通道模型（model.json）的角色同步（T330）。
//!
//! # 背景：为什么需要这一步（真实缺陷，不是重构）
//!
//! daemon 曾经有两个真相来源：
//! 1. `audio-profile.json`（audio-profile 应用路径保存的 profile，apply 生成方案的输入）；
//! 2. `model.json` 的通道角色（`PUT /api/channels/{id}` 写它，`startup_apply` 在启动时按它下发）。
//!
//! `commit` 只写 profile、不写 model；`PUT /api/channels/{id}` 只写 model、不写 profile。于是用户
//! 在网页上「应用」一套声道布局 → 保存成功、回读也对 → 重启后 `startup_apply` 按 model 下发，
//! 布局退回旧值。`reasons.profile_model_drift` 只能提示差异，救不了重启。
//!
//! 本模块把两条写路径接上：
//! - `commit_profile_atomic`：commit 阶段先写 model 角色、再写 profile；profile 写失败就把 model
//!   回滚到操作前快照（不留下「profile 存了但 model 没同步」还报 200 的状态）；
//! - `reconcile_saved_profile`：`PUT /api/channels/{id}` 改角色之后，把模型角色写回已存 profile，
//!   让下一次 `GET /api/audio-profile` 的回读与模型一致（drift 只作兜底告警）。
//!
//! # 为什么写 model 走 ModelStore::save，而不是 model::apply_model
//!
//! `apply_model` 是「编译 -> prepare -> 块边界 commit -> 版本 +1」的数据面事务。用它同步角色有三个
//! 代价，权衡后否掉：
//! - **需要运行期**：`apply_model` 先 `probe_runtime`，rt-host 不可达就 503。profile 保存是纯控制面
//!   配置（模块边界见 `audio_profile/mod.rs`：保存 profile 不改数据面），把它变成「设备不在线就存
//!   不了」是用户可见的行为倒退；
//! - **回滚语义不成立**：`apply_model` 成功后音频图已经换图，如果随后 profile 落盘失败再「回滚
//!   model」，model.json 会与正在运行的图分叉 —— 那正是本任务要消灭的那类 bug；
//! - **角色不参与图编译**：`model::compile` 只在 `is_sub_role`（炮通道 DC blocker）一处读角色，
//!   lane / folds 来自 cells 与运行期格式，所以只改角色不需要重编方案（写 model.json 也不会让
//!   当前运行的图失真）。
//!
//! `ModelStore::save` 是既有模型写路径本身（`model::store`：规范化 + 唯一 tmp + rename + 缓存
//! 更新，与 `apply_candidate` 落盘 model.json 用的是同一条），所以「别自己另写一套文件格式」成立。
//! 版本号不动：版本号语义是「方案已成功下发」的版本，本次只写角色没有换图；`updated_at` 与
//! `apply_candidate` 的暂存写一样更新成这次提交的时刻。
//!
//! # 顺序与失败处理（commit）
//!
//! 先 model、后 profile（`audio-profile.json` 是 apply 的输入，最后落盘；失败时把 model 回滚到
//! 操作前快照）。允许的最终状态：
//! - 两者都写成功 -> 200；
//! - model 写失败 -> 500，details 点名 `stage: "model"`，profile **不写**（就是操作前状态）；
//! - profile 写失败 -> 尝试把 model 回滚成操作前快照 -> 500，details 区分「已回滚」与「回滚也失败」。
//!
//! 回滚失败是唯一无法满足「两者都回到操作前」的分支：此时 model.json 持新角色、audio-profile.json
//! 是旧内容，错误体如实说明，并且下一次 `GET /api/audio-profile` 的 `reasons.profile_model_drift`
//! 会把这个分叉点出来（兜底告警保留）。
//!
//! # 代价与边界
//!
//! - 两次单文件原子写，没有跨文件事务：极端情况下（进程在两次写之间被杀）仍可能留下「model 新、
//!   profile 旧」的中间态，此时 drift 告警可见；不引入 WAL 是因为控制面写频率极低、且 drift 已经
//!   把状态暴露出来。
//! - 模型比 profile 窄（`model.dac_channels < profile.device.channels`）时，profile 启用而模型没有
//!   对应行的 DAC 写不进去：这种 commit 直接拒绝（409 `model_structure_mismatch`，`RoleSync::uncovered`
//!   列出是哪几路），profile 与 model 都不写 —— 不假成功、也不替用户扩模型通道。
//! - 超出 profile 声明宽度（`device.channels`）的模型行：角色被清空（profile 说这些输出不存在），
//!   清掉的 DAC 在 `RoleSync::changes` 里可见（`after: null`）。
//! - 已知角色字符串以外的模型角色（例如老的 `SW-A`）不猜映射：commit 方向按 profile 覆盖，
//!   reconcile 方向保留原 profile 行并在 `reasons` 里点名。
//!
//! # 违背信号（出现这些说明偏离了原目的）
//!
//! - commit 又在「profile 已落盘、model 未写」时返回 200；
//! - `PUT /api/channels/{id}` 改角色后 `GET /api/audio-profile` 仍报 `profile.model_drift`（说明
//!   reconcile 没跑或静默失败）；
//! - 有人把 profile 角色写进 model 之外的第二份文件、或引入环境变量开关来跳过同步。

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::api_error::ApiError;
use crate::model::store::{Snapshot, StoreError};
use crate::model::{Model, ModelStore};

use super::model::{AudioProfile, OutputRow, SpeakerRole};
use super::store::{AudioProfileStore, PendingProfileDraft, SavedProfile};

/// 通道模型写入端口：生产实现是 ModelStore，测试注入失败用假实现。
///
/// 只暴露事务需要的两件事（读快照、落盘），这样「model 写失败 / 回滚失败」两条路径可以在不碰
/// 真实磁盘坏道、也不加环境变量开关的前提下被测试覆盖。
pub trait ChannelModelPort {
    /// 当前模型快照（含读盘失败原因）。
    fn snapshot(&self) -> Snapshot;
    /// 落盘（与 ModelStore::save 同语义：规范化 + 原子写 + 缓存更新）。
    fn save(&self, model: Model) -> Result<Model, StoreError>;
}

impl ChannelModelPort for ModelStore {
    fn snapshot(&self) -> Snapshot {
        ModelStore::snapshot(self)
    }

    fn save(&self, model: Model) -> Result<Model, StoreError> {
        ModelStore::save(self, model)
    }
}

/// 一次角色写入（`after: None` = 角色被清空）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleChange {
    /// DAC 下标。
    pub dac: u16,
    /// 写入前的角色（`None` = 未分配）。
    pub before: Option<String>,
    /// 写入后的角色。
    pub after: Option<String>,
}

/// profile 角色 -> 模型角色的同步结果（纯内存计算，不含落盘成败）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleSync {
    /// 真正改动的 DAC（含超宽清空），按 DAC 升序。
    pub changes: Vec<RoleChange>,
    /// profile 启用、但模型里没有这一行（写不进去）的 DAC。
    pub uncovered: Vec<u16>,
    /// 模型此前不存在通道行，按 profile 的 device.channels 建了骨架。
    pub created_skeleton: bool,
}

impl RoleSync {
    /// 是否有任何角色被改写。
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// 被改写的 DAC（含清空）。
    pub fn changed_dacs(&self) -> Vec<u16> {
        self.changes.iter().map(|change| change.dac).collect()
    }

    /// 被清空角色的 DAC（超出 profile 声明宽度的行）。
    pub fn cleared_dacs(&self) -> Vec<u16> {
        self.changes
            .iter()
            .filter(|change| change.after.is_none())
            .map(|change| change.dac)
            .collect()
    }

    /// 写进 commit 回执的 `model_sync` 段。
    pub fn to_json(&self, model_written: bool) -> Value {
        let reason = if self.uncovered.is_empty() {
            Value::Null
        } else {
            json!(format!(
                "the audio profile enables DAC(s) {:?} but the channel model has no row for them (the model is narrower than the profile's device.channels), so their roles could not be written; a commit refuses this case outright (409 model_structure_mismatch) instead of saving a partially synced profile",
                self.uncovered,
            ))
        };
        json!({
            "synced": self.uncovered.is_empty(),
            "model_written": model_written,
            "roles_written": self.changes.len(),
            "changed_dacs": self.changed_dacs(),
            "cleared_dacs": self.cleared_dacs(),
            "uncovered_dacs": self.uncovered,
            "created_skeleton": self.created_skeleton,
            "reason": reason,
        })
    }
}

/// profile 角色 -> `Option<String>` 模型角色（`None` = 未分配，不是字符串 "None"）。
fn role_text(role: SpeakerRole) -> Option<String> {
    match role {
        SpeakerRole::None => None,
        other => Some(other.as_str().to_string()),
    }
}

/// 把 profile 的输出角色写进**内存里的**候选模型（不落盘、不编译、不动 data plane）。
///
/// 规则：
/// - 模型还没有任何通道行时按 profile 的 `device.channels` 建骨架（`Model::ensure_channels`，
///   与写路径的 `ensure_structure_with` 同一套结构补齐，不猜别的通道）；
/// - 每个模型通道行：`dac < profile.device.channels` 取 profile 该行角色（禁用行 = `None`），
///   `dac >= profile.device.channels` 一律清空（profile 说这些输出不存在）；
/// - `Custom` 角色的 `custom_label` 同时写进通道 `name`（回读的 custom_label 来源就是 name，
///   不写就回读成「Custom 没有 label」，profile 反而变成非法）；
/// - 模型里没有的 DAC（模型比 profile 窄）写不进去：进 `uncovered`，不替用户扩通道。
pub fn apply_profile_roles(model: &mut Model, profile: &AudioProfile) -> RoleSync {
    let mut sync = RoleSync::default();
    if model.channels.is_empty() && model.dac_channels == 0 {
        model.dac_channels = profile.device_channels;
        model.ensure_channels();
        sync.created_skeleton = true;
    }
    let rows: BTreeMap<u16, &OutputRow> =
        profile.outputs.iter().map(|row| (row.dac, row)).collect();
    for channel in &mut model.channels {
        let row = rows.get(&channel.index).copied();
        let after = row.map(|row| role_text(row.role)).unwrap_or(None);
        let before = channel.role.clone();
        let mut changed = before != after;
        channel.role = after.clone();
        // Custom 的 label 落在通道 name 上（回读 custom_label 的唯一来源）。
        if let Some(row) = row {
            if row.role == SpeakerRole::Custom {
                if let Some(label) = row
                    .custom_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                {
                    if channel.name != label {
                        channel.name = label.to_string();
                        changed = true;
                    }
                }
            }
        }
        if changed {
            sync.changes.push(RoleChange {
                dac: channel.index,
                before,
                after,
            });
        }
    }
    for row in &profile.outputs {
        if row.enabled
            && !model
                .channels
                .iter()
                .any(|channel| channel.index == row.dac)
        {
            sync.uncovered.push(row.dac);
        }
    }
    sync.changes.sort_by_key(|change| change.dac);
    sync.uncovered.sort_unstable();
    sync
}

/// 一次成功的 commit（model + profile 都落盘）。
#[derive(Clone, Debug, PartialEq)]
pub struct CommittedProfile {
    /// 已保存的 profile（含新 revision）。
    pub saved: SavedProfile,
    /// 角色同步明细。
    pub sync: RoleSync,
    /// 本次是否真的写了 model.json（角色本来一致时不动它）。
    pub model_written: bool,
}

/// commit 事务：先写 model 角色、再写 profile；profile 写失败把 model 回滚到操作前快照。
///
/// 任一步失败都返回 `ApiError`，`details.stage` 点名是哪一步（`model` / `profile` / `rollback`），
/// `details.profile_saved` / `details.model_written` / `details.model_rolled_back` 说明实际做到的
/// 程度：绝不出现「profile 存了但 model 没同步」却报 200。
pub fn commit_profile_atomic(
    profiles: &AudioProfileStore,
    models: &dyn ChannelModelPort,
    draft: PendingProfileDraft,
    now_rfc: &str,
) -> Result<CommittedProfile, ApiError> {
    let validation = draft.profile.validate();
    if !validation.ok() {
        return Err(ApiError::bad_request(
            "the prepared audio profile is structurally invalid: see details.validation (nothing was written)",
        )
        .with_detail("stage", json!("validation"))
        .with_detail("profile_saved", json!(false))
        .with_detail("model_written", json!(false))
        .with_detail("validation", validation.to_json()));
    }
    let snapshot = models.snapshot();
    if let Some(error) = &snapshot.error {
        return Err(ApiError::internal(format!(
            "step 1 of 2 (channel model) failed: model.json is not usable ({}) so the audio profile was NOT saved and nothing was changed; fix or remove model.json and commit again",
            error.message()
        ))
        .with_detail("stage", json!("model"))
        .with_detail("step", json!("model_read"))
        .with_detail("model_code", json!(error.code()))
        .with_detail("model_written", json!(false))
        .with_detail("profile_saved", json!(false)));
    }
    let mut candidate = snapshot.model.clone();
    let sync = apply_profile_roles(&mut candidate, &draft.profile);
    // 模型比 profile 窄：启用行在模型里没有落点，写不进去就不可能做到「model 角色 == profile 角色」。
    // 在**任何写入之前**拒绝（两者都保持操作前状态），而不是存下 profile 再回一个部分成功的 200。
    if !sync.uncovered.is_empty() {
        return Err(ApiError::conflict(
            "model_structure_mismatch",
            format!(
                "the channel model (model.json) has {} output channel(s), so it has no row for DAC(s) {:?} that the audio profile enables: their roles cannot be written, and the profile was NOT saved (nothing was changed). Widen the model (apply a plan for a device with those outputs) or narrow the profile's device channels",
                snapshot.model.dac_channels, sync.uncovered
            ),
        )
        .with_detail("stage", json!("model"))
        .with_detail("step", json!("model_roles"))
        .with_detail("model_dac_channels", json!(snapshot.model.dac_channels))
        .with_detail("uncovered_dacs", json!(sync.uncovered))
        .with_detail("model_written", json!(false))
        .with_detail("profile_saved", json!(false)));
    }
    let model_written = !sync.is_empty();
    if model_written {
        candidate.updated_at = Some(now_rfc.to_string());
        if let Err(error) = models.save(candidate) {
            return Err(ApiError::internal(format!(
                "step 1 of 2 (channel model) failed: {}. The audio profile was NOT saved and model.json was left unchanged",
                error.message()
            ))
            .with_detail("stage", json!("model"))
            .with_detail("step", json!("model_write"))
            .with_detail("model_code", json!(error.code()))
            .with_detail("model_written", json!(false))
            .with_detail("profile_saved", json!(false))
            .with_detail("model_sync", sync.to_json(false)));
        }
    }
    match profiles.save(draft.profile, now_rfc) {
        Ok(saved) => Ok(CommittedProfile {
            saved,
            sync,
            model_written,
        }),
        Err(error) => {
            let rollback = if model_written {
                models.save(snapshot.model).map(|_| ())
            } else {
                Ok(())
            };
            match rollback {
                Ok(()) => Err(ApiError::internal(format!(
                    "step 2 of 2 (audio profile) failed: {error}. The channel model was rolled back to its state before this commit, so nothing was changed (retry the commit)",
                ))
                .with_detail("stage", json!("profile"))
                .with_detail("step", json!("profile_write"))
                .with_detail("model_written", json!(model_written))
                .with_detail("model_rolled_back", json!(true))
                .with_detail("profile_saved", json!(false))
                .with_detail("model_sync", sync.to_json(model_written))),
                Err(rollback_error) => Err(ApiError::internal(format!(
                    "step 2 of 2 (audio profile) failed: {error}; rolling the channel model back failed as well: {}. model.json now holds the new roles while audio-profile.json is unchanged: GET /api/audio-profile reports reasons.profile_model_drift until both are reconciled",
                    rollback_error.message()
                ))
                .with_detail("stage", json!("rollback"))
                .with_detail("step", json!("model_rollback"))
                .with_detail("model_written", json!(model_written))
                .with_detail("model_rolled_back", json!(false))
                .with_detail("model_code", json!(rollback_error.code()))
                .with_detail("profile_saved", json!(false))
                .with_detail("model_sync", sync.to_json(model_written))),
            }
        }
    }
}

/// `PUT /api/channels/{id}` 之后把模型角色写回已存 profile 的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileOutcome {
    /// 状态：`updated` / `unchanged` / `no_saved_profile` / `unreadable` / `skipped` / `failed`。
    pub state: &'static str,
    /// 写入后的 profile revision（没写就是当前 revision；未保存过是 None）。
    pub revision: Option<u64>,
    /// 被改写的 profile 行。
    pub changed_dacs: Vec<u16>,
    /// 人读原因（跳过/失败/未知角色等；空 = 无需说明）。
    pub reasons: Vec<String>,
}

impl ReconcileOutcome {
    fn new(state: &'static str) -> Self {
        Self {
            state,
            revision: None,
            changed_dacs: Vec::new(),
            reasons: Vec::new(),
        }
    }

    /// 写进 `PUT /api/channels/{id}` 回执的 `profile_sync` 段。
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "updated": self.state == "updated",
            "revision": self.revision,
            "changed_dacs": self.changed_dacs,
            "reasons": self.reasons,
        })
    }
}

/// 模型角色 -> profile 角色的映射；未知字符串返回 `Err`（不猜映射）。
fn model_role(text: Option<&str>) -> Result<SpeakerRole, Option<String>> {
    match text.map(str::trim) {
        None | Some("") => Ok(SpeakerRole::None),
        Some(text) => SpeakerRole::parse(text).ok_or_else(|| Some(text.to_string())),
    }
}

/// `PUT /api/channels/{id}` 改完模型角色之后，把模型角色写回已保存的 profile。
///
/// 这是「channels -> profile」方向的选择（T330 的第 5 条）：不写回的话，下一次
/// `GET /api/audio-profile` 会继续报 `reasons.profile_model_drift`。备选方案「让 drift 变成硬错误」
/// 被否掉：`GET /api/audio-profile` 的契约是 read-only 永远 200，把回读变 500 会砸掉 WebUI 的
/// 「以回读为准」比对；而在写路径上拒绝角色改动等于禁止用户改单个通道角色。
///
/// 只改 `outputs[].role/enabled/custom_label`（profile 里与模型角色同义的字段），不动输入角色、
/// 下混、fan-out、方案宽度等模型不记录的字段 —— 那些字段写回就等于用默认值覆盖用户配置。
///
/// 失败不静默：返回 `failed`/`skipped` + 原因，调用方原样放进 `PUT /api/channels/{id}` 回执；
/// 此时 `GET /api/audio-profile` 的 drift 告警仍在（兜底）。
pub fn reconcile_saved_profile(
    profiles: &AudioProfileStore,
    model: &Model,
    now_rfc: &str,
) -> ReconcileOutcome {
    let saved = match profiles.load() {
        Ok(Some(saved)) => saved,
        Ok(None) => return ReconcileOutcome::new("no_saved_profile"),
        Err(reason) => {
            let mut outcome = ReconcileOutcome::new("unreadable");
            outcome.reasons.push(format!(
                "the saved audio profile cannot be read ({reason}), so the model roles were not written back; GET /api/audio-profile keeps reporting the unreadable file"
            ));
            return outcome;
        }
    };
    let mut profile = saved.profile.clone();
    let mut outcome = ReconcileOutcome::new("unchanged");
    outcome.revision = Some(saved.revision);
    let mut skipped: Vec<String> = Vec::new();
    for row in &mut profile.outputs {
        let Some(channel) = model.channel_at(row.dac) else {
            // 模型里没有这一行：不改（GET 的 drift 告警会点名）。
            continue;
        };
        let role = match model_role(channel.role.as_deref()) {
            Ok(role) => role,
            Err(Some(text)) => {
                skipped.push(format!(
                    "the channel model records role {text:?} for DAC {} which is not one of the canonical audio-profile roles; that profile row was left untouched instead of guessing a mapping",
                    row.dac
                ));
                continue;
            }
            Err(None) => SpeakerRole::None,
        };
        let enabled = role != SpeakerRole::None;
        let label = if role == SpeakerRole::Custom {
            let name = channel.name.trim();
            if name.is_empty() {
                match row.custom_label.clone() {
                    Some(existing) if !existing.trim().is_empty() => Some(existing),
                    _ => {
                        skipped.push(format!(
                            "the channel model records role Custom for DAC {} but the channel has no name and the saved profile row has no custom_label either; that row was left untouched (a Custom row needs a label before it can be saved)",
                            row.dac
                        ));
                        continue;
                    }
                }
            } else {
                Some(name.to_string())
            }
        } else {
            None
        };
        if row.role != role || row.enabled != enabled || row.custom_label != label {
            row.role = role;
            row.enabled = enabled;
            row.custom_label = label;
            outcome.changed_dacs.push(row.dac);
        }
    }
    // 模型把角色分配给 profile 声明宽度之外的 DAC：profile 表达不了（行会越界），如实点名。
    let mut outside: Vec<u16> = model
        .channels
        .iter()
        .filter(|channel| channel.index >= profile.device_channels && channel.role.is_some())
        .map(|channel| channel.index)
        .collect();
    outside.sort_unstable();
    if !outside.is_empty() {
        skipped.push(format!(
            "the channel model assigns roles to DAC(s) {outside:?}, which are outside the saved profile's device.channels = {}; the profile cannot represent them, so they were not written back",
            profile.device_channels
        ));
    }
    if outcome.changed_dacs.is_empty() {
        // 没有改动：profile 文件保持原样（revision 不动），但把写不回去的行如实报出来。
        outcome.state = if skipped.is_empty() {
            "unchanged"
        } else {
            "skipped"
        };
        outcome.reasons = skipped;
        return outcome;
    }
    let validation = profile.validate();
    if !validation.ok() {
        outcome.state = "skipped";
        outcome.changed_dacs.clear();
        outcome.reasons = skipped;
        outcome.reasons.push(format!(
            "the reconciled audio profile would be structurally invalid ({}), so the saved profile was left untouched and the channel model edit is still reported by GET /api/audio-profile's profile.model_drift",
            validation
                .errors
                .iter()
                .map(|issue| format!("{}: {}", issue.code, issue.path))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        return outcome;
    }
    match profiles.save(profile, now_rfc) {
        Ok(saved) => {
            outcome.state = "updated";
            outcome.revision = Some(saved.revision);
            outcome.reasons = skipped;
            outcome
        }
        Err(error) => {
            let mut failed = ReconcileOutcome::new("failed");
            failed.revision = Some(saved.revision);
            failed.changed_dacs = outcome.changed_dacs;
            failed.reasons = skipped;
            failed.reasons.push(format!(
                "the channel model was written but the saved audio profile could not be updated ({error}); GET /api/audio-profile keeps reporting reasons.profile_model_drift until it is saved again"
            ));
            failed
        }
    }
}

/// 已存 profile 与模型角色在哪些 DAC 上分叉（GET 的兜底告警用）。
///
/// 判据与 commit 的同步规则同一套：
/// - profile 描述的行（`dac < device.channels`）：模型有该行时比 role/enabled，没有该行时只有
///   profile 启用才算分叉（模型更窄 = 写不进去 = 真分叉）；
/// - profile 宽度之外的模型行仍带角色 = 分叉（commit 会清掉它们）。
///
/// **设备通道数本身不算分叉**：`model.dac_channels` 跟随运行期设备（rt-host 报的通道数），
/// profile 的 `device.channels` 是用户在方案里声明的宽度；把两者相等当成告警会让「窄设备 + 22 行
/// 默认 profile」这种正常组合永远带告警（commit 已经把两者能对齐的角色都对齐了）。
pub fn drift_dacs(model: &Model, saved: &AudioProfile) -> Vec<u16> {
    let derived = AudioProfile::from_model(model);
    let mut drifted: Vec<u16> = Vec::new();
    for row in &saved.outputs {
        match derived
            .outputs
            .iter()
            .find(|candidate| candidate.dac == row.dac)
        {
            Some(candidate) => {
                if candidate.role != row.role || candidate.enabled != row.enabled {
                    drifted.push(row.dac);
                }
            }
            None if row.enabled => drifted.push(row.dac),
            None => {}
        }
    }
    for channel in &model.channels {
        if channel.index >= saved.device_channels && channel.role.is_some() {
            drifted.push(channel.index);
        }
    }
    drifted.sort_unstable();
    drifted.dedup();
    drifted
}
