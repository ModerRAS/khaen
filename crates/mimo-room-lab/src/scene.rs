//! 随机非标准房间。真值留在这里，导出时只给测量等价输入。

use anyhow::{bail, ensure, Result};
use serde::Serialize;

use crate::fdtd::{cell_of, shoebox_grid, simulate_mics, FdtdConfig, GridScene, SourceDrive};
use crate::material::{Material, Surface};
use crate::solve_input::{PositionRole, PositionSpec, SolveInput, SpeakerSpec, SystemConfig};
use crate::{C_M_S, FS_HZ};

#[derive(Clone, Copy, Debug, Serialize)]
pub enum Face {
    Right,
    Left,
    Front,
    Back,
    Up,
    Down,
}

impl Face {
    pub(crate) fn axis(self) -> (usize, bool) {
        match self {
            Self::Right => (0, true),
            Self::Left => (0, false),
            Self::Front => (1, true),
            Self::Back => (1, false),
            Self::Up => (2, true),
            Self::Down => (2, false),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Cabinet {
    pub id: String,
    pub origin_m: (f64, f64, f64),
    pub size_m: (f64, f64, f64),
    /// None 只保留给第一轮历史夹具；第二轮强制选择障板面。
    pub face: Option<Face>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Object {
    pub id: String,
    pub origin_m: (f64, f64, f64),
    pub size_m: (f64, f64, f64),
    /// 各对相反面的材料，按面法线所在的 X/Y/Z 轴排列。
    pub faces: [Material; 3],
}

#[derive(Clone, Debug, Serialize)]
pub struct MicTruth {
    pub id: String,
    pub xyz_m: (f64, f64, f64),
    pub role: PositionRole,
}

#[derive(Clone, Debug, Serialize)]
pub struct SceneTruth {
    pub seed: u64,
    pub lx_m: f64,
    pub ly_m: f64,
    pub lz_m: f64,
    pub l_cut: bool,
    pub dx_m: f64,
    pub absorption: f64,
    pub cabinets: Vec<Cabinet>,
    pub objects: Vec<Object>,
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
            face: None,
        },
        Cabinet {
            id: "SpkB".into(),
            origin_m: (0.28, ly - rng.range(0.70, 1.05), 0.18),
            size_m: (0.28, 0.22, 0.36),
            face: None,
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
        objects: Vec::new(),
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

/// 固定第一轮的房间和座位。物品单独抽样，材料系数为合成假设。
pub fn furnished_scene(seed: u64) -> SceneTruth {
    let mut scene = random_scene(seed);
    let mut rng = Lcg::new(seed ^ 0x853c_49e6_748f_ea9b);
    let fabric = Material {
        alpha_low: rng.range(0.06, 0.18),
        alpha_high: rng.range(0.45, 0.8),
        knee_hz: rng.range(65.0, 115.0),
    };
    let wood = Material {
        alpha_low: 0.11,
        alpha_high: 0.05,
        knee_hz: 95.0,
    };
    scene.objects.push(Object {
        id: "seat".into(),
        origin_m: (1.45, 0.65, 0.0),
        size_m: (
            rng.range(0.62, 0.94),
            rng.range(0.85, 1.43).min(0.60 * scene.ly_m - 0.65),
            rng.range(0.39, 0.55),
        ),
        faces: [fabric, wood, fabric],
    });
    if rng.next_f64() < 0.75 {
        scene.objects.push(Object {
            id: "shelf".into(),
            origin_m: (0.90, scene.ly_m - 0.44, 0.0),
            size_m: (rng.range(0.42, 0.82), 0.35, rng.range(1.2, 2.1)),
            faces: [wood, fabric, wood],
        });
    }
    scene.cabinets[0].face = Some(if rng.next_f64() < 0.5 {
        Face::Front
    } else {
        Face::Right
    });
    scene.cabinets[1].face = Some(if rng.next_f64() < 0.5 {
        Face::Back
    } else {
        Face::Right
    });
    if rng.next_f64() < 0.5 {
        scene.cabinets.push(Cabinet {
            id: "SpkC".into(),
            origin_m: (scene.lx_m - 0.55, 0.32, 0.18),
            size_m: (0.28, 0.22, 0.36),
            face: Some(Face::Left),
        });
    }
    // 同一格不是独立的留出测量。仅在生成时按固定顺序选邻格，不根据声学成绩移动。
    if let Ok((room, _)) = voxelize(&scene) {
        let mut occupied = std::collections::HashSet::new();
        for mic in &mut scene.mics {
            let (x, y, z) = mic.xyz_m;
            let (i, j, k) = cell_of(x, y, z, room.dx_m, room.nx, room.ny, room.nz);
            if room.is_air(i, j, k) && occupied.insert((i, j, k)) {
                continue;
            }
            for (a, b) in [
                (i - 1, j),
                (i + 1, j),
                (i, j - 1),
                (i, j + 1),
                (i - 1, j - 1),
                (i - 1, j + 1),
            ] {
                if room.is_air(a, b, k) && occupied.insert((a, b, k)) {
                    mic.xyz_m = crate::fdtd::cell_center(a, b, k, room.dx_m);
                    break;
                }
            }
        }
    }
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
    ensure!(scene.speed_m_s == C_M_S, "当前声速仅支持 {C_M_S} m/s");
    let (nx, ny, nz) = shoebox_grid(scene.lx_m, scene.ly_m, scene.lz_m, scene.dx_m)?;
    let mut solid = vec![false; nx * ny * nz];
    let idx = |i: usize, j: usize, k: usize| (i * ny + j) * nz + k;
    if scene.l_cut {
        let cut = Bounds::cut([nx, ny, nz]);
        for i in cut.lo[0]..nx {
            for j in cut.lo[1]..ny {
                for k in 0..nz {
                    solid[idx(i, j, k)] = true;
                }
            }
        }
    }
    let dims = [nx, ny, nz];
    for cab in &scene.cabinets {
        let bounds = Bounds::new(cab.origin_m, cab.size_m, scene)?;
        bounds.mark(&mut solid, dims, &cab.id)?;
    }
    let mut objects = Vec::new();
    for obj in &scene.objects {
        for face in obj.faces {
            face.validate(FS_HZ)?;
        }
        let bounds = Bounds::new(obj.origin_m, obj.size_m, scene)?;
        bounds.mark(&mut solid, dims, &obj.id)?;
        objects.push((bounds, obj));
    }
    let mut surfaces = Vec::new();
    for (bounds, obj) in objects {
        for axis in 0..3 {
            for positive in [false, true] {
                for cell in bounds.outside(axis, positive, dims) {
                    let air = idx(cell[0], cell[1], cell[2]);
                    if !solid[air] {
                        surfaces.push(Surface {
                            air,
                            material: obj.faces[axis],
                        });
                    }
                }
            }
        }
    }
    let mut per_speaker = Vec::new();
    for cab in &scene.cabinets {
        let source_cells = if let Some(face) = cab.face {
            let bounds = Bounds::new(cab.origin_m, cab.size_m, scene)?;
            let (axis, positive) = face.axis();
            // 以障板中心为原点的椭圆孔径。阻塞时拒绝场景，不把单元移到另一面。
            let cells: Vec<_> = bounds
                .outside(axis, positive, dims)
                .into_iter()
                .filter(|c| {
                    (0..3)
                        .filter(|&a| a != axis)
                        .map(|a| {
                            let size = (bounds.hi[a] - bounds.lo[a]) as f64;
                            let distance = (c[a] - bounds.lo[a]) as f64 + 0.5 - size / 2.0;
                            (distance / (0.43 * size)).powi(2)
                        })
                        .sum::<f64>()
                        <= 1.0
                })
                .map(|[i, j, k]| (i, j, k))
                .collect();
            ensure!(
                cells.len() >= 2 && cells.iter().all(|&(i, j, k)| !solid[idx(i, j, k)]),
                "音箱 {} 的活塞被遮挡或网格太粗",
                cab.id
            );
            cells
        } else {
            legacy_piston_cells(cab, scene.dx_m, nx, ny, nz, &solid)?
        };
        if source_cells.is_empty() {
            bail!("音箱 {} 没有可用活塞格子", cab.id);
        }
        per_speaker.push(GridScene {
            nx,
            ny,
            nz,
            dx_m: scene.dx_m,
            solid: solid.clone(),
            surfaces: surfaces.clone(),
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
        surfaces,
        source_cells: vec![],
        mic_cell: (0, 0, 0),
    };
    Ok((room, per_speaker))
}

pub(crate) struct Bounds {
    pub lo: [usize; 3],
    pub hi: [usize; 3],
}

impl Bounds {
    pub(crate) fn cut(hi: [usize; 3]) -> Self {
        let lo = [
            hi[0] - (hi[0] as f64 * 0.38).round() as usize,
            hi[1] - (hi[1] as f64 * 0.36).round() as usize,
            0,
        ];
        Self { lo, hi }
    }
    pub(crate) fn new(
        origin: (f64, f64, f64),
        size: (f64, f64, f64),
        scene: &SceneTruth,
    ) -> Result<Self> {
        let starts = [origin.0, origin.1, origin.2];
        let sizes = [size.0, size.1, size.2];
        let limits = [scene.lx_m, scene.ly_m, scene.lz_m];
        let mut bounds = Self {
            lo: [0; 3],
            hi: [0; 3],
        };
        for a in 0..3 {
            let end = starts[a] + sizes[a];
            ensure!(
                starts[a] >= 0.0 && sizes[a] > 0.0 && end <= limits[a],
                "箱体尺寸非法或越界"
            );
            bounds.lo[a] = (starts[a] / scene.dx_m).floor() as usize;
            bounds.hi[a] = (end / scene.dx_m)
                .ceil()
                .min((limits[a] / scene.dx_m).round()) as usize;
            ensure!(bounds.lo[a] < bounds.hi[a], "箱体不在有效网格中");
        }
        Ok(bounds)
    }

    fn mark(&self, solid: &mut [bool], dims: [usize; 3], id: &str) -> Result<()> {
        for i in self.lo[0]..self.hi[0] {
            for j in self.lo[1]..self.hi[1] {
                for k in self.lo[2]..self.hi[2] {
                    let index = (i * dims[1] + j) * dims[2] + k;
                    ensure!(!solid[index], "{id} 和墙或已有物体在网格中重叠");
                    solid[index] = true;
                }
            }
        }
        Ok(())
    }

    fn outside(&self, axis: usize, positive: bool, dims: [usize; 3]) -> Vec<[usize; 3]> {
        let mut cells = Vec::new();
        if (positive && self.hi[axis] == dims[axis]) || (!positive && self.lo[axis] == 0) {
            return cells;
        }
        let u = (axis + 1) % 3;
        let v = (axis + 2) % 3;
        let mut cell = [0; 3];
        cell[axis] = if positive {
            self.hi[axis]
        } else {
            self.lo[axis] - 1
        };
        for a in self.lo[u]..self.hi[u] {
            for b in self.lo[v]..self.hi[v] {
                cell[u] = a;
                cell[v] = b;
                cells.push(cell);
            }
        }
        cells
    }
}

fn legacy_piston_cells(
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

pub(crate) fn probe_cells(
    scene: &SceneTruth,
    room: &GridScene,
) -> Result<Vec<(usize, usize, usize)>> {
    let mut probes = Vec::new();
    for mic in &scene.mics {
        let (x, y, z) = mic.xyz_m;
        ensure!(
            (0.0..scene.lx_m).contains(&x)
                && (0.0..scene.ly_m).contains(&y)
                && (0.0..scene.lz_m).contains(&z),
            "麦克风 {} 越界",
            mic.id
        );
        let cell = cell_of(x, y, z, scene.dx_m, room.nx, room.ny, room.nz);
        ensure!(
            room.is_air(cell.0, cell.1, cell.2),
            "麦克风 {} 落在固体格子里",
            mic.id
        );
        if scene.cabinets.iter().any(|c| c.face.is_some()) {
            ensure!(
                !probes.contains(&cell),
                "麦克风 {} 与其他麦位共用网格",
                mic.id
            );
        }
        probes.push(cell);
    }
    Ok(probes)
}

pub fn render_solve_input(scene: &SceneTruth, duration_s: f64) -> Result<SolveInput> {
    let (room, speakers) = voxelize(scene)?;
    let probes = probe_cells(scene, &room)?;
    let cfg = FdtdConfig {
        dx_m: scene.dx_m,
        fs_hz: FS_HZ,
        duration_s,
        absorption: scene.absorption,
        source_hz: 70.0,
    };
    let mut irs = vec![vec![Vec::new(); scene.cabinets.len()]; scene.mics.len()];
    for (s, grid) in speakers.iter().enumerate() {
        let traces = simulate_mics(grid, &cfg, SourceDrive::Piston, &probes)?;
        for (row, trace) in irs.iter_mut().zip(traces) {
            row[s] = trace;
        }
    }
    Ok(measurements(scene, irs))
}

pub(crate) fn measurements(scene: &SceneTruth, irs: Vec<Vec<Vec<f64>>>) -> SolveInput {
    SolveInput {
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
    }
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
