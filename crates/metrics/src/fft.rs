//! 实数 FFT 的薄封装：把 `realfft` 的 plan 生命周期固定在结构体里，便于复用与测试。
//!
//! 为什么不用 `arc<dyn RealToComplex<f64>>` 直接裸用：每次调用重建 plan 在 N=2^19
//! （实测频点网格 262144）上要几毫秒，指标函数会被调用上千次；这里把 plan 存起来。

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

/// 不小于 `n` 的最小 2 的幂（`n = 0` 时返回 1）。
pub fn next_pow2(n: usize) -> usize {
    if n <= 1 {
        1
    } else {
        n.next_power_of_two()
    }
}

/// 实数前向 FFT 的可复用 plan。
pub struct RfftPlan {
    /// 变换长度（输入样本数）。
    pub len: usize,
    /// 输出半谱长度 `len / 2 + 1`。
    pub bins: usize,
    inner: std::sync::Arc<dyn RealToComplex<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl RfftPlan {
    /// 建一个长度 `len` 的前向 plan；`len` 必须 >= 1。
    pub fn new(len: usize) -> Self {
        let mut planner = RealFftPlanner::<f64>::new();
        let inner = planner.plan_fft_forward(len.max(1));
        let scratch = vec![Complex::new(0.0, 0.0); inner.get_scratch_len()];
        Self {
            len: len.max(1),
            bins: len.max(1) / 2 + 1,
            inner,
            scratch,
        }
    }

    /// 对 `input` 做前向 FFT，结果写进 `output`（长度必须 = `self.bins`）。
    ///
    /// `input` 可以短于 `len`（等价于补零），也可以长于 `len`（截断），
    /// 与 numpy 的 `np.fft.rfft(x, n)` 语义一致 —— 带限 FIR 与 `_fir_spectrum` 都靠这个。
    pub fn process(&self, input: &[f64], output: &mut [Complex<f64>]) {
        let mut buffer = vec![0.0f64; self.len];
        let take = input.len().min(self.len);
        buffer[..take].copy_from_slice(&input[..take]);
        let mut scratch = self.scratch.clone();
        // INVARIANT: 缓冲区与输出长度由本结构体固定，realfft 的 process 只在这里失败；
        // 失败意味着 plan 被破坏，属于无法恢复的内部错误。
        let _ = self
            .inner
            .process_with_scratch(&mut buffer, output, &mut scratch);
    }
}

/// 实数逆 FFT 的可复用 plan。
pub struct IrfftPlan {
    /// 变换长度（输出样本数）。
    pub len: usize,
    /// 输入半谱长度 `len / 2 + 1`。
    pub bins: usize,
    inner: std::sync::Arc<dyn ComplexToReal<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl IrfftPlan {
    /// 建一个长度 `len` 的逆 plan。
    pub fn new(len: usize) -> Self {
        let mut planner = RealFftPlanner::<f64>::new();
        let inner = planner.plan_fft_inverse(len.max(1));
        let scratch = vec![Complex::new(0.0, 0.0); inner.get_scratch_len()];
        Self {
            len: len.max(1),
            bins: len.max(1) / 2 + 1,
            inner,
            scratch,
        }
    }

    /// 对半谱 `spectrum` 做逆 FFT，结果写进 `output`（长度必须 >= `self.len`）。
    ///
    /// **除以 n**：realfft 的逆变换不归一化（numpy 的 `irfft` 也不归一化 —— 这是 FFT 库的
    /// 通行约定，不是 bug）。所有调用方要的都是 numpy 的语义，所以归一化放在这里做一次。
    pub fn process(&self, spectrum: &mut [Complex<f64>], output: &mut [f64]) {
        let mut scratch = self.scratch.clone();
        let _ = self
            .inner
            .process_with_scratch(spectrum, output, &mut scratch);
        let scale = 1.0 / self.len as f64;
        for value in output.iter_mut().take(self.len) {
            *value *= scale;
        }
    }
}

/// 一次性前向 FFT：`x` 补零/截断到 `n` 点，返回半谱（`n/2+1` 个 bin）。
pub fn rfft_into(x: &[f64], n: usize, output: &mut [Complex<f64>]) {
    let plan = RfftPlan::new(n);
    plan.process(x, output);
}

/// 一次性逆 FFT：半谱 → `n` 点实数序列。
pub fn irfft(spectrum: &[Complex<f64>], n: usize) -> Vec<f64> {
    let plan = IrfftPlan::new(n);
    let mut out = vec![0.0f64; plan.len];
    let mut spec = spectrum.to_vec();
    spec.resize(plan.bins, Complex::new(0.0, 0.0));
    plan.process(&mut spec, &mut out);
    out
}

/// `np.fft.rfftfreq(n, d)` 的等价物：bin k 对应 `k / (n*d)` Hz。
pub fn rfftfreq(n: usize, d: f64) -> Vec<f64> {
    let n = n.max(1);
    (0..=n / 2).map(|k| k as f64 / (n as f64 * d)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfft_peaks_at_matching_bin() {
        let n = 64usize;
        let mut x = vec![0.0f64; n];
        for (k, value) in x.iter_mut().enumerate() {
            *value = (2.0 * std::f64::consts::PI * 8.0 * k as f64 / n as f64).cos();
        }
        let mut spec = vec![Complex::new(0.0, 0.0); n / 2 + 1];
        rfft_into(&x, n, &mut spec);
        let peak = spec
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.norm().total_cmp(&b.1.norm()))
            .map(|(i, _)| i)
            .unwrap();
        assert_eq!(peak, 8);
    }

    #[test]
    fn round_trip_rfft_irfft() {
        let n = 256usize;
        let x: Vec<f64> = (0..n)
            .map(|i| (i as f64 * 0.37).sin() + 0.25 * (i as f64 * 0.11).cos())
            .collect();
        let mut spec = vec![Complex::new(0.0, 0.0); n / 2 + 1];
        rfft_into(&x, n, &mut spec);
        let back = irfft(&spec, n);
        let max_err = x
            .iter()
            .zip(back.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        assert!(max_err < 1e-12, "round trip error {max_err}");
    }

    #[test]
    fn rfftfreq_matches_numpy_grid() {
        let f = rfftfreq(262_144, 1.0 / 48_000.0);
        assert_eq!(f.len(), 131_073);
        assert!((f[1] - 48_000.0 / 262_144.0).abs() < 1e-12);
    }
}
