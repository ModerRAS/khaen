//! `khaen-aes67-input/v1` 的 `mode` / `latency_ms` 字段：解析、映射、拒绝。

use khaen_host::aes67_settings::InputSettings;

fn json(extra: &str) -> String {
    let mut text = String::from(
        r#"{"schema":"khaen-aes67-input/v1","streams":[{"group":"239.69.16.150","port":5004,"payload_type":96,"channels":8,"map":[0,1,2,3,4,5,6,7]"#,
    );
    text.push_str(extra);
    text.push_str("}]}");
    text
}
fn build(text: &str) -> Result<Vec<khaen_host::aes67_input::Aes67InputConfig>, String> {
    InputSettings::from_json(text)
        .map_err(|error| error.to_string())
        .and_then(|inputs| {
            inputs
                .build_runtime(48_000, 128, 16, 192)
                .map_err(|error| error.to_string())
        })
        .map(|runtime| {
            let mut all = vec![runtime.primary];
            all.extend(runtime.additional);
            all
        })
}

#[test]
fn absent_fields_mean_fixed_with_default_latency() {
    let configs = build(&json("")).expect("parse");
    assert!(!configs[0].adaptive, "缺省必须是 fixed");
    assert_eq!(
        configs[0].jitter_target_frames, 192,
        "缺省仍是 4 ms = 192 帧"
    );
}

#[test]
fn adaptive_mode_sets_the_flag() {
    let configs = build(&json(",\"mode\":\"adaptive\"")).expect("parse");
    assert!(configs[0].adaptive);
}

#[test]
fn latency_ms_maps_to_frames() {
    let configs = build(&json(",\"latency_ms\":8.0")).expect("parse");
    assert_eq!(configs[0].jitter_target_frames, 384, "8 ms @48k = 384 帧");
}

#[test]
fn latency_ms_out_of_range_is_rejected_with_reason() {
    for bad in ["0.5", "60.0"] {
        let text = json(&format!(",\"latency_ms\":{bad}"));
        let error = build(&text).expect_err("越界必须拒绝");
        assert!(
            error.contains("latency_ms") && error.contains("1") && error.contains("50"),
            "错误信息必须点名字段与范围，实际: {error}"
        );
    }
}

#[test]
fn unknown_mode_is_rejected_instead_of_silently_fixed() {
    let error = build(&json(",\"mode\":\"bogus\"")).expect_err("未知 mode 必须拒绝");
    assert!(
        error.contains("mode") && error.contains("bogus"),
        "错误信息必须点名非法值，实际: {error}"
    );
}
