use khaen_mimo_room_lab::{hybrid, scene::furnished_scene, FS_HZ};

#[test]
fn broadband_fixture_has_independent_pressure_and_path_checks() {
    let checks = hybrid::physical_checks().unwrap();
    for name in [
        "free_pressure",
        "image_paths",
        "occlusion",
        "off_axis",
        "angle_absorption",
        "transparent_join",
    ] {
        let check = checks.iter().find(|c| c.name == name).unwrap();
        assert_eq!(check.status, "pass", "{name}: {}", check.detail);
    }
}

#[test]
fn hybrid_returns_measurement_rows_and_keeps_paths_private() {
    let mut room = furnished_scene(42);
    room.cabinets.truncate(1);
    room.mics.truncate(2);
    let (input, diagnostics) = hybrid::render(&room, 0.08).unwrap();
    input.validate().unwrap();
    assert_eq!(input.irs.len(), 2);
    assert_eq!(input.irs[1][0].len(), (FS_HZ * 0.08) as usize);
    assert_eq!(diagnostics.traces.len(), 2);
    assert!(diagnostics.band_hz[0] > 150.);
    assert!(diagnostics.band_hz[1] <= 343.0 / (10. * room.dx_m) + 1e-9);
    for t in diagnostics.traces {
        assert!(t.paths > 0 && t.high_rms_db.is_finite() && t.low_rms_db.is_finite());
        assert!(t.join_ratio_db.is_finite() && t.join_phase_rad.is_finite());
    }
    assert!(!serde_json::to_string(&input).unwrap().contains("paths"));
    room.cabinets[0].face = None;
    assert!(hybrid::render(&room, 0.08).is_err());
}
