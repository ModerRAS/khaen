//! 线性代数小工具：FFT 封装、实数 FIR 频域评估、CGLS 迭代求解器。

use std::sync::Arc;

pub use num_complex::Complex;
use rustfft::FftPlanner;

pub type Cx = Complex<f64>;

/// rustfft 封装（正向/逆向；逆向含 1/N）。
pub struct Fft {
    n: usize,
    fwd: Arc<dyn rustfft::Fft<f64>>,
    inv: Arc<dyn rustfft::Fft<f64>>,
}

impl Fft {
    pub fn new(n: usize) -> Self {
        let mut planner = FftPlanner::<f64>::new();
        Self {
            n,
            fwd: planner.plan_fft_forward(n),
            inv: planner.plan_fft_inverse(n),
        }
    }
    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn forward(&self, a: &mut [Cx]) {
        self.fwd.process(a);
    }
    pub fn inverse(&self, a: &mut [Cx]) {
        self.inv.process(a);
        let s = 1.0 / self.n as f64;
        for v in a.iter_mut() {
            v.re *= s;
            v.im *= s;
        }
    }
    /// 实输入（补零到 n）→ 半谱 0..=n/2。
    pub fn rfft(&self, x: &[f64]) -> Vec<Cx> {
        let mut a = vec![Cx::new(0.0, 0.0); self.n];
        for (i, v) in x.iter().take(self.n).enumerate() {
            a[i].re = *v;
        }
        self.forward(&mut a);
        a[..=self.n / 2].to_vec()
    }
    /// 半谱（长度 <= n/2+1）→ 实输出长度 n（补共轭对称）。
    pub fn irfft(&self, half: &[Cx]) -> Vec<f64> {
        let mut a = vec![Cx::new(0.0, 0.0); self.n];
        let h = half.len().min(self.n / 2 + 1);
        for k in 0..h {
            a[k] = half[k];
        }
        for k in 1..h {
            let mirror = self.n - k;
            if mirror != k && mirror < self.n {
                a[mirror] = half[k].conj();
            }
        }
        self.inverse(&mut a);
        a.iter().map(|v| v.re).collect()
    }
}

/// 实数 FIR 的频域响应，落在与 `fft` 同长的 48 kHz 设计网格上（bins 0..=n/2）。
///
/// 语义：`taps` 以 `fft.len()` 对应的低速率采样，响应 = Σ_t taps[t] e^{-j2π f t / fs_taps}；
/// 超出该低速率 Nyquist 的 bin 记 0（不可表示，且实际链路由 LR4 低通与重采样器限制）。
pub fn fir_response(taps: &[f64], fft: &Fft, out_bins: usize) -> Vec<Cx> {
    let half = fft.rfft(taps);
    let mut out = vec![Cx::new(0.0, 0.0); out_bins];
    for (k, v) in half.iter().enumerate().take(out_bins) {
        out[k] = *v;
    }
    out
}

/// CGLS 选项。`damping` 是 Tikhonov 系数 λ（目标 min ||Ax-b||² + λ||x||²）。
#[derive(Clone, Debug)]
pub struct CglsOptions {
    pub max_iterations: usize,
    pub tolerance: f64,
    pub damping: f64,
}

impl Default for CglsOptions {
    fn default() -> Self {
        Self {
            max_iterations: 120,
            tolerance: 1e-5,
            damping: 0.0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CglsResult {
    pub x: Vec<f64>,
    pub iterations: usize,
    pub rel_residual: f64,
    pub converged: bool,
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn norm(a: &[f64]) -> f64 {
    dot(a, a).sqrt()
}

/// 实数 CGLS：解 min_x ||A x - b||² + λ||x||²（x 初值 0）。
///
/// `apply_a` 把 R^n 映到 R^m；`apply_adj` 是 A^T（必须精确，测试用点积校验）。
pub fn cgls<FA, FG>(
    n: usize,
    apply_a: FA,
    apply_adj: FG,
    b: &[f64],
    opts: &CglsOptions,
) -> CglsResult
where
    FA: Fn(&[f64], &mut [f64]),
    FG: Fn(&[f64], &mut [f64]),
{
    let m = b.len();
    let mut x = vec![0.0f64; n];
    let mut r = b.to_vec();
    let mut s = vec![0.0f64; n];
    apply_adj(&r, &mut s);
    if opts.damping > 0.0 {
        // x 初值 0，无阻尼项
    }
    let mut p = s.clone();
    let mut gamma = dot(&s, &s);
    let b_norm = norm(b).max(1e-300);
    let s0_norm = gamma.sqrt().max(1e-300);
    let mut q = vec![0.0f64; m];
    let mut iterations = 0usize;
    let mut converged = false;
    if gamma <= 1e-300 {
        return CglsResult {
            x,
            iterations: 0,
            rel_residual: norm(&r) / b_norm,
            converged: true,
        };
    }
    for it in 0..opts.max_iterations {
        iterations = it + 1;
        apply_a(&p, &mut q);
        let denom = dot(&q, &q) + opts.damping * dot(&p, &p);
        if denom <= 1e-300 {
            break;
        }
        let alpha = gamma / denom;
        for i in 0..n {
            x[i] += alpha * p[i];
        }
        for i in 0..m {
            r[i] -= alpha * q[i];
        }
        apply_adj(&r, &mut s);
        if opts.damping > 0.0 {
            for i in 0..n {
                s[i] -= opts.damping * x[i];
            }
        }
        // 收敛判据：正规方程梯度 ||A^T r - λx|| 相对初值足够小（阻尼问题的残差不会到 0）；
        // 无阻尼时等价于相对残差。
        let s_norm = norm(&s);
        if s_norm <= opts.tolerance * s0_norm {
            converged = true;
            break;
        }
        let rel = norm(&r) / b_norm;
        if opts.damping == 0.0 && rel <= opts.tolerance {
            converged = true;
            break;
        }
        let gamma_new = dot(&s, &s);
        if gamma_new <= 1e-300 {
            break;
        }
        let beta = gamma_new / gamma;
        for i in 0..n {
            p[i] = s[i] + beta * p[i];
        }
        gamma = gamma_new;
    }
    let rel_residual = norm(&r) / b_norm;
    CglsResult {
        x,
        iterations,
        rel_residual,
        converged: converged || rel_residual <= opts.tolerance,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_roundtrip_and_parseval() {
        let fft = Fft::new(64);
        let x: Vec<f64> = (0..40).map(|i| ((i as f64) * 0.37).sin()).collect();
        let half = fft.rfft(&x);
        let y = fft.irfft(&half);
        for i in 0..x.len() {
            assert!((x[i] - y[i]).abs() < 1e-9, "roundtrip {i}");
        }
        assert!(y[x.len()..].iter().all(|v| v.abs() < 1e-9));
    }

    #[test]
    fn cgls_solves_weighted_least_squares_and_adjoint_matches() {
        // A: 4x3 matrix, 测试最小二乘收敛 + 伴随算子一致性。
        let a = [
            1.0, 2.0, 0.0, //
            0.0, 1.0, 1.0, //
            2.0, 0.0, 1.0, //
            1.0, 1.0, 1.0,
        ];
        let n = 3usize;
        let m = 4usize;
        let b = [1.0, 2.0, 3.0, 1.0];
        let apply_a = |x: &[f64], out: &mut [f64]| {
            for r in 0..m {
                out[r] = (0..n).map(|c| a[r * n + c] * x[c]).sum();
            }
        };
        let apply_adj = |r: &[f64], out: &mut [f64]| {
            for c in 0..n {
                out[c] = (0..m).map(|row| a[row * n + c] * r[row]).sum();
            }
        };
        // 点积校验：<Ax, r> == <x, A^T r>
        let x = [0.3, -0.7, 1.1];
        let r = [0.4, 0.2, -0.5, 0.9];
        let mut ax = vec![0.0; m];
        apply_a(&x, &mut ax);
        let mut atr = vec![0.0; n];
        apply_adj(&r, &mut atr);
        let lhs: f64 = ax.iter().zip(r.iter()).map(|(u, v)| u * v).sum();
        let rhs: f64 = x.iter().zip(atr.iter()).map(|(u, v)| u * v).sum();
        assert!((lhs - rhs).abs() < 1e-12);
        // 正规方程解：x = (A^T A + λI)^{-1} A^T b，用高斯消元对照。
        let mut ata = [[0.0f64; 3]; 3];
        let mut atb = [0.0f64; 3];
        for i in 0..n {
            for j in 0..n {
                ata[i][j] = (0..m).map(|row| a[row * n + i] * a[row * n + j]).sum();
            }
            atb[i] = (0..m).map(|row| a[row * n + i] * b[row]).sum();
        }
        let lambda = 0.1;
        for i in 0..n {
            ata[i][i] += lambda;
        }
        let exact = solve3(ata, atb);
        let res = cgls(
            n,
            apply_a,
            apply_adj,
            &b,
            &CglsOptions {
                max_iterations: 100,
                tolerance: 1e-10,
                damping: lambda,
            },
        );
        assert!(res.converged, "rel_residual={}", res.rel_residual);
        for i in 0..n {
            assert!(
                (res.x[i] - exact[i]).abs() < 1e-7,
                "x[{i}] {} vs {}",
                res.x[i],
                exact[i]
            );
        }
    }

    fn solve3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> [f64; 3] {
        for col in 0..3 {
            let mut piv = col;
            for r in col + 1..3 {
                if a[r][col].abs() > a[piv][col].abs() {
                    piv = r;
                }
            }
            a.swap(col, piv);
            b.swap(col, piv);
            for r in col + 1..3 {
                let f = a[r][col] / a[col][col];
                for c in col..3 {
                    a[r][c] -= f * a[col][c];
                }
                b[r] -= f * b[col];
            }
        }
        let mut x = [0.0; 3];
        for i in (0..3).rev() {
            let mut s = b[i];
            for c in i + 1..3 {
                s -= a[i][c] * x[c];
            }
            x[i] = s / a[i][i];
        }
        x
    }
}
