//! 第 1 轮闭环：先自检，再只把 IR 交给算法，现实效果固定 NOT_RUN。

use std::fs;
use std::path::Path;

use anyhow::{bail, Result};
use serde::Serialize;

use crate::adapt::{
    blend_with_identity, identity_lf, replay_lf, solve_from_measurements, TRIAL_V1_IDENTITY_BLEND,
};
use khaen_room_sim::ism::arrivals;
use khaen_room_sim::rir::{render, ArrivalPlacement};
use khaen_room_sim::room::{Position, RoomModel, SurfaceReflections};

use crate::fdtd::{
    cell_center, ir_digest, measure_mode_hz, rigid_shoebox_scene, simulate_ir, xcorr_lag,
    FdtdConfig, SourceDrive,
};
use crate::scene::{random_scene, render_solve_input};
use crate::score::{apply_gain, common_gain, edc50_db, first_arrival_sample, improvement_g};
use crate::solve_input::PositionRole;
use crate::{C_M_S, FS_HZ};

#[derive(Clone, Debug, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub status: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Round1Report {
    pub simulator_self_check: String,
    pub algorithm: String,
    pub real_room_effect: String,
    pub full_band: String,
    pub failure_class: Option<String>,
    pub checks: Vec<CheckItem>,
    pub check_median_g_db: Option<f64>,
    pub check_worst_g_db: Option<f64>,
    pub seed: u64,
    pub score_notes: Vec<String>,
}

pub fn run_self_check() -> Result<Vec<CheckItem>> {
    let mut checks = Vec::new();
    let dx = 0.07;
    let lx = 1.68;
    let scene = rigid_shoebox_scene(lx, 1.26, 0.98, dx, (0.21, 0.21, 0.21), (1.40, 0.98, 0.70))?;
    let cfg = FdtdConfig {
        dx_m: dx,
        fs_hz: FS_HZ,
        duration_s: 0.28,
        absorption: 0.0,
        source_hz: 90.0,
    };
    let ir = simulate_ir(&scene, &cfg, SourceDrive::Point)?;
    let ir2 = simulate_ir(&scene, &cfg, SourceDrive::Point)?;
    let digest_ok = ir_digest(&ir) == ir_digest(&ir2);
    checks.push(item(
        "rerun_digest",
        digest_ok,
        format!("digest={}", ir_digest(&ir)),
    ));

    let measured = measure_mode_hz(&ir, FS_HZ, 70.0, 140.0)?;
    let expected = C_M_S / (2.0 * lx);
    let rel = (measured - expected).abs() / expected;
    checks.push(item(
        "rigid_main_mode",
        rel <= 0.03,
        format!("measured={measured:.3} expected={expected:.3} rel={rel:.4}"),
    ));

    let fine_scene = rigid_shoebox_scene(
        lx,
        1.26,
        0.98,
        0.035,
        (0.21, 0.21, 0.21),
        (1.40, 0.98, 0.70),
    )?;
    let fine_cfg = FdtdConfig {
        dx_m: 0.035,
        ..cfg.clone()
    };
    let fine_ir = simulate_ir(&fine_scene, &fine_cfg, SourceDrive::Point)?;
    let fine_mode = measure_mode_hz(&fine_ir, FS_HZ, 70.0, 140.0)?;
    let mesh_rel = (fine_mode - measured).abs() / measured;
    checks.push(item(
        "mesh_refinement",
        mesh_rel <= 0.02,
        format!("coarse={measured:.3} fine={fine_mode:.3} rel={mesh_rel:.4}"),
    ));

    let arr_scene =
        rigid_shoebox_scene(2.10, 1.40, 1.12, dx, (0.35, 0.70, 0.56), (1.05, 0.70, 0.56))?;
    let arr_cfg = FdtdConfig {
        dx_m: dx,
        fs_hz: FS_HZ,
        duration_s: 0.08,
        absorption: 0.85,
        source_hz: 400.0,
    };
    let mut src_scene = arr_scene.clone();
    src_scene.mic_cell = arr_scene.source_cells[0];
    let ir_src = simulate_ir(&src_scene, &arr_cfg, SourceDrive::Point)?;
    let ir_mic = simulate_ir(&arr_scene, &arr_cfg, SourceDrive::Point)?;
    let src_c = cell_center(
        arr_scene.source_cells[0].0,
        arr_scene.source_cells[0].1,
        arr_scene.source_cells[0].2,
        dx,
    );
    let mic_c = cell_center(
        arr_scene.mic_cell.0,
        arr_scene.mic_cell.1,
        arr_scene.mic_cell.2,
        dx,
    );
    let dist =
        ((mic_c.0 - src_c.0).powi(2) + (mic_c.1 - src_c.1).powi(2) + (mic_c.2 - src_c.2).powi(2))
            .sqrt();
    let lag = xcorr_lag(&ir_src, &ir_mic, 400);
    let expected_lag = dist / C_M_S * FS_HZ;
    checks.push(item(
        "arrival_time",
        (lag as f64 - expected_lag).abs() <= 1.0 && lag as f64 + 1.0 >= expected_lag,
        format!("lag={lag} expected={expected_lag:.3}"),
    ));

    let room = RoomModel::new(
        lx,
        1.26,
        0.98,
        C_M_S,
        SurfaceReflections::new(1.0, 1.0, 1.0, 1.0, 1.0, 1.0),
    );
    let src_ism = cell_center(
        scene.source_cells[0].0,
        scene.source_cells[0].1,
        scene.source_cells[0].2,
        dx,
    );
    let mic_ism = cell_center(scene.mic_cell.0, scene.mic_cell.1, scene.mic_cell.2, dx);
    let arrivals = arrivals(
        &room,
        Position::new(src_ism.0, src_ism.1, src_ism.2),
        Position::new(mic_ism.0, mic_ism.1, mic_ism.2),
        24,
        1.0,
    );
    let ism_ir = render(
        &arrivals,
        FS_HZ,
        ArrivalPlacement::LinearInterpolated,
        ir.len(),
    );
    let ism_mode = measure_mode_hz(&ism_ir, FS_HZ, 70.0, 140.0)?;
    let ism_rel = (ism_mode - measured).abs() / measured;
    checks.push(item(
        "ism_independent_mode",
        ism_rel <= 0.03,
        format!("fdtd={measured:.3} ism={ism_mode:.3} rel={ism_rel:.4}"),
    ));
    for (hz, measured, expected) in crate::material::tube_check()? {
        checks.push(item(
            &format!("tube_absorption_{hz}hz"),
            (measured - expected).abs() < 0.02,
            format!("measured={measured:.6} expected={expected:.6}"),
        ));
    }
    Ok(checks)
}

pub fn run_round1(seed: u64, out_dir: Option<&Path>) -> Result<Round1Report> {
    let checks = run_self_check()?;
    let self_ok = checks.iter().all(|c| c.status == "pass");
    if !self_ok {
        let report = Round1Report {
            simulator_self_check: "fail".into(),
            algorithm: "not_run".into(),
            real_room_effect: "NOT_RUN".into(),
            full_band: "NOT_RUN".into(),
            failure_class: Some("网格".into()),
            checks,
            check_median_g_db: None,
            check_worst_g_db: None,
            seed,
            score_notes: Vec::new(),
        };
        write_report(out_dir, &report)?;
        return Ok(report);
    }

    let scene = random_scene(seed);
    let input = render_solve_input(&scene, 0.18)?;
    input.validate()?;
    let none = identity_lf(&input)?;
    let mimo = match solve_from_measurements(&input)
        .and_then(|solved| blend_with_identity(&input, &solved, TRIAL_V1_IDENTITY_BLEND))
    {
        Ok(v) => v,
        Err(err) => {
            let report = Round1Report {
                simulator_self_check: "pass".into(),
                algorithm: "fail".into(),
                real_room_effect: "NOT_RUN".into(),
                full_band: "NOT_RUN".into(),
                failure_class: Some("求解".into()),
                checks,
                check_median_g_db: None,
                check_worst_g_db: None,
                seed,
                score_notes: vec![err.to_string()],
            };
            write_report(out_dir, &report)?;
            bail!("算法求解失败: {err}");
        }
    };

    let mut gains_fit = Vec::new();
    for (p, pos) in input.positions.iter().enumerate() {
        if pos.role != PositionRole::Fit {
            continue;
        }
        let y0 = replay_lf(&input, &none, p)?;
        let y1 = replay_lf(&input, &mimo, p)?;
        for i in 0..y0.len() {
            let t0 = first_arrival_sample(&y0[i], 0.05)
                .unwrap_or(0)
                .min(y0[i].len().saturating_sub(1));
            gains_fit.push(common_gain(&y0[i], &y1[i], t0)?);
        }
    }
    let gain = if gains_fit.is_empty() {
        1.0
    } else {
        gains_fit.iter().sum::<f64>() / gains_fit.len() as f64
    };

    let mut g_check = Vec::new();
    let mut score_notes = vec![
        format!(
            "lx={:.3} ly={:.3} lz={:.3} gain={gain:.4} check=({:.3},{:.3},{:.3})",
            scene.lx_m,
            scene.ly_m,
            scene.lz_m,
            scene
                .mics
                .iter()
                .find(|m| m.role == PositionRole::Check)
                .map(|m| m.xyz_m.0)
                .unwrap_or(0.0),
            scene
                .mics
                .iter()
                .find(|m| m.role == PositionRole::Check)
                .map(|m| m.xyz_m.1)
                .unwrap_or(0.0),
            scene
                .mics
                .iter()
                .find(|m| m.role == PositionRole::Check)
                .map(|m| m.xyz_m.2)
                .unwrap_or(0.0)
        ),
        mimo.solve_note.clone(),
    ];
    for (p, pos) in input.positions.iter().enumerate() {
        let y0 = replay_lf(&input, &none, p)?;
        let y1 = replay_lf(&input, &mimo, p)?;
        // 共同 t0 只从该输入的基线重放登记，不看候选波形，也不读房间真值。
        if pos.role == PositionRole::Fit {
            let t0 = first_arrival_sample(&y0[0], 0.05)
                .unwrap_or(0)
                .min(y0[0].len().saturating_sub(1));
            let e0 = edc50_db(&y0[0], FS_HZ, t0, 0.050)?;
            let e1 = edc50_db(&apply_gain(&y1[0], gain), FS_HZ, t0, 0.050)?;
            score_notes.push(format!(
                "fit {} t0={} in0 edc {:.3}->{:.3} G={:.3}",
                pos.id,
                t0,
                e0,
                e1,
                improvement_g(e0, e1)
            ));
            continue;
        }
        if y1.len() >= 2 {
            let n = y1[0].len().min(y1[1].len());
            let mut dot = 0.0;
            let mut e_a = 0.0;
            let mut e_b = 0.0;
            for (a, b) in y1[0].iter().zip(y1[1].iter()).take(n) {
                dot += a * b;
                e_a += a * a;
                e_b += b * b;
            }
            let corr = if e_a > 0.0 && e_b > 0.0 {
                dot / (e_a.sqrt() * e_b.sqrt())
            } else {
                0.0
            };
            score_notes.push(format!("check {} candidate input corr={corr:.4}", pos.id));
        }
        for i in 0..y0.len() {
            let t0 = first_arrival_sample(&y0[i], 0.05)
                .unwrap_or(0)
                .min(y0[i].len().saturating_sub(1));
            let e0 = edc50_db(&y0[i], FS_HZ, t0, 0.050)?;
            let e1 = edc50_db(&apply_gain(&y1[i], gain), FS_HZ, t0, 0.050)?;
            let g = improvement_g(e0, e1);
            let a1 = first_arrival_sample(&y1[i], 0.05).unwrap_or(0);
            score_notes.push(format!(
                "check {} in{} t0={} arrive1={} edc {:.3}->{:.3} G={:.3}",
                pos.id, i, t0, a1, e0, e1, g
            ));
            g_check.push(g);
        }
    }
    if g_check.is_empty() {
        bail!("没有检查位置");
    }
    let mut sorted = g_check.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        0.5 * (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2])
    };
    let worst = sorted[0];
    let algo_ok = median >= 1.0 && worst >= -1.0;
    let report = Round1Report {
        simulator_self_check: "pass".into(),
        algorithm: if algo_ok {
            "pass".into()
        } else {
            "fail".into()
        },
        real_room_effect: "NOT_RUN".into(),
        full_band: "NOT_RUN".into(),
        failure_class: if algo_ok { None } else { Some("求解".into()) },
        checks,
        check_median_g_db: Some(median),
        check_worst_g_db: Some(worst),
        seed,
        score_notes,
    };
    write_report(out_dir, &report)?;
    Ok(report)
}

fn item(name: &str, pass: bool, detail: String) -> CheckItem {
    CheckItem {
        name: name.into(),
        status: if pass { "pass".into() } else { "fail".into() },
        detail,
    }
}

fn write_report(out_dir: Option<&Path>, report: &Round1Report) -> Result<()> {
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join("report.json"),
            serde_json::to_string_pretty(report)?,
        )?;
    }
    Ok(())
}
