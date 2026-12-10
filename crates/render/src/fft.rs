//! 基 2 复数 FFT（纯 std）。
//!
//! 需要 FFT 的两处：
//! 1. FIR 卷积——1024~4096 taps 乘 24 万样本，直接卷积是 1e9 次乘加，分块 FFT 快两个数量级；
//! 2. 频段电平——校准产物是 1/3 倍频程的 dB SPL，要拿它算增益就必须先知道自己渲染出来的
//!    信号在各频段有多少电平，这只能靠频谱算。
//!
//! 为什么不用 realfft/crustfft：本项目对工具 crate 的惯例是零外部依赖，基 2 FFT 只有几十行，
//! 写了还能顺手用朴素 DFT 对标测试。

/// 预计算好的 FFT 计划：位反转表 + 旋转因子，可重复用于同长度的多个变换。
pub struct Fft {
    n: usize,
    rev: Vec<u32>,
    cos: Vec<f64>,
    sin: Vec<f64>,
}

impl Fft {
    /// `n` 必须是 2 的幂且非 0。
    pub fn new(n: usize) -> Fft {
        assert!(n.is_power_of_two(), "FFT 长度必须是 2 的幂，收到 {n}");
        let bits = n.trailing_zeros();
        let mut rev = vec![0u32; n];
        for (i, slot) in rev.iter_mut().enumerate() {
            *slot = (i as u32).reverse_bits() >> (32 - bits);
        }
        let mut cos = vec![0.0; n / 2];
        let mut sin = vec![0.0; n / 2];
        for k in 0..n / 2 {
            let ang = -2.0 * std::f64::consts::PI * (k as f64) / (n as f64);
            cos[k] = ang.cos();
            sin[k] = ang.sin();
        }
        Fft { n, rev, cos, sin }
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// 正变换（e^{-j2πkn/N}），原地。
    pub fn forward(&self, re: &mut [f64], im: &mut [f64]) {
        self.run(re, im, 1.0);
    }

    /// 逆变换（e^{+j2πkn/N}），已含 1/N，原地。
    pub fn inverse(&self, re: &mut [f64], im: &mut [f64]) {
        self.run(re, im, -1.0);
        let inv = 1.0 / self.n as f64;
        for x in re.iter_mut() {
            *x *= inv;
        }
        for x in im.iter_mut() {
            *x *= inv;
        }
    }

    /// `sign = 1` 用 e^{-j...}（正变换），`-1` 用 e^{+j...}（逆变换的共轭部分）。
    fn run(&self, re: &mut [f64], im: &mut [f64], sign: f64) {
        let n = self.n;
        assert_eq!(re.len(), n, "re 长度应等于 FFT 长度");
        assert_eq!(im.len(), n, "im 长度应等于 FFT 长度");
        for (i, &rev) in self.rev.iter().enumerate() {
            let j = rev as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            let mut start = 0;
            while start < n {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], sign * self.sin[k * step]);
                    let (ur, ui) = (re[start + k], im[start + k]);
                    let (vr0, vi0) = (re[start + k + half], im[start + k + half]);
                    let vr = vr0 * wr - vi0 * wi;
                    let vi = vr0 * wi + vi0 * wr;
                    re[start + k] = ur + vr;
                    im[start + k] = ui + vi;
                    re[start + k + half] = ur - vr;
                    im[start + k + half] = ui - vi;
                }
                start += len;
            }
            len *= 2;
        }
    }
}

/// 下一个 2 的幂（含 0 与 1 的边界）。
pub fn next_pow2(n: usize) -> usize {
    let mut p = 1usize;
    while p < n {
        p <<= 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 朴素 DFT，作为正确性基准（只在测试里用，O(n^2) 无所谓）。
    fn naive_dft(re: &[f64], im: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let n = re.len();
        let mut or = vec![0.0; n];
        let mut oi = vec![0.0; n];
        for k in 0..n {
            let mut sr = 0.0;
            let mut si = 0.0;
            for (t, (&xr, &xi)) in re.iter().zip(im.iter()).enumerate() {
                let ang = -2.0 * std::f64::consts::PI * ((k * t) % n) as f64 / n as f64;
                let (s, c) = ang.sin_cos();
                sr += xr * c - xi * s;
                si += xr * s + xi * c;
            }
            or[k] = sr;
            oi[k] = si;
        }
        (or, oi)
    }

    #[test]
    fn matches_naive_dft() {
        let n = 64;
        let mut re = vec![0.0; n];
        let mut im = vec![0.0; n];
        // 确定性伪随机（不用 rand：零依赖）
        let mut seed = 12345u64;
        for x in re.iter_mut() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            *x = ((seed >> 33) as f64 / (1u64 << 31) as f64) - 0.5;
        }
        let (nr, ni) = naive_dft(&re, &im);
        Fft::new(n).forward(&mut re, &mut im);
        for k in 0..n {
            assert!((re[k] - nr[k]).abs() < 1e-9, "re[{k}] 偏差过大");
            assert!((im[k] - ni[k]).abs() < 1e-9, "im[{k}] 偏差过大");
        }
    }

    #[test]
    fn inverse_roundtrip() {
        let n = 256;
        let fft = Fft::new(n);
        let orig: Vec<f64> = (0..n).map(|i| (i as f64 * 0.37).sin()).collect();
        let mut re = orig.clone();
        let mut im = vec![0.0; n];
        fft.forward(&mut re, &mut im);
        fft.inverse(&mut re, &mut im);
        for k in 0..n {
            assert!((re[k] - orig[k]).abs() < 1e-12, "第 {k} 点没还原");
            assert!(im[k].abs() < 1e-12, "虚部应为 0");
        }
    }

    #[test]
    fn impulse_has_flat_spectrum() {
        let n = 32;
        let mut re = vec![0.0; n];
        let mut im = vec![0.0; n];
        re[0] = 1.0;
        Fft::new(n).forward(&mut re, &mut im);
        for k in 0..n {
            assert!((re[k] - 1.0).abs() < 1e-12);
            assert!(im[k].abs() < 1e-12);
        }
    }

    #[test]
    fn sine_lands_on_expected_bin() {
        // 8 点整数周期正弦：只应有 bin 1 与 bin 7（共轭）非零。
        let n = 8;
        let mut re: Vec<f64> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * i as f64 / n as f64).sin())
            .collect();
        let mut im = vec![0.0; n];
        Fft::new(n).forward(&mut re, &mut im);
        assert!(re[1].abs() < 1e-12);
        assert!((im[1] + n as f64 / 2.0).abs() < 1e-12, "bin1 应为 -j*N/2");
        for k in [2, 3, 4, 5] {
            assert!(
                re[k].abs() < 1e-12 && im[k].abs() < 1e-12,
                "bin{k} 应接近 0"
            );
        }
    }

    #[test]
    fn next_pow2_edges() {
        assert_eq!(next_pow2(0), 1);
        assert_eq!(next_pow2(1), 1);
        assert_eq!(next_pow2(2), 2);
        assert_eq!(next_pow2(3), 4);
        assert_eq!(next_pow2(1024), 1024);
        assert_eq!(next_pow2(1025), 2048);
    }
}
