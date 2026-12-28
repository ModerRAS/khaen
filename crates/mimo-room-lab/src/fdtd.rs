//! 三维交错网格声波时域有限差分。固体格子表示墙和箱体。

use anyhow::{bail, Result};

use crate::material::{Boundary, Surface};
use crate::{C_M_S, FS_HZ, RHO};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceDrive {
    Point,
    Piston,
}

#[derive(Clone, Debug)]
pub struct FdtdConfig {
    pub dx_m: f64,
    pub fs_hz: f64,
    pub duration_s: f64,
    pub absorption: f64,
    pub source_hz: f64,
}

impl Default for FdtdConfig {
    fn default() -> Self {
        Self {
            dx_m: 0.07,
            fs_hz: FS_HZ,
            duration_s: 0.35,
            absorption: 0.0,
            source_hz: 80.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GridScene {
    pub nx: usize,
    pub ny: usize,
    pub nz: usize,
    pub dx_m: f64,
    pub solid: Vec<bool>,
    pub surfaces: Vec<Surface>,
    pub source_cells: Vec<(usize, usize, usize)>,
    pub mic_cell: (usize, usize, usize),
}

impl GridScene {
    pub fn idx(&self, i: usize, j: usize, k: usize) -> usize {
        (i * self.ny + j) * self.nz + k
    }

    pub fn is_air(&self, i: usize, j: usize, k: usize) -> bool {
        i < self.nx && j < self.ny && k < self.nz && !self.solid[self.idx(i, j, k)]
    }
}

pub fn shoebox_grid(lx: f64, ly: f64, lz: f64, dx: f64) -> Result<(usize, usize, usize)> {
    if dx <= 0.0 || lx <= 2.0 * dx || ly <= 2.0 * dx || lz <= 2.0 * dx {
        bail!("房间尺寸或网格间距非法");
    }
    Ok((
        (lx / dx).round() as usize,
        (ly / dx).round() as usize,
        (lz / dx).round() as usize,
    ))
}

pub fn cell_of(
    x: f64,
    y: f64,
    z: f64,
    dx: f64,
    nx: usize,
    ny: usize,
    nz: usize,
) -> (usize, usize, usize) {
    let nearest = |v: f64, n: usize| -> usize {
        ((v / dx) - 0.5 + 1e-8).round().clamp(0.0, (n - 1) as f64) as usize
    };
    (nearest(x, nx), nearest(y, ny), nearest(z, nz))
}

pub fn cell_center(i: usize, j: usize, k: usize, dx: f64) -> (f64, f64, f64) {
    (
        (i as f64 + 0.5) * dx,
        (j as f64 + 0.5) * dx,
        (k as f64 + 0.5) * dx,
    )
}

/// 运行一次模拟，返回 48 kHz 麦位声压。
pub fn simulate_ir(scene: &GridScene, cfg: &FdtdConfig, drive: SourceDrive) -> Result<Vec<f64>> {
    Ok(simulate_mics(scene, cfg, drive, &[scene.mic_cell])?.remove(0))
}

/// 麦克风是无反馈的声压探针，同一声源只推进一次波场。
pub fn simulate_mics(
    scene: &GridScene,
    cfg: &FdtdConfig,
    drive: SourceDrive,
    mics: &[(usize, usize, usize)],
) -> Result<Vec<Vec<f64>>> {
    simulate_with(scene, cfg, drive, mics, |n| {
        ricker_pulse(n, cfg.fs_hz, cfg.source_hz, 0.012)
    })
}

pub(crate) fn simulate_with(
    scene: &GridScene,
    cfg: &FdtdConfig,
    drive: SourceDrive,
    mics: &[(usize, usize, usize)],
    excitation: impl FnOnce(usize) -> Vec<f64>,
) -> Result<Vec<Vec<f64>>> {
    if cfg.dx_m != scene.dx_m
        || !cfg.dx_m.is_finite()
        || cfg.dx_m <= 0.0
        || !cfg.fs_hz.is_finite()
        || cfg.fs_hz <= 0.0
        || !cfg.duration_s.is_finite()
        || cfg.duration_s * cfg.fs_hz < 1.0
        || !(0.0..cfg.fs_hz / 2.0).contains(&cfg.source_hz)
        || cfg.source_hz == 0.0
    {
        bail!("有限差分网格或采样参数非法");
    }
    if scene.source_cells.is_empty() {
        bail!("没有声源格子");
    }
    if mics.is_empty() || mics.iter().any(|&(i, j, k)| !scene.is_air(i, j, k)) {
        bail!("麦克风不在空气格子里");
    }
    let probes: Vec<_> = mics.iter().map(|&(i, j, k)| scene.idx(i, j, k)).collect();
    let mut boundaries = Boundary::compile(scene, cfg)?;
    for &(i, j, k) in &scene.source_cells {
        if !scene.is_air(i, j, k) {
            bail!("声源格子 ({i},{j},{k}) 不在空气中");
        }
    }
    let dt = 1.0 / cfg.fs_hz;
    let courant = C_M_S * dt / cfg.dx_m * 3.0_f64.sqrt();
    if courant > 0.99 {
        bail!("Courant 数 {courant:.3} 超过稳定上限");
    }
    if !(0.0..=1.0).contains(&cfg.absorption) {
        bail!("吸声系数必须在 0..=1");
    }

    let nx = scene.nx;
    let ny = scene.ny;
    let nz = scene.nz;
    let n_p = nx * ny * nz;
    let mut p = vec![0.0; n_p];
    let mut vx = vec![0.0; (nx + 1) * ny * nz];
    let mut vy = vec![0.0; nx * (ny + 1) * nz];
    let mut vz = vec![0.0; nx * ny * (nz + 1)];

    let n_steps = (cfg.duration_s * cfg.fs_hz).round() as usize;
    let mut rec = vec![vec![0.0; n_steps]; probes.len()];
    let pulse = excitation(n_steps);
    if pulse.len() != n_steps || !pulse.iter().all(|v| v.is_finite()) {
        bail!("有限差分激励非法");
    }
    let z_wall = impedance_from_absorption(cfg.absorption);
    let kv = dt / (RHO * cfg.dx_m);
    let kp = dt * RHO * C_M_S * C_M_S / cfg.dx_m;
    let src_gain = match drive {
        SourceDrive::Point => 1.0,
        SourceDrive::Piston => 1.0 / scene.source_cells.len() as f64,
    };

    let vx_idx = |i: usize, j: usize, k: usize| (i * ny + j) * nz + k;
    let vy_idx = |i: usize, j: usize, k: usize| (i * (ny + 1) + j) * nz + k;
    let vz_idx = |i: usize, j: usize, k: usize| (i * ny + j) * (nz + 1) + k;
    let p_idx = |i: usize, j: usize, k: usize| (i * ny + j) * nz + k;

    for n in 0..n_steps {
        // 速度更新
        for i in 0..=nx {
            for j in 0..ny {
                for k in 0..nz {
                    let face = vx_idx(i, j, k);
                    if i == 0 {
                        vx[face] = boundary_velocity(scene, 0, j, k, &p, z_wall, true);
                        continue;
                    }
                    if i == nx {
                        vx[face] = boundary_velocity(scene, nx - 1, j, k, &p, z_wall, false);
                        continue;
                    }
                    let left = scene.is_air(i - 1, j, k);
                    let right = scene.is_air(i, j, k);
                    if !left || !right {
                        vx[face] = 0.0;
                        continue;
                    }
                    vx[face] -= kv * (p[p_idx(i, j, k)] - p[p_idx(i - 1, j, k)]);
                }
            }
        }
        for i in 0..nx {
            for j in 0..=ny {
                for k in 0..nz {
                    let face = vy_idx(i, j, k);
                    if j == 0 {
                        vy[face] = boundary_velocity_y(scene, i, 0, k, &p, z_wall, true);
                        continue;
                    }
                    if j == ny {
                        vy[face] = boundary_velocity_y(scene, i, ny - 1, k, &p, z_wall, false);
                        continue;
                    }
                    let near = scene.is_air(i, j - 1, k);
                    let far = scene.is_air(i, j, k);
                    if !near || !far {
                        vy[face] = 0.0;
                        continue;
                    }
                    vy[face] -= kv * (p[p_idx(i, j, k)] - p[p_idx(i, j - 1, k)]);
                }
            }
        }
        for i in 0..nx {
            for j in 0..ny {
                for k in 0..=nz {
                    let face = vz_idx(i, j, k);
                    if k == 0 {
                        vz[face] = boundary_velocity_z(scene, i, j, 0, &p, z_wall, true);
                        continue;
                    }
                    if k == nz {
                        vz[face] = boundary_velocity_z(scene, i, j, nz - 1, &p, z_wall, false);
                        continue;
                    }
                    let near = scene.is_air(i, j, k - 1);
                    let far = scene.is_air(i, j, k);
                    if !near || !far {
                        vz[face] = 0.0;
                        continue;
                    }
                    vz[face] -= kv * (p[p_idx(i, j, k)] - p[p_idx(i, j, k - 1)]);
                }
            }
        }

        for cell in &mut boundaries {
            cell.save(&p);
        }
        // 声压更新
        for i in 0..nx {
            for j in 0..ny {
                for k in 0..nz {
                    if !scene.is_air(i, j, k) {
                        p[p_idx(i, j, k)] = 0.0;
                        continue;
                    }
                    let div = (vx[vx_idx(i + 1, j, k)] - vx[vx_idx(i, j, k)])
                        + (vy[vy_idx(i, j + 1, k)] - vy[vy_idx(i, j, k)])
                        + (vz[vz_idx(i, j, k + 1)] - vz[vz_idx(i, j, k)]);
                    p[p_idx(i, j, k)] -= kp * div;
                }
            }
        }

        let s = pulse[n] * src_gain;
        for &(i, j, k) in &scene.source_cells {
            p[p_idx(i, j, k)] += s;
        }
        for cell in &mut boundaries {
            cell.update(&mut p);
        }
        for (&probe, trace) in probes.iter().zip(&mut rec) {
            trace[n] = p[probe];
            if !trace[n].is_finite() {
                bail!("有限差分在第 {n} 步发散");
            }
        }
    }
    Ok(rec)
}

fn boundary_velocity(
    scene: &GridScene,
    i: usize,
    j: usize,
    k: usize,
    p: &[f64],
    z_wall: f64,
    low_side: bool,
) -> f64 {
    if !scene.is_air(i, j, k) {
        return 0.0;
    }
    if !z_wall.is_finite() {
        return 0.0;
    }
    let pressure = p[scene.idx(i, j, k)];
    if low_side {
        -pressure / z_wall
    } else {
        pressure / z_wall
    }
}

fn boundary_velocity_y(
    scene: &GridScene,
    i: usize,
    j: usize,
    k: usize,
    p: &[f64],
    z_wall: f64,
    low_side: bool,
) -> f64 {
    boundary_velocity(scene, i, j, k, p, z_wall, low_side)
}

fn boundary_velocity_z(
    scene: &GridScene,
    i: usize,
    j: usize,
    k: usize,
    p: &[f64],
    z_wall: f64,
    low_side: bool,
) -> f64 {
    boundary_velocity(scene, i, j, k, p, z_wall, low_side)
}

fn impedance_from_absorption(alpha: f64) -> f64 {
    if alpha <= 0.0 {
        return f64::INFINITY;
    }
    let r = (1.0 - alpha).sqrt();
    RHO * C_M_S * (1.0 + r) / (1.0 - r).max(1e-9)
}

pub fn ricker_pulse(n: usize, fs: f64, f0: f64, delay_s: f64) -> Vec<f64> {
    let mut out = vec![0.0; n];
    for (i, slot) in out.iter_mut().enumerate() {
        let t = i as f64 / fs - delay_s;
        let x = std::f64::consts::PI * f0 * t;
        *slot = (1.0 - 2.0 * x * x) * (-x * x).exp();
    }
    out
}

pub fn measure_mode_hz(ir: &[f64], fs_hz: f64, f_lo: f64, f_hi: f64) -> Result<f64> {
    use rustfft::{num_complex::Complex, FftPlanner};
    let nfft = 65_536;
    if ir.len() < 64 {
        bail!("冲激响应太短，无法测模态");
    }
    let mut buf = vec![Complex::new(0.0, 0.0); nfft];
    let n = ir.len().min(nfft);
    for i in 0..n {
        let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n as f64 - 1.0)).cos();
        buf[i].re = ir[i] * w;
    }
    let mut planner = FftPlanner::<f64>::new();
    planner.plan_fft_forward(nfft).process(&mut buf);
    let k_lo = ((f_lo * nfft as f64) / fs_hz).ceil() as usize;
    let k_hi = ((f_hi * nfft as f64) / fs_hz).floor() as usize;
    let mut best_k = k_lo;
    let mut best = 0.0;
    for (k, bin) in buf
        .iter()
        .enumerate()
        .take(k_hi.min(nfft / 2) + 1)
        .skip(k_lo)
    {
        let mag = bin.norm();
        if mag > best {
            best = mag;
            best_k = k;
        }
    }
    if best <= 0.0 {
        bail!("频带内没有能量");
    }
    Ok(best_k as f64 * fs_hz / nfft as f64)
}

pub fn xcorr_lag(src: &[f64], rec: &[f64], max_lag: usize) -> usize {
    let n = src.len().min(rec.len());
    let max_lag = max_lag.min(n.saturating_sub(1));
    let mut best_lag = 0usize;
    let mut best = f64::NEG_INFINITY;
    for lag in 0..=max_lag {
        let mut acc = 0.0;
        for i in 0..(n - lag) {
            acc += src[i] * rec[i + lag];
        }
        if acc > best {
            best = acc;
            best_lag = lag;
        }
    }
    best_lag
}

pub fn ir_digest(ir: &[f64]) -> u64 {
    let mut h = 0xcbf29ce484222325_u64;
    for v in ir {
        for b in v.to_bits().to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

pub fn rigid_shoebox_scene(
    lx: f64,
    ly: f64,
    lz: f64,
    dx: f64,
    src: (f64, f64, f64),
    mic: (f64, f64, f64),
) -> Result<GridScene> {
    let (nx, ny, nz) = shoebox_grid(lx, ly, lz, dx)?;
    let solid = vec![false; nx * ny * nz];
    let source = cell_of(src.0, src.1, src.2, dx, nx, ny, nz);
    let mic_cell = cell_of(mic.0, mic.1, mic.2, dx, nx, ny, nz);
    Ok(GridScene {
        nx,
        ny,
        nz,
        dx_m: dx,
        solid,
        surfaces: Vec::new(),
        source_cells: vec![source],
        mic_cell,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn self_check_cfg(dx: f64) -> FdtdConfig {
        FdtdConfig {
            dx_m: dx,
            fs_hz: FS_HZ,
            duration_s: 0.28,
            absorption: 0.0,
            source_hz: 90.0,
        }
    }

    #[test]
    fn arrival_is_not_early_and_matches_path_time() {
        let dx = 0.07;
        let src = (0.35, 0.70, 0.56);
        let mic = (1.05, 0.70, 0.56);
        let scene = rigid_shoebox_scene(2.10, 1.40, 1.12, dx, src, mic).unwrap();
        let cfg = FdtdConfig {
            dx_m: dx,
            duration_s: 0.08,
            absorption: 0.85,
            source_hz: 400.0,
            ..self_check_cfg(dx)
        };
        let mut src_scene = scene.clone();
        src_scene.mic_cell = scene.source_cells[0];
        let ir_src = simulate_ir(&src_scene, &cfg, SourceDrive::Point).unwrap();
        let ir = simulate_ir(&scene, &cfg, SourceDrive::Point).unwrap();
        let src_c = cell_center(
            scene.source_cells[0].0,
            scene.source_cells[0].1,
            scene.source_cells[0].2,
            dx,
        );
        let mic_c = cell_center(scene.mic_cell.0, scene.mic_cell.1, scene.mic_cell.2, dx);
        let dist = ((mic_c.0 - src_c.0).powi(2)
            + (mic_c.1 - src_c.1).powi(2)
            + (mic_c.2 - src_c.2).powi(2))
        .sqrt();
        let lag = xcorr_lag(&ir_src, &ir, 400);
        let expected = dist / C_M_S * FS_HZ;
        assert!(
            lag as f64 + 1.0 >= expected,
            "声音早到：lag={lag} expected={expected}"
        );
        assert!(
            (lag as f64 - expected).abs() <= 1.0,
            "到达误差过大：lag={lag} expected={expected}"
        );
    }

    #[test]
    fn rigid_box_main_mode_within_three_percent() {
        let dx = 0.07;
        let lx = 1.68;
        let ly = 1.26;
        let lz = 0.98;
        let scene =
            rigid_shoebox_scene(lx, ly, lz, dx, (0.21, 0.21, 0.21), (1.40, 0.98, 0.70)).unwrap();
        let ir = simulate_ir(&scene, &self_check_cfg(dx), SourceDrive::Point).unwrap();
        let measured = measure_mode_hz(&ir, FS_HZ, 70.0, 140.0).unwrap();
        let expected = C_M_S / (2.0 * lx);
        let rel = (measured - expected).abs() / expected;
        assert!(
            rel <= 0.03,
            "主模态相对误差 {rel:.4} measured={measured} expected={expected}"
        );
    }

    #[test]
    fn mesh_refinement_changes_mode_by_at_most_two_percent() {
        let lx = 1.68;
        let ly = 1.26;
        let lz = 0.98;
        let coarse = {
            let dx = 0.07;
            let scene = rigid_shoebox_scene(lx, ly, lz, dx, (0.21, 0.21, 0.21), (1.40, 0.98, 0.70))
                .unwrap();
            let ir = simulate_ir(&scene, &self_check_cfg(dx), SourceDrive::Point).unwrap();
            measure_mode_hz(&ir, FS_HZ, 70.0, 140.0).unwrap()
        };
        let fine = {
            let dx = 0.035;
            let scene = rigid_shoebox_scene(lx, ly, lz, dx, (0.21, 0.21, 0.21), (1.40, 0.98, 0.70))
                .unwrap();
            let ir = simulate_ir(&scene, &self_check_cfg(dx), SourceDrive::Point).unwrap();
            measure_mode_hz(&ir, FS_HZ, 70.0, 140.0).unwrap()
        };
        let rel = (fine - coarse).abs() / coarse;
        assert!(
            rel <= 0.02,
            "加密后模态变化 {rel:.4} coarse={coarse} fine={fine}"
        );
    }

    #[test]
    fn rerun_digest_matches() {
        let dx = 0.07;
        let scene =
            rigid_shoebox_scene(1.68, 1.26, 0.98, dx, (0.21, 0.21, 0.21), (1.19, 0.84, 0.56))
                .unwrap();
        let cfg = FdtdConfig {
            duration_s: 0.08,
            ..self_check_cfg(dx)
        };
        let a = simulate_ir(&scene, &cfg, SourceDrive::Point).unwrap();
        let b = simulate_ir(&scene, &cfg, SourceDrive::Point).unwrap();
        assert_eq!(ir_digest(&a), ir_digest(&b));
    }
}
