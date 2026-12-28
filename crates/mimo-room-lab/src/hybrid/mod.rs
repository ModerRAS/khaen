//! 低频波动与高频有限面镜像的同尺度衔接。算法仍只看到测量等价 IR。
mod paths;

use std::f64::consts::{PI, TAU};

use anyhow::{bail, ensure, Result};
use khaen_dualrate_cal::linalg::{Cx, Fft};
use serde::Serialize;

use crate::fdtd::{cell_center, simulate_with, FdtdConfig, GridScene, SourceDrive};
use crate::report::CheckItem;
use crate::scene::{measurements, probe_cells, voxelize, SceneTruth};
use crate::solve_input::SolveInput;
use crate::{C_M_S, FS_HZ};

const DELAY_S: f64 = 0.012;
const HIGHPASS_HZ: f64 = 10.0;
const JOIN_MIN_HZ: f64 = 200.0;
const GAUSS_SIGMA_S: f64 = 0.000_637;
const GAUSS_DELAY_S: f64 = 0.004;

#[derive(Clone, Debug, Serialize)]
pub struct Trace {
    pub paths: usize,
    pub high_rms_db: f64,
    pub low_rms_db: f64,
    pub join_ratio_db: f64,
    pub join_phase_rad: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Diagnostics {
    pub band_hz: [f64; 2],
    pub traces: Vec<Trace>,
}

pub(crate) fn check(name: &str, pass: bool, detail: String) -> CheckItem {
    CheckItem {
        name: name.into(),
        status: if pass { "pass".into() } else { "fail".into() },
        detail,
    }
}

fn gaussian(n: usize, fs: f64) -> Vec<f64> {
    (0..n)
        .map(|i| {
            let t = i as f64 / fs - GAUSS_DELAY_S;
            (-0.5 * (t / GAUSS_SIGMA_S).powi(2)).exp()
        })
        .collect()
}

fn courant_1d(dx: f64, fs: f64) -> f64 {
    C_M_S / (fs * dx)
}

fn source_factor(omega: f64, dx: f64, courant: f64) -> Cx {
    (Cx::from_polar(1.0, omega) - 1.0) * dx / (4.0 * PI * courant * courant)
}

fn nfft_for(n: usize) -> usize {
    (2 * n).next_power_of_two().max(256)
}

fn bin_hz(k: usize, nfft: usize, fs: f64) -> f64 {
    k as f64 * fs / nfft as f64
}

fn rms_db(x: &[f64]) -> f64 {
    let energy = x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64;
    10.0 * energy.max(1e-30).log10()
}

fn highpass_delay(h: Cx, f: f64) -> Cx {
    if f <= 0.0 {
        return Cx::new(0.0, 0.0);
    }
    let s = Cx::new(0.0, TAU * f);
    let hp = s / (s + TAU * HIGHPASS_HZ);
    hp * Cx::from_polar(1.0, -TAU * f * DELAY_S) * h
}

fn join_weights(f: f64, band: [f64; 2]) -> (f64, f64) {
    if f <= band[0] {
        (1.0, 0.0)
    } else if f >= band[1] {
        (0.0, 1.0)
    } else {
        let x = (f - band[0]) / (band[1] - band[0]);
        let high = 0.5 * (1.0 - (PI * x).cos());
        (1.0 - high, high)
    }
}

fn join_spectra(low: &[Cx], high: &[Cx], band: [f64; 2], nfft: usize, fs: f64) -> Vec<Cx> {
    low.iter()
        .zip(high)
        .enumerate()
        .map(|(k, (&l, &h))| {
            let f = bin_hz(k, nfft, fs);
            let (wl, wh) = join_weights(f, band);
            highpass_delay(l * wl + h * wh, f)
        })
        .collect()
}

fn deconvolve(
    recorded: &[f64],
    pulse: &[f64],
    dx: f64,
    fs: f64,
    trusted_hz: f64,
    nfft: usize,
) -> Result<Vec<Cx>> {
    let fft = Fft::new(nfft);
    let rec = fft.rfft(recorded);
    let src = fft.rfft(pulse);
    let courant = courant_1d(dx, fs);
    let peak = src.iter().map(|v| v.norm()).fold(0.0, f64::max);
    ensure!(peak > 0.0, "交接段无有效激励");
    let mut out = Vec::with_capacity(rec.len());
    for (k, (&p, &s)) in rec.iter().zip(&src).enumerate() {
        let f = bin_hz(k, nfft, fs);
        if f > trusted_hz {
            out.push(Cx::new(0.0, 0.0));
            continue;
        }
        let omega = TAU * k as f64 / nfft as f64;
        let denom = s * source_factor(omega, dx, courant);
        if denom.norm() < 1e-12 * peak {
            if f >= HIGHPASS_HZ && f <= trusted_hz {
                bail!("交接段无有效激励");
            }
            out.push(Cx::new(0.0, 0.0));
            continue;
        }
        out.push(p / denom);
    }
    Ok(out)
}

fn join_ratio(low: &[Cx], high: &[Cx], band: [f64; 2], nfft: usize, fs: f64) -> (f64, f64) {
    let mut ratios = Vec::new();
    let mut phases = Vec::new();
    for (k, (&l, &h)) in low.iter().zip(high).enumerate() {
        let f = bin_hz(k, nfft, fs);
        if f < band[0] || f > band[1] || l.norm() < 1e-18 {
            continue;
        }
        ratios.push(20.0 * (h.norm() / l.norm()).log10());
        phases.push((h / l).arg());
    }
    if ratios.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    ratios.sort_by(|a, b| a.total_cmp(b));
    phases.sort_by(|a, b| a.total_cmp(b));
    let mid = ratios.len() / 2;
    (ratios[mid], phases[mid])
}

fn geometric_spectrum(rays: &[paths::Ray], nfft: usize, fs: f64) -> Vec<Cx> {
    (0..=nfft / 2)
        .map(|k| {
            let f = bin_hz(k, nfft, fs);
            rays.iter().map(|ray| ray.response(f)).sum()
        })
        .collect()
}

fn material_alpha(material: crate::material::Material, f: f64) -> f64 {
    let high = crate::material::admittance(material.alpha_high);
    let y = high
        + (crate::material::admittance(material.alpha_low) - high)
            / Cx::new(1.0, f / material.knee_hz);
    let r = (1.0 - y) / (1.0 + y);
    (1.0 - r.norm_sqr()).clamp(0.0, 1.0)
}

fn join_band(scene: &SceneTruth, room: &GridScene) -> Result<[f64; 2]> {
    let dx = scene.dx_m;
    let area = dx * dx;
    let mut volume = 0.0;
    let mut absorb = 0.0;
    let idx = |i: usize, j: usize, k: usize| (i * room.ny + j) * room.nz + k;
    for i in 0..room.nx {
        for j in 0..room.ny {
            for k in 0..room.nz {
                if room.solid[idx(i, j, k)] {
                    continue;
                }
                volume += dx * dx * dx;
                let boundary = [
                    i == 0,
                    i + 1 == room.nx,
                    j == 0,
                    j + 1 == room.ny,
                    k == 0,
                    k + 1 == room.nz,
                ];
                absorb +=
                    boundary.into_iter().filter(|b| *b).count() as f64 * area * scene.absorption;
            }
        }
    }
    for face in &room.surfaces {
        absorb += area * material_alpha(face.material, 250.0);
    }
    ensure!(volume > 0.0 && absorb > 0.0, "无可用交接范围");
    let t60 = 0.161 * volume / absorb;
    let schroeder = 2000.0 * (t60 / volume).sqrt();
    let ppw = C_M_S / (10.0 * dx);
    let center_max = ppw / 1.2;
    ensure!(
        center_max + 1e-9 >= JOIN_MIN_HZ,
        "网格太粗，没有可用交接范围"
    );
    let center = schroeder.clamp(JOIN_MIN_HZ, center_max);
    Ok([0.8 * center, 1.2 * center])
}

fn centroid(cells: &[(usize, usize, usize)], dx: f64) -> paths::Point {
    let n = cells.len() as f64;
    let mut p = [0.0; 3];
    for &(i, j, k) in cells {
        let c = cell_center(i, j, k, dx);
        p[0] += c.0;
        p[1] += c.1;
        p[2] += c.2;
    }
    [p[0] / n, p[1] / n, p[2] / n]
}

fn mic_point(cell: (usize, usize, usize), dx: f64) -> paths::Point {
    let c = cell_center(cell.0, cell.1, cell.2, dx);
    [c.0, c.1, c.2]
}

fn fdtd_cfg(scene: &SceneTruth, duration_s: f64) -> FdtdConfig {
    FdtdConfig {
        dx_m: scene.dx_m,
        fs_hz: FS_HZ,
        duration_s,
        absorption: scene.absorption,
        source_hz: 250.0,
    }
}

pub fn physical_checks() -> Result<Vec<CheckItem>> {
    let mut checks = paths::checks()?;
    checks.push(free_pressure()?);
    checks.push(transparent_join()?);
    Ok(checks)
}

fn first_wall_delay(lx: f64, ly: f64, lz: f64, src: (f64, f64, f64), mic: (f64, f64, f64)) -> f64 {
    let images = [
        (-src.0, src.1, src.2),
        (2.0 * lx - src.0, src.1, src.2),
        (src.0, -src.1, src.2),
        (src.0, 2.0 * ly - src.1, src.2),
        (src.0, src.1, -src.2),
        (src.0, src.1, 2.0 * lz - src.2),
    ];
    images
        .into_iter()
        .map(|img| {
            ((mic.0 - img.0).powi(2) + (mic.1 - img.1).powi(2) + (mic.2 - img.2).powi(2)).sqrt()
                / C_M_S
        })
        .fold(f64::INFINITY, f64::min)
}

fn free_pressure() -> Result<CheckItem> {
    use crate::fdtd::rigid_shoebox_scene;
    // 近自由场：吸收盒把首反射推到直达声窗之后，再与解析球面波比幅相。
    let dx = 0.07;
    let lx = 4.20;
    let ly = 3.50;
    let lz = 2.80;
    let src = (1.40, 1.75, 1.40);
    let mic = (2.24, 1.75, 1.40);
    let scene = rigid_shoebox_scene(lx, ly, lz, dx, src, mic)?;
    let cfg = FdtdConfig {
        dx_m: dx,
        fs_hz: FS_HZ,
        duration_s: 0.06,
        absorption: 0.95,
        source_hz: 250.0,
    };
    let n = (cfg.duration_s * cfg.fs_hz).round() as usize;
    let pulse = gaussian(n, FS_HZ);
    let rec = simulate_with(&scene, &cfg, SourceDrive::Point, &[scene.mic_cell], |_| {
        pulse.clone()
    })?
    .remove(0);
    let nfft = nfft_for(n);
    let fft = Fft::new(nfft);
    let spectrum = deconvolve(&rec, &pulse, dx, FS_HZ, 500.0, nfft)?;
    let src_c = cell_center(
        scene.source_cells[0].0,
        scene.source_cells[0].1,
        scene.source_cells[0].2,
        dx,
    );
    let mic_c = cell_center(scene.mic_cell.0, scene.mic_cell.1, scene.mic_cell.2, dx);
    let dist =
        ((mic_c.0 - src_c.0).powi(2) + (mic_c.1 - src_c.1).powi(2) + (mic_c.2 - src_c.2).powi(2))
            .sqrt();
    let arrive = (dist / C_M_S * FS_HZ).round() as usize;
    let hold = arrive + (0.004 * FS_HZ) as usize;
    let fade = (0.001 * FS_HZ) as usize;
    let first_reflect = first_wall_delay(
        scene.nx as f64 * dx,
        scene.ny as f64 * dx,
        scene.nz as f64 * dx,
        src_c,
        mic_c,
    );
    ensure!(
        (hold + fade) as f64 / FS_HZ < first_reflect,
        "自由场窗碰到首反射"
    );
    let ir = fft.irfft(&spectrum);
    let mut gated = vec![0.0; nfft];
    for i in 0..ir.len().min(n) {
        let w = if i <= hold {
            1.0
        } else if i < hold + fade {
            0.5 + 0.5 * (((i - hold) as f64 / fade as f64) * PI).cos()
        } else {
            0.0
        };
        gated[i] = ir[i] * w;
    }
    let gated_spec = fft.rfft(&gated);
    let mut worst_db: f64 = 0.0;
    let mut worst_ph: f64 = 0.0;
    let mut notes = Vec::new();
    for f in [150.0, 250.0, 350.0] {
        let k = (f * nfft as f64 / FS_HZ).round() as usize;
        let measured = gated_spec[k];
        let expected = Cx::from_polar(1.0 / dist, -TAU * f * dist / C_M_S);
        let mag_db = 20.0 * (measured.norm() / expected.norm()).log10();
        let phase = (measured / expected).arg();
        worst_db = worst_db.max(mag_db.abs());
        worst_ph = worst_ph.max(phase.abs());
        notes.push(format!("{f:.0}Hz mag={mag_db:.3}dB phase={phase:.3}rad"));
    }
    Ok(check(
        "free_pressure",
        worst_db <= 1.0 && worst_ph <= 0.25,
        format!(
            "r={dist:.3}m first_reflect={:.2}ms worst_mag={worst_db:.3}dB worst_phase={worst_ph:.3}rad {}",
            first_reflect * 1000.0,
            notes.join(" ")
        ),
    ))
}

fn transparent_join() -> Result<CheckItem> {
    let nfft = 1024;
    let fs = FS_HZ;
    let band = [160.0, 240.0];
    let mut low = vec![Cx::new(0.0, 0.0); nfft / 2 + 1];
    for (k, slot) in low.iter_mut().enumerate() {
        let f = bin_hz(k, nfft, fs);
        *slot = Cx::from_polar(0.4, -0.02 * f);
    }
    let high = low.clone();
    let joined = join_spectra(&low, &high, band, nfft, fs);
    let mut worst: f64 = 0.0;
    for (k, (j, l)) in joined.iter().zip(&low).enumerate() {
        let f = bin_hz(k, nfft, fs);
        if f < band[0] || f > band[1] {
            continue;
        }
        let restored = *j / highpass_delay(Cx::new(1.0, 0.0), f);
        worst = worst.max((restored - *l).norm());
    }
    Ok(check(
        "transparent_join",
        worst < 1e-12,
        format!("identical-branch residual={worst:.3e}"),
    ))
}

pub fn render(scene: &SceneTruth, duration_s: f64) -> Result<(SolveInput, Diagnostics)> {
    ensure!(
        duration_s.is_finite() && duration_s * FS_HZ >= 1.0,
        "全频录回时长非法"
    );
    ensure!(
        scene.cabinets.iter().all(|c| c.face.is_some()),
        "全频渲染要求每只音箱都有障板朝向"
    );
    let (room, speakers) = voxelize(scene)?;
    let probes = probe_cells(scene, &room)?;
    let band = join_band(scene, &room)?;
    let geometry = paths::Geometry::new(scene, [room.nx, room.ny, room.nz])?;
    let cfg = fdtd_cfg(scene, duration_s);
    let n = (duration_s * FS_HZ).round() as usize;
    let pulse = gaussian(n, FS_HZ);
    let nfft = nfft_for(n);
    let fft = Fft::new(nfft);
    let src_spec = fft.rfft(&pulse);
    let join_peak = src_spec
        .iter()
        .enumerate()
        .filter(|(k, _)| {
            let f = bin_hz(*k, nfft, FS_HZ);
            f >= band[0] && f <= band[1]
        })
        .map(|(_, v)| v.norm())
        .fold(0.0, f64::max);
    ensure!(join_peak > 1e-8, "交接段无有效激励");

    let mut irs = vec![vec![Vec::new(); scene.cabinets.len()]; scene.mics.len()];
    let mut traces = Vec::new();
    for (s, (cab, grid)) in scene.cabinets.iter().zip(&speakers).enumerate() {
        let axis = cab.face.map(|face| face.axis());
        let source = centroid(&grid.source_cells, scene.dx_m);
        let recorded = simulate_with(grid, &cfg, SourceDrive::Piston, &probes, |_| pulse.clone())?;
        for (p, (trace, cell)) in recorded.into_iter().zip(&probes).enumerate() {
            let mic = mic_point(*cell, scene.dx_m);
            let rays = geometry.rays(source, axis, mic);
            ensure!(!rays.is_empty(), "没有可用路径");
            let low = deconvolve(&trace, &pulse, scene.dx_m, FS_HZ, band[1], nfft)?;
            let high = geometric_spectrum(&rays, nfft, FS_HZ);
            let low_ir = fft.irfft(&low);
            let high_ir = fft.irfft(&high);
            let joined = join_spectra(&low, &high, band, nfft, FS_HZ);
            let mut ir = fft.irfft(&joined);
            ir.truncate(n);
            ensure!(
                ir.iter().all(|v| v.is_finite()) && ir.iter().any(|v| v.abs() > 0.0),
                "全频录回无效"
            );
            let (join_ratio_db, join_phase_rad) = join_ratio(&low, &high, band, nfft, FS_HZ);
            traces.push(Trace {
                paths: rays.len(),
                high_rms_db: rms_db(&high_ir[..n.min(high_ir.len())]),
                low_rms_db: rms_db(&low_ir[..n.min(low_ir.len())]),
                join_ratio_db,
                join_phase_rad,
            });
            irs[p][s] = ir;
        }
    }
    Ok((
        measurements(scene, irs),
        Diagnostics {
            band_hz: band,
            traces,
        },
    ))
}
