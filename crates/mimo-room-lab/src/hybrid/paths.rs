//! 有限矩形面镜像法。镜像只给出候选，逐段与全部实体相交检测后才计入声压。
use crate::{
    material::{admittance, Material},
    scene::{Bounds, SceneTruth},
    C_M_S,
};
use anyhow::Result;
use num_complex::Complex64 as Cx;
use std::f64::consts::TAU;

pub(super) type Point = [f64; 3];
const EPS: f64 = 1e-8;
const RIGID: Material = Material {
    alpha_low: 0.,
    alpha_high: 0.,
    knee_hz: 100.,
};

fn distance(a: Point, b: Point) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).powi(2))
        .sum::<f64>()
        .sqrt()
}

#[derive(Clone, Copy)]
struct Block {
    lo: Point,
    hi: Point,
}

impl Block {
    // 开区间：允许射线在反射面终止，不允许穿过实体。
    fn blocks(self, a: Point, b: Point) -> bool {
        let (mut near, mut far) = (0_f64, 1_f64);
        for i in 0..3 {
            let d = b[i] - a[i];
            if d.abs() < EPS {
                if a[i] <= self.lo[i] + EPS || a[i] >= self.hi[i] - EPS {
                    return false;
                }
            } else {
                let t0 = (self.lo[i] - a[i]) / d;
                let t1 = (self.hi[i] - a[i]) / d;
                near = near.max(t0.min(t1));
                far = far.min(t0.max(t1));
            }
        }
        near + EPS < far
    }
}

#[derive(Clone, Copy)]
struct Patch {
    block: Block,
    axis: usize,
    plane: f64,
    normal: f64,
    material: Material,
}

impl Patch {
    fn mirror(&self, mut p: Point) -> Point {
        p[self.axis] = 2. * self.plane - p[self.axis];
        p
    }
    fn hit(&self, image: Point, end: Point) -> Option<Point> {
        let i = self.axis;
        if (end[i] - self.plane) * self.normal <= EPS
            || (image[i] - self.plane) * self.normal >= -EPS
        {
            return None;
        }
        let t = (self.plane - end[i]) / (image[i] - end[i]);
        let x: Point = std::array::from_fn(|k| end[k] + t * (image[k] - end[k]));
        // 有限面边缘的镜面反射不唯一，不重复计数。
        (0..3)
            .all(|k| k == i || (x[k] > self.block.lo[k] + EPS && x[k] < self.block.hi[k] - EPS))
            .then_some(x)
    }
}

fn reflection(m: Material, cos: f64, f: f64) -> Cx {
    let high = admittance(m.alpha_high);
    let y = high + (admittance(m.alpha_low) - high) / Cx::new(1., f / m.knee_hz);
    (cos - y) / (cos + y)
}

pub(super) struct Ray {
    pub length: f64,
    cos_axis: f64,
    bounces: Vec<(Material, f64)>,
}

impl Ray {
    pub fn response(&self, f: f64) -> Cx {
        // 等效高音单元为 σ=9 mm 高斯孔径，背半球附加平滑遮蔽。
        let k = TAU * f / C_M_S;
        let sin2 = (1. - self.cos_axis * self.cos_axis).max(0.);
        let beam = (-0.5 * (k * 0.009).powi(2) * sin2).exp()
            / (1. + (-self.cos_axis).max(0.) * (f / 700.).powi(2));
        let mut h = Cx::from_polar(beam / self.length, -k * self.length);
        for &(m, cos) in &self.bounces {
            h *= reflection(m, cos, f);
        }
        h
    }
}

#[derive(Default)]
pub(super) struct Geometry {
    solids: Vec<Block>,
    patches: Vec<Patch>,
}

impl Geometry {
    pub fn new(scene: &SceneTruth, dims: [usize; 3]) -> Result<Self> {
        let mut geometry = Self::default();
        let mut add = |bounds: Bounds, materials: [Material; 3], outer: bool| {
            let block = Block {
                lo: bounds.lo.map(|v| v as f64 * scene.dx_m),
                hi: bounds.hi.map(|v| v as f64 * scene.dx_m),
            };
            if !outer {
                geometry.solids.push(block);
            }
            for (axis, material) in materials.into_iter().enumerate() {
                for (plane, sign) in [(block.lo[axis], -1.), (block.hi[axis], 1.)] {
                    geometry.patches.push(Patch {
                        block,
                        axis,
                        plane,
                        normal: if outer { -sign } else { sign },
                        material,
                    });
                }
            }
        };
        let wall = Material {
            alpha_low: scene.absorption,
            alpha_high: scene.absorption,
            ..RIGID
        };
        add(
            Bounds {
                lo: [0; 3],
                hi: dims,
            },
            [wall; 3],
            true,
        );
        if scene.l_cut {
            add(Bounds::cut(dims), [RIGID; 3], false);
        }
        for c in &scene.cabinets {
            add(Bounds::new(c.origin_m, c.size_m, scene)?, [RIGID; 3], false);
        }
        for obj in &scene.objects {
            add(
                Bounds::new(obj.origin_m, obj.size_m, scene)?,
                obj.faces,
                false,
            );
        }
        Ok(geometry)
    }

    fn path(
        &self,
        source: Point,
        axis: Option<(usize, bool)>,
        mic: Point,
        patches: &[Patch],
    ) -> Option<Ray> {
        let mut images = [source; 2];
        let mut image = source;
        for (p, patch) in patches.iter().enumerate() {
            image = patch.mirror(image);
            images[p] = image;
        }
        let mut end = mic;
        let mut bounces = Vec::with_capacity(patches.len());
        let mut length = 0.;
        for (p, patch) in patches.iter().enumerate().rev() {
            let hit = patch.hit(images[p], end)?;
            if self.solids.iter().any(|b| b.blocks(hit, end)) {
                return None;
            }
            let d = distance(hit, end);
            if d < EPS {
                return None;
            }
            bounces.push((
                patch.material,
                (hit[patch.axis] - end[patch.axis]).abs() / d,
            ));
            length += d;
            end = hit;
        }
        let first = distance(source, end);
        if first < EPS || self.solids.iter().any(|b| b.blocks(source, end)) {
            return None;
        }
        let cos_axis = axis.map_or(1., |(i, positive)| {
            (end[i] - source[i]) / first * if positive { 1. } else { -1. }
        });
        Some(Ray {
            length: length + first,
            cos_axis,
            bounces,
        })
    }

    pub fn rays(&self, source: Point, axis: Option<(usize, bool)>, mic: Point) -> Vec<Ray> {
        let mut out = Vec::new();
        out.extend(self.path(source, axis, mic, &[]));
        for &a in &self.patches {
            out.extend(self.path(source, axis, mic, &[a]));
            for &b in &self.patches {
                if a.axis != b.axis || (a.plane - b.plane).abs() > EPS {
                    out.extend(self.path(source, axis, mic, &[a, b]));
                }
            }
        }
        out
    }
}

pub(super) fn checks() -> Result<Vec<crate::report::CheckItem>> {
    use super::check;
    use khaen_room_sim::{
        ism::arrivals,
        room::{Position, RoomModel, SurfaceReflections},
    };
    let mut scene = crate::scene::random_scene(1);
    scene.cabinets.clear();
    scene.l_cut = false;
    scene.dx_m = 0.1;
    scene.absorption = 0.;
    let mut geom = Geometry::new(&scene, [43, 37, 26])?;
    let s = [0.83, 1.16, 1.21];
    let m = [2.97, 2.11, 1.03];
    let mut paths = geom.rays(s, None, m);
    let room = RoomModel::new(
        4.3,
        3.7,
        2.6,
        C_M_S,
        SurfaceReflections::new(1., 1., 1., 1., 1., 1.),
    );
    let pos = |x: Point| Position::new(x[0], x[1], x[2]);
    // 库按每轴阶数枚举；这里保留三轴总阶数不超过 2 的子集。
    let mut reference: Vec<_> = arrivals(&room, pos(s), pos(m), 2, 1.)
        .into_iter()
        .enumerate()
        .filter(|(i, _)| {
            (i / 25).abs_diff(2) + ((i / 5) % 5).abs_diff(2) + (i % 5).abs_diff(2) <= 2
        })
        .map(|(_, a)| a)
        .collect();
    reference.sort_by(|a, b| a.delay_seconds.total_cmp(&b.delay_seconds));
    paths.sort_by(|a, b| a.length.total_cmp(&b.length));
    let agree = paths.len() == 25
        && reference.len() == 25
        && paths.iter().zip(&reference).all(|(r, a)| {
            (r.length / C_M_S - a.delay_seconds).abs() < 1e-10
                && (r.response(4000.).norm() - a.amplitude).abs() < 1e-9
        });
    let axis = Some((0, true));
    let on = geom.path(s, axis, [1.83, 1.16, 1.21], &[]).unwrap();
    let side = geom.path(s, axis, [0.83, 2.16, 1.21], &[]).unwrap();
    let ratio = side.response(10000.).norm() / on.response(10000.).norm();
    geom.solids.push(Block {
        lo: [1.25, 0.9, 0.9],
        hi: [1.45, 1.4, 1.4],
    });
    let blocked = geom.path(s, axis, [1.83, 1.16, 1.21], &[]).is_none()
        && geom.path(s, axis, [0.83, 2.16, 1.21], &[]).is_some();
    let material = Material {
        alpha_low: 0.36,
        alpha_high: 0.96,
        knee_hz: 80.,
    };
    let y = 1. / 9. + (2. / 3. - 1. / 9.) * Cx::new(0.5, 0.5);
    let expected = (0.5 - y) / (0.5 + y);
    let error = (reflection(material, 0.5, 80.) - expected).norm();
    Ok(vec![
        check(
            "image_paths",
            agree,
            format!("paths={} reference={}", paths.len(), reference.len()),
        ),
        check(
            "off_axis",
            ratio < 0.5 && (on.response(10000.).norm() - 1.).abs() < 1e-10,
            format!("side/on at 10 kHz={ratio:.4}"),
        ),
        check(
            "occlusion",
            blocked,
            format!("blocked_only_intersection={blocked}"),
        ),
        check(
            "angle_absorption",
            error < 1e-10,
            format!("60deg, 80 Hz complex error={error:.3e}"),
        ),
    ])
}
