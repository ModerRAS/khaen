//! T19 / D-034 第 2 步：按组目标曲线（calibration/targets.rs）的 REST 端到端测试。
//!
//! 覆盖：
//! - 组由布局派生（读已保存 audio profile 的已启用输出行）：5.1.2 的 all/front/surround/
//!   height/sub 与真实 DAC 通道；布局不可派生时 source:"unavailable" + 空 groups + reasons，
//!   且**不能**凭空建曲线（不按 2.0 硬猜）。
//! - 落盘：projects/<project>/targets/<id>.json，id = 内容 sha256，文件内 sha256 同值，
//!   points_sha256 = designer 的 canonical points sha256；**写后回读逐字段一致**（测试自己
//!   重算 content_sha256 与 designer 点哈希），GET 详情 / 列表与创建回执一致。
//! - 幂等：同内容再 POST -> 200 同 id、只有一个文件。
//! - 校验（daemon 侧，不静默修正）：组不在布局/点数/频率顺序/插值/coverage/窗帘/boost 上限
//!   全部返回 E_TARGET_CURVE_INVALID + details.reason；形状错误仍是 invalid_request；
//!   任何被拒请求都不落盘。max_boost_db 显式放宽后同一份点原样通过（不裁剪点）。
//! - **与求解器同一套用户曲线门（2026-12-13 实测缺陷修复）**：落盘前调用
//!   khaen_calibration::peq_fit::validate_user_target_curve_points（与 calibration_solve
//!   job 同一个函数）—— 点数 < 8、相对 1 kHz 的 boost > +3 dB 在保存时就 400（reason 仍用既有
//!   E_TGT_POINTS / E_TGT_BOOST 码表），不再"201 保存成功、第 3 步才失败"；PUT 同判据且
//!   拒收时旧版本原样保留。
//! - 版本链：PUT = 新 id + 旧条目 superseded_by；列表默认隐藏旧版本；已 superseded 再 PUT 409。
//! - 删除：被 base_id 引用的曲线 409 E_TARGET_CURVE_IN_USE，解除后可 204 删除；删除当前版本时把版本链直接前驱（superseded_by 指向它的旧版本）提升回当前，删除仍有前驱指向的历史版本仍 409；404/400 语义。
//! - 回读不可信：改文件内容留 id -> 详情 500 E_TARGET_CURVE_STORE，列表跳过 + reason。
//! - 鉴权：未登录 401、Cookie 会话写方法缺 X-KHAEN-CSRF 403 forbidden。

mod support;

use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use khaen_daemon::audio_profile::{AudioProfile, SpeakerRole};
use khaen_daemon::auth::SESSION_COOKIE;
use khaen_daemon::calibration::targets::TargetCurveFile;
use khaen_designer::targets::{canonical_points_sha256, TargetPoint};

const GROUPS: &str = "/api/calibration/groups";
const CURVES: &str = "/api/calibration/target-curves";
const PROJECT: &str = "demo";

/// 把一个布局写进已保存的 audio profile（bare profile JSON，store 兼容该外壳）。
fn profile_json(rows: &[(u16, &str)]) -> Value {
    let mut profile = AudioProfile::default();
    for row in profile.outputs.iter_mut() {
        row.enabled = false;
        row.role = SpeakerRole::None;
    }
    for (dac, role) in rows {
        let row = profile
            .outputs
            .iter_mut()
            .find(|row| row.dac == *dac)
            .expect("profile has a row for every device channel");
        row.enabled = true;
        row.role = SpeakerRole::parse(role).expect("canonical role");
    }
    profile.to_json()
}

async fn spawn_with_layout(rows: &[(u16, &str)]) -> (support::TestServer, support::TempStateDir) {
    let dir = support::TempStateDir::new("targets");
    if !rows.is_empty() {
        let bytes = serde_json::to_vec(&profile_json(rows)).expect("profile bytes");
        fs::write(dir.path().join("audio-profile.json"), bytes).expect("write audio profile");
    }
    let mut server = support::spawn_at(dir.path()).await;
    server.sign_in().await;
    (server, dir)
}

/// 10 点、20 Hz-20 kHz、全 0 dB 的合法网格（>= 求解器用户曲线门的 8 点下限）。
fn full_band_points() -> Vec<Value> {
    [
        20.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0, 20000.0,
    ]
    .into_iter()
    .map(|hz| json!({"hz": hz, "db": 0.0}))
    .collect()
}

fn full_band() -> Value {
    Value::Array(full_band_points())
}

fn curve_body(group: &str) -> Value {
    json!({
        "project": PROJECT,
        "group": group,
        "points": full_band(),
        "name": "前置-夜间",
        "note": "低频略抬 2 dB",
        "curtains": {"lo_hz": 30.0, "hi_hz": 18000.0},
    })
}

async fn create(server: &support::TestServer, body: &Value) -> support::HttpResponse {
    support::request_json(server, "POST", CURVES, &body.to_string()).await
}

async fn list(server: &support::TestServer, query: &str) -> support::HttpResponse {
    support::request(server, "GET", &format!("{CURVES}?{query}")).await
}

fn assert_error(response: &support::HttpResponse, status: u16, code: &str) {
    assert_eq!(
        response.status,
        status,
        "unexpected status, body: {}",
        response.body_text()
    );
    let body = response.json();
    assert_eq!(
        body["error"]["code"],
        json!(code),
        "unexpected error code, body: {body}"
    );
}

fn targets_dir(dir: &Path) -> std::path::PathBuf {
    dir.join("projects").join(PROJECT).join("targets")
}

fn curve_files(dir: &Path) -> Vec<String> {
    let targets = targets_dir(dir);
    let Ok(entries) = fs::read_dir(&targets) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "current_thread")]
async fn groups_are_derived_from_the_saved_profile_layout() {
    let (server, _dir) = spawn_with_layout(&[
        (0, "L"),
        (1, "R"),
        (2, "C"),
        (3, "Ls"),
        (4, "Rs"),
        (5, "LFE"),
        (6, "Tfl"),
        (7, "Tfr"),
    ])
    .await;
    let response = support::request(&server, "GET", GROUPS).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["schema"], json!("khaen-calibration-groups/v1"));
    assert_eq!(body["layout"], json!("5.1.2"));
    assert_eq!(body["source"], json!("audio_profile"));

    let groups = body["groups"].as_array().expect("groups array");
    let ids: Vec<&str> = groups
        .iter()
        .map(|group| group["id"].as_str().expect("group id"))
        .collect();
    assert_eq!(ids, ["all", "front", "surround", "height", "sub"]);
    let find = |id: &str| {
        groups
            .iter()
            .find(|group| group["id"] == json!(id))
            .unwrap_or_else(|| panic!("group {id} missing: {body}"))
            .clone()
    };
    assert_eq!(find("all")["channels"], json!([0, 1, 2, 3, 4, 5, 6, 7]));
    assert_eq!(find("all")["inherits"], Value::Null);
    assert_eq!(find("front")["roles"], json!(["L", "R", "C"]));
    assert_eq!(find("front")["channels"], json!([0, 1, 2]));
    assert_eq!(find("front")["inherits"], json!("all"));
    assert_eq!(find("surround")["roles"], json!(["Ls", "Rs"]));
    assert_eq!(find("surround")["channels"], json!([3, 4]));
    assert_eq!(find("height")["channels"], json!([6, 7]));
    assert_eq!(find("sub")["channels"], json!([5]));
    assert!(!ids.contains(&"custom"), "no Custom role in this layout");

    // 声明布局只用于核对：一致才 200。
    let matched = support::request(&server, "GET", &format!("{GROUPS}?layout=5.1.2")).await;
    assert_eq!(matched.status, 200, "{}", matched.body_text());
    let mismatch = support::request(&server, "GET", &format!("{GROUPS}?layout=7.1.4")).await;
    assert_error(&mismatch, 400, "invalid_request");
    let unknown = support::request(&server, "GET", &format!("{GROUPS}?bogus=1")).await;
    assert_error(&unknown, 400, "invalid_request");
}

#[tokio::test(flavor = "current_thread")]
async fn groups_report_unavailable_without_inventing_a_layout() {
    let (server, _dir) = spawn_with_layout(&[]).await;
    let response = support::request(&server, "GET", GROUPS).await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    assert_eq!(body["source"], json!("unavailable"));
    assert_eq!(body["layout"], Value::Null);
    assert_eq!(body["groups"], json!([]));
    assert!(
        body["reasons"]["groups"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "{body}"
    );

    // 没有布局就不收曲线（不硬猜 2.0）。
    let created = create(&server, &curve_body("front")).await;
    assert_error(&created, 400, "E_TARGET_CURVE_INVALID");
    assert_eq!(
        created.json()["error"]["details"]["reason"],
        json!("layout_unavailable")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn create_curve_writes_the_project_file_and_reads_back_identically() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let created = create(&server, &curve_body("front")).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let body = created.json();
    let id = body["id"].as_str().expect("id").to_string();

    assert_eq!(body["schema"], json!("khaen-calibration-target-curve/v1"));
    assert_eq!(body["sha256"], json!(id));
    assert_eq!(body["project"], json!(PROJECT));
    assert_eq!(body["layout"], json!("2.0"));
    assert_eq!(body["layout_current"], json!("2.0"));
    assert_eq!(body["layout_matches_current"], json!(true));
    assert_eq!(body["group"], json!("front"));
    assert_eq!(body["group_channels"], json!([0, 1]));
    assert_eq!(body["point_count"], json!(10));
    assert_eq!(body["interpolation"], json!("log_frequency_linear"));
    assert_eq!(body["edge_policy"], json!("hold"));
    assert_eq!(body["normalization"], json!("ref_1k"));
    assert_eq!(body["max_boost_db"], json!(6.0));
    assert_eq!(body["coverage"]["covers_20_20k"], json!(true));
    assert_eq!(body["coverage"]["min_hz"], json!(20.0));
    assert_eq!(body["coverage"]["max_hz"], json!(20000.0));
    assert_eq!(body["coverage"]["at_20hz"], json!(0.0));
    assert_eq!(body["coverage"]["at_20khz"], json!(0.0));
    assert_eq!(body["boost"]["computed_db"], json!(0.0));
    assert_eq!(body["boost"]["warning"], json!(false));
    assert_eq!(body["curtains"], json!({"lo_hz": 30.0, "hi_hz": 18000.0}));
    assert_eq!(body["family"], json!("magnitude_only"));
    assert_eq!(body["source"], json!("user"));
    assert_eq!(body["base_id"], Value::Null);
    assert_eq!(body["superseded_by"], Value::Null);

    // 落盘：id = 内容 sha256；points_sha256 = designer 的 canonical points sha256。
    let file_path = dir
        .path()
        .join("projects")
        .join(PROJECT)
        .join("targets")
        .join(format!("{id}.json"));
    let bytes = fs::read(&file_path).unwrap_or_else(|error| {
        panic!("read {}: {error}", file_path.display());
    });
    let file: TargetCurveFile = serde_json::from_slice(&bytes).expect("parse curve file");
    assert_eq!(file.schema, "khaen-calibration-target-curve/v1");
    assert_eq!(file.id, id);
    assert_eq!(file.sha256, id);
    let recomputed = TargetCurveFile::content_sha256(&file.content).expect("content sha");
    assert_eq!(recomputed, id, "the stored file must hash to its own id");
    let points: Vec<TargetPoint> = file
        .content
        .points
        .iter()
        .map(|point| TargetPoint::new(point.hz, point.db))
        .collect();
    assert_eq!(
        file.content.points_sha256,
        canonical_points_sha256(&points).expect("canonical points sha")
    );
    assert_eq!(body["points_sha256"], json!(file.content.points_sha256));

    // 回读：GET 详情与创建回执逐字段一致。
    let detail =
        support::request(&server, "GET", &format!("{CURVES}/{id}?project={PROJECT}")).await;
    assert_eq!(detail.status, 200, "{}", detail.body_text());
    let detail_body = detail.json();
    for key in [
        "id",
        "sha256",
        "layout",
        "group",
        "points",
        "point_count",
        "points_sha256",
        "coverage",
        "boost",
        "max_boost_db",
        "curtains",
        "created_at",
        "updated_at",
        "superseded_by",
    ] {
        assert_eq!(detail_body[key], body[key], "detail mismatch on {key}");
    }

    // 列表：默认不含被取代，能看到这条。
    let listed = list(&server, &format!("project={PROJECT}")).await;
    assert_eq!(listed.status, 200, "{}", listed.body_text());
    let listed_body = listed.json();
    assert_eq!(
        listed_body["schema"],
        json!("khaen-calibration-target-curves/v1")
    );
    assert_eq!(listed_body["total"], json!(1));
    assert_eq!(listed_body["curves"][0]["id"], json!(id));
    assert_eq!(
        listed_body["curves"][0]["points_sha256"],
        body["points_sha256"]
    );
    assert_eq!(curve_files(dir.path()), vec![format!("{id}.json")]);
}

#[tokio::test(flavor = "current_thread")]
async fn identical_content_is_idempotent() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let first = create(&server, &curve_body("front")).await;
    assert_eq!(first.status, 201, "{}", first.body_text());
    let id = first.json()["id"].as_str().expect("id").to_string();
    let second = create(&server, &curve_body("front")).await;
    assert_eq!(second.status, 200, "{}", second.body_text());
    assert_eq!(second.json()["id"], json!(id));
    assert_eq!(second.json()["created_at"], first.json()["created_at"]);
    assert_eq!(curve_files(dir.path()).len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_curves_are_rejected_with_the_stable_code_and_not_stored() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "group not in layout",
            json!({"project": PROJECT, "group": "surround", "points": full_band()}),
            "group_not_in_layout",
        ),
        (
            "single point",
            json!({"project": PROJECT, "group": "front", "points": [{"hz": 1000.0, "db": 0.0}]}),
            "E_TGT_POINTS",
        ),
        (
            "frequency order",
            json!({"project": PROJECT, "group": "front",
                   "points": [{"hz": 20.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}, {"hz": 100.0, "db": 0.0}]}),
            "E_TGT_FREQ_ORDER",
        ),
        (
            "bad interpolation",
            json!({"project": PROJECT, "group": "front", "points": full_band(), "interpolation": "linear_hz"}),
            "E_TGT_INTERP",
        ),
        (
            "boost over the default cap",
            json!({"project": PROJECT, "group": "front",
                   "points": [{"hz": 20.0, "db": 8.0}, {"hz": 1000.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}]}),
            "E_TGT_BOOST",
        ),
        (
            "six points (below the solve job's user-curve floor)",
            json!({"project": PROJECT, "group": "front",
                   "points": [{"hz": 20.0, "db": 0.0}, {"hz": 50.0, "db": 0.0}, {"hz": 200.0, "db": 0.0},
                              {"hz": 1000.0, "db": 0.0}, {"hz": 5000.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}]}),
            "E_TGT_POINTS",
        ),
        (
            "boost above the solver user-curve cap (the explicit cap cannot lift it)",
            json!({"project": PROJECT, "group": "front",
                   "points": [{"hz": 20.0, "db": 4.0}, {"hz": 50.0, "db": 0.0}, {"hz": 100.0, "db": 0.0},
                              {"hz": 200.0, "db": 0.0}, {"hz": 500.0, "db": 0.0}, {"hz": 1000.0, "db": 0.0},
                              {"hz": 2000.0, "db": 0.0}, {"hz": 5000.0, "db": 0.0}, {"hz": 10000.0, "db": 0.0},
                              {"hz": 20000.0, "db": 0.0}],
                   "max_boost_db": 9.0}),
            "E_TGT_BOOST",
        ),
        (
            "grid does not cover 20 Hz - 20 kHz",
            json!({"project": PROJECT, "group": "front",
                   "points": [{"hz": 100.0, "db": 0.0}, {"hz": 1000.0, "db": 0.0}, {"hz": 10000.0, "db": 0.0}]}),
            "coverage",
        ),
        (
            "curtains out of order",
            json!({"project": PROJECT, "group": "front", "points": full_band(),
                   "curtains": {"lo_hz": 18000.0, "hi_hz": 30.0}}),
            "curtains_order",
        ),
        (
            "boost cap above the hard limit",
            json!({"project": PROJECT, "group": "front", "points": full_band(), "max_boost_db": 19.0}),
            "E_TGT_BOOST",
        ),
    ];
    for (name, body, reason) in cases {
        let response = create(&server, &body).await;
        assert_eq!(response.status, 400, "{name}: {}", response.body_text());
        let json_body = response.json();
        assert_eq!(
            json_body["error"]["code"],
            json!("E_TARGET_CURVE_INVALID"),
            "{name}: {json_body}"
        );
        assert_eq!(
            json_body["error"]["details"]["reason"],
            json!(reason),
            "{name}: {json_body}"
        );
    }

    // 形状错误仍走全局惯例 invalid_request。
    let unknown = create(
        &server,
        &json!({"project": PROJECT, "group": "front", "points": full_band(), "surprise": 1}),
    )
    .await;
    assert_error(&unknown, 400, "invalid_request");
    let layout_mismatch = create(
        &server,
        &json!({"project": PROJECT, "layout": "5.1", "group": "front", "points": full_band()}),
    )
    .await;
    assert_error(&layout_mismatch, 400, "invalid_request");

    // 全部拒收、一条都没落盘（不静默修正、不写半截）。
    assert!(
        curve_files(dir.path()).is_empty(),
        "rejected curves must not be stored: {:?}",
        curve_files(dir.path())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn boost_cap_is_explicit_and_points_are_never_clamped() {
    let (server, _dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;

    // 显式把本端点的 max_boost_db 放到 9 dB，20 Hz 抬 3 dB（相对 1 kHz 的 boost = 3 dB）：
    // 仍在求解器用户曲线门的 +3 dB 硬帽内 -> 原样保存，点一个都不改。
    let mut points = full_band_points();
    points[0]["db"] = json!(3.0);
    let body = json!({
        "project": PROJECT,
        "group": "front",
        "points": points,
        "max_boost_db": 9.0
    });
    let created = create(&server, &body).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let echo = created.json();
    assert_eq!(echo["boost"]["computed_db"], json!(3.0));
    assert_eq!(echo["boost"]["warning"], json!(false));
    assert_eq!(echo["max_boost_db"], json!(9.0));
    assert_eq!(
        echo["points"][0]["db"],
        json!(3.0),
        "the requested points are stored verbatim - never clamped"
    );

    // 超过求解器硬帽（4 dB）：显式 cap 9 dB 也拒收 —— 第 3 步本来就会拒，第 2 步必须现在就拒。
    let mut boosted = full_band_points();
    boosted[0]["db"] = json!(4.0);
    let rejected = create(
        &server,
        &json!({"project": PROJECT, "group": "front", "points": boosted, "max_boost_db": 9.0}),
    )
    .await;
    assert_error(&rejected, 400, "E_TARGET_CURVE_INVALID");
    let rejected_body = rejected.json();
    assert_eq!(
        rejected_body["error"]["details"]["reason"],
        json!("E_TGT_BOOST"),
        "{rejected_body}"
    );
    assert!(
        rejected_body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("user-curve gate"),
        "the message must say the solver gate rejected it: {rejected_body}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn put_creates_a_new_version_and_keeps_the_chain_linear() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let created = create(&server, &curve_body("front")).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let old_id = created.json()["id"].as_str().expect("id").to_string();

    let mut updated = curve_body("front");
    updated["name"] = json!("前置-白天");
    let response = support::request_json(
        &server,
        "PUT",
        &format!("{CURVES}/{old_id}"),
        &updated.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body_text());
    let body = response.json();
    let new_id = body["id"].as_str().expect("id").to_string();
    assert_ne!(new_id, old_id, "PUT must mint a new content id");
    assert_eq!(body["superseded_from"], json!(old_id));
    assert_eq!(body["name"], json!("前置-白天"));
    assert_eq!(body["superseded_by"], Value::Null);

    // 旧条目写 superseded_by，但仍可回读（内容不变）。
    let old = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{old_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(old.status, 200, "{}", old.body_text());
    assert_eq!(old.json()["superseded_by"], json!(new_id));
    assert_eq!(old.json()["name"], json!("前置-夜间"));

    // 列表默认只给新版本；include_superseded=true 给两条。
    let listed = list(&server, &format!("project={PROJECT}")).await.json();
    assert_eq!(listed["total"], json!(1));
    assert_eq!(listed["curves"][0]["id"], json!(new_id));
    let all = list(
        &server,
        &format!("project={PROJECT}&include_superseded=true"),
    )
    .await
    .json();
    assert_eq!(all["total"], json!(2));

    // 已 superseded 的版本再 PUT -> 409（版本链保持线性）。
    let conflict = support::request_json(
        &server,
        "PUT",
        &format!("{CURVES}/{old_id}"),
        &updated.to_string(),
    )
    .await;
    assert_error(&conflict, 409, "E_TARGET_CURVE_IN_USE");
    assert_eq!(curve_files(dir.path()).len(), 2);
}

/// 缺陷 1 的 update 侧：PUT 也是"落盘"，必须过同一条求解器用户曲线门；
/// 拒收时旧版本原样保留（不被 supersede、不写半截）。
#[tokio::test(flavor = "current_thread")]
async fn put_also_applies_the_solver_gate_and_keeps_the_old_version() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let created = create(&server, &curve_body("front")).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let old_id = created.json()["id"].as_str().expect("id").to_string();

    let mut updated = curve_body("front");
    updated["name"] = json!("前置-六个点");
    updated["points"] = json!([
        {"hz": 20.0, "db": 0.0},
        {"hz": 50.0, "db": 0.0},
        {"hz": 200.0, "db": 0.0},
        {"hz": 1000.0, "db": 0.0},
        {"hz": 5000.0, "db": 0.0},
        {"hz": 20000.0, "db": 0.0}
    ]);
    let rejected = support::request_json(
        &server,
        "PUT",
        &format!("{CURVES}/{old_id}"),
        &updated.to_string(),
    )
    .await;
    assert_error(&rejected, 400, "E_TARGET_CURVE_INVALID");
    let rejected_body = rejected.json();
    assert_eq!(
        rejected_body["error"]["details"]["reason"],
        json!("E_TGT_POINTS"),
        "{rejected_body}"
    );

    // 旧版本没被改：没有被 supersede，列表仍是 1 条，磁盘上仍只有它。
    let old = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{old_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(old.status, 200, "{}", old.body_text());
    assert_eq!(old.json()["superseded_by"], Value::Null);
    let listed = list(&server, &format!("project={PROJECT}")).await.json();
    assert_eq!(listed["total"], json!(1), "{listed}");
    assert_eq!(curve_files(dir.path()), vec![format!("{old_id}.json")]);
}

#[tokio::test(flavor = "current_thread")]
async fn delete_removes_the_file_and_refuses_while_referenced() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let first = create(&server, &curve_body("front")).await;
    assert_eq!(first.status, 201, "{}", first.body_text());
    let first_id = first.json()["id"].as_str().expect("id").to_string();

    let mut second_body = curve_body("all");
    second_body["name"] = json!("全部-测试");
    second_body["base_id"] = json!(first_id);
    let second = create(&server, &second_body).await;
    assert_eq!(second.status, 201, "{}", second.body_text());
    let second_id = second.json()["id"].as_str().expect("id").to_string();
    assert_eq!(second.json()["base_id"], json!(first_id));

    // 被 base_id 引用 -> 409。
    let blocked = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{first_id}?project={PROJECT}"),
    )
    .await;
    assert_error(&blocked, 409, "E_TARGET_CURVE_IN_USE");
    let referenced_by = blocked.json()["error"]["details"]["referenced_by"]
        .as_array()
        .map(Vec::len);
    assert_eq!(referenced_by, Some(1), "{}", blocked.body_text());

    // 删掉引用者后可以删。
    let deleted_second = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{second_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(deleted_second.status, 204, "{}", deleted_second.body_text());
    let deleted_first = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{first_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(deleted_first.status, 204, "{}", deleted_first.body_text());
    assert!(curve_files(dir.path()).is_empty());

    // 删完再读 -> 404；非法 id -> 400。
    let gone = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{first_id}?project={PROJECT}"),
    )
    .await;
    assert_error(&gone, 404, "E_TARGET_CURVE_NOT_FOUND");
    let missing = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{}?project={PROJECT}", "a".repeat(64)),
    )
    .await;
    assert_error(&missing, 404, "E_TARGET_CURVE_NOT_FOUND");
    let malformed = support::request(
        &server,
        "GET",
        &format!("{CURVES}/notahex?project={PROJECT}"),
    )
    .await;
    assert_error(&malformed, 400, "invalid_request");
}

/// T442：删除版本链末端的当前版本时，直接前驱（superseded_by 指向它的旧版本）被提升回当前；
/// base_id 依赖仍挡删除，且 details.referenced_by 只列真正的阻碍者（不把旧版本的前向指针算进去）。
#[tokio::test(flavor = "current_thread")]
async fn delete_current_version_promotes_its_predecessor() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let first = create(&server, &curve_body("front")).await;
    assert_eq!(first.status, 201, "{}", first.body_text());
    let old_id = first.json()["id"].as_str().expect("id").to_string();

    let mut updated = curve_body("front");
    updated["name"] = json!("前置-白天");
    let put = support::request_json(
        &server,
        "PUT",
        &format!("{CURVES}/{old_id}"),
        &updated.to_string(),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.body_text());
    let new_id = put.json()["id"].as_str().expect("id").to_string();
    assert_ne!(new_id, old_id);

    // 另一条曲线把当前版本当 base_id：真实依赖，必须挡住删除；旧版本的前向指针不应混进 referenced_by。
    let mut derived = curve_body("all");
    derived["name"] = json!("全部-基于新版");
    derived["base_id"] = json!(new_id);
    let derived_resp = create(&server, &derived).await;
    assert_eq!(derived_resp.status, 201, "{}", derived_resp.body_text());
    let derived_id = derived_resp.json()["id"].as_str().expect("id").to_string();

    let blocked = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{new_id}?project={PROJECT}"),
    )
    .await;
    assert_error(&blocked, 409, "E_TARGET_CURVE_IN_USE");
    assert_eq!(
        blocked.json()["error"]["details"]["referenced_by"],
        json!([derived_id]),
        "only the base_id dependent blocks the delete; the old version's superseded_by pointer must not"
    );
    // 被挡后原样保留：两条链记录都没有被改。
    let old_blocked = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{old_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(old_blocked.json()["superseded_by"], json!(new_id));
    assert_eq!(curve_files(dir.path()).len(), 3);

    // 先删依赖者，再删当前版本：204，旧版本被提升回当前。
    let deleted_derived = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{derived_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(
        deleted_derived.status,
        204,
        "{}",
        deleted_derived.body_text()
    );
    let deleted_new = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{new_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(deleted_new.status, 204, "{}", deleted_new.body_text());

    let old_after = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{old_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(old_after.status, 200, "{}", old_after.body_text());
    let old_body = old_after.json();
    assert_eq!(old_body["name"], json!("前置-夜间"));
    assert_eq!(
        old_body["superseded_by"],
        Value::Null,
        "deleting the tip must promote its predecessor back to current"
    );
    let gone = support::request(
        &server,
        "GET",
        &format!("{CURVES}/{new_id}?project={PROJECT}"),
    )
    .await;
    assert_error(&gone, 404, "E_TARGET_CURVE_NOT_FOUND");
    let listed = list(&server, &format!("project={PROJECT}")).await.json();
    assert_eq!(listed["total"], json!(1), "{listed}");
    assert_eq!(listed["curves"][0]["id"], json!(old_id));
    let listed_all = list(
        &server,
        &format!("project={PROJECT}&include_superseded=true"),
    )
    .await
    .json();
    assert_eq!(listed_all["total"], json!(1), "{listed_all}");
    assert_eq!(
        curve_files(dir.path()),
        vec![format!("{old_id}.json")],
        "only the promoted predecessor's file remains on disk"
    );

    // 被提升回来的旧版本也是普通当前版本，可以再删掉，列表归零。
    let deleted_old = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{old_id}?project={PROJECT}"),
    )
    .await;
    assert_eq!(deleted_old.status, 204, "{}", deleted_old.body_text());
    let empty = list(&server, &format!("project={PROJECT}")).await.json();
    assert_eq!(empty["total"], json!(0), "{empty}");
    assert!(curve_files(dir.path()).is_empty());
}

/// T442：删除一个自身已被取代、且仍有旧版本指向它的历史版本仍必须 409；先把前驱删掉后可按链顺序清理。
#[tokio::test(flavor = "current_thread")]
async fn delete_a_superseded_middle_version_is_refused_while_a_predecessor_points_to_it() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let first = create(&server, &curve_body("front")).await;
    assert_eq!(first.status, 201, "{}", first.body_text());
    let v1 = first.json()["id"].as_str().expect("id").to_string();

    let mut night = curve_body("front");
    night["name"] = json!("前置-白天");
    let put_v2 = support::request_json(
        &server,
        "PUT",
        &format!("{CURVES}/{v1}"),
        &night.to_string(),
    )
    .await;
    assert_eq!(put_v2.status, 200, "{}", put_v2.body_text());
    let v2 = put_v2.json()["id"].as_str().expect("id").to_string();

    let mut dusk = curve_body("front");
    dusk["name"] = json!("前置-傍晚");
    let put_v3 =
        support::request_json(&server, "PUT", &format!("{CURVES}/{v2}"), &dusk.to_string()).await;
    assert_eq!(put_v3.status, 200, "{}", put_v3.body_text());
    let v3 = put_v3.json()["id"].as_str().expect("id").to_string();
    assert_eq!(curve_files(dir.path()).len(), 3);

    // v2 自身被 v3 取代，且 v1.superseded_by=v2：删 v2 会留下悬空前向指针 -> 409，referenced_by 只有 v1。
    let blocked = support::request(
        &server,
        "DELETE",
        &format!("{CURVES}/{v2}?project={PROJECT}"),
    )
    .await;
    assert_error(&blocked, 409, "E_TARGET_CURVE_IN_USE");
    assert_eq!(
        blocked.json()["error"]["details"]["referenced_by"],
        json!([v1])
    );
    assert_eq!(curve_files(dir.path()).len(), 3);

    // 先删最老的 v1（没有前驱指向它）-> 204；再删 v2（前驱已消失）-> 204；最后 v3 -> 204。
    for id in [&v1, &v2, &v3] {
        let deleted = support::request(
            &server,
            "DELETE",
            &format!("{CURVES}/{id}?project={PROJECT}"),
        )
        .await;
        assert_eq!(deleted.status, 204, "{}", deleted.body_text());
    }
    assert!(curve_files(dir.path()).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_tampered_curve_file_is_reported_as_untrusted() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let created = create(&server, &curve_body("front")).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let id = created.json()["id"].as_str().expect("id").to_string();
    let path = dir
        .path()
        .join("projects")
        .join(PROJECT)
        .join("targets")
        .join(format!("{id}.json"));

    // 改内容、留 id/sha256：读回必须拒收（不静默修复）。
    let mut value: Value =
        serde_json::from_slice(&fs::read(&path).expect("read curve file")).expect("curve json");
    value["content"]["points"][0]["db"] = json!(6.0);
    fs::write(&path, serde_json::to_vec(&value).expect("bytes")).expect("tamper curve file");

    let detail =
        support::request(&server, "GET", &format!("{CURVES}/{id}?project={PROJECT}")).await;
    assert_error(&detail, 500, "E_TARGET_CURVE_STORE");

    // 列表不把不可信文件当真：跳过并给 reason。
    let listed = list(&server, &format!("project={PROJECT}")).await;
    assert_eq!(listed.status, 200, "{}", listed.body_text());
    let body = listed.json();
    assert_eq!(body["total"], json!(0));
    let reasons = body["reasons"].as_object().expect("reasons object");
    assert!(
        reasons.keys().any(|key| key.starts_with("curves.")),
        "{body}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn write_endpoints_require_a_session_and_csrf() {
    let (server, _dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let body = curve_body("front").to_string();
    let anonymous = support::request_with(&server, "POST", CURVES, &[], Some(&body)).await;
    assert_eq!(anonymous.status, 401, "{}", anonymous.body_text());

    let session = server.session().expect("session").clone();
    let cookie_only = vec![(
        "Cookie".to_string(),
        format!("{SESSION_COOKIE}={}", session.token),
    )];
    let forbidden = support::request_with(&server, "POST", CURVES, &cookie_only, Some(&body)).await;
    assert_eq!(forbidden.status, 403, "{}", forbidden.body_text());
    assert_eq!(forbidden.json()["error"]["code"], json!("forbidden"));
}

// ---------------------------------------------------------------------------
// T27 / serde_json float_roundtrip：曲线点用**算出来的浮点**时必须逐位回读
// ---------------------------------------------------------------------------
//
// 背景：曲线的 id = content 规范序列化后的 sha256，read_curve_file() 每次读回都重算一遍
// 并核对 id/sha256。所以"读回来少 1 ulp"就等于"保存成功但读不回来"（E_TARGET_CURVE_STORE）。
//
// serde_json 不带 float_roundtrip 时走 de.rs 的快速解析：
//     f = significand as f64;  f /= POW10[|exponent|]
// 这是两次舍入（17 位有效数字的尾数先舍入成 f64，再除以 10^k），某些十进制表示会差 1 ulp；
// float_roundtrip 换成正确定舍入的 lexical 解析后不再有这个问题（crates/daemon/Cargo.toml）。
// 上面所有用例都只用 0.0/8.0 这类短字面量，解析永远精确，所以把这条坑完全掩盖了。

/// 两个同号的有限 f64 之间差多少个 ulp。
fn ulp_distance(left: f64, right: f64) -> u64 {
    assert!(left.is_finite() && right.is_finite(), "{left} / {right}");
    assert_eq!(
        left.is_sign_negative(),
        right.is_sign_negative(),
        "ulp distance is only meaningful within one sign"
    );
    left.to_bits().abs_diff(right.to_bits())
}

/// 按 serde_json de.rs::parse_decimal 的规则把规范 JSON 数字字面量拆成
/// (符号, significand, exponent)（本测试的值都很小，不需要处理溢出与指数记号）。
fn split_decimal_literal(literal: &str) -> (bool, u64, i32) {
    let (negative, digits) = match literal.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, literal),
    };
    assert!(
        !digits.contains('e') && !digits.contains('E'),
        "this helper only covers plain decimal literals, got {literal}"
    );
    let mut significand: u64 = 0;
    let mut exponent: i32 = 0;
    let mut after_point = false;
    for byte in digits.bytes() {
        match byte {
            b'.' => {
                assert!(!after_point, "two decimal points in {literal}");
                after_point = true;
            }
            b'0'..=b'9' => {
                significand = significand
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(u64::from(byte - b'0')))
                    .expect("the literal must fit in u64 like serde_json fast path");
                if after_point {
                    exponent -= 1;
                }
            }
            other => panic!("unexpected byte {other:?} in {literal}"),
        }
    }
    (negative, significand, exponent)
}

/// **没有** float_roundtrip 的 serde_json 会这样把字面量变成 f64（de.rs::f64_from_parts）：
/// f = significand as f64; f /= POW10[|exponent|]。10^k 在 k <= 22 时可精确表示，
/// 所以累乘得到的就是 POW10 表里那个常量；用它复述旧语义，不必改 Cargo 特性造红。
fn legacy_parse_float(literal: &str) -> f64 {
    let (negative, significand, exponent) = split_decimal_literal(literal);
    assert!(
        (-22..=0).contains(&exponent),
        "this helper only covers the fraction range this test uses, got exponent {exponent}"
    );
    let mut pow = 1.0_f64;
    for _ in 0..(-exponent) {
        pow *= 10.0;
    }
    let value = significand as f64 / pow;
    if negative {
        -value
    } else {
        value
    }
}

/// 一条"点值全是算出来的浮点"的前置组曲线（回归测试与反证共用同一份夹具）。
struct ComputedCurve {
    /// POST /target-curves 的请求体。
    body: Value,
    /// 20 Hz 处的增益：-((12 * 0.1) + 0.2) = -1.4000000000000001。
    db_20: f64,
    /// 第二个频点：100.0 * 1.1 = 110.00000000000001。
    hz_110: f64,
    /// 20 kHz 处的增益：-((91 * 0.1) + 0.2) = -9.299999999999999。
    db_20k: f64,
}

/// 三个值都是 IEEE-754 运算算出来的、最短十进制表示有 17 位有效数字的 f64：
/// 这正好是"不带 float_roundtrip 的解析会差 1 ulp"的那一类（见 legacy_parse_float 的断言）。
fn computed_curve() -> ComputedCurve {
    let hz_110 = 100.0_f64 * 1.1;
    let db_20 = -((12.0_f64 * 0.1) + 0.2);
    let db_20k = -((91.0_f64 * 0.1) + 0.2);
    let body = json!({
        "project": PROJECT,
        "group": "front",
        "points": [
            {"hz": 20.0, "db": db_20},
            {"hz": hz_110, "db": 0.0},
            {"hz": 200.0, "db": 0.0},
            {"hz": 500.0, "db": 0.0},
            {"hz": 1000.0, "db": 0.0},
            {"hz": 2000.0, "db": 0.0},
            {"hz": 5000.0, "db": 0.0},
            {"hz": 10000.0, "db": 0.0},
            {"hz": 20000.0, "db": db_20k},
        ],
        "name": "计算值-夜间",
        "note": "点值是算出来的浮点，不是短字面量",
        "curtains": {"lo_hz": 20.0, "hi_hz": 20000.0},
    });
    ComputedCurve {
        body,
        db_20,
        hz_110,
        db_20k,
    }
}

/// 回归：曲线点用**算出来的浮点**时，落盘 -> 真实读回 -> 重算内容 sha256 必须与写入时逐位一致。
///
/// 这条测试是 T27 的验收点：只要解析比写入少 1 ulp，content_sha256 就会变成另一个 sha，
/// read_curve_file() 判 id 不符 -> GET 500 E_TARGET_CURVE_STORE（"保存成功但读不回来"）。
/// 它同时覆盖回执点、文件内点、以及 designer 报告值（覆盖端点）这三处参与 sha 的 f64。
#[tokio::test(flavor = "current_thread")]
async fn computed_float_points_survive_the_store_sha256_round_trip() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let curve = computed_curve();
    for (value, literal) in [
        (curve.hz_110, "110.00000000000001"),
        (curve.db_20, "-1.4000000000000001"),
        (curve.db_20k, "-9.299999999999999"),
    ] {
        assert_eq!(
            serde_json::to_string(&value).expect("float repr"),
            literal,
            "the fixture must keep computing 17 significant digits"
        );
    }

    let created = create(&server, &curve.body).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let echo = created.json();
    let id = echo["id"].as_str().expect("id").to_string();
    assert_eq!(echo["sha256"], json!(id));

    // 回执里的点必须逐位精确（响应体本身也要经过一次 JSON 浮点解析）。
    let echoed = echo["points"].as_array().expect("points array");
    let expected_points = [
        (20.0_f64, curve.db_20),
        (curve.hz_110, 0.0),
        (200.0, 0.0),
        (500.0, 0.0),
        (1000.0, 0.0),
        (2000.0, 0.0),
        (5000.0, 0.0),
        (10000.0, 0.0),
        (20000.0, curve.db_20k),
    ];
    assert_eq!(echoed.len(), expected_points.len());
    for (index, (hz, db)) in expected_points.into_iter().enumerate() {
        assert_eq!(
            echoed[index]["hz"].as_f64().expect("hz").to_bits(),
            hz.to_bits(),
            "echo points[{index}].hz must round-trip bit for bit"
        );
        assert_eq!(
            echoed[index]["db"].as_f64().expect("db").to_bits(),
            db.to_bits(),
            "echo points[{index}].db must round-trip bit for bit"
        );
    }

    // 落盘：文件里存的就是那三个 17 位字面量。
    let path = targets_dir(dir.path()).join(format!("{id}.json"));
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("read {}: {error}", path.display());
    });
    for literal in [
        "110.00000000000001",
        "-1.4000000000000001",
        "-9.299999999999999",
    ] {
        assert!(text.contains(literal), "the file must store {literal}");
    }
    assert_eq!(curve_files(dir.path()), vec![format!("{id}.json")]);

    // 真实读回路径：daemon 的 read_curve_file 重算内容 sha256 并核对 id/sha256。
    let file = khaen_daemon::calibration::targets::read_curve_file(&path)
        .unwrap_or_else(|error| panic!("read_curve_file({}): {error:?}", path.display()));
    assert_eq!(file.id, id);
    assert_eq!(file.sha256, id);
    assert_eq!(
        TargetCurveFile::content_sha256(&file.content).expect("content sha"),
        id,
        "the sha256 recomputed from the stored content must equal the id it was stored under"
    );

    // 逐位一致：点、以及 designer 报告里跟着参与 sha 的覆盖端点。
    assert_eq!(file.content.points[0].db.to_bits(), curve.db_20.to_bits());
    assert_eq!(file.content.points[1].hz.to_bits(), curve.hz_110.to_bits());
    assert_eq!(file.content.points[8].db.to_bits(), curve.db_20k.to_bits());
    assert_eq!(
        file.content.coverage.at_20hz.expect("at_20hz").to_bits(),
        curve.db_20.to_bits()
    );
    assert_eq!(
        file.content.coverage.at_20khz.expect("at_20khz").to_bits(),
        curve.db_20k.to_bits()
    );
    let reparsed_points: Vec<TargetPoint> = file
        .content
        .points
        .iter()
        .map(|point| TargetPoint::new(point.hz, point.db))
        .collect();
    assert_eq!(
        file.content.points_sha256,
        canonical_points_sha256(&reparsed_points).expect("canonical points sha"),
        "designer canonical points sha256 must survive the round trip too"
    );

    // GET 详情：正常读出来，且与创建回执一致。
    let detail =
        support::request(&server, "GET", &format!("{CURVES}/{id}?project={PROJECT}")).await;
    assert_eq!(detail.status, 200, "{}", detail.body_text());
    let detail_body = detail.json();
    assert_eq!(detail_body["id"], json!(id));
    assert_eq!(detail_body["sha256"], json!(id));
    assert_eq!(detail_body["points"], curve.body["points"]);
    assert_eq!(
        detail_body["coverage"]["at_20hz"]
            .as_f64()
            .expect("at_20hz")
            .to_bits(),
        curve.db_20.to_bits()
    );
    assert_eq!(
        detail_body["coverage"]["at_20khz"]
            .as_f64()
            .expect("at_20khz")
            .to_bits(),
        curve.db_20k.to_bits()
    );

    let listed = list(&server, &format!("project={PROJECT}")).await;
    assert_eq!(listed.status, 200, "{}", listed.body_text());
    let listed_body = listed.json();
    assert_eq!(listed_body["total"], json!(1));
    assert_eq!(listed_body["curves"][0]["id"], json!(id));
}

/// 反证：**不带** float_roundtrip 的解析会把同一条曲线读成差 1 ulp 的值，
/// 而 1 ulp 就足以让内容 sha256 变掉 -> 真实读回路径判不可信（E_TARGET_CURVE_STORE）。
///
/// 不改 Cargo 特性造红（那要动构建配置、且会让整条链一起变），而是：
/// 1. 用 de.rs 里"没有 float_roundtrip"的那条算法（legacy_parse_float）重解析文件里的字面量，
///    断言它确实落在相邻的另一个 f64 上（差 1 ulp，不是"另一种写法"）；
/// 2. 把这份"旧解析器的读数"写回真实曲线文件、id/sha256 原样保留，
///    断言 daemon 的真实读回路径拒收、API 报 500 E_TARGET_CURVE_STORE。
#[tokio::test(flavor = "current_thread")]
async fn the_pre_fix_float_parser_would_have_rejected_the_same_curve() {
    let (server, dir) = spawn_with_layout(&[(0, "L"), (1, "R")]).await;
    let curve = computed_curve();
    let created = create(&server, &curve.body).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let id = created.json()["id"].as_str().expect("id").to_string();
    let path = targets_dir(dir.path()).join(format!("{id}.json"));

    // 1) 旧解析器读同一个字面量，得到的是相邻的另一个 f64（差 1 ulp）。
    let stored_literal = serde_json::to_string(&curve.db_20).expect("float repr");
    assert_eq!(stored_literal, "-1.4000000000000001");
    assert!(fs::read_to_string(&path)
        .expect("curve text")
        .contains(&stored_literal));
    let legacy = legacy_parse_float(&stored_literal);
    assert_ne!(
        legacy.to_bits(),
        curve.db_20.to_bits(),
        "the pre-fix parser must land on a different double"
    );
    assert_eq!(ulp_distance(legacy, curve.db_20), 1);
    assert_eq!(serde_json::to_string(&legacy).expect("float repr"), "-1.4");

    // 2) 1 ulp 的偏差就足以让内容 sha256 变掉。
    let mut file: TargetCurveFile =
        serde_json::from_slice(&fs::read(&path).expect("read curve file"))
            .expect("parse curve file");
    assert_eq!(file.content.points[0].db.to_bits(), curve.db_20.to_bits());
    let exact_sha = TargetCurveFile::content_sha256(&file.content).expect("content sha");
    assert_eq!(
        exact_sha, id,
        "sanity: the untouched content still hashes to its id"
    );
    file.content.points[0].db = legacy;
    let legacy_sha = TargetCurveFile::content_sha256(&file.content).expect("content sha");
    assert_ne!(
        legacy_sha, exact_sha,
        "a 1 ulp difference is enough to change the content sha256"
    );
    fs::write(&path, serde_json::to_vec_pretty(&file).expect("bytes"))
        .expect("write the pre-fix reading back into the curve file");

    match khaen_daemon::calibration::targets::read_curve_file(&path) {
        Err(khaen_daemon::calibration::targets::CurveReadError::Corrupt(reason)) => {
            assert!(
                reason.contains("content hashes to"),
                "unexpected reason: {reason}"
            );
            assert!(reason.contains(&id), "unexpected reason: {reason}");
        }
        other => panic!("a 1 ulp drift must be reported as untrustworthy, got {other:?}"),
    }

    // 3) 现场就是"保存成功但读不回来"：GET 500 E_TARGET_CURVE_STORE。
    let detail =
        support::request(&server, "GET", &format!("{CURVES}/{id}?project={PROJECT}")).await;
    assert_error(&detail, 500, "E_TARGET_CURVE_STORE");
}
