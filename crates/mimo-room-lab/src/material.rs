//! 局部反应边界：对每个空气/物品接触面施加向外的法向速度，不在麦位后处理。
use std::collections::BTreeMap;

use anyhow::{ensure, Result};
use serde::Serialize;

use crate::fdtd::{FdtdConfig, GridScene};
use crate::C_M_S;

/// 正入射能量吸收的低、高频极限；假设实数、正的端点反射系数。
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Material {
    pub alpha_low: f64,
    pub alpha_high: f64,
    pub knee_hz: f64,
}

impl Material {
    pub fn validate(self, fs: f64) -> Result<()> {
        ensure!(
            (0.0..=1.0).contains(&self.alpha_low)
                && (0.0..=1.0).contains(&self.alpha_high)
                && self.knee_hz > 0.0
                && self.knee_hz < fs / 2.0,
            "非法吸声材料 {self:?}"
        );
        Ok(())
    }
}

pub(crate) fn admittance(alpha: f64) -> f64 {
    let reflection = (1.0 - alpha).sqrt();
    (1.0 - reflection) / (1.0 + reflection)
}

#[derive(Clone, Debug)]
pub struct Surface {
    pub air: usize,
    pub material: Material,
}

struct Pole {
    mix: f64,
    direct: f64,
    memory_gain: f64,
    state: f64,
    velocity: f64,
}

impl Pole {
    fn memory(&self) -> f64 {
        self.memory_gain * self.state + self.direct * self.velocity
    }
}

/// 同一空气格的所有吸声面同时解，避免角落处的结果依赖遍历顺序。
#[derive(Default)]
pub(crate) struct Boundary {
    index: usize,
    courant: f64,
    direct: f64,
    poles: Vec<Pole>,
    old: f64,
}

impl Boundary {
    pub fn compile(grid: &GridScene, cfg: &FdtdConfig) -> Result<Vec<Self>> {
        let mut cells = BTreeMap::<usize, Self>::new();
        let courant = C_M_S / (cfg.fs_hz * cfg.dx_m);
        for face in &grid.surfaces {
            let m = face.material;
            m.validate(cfg.fs_hz)?;
            ensure!(
                grid.solid.get(face.air) == Some(&false),
                "吸声面的空气格非法"
            );
            let cell = cells.entry(face.air).or_default();
            cell.index = face.air;
            // 归一化导纳 Y(s)=Y∞+(Y0-Y∞)ω/(s+ω)，梯形积分，拐点预畸变。
            let high = admittance(m.alpha_high);
            let delta = admittance(m.alpha_low) - high;
            let k = (std::f64::consts::PI * m.knee_hz / cfg.fs_hz).tan();
            let mix = k / (1.0 + k);
            // 压力在格心，速度在物品表面。半格空气质量引入 Δp = Δ(ρcu)/(2·Courant)。
            // 消去表面压力后，储存 v=ρcu/Courant，迈步时在同一中点求解。
            let y = high + delta * mix;
            let direct = y / (courant + y);
            cell.courant = courant;
            cell.direct += courant * courant * direct;
            cell.poles.push(Pole {
                mix,
                direct,
                memory_gain: delta * (1.0 - mix) / (courant + y),
                state: 0.0,
                velocity: 0.0,
            });
        }
        Ok(cells.into_values().collect())
    }

    pub fn save(&mut self, p: &[f64]) {
        self.old = p[self.index];
    }

    pub fn update(&mut self, p: &mut [f64]) {
        let memory = self.courant.powi(2) * self.poles.iter().map(Pole::memory).sum::<f64>();
        let mid = (self.old + p[self.index] - memory) / (2.0 + self.direct);
        p[self.index] = 2.0 * mid - self.old;
        for f in &mut self.poles {
            let velocity_mid = f.direct * mid + f.memory();
            let wall_mid = mid - (velocity_mid - f.velocity);
            f.state += 2.0 * f.mix * (wall_mid - f.state);
            f.velocity = 2.0 * velocity_mid - f.velocity;
        }
    }
}

/// 刚性侧壁的一维管：用时间窗分离同一探头的直达波与首个反射波。
/// 端面 Y0=1/9、Y∞=2/3；独立连续模型给出反射功率，不读取滤波器状态。
pub(crate) fn tube_check() -> Result<Vec<(f64, f64, f64)>> {
    use crate::fdtd::{simulate_ir, SourceDrive};
    use num_complex::Complex64;
    let material = Material {
        alpha_low: 0.36,
        alpha_high: 0.96,
        knee_hz: 80.0,
    };
    let mut tube = GridScene {
        nx: 301,
        ny: 1,
        nz: 1,
        dx_m: 0.09,
        solid: vec![false; 301],
        source_cells: vec![(0, 0, 0)],
        mic_cell: (100, 0, 0),
        surfaces: vec![Surface { air: 299, material }],
    };
    tube.solid[300] = true;
    let cfg = FdtdConfig {
        dx_m: tube.dx_m,
        duration_s: 0.18,
        source_hz: 110.0,
        ..Default::default()
    };
    let rec = simulate_ir(&tube, &cfg, SourceDrive::Point)?;
    let (incident, reflected) = rec.split_at(rec.len() / 2);
    let mut result = Vec::new();
    for hz in [50.0, 130.0] {
        let power = |samples: &[f64]| {
            samples
                .iter()
                .enumerate()
                .map(|(n, &p)| {
                    Complex64::from_polar(p, -std::f64::consts::TAU * hz * n as f64 / cfg.fs_hz)
                })
                .sum::<Complex64>()
                .norm_sqr()
        };
        let measured = 1.0 - power(reflected) / power(incident);
        let y = 2.0 / 3.0 + (1.0 / 9.0 - 2.0 / 3.0) / Complex64::new(1.0, hz / 80.0);
        let expected = 1.0 - ((1.0 - y) / (1.0 + y)).norm_sqr();
        ensure!(measured.is_finite(), "管内反射能量无效");
        result.push((hz, measured, expected));
    }
    Ok(result)
}

#[test]
fn tube_matches_continuous_reflection() {
    for (hz, measured, expected) in tube_check().unwrap() {
        assert!(
            (measured - expected).abs() < 0.02,
            "{hz}: {measured} vs {expected}"
        );
    }
}
