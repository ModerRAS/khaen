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
//! - 版本链：PUT = 新 id + 旧条目 superseded_by；列表默认隐藏旧版本；已 superseded 再 PUT 409。
//! - 删除：被 base_id 引用的曲线 409 E_TARGET_CURVE_IN_USE，解除后可 204 删除；404/400 语义。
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

fn full_band() -> Value {
    json!([
        {"hz": 20.0, "db": 0.0},
        {"hz": 100.0, "db": 0.0},
        {"hz": 1000.0, "db": 0.0},
        {"hz": 10000.0, "db": 0.0},
        {"hz": 20000.0, "db": 0.0}
    ])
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
    assert_eq!(body["point_count"], json!(5));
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
    let body = json!({
        "project": PROJECT,
        "group": "front",
        "points": [{"hz": 20.0, "db": 8.0}, {"hz": 1000.0, "db": 0.0}, {"hz": 20000.0, "db": 0.0}],
        "max_boost_db": 9.0
    });
    let created = create(&server, &body).await;
    assert_eq!(created.status, 201, "{}", created.body_text());
    let echo = created.json();
    assert_eq!(echo["boost"]["computed_db"], json!(8.0));
    assert_eq!(echo["boost"]["warning"], json!(true));
    assert_eq!(echo["max_boost_db"], json!(9.0));
    assert_eq!(
        echo["points"][0]["db"],
        json!(8.0),
        "the requested points are stored verbatim - never clamped"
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
