use std::f64::consts::PI;

/// 原地复数 FFT（radix-2，自研，无外部依赖）。
pub struct Fft {
    pub n: usize,
    rev: Vec<u32>,
    tw: Vec<(f64, f64)>,
}

impl Fft {
    pub fn new(n: usize) -> Fft {
        assert!(n.is_power_of_two(), "FFT 长度必须是 2 的幂");
        let bits = n.trailing_zeros();
        let mut rev = vec![0u32; n];
        for i in 0..n {
            rev[i] = (i.reverse_bits() >> (usize::BITS - bits)) as u32;
        }
        let mut tw = vec![(0.0f64, 0.0f64); n / 2];
        for k in 0..n / 2 {
            let a = -2.0 * PI * (k as f64) / (n as f64);
            tw[k] = (a.cos(), a.sin());
        }
        Fft { n, rev, tw }
    }

    pub fn forward(&self, a: &mut [(f64, f64)]) {
        let n = self.n;
        for i in 0..n {
            let j = self.rev[i] as usize;
            if i < j {
                a.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            let mut i = 0usize;
            while i < n {
                for k in 0..half {
                    let w = self.tw[k * step];
                    let (r1, i1) = a[i + k];
                    let (r2, i2) = a[i + k + half];
                    let tr = r2 * w.0 - i2 * w.1;
                    let ti = r2 * w.1 + i2 * w.0;
                    a[i + k] = (r1 + tr, i1 + ti);
                    a[i + k + half] = (r1 - tr, i1 - ti);
                }
                i += len;
            }
            len <<= 1;
        }
    }

    pub fn inverse(&self, a: &mut [(f64, f64)]) {
        for v in a.iter_mut() {
            v.1 = -v.1;
        }
        self.forward(a);
        let s = 1.0 / (self.n as f64);
        for v in a.iter_mut() {
            v.0 *= s;
            v.1 = -v.1 * s;
        }
    }

    /// 实信号补零到 n 后做正变换。
    pub fn forward_real(&self, x: &[f64]) -> Vec<(f64, f64)> {
        let mut a = vec![(0.0f64, 0.0f64); self.n];
        for i in 0..x.len().min(self.n) {
            a[i].0 = x[i];
        }
        self.forward(&mut a);
        a
    }

    /// 频域相乘后反变换，只取实部前 len 点。
    pub fn convolve(&self, x: &[f64], y: &[f64], out_len: usize) -> Vec<f64> {
        let mut a = self.forward_real(x);
        let b = self.forward_real(y);
        for k in 0..self.n {
            a[k] = (
                a[k].0 * b[k].0 - a[k].1 * b[k].1,
                a[k].0 * b[k].1 + a[k].1 * b[k].0,
            );
        }
        self.inverse(&mut a);
        a[..out_len.min(self.n)].iter().map(|v| v.0).collect()
    }
}
