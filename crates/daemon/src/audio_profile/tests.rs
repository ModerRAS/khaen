//! audio_profile 单元测试：模型默认值/校验/下混/fanout、存储两阶段、profile -> plan、
//! 以及「回读 = 已生效状态」（从通道模型 model.json 派生，T314）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use khaen_core::plan::Plan;
use khaen_host::EngineConfig;
use serde_json::{json, Value};

use crate::model::Model as ChannelModel;
use crate::DaemonState;

use super::model::{
    AudioProfile, DownmixMode, FanoutMode, ProfileDiff, SourceKind, SpeakerRole, Validation,
    DEVICE_CHANNELS,
};
use super::store::{AudioProfileStore, CurrentProfile, DraftTokenError, PREPARE_TTL_SECS};

/// 临时目录（Drop 时递归删除）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "khaen-audio-profile-{}-{tag}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn default_profile() -> AudioProfile {
    AudioProfile::default()
}

fn profile_with(rows: Vec<Value>, inputs: Value) -> AudioProfile {
    AudioProfile::parse(&json!({
        "outputs": rows,
        "inputs": inputs,
    }))
    .expect("parse profile")
}

fn two_way() -> Value {
    json!([
        { "dac": 0, "enabled": true, "role": "L" },
        { "dac": 1, "enabled": true, "role": "R" }
    ])
}

fn two_way_rows() -> Vec<Value> {
    two_way().as_array().cloned().unwrap_or_default()
}

fn code_set(validation: &Validation) -> Vec<&'static str> {
    validation.errors.iter().map(|issue| issue.code).collect()
}

// ---------------------------------------------------------------------------
// 模型默认值
// ---------------------------------------------------------------------------

#[test]
fn default_profile_is_the_documented_2_0_layout() {
    let profile = default_profile();
    assert_eq!(profile.device_channels, DEVICE_CHANNELS);
    assert_eq!(profile.outputs.len(), 22);
    for dac in 0..22_u16 {
        let row = &profile.outputs[dac as usize];
        assert_eq!(row.dac, dac);
        let expected_enabled = dac < 2;
        assert_eq!(row.enabled, expected_enabled, "dac {dac}");
        let expected_role = match dac {
            0 => SpeakerRole::L,
            1 => SpeakerRole::R,
            _ => SpeakerRole::None,
        };
        assert_eq!(row.role, expected_role, "dac {dac}");
        assert_eq!(row.gain_db, 0.0);
        assert_eq!(row.custom_label, None);
    }
    assert_eq!(profile.sources.len(), 2);
    let aes67 = &profile.sources[0];
    assert_eq!(aes67.kind, SourceKind::Aes67);
    assert!(aes67.enabled);
    assert_eq!(aes67.preset.as_deref(), Some("stereo"));
    assert_eq!(aes67.channels[0].channel, 0);
    assert_eq!(aes67.channels[0].role, SpeakerRole::L);
    assert_eq!(aes67.channels[1].role, SpeakerRole::R);
    let device = &profile.sources[1];
    assert_eq!(device.kind, SourceKind::Device);
    assert!(!device.enabled);
    assert_eq!(profile.downmix.center.mode, DownmixMode::Auto);
    assert_eq!(profile.downmix.center.gain_db, -3.0);
    assert_eq!(profile.downmix.lfe.mode, DownmixMode::Auto);
    assert_eq!(profile.downmix.lfe.gain_db, -3.0);
    assert!(!profile.downmix.lfe.include_heights);
    assert_eq!(profile.fanout, FanoutMode::Unity);
    assert!(profile.validate().ok());
    let lanes = profile.enabled_lanes();
    assert_eq!(lanes.len(), 2);
    assert_eq!(
        (lanes[0].lane, lanes[0].dac, lanes[0].role),
        (0, 0, SpeakerRole::L)
    );
    assert_eq!(
        (lanes[1].lane, lanes[1].dac, lanes[1].role),
        (1, 1, SpeakerRole::R)
    );
}

#[test]
fn json_roundtrip_is_stable() {
    let profile = default_profile();
    let reparsed = AudioProfile::parse(&profile.to_json()).expect("roundtrip");
    assert_eq!(profile, reparsed);
    let body = profile.to_json();
    assert_eq!(body["schema"], json!("khaen-audio-profile/v1"));
    assert_eq!(body["device"]["channels"], json!(22));
    assert_eq!(body["outputs"].as_array().expect("outputs").len(), 22);
    assert_eq!(body["inputs"]["sources"][0]["kind"], json!("aes67"));
    assert_eq!(body["fanout"]["mode"], json!("unity"));
}

#[test]
fn parse_fills_missing_rows_and_keeps_gap_rows_disabled() {
    let profile = AudioProfile::parse(&json!({
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 2, "enabled": true, "role": "C" }
        ]
    }))
    .expect("parse sparse outputs");
    assert_eq!(profile.outputs.len(), 22);
    assert!(!profile.outputs[1].enabled);
    assert_eq!(profile.outputs[1].role, SpeakerRole::None);
    assert!(profile.outputs[2].enabled);
    assert_eq!(profile.outputs[2].role, SpeakerRole::C);
}

#[test]
fn disabled_rows_are_normalised_to_none() {
    let profile = AudioProfile::parse(&json!({
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 1, "enabled": false, "role": "R" }
        ]
    }))
    .expect("parse");
    assert_eq!(profile.outputs[1].role, SpeakerRole::None);
    assert_eq!(profile.enabled_lanes().len(), 1);
}

// ---------------------------------------------------------------------------
// 校验：4 类结构性错误 + warning
// ---------------------------------------------------------------------------

#[test]
fn enabled_output_without_role_is_a_structural_error() {
    let profile = profile_with(
        vec![
            json!({ "dac": 0, "enabled": true, "role": "None" }),
            json!({ "dac": 1, "enabled": true, "role": "L" }),
        ],
        json!({}),
    );
    let validation = profile.validate();
    assert!(!validation.ok());
    assert_eq!(code_set(&validation), vec!["enabled_without_role"]);
    assert_eq!(validation.errors[0].path, "outputs[0]");
}

#[test]
fn dac_out_of_range_is_a_structural_error() {
    let profile = profile_with(
        vec![
            json!({ "dac": 0, "enabled": true, "role": "L" }),
            json!({ "dac": 99, "enabled": true, "role": "R" }),
        ],
        json!({}),
    );
    let validation = profile.validate();
    assert!(!validation.ok());
    assert!(validation
        .errors
        .iter()
        .any(|issue| issue.code == "dac_out_of_range" && issue.path == "outputs[99].dac"));
}

#[test]
fn all_outputs_disabled_is_a_structural_error() {
    let mut value = default_profile().to_json();
    for row in value["outputs"].as_array_mut().expect("outputs") {
        row["enabled"] = json!(false);
        row["role"] = json!("None");
    }
    let validation = AudioProfile::parse(&value).expect("parse").validate();
    assert!(!validation.ok());
    assert_eq!(code_set(&validation), vec!["no_enabled_outputs"]);
}

#[test]
fn custom_without_label_is_a_structural_error() {
    let profile = profile_with(
        vec![
            json!({ "dac": 0, "enabled": true, "role": "L" }),
            json!({ "dac": 1, "enabled": true, "role": "Custom" }),
        ],
        json!({}),
    );
    let validation = profile.validate();
    assert!(!validation.ok());
    assert!(validation
        .errors
        .iter()
        .any(|issue| issue.code == "custom_without_label"));

    let labelled = profile_with(
        vec![
            json!({ "dac": 0, "enabled": true, "role": "L" }),
            json!({ "dac": 1, "enabled": true, "role": "Custom", "custom_label": "Rear helper" }),
        ],
        json!({}),
    );
    assert!(labelled.validate().ok());
}

#[test]
fn duplicate_roles_are_valid_and_ordered_by_role_then_dac() {
    let profile = profile_with(
        vec![
            json!({ "dac": 2, "enabled": true, "role": "L" }),
            json!({ "dac": 0, "enabled": true, "role": "L" }),
            json!({ "dac": 1, "enabled": true, "role": "R" }),
        ],
        json!({}),
    );
    let validation = profile.validate();
    assert!(validation.ok());
    assert!(!validation
        .warnings
        .iter()
        .any(|issue| issue.code.contains("duplicate")));
    let lanes = profile.enabled_lanes();
    assert_eq!(
        lanes.iter().map(|lane| lane.dac).collect::<Vec<_>>(),
        vec![0, 2, 1]
    );
    assert_eq!(
        lanes.iter().map(|lane| lane.lane).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

#[test]
fn missing_center_and_lfe_only_produce_warnings() {
    let profile = profile_with(
        two_way_rows(),
        json!({
            "sources": [{
                "kind": "aes67",
                "enabled": true,
                "channels": [
                    { "channel": 0, "role": "L" },
                    { "channel": 1, "role": "R" },
                    { "channel": 2, "role": "C" },
                    { "channel": 3, "role": "LFE" }
                ]
            }]
        }),
    );
    let validation = profile.validate();
    assert!(validation.ok(), "缺少角色不能报错: {:?}", validation.errors);
    assert!(validation
        .warnings
        .iter()
        .any(|issue| issue.code == "downmix_center"));
    assert!(validation
        .warnings
        .iter()
        .any(|issue| issue.code == "downmix_lfe"));
    assert!(validation
        .warnings
        .iter()
        .all(|issue| issue.code != "unmapped_center"));
}

#[test]
fn downmix_disabled_reports_silent_inputs_as_warnings() {
    let profile = AudioProfile::parse(&json!({
        "outputs": two_way(),
        "inputs": {
            "sources": [{
                "kind": "aes67",
                "enabled": true,
                "channels": [
                    { "channel": 0, "role": "L" },
                    { "channel": 1, "role": "R" },
                    { "channel": 2, "role": "C" },
                    { "channel": 3, "role": "LFE" }
                ]
            }]
        },
        "downmix": {
            "center": { "mode": "none" },
            "lfe": { "mode": "none" }
        }
    }))
    .expect("parse");
    let validation = profile.validate();
    assert!(validation.ok());
    assert!(validation
        .warnings
        .iter()
        .any(|issue| issue.code == "unmapped_center"));
    assert!(validation
        .warnings
        .iter()
        .any(|issue| issue.code == "unmapped_lfe"));
}

#[test]
fn repeated_input_roles_are_allowed_and_summed() {
    let profile = AudioProfile::parse(&json!({
        "outputs": two_way(),
        "inputs": {
            "sources": [{
                "kind": "aes67",
                "enabled": true,
                "channels": [
                    { "channel": 0, "role": "L" },
                    { "channel": 1, "role": "L" }
                ]
            }]
        }
    }))
    .expect("parse");
    assert!(profile.validate().ok());
    assert_eq!(profile.input_count(&[SpeakerRole::L]), 2);
}

#[test]
fn four_sections_diff_is_reported() {
    let base = default_profile();
    let mut next = base.clone();
    assert_eq!(base.diff(&next), ProfileDiff::default());
    next.outputs[2].enabled = true;
    next.outputs[2].role = SpeakerRole::C;
    assert!(base.diff(&next).outputs_changed);
    next.fanout = FanoutMode::Group;
    assert!(base.diff(&next).fanout_changed);
    next.downmix.center.gain_db = -6.0;
    assert!(base.diff(&next).downmix_changed);
    next.sources[1].enabled = true;
    assert!(base.diff(&next).inputs_changed);
}

#[test]
fn fanout_gain_is_unity_or_one_over_sqrt_n() {
    assert_eq!(FanoutMode::Unity.lane_gain(8), 1.0);
    assert!((FanoutMode::Group.lane_gain(4) - 0.5).abs() < 1e-6);
    assert!((FanoutMode::Group.lane_gain(1) - 1.0).abs() < 1e-6);
    assert_eq!(FanoutMode::Group.lane_gain(0), 1.0);
}

#[test]
fn parse_rejects_request_shape_errors() {
    assert!(AudioProfile::parse(&json!([])).is_err());
    let error =
        AudioProfile::parse(&json!({ "schema": "khaen-audio-profile/v2" })).expect_err("schema");
    assert_eq!(error.field, "profile.schema");
    let error = AudioProfile::parse(&json!({
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 0, "enabled": true, "role": "R" }
        ]
    }))
    .expect_err("duplicate dac");
    assert!(error.message.contains("duplicate DAC"), "{error}");
    let error = AudioProfile::parse(&json!({
        "outputs": [{ "dac": 0, "enabled": true, "role": "Left" }]
    }))
    .expect_err("bad role");
    assert!(error.field.contains("role"), "{error}");
    // 设备通道数不再是固定 22：1..=22 都接受，0/23 仍拒绝（plan ABI v3 上限）。
    let parsed = AudioProfile::parse(&json!({ "device": { "channels": 8 } })).expect("8 channels");
    assert_eq!(parsed.device_channels, 8);
    assert_eq!(parsed.outputs.len(), 8);
    assert_eq!(parsed.sources[0].channels.len(), 2);
    for channels in [0_u64, 23] {
        let error = AudioProfile::parse(&json!({ "device": { "channels": channels } }))
            .expect_err("device channel count outside 1..=22");
        assert_eq!(error.field, "profile.device.channels");
    }
    let error = AudioProfile::parse(&json!({
        "device": { "channels": 8 },
        "inputs": { "sources": [{
            "kind": "device",
            "enabled": true,
            "channels": [{ "channel": 8, "role": "L" }]
        }] }
    }))
    .expect_err("enabled input channel out of range");
    assert!(error.message.contains("outside"), "{error}");
    // 禁用源不参与 plan：其通道标签可以暂时超出 inputs.channels（启用时再收敛）。
    let parsed = AudioProfile::parse(&json!({
        "device": { "channels": 8 },
        "inputs": { "sources": [{
            "kind": "device",
            "enabled": false,
            "channels": [{ "channel": 8, "role": "L" }]
        }] }
    }))
    .expect("disabled source channels may exceed the input width");
    assert_eq!(parsed.sources[1].channels[0].channel, 8);
}

// ---------------------------------------------------------------------------
// 存储：两阶段 prepare/commit/abort
// ---------------------------------------------------------------------------

#[test]
fn first_run_get_defaults_to_2_0_without_writing_a_file() {
    let dir = TempDir::new("store-default");
    let store = AudioProfileStore::new(dir.path());
    match store.current() {
        CurrentProfile::Default { revision } => assert_eq!(revision, 0),
        other => panic!("expected default: {other:?}"),
    }
    assert!(!store.file_path().exists(), "GET 默认值不能写盘");
}

#[test]
fn prepare_commit_abort_roundtrip_persists_and_bumps_revision() {
    let dir = TempDir::new("store-commit");
    let store = AudioProfileStore::new(dir.path());
    let profile = default_profile();
    let now = Instant::now();
    let draft = store.put_draft(
        profile.clone(),
        ProfileDiff::default(),
        now,
        "2026-11-26T00:00:00Z",
    );
    assert_eq!(draft.token.len(), 16);
    assert!(draft.token.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(draft.expires_in_s, PREPARE_TTL_SECS);
    assert!(!store.file_path().exists(), "prepare 不能写盘");

    let saved = store
        .save(profile.clone(), "2026-11-26T00:00:01Z")
        .expect("save");
    assert_eq!(saved.revision, 1);
    assert!(store.file_path().exists());
    match store.current() {
        CurrentProfile::Saved(saved) => {
            assert_eq!(saved.profile, profile);
            assert_eq!(saved.revision, 1);
        }
        other => panic!("expected saved: {other:?}"),
    }
    // 再保存一次 revision+1。
    let saved = store.save(profile, "2026-11-26T00:00:02Z").expect("save");
    assert_eq!(saved.revision, 2);
}

#[test]
fn draft_token_is_opaque_and_consumed_once() {
    let dir = TempDir::new("store-token");
    let store = AudioProfileStore::new(dir.path());
    let now = Instant::now();
    let draft = store.put_draft(default_profile(), ProfileDiff::default(), now, "t0");
    // token 不符。
    assert_eq!(
        store
            .take_draft("0000000000000000", now)
            .expect_err("mismatch"),
        DraftTokenError::Mismatch
    );
    // 正确 token 一次消费。
    let taken = store.take_draft(&draft.token, now).expect("take");
    assert_eq!(taken.token, draft.token);
    assert_eq!(
        store.take_draft(&draft.token, now).expect_err("consumed"),
        DraftTokenError::NoDraft
    );
}

#[test]
fn expired_draft_is_rejected() {
    let dir = TempDir::new("store-expired");
    let store = AudioProfileStore::new(dir.path());
    let now = Instant::now();
    let draft = store.put_draft(default_profile(), ProfileDiff::default(), now, "t0");
    let later = now + Duration::from_secs(PREPARE_TTL_SECS + 1);
    assert_eq!(
        store.take_draft(&draft.token, later).expect_err("expired"),
        DraftTokenError::Expired
    );
}

#[test]
fn corrupt_saved_file_is_reported_as_unreadable() {
    let dir = TempDir::new("store-corrupt");
    let store = AudioProfileStore::new(dir.path());
    std::fs::write(store.file_path(), b"{ not json").expect("write corrupt file");
    match store.current() {
        CurrentProfile::Unreadable { reason } => {
            assert!(reason.contains("not valid JSON"), "{reason}")
        }
        other => panic!("expected unreadable: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// profile -> plan
// ---------------------------------------------------------------------------

fn engine_config() -> EngineConfig {
    EngineConfig::default()
}

fn decode_plan(bytes: &[u8]) -> Plan {
    Plan::decode(bytes).expect("decode plan")
}

#[test]
fn default_profile_generates_a_two_lane_plan_with_full_device_routing() {
    let profile = default_profile();
    let generated = super::plan::generate(&profile, &engine_config()).expect("generate");
    let (bytes, lane_count, preview, downmix) = (
        generated.bytes,
        generated.lane_count,
        generated.folds_preview,
        generated.downmix_applied,
    );
    assert_eq!(lane_count, 2);
    let plan = decode_plan(&bytes);
    let content = plan.content.as_ref().expect("content");
    assert_eq!(content.in_channels, 22);
    assert_eq!(content.out_lanes, 2);
    // 2 条直通 fold（ch0 -> lane0, ch1 -> lane1），增益 1.0。
    assert_eq!(content.folds.len(), 2);
    let routing = plan.routing.as_ref().expect("routing");
    assert_eq!(routing.dac_channels, 22);
    assert_eq!(routing.routes, vec![(0, 0), (1, 1)]);
    let crossover = plan.crossover.as_ref().expect("crossover");
    assert_eq!(crossover.lanes, 2);
    assert_eq!(crossover.filters.len(), 2);
    let matrix = plan.matrix.as_ref().expect("matrix");
    assert_eq!((matrix.rows, matrix.cols), (2, 2));
    let protection = plan.protection.as_ref().expect("protection");
    assert_eq!(protection.lanes, 2);
    assert_eq!(protection.entries.len(), 2);
    assert!(downmix.is_empty());
    assert_eq!(preview.len(), 2);
    assert_eq!(preview[0]["role"], json!("L"));
    assert_eq!(preview[0]["lane"], json!(0));
    assert!(bytes.starts_with(b"KHAENPLN"), "ABI v3 magic");
}

#[test]
fn split_input_output_profile_generates_two_in_twenty_two_out_plan() {
    let profile = AudioProfile::parse(&json!({
        "device": { "channels": 22 },
        "inputs": {
            "channels": 2,
            "sources": [
                {
                    "kind": "aes67",
                    "enabled": true,
                    "channels": [
                        { "channel": 0, "role": "L" },
                        { "channel": 1, "role": "R" },
                    ],
                },
                // 禁用的 device 源保留 4 个通道标签（> inputs.channels=2）：不参与 plan，
                // 因此不应让 profile 失效（启用时 UI 会把通道收敛到输入宽度）。
                {
                    "kind": "device",
                    "enabled": false,
                    "channels": [
                        { "channel": 0, "role": "None" },
                        { "channel": 1, "role": "None" },
                        { "channel": 2, "role": "None" },
                        { "channel": 3, "role": "None" },
                    ],
                },
            ],
        },
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 1, "enabled": true, "role": "R" },
        ],
    }))
    .expect("2-in / 22-out profile");
    assert_eq!(profile.input_channels, 2);
    assert_eq!(profile.device_channels, 22);
    let generated = super::plan::generate(&profile, &engine_config()).expect("generate");
    let plan = decode_plan(&generated.bytes);
    let content = plan.content.as_ref().expect("content");
    assert_eq!(content.in_channels, 2, "content is 2 channels");
    assert_eq!(content.out_lanes, 2);
    let routing = plan.routing.as_ref().expect("routing");
    assert_eq!(routing.dac_channels, 22, "routing keeps all 22 DAC slots");
    assert_eq!(routing.routes, vec![(0, 0), (1, 1)]);
    // 输入通道 2 不属于 inputs.channels=2：parse 必须拒绝，不得静默截断/重映射。
    assert!(AudioProfile::parse(&json!({
        "device": { "channels": 22 },
        "inputs": {
            "channels": 2,
            "sources": [{
                "kind": "aes67",
                "enabled": true,
                "channels": [{ "channel": 2, "role": "C" }],
            }],
        },
        "outputs": [{ "dac": 0, "enabled": true, "role": "L" }],
    }))
    .is_err());
}

#[test]
fn explicit_device_channels_drive_plan_content_and_routing_widths() {
    let profile = AudioProfile::parse(&json!({
        "device": { "channels": 6 },
        "outputs": [{ "dac": 0, "enabled": true, "role": "L" }],
    }))
    .expect("parse 6ch profile");
    assert_eq!(profile.device_channels, 6);
    assert_eq!(profile.outputs.len(), 6);
    let generated = super::plan::generate(&profile, &engine_config()).expect("generate");
    let plan = decode_plan(&generated.bytes);
    let content = plan.content.as_ref().expect("content");
    assert_eq!(content.in_channels, 6);
    assert_eq!(content.out_lanes, 1);
    let routing = plan.routing.as_ref().expect("routing");
    assert_eq!(routing.dac_channels, 6);
    assert_eq!(routing.routes, vec![(0, 0)]);
}

#[test]
fn missing_center_and_lfe_are_folded_with_the_configured_gains() {
    let profile = AudioProfile::parse(&json!({
        "outputs": two_way(),
        "inputs": {
            "sources": [{
                "kind": "aes67",
                "enabled": true,
                "channels": [
                    { "channel": 0, "role": "L" },
                    { "channel": 1, "role": "R" },
                    { "channel": 2, "role": "C" },
                    { "channel": 3, "role": "LFE" }
                ]
            }]
        }
    }))
    .expect("parse");
    let generated = super::plan::generate(&profile, &engine_config()).expect("generate");
    let (bytes, preview, downmix) = (
        generated.bytes,
        generated.folds_preview,
        generated.downmix_applied,
    );
    let plan = decode_plan(&bytes);
    let content = plan.content.as_ref().expect("content");
    // 2 直通 + C 下混到 2 lane + LFE 下混到 2 lane = 6 条 fold。
    assert_eq!(content.folds.len(), 6, "{:?}", content.folds);
    let center_folds = content.folds.iter().filter(|fold| fold.src == 2).count();
    let lfe_folds = content.folds.iter().filter(|fold| fold.src == 3).count();
    assert_eq!(center_folds, 2);
    assert_eq!(lfe_folds, 2);
    let expected = super::model::db_to_gain(-3.0);
    for fold in &content.folds {
        if fold.src == 2 || fold.src == 3 {
            assert!((fold.gain - expected).abs() < 1e-6, "{}", fold.gain);
        }
    }
    assert_eq!(downmix.len(), 2);
    let kinds = downmix
        .iter()
        .map(|entry| entry["kind"].as_str().expect("kind"))
        .collect::<Vec<_>>();
    assert_eq!(kinds, vec!["center", "lfe"]);
    assert_eq!(downmix[0]["lanes"], json!([0, 1]));
    assert_eq!(downmix[1]["lanes"], json!([0, 1]));
    // 预览包含下混标记。
    assert!(preview
        .iter()
        .any(|entry| entry["downmix"] == json!("center")));
    assert!(preview.iter().any(|entry| entry["downmix"] == json!("lfe")));
}

#[test]
fn group_fanout_normalises_by_sqrt_of_the_role_group() {
    let profile = AudioProfile::parse(&json!({
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 1, "enabled": true, "role": "L" },
            { "dac": 2, "enabled": true, "role": "L" },
            { "dac": 3, "enabled": true, "role": "L" },
            { "dac": 4, "enabled": true, "role": "R" }
        ],
        "inputs": { "sources": [{
            "kind": "aes67",
            "enabled": true,
            "channels": [{ "channel": 0, "role": "L" }, { "channel": 1, "role": "R" }]
        }] },
        "fanout": { "mode": "group" }
    }))
    .expect("parse");
    let generated = super::plan::generate(&profile, &engine_config()).expect("generate");
    let (bytes, preview) = (generated.bytes, generated.folds_preview);
    let plan = decode_plan(&bytes);
    let folds = &plan.content.as_ref().expect("content").folds;
    let left = folds
        .iter()
        .filter(|fold| fold.src == 0)
        .collect::<Vec<_>>();
    assert_eq!(left.len(), 4);
    for fold in left {
        assert!((fold.gain - 0.5).abs() < 1e-6, "{}", fold.gain);
    }
    let right = folds
        .iter()
        .filter(|fold| fold.src == 1)
        .collect::<Vec<_>>();
    assert_eq!(right.len(), 1);
    assert!((right[0].gain - 1.0).abs() < 1e-6);
    // 预览同样反映 group 增益。
    let preview_gain = preview
        .iter()
        .find(|entry| entry["channel"] == json!(0))
        .and_then(|entry| entry["gain"].as_f64())
        .expect("preview gain");
    assert!((preview_gain - 0.5).abs() < 1e-9, "{preview_gain}");
}

#[test]
fn source_gain_and_lane_gain_stack() {
    let profile = AudioProfile::parse(&json!({
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 1, "enabled": true, "role": "L" }
        ],
        "inputs": { "sources": [{
            "kind": "aes67",
            "enabled": true,
            "gain_db": -6.0,
            "channels": [{ "channel": 0, "role": "L" }]
        }] }
    }))
    .expect("parse");
    let bytes = super::plan::generate(&profile, &engine_config())
        .expect("generate")
        .bytes;
    let plan = decode_plan(&bytes);
    let folds = &plan.content.as_ref().expect("content").folds;
    assert_eq!(folds.len(), 2);
    let expected = super::model::db_to_gain(-6.0);
    for fold in folds {
        assert!((fold.gain - expected).abs() < 1e-6, "{}", fold.gain);
    }
}

#[test]
fn generated_plan_file_is_content_addressed_and_atomic() {
    let dir = TempDir::new("plan-file");
    let plans_dir = dir.path().join("plans");
    let generated =
        super::plan::generate_and_store(&default_profile(), &engine_config(), &plans_dir)
            .expect("generate and store");
    let path = std::path::Path::new(&generated.plan_path);
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some(format!("{}.plan", generated.sha256).as_str())
    );
    let bytes = std::fs::read(path).expect("read plan");
    assert_eq!(khaen_host::sha256_hex(&bytes), generated.sha256);
    // 目录里没有半截 tmp 文件。
    let leftovers = std::fs::read_dir(&plans_dir)
        .expect("list plans")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0);
}

// ---------------------------------------------------------------------------
// 回读 = 已生效状态：从通道模型（model.json）派生（T314）
// ---------------------------------------------------------------------------

/// 造一份 22 路 DAC 的通道模型（只填 motivate 到的角色；其余通道 role = null）。
fn model_with_roles(roles: &[(u16, &str)]) -> ChannelModel {
    let mut channels: Vec<Value> = Vec::new();
    for index in 0..DEVICE_CHANNELS {
        let role = roles
            .iter()
            .find(|(dac, _)| *dac == index)
            .map(|(_, role)| Value::String((*role).to_string()))
            .unwrap_or(Value::Null);
        channels.push(json!({
            "id": format!("motu:{index}"),
            "sink_id": "motu",
            "index": index,
            "role": role,
        }));
    }
    channel_model(json!({
        "schema": "khaen-model/v1",
        "version": 3,
        "dac_channels": DEVICE_CHANNELS,
        "channels": channels,
    }))
}

/// 按 model.json 的真实形状（serde）解析模型：测试只写关心到的字段。
fn channel_model(value: Value) -> ChannelModel {
    serde_json::from_value(value).expect("channel model json")
}

/// 用进程内 host link 的状态：GET 的聚合里 rt-host 相关字段只读，不会发真实 socket。
fn readback_state(tag: &str) -> (DaemonState, TempDir) {
    let dir = TempDir::new(tag);
    let state = DaemonState::new_with_auth(
        EngineConfig {
            block_frames: 128,
            sample_rate: 48_000,
            input_channels: 2,
            output_channels: 2,
        },
        crate::auth::AuthConfig::for_tests(dir.path()),
    )
    .expect("daemon state");
    (
        state.with_host_link(crate::host_link::HostLink::process()),
        dir,
    )
}

/// GET 快照里的启用行（dac, role）。
fn enabled_rows(body: &Value) -> Vec<(u64, String)> {
    body["profile"]["outputs"]
        .as_array()
        .expect("profile.outputs")
        .iter()
        .filter(|row| row["enabled"] == json!(true))
        .map(|row| {
            (
                row["dac"].as_u64().expect("dac"),
                row["role"].as_str().expect("role").to_string(),
            )
        })
        .collect()
}

#[test]
fn model_readback_reports_the_seven_roles_the_model_applied() {
    let model = model_with_roles(&[
        (0, "L"),
        (1, "R"),
        (2, "Ls"),
        (3, "Rs"),
        (4, "Tfl"),
        (5, "Tfr"),
        (7, "Sub"),
    ]);
    let profile = AudioProfile::from_model(&model);
    assert_eq!(profile.device_channels, DEVICE_CHANNELS);
    assert_eq!(profile.outputs.len(), usize::from(DEVICE_CHANNELS));
    let enabled: Vec<(u16, &str)> = profile
        .outputs
        .iter()
        .filter(|row| row.enabled)
        .map(|row| (row.dac, row.role.as_str()))
        .collect();
    assert_eq!(
        enabled,
        vec![
            (0, "L"),
            (1, "R"),
            (2, "Ls"),
            (3, "Rs"),
            (4, "Tfl"),
            (5, "Tfr"),
            (7, "Sub"),
        ]
    );
    // 模型没写的 DAC 一律禁用 + None（不冒充）。
    for row in profile
        .outputs
        .iter()
        .filter(|row| ![0, 1, 2, 3, 4, 5, 7].contains(&row.dac))
    {
        assert!(!row.enabled, "DAC {} 不该被启用", row.dac);
        assert_eq!(row.role, SpeakerRole::None, "DAC {} 角色不该被编", row.dac);
    }
}

#[test]
fn model_readback_with_only_lr_keeps_the_first_run_output_rows() {
    let model = model_with_roles(&[(0, "L"), (1, "R")]);
    let derived = AudioProfile::from_model(&model);
    let documented = AudioProfile::for_device_channels(DEVICE_CHANNELS);
    // 防回归：模型只填 L/R 时，输出行必须与旧的首次运行默认逐字段一致。
    assert_eq!(derived.device_channels, documented.device_channels);
    assert_eq!(derived.input_channels, documented.input_channels);
    assert_eq!(derived.outputs, documented.outputs);
    assert_eq!(derived.downmix, documented.downmix);
    assert_eq!(derived.fanout, documented.fanout);
    // 输入角色模型不记录：不拿首次运行的 L/R 冒充（旧默认的 sources 仍是 stereo L/R）。
    assert!(
        derived.sources.iter().all(|source| source
            .channels
            .iter()
            .all(|channel| channel.role == SpeakerRole::None)),
        "输入通道角色不得从模型缺席的数据里编出来"
    );
}

#[test]
fn model_readback_never_enables_a_dac_the_model_leaves_unassigned() {
    let mut model = channel_model(json!({
        "schema": "khaen-model/v1",
        "dac_channels": 8,
        "channels": [
            { "id": "motu:0", "sink_id": "motu", "index": 0, "role": "None" },
            { "id": "motu:1", "sink_id": "motu", "index": 1, "role": null },
            { "id": "motu:2", "sink_id": "motu", "index": 2, "role": "Ls" },
        ],
    }));
    // 补一行“模型里没有的通道”，验证缺行也不会被猜成启用。
    model.channels.retain(|channel| channel.index != 1);
    let profile = AudioProfile::from_model(&model);
    assert_eq!(profile.outputs[0].role, SpeakerRole::None);
    assert!(!profile.outputs[0].enabled);
    assert_eq!(profile.outputs[1].role, SpeakerRole::None);
    assert!(!profile.outputs[1].enabled);
    assert_eq!(profile.outputs[2].role, SpeakerRole::Ls);
    assert!(profile.outputs[2].enabled);
    for row in profile.outputs.iter().filter(|row| row.dac > 2) {
        assert_eq!(row.role, SpeakerRole::None);
        assert!(!row.enabled);
    }
}

#[test]
fn model_readback_keeps_the_models_real_level_and_name() {
    let model = channel_model(json!({
        "schema": "khaen-model/v1",
        "dac_channels": 4,
        "channels": [
            { "id": "motu:0", "sink_id": "motu", "index": 0, "role": "L", "name": " 左主箱 ", "hot": { "level_db": -6.5 } },
            { "id": "motu:1", "sink_id": "motu", "index": 1, "role": "Custom" },
            { "id": "motu:2", "sink_id": "motu", "index": 2, "role": null },
            { "id": "motu:3", "sink_id": "motu", "index": 3, "role": "R" },
        ],
    }));
    let (profile, reasons) = AudioProfile::from_model_with_reasons(&model);
    assert_eq!(profile.outputs[0].gain_db, -6.5, "电平取自模型，不编 0 dB");
    assert_eq!(profile.outputs[0].custom_label.as_deref(), Some("左主箱"));
    assert_eq!(profile.outputs[1].role, SpeakerRole::Custom);
    assert!(profile.outputs[1].enabled);
    assert_eq!(
        profile.outputs[1].custom_label, None,
        "Custom 没有名字时不能编 label"
    );
    assert_eq!(profile.outputs[3].gain_db, 0.0, "模型电平是 0 就报 0");
    let reason = reasons
        .get("profile.outputs[1].custom_label")
        .expect("Custom 缺 label 必须留原因");
    assert!(reason.contains("Custom"), "{reason}");
}

#[test]
fn model_readback_reports_unknown_model_roles_as_unassigned_with_a_reason() {
    let model = model_with_roles(&[(0, "L"), (1, "SW-A")]);
    let (profile, reasons) = AudioProfile::from_model_with_reasons(&model);
    assert_eq!(profile.outputs[1].role, SpeakerRole::None);
    assert!(!profile.outputs[1].enabled);
    let reason = reasons
        .get("profile.outputs[1].role")
        .expect("未知角色必须留原因");
    assert!(reason.contains("SW-A"), "{reason}");
}

#[test]
fn model_readback_takes_the_input_width_and_content_slots_from_the_model() {
    let model = channel_model(json!({
        "schema": "khaen-model/v1",
        "dac_channels": 22,
        "channels": [
            { "id": "motu:0", "sink_id": "motu", "index": 0, "role": "L" },
            { "id": "motu:1", "sink_id": "motu", "index": 1, "role": "R" },
        ],
        "content_channels": [
            { "id": "c0", "stream_id": "aes67-1", "channel_in_stream": 0 },
            { "id": "c1", "stream_id": "aes67-1", "channel_in_stream": 1 },
            { "id": "c5", "stream_id": "aes67-1", "channel_in_stream": 5, "orphaned": true },
        ],
        "fingerprint": { "input_channels": 6, "block_frames": 128, "sample_rate": 48_000 },
    }));
    let (profile, reasons) = AudioProfile::from_model_with_reasons(&model);
    assert_eq!(profile.input_channels, 6, "输入宽度取模型指纹");
    let aes67 = profile
        .sources
        .iter()
        .find(|source| source.kind == SourceKind::Aes67)
        .expect("aes67 source");
    assert!(aes67.enabled);
    let slots: Vec<(u16, SpeakerRole)> = aes67
        .channels
        .iter()
        .map(|channel| (channel.channel, channel.role))
        .collect();
    assert_eq!(
        slots,
        vec![
            (0, SpeakerRole::None),
            (1, SpeakerRole::None),
            (5, SpeakerRole::None),
        ],
        "槽位来自模型的内容声道，角色不编"
    );
    assert!(
        reasons.contains_key("profile.inputs.sources[aes67].channels[5]"),
        "孤儿内容声道要在 reasons 里点名"
    );
    assert!(
        reasons.contains_key("profile.inputs.sources[aes67].channels[].role"),
        "输入角色缺席要在 reasons 里说明"
    );
}

#[test]
fn model_readback_is_idempotent() {
    let model = model_with_roles(&[(0, "L"), (1, "R"), (2, "Ls"), (3, "Rs")]);
    let first = AudioProfile::from_model(&model);
    let second = AudioProfile::from_model(&model);
    assert_eq!(first, second);
    assert_eq!(first.to_json(), second.to_json());
}

#[test]
fn get_profile_reads_the_applied_model_when_no_profile_is_saved() {
    let (state, _dir) = readback_state("readback-model");
    state
        .model()
        .save(model_with_roles(&[
            (0, "L"),
            (1, "R"),
            (2, "Ls"),
            (3, "Rs"),
            (4, "Tfl"),
            (5, "Tfr"),
            (7, "Sub"),
        ]))
        .expect("save model");
    let body = super::api::compose_profile_snapshot(&state);
    assert_eq!(body["saved"], json!(false), "还没有已存 profile");
    assert_eq!(
        enabled_rows(&body),
        vec![
            (0, "L".to_string()),
            (1, "R".to_string()),
            (2, "Ls".to_string()),
            (3, "Rs".to_string()),
            (4, "Tfl".to_string()),
            (5, "Tfr".to_string()),
            (7, "Sub".to_string()),
        ],
        "回读必须等于模型里的 7 个角色"
    );
    let reason = body["reasons"]["profile"]
        .as_str()
        .expect("profile 来源原因");
    assert!(reason.contains("channel model"), "{reason}");
    // 连续 GET 两次完全一致（幂等）。
    assert_eq!(body, super::api::compose_profile_snapshot(&state));
}

#[test]
fn get_profile_falls_back_to_the_first_run_default_without_a_model_file() {
    let (state, _dir) = readback_state("readback-no-model");
    let body = super::api::compose_profile_snapshot(&state);
    assert_eq!(body["saved"], json!(false));
    let rows = body["profile"]["outputs"].as_array().expect("outputs");
    assert_eq!(rows.len(), usize::from(DEVICE_CHANNELS));
    assert_eq!(rows[0]["role"], json!("L"));
    assert_eq!(rows[0]["enabled"], json!(true));
    assert_eq!(rows[1]["role"], json!("R"));
    assert_eq!(rows[1]["enabled"], json!(true));
    assert_eq!(rows[2]["role"], json!("None"));
    assert_eq!(rows[2]["enabled"], json!(false));
    let reason = body["reasons"]["profile"].as_str().expect("原因");
    assert!(reason.contains("first-run 2.0 default"), "{reason}");
}

#[test]
fn apply_then_get_returns_the_applied_profile() {
    let (state, _dir) = readback_state("readback-roundtrip");
    // 已生效的通道模型仍是 2.0。
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R")]))
        .expect("save model");
    let profile = AudioProfile::parse(&json!({
        "device": { "channels": DEVICE_CHANNELS },
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L" },
            { "dac": 1, "enabled": true, "role": "R" },
            { "dac": 2, "enabled": true, "role": "C" },
            { "dac": 3, "enabled": true, "role": "Ls" },
            { "dac": 4, "enabled": true, "role": "Rs" },
            { "dac": 5, "enabled": true, "role": "LFE" },
        ],
    }))
    .expect("parse profile");
    // apply 的两阶段：prepare 拿 token -> commit 落盘（与 PUT /api/audio-profile 同路径）。
    let store = state.audio_profile();
    let draft = store.put_draft(
        profile.clone(),
        ProfileDiff::default(),
        Instant::now(),
        "2026-12-11T00:00:00Z",
    );
    let taken = store
        .take_draft(&draft.token, Instant::now())
        .expect("take draft");
    let saved = store
        .save(taken.profile, "2026-12-11T00:00:01Z")
        .expect("commit profile");
    assert_eq!(saved.revision, 1);
    let body = super::api::compose_profile_snapshot(&state);
    assert_eq!(body["saved"], json!(true));
    assert_eq!(body["revision"], json!(1));
    assert_eq!(
        body["profile"],
        profile.to_json(),
        "apply 后 GET 必须等于刚 apply 的 profile"
    );
    assert_eq!(
        super::api::compose_profile_snapshot(&state)["profile"],
        profile.to_json(),
        "再 GET 一次仍是同一份"
    );
}

#[test]
fn saved_profile_readback_reports_the_model_drift_instead_of_hiding_it() {
    let (state, _dir) = readback_state("readback-drift");
    state
        .audio_profile()
        .save(
            AudioProfile::for_device_channels(DEVICE_CHANNELS),
            "2026-12-11T00:00:00Z",
        )
        .expect("save profile");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R"), (2, "Ls")]))
        .expect("save model");
    let body = super::api::compose_profile_snapshot(&state);
    // 回读主体仍是已存 profile（apply -> GET 往返不能被模型改写）。
    assert_eq!(body["saved"], json!(true));
    assert_eq!(
        enabled_rows(&body),
        vec![(0, "L".to_string()), (1, "R".to_string())]
    );
    // 模型与已存 profile 分叉：差异要如实写进 reasons，不能静默吞掉。
    let drift = body["reasons"]["profile.model_drift"]
        .as_str()
        .expect("分叉原因");
    assert!(drift.contains("[2]"), "{drift}");
}

#[test]
fn empty_output_profile_refuses_plan_generation() {
    let mut value = default_profile().to_json();
    for row in value["outputs"].as_array_mut().expect("outputs") {
        row["enabled"] = json!(false);
        row["role"] = json!("None");
    }
    let profile = AudioProfile::parse(&value).expect("parse");
    let error = super::plan::generate(&profile, &engine_config()).expect_err("no lanes");
    assert!(
        matches!(error, super::plan::PlanGenerateError::InvalidProfile(_)),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// T330：profile 角色 ⇄ 通道模型同步（commit 事务 / channels 写回 / drift 兜底）
// ---------------------------------------------------------------------------

use std::sync::Mutex;

use crate::model::store::{Snapshot, StoreError};
use crate::model::Model as SyncModel;
use crate::model::ModelStore;

use super::sync::ChannelModelPort;
use super::sync::{
    apply_profile_roles, commit_profile_atomic, drift_dacs, reconcile_saved_profile,
};

/// 可注入失败的模型端口：包一层真实 ModelStore（照样落盘，便于断言磁盘结果），
/// 按 1-based 序号让第 N 次 save 失败（不碰真实磁盘坏道、不加环境变量开关）。
struct ScriptedModelPort {
    store: ModelStore,
    attempts: Mutex<usize>,
    fail_on: Vec<usize>,
    saved: Mutex<Vec<SyncModel>>,
    profile_path: Option<PathBuf>,
    profile_existed_at_save: Mutex<Vec<bool>>,
}

impl ScriptedModelPort {
    fn new(store: ModelStore) -> Self {
        Self {
            store,
            attempts: Mutex::new(0),
            fail_on: Vec::new(),
            saved: Mutex::new(Vec::new()),
            profile_path: None,
            profile_existed_at_save: Mutex::new(Vec::new()),
        }
    }

    /// 第 N 次 save（1-based）返回失败。
    fn failing_on(store: ModelStore, indices: &[usize]) -> Self {
        let mut port = Self::new(store);
        port.fail_on = indices.to_vec();
        port
    }

    /// 记录每次 save 时 profile 文件是否已经存在（验证「先 model、后 profile」的顺序）。
    fn watch_profile(mut self, path: PathBuf) -> Self {
        self.profile_path = Some(path);
        self
    }

    fn saved_models(&self) -> Vec<SyncModel> {
        self.saved.lock().expect("port").clone()
    }

    fn profile_existed_at_save(&self) -> Vec<bool> {
        self.profile_existed_at_save.lock().expect("port").clone()
    }
}

impl ChannelModelPort for ScriptedModelPort {
    fn snapshot(&self) -> Snapshot {
        self.store.snapshot()
    }

    fn save(&self, model: SyncModel) -> Result<SyncModel, StoreError> {
        let attempt = {
            let mut attempts = self.attempts.lock().expect("port");
            *attempts += 1;
            *attempts
        };
        self.saved.lock().expect("port").push(model.clone());
        if let Some(path) = &self.profile_path {
            self.profile_existed_at_save
                .lock()
                .expect("port")
                .push(path.exists());
        }
        if self.fail_on.contains(&attempt) {
            return Err(StoreError::Io(format!(
                "injected model save failure #{attempt}"
            )));
        }
        self.store.save(model)
    }
}

/// 拿一份已经 take 出草稿槽的 draft（与 PUT stage=commit 走同一份数据）。
fn taken_draft(
    store: &super::store::AudioProfileStore,
    profile: &AudioProfile,
) -> super::store::PendingProfileDraft {
    let draft = store.put_draft(
        profile.clone(),
        ProfileDiff::default(),
        Instant::now(),
        "2026-12-12T00:00:00Z",
    );
    store
        .take_draft(&draft.token, Instant::now())
        .expect("take draft")
}

/// 指定设备宽度 + 启用行（角色）的 profile。
fn profile_with_roles(device_channels: u16, roles: &[(u16, &str)]) -> AudioProfile {
    let outputs: Vec<Value> = roles
        .iter()
        .map(|(dac, role)| json!({ "dac": dac, "enabled": true, "role": role }))
        .collect();
    AudioProfile::parse(&json!({
        "device": { "channels": device_channels },
        "outputs": outputs,
    }))
    .expect("parse profile")
}

#[test]
fn commit_writes_the_profile_roles_into_the_channel_model_before_the_profile_file() {
    let (state, _dir) = readback_state("sync-commit");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R")]))
        .expect("save model");
    let profile = profile_with_roles(DEVICE_CHANNELS, &[(0, "L"), (1, "R"), (2, "C"), (3, "Ls")]);
    let store = state.audio_profile();
    let port = ScriptedModelPort::new(state.model().clone()).watch_profile(store.file_path());
    let draft = taken_draft(store, &profile);
    let committed =
        commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z").expect("commit");

    assert_eq!(committed.saved.revision, 1);
    assert!(committed.model_written);
    assert_eq!(committed.sync.changed_dacs(), vec![2, 3]);
    // 落盘后的 model.json 角色 == 刚保存的 profile 角色（重启后 startup_apply 按它下发）。
    state.model().reload();
    let model = state.model().snapshot().model;
    assert_eq!(
        model.channel_at(2).and_then(|c| c.role.clone()),
        Some("C".to_string())
    );
    assert_eq!(
        model.channel_at(3).and_then(|c| c.role.clone()),
        Some("Ls".to_string())
    );
    assert_eq!(model.channel_at(4).and_then(|c| c.role.clone()), None);
    // 顺序：写 model 的时候 profile 文件还不存在（先 model、后 profile）。
    assert_eq!(port.profile_existed_at_save(), vec![false]);
    // 正常流程走完后 GET 不再报 drift（兜底告警必须为空）。
    let body = super::api::compose_profile_snapshot(&state);
    assert!(
        body["reasons"].get("profile.model_drift").is_none(),
        "{}",
        body["reasons"]
    );
    assert_eq!(body["saved"], json!(true));
}

#[test]
fn commit_does_not_rewrite_the_model_when_the_roles_already_match() {
    let (state, _dir) = readback_state("sync-noop");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R")]))
        .expect("save model");
    let store = state.audio_profile();
    let port = ScriptedModelPort::new(state.model().clone());
    let draft = taken_draft(store, &default_profile());
    let committed =
        commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z").expect("commit");
    assert!(!committed.model_written);
    assert!(
        port.saved_models().is_empty(),
        "角色没变就不该重写 model.json"
    );
    assert_eq!(committed.saved.profile, default_profile());
}

#[test]
fn commit_creates_the_model_skeleton_when_no_model_exists() {
    let (state, _dir) = readback_state("sync-skeleton");
    assert!(!state.model().snapshot().exists);
    let profile = profile_with_roles(DEVICE_CHANNELS, &[(0, "L"), (1, "R"), (2, "C")]);
    let store = state.audio_profile();
    let port = ScriptedModelPort::new(state.model().clone());
    let draft = taken_draft(store, &profile);
    let committed =
        commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z").expect("commit");
    assert!(committed.model_written);
    assert!(committed.sync.created_skeleton);
    state.model().reload();
    let model = state.model().snapshot().model;
    assert_eq!(model.dac_channels, DEVICE_CHANNELS);
    assert_eq!(model.channels.len(), usize::from(DEVICE_CHANNELS));
    assert_eq!(
        model.channel_at(2).and_then(|c| c.role.clone()),
        Some("C".to_string())
    );
}

#[test]
fn a_model_write_failure_leaves_the_profile_unsaved_and_the_model_untouched() {
    let (state, _dir) = readback_state("sync-model-fail");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R")]))
        .expect("save model");
    let profile = profile_with_roles(DEVICE_CHANNELS, &[(0, "L"), (1, "R"), (2, "C")]);
    let store = state.audio_profile();
    let port = ScriptedModelPort::failing_on(state.model().clone(), &[1]);
    let draft = taken_draft(store, &profile);
    let error = commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z")
        .expect_err("model 写失败必须报错");
    assert_eq!(
        error.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(error.code(), "internal_error");
    assert!(
        !store.file_path().exists(),
        "profile 不能在 model 失败后落盘"
    );
    state.model().reload();
    let model = state.model().snapshot().model;
    assert_eq!(model.channel_at(2).and_then(|c| c.role.clone()), None);
    // 只尝试过一次 model 写（没有 profile 写、没有回滚）。
    assert_eq!(port.saved_models().len(), 1);
}

#[test]
fn a_profile_write_failure_rolls_the_channel_model_back() {
    let (state, _dir) = readback_state("sync-profile-fail");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R")]))
        .expect("save model");
    let profile = profile_with_roles(DEVICE_CHANNELS, &[(0, "L"), (1, "R"), (2, "C")]);
    let store = state.audio_profile();
    // profile 落盘必失败：把目标路径变成目录（rename 到目录在 Windows/Linux 都失败）。
    std::fs::create_dir_all(store.file_path()).expect("make profile path unusable");
    let port = ScriptedModelPort::new(state.model().clone());
    let draft = taken_draft(store, &profile);
    let error = commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z")
        .expect_err("profile 写失败必须报错");
    assert_eq!(
        error.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    // 两次 model 写：先写新角色、再回滚成操作前快照。
    let saves = port.saved_models();
    assert_eq!(saves.len(), 2, "先写 model、失败后回滚 model");
    assert_eq!(
        saves[0].channel_at(2).and_then(|c| c.role.clone()),
        Some("C".to_string())
    );
    assert_eq!(
        saves[1].channel_at(2).and_then(|c| c.role.clone()),
        None,
        "回滚必须写回操作前的角色"
    );
    // 磁盘上的 model.json 已经回到操作前（不是只回滚内存缓存）。
    state.model().reload();
    let model = state.model().snapshot().model;
    assert_eq!(model.channel_at(2).and_then(|c| c.role.clone()), None);
    assert_eq!(
        model.channel_at(0).and_then(|c| c.role.clone()),
        Some("L".to_string())
    );
}

#[test]
fn a_failed_model_rollback_is_reported_as_a_split_state() {
    let (state, _dir) = readback_state("sync-rollback-fail");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R")]))
        .expect("save model");
    let profile = profile_with_roles(DEVICE_CHANNELS, &[(0, "L"), (1, "R"), (2, "C")]);
    let store = state.audio_profile();
    std::fs::create_dir_all(store.file_path()).expect("make profile path unusable");
    // 第 1 次（写角色）成功、第 2 次（回滚）失败。
    let port = ScriptedModelPort::failing_on(state.model().clone(), &[2]);
    let draft = taken_draft(store, &profile);
    let error = commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z")
        .expect_err("回滚失败也必须报错");
    assert_eq!(
        error.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(port.saved_models().len(), 2);
    // 回滚失败：model.json 留着新角色，profile 没写 —— 分叉由 GET 的 drift 告警兜底。
    state.model().reload();
    let model = state.model().snapshot().model;
    assert_eq!(
        model.channel_at(2).and_then(|c| c.role.clone()),
        Some("C".to_string())
    );
    let saved = AudioProfile::default();
    assert_eq!(
        drift_dacs(&model, &saved),
        vec![2],
        "回滚失败后的分叉必须被 drift 判据抓到"
    );
}

#[test]
fn commit_refuses_a_profile_that_needs_dacs_the_model_does_not_have() {
    let (state, _dir) = readback_state("sync-uncovered");
    // 模型只有 4 路（运行期设备的真实宽度），profile 声明 8 路并启用 DAC6。
    let mut model = model_with_roles(&[(0, "L"), (1, "R")]);
    model.dac_channels = 4;
    model.ensure_channels();
    state.model().save(model).expect("save model");
    let profile = profile_with_roles(8, &[(0, "L"), (1, "R"), (6, "C")]);
    let store = state.audio_profile();
    let port = ScriptedModelPort::new(state.model().clone());
    let draft = taken_draft(store, &profile);
    let error = commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z")
        .expect_err("模型写不下的 DAC 必须拒绝，不能假成功");
    assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
    assert_eq!(error.code(), "model_structure_mismatch");
    // 拒绝发生在任何写入之前：model 与 profile 都保持操作前状态。
    assert!(port.saved_models().is_empty(), "拒绝时不能写 model");
    assert!(!store.file_path().exists(), "拒绝时不能写 profile");
}

#[test]
fn commit_clears_model_roles_outside_the_profiles_device_width() {
    let (state, _dir) = readback_state("sync-clear");
    state
        .model()
        .save(model_with_roles(&[(0, "L"), (1, "R"), (20, "Ls")]))
        .expect("save model");
    // 设备只有 8 路：DAC20 在 profile 的世界里不存在。
    let profile = profile_with_roles(8, &[(0, "L"), (1, "R")]);
    let store = state.audio_profile();
    let port = ScriptedModelPort::new(state.model().clone());
    let draft = taken_draft(store, &profile);
    let committed =
        commit_profile_atomic(store, &port, draft, "2026-12-12T00:00:01Z").expect("commit");
    assert_eq!(committed.sync.cleared_dacs(), vec![20]);
    state.model().reload();
    let model = state.model().snapshot().model;
    assert_eq!(model.channel_at(20).and_then(|c| c.role.clone()), None);
    assert!(drift_dacs(&model, &committed.saved.profile).is_empty());
    let body = super::api::compose_profile_snapshot(&state);
    assert!(
        body["reasons"].get("profile.model_drift").is_none(),
        "{}",
        body["reasons"]
    );
}

#[test]
fn apply_profile_roles_writes_the_custom_label_into_the_channel_name() {
    let profile = AudioProfile::parse(&json!({
        "device": { "channels": 4 },
        "outputs": [
            { "dac": 0, "enabled": true, "role": "L",
              "custom_label": null },
            { "dac": 1, "enabled": true, "role": "R" },
            { "dac": 2, "enabled": true, "role": "Custom", "custom_label": "左后补声" },
        ],
    }))
    .expect("parse");
    let mut model = model_with_roles(&[(0, "L"), (1, "R")]);
    let sync = apply_profile_roles(&mut model, &profile);
    assert_eq!(sync.changed_dacs(), vec![2]);
    let channel = model.channel_at(2).expect("dac 2");
    assert_eq!(channel.role.as_deref(), Some("Custom"));
    assert_eq!(channel.name, "左后补声");
    // 回读：Custom 的 label 来自 name，不写就变成「Custom 没有 label」（非法 profile）。
    let (derived, reasons) = AudioProfile::from_model_with_reasons(&model);
    assert_eq!(derived.outputs[2].role, SpeakerRole::Custom);
    assert_eq!(derived.outputs[2].custom_label.as_deref(), Some("左后补声"));
    assert!(!reasons.contains_key("profile.outputs[2].custom_label"));
}

#[test]
fn reconcile_writes_the_model_roles_back_into_the_saved_profile() {
    let (state, _dir) = readback_state("sync-reconcile");
    let store = state.audio_profile();
    store
        .save(default_profile(), "2026-12-11T00:00:00Z")
        .expect("save profile");
    let model = model_with_roles(&[(0, "L"), (1, "C")]);
    let outcome = reconcile_saved_profile(store, &model, "2026-12-11T00:00:01Z");
    assert_eq!(outcome.state, "updated");
    assert_eq!(outcome.changed_dacs, vec![1]);
    assert_eq!(outcome.revision, Some(2));
    assert!(outcome.reasons.is_empty(), "{:?}", outcome.reasons);
    let saved = store.load().expect("load").expect("saved");
    assert_eq!(saved.profile.outputs[1].role, SpeakerRole::C);
    assert!(saved.profile.outputs[1].enabled);
    assert_eq!(saved.profile.outputs[0].role, SpeakerRole::L);
    // 写回之后 GET 的回读与模型一致（drift 判据为空）。
    assert!(drift_dacs(&model, &saved.profile).is_empty());
}

#[test]
fn reconcile_is_a_no_op_when_the_saved_profile_already_matches_the_model() {
    let (state, _dir) = readback_state("sync-reconcile-noop");
    let store = state.audio_profile();
    store
        .save(default_profile(), "2026-12-11T00:00:00Z")
        .expect("save profile");
    let before = std::fs::read(store.file_path()).expect("read profile");
    let outcome = reconcile_saved_profile(
        store,
        &model_with_roles(&[(0, "L"), (1, "R")]),
        "2026-12-11T00:00:01Z",
    );
    assert_eq!(outcome.state, "unchanged");
    assert!(outcome.changed_dacs.is_empty());
    assert_eq!(outcome.revision, Some(1), "没改动就不该 bump revision");
    assert_eq!(std::fs::read(store.file_path()).expect("read"), before);
}

#[test]
fn reconcile_skips_a_profile_that_would_become_structurally_invalid() {
    let (state, _dir) = readback_state("sync-reconcile-invalid");
    let store = state.audio_profile();
    store
        .save(default_profile(), "2026-12-11T00:00:00Z")
        .expect("save profile");
    // 模型把所有角色清空 -> 写回会让 profile 变成「全部禁用」（结构性错误）。
    let outcome = reconcile_saved_profile(store, &model_with_roles(&[]), "2026-12-11T00:00:01Z");
    assert_eq!(outcome.state, "skipped");
    assert!(outcome.changed_dacs.is_empty());
    assert!(
        outcome
            .reasons
            .iter()
            .any(|reason| reason.contains("invalid")),
        "{:?}",
        outcome.reasons
    );
    let saved = store.load().expect("load").expect("saved");
    assert_eq!(saved.profile, default_profile(), "profile 文件不能改坏");
}

#[test]
fn reconcile_reports_unknown_model_roles_instead_of_guessing() {
    let (state, _dir) = readback_state("sync-reconcile-unknown");
    let store = state.audio_profile();
    store
        .save(default_profile(), "2026-12-11T00:00:00Z")
        .expect("save profile");
    let outcome = reconcile_saved_profile(store, &model_with_roles(&[(0, "L"), (1, "SW-A")]), "t");
    assert_eq!(outcome.state, "skipped");
    assert!(
        outcome.reasons.iter().any(|reason| reason.contains("SW-A")),
        "{:?}",
        outcome.reasons
    );
    let saved = store.load().expect("load").expect("saved");
    assert_eq!(saved.profile.outputs[1].role, SpeakerRole::R, "不猜映射");
}

#[test]
fn reconcile_reports_no_saved_profile_without_writing_anything() {
    let (state, _dir) = readback_state("sync-reconcile-none");
    let store = state.audio_profile();
    let outcome = reconcile_saved_profile(store, &model_with_roles(&[(0, "L")]), "t");
    assert_eq!(outcome.state, "no_saved_profile");
    assert!(!store.file_path().exists());
}

#[test]
fn drift_flags_model_roles_assigned_outside_the_profiles_device_width() {
    let model = model_with_roles(&[(0, "L"), (1, "R"), (20, "Ls")]);
    let wide = AudioProfile::for_device_channels(DEVICE_CHANNELS);
    assert_eq!(drift_dacs(&model, &wide), vec![20]);
    // 设备宽度 8 的 profile：DAC20 在 profile 之外，同样算分叉。
    let narrow = profile_with_roles(8, &[(0, "L"), (1, "R")]);
    assert_eq!(drift_dacs(&model, &narrow), vec![20]);
    // 设备通道数本身（模型 22 vs profile 8）不算分叉。
    let clean = model_with_roles(&[(0, "L"), (1, "R")]);
    assert!(drift_dacs(&clean, &narrow).is_empty());
}
