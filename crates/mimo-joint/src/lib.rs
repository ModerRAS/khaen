// 数值核里矩阵/频点一律用下标循环（和 crates/sound-lab 的口径一致）：
// 这些下标同时出现在 H、F、S 三个数组上，改迭代器会降低可读性，也更容易写错索引。
#![allow(clippy::needless_range_loop)]
#![allow(clippy::type_complexity)]
#![allow(clippy::too_many_arguments)]

//! khaen-mimo-joint —— 联合求解 + 每路预算约束的低频支援设计器。
//!
//! # 为什么单独一个 crate
//!
//! 逐列独立设计（第 i 列：第 i 只发声、其余四只抵消）在「五路内容同时播放」时，
//! 每只喇叭要同时替另外四路抵消，行和（row sum）的增益需求实测约 +40 dB；
//! 声卡输出 +14 dB，数字头寸只允许 -14 dBFS 峰值，因此逐列解不可实现。
//! 本 crate 直接以「5 源 × 5 喇叭」的完整滤波器矩阵为未知量求解，并把
//! **每只喇叭的复合输出峰值**作为硬预算。它是纯计算库（无文件 IO、无设备、无日志、无打印），
//! 因此既能被测量工具（crates/sound-lab）调用，也能被 rt-host/daemon 直接复用。
//! 依赖方向：mimo-joint ← sound-lab，绝不反过来。
//!
//! # 输入约定
//!
//! * `plants`：5 条**实**冲激响应（被测对象 / 麦克风的 IR），采样率 48 kHz，
//!   长度任意（不足 `n_fft` 补零、超出截断）。第 j 条 = 喇叭 j 的驱动 → 麦克风。
//!   与「源」无关：同一个喇叭响，与它播放哪一路源无关（线性时不变）。
//! * 约束：对每个源 i，麦克风响应 Σ_j H_j·F[j][i] = level·T(f)。
//!   T(f) 是**同一个延迟脉冲目标**（单位幅度、延迟 `lookahead` 个采样），
//!   只在 `band_lo..band_hi` 内要求（带外只做直通，不做修正）。
//! * 预算：`budget.max_peak_dbfs` 是单只喇叭的数字峰值上限，
//!   `budget.content_peak_dbfs` 是内容峰值（默认两者都是 -14 dBFS：
//!   声卡有 +14 dB 输出增益，内容峰值 -14 dBFS 时数字峰值不能超 -14 dBFS）。
//!   于是「允许的复合增益」= max_peak - content_peak（默认 0 dB，即不允许任何提升）。
//! * 五路内容**相同时**，喇叭 j 的实际输出就是 Σ_i F[j][i] ⊛ 内容
//!   （行和滤波器），它的峰值增益就是本 crate 报的「每路峰值需求」。
//!
//! # 输出
//!
//! `JointSolution` 给回 5×5 条实 FIR（`filters[lane][source][tap]`）、
//! 每路复合峰值增益 / dBFS 需求 / 余量、是否满足预算、达到的目标电平、
//! 以及最终预测响应与目标的频域偏差（dB）。
//!
//! # 算法（一句话）
//!
//! 在频域用「因果约束的迭代最小二乘」求矩阵 F：每轮按当前残差做匹配滤波修正，
//! 再把每条 FIR 逆变换、截到 [0, filter_len)（强制因果 + 有限长）、正变换回去；
//! 收敛后按行和峰值统一缩放，使每路复合增益正好落在预算上（缩放是线性的，
//! 不改变响应形状，因此只损失电平，不损失起伏/衰减指标）。
//!
//! # 失败情形
//!
//! * 配置非法（`n_fft` 不是 2 的幂、`filter_len > n_fft`、`lookahead >= filter_len`、
//!   频带非法、预算非有限）→ `JointError::BadConfig`；
//! * `plants` 为空 / 少于 1 条 / 含非有限值 → `JointError::BadPlants`；
//! * FFT 失败（plan 被破坏，理论上不会发生）→ `JointError::Fft`；
//! * **可行但电平低**不是错误：`solve_joint` 总会返回一个满足预算的解，
//!   `feasible=false` 只在用户显式要求了做不到的电平（`level_db` 高于可达电平）时出现。

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

/// 复数类型（与 numpy 的 complex、rustfft 的约定一致）。
pub type Cx = Complex<f64>;

/// 每只喇叭的峰值预算。
///
/// * `max_peak_dbfs`：允许的数字峰值（dBFS）。
/// * `content_peak_dbfs`：内容的峰值（dBFS）。允许的复合增益 = 两者之差。
/// * `per_lane_dbfs`：可选，逐喇叭覆盖 `max_peak_dbfs`（条数 = 喇叭数；不填则统一）。
#[derive(Clone, Debug, PartialEq)]
pub struct Budget {
    pub max_peak_dbfs: f64,
    pub content_peak_dbfs: f64,
    pub per_lane_dbfs: Option<Vec<f64>>,
}

impl Budget {
    /// 默认预算：数字峰值 ≤ -14 dBFS、内容 -14 dBFS（声卡 +14 dB 增益）。
    pub fn default_khaen() -> Self {
        Self {
            max_peak_dbfs: -14.0,
            content_peak_dbfs: -14.0,
            per_lane_dbfs: None,
        }
    }

    /// 允许的复合增益（dB）：0 dB 表示不允许任何提升，只允许直通或衰减。
    pub fn allowed_gain_db(&self) -> f64 {
        self.max_peak_dbfs - self.content_peak_dbfs
    }

    /// 允许的复合增益（线性）。
    pub fn gain_limit(&self) -> f64 {
        10f64.powf(self.allowed_gain_db() / 20.0)
    }

    /// 第 j 只喇叭允许的复合增益（线性）。
    pub fn lane_gain_limit(&self, j: usize) -> f64 {
        match &self.per_lane_dbfs {
            Some(v) if j < v.len() => 10f64.powf((v[j] - self.content_peak_dbfs) / 20.0),
            _ => self.gain_limit(),
        }
    }
}

/// 设计参数。默认值就是 khaen 的 v3-joint-budget 口径（48 kHz / 65536 / 100 ms 前视 / 20480 尾）。
#[derive(Clone, Debug, PartialEq)]
pub struct JointConfig {
    /// 采样率（Hz）。
    pub fs: f64,
    /// 设计 FFT 长度（必须是 2 的幂；也是滤波器频域设计的离散网格）。
    pub n_fft: usize,
    /// 每条 FIR 的抽头数 = 前视 + 尾长。
    pub filter_len: usize,
    /// 前视（采样）：目标脉冲的延迟，也是允许的非因果量。
    pub lookahead: usize,
    /// 设计带（Hz）与两端过渡宽度（Hz）。
    pub band_lo: f64,
    pub band_hi: f64,
    pub ramp_lo: f64,
    pub ramp_hi: f64,
    /// 评价带（Hz）——只用于报「响应偏差」这一项。
    pub eval_lo: f64,
    pub eval_hi: f64,
    /// 每路峰值预算。
    pub budget: Budget,
    /// 目标电平（dB re 单位延迟脉冲）。None = 取预算允许的最大值（推荐）。
    pub level_db: Option<f64>,
    /// 迭代轮数（默认 24；原型 30 轮后残差已到 -30 dB 量级）。
    pub iterations: usize,
    /// 迭代步长（默认 0.7）。
    pub step: f64,
    /// 分母正则（相对带内 |H|² 均值；默认 1e-3，抑制陷波处的长振铃）。
    pub reg: f64,
}

impl Default for JointConfig {
    fn default() -> Self {
        Self {
            fs: 48_000.0,
            n_fft: 1 << 16,
            filter_len: 4800 + 20480,
            lookahead: 4800,
            band_lo: 45.0,
            band_hi: 230.0,
            ramp_lo: 5.0,
            ramp_hi: 30.0,
            eval_lo: 50.0,
            eval_hi: 200.0,
            budget: Budget::default_khaen(),
            level_db: None,
            iterations: 24,
            step: 0.7,
            reg: 1e-3,
        }
    }
}

/// 设计失败的原因（都是「调用方给错了」，不是环境问题）。
#[derive(Clone, Debug, PartialEq)]
pub enum JointError {
    /// 配置非法。
    BadConfig(String),
    /// 被测对象数据不可用。
    BadPlants(String),
    /// FFT plan 失败（realfft 只在内存/长度异常时失败）。
    Fft(String),
}

impl std::fmt::Display for JointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JointError::BadConfig(s) => write!(f, "配置非法: {s}"),
            JointError::BadPlants(s) => write!(f, "被测对象非法: {s}"),
            JointError::Fft(s) => write!(f, "FFT 失败: {s}"),
        }
    }
}

impl std::error::Error for JointError {}

/// 一个源一道、共 5 道的解。索引顺序一律是 `[lane][source][tap]`。
#[derive(Clone, Debug)]
pub struct JointSolution {
    /// 5×5 条实 FIR：`filters[lane][source][tap]`。
    /// 与既有逐列产物的区别：**对角线也有 FIR**（直通 + 修正），不是隐含的单位脉冲。
    pub filters: Vec<Vec<Vec<f64>>>,
    /// 每只喇叭的复合（行和）峰值增益（dB re 单位内容）：五路同播时的最大提升。
    pub lane_gain_db: Vec<f64>,
    /// 每只喇叭的预测数字峰值需求（dBFS）= 内容峰值 + 复合增益。
    pub lane_peak_dbfs: Vec<f64>,
    /// 每只喇叭的余量（dB）：预算 - 需求。>= 0 表示满足预算。
    pub lane_margin_db: Vec<f64>,
    /// 允许的复合增益（dB）= max_peak_dbfs - content_peak_dbfs。
    pub gain_limit_db: f64,
    /// 是否满足预算且达到了要求的电平。
    pub feasible: bool,
    /// 实际达到的目标电平（dB re 单位延迟脉冲）。
    pub level_db: f64,
    /// 预算允许的最大电平（dB）。
    pub max_level_db: f64,
    /// 用户显式要求的电平（若给了）。
    pub requested_level_db: Option<f64>,
    /// 为了满足预算做的整体回退（dB，<= 0）。
    pub level_backoff_db: f64,
    /// 被测对象带内中位电平（dB）——作为「原始单路电平」参照。
    pub raw_level_db: f64,
    /// 目标电平相对原始单路电平的差（dB，>0 = 比原始更响）。
    pub level_vs_raw_db: f64,
    /// 每源的预测响应相对目标的偏差（dB，评价带内 max）。
    pub response_dev_db: Vec<f64>,
    /// 每源的预测响应相对目标的偏差（dB，评价带内 RMS）。
    pub response_dev_rms_db: Vec<f64>,
    /// 实际迭代轮数。
    pub iterations: usize,
}

/// 频带窗：<= lo 或 >= hi 为 0；lo..lo+ramp_lo 余弦升；平台 1；hi-ramp_hi..hi 余弦降。
fn band_window(f: f64, lo: f64, hi: f64, ramp_lo: f64, ramp_hi: f64) -> f64 {
    let rise_end = lo + ramp_lo;
    let fall_start = hi - ramp_hi;
    if f <= lo || f >= hi {
        0.0
    } else if f < rise_end {
        0.5 - 0.5 * (std::f64::consts::PI * (f - lo) / ramp_lo.max(1e-12)).cos()
    } else if f <= fall_start {
        1.0
    } else {
        0.5 + 0.5 * (std::f64::consts::PI * (f - fall_start) / ramp_hi.max(1e-12)).cos()
    }
}

struct Plans {
    fwd: std::sync::Arc<dyn RealToComplex<f64>>,
    inv: std::sync::Arc<dyn ComplexToReal<f64>>,
    n: usize,
    bins: usize,
    scratch_f: Vec<Cx>,
    scratch_i: Vec<Cx>,
    buf: Vec<f64>,
}

impl Plans {
    fn new(n: usize) -> Result<Self, JointError> {
        let mut planner = RealFftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        let scratch_f = vec![Cx::new(0.0, 0.0); fwd.get_scratch_len()];
        let scratch_i = vec![Cx::new(0.0, 0.0); inv.get_scratch_len()];
        Ok(Self {
            fwd,
            inv,
            n,
            bins: n / 2 + 1,
            scratch_f,
            scratch_i,
            buf: vec![0.0; n],
        })
    }

    /// 实数序列（补零/截断到 n）→ 半谱。
    fn forward(&mut self, x: &[f64], out: &mut [Cx]) -> Result<(), JointError> {
        self.buf.iter_mut().for_each(|v| *v = 0.0);
        let take = x.len().min(self.n);
        self.buf[..take].copy_from_slice(&x[..take]);
        self.fwd
            .process_with_scratch(&mut self.buf, out, &mut self.scratch_f)
            .map_err(|e| JointError::Fft(format!("{e:?}")))
    }

    /// 半谱 → n 点实数序列（含 1/n 归一，与 numpy irfft 一致）。
    fn inverse(&mut self, spec: &[Cx], out: &mut [f64]) -> Result<(), JointError> {
        let mut s = vec![Cx::new(0.0, 0.0); self.bins.max(spec.len())];
        s[..spec.len()].copy_from_slice(spec);
        self.inv
            .process_with_scratch(&mut s, out, &mut self.scratch_i)
            .map_err(|e| JointError::Fft(format!("{e:?}")))?;
        let scale = 1.0 / self.n as f64;
        for v in out.iter_mut().take(self.n) {
            *v *= scale;
        }
        Ok(())
    }
}

fn validate(plants: &[Vec<f64>], cfg: &JointConfig) -> Result<usize, JointError> {
    if plants.is_empty() {
        return Err(JointError::BadPlants("至少需要 1 条 plant".into()));
    }
    for (j, p) in plants.iter().enumerate() {
        if p.is_empty() {
            return Err(JointError::BadPlants(format!("plant {j} 为空")));
        }
        if p.iter().any(|v| !v.is_finite()) {
            return Err(JointError::BadPlants(format!("plant {j} 含非有限值")));
        }
    }
    if !cfg.n_fft.is_power_of_two() {
        return Err(JointError::BadConfig(format!(
            "n_fft={} 必须是 2 的幂",
            cfg.n_fft
        )));
    }
    if cfg.filter_len == 0 || cfg.filter_len > cfg.n_fft {
        return Err(JointError::BadConfig(format!(
            "filter_len={} 必须在 1..=n_fft({})",
            cfg.filter_len, cfg.n_fft
        )));
    }
    if cfg.lookahead >= cfg.filter_len {
        return Err(JointError::BadConfig(format!(
            "lookahead={} 必须小于 filter_len={}",
            cfg.lookahead, cfg.filter_len
        )));
    }
    if cfg.fs.is_nan() || cfg.fs <= 0.0 || !cfg.fs.is_finite() {
        return Err(JointError::BadConfig(format!("fs={} 非法", cfg.fs)));
    }
    if cfg.band_hi <= cfg.band_lo || cfg.band_lo <= 0.0 {
        return Err(JointError::BadConfig(format!(
            "设计带 {}-{} Hz 非法",
            cfg.band_lo, cfg.band_hi
        )));
    }
    if cfg.ramp_lo < 0.0 || cfg.ramp_hi < 0.0 {
        return Err(JointError::BadConfig("过渡宽度不能为负".into()));
    }
    if cfg.eval_hi <= cfg.eval_lo {
        return Err(JointError::BadConfig(format!(
            "评价带 {}-{} Hz 非法",
            cfg.eval_lo, cfg.eval_hi
        )));
    }
    if !cfg.budget.max_peak_dbfs.is_finite() || !cfg.budget.content_peak_dbfs.is_finite() {
        return Err(JointError::BadConfig("预算不是有限值".into()));
    }
    if let Some(v) = &cfg.budget.per_lane_dbfs {
        if v.len() != plants.len() {
            return Err(JointError::BadConfig(format!(
                "per_lane_dbfs 长度 {} 与喇叭数 {} 不一致",
                v.len(),
                plants.len()
            )));
        }
    }
    if cfg.iterations == 0 {
        return Err(JointError::BadConfig("iterations 必须 > 0".into()));
    }
    if !(cfg.step > 0.0 && cfg.step < 2.0) {
        return Err(JointError::BadConfig(format!(
            "step={} 建议落在 (0,2)",
            cfg.step
        )));
    }
    if cfg.reg < 0.0 {
        return Err(JointError::BadConfig("reg 不能为负".into()));
    }
    Ok(plants.len())
}

/// 联合求解：给定 N 条实 plant，求 N×N 滤波器矩阵，使每个源的响应逼近同一个
/// 延迟脉冲目标，并且每只喇叭五路同播时的复合峰值不超过预算。
///
/// 返回的解**总是**满足预算（在数值精度内）：先按单位目标求出形状，再整体缩放到
/// 允许的复合增益。缩放不改变响应形状（起伏 / EDC / EDT 都是尺度无关的），
/// 只改变绝对电平；`level_db` 就是这个电平，`level_vs_raw_db` 说明它相对原始
/// 单路是更响还是更轻。
///
/// # 失败情形
///
/// 见 `JointError`；用户要求的电平高于可达电平时不报错，而是 `feasible=false`
/// 并把 `level_db` 设为可达电平（这样调用方能看到「最接近可行」是多少）。
pub fn solve_joint(plants: &[Vec<f64>], cfg: &JointConfig) -> Result<JointSolution, JointError> {
    let n_spk = validate(plants, cfg)?;
    let n_src = n_spk; // 源 ↔ 喇叭一一对应
    let n = cfg.n_fft;
    let bins = n / 2 + 1;
    let df = cfg.fs / n as f64;
    let mut plans = Plans::new(n)?;

    // 1) plants 的半谱 + 带内参考电平
    let mut h: Vec<Vec<Cx>> = Vec::with_capacity(n_spk);
    let mut spec = vec![Cx::new(0.0, 0.0); bins];
    for p in plants {
        plans.forward(p, &mut spec)?;
        h.push(spec.clone());
    }
    let in_band = |b: usize| {
        let f = b as f64 * df;
        f >= cfg.band_lo && f <= cfg.band_hi
    };
    let eval_band = |b: usize| {
        let f = b as f64 * df;
        f >= cfg.eval_lo && f <= cfg.eval_hi
    };
    let mut mags: Vec<f64> = Vec::new();
    for hj in &h {
        for (b, v) in hj.iter().enumerate() {
            if in_band(b) {
                mags.push(v.norm());
            }
        }
    }
    mags.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let raw_level_db = if mags.is_empty() {
        f64::NEG_INFINITY
    } else {
        20.0 * mags[mags.len() / 2].max(1e-300).log10()
    };

    // 2) 带窗 + 目标（单位延迟脉冲；带外不要求修正）
    let mut w = vec![0.0f64; bins];
    for (b, wb) in w.iter_mut().enumerate() {
        *wb = band_window(
            b as f64 * df,
            cfg.band_lo,
            cfg.band_hi,
            cfg.ramp_lo,
            cfg.ramp_hi,
        );
    }
    let mut tgt = vec![Cx::new(0.0, 0.0); bins];
    for (b, tb) in tgt.iter_mut().enumerate() {
        let f = b as f64 * df;
        if f <= cfg.fs / 2.0 {
            let ang = -2.0 * std::f64::consts::PI * f * cfg.lookahead as f64 / cfg.fs;
            *tb = Cx::new(ang.cos(), ang.sin());
        }
    }

    // 3) 分母：Σ_j |H_j|² + eps（eps 抑制陷波处的长振铃/非因果拖尾）
    let mut s2 = vec![0.0f64; bins];
    for hj in &h {
        for (b, v) in hj.iter().enumerate() {
            s2[b] += v.norm_sqr();
        }
    }
    let mut s2_in: Vec<f64> = (0..bins).filter(|b| in_band(*b)).map(|b| s2[b]).collect();
    s2_in.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean_s2 = if s2_in.is_empty() {
        1e-12
    } else {
        (s2_in.iter().sum::<f64>() / s2_in.len() as f64).max(1e-30)
    };
    let eps = cfg.reg.max(0.0) * mean_s2;

    // 4) 迭代：C[lane][src][bin]（相对直通的修正），每轮做匹配滤波修正 + 因果截断。
    let mut c: Vec<Vec<Vec<Cx>>> = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_src]; n_spk];
    let mut resp = vec![vec![Cx::new(0.0, 0.0); bins]; n_src];
    let mut time = vec![0.0f64; n];
    let mut buf = vec![Cx::new(0.0, 0.0); bins];
    for _ in 0..cfg.iterations {
        for ri in resp.iter_mut() {
            ri.fill(Cx::new(0.0, 0.0));
        }
        for (j, hj) in h.iter().enumerate() {
            for (b, hv) in hj.iter().enumerate() {
                for (i, ri) in resp.iter_mut().enumerate() {
                    let f = if i == j {
                        c[j][i][b] + Cx::new(1.0, 0.0)
                    } else {
                        c[j][i][b]
                    };
                    ri[b] += hv * f;
                }
            }
        }
        for j in 0..n_spk {
            for i in 0..n_src {
                for b in 0..bins {
                    if w[b] == 0.0 {
                        continue;
                    }
                    let e = tgt[b] - resp[i][b];
                    let gain = cfg.step * w[b] / (s2[b] + eps).max(1e-300);
                    let hv = h[j][b];
                    let prod = Cx::new(hv.re * e.re + hv.im * e.im, hv.re * e.im - hv.im * e.re);
                    c[j][i][b] += prod * gain;
                }
            }
        }
        // 因果截断：每条 FIR 逆变换到 time，只保留前 filter_len 点，再正变换回频域。
        for j in 0..n_spk {
            for i in 0..n_src {
                plans.inverse(&c[j][i], &mut time)?;
                time.iter_mut().skip(cfg.filter_len).for_each(|v| *v = 0.0);
                plans.forward(&time[..cfg.filter_len], &mut buf)?;
                c[j][i].clone_from(&buf);
            }
        }
    }

    // 5) 单位目标（level = 1）下的复合（行和）峰值增益 → 可达到的最大电平。
    let mut rows: Vec<Vec<Cx>> = vec![vec![Cx::new(0.0, 0.0); bins]; n_spk];
    let mut g_unit = 0.0f64;
    let mut lane_gain_unit = vec![0.0f64; n_spk];
    for (j, rg) in rows.iter_mut().enumerate() {
        rg.fill(Cx::new(0.0, 0.0));
        for i in 0..n_src {
            for b in 0..bins {
                rg[b] += c[j][i][b]
                    + if i == j {
                        Cx::new(1.0, 0.0)
                    } else {
                        Cx::new(0.0, 0.0)
                    };
            }
        }
        let g = rg.iter().fold(0.0f64, |m, v| m.max(v.norm()));
        lane_gain_unit[j] = g;
        g_unit = g_unit.max(g);
    }
    if !(g_unit > 0.0 && g_unit.is_finite()) {
        return Err(JointError::Fft("复合增益异常（非有限或 0）".into()));
    }
    let limit = cfg.budget.gain_limit();
    let level_lin = limit / g_unit;
    let max_level_db = 20.0 * level_lin.max(1e-300).log10();
    let mut level_db = match cfg.level_db {
        Some(l) if l.is_finite() => l.min(max_level_db),
        _ => max_level_db,
    };
    if !level_db.is_finite() {
        level_db = max_level_db;
    }
    let level = 10f64.powf(level_db / 20.0);

    // 6) 最终 FIR（缩放后），并复核实际复合增益 / 每路需求 / 响应偏差。
    let mut filters: Vec<Vec<Vec<f64>>> = Vec::with_capacity(n_spk);
    for j in 0..n_spk {
        let mut lane: Vec<Vec<f64>> = Vec::with_capacity(n_src);
        for i in 0..n_src {
            let mut f = vec![0.0f64; cfg.filter_len];
            plans.inverse(&c[j][i], &mut time)?;
            for (t, v) in f.iter_mut().enumerate() {
                *v = level * time[t];
            }
            if i == j {
                f[0] += level; // 直通（单位脉冲）
            }
            lane.push(f);
        }
        filters.push(lane);
    }

    let mut lane_gain_db = vec![0.0f64; n_spk];
    let mut lane_peak_dbfs = vec![0.0f64; n_spk];
    let mut lane_margin_db = vec![0.0f64; n_spk];
    let mut spec_row = vec![vec![Cx::new(0.0, 0.0); bins]; n_spk];
    let mut spec_f = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_src]; n_spk];
    for j in 0..n_spk {
        for i in 0..n_src {
            plans.forward(&filters[j][i], &mut buf)?;
            spec_f[j][i].clone_from(&buf);
            for b in 0..bins {
                spec_row[j][b] += buf[b];
            }
        }
    }
    for j in 0..n_spk {
        let g = spec_row[j].iter().fold(0.0f64, |m, v| m.max(v.norm()));
        lane_gain_db[j] = 20.0 * g.max(1e-300).log10();
        lane_peak_dbfs[j] = cfg.budget.content_peak_dbfs + lane_gain_db[j];
        let lim_db = match &cfg.budget.per_lane_dbfs {
            Some(v) if j < v.len() => v[j],
            _ => cfg.budget.max_peak_dbfs,
        };
        lane_margin_db[j] = lim_db - lane_peak_dbfs[j];
    }

    let mut response_dev_db = vec![0.0f64; n_src];
    let mut response_dev_rms_db = vec![0.0f64; n_src];
    for i in 0..n_src {
        let mut worst = 0.0f64;
        let mut acc = 0.0f64;
        let mut cnt = 0usize;
        for b in 0..bins {
            if !eval_band(b) {
                continue;
            }
            let mut r = Cx::new(0.0, 0.0);
            for j in 0..n_spk {
                r += h[j][b] * spec_f[j][i][b];
            }
            let got = r.norm();
            let dev = 20.0 * (got.max(1e-300) / level.max(1e-300)).log10();
            worst = worst.max(dev.abs());
            acc += dev * dev;
            cnt += 1;
        }
        response_dev_db[i] = worst;
        response_dev_rms_db[i] = if cnt > 0 {
            (acc / cnt as f64).sqrt()
        } else {
            0.0
        };
    }

    let feasible = lane_margin_db.iter().all(|m| *m >= -0.05)
        && match cfg.level_db {
            Some(l) if l.is_finite() => l <= max_level_db + 1e-9,
            _ => true,
        };

    Ok(JointSolution {
        filters,
        lane_gain_db,
        lane_peak_dbfs,
        lane_margin_db,
        gain_limit_db: cfg.budget.allowed_gain_db(),
        feasible,
        level_db,
        max_level_db,
        requested_level_db: cfg.level_db,
        level_backoff_db: level_db,
        raw_level_db,
        level_vs_raw_db: level_db - raw_level_db,
        response_dev_db,
        response_dev_rms_db,
        iterations: cfg.iterations,
    })
}

/// 便捷函数：给一组 plant 和预算，直接返回「预算内能做到的最大电平」的解。
pub fn solve_joint_with_budget(
    plants: &[Vec<f64>],
    budget: Budget,
) -> Result<JointSolution, JointError> {
    let cfg = JointConfig {
        budget,
        ..JointConfig::default()
    };
    solve_joint(plants, &cfg)
}
