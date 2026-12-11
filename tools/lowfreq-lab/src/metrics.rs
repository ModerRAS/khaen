use crate::fft::Fft;

#[derive(Clone, Copy)]
pub struct Stats {
    pub peak: usize,
    pub tail50: f64,
    pub tail100: f64,
    pub tail200: f64,
    pub abs50: f64,
    pub spread: f64,
    pub pre_frac: f64,
    pub late50_total: f64,
    pub rms_db: f64,
}

/// 指标全部在「峰值之后」的坐标系里算。
/// tailN  = 10log10( 峰值后 N 毫秒起的总能量 / 峰值后总能量 )
/// abs50  = 10log10( 峰值后 50 毫秒起的总能量 / 峰值样本能量 )
/// spread = 带内频谱幅度的 p95 减 p5（dB，相对中位数）
pub fn stats(x: &[f64], fft: &Fft, fs: f64, band: (f64, f64)) -> Stats {
    let n = x.len();
    let pk = crate::dsp::argmax_abs(x);
    let e: Vec<f64> = x.iter().map(|v| v * v).collect();
    let tot: f64 = e[pk..].iter().sum();
    let at = |ms: f64| -> f64 {
        let idx = pk + (ms * 1e-3 * fs) as usize;
        if idx >= n || tot <= 0.0 {
            0.0
        } else {
            e[idx..].iter().sum::<f64>() / tot
        }
    };
    let db = |r: f64| if r <= 1e-30 { -300.0 } else { 10.0 * r.log10() };
    let abs50 = {
        let idx = pk + (50.0 * 1e-3 * fs) as usize;
        let tail: f64 = if idx < n { e[idx..].iter().sum() } else { 0.0 };
        let peak_e = e[pk].max(1e-300);
        if tail <= 1e-300 {
            -300.0
        } else {
            10.0 * (tail / peak_e).log10()
        }
    };
    let pre: f64 = e[..pk].iter().sum();
    let total_e: f64 = e.iter().sum();
    // late50_total：分母换成全带总能量，防止「抬尖早峰」把 tail50 刷分
    let late50_total = {
        let idx = pk + (50.0 * 1e-3 * fs) as usize;
        let tail: f64 = if idx < n { e[idx..].iter().sum() } else { 0.0 };
        if total_e <= 1e-300 || tail <= 1e-300 { -300.0 } else { 10.0 * (tail / total_e).log10() }
    };
    let pre_frac = if total_e > 0.0 { 100.0 * pre / total_e } else { 0.0 };

    let a = fft.forward_real(x);
    let mut v: Vec<f64> = Vec::new();
    for k in 1..fft.n / 2 {
        let f = k as f64 * fs / fft.n as f64;
        if f >= band.0 && f <= band.1 {
            v.push((a[k].0 * a[k].0 + a[k].1 * a[k].1).sqrt());
        }
    }
    v.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let med = if v.is_empty() { 1.0 } else { v[v.len() / 2] };
    let mut d: Vec<f64> = v.iter().map(|m| 20.0 * (m / med).log10()).collect();
    d.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let pct = |q: f64| d[((d.len() - 1) as f64 * q) as usize];
    let spread = pct(0.95) - pct(0.05);

    let rms = (total_e / n as f64).sqrt().max(1e-300);
    Stats {
        peak: pk,
        tail50: db(at(50.0)),
        tail100: db(at(100.0)),
        tail200: db(at(200.0)),
        abs50,
        spread,
        pre_frac,
        late50_total,
        rms_db: 20.0 * rms.log10(),
    }
}
