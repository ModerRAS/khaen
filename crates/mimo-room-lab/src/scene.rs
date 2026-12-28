//! 随机非标准房间。真值留在这里，导出时只给测量等价输入。

use anyhow::{bail, Result};

use crate::fdtd::{cell_of, shoebox_grid, simulate_ir, FdtdConfig, GridScene, SourceDrive};
use crate::solve_input::{PositionRole, PositionSpec, SolveInput, SpeakerSpec, SystemConfig};
use crate::{C_M_S, FS_HZ};

#[derive(Clone, Debug)]
pub struct Cabinet {
    pub id: String,
    pub origin_m: (f64, f64, f64),
    pub size_m: (f64, f64, f64),
    pub piston_axis: usize,
}

#[derive(Clone, Debug)]
pub struct MicTruth {
    pub id: String,
    pub xyz_m: (f64, f64, f64),
    pub role: PositionRole,
}

#[derive(Clone, Debug)]
pub struct SceneTruth {
    pub seed: u64,
    pub lx_m: f64,
    pub ly_m: f64,
    pub lz_m: f64,
    pub l_cut: bool,
    pub dx_m: f64,
    pub absorption: f64,
    pub cabinets: Vec<Cabinet>,
    pub mics: Vec<MicTruth>,
    pub speed_m_s: f64,
}

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.0
    }
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }
}

pub fn random_scene(seed: u64) -> SceneTruth {
    let mut rng = Lcg::new(seed);
    let lx = rng.range(3.17, 4.61);
    let ly = rng.range(2.63, 3.89);
    let lz = rng.range(2.41, 2.78);
    let cabinets = vec![
        Cabinet {
            id: "SpkA".into(),
            origin_m: (0.28, rng.range(0.35, 0.70), 0.18),
            size_m: (0.28, 0.22, 0.36),
            piston_axis: 0,
        },
        Cabinet {
            id: "SpkB".into(),
            origin_m: (0.28, ly - rng.range(0.70, 1.05), 0.18),
            size_m: (0.28, 0.22, 0.36),
            piston_axis: 0,
        },
    ];
    let mut scene = SceneTruth {
        seed,
        lx_m: lx,
        ly_m: ly,
        lz_m: lz,
        l_cut: true,
        dx_m: 0.09,
        absorption: 0.18,
        cabinets,
        mics: Vec::new(),
        speed_m_s: C_M_S,
    };
    let mut mics = vec![
        MicTruth {
            id: "fit-1".into(),
            xyz_m: sample_air(&scene, &mut rng, (1.6, 2.1), (1.0, 1.4), 1.12),
            role: PositionRole::Fit,
        },
        MicTruth {
            id: "fit-2".into(),
            xyz_m: sample_air(&scene, &mut rng, (1.7, 2.2), (ly - 1.6, ly - 1.1), 1.18),
            role: PositionRole::Fit,
        },
        MicTruth {
            id: "fit-3".into(),
            xyz_m: sample_air(
                &scene,
                &mut rng,
                (1.85, 2.35),
                (1.25, (ly - 1.25).max(1.35)),
                1.10,
            ),
            role: PositionRole::Fit,
        },
        MicTruth {
            id: "fit-4".into(),
            xyz_m: sample_air(&scene, &mut rng, (2.00, 2.45), (0.85, 1.25), 1.16),
            role: PositionRole::Fit,
        },
    ];
    let mut check_rng = Lcg::new(seed ^ 0x00c4_ec4e_c4ec_4e00);
    mics.push(MicTruth {
        id: "check-1".into(),
        xyz_m: sample_air(&scene, &mut check_rng, (2.3, 2.8), (1.2, ly - 1.2), 1.05),
        role: PositionRole::Check,
    });
    mics.push(MicTruth {
        id: "check-2".into(),
        xyz_m: sample_air(
            &scene,
            &mut check_rng,
            (2.15, 2.65),
            (ly - 1.7, ly - 1.15),
            1.14,
        ),
        role: PositionRole::Check,
    });
    scene.mics = mics;
    scene
}

fn sample_air(
    scene: &SceneTruth,
    rng: &mut Lcg,
    x_range: (f64, f64),
    y_range: (f64, f64),
    z: f64,
) -> (f64, f64, f64) {
    for _ in 0..48 {
        let p = (
            rng.range(x_range.0, x_range.1),
            rng.range(y_range.0, y_range.1),
            z,
        );
        if point_in_air(scene, p) {
            return p;
        }
    }
    (1.55, scene.ly_m * 0.45, z)
}

fn point_in_air(scene: &SceneTruth, p: (f64, f64, f64)) -> bool {
    let Ok((room, _)) = voxelize(scene) else {
        return false;
    };
    let cell = cell_of(p.0, p.1, p.2, scene.dx_m, room.nx, room.ny, room.nz);
    room.is_air(cell.0, cell.1, cell.2)
}

pub fn voxelize(scene: &SceneTruth) -> Result<(GridScene, Vec<GridScene>)> {
    let (nx, ny, nz) = shoebox_grid(scene.lx_m, scene.ly_m, scene.lz_m, scene.dx_m)?;
    let mut solid = vec![false; nx * ny * nz];
    let idx = |i: usize, j: usize, k: usize| (i * ny + j) * nz + k;
    if scene.l_cut {
        let cut_x = (nx as f64 * 0.38).round() as usize;
        let cut_y = (ny as f64 * 0.36).round() as usize;
        for i in nx.saturating_sub(cut_x)..nx {
            for j in ny.saturating_sub(cut_y)..ny {
                for k in 0..nz {
                    solid[idx(i, j, k)] = true;
                }
            }
        }
    }
    for cab in &scene.cabinets {
        mark_box(&mut solid, nx, ny, nz, scene.dx_m, cab.origin_m, cab.size_m);
    }
    let mut per_speaker = Vec::new();
    for cab in &scene.cabinets {
        let source_cells = piston_cells(cab, scene.dx_m, nx, ny, nz, &solid)?;
        if source_cells.is_empty() {
            bail!("音箱 {} 没有可用活塞格子", cab.id);
        }
        per_speaker.push(GridScene {
            nx,
            ny,
            nz,
            dx_m: scene.dx_m,
            solid: solid.clone(),
            source_cells,
            mic_cell: (0, 0, 0),
        });
    }
    let room = GridScene {
        nx,
        ny,
        nz,
        dx_m: scene.dx_m,
        solid,
        source_cells: vec![],
        mic_cell: (0, 0, 0),
    };
    Ok((room, per_speaker))
}

fn mark_box(
    solid: &mut [bool],
    nx: usize,
    ny: usize,
    nz: usize,
    dx: f64,
    origin: (f64, f64, f64),
    size: (f64, f64, f64),
) {
    let i0 = (origin.0 / dx).floor() as isize;
    let j0 = (origin.1 / dx).floor() as isize;
    let k0 = (origin.2 / dx).floor() as isize;
    let i1 = ((origin.0 + size.0) / dx).ceil() as isize;
    let j1 = ((origin.1 + size.1) / dx).ceil() as isize;
    let k1 = ((origin.2 + size.2) / dx).ceil() as isize;
    for i in i0.max(0)..i1.min(nx as isize) {
        for j in j0.max(0)..j1.min(ny as isize) {
            for k in k0.max(0)..k1.min(nz as isize) {
                solid[(i as usize * ny + j as usize) * nz + k as usize] = true;
            }
        }
    }
}

fn piston_cells(
    cab: &Cabinet,
    dx: f64,
    nx: usize,
    ny: usize,
    nz: usize,
    solid: &[bool],
) -> Result<Vec<(usize, usize, usize)>> {
    let front_x = cab.origin_m.0 + cab.size_m.0 + 0.51 * dx;
    let y0 = cab.origin_m.1 + 0.15 * cab.size_m.1;
    let y1 = cab.origin_m.1 + 0.85 * cab.size_m.1;
    let z0 = cab.origin_m.2 + 0.15 * cab.size_m.2;
    let z1 = cab.origin_m.2 + 0.85 * cab.size_m.2;
    let mut cells = Vec::new();
    let j0 = (y0 / dx).floor() as usize;
    let j1 = (y1 / dx).ceil() as usize;
    let k0 = (z0 / dx).floor() as usize;
    let k1 = (z1 / dx).ceil() as usize;
    let i = ((front_x / dx).floor() as usize).min(nx - 1);
    for j in j0.min(ny - 1)..=j1.min(ny - 1) {
        for k in k0.min(nz - 1)..=k1.min(nz - 1) {
            let id = (i * ny + j) * nz + k;
            if !solid[id] {
                cells.push((i, j, k));
            }
        }
    }
    if cells.is_empty() {
        // 退到箱体前表面外侧最近的空气格
        let (i, j, k) = cell_of(
            cab.origin_m.0 + cab.size_m.0 + dx,
            cab.origin_m.1 + 0.5 * cab.size_m.1,
            cab.origin_m.2 + 0.5 * cab.size_m.2,
            dx,
            nx,
            ny,
            nz,
        );
        if solid[(i * ny + j) * nz + k] {
            bail!("活塞前方没有空气格");
        }
        cells.push((i, j, k));
    }
    Ok(cells)
}

pub fn render_solve_input(scene: &SceneTruth, duration_s: f64) -> Result<SolveInput> {
    let (_room, speakers) = voxelize(scene)?;
    let cfg = FdtdConfig {
        dx_m: scene.dx_m,
        fs_hz: FS_HZ,
        duration_s,
        absorption: scene.absorption,
        source_hz: 70.0,
    };
    let mut irs = vec![vec![Vec::new(); scene.cabinets.len()]; scene.mics.len()];
    for (s, grid) in speakers.iter().enumerate() {
        for (p, mic) in scene.mics.iter().enumerate() {
            let mut g = grid.clone();
            g.mic_cell = cell_of(
                mic.xyz_m.0,
                mic.xyz_m.1,
                mic.xyz_m.2,
                scene.dx_m,
                g.nx,
                g.ny,
                g.nz,
            );
            if g.solid[g.idx(g.mic_cell.0, g.mic_cell.1, g.mic_cell.2)] {
                bail!("麦克风 {} 落在固体格子里", mic.id);
            }
            irs[p][s] = simulate_ir(&g, &cfg, SourceDrive::Piston)?;
        }
    }
    Ok(SolveInput {
        speakers: scene
            .cabinets
            .iter()
            .map(|c| SpeakerSpec {
                id: c.id.clone(),
                usable_hz: (20.0, 150.0),
                is_sub: false,
            })
            .collect(),
        positions: scene
            .mics
            .iter()
            .map(|m| PositionSpec {
                id: m.id.clone(),
                role: m.role,
                weight: if m.role == PositionRole::Fit {
                    1.0
                } else {
                    0.0
                },
            })
            .collect(),
        irs,
        fs_hz: FS_HZ,
        system: SystemConfig {
            fs_hz: FS_HZ,
            crossover_hz: 200.0,
            n_inputs: scene.cabinets.len(),
        },
    })
}

pub fn registered_t0(scene: &SceneTruth, mic: &MicTruth) -> usize {
    let (nx, ny, nz) =
        shoebox_grid(scene.lx_m, scene.ly_m, scene.lz_m, scene.dx_m).unwrap_or((1, 1, 1));
    let mic_cell = cell_of(
        mic.xyz_m.0,
        mic.xyz_m.1,
        mic.xyz_m.2,
        scene.dx_m,
        nx,
        ny,
        nz,
    );
    let mic_c = crate::fdtd::cell_center(mic_cell.0, mic_cell.1, mic_cell.2, scene.dx_m);
    let mut best = f64::INFINITY;
    for cab in &scene.cabinets {
        let src = (
            cab.origin_m.0 + cab.size_m.0,
            cab.origin_m.1 + 0.5 * cab.size_m.1,
            cab.origin_m.2 + 0.5 * cab.size_m.2,
        );
        let src_cell = cell_of(src.0, src.1, src.2, scene.dx_m, nx, ny, nz);
        let src_c = crate::fdtd::cell_center(src_cell.0, src_cell.1, src_cell.2, scene.dx_m);
        let d = ((mic_c.0 - src_c.0).powi(2)
            + (mic_c.1 - src_c.1).powi(2)
            + (mic_c.2 - src_c.2).powi(2))
        .sqrt();
        best = best.min(d / scene.speed_m_s);
    }
    ((best * FS_HZ).round() as usize).saturating_add(576) // 脉冲延迟 12 ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solve_input::SolveInput;

    #[test]
    fn different_seeds_make_different_rooms() {
        let a = random_scene(1);
        let b = random_scene(2);
        let c = random_scene(3);
        assert_ne!(a.lx_m, b.lx_m);
        assert_ne!(b.lx_m, c.lx_m);
        assert!(a.l_cut && b.l_cut);
    }

    #[test]
    fn solver_sees_only_measurement_equivalent_input() {
        let scene = random_scene(7);
        let input = render_solve_input(&scene, 0.04).unwrap();
        input.validate().unwrap();
        let json = serde_json::to_string(&input).unwrap();
        assert!(!json.contains("absorption"));
        assert!(!json.contains("l_cut"));
        let _: SolveInput = serde_json::from_str(&json).unwrap();
        assert_eq!(input.speakers.len(), 2);
        assert_eq!(input.positions.len(), 6);
    }
}
