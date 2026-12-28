use khaen_mimo_room_lab::{
    fdtd::{simulate_ir, simulate_mics, FdtdConfig, SourceDrive},
    scene::{furnished_scene, render_solve_input, voxelize, Face},
};

#[test]
fn seeded_geometry_has_clear_pistons_and_disjoint_probes() {
    use khaen_mimo_room_lab::fdtd::cell_of;
    for seed in 1..=256 {
        let scene = furnished_scene(seed);
        let (grid, _) = voxelize(&scene).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let mut cells = std::collections::HashSet::new();
        for mic in &scene.mics {
            let (x, y, z) = mic.xyz_m;
            let c = cell_of(x, y, z, grid.dx_m, grid.nx, grid.ny, grid.nz);
            assert!(
                grid.is_air(c.0, c.1, c.2) && cells.insert(c),
                "seed {seed} {} {c:?}",
                mic.id
            );
        }
    }
}

#[test]
fn six_directions_touch_their_own_baffle_and_do_not_move_other_sources() {
    let mut scene = furnished_scene(6);
    let mut seen = std::collections::HashSet::new();
    let second = voxelize(&scene).unwrap().1[1].source_cells.clone();
    for face in [
        Face::Right,
        Face::Left,
        Face::Front,
        Face::Back,
        Face::Up,
        Face::Down,
    ] {
        scene.cabinets[0].face = Some(face);
        let (grid, spk) = voxelize(&scene).unwrap();
        let cells = &spk[0].source_cells;
        assert!(cells.len() > 1 && seen.insert(cells.clone()));
        assert_eq!(spk[1].source_cells, second);
        for &(x, y, z) in cells {
            assert!(grid.is_air(x, y, z));
            let (i, j, k) = match face {
                Face::Right => (x - 1, y, z),
                Face::Left => (x + 1, y, z),
                Face::Front => (x, y - 1, z),
                Face::Back => (x, y + 1, z),
                Face::Up => (x, y, z - 1),
                Face::Down => (x, y, z + 1),
            };
            assert!(!grid.is_air(i, j, k));
        }
    }
    scene.cabinets[0].origin_m.2 = 0.0;
    assert!(voxelize(&scene).is_err());
}

#[test]
fn simultaneous_probes_match_separate_runs() {
    use khaen_mimo_room_lab::fdtd::rigid_shoebox_scene;
    let mut grid =
        rigid_shoebox_scene(0.84, 0.56, 0.49, 0.07, (0.2, 0.2, 0.2), (0.3, 0.3, 0.3)).unwrap();
    let probes = [(5, 3, 3), (6, 4, 3)];
    let cfg = FdtdConfig {
        duration_s: 0.025,
        ..Default::default()
    };
    let batch = simulate_mics(&grid, &cfg, SourceDrive::Point, &probes).unwrap();
    for (cell, rec) in probes.into_iter().zip(batch) {
        grid.mic_cell = cell;
        assert_eq!(rec, simulate_ir(&grid, &cfg, SourceDrive::Point).unwrap());
    }
}

#[test]
fn occupied_volume_and_boundary_are_both_active() {
    let scene = furnished_scene(6);
    let (grid, speakers) = voxelize(&scene).unwrap();
    let mut empty = scene.clone();
    empty.objects.clear();
    let bare = voxelize(&empty).unwrap().0;
    assert!(grid.solid.iter().zip(bare.solid).any(|(&a, b)| a && !b));
    let mut sound = speakers[0].clone();
    sound.mic_cell = (12, 12, 12);
    let cfg = FdtdConfig {
        dx_m: scene.dx_m,
        absorption: scene.absorption,
        duration_s: 0.04,
        ..Default::default()
    };
    let damped = simulate_ir(&sound, &cfg, SourceDrive::Piston).unwrap();
    sound.surfaces.clear();
    let rigid = simulate_ir(&sound, &cfg, SourceDrive::Piston).unwrap();
    assert!(damped.iter().zip(rigid).any(|(a, b)| (a - b).abs() > 1e-8));
}

#[test]
fn bad_material_or_overlapping_furniture_fails_before_propagation() {
    let mut scene = furnished_scene(11);
    let object = scene.objects[0].clone();
    scene.objects.push(object);
    assert!(voxelize(&scene).is_err());
    scene.objects.pop();
    scene.objects[0].faces[1].alpha_high = 1.01;
    assert!(voxelize(&scene).is_err());
}

#[test]
fn furnished_measurements_do_not_expose_geometry() {
    let input = render_solve_input(&furnished_scene(37), 0.025).unwrap();
    input.validate().unwrap();
    let json = serde_json::to_string(&input).unwrap();
    for field in ["objects", "faces", "alpha_high", "origin_m", "piston"] {
        assert!(!json.contains(field));
    }
}
