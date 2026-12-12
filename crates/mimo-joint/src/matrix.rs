//! MIMO 低频支援 · 矩阵侧设计期求解器：F[N_A][M]。
//!
//! 规格以工作区 HANDOFF/20261212-dsp-mimo-integration/MATRIX-DESIGN.md 的 §1/§2/§5/§9 为准。
//! 本模块只做**设计期、离线**的数值求解：不产生 plan 编码、不碰实时路径、不碰设备。
//!
//! # 背景（为什么不是在 solve_joint_with 上直接加参数）
//!
//! solve_joint_with 解的是「N 只喇叭 × N 路内容、一一对应」的方阵：未知量就是 5×5，
//! 对角隐含单位直通。矩阵侧定稿把设计空间推广成：
//!
//! * 行 = **参与支援**的 lane（N_A 条执行器），列 = **内容源**（M 个）；**N_A 不必等于 M**
//!   （§0：矩阵形状 rows×cols，勿假定相等）；
//! * 每条 lane 有两个**正交**属性（§1，没有第三个开关）：
//!   参与支援 ⇒ 有矩阵行；有内容 ⇒ 是内容源。于是四情形都能表达：
//!   「正常」（有行有内容）、「纯执行器」（有行无内容）、「直通」（无行有内容）、
//!   「不参与」（无行无内容）；
//! * 直通 lane 不进矩阵，但它的房间激励 H_k·g_k[m]·D 是**已知固定减项**，
//!   进目标右端由别人抵消（§1、§2）；
//! * 每格可置 0（§5）：编译后即 0 系数，运行时零成本、ABI 不变；只用 0/1 门控。
//!
//! 逐列设计方程（§2 原文）：
//!
//! ```text
//! Σ_{n∈A} H_n(f)·F[n][m](f) = g[m]·T(f) − Σ_{k∈P} H_k(f)·g_k[m]·D(f)
//!   A     = 参与支援的 lane 集合（执行器），P = 直通 lane 集合
//!   H_n   : lane n → 皇帝位麦克风的实测传递函数（plant）
//!   g[m]  : 第 m 个内容源的目标增益（g[m]·T 里的 g[m]）
//!   g_k[m]: 第 m 个内容源在 lane k 上的路由增益（线性，已含下混系数）
//!   T     : 带内单位延迟 e^{-j2πf·d0/fs}，d0 = 前视（lookahead）
//!   D     : 直通路径延迟 e^{-j2πf·D/fs}，与执行器侧同一时间基准
//! ```
//! M 列 = M 次独立最小二乘。本模块沿用 solve_joint_inner 的**同一套机器**
//! （扩展而不是重写）：频域匹配滤波迭代 → 每轮因果截断到 filter_len →
//! 逐路 IRLS 预算分配 → 最后按每行「行和峰值 / 自有上限」整体缩放到预算。
//! 缩放是线性的，不改变响应形状，只损失电平。
//!
//! # 备选方案（被否掉的）
//!
//! 1. **每列调一次 solve_joint_with**：被否。它假定方阵 + 对角直通，表达不了
//!    纯执行器与直通 lane，也没法对「行和」统一做预算（行和要跨列，列独立解就丢了这条）；
//! 2. **逐列直接解正规方程（等价于现有伪逆）**：被否。仓库既有结论（tests/joint_budget.rs
//!    的共有陷波工况）是纯伪逆会把电平吃到不可行；迭代 + 因果截断 + IRLS 是已经验证过的那条路；
//! 3. **掩码后重新归一化残差**：被否。§5 只允许「置 0」，不许改动其它格（归一化会改）；
//! 4. **用 Allocation::disabled 表达静音**：被否。它在本仓库的既有语义是
//!    「只做直通」（见 Allocation::disabled 的字段注释），不是静音。
//!
//! # 代价 / 边界
//!
//! * 计算量随 N_A·M·iterations 线性增长（每轮每格一对 FFT）；设计期一次性，
//!   不进实时路径（本模块没有任何 RT 约束，也没有分配限制）；
//! * 只解**加权最小二乘**，不保证目标可达：某列若没有执行器能产生它，feasible
//!   仍可能为真（预算内可达电平），偏差如实报在 response_dev_db /
//!   response_dev_rms_db，不编数；
//! * 输出是设计态 f64 系数：**不**做 ABI 编码、**不**做 f32 量化、**不**决定每格抽头数
//!   （§8 的「单抽头格识别」是编译期另一件事）。
//!
//! # 违背信号（出现下面任一，说明偏离了原目的）
//!
//! * 有人在实时路径（BlockEngine::run_block / Processor::process）里调用本模块；
//! * 有人把「N_A == M」写回调用方当默认假设；
//! * 有人给掩码格写「很小但非 0」的系数；
//! * 有人把 Allocation::disabled 当静音用（这里它是「关支援」，内容仍按直通播出）。

use crate::{
    band_window, eff_lane_limit_lin, validate, Allocation, Cx, JointConfig, JointError, Plans,
    Weighting,
};

/// lane 的 2×2 角色（MATRIX-DESIGN.md §1）：两个布尔**正交**，没有第三个开关。
///
/// | 参与支援 | 有内容 | 名称 | 矩阵行 | 内容源 | 语义 |
/// |---|---|---|---|---|---|
/// | 是 | 是 | 正常 | 有 | 有 | 播自己的内容 + 帮别人抵消 |
/// | 是 | 否 | 纯执行器 | 有 | 无 | 没内容，预算全用于削峰填谷 |
/// | 否 | 是 | 直通 | 无 | 有 | 内容直通 + 全局延迟；其房间激励是已知减项 |
/// | 否 | 否 | 不参与 | 无 | 无 | 不生成任何系数 |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaneRole {
    /// 参与支援：是 ⇒ 有矩阵行（会被求解器当作执行器驱动）。
    pub support: bool,
    /// 有内容：是 ⇒ 这条 lane 真的播出内容（作为内容源或直通来源）。
    pub content: bool,
}

impl LaneRole {
    /// 正常：有行、有内容（播自己的内容 + 帮别人抵消）。
    pub const NORMAL: LaneRole = LaneRole {
        support: true,
        content: true,
    };
    /// 纯执行器：有行、无内容（预算全用于支援）。
    pub const ACTUATOR: LaneRole = LaneRole {
        support: true,
        content: false,
    };
    /// 直通：无行、有内容（内容直通 + 全局延迟，房间激励作为已知减项）。
    pub const PASSTHROUGH: LaneRole = LaneRole {
        support: false,
        content: true,
    };
    /// 不参与：无行、无内容（不生成任何系数）。
    pub const IDLE: LaneRole = LaneRole {
        support: false,
        content: false,
    };

    /// 角色名（报错与报告用）。
    pub fn name(self) -> &'static str {
        match (self.support, self.content) {
            (true, true) => "正常",
            (true, false) => "纯执行器",
            (false, true) => "直通",
            (false, false) => "不参与",
        }
    }
}

/// MIMO 低频支援的矩阵**设计问题**：行 = 参与支援的 lane（N_A），列 = 内容源（M）。
///
/// 输入全是设计期量：plant（实测）、内容路由增益、目标增益、每格掩码、直通延迟。
/// 不涉及 plan 编码、不涉及实时内核。
#[derive(Clone, Debug, PartialEq)]
pub struct MatrixProblem {
    /// 全部 lane 的实测 plant（H_n，实冲激响应，长度任意：不足补零、超出截断）。
    /// 下标与 roles、content_gain 严格对齐。
    /// 「不参与」lane 的 plant 不参与计算，但仍要求合法（长度非 0、有限）。
    pub plants: Vec<Vec<f64>>,
    /// 每条 lane 的 2×2 角色（长度 = lane 数）。
    pub roles: Vec<LaneRole>,
    /// 每条 lane 对每个内容源的增益 g_k[m]（线性，来自路由 cells[].gain_db，含下混系数）。
    /// 行数 = lane 数，每行长度 = 内容源数 M（M >= 1）。
    ///
    /// 一致性要求（不做静默降级）：roles[l].content == false 的 lane 必须全 0；
    /// roles[l].content == true 的 lane 至少要有一个非 0。
    pub content_gain: Vec<Vec<f64>>,
    /// 每列的目标增益 g[m]（g[m]·T 里的 g[m]）。None = 全 1。
    /// 必须是**正**的有限值：反相由 T/− 项的相位表达，不用负目标。
    pub target_gain: Option<Vec<f64>>,
    /// 每格掩码 mask[行序][列序]：false ⇒ 该格系数**严格**为 0（不影响其它格）。
    /// 行序 = 参与支援 lane 的**升序**（与解里的 MatrixSolution::rows 同序）；
    /// 行数 = N_A，每行长度 = M。None = 全开。
    pub mask: Option<Vec<Vec<bool>>>,
    /// 直通路径延迟 D（样本）。None = 用 cfg.lookahead
    /// （部署口径：直通与执行器同一时间基准，误差 <= 1 样本）。
    pub direct_delay: Option<usize>,
}

impl MatrixProblem {
    /// 全 lane 都「参与支援」的构造：有增益的 lane 记为「正常」，增益全 0 的记为「纯执行器」；
    /// 其余字段（target_gain / mask / direct_delay）取默认（全 1 / 全开 / = lookahead）。
    pub fn new(plants: Vec<Vec<f64>>, content_gain: Vec<Vec<f64>>) -> Self {
        let roles = content_gain
            .iter()
            .map(|g| {
                if g.iter().any(|v| *v != 0.0) {
                    LaneRole::NORMAL
                } else {
                    LaneRole::ACTUATOR
                }
            })
            .collect();
        Self {
            plants,
            roles,
            content_gain,
            target_gain: None,
            mask: None,
            direct_delay: None,
        }
    }
}

/// 矩阵解：F[N_A][M]。
///
/// filters[r][m][t] 的行下标是**行序**（lane 号见 rows），不是 lane 号本身——
/// 直通 lane 与不参与 lane 不占行。
#[derive(Clone, Debug)]
pub struct MatrixSolution {
    /// 行 lane 下标（升序）。filters[r] 属于 rows[r]。
    pub rows: Vec<usize>,
    /// 列内容源下标。filters[r][m] 属于 cols[m]（当前恒为 0..M，保留映射位）。
    pub cols: Vec<usize>,
    /// F[N_A][M][tap]：filters[r][m][t]。掩码为 0 的格**严格**全 0.0。
    pub filters: Vec<Vec<Vec<f64>>>,
    /// 每行的复合（行和）峰值增益（dB re 单位内容）。下标 = 行序，lane 号见 rows。
    pub lane_gain_db: Vec<f64>,
    /// 每行的预测数字峰值需求（dBFS）= 内容峰值 + 复合增益。
    pub lane_peak_dbfs: Vec<f64>,
    /// 每行的余量（dB）：上限 − 需求。>= 0 表示满足预算。
    pub lane_margin_db: Vec<f64>,
    /// 允许的复合增益（dB）= max_peak_dbfs − content_peak_dbfs。
    pub gain_limit_db: f64,
    /// 是否满足全部行的预算且达到了要求的电平。
    pub feasible: bool,
    /// 实际达到的目标电平（dB re 单位延迟脉冲）。
    pub level_db: f64,
    /// 预算允许的最大电平（dB）。
    pub max_level_db: f64,
    /// 用户显式要求的电平（若给了）。
    pub requested_level_db: Option<f64>,
    /// IRLS 预算分配实际用掉的轮数（0 = 未启用分配）。
    pub weight_iterations: usize,
    /// 分配是否收敛：所有行满足各自上限 **且** 相邻两轮最大权重变化 < 1%。
    pub weight_converged: bool,
    /// 为了满足预算做的整体回退（dB，<= 0）。
    pub level_backoff_db: f64,
    /// 参与支援 lane 的 plant 带内中位电平（dB）——「原始单路电平」参照。
    pub raw_level_db: f64,
    /// 目标电平相对原始单路电平的差（dB，>0 = 比原始更响）。
    pub level_vs_raw_db: f64,
    /// 每列预测响应相对目标的偏差（dB，评价带内 max）。下标 = 列序。
    pub response_dev_db: Vec<f64>,
    /// 每列预测响应相对目标的偏差（dB，评价带内 RMS）。下标 = 列序。
    pub response_dev_rms_db: Vec<f64>,
    /// 实际迭代轮数。
    pub iterations: usize,
    /// 直通集合（诊断用）：参与支援 = 否、有内容 = 是，不进矩阵、只作固定减项。
    pub passthrough: Vec<usize>,
    /// 实际生效的格掩码 [行序][列序]（true = 允许；与 filters 同形）。
    pub mask: Vec<Vec<bool>>,
}

/// 逐列设计目标（单位电平），见 matrix_targets。
#[derive(Clone, Debug)]
pub struct MatrixTargets {
    /// 参与支援的 lane（升序）＝ 行序。
    pub rows: Vec<usize>,
    /// 直通 lane（不进矩阵，只作目标右端的固定减项）。
    pub passthrough: Vec<usize>,
    /// 内容源列下标（当前恒为 0..M）。
    pub cols: Vec<usize>,
    /// 频点数 = n_fft/2 + 1。
    pub bins: usize,
    /// 频率分辨率（Hz）= fs/n_fft；第 b 个频点 = b·df。
    pub df: f64,
    /// [列序][bin] 满支援目标 Δ_m = g[m]·T − Σ_{k∈P} H_k·g_k[m]·D。
    pub target: Vec<Vec<Cx>>,
    /// [列序][bin] 不做矩阵的自然响应 N_m = Σ_{n∈A} H_n·g_n[m]·D。
    pub natural: Vec<Vec<Cx>>,
}

/// 求解 F[N_A][M]：给定每格掩码、lane 角色与直通延迟，求每行每列的实 FIR。
///
/// 目标（§2，逐列独立）：Σ_{n∈A} H_n·F[n][m] = g[m]·T − Σ_{k∈P} H_k·g_k[m]·D。
///
/// # 关键语义
///
/// * **行 ≠ 列**：行只对应「参与支援」的 lane，列只对应内容源，二者数量独立；
/// * **纯执行器**（有行、无内容）没有自己的内容列，预算全用于支援；
/// * **直通**（无行、有内容）不进矩阵：它的内容按固定延迟 D 播出，房间激励作为已知减项进目标；
/// * **掩码**：置 0 的格系数严格为 0，其它格不受影响（不重归一化）；
/// * Allocation::support：支援强度 0..=1，0 = 完全不支援（矩阵只剩直通基线，c=0），
///   1 = 全支援（目标就是 g[m]·T），中间线性插值；
/// * Allocation::disabled：**关掉该 lane 的支援**（删行），不是静音——它有内容时
///   按 §1 的「直通」处理（内容仍以延迟 D 播出，成为已知减项）。等价于把它的 role 改成
///   LaneRole::PASSTHROUGH（无内容时改成 LaneRole::IDLE）。
///
/// # 失败情形
///
/// * 问题自相矛盾（roles/content_gain 长度不符、有内容却全 0 增益、无内容却有增益、
///   没有参与支援的 lane、某列没人播、mask 形状不符、direct_delay >= filter_len）→
///   JointError::BadConfig；
/// * plant 非法（空 / 含非有限值）→ JointError::BadPlants；
/// * FFT plan 失败 → JointError::Fft。
///
/// 与 solve_joint_with 一致：返回的解总是满足预算（在数值精度内），
/// feasible=false 只在用户显式要求的电平高于可达电平时出现。
pub fn solve_matrix(
    problem: &MatrixProblem,
    cfg: &JointConfig,
    alloc: &Allocation,
) -> Result<MatrixSolution, JointError> {
    if alloc.weighting == Weighting::Global {
        return solve_matrix_inner(problem, cfg, alloc);
    }
    // 与 solve_joint_with 同一条构造性保证：逐路分配的电平永不低于全局缩放。
    let mut g_alloc = alloc.clone();
    g_alloc.weighting = Weighting::Global;
    let global = solve_matrix_inner(problem, cfg, &g_alloc)?;
    let lane = solve_matrix_inner(problem, cfg, alloc)?;
    Ok(if lane.level_db >= global.level_db {
        lane
    } else {
        global
    })
}

/// 校验并展开后的问题（内部用）。
struct Prepared {
    /// 参与支援的 lane（升序）＝ 矩阵行序。
    rows: Vec<usize>,
    /// 直通 lane（参与支援 = 否、有内容 = 是）：不进矩阵，只贡献固定减项。
    passthrough: Vec<usize>,
    /// 每 lane 每内容源的增益 g_k[m]（线性）。
    content_gain: Vec<Vec<f64>>,
    /// 每列目标增益 g[m]。
    target_gain: Vec<f64>,
    /// 生效的格掩码 [行序][列序]。
    mask: Vec<Vec<bool>>,
    /// 直通路径延迟 D（样本）。
    direct_delay: usize,
    /// 内容源数 M。
    n_cols: usize,
}

fn prepare(
    problem: &MatrixProblem,
    cfg: &JointConfig,
    alloc: &Allocation,
) -> Result<Prepared, JointError> {
    // 先走 crate 既有的通用校验（plant 合法、n_fft/filter_len/lookahead/频带/预算/迭代/步长），
    // 其中 per_lane_dbfs 的长度按「全部 lane 数」核对——预算本来就按 lane 报。
    let n_lanes = validate(&problem.plants, cfg)?;
    if problem.roles.len() != n_lanes {
        return Err(JointError::BadConfig(format!(
            "roles 长度 {} 与 lane 数 {n_lanes} 不一致",
            problem.roles.len()
        )));
    }
    if problem.content_gain.len() != n_lanes {
        return Err(JointError::BadConfig(format!(
            "content_gain 行数 {} 与 lane 数 {n_lanes} 不一致",
            problem.content_gain.len()
        )));
    }
    let n_cols = problem.content_gain[0].len();
    if n_cols == 0 {
        return Err(JointError::BadConfig(
            "内容源数 M 必须 >= 1（没有内容列就没有可解的目标）".into(),
        ));
    }
    for (l, g) in problem.content_gain.iter().enumerate() {
        if g.len() != n_cols {
            return Err(JointError::BadConfig(format!(
                "lane {l} 的 content_gain 长度 {} 与内容源数 {n_cols} 不一致",
                g.len()
            )));
        }
        for (m, v) in g.iter().enumerate() {
            if !v.is_finite() {
                return Err(JointError::BadConfig(format!(
                    "lane {l} 内容列 {m} 的增益不是有限值"
                )));
            }
        }
    }
    let target_gain = match &problem.target_gain {
        None => vec![1.0; n_cols],
        Some(v) => {
            if v.len() != n_cols {
                return Err(JointError::BadConfig(format!(
                    "target_gain 长度 {} 与内容源数 {n_cols} 不一致",
                    v.len()
                )));
            }
            for (m, g) in v.iter().enumerate() {
                if !g.is_finite() || *g <= 0.0 {
                    return Err(JointError::BadConfig(format!(
                        "target_gain[{m}]={g} 必须是正的有限值（反相由 T/− 项的相位表达，不用负目标）"
                    )));
                }
            }
            v.clone()
        }
    };
    // 关支援：Allocation::disabled 在这里是「关掉该 lane 的支援」，不是静音
    // （与 crate 既有语义一致：被关掉的那只只做直通）。
    let mut disabled = vec![false; n_lanes];
    for &j in &alloc.disabled {
        if j >= n_lanes {
            return Err(JointError::BadConfig(format!(
                "disabled 里的 lane {j} 越界（只有 {n_lanes} 条 lane）"
            )));
        }
        disabled[j] = true;
    }
    let mut rows = Vec::new();
    let mut passthrough = Vec::new();
    for l in 0..n_lanes {
        let role = problem.roles[l];
        let has_gain = problem.content_gain[l].iter().any(|v| *v != 0.0);
        if role.content && !has_gain {
            return Err(JointError::BadConfig(format!(
                "lane {l} 角色「{}」声明有内容，但 content_gain 全 0（不许静默降级）",
                role.name()
            )));
        }
        if !role.content && has_gain {
            return Err(JointError::BadConfig(format!(
                "lane {l} 角色「{}」声明无内容，但 content_gain 非 0",
                role.name()
            )));
        }
        if role.support && !disabled[l] {
            rows.push(l);
        } else if role.content {
            passthrough.push(l);
        }
    }
    if rows.is_empty() {
        return Err(JointError::BadConfig(
            "没有任何 lane 参与支援（N_A = 0），矩阵无行可解".into(),
        ));
    }
    // 每列至少要有一条 lane 播它：否则该列的目标既不可实现、也没有信号来源。
    for m in 0..n_cols {
        if (0..n_lanes).all(|l| problem.content_gain[l][m] == 0.0) {
            return Err(JointError::BadConfig(format!(
                "内容列 {m} 在没有任何 lane 上被播放（content_gain 全 0）"
            )));
        }
    }
    let mask = match &problem.mask {
        None => vec![vec![true; n_cols]; rows.len()],
        Some(m) => {
            if m.len() != rows.len() {
                return Err(JointError::BadConfig(format!(
                    "mask 行数 {} 与参与支援 lane 数 {} 不一致",
                    m.len(),
                    rows.len()
                )));
            }
            for (r, row) in m.iter().enumerate() {
                if row.len() != n_cols {
                    return Err(JointError::BadConfig(format!(
                        "mask 第 {r} 行长度 {} 与内容源数 {n_cols} 不一致",
                        row.len()
                    )));
                }
            }
            m.clone()
        }
    };
    let direct_delay = problem.direct_delay.unwrap_or(cfg.lookahead);
    if direct_delay >= cfg.filter_len {
        return Err(JointError::BadConfig(format!(
            "direct_delay={direct_delay} 必须小于 filter_len={}（否则直通 δ 落在滤波器长度之外）",
            cfg.filter_len
        )));
    }
    Ok(Prepared {
        rows,
        passthrough,
        content_gain: problem.content_gain.clone(),
        target_gain,
        mask,
        direct_delay,
        n_cols,
    })
}

/// 目标延迟 T（前视 d0）与直通延迟 D 的单位相量（逐频点）。
fn delays(cfg: &JointConfig, direct_delay: usize, bins: usize) -> (Vec<Cx>, Vec<Cx>) {
    let df = cfg.fs / cfg.n_fft as f64;
    let mut t_unit = vec![Cx::new(0.0, 0.0); bins];
    let mut d_unit = vec![Cx::new(0.0, 0.0); bins];
    for b in 0..bins {
        let f = b as f64 * df;
        let ang_t = -2.0 * std::f64::consts::PI * f * cfg.lookahead as f64 / cfg.fs;
        t_unit[b] = Cx::new(ang_t.cos(), ang_t.sin());
        let ang_d = -2.0 * std::f64::consts::PI * f * direct_delay as f64 / cfg.fs;
        d_unit[b] = Cx::new(ang_d.cos(), ang_d.sin());
    }
    (t_unit, d_unit)
}

/// 展开后的三组量：每行每列的直通基线、每列的自然响应、每列的满支援目标。
struct Targets {
    /// [行序][列序][bin]：该格「不做矩阵」时的直通基线 δ@D · g_k[m]（掩码格为 0）。
    base: Vec<Vec<Vec<Cx>>>,
    /// [列序][bin]：不做矩阵时执行器侧的自然响应 N_m = Σ_{n∈A} H_n·g_n[m]·D。
    natural: Vec<Vec<Cx>>,
    /// [列序][bin]：满支援目标 Δ_m = g[m]·T − Σ_{k∈P} H_k·g_k[m]·D。
    tg1: Vec<Vec<Cx>>,
}

fn build_targets(
    prep: &Prepared,
    bins: usize,
    h_all: &[Vec<Cx>],
    t_unit: &[Cx],
    d_unit: &[Cx],
) -> Targets {
    let n_rows = prep.rows.len();
    let n_cols = prep.n_cols;
    let mut base = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_cols]; n_rows];
    for r in 0..n_rows {
        let lane = prep.rows[r];
        for m in 0..n_cols {
            let g = prep.content_gain[lane][m];
            if prep.mask[r][m] && g != 0.0 {
                for (b, bv) in base[r][m].iter_mut().enumerate() {
                    *bv = d_unit[b] * g;
                }
            }
        }
    }
    let mut natural = vec![vec![Cx::new(0.0, 0.0); bins]; n_cols];
    let mut tg1 = vec![vec![Cx::new(0.0, 0.0); bins]; n_cols];
    for m in 0..n_cols {
        for b in 0..bins {
            let mut nat = Cx::new(0.0, 0.0);
            for r in 0..n_rows {
                nat += h_all[prep.rows[r]][b] * base[r][m][b];
            }
            natural[m][b] = nat;
            let mut v = t_unit[b] * prep.target_gain[m];
            for &k in &prep.passthrough {
                let g = prep.content_gain[k][m];
                if g != 0.0 {
                    v -= h_all[k][b] * (d_unit[b] * g);
                }
            }
            tg1[m][b] = v;
        }
    }
    Targets { base, natural, tg1 }
}

/// 逐列设计目标（**单位电平**）——把 §2 的右端单独算出来，供设计评审与测试核对。
///
/// 单位电平指「未乘 level 缩放」的量：求解器实际用的目标是 level × 这里的目标。
/// 方向约定：
///
/// * 满支援目标  Δ_m(f) = g[m]·T(f) − Σ_{k∈P} H_k(f)·g_k[m]·D(f)  → MatrixTargets::target；
/// * 不做矩阵的自然响应  N_m(f) = Σ_{n∈A} H_n(f)·g_n[m]·D(f)  → MatrixTargets::natural；
/// * 求解器实际插值 N_m + support·(Δ_m − N_m)（support = Allocation::support）。
///
/// 这条公开入口的意义：§2 的式子（尤其「直通 lane 的贡献是**已知固定减项**」）可以被
/// 逐频点独立核对，不必依赖迭代求解的收敛程度。
pub fn matrix_targets(
    problem: &MatrixProblem,
    cfg: &JointConfig,
    alloc: &Allocation,
) -> Result<MatrixTargets, JointError> {
    let prep = prepare(problem, cfg, alloc)?;
    let n = cfg.n_fft;
    let bins = n / 2 + 1;
    let mut plans = Plans::new(n)?;
    let mut h_all: Vec<Vec<Cx>> = Vec::with_capacity(problem.plants.len());
    let mut spec = vec![Cx::new(0.0, 0.0); bins];
    for p in &problem.plants {
        plans.forward(p, &mut spec)?;
        h_all.push(spec.clone());
    }
    let (t_unit, d_unit) = delays(cfg, prep.direct_delay, bins);
    let t = build_targets(&prep, bins, &h_all, &t_unit, &d_unit);
    Ok(MatrixTargets {
        rows: prep.rows,
        passthrough: prep.passthrough,
        cols: (0..prep.n_cols).collect(),
        bins,
        df: cfg.fs / n as f64,
        target: t.tg1,
        natural: t.natural,
    })
}

fn solve_matrix_inner(
    problem: &MatrixProblem,
    cfg: &JointConfig,
    alloc: &Allocation,
) -> Result<MatrixSolution, JointError> {
    let prep = prepare(problem, cfg, alloc)?;
    // 配置不得「静默失效」（与 solve_joint_inner 同口径）。
    if !alloc.support.is_finite() || !(0.0..=1.0).contains(&alloc.support) {
        return Err(JointError::BadConfig(format!(
            "support 必须落在 0..=1（收到 {}），不做静默钳位",
            alloc.support
        )));
    }
    if !alloc.weight_gain.is_finite() || alloc.weight_gain < 0.0 {
        return Err(JointError::BadConfig(format!(
            "weight_gain 必须是有限非负数（收到 {}）",
            alloc.weight_gain
        )));
    }
    if alloc.weighting == Weighting::PerLane && cfg.iterations <= alloc.warmup {
        return Err(JointError::BadConfig(format!(
            "iterations({}) 必须大于 warmup({})，否则逐路分配会被静默跳过",
            cfg.iterations, alloc.warmup
        )));
    }

    let n_rows = prep.rows.len();
    let n_cols = prep.n_cols;
    let n_lanes = problem.plants.len();
    let n = cfg.n_fft;
    let bins = n / 2 + 1;
    let df = cfg.fs / n as f64;
    let mut plans = Plans::new(n)?;

    // 1) 全部 lane 的 plant 半谱（直通 lane 的固定减项也要用它们）
    let mut h_all: Vec<Vec<Cx>> = Vec::with_capacity(n_lanes);
    let mut spec = vec![Cx::new(0.0, 0.0); bins];
    for p in &problem.plants {
        plans.forward(p, &mut spec)?;
        h_all.push(spec.clone());
    }
    let in_band = |b: usize| {
        let f = b as f64 * df;
        f >= cfg.band_lo && f <= cfg.band_hi
    };
    let eval_band = |b: usize| {
        let f = b as f64 * df;
        f >= cfg.eval_lo && f <= cfg.eval_hi
    };

    // 「原始单路电平」参照：只统计参与支援的行（它们才是被执行器驱动的那些）。
    let mut mags: Vec<f64> = Vec::new();
    for &lane in &prep.rows {
        for (b, v) in h_all[lane].iter().enumerate() {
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

    // 2) 带窗 + 目标延迟 T + 直通延迟 D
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
    let (t_unit, d_unit) = delays(cfg, prep.direct_delay, bins);

    // 3) 每行的直通基线（δ@D 乘 g_k[m]）、每列的满支援目标 tg1 与「不做矩阵」的自然响应
    let tg_build = build_targets(&prep, bins, &h_all, &t_unit, &d_unit);
    let base = tg_build.base;
    let natural = tg_build.natural;
    let tg1 = tg_build.tg1;
    // 支援强度插值：α=0 ⇒ 目标就是「不做矩阵」的自然响应（c=0 即最优，纯直通基线）；
    // α=1 ⇒ 全支援。中间线性插值（与 crate 既有的 support 语义同构）。
    let alpha = alloc.support;
    let mut tg = vec![vec![Cx::new(0.0, 0.0); bins]; n_cols];
    for m in 0..n_cols {
        for b in 0..bins {
            tg[m][b] = natural[m][b] + (tg1[m][b] - natural[m][b]) * alpha;
        }
    }

    // 4) 分母：Σ_{n∈A} |H_n|² + eps（eps 抑制共有陷波处的长振铃/非因果拖尾）
    let mut s2 = vec![0.0f64; bins];
    for &lane in &prep.rows {
        for (b, v) in h_all[lane].iter().enumerate() {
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

    // 5) 迭代：c[行序][列序][bin]（相对直通基线的修正）。掩码为 0 的格恒不更新 ⇒ 严格 0。
    let mut c: Vec<Vec<Vec<Cx>>> = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_cols]; n_rows];
    let mut resp = vec![vec![Cx::new(0.0, 0.0); bins]; n_cols];
    let mut time = vec![0.0f64; n];
    let mut buf = vec![Cx::new(0.0, 0.0); bins];
    let per_lane = alloc.weighting == Weighting::PerLane;
    let mut lam = vec![1.0f64; n_rows];
    let mut snap: Option<Vec<Vec<Vec<Cx>>>> = None;
    let mut weight_iters = 0usize;
    let mut weight_converged = false;

    for it in 0..cfg.iterations {
        if per_lane && it == alloc.warmup {
            snap = Some(c.clone());
        }
        // 当前预测响应（只看参与支援的行；直通 lane 的贡献已经在目标右端减掉了）
        for m in 0..n_cols {
            resp[m].fill(Cx::new(0.0, 0.0));
        }
        for r in 0..n_rows {
            let hr = &h_all[prep.rows[r]];
            for m in 0..n_cols {
                for b in 0..bins {
                    resp[m][b] += hr[b] * (c[r][m][b] + base[r][m][b]);
                }
            }
        }
        // 匹配滤波修正（逐行拉格朗日权重 λ 把负载从快撞顶的行转走）
        for r in 0..n_rows {
            let inv_lam = 1.0 / lam[r];
            let hr = &h_all[prep.rows[r]];
            for m in 0..n_cols {
                if !prep.mask[r][m] {
                    continue;
                }
                for b in 0..bins {
                    if w[b] == 0.0 {
                        continue;
                    }
                    let e = tg[m][b] - resp[m][b];
                    let gain = cfg.step * w[b] * inv_lam / (s2[b] + eps).max(1e-300);
                    let hv = hr[b];
                    let prod = Cx::new(hv.re * e.re + hv.im * e.im, hv.re * e.im - hv.im * e.re);
                    c[r][m][b] += prod * gain;
                }
            }
        }
        // 因果截断：每条 FIR 逆变换到 time，只保留前 filter_len 点，再正变换回频域。
        // 掩码格恒 0，不必（也不许）做截断——它没有任何系数要截。
        for r in 0..n_rows {
            for m in 0..n_cols {
                if !prep.mask[r][m] {
                    continue;
                }
                plans.inverse(&c[r][m], &mut time)?;
                time.iter_mut().skip(cfg.filter_len).for_each(|v| *v = 0.0);
                plans.forward(&time[..cfg.filter_len], &mut buf)?;
                c[r][m].copy_from_slice(&buf);
            }
        }
        // IRLS：按每行「行和峰值 / 自己的上限」与平均值的比调整权重（与既有一致）。
        if per_lane && it >= alloc.warmup && cfg.iterations > alloc.warmup {
            let old_lam = lam.clone();
            let mut ln_sum = 0.0f64;
            let mut cnt = 0usize;
            let mut ratio = vec![1.0f64; n_rows];
            for r in 0..n_rows {
                let lane = prep.rows[r];
                let mut worst = 0.0f64;
                for b in 0..bins {
                    if w[b] == 0.0 {
                        continue;
                    }
                    let mut rr = Cx::new(0.0, 0.0);
                    for m in 0..n_cols {
                        rr += c[r][m][b] + base[r][m][b];
                    }
                    let lim = eff_lane_limit_lin(cfg, alloc, lane, b as f64 * df).max(1e-300);
                    let rt_b = rr.norm() / lim;
                    if rt_b > worst {
                        worst = rt_b;
                    }
                }
                ratio[r] = worst.max(1e-300);
                ln_sum += ratio[r].ln();
                cnt += 1;
            }
            if cnt > 1 {
                let gm = (ln_sum / cnt as f64).exp();
                for (r, v) in lam.iter_mut().enumerate() {
                    let upd = (ratio[r] / gm).powf(alloc.weight_gain);
                    *v = (*v * upd).clamp(1.0, 1e6);
                }
                // 归一化到最小值 1：只惩罚快撞顶的行，不给任何行放大步长（防发散）。
                let mut mn = f64::INFINITY;
                for v in lam.iter() {
                    if *v < mn {
                        mn = *v;
                    }
                }
                if mn.is_finite() && mn > 0.0 {
                    for v in lam.iter_mut() {
                        *v = (*v / mn).clamp(1.0, 1e6);
                    }
                }
                weight_iters += 1;
                let mut chg = 0.0f64;
                for (r, v) in lam.iter().enumerate() {
                    let d = (*v - old_lam[r]).abs() / old_lam[r].max(1e-12);
                    if d > chg {
                        chg = d;
                    }
                }
                let within = ratio.iter().all(|v| *v <= 1.0);
                weight_converged = within && chg < 0.01;
                if weight_converged {
                    break;
                }
            }
        }
    }

    // 5b) IRLS 是启发式：若分配后的最紧那只不比「未分配」更好，退回未分配的解。
    if per_lane && alloc.revert_if_worse {
        if let Some(s0) = snap {
            let worst_level = |cc: &Vec<Vec<Vec<Cx>>>| -> f64 {
                let mut worst = f64::INFINITY;
                for r in 0..n_rows {
                    let lane = prep.rows[r];
                    for b in 0..bins {
                        if w[b] == 0.0 {
                            continue;
                        }
                        let mut rr = Cx::new(0.0, 0.0);
                        for m in 0..n_cols {
                            rr += cc[r][m][b] + base[r][m][b];
                        }
                        let lim = eff_lane_limit_lin(cfg, alloc, lane, b as f64 * df).max(1e-300);
                        let v = lim / rr.norm().max(1e-300);
                        if v < worst {
                            worst = v;
                        }
                    }
                }
                if worst.is_finite() {
                    worst
                } else {
                    0.0
                }
            };
            if worst_level(&s0) > worst_level(&c) * (1.0 + 1e-12) {
                c = s0;
            }
        }
    }

    // 6) 单位目标下的行和峰值 → 可达到的最大电平（逐行配对取最紧，与既有一致）
    let mut row_unit = vec![vec![Cx::new(0.0, 0.0); bins]; n_rows];
    let mut lane_gain_unit = vec![0.0f64; n_rows];
    for r in 0..n_rows {
        for m in 0..n_cols {
            for b in 0..bins {
                row_unit[r][b] += c[r][m][b] + base[r][m][b];
            }
        }
        lane_gain_unit[r] = row_unit[r].iter().fold(0.0f64, |mx, v| mx.max(v.norm()));
    }
    let mut level_lin = f64::INFINITY;
    for r in 0..n_rows {
        let g = lane_gain_unit[r];
        if g <= 0.0 {
            continue; // 整行不出声（整行被掩码），不该把整体电平压到 0
        }
        let lim = cfg.budget.lane_gain_limit(prep.rows[r]).max(1e-300);
        let v = lim / g;
        if v < level_lin {
            level_lin = v;
        }
    }
    // 逐频段上限：缩放是全局的，任一频点超限都会把整体电平压下来（保护语义，取最紧）。
    if !alloc.band_caps.is_empty() {
        for r in 0..n_rows {
            let lane = prep.rows[r];
            let base_limit = cfg.budget.lane_gain_limit(lane);
            for b in 0..bins {
                if w[b] == 0.0 {
                    continue;
                }
                let cap = eff_lane_limit_lin(cfg, alloc, lane, b as f64 * df);
                if cap >= base_limit {
                    continue; // 该频点没有更紧的频段上限
                }
                let v = cap / row_unit[r][b].norm().max(1e-300);
                if v < level_lin {
                    level_lin = v;
                }
            }
        }
    }
    if !level_lin.is_finite() {
        level_lin = 0.0;
    }
    let max_level_db = 20.0 * level_lin.max(1e-300).log10();
    let mut level_db = match cfg.level_db {
        Some(l) if l.is_finite() => l.min(max_level_db),
        _ => max_level_db,
    };
    if !level_db.is_finite() {
        level_db = max_level_db;
    }
    let level = 10f64.powf(level_db / 20.0);

    // 7) 最终 FIR：level·(c + 直通基线)，掩码格严格 0。
    let mut filters: Vec<Vec<Vec<f64>>> = Vec::with_capacity(n_rows);
    for r in 0..n_rows {
        let lane = prep.rows[r];
        let mut row: Vec<Vec<f64>> = Vec::with_capacity(n_cols);
        for m in 0..n_cols {
            let mut f = vec![0.0f64; cfg.filter_len];
            if prep.mask[r][m] {
                plans.inverse(&c[r][m], &mut time)?;
                for (t, v) in f.iter_mut().enumerate() {
                    *v = level * time[t];
                }
                let g = prep.content_gain[lane][m];
                if g != 0.0 {
                    // 直通基线是 δ@D：频域就是 d_unit·g，逆变换即 index D 处的 g
                    f[prep.direct_delay] += level * g;
                }
            }
            row.push(f);
        }
        filters.push(row);
    }

    // 8) 复核：每行复合增益 / 峰值需求 / 余量（用最终 FIR 的 FFT 独立算一遍，不信自报）
    let mut lane_gain_db = vec![0.0f64; n_rows];
    let mut lane_peak_dbfs = vec![0.0f64; n_rows];
    let mut lane_margin_db = vec![0.0f64; n_rows];
    let mut spec_f = vec![vec![vec![Cx::new(0.0, 0.0); bins]; n_cols]; n_rows];
    let mut spec_row = vec![vec![Cx::new(0.0, 0.0); bins]; n_rows];
    for r in 0..n_rows {
        for m in 0..n_cols {
            plans.forward(&filters[r][m], &mut buf)?;
            spec_f[r][m].copy_from_slice(&buf);
            for b in 0..bins {
                spec_row[r][b] += buf[b];
            }
        }
    }
    for r in 0..n_rows {
        let lane = prep.rows[r];
        let g = spec_row[r].iter().fold(0.0f64, |mx, v| mx.max(v.norm()));
        lane_gain_db[r] = 20.0 * g.max(1e-300).log10();
        lane_peak_dbfs[r] = cfg.budget.content_peak_dbfs + lane_gain_db[r];
        let lim_db = match &cfg.budget.per_lane_dbfs {
            Some(v) if lane < v.len() => v[lane],
            _ => cfg.budget.max_peak_dbfs,
        };
        lane_margin_db[r] = lim_db - lane_peak_dbfs[r];
    }

    // 9) 每列响应偏差（相对目标 level·tg[m]；比目标低 60 dB 以上的频点不参与相对偏差）
    let mut response_dev_db = vec![0.0f64; n_cols];
    let mut response_dev_rms_db = vec![0.0f64; n_cols];
    for m in 0..n_cols {
        let mut tg_max = 0.0f64;
        for b in 0..bins {
            if eval_band(b) {
                tg_max = tg_max.max(tg[m][b].norm());
            }
        }
        let floor = tg_max * 1e-3;
        let mut worst = 0.0f64;
        let mut acc = 0.0f64;
        let mut cnt = 0usize;
        for b in 0..bins {
            if !eval_band(b) {
                continue;
            }
            let want = tg[m][b].norm();
            if want <= floor {
                continue;
            }
            let mut rr = Cx::new(0.0, 0.0);
            for r in 0..n_rows {
                rr += h_all[prep.rows[r]][b] * spec_f[r][m][b];
            }
            let dev = 20.0 * (rr.norm().max(1e-300) / (level * want).max(1e-300)).log10();
            worst = worst.max(dev.abs());
            acc += dev * dev;
            cnt += 1;
        }
        response_dev_db[m] = worst;
        response_dev_rms_db[m] = if cnt > 0 {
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

    Ok(MatrixSolution {
        rows: prep.rows.clone(),
        cols: (0..n_cols).collect(),
        filters,
        lane_gain_db,
        lane_peak_dbfs,
        lane_margin_db,
        gain_limit_db: cfg.budget.allowed_gain_db(),
        feasible,
        level_db,
        max_level_db,
        requested_level_db: cfg.level_db,
        weight_iterations: weight_iters,
        weight_converged,
        level_backoff_db: level_db - max_level_db,
        raw_level_db,
        level_vs_raw_db: level_db - raw_level_db,
        response_dev_db,
        response_dev_rms_db,
        iterations: cfg.iterations,
        passthrough: prep.passthrough.clone(),
        mask: prep.mask.clone(),
    })
}
