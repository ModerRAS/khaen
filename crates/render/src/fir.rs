//! FIR 卷积：短核直接卷积、长信号走分块 FFT（overlap-add）。
//!
//! 为什么要分两条路：测试和少量数据用直接卷积最直白、无舍入差异；真实工况是
//! 24 万样本 x 1024~4096 taps，直接卷积 1e9 次乘加，分块 FFT 大约快 100 倍。

use crate::fft::{next_pow2, Fft};

/// 线性卷积 `signal * ir`，长度 = 两者长度之和减 1。
///
/// 任一侧为空时返回空——空滤波器不该被当成"单位冲激"，那是两回事，
/// 调用方（`plan::Plan::validate`）会先把它挡掉。
pub fn convolve(signal: &[f64], ir: &[f64]) -> Vec<f64> {
    if signal.is_empty() || ir.is_empty() {
        return Vec::new();
    }
    // 乘加次数少的时候直接卷积更快，而且结果逐位等于教科书定义，便于测试对照。
    if signal.len().saturating_mul(ir.len()) <= 1 << 16 || ir.len() <= 2 {
        return direct(signal, ir);
    }
    overlap_add(signal, ir)
}

/// 直接卷积（O(N*M)）。
pub fn direct(signal: &[f64], ir: &[f64]) -> Vec<f64> {
    if signal.is_empty() || ir.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0.0; signal.len() + ir.len() - 1];
    for (i, &x) in signal.iter().enumerate() {
        if x == 0.0 {
            continue;
        }
        for (k, &h) in ir.iter().enumerate() {
            out[i + k] += x * h;
        }
    }
    out
}

/// 分块 FFT 卷积（overlap-add）。FFT 长度取 2*len(ir) 的上整 2 次幂，
/// 这样每块不重叠部分 = nfft - len(ir) + 1，尾部叠加只发生在相邻两块之间。
fn overlap_add(signal: &[f64], ir: &[f64]) -> Vec<f64> {
    let m = ir.len();
    let nfft = next_pow2(2 * m);
    let block = nfft - m + 1;
    let fft = Fft::new(nfft);

    let mut hr = vec![0.0; nfft];
    let mut hi = vec![0.0; nfft];
    hr[..m].copy_from_slice(ir);
    fft.forward(&mut hr, &mut hi);

    let mut out = vec![0.0; signal.len() + m - 1];
    let mut xr = vec![0.0; nfft];
    let mut xi = vec![0.0; nfft];
    let mut pos = 0;
    while pos < signal.len() {
        let n = block.min(signal.len() - pos);
        xr[..n].copy_from_slice(&signal[pos..pos + n]);
        for x in xr[n..].iter_mut() {
            *x = 0.0;
        }
        for x in xi.iter_mut() {
            *x = 0.0;
        }
        fft.forward(&mut xr, &mut xi);
        for k in 0..nfft {
            let (ar, ai) = (xr[k], xi[k]);
            let (br, bi) = (hr[k], hi[k]);
            xr[k] = ar * br - ai * bi;
            xi[k] = ar * bi + ai * br;
        }
        fft.inverse(&mut xr, &mut xi);
        let end = (pos + nfft).min(out.len());
        for k in 0..end - pos {
            out[pos + k] += xr[k];
        }
        pos += block;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(n: usize, seed: u64) -> Vec<f64> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                ((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn unit_impulse_passes_signal_through() {
        let x = pseudo_random(100, 7);
        let y = convolve(&x, &[1.0]);
        assert_eq!(y.len(), x.len());
        for (a, b) in x.iter().zip(y.iter()) {
            assert!((a - b).abs() < 1e-15);
        }
    }

    #[test]
    fn output_length_is_n_plus_m_minus_one() {
        let x = pseudo_random(1000, 1);
        let h = pseudo_random(64, 2);
        let y = convolve(&x, &h);
        assert_eq!(y.len(), 1000 + 64 - 1);
    }

    #[test]
    fn fft_path_matches_direct_path() {
        // 长信号必须走 FFT 分支；与直接卷积逐点对齐（1e-9 是浮点累加的正常量级）。
        let x = pseudo_random(4_000, 11);
        for m in [64usize, 100, 1024] {
            let h = pseudo_random(m, 13);
            assert!(
                x.len() * m > 1 << 16,
                "该用例应触发 FFT 分支（否则测不到分块逻辑）"
            );
            let via_fft = convolve(&x, &h);
            let dir = direct(&x, &h);
            assert_eq!(via_fft.len(), dir.len());
            for i in 0..dir.len() {
                assert!(
                    (via_fft[i] - dir[i]).abs() < 1e-9,
                    "第 {i} 点不一致：{} vs {}",
                    via_fft[i],
                    dir[i]
                );
            }
        }
    }

    #[test]
    fn block_boundary_is_continuous() {
        // 输入长度刚好跨过多个 block 时最容易被 off-by-one 抓到。
        let h = pseudo_random(1024, 3);
        let block = next_pow2(2 * 1024) - 1024 + 1; // = 1025
        for n in [block - 1, block, block + 1, block * 2 + 3] {
            let x = pseudo_random(n, 5);
            let a = convolve(&x, &h);
            let b = direct(&x, &h);
            for i in 0..b.len() {
                assert!((a[i] - b[i]).abs() < 1e-9, "n={n} 第 {i} 点不一致");
            }
        }
    }

    #[test]
    fn empty_inputs_give_empty_output() {
        assert!(convolve(&[], &[1.0]).is_empty());
        assert!(convolve(&[1.0], &[]).is_empty());
        assert!(direct(&[], &[1.0]).is_empty());
    }

    #[test]
    fn dc_gain_is_preserved() {
        // 全 1 信号卷积全 0.5 核：稳态点应等于核的求和（DC 增益）。
        let x = vec![1.0; 500];
        let h = vec![0.5; 100];
        let y = convolve(&x, &h);
        assert_eq!(y.len(), 599);
        for (k, &v) in y.iter().enumerate() {
            // 首尾各有 ramp 区，中间是稳态
            // 参与第 k 个输出点的样点数：min(k+1, 核长, 总长-核长+1 的反向计数)
            let overlap = (k + 1).min(100).min(599 - k) as f64;
            let want = 0.5 * overlap;
            assert!((v - want).abs() < 1e-9, "第 {k} 点应为 {want}，实际 {v}");
        }
    }
}
