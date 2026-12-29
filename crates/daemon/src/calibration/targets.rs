//! 目标曲线按组（校准四步的第 2 步；D-034 / PLAN §3.2 / §4.4）。
//!
//! # 为什么是这个形状
//!
//! 旧实现把目标曲线做成"下拉选 flat/tilt10"的字符串，求解器只认内置 sha256（F-15），
//! 用户在界面上画的任何东西都进不了求解器（AUDIT §3 第 4 条、D-034）。第二步要的是
//! **按组手画的目标曲线**：组由当前喇叭布局派生（不落盘）、曲线落工程目录、校验在 daemon
//! 侧、非法返回稳定码且**不静默修正**（D-034 的 F-15 收窄条款）。
//!
//! # 组（group）
//!
//! 组是当前布局的函数：layout -> roles[] -> dac channels[]（PLAN §4.3）。布局的运行时真相是
//! /api/channels 的 speaker_roles（audio profile 的已启用输出行），本模块**只读**它，
//! 不另存一份组定义（落盘会引入"布局改了组没跟着改"的第二真相，D-027 的教训）。
//!
//! - all：全部已启用输出通道；
//! - front："L, R, C, Lw, Rw"；
//! - surround："Ls, Rs, Lb, Rb"；
//! - height："Tfl, Tfr, Tml, Tmr, Trl, Trr"；
//! - sub："LFE, Sub"；
//! - custom："Custom"（必须写 custom_label 的行）。
//!
//! 角色表的唯一来源是 crate::audio_profile::model::SpeakerRole（19 个 canonical 角色），
//! 本模块只做"角色 -> 组"的归属判定，不抄第二张角色表。
//! 布局标签是**派生出来的摘要**（"G.S.H" = 地面/低音炮/天空 个数），不是从别处读的配置项；
//! 派生不出来（profile 不可读、没有已启用输出、模型也没写过）时 source:"unavailable" +
//! 空 groups + reasons，**绝不按 2.0 默认硬猜**（照刻 channels.rs 的诚实降级风格）。
//!
//! # 落盘（PLAN §4.4 + D-038 工程目录）
//!
//! projects/<project>/targets/<curve-id>.json，schema
//! khaen-calibration-target-curve/v1。curve-id = **内容 sha256**：对 content
//! （layout/group/points/插值/端点策略/归一化/窗帘/boost 上限/名称/备注/base_id）做
//! 规范序列化后取 sha256。文件里另有 sha256 字段（与 id 同值）与 points_sha256
//! （designer 的 canonical points sha256，供第 3 步求解器/报告对齐）。
//!
//! 为什么 id 不是"只有 points 的 sha256"（PLAN §3.2 的字面写法）：同一组点配不同组、
//! 不同窗帘、不同 boost 上限是**不同资源**；只按点取 id 会让 front 与 sub 的同一条
//! 曲线互相覆盖。因此 id 覆盖整份内容（仍内容寻址、仍不可变），并把 PLAN 要的
//! canonical points sha256 单独存成 points_sha256。
//!
//! 写入沿用 store::write_atomic（同目录 tmp -> fsync -> rename，0600）；**每次读回都重算
//! 内容 sha256 并核对 id/sha256**，不符即 E_TARGET_CURVE_STORE（500），不静默修复。
//!
//! # 校验（daemon 侧，不静默修正）
//!
//! | 规则 | 依据 | 失败 sub-code |
//! |---|---|---|
//! | 点数 2..=20000（designer）**且** >= 8（求解器用户曲线门） | designer MIN_POINTS/MAX_POINTS + 求解器 `USER_CURVE_MIN_POINTS` | E_TGT_POINTS |
//! | 频率 > 0、有限、<= fs/2 | designer stage 10/12 | E_TGT_FREQ_INVALID / E_TGT_FREQ_RANGE |
//! | 频率严格递增 | designer stage 11 | E_TGT_FREQ_ORDER |
//! | 增益有限 | 本模块 + designer stage 13 | E_TGT_NAN |
//! | 插值只能 log_frequency_linear | designer Interpolation | E_TGT_INTERP |
//! | 端点策略 hold/reject | designer EdgePolicy | E_TGT_EDGE |
//! | 归一化 none/ref_1k/peak | designer Normalization | E_TGT_NORM |
//! | 覆盖 20 Hz-20 kHz | PLAN §4.4 / designer 常量 | coverage |
//! | 最大 boost <= cap 且 <= +18 dB；相对 1 kHz 的 boost 还不得超求解器硬帽 +3 dB | designer BOOST_* + 本端点的 max_boost_db + 求解器 `USER_CURVE_MAX_BOOST_DB` | E_TGT_BOOST |
//! | 窗帘落在 20 Hz-20 kHz 且 lo < hi；reject 时还得落在点阵内 | PLAN §4.4 | curtains_* |
//! | 组必须在该布局里且非空 | 本模块的组派生 | group_not_in_layout / group_has_no_channels |
//! | 布局不可派生 | 本模块的组派生 | layout_unavailable |
//!
//! 语义错误统一返回稳定码 E_TARGET_CURVE_INVALID（400），details.reason 给机器可读的
//! sub-code、details.field 给字段路径、details.detail 给 designer / 求解器的人读细节；
//! 请求形状错误（未知字段/类型不符/超长名称）沿用全局惯例 invalid_request。
//!
//! # 与第 3 步求解器共用同一条用户曲线门（2026-12-13 实测缺陷修复）
//!
//! 落盘前调用 `khaen_calibration::peq_fit::validate_user_target_curve_points` ——
//! **与 `calibration_solve` job 同一个函数**（点数 / 有限性 / 严格升序 / 覆盖 20 Hz-20 kHz /
//! 相对 1 kHz 的 boost 上限），不给 daemon 另写第二份下限。
//!
//! 为什么不能只靠 designer 导入门：它放行的下限更低（点数 >= 2、boost <= 请求的 cap，默认
//! +6 dB），而求解器要求 >= 8 点、相对 1 kHz 不得超 +3 dB。此前的结果是 6 点曲线在这里
//! **201 保存成功**、到第 3 步才 `E_TARGET_CURVE_INVALID`（HANDOFF/20261213-khaen-four-step-sim-e2e
//! 的 job-0013 实测："前面放行、后面打回"，用户会卡在第 3 步）。现在"能存下来的曲线一定能求解"：
//! 求解器会拒的曲线在保存时就是 400 + 同一个稳定码，不落盘。
//!
//! 求解器的 `PeqFitError` 只有 `code + message`（没有 reason 子码），所以 `details.reason`
//! 由本模块按**求解器导出的常量**翻译成既有码表里的子码（点数 -> `E_TGT_POINTS`、
//! boost 硬帽 -> `E_TGT_BOOST`；求解器将来新增/收紧判据时兜底 `E_TGT_SOLVER_GATE`）。
//! 这层翻译只决定 reason 文案，**放行/拒收永远由求解器函数决定**；`details.detail` 原样带
//! 求解器的人读消息，便于第 2 步现场就看到"第 3 步为什么会拒"。
//!
//! # 端点（加法式注册在 api::routes()；不属任何 job）
//!
//! | 方法 | 路径 | 说明 |
//! |---|---|---|
//! | GET | /api/calibration/groups | 派生组（?layout= 可选，仅用于核对，不一致即 400） |
//! | POST | /api/calibration/target-curves | 新建曲线（201；同内容幂等 200） |
//! | GET | /api/calibration/target-curves | 列表（project/layout/group/include_superseded/limit/offset） |
//! | GET | /api/calibration/target-curves/{id} | 详情（含当前布局核对结果） |
//! | PUT | /api/calibration/target-curves/{id} | 语义 = 新版本（新 id，旧条目写 superseded_by） |
//! | DELETE | /api/calibration/target-curves/{id} | 204；删除当前版本时把直接前驱提升回当前；被 base_id 引用或删除仍有前驱的历史版本 -> 409 |
//!
//! # 未做（本任务边界，见报告 NOT_RUN）
//!
//! - 预设曲线端点（/target-curves/presets，PLAN §3.2）与 source:"preset:*"；
//! - 曲线图/实测曲线（§3.1③）、求解吃 {组,曲线}（§3.3）、apply 记录（§3.4）——后续步骤；
//! - 组到 channels 的下一步应是 SpeakerId 集合（D-027），本期仍按 DAC 通道。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use khaen_calibration::peq_fit::{
    validate_user_target_curve_points, USER_CURVE_MAX_BOOST_DB, USER_CURVE_MIN_POINTS,
};
use khaen_core::sha256::sha256_hex;
// 求解器用户曲线门吃的点类型（designer 的 modal_peq::CurvePoint；peq_fit 的公开签名用它）。
use khaen_designer::modal_peq::CurvePoint as SolverCurvePoint;
use khaen_designer::targets::{
    import_json_bytes, EdgePolicy, ImportOptions, Interpolation, Normalization, TargetCurve,
    TargetError, BOOST_HARD_LIMIT_DB, BOOST_WARN_DB, COVERAGE_HI_HZ, COVERAGE_LO_HZ,
    DEFAULT_RUNTIME_RATE_HZ,
};

use crate::audio_profile::model::{AudioProfile, SpeakerRole};
use crate::audio_profile::store::CurrentProfile;
use crate::calibration::measure_job::{
    default_project_from_env, resolve_project_id, MeasureJobInputs, MAX_PROJECT_ID_CHARS,
};
use crate::calibration::service::CalibrationError;
use crate::calibration::store::write_atomic;
use crate::DaemonState;

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 单条曲线文件 schema。
pub const CURVE_SCHEMA: &str = "khaen-calibration-target-curve/v1";
/// 曲线列表 schema。
pub const CURVES_SCHEMA: &str = "khaen-calibration-target-curves/v1";
/// 组派生 schema。
pub const GROUPS_SCHEMA: &str = "khaen-calibration-groups/v1";
/// 工程目录内的目标曲线子目录（D-038：projects/<id>/targets/）。
pub const TARGETS_DIR: &str = "targets";
/// 组 id：全部已启用通道。
pub const GROUP_ALL: &str = "all";
/// 组 id：前置（L/R/C/Lw/Rw）。
pub const GROUP_FRONT: &str = "front";
/// 组 id：环绕（Ls/Rs/Lb/Rb）。
pub const GROUP_SURROUND: &str = "surround";
/// 组 id：天空（Tfl/Tfr/Tml/Tmr/Trl/Trr）。
pub const GROUP_HEIGHT: &str = "height";
/// 组 id：低音炮（LFE/Sub）。
pub const GROUP_SUB: &str = "sub";
/// 组 id：自定义（Custom）。
pub const GROUP_CUSTOM: &str = "custom";
/// 组 id 全集（顺序 = REST 暴露顺序）。
pub const GROUP_IDS: [&str; 6] = [
    GROUP_ALL,
    GROUP_FRONT,
    GROUP_SURROUND,
    GROUP_HEIGHT,
    GROUP_SUB,
    GROUP_CUSTOM,
];
/// 组派生来源：读到了已保存/可派生的 audio profile。
pub const SOURCE_AUDIO_PROFILE: &str = "audio_profile";
/// 组派生来源：布局派生不出来（空 + reasons，绝不硬猜）。
pub const SOURCE_UNAVAILABLE: &str = "unavailable";
/// 曲线族：本期只做幅度目标（PLAN §4.4）。
pub const FAMILY_MAGNITUDE_ONLY: &str = "magnitude_only";
/// 曲线来源：用户手画（预设端点未实现）。
pub const SOURCE_USER: &str = "user";
/// 名称最大字符数。
pub const MAX_NAME_CHARS: usize = 64;
/// 备注最大字符数（与 designer 的 note 上限同源）。
pub const MAX_NOTE_CHARS: usize = 500;
/// 目标曲线请求体上限。
///
/// 20000 点（designer MAX_POINTS）x 约 60 B/点（{"hz":19999.5,"db":-1.25} + 分隔）
/// 约 1.2 MiB，留 8 MiB 余量；**不复用** api.rs 的 64 KiB（那是 job/wizard 的 JSON）。
pub const MAX_CURVE_BODY: usize = 8 * 1024 * 1024;
/// 列表默认每页条数。
pub const DEFAULT_LIMIT: usize = 20;
/// 列表最大每页条数。
pub const MAX_LIMIT: usize = 100;
/// 默认 boost 上限（dB）= designer 的警告阈值（PLAN §3.3 的 policy 默认值）。
pub const DEFAULT_MAX_BOOST_DB: f64 = BOOST_WARN_DB;
/// boost 比较浮点容差（只用于 <= 判定，不做修正）。
const BOOST_EPS_DB: f64 = 1e-9;
/// log_frequency_linear 字面值（本期唯一合法插值）。
const INTERPOLATION_LOG_LINEAR: &str = "log_frequency_linear";

/// 稳定错误码：曲线内容非法（点数/频率/有限性/覆盖/boost/窗帘/组不匹配）。
pub const E_TARGET_CURVE_INVALID: &str = "E_TARGET_CURVE_INVALID";
/// 稳定错误码：曲线不存在（404）。
pub const E_TARGET_CURVE_NOT_FOUND: &str = "E_TARGET_CURVE_NOT_FOUND";
/// 稳定错误码：曲线被其它曲线/记录引用，不能删（409）。
pub const E_TARGET_CURVE_IN_USE: &str = "E_TARGET_CURVE_IN_USE";
/// 稳定错误码：已存盘的曲线不可信（文件损坏/内容与 id 不符，500）。
pub const E_TARGET_CURVE_STORE: &str = "E_TARGET_CURVE_STORE";

/// 兜底 reason 子码：求解器用户曲线门拒收，但既有 `E_TGT_*` 码表没有对应项。
///
/// 正常的两条新判据（点数下限 / 相对 1 kHz 的 +3 dB 硬帽）都有既有子码
/// （`E_TGT_POINTS` / `E_TGT_BOOST`）；这条只在求解器将来新增/收紧判据而本模块还没跟上时
/// 出现 —— 语义是"第 3 步的求解器用户曲线门拒收"，绝不放行。
pub const REASON_SOLVER_GATE: &str = "E_TGT_SOLVER_GATE";

/// 前置组角色（PLAN §3.2①）。
const FRONT_ROLES: [SpeakerRole; 5] = [
    SpeakerRole::L,
    SpeakerRole::R,
    SpeakerRole::C,
    SpeakerRole::Lw,
    SpeakerRole::Rw,
];
/// 环绕组角色（PLAN §3.2①）。
const SURROUND_ROLES: [SpeakerRole; 4] = [
    SpeakerRole::Ls,
    SpeakerRole::Rs,
    SpeakerRole::Lb,
    SpeakerRole::Rb,
];
/// 天空组角色（PLAN §3.2①）。
const HEIGHT_ROLES: [SpeakerRole; 6] = [
    SpeakerRole::Tfl,
    SpeakerRole::Tfr,
    SpeakerRole::Tml,
    SpeakerRole::Tmr,
    SpeakerRole::Trl,
    SpeakerRole::Trr,
];
/// 低音炮组角色（PLAN §3.2①）。
const SUB_ROLES: [SpeakerRole; 2] = [SpeakerRole::Lfe, SpeakerRole::Sub];
/// 自定义组角色（PLAN §3.2①）。
const CUSTOM_ROLES: [SpeakerRole; 1] = [SpeakerRole::Custom];

// ---------------------------------------------------------------------------
// 组派生（布局 -> roles -> channels；不落盘）
// ---------------------------------------------------------------------------

/// 一个已启用的输出喇叭（组派生的输入；来自 audio profile 的已启用输出行）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeakerRow {
    /// DAC 通道号（profile 的 dac）。
    pub channel: u16,
    /// canonical 角色。
    pub role: SpeakerRole,
}

/// 派生出的一个组。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupView {
    /// 组 id（GROUP_IDS 之一）。
    pub id: &'static str,
    /// 该组里实际存在的角色（canonical 顺序）。
    pub roles: Vec<&'static str>,
    /// 该组的 DAC 通道（profile 输出行顺序 = dac 升序）。
    pub channels: Vec<u16>,
    /// 继承来源（all 无、余者继承 all）。
    pub inherits: Option<&'static str>,
}

/// 组派生结果（REST 直接回显；**不落盘**）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupsDerivation {
    /// 推导出的布局标签（G.S.H 或 G.S；派生不出来为 None）。
    pub layout: Option<String>,
    /// SOURCE_AUDIO_PROFILE / SOURCE_UNAVAILABLE。
    pub source: &'static str,
    /// 派生出的组（all 在前，空组不出现在列表里）。
    pub groups: Vec<GroupView>,
    /// 降级/提示原因（键 = JSON 路径）。
    pub reasons: BTreeMap<String, String>,
}

impl GroupsDerivation {
    /// 布局是否可用于校验曲线（能派生且至少有一个组）。
    pub fn is_available(&self) -> bool {
        self.layout.is_some() && !self.groups.is_empty()
    }

    /// 按 id 找组。
    pub fn group(&self, id: &str) -> Option<&GroupView> {
        self.groups.iter().find(|group| group.id == id)
    }
}

/// 布局标签：地面/低音炮/天空的个数（G.S.H；无天空时 G.S）。
///
/// 只数 canonical 角色（SpeakerRole::is_ground/is_low/is_height），Custom/None 不计入
/// 标签（由 derive_groups 记 reason），因此标签是**布局的摘要**而不是猜出来的配置。
pub fn layout_label(rows: &[SpeakerRow]) -> Option<String> {
    let ground = rows.iter().filter(|row| row.role.is_ground()).count();
    let sub = rows.iter().filter(|row| row.role.is_low()).count();
    let height = rows.iter().filter(|row| row.role.is_height()).count();
    if ground + sub + height == 0 {
        return None;
    }
    Some(if height > 0 {
        format!("{ground}.{sub}.{height}")
    } else {
        format!("{ground}.{sub}")
    })
}

fn canonical_roles_matching(
    rows: &[SpeakerRow],
    predicate: impl Fn(SpeakerRole) -> bool,
) -> Vec<&'static str> {
    SpeakerRole::ALL
        .iter()
        .filter(|role| predicate(**role) && rows.iter().any(|row| row.role == **role))
        .map(|role| role.as_str())
        .collect()
}

fn channels_matching(rows: &[SpeakerRow], predicate: impl Fn(SpeakerRole) -> bool) -> Vec<u16> {
    rows.iter()
        .filter(|row| predicate(row.role))
        .map(|row| row.channel)
        .collect()
}

/// 从已启用输出行派生组（纯函数；组定义本身不落盘）。
///
/// - 空 rows -> source:"unavailable" + 空 groups + reason；
/// - None 角色的行被跳过并记 reason（启用但无角色是 profile 的结构性错误，不猜）；
/// - 只有 all 能派生时也记 reason（说明没有前置/环绕/天空/低音炮角色）。
pub fn derive_groups(rows: &[SpeakerRow]) -> GroupsDerivation {
    let mut reasons = BTreeMap::new();
    let mut groups = Vec::new();

    let usable: Vec<SpeakerRow> = rows
        .iter()
        .copied()
        .filter(|row| row.role != SpeakerRole::None)
        .collect();
    let skipped = rows.len() - usable.len();
    if skipped > 0 {
        reasons.insert(
            "groups".to_string(),
            format!(
                "{skipped} enabled output row(s) declare role None; they are not part of any group (fix the audio profile first)"
            ),
        );
    }

    if usable.is_empty() {
        reasons.insert(
            "groups".to_string(),
            "no enabled output channel declares a speaker role, so groups cannot be derived (save an audio profile or write a channel model first)"
                .to_string(),
        );
        return GroupsDerivation {
            layout: None,
            source: SOURCE_UNAVAILABLE,
            groups,
            reasons,
        };
    }

    let layout = layout_label(&usable);
    let custom_count = usable
        .iter()
        .filter(|row| row.role == SpeakerRole::Custom)
        .count();
    if custom_count > 0 {
        reasons.insert(
            "layout".to_string(),
            format!(
                "{custom_count} custom speaker(s) are not counted in the layout label (it counts ground/subwoofer/height roles only); they are still in the custom group and in all"
            ),
        );
    }

    let all_roles: Vec<&'static str> = SpeakerRole::ALL
        .iter()
        .filter(|role| usable.iter().any(|row| row.role == **role))
        .map(|role| role.as_str())
        .collect();
    groups.push(GroupView {
        id: GROUP_ALL,
        roles: all_roles,
        channels: usable.iter().map(|row| row.channel).collect(),
        inherits: None,
    });

    let families: [(&'static str, &[SpeakerRole]); 5] = [
        (GROUP_FRONT, &FRONT_ROLES),
        (GROUP_SURROUND, &SURROUND_ROLES),
        (GROUP_HEIGHT, &HEIGHT_ROLES),
        (GROUP_SUB, &SUB_ROLES),
        (GROUP_CUSTOM, &CUSTOM_ROLES),
    ];
    for (id, roles) in families {
        let in_family = |role: SpeakerRole| roles.contains(&role);
        let channels = channels_matching(&usable, in_family);
        if channels.is_empty() {
            continue;
        }
        groups.push(GroupView {
            id,
            roles: canonical_roles_matching(&usable, in_family),
            channels,
            inherits: Some(GROUP_ALL),
        });
    }

    if groups.len() == 1 {
        reasons.insert(
            "groups".to_string(),
            "only the 'all' group can be derived: no enabled output declares a front/surround/height/sub/custom role"
                .to_string(),
        );
    }

    GroupsDerivation {
        layout,
        source: SOURCE_AUDIO_PROFILE,
        groups,
        reasons,
    }
}

/// 从 daemon 状态派生组：已保存 profile 优先；否则用通道模型派生；都拿不到 -> unavailable。
///
/// 与 channels.rs::profile_role_fields 同源同判据（同一份 audio profile 状态），
/// 区别只是这里要的是"布局"而不是回显字段。二者共建的公共 helper 属 channels.rs 的私有实现，
/// 本任务的写范围不含 channels.rs，故此处保留同形逻辑（不改判定）。
pub fn groups_from_state(state: &DaemonState) -> GroupsDerivation {
    derive_groups_from_sources(state.audio_profile().current(), || state.model().snapshot())
}

/// 从**状态目录**派生组（T28：给只拿到 state_dir 的 job backend 用）。
///
/// 判据与 [`groups_from_state`] 完全同一份实现（[`derive_groups_from_sources`]），只有
/// "store 从哪里来"不同：这里现造 `AudioProfileStore` / `ModelStore` 读同一批文件
/// （`audio-profile.json` / `model.json`）。为什么不让 backend 直接拿 `&DaemonState`：
/// 生产 wiring 是 `main` 用状态目录构造校准 backend（不持有 DaemonState），改那条构造链
/// 属于别的任务；而两条路径必须给出同一个布局，否则"界面能建曲线、求解说布局不可派生"
/// 就是两个真相（D-027 的教训）。
pub fn groups_from_state_dir(state_dir: &Path) -> GroupsDerivation {
    derive_groups_from_sources(
        crate::audio_profile::AudioProfileStore::new(state_dir).current(),
        || crate::model::ModelStore::new(state_dir).snapshot(),
    )
}

/// 组派生的单一实现：已保存 profile 优先；没有保存过时退回通道模型（惰性读，避免无谓 IO）。
fn derive_groups_from_sources(
    current: CurrentProfile,
    model_snapshot: impl FnOnce() -> crate::model::store::Snapshot,
) -> GroupsDerivation {
    let mut reasons = BTreeMap::new();
    let profile = match current {
        CurrentProfile::Saved(saved) => Some(saved.profile),
        CurrentProfile::Default { .. } => {
            let snapshot = model_snapshot();
            if let Some(error) = snapshot.error {
                reasons.insert(
                    "groups".to_string(),
                    format!(
                        "the channel model could not be read ({error}) and no audio profile has been saved, so the layout is unknown"
                    ),
                );
                None
            } else if !snapshot.exists || snapshot.model.channels.is_empty() {
                reasons.insert(
                    "groups".to_string(),
                    "no channel model and no saved audio profile exist yet, so the speaker layout is unknown (nothing is guessed)"
                        .to_string(),
                );
                None
            } else {
                let (derived, model_reasons) =
                    AudioProfile::from_model_with_reasons(&snapshot.model);
                for (field, reason) in model_reasons {
                    reasons.insert(format!("groups.{field}"), reason);
                }
                Some(derived)
            }
        }
        CurrentProfile::Unreadable { reason } => {
            reasons.insert("groups".to_string(), reason);
            None
        }
    };

    let Some(profile) = profile else {
        return GroupsDerivation {
            layout: None,
            source: SOURCE_UNAVAILABLE,
            groups: Vec::new(),
            reasons,
        };
    };

    let rows: Vec<SpeakerRow> = profile
        .outputs
        .iter()
        .filter(|row| row.enabled)
        .map(|row| SpeakerRow {
            channel: row.dac,
            role: row.role,
        })
        .collect();
    let mut derivation = derive_groups(&rows);
    for (field, reason) in reasons {
        derivation.reasons.entry(field).or_insert(reason);
    }
    derivation
}

// ---------------------------------------------------------------------------
// 曲线数据（落盘形状，PLAN §4.4）
// ---------------------------------------------------------------------------

/// 曲线单点（频率/增益）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurvePoint {
    /// 频率（Hz）。
    pub hz: f64,
    /// 增益（dB）。
    pub db: f64,
}

/// 窗帘（目标曲线的有效频段；null = 全带）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Curtains {
    /// 下窗帘（Hz）。
    pub lo_hz: f64,
    /// 上窗帘（Hz）。
    pub hi_hz: f64,
}

/// 点阵覆盖（PLAN §4.4 的"覆盖范围"）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageBlock {
    /// 最小频点（Hz）。
    pub min_hz: f64,
    /// 最大频点（Hz）。
    pub max_hz: f64,
    /// 是否覆盖 20 Hz-20 kHz（未覆盖的曲线一律拒收）。
    pub covers_20_20k: bool,
    /// 20 Hz 处的最终幅度（null = 网格外且 reject）。
    pub at_20hz: Option<f64>,
    /// 20 kHz 处的最终幅度（null = 网格外且 reject）。
    pub at_20khz: Option<f64>,
}

/// boost 报告（PLAN §4.4 的"boost 上限"配套）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoostBlock {
    /// designer 按归一化算出的最大提升（dB，相对 1 kHz）。
    pub computed_db: f64,
    /// computed_db > +6 dB。
    pub warning: bool,
}

/// 曲线内容（**参与 id 计算**；不含时间戳/版本链/id 本身）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveContent {
    /// 布局标签（创建时的派生布局）。
    pub layout: String,
    /// 组 id。
    pub group: String,
    /// 显示名（可选）。
    pub name: Option<String>,
    /// 备注（可选）。
    pub note: Option<String>,
    /// 原始点（用户画的那份，未归一化）。
    pub points: Vec<CurvePoint>,
    /// 点数。
    pub point_count: usize,
    /// 插值方式（本期唯一 log_frequency_linear）。
    pub interpolation: String,
    /// 端点策略（hold/reject）。
    pub edge_policy: String,
    /// 归一化（none/ref_1k/peak）。
    pub normalization: String,
    /// 归一化实际平移（dB，designer 报告）。
    pub normalization_offset_db: f64,
    /// 参考增益（dB）。
    pub reference_gain_db: f64,
    /// 总平移 = 归一化 + 参考增益（dB）。
    pub applied_offset_db: f64,
    /// 覆盖范围。
    pub coverage: CoverageBlock,
    /// boost 报告。
    pub boost: BoostBlock,
    /// boost 上限（dB；请求显式给出，默认 +6 dB，硬上限 +18 dB）。
    pub max_boost_db: f64,
    /// 窗帘（null = 全带）。
    pub curtains: Option<Curtains>,
    /// designer 的 canonical points sha256（求解器/报告对齐用）。
    pub points_sha256: String,
    /// 曲线族（本期只有 magnitude_only）。
    pub family: String,
    /// 来源（本期只有 user）。
    pub source: String,
    /// 复制起点（可选；创建它时参考的曲线 id）。
    pub base_id: Option<String>,
}

/// 落盘的曲线文件（id/sha256 = content 的规范序列化 sha256）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetCurveFile {
    /// schema（CURVE_SCHEMA）。
    pub schema: String,
    /// 内容寻址 id（= content sha256）。
    pub id: String,
    /// 内容 sha256（与 id 同值；PLAN §4.4 要求文件里带 sha256）。
    pub sha256: String,
    /// 创建时刻（RFC3339）。
    pub created_at: String,
    /// 最后写入时刻（RFC3339；superseded_by 变化会更新）。
    pub updated_at: String,
    /// 被哪条新版本取代（PUT 语义；不在 content 里，故不进 id）。
    pub superseded_by: Option<String>,
    /// 曲线内容。
    pub content: CurveContent,
}

impl TargetCurveFile {
    /// 内容 sha256（规范序列化 = struct 字段序的紧凑 JSON）。
    pub fn content_sha256(content: &CurveContent) -> Result<String, String> {
        let bytes = serde_json::to_vec(content)
            .map_err(|error| format!("cannot serialize target curve content: {error}"))?;
        Ok(sha256_hex(&bytes))
    }
}

// ---------------------------------------------------------------------------
// 极小公共工具（与 api.rs 同形；api.rs 的 helper 是私有的，避免改既有 handler 可见性）
// ---------------------------------------------------------------------------

fn now_rfc3339() -> String {
    crate::status::rfc3339_utc(SystemTime::now())
}

fn ok_json(mut value: Value) -> Response {
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(true));
    }
    (StatusCode::OK, Json(value)).into_response()
}

fn created_json(mut value: Value) -> Response {
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_string(), Value::Bool(true));
    }
    (StatusCode::CREATED, Json(value)).into_response()
}

async fn read_json_body(body: Body) -> Result<Value, CalibrationError> {
    let bytes = axum::body::to_bytes(body, MAX_CURVE_BODY)
        .await
        .map_err(|error| {
            CalibrationError::invalid_request(
                "<body>",
                format!("cannot read request body: {error}"),
            )
        })?;
    if bytes.is_empty() {
        return Err(CalibrationError::invalid_request(
            "<body>",
            "request body must be a JSON object",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        CalibrationError::invalid_request(
            "<body>",
            format!("request body must be valid JSON: {error}"),
        )
    })
}

fn reject_unknown_fields(
    object: &Map<String, Value>,
    allowed: &[&str],
    prefix: &str,
) -> Result<(), CalibrationError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            let field = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            return Err(CalibrationError::invalid_request(
                &field,
                format!(
                    "unknown field {field:?}: allowed fields are {}",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

fn query_params(
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Result<HashMap<String, String>, CalibrationError> {
    match query {
        Ok(Query(params)) => Ok(params),
        Err(error) => Err(CalibrationError::invalid_request(
            "<query>",
            error.body_text(),
        )),
    }
}

fn reject_unknown_query(
    params: &HashMap<String, String>,
    allowed: &[&str],
) -> Result<(), CalibrationError> {
    for key in params.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CalibrationError::invalid_request(
                key,
                format!(
                    "unknown query parameter {key:?}: allowed parameters are {}",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// 曲线 id：64 位小写十六进制（内容寻址）。
pub fn is_curve_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// ---------------------------------------------------------------------------
// 错误构造
// ---------------------------------------------------------------------------

/// 曲线内容非法（400，稳定码 E_TARGET_CURVE_INVALID）。
fn invalid_curve(reason: &str, message: impl Into<String>) -> CalibrationError {
    CalibrationError::new(
        StatusCode::BAD_REQUEST,
        E_TARGET_CURVE_INVALID,
        message.into(),
    )
    .with_detail("reason", json!(reason))
}

/// 带字段路径的曲线内容非法。
fn invalid_curve_field(reason: &str, field: &str, message: impl Into<String>) -> CalibrationError {
    invalid_curve(reason, message).with_detail("field", json!(field))
}

/// designer 的 TargetError -> daemon 稳定码（原码进 details.reason，不吞掉）。
fn target_error_to_calibration(error: TargetError) -> CalibrationError {
    let mut calibration = invalid_curve(
        error.code.as_str(),
        format!(
            "target curve rejected by the designer target rules ({}): {}",
            error.code.as_str(),
            error.detail
        ),
    );
    if let Some(field) = error.field {
        calibration = calibration.with_detail("field", json!(field));
    }
    calibration.with_detail("detail", json!(error.detail))
}

fn stored_error(project: &str, id: &str, reason: impl Into<String>) -> CalibrationError {
    CalibrationError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        E_TARGET_CURVE_STORE,
        format!(
            "stored target curve {id} in project {project} is not trustworthy: {}",
            reason.into()
        ),
    )
    .with_detail("project", json!(project))
    .with_detail("id", json!(id))
}

fn not_found(project: &str, id: &str) -> CalibrationError {
    CalibrationError::new(
        StatusCode::NOT_FOUND,
        E_TARGET_CURVE_NOT_FOUND,
        format!("target curve {id} does not exist in project {project}"),
    )
    .with_detail("project", json!(project))
    .with_detail("id", json!(id))
}

// ---------------------------------------------------------------------------
// 请求解析
// ---------------------------------------------------------------------------

/// 一次建/改曲线的入参（已过形状校验，未过语义校验）。
#[derive(Clone, Debug, PartialEq)]
pub struct CurveRequest {
    /// 工程 id（None = 配置的默认工程）。
    pub project: Option<String>,
    /// 声明的布局标签（可选；给了就必须与派生布局一致）。
    pub layout: Option<String>,
    /// 组 id。
    pub group: String,
    /// 点（原始值）。
    pub points: Vec<CurvePoint>,
    /// 插值。
    pub interpolation: Interpolation,
    /// 端点策略。
    pub edge_policy: EdgePolicy,
    /// 归一化。
    pub normalization: Normalization,
    /// 参考增益（dB）。
    pub reference_gain_db: f64,
    /// 窗帘。
    pub curtains: Option<Curtains>,
    /// boost 上限（dB）。
    pub max_boost_db: f64,
    /// 名称。
    pub name: Option<String>,
    /// 备注。
    pub note: Option<String>,
    /// 复制起点。
    pub base_id: Option<String>,
}

const CURVE_REQUEST_FIELDS: [&str; 13] = [
    "project",
    "layout",
    "group",
    "points",
    "interpolation",
    "edge_policy",
    "normalization",
    "reference_gain_db",
    "curtains",
    "max_boost_db",
    "name",
    "note",
    "base_id",
];

fn optional_string(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<String>, CalibrationError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a string or null"),
        )),
    }
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, CalibrationError> {
    match object.get(field) {
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a string"),
        )),
    }
}

fn optional_number(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<f64>, CalibrationError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => Ok(Some(number.as_f64().unwrap_or(f64::NAN))),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a number or null"),
        )),
    }
}

fn required_number(object: &Map<String, Value>, field: &str) -> Result<f64, CalibrationError> {
    let name = field.rsplit('.').next().unwrap_or(field);
    match object.get(name) {
        None => Err(CalibrationError::invalid_request(
            field,
            format!("missing required field {field:?}"),
        )),
        Some(Value::Number(number)) => Ok(number.as_f64().unwrap_or(f64::NAN)),
        Some(_) => Err(CalibrationError::invalid_request(
            field,
            format!("{field} must be a number"),
        )),
    }
}

fn bounded_text(
    value: Option<String>,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>, CalibrationError> {
    match value {
        None => Ok(None),
        Some(text) => {
            let length = text.chars().count();
            if length > max_chars {
                return Err(CalibrationError::invalid_request(
                    field,
                    format!("{field} must be at most {max_chars} characters, got {length}"),
                ));
            }
            if text.chars().any(char::is_control) {
                return Err(CalibrationError::invalid_request(
                    field,
                    format!("{field} must not contain control characters"),
                ));
            }
            Ok(Some(text))
        }
    }
}

fn parse_curtains(value: Option<&Value>) -> Result<Option<Curtains>, CalibrationError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let object = match value {
        Value::Null => return Ok(None),
        Value::Object(object) => object,
        _ => {
            return Err(CalibrationError::invalid_request(
                "curtains",
                "curtains must be an object {lo_hz, hi_hz} or null",
            ))
        }
    };
    reject_unknown_fields(object, &["lo_hz", "hi_hz"], "curtains")?;
    let lo = required_number(object, "curtains.lo_hz")?;
    let hi = required_number(object, "curtains.hi_hz")?;
    Ok(Some(Curtains {
        lo_hz: lo,
        hi_hz: hi,
    }))
}

fn parse_points(value: Option<&Value>) -> Result<Vec<CurvePoint>, CalibrationError> {
    let points = match value {
        None => {
            return Err(CalibrationError::invalid_request(
                "points",
                "missing required field \"points\"",
            ))
        }
        Some(Value::Array(points)) => points,
        Some(_) => {
            return Err(CalibrationError::invalid_request(
                "points",
                "points must be an array of {hz, db} objects",
            ))
        }
    };
    let mut parsed = Vec::with_capacity(points.len());
    for (index, point) in points.iter().enumerate() {
        let object = match point {
            Value::Object(object) => object,
            _ => {
                return Err(CalibrationError::invalid_request(
                    &format!("points[{index}]"),
                    "each point must be an object {hz, db}",
                ))
            }
        };
        reject_unknown_fields(object, &["hz", "db"], &format!("points[{index}]"))?;
        let hz = required_number(object, &format!("points[{index}].hz"))?;
        let db = required_number(object, &format!("points[{index}].db"))?;
        parsed.push(CurvePoint { hz, db });
    }
    Ok(parsed)
}

/// 解析一次建/改请求（形状/类型/未知字段；语义留给 build_content）。
pub fn parse_curve_request(object: &Map<String, Value>) -> Result<CurveRequest, CalibrationError> {
    reject_unknown_fields(object, &CURVE_REQUEST_FIELDS, "")?;
    let project = bounded_text(
        optional_string(object, "project")?,
        "project",
        MAX_PROJECT_ID_CHARS,
    )?;
    let layout = bounded_text(optional_string(object, "layout")?, "layout", 16)?;
    let group = required_string(object, "group")?;
    let points = parse_points(object.get("points"))?;

    let interpolation = match optional_string(object, "interpolation")? {
        None => Interpolation::LogFrequencyLinear,
        Some(text) => Interpolation::from_id(&text).ok_or_else(|| {
            invalid_curve_field(
                "E_TGT_INTERP",
                "interpolation",
                format!(
                    "interpolation must be \"{INTERPOLATION_LOG_LINEAR}\" (the only interpolation this project allows), got {text:?}"
                ),
            )
        })?,
    };
    let edge_policy = match optional_string(object, "edge_policy")? {
        None => EdgePolicy::Hold,
        Some(text) => EdgePolicy::from_id(&text).ok_or_else(|| {
            invalid_curve_field(
                "E_TGT_EDGE",
                "edge_policy",
                format!("edge_policy must be \"hold\" or \"reject\", got {text:?}"),
            )
        })?,
    };
    let normalization = match optional_string(object, "normalization")? {
        None => Normalization::Ref1k,
        Some(text) => Normalization::from_id(&text).ok_or_else(|| {
            invalid_curve_field(
                "E_TGT_NORM",
                "normalization",
                format!("normalization must be \"none\", \"ref_1k\" or \"peak\", got {text:?}"),
            )
        })?,
    };

    let reference_gain_db = optional_number(object, "reference_gain_db")?.unwrap_or(0.0);
    let curtains = parse_curtains(object.get("curtains"))?;
    let max_boost_db = optional_number(object, "max_boost_db")?.unwrap_or(DEFAULT_MAX_BOOST_DB);
    let name = bounded_text(optional_string(object, "name")?, "name", MAX_NAME_CHARS)?;
    let note = bounded_text(optional_string(object, "note")?, "note", MAX_NOTE_CHARS)?;
    let base_id = optional_string(object, "base_id")?;
    if let Some(id) = base_id.as_deref() {
        if !is_curve_id(id) {
            return Err(CalibrationError::invalid_request(
                "base_id",
                "base_id must be a 64-character lowercase hex curve id",
            ));
        }
    }

    Ok(CurveRequest {
        project,
        layout,
        group,
        points,
        interpolation,
        edge_policy,
        normalization,
        reference_gain_db,
        curtains,
        max_boost_db,
        name,
        note,
        base_id,
    })
}

// ---------------------------------------------------------------------------
// 语义校验 + 内容构建
// ---------------------------------------------------------------------------

fn designer_json(request: &CurveRequest) -> Value {
    let points: Vec<Value> = request
        .points
        .iter()
        .map(|point| json!({"freq_hz": point.hz, "mag_db": point.db}))
        .collect();
    json!({
        "schema": khaen_designer::targets::TARGET_SCHEMA,
        "frequency_unit": "Hz",
        "magnitude_unit": "dB",
        "runtime_rate": DEFAULT_RUNTIME_RATE_HZ,
        "normalization": request.normalization.as_str(),
        "reference_gain_db": request.reference_gain_db,
        "interpolation": request.interpolation.as_str(),
        "edge_policy": request.edge_policy.as_str(),
        "points": points,
    })
}

/// 用 designer 的导入器做权威校验（点数/频率/顺序/覆盖/boost 硬上限/枚举）。
fn import_with_designer(request: &CurveRequest) -> Result<TargetCurve, CalibrationError> {
    let bytes = serde_json::to_vec(&designer_json(request)).map_err(|error| {
        CalibrationError::invalid_request(
            "<body>",
            format!("cannot serialize the curve for validation: {error}"),
        )
    })?;
    // allow_boost 恒 true：本端点的显式 max_boost_db 就是 allow_boost 信号，
    // 真正的上限由下面的 cap 检查 + designer 的 +18 dB 硬上限双重把关（不静默抬低频）。
    let options = ImportOptions::new(DEFAULT_RUNTIME_RATE_HZ)
        .with_allow_boost(true)
        .with_require_20_20k_coverage(true);
    import_json_bytes(&bytes, &options).map_err(target_error_to_calibration)
}

/// 用 designer 的导入器把**已落盘**的曲线内容在指定采样率下重新导入（校准第 3 步求解用）。
///
/// 为什么需要重导入：曲线文件的 points 与采样率无关，但 designer 的 TargetCurve 携带
/// runtime_rate（落盘时固定 DEFAULT_RUNTIME_RATE_HZ）；求解必须拿到 runtime_rate == 求解
/// 采样率的 TargetCurve，否则 PEQ fit 会以 E_FIT_TARGET 拒绝。重导入走**同一条** designer
/// 校验门（点数/顺序/覆盖 20 Hz-20 kHz/boost 硬上限），不另写第二份校验；失败返回人读原因
/// （求解 job 把它翻成稳定码 `E_TARGET_CURVE_INVALID`）。
pub fn import_curve_at_rate(
    content: &CurveContent,
    sample_rate_hz: u32,
) -> Result<TargetCurve, String> {
    let points: Vec<Value> = content
        .points
        .iter()
        .map(|point| json!({"freq_hz": point.hz, "mag_db": point.db}))
        .collect();
    let document = json!({
        "schema": khaen_designer::targets::TARGET_SCHEMA,
        "frequency_unit": "Hz",
        "magnitude_unit": "dB",
        "runtime_rate": f64::from(sample_rate_hz),
        "normalization": &content.normalization,
        "reference_gain_db": content.reference_gain_db,
        "interpolation": &content.interpolation,
        "edge_policy": &content.edge_policy,
        "points": points,
    });
    let bytes = serde_json::to_vec(&document)
        .map_err(|error| format!("cannot serialize the curve for import: {error}"))?;
    let options = ImportOptions::new(f64::from(sample_rate_hz))
        .with_allow_boost(true)
        .with_require_20_20k_coverage(true);
    import_json_bytes(&bytes, &options).map_err(|error| format!("{error}"))
}

/// 有限性检查（JSON 数字本身有限，但这里是 daemon 侧的独立防线，不依赖解析器行为）。
fn validate_finite_points(request: &CurveRequest) -> Result<(), CalibrationError> {
    for (index, point) in request.points.iter().enumerate() {
        if !point.db.is_finite() {
            return Err(invalid_curve_field(
                "E_TGT_NAN",
                &format!("points[{index}].db"),
                format!(
                    "points[{index}].db must be a finite number, got {}",
                    point.db
                ),
            ));
        }
        if !point.hz.is_finite() || point.hz <= 0.0 {
            return Err(invalid_curve_field(
                "E_TGT_FREQ_INVALID",
                &format!("points[{index}].hz"),
                format!(
                    "points[{index}].hz must be a finite frequency above 0 Hz, got {}",
                    point.hz
                ),
            ));
        }
    }
    if !request.reference_gain_db.is_finite() {
        return Err(invalid_curve_field(
            "E_TGT_GAIN_RANGE",
            "reference_gain_db",
            "reference_gain_db must be a finite number",
        ));
    }
    Ok(())
}

fn validate_curtains(request: &CurveRequest) -> Result<(), CalibrationError> {
    let Some(curtains) = request.curtains else {
        return Ok(());
    };
    if !curtains.lo_hz.is_finite() || !curtains.hi_hz.is_finite() {
        return Err(invalid_curve_field(
            "curtains_range",
            "curtains",
            "curtains.lo_hz and curtains.hi_hz must be finite numbers",
        ));
    }
    if curtains.lo_hz >= curtains.hi_hz {
        return Err(invalid_curve_field(
            "curtains_order",
            "curtains",
            format!(
                "curtains.lo_hz ({}) must be strictly below curtains.hi_hz ({})",
                curtains.lo_hz, curtains.hi_hz
            ),
        ));
    }
    if curtains.lo_hz < COVERAGE_LO_HZ || curtains.hi_hz > COVERAGE_HI_HZ {
        return Err(invalid_curve_field(
            "curtains_range",
            "curtains",
            format!(
                "curtains must stay inside {COVERAGE_LO_HZ} Hz - {COVERAGE_HI_HZ} Hz, got {} Hz - {} Hz",
                curtains.lo_hz, curtains.hi_hz
            ),
        ));
    }
    if request.edge_policy == EdgePolicy::Reject {
        let first = request.points.first().map(|point| point.hz);
        let last = request.points.last().map(|point| point.hz);
        if let (Some(first), Some(last)) = (first, last) {
            if curtains.lo_hz < first || curtains.hi_hz > last {
                return Err(invalid_curve_field(
                    "curtains_outside_points",
                    "curtains",
                    format!(
                        "edge_policy=reject forbids extrapolation, so curtains ({}, {}) must stay inside the point grid ({first}, {last})",
                        curtains.lo_hz, curtains.hi_hz
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// 求解器用户曲线门的 reason 子码（**只决定 `details.reason` 文案**，不改变放行/拒收）。
///
/// 判定永远来自求解器 `validate_user_target_curve_points`（单一真源）；它只给
/// `code + message`，本函数按**求解器导出的常量**翻译成既有码表：
/// - 点数不足 -> `E_TGT_POINTS`（阈值取 `USER_CURVE_MIN_POINTS`，不抄数字）；
/// - 相对 1 kHz 的 boost 超硬帽 -> `E_TGT_BOOST`（阈值取 `USER_CURVE_MAX_BOOST_DB`，
///   数值用 designer 报告里同一个"相对 1 kHz 的最大 boost" `report.max_boost_db`）；
/// - 其余（求解器将来新增/收紧的判据）-> [`REASON_SOLVER_GATE`] 兜底。
///
/// 最坏情况：求解器改判据而这里没跟上 -> reason 变兜底码；结论（拒收）不变，因为
/// 门本身就是求解器那个函数。
fn solver_gate_reason(point_count: usize, boost_db: f64) -> &'static str {
    if point_count < USER_CURVE_MIN_POINTS {
        return "E_TGT_POINTS";
    }
    if boost_db > USER_CURVE_MAX_BOOST_DB + BOOST_EPS_DB {
        return "E_TGT_BOOST";
    }
    REASON_SOLVER_GATE
}

/// 落盘前的求解器用户曲线门（**与 `calibration_solve` job 同一个函数**，不复制第二份规则）。
///
/// 为什么要有这一层（2026-12-13 四步 E2E 实测，job-0013）：第 2 步（本端点）与第 3 步
/// （solve job）此前是两套下限 —— 本端点只走 designer 导入门（点数 >= 2、boost <= 请求的 cap，
/// 默认 +6 dB），求解器另有 `USER_CURVE_MIN_POINTS = 8` 与相对 1 kHz 的 +3 dB 硬帽。于是
/// 6 点曲线在这里 **201 保存成功**、到第 3 步才 `E_TARGET_CURVE_INVALID`。现在落盘前调用
/// 求解器自己的 `validate_user_target_curve_points`，让"能存下来的曲线一定能求解"。
///
/// 喂给求解器的是**求解器同一份派生点**：`raw_points()` + `final_mag_db()`（归一化 +
/// reference_gain 之后的最终幅度），与 peq_fit 内部 `validate_user_target_curve` 的构造一致；
/// 因此两端的点数 / 覆盖 / 单调 / boost 判据对同一份曲线得出同一个结论。
fn validate_solver_user_curve(curve: &TargetCurve) -> Result<(), CalibrationError> {
    let points: Vec<SolverCurvePoint> = curve
        .raw_points()
        .iter()
        .zip(curve.final_mag_db())
        .map(|(point, mag_db)| SolverCurvePoint::new(point.freq_hz, *mag_db))
        .collect();
    match validate_user_target_curve_points(&points) {
        Ok(()) => Ok(()),
        Err(error) => {
            let reason = solver_gate_reason(points.len(), curve.report().max_boost_db);
            let message = error.message;
            Err(invalid_curve_field(
                reason,
                "points",
                format!(
                    "the curve is rejected by the same user-curve gate the calibration_solve job applies \
                     (khaen_calibration::peq_fit::validate_user_target_curve_points, {}): {message}; \
                     the curve is NOT stored, so step 2 never accepts a curve that step 3 would reject",
                    error.code
                ),
            )
            .with_detail("detail", json!(message)))
        }
    }
}

/// 构建曲线内容：组匹配 -> 有限性 -> 窗帘 -> designer 权威校验 -> 覆盖 -> boost 上限
/// -> 求解器用户曲线门（与第 3 步同一个函数）。
///
/// **不静默修正**：超 cap 的 boost、未覆盖 20 Hz-20 kHz、窗帘越界、求解器会拒的点列都直接拒收，
/// 不裁剪、不重采样、不填默认点。
pub fn build_content(
    request: &CurveRequest,
    derivation: &GroupsDerivation,
) -> Result<CurveContent, CalibrationError> {
    if !derivation.is_available() {
        let reason = derivation
            .reasons
            .get("groups")
            .cloned()
            .unwrap_or_else(|| "the speaker layout could not be derived".to_string());
        return Err(invalid_curve_field(
            "layout_unavailable",
            "layout",
            format!(
                "target curves are validated against the current speaker layout, but it is unavailable ({reason}); save an audio profile (or write a channel model) first"
            ),
        ));
    }
    let layout = derivation
        .layout
        .clone()
        .expect("is_available() implies a layout label");
    if let Some(declared) = request.layout.as_deref() {
        if declared != layout {
            return Err(CalibrationError::invalid_request(
                "layout",
                format!(
                    "layout {declared:?} does not match the current speaker layout {layout:?}; the daemon derives the layout from the audio profile, callers must not invent it"
                ),
            ));
        }
    }
    let Some(group) = derivation.group(&request.group) else {
        return Err(invalid_curve_field(
            "group_not_in_layout",
            "group",
            format!(
                "group {:?} is not part of layout {layout:?}; derived groups are {}",
                request.group,
                derivation
                    .groups
                    .iter()
                    .map(|group| group.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    };
    if group.channels.is_empty() {
        return Err(invalid_curve_field(
            "group_has_no_channels",
            "group",
            format!(
                "group {:?} has no enabled output channel in layout {layout:?}",
                request.group
            ),
        ));
    }

    validate_finite_points(request)?;
    validate_curtains(request)?;

    if !request.max_boost_db.is_finite()
        || request.max_boost_db < 0.0
        || request.max_boost_db > BOOST_HARD_LIMIT_DB
    {
        return Err(invalid_curve_field(
            "E_TGT_BOOST",
            "max_boost_db",
            format!(
                "max_boost_db must be a finite number in [0, {BOOST_HARD_LIMIT_DB}] dB (the hard limit is not negotiable and is never silently clamped), got {}",
                request.max_boost_db
            ),
        ));
    }

    let curve = import_with_designer(request)?;
    let report = curve.report();

    if !report.covers_20_20k {
        return Err(invalid_curve_field(
            "coverage",
            "points",
            format!(
                "points must cover the full {COVERAGE_LO_HZ} Hz - {COVERAGE_HI_HZ} Hz range (PLAN §4.4), but the grid covers {} Hz - {} Hz; add endpoint points instead of relying on extrapolation",
                report.min_freq_hz, report.max_freq_hz
            ),
        ));
    }
    if report.max_boost_db > request.max_boost_db + BOOST_EPS_DB {
        return Err(invalid_curve_field(
            "E_TGT_BOOST",
            "points",
            format!(
                "the curve boosts {:.3} dB relative to 1 kHz, which exceeds this curve's max_boost_db cap of {:.3} dB (hard limit +{BOOST_HARD_LIMIT_DB} dB); lower the points or raise max_boost_db explicitly - nothing is clamped",
                report.max_boost_db, request.max_boost_db
            ),
        ));
    }

    // 第 2 步 / 第 3 步同一条用户曲线门（单一真源）：求解器会拒的曲线在这里就 400，不落盘。
    // 放在 designer 门之后：designer 能给的更精确 reason 不被更泛的求解器错误覆盖。
    validate_solver_user_curve(&curve)?;

    Ok(CurveContent {
        layout,
        group: request.group.clone(),
        name: request.name.clone(),
        note: request.note.clone(),
        points: request.points.clone(),
        point_count: report.point_count,
        interpolation: request.interpolation.as_str().to_string(),
        edge_policy: request.edge_policy.as_str().to_string(),
        normalization: request.normalization.as_str().to_string(),
        normalization_offset_db: report.normalization_offset_db,
        reference_gain_db: request.reference_gain_db,
        applied_offset_db: report.applied_offset_db,
        coverage: CoverageBlock {
            min_hz: report.min_freq_hz,
            max_hz: report.max_freq_hz,
            covers_20_20k: report.covers_20_20k,
            at_20hz: report.at_20hz.value,
            at_20khz: report.at_20khz.value,
        },
        boost: BoostBlock {
            computed_db: report.max_boost_db,
            warning: report.boost_warning,
        },
        max_boost_db: request.max_boost_db,
        curtains: request.curtains,
        points_sha256: report.canonical_points_sha256.clone(),
        family: FAMILY_MAGNITUDE_ONLY.to_string(),
        source: SOURCE_USER.to_string(),
        base_id: request.base_id.clone(),
    })
}

// ---------------------------------------------------------------------------
// 落盘
// ---------------------------------------------------------------------------

/// 工程根：projects/<project>/（状态目录下）。
pub fn project_root(state_dir: &Path, project: &str) -> PathBuf {
    state_dir
        .join(crate::calibration::measure_job::PROJECTS_DIR)
        .join(project)
}

/// 工程的目标曲线目录：projects/<project>/targets/。
pub fn targets_dir(state_dir: &Path, project: &str) -> PathBuf {
    project_root(state_dir, project).join(TARGETS_DIR)
}

/// 一条曲线的文件路径。
pub fn curve_path(state_dir: &Path, project: &str, id: &str) -> PathBuf {
    targets_dir(state_dir, project).join(format!("{id}.json"))
}

/// 读失败的两类：不存在（404）与不可信（500）。
#[derive(Debug)]
pub enum CurveReadError {
    /// 文件不存在。
    NotFound,
    /// 文件存在但读不出来/内容与 id 不符。
    Corrupt(String),
}

impl CurveReadError {
    /// 人读原因（进 reasons / 错误消息）。
    pub fn reason(&self) -> String {
        match self {
            Self::NotFound => "the curve file does not exist".to_string(),
            Self::Corrupt(reason) => reason.clone(),
        }
    }
}

/// 读一条曲线并**回读校验**（schema、id 格式、sha256 与 content sha256 三方一致）。
pub fn read_curve_file(path: &Path) -> Result<TargetCurveFile, CurveReadError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CurveReadError::NotFound)
        }
        Err(error) => {
            return Err(CurveReadError::Corrupt(format!(
                "cannot read {}: {error}",
                path.display()
            )))
        }
    };
    parse_curve_file_bytes(&bytes, &path.display().to_string())
}

/// M1-08：解析并校验一条曲线的原始字节（来源可以是不可变 job bundle，不只磁盘活工程）。
/// `label` 只用于人读错误，不参与身份校验。
pub fn parse_curve_file_bytes(
    bytes: &[u8],
    label: &str,
) -> Result<TargetCurveFile, CurveReadError> {
    let file: TargetCurveFile = serde_json::from_slice(bytes).map_err(|error| {
        CurveReadError::Corrupt(format!("{label} is not a valid curve file: {error}"))
    })?;
    if file.schema != CURVE_SCHEMA {
        return Err(CurveReadError::Corrupt(format!(
            "{label} has schema {:?}, expected {CURVE_SCHEMA:?}",
            file.schema
        )));
    }
    if !is_curve_id(&file.id) {
        return Err(CurveReadError::Corrupt(format!(
            "{label} has a malformed curve id {:?}",
            file.id
        )));
    }
    let expected =
        TargetCurveFile::content_sha256(&file.content).map_err(CurveReadError::Corrupt)?;
    if file.id != expected || file.sha256 != expected {
        return Err(CurveReadError::Corrupt(format!(
            "{label} records id {} / sha256 {} but its content hashes to {expected}",
            file.id, file.sha256
        )));
    }
    Ok(file)
}

fn write_curve_file(path: &Path, file: &TargetCurveFile) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(file)
        .map_err(|error| format!("cannot serialize target curve: {error}"))?;
    write_atomic(path, &bytes, 0o600)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// 指向一条曲线的其它曲线，分成两类：
/// - `as_base`：别的曲线把 `id` 当 base_id —— 真实依赖，任何情况下都挡删除；
/// - `as_superseded_by`：别的曲线用 superseded_by 指向 `id`（旧版本 → 新版本的前向版本指针）。
///   删除版本链末端（当前版本）时这些前驱会被提升回当前，所以它们不挡删除；
///   但删除一个自身已被取代的历史版本时，这些前驱仍会挡删除（不能留下悬空前向指针）。
#[derive(Default)]
struct CurveReferences {
    as_base: Vec<String>,
    as_superseded_by: Vec<String>,
}

fn curve_references(dir: &Path, id: &str) -> CurveReferences {
    let mut references = CurveReferences::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return references;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Ok(file) = read_curve_file(&path) else {
            continue;
        };
        if file.id == id {
            continue;
        }
        let as_base = file.content.base_id.as_deref() == Some(id);
        let as_superseder = file.superseded_by.as_deref() == Some(id);
        if as_base {
            references.as_base.push(file.id.clone());
        }
        if as_superseder {
            references.as_superseded_by.push(file.id);
        }
    }
    references
}

/// 读整个工程的曲线（不可信文件进 reasons，不进返回值；不伪造）。
fn read_project_curves(dir: &Path) -> (Vec<TargetCurveFile>, BTreeMap<String, String>) {
    let mut curves = Vec::new();
    let mut reasons = BTreeMap::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (curves, reasons),
        Err(error) => {
            reasons.insert(
                "curves".to_string(),
                format!("cannot read {}: {error}", dir.display()),
            );
            return (curves, reasons);
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    paths.sort();
    for path in paths {
        match read_curve_file(&path) {
            Ok(file) => curves.push(file),
            Err(error) => {
                let name = path
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                reasons.insert(
                    format!("curves.{name}"),
                    format!(
                        "{} (the file is not a trustworthy curve and is not listed)",
                        error.reason()
                    ),
                );
            }
        }
    }
    (curves, reasons)
}

// ---------------------------------------------------------------------------
// 回显
// ---------------------------------------------------------------------------

fn curve_detail_map(
    project: &str,
    file: &TargetCurveFile,
    derivation: &GroupsDerivation,
    reasons: &mut BTreeMap<String, String>,
) -> Map<String, Value> {
    let content = &file.content;
    let layout_current = derivation.layout.clone();
    let layout_matches_current = layout_current
        .as_deref()
        .map(|current| current == content.layout);
    if layout_matches_current == Some(false) {
        reasons.insert(
            "curve.layout".to_string(),
            format!(
                "this curve was created for layout {:?} but the current speaker layout is {:?}; group membership may differ (the stored curve is returned unchanged)",
                content.layout, layout_current.clone().unwrap_or_default()
            ),
        );
    }
    if layout_current.is_none() {
        reasons.insert(
            "curve.layout".to_string(),
            derivation
                .reasons
                .get("groups")
                .cloned()
                .unwrap_or_else(|| "the current speaker layout is unavailable".to_string()),
        );
    }
    let group_channels = derivation
        .group(&content.group)
        .map(|group| group.channels.clone());
    if layout_current.is_some() && group_channels.is_none() {
        reasons.insert(
            "curve.group".to_string(),
            format!(
                "group {:?} does not exist in the current speaker layout; the stored curve is returned unchanged",
                content.group
            ),
        );
    }

    let mut object = Map::new();
    object.insert("schema".to_string(), json!(CURVE_SCHEMA));
    object.insert("project".to_string(), json!(project));
    object.insert("id".to_string(), json!(file.id));
    object.insert("sha256".to_string(), json!(file.sha256));
    object.insert("created_at".to_string(), json!(file.created_at));
    object.insert("updated_at".to_string(), json!(file.updated_at));
    object.insert("superseded_by".to_string(), json!(file.superseded_by));
    object.insert("layout".to_string(), json!(content.layout));
    object.insert("layout_current".to_string(), json!(layout_current));
    object.insert(
        "layout_matches_current".to_string(),
        json!(layout_matches_current),
    );
    object.insert("group".to_string(), json!(content.group));
    object.insert("group_channels".to_string(), json!(group_channels));
    object.insert("name".to_string(), json!(content.name));
    object.insert("note".to_string(), json!(content.note));
    object.insert("points".to_string(), json!(content.points));
    object.insert("point_count".to_string(), json!(content.point_count));
    object.insert("interpolation".to_string(), json!(content.interpolation));
    object.insert("edge_policy".to_string(), json!(content.edge_policy));
    object.insert("normalization".to_string(), json!(content.normalization));
    object.insert(
        "normalization_offset_db".to_string(),
        json!(content.normalization_offset_db),
    );
    object.insert(
        "reference_gain_db".to_string(),
        json!(content.reference_gain_db),
    );
    object.insert(
        "applied_offset_db".to_string(),
        json!(content.applied_offset_db),
    );
    object.insert("coverage".to_string(), json!(content.coverage));
    object.insert("boost".to_string(), json!(content.boost));
    object.insert("max_boost_db".to_string(), json!(content.max_boost_db));
    object.insert("curtains".to_string(), json!(content.curtains));
    object.insert("points_sha256".to_string(), json!(content.points_sha256));
    object.insert("family".to_string(), json!(content.family));
    object.insert("source".to_string(), json!(content.source));
    object.insert("base_id".to_string(), json!(content.base_id));
    object
}

fn curve_summary_map(file: &TargetCurveFile) -> Value {
    let content = &file.content;
    json!({
        "schema": CURVE_SCHEMA,
        "id": file.id,
        "sha256": file.sha256,
        "created_at": file.created_at,
        "updated_at": file.updated_at,
        "superseded_by": file.superseded_by,
        "layout": content.layout,
        "group": content.group,
        "name": content.name,
        "note": content.note,
        "point_count": content.point_count,
        "interpolation": content.interpolation,
        "edge_policy": content.edge_policy,
        "normalization": content.normalization,
        "max_boost_db": content.max_boost_db,
        "curtains": content.curtains,
        "coverage": content.coverage,
        "boost": content.boost,
        "points_sha256": content.points_sha256,
        "family": content.family,
        "source": content.source,
        "base_id": content.base_id,
    })
}

// ---------------------------------------------------------------------------
// 工程/请求辅助
// ---------------------------------------------------------------------------

fn resolve_project(value: Option<&str>) -> Result<String, CalibrationError> {
    let inputs = MeasureJobInputs {
        project: value.map(str::to_string),
        ..MeasureJobInputs::default()
    };
    let default_project = default_project_from_env();
    resolve_project_id(&inputs, &default_project)
        .map_err(|(field, reason)| CalibrationError::invalid_request(&field, reason))
}

fn validate_curve_id(id: &str) -> Result<(), CalibrationError> {
    if is_curve_id(id) {
        Ok(())
    } else {
        Err(CalibrationError::invalid_request(
            "curve_id",
            "curve_id must be 64 lowercase hex characters (the content-addressed id returned when the curve was created)",
        ))
    }
}

// ---------------------------------------------------------------------------
// GET /api/calibration/groups
// ---------------------------------------------------------------------------

/// GET /api/calibration/groups[?layout=]：按当前布局派生组（组定义不落盘）。
pub(crate) async fn get_groups(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let params = match query_params(query) {
        Ok(params) => params,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = reject_unknown_query(&params, &["layout"]) {
        return error.into_response();
    }
    let derivation = groups_from_state(&state);
    if let Some(declared) = params.get("layout") {
        if let Some(current) = derivation.layout.as_deref() {
            if declared != current {
                return CalibrationError::invalid_request(
                    "layout",
                    format!(
                        "layout {declared:?} does not match the current speaker layout {current:?}; groups are derived from the audio profile, callers must not invent the layout"
                    ),
                )
                .into_response();
            }
        }
    }
    let groups: Vec<Value> = derivation
        .groups
        .iter()
        .map(|group| {
            json!({
                "id": group.id,
                "roles": group.roles,
                "channels": group.channels,
                "inherits": group.inherits,
            })
        })
        .collect();
    ok_json(json!({
        "schema": GROUPS_SCHEMA,
        "layout": derivation.layout,
        "source": derivation.source,
        "groups": groups,
        "reasons": derivation.reasons,
    }))
}

// ---------------------------------------------------------------------------
// POST /api/calibration/target-curves
// ---------------------------------------------------------------------------

fn finish_detail(
    status_created: bool,
    project: &str,
    file: &TargetCurveFile,
    derivation: &GroupsDerivation,
    extra: Option<(&str, Value)>,
) -> Response {
    let mut reasons = BTreeMap::new();
    let mut map = curve_detail_map(project, file, derivation, &mut reasons);
    map.insert("reasons".to_string(), json!(reasons));
    if let Some((key, value)) = extra {
        map.insert(key.to_string(), value);
    }
    if status_created {
        created_json(Value::Object(map))
    } else {
        ok_json(Value::Object(map))
    }
}

/// POST /api/calibration/target-curves：新建（内容寻址；同内容幂等 200）。
pub(crate) async fn create_target_curve(
    State(state): State<Arc<DaemonState>>,
    body: Body,
) -> Response {
    let value = match read_json_body(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let object = match value {
        Value::Object(object) => object,
        _ => {
            return CalibrationError::invalid_request(
                "<body>",
                "request body must be a JSON object",
            )
            .into_response()
        }
    };
    let request = match parse_curve_request(&object) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let project = match resolve_project(request.project.as_deref()) {
        Ok(project) => project,
        Err(error) => return error.into_response(),
    };
    let derivation = groups_from_state(&state);
    let content = match build_content(&request, &derivation) {
        Ok(content) => content,
        Err(error) => return error.into_response(),
    };
    if let Some(base_id) = content.base_id.as_deref() {
        let base_path = curve_path(state.state_dir(), &project, base_id);
        if let Err(error) = read_curve_file(&base_path) {
            return match error {
                CurveReadError::NotFound => CalibrationError::invalid_request(
                    "base_id",
                    format!(
                        "base_id must reference an existing target curve in project {project:?}; {base_id} was not found"
                    ),
                )
                .into_response(),
                CurveReadError::Corrupt(reason) => {
                    stored_error(&project, base_id, reason).into_response()
                }
            };
        }
    }
    let id = match TargetCurveFile::content_sha256(&content) {
        Ok(id) => id,
        Err(reason) => return stored_error(&project, "<new>", reason).into_response(),
    };
    let path = curve_path(state.state_dir(), &project, &id);
    match read_curve_file(&path) {
        Ok(existing) => {
            return finish_detail(false, &project, &existing, &derivation, None);
        }
        Err(CurveReadError::NotFound) => {}
        Err(CurveReadError::Corrupt(reason)) => {
            return stored_error(&project, &id, reason).into_response()
        }
    }
    let now = now_rfc3339();
    let file = TargetCurveFile {
        schema: CURVE_SCHEMA.to_string(),
        id: id.clone(),
        sha256: id.clone(),
        created_at: now.clone(),
        updated_at: now,
        superseded_by: None,
        content,
    };
    if let Err(reason) = write_curve_file(&path, &file) {
        return stored_error(&project, &id, reason).into_response();
    }
    // 回读一致性：写完立刻按磁盘内容重算并核对（写路径的验收判据）。
    match read_curve_file(&path) {
        Ok(readback) if readback == file => {
            finish_detail(true, &project, &readback, &derivation, None)
        }
        Ok(_) => stored_error(
            &project,
            &id,
            "the curve read back from disk differs from the curve that was written",
        )
        .into_response(),
        Err(error) => stored_error(&project, &id, error.reason()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// GET /api/calibration/target-curves
// ---------------------------------------------------------------------------

fn parse_limit(params: &HashMap<String, String>) -> Result<usize, CalibrationError> {
    match params.get("limit") {
        None => Ok(DEFAULT_LIMIT),
        Some(text) => {
            let value = text.trim().parse::<usize>().map_err(|_| {
                CalibrationError::invalid_request("limit", "limit must be an integer")
            })?;
            if !(1..=MAX_LIMIT).contains(&value) {
                return Err(CalibrationError::invalid_request(
                    "limit",
                    format!("limit must be in 1..={MAX_LIMIT}"),
                ));
            }
            Ok(value)
        }
    }
}

fn parse_offset(params: &HashMap<String, String>) -> Result<usize, CalibrationError> {
    match params.get("offset") {
        None => Ok(0),
        Some(text) => text.trim().parse::<usize>().map_err(|_| {
            CalibrationError::invalid_request("offset", "offset must be a non-negative integer")
        }),
    }
}

fn parse_bool_flag(params: &HashMap<String, String>, key: &str) -> Result<bool, CalibrationError> {
    match params.get(key).map(String::as_str) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(other) => Err(CalibrationError::invalid_request(
            key,
            format!("{key} must be \"true\" or \"false\", got {other:?}"),
        )),
    }
}

/// GET /api/calibration/target-curves：列表（默认不含被取代的版本）。
pub(crate) async fn list_target_curves(
    State(state): State<Arc<DaemonState>>,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let params = match query_params(query) {
        Ok(params) => params,
        Err(error) => return error.into_response(),
    };
    let allowed = [
        "project",
        "layout",
        "group",
        "include_superseded",
        "limit",
        "offset",
    ];
    if let Err(error) = reject_unknown_query(&params, &allowed) {
        return error.into_response();
    }
    let project = match resolve_project(params.get("project").map(String::as_str)) {
        Ok(project) => project,
        Err(error) => return error.into_response(),
    };
    let include_superseded = match parse_bool_flag(&params, "include_superseded") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let limit = match parse_limit(&params) {
        Ok(limit) => limit,
        Err(error) => return error.into_response(),
    };
    let offset = match parse_offset(&params) {
        Ok(offset) => offset,
        Err(error) => return error.into_response(),
    };
    let derivation = groups_from_state(&state);
    if let Some(declared) = params.get("layout") {
        if let Some(current) = derivation.layout.as_deref() {
            if declared != current {
                return CalibrationError::invalid_request(
                    "layout",
                    format!(
                        "layout {declared:?} does not match the current speaker layout {current:?}"
                    ),
                )
                .into_response();
            }
        }
    }
    let dir = targets_dir(state.state_dir(), &project);
    let (mut curves, mut reasons) = read_project_curves(&dir);
    if !dir.exists() {
        reasons.insert(
            "curves".to_string(),
            format!(
                "no target curves have been written for project {project:?} yet (directory {} does not exist)",
                dir.display()
            ),
        );
    }
    if !include_superseded {
        curves.retain(|curve| curve.superseded_by.is_none());
    }
    if let Some(group) = params.get("group") {
        curves.retain(|curve| &curve.content.group == group);
    }
    curves.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    let total = curves.len();
    let page: Vec<Value> = curves
        .iter()
        .skip(offset)
        .take(limit)
        .map(curve_summary_map)
        .collect();
    ok_json(json!({
        "schema": CURVES_SCHEMA,
        "project": project,
        "total": total,
        "limit": limit,
        "offset": offset,
        "curves": page,
        "reasons": reasons,
    }))
}

// ---------------------------------------------------------------------------
// GET /api/calibration/target-curves/{id}
// ---------------------------------------------------------------------------

/// GET /api/calibration/target-curves/{id}：详情（含当前布局核对，不改存储）。
pub(crate) async fn get_target_curve(
    State(state): State<Arc<DaemonState>>,
    UrlPath(curve_id): UrlPath<String>,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let params = match query_params(query) {
        Ok(params) => params,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = reject_unknown_query(&params, &["project"]) {
        return error.into_response();
    }
    let project = match resolve_project(params.get("project").map(String::as_str)) {
        Ok(project) => project,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = validate_curve_id(&curve_id) {
        return error.into_response();
    }
    let path = curve_path(state.state_dir(), &project, &curve_id);
    let file = match read_curve_file(&path) {
        Ok(file) => file,
        Err(CurveReadError::NotFound) => return not_found(&project, &curve_id).into_response(),
        Err(CurveReadError::Corrupt(reason)) => {
            return stored_error(&project, &curve_id, reason).into_response()
        }
    };
    let derivation = groups_from_state(&state);
    finish_detail(false, &project, &file, &derivation, None)
}

// ---------------------------------------------------------------------------
// PUT /api/calibration/target-curves/{id}
// ---------------------------------------------------------------------------

/// PUT /api/calibration/target-curves/{id}：语义 = 创建新版本（新 id + 旧条目 superseded_by）。
pub(crate) async fn update_target_curve(
    State(state): State<Arc<DaemonState>>,
    UrlPath(curve_id): UrlPath<String>,
    body: Body,
) -> Response {
    if let Err(error) = validate_curve_id(&curve_id) {
        return error.into_response();
    }
    let value = match read_json_body(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let object = match value {
        Value::Object(object) => object,
        _ => {
            return CalibrationError::invalid_request(
                "<body>",
                "request body must be a JSON object",
            )
            .into_response()
        }
    };
    let request = match parse_curve_request(&object) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let project = match resolve_project(request.project.as_deref()) {
        Ok(project) => project,
        Err(error) => return error.into_response(),
    };
    let old_path = curve_path(state.state_dir(), &project, &curve_id);
    let existing = match read_curve_file(&old_path) {
        Ok(file) => file,
        Err(CurveReadError::NotFound) => return not_found(&project, &curve_id).into_response(),
        Err(CurveReadError::Corrupt(reason)) => {
            return stored_error(&project, &curve_id, reason).into_response()
        }
    };
    if let Some(superseded_by) = existing.superseded_by.as_deref() {
        return CalibrationError::new(
            StatusCode::CONFLICT,
            E_TARGET_CURVE_IN_USE,
            format!(
                "target curve {curve_id} was already superseded by {superseded_by}; a version chain stays linear, so update the newest version instead"
            ),
        )
        .with_detail("project", json!(project))
        .with_detail("id", json!(curve_id))
        .with_detail("superseded_by", json!(superseded_by))
        .into_response();
    }
    let derivation = groups_from_state(&state);
    let content = match build_content(&request, &derivation) {
        Ok(content) => content,
        Err(error) => return error.into_response(),
    };
    if let Some(base_id) = content.base_id.as_deref() {
        if base_id != curve_id {
            let base_path = curve_path(state.state_dir(), &project, base_id);
            if let Err(error) = read_curve_file(&base_path) {
                return match error {
                    CurveReadError::NotFound => CalibrationError::invalid_request(
                        "base_id",
                        format!(
                            "base_id must reference an existing target curve in project {project:?}; {base_id} was not found"
                        ),
                    )
                    .into_response(),
                    CurveReadError::Corrupt(reason) => {
                        stored_error(&project, base_id, reason).into_response()
                    }
                };
            }
        }
    }
    let new_id = match TargetCurveFile::content_sha256(&content) {
        Ok(id) => id,
        Err(reason) => return stored_error(&project, "<new>", reason).into_response(),
    };
    if new_id == curve_id {
        return finish_detail(false, &project, &existing, &derivation, None);
    }
    let now = now_rfc3339();
    let new_file = TargetCurveFile {
        schema: CURVE_SCHEMA.to_string(),
        id: new_id.clone(),
        sha256: new_id.clone(),
        created_at: now.clone(),
        updated_at: now.clone(),
        superseded_by: None,
        content,
    };
    let new_path = curve_path(state.state_dir(), &project, &new_id);
    if let Err(reason) = write_curve_file(&new_path, &new_file) {
        return stored_error(&project, &new_id, reason).into_response();
    }
    let mut old_file = existing;
    old_file.superseded_by = Some(new_id.clone());
    old_file.updated_at = now;
    if let Err(reason) = write_curve_file(&old_path, &old_file) {
        return stored_error(&project, &curve_id, reason).into_response();
    }
    match read_curve_file(&new_path) {
        Ok(readback) if readback == new_file => finish_detail(
            false,
            &project,
            &readback,
            &derivation,
            Some(("superseded_from", json!(curve_id))),
        ),
        Ok(_) => stored_error(
            &project,
            &new_id,
            "the curve read back from disk differs from the curve that was written",
        )
        .into_response(),
        Err(error) => stored_error(&project, &new_id, error.reason()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// DELETE /api/calibration/target-curves/{id}
// ---------------------------------------------------------------------------

/// DELETE /api/calibration/target-curves/{id}：204；被 base_id 引用 -> 409。
/// 删除当前版本（superseded_by=null）时，把它在版本链里的直接前驱（superseded_by 指向它的旧版本）
/// 清空 superseded_by 提升回当前版本，再删除当前版本；删除本身已被取代的历史版本时，若仍有旧版本
/// 指向它则 409。这样界面默认只列当前版本也能删除更新过的目标曲线，且不留下悬空指针。
pub(crate) async fn delete_target_curve(
    State(state): State<Arc<DaemonState>>,
    UrlPath(curve_id): UrlPath<String>,
    query: Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let params = match query_params(query) {
        Ok(params) => params,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = reject_unknown_query(&params, &["project"]) {
        return error.into_response();
    }
    let project = match resolve_project(params.get("project").map(String::as_str)) {
        Ok(project) => project,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = validate_curve_id(&curve_id) {
        return error.into_response();
    }
    let dir = targets_dir(state.state_dir(), &project);
    let path = curve_path(state.state_dir(), &project, &curve_id);
    let target = match read_curve_file(&path) {
        Ok(file) => file,
        Err(error) => {
            return match error {
                CurveReadError::NotFound => not_found(&project, &curve_id).into_response(),
                CurveReadError::Corrupt(reason) => {
                    stored_error(&project, &curve_id, reason).into_response()
                }
            };
        }
    };
    let references = curve_references(&dir, &curve_id);
    let is_tip = target.superseded_by.is_none();
    // 被 base_id 引用永远挡删除；历史版本（自身已有 superseded_by）还额外被前驱指针挡。
    let mut blockers = references.as_base;
    if !is_tip {
        blockers.extend(references.as_superseded_by.iter().cloned());
    }
    if !blockers.is_empty() {
        return CalibrationError::new(
            StatusCode::CONFLICT,
            E_TARGET_CURVE_IN_USE,
            format!(
                "target curve {curve_id} is referenced by {} other curve(s) (as base_id or as the superseded version); remove those references first",
                blockers.len()
            ),
        )
        .with_detail("project", json!(project))
        .with_detail("id", json!(curve_id))
        .with_detail("referenced_by", json!(blockers))
        .into_response();
    }
    // 删除当前版本：先把直接前驱清空 superseded_by（提升回当前版本）。先写前驱再删当前版本；
    // 若提升或删除失败，尽力把已提升的前驱恢复为指向当前版本，避免留下两条 current。
    let mut promoted: Vec<(PathBuf, TargetCurveFile)> = Vec::new();
    if is_tip && !references.as_superseded_by.is_empty() {
        let now = now_rfc3339();
        for predecessor_id in &references.as_superseded_by {
            let predecessor_path = curve_path(state.state_dir(), &project, predecessor_id);
            let predecessor = match read_curve_file(&predecessor_path) {
                Ok(file) => file,
                Err(error) => {
                    for (path, original) in promoted.iter().rev() {
                        let _ = write_curve_file(path, original);
                    }
                    return stored_error(&project, predecessor_id, error.reason()).into_response();
                }
            };
            let original = predecessor.clone();
            let mut promoted_file = predecessor;
            promoted_file.superseded_by = None;
            promoted_file.updated_at = now.clone();
            if let Err(reason) = write_curve_file(&predecessor_path, &promoted_file) {
                for (path, original) in promoted.iter().rev() {
                    let _ = write_curve_file(path, original);
                }
                return stored_error(&project, predecessor_id, reason).into_response();
            }
            promoted.push((predecessor_path, original));
        }
    }
    if let Err(error) = fs::remove_file(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            for (predecessor_path, original) in promoted.iter().rev() {
                let _ = write_curve_file(predecessor_path, original);
            }
            return stored_error(
                &project,
                &curve_id,
                format!("cannot delete {}: {error}", path.display()),
            )
            .into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

// ---------------------------------------------------------------------------
// 单元测试（纯函数部分；REST 端到端在 tests/calibration_targets.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(spec: &[(u16, &str)]) -> Vec<SpeakerRow> {
        spec.iter()
            .map(|(channel, role)| SpeakerRow {
                channel: *channel,
                role: SpeakerRole::parse(role).expect("canonical role"),
            })
            .collect()
    }

    fn groups_for(spec: &[(u16, &str)]) -> GroupsDerivation {
        derive_groups(&rows(spec))
    }

    /// 合法全带网格：10 点（>= 求解器用户曲线门的 8 点下限）、20 Hz-20 kHz、全 0 dB。
    fn full_band_points() -> Vec<CurvePoint> {
        [
            20.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10_000.0, 20_000.0,
        ]
        .into_iter()
        .map(|hz| CurvePoint { hz, db: 0.0 })
        .collect()
    }

    /// 20 Hz-20 kHz 但只有 6 点：designer 放行、求解器用户曲线门拒收（缺陷 1 的现场形状）。
    fn six_point_curve() -> Vec<CurvePoint> {
        [20.0, 50.0, 200.0, 1000.0, 5000.0, 20_000.0]
            .into_iter()
            .map(|hz| CurvePoint { hz, db: 0.0 })
            .collect()
    }

    /// 8 点（= 求解器下限）全带网格。
    fn eight_point_curve() -> Vec<CurvePoint> {
        [20.0, 50.0, 100.0, 200.0, 1000.0, 5000.0, 10_000.0, 20_000.0]
            .into_iter()
            .map(|hz| CurvePoint { hz, db: 0.0 })
            .collect()
    }

    fn request_for(group: &str) -> CurveRequest {
        CurveRequest {
            project: Some("demo".to_string()),
            layout: None,
            group: group.to_string(),
            points: full_band_points(),
            interpolation: Interpolation::LogFrequencyLinear,
            edge_policy: EdgePolicy::Hold,
            normalization: Normalization::Ref1k,
            reference_gain_db: 0.0,
            curtains: None,
            max_boost_db: DEFAULT_MAX_BOOST_DB,
            name: None,
            note: None,
            base_id: None,
        }
    }

    fn detail_str(error: &CalibrationError, key: &str) -> Option<String> {
        error
            .details()
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn reason_of(error: &CalibrationError) -> Option<String> {
        detail_str(error, "reason")
    }

    #[test]
    fn layout_label_counts_ground_sub_and_height() {
        assert_eq!(
            layout_label(&rows(&[(0, "L"), (1, "R")])).as_deref(),
            Some("2.0")
        );
        assert_eq!(
            layout_label(&rows(&[
                (0, "L"),
                (1, "R"),
                (2, "C"),
                (3, "Ls"),
                (4, "Rs"),
                (5, "LFE")
            ]))
            .as_deref(),
            Some("5.1")
        );
        assert_eq!(
            layout_label(&rows(&[
                (0, "L"),
                (1, "R"),
                (2, "C"),
                (3, "Ls"),
                (4, "Rs"),
                (5, "LFE"),
                (6, "Tfl"),
                (7, "Tfr")
            ]))
            .as_deref(),
            Some("5.1.2")
        );
        assert_eq!(layout_label(&rows(&[(0, "Custom")])), None);
        assert_eq!(layout_label(&[]), None);
    }

    #[test]
    fn groups_are_derived_from_the_roles_with_real_channels() {
        let derivation = groups_for(&[
            (0, "L"),
            (1, "R"),
            (2, "C"),
            (3, "Ls"),
            (4, "Rs"),
            (5, "LFE"),
            (6, "Tfl"),
            (7, "Tfr"),
        ]);
        assert_eq!(derivation.source, SOURCE_AUDIO_PROFILE);
        assert_eq!(derivation.layout.as_deref(), Some("5.1.2"));
        let ids: Vec<&str> = derivation.groups.iter().map(|group| group.id).collect();
        assert_eq!(
            ids,
            [
                GROUP_ALL,
                GROUP_FRONT,
                GROUP_SURROUND,
                GROUP_HEIGHT,
                GROUP_SUB
            ]
        );
        assert_eq!(
            derivation.group(GROUP_ALL).expect("all").channels,
            vec![0, 1, 2, 3, 4, 5, 6, 7]
        );
        assert_eq!(
            derivation.group(GROUP_FRONT).expect("front").channels,
            vec![0, 1, 2]
        );
        assert_eq!(
            derivation.group(GROUP_FRONT).expect("front").roles,
            vec!["L", "R", "C"]
        );
        assert_eq!(
            derivation.group(GROUP_SURROUND).expect("surround").roles,
            vec!["Ls", "Rs"]
        );
        assert_eq!(
            derivation.group(GROUP_HEIGHT).expect("height").channels,
            vec![6, 7]
        );
        assert_eq!(derivation.group(GROUP_SUB).expect("sub").channels, vec![5]);
        assert_eq!(
            derivation.group(GROUP_SUB).expect("sub").inherits,
            Some(GROUP_ALL)
        );
        assert_eq!(derivation.group(GROUP_ALL).expect("all").inherits, None);
        assert!(derivation.group(GROUP_CUSTOM).is_none());
        assert!(derivation.is_available());
    }

    #[test]
    fn empty_layout_is_unavailable_and_never_guessed() {
        let derivation = groups_for(&[]);
        assert_eq!(derivation.source, SOURCE_UNAVAILABLE);
        assert!(derivation.layout.is_none());
        assert!(derivation.groups.is_empty());
        assert!(derivation.reasons.contains_key("groups"));
        assert!(!derivation.is_available());
    }

    #[test]
    fn custom_speakers_land_in_the_custom_group_and_get_a_reason() {
        let derivation = groups_for(&[(0, "L"), (1, "R"), (2, "Custom")]);
        assert_eq!(derivation.layout.as_deref(), Some("2.0"));
        assert_eq!(
            derivation.group(GROUP_CUSTOM).expect("custom").channels,
            vec![2]
        );
        assert!(derivation.reasons.contains_key("layout"));
    }

    #[test]
    fn content_id_is_stable_and_covers_every_content_field() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let content = build_content(&request_for(GROUP_FRONT), &derivation).expect("valid curve");
        let first = TargetCurveFile::content_sha256(&content).expect("sha");
        let second = TargetCurveFile::content_sha256(&content).expect("sha");
        assert_eq!(first, second);
        assert!(is_curve_id(&first));

        let mut renamed = content.clone();
        renamed.name = Some("night".to_string());
        let renamed_id = TargetCurveFile::content_sha256(&renamed).expect("sha");
        assert_ne!(renamed_id, first, "the name is part of the identity");

        let mut other_group = content.clone();
        other_group.group = GROUP_ALL.to_string();
        let other_group_id = TargetCurveFile::content_sha256(&other_group).expect("sha");
        assert_ne!(
            other_group_id, first,
            "same points in another group must be another resource"
        );
    }

    #[test]
    fn build_content_fills_the_designer_report_and_normalizes_ref_1k() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        // 8 点（>= 求解器用户曲线门）：整体 +3 dB 抬升后被 ref_1k 归一化抵掉，相对 boost 仍是 0。
        request.points = vec![
            CurvePoint { hz: 20.0, db: 3.0 },
            CurvePoint { hz: 50.0, db: 3.0 },
            CurvePoint { hz: 200.0, db: 3.0 },
            CurvePoint {
                hz: 1000.0,
                db: 3.0,
            },
            CurvePoint {
                hz: 2000.0,
                db: 1.0,
            },
            CurvePoint {
                hz: 5000.0,
                db: 0.0,
            },
            CurvePoint {
                hz: 10_000.0,
                db: -1.0,
            },
            CurvePoint {
                hz: 20_000.0,
                db: -2.0,
            },
        ];
        let content = build_content(&request, &derivation).expect("valid curve");
        assert_eq!(content.point_count, 8);
        assert_eq!(content.interpolation, "log_frequency_linear");
        assert_eq!(content.edge_policy, "hold");
        assert_eq!(content.normalization, "ref_1k");
        assert!((content.normalization_offset_db + 3.0).abs() < 1e-9);
        assert!((content.applied_offset_db + 3.0).abs() < 1e-9);
        assert!(content.coverage.covers_20_20k);
        assert!((content.coverage.min_hz - 20.0).abs() < 1e-9);
        assert!((content.coverage.max_hz - 20_000.0).abs() < 1e-9);
        assert!((content.boost.computed_db).abs() < 1e-9);
        assert!(!content.boost.warning);
        assert!(is_curve_id(&content.points_sha256));
        assert_eq!(content.family, FAMILY_MAGNITUDE_ONLY);
        assert_eq!(content.source, SOURCE_USER);
    }

    #[test]
    fn non_finite_points_are_rejected() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.points = vec![
            CurvePoint { hz: 20.0, db: 0.0 },
            CurvePoint {
                hz: f64::INFINITY,
                db: 0.0,
            },
            CurvePoint {
                hz: 20_000.0,
                db: 0.0,
            },
        ];
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("inf hz")).as_deref(),
            Some("E_TGT_FREQ_INVALID")
        );
        request.points = vec![
            CurvePoint { hz: 20.0, db: 0.0 },
            CurvePoint {
                hz: 1000.0,
                db: f64::NAN,
            },
            CurvePoint {
                hz: 20_000.0,
                db: 0.0,
            },
        ];
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("nan db")).as_deref(),
            Some("E_TGT_NAN")
        );
    }

    #[test]
    fn out_of_order_and_single_point_grids_are_rejected() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.points = vec![
            CurvePoint { hz: 20.0, db: 0.0 },
            CurvePoint {
                hz: 20_000.0,
                db: 0.0,
            },
            CurvePoint { hz: 100.0, db: 0.0 },
        ];
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("order")).as_deref(),
            Some("E_TGT_FREQ_ORDER")
        );
        request.points = vec![CurvePoint {
            hz: 1000.0,
            db: 0.0,
        }];
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("too few")).as_deref(),
            Some("E_TGT_POINTS")
        );
    }

    #[test]
    fn a_grid_that_does_not_cover_20_20k_is_rejected() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.points = vec![
            CurvePoint { hz: 100.0, db: 0.0 },
            CurvePoint {
                hz: 1000.0,
                db: 0.0,
            },
            CurvePoint {
                hz: 10_000.0,
                db: 0.0,
            },
        ];
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("coverage")).as_deref(),
            Some("coverage")
        );
    }

    #[test]
    fn boost_over_the_cap_is_rejected_instead_of_clamped() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        // 20 Hz 抬 8 dB（相对 1 kHz 的 boost = 8）：即使显式把本端点的 cap 放到 9 dB，
        // 也过不了求解器的 +3 dB 用户曲线硬帽（第 3 步本来就会拒）。不裁剪、不改点 -> 直接拒。
        request.points = full_band_points();
        request.points[0].db = 8.0;
        request.max_boost_db = 9.0;
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("solver boost cap"))
                .as_deref(),
            Some("E_TGT_BOOST")
        );
        // 硬帽以内（3 dB）原样通过：显式 cap 9 dB 只放宽本端点的告警门，不裁剪点。
        request.points[0].db = 3.0;
        let content = build_content(&request, &derivation).expect("within the solver cap");
        assert!((content.boost.computed_db - 3.0).abs() < 1e-9);
        assert!((content.max_boost_db - 9.0).abs() < 1e-9);
        assert_eq!(
            content.points[0].db, 3.0,
            "the requested point is stored verbatim - never clamped"
        );
    }

    #[test]
    fn the_solver_user_curve_gate_rejects_short_curves_with_the_solvers_own_message() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.points = six_point_curve();
        let error = build_content(&request, &derivation).expect_err("6 points");
        assert_eq!(error.code(), E_TARGET_CURVE_INVALID);
        assert_eq!(reason_of(&error).as_deref(), Some("E_TGT_POINTS"));
        assert_eq!(detail_str(&error, "field").as_deref(), Some("points"));
        // 与第 3 步同一个函数对同一份点给出的人读原因逐字相同。
        let points: Vec<SolverCurvePoint> = request
            .points
            .iter()
            .map(|point| SolverCurvePoint::new(point.hz, point.db))
            .collect();
        let solver = validate_user_target_curve_points(&points).expect_err("solver must reject");
        assert_eq!(solver.code, E_TARGET_CURVE_INVALID);
        assert!(
            solver.message.contains("点数 6 < 8"),
            "unexpected solver message: {}",
            solver.message
        );
        assert_eq!(
            detail_str(&error, "detail").as_deref(),
            Some(solver.message.as_str()),
            "the REST detail must be the solver's own message"
        );
    }

    #[test]
    fn exactly_the_solver_minimum_points_is_accepted() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.points = eight_point_curve();
        assert_eq!(request.points.len(), USER_CURVE_MIN_POINTS);
        let content = build_content(&request, &derivation).expect("8 points are accepted");
        assert_eq!(content.point_count, USER_CURVE_MIN_POINTS);
    }

    #[test]
    fn boost_above_the_hard_limit_is_rejected_at_any_cap() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.max_boost_db = BOOST_HARD_LIMIT_DB + 1.0;
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("cap out of range"))
                .as_deref(),
            Some("E_TGT_BOOST")
        );
        request.max_boost_db = BOOST_HARD_LIMIT_DB;
        request.points = vec![
            CurvePoint { hz: 20.0, db: 30.0 },
            CurvePoint {
                hz: 1000.0,
                db: 0.0,
            },
            CurvePoint {
                hz: 20_000.0,
                db: 0.0,
            },
        ];
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("hard limit")).as_deref(),
            Some("E_TGT_BOOST")
        );
    }

    #[test]
    fn group_must_exist_in_the_derived_layout() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let error = build_content(&request_for(GROUP_SURROUND), &derivation).expect_err("group");
        assert_eq!(reason_of(&error).as_deref(), Some("group_not_in_layout"));
        assert_eq!(detail_str(&error, "field").as_deref(), Some("group"));
    }

    #[test]
    fn unavailable_layout_is_rejected_without_inventing_groups() {
        let derivation = groups_for(&[]);
        let error = build_content(&request_for(GROUP_ALL), &derivation).expect_err("layout");
        assert_eq!(reason_of(&error).as_deref(), Some("layout_unavailable"));
    }

    #[test]
    fn declared_layout_must_match_the_derived_one() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.layout = Some("5.1.2".to_string());
        let error = build_content(&request, &derivation).expect_err("layout");
        assert_eq!(
            error.code(),
            crate::calibration::service::code::INVALID_REQUEST
        );
        request.layout = Some("2.0".to_string());
        assert!(build_content(&request, &derivation).is_ok());
    }

    #[test]
    fn curtains_are_validated_and_kept() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.curtains = Some(Curtains {
            lo_hz: 30.0,
            hi_hz: 18_000.0,
        });
        let content = build_content(&request, &derivation).expect("curtains");
        assert_eq!(content.curtains, request.curtains);

        request.curtains = Some(Curtains {
            lo_hz: 18_000.0,
            hi_hz: 30.0,
        });
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("order")).as_deref(),
            Some("curtains_order")
        );
        request.curtains = Some(Curtains {
            lo_hz: 10.0,
            hi_hz: 18_000.0,
        });
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("range")).as_deref(),
            Some("curtains_range")
        );
    }

    #[test]
    fn reject_edge_policy_requires_a_full_band_grid() {
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let mut request = request_for(GROUP_FRONT);
        request.edge_policy = EdgePolicy::Reject;
        request.points = vec![
            CurvePoint { hz: 30.0, db: 0.0 },
            CurvePoint {
                hz: 16_000.0,
                db: 0.0,
            },
        ];
        // edge=reject 且网格不覆盖 20/20k -> designer 的 E_TGT_EDGE（没有静默 hold）。
        assert_eq!(
            reason_of(&build_content(&request, &derivation).expect_err("coverage")).as_deref(),
            Some("E_TGT_EDGE")
        );
        request.points = full_band_points();
        request.curtains = Some(Curtains {
            lo_hz: 30.0,
            hi_hz: 18_000.0,
        });
        assert!(build_content(&request, &derivation).is_ok());
    }

    #[test]
    fn body_parsing_rejects_unknown_fields_and_bad_enums() {
        let object = json!({
            "points": [{"hz": 20.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}],
            "group": "front",
            "surprise": 1
        });
        let error = parse_curve_request(object.as_object().expect("object")).expect_err("unknown");
        assert_eq!(
            error.code(),
            crate::calibration::service::code::INVALID_REQUEST
        );

        let object = json!({
            "points": [{"hz": 20.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}],
            "group": "front",
            "interpolation": "linear_hz"
        });
        let error = parse_curve_request(object.as_object().expect("object")).expect_err("interp");
        assert_eq!(reason_of(&error).as_deref(), Some("E_TGT_INTERP"));

        let object = json!({
            "points": [{"hz": 20.0, "db": 0.0, "phase": 0.0}],
            "group": "front"
        });
        let error = parse_curve_request(object.as_object().expect("object")).expect_err("point");
        assert_eq!(
            error.code(),
            crate::calibration::service::code::INVALID_REQUEST
        );
    }

    #[test]
    fn body_parsing_defaults_match_the_documented_policy() {
        let object = json!({
            "points": [{"hz": 20.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}],
            "group": "front"
        });
        let request = parse_curve_request(object.as_object().expect("object")).expect("parse");
        assert_eq!(request.interpolation, Interpolation::LogFrequencyLinear);
        assert_eq!(request.edge_policy, EdgePolicy::Hold);
        assert_eq!(request.normalization, Normalization::Ref1k);
        assert_eq!(request.max_boost_db, DEFAULT_MAX_BOOST_DB);
        assert_eq!(request.reference_gain_db, 0.0);
        assert!(request.curtains.is_none());
        assert!(request.layout.is_none());
    }

    #[test]
    fn read_back_detects_a_tampered_curve_file() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "khaen-targets-unit-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        let derivation = groups_for(&[(0, "L"), (1, "R")]);
        let content = build_content(&request_for(GROUP_FRONT), &derivation).expect("curve");
        let id = TargetCurveFile::content_sha256(&content).expect("sha");
        let path = dir.join(format!("{id}.json"));
        let file = TargetCurveFile {
            schema: CURVE_SCHEMA.to_string(),
            id: id.clone(),
            sha256: id.clone(),
            created_at: "2026-12-13T00:00:00Z".to_string(),
            updated_at: "2026-12-13T00:00:00Z".to_string(),
            superseded_by: None,
            content,
        };
        write_curve_file(&path, &file).expect("write");
        assert_eq!(read_curve_file(&path).expect("read back"), file);

        // 改内容、留 id：读回必须拒收（不静默修复）。
        let mut tampered = serde_json::to_value(&file).expect("value");
        tampered["content"]["points"][0]["db"] = json!(6.0);
        fs::write(&path, serde_json::to_vec(&tampered).expect("bytes")).expect("tamper");
        let error = read_curve_file(&path).expect_err("tampered");
        assert!(matches!(error, CurveReadError::Corrupt(_)));
        let _ = fs::remove_dir_all(&dir);
    }
}
