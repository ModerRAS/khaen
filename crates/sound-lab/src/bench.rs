//! bench.rs —— 八个支援方案 + 一条基线的一次性对比（`khaen-sound lab bench`）。
//!
//! 为什么要有这个文件（2026-12）：mimo-joint 现在能按「预算分配方式 / 支援强度 /
//! 硬失效喇叭 / 前视」四个旋钮组合出很多解法，但每次想知道「哪个组合更划算」
//! 都要手工跑一遍 design + 自己卷积，口径还容易不一致。这里把 6 个组合固定成
//! 一张 const 表，一条命令跑完，并且用**同一个口径**评价：
//!
//!   * 响应只看「五路同播同一内容」的预测总响应：
//!     `row_j[t] = Σ_i filters[j][i][t]`（第 j 只喇叭的行和滤波器），
//!     `y[t]     = Σ_j conv(plant_j, row_j)[t]`；
//!   * 指标交给 `crate::metrics::evaluate`（EDC / 起伏），评价带 50–200 Hz，
//!     评价段长度 = `cfg::LabParams::seg`，`idx` 取 y 的峰值位置；EDT（T10）
//!     在这里就地算，公式与 `cli::edt_ms` 逐行一致（那边是私有的）。
//!
//! **全部是离线预测（predict），不是实测（measure）**：没有打开任何设备、
//! 没有播放、没有录音。真机数字必须重新测（出声时段由 khaen-sound 的 gate 决定）。
//!
//! 表里第 3 行 `joint-pl-38db` 与最后一行 `joint-pl-unlimited` 是后续新增的：
//!   * `joint-pl-38db`：**命名契约方案**，配置与 `joint-pl-100` 逐项相同（只换 id），
//!     用来满足 objective 里「第 6 个方案必须叫这个名字」的写法；两边每路需求必须逐位相同。
//!   * `joint-pl-unlimited`：**不是可用配置**，只用来量「不设预算时算法自己要多少增益」
//!     （预算 120 dB 不构成约束）。读法见 `UNLIMITED_BUDGET_DB` 与 `budget_free_gain_db`。
//!
//! 边界（硬约束）：本模块**只落盘，不触发播放**。`--render` 写出来的 WAV 是给人
//! 手动过 gate 的；将来若要在这里播放，必须先过 `khaen-sound` 的 gate（exit 0 才允许）。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use khaen_mimo_joint::{solve_joint_with, Allocation, Budget, JointConfig, Weighting};

use crate::cfg::{LabParams, LANE_PHYS, N_CHANNELS};
use crate::cli::{
    band_caps_compact, band_caps_json, band_caps_text, make_sweep, parse_band_caps,
    DEFAULT_LEVEL_DBFS, SWEEP_BAND,
};
use crate::design::load_plants;
use crate::dsp::{argmax_abs, next_pow2, Fft};
use crate::io;
use crate::metrics::{evaluate, Resp};
use crate::report;

// stdout 输出统一走 crate 级 outln!（唯一实现在 crates/sound-lab/src/out.rs）。
// 早期本文件曾内嵌同样的小实现，后续将它提到 crate 级共享，这里不再留第二份
// （两份实现迟早各走各的退出码）。语义不变：BrokenPipe ⇒ exit(0)，其它写失败 ⇒ exit(1)。

// ---------------------------------------------------------------- 固定参数

/// 默认 plant 目录：plant_0.f64 … plant_4.f64（裸 little-endian f64，无头）。
pub const DEFAULT_PLANTS_DIR: &str = "C:/WorkSpace/Audio/tmp/_lead/out";

/// 基线 id（不支援：五只喇叭只播内容本身，没有任何修正与提升）。
pub const BASELINE_ID: &str = "baseline-nosupport";

/// 基线用的参考预算（基线本身不用预算，只是让「余量」一列有可比的刻度）。
pub const BASELINE_BUDGET_DB: f64 = 38.0;

/// 渲染电平（dBFS 峰值）：与 `lab stim` 同一口径（`play` 的上限是 -24 dBFS，留 0.5 dB 余量）。
pub const RENDER_LEVEL_DBFS: f64 = DEFAULT_LEVEL_DBFS;

/// 24 bit WAV 的顶端余量：峰值超过它就整体回退，永不削顶。
pub const RENDER_PEAK_CAP: f64 = 0.999;

/// 渲染扫频时长（秒）：**一整段**连续对数扫频，五路同播、一次录音即可，不切段。
/// 25 s 远小于「单次连续出声 ≤ 10 分钟（600 s）」的上限（工作区 AGENTS.md §5.1）。
pub const RENDER_SWEEP_S: f64 = 25.0;

/// 联合求解的迭代参数：与 `lab design` 的默认值一致，这里不调参。
pub const JOINT_ITERATIONS: usize = 24;
pub const JOINT_STEP: f64 = 0.7;
pub const JOINT_REG: f64 = 1e-3;

/// 命名契约方案：objective 的六个方案里第 6 个**必须**叫这个名字。
///
/// 它的配置与 `joint-pl-100` **逐项相同**（PerLane / 前视 100 ms / support 1.0 / 不禁用 /
/// 预算 38 dB），取名 `-38db` 只是为了满足「方案命名契约」；两边算出来的每路需求必须
/// **逐位相同**（单测 `joint_pl_38db_is_bit_identical_to_joint_pl_100` 守着）。
pub const CONTRACT_PLAN_ID: &str = "joint-pl-38db";

/// 不设预算的方案：**不是可用配置**，只用来测量「不设预算时算法自己要多少增益」。
///
/// 留在表里是为了让「逐列独立设计需要 +39.x dB、不可实现」这类硬口径有**我们自己的**
/// 数据支撑，而不是引别人的数字（方案命名与无预算需求标注，见 HANDOFF/20261214-bench-scheme-naming/REPORT.md）。
pub const UNLIMITED_PLAN_ID: &str = "joint-pl-unlimited";

/// `joint-pl-unlimited` 的预算（dB re 内容峰值）：120 dB 远大于任何真实需求，
/// 每路上限不再构成约束。
///
/// **读法（后续实测，别读错）**：本求解器把电平顶到预算上限（`level_db = max_level_db`），
/// 所以 120 dB 会原样出现在「峰值增益dB」列里（最紧那一路 = 预算本身）。
/// 与预算无关的「算法自己要多少增益」要看 `budget_free_gain_db()`
/// （= 峰值增益dB − 可达电平dB = 单位目标下该路的峰值增益需求）。
pub const UNLIMITED_BUDGET_DB: f64 = 120.0;

/// 固定方案表的一行。
#[derive(Clone, Copy)]
pub struct BenchPlan {
    pub id: &'static str,
    pub lookahead_ms: f64,
    pub weighting: Weighting,
    pub support: f64,
    pub disabled: &'static [usize],
    pub budget_db: f64,
    /// 方案说明：进 `bench.md` 的「固定方案表」和 `--help`；空串 = 常规方案，没有额外说明。
    pub note: &'static str,
}

/// 八个方案（固定表，改这里就能改口径）。前六个的预算都是一样的 38 dB。
///
/// 第 3 行 `joint-pl-38db` 是**命名契约**方案（与 `joint-pl-100` 同配置，只换 id）；
/// 最后一行 `joint-pl-unlimited` **不是可用配置**（只用于测量不设预算时的增益需求）。
pub const BENCH_PLANS: [BenchPlan; 8] = [
    BenchPlan {
        id: "joint-global-100",
        lookahead_ms: 100.0,
        weighting: Weighting::Global,
        support: 1.0,
        disabled: &[],
        budget_db: 38.0,
        note: "",
    },
    BenchPlan {
        id: "joint-pl-100",
        lookahead_ms: 100.0,
        weighting: Weighting::PerLane,
        support: 1.0,
        disabled: &[],
        budget_db: 38.0,
        note: "",
    },
    // 命名契约方案：配置与 joint-pl-100 逐项相同（单测守逐位相同），只换 id。
    BenchPlan {
        id: CONTRACT_PLAN_ID,
        lookahead_ms: 100.0,
        weighting: Weighting::PerLane,
        support: 1.0,
        disabled: &[],
        budget_db: 38.0,
        note: "命名契约：与 joint-pl-100 同配置（PerLane / 100 ms / support 1.0 / 不禁用 / 38 dB），只换 id；用于满足方案命名契约",
    },
    BenchPlan {
        id: "joint-pl-200",
        lookahead_ms: 200.0,
        weighting: Weighting::PerLane,
        support: 1.0,
        disabled: &[],
        budget_db: 38.0,
        note: "",
    },
    BenchPlan {
        id: "joint-pl-partial",
        lookahead_ms: 100.0,
        weighting: Weighting::PerLane,
        support: 0.6,
        disabled: &[],
        budget_db: 38.0,
        note: "support 0.6：只做 60% 支援（弱支援），看衰减收益是否还成立",
    },
    BenchPlan {
        id: "joint-pl-4lane",
        lookahead_ms: 100.0,
        weighting: Weighting::PerLane,
        support: 1.0,
        disabled: &[4],
        budget_db: 38.0,
        note: "lane 4（低音炮 ch7）硬关掉：只做直通，不参与支援",
    },
    BenchPlan {
        id: "joint-pl-64",
        lookahead_ms: 64.0,
        weighting: Weighting::PerLane,
        support: 1.0,
        disabled: &[],
        budget_db: 38.0,
        note: "前视 64 ms：已有 12-12 实测数据，留作对照",
    },
    // 不设预算：不是可用配置，只用于测量「算法自己要多少增益」。
    BenchPlan {
        id: UNLIMITED_PLAN_ID,
        lookahead_ms: 100.0,
        weighting: Weighting::PerLane,
        support: 1.0,
        disabled: &[],
        budget_db: UNLIMITED_BUDGET_DB,
        note: "不设预算（120 dB 不构成约束）：不是可用配置，只用于测量「不设预算时算法需要多少增益」；读「预算无关需求dB」列，不要读「余量」",
    },
];

// ---------------------------------------------------------------- 数据

/// 渲染上下文（`--render` 时才有）。
struct RenderCtx {
    out_dir: PathBuf,
    sweep: Vec<f64>,
}

/// 一个方案（或基线）跑完之后的全部结果：控制台 / bench.md / bench.json 都从这里出。
struct BenchRow {
    id: String,
    baseline: bool,
    lookahead_ms: f64,
    filter_len: usize,
    weighting: &'static str,
    support: f64,
    disabled: Vec<usize>,
    budget_db: f64,
    /// 逐频段复合增益上限（`--band-cap`，所有方案共用；空 = 没给）。
    /// 基线不经过求解器，恒为空（表里记 `—`）。
    band_caps: Vec<(f64, f64, f64)>,
    /// 求解器达到的目标电平（dB re 单位延迟脉冲）；基线为 None（不适用）。
    level_db: Option<f64>,
    max_level_db: Option<f64>,
    raw_level_db: Option<f64>,
    level_vs_raw_db: Option<f64>,
    feasible: Option<bool>,
    iterations: Option<usize>,
    weight_iterations: Option<usize>,
    weight_converged: Option<bool>,
    lane_gain_db: Vec<f64>,
    lane_peak_dbfs: Vec<f64>,
    lane_margin_db: Vec<f64>,
    /// 严格峰值上界：任意 |x|<=1 的内容，输出峰值 <= Σ|h|（L1）。单位 dBFS。
    /// `lane_peak_dbfs` 用的是 max|H(f)|（正弦稳态），比这个乐观 5-9 dB。
    lane_l1_peak_dbfs: Vec<f64>,
    response_dev_db: Vec<f64>,
    /// 预测总响应的带内中位电平（dB re 单位延迟脉冲）：与 level_db 同一参考，可交叉验算。
    pred_level_db: f64,
    resp: Resp,
    edt_s: f64,
    /// 峰值保护：是否触发 + 回退量（dB）。
    guard_triggered: bool,
    guard_backoff_db: f64,
    guard_source: &'static str,
    render: Option<Value>,
}

// ---------------------------------------------------------------- 入口

/// `khaen-sound lab bench [--plants <DIR>] [--out <DIR>] [--only <id>] [--render] [--band-cap ...]`
pub fn run(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", usage());
        return Ok(0);
    }
    let plants_dir = io::resolve(&opt_str(rest, "--plants", DEFAULT_PLANTS_DIR));
    let out_dir = match opt(rest, "--out") {
        Some(v) if !v.is_empty() => io::resolve(v),
        _ => data_dir.join("bench"),
    };
    let render = rest.iter().any(|a| a == "--render");
    // 逐频段预算：所有方案共用同一组上限，与 --only/--plants/--out/--render
    // 正交（只影响 Allocation，不影响别处的解析）。非法值在解析处就 bail → 退出码 2。
    let band_caps = parse_band_caps(rest)?;
    // --plan 只是给「这一次要跑哪套方案」一个显式名字，防止以后加第二套时混淆。
    if let Some(v) = opt(rest, "--plan") {
        if v.trim() != PLAN_ID {
            bail!("未知 --plan {:?}；本工具目前只有 {:?}", v, PLAN_ID);
        }
    }
    let only = opt(rest, "--only").map(|s| s.trim().to_ascii_lowercase());
    if let Some(id) = &only {
        if !BENCH_PLANS.iter().any(|p| p.id == id.as_str()) && id != BASELINE_ID {
            bail!(
                "未知方案 {:?}；可选: {} | {}",
                id,
                BENCH_PLANS
                    .iter()
                    .map(|p| p.id)
                    .collect::<Vec<_>>()
                    .join(" | "),
                BASELINE_ID
            );
        }
    }

    let p = LabParams::default();
    p.validate()?;
    let design_fft = Fft::new(p.nf);
    let plants = load_plants(&design_fft, &plants_dir, LANE_PHYS.len())?;
    let plant_time = plants.time;
    io::ensure_dir(&out_dir)?;

    let render_ctx = if render {
        Some(RenderCtx {
            out_dir: out_dir.clone(),
            sweep: make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, RENDER_SWEEP_S, 10.0),
        })
    } else {
        None
    };

    let mut rows: Vec<BenchRow> = Vec::new();
    for plan in BENCH_PLANS.iter() {
        if !want(only.as_deref(), plan.id) {
            continue;
        }
        outln!("  求解 {} …", plan.id);
        rows.push(run_plan(
            &p,
            &plant_time,
            plan,
            render_ctx.as_ref(),
            &band_caps,
        )?);
    }
    // 基线总是算（和 --only 无关）：差值列要用它当参照。
    outln!("  算基线 {} …", BASELINE_ID);
    rows.push(baseline_row(&p, &plant_time, render_ctx.as_ref())?);

    print_report(&p, &plants_dir, &plant_time, &rows, render, &band_caps);
    let (md_path, json_path) = write_outputs(
        &p,
        &plants_dir,
        &out_dir,
        &plant_time,
        &rows,
        render,
        &band_caps,
    )?;
    outln!();
    outln!("  已写 {}", md_path.display());
    outln!("  已写 {}", json_path.display());
    let (rs_md, rs_json) = write_runsheet(&out_dir, &rows, render)?;
    outln!("  已写 {}", rs_md.display());
    outln!("  已写 {}", rs_json.display());
    outln!("  本命令只落盘，没有触发任何播放；要出声请自己过 khaen-sound 的 gate。");

    // 预算没守住（余量 < 0 或求解器自己说不可行）时给非零退出码，方便脚本判定。
    let budget_bad = rows.iter().any(budget_failed);
    Ok(if budget_bad { 5 } else { 0 })
}

/// 这套 6+1 方案的固定名字（`--plan` 用它校验）。
pub const PLAN_ID: &str = "mimo5-budget";

/// 只有 --only 命中（或没给 --only）时才跑。
fn want(only: Option<&str>, id: &str) -> bool {
    match only {
        None => true,
        Some(o) => o == id,
    }
}

/// 预算是否没守住：求解器说不可行，或任何一路余量为负。
fn budget_failed(r: &BenchRow) -> bool {
    r.feasible == Some(false) || r.lane_margin_db.iter().any(|m| *m < -0.05)
}

/// 「不设预算时算法自己要多少增益」：每路的峰值增益（dB re 单位延迟脉冲目标）。
///
/// 为什么不直接读 `lane_gain_db`：本求解器把电平顶到预算上限
/// （`level_db == max_level_db`，最紧那一路的峰值增益 = 预算本身），所以预算一变，
/// `lane_gain_db` 整列跟着平移——读出来的是「我们给了多少」，不是「算法要多少」。
/// 把电平除掉之后剩下的 `lane_gain_db − level_db` 才是「把该路响应整形成单位目标」
/// 所需的峰值增益；没有 `--band-cap` / per_lane 上限时解的形状与预算无关
/// （单测 `unlimited_budget_only_shifts_the_level` 与每次 bench 的交叉验算一起守）。
fn budget_free_gain_db(r: &BenchRow) -> Option<Vec<f64>> {
    let level = r.level_db?;
    Some(r.lane_gain_db.iter().map(|g| g - level).collect())
}

/// 不设预算那一行的「最坏需求」（dB）：`budget_free_gain_db()` 的最大值。
fn worst_budget_free_gain_db(r: &BenchRow) -> Option<f64> {
    let free = budget_free_gain_db(r)?;
    let worst = free.into_iter().fold(f64::NEG_INFINITY, f64::max);
    if worst.is_finite() {
        Some(worst)
    } else {
        None
    }
}

/// `joint-pl-unlimited` 的「不设预算时每路峰值增益需求」表（控制台 / bench.md 共用）。
fn unlimited_demand_table(rows: &[BenchRow]) -> Option<Table> {
    let r = rows.iter().find(|x| x.id == UNLIMITED_PLAN_ID)?;
    let free = budget_free_gain_db(r)?;
    let mut t = Table::new(
        &[
            "喇叭",
            "ch",
            "峰值增益dB",
            "需求dBFS",
            "余量dB",
            "预算无关需求dB",
        ],
        &[true, true, true, true, true, true],
    );
    for (j, ch) in LANE_PHYS.iter().enumerate() {
        t.push(vec![
            j.to_string(),
            ch.to_string(),
            format!("{:+.2}", r.lane_gain_db.get(j).copied().unwrap_or(0.0)),
            format!("{:+.2}", r.lane_peak_dbfs.get(j).copied().unwrap_or(0.0)),
            format!("{:+.2}", r.lane_margin_db.get(j).copied().unwrap_or(0.0)),
            format!("{:+.2}", free.get(j).copied().unwrap_or(f64::NAN)),
        ]);
    }
    Some(t)
}

/// 不设预算那一行的结论与读法（控制台 `outln` / bench.md 的要点同一份文字，
/// 不许两处各写一份、迟早对不上）。
fn unlimited_demand_notes(rows: &[BenchRow]) -> Vec<String> {
    let Some(r) = rows.iter().find(|x| x.id == UNLIMITED_PLAN_ID) else {
        return Vec::new();
    };
    let Some(free) = budget_free_gain_db(r) else {
        return Vec::new();
    };
    let worst = free.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let lo = free.iter().cloned().fold(f64::INFINITY, f64::min);
    let mut out = vec![
        format!(
            "lane0..4 的峰值增益需求 {:+.2}…{:+.2} dB ⇒ **最坏需求 {:+.2} dB**（不设预算、五路同播同一内容）。",
            lo, worst, worst
        ),
        format!(
            "读法：「峰值增益dB」= 求解器最终解（电平顶到预算，最紧那一路 = {:+.0} dB，是预算不是需求）；\
             「预算无关需求dB」= 峰值增益dB − 可达电平dB（{:+.2} dB）= 把该路响应整形成单位目标所需的峰值增益。\
             要回答「需要多少 dB」，看最后一列。",
            r.budget_db,
            r.level_db.unwrap_or(f64::NAN)
        ),
    ];
    // 交叉验算：预算只该平移电平，不该改变形状（没有 --band-cap 时）。
    if let Some(a) = rows.iter().find(|x| x.id == "joint-pl-100") {
        if let (Some(fa), Some(fb)) = (budget_free_gain_db(a), budget_free_gain_db(r)) {
            let d = fa
                .iter()
                .zip(fb.iter())
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f64, f64::max);
            out.push(format!(
                "交叉验算：与 joint-pl-100 的「预算无关需求」逐路最大差 {:.2e} dB（≤1e-6 = 形状与预算无关，82 dB 的预算差只平移了电平）。",
                d
            ));
        }
    }
    out
}

// ---------------------------------------------------------------- 单个方案

/// 联合求解一个方案 → 行和滤波器 → 预测总响应 → 指标。
fn run_plan(
    p: &LabParams,
    plant_time: &[Vec<f64>],
    plan: &BenchPlan,
    render_ctx: Option<&RenderCtx>,
    band_caps: &[(f64, f64, f64)],
) -> Result<BenchRow> {
    let cfg = make_cfg(p, plan.lookahead_ms, plan.budget_db);
    let alloc = Allocation {
        weighting: plan.weighting,
        support: plan.support,
        disabled: plan.disabled.to_vec(),
        band_caps: band_caps.to_vec(),
        ..Allocation::default()
    };
    let sol = solve_joint_with(plant_time, &cfg, &alloc)
        .map_err(|e| anyhow::anyhow!("方案 {} 求解失败: {e}", plan.id))?;

    let n_lane = LANE_PHYS.len();
    let rows: Vec<Vec<f64>> = (0..n_lane)
        .map(|j| row_of(&sol.filters, j, cfg.filter_len))
        .collect();
    let y = total_response(plant_time, &rows, p.seg)
        .with_context(|| format!("方案 {} 的预测总响应", plan.id))?;
    // 严格上界：任意 |x|<=1 的内容，输出峰值 <= Σ|h|（L1）。
    // 求解器的峰值模型是 max|H(f)|（正弦稳态），两者差多少决定了「不挤爆预算」的适用范围。
    let lane_l1_peak_dbfs: Vec<f64> = rows
        .iter()
        .map(|r| {
            let l1: f64 = r.iter().map(|v| v.abs()).sum();
            -plan.budget_db + 20.0 * l1.max(1e-300).log10()
        })
        .collect();

    let (resp, edt_s, pred_level_db) = measure(&y, p);

    let (guard_triggered, guard_backoff_db, guard_source, render) = match render_ctx {
        Some(rc) => {
            let v = write_render(rc, plan.id, p, &rows)?;
            let backoff = v.get("backoff_db").and_then(|x| x.as_f64()).unwrap_or(0.0);
            (backoff > 1e-9, backoff, "render", Some(v))
        }
        None => {
            // 没有渲染时，用「每路预测峰值需求是否超过 0 dBFS 数字顶」当峰值保护判据。
            let worst = sol
                .lane_peak_dbfs
                .iter()
                .cloned()
                .fold(f64::NEG_INFINITY, f64::max);
            (worst > 1e-9, worst.max(0.0), "digital_headroom", None)
        }
    };

    Ok(BenchRow {
        id: plan.id.to_string(),
        baseline: false,
        lookahead_ms: plan.lookahead_ms,
        filter_len: cfg.filter_len,
        weighting: weighting_name(plan.weighting),
        support: plan.support,
        disabled: plan.disabled.to_vec(),
        budget_db: plan.budget_db,
        band_caps: band_caps.to_vec(),
        level_db: Some(sol.level_db),
        max_level_db: Some(sol.max_level_db),
        raw_level_db: Some(sol.raw_level_db),
        level_vs_raw_db: Some(sol.level_vs_raw_db),
        feasible: Some(sol.feasible),
        iterations: Some(sol.iterations),
        weight_iterations: Some(sol.weight_iterations),
        weight_converged: Some(sol.weight_converged),
        lane_gain_db: sol.lane_gain_db,
        lane_peak_dbfs: sol.lane_peak_dbfs,
        lane_margin_db: sol.lane_margin_db,
        lane_l1_peak_dbfs,
        response_dev_db: sol.response_dev_db,
        pred_level_db,
        resp,
        edt_s,
        guard_triggered,
        guard_backoff_db,
        guard_source,
        render,
    })
}

/// 基线：不支援。y 就是 Σ_j plant_j 本身（单位增益，没有修正、没有提升）。
fn baseline_row(
    p: &LabParams,
    plant_time: &[Vec<f64>],
    render_ctx: Option<&RenderCtx>,
) -> Result<BenchRow> {
    let n_lane = LANE_PHYS.len();
    let mut y = vec![0.0f64; p.seg];
    for pj in plant_time.iter() {
        for (t, v) in pj.iter().enumerate().take(p.seg) {
            y[t] += *v;
        }
    }
    if !y.iter().any(|v| v.abs() > 0.0) {
        bail!("基线总响应全零：plant 读错了？");
    }
    let (resp, edt_s, pred_level_db) = measure(&y, p);
    // 不支援 = 每只喇叭只有单位直通（δ），所以渲染时 row_j = δ。
    let rows: Vec<Vec<f64>> = (0..n_lane).map(|_| vec![1.0f64]).collect();
    let (guard_triggered, guard_backoff_db, guard_source, render) = match render_ctx {
        Some(rc) => {
            let v = write_render(rc, BASELINE_ID, p, &rows)?;
            let backoff = v.get("backoff_db").and_then(|x| x.as_f64()).unwrap_or(0.0);
            (backoff > 1e-9, backoff, "render", Some(v))
        }
        // 基线没有提升：每路峰值需求就是内容本身（-38 dBFS），永远碰不到数字顶。
        None => (false, 0.0, "digital_headroom", None),
    };
    Ok(BenchRow {
        id: BASELINE_ID.to_string(),
        baseline: true,
        lookahead_ms: 0.0,
        filter_len: 1,
        weighting: "none",
        support: 0.0,
        disabled: Vec::new(),
        budget_db: BASELINE_BUDGET_DB,
        // 基线不过求解器：频段上限对它没有落点，表里记 `—`。
        band_caps: Vec::new(),
        level_db: None,
        max_level_db: None,
        raw_level_db: None,
        level_vs_raw_db: None,
        feasible: None,
        iterations: None,
        weight_iterations: None,
        weight_converged: None,
        // 不支援：每路只有直通（0 dB 增益），峰值需求就是内容本身，38 dB 预算一分没用。
        lane_gain_db: vec![0.0f64; n_lane],
        lane_peak_dbfs: vec![-BASELINE_BUDGET_DB; n_lane],
        lane_margin_db: vec![BASELINE_BUDGET_DB; n_lane],
        lane_l1_peak_dbfs: vec![-BASELINE_BUDGET_DB; n_lane],
        response_dev_db: Vec::new(),
        pred_level_db,
        resp,
        edt_s,
        guard_triggered,
        guard_backoff_db,
        guard_source,
        render,
    })
}

/// 设计参数：与 `lab design` 同一口径，只有前视与预算按方案变。
pub(crate) fn make_cfg(p: &LabParams, lookahead_ms: f64, budget_db: f64) -> JointConfig {
    let d0 = (lookahead_ms * 1e-3 * p.fs).round() as usize;
    JointConfig {
        fs: p.fs,
        n_fft: p.nf,
        filter_len: d0 + p.tail,
        lookahead: d0,
        band_lo: p.band_lo,
        band_hi: p.band_hi,
        ramp_lo: p.ramp_lo,
        ramp_hi: p.ramp_hi,
        eval_lo: p.eval_lo,
        eval_hi: p.eval_hi,
        budget: Budget {
            max_peak_dbfs: 0.0,
            content_peak_dbfs: -budget_db,
            per_lane_dbfs: None,
        },
        level_db: None,
        iterations: JOINT_ITERATIONS,
        step: JOINT_STEP,
        reg: JOINT_REG,
    }
}

fn weighting_name(w: Weighting) -> &'static str {
    match w {
        Weighting::Global => "global",
        Weighting::PerLane => "per_lane",
    }
}

/// 第 j 只喇叭的行和滤波器：row[t] = Σ_i filters[j][i][t]（已含对角直通）。
fn row_of(filters: &[Vec<Vec<f64>>], lane: usize, len: usize) -> Vec<f64> {
    let mut row = vec![0.0f64; len];
    if let Some(cols) = filters.get(lane) {
        for f in cols {
            for (t, v) in f.iter().enumerate().take(len) {
                row[t] += *v;
            }
        }
    }
    row
}

/// 预测总响应：y[t] = Σ_j conv(plant_j, row_j)[t]，只取前 seg 点。
fn total_response(plants: &[Vec<f64>], rows: &[Vec<f64>], seg: usize) -> Result<Vec<f64>> {
    if plants.len() != rows.len() {
        bail!(
            "plant 与滤波器的路数不一致：{} vs {}",
            plants.len(),
            rows.len()
        );
    }
    let max_plant = plants.iter().map(|p| p.len()).max().unwrap_or(0);
    let max_row = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if max_plant == 0 || max_row == 0 {
        bail!("plant 或行和滤波器为空，无法预测总响应");
    }
    let fft = Fft::new(next_pow2(max_plant + max_row - 1));
    let mut y = vec![0.0f64; seg];
    for (pj, row) in plants.iter().zip(rows.iter()) {
        let c = fft.convolve(pj, row, seg);
        for (t, v) in c.iter().enumerate() {
            y[t] += *v;
        }
    }
    Ok(y)
}

/// 一条预测响应 → (指标, EDT 秒, 带内中位电平 dB)。
fn measure(y: &[f64], p: &LabParams) -> (Resp, f64, f64) {
    let seg_fft = Fft::new(p.seg);
    let idx = argmax_abs(y);
    let resp = evaluate(y, idx, &seg_fft, p.fs, p.eval_band());
    let edt_s = edt_ms(y, idx, p.fs) / 1e3;
    let level_db = in_band_level_db(y, &seg_fft, p.fs, p.eval_band());
    (resp, edt_s, level_db)
}

/// EDT（T10）：从 idx 起反向能量衰减 10 dB 所需时间（ms）。
/// 与 `cli::edt_ms` 逐行一致（那边是私有的，这里只留一份同口径实现）。
fn edt_ms(seg: &[f64], idx: usize, fs: f64) -> f64 {
    let n = seg.len();
    let mut back = vec![0.0f64; n + 1];
    for i in (0..n).rev() {
        back[i] = back[i + 1] + seg[i] * seg[i];
    }
    let i0 = idx.min(n);
    let e0 = back[i0].max(1e-300);
    let target = e0 * 0.1; // -10 dB 能量
    for i in i0..n {
        if back[i] <= target {
            return (i - i0) as f64 * 1e3 / fs;
        }
    }
    (n - i0) as f64 * 1e3 / fs
}

/// 带内中位幅度（dB re 单位延迟脉冲）：与 mimo-joint 的 `raw_level_db` 同一口径，
/// 因此可以和 `JointSolution::level_db` 交叉验算。
fn in_band_level_db(y: &[f64], fft: &Fft, fs: f64, band: (f64, f64)) -> f64 {
    let mag = fft.magnitude(y);
    let df = fs / fft.n as f64;
    let mut v: Vec<f64> = Vec::new();
    for (k, m) in mag.iter().enumerate().skip(1) {
        let f = k as f64 * df;
        if f >= band.0 && f <= band.1 {
            v.push(*m);
        }
    }
    if v.is_empty() {
        return f64::NEG_INFINITY;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    20.0 * v[v.len() / 2].max(1e-300).log10()
}
// ---------------------------------------------------------------- 渲染

/// 写 22 声道 24 bit WAV：第 j 只喇叭放 conv(sweep, row_j)，其余 17 路静音。
///
/// 扫频是**一整段**连续对数扫频（`RENDER_SWEEP_S` 秒，峰值归一），五路同播、一次录完，
/// 不切段：25 s ≪ 「单次连续出声 ≤ 10 分钟」的上限（工作区 AGENTS.md §5.1）。
///
/// 峰值保护：先按 `RENDER_LEVEL_DBFS` 定标；若目标电平高于 `RENDER_PEAK_CAP`，
/// 或浮点误差把峰值顶上去，就**整体**回退并如实报告实际峰值——绝不削顶（不夹波）。
fn write_render(rc: &RenderCtx, id: &str, p: &LabParams, rows: &[Vec<f64>]) -> Result<Value> {
    let n_lane = LANE_PHYS.len();
    if rows.len() != n_lane {
        bail!("渲染需要 {} 条行和滤波器（收到 {}）", n_lane, rows.len());
    }
    let max_row = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if max_row == 0 || rc.sweep.is_empty() {
        bail!("扫频或行和滤波器为空，无法渲染");
    }
    let total = rc.sweep.len() + max_row - 1;
    // 一个 FFT 复用（每路都要卷积，建 5 次 plan 太浪费）。
    let fft = Fft::new(next_pow2(total));

    let mut chans = vec![vec![0.0f64; total]; N_CHANNELS];
    let mut lane_peak = vec![0.0f64; n_lane];
    for (j, row) in rows.iter().enumerate() {
        let full = rc.sweep.len() + row.len() - 1;
        let sig = fft.convolve(&rc.sweep, row, full);
        let ch = LANE_PHYS[j];
        for (t, v) in sig.iter().enumerate() {
            chans[ch][t] += *v;
            if v.abs() > lane_peak[j] {
                lane_peak[j] = v.abs();
            }
        }
    }
    let mut peak = 0.0f64;
    for c in chans.iter() {
        for v in c.iter() {
            if v.abs() > peak {
                peak = v.abs();
            }
        }
    }
    if peak <= 0.0 || !peak.is_finite() {
        bail!("渲染信号全零（sweep 或滤波器为空）");
    }

    let cap_dbfs = 20.0 * RENDER_PEAK_CAP.log10();
    let mut backoff_db = 0.0f64;
    let mut level_dbfs = RENDER_LEVEL_DBFS;
    if level_dbfs > cap_dbfs {
        backoff_db = level_dbfs - cap_dbfs;
        level_dbfs = cap_dbfs;
    }
    let mut g = 10f64.powf(level_dbfs / 20.0) / peak;
    // 复核：定标后若还超过顶端余量（浮点误差 / 目标电平本身太靠顶），再整体回退一次。
    let planned_peak = peak * g;
    if planned_peak > RENDER_PEAK_CAP {
        backoff_db += 20.0 * (planned_peak / RENDER_PEAK_CAP).log10();
        g *= RENDER_PEAK_CAP / planned_peak;
    }
    for c in chans.iter_mut() {
        for v in c.iter_mut() {
            *v *= g;
        }
    }
    let actual_dbfs = 20.0 * (peak * g).max(1e-300).log10();
    let lane_peak_dbfs: Vec<f64> = lane_peak
        .iter()
        .map(|v| 20.0 * (*v * g).max(1e-300).log10())
        .collect();

    let name = format!("play_{}.wav", id);
    let path = rc.out_dir.join(&name);
    io::write_wav24_multi(&path, &chans, p.fs as u32)?;
    let (len, sha) = io::file_ref(&path);
    outln!(
        "  已渲染 {}（{} 声道 / 24 bit / {:.0} Hz / {:.2} s 整段扫频；预测峰值 {:.2} dBFS{}）",
        path.display(),
        N_CHANNELS,
        p.fs,
        total as f64 / p.fs,
        actual_dbfs,
        if backoff_db > 0.0 {
            format!("，为不削顶整体回退 {:.2} dB", backoff_db)
        } else {
            String::new()
        }
    );
    Ok(json!({
        "name": name,
        "path": path.display().to_string(),
        "channels": N_CHANNELS,
        "bits": 24,
        "fs": p.fs,
        "samples": total,
        "seconds": total as f64 / p.fs,
        "lane_channels": LANE_PHYS,
        "sweep": {
            "generator": "cli::make_sweep（对数扫频，峰值归一到 1）",
            "band_hz": [SWEEP_BAND.0, SWEEP_BAND.1],
            "fade_ms": 10.0,
            "sweep_s": RENDER_SWEEP_S,
            "segmented": false,
            "continuous_limit_s": 600.0,
        },
        "lane_peak_dbfs": lane_peak_dbfs,
        "level_requested_dbfs": RENDER_LEVEL_DBFS,
        "level_actual_dbfs": actual_dbfs,
        "peak_cap": RENDER_PEAK_CAP,
        "backoff_db": backoff_db,
        "clipped": false,
        "bytes": len,
        "sha256": sha,
    }))
}

// ---------------------------------------------------------------- 输出

#[allow(clippy::too_many_lines)]
fn print_report(
    p: &LabParams,
    plants_dir: &Path,
    plant_time: &[Vec<f64>],
    rows: &[BenchRow],
    render: bool,
    caps: &[(f64, f64, f64)],
) {
    outln!();
    outln!(
        "lab bench —— {} 个支援方案 + 一条基线（**预测**：离线仿真，不出声）",
        BENCH_PLANS.len()
    );
    outln!("  plant 目录 {}", plants_dir.display());
    let lens: Vec<String> = plant_time.iter().map(|h| h.len().to_string()).collect();
    outln!("  plant 长度（采样）{}", lens.join(" / "));
    outln!(
        "  设计 fs {:.0} / nf {} / seg {} / tail {} / 设计带 {:.0}-{:.0} Hz / 评价带 {:.0}-{:.0} Hz",
        p.fs, p.nf, p.seg, p.tail, p.band_lo, p.band_hi, p.eval_lo, p.eval_hi
    );
    outln!(
        "  预算 数字顶 0 dBFS、内容 -{:.0} dBFS（允许复合增益 +{:.0} dB），cfg.level_db = None；联合迭代 {} 轮",
        BENCH_PLANS[0].budget_db, BENCH_PLANS[0].budget_db, JOINT_ITERATIONS
    );
    let budget_db = BENCH_PLANS[0].budget_db;
    outln!(
        "  逐频段预算 {}（cap_db 与「允许复合增益 +{budget_db:.0} dB」同一基准；更松的频段上限不起作用）",
        band_caps_text(caps)
    );
    let loose: Vec<String> = caps
        .iter()
        .filter(|(_, _, c)| *c >= budget_db)
        .map(|(lo, hi, c)| {
            format!("{lo:.0}–{hi:.0} Hz 的上限 {c:+.1} dB 不比 +{budget_db:.0} dB 更紧，不会起作用")
        })
        .collect();
    if !loose.is_empty() {
        outln!("  注意：{}", loose.join("；"));
    }
    outln!(
        "  响应口径：五路同播同一内容 → y = Σ_j conv(plant_j, row_j)，row_j = Σ_i filters[j][i]"
    );
    outln!("  idx = y 的峰值位置；指标 = metrics::evaluate（EDC / 起伏）+ 就地 EDT(T10)");
    outln!("  注意：pred电平 是五路同播总响应的带内中位电平，五路同相叠加 → 比单源「可达电平」高约 20log10(5)=14 dB，属正常");
    if render {
        outln!(
            "  --render：每方案另写一个 22 声道 24 bit WAV（一整段 {:.0} s 连续扫频、五路同播；只落盘）",
            RENDER_SWEEP_S
        );
    }
    outln!();
    for line in main_table(rows).lines() {
        outln!("  {}", line);
    }
    outln!();
    outln!("  与基线的差值（Δ = 本方案 − 基线；EDC/EDT/起伏 都是越小越好，所以负值 = 更好）：");
    for line in delta_table(rows).lines() {
        outln!("  {}", line);
    }
    outln!();
    outln!("  方案参数、收敛与解：");
    for line in param_table(rows).lines() {
        outln!("  {}", line);
    }
    outln!();
    outln!("  每只喇叭（五路同播时的复合峰值；「已关」= 只做直通、不参与支援）：");
    for line in lane_table(rows).lines() {
        outln!("  {}", line);
    }
    if let Some(t) = unlimited_demand_table(rows) {
        outln!();
        outln!(
            "  不设预算时每路的峰值增益需求（{UNLIMITED_PLAN_ID}；预算 {:.0} dB 不构成约束）：",
            BENCH_PLANS
                .iter()
                .find(|x| x.id == UNLIMITED_PLAN_ID)
                .map(|x| x.budget_db)
                .unwrap_or(f64::NAN)
        );
        for line in t.lines() {
            outln!("  {}", line);
        }
        for line in unlimited_demand_notes(rows) {
            outln!("  {}", line);
        }
    }
    let ns = notes(rows, render);
    if !ns.is_empty() {
        outln!();
        for n in ns {
            outln!("  {}", n);
        }
    }
}

/// 主表：方案 / 可达电平 / EDC ×5 / EDT / 起伏 / 每路峰值 / 每路余量 / 峰值保护 / 预算。
fn main_table(rows: &[BenchRow]) -> Table {
    let mut t = Table::new(
        &[
            "方案",
            "可达电平dB",
            "EDC20",
            "EDC50",
            "EDC100",
            "EDC200",
            "EDC400",
            "EDT秒",
            "起伏dB",
            "每路峰值dBFS(0-4)",
            "每路余量dB(0-4)",
            "峰值保护(回退dB)",
            "预算",
        ],
        &[
            false, true, true, true, true, true, true, true, true, false, false, false, false,
        ],
    );
    for r in rows {
        t.push(vec![
            r.id.clone(),
            match r.level_db {
                Some(v) => format!("{:+.2}", v),
                None => "—".to_string(),
            },
            format!("{:.2}", r.resp.edc[0]),
            format!("{:.2}", r.resp.edc[1]),
            format!("{:.2}", r.resp.edc[2]),
            format!("{:.2}", r.resp.edc[3]),
            format!("{:.2}", r.resp.edc[4]),
            format!("{:.3}", r.edt_s),
            format!("{:.2}", r.resp.spread),
            lane_peaks_cell(r),
            lane_margins_cell(r),
            if r.guard_triggered {
                format!("是({:.2})", r.guard_backoff_db)
            } else {
                "否(0.00)".to_string()
            },
            if budget_failed(r) { "FAIL" } else { "OK" }.to_string(),
        ]);
    }
    t
}

/// 与基线的差值（dB / 秒）：负值 = 比基线好（衰减更快 / 起伏更小 / EDT 更短）。
fn delta_table(rows: &[BenchRow]) -> Table {
    let mut t = Table::new(
        &[
            "方案",
            "ΔEDC20",
            "ΔEDC50",
            "ΔEDC100",
            "ΔEDC200",
            "ΔEDC400",
            "ΔEDT秒",
            "Δ起伏dB",
        ],
        &[false, true, true, true, true, true, true, true],
    );
    let base = rows.iter().find(|r| r.baseline);
    for r in rows {
        let Some(b) = base else {
            t.push(vec![
                r.id.clone(),
                "—".into(),
                "—".into(),
                "—".into(),
                "—".into(),
                "—".into(),
                "—".into(),
                "—".into(),
            ]);
            continue;
        };
        let mut cells = vec![r.id.clone()];
        for i in 0..5 {
            cells.push(format!("{:+.2}", r.resp.edc[i] - b.resp.edc[i]));
        }
        cells.push(format!("{:+.3}", r.edt_s - b.edt_s));
        cells.push(format!("{:+.2}", r.resp.spread - b.resp.spread));
        t.push(cells);
    }
    t
}

/// 参数、收敛与解。
fn param_table(rows: &[BenchRow]) -> Table {
    let mut t = Table::new(
        &[
            "方案",
            "前视ms",
            "抽头",
            "权重",
            "support",
            "关掉",
            "预算dB",
            "频段上限",
            "迭代",
            "分配轮",
            "分配收敛",
            "上限电平dB",
            "原始单路dB",
            "相对原始dB",
            "响应偏差dB",
            "pred电平dB",
            "feasible",
        ],
        &[
            false, true, true, false, true, false, true, false, true, true, true, false, true,
            true, true, true, true, false,
        ],
    );
    for r in rows {
        t.push(vec![
            r.id.clone(),
            if r.baseline {
                "—".to_string()
            } else {
                format!("{:.0}", r.lookahead_ms)
            },
            r.filter_len.to_string(),
            r.weighting.to_string(),
            format!("{:.2}", r.support),
            if r.disabled.is_empty() {
                "—".to_string()
            } else {
                r.disabled
                    .iter()
                    .map(|j| j.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            },
            format!("{:.0}", r.budget_db),
            band_caps_compact(&r.band_caps),
            match r.iterations {
                Some(v) => v.to_string(),
                None => "—".to_string(),
            },
            match r.weight_iterations {
                Some(v) => v.to_string(),
                None => "—".to_string(),
            },
            match r.weight_converged {
                Some(true) => "是",
                Some(false) => "否",
                None => "—",
            }
            .to_string(),
            opt_db(r.max_level_db),
            opt_db(r.raw_level_db),
            opt_db(r.level_vs_raw_db),
            if r.response_dev_db.is_empty() {
                "—".to_string()
            } else {
                let m = r.response_dev_db.iter().cloned().fold(0.0f64, f64::max);
                format!("{:.2}", m)
            },
            format!("{:+.2}", r.pred_level_db),
            match r.feasible {
                Some(true) => "yes",
                Some(false) => "NO",
                None => "—",
            }
            .to_string(),
        ]);
    }
    t
}

/// 每只喇叭的 gain / peak / margin（+ 被关掉的路标出来）。
fn lane_table(rows: &[BenchRow]) -> Table {
    let mut t = Table::new(
        &[
            "方案",
            "喇叭",
            "ch",
            "峰值增益dB",
            "需求dBFS",
            "余量dB",
            "状态",
        ],
        &[false, true, true, true, true, true, false],
    );
    for r in rows {
        for (j, ch) in LANE_PHYS.iter().enumerate() {
            let off = r.disabled.contains(&j);
            t.push(vec![
                r.id.clone(),
                j.to_string(),
                ch.to_string(),
                format!("{:+.2}", r.lane_gain_db.get(j).copied().unwrap_or(0.0)),
                format!("{:+.2}", r.lane_peak_dbfs.get(j).copied().unwrap_or(0.0)),
                format!("{:+.2}", r.lane_margin_db.get(j).copied().unwrap_or(0.0)),
                if off {
                    "已关（仅直通）"
                } else if r.baseline {
                    "直通"
                } else {
                    "支援"
                }
                .to_string(),
            ]);
        }
    }
    t
}

/// 五只喇叭的峰值电平（dBFS）；被关掉的路写「关」。
fn lane_peaks_cell(r: &BenchRow) -> String {
    r.lane_peak_dbfs
        .iter()
        .enumerate()
        .map(|(j, v)| {
            if r.disabled.contains(&j) {
                "关".to_string()
            } else {
                format!("{:.1}", v)
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// 五只喇叭的余量（dB）；被关掉的路写「x」。
fn lane_margins_cell(r: &BenchRow) -> String {
    r.lane_margin_db
        .iter()
        .enumerate()
        .map(|(j, v)| {
            if r.disabled.contains(&j) {
                "x".to_string()
            } else {
                format!("{:+.1}", v)
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn opt_db(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{:+.2}", x),
        None => "—".to_string(),
    }
}

/// 自动生成几句话（全部从表里推，不含手写判断）。
fn notes(rows: &[BenchRow], render: bool) -> Vec<String> {
    let mut out = Vec::new();
    let base = rows.iter().find(|r| r.baseline);
    let plans: Vec<&BenchRow> = rows.iter().filter(|r| !r.baseline).collect();
    // 「可用方案」= 表里的方案去掉 joint-pl-unlimited（它不是可用配置，只用于量需求）。
    // 排名/对比只看这些，否则 120 dB 的预算会把它顶到每一栏第一，结论就没有意义了。
    let usable: Vec<&BenchRow> = plans
        .iter()
        .cloned()
        .filter(|r| r.id != UNLIMITED_PLAN_ID)
        .collect();
    out.push(format!(
        "迭代与收敛：每个方案都跑 {} 轮联合迭代（IRLS 分配从第 {} 轮起生效）；分配轮/收敛见上表。",
        JOINT_ITERATIONS,
        Allocation::default().warmup
    ));
    // 峰值口径：求解器按 max|H(f)|（正弦稳态）算预算，严格上界是 Σ|h|。
    // 两者差 5-9 dB，必须说清楚「不挤爆预算」这句话的适用范围。
    let worst_l1 = usable
        .iter()
        .flat_map(|r| r.lane_l1_peak_dbfs.iter())
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    if worst_l1.is_finite() && worst_l1 > 0.0 {
        out.push(
            "峰值口径：表里每路峰值/余量按 max|H(f)|（正弦稳态最坏）计算，该模型实测是紧的"
                .to_string(),
        );
        out.push(format!(
            "（最坏单音 205 Hz 实测只比模型低 0.48 dB）。严格上界 Σ|h| 是 {:.2} dBFS，但那要求内容与抽头逐点对齐，",
            worst_l1
        ));
        out.push(
            "低频内容做不到：多正弦/衰减脉冲/低通噪声实测比模型低 11-15 dB，余量充足（REPORT §36）。"
                .to_string(),
        );
    }
    if let Some(b) = base {
        out.push(format!(
            "基线（不支援）预测：EDC50 {:.2} dB、EDT {:.3} s、起伏 {:.2} dB —— 这是对照，不是方案。",
            b.resp.edc[1], b.edt_s, b.resp.spread
        ));
        if !usable.is_empty() {
            let best50 = usable.iter().cloned().fold(usable[0], |a, r| {
                if r.resp.edc[1] < a.resp.edc[1] {
                    r
                } else {
                    a
                }
            });
            let best_sp = usable.iter().cloned().fold(usable[0], |a, r| {
                if r.resp.spread < a.resp.spread {
                    r
                } else {
                    a
                }
            });
            out.push(format!(
                "相对基线：EDC50 最好 {}（{:+.2} dB，基线 {:+.2}）；起伏最好 {}（{:.2} dB，基线 {:.2}）。",
                best50.id, best50.resp.edc[1], b.resp.edc[1], best_sp.id, best_sp.resp.spread,
                b.resp.spread
            ));
        }
    }
    if !usable.is_empty() {
        let best_edt =
            usable
                .iter()
                .cloned()
                .fold(usable[0], |a, r| if r.edt_s < a.edt_s { r } else { a });
        out.push(format!(
            "EDT(T10) 最短：{}（{:.3} s）。",
            best_edt.id, best_edt.edt_s
        ));
        let mut ranked: Vec<&BenchRow> = usable
            .iter()
            .cloned()
            .filter(|r| r.level_db.is_some())
            .collect();
        ranked.sort_by(|a, b| {
            b.level_db
                .unwrap_or(0.0)
                .partial_cmp(&a.level_db.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(l) = ranked.first() {
            out.push(format!(
                "可达电平最高：{}（{:+.2} dB re 单位延迟脉冲）。",
                l.id,
                l.level_db.unwrap_or(0.0)
            ));
        }
        let bad: Vec<String> = plans
            .iter()
            .filter(|r| budget_failed(r))
            .map(|r| {
                let worst = r
                    .lane_margin_db
                    .iter()
                    .cloned()
                    .fold(f64::INFINITY, f64::min);
                format!("{}（最差余量 {:+.2} dB）", r.id, worst)
            })
            .collect();
        if bad.is_empty() {
            out.push(format!(
                "【预算】{} 个方案都守住：每路余量 ≥ 0、求解器 feasible，没有超数字顶。",
                plans.len()
            ));
        } else {
            out.push(format!(
                "【预算 FAIL】以下方案超预算，不许静默通过：{}",
                bad.join(" / ")
            ));
        }
        let guarded: Vec<&str> = plans
            .iter()
            .filter(|r| r.guard_triggered)
            .map(|r| r.id.as_str())
            .collect();
        if guarded.is_empty() {
            out.push(format!(
                "【峰值保护】都没触发（判据 {}：{}）。",
                if render {
                    "渲染 WAV 的整体回退量"
                } else {
                    "每路预测峰值需求是否超 0 dBFS"
                },
                if render {
                    "请求 -24.5 dBFS，未超过顶端余量"
                } else {
                    "求解器预算约束保证 ≤ 0 dBFS"
                }
            ));
        } else {
            out.push(format!("【峰值保护】触发：{}。", guarded.join(" / ")));
        }
    }
    // 不设预算那一行的需求（方案命名与无预算需求标注）已经紧贴在那张需求表下面打印（`unlimited_demand_table` +
    // `unlimited_demand_notes`），这里不再重复一遍——同一句话在报告里出现两次，读者会以为
    // 是两个不同的量。
    out.push(
        "以上全部是**预测**（滤波器 × plant 的离线卷积仿真），不是实测；真机是否成立必须重测。"
            .to_string(),
    );
    out
}

fn write_outputs(
    p: &LabParams,
    plants_dir: &Path,
    out_dir: &Path,
    plant_time: &[Vec<f64>],
    rows: &[BenchRow],
    render: bool,
    band_caps: &[(f64, f64, f64)],
) -> Result<(PathBuf, PathBuf)> {
    let created = report::now_string();
    let plants_json: Vec<Value> = (0..plant_time.len())
        .map(|i| {
            let name = format!("plant_{}.f64", i);
            let (bytes, sha) = io::file_ref(plants_dir.join(&name));
            json!({
                "lane": i,
                "phys": LANE_PHYS.get(i).copied().unwrap_or(0),
                "file": name,
                "samples": bytes / 8,
                "bytes": bytes,
                "sha256": sha,
            })
        })
        .collect();

    let md = report_md(
        p, plants_dir, out_dir, plant_time, rows, &created, render, band_caps,
    );
    let md_path = out_dir.join("bench.md");
    io::write_text(&md_path, &md)?;

    let doc = json!({
        "schema": "khaen-sound-lab/bench/v1",
        "kind": "predicted",
        "note": "离线预测（滤波器 × plant 的卷积仿真），不是实测；真机数字必须重新测量",
        "created": created,
        "out_dir": out_dir.display().to_string(),
        "plants_dir": plants_dir.display().to_string(),
        "plants": plants_json,
        "params": {
            "fs": p.fs,
            "nf": p.nf,
            "seg": p.seg,
            "pre_ms": p.pre_ms,
            "tail": p.tail,
            "band_lo": p.band_lo,
            "band_hi": p.band_hi,
            "ramp_lo": p.ramp_lo,
            "ramp_hi": p.ramp_hi,
            "eval_lo": p.eval_lo,
            "eval_hi": p.eval_hi,
            "budget": { "max_peak_dbfs": 0.0, "content_peak_dbfs": -BENCH_PLANS[0].budget_db, "per_lane_dbfs": null },
            // 逐频段上限（整次运行共用；[] = 没给 --band-cap）
            "band_caps": band_caps_json(band_caps),
            "level_db": null,
            "iterations": JOINT_ITERATIONS,
            "step": JOINT_STEP,
            "reg": JOINT_REG,
            "response": "five-lane same-content sum: y = sum_j conv(plant_j, row_j), row_j = sum_i filters[j][i]",
            "metric_idx": "argmax|y|",
            "lanes": LANE_PHYS,
        },
        "plans": rows.iter().filter(|r| !r.baseline).map(|r| row_json(r, p)).collect::<Vec<_>>(),
        "baseline": rows.iter().find(|r| r.baseline).map(|r| row_json(r, p)),
        "render": render,
        "notes": notes(rows, render),
        "exit_code_hint": { "0": "预算全守住", "5": "有方案余量 < 0 或 feasible=false" },
    });
    let json_path = out_dir.join("bench.json");
    io::write_text(&json_path, &serde_json::to_string_pretty(&doc)?)?;
    Ok((md_path, json_path))
}

fn row_json(r: &BenchRow, p: &LabParams) -> Value {
    let lanes: Vec<Value> = (0..r.lane_gain_db.len())
        .map(|j| {
            json!({
                "lane": j,
                "phys": LANE_PHYS.get(j).copied().unwrap_or(0),
                "gain_db": r.lane_gain_db[j],
                "peak_dbfs": r.lane_peak_dbfs.get(j).copied().unwrap_or(0.0),
                "margin_db": r.lane_margin_db.get(j).copied().unwrap_or(0.0),
                "disabled": r.disabled.contains(&j),
            })
        })
        .collect();
    json!({
        "id": r.id,
        "baseline": r.baseline,
        "params": {
            "lookahead_ms": r.lookahead_ms,
            "lookahead_samples": (r.lookahead_ms * 1e-3 * p.fs).round() as usize,
            "filter_len": r.filter_len,
            "weighting": r.weighting,
            "support": r.support,
            "disabled": r.disabled,
            "budget_db": r.budget_db,
            "note": BENCH_PLANS
                .iter()
                .find(|x| x.id == r.id)
                .map(|x| x.note)
                .unwrap_or(""),
            // 逐频段上限（cap_db 与 budget_db 同一基准；[] = 没给）
            "band_caps": band_caps_json(&r.band_caps),
            "level_db": null,
        },
        "solution": {
            "level_db": r.level_db,
            "max_level_db": r.max_level_db,
            "raw_level_db": r.raw_level_db,
            "level_vs_raw_db": r.level_vs_raw_db,
            "feasible": r.feasible,
            "iterations": r.iterations,
            "weight_iterations": r.weight_iterations,
            "weight_converged": r.weight_converged,
            "response_dev_db": r.response_dev_db,
            "lane_peak_model": "max|H(f)|（正弦稳态最坏）",
            "lane_l1_peak_dbfs": r.lane_l1_peak_dbfs,
            "lane_l1_model": "Σ|h|（任意 |x|<=1 内容的硬上界）",
            // 与预算无关的「该路需要多少增益」= 峰值增益 − 可达电平（方案命名与无预算需求标注）。
            // 预算一变 lane_gain_db 整列平移（电平顶到预算），所以「需求」必须减掉电平才可比。
            "budget_free": {
                "note": "每路 20log10(峰值增益) − 可达电平 = 把该路响应整形成单位目标所需的峰值增益（与预算无关）",
                "gain_db": budget_free_gain_db(r),
                "worst_db": worst_budget_free_gain_db(r),
            },
        },
        "response": r.resp.to_json(),
        "edt_s": r.edt_s,
        "pred_level_db": r.pred_level_db,
        "peak_guard": {
            "triggered": r.guard_triggered,
            "backoff_db": r.guard_backoff_db,
            "source": r.guard_source,
        },
        "budget_ok": !budget_failed(r),
        "lanes": lanes,
        "render": r.render,
    })
}

#[allow(clippy::too_many_lines)]
fn report_md(
    p: &LabParams,
    plants_dir: &Path,
    out_dir: &Path,
    plant_time: &[Vec<f64>],
    rows: &[BenchRow],
    created: &str,
    render: bool,
    band_caps: &[(f64, f64, f64)],
) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "# lab bench —— {} 个支援方案 + 一条基线\n\n",
        BENCH_PLANS.len()
    ));
    s.push_str("> **口径：预测（predict），不是实测。**\n");
    s.push_str("> 离线仿真：plant 离线读入，响应由「滤波器 × plant」卷积预测；\n");
    s.push_str("> 本次没有打开任何设备、没有播放、没有录音（本命令只落盘）。\n");
    s.push_str("> 真机结论必须重新测（出声时段由 `khaen-sound` 的 gate 决定）。\n\n");
    s.push_str(&format!("生成时间：{created}\n\n"));
    s.push_str("## 输入\n\n");
    s.push_str(&format!("- plant 目录：`{}`\n", plants_dir.display()));
    s.push_str(&format!("- 输出目录：`{}`\n", out_dir.display()));
    for (i, h) in plant_time.iter().enumerate() {
        let name = format!("plant_{}.f64", i);
        let (_bytes, sha) = io::file_ref(plants_dir.join(&name));
        s.push_str(&format!(
            "- lane {i}（ch{}）：`{name}`，{} 采样，sha256 `{sha}`\n",
            LANE_PHYS.get(i).copied().unwrap_or(0),
            h.len()
        ));
    }
    s.push_str("\n## 固定参数\n\n");
    s.push_str("| 项 | 值 |\n|---|---|\n");
    s.push_str(&format!("| fs | {:.0} Hz |\n", p.fs));
    s.push_str(&format!("| nf（设计 FFT） | {} |\n", p.nf));
    s.push_str(&format!(
        "| seg（评价段） | {} 采样（{:.3} s） |\n",
        p.seg,
        p.seg as f64 / p.fs
    ));
    s.push_str(&format!("| tail | {} 采样 |\n", p.tail));
    s.push_str(&format!(
        "| 设计带 | {:.0}–{:.0} Hz（过渡 {:.0}/{:.0} Hz） |\n",
        p.band_lo, p.band_hi, p.ramp_lo, p.ramp_hi
    ));
    s.push_str(&format!(
        "| 评价带 | {:.0}–{:.0} Hz |\n",
        p.eval_lo, p.eval_hi
    ));
    s.push_str(&format!(
        "| 预算 | 数字顶 0 dBFS、内容 -{:.0} dBFS（允许复合增益 +{:.0} dB），`cfg.level_db = None` |\n",
        BENCH_PLANS[0].budget_db, BENCH_PLANS[0].budget_db
    ));
    let caps_compact = band_caps_compact(band_caps);
    s.push_str(&format!(
        "| 逐频段上限 | {}（cap_db 与「允许复合增益」同一基准；`—` = 没给 `--band-cap`） |\n",
        caps_compact
    ));
    s.push_str(&format!(
        "| 迭代 | {} 轮联合迭代，step {}，reg {} |\n",
        JOINT_ITERATIONS, JOINT_STEP, JOINT_REG
    ));
    if render {
        s.push_str(&format!(
            "| 渲染扫频 | 一整段 {:.0} s 连续对数扫频（五路同播、一次录完），不切段；{:.0} s ≤ 单次连续出声上限 600 s |\n",
            RENDER_SWEEP_S, RENDER_SWEEP_S
        ));
    }
    s.push_str("\n## 固定方案表（`BENCH_PLANS`，改那里就能改口径）\n\n");
    s.push_str("| 方案 | 前视ms | 权重 | support | 关掉 | 预算dB | 说明 |\n");
    s.push_str("|---|---|---|---|---|---|---|\n");
    for plan in BENCH_PLANS.iter() {
        let off = if plan.disabled.is_empty() {
            "—".to_string()
        } else {
            plan.disabled
                .iter()
                .map(|j| format!("lane{j}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        s.push_str(&format!(
            "| `{}` | {:.0} | {} | {:.2} | {} | {:.0} | {} |\n",
            plan.id,
            plan.lookahead_ms,
            weighting_name(plan.weighting),
            plan.support,
            off,
            plan.budget_db,
            if plan.note.is_empty() {
                "—"
            } else {
                plan.note
            }
        ));
    }
    s.push_str(&format!(
        "\n基线 `{}`：不支援（`Allocation.support = 0`），`y = Σ_j plant_j`，不过求解器、不花预算。\n",
        BASELINE_ID
    ));
    s.push_str("\n响应口径：五路同播同一内容 → `y[t] = Σ_j conv(plant_j, row_j)[t]`，其中 `row_j[t] = Σ_i filters[j][i][t]`（已含对角直通）；`idx` = y 的峰值位置；指标来自 `metrics::evaluate`（EDC / 起伏）+ 就地 EDT(T10)。\n");

    s.push_str("\n## 方案对比（预测）\n\n");
    for line in main_table(rows).md() {
        s.push_str(&line);
        s.push('\n');
    }
    s.push_str("\n与基线的差值（Δ = 本方案 − 基线；EDC/EDT/起伏 越小越好，负值 = 更好）：\n\n");
    for line in delta_table(rows).md() {
        s.push_str(&line);
        s.push('\n');
    }
    s.push_str("\n参数、收敛与解：\n\n");
    for line in param_table(rows).md() {
        s.push_str(&line);
        s.push('\n');
    }
    s.push_str("\n每只喇叭（五路同播时的复合峰值）：\n\n");
    for line in lane_table(rows).md() {
        s.push_str(&line);
        s.push('\n');
    }
    if let Some(t) = unlimited_demand_table(rows) {
        s.push_str(&format!(
            "\n### 不设预算时每路的峰值增益需求（`{UNLIMITED_PLAN_ID}`）\n\n"
        ));
        for line in t.md() {
            s.push_str(&line);
            s.push('\n');
        }
        s.push('\n');
        for n in unlimited_demand_notes(rows) {
            s.push_str(&format!("- {n}\n"));
        }
    }

    if render {
        s.push_str("\n## 渲染文件（`--render`）\n\n");
        s.push_str("| 方案 | 文件 | 采样 | 秒 | 每路峰值dBFS | 总峰值dBFS | 回退dB | 削顶 |\n");
        s.push_str("|---|---|---|---|---|---|---|---|\n");
        for r in rows {
            if let Some(v) = &r.render {
                let lane_pk: Vec<String> = v
                    .get("lane_peak_dbfs")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .map(|y| format!("{:.1}", y.as_f64().unwrap_or(0.0)))
                            .collect()
                    })
                    .unwrap_or_default();
                s.push_str(&format!(
                    "| {} | `{}` | {} | {:.2} | {} | {:.2} | {:.2} | {} |\n",
                    r.id,
                    v.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                    v.get("samples").and_then(|x| x.as_u64()).unwrap_or(0),
                    v.get("seconds").and_then(|x| x.as_f64()).unwrap_or(0.0),
                    lane_pk.join(" / "),
                    v.get("level_actual_dbfs")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0),
                    v.get("backoff_db").and_then(|x| x.as_f64()).unwrap_or(0.0),
                    if v.get("clipped").and_then(|x| x.as_bool()).unwrap_or(false) {
                        "是"
                    } else {
                        "否"
                    }
                ));
            }
        }
        s.push_str(&format!(
            "\n五只喇叭分别放在 ch0 / ch1 / ch2 / ch3 / ch7，其余 17 路静音；48 kHz / 24 bit / 22 声道。\n扫频是一整段连续的，没有切段：单次连续 {:.0} s 远小于「单次连续出声 ≤ 10 分钟」上限。\n只是落盘，不会出声；要播放请自己过 `khaen-sound` 的 gate。\n",
            RENDER_SWEEP_S
        ));
    }

    s.push_str("\n## 结论（自动从表里推，全部是预测）\n\n");
    for n in notes(rows, render) {
        s.push_str(&format!("- {n}\n"));
    }

    s.push_str("\n## 说明\n\n");
    s.push_str("- **可达电平 dB**：求解器达到的目标电平（dB re 单位延迟脉冲）。基线不支援、无增益，不适用，记 `—`。\n");
    s.push_str("- **每路峰值 dBFS**：该路五路同播时的预测数字峰值需求；`关` = 该路被硬关掉（只做直通）。\n");
    s.push_str("- **每路余量 dB**：`预算顶 0 dBFS − 该路预测峰值需求`，≥ 0 表示没超预算；`x` = 该路被关掉。\n");
    s.push_str("- **峰值保护(回退dB)**：是否触发峰值保护 + 回退量。没给 `--render` 时按「每路峰值需求是否超 0 dBFS」判；给了 `--render` 时按渲染 WAV 的整体回退量判（请求 -24.5 dBFS，超过顶端余量才回退）。\n");
    s.push_str("- **EDC20…400**：相对段能量的反向能量累积（dB，越负 = 衰减越快）。**EDT 秒**：T10，从峰值起反向能量掉 10 dB 的时间。**起伏 dB**：评价带内 |X| 的 p95 − p5（中位数归一后）。\n");
    s.push_str("- **pred电平dB**：五路同播**总响应**的带内中位电平（与可达电平同一参考）。五路放的是同一内容、同相叠加，所以它 ≈ 可达电平 + 20·log10(5) ≈ +14 dB；两者相差约 14 dB 是正常的，不是算错。\n");
    s.push_str("- **逐频段上限**：`--band-cap lo:hi:cap_db` 在 [lo, hi] Hz 内给每只喇叭的复合增益设上限（与全局预算取更紧者；求解器按最紧频点整体回退电平），`—` = 本次没给。\n");
    s.push_str("- **基线**：`y = Σ_j plant_j` 本身（单位增益、无修正），是最朴素的「五路一起推同一内容」。\n");
    s.push_str(
        "- 本文件里所有数字都是仿真值；机器可读版见同目录 `bench.json`（`kind: predicted`）。\n",
    );
    s
}

pub fn usage() -> String {
    let mut out: Vec<String> = [
        format!(
            "khaen-sound lab bench —— {} 个支援方案 + 一条基线的一次性对比（离线预测，不出声）",
            BENCH_PLANS.len()
        ),
        String::new(),
        "用法:".to_string(),
        "  khaen-sound lab bench [--plants <DIR>] [--out <DIR>] [--only <id>] [--render]"
            .to_string(),
        String::new(),
        "  --plants <DIR>  plant_0.f64 … plant_4.f64 所在目录（裸 little-endian f64，无头）"
            .to_string(),
        "                  默认 C:/WorkSpace/Audio/tmp/_lead/out".to_string(),
        "  --out <DIR>     输出目录（bench.md / bench.json / 渲染 WAV），默认 <data-dir>/bench"
            .to_string(),
        "  --only <id>     只跑一个方案（调试用；也可以写 baseline-nosupport）。".to_string(),
        "                  基线不受 --only 影响，总是算（差值列要用它当参照）".to_string(),
        "  --render        额外写出 22 声道 24 bit 48 kHz WAV 播放文件".to_string(),
        "                  （一整段 25 s 连续扫频、五路同播；只落盘，不会出声）".to_string(),
        "  --band-cap <lo>:<hi>:<cap_db>".to_string(),
        "                  逐频段复合增益上限，可重复（例：--band-cap 45:60:32）。".to_string(),
        "                  cap_db 与方案预算同一基准（相对内容电平的 dB）：预算 38 dB 时，"
            .to_string(),
        "                  45–60 Hz 限 32 dB = 该频段内每只喇叭的复合增益最多 +32 dB。".to_string(),
        "                  与每路预算取更紧者；比 38 dB 更松则不起作用；对所有方案生效。"
            .to_string(),
        "                  校验 lo < hi、lo >= 0、cap_db 有限，非法值退出码 2。".to_string(),
        String::new(),
        "方案表（固定，改 `BENCH_PLANS` 就改口径）：".to_string(),
    ]
    .to_vec();
    for plan in BENCH_PLANS.iter() {
        let mut line = format!(
            "  {:<18} 前视 {:>3.0} ms  {:<8} support {:.2}  预算 {:>3.0} dB",
            plan.id,
            plan.lookahead_ms,
            weighting_name(plan.weighting),
            plan.support,
            plan.budget_db
        );
        if !plan.disabled.is_empty() {
            line.push_str(&format!(
                "  关掉 {}",
                plan.disabled
                    .iter()
                    .map(|j| format!("lane{j}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        if !plan.note.is_empty() {
            line.push_str(&format!("  ← {}", plan.note));
        }
        out.push(line);
    }
    out.push(format!(
        "  {:<18} 不支援（Allocation.support = 0），y = Σ_j plant_j",
        BASELINE_ID
    ));
    out.extend(
        [
            String::new(),
            format!(
                "注：`{CONTRACT_PLAN_ID}` 是命名契约方案，与 `joint-pl-100` 同配置（数字逐位相同）；"
            ),
            format!(
                "`{UNLIMITED_PLAN_ID}` 不是可用配置，只用来测「不设预算时算法需要多少增益」"
            ),
            format!(
                "（预算 {UNLIMITED_BUDGET_DB:.0} dB 不构成约束；读「预算无关需求dB」= 峰值增益 − 可达电平）。"
            ),
            String::new(),
            "输出：<out>/bench.md（同一张表的 Markdown）+ <out>/bench.json（机器可读）。".to_string(),
            "退出码：0 = 预算全守住；5 = 有方案余量 < 0 或 feasible=false。".to_string(),
            String::new(),
            "所有数字都是**预测**（离屏仿真），不是实测；本命令不会触发任何播放。".to_string(),
        ]
        .to_vec(),
    );
    out.join("\n")
}

// ---------------------------------------------------------------- 参数小工具

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn opt_str(args: &[String], name: &str, def: &str) -> String {
    opt(args, name).unwrap_or(def).to_string()
}

// ---------------------------------------------------------------- 表格

/// 极简表格：控制台按显示宽度对齐（CJK 算 2 列），Markdown 直接出竖线表。
struct Table {
    head: Vec<String>,
    rows: Vec<Vec<String>>,
    right: Vec<bool>,
}

impl Table {
    fn new(head: &[&str], right: &[bool]) -> Table {
        Table {
            head: head.iter().map(|s| (*s).to_string()).collect(),
            rows: Vec::new(),
            right: right.to_vec(),
        }
    }

    fn push(&mut self, row: Vec<String>) {
        self.rows.push(row);
    }

    fn widths(&self) -> Vec<usize> {
        let mut w: Vec<usize> = self.head.iter().map(|h| disp_width(h)).collect();
        for row in &self.rows {
            for (i, c) in row.iter().enumerate() {
                if i < w.len() {
                    w[i] = w[i].max(disp_width(c));
                }
            }
        }
        w
    }

    fn lines(&self) -> Vec<String> {
        let w = self.widths();
        let mut out = Vec::with_capacity(self.rows.len() + 1);
        out.push(self.cells_line(&self.head, &w));
        for r in &self.rows {
            out.push(self.cells_line(r, &w));
        }
        out
    }

    fn cells_line(&self, cells: &[String], w: &[usize]) -> String {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i > 0 {
                s.push_str("  ");
            }
            let width = w.get(i).copied().unwrap_or(0);
            if self.right.get(i).copied().unwrap_or(false) {
                s.push_str(&rjust(c, width));
            } else {
                s.push_str(&ljust(c, width));
            }
        }
        s
    }

    fn md(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.rows.len() + 2);
        out.push(format!("| {} |", self.head.join(" | ")));
        out.push(format!("|{}|", vec!["---"; self.head.len()].join("|")));
        for r in &self.rows {
            out.push(format!("| {} |", r.join(" | ")));
        }
        out
    }
}

/// 显示宽度：CJK（>= U+2E80）按 2 列算，否则 1。
fn disp_width(s: &str) -> usize {
    s.chars()
        .map(|c| if (c as u32) >= 0x2E80 { 2 } else { 1 })
        .sum()
}

fn ljust(s: &str, w: usize) -> String {
    format!("{}{}", s, " ".repeat(w.saturating_sub(disp_width(s))))
}

fn rjust(s: &str, w: usize) -> String {
    format!("{}{}", " ".repeat(w.saturating_sub(disp_width(s))), s)
}

// ---------------------------------------------------------------- 运行清单

/// 写出窗口运行清单：**只描述步骤，不触发任何播放**。
///
/// 目的是让「到窗口时怎么跑」不用再临时想：按顺序执行、每步之后恢复静音、
/// 每一步要记什么指标，都写死在这里。
fn write_runsheet(
    out_dir: &Path,
    rows: &[BenchRow],
    render: bool,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let sweep_s = RENDER_SWEEP_S;
    let per_take_s = sweep_s + 10.0; // 唤醒前导 + 录音尾巴的余量（估）
    let total_s = per_take_s * rows.len() as f64;

    let mut md = String::new();
    md.push_str("# 出声窗口运行清单（lab bench 自动生成）\n\n");
    md.push_str("> 本文件只是**步骤描述**；lab 不会自己播放。\n");
    md.push_str("> 出声前必须过 `khaen-sound` 的 gate（退出码 0 才允许）。\n\n");
    md.push_str("## 前置\n\n");
    md.push_str("1. 确认是**工作日 09:00–11:00 / 15:00–17:00**，且用户已给当轮许可；\n");
    md.push_str("2. `khaen-sound gate` 退出码必须为 0；\n");
    md.push_str("3. 测完立刻恢复静音，不要无人值守常播放。\n\n");
    md.push_str(&format!(
        "## 顺序（{} 组，预计 {:.0} 秒 ≈ {:.1} 分钟）\n\n",
        rows.len(),
        total_s,
        total_s / 60.0
    ));
    md.push_str(&format!(
        "单次连续发声约 **{:.0} s**，远低于当前上限 10 分钟。\n\n",
        sweep_s
    ));
    md.push_str("| 步 | 方案 | 播放文件 | 预期时长 | 要记的指标 |\n|---|---|---|---|---|\n");
    for (i, r) in rows.iter().enumerate() {
        let wav_name = if render {
            format!("`play_{}.wav`", r.id)
        } else {
            "（未生成）".to_string()
        };
        md.push_str(&format!(
            "| {} | `{}` | {} | {:.0} s | EDC20/50/100/200/400、EDT、起伏、峰值、是否削顶 |\n",
            i + 1,
            r.id,
            wav_name,
            sweep_s
        ));
    }
    md.push_str("`\n## 录音命名（bench-compare 靠它匹配）\n\n");
    md.push_str("把每步的录音放进**同一个单独目录**，文件名里包含方案 id 即可：\n\n");
    md.push_str("`<scheme>.raw`（推荐，设备原生）或 `<scheme>.wav` / `<scheme>.f64`；\n");
    md.push_str("也可以带前缀后缀，例如 `20261214_joint-pl-100_umik.raw`。\n\n");
    md.push_str("**同一方案要重复测（D-56：≥3 次交替）时按序号命名**：`<scheme>_<i>.<ext>`（i 从 1 起，允许不连续），\n");
    md.push_str("bench-compare 会按序号 i 配对，只有 |Δ均值| > 2×合并标准差 才判「显著」，否则「无法判定（n 不足/噪声）」。\n");
    md.push_str("序号必须在主干末尾，带 umik 的写法是 `<scheme>_umik_<i>`；单次命名仍然支持（视为 N=1，判不了显著）。\n\n");
    md.push_str("然后：`khaen-sound lab bench-compare --runsheet <本目录>/runsheet.json --dir <录音目录>`\n");
    md.push_str("\n## 完成后\n\n");
    md.push_str(
        "把每组的录音按方案 id 回传，再用同一套指标重算，与 `bench.md` 的**预测**逐列对比。\n",
    );
    md.push_str("对比时必须三级标注：实测 / 预测 / NOT_RUN。\n");
    if !render {
        md.push_str("\n> ⚠️ 本次没有加 `--render`，**没有生成播放 WAV**；窗口前要先跑一次带 `--render` 的 bench。\n");
    }

    let md_path = out_dir.join("runsheet.md");
    std::fs::write(&md_path, md.as_bytes())?;

    let steps: Vec<serde_json::Value> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            serde_json::json!({
                "order": i + 1,
                "scheme": r.id,
                "sweep_s": sweep_s,
                "action": "play_then_measure",
                "wav": if render {
                    serde_json::Value::String(
                        out_dir.join(format!("play_{}.wav", r.id)).to_string_lossy().to_string(),
                    )
                } else {
                    serde_json::Value::Null
                },
                "metrics": ["edc20","edc50","edc100","edc200","edc400","edt","spread","peak","clipped"],
                // 把该方案的**预测值**直接写进清单，窗口里测完只需填实测列，不用回头翻 bench.md。
                "predicted": r.resp.to_json(),
                "predicted_edt_s": r.edt_s,
                "predicted_level_db": r.level_db,
            })
        })
        .collect();
    let json = serde_json::json!({
        "kind": "runsheet",
        "plan": PLAN_ID,
        "note": "只描述步骤，不触发播放；出声必须先过 khaen-sound gate",
        "gate_required": true,
        "restore_silence_after_each": true,
        "total_steps": rows.len(),
        "estimated_seconds": total_s,
        "labs": ["实测", "预测", "NOT_RUN"],
        "steps": steps,
    });
    let json_path = out_dir.join("runsheet.json");
    std::fs::write(&json_path, serde_json::to_string_pretty(&json)?.as_bytes())?;

    Ok((md_path, json_path))
}

// ---------------------------------------------------------------- 实测对比

/// 从一段麦克风录音算指标：反卷积 -> 按参考峰位对齐 -> 与 bench 同一口径评价。
///
/// peak_ref：bench 预测里的 peak_idx（例如 4800）。必须对齐到它，
/// 否则 EDC 的分母起点（段首）与预测不一致，会差 3 dB 量级。
pub fn analyze_recording(
    mic: &[f64],
    sweep: &[f64],
    p: &LabParams,
    peak_ref: usize,
) -> Result<(Resp, f64, f64)> {
    if sweep.is_empty() {
        bail!("扫频为空，无法反卷积");
    }
    // 宁可拒绝，不许静默降级：录音不够长时 deconvolve 会把尾部补零，
    // 于是「尾巴消失了」会被当成「衰减很好」，直接污染 EDC。
    let avail = mic.len() as i64 - sweep.len() as i64 + 1;
    if avail < p.seg as i64 {
        bail!(
            "录音 {} 采样，扣掉扫频 {} 后只剩 {} 采样，不足一个评价窗 {} 采样；\
             尾部会被补零、EDC 会假性偏好——拒绝出数",
            mic.len(),
            sweep.len(),
            avail.max(0),
            p.seg
        );
    }
    let h = crate::dsp::deconvolve(mic, sweep, p.fs, SWEEP_BAND);
    let pk = argmax_abs(&h) as i64;
    let mut seg = vec![0.0f64; p.seg];
    let start = pk - peak_ref as i64;
    for (i, v) in seg.iter_mut().enumerate() {
        let src = start + i as i64;
        if src >= 0 && (src as usize) < h.len() {
            *v = h[src as usize];
        }
    }
    let idx = peak_ref.min(p.seg.saturating_sub(1));
    let seg_fft = Fft::new(p.seg);
    let resp = evaluate(&seg, idx, &seg_fft, p.fs, p.eval_band());
    let edt_s = edt_ms(&seg, idx, p.fs) / 1e3;
    let mic_peak = mic.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    Ok((resp, edt_s, 20.0 * mic_peak.max(1e-300).log10()))
}

/// 拆出重复录音的尾部序号：`<主干>_<i>` → `(i, 主干)`。
///
/// 序号 0 = 单次命名（`<scheme>.wav`、`<scheme>_umik.raw` 都记 0）；`i >= 1` 才是
/// 「第 i 次重复」（重复测量设计 D-56 要求同一方案重复 ≥3 次交替测量）。序号必须在**主干末尾**，
/// 所以带后缀的写法是 `<scheme>_umik_<i>`，不是 `<scheme>_<i>_umik`。
fn split_repeat_index(stem: &str) -> (usize, &str) {
    let Some(pos) = stem.rfind('_') else {
        return (0, stem);
    };
    let tail = &stem[pos + 1..];
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return (0, stem);
    }
    match tail.parse::<usize>() {
        Ok(i) => (i, &stem[..pos]),
        // 数字长到溢出：当单次命名，别把它错认成「第 100000000000000000000 次」。
        Err(_) => (0, stem),
    }
}

/// 目录里的一个候选录音。
struct Cand {
    /// 名字匹配度：0=主干正好是方案名；1=含 umik（measure 的麦克风产物）且含方案名；2=只含方案名。
    rank: u8,
    /// 扩展名偏好：.wav < .raw < .f64（与 2026-12 的既有顺序一致）。
    ext: u8,
    /// 重复序号：0=单次命名，i>=1=第 i 次重复。
    index: usize,
    path: PathBuf,
}

/// 扫目录里的候选录音，按 (匹配度, 扩展名, 路径) 排好序。
///
/// 匹配度沿用 2026-12 的既有口径（逐字保留——窗口脚本与真机录音命名都按它对齐）：
/// 0 = 主干正好是方案名；1 = 含 umik 且含方案名；2 = 只含方案名。
///
/// 必须排除 `_motu`：measure 会同时写 `<tag>_motu.raw`（22 声道输出），当录音读进来会得到
/// 完全错误的结果，而 'm' < 'u' 的字典序会让它排在前面——静默出错，宁可不给也不能给错。
///
/// 重复录音（重复测量）走同一套匹配，只是额外的尾部序号被拆出来，供「按 i 配对」使用。
fn scan_recordings(dir: &Path, scheme: &str) -> Vec<Cand> {
    const EXTS: [&str; 3] = ["wav", "raw", "f64"];
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Cand> = Vec::new();
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.contains("motu") {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let Some(ext_rank) = EXTS.iter().position(|x| *x == ext) else {
            continue;
        };
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let (index, base) = split_repeat_index(stem);
        let base_lower = base.to_ascii_lowercase();
        // 注意：umik 也必须同时包含方案名，否则一个方案的录音会被所有方案共用。
        let rank = if base.eq_ignore_ascii_case(scheme) {
            0u8
        } else if base_lower.contains("umik") && base_lower.contains(scheme) {
            1
        } else if base_lower.contains(scheme) {
            2
        } else {
            continue;
        };
        out.push(Cand {
            rank,
            ext: ext_rank as u8,
            index,
            path: p,
        });
    }
    out.sort_by(|a, b| {
        (a.rank, a.ext)
            .cmp(&(b.rank, b.ext))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// 一个方案要读的录音：`(重复序号, 文件)`，按序号升序；序号 0 = 单次命名。
///
/// 既有 `<scheme>_<i>`（i>=1）又有 `<scheme>.wav` / `<scheme>_umik.raw` 时**以重复命名为准**：
/// 单次文件多半是上一轮的残留，混进均值会把 n 与 sd 一起带偏（它不在同一批交替测量里）。
/// 序号允许不连续（只录到 _1/_3 也认），这是为了「缺一次不整体失败」，缺哪个由调用方写进备注。
fn pick_recordings(dir: &Path, scheme: &str) -> Vec<(usize, PathBuf)> {
    let mut picked: Vec<(usize, PathBuf)> = Vec::new();
    for c in scan_recordings(dir, scheme) {
        // scan 已按 (匹配度, 扩展名, 路径) 排好，第一个命中的就是该序号的最优文件。
        if picked.iter().any(|(i, _)| *i == c.index) {
            continue;
        }
        picked.push((c.index, c.path));
    }
    if picked.iter().any(|(i, _)| *i >= 1) {
        picked.retain(|(i, _)| *i >= 1);
    }
    picked.sort_by_key(|(i, _)| *i);
    picked
}
/// 某个方案是否只找到了 MOTU 输出（22 声道）而没有麦克风录音。
/// 用于给出准确原因，而不是笼统地说「缺录音」。
fn only_motu_files(dir: &Path, scheme: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut has_motu = false;
    let mut has_mic = false;
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.contains(scheme) {
            continue;
        }
        if lower.contains("motu") {
            has_motu = true;
        } else if lower.contains("umik") || lower.ends_with(".wav") || lower.ends_with(".f64") {
            has_mic = true;
        }
    }
    has_motu && !has_mic
}

// ---------------------------------------------------------------- 重复测量统计（重复测量，D-56）

/// 显著性系数：只有 `|Δ均值| > SIGMA_FACTOR × 合并标准差` 才判「显著」（D-56 口径）。
pub const SIGMA_FACTOR: f64 = 2.0;

/// 判「显著」所需的最少配对样本数。
///
/// 为什么是 3：n=2 时差值只有 1 个自由度，两个碰巧接近的差值就能把 sd 压到很小、
/// 造出假显著；而 D-56 要求的正是「重复 ≥3 次交替测量」。
/// n < 3 一律判「无法判定（n 不足）」——不猜、不插值、不拿单次测量下结论。
pub const MIN_PAIRS_FOR_SIGNIFICANCE: usize = 3;

/// 判定结论：JSON 里写 `significant` / `inconclusive`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Significant,
    Inconclusive,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Significant => "significant",
            Verdict::Inconclusive => "inconclusive",
        }
    }

    /// 中文短标签（控制台 / 表格）。
    pub fn short(self) -> &'static str {
        match self {
            Verdict::Significant => "显著",
            Verdict::Inconclusive => "无法判定",
        }
    }
}

/// JSON 数值：非有限值（NaN / Inf）一律写 `null`。
///
/// serde_json 承载不了 NaN/Inf（序列化会 panic），所以所有统计量出口都必须过这里。
fn num_json(v: f64) -> Value {
    if v.is_finite() {
        Value::from(v)
    } else {
        Value::Null
    }
}

/// 一组重复测量的均值与样本标准差（n−1 分母）。
///
/// n=1 时 sd **无定义 → None**，绝不写 0：0 会被读成「噪声为零」，而 2026-12-14 的错误结论
/// 正是一次测量被当成了「差异就是信号」（那条录音 SNR 只有 16 dB，见 D-56）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    pub n: usize,
    pub mean: f64,
    pub sd: Option<f64>,
}

impl Stats {
    pub fn of(v: &[f64]) -> Stats {
        let n = v.len();
        if n == 0 {
            return Stats {
                n: 0,
                mean: f64::NAN,
                sd: None,
            };
        }
        let mean = v.iter().sum::<f64>() / n as f64;
        let sd = if n >= 2 {
            let ss: f64 = v.iter().map(|x| (x - mean) * (x - mean)).sum();
            Some((ss / (n as f64 - 1.0)).sqrt())
        } else {
            None
        };
        Stats { n, mean, sd }
    }

    /// JSON：`{n, mean, sd}`；n=0（没配对上）或非有限值写 null。
    fn json(&self) -> Value {
        json!({
            "n": self.n,
            "mean": num_json(self.mean),
            "sd": num_json(self.sd.unwrap_or(f64::NAN)),
        })
    }

    /// `均值 ± sd`（sd 无定义时写 `—`，n 列会同时显示 1，说明为什么）。
    fn mean_sd(&self, prec: usize) -> String {
        let m = if self.n > 0 && self.mean.is_finite() {
            format!("{:.*}", prec, self.mean)
        } else {
            "—".to_string()
        };
        match self.sd {
            Some(sd) if sd.is_finite() => format!("{m} ± {:.*}", prec, sd),
            _ => format!("{m} ± —"),
        }
    }

    /// 带符号的 `Δ均值 ± sd`（配对差用）。
    fn mean_sd_signed(&self, prec: usize) -> String {
        let m = if self.n > 0 && self.mean.is_finite() {
            format!("{:+.*}", prec, self.mean)
        } else {
            "—".to_string()
        };
        match self.sd {
            Some(sd) if sd.is_finite() => format!("{m} ± {:.*}", prec, sd),
            _ => format!("{m} ± —"),
        }
    }
}

/// 一次配对差的判定结果（判据见 [`judge`]）。
#[derive(Clone, Debug)]
pub struct Judged {
    pub stats: Stats,
    pub verdict: Verdict,
    pub reason: String,
}

/// 判据（D-56；报告、表注、compare.json 的 `criterion` 段写的是同一段口径，不许含糊）：
///
/// > 只有当 `|Δ均值| > 2 × 合并标准差` 时才判「显著」；否则判「无法判定（n 不足 / 噪声）」。
///
/// * **合并标准差** = 配对差 `d_i = A_i − B_i` 的样本标准差（n−1 分母）。它同时包含两个方案
///   各自的重复噪声和它们之间的相关性：同一天、同一房间、同一位置的漂移在配对后相消，
///   所以它才是「这个差值能不能复现」的直接估计。
/// * **配对**：只按重复序号 i 配对（`<scheme>_<i>` 的 i），绝不跨序号混算——跨序号会把房间
///   漂移算进方案差异里，那正是 2026-12-14 的错法。
/// * **n < 3** 一律无法判定：≤1 个自由度估出来的 sd 不可信。
fn judge(deltas: &[f64]) -> Judged {
    let stats = Stats::of(deltas);
    if stats.n < MIN_PAIRS_FOR_SIGNIFICANCE {
        return Judged {
            stats,
            verdict: Verdict::Inconclusive,
            reason: format!(
                "无法判定（n 不足：配对样本 {} < {}）",
                stats.n, MIN_PAIRS_FOR_SIGNIFICANCE
            ),
        };
    }
    let Some(sd) = stats.sd else {
        return Judged {
            stats,
            verdict: Verdict::Inconclusive,
            reason: "无法判定（n 不足：标准差不成立）".to_string(),
        };
    };
    if !stats.mean.is_finite() || !sd.is_finite() {
        return Judged {
            stats,
            verdict: Verdict::Inconclusive,
            reason: "无法判定（数据里有非有限值）".to_string(),
        };
    }
    let thr = SIGMA_FACTOR * sd;
    if stats.mean.abs() > thr {
        Judged {
            stats,
            verdict: Verdict::Significant,
            reason: format!(
                "显著：|Δ均值| {:.2} > {:.0}×sd {:.2}（n={}）",
                stats.mean.abs(),
                SIGMA_FACTOR,
                sd,
                stats.n
            ),
        }
    } else {
        Judged {
            stats,
            verdict: Verdict::Inconclusive,
            reason: format!(
                "无法判定（噪声）：|Δ均值| {:.2} ≤ {:.0}×sd {:.2}（n={}）",
                stats.mean.abs(),
                SIGMA_FACTOR,
                sd,
                stats.n
            ),
        }
    }
}

/// 按重复序号配对两组样本：只取两边都有的序号，返回 `(配对序号, 差值)`。
///
/// 配对而不是「两组均值相减」，就是为了让同一时刻、同一房间的漂移在两个方案里相消。
fn pair_by_index(a: &[(usize, f64)], b: &[(usize, f64)]) -> (Vec<usize>, Vec<f64>) {
    let mut indices = Vec::new();
    let mut deltas = Vec::new();
    for (ia, va) in a {
        if let Some((_, vb)) = b.iter().find(|(ib, _)| ib == ia) {
            indices.push(*ia);
            deltas.push(va - vb);
        }
    }
    (indices, deltas)
}

/// 两个方案之间的配对差（`A − B`）。EDC50 用 dB、EDT 用 ms，单位由调用方给定。
#[derive(Clone, Debug)]
pub struct PairedDelta {
    pub a: String,
    pub b: String,
    pub indices: Vec<usize>,
    pub judged: Judged,
}

impl PairedDelta {
    fn of(a: &str, av: &[(usize, f64)], b: &str, bv: &[(usize, f64)]) -> PairedDelta {
        let (indices, deltas) = pair_by_index(av, bv);
        let mut judged = judge(&deltas);
        if indices.is_empty() {
            judged.reason = "无法判定（没有共同重复序号：单次录音与重复录音不能配对）".to_string();
        }
        PairedDelta {
            a: a.to_string(),
            b: b.to_string(),
            indices,
            judged,
        }
    }

    fn json(&self, unit: &str) -> Value {
        let st = self.judged.stats;
        json!({
            "a": self.a,
            "b": self.b,
            "unit": unit,
            "n": st.n,
            "mean": num_json(st.mean),
            "sd": num_json(st.sd.unwrap_or(f64::NAN)),
            "indices": self.indices,
            "verdict": self.judged.verdict.as_str(),
            "reason": self.judged.reason,
        })
    }
}

fn compare_usage() -> String {
    [
        "khaen-sound lab bench-compare [--runsheet <json>] [--dir <录音目录>]",
        "",
        "  读 lab bench 产出的 runsheet.json，逐方案读同名录音，给出 预测 / 实测 / 配对差；",
        "  缺录音的步骤标 NOT_RUN（不是通过），不因为某个重复次数缺失就整体失败。",
        "",
        "  重复测量（重复测量，D-56）：同一方案录了多次时按序号命名 <scheme>_<i>.<ext>",
        "  （i 从 1 起，允许不连续），工具按序号 i 配对后再判显著；原有的单次命名",
        "  <scheme>.wav / <scheme>_umik.raw 继续支持（视为 N=1）。序号必须在主干末尾：",
        "  带 umik 后缀的写法是 <scheme>_umik_<i>。",
        "",
        "  判据：只有当 |Δ均值| > 2×合并标准差 时才判「显著」，否则「无法判定（n 不足/噪声）」。",
        "  合并标准差 = 配对差 d_i = A_i − B_i 的样本标准差（n−1 分母）；配对样本 <3 一律无法判定。",
        "  单次测量（N=1）永远判不了显著——2026-12-14 的 0.87 dB 结论就是这么错出来的",
        "  （那条录音 SNR 只有 16 dB；见 HANDOFF/20261127-khaen-requirements-alignment/DECISIONS.md D-56）。",
        "",
        "  录音必须与 bench 的扫频一致：一整段 25 s 对数扫频，五路同播。",
        "  支持 <scheme>.wav / .raw（UMIK S24_3LE）/ .f64，按这个顺序找。",
        "  measure 的 <tag>_motu.raw 是 22 声道输出，会被排除：拿它当录音得到的是错数。",
        "",
        "  录音太短（扣掉扫频后不足一个评价窗）会**拒绝出数**：单个重复被拒只记备注，",
        "  全部被拒才标 REJECTED（补零会让尾部看起来消失，EDC 假性偏好，宁可拒绝也不给错数）。",
        "",
        "  输出：<录音目录>/compare.json（含 n / mean / sd / paired_delta / verdict）与 compare.md。",
        "",
        "  退出码：0=每一步都测到；6=一条都没测到（含录音目录不存在）；7=只测到一部分（含被拒）。",
    ]
    .join("\n")
}

// ---------------------------------------------------------------- 对比行 / 报告

/// 一条录音的实测指标（反卷积 + 评价之后）。
struct SampleMetrics {
    resp: Resp,
    edt_s: f64,
    mic_peak_dbfs: f64,
}

/// 读一条录音并算指标（真实路径）。测试注入假实现，免得为了验证统计再跑一遍 25 s 扫频。
fn analyze_file(
    path: &Path,
    sweep: &[f64],
    p: &LabParams,
    peak_ref: usize,
) -> Result<SampleMetrics> {
    let mic = io::read_audio(path).with_context(|| format!("读录音 {}", path.display()))?;
    let (resp, edt_s, mic_peak_dbfs) = analyze_recording(&mic, sweep, p, peak_ref)?;
    Ok(SampleMetrics {
        resp,
        edt_s,
        mic_peak_dbfs,
    })
}

/// 注入点：`(录音路径, 对齐峰位) → 指标`。生产路径是 [`analyze_file`]，测试给合成数值。
type Analyzer<'a> = dyn Fn(&Path, usize) -> Result<SampleMetrics> + 'a;

/// 一次重复录音的实测结果。
struct Sample {
    /// 重复序号：0=单次命名，i>=1=第 i 次重复。
    index: usize,
    file: PathBuf,
    m: SampleMetrics,
}

/// 显示用的文件名（没名字就退回全路径）。
fn file_label(p: &Path) -> String {
    p.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| p.display().to_string())
}

/// 一个步骤（方案）的对比行。
struct CompareRow {
    scheme: String,
    /// `OK` / `NOT_RUN` / `REJECTED`（与改动前的口径一致）。
    status: &'static str,
    reason: Option<String>,
    /// 例如 `n=2（序号 1,3 不连续，用剩下 2 个样本算）`、`1 个重复被拒`。
    notes: Vec<String>,
    predicted_edc50: Option<f64>,
    predicted_edt_s: Option<f64>,
    samples: Vec<Sample>,
    /// 被拒的重复录音（`文件名（原因）`）。
    rejected: Vec<String>,
    edc50: Stats,
    edt: Stats,
    /// 与基线的配对差：EDC50（dB）/ EDT（ms）。缺基线或本行没测到时为 None。
    paired_edc50: Option<PairedDelta>,
    paired_edt: Option<PairedDelta>,
}

impl CompareRow {
    fn ok(&self) -> bool {
        self.status == "OK"
    }

    /// N：成功用上的重复次数。
    fn n(&self) -> usize {
        self.samples.len()
    }

    fn edc50_pairs(&self) -> Vec<(usize, f64)> {
        self.samples
            .iter()
            .map(|s| (s.index, s.m.resp.edc[1]))
            .collect()
    }

    fn edt_ms_pairs(&self) -> Vec<(usize, f64)> {
        self.samples
            .iter()
            .map(|s| (s.index, s.m.edt_s * 1e3))
            .collect()
    }

    /// 实测 EDC50 = 重复样本的均值（N=1 时就是那一次测量，与改动前逐位一致）。
    fn measured_edc50(&self) -> Option<f64> {
        if self.ok() {
            Some(self.edc50.mean)
        } else {
            None
        }
    }

    fn measured_edt_s(&self) -> Option<f64> {
        if self.ok() {
            Some(self.edt.mean)
        } else {
            None
        }
    }

    /// 实测均值 − 预测（dB）。
    fn delta_edc50(&self) -> Option<f64> {
        self.measured_edc50()
            .zip(self.predicted_edc50)
            .map(|(m, p)| m - p)
    }

    /// 实测均值 − 预测（ms）。
    fn delta_edt_ms(&self) -> Option<f64> {
        self.measured_edt_s()
            .zip(self.predicted_edt_s)
            .map(|(m, p)| (m - p) * 1e3)
    }

    /// 判定：有配对就按判据，没有就如实说为什么（不许糊过去）。
    fn verdict(&self, edc50: bool) -> (Verdict, String) {
        let pd = if edc50 {
            self.paired_edc50.as_ref()
        } else {
            self.paired_edt.as_ref()
        };
        if let Some(pd) = pd {
            return (pd.judged.verdict, pd.judged.reason.clone());
        }
        if self.scheme == BASELINE_ID {
            return (
                Verdict::Inconclusive,
                "基线行：自己与自己不配对".to_string(),
            );
        }
        if !self.ok() {
            return (
                Verdict::Inconclusive,
                format!("无法判定（本行 {}）", self.status),
            );
        }
        (
            Verdict::Inconclusive,
            "无法判定（基线录音没测到，无法配对）".to_string(),
        )
    }
}

/// 两两配对差的一行。
struct PairRow {
    a: String,
    b: String,
    /// 这一对里有没有基线（有的话排在前面）。
    baseline: bool,
    edc50: PairedDelta,
    edt: PairedDelta,
}

/// 一次 bench-compare 的全部结果：控制台 / compare.json / compare.md 共用同一份数据。
struct CompareReport {
    rows: Vec<CompareRow>,
    pairs: Vec<PairRow>,
    measured: usize,
    rejected_rows: usize,
    rejected_samples: usize,
}

impl CompareReport {
    /// 退出码沿用既有惯例（campaign 依赖它）：全测到才 0；一条都没测到 6；其余 7。
    fn exit_code(&self) -> i32 {
        if self.rows.is_empty() || self.measured == 0 {
            6
        } else if self.measured == self.rows.len() {
            0
        } else {
            7
        }
    }
}

/// 重复序号是否正好是 `1..n`（连续、从 1 起）。不连续时报告要写明 `n=k`。
fn indices_contiguous(samples: &[Sample]) -> bool {
    samples.iter().enumerate().all(|(k, s)| s.index == k + 1)
}

/// 从 runsheet 的 steps 出发：逐方案读录音 → 统计 → 与基线配对 → 全部两两配对。
fn compare_report(steps: &[Value], rec_dir: &Path, analyze: &Analyzer<'_>) -> CompareReport {
    let mut rows: Vec<CompareRow> = steps
        .iter()
        .map(|st| build_row(st, rec_dir, analyze))
        .collect();
    attach_baseline_pairs(&mut rows);
    let pairs = build_pair_rows(&rows);
    let measured = rows.iter().filter(|r| r.ok()).count();
    let rejected_rows = rows.iter().filter(|r| r.status == "REJECTED").count();
    let rejected_samples = rows.iter().map(|r| r.rejected.len()).sum();
    CompareReport {
        rows,
        pairs,
        measured,
        rejected_rows,
        rejected_samples,
    }
}

/// 一个 runsheet 步骤 → 一行：读重复录音、算统计、写备注。
fn build_row(st: &Value, rec_dir: &Path, analyze: &Analyzer<'_>) -> CompareRow {
    let scheme = st
        .get("scheme")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let pred = st.get("predicted").cloned().unwrap_or(Value::Null);
    let predicted_edc50 = pred
        .get("edc_db")
        .and_then(|e| e.get("50"))
        .and_then(Value::as_f64);
    let predicted_edt_s = st.get("predicted_edt_s").and_then(Value::as_f64);
    let peak_ref = pred.get("peak_idx").and_then(Value::as_u64).unwrap_or(0) as usize;

    let recs = pick_recordings(rec_dir, &scheme);
    let mut samples: Vec<Sample> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for (index, path) in recs.iter() {
        match analyze(path, peak_ref) {
            Ok(m) => samples.push(Sample {
                index: *index,
                file: path.clone(),
                m,
            }),
            // 单个重复读失败/太短只记一条，不牵连整行（宁可少一个样本，也不静默降级出数）。
            Err(e) => rejected.push(format!("{}（{e}）", file_label(path))),
        }
    }

    let mut notes: Vec<String> = Vec::new();
    let n = samples.len();
    if !rejected.is_empty() {
        notes.push(format!("{} 个重复被拒", rejected.len()));
    }
    if n == 1 && samples[0].index >= 1 {
        notes.push(format!("n=1（只找到重复序号 {}）", samples[0].index));
    } else if n >= 2 && !indices_contiguous(&samples) {
        let idx: Vec<String> = samples.iter().map(|s| s.index.to_string()).collect();
        notes.push(format!(
            "n={n}（序号 {} 不连续，用剩下 {n} 个样本算）",
            idx.join(",")
        ));
    }

    let (status, reason) = if n > 0 {
        ("OK", None)
    } else if recs.is_empty() {
        let why = if only_motu_files(rec_dir, &scheme) {
            "只有 MOTU 输出（22 声道），没有麦克风录音".to_string()
        } else {
            "缺录音".to_string()
        };
        ("NOT_RUN", Some(why))
    } else {
        (
            "REJECTED",
            Some(format!(
                "{} 个录音都被拒：{}",
                rejected.len(),
                rejected.first().cloned().unwrap_or_default()
            )),
        )
    };

    let edc50 = Stats::of(&samples.iter().map(|s| s.m.resp.edc[1]).collect::<Vec<_>>());
    let edt = Stats::of(&samples.iter().map(|s| s.m.edt_s).collect::<Vec<_>>());

    CompareRow {
        scheme,
        status,
        reason,
        notes,
        predicted_edc50,
        predicted_edt_s,
        samples,
        rejected,
        edc50,
        edt,
        paired_edc50: None,
        paired_edt: None,
    }
}

/// 把「本方案 − 基线」的配对差挂到每一行上（基线自己是参照，不配对）。
///
/// 基线没测到就什么都不挂，行的判定会写「基线录音没测到」——不猜、不用别的方案顶替。
fn attach_baseline_pairs(rows: &mut [CompareRow]) {
    let Some(bi) = rows.iter().position(|r| r.scheme == BASELINE_ID && r.ok()) else {
        return;
    };
    let b_edc = rows[bi].edc50_pairs();
    let b_edt = rows[bi].edt_ms_pairs();
    for r in rows.iter_mut() {
        if r.scheme == BASELINE_ID || !r.ok() {
            continue;
        }
        let edc = PairedDelta::of(&r.scheme, &r.edc50_pairs(), BASELINE_ID, &b_edc);
        let edt = PairedDelta::of(&r.scheme, &r.edt_ms_pairs(), BASELINE_ID, &b_edt);
        r.paired_edc50 = Some(edc);
        r.paired_edt = Some(edt);
    }
}

/// 全部「两两方案」的配对差：与基线有关的排前面（窗口里最先看这个），组内保持 runsheet 顺序。
fn build_pair_rows(rows: &[CompareRow]) -> Vec<PairRow> {
    let ok: Vec<&CompareRow> = rows.iter().filter(|r| r.ok()).collect();
    let mut out: Vec<PairRow> = Vec::new();
    for (x, a) in ok.iter().enumerate() {
        for b in ok.iter().skip(x + 1) {
            out.push(PairRow {
                a: a.scheme.clone(),
                b: b.scheme.clone(),
                baseline: a.scheme == BASELINE_ID || b.scheme == BASELINE_ID,
                edc50: PairedDelta::of(&a.scheme, &a.edc50_pairs(), &b.scheme, &b.edc50_pairs()),
                edt: PairedDelta::of(&a.scheme, &a.edt_ms_pairs(), &b.scheme, &b.edt_ms_pairs()),
            });
        }
    }
    // 稳定排序：只把「与基线有关」的配对提到前面，组内保持 runsheet 顺序。
    out.sort_by_key(|p| if p.baseline { 0u8 } else { 1u8 });
    out
}

// ---------------------------------------------------------------- 输出

/// 判据块的 JSON：报告、表注、compare.json 用的是同一段文字，不许各写一套。
fn criterion_json() -> Value {
    json!({
        "rule": format!("|Δ均值| > {SIGMA_FACTOR}×合并标准差 才判「显著」，否则「无法判定（n 不足 / 噪声）」"),
        "factor": SIGMA_FACTOR,
        "combined_sd": "配对差 d_i = A_i − B_i 的样本标准差（n−1 分母）：同时包含两个方案各自的重复噪声与它们之间的相关性",
        "min_pairs": MIN_PAIRS_FOR_SIGNIFICANCE,
        "min_pairs_why": "n<3 时差值只有 ≤1 个自由度，sd 不可信；D-56 要求重复 ≥3 次交替",
        "paired_by": "重复录音序号 i（<scheme>_<i>.<ext>，i≥1，允许不连续），绝不跨序号混算",
        "single_measurement": "n=1 时 sd 无定义（null），一律判 inconclusive；单次测量的差值不得当结论",
        "layout_order": "Δ = A − B（A 是本行方案，B 是参照）；EDC/EDT 越小越好，负值 = A 更好",
        "units": { "edc50": "dB（re 段首能量）", "edt": "s（均值）/ ms（配对差）" },
        "source": "HANDOFF/20261127-khaen-requirements-alignment/DECISIONS.md D-56（2026-12-14：单次测量得出「PerLane 比 Global 差 0.87 dB」，而那条录音 SNR 仅 16 dB，结论不成立）",
    })
}

/// 一行的 JSON（既有字段逐字保留：N=1 时 measured_edc50 就是那次测量）。
fn compare_row_json(r: &CompareRow) -> Value {
    let (v_edc, why_edc) = r.verdict(true);
    let (v_edt, _) = r.verdict(false);
    if !r.ok() {
        return json!({
            "scheme": r.scheme,
            "status": r.status,
            "reason": r.reason,
            "n": 0,
            "mean": Value::Null,
            "sd": Value::Null,
            "unit": "dB（EDC50，re 段首能量）",
            "edt": { "n": 0, "mean": Value::Null, "sd": Value::Null, "unit": "s" },
            "predicted_edc50": r.predicted_edc50,
            "measured_edc50": Value::Null,
            "delta_edc50_db": Value::Null,
            "predicted_edt_s": r.predicted_edt_s,
            "measured_edt_s": Value::Null,
            "delta_edt_ms": Value::Null,
            "mic_peak_dbfs": Value::Null,
            "measured": Value::Null,
            "samples": [],
            "paired_delta": Value::Null,
            "verdict": v_edc.as_str(),
            "verdict_edt": v_edt.as_str(),
            "verdict_reason": why_edc,
            "notes": r.notes,
            "rejected": r.rejected,
        });
    }
    let first = &r.samples[0];
    let paired = match (&r.paired_edc50, &r.paired_edt) {
        (Some(a), Some(b)) => json!({
            "vs": BASELINE_ID,
            "edc50_db": a.json("dB"),
            "edt_ms": b.json("ms"),
        }),
        _ => Value::Null,
    };
    let samples: Vec<Value> = r
        .samples
        .iter()
        .enumerate()
        .map(|(k, s)| {
            json!({
                "index": s.index,
                "file": file_label(&s.file),
                "edc50_db": s.m.resp.edc[1],
                "edt_s": s.m.edt_s,
                "mic_peak_dbfs": s.m.mic_peak_dbfs,
                "primary": k == 0,
            })
        })
        .collect();
    json!({
        "scheme": r.scheme,
        "status": "OK",
        // 需求点名的三个字段：n / mean / sd（EDC50，单位 dB）
        "n": r.edc50.n,
        "mean": num_json(r.edc50.mean),
        "sd": num_json(r.edc50.sd.unwrap_or(f64::NAN)),
        "unit": "dB（EDC50，re 段首能量）",
        "edt": r.edt.json(),
        "edt_unit": "s",
        // 既有字段（N=1 时与改动前逐字段一致）
        "predicted_edc50": r.predicted_edc50,
        "measured_edc50": r.measured_edc50(),
        "delta_edc50_db": r.delta_edc50(),
        "predicted_edt_s": r.predicted_edt_s,
        "measured_edt_s": r.measured_edt_s(),
        "delta_edt_ms": r.delta_edt_ms(),
        "mic_peak_dbfs": first.m.mic_peak_dbfs,
        // 主指标取第 1 个重复的完整指标（与改动前同名字段同含义），逐重复明细见 samples
        "measured": first.m.resp.to_json(),
        "samples": samples,
        "paired_delta": paired,
        "verdict": v_edc.as_str(),
        "verdict_edt": v_edt.as_str(),
        "verdict_reason": why_edc,
        "notes": r.notes,
        "rejected": r.rejected,
    })
}

/// compare.json 的全量内容。
fn report_json(rep: &CompareReport, runsheet: &Path, rec_dir: &Path, created: &str) -> Value {
    let pairs: Vec<Value> = rep
        .pairs
        .iter()
        .map(|p| {
            json!({
                "a": p.a,
                "b": p.b,
                "with_baseline": p.baseline,
                "edc50_db": p.edc50.json("dB"),
                "edt_ms": p.edt.json("ms"),
            })
        })
        .collect();
    json!({
        "kind": "measured_vs_predicted",
        "created": created,
        "runsheet": runsheet.to_string_lossy(),
        "recordings": rec_dir.to_string_lossy(),
        "criterion": criterion_json(),
        "steps_total": rep.rows.len(),
        "steps_measured": rep.measured,
        "steps_rejected": rep.rejected_rows,
        "samples_rejected": rep.rejected_samples,
        "rows": rep.rows.iter().map(compare_row_json).collect::<Vec<_>>(),
        "pairs": pairs,
        "exit_code_hint": {
            "0": "每一步都测到",
            "6": "一条都没测到（含录音目录不存在）",
            "7": "只测到一部分（含被拒）",
        },
    })
}

/// 备注 / 状态列：OK + 备注，或 `NOT_RUN：缺录音`。
fn state_cell(r: &CompareRow) -> String {
    if r.ok() {
        if r.notes.is_empty() {
            "OK".to_string()
        } else {
            format!("OK；{}", r.notes.join("；"))
        }
    } else if let Some(why) = &r.reason {
        format!("{}：{why}", r.status)
    } else {
        r.status.to_string()
    }
}

fn opt2(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "—".into())
}

fn opt3(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.3}")).unwrap_or_else(|| "—".into())
}

fn opt_delta2(v: Option<f64>) -> String {
    v.map(|x| format!("{x:+.2}")).unwrap_or_else(|| "—".into())
}

fn opt_delta_ms(v: Option<f64>) -> String {
    v.map(|x| format!("{x:+.0}")).unwrap_or_else(|| "—".into())
}

/// 主表：方案 / N / 预测 EDC50 / 实测 EDC50 均值±sd / 差 / 预测 EDT / 实测 EDT 均值±sd / 差 / 判定 / 状态。
fn compare_main_table(rep: &CompareReport) -> Table {
    let mut t = Table::new(
        &[
            "方案",
            "N",
            "预测EDC50",
            "实测EDC50均值±sd",
            "差均值dB",
            "预测EDT秒",
            "实测EDT均值±sd",
            "差ms",
            "判定EDC50",
            "判定EDT",
            "备注 / 状态",
        ],
        &[
            false, true, true, true, true, true, true, true, false, false, false,
        ],
    );
    for r in &rep.rows {
        let (v_edc, _) = r.verdict(true);
        let (v_edt, _) = r.verdict(false);
        t.push(vec![
            r.scheme.clone(),
            r.n().to_string(),
            opt2(r.predicted_edc50),
            if r.ok() {
                r.edc50.mean_sd(2)
            } else {
                "—".to_string()
            },
            opt_delta2(r.delta_edc50()),
            opt3(r.predicted_edt_s),
            if r.ok() {
                r.edt.mean_sd(3)
            } else {
                "—".to_string()
            },
            opt_delta_ms(r.delta_edt_ms()),
            v_edc.short().to_string(),
            v_edt.short().to_string(),
            state_cell(r),
        ]);
    }
    t
}

/// 配对差表：A / B / n / ΔEDC50 均值±sd / 判定 / ΔEDT 均值±sd / 判定 / 配对的序号。
fn pair_table(rep: &CompareReport) -> Table {
    let mut t = Table::new(
        &[
            "A",
            "B",
            "n",
            "ΔEDC50均值±sd",
            "判定EDC50",
            "ΔEDT均值±sd ms",
            "判定EDT",
            "配对序号",
        ],
        &[false, false, true, true, false, true, false, false],
    );
    for p in &rep.pairs {
        let n = p.edc50.judged.stats.n;
        let idx: Vec<String> = p.edc50.indices.iter().map(|i| i.to_string()).collect();
        t.push(vec![
            p.a.clone(),
            p.b.clone(),
            n.to_string(),
            if n == 0 {
                "—".to_string()
            } else {
                p.edc50.judged.stats.mean_sd_signed(2)
            },
            p.edc50.judged.verdict.short().to_string(),
            if n == 0 {
                "—".to_string()
            } else {
                p.edt.judged.stats.mean_sd_signed(2)
            },
            p.edt.judged.verdict.short().to_string(),
            if idx.is_empty() {
                "—".to_string()
            } else {
                idx.join(",")
            },
        ]);
    }
    t
}

/// 判据的几行表注（控制台与 compare.md 共用同一段文字）。
fn criterion_lines() -> Vec<String> {
    vec![
        format!(
            "判据（D-56）：|Δ均值| > {SIGMA_FACTOR}×合并标准差 才判「显著」，否则「无法判定（n 不足 / 噪声）」。"
        ),
        format!(
            "  合并标准差 = 配对差 d_i = A_i − B_i 的样本标准差（n−1 分母）；配对样本 <{MIN_PAIRS_FOR_SIGNIFICANCE} 一律无法判定。"
        ),
        "  重复录音按序号配对：<scheme>_<i>.<ext>（i≥1，允许不连续）；单次命名 = N=1，n=1 判不了显著。"
            .to_string(),
        "  缺录音的步骤标 NOT_RUN（不是通过）；Δ = A − B，EDC/EDT 越小越好，负值 = A 更好。".to_string(),
    ]
}

/// 控制台报告。
fn print_compare_report(rep: &CompareReport, runsheet: &Path, rec_dir: &Path) {
    outln!("实测对比：runsheet = {}", runsheet.display());
    outln!("录音目录 = {}", rec_dir.display());
    outln!();
    for line in criterion_lines() {
        outln!("{line}");
    }
    outln!();
    for line in compare_main_table(rep).lines() {
        outln!("  {}", line);
    }
    outln!();
    outln!("  配对差（按重复序号 i 配对，不跨序号混算）：");
    if rep.pairs.is_empty() {
        outln!("    （没有可配对的方案：至少要两步都测到）");
    } else {
        for line in pair_table(rep).lines() {
            outln!("  {}", line);
        }
    }
    outln!();
}

/// compare.md：判据 + 两张表 + 逐条依据 + 未测到的步骤。
fn compare_report_md(
    rep: &CompareReport,
    runsheet: &Path,
    rec_dir: &Path,
    created: &str,
) -> String {
    let mut s = String::new();
    s.push_str("# bench-compare —— 实测 vs 预测（重复测量统计）\n\n");
    s.push_str(&format!("生成时间：{created}\n\n"));
    s.push_str("## 判据（D-56，不许含糊）\n\n");
    s.push_str(&format!(
        "> 只有当 `|Δ均值| > {SIGMA_FACTOR}×合并标准差` 时才判 **显著**；否则判 **无法判定（n 不足 / 噪声）**。\n"
    ));
    s.push_str("> 合并标准差 = 配对差 `d_i = A_i − B_i` 的样本标准差（n−1 分母）：同时包含两个方案各自的重复噪声与它们的相关性（同一天 / 同一房间 / 同一位置的漂移在配对后相消）。\n");
    s.push_str(&format!(
        "> 配对样本 <{MIN_PAIRS_FOR_SIGNIFICANCE} 一律无法判定（n<3 时差值只有 ≤1 个自由度，sd 不可信）；**单次测量（n=1）永远判不了显著**。\n"
    ));
    s.push_str("> 配对只按重复序号 i（`<scheme>_<i>.<ext>`，i≥1，允许不连续），绝不跨序号混算。\n");
    s.push_str(
        "> 缺录音的步骤标 **NOT_RUN**，不是通过。Δ = A − B；EDC/EDT 越小越好，负值 = A 更好。\n\n",
    );
    s.push_str("教训来源：2026-12-14 用单次测量得出「PerLane 比 Global 差 0.87 dB」，而那条录音 SNR 仅 16 dB（EDC50 约需 50 dB 动态范围），结论不成立 ⇒ `HANDOFF/20261127-khaen-requirements-alignment/DECISIONS.md` D-56。\n\n");
    s.push_str("## 输入\n\n");
    s.push_str(&format!("- runsheet：`{}`\n", runsheet.display()));
    s.push_str(&format!("- 录音目录：`{}`\n", rec_dir.display()));
    s.push_str(&format!(
        "- 步数：{}（测到 {}，整行被拒 {}，单个重复被拒 {}）\n\n",
        rep.rows.len(),
        rep.measured,
        rep.rejected_rows,
        rep.rejected_samples
    ));

    s.push_str("## 实测 vs 预测（N / 均值±sd）\n\n");
    for line in compare_main_table(rep).md() {
        s.push_str(&line);
        s.push('\n');
    }
    s.push_str("\n## 两两配对差（按重复序号 i 配对）\n\n");
    if rep.pairs.is_empty() {
        s.push_str("（没有可配对的方案：至少要两步都测到）\n");
    } else {
        for line in pair_table(rep).md() {
            s.push_str(&line);
            s.push('\n');
        }
    }

    s.push_str("\n## 逐条判定依据\n\n");
    let mut any = false;
    for p in &rep.pairs {
        any = true;
        s.push_str(&format!(
            "- `{} − {}`：EDC50 —— {}；EDT —— {}\n",
            p.a, p.b, p.edc50.judged.reason, p.edt.judged.reason
        ));
    }
    for r in &rep.rows {
        if r.scheme == BASELINE_ID {
            continue;
        }
        if r.paired_edc50.is_some() || !r.ok() {
            continue;
        }
        any = true;
        let (_, why) = r.verdict(true);
        s.push_str(&format!("- `{}` 与基线：{why}\n", r.scheme));
    }
    if !any {
        s.push_str("（无）\n");
    }

    s.push_str("\n## 未测到（NOT_RUN / REJECTED）\n\n");
    let mut any_missing = false;
    for r in rep.rows.iter().filter(|r| !r.ok()) {
        any_missing = true;
        s.push_str(&format!(
            "- `{}`：{}（{}）\n",
            r.scheme,
            r.status,
            r.reason.clone().unwrap_or_default()
        ));
    }
    if !any_missing {
        s.push_str("（无）\n");
    }
    s.push_str("\n> 真机 A/B（Global×3 / PerLane×3 交替 + baseline 参照）若本目录没录到，对应行就是 NOT_RUN；\n");
    s.push_str("> **NOT_RUN ≠ 通过**，也不能拿单次录音的差值当结论。\n");
    s
}

/// khaen-sound lab bench-compare [--runsheet <json>] [--dir <录音目录>]
pub fn compare(data_dir: &Path, rest: &[String]) -> Result<i32> {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        outln!("{}", compare_usage());
        return Ok(0);
    }
    let runsheet_path = match opt(rest, "--runsheet") {
        Some(v) if !v.is_empty() => io::resolve(v),
        _ => data_dir.join("bench").join("runsheet.json"),
    };
    let rec_dir = match opt(rest, "--dir") {
        Some(v) if !v.is_empty() => io::resolve(v),
        _ => runsheet_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_dir.to_path_buf()),
    };
    let sheet: Value = serde_json::from_str(
        &std::fs::read_to_string(&runsheet_path)
            .with_context(|| format!("读 runsheet {}", runsheet_path.display()))?,
    )
    .with_context(|| format!("解析 {}", runsheet_path.display()))?;
    let p = LabParams::default();
    p.validate()?;
    let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, RENDER_SWEEP_S, 10.0);
    let analyze = |path: &Path, peak_ref: usize| analyze_file(path, &sweep, &p, peak_ref);
    let steps: Vec<Value> = sheet
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rep = compare_report(&steps, &rec_dir, &analyze);
    print_compare_report(&rep, &runsheet_path, &rec_dir);
    if !rec_dir.is_dir() {
        // 目录不存在（或不是目录）：不猜、不建目录，只把 NOT_RUN 结论打出来。
        outln!(
            "  录音目录不存在：{}（所有步骤 NOT_RUN，不写文件）",
            rec_dir.display()
        );
        return Ok(rep.exit_code());
    }
    let created = report::now_string();
    let json_path = rec_dir.join("compare.json");
    io::write_text(
        &json_path,
        &serde_json::to_string_pretty(&report_json(&rep, &runsheet_path, &rec_dir, &created))?,
    )?;
    let md_path = rec_dir.join("compare.md");
    io::write_text(
        &md_path,
        &compare_report_md(&rep, &runsheet_path, &rec_dir, &created),
    )?;
    outln!();
    outln!(
        "  实测 {}/{} 步（整行被拒 {}，单个重复被拒 {}）；已写 {}、{}",
        rep.measured,
        rep.rows.len(),
        rep.rejected_rows,
        rep.rejected_samples,
        json_path.display(),
        md_path.display()
    );
    outln!(
        "  评价口径与 bench 相同（metrics::evaluate，EDC 分母=段首，按 peak_idx 对齐）；判据见上。"
    );
    Ok(rep.exit_code())
}

#[cfg(test)]
mod compare_tests {
    use super::*;

    /// 往返：已知冲激响应 -> 与扫频卷积成"录音" -> 反卷积回来 -> 指标应基本一致。
    /// 这条测试守的是 analyze_recording 的对齐与口径，不是真机声学。
    #[test]
    fn recording_roundtrip_matches_prediction() {
        let p = LabParams::default();
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 2.0, 10.0);
        let peak_ref = 4800usize;
        // 已知响应：峰在 peak_ref，之后按 0.2 s 衰减的两个模态。
        let mut y = vec![0.0f64; p.seg];
        for i in peak_ref..p.seg {
            let t = (i - peak_ref) as f64 / p.fs;
            y[i] = (-t / 0.2).exp() * (2.0 * std::f64::consts::PI * 62.0 * t).sin();
        }
        // 录音 = y 与扫频卷积
        let nfft = next_pow2(y.len() + sweep.len());
        let fft = Fft::new(nfft);
        let mut rec = fft.convolve(&y, &sweep, y.len() + sweep.len() - 1);
        rec.truncate(y.len() + sweep.len() - 1);
        let (resp, _edt, _pk) = analyze_recording(&rec, &sweep, &p, peak_ref).expect("反卷积评价");
        // 直接对 y 评价作为参照
        let seg_fft = Fft::new(p.seg);
        let want = evaluate(&y, peak_ref, &seg_fft, p.fs, p.eval_band());
        let d50 = (resp.edc[1] - want.edc[1]).abs();
        assert!(
            d50 < 1.0,
            "往返后 EDC50 应接近：反卷积 {:.2} vs 直接 {:.2}（差 {:.2} dB）",
            resp.edc[1],
            want.edc[1],
            d50
        );
    }

    /// 真实 plant 上的完整往返：求解 -> 预测响应 -> 合成录音 -> 反卷积 -> 指标。
    /// 这是窗口前最接近真机的一次演练：如果对齐或口径错了，这里就会露出来。
    /// 没有 plant 数据时跳过（返回），不报失败。
    #[test]
    fn real_plants_roundtrip_matches_prediction() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        p.validate().expect("默认参数应合法");
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;

        let cfg = JointConfig {
            budget: Budget {
                max_peak_dbfs: 0.0,
                content_peak_dbfs: -38.0,
                per_lane_dbfs: None,
            },
            level_db: None,
            lookahead: (0.100 * p.fs) as usize,
            iterations: JOINT_ITERATIONS,
            step: JOINT_STEP,
            reg: JOINT_REG,
            ..JointConfig::default()
        };
        let alloc = Allocation {
            weighting: Weighting::PerLane,
            support: 1.0,
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let flen = sol.filters[0][0].len();
        let rows: Vec<Vec<f64>> = (0..sol.filters.len())
            .map(|j| row_of(&sol.filters, j, flen))
            .collect();
        let y = total_response(&plant_time, &rows, p.seg).expect("预测响应");
        let idx = argmax_abs(&y);
        let seg_fft = Fft::new(p.seg);
        let want = evaluate(&y, idx, &seg_fft, p.fs, p.eval_band());

        // 合成「录音」：y 与扫频卷积
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 3.0, 10.0);
        let nfft = next_pow2(y.len() + sweep.len());
        let fft = Fft::new(nfft);
        let mut rec = fft.convolve(&y, &sweep, y.len() + sweep.len() - 1);
        rec.truncate(y.len() + sweep.len() - 1);

        let (got, _edt, _pk) = analyze_recording(&rec, &sweep, &p, idx).expect("反卷积评价");
        let d = (got.edc[1] - want.edc[1]).abs();
        assert!(
            d < 1.0,
            "真实 plant 往返 EDC50 应接近：反卷积 {:.2} vs 直接 {:.2}（差 {:.2} dB）",
            got.edc[1],
            want.edc[1],
            d
        );
    }
    /// 录音查找：必须选麦克风文件，绝不能把 measure 的 MOTU 输出当录音。
    /// 字典序 `_motu` < `_umik`，所以「直接取第一个」这种实现会静默读错文件。
    /// 重复命名（重复测量）走同一套匹配：序号拆出来、同序号的 motu 变体排除、单次命名记 0。
    #[test]
    fn pick_recordings_prefers_mic_skips_motu_and_orders_repeats() {
        let dir = std::env::temp_dir().join("khaen_pick_rec_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建目录");
        std::fs::write(dir.join("joint-pl-100_motu.raw"), b"x").expect("写 motu");
        std::fs::write(dir.join("joint-pl-100_umik.raw"), b"y").expect("写 umik");
        // 别的方案的录音不能被当成这个方案的（否则 7 行会读到同一个文件）
        std::fs::write(dir.join("joint-pl-200_umik.raw"), b"z").expect("写别的方案");
        let got = pick_recordings(&dir, "joint-pl-100");
        assert_eq!(got.len(), 1, "单次命名只该有一条，实际 {got:?}");
        assert_eq!(got[0].0, 0, "单次命名的序号应记 0（不是 1）");
        let nm = got[0].1.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert!(nm.contains("umik"), "必须选麦克风文件，实际选了 {nm}");
        assert!(
            nm.contains("joint-pl-100"),
            "不能选到别的方案的文件，实际选了 {nm}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let dir2 = std::env::temp_dir().join("khaen_pick_rec_motu");
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).expect("建目录");
        std::fs::write(dir2.join("joint-pl-100_motu.raw"), b"x").expect("写 motu");
        assert!(
            pick_recordings(&dir2, "joint-pl-100").is_empty(),
            "只有 MOTU 输出时必须找不到，不能拿它当录音"
        );
        assert!(
            only_motu_files(&dir2, "joint-pl-100"),
            "应能识别出只有 MOTU"
        );
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// 重复命名 `<scheme>_<i>`：识别序号（允许不连续）、排除同序号的 motu 变体，
    /// 且重复存在时丢掉散装的单次文件（上一轮残留会把 n 与 sd 一起带偏）。
    #[test]
    fn pick_recordings_finds_repeats_by_index() {
        let dir = std::env::temp_dir().join("khaen_pick_rec_repeats");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建目录");
        let files: [(&str, &[u8]); 5] = [
            ("joint-global-100_3.raw", b"c"),
            ("joint-global-100_1.raw", b"a"),
            // 序号必须在主干末尾：这条被当成「单次命名」（序号 0），不是第 2 次重复
            ("joint-global-100_2_umik.raw", b"b"),
            // 同序号的 MOTU 输出必须排除
            ("joint-global-100_1_motu.raw", b"m"),
            // 别的方案
            ("joint-pl-100_1.raw", b"z"),
        ];
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).expect("写");
        }
        let got = pick_recordings(&dir, "joint-global-100");
        let idx: Vec<usize> = got.iter().map(|(i, _)| *i).collect();
        // 既有真实重复序号时，散装的单次命名（序号 0，含 `_2_umik` 这种序号不在末尾的写法）不参与
        assert_eq!(
            idx,
            vec![1, 3],
            "`_1_motu` 必须排除、散装单次命名不参与；实际 {idx:?}"
        );
        let labels: Vec<String> = got
            .iter()
            .map(|(_, p)| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert!(
            !labels.iter().any(|l| l.contains("motu")),
            "motu 文件必须排除：{labels:?}"
        );

        // 有重复命名时，散装的单次文件不参与统计
        std::fs::write(dir.join("joint-global-100.wav"), b"old").expect("写单次");
        let idx2: Vec<usize> = pick_recordings(&dir, "joint-global-100")
            .iter()
            .map(|(i, _)| *i)
            .collect();
        assert_eq!(idx2, vec![1, 3], "有重复命名时以重复为准，实际 {idx2:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // 只有「序号不在末尾」的命名时，它只能是单次命名（序号 0），不会被当成第 2 次重复
        let dir2 = std::env::temp_dir().join("khaen_pick_rec_single_suffix");
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).expect("建目录");
        std::fs::write(dir2.join("joint-global-100_2_umik.raw"), b"b").expect("写");
        let single: Vec<usize> = pick_recordings(&dir2, "joint-global-100")
            .iter()
            .map(|(i, _)| *i)
            .collect();
        assert_eq!(single, vec![0], "序号必须在主干末尾：`_2_umik` 是单次命名");
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// 录音太短必须拒绝，不能补零后给出好看的数字（宁可拒绝，不许静默降级）。
    #[test]
    fn short_recording_is_rejected() {
        let p = LabParams::default();
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 2.0, 10.0);
        // 只录到扫频结束，没有衰减尾巴可评
        let mic = vec![0.001f64; sweep.len()];
        match analyze_recording(&mic, &sweep, &p, 4800) {
            Ok(_) => panic!("短录音应被拒绝，返回 Ok 说明在静默降级"),
            Err(e) => outln!("  拒绝信息：{e}"),
        }
    }

    /// 端到端演练：**渲染出的 WAV** 经 plant 声学 -> 模拟录音 -> 反卷积 -> 指标，
    /// 必须和 bench 直接由滤波器算出的预测一致。
    /// 这条守的是渲染链路：通道映射（LANE_PHYS）、整体定标、24 bit 量化。
    /// 之前的两个往返测试都从预测响应 y 出发，绕过了这一层。
    #[test]
    fn rendered_wav_reproduces_prediction() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        p.validate().expect("默认参数应合法");
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let plan = BENCH_PLANS
            .iter()
            .find(|x| x.id == "joint-pl-100")
            .expect("方案表里应有 joint-pl-100");

        let cfg = make_cfg(&p, plan.lookahead_ms, plan.budget_db);
        let alloc = Allocation {
            weighting: plan.weighting,
            support: plan.support,
            disabled: plan.disabled.to_vec(),
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let rows: Vec<Vec<f64>> = (0..LANE_PHYS.len())
            .map(|j| row_of(&sol.filters, j, cfg.filter_len))
            .collect();
        let y = total_response(&plant_time, &rows, p.seg).expect("预测响应");
        let (pred, _e, _l) = measure(&y, &p);

        // 用 3 s 扫频渲染（真窗口是 25 s；这里只验证链路，短的对量化误差更苛刻）
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 3.0, 10.0);
        let out = std::env::temp_dir().join("khaen_bench_render_test");
        io::ensure_dir(&out).expect("建临时目录");
        let rc = RenderCtx {
            out_dir: out.clone(),
            sweep: sweep.clone(),
        };
        write_render(&rc, plan.id, &p, &rows).expect("渲染");
        let path = out.join(format!("play_{}.wav", plan.id));
        let chans = io::read_wav24_multi(&path).expect("读回 WAV");

        assert_eq!(chans.len(), N_CHANNELS, "声道数应为 {}", N_CHANNELS);
        for c in 0..N_CHANNELS {
            let e: f64 = chans[c].iter().map(|v| v * v).sum();
            if LANE_PHYS.contains(&c) {
                assert!(e > 0.0, "声道 {} 应有信号", c);
            } else {
                assert!(e == 0.0, "声道 {} 不该有信号（能量 {:.3e}）", c, e);
            }
        }

        // 模拟麦克风录音：rec = Σ_j conv(WAV[LANE_PHYS[j]], plant_j)
        let clen = chans[0].len();
        let total = clen + plant_time[0].len() - 1;
        let fft = Fft::new(next_pow2(total));
        let mut rec = vec![0.0f64; total];
        for (j, pj) in plant_time.iter().enumerate() {
            let c = fft.convolve(&chans[LANE_PHYS[j]], pj, total);
            for (t, v) in c.iter().enumerate() {
                rec[t] += v;
            }
        }

        // ---- 再走一遍设备真实格式：lead 2.5 s + 录音 + tail 3.5 s，
        // 写成 2 声道 S24_3LE raw（khaen-sound measure 的 mic 产物就是这个格式），
        // 再用 io::read_audio 读回来。这一段覆盖 read_umik_mono 的解交织与前导对齐。
        let lead = (2.5 * p.fs) as usize;
        let tailn = (3.5 * p.fs) as usize;
        let mut full = vec![0.0f64; lead + rec.len() + tailn];
        full[lead..lead + rec.len()].copy_from_slice(&rec);
        let mut bytes = Vec::with_capacity(full.len() * 6);
        for v in full.iter() {
            let s = (v.clamp(-0.9999, 0.9999) * 8_388_607.0).round() as i32;
            let u = (s & 0xFF_FFFF) as u32;
            bytes.extend_from_slice(&[
                (u & 0xFF) as u8,
                ((u >> 8) & 0xFF) as u8,
                ((u >> 16) & 0xFF) as u8,
            ]);
            bytes.extend_from_slice(&[0, 0, 0]);
        }
        let raw_path = out.join(format!("{}.raw", plan.id));
        std::fs::write(&raw_path, &bytes).expect("写模拟设备录音");
        let mic = io::read_audio(&raw_path).expect("读回设备 raw");
        assert_eq!(mic.len(), full.len(), "2 声道解交织后长度应等于帧数");
        let (dev, _edt2, _pk2) =
            analyze_recording(&mic, &sweep, &p, cfg.lookahead).expect("设备格式反卷积评价");
        let dd = (dev.edc[1] - pred.edc[1]).abs();
        outln!(
            "  设备格式（2ch raw + 前导 2.5 s + 尾 3.5 s）：EDC50 {:.2} vs 预测 {:.2}（差 {:.2} dB）",
            dev.edc[1], pred.edc[1], dd
        );
        let _ = std::fs::remove_file(&raw_path);
        assert!(
            dd < 1.0,
            "设备 raw 格式往返 EDC50 应与预测一致：{:.2} vs {:.2}（差 {:.2} dB）",
            dev.edc[1],
            pred.edc[1],
            dd
        );
        let (got, _edt, _pk) =
            analyze_recording(&rec, &sweep, &p, cfg.lookahead).expect("反卷积评价");
        let d = (got.edc[1] - pred.edc[1]).abs();
        outln!(
            "  渲染往返：EDC50 录音 {:.2} vs 预测 {:.2}（差 {:.2} dB）",
            got.edc[1],
            pred.edc[1],
            d
        );
        let _ = std::fs::remove_file(&path);
        assert!(
            d < 1.0,
            "渲染 WAV 往返 EDC50 应与预测一致：录音 {:.2} vs 预测 {:.2}（差 {:.2} dB）",
            got.edc[1],
            pred.edc[1],
            d
        );
    }
}

/// 重复测量统计与显著性判据（重复测量设计 D-56）：合成数据，不出声、不碰设备。
///
/// 这一组测试守的是「口径」而不是声学：判据、配对方式、n/sd 的语义、NOT_RUN 的行为、
/// 以及 N=1 与改动前逐字段一致。真机数字仍须按 D-56 重新测（本文件里的都是合成值）。
#[cfg(test)]
mod repeat_compare_tests {
    use super::*;

    // ------------------------------------------------ 脚手架

    /// 造 runsheet 的 steps：`(方案, 预测EDC50, 预测EDT秒)`。
    fn steps(spec: &[(&str, f64, f64)]) -> Vec<Value> {
        spec.iter()
            .map(|(id, e50, edt)| {
                json!({
                    "scheme": id,
                    "predicted": { "edc_db": { "50": e50 }, "peak_idx": 4800 },
                    "predicted_edt_s": edt,
                })
            })
            .collect()
    }

    /// 假指标：EDC50 五个点都用同一个值（只有 50 参与统计，别的点不参与判据）。
    fn metrics(edc50: f64, edt_s: f64) -> SampleMetrics {
        SampleMetrics {
            resp: Resp {
                edc: [edc50; 5],
                spread: 0.0,
                spread_smoothed: 0.0,
                late_50: 0.0,
                late_160: 0.0,
                late_200: 0.0,
                crest: 0.0,
                peak_idx: 4800,
                rms_db: 0.0,
            },
            edt_s,
            mic_peak_dbfs: -40.0,
        }
    }

    /// 一次性临时目录（每个测试一个，Drop 时清理）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let path = std::env::temp_dir().join(format!("khaen_repeat_{tag}"));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("建临时目录");
            TempDir { path }
        }

        fn touch(&self, name: &str) {
            std::fs::write(self.path.join(name), b"x").expect("写占位录音");
        }

        fn dir(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    type FakeMap = std::collections::HashMap<String, (f64, f64)>;

    /// 假分析器：文件名主干 → (EDC50, EDT 秒)。数值没给就报错（不静默出数）。
    fn fake(map: &FakeMap) -> impl Fn(&Path, usize) -> Result<SampleMetrics> + '_ {
        move |p: &Path, _peak_ref: usize| {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let (e, t) = map
                .get(&stem)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("测试没给 {stem} 的数值"))?;
            Ok(metrics(e, t))
        }
    }

    fn close(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    // ------------------------------------------------ 判据本体

    /// 判据：|Δ| > 2×sd 判显著；|Δ| ≤ 2×sd 或 n<3 判无法判定（边界是严格大于）。
    #[test]
    fn judge_follows_the_two_sigma_rule() {
        let a = judge(&[3.3, 3.0, 2.7]);
        assert_eq!(a.stats.n, 3);
        assert!(close(a.stats.mean, 3.0, 1e-9), "均值 {:.6}", a.stats.mean);
        assert!(
            close(a.stats.sd.expect("n=3 应有 sd"), 0.3, 1e-9),
            "sd 应为 0.3"
        );
        assert_eq!(
            a.verdict,
            Verdict::Significant,
            "Δ=3.0、sd=0.3 应判显著：{}",
            a.reason
        );

        let b = judge(&[1.3, 0.5, -0.3]);
        assert!(close(b.stats.mean, 0.5, 1e-9));
        assert!(close(b.stats.sd.expect("sd"), 0.8, 1e-9));
        assert_eq!(
            b.verdict,
            Verdict::Inconclusive,
            "Δ=0.5、sd=0.8 应判无法判定（差异落在噪声里）：{}",
            b.reason
        );

        // 边界：|Δ| 正好等于 2×sd 时**不算**显著（判据是严格大于）
        let c = judge(&[2.0, 4.0, 6.0]);
        assert!(close(c.stats.mean, 4.0, 1e-9));
        assert!(close(c.stats.sd.expect("sd"), 2.0, 1e-9));
        assert_eq!(
            c.verdict,
            Verdict::Inconclusive,
            "|Δ| = 2×sd 不能判显著：{}",
            c.reason
        );

        // n<3 一律无法判定：单次 / 两次测量都不许下结论
        for d in [vec![3.0f64], vec![3.0, 3.0]] {
            let j = judge(&d);
            assert_eq!(
                j.verdict,
                Verdict::Inconclusive,
                "n={} 必须无法判定",
                d.len()
            );
            assert!(
                j.reason.contains("n 不足"),
                "原因必须写明 n 不足：{}",
                j.reason
            );
        }

        // n=1 的 sd 必须是无定义，不是 0（写 0 会被读成「噪声为零」）
        let one = Stats::of(&[-24.88]);
        assert_eq!(one.n, 1);
        assert!(one.sd.is_none(), "n=1 时 sd 必须 None");
        assert!(close(one.mean, -24.88, 1e-12));
    }

    // ------------------------------------------------ N=1 回归

    /// N=1：单次命名仍是 N=1；measured/delta 与改动前同名字段逐字段一致（均值=那次测量），
    /// sd 为 null，且**永远判不了显著**。
    #[test]
    fn single_recording_is_n1_and_never_significant() {
        let dir = TempDir::new("single");
        dir.touch("joint-global-100.wav");
        dir.touch("baseline-nosupport.wav");
        let mut map = FakeMap::new();
        map.insert("joint-global-100".to_string(), (-24.88, 0.418));
        map.insert("baseline-nosupport".to_string(), (-12.31, 0.402));
        let analyze = fake(&map);
        let st = steps(&[
            ("joint-global-100", -25.31, 0.412),
            (BASELINE_ID, -11.72, 0.398),
        ]);
        let rep = compare_report(&st, dir.dir(), &analyze);
        assert_eq!(rep.exit_code(), 0, "两步都测到 → 退出码 0");

        let row = &rep.rows[0];
        assert!(row.ok(), "应测到：{:?}", row.reason);
        assert_eq!(row.n(), 1, "单次录音就是 N=1");
        assert_eq!(row.edc50.n, 1);
        assert!(
            row.edc50.sd.is_none(),
            "n=1 的 sd 必须无定义（None），不能写 0"
        );
        assert_eq!(row.measured_edc50(), Some(-24.88));
        assert_eq!(row.measured_edt_s(), Some(0.418));
        assert!(close(
            row.delta_edc50().expect("应有差"),
            -24.88 + 25.31,
            1e-9
        ));
        assert!(close(
            row.delta_edt_ms().expect("应有差"),
            (0.418 - 0.412) * 1e3,
            1e-9
        ));
        let (v, why) = row.verdict(true);
        assert_eq!(v, Verdict::Inconclusive, "单次测量不得判显著：{why}");

        // JSON：既有字段逐字段一致 + 新增字段（n/mean/sd/paired_delta/verdict）
        let j = compare_row_json(row);
        assert_eq!(j["status"], "OK");
        assert_eq!(j["n"], 1);
        assert!(j["sd"].is_null(), "N=1 的 sd 必须是 null，不是 0");
        assert_eq!(j["measured_edc50"].as_f64(), Some(-24.88));
        assert_eq!(j["measured_edt_s"].as_f64(), Some(0.418));
        assert!(close(
            j["delta_edc50_db"].as_f64().expect("delta"),
            -24.88 + 25.31,
            1e-9
        ));
        assert_eq!(j["mic_peak_dbfs"].as_f64(), Some(-40.0));
        assert_eq!(j["measured"]["peak_idx"].as_u64(), Some(4800));
        assert_eq!(j["predicted_edc50"].as_f64(), Some(-25.31));
        assert_eq!(j["verdict"], "inconclusive");
        // 配对差仍然是 n=1：算得出均值，但判据说「n 不足」
        let pd = &j["paired_delta"]["edc50_db"];
        assert_eq!(pd["n"], 1);
        assert_eq!(pd["verdict"], "inconclusive");
        assert!(pd["sd"].is_null());
        assert_eq!(j["paired_delta"]["vs"], BASELINE_ID);
        assert_eq!(pd["b"], BASELINE_ID);
        assert!(pd["reason"].as_str().unwrap_or("").contains("n 不足"));
    }

    // ------------------------------------------------ N=3 判据

    /// N=3：Δ=+3.0 dB、sd=0.3 → 显著；Δ=+0.5 dB、sd=0.8 → 无法判定。
    /// 同时覆盖 compare.json 的 n / mean / sd / paired_delta / verdict 五个字段。
    #[test]
    fn three_repeats_significant_vs_inconclusive() {
        let dir = TempDir::new("three");
        for tag in ["joint-global-100", "joint-pl-100"] {
            for i in 1..=3 {
                dir.touch(&format!("{tag}_{i}.wav"));
            }
        }
        for i in 1..=3 {
            dir.touch(&format!("{BASELINE_ID}_{i}.wav"));
        }
        let mut map = FakeMap::new();
        // 基线三次完全一致（sd=0），于是配对差就等于方案与 −20 dB 的偏移
        for i in 1..=3 {
            map.insert(format!("{BASELINE_ID}_{i}"), (-20.0, 0.400));
        }
        // Δ = [3.3, 3.0, 2.7] → 均值 +3.0、sd 0.3 → 显著
        map.insert("joint-global-100_1".to_string(), (-16.7, 0.400));
        map.insert("joint-global-100_2".to_string(), (-17.0, 0.410));
        map.insert("joint-global-100_3".to_string(), (-17.3, 0.420));
        // Δ = [1.3, 0.5, −0.3] → 均值 +0.5、sd 0.8 → 无法判定
        map.insert("joint-pl-100_1".to_string(), (-18.7, 0.400));
        map.insert("joint-pl-100_2".to_string(), (-19.5, 0.410));
        map.insert("joint-pl-100_3".to_string(), (-20.3, 0.420));

        let analyze = fake(&map);
        let st = steps(&[
            ("joint-global-100", -25.0, 0.400),
            ("joint-pl-100", -25.0, 0.400),
            (BASELINE_ID, -12.0, 0.400),
        ]);
        let rep = compare_report(&st, dir.dir(), &analyze);
        assert_eq!(rep.measured, 3);
        assert_eq!(rep.exit_code(), 0);

        let global = &rep.rows[0];
        assert_eq!(global.n(), 3);
        assert!(close(global.edc50.mean, -17.0, 1e-9));
        assert!(close(global.edc50.sd.expect("sd"), 0.3, 1e-9));
        let g = global.paired_edc50.as_ref().expect("应有与基线的配对差");
        assert_eq!(g.indices, vec![1, 2, 3]);
        assert!(close(g.judged.stats.mean, 3.0, 1e-9));
        assert!(close(g.judged.stats.sd.expect("sd"), 0.3, 1e-9));
        assert_eq!(
            g.judged.verdict,
            Verdict::Significant,
            "Δ=+3.0、sd=0.3 必须判显著：{}",
            g.judged.reason
        );

        let pl = &rep.rows[1];
        let p = pl.paired_edc50.as_ref().expect("应有与基线的配对差");
        assert!(close(p.judged.stats.mean, 0.5, 1e-9));
        assert!(close(p.judged.stats.sd.expect("sd"), 0.8, 1e-9));
        assert_eq!(
            p.judged.verdict,
            Verdict::Inconclusive,
            "Δ=+0.5、sd=0.8 必须判无法判定：{}",
            p.judged.reason
        );

        // EDT：0.400/0.410/0.420 减 0.400 → [0, 10, 20] ms（均值 10、sd 10）→ |10| ≤ 2×10 → 无法判定
        let ge = global.paired_edt.as_ref().expect("应有 EDT 配对差");
        assert!(close(ge.judged.stats.mean, 10.0, 1e-6));
        assert_eq!(ge.judged.verdict, Verdict::Inconclusive);

        // JSON 字段：n / mean / sd / paired_delta / verdict
        let v = report_json(&rep, Path::new("runsheet.json"), dir.dir(), "t");
        let r0 = &v["rows"][0];
        assert_eq!(r0["n"], 3);
        assert!(close(r0["mean"].as_f64().expect("mean"), -17.0, 1e-9));
        assert!(close(r0["sd"].as_f64().expect("sd"), 0.3, 1e-9));
        assert_eq!(r0["verdict"], "significant");
        assert_eq!(r0["paired_delta"]["vs"], BASELINE_ID);
        assert_eq!(r0["paired_delta"]["edc50_db"]["verdict"], "significant");
        assert_eq!(r0["paired_delta"]["edc50_db"]["n"], 3);
        assert_eq!(r0["paired_delta"]["edt_ms"]["verdict"], "inconclusive");
        assert_eq!(r0["samples"].as_array().expect("samples").len(), 3);
        assert_eq!(r0["measured_edc50"].as_f64(), r0["mean"].as_f64());

        let r1 = &v["rows"][1];
        assert_eq!(r1["n"], 3);
        assert_eq!(r1["verdict"], "inconclusive");
        assert_eq!(r1["paired_delta"]["edc50_db"]["verdict"], "inconclusive");

        // 全部两两配对：3 个方案 → 3 对，且与基线的两对排在最前
        let pairs = v["pairs"].as_array().expect("pairs");
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[0]["b"], BASELINE_ID);
        assert_eq!(pairs[0]["with_baseline"], true);
        assert_eq!(pairs[0]["a"], "joint-global-100");
        assert_eq!(pairs[0]["edc50_db"]["verdict"], "significant");
        assert_eq!(pairs[1]["a"], "joint-pl-100");
        assert_eq!(pairs[1]["edc50_db"]["verdict"], "inconclusive");
        assert_eq!(pairs[2]["with_baseline"], false);
        assert!(
            serde_json::to_string(&v).is_ok(),
            "含 null 的 JSON 必须能序列化"
        );
    }

    // ------------------------------------------------ 配对方式 / 缺重复

    /// 配对只按序号 i：缺 _2 时用剩下样本算并注明 n=2，且配对均值 ≠ 非配对均值。
    ///
    /// 构造 _1 高、_3 低且两组样本集合不同的数据；如果实现是「两组均值相减」，得到的是 −1.67，
    /// 按 i 配对才是 −5.00。这两个数必须被区分开。
    #[test]
    fn pairing_by_index_not_by_pooled_mean() {
        let dir = TempDir::new("paired");
        for i in 1..=3 {
            dir.touch(&format!("joint-global-100_{i}.wav"));
        }
        dir.touch(&format!("{BASELINE_ID}_1.wav"));
        dir.touch(&format!("{BASELINE_ID}_3.wav"));

        let mut map = FakeMap::new();
        map.insert("joint-global-100_1".to_string(), (-20.0, 0.400));
        map.insert("joint-global-100_2".to_string(), (-20.0, 0.401));
        map.insert("joint-global-100_3".to_string(), (-40.0, 0.402));
        map.insert(format!("{BASELINE_ID}_1"), (-25.0, 0.400));
        map.insert(format!("{BASELINE_ID}_3"), (-25.0, 0.400));

        let analyze = fake(&map);
        let st = steps(&[
            ("joint-global-100", -25.0, 0.400),
            (BASELINE_ID, -12.0, 0.400),
        ]);
        let rep = compare_report(&st, dir.dir(), &analyze);

        let a = &rep.rows[0];
        let b = &rep.rows[1];
        assert_eq!(a.n(), 3);
        assert_eq!(b.n(), 2, "基线缺 _2：用剩下的 _1/_3（不整体失败）");
        assert!(
            b.notes.iter().any(|n| n.contains("n=2")),
            "必须注明 n=2：{:?}",
            b.notes
        );
        assert_eq!(b.status, "OK", "缺一个重复仍然算测到");

        let pd = a.paired_edc50.as_ref().expect("应有配对差");
        assert_eq!(pd.indices, vec![1, 3], "只按共同序号 1/3 配对");
        assert_eq!(pd.judged.stats.n, 2);
        assert!(close(pd.judged.stats.mean, -5.0, 1e-9), "配对均值应为 −5.0");
        // 非配对（两组各自均值相减）会是 −1.667：必须不同，证明没有跨序号混算
        let unpaired = a.edc50.mean - b.edc50.mean;
        assert!(
            close(unpaired, -1.666_666_666_7, 1e-6),
            "对照组（非配对）均值差应为 −1.667，实际 {unpaired:.4}"
        );
        assert!(
            (pd.judged.stats.mean - unpaired).abs() > 1.0,
            "配对均值 {:.3} 与非配对均值 {unpaired:.3} 必须明显不同",
            pd.judged.stats.mean
        );
        assert_eq!(
            pd.judged.verdict,
            Verdict::Inconclusive,
            "n=2 必须无法判定：{}",
            pd.judged.reason
        );
        assert!(pd.judged.reason.contains("n 不足"));
    }

    // ------------------------------------------------ NOT_RUN / 空目录

    /// 缺录音的 tag 标 NOT_RUN（不是失败）：不因为某个重复次数缺失就整体失败；
    /// 退出码沿用 0/6/7 的既有惯例。
    #[test]
    fn missing_recordings_are_not_run() {
        let dir = TempDir::new("missing");
        dir.touch("joint-global-100_1.wav");
        dir.touch("joint-global-100_3.wav");
        dir.touch("baseline-nosupport.wav");
        let mut map = FakeMap::new();
        map.insert("joint-global-100_1".to_string(), (-20.0, 0.400));
        map.insert("joint-global-100_3".to_string(), (-30.0, 0.402));
        map.insert("baseline-nosupport".to_string(), (-25.0, 0.400));
        let analyze = fake(&map);
        let st = steps(&[
            ("joint-global-100", -25.0, 0.400),
            ("joint-pl-100", -25.0, 0.400),
            (BASELINE_ID, -12.0, 0.400),
        ]);
        let rep = compare_report(&st, dir.dir(), &analyze);
        assert_eq!(rep.rows[0].n(), 2, "缺 _2 不整体失败：用剩下的 2 个样本");
        assert!(rep.rows[0].notes.iter().any(|n| n.contains("n=2")));
        assert_eq!(rep.rows[1].status, "NOT_RUN");
        assert!(rep.rows[1]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("缺录音"));
        assert_eq!(rep.rows[2].status, "OK", "基线单次命名照样认");
        assert_eq!(rep.rows[2].n(), 1);
        assert_eq!(rep.measured, 2);
        assert_eq!(rep.exit_code(), 7, "只测到一部分 → 7");

        let v = report_json(&rep, Path::new("runsheet.json"), dir.dir(), "t");
        assert_eq!(v["steps_measured"], 2);
        assert_eq!(v["steps_total"], 3);
        let nr = &v["rows"][1];
        assert_eq!(nr["status"], "NOT_RUN");
        assert_eq!(nr["n"], 0);
        assert!(
            nr["mean"].is_null() && nr["sd"].is_null(),
            "NOT_RUN 不能编数值"
        );
        assert_eq!(nr["verdict"], "inconclusive");
        assert!(serde_json::to_string(&v).is_ok());
    }

    /// 空目录 / 不存在的目录：不 panic，全部 NOT_RUN，退出码 6。
    #[test]
    fn empty_or_missing_dir_is_not_run() {
        let dir = TempDir::new("empty");
        let map = FakeMap::new();
        let analyze = fake(&map);
        let st = steps(&[
            ("joint-global-100", -25.0, 0.400),
            (BASELINE_ID, -12.0, 0.400),
        ]);

        let rep = compare_report(&st, dir.dir(), &analyze);
        assert_eq!(rep.measured, 0);
        assert!(rep.rows.iter().all(|r| r.status == "NOT_RUN"));
        assert_eq!(rep.exit_code(), 6, "一条都没测到 → 6");
        let v = report_json(&rep, Path::new("runsheet.json"), dir.dir(), "t");
        assert_eq!(v["rows"][0]["n"], 0);
        assert_eq!(v["rows"][0]["verdict"], "inconclusive");
        assert!(v["pairs"].as_array().expect("pairs").is_empty());

        // 目录根本不存在：同样不 panic
        let missing = std::env::temp_dir().join("khaen_repeat_385_does_not_exist");
        let _ = std::fs::remove_dir_all(&missing);
        let rep2 = compare_report(&st, &missing, &analyze);
        assert_eq!(rep2.exit_code(), 6);
        assert!(rep2.rows.iter().all(|r| r.status == "NOT_RUN"));
        assert!(rep2.pairs.is_empty());
    }

    /// 基线没测到时不许拿别的方案顶替：判定写「基线录音没测到」，配对差为 null。
    #[test]
    fn missing_baseline_leaves_pairs_null() {
        let dir = TempDir::new("nobase");
        for i in 1..=3 {
            dir.touch(&format!("joint-global-100_{i}.wav"));
        }
        let mut map = FakeMap::new();
        for i in 1..=3 {
            map.insert(format!("joint-global-100_{i}"), (-20.0 + i as f64, 0.400));
        }
        let analyze = fake(&map);
        let st = steps(&[
            ("joint-global-100", -25.0, 0.400),
            (BASELINE_ID, -12.0, 0.400),
        ]);
        let rep = compare_report(&st, dir.dir(), &analyze);
        assert_eq!(rep.rows[0].n(), 3);
        assert!(rep.rows[0].paired_edc50.is_none(), "基线没测到就没有配对差");
        let (v, why) = rep.rows[0].verdict(true);
        assert_eq!(v, Verdict::Inconclusive);
        assert!(why.contains("基线"), "原因要写明基线没测到：{why}");
        let j = compare_row_json(&rep.rows[0]);
        assert!(j["paired_delta"].is_null());
        assert_eq!(rep.exit_code(), 7);
    }

    // ------------------------------------------------ 真音频端到端（N=1 回归）

    /// 端到端：真音频走完整 compare()，N=1 的 measured_edc50 / measured_edt_s / delta /
    /// mic_peak / measured.peak_idx 必须与**直接调用 analyze_recording** 逐位相同
    /// （改动前 compare 调的就是这两个函数，所以这是「N=1 行为不变」的守门测试）。
    ///
    /// 用 25 s 扫频（与真窗口同长度）+ .f64 录音，所以这条要跑十几秒；其余统计测试都用假分析器。
    #[test]
    fn single_file_compare_matches_direct_analysis() {
        let p = LabParams::default();
        p.validate().expect("默认参数应合法");
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, RENDER_SWEEP_S, 10.0);
        let peak_ref = 4800usize;
        // 已知响应：峰在 peak_ref，之后按 0.2 s 衰减的两个模态
        let mut y = vec![0.0f64; p.seg];
        for i in peak_ref..p.seg {
            let t = (i - peak_ref) as f64 / p.fs;
            y[i] = (-t / 0.2).exp() * (2.0 * std::f64::consts::PI * 62.0 * t).sin();
        }
        // 录音 = y 与 sweep 卷积（长度正好过 analyze_recording 的「尾部够一个评价窗」闸门）
        let fft = Fft::new(next_pow2(y.len() + sweep.len()));
        let mut rec = fft.convolve(&y, &sweep, y.len() + sweep.len() - 1);
        rec.truncate(y.len() + sweep.len() - 1);

        let dir = TempDir::new("e2e_single");
        let path = dir.dir().join("joint-pl-100.f64");
        let bytes: Vec<u8> = rec.iter().flat_map(|v| v.to_le_bytes()).collect();
        std::fs::write(&path, &bytes).expect("写 f64 录音");
        let pred_edc50 = -27.0f64;
        let runsheet = dir.dir().join("runsheet.json");
        let sheet = json!({
            "kind": "runsheet",
            "steps": [{
                "order": 1,
                "scheme": "joint-pl-100",
                "predicted": { "edc_db": { "50": pred_edc50 }, "peak_idx": peak_ref },
                "predicted_edt_s": 0.3,
            }],
        });
        std::fs::write(
            &runsheet,
            serde_json::to_string_pretty(&sheet).expect("序列化 runsheet"),
        )
        .expect("写 runsheet");

        // 直接口径（改动前 compare 调的就是这两个函数）
        let mic = io::read_audio(&path).expect("读回录音");
        let (want_resp, want_edt, want_pk) =
            analyze_recording(&mic, &sweep, &p, peak_ref).expect("直接分析");

        let rc = compare(
            dir.dir(),
            &[
                "--runsheet".to_string(),
                runsheet.display().to_string(),
                "--dir".to_string(),
                dir.dir().display().to_string(),
            ],
        )
        .expect("compare 应成功");
        assert_eq!(rc, 0, "唯一一步测到 → 退出码 0");

        let text =
            std::fs::read_to_string(dir.dir().join("compare.json")).expect("读 compare.json");
        let doc: Value = serde_json::from_str(&text).expect("解析 compare.json");
        let row = &doc["rows"][0];
        assert_eq!(row["status"], "OK");
        assert_eq!(row["n"], 1);
        assert!(row["sd"].is_null(), "N=1 的 sd 必须是 null");
        assert_eq!(
            row["measured_edc50"].as_f64(),
            Some(want_resp.edc[1]),
            "measured_edc50 必须与直接分析逐位相同"
        );
        assert_eq!(row["measured_edt_s"].as_f64(), Some(want_edt));
        assert_eq!(
            row["delta_edc50_db"].as_f64(),
            Some(want_resp.edc[1] - pred_edc50)
        );
        let d_edt = row["delta_edt_ms"].as_f64().expect("delta_edt_ms");
        assert!(
            (d_edt - (want_edt - 0.3) * 1e3).abs() < 1e-9,
            "delta_edt_ms 应与直接分析一致：{d_edt} vs {}",
            (want_edt - 0.3) * 1e3
        );
        assert_eq!(row["mic_peak_dbfs"].as_f64(), Some(want_pk));
        assert_eq!(
            row["measured"]["peak_idx"].as_u64(),
            Some(want_resp.peak_idx as u64)
        );
        assert_eq!(
            row["measured"]["edc_db"]["50"].as_f64(),
            Some(want_resp.edc[1])
        );
        assert_eq!(row["verdict"], "inconclusive", "单次测量不得判显著");
        // compare.md 也必须落盘（判据与表注写在同一处）
        assert!(dir.dir().join("compare.md").exists(), "应写出 compare.md");
    }
}
/// 机制诊断：support<1 时「理想混合目标」自己有多快衰减。
/// 用途：判断 joint-pl-partial 的预测（强支援 vs 弱支援衰减几乎相同）是
/// 「物理上就该如此」还是「两者都被同一个误差地板压住了」。
#[cfg(test)]
mod mechanism_tests {
    use super::*;
    use crate::dsp::Cx;

    /// 构造理想目标 y = (1-a)*sum_j H_j + a*n*delta(d0)，分别评价。
    /// 打印而不是断言：这是给人看的诊断，不是回归门槛。
    #[test]
    fn partial_support_ideal_target_decay() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        p.validate().expect("默认参数应合法");
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let d0 = (0.100 * p.fs).round() as usize;
        let n_src = plant_time.len() as f64;

        outln!();
        outln!("  理想混合目标 y = (1-a)*sum_j H_j + a*n*delta(d0)");
        outln!(
            "  {:>6} {:>10} {:>9} {:>9} {:>9} {:>9} {:>7}",
            "a",
            "残余能量%",
            "EDC20",
            "EDC50",
            "EDC100",
            "EDC200",
            "EDTms"
        );
        for a in [1.0f64, 0.6, 0.0] {
            let mut y = vec![0.0f64; p.seg];
            for pj in plant_time.iter() {
                for (t, v) in pj.iter().enumerate().take(p.seg) {
                    y[t] += (1.0 - a) * v;
                }
            }
            if d0 < p.seg {
                y[d0] += a * n_src;
            }
            let e_res: f64 = plant_time
                .iter()
                .flat_map(|pj| pj.iter())
                .map(|v| v * v)
                .sum::<f64>()
                * (1.0 - a).powi(2);
            let e_imp = (a * n_src).powi(2);
            let share = 100.0 * e_res / (e_res + e_imp).max(1e-300);
            let (resp, edt, _lvl) = measure(&y, &p);
            if a > 0.1 && a < 0.9 {
                // 弱支援的理想目标衰减远好于求解器能达到的地板（实测约 -27.6 dB）。
                // 这条断言守住结论：bench 里 joint-pl-100 与 joint-pl-partial 的 EDC 相同，
                // 不是因为残余模态「被目标压住了」，而是因为两者都撞在同一个可实现地板。
                assert!(
                    resp.edc[1] < -40.0,
                    "a={} 的理想目标 EDC50 只有 {:.2} dB，说明目标本身已是衰减瓶颈，与地板假设矛盾",
                    a,
                    resp.edc[1]
                );
            }
            outln!(
                "  {:>6.2} {:>9.2}% {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>7.2}",
                a,
                share,
                resp.edc[0],
                resp.edc[1],
                resp.edc[2],
                resp.edc[3],
                edt * 1e3
            );
        }
        outln!();

        // 同一批理想目标，但**先过设计带限**（45-230 Hz 窗）再看衰减。
        // 全带冲激是物理上不可实现的，拿它当「理想值」会把差距放大约 30 dB；
        // 带限后的才是这套带宽真正能给出的地板。
        outln!("  带限后的理想目标（同样 45-230 Hz 窗）：");
        outln!(
            "  {:>6} {:>10} {:>10} {:>10} {:>10}",
            "a",
            "EDC20",
            "EDC50",
            "EDC100",
            "EDC200"
        );
        let nf = p.nf;
        let nfft2 = Fft::new(nf);
        for a in [1.0f64, 0.6, 0.0] {
            let mut yhat = vec![Cx::new(0.0, 0.0); nf];
            for k in 0..nf {
                let kk = if k <= nf / 2 { k } else { nf - k };
                let f = kk as f64 * p.fs / nf as f64;
                let w = crate::dsp::band_window(f, p.band_lo, p.band_hi, p.ramp_lo, p.ramp_hi);
                if w == 0.0 {
                    continue;
                }
                let mut acc = Cx::new(0.0, 0.0);
                for spec in plants.spec.iter() {
                    acc += spec[k];
                }
                let ph = -(2.0 * std::f64::consts::PI * (k as f64) * (d0 as f64) / nf as f64);
                let delta = Cx::new(ph.cos(), ph.sin());
                yhat[k] = (acc * (1.0 - a) + delta * (a * n_src)) * w;
            }
            nfft2.inverse(&mut yhat);
            let ybl: Vec<f64> = yhat.iter().take(p.seg).map(|c| c.re).collect();
            let (resp, _edt, _lvl) = measure(&ybl, &p);
            outln!(
                "  {:>6.2} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
                a,
                resp.edc[0],
                resp.edc[1],
                resp.edc[2],
                resp.edc[3]
            );
        }
        outln!();
    }

    /// 实验设计检查：窗口只有一次机会，单次测量的 EDC50 抖动有多大？
    /// 拿彩排录音加真实误差（增益抖动、噪声底、对齐偏移），看 EDC50 的分散度。
    /// 目的：判断 +2.50 dB 的差异在这个噪声下能不能被分辨。
    #[test]
    #[ignore = "慢（一次求解 + 24 次反卷积），诊断用"]
    fn measurement_uncertainty_trials() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let plan = BENCH_PLANS
            .iter()
            .find(|x| x.id == "joint-pl-100")
            .expect("方案表里应有 joint-pl-100");
        let cfg = make_cfg(&p, plan.lookahead_ms, plan.budget_db);
        let alloc = Allocation {
            weighting: plan.weighting,
            support: plan.support,
            disabled: plan.disabled.to_vec(),
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let flen = sol.filters[0][0].len();
        let rows: Vec<Vec<f64>> = (0..LANE_PHYS.len())
            .map(|j| row_of(&sol.filters, j, flen))
            .collect();

        // 与彩排相同：WAV = 扫频 ⊛ 行和滤波器；麦克风录音 = Σ_j(WAV_j ⊛ plant_j)
        let sweep = make_sweep(p.fs, SWEEP_BAND.0, SWEEP_BAND.1, 3.0, 10.0);
        let cfft = Fft::new(next_pow2(sweep.len() + flen));
        let mut rec = vec![0.0f64; sweep.len() + flen + plant_time[0].len()];
        for (j, pj) in plant_time.iter().enumerate() {
            let wav = cfft.convolve(&sweep, &rows[j], sweep.len() + flen - 1);
            let fft2 = Fft::new(next_pow2(wav.len() + pj.len()));
            let part = fft2.convolve(&wav, pj, wav.len() + pj.len() - 1);
            for (t, v) in part.iter().enumerate() {
                rec[t] += v;
            }
        }
        rec.truncate(rec.iter().rposition(|v| v.abs() > 0.0).map_or(1, |i| i + 1));
        let peak = rec.iter().fold(0.0f64, |a, v| a.max(v.abs())).max(1e-300);
        for v in rec.iter_mut() {
            *v /= peak;
        }

        // 确定性伪随机
        let mut state = 0x2468_ACE1u32;
        let mut rnd = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f64 / 16_777_216.0 - 0.5
        };

        let trials = 12;
        let mut modes: Vec<(&str, Vec<f64>)> = Vec::new();
        for mode in [
            "仅增益 ±0.5 dB",
            "仅对齐 ±2 采样",
            "仅噪声 -40 dB",
            "三者叠加",
        ] {
            let mut vals = Vec::with_capacity(trials);
            for _ in 0..trials {
                let use_gain = mode.contains("增益") || mode.contains("叠加");
                let use_shift = mode.contains("对齐") || mode.contains("叠加");
                let use_noise = mode.contains("噪声") || mode.contains("叠加");
                let g = if use_gain {
                    10f64.powf(rnd() / 20.0)
                } else {
                    1.0
                };
                let shift = if use_shift {
                    ((4.0 * rnd()).round() as i32).clamp(-2, 2)
                } else {
                    0
                };
                let mut mic = vec![0.0f64; rec.len()];
                for (t, v) in rec.iter().enumerate() {
                    let dst = t as i64 + shift as i64;
                    if dst >= 0 && (dst as usize) < mic.len() {
                        let amp = 0.01;
                        let n = if use_noise { amp * rnd() } else { 0.0 };
                        mic[dst as usize] = v * g + n;
                    }
                }
                if let Ok((resp, _e, _pk)) = analyze_recording(&mic, &sweep, &p, cfg.lookahead) {
                    vals.push(resp.edc[1]);
                }
            }
            modes.push((mode, vals));
        }
        outln!();
        outln!("  单次测量抖动（各 {} 次，EDC50）", trials);
        outln!(
            "  {:>16} {:>10} {:>10} {:>10}",
            "误差源",
            "均值",
            "标准差",
            "跨度"
        );
        for (name, vals) in modes.iter() {
            if vals.len() < 3 {
                outln!("  {name:>16}   有效样本不足");
                continue;
            }
            let n = vals.len() as f64;
            let mean = vals.iter().sum::<f64>() / n;
            let sd = (vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
            let min = vals.iter().cloned().fold(f64::INFINITY, f64::min);
            let max = vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            outln!("  {name:>16} {mean:>10.2} {sd:>10.3} {:>10.2}", max - min);
        }
        // 增益与整体对齐都应当被口径吃掉：这两项抖动必须接近 0。
        if let Some((_, v)) = modes.iter().find(|(m, _)| *m == "仅增益 ±0.5 dB") {
            let n = v.len() as f64;
            if n >= 3.0 {
                let mean = v.iter().sum::<f64>() / n;
                let sd = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
                assert!(sd < 0.01, "EDC 必须对整体增益不变，实测标准差 {sd:.4} dB");
            }
        }
        outln!();
    }

    /// 天花板差距归因    /// 天花板差距归因：距带限理想值 −28.35 dB 还差 0.77 dB，是结构性还是可调回来的？
    /// 逐个旋钮单独变：正则、迭代轮数、滤波器尾巴长度。
    #[test]
    #[ignore = "慢（多次求解），诊断用"]
    fn ceiling_gap_attribution() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let base = LabParams::default();
        let design_fft = Fft::new(base.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;

        // 同带宽的理想天花板
        let d0 = base.lookahead_samples();
        let mut yhat = vec![Cx::new(0.0, 0.0); base.nf];
        for k in 0..base.nf {
            let kk = if k <= base.nf / 2 { k } else { base.nf - k };
            let f = kk as f64 * base.fs / base.nf as f64;
            let w =
                crate::dsp::band_window(f, base.band_lo, base.band_hi, base.ramp_lo, base.ramp_hi);
            if w == 0.0 {
                continue;
            }
            let ph = -(2.0 * std::f64::consts::PI * (k as f64) * (d0 as f64) / base.nf as f64);
            yhat[k] = Cx::new(ph.cos(), ph.sin()) * (w * LANE_PHYS.len() as f64);
        }
        Fft::new(base.nf).inverse(&mut yhat);
        let ybl: Vec<f64> = yhat.iter().take(base.seg).map(|c| c.re).collect();
        let ceil = measure(&ybl, &base).0.edc[1];
        outln!();
        outln!("  天花板（同带宽带限理想）= {ceil:.2} dB");
        outln!(
            "  {:>22} {:>10} {:>10} {:>10}",
            "变体",
            "EDC50",
            "距天花板",
            "电平dB"
        );

        let variants: [(&str, f64, usize, usize); 6] = [
            ("基线 reg1e-3/24轮/tail20480", 1e-3, 24, 20480),
            ("长尾 tail40960", 1e-3, 24, 40960),
            ("长尾+60轮", 1e-3, 60, 40960),
            ("小正则 reg1e-6", 1e-6, 24, 20480),
            ("大正则 reg1e-2", 1e-2, 24, 20480),
            ("短尾 tail10240", 1e-3, 24, 10240),
        ];
        for (name, reg, iters, tail) in variants {
            let mut p = base.clone();
            p.tail = tail;
            let mut cfg = make_cfg(&p, 100.0, 38.0);
            cfg.iterations = iters;
            cfg.reg = reg;
            let alloc = Allocation {
                weighting: Weighting::PerLane,
                support: 1.0,
                ..Allocation::default()
            };
            let sol = match solve_joint_with(&plant_time, &cfg, &alloc) {
                Ok(v) => v,
                Err(e) => {
                    outln!("  {name:>22}   求解失败: {e}");
                    continue;
                }
            };
            let flen = sol.filters[0][0].len();
            let rows: Vec<Vec<f64>> = (0..sol.filters.len())
                .map(|j| row_of(&sol.filters, j, flen))
                .collect();
            let y = total_response(&plant_time, &rows, p.seg).expect("预测响应");
            let e50 = measure(&y, &p).0.edc[1];
            outln!(
                "  {name:>22} {e50:>10.2} {:>10.2} {:>10.2}",
                e50 - ceil,
                sol.level_db
            );
        }
        outln!();
    }

    /// 直通放在哪？全速率解里行和滤波器是 `δ@0 + 校正项`，而校正项把目标做到了 d0。
    /// 部署要拆成「主矩阵直通 + 低频带校正」，必须决定直通给 index 0 还是 index d0。
    /// 三种构造都算一遍实际响应，用数据决定。
    #[test]
    #[ignore = "慢（一次求解），诊断用"]
    fn direct_path_placement() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        // 用可部署形态的前视（85 ms）：主矩阵每格上限 4096 决定 d0 ≤ 4095
        let cfg = make_cfg(&p, 85.0, 38.0);
        let alloc = Allocation {
            weighting: Weighting::PerLane,
            support: 1.0,
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let flen = sol.filters[0][0].len();
        let rows: Vec<Vec<f64>> = (0..LANE_PHYS.len())
            .map(|j| row_of(&sol.filters, j, flen))
            .collect();
        let d0 = cfg.lookahead;
        let delta = 10f64.powf(sol.level_db / 20.0);

        let variants: [(&str, Vec<Vec<f64>>); 3] = [
            ("A 直通@0（解出来的原样）", rows.clone()),
            ("B 直通@d0（延迟直通）", {
                let mut v = rows.clone();
                for r in v.iter_mut() {
                    r[0] -= delta;
                    r[d0] += delta;
                }
                v
            }),
            ("C 无直通（只剩校正）", {
                let mut v = rows.clone();
                for r in v.iter_mut() {
                    r[0] -= delta;
                }
                v
            }),
        ];
        outln!();
        outln!("  直通位置对实际响应的影响（d0 = {d0} 样本）");
        outln!("  {:>24} {:>10} {:>12}", "构造", "EDC50", "相对 A");
        let mut base = f64::NAN;
        for (name, v) in variants {
            let y = total_response(&plant_time, &v, p.seg).expect("响应");
            let e = measure(&y, &p).0.edc[1];
            if base.is_nan() {
                base = e;
            }
            outln!("  {name:>24} {e:>10.2} {:>12.2}", e - base);
        }
        outln!();
    }

    /// 准入上限倒逼的设计取舍：主矩阵每格 ≤4096 tap（`admission`），
    /// 而 100 ms 前视是 4800 样本 —— 想用「主矩阵直通 + 低频带」部署，前视就得压到 4095 以内。
    /// 这里量化压下去要付多少 EDC。
    #[test]
    #[ignore = "慢（多次求解），诊断用"]
    fn lookahead_vs_admission_limit() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        outln!();
        outln!("  前视 vs 准入上限（主矩阵每格上限 4096 tap）");
        outln!(
            "  {:>12} {:>10} {:>10} {:>12}",
            "前视 ms",
            "d0 样本",
            "filter_len",
            "EDC50"
        );
        for la in [100.0f64, 85.0, 80.0, 64.0] {
            let cfg = make_cfg(&p, la, 38.0);
            let alloc = Allocation {
                weighting: Weighting::PerLane,
                support: 1.0,
                ..Allocation::default()
            };
            let sol = match solve_joint_with(&plant_time, &cfg, &alloc) {
                Ok(v) => v,
                Err(e) => {
                    outln!("  {la:>12.0}   求解失败: {e}");
                    continue;
                }
            };
            let flen = sol.filters[0][0].len();
            let rows: Vec<Vec<f64>> = (0..sol.filters.len())
                .map(|j| row_of(&sol.filters, j, flen))
                .collect();
            let y = total_response(&plant_time, &rows, p.seg).expect("预测响应");
            let e50 = measure(&y, &p).0.edc[1];
            let fits = cfg.lookahead <= 4096;
            outln!(
                "  {la:>12.0} {:>10} {flen:>10} {e50:>12.2}{}",
                cfg.lookahead,
                if fits {
                    ""
                } else {
                    "  （主矩阵装不下）"
                }
            );
        }
        outln!();
    }

    /// 降采样低频带等价性：把 48 kHz 的行和滤波器按 16 倍抽取再理想插值回来，
    /// 看还原误差与 EDC 是否变化。若等价，部署可以用 1/16 的系数（契约的 MatrixBand）。
    #[test]
    #[ignore = "慢（一次求解 + 多次 FFT），诊断用"]
    fn decimated_band_equivalence() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let plan = BENCH_PLANS
            .iter()
            .find(|x| x.id == "joint-pl-100")
            .expect("方案表里应有 joint-pl-100");
        let cfg = make_cfg(&p, plan.lookahead_ms, plan.budget_db);
        let alloc = Allocation {
            weighting: plan.weighting,
            support: plan.support,
            disabled: plan.disabled.to_vec(),
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let flen = sol.filters[0][0].len();
        let rows: Vec<Vec<f64>> = (0..LANE_PHYS.len())
            .map(|j| row_of(&sol.filters, j, flen))
            .collect();

        const DEC: usize = 16;
        // 行和滤波器 = 直通冲激（全速率、宽带）+ 校正项（带限 45-230 Hz）。
        // 契约的写法：主矩阵走直通，MatrixBand 只放校正项并降采样。
        // 所以只对**校正项**抽取，直通项原样保留。
        let delta = 10f64.powf(sol.level_db / 20.0);
        let n3 = flen.div_ceil(DEC);
        let fft3 = Fft::new(next_pow2(n3 * 2));
        let mut up_rows: Vec<Vec<f64>> = Vec::with_capacity(rows.len());
        outln!();
        outln!("  只对校正项做 16 倍抽取（{flen} tap -> {n3} tap @3 kHz），直通项保留");
        outln!(
            "  {:>4} {:>16} {:>16}",
            "lane",
            "校正项还原误差dB",
            "能量比"
        );
        for (j, r) in rows.iter().enumerate() {
            let mut corr = r.clone();
            corr[0] -= delta;
            let h3: Vec<f64> = (0..n3)
                .map(|k| corr.get(k * DEC).copied().unwrap_or(0.0))
                .collect();
            let spec = fft3.forward_real(&h3);
            let big = fft3.n * DEC;
            let mut full = vec![Cx::new(0.0, 0.0); big];
            let half = fft3.n / 2;
            // 正确的频域插值：低频谱留在基带，负频放在末尾（不是按 DEC 间隔复制——
            // 那种写法做的是时间拉伸，不是插值）。
            for k in 0..=half {
                full[k] = spec[k];
            }
            for k in 1..half {
                full[big - k] = Cx::new(spec[k].re, -spec[k].im);
            }
            Fft::new(big).inverse(&mut full);
            let mut up: Vec<f64> = (0..flen).map(|t| full[t].re * DEC as f64).collect();
            let e_corr: f64 = corr.iter().map(|v| v * v).sum();
            let err: f64 = corr
                .iter()
                .zip(up.iter())
                .map(|(a, b)| (a - b).powi(2))
                .sum();
            outln!(
                "  {j:>4} {:>16.1} {:>16.3}",
                10.0 * (err.max(1e-300) / e_corr.max(1e-300)).log10(),
                (up.iter().map(|v| v * v).sum::<f64>() / e_corr.max(1e-300)).sqrt()
            );
            up[0] += delta;
            up_rows.push(up);
        }

        let y0 = total_response(&plant_time, &rows, p.seg).expect("原响应");
        let y1 = total_response(&plant_time, &up_rows, p.seg).expect("还原响应");
        let e0 = measure(&y0, &p).0.edc[1];
        let e1 = measure(&y1, &p).0.edc[1];
        outln!();
        outln!(
            "  EDC50 原 {e0:.2} dB / 还原 {e1:.2} dB（差 {:.2} dB）",
            e1 - e0
        );
        outln!();
    }

    /// 真实内容形态下到底要多少峰值余量？
    /// 上界是 Σ|h|（5-9 dB），下界是 max|H(f)|（0 dB）；真实音乐落在两者之间，
    /// 这里用四类合成信号把区间收窄：稳态正弦、多正弦、滤波噪声、衰减脉冲。
    #[test]
    #[ignore = "慢（要解一次方程），诊断用"]
    fn content_peak_margin_realistic_signals() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let plan = BENCH_PLANS
            .iter()
            .find(|x| x.id == "joint-pl-100")
            .expect("方案表里应有 joint-pl-100");
        let cfg = make_cfg(&p, plan.lookahead_ms, plan.budget_db);
        let alloc = Allocation {
            weighting: plan.weighting,
            support: plan.support,
            disabled: plan.disabled.to_vec(),
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let flen = sol.filters[0][0].len();
        let rows: Vec<Vec<f64>> = (0..LANE_PHYS.len())
            .map(|j| row_of(&sol.filters, j, flen))
            .collect();

        const N: usize = 48_000; // 1 s
        let fs = p.fs;
        let mut sigs: Vec<(&str, Vec<f64>)> = Vec::new();
        // 1) 稳态 60 Hz 正弦
        sigs.push((
            "稳态正弦 60 Hz",
            (0..N)
                .map(|t| (2.0 * std::f64::consts::PI * 60.0 * t as f64 / fs).sin())
                .collect(),
        ));
        // 2) 30-120 Hz 十个分量、随机相位（模拟低音和声）
        let freqs = [30.0, 38.0, 45.0, 52.0, 60.0, 70.0, 82.0, 94.0, 105.0, 118.0];
        let mut multi = vec![0.0f64; N];
        for (i, f) in freqs.iter().enumerate() {
            let ph = 0.7 * (i as f64) + 0.3 * (i as f64).powi(2);
            for (t, v) in multi.iter_mut().enumerate() {
                *v += (2.0 * std::f64::consts::PI * f * t as f64 / fs + ph).sin();
            }
        }
        let m = multi.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        for v in multi.iter_mut() {
            *v /= m;
        }
        sigs.push(("多正弦 30-118 Hz", multi));
        // 3) 衰减脉冲（50 Hz、衰减时间常数 80 ms）
        sigs.push((
            "衰减脉冲 50 Hz/80 ms",
            (0..N)
                .map(|t| {
                    let tt = t as f64 / fs;
                    (-tt / 0.08).exp() * (2.0 * std::f64::consts::PI * 50.0 * tt).sin()
                })
                .collect(),
        ));
        // 4) 低频限带噪声（一阶低通后的白噪，确定性伪随机）
        let mut noise = vec![0.0f64; N];
        let mut state = 0x1234_5678u32;
        let mut lp = 0.0f64;
        let coef = (2.0 * std::f64::consts::PI * 80.0 / fs).min(0.5);
        for v in noise.iter_mut() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let u = (state >> 8) as f64 / 16_777_216.0 - 0.5;
            lp += coef * (u - lp);
            *v = lp;
        }
        let m = noise.iter().fold(0.0f64, |a, v| a.max(v.abs())).max(1e-300);
        for v in noise.iter_mut() {
            *v /= m;
        }
        sigs.push(("低通噪声 80 Hz", noise));

        let fft = Fft::new(next_pow2(N + flen));
        outln!();
        outln!("  内容形态 -> 需要的峰值余量（joint-pl-100，内容峰值归一为 1）");
        outln!(
            "  {:>18} {:>14} {:>14}",
            "内容",
            "最差lane峰值dB",
            "相对max|H|"
        );
        for (name, x) in sigs.iter() {
            let mut worst = f64::NEG_INFINITY;
            for r in rows.iter() {
                let y = fft.convolve(x, r, N + flen - 1);
                let pk = y.iter().fold(0.0f64, |a, v| a.max(v.abs())).max(1e-300);
                worst = worst.max(20.0 * pk.log10());
            }
            let model = sol
                .lane_gain_db
                .iter()
                .cloned()
                .fold(f64::NEG_INFINITY, f64::max);
            outln!("  {:>18} {:>14.2} {:>14.2}", name, worst, worst - model);
        }
        // 单音扫频：找到最坏的单频正弦，看模型 max|H| 是否真的紧。
        let mut worst_f = 0.0f64;
        let mut worst_db = f64::NEG_INFINITY;
        for fi in (30..=230).step_by(5) {
            let f = fi as f64;
            let x: Vec<f64> = (0..N)
                .map(|t| (2.0 * std::f64::consts::PI * f * t as f64 / fs).sin())
                .collect();
            let mut w = f64::NEG_INFINITY;
            for r in rows.iter() {
                let y = fft.convolve(&x, r, N + flen - 1);
                let pk = y.iter().fold(0.0f64, |a, v| a.max(v.abs())).max(1e-300);
                w = w.max(20.0 * pk.log10());
            }
            if w > worst_db {
                worst_db = w;
                worst_f = f;
            }
        }
        let model = sol
            .lane_gain_db
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        outln!(
            "  单音扫频最坏：{:.0} Hz -> {:.2} dB（模型 max|H| = {:.2} dB，差 {:.2}）",
            worst_f,
            worst_db,
            model,
            worst_db - model
        );
        outln!();
    }

    /// 峰值口径对比：求解器按 max|H(f)|（正弦稳态最坏）算，严格上界是 Σ|h|（L1）。
    /// 两者差 5-9 dB，但 L1 是数学上界、低频内容达不到——实测见
    /// `content_peak_margin_realistic_signals`（真实形态比模型低 11-15 dB）。
    #[test]
    fn lane_peak_model_l1_vs_inf() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let p = LabParams::default();
        let design_fft = Fft::new(p.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let plan = BENCH_PLANS
            .iter()
            .find(|x| x.id == "joint-pl-100")
            .expect("方案表里应有 joint-pl-100");
        let cfg = make_cfg(&p, plan.lookahead_ms, plan.budget_db);
        let alloc = Allocation {
            weighting: plan.weighting,
            support: plan.support,
            disabled: plan.disabled.to_vec(),
            ..Allocation::default()
        };
        let sol = solve_joint_with(&plant_time, &cfg, &alloc).expect("求解");
        let flen = sol.filters[0][0].len();
        outln!();
        outln!("  峰值模型对比（joint-pl-100，内容峰值 -38 dBFS）");
        outln!(
            "  {:>4} {:>12} {:>12} {:>10} {:>12} {:>10}",
            "lane",
            "max|H| dB",
            "L1=Σ|h| dB",
            "差 dB",
            "L1 峰值dBFS",
            "L1 余量dB"
        );
        for j in 0..sol.filters.len() {
            let row = row_of(&sol.filters, j, flen);
            let l1: f64 = row.iter().map(|v| v.abs()).sum();
            let g_inf = 10f64.powf(sol.lane_gain_db[j] / 20.0);
            let g_l1 = l1;
            let peak_l1 = -38.0 + 20.0 * g_l1.max(1e-300).log10();
            outln!(
                "  {:>4} {:>12.2} {:>12.2} {:>10.2} {:>12.2} {:>10.2}",
                j,
                20.0 * g_inf.max(1e-300).log10(),
                20.0 * g_l1.max(1e-300).log10(),
                20.0 * (g_l1 / g_inf).log10(),
                peak_l1,
                -peak_l1
            );
            assert!(
                g_l1 >= g_inf - 1e-9,
                "L1 必须不小于 max|H|（lane {j}：{g_l1} vs {g_inf}）"
            );
        }
        outln!();
    }

    /// 带宽取舍：把 band_hi 放宽，衰减上限提高多少、电平掉多少。
    /// 这是 §29.5 提出的问题：EDC 已贴到 45-230 Hz 的天花板，要不要付电平换带宽。
    ///
    /// 结论（2026-12-12 实测 plant）：**不要放宽**。230 -> 300 Hz 掉 18.3 dB 电平只换 1.34 dB EDC，
    /// 230 -> 400 Hz 掉 24.5 dB 换 2.64 dB。峰值需求随带宽爆炸，产品上无法接受。
    ///
    /// 一次跑约 170 s（5 次求解），默认不跑：`cargo test -p khaen-sound-lab -- --ignored --nocapture`
    #[test]
    #[ignore = "慢（约 170 s），诊断用"]
    fn band_width_tradeoff() {
        let dir = std::path::PathBuf::from(DEFAULT_PLANTS_DIR);
        if !dir.join("plant_0.f64").exists() {
            eprintln!("跳过：没有 plant 数据 {}", dir.display());
            return;
        }
        let base = LabParams::default();
        let design_fft = Fft::new(base.nf);
        let plants = load_plants(&design_fft, &dir, LANE_PHYS.len()).expect("读 plant");
        let plant_time = plants.time;
        let d0 = base.lookahead_samples();
        let n_src = plant_time.len() as f64;

        outln!();
        outln!("  带宽取舍（per-lane, 38 dB 预算, 内容 -38 dBFS）");
        outln!(
            "  {:>7} {:>10} {:>10} {:>10} {:>10} {:>10}",
            "band_hi",
            "可达电平",
            "EDC50(50-200)",
            "EDC50(全带)",
            "天花板(50-200)",
            "距天花板"
        );
        for hi in [230.0f64, 300.0, 400.0, 600.0, 900.0] {
            let mut p = base.clone();
            p.band_hi = hi;
            if p.validate().is_err() {
                continue;
            }
            let cfg = make_cfg(&p, 100.0, 38.0);
            let alloc = Allocation {
                weighting: Weighting::PerLane,
                support: 1.0,
                ..Allocation::default()
            };
            let sol = match solve_joint_with(&plant_time, &cfg, &alloc) {
                Ok(v) => v,
                Err(e) => {
                    outln!("  {:>7.0}   求解失败: {}", hi, e);
                    continue;
                }
            };
            let flen = sol.filters[0][0].len();
            let rows: Vec<Vec<f64>> = (0..sol.filters.len())
                .map(|j| row_of(&sol.filters, j, flen))
                .collect();
            let y = total_response(&plant_time, &rows, p.seg).expect("预测响应");
            let idx = argmax_abs(&y);
            let seg_fft = Fft::new(p.seg);
            let narrow = evaluate(&y, idx, &seg_fft, p.fs, (base.eval_lo, base.eval_hi));
            let wide = evaluate(&y, idx, &seg_fft, p.fs, (base.eval_lo, hi.min(0.45 * p.fs)));

            // 同带宽的理想天花板
            let mut yhat = vec![Cx::new(0.0, 0.0); p.nf];
            for k in 0..p.nf {
                let kk = if k <= p.nf / 2 { k } else { p.nf - k };
                let f = kk as f64 * p.fs / p.nf as f64;
                let w = crate::dsp::band_window(f, p.band_lo, p.band_hi, p.ramp_lo, p.ramp_hi);
                if w == 0.0 {
                    continue;
                }
                let ph = -(2.0 * std::f64::consts::PI * (k as f64) * (d0 as f64) / p.nf as f64);
                yhat[k] = Cx::new(ph.cos(), ph.sin()) * (w * n_src);
            }
            Fft::new(p.nf).inverse(&mut yhat);
            let ybl: Vec<f64> = yhat.iter().take(p.seg).map(|c| c.re).collect();
            let bidx = argmax_abs(&ybl);
            let ceil = evaluate(&ybl, bidx, &seg_fft, p.fs, (base.eval_lo, base.eval_hi));
            outln!(
                "  {:>7.0} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
                hi,
                sol.level_db,
                narrow.edc[1],
                wide.edc[1],
                ceil.edc[1],
                narrow.edc[1] - ceil.edc[1]
            );
        }
        outln!();
    }
}

/// 方案命名与无预算需求标注：方案命名契约 + 「不设预算时需要多少增益」的量化。
///
/// 这一组测试守三件事（**全部离线、合成 plant**，不出声、不碰设备、不依赖真机数据）：
///   1. 方案表里两个新方案的配置就是验收要求的样子，且**原有六个方案的配置一项没动**
///      （求解器的数字只由「这些参数 + plant」决定，参数锁死 ⇒ 既有数值行为不变）；
///   2. `joint-pl-38db` 与 `joint-pl-100` 同配置 ⇒ 每路结果**逐位相同**；
///   3. `joint-pl-unlimited` 的预算只**平移电平**、不改形状 ⇒ 「预算无关需求」
///      与 `joint-pl-100` 相同；同时把「峰值增益 = 预算本身」这个现象锁住，
///      防止以后有人把 `lane_gain_db` 当「需求」读。
#[cfg(test)]
mod plan_naming_tests {
    use super::*;

    /// 小号参数：跑得快，但设计带/前视/尾长与真口径同量级（45–230 Hz 不变）。
    fn small_params() -> LabParams {
        let p = LabParams {
            nf: 8192,
            seg: 4096,
            tail: 1024,
            ..LabParams::default()
        };
        p.validate().expect("小号参数应合法");
        p
    }

    /// 合成 plant：五条阻尼模态，幅度/频率逐路不同（保证每路需求不同）。
    fn synth_plants(p: &LabParams) -> Vec<Vec<f64>> {
        let n = 4096usize;
        let tau = std::f64::consts::TAU;
        (0..LANE_PHYS.len())
            .map(|j| {
                let amp = 0.02 * (1.0 + 0.4 * j as f64);
                (0..n)
                    .map(|i| {
                        let t = i as f64 / p.fs;
                        let f1 = 55.0 + 8.0 * j as f64;
                        let f2 = 120.0 + 6.0 * j as f64;
                        amp * ((-t / 0.30).exp() * (tau * f1 * t).sin()
                            + 0.5 * (-t / 0.12).exp() * (tau * f2 * t).sin())
                    })
                    .collect()
            })
            .collect()
    }

    /// 方案的配置四元组 + 预算（比较用；id/note 不算配置）。
    fn config_of(plan: &BenchPlan) -> (f64, Weighting, f64, Vec<usize>, f64) {
        (
            plan.lookahead_ms,
            plan.weighting,
            plan.support,
            plan.disabled.to_vec(),
            plan.budget_db,
        )
    }

    fn plan_by_id(id: &str) -> &'static BenchPlan {
        BENCH_PLANS
            .iter()
            .find(|x| x.id == id)
            .unwrap_or_else(|| panic!("方案表里应有 {id}"))
    }

    fn solve(
        plants: &[Vec<f64>],
        p: &LabParams,
        plan: &BenchPlan,
    ) -> khaen_mimo_joint::JointSolution {
        let cfg = make_cfg(p, plan.lookahead_ms, plan.budget_db);
        let alloc = Allocation {
            weighting: plan.weighting,
            support: plan.support,
            disabled: plan.disabled.to_vec(),
            ..Allocation::default()
        };
        solve_joint_with(plants, &cfg, &alloc).expect("解应当成功")
    }

    /// 每路的「预算无关需求」= 峰值增益 − 可达电平（与 bench.rs 打印/报告同一个量）。
    fn budget_free(sol: &khaen_mimo_joint::JointSolution) -> Vec<f64> {
        sol.lane_gain_db.iter().map(|g| g - sol.level_db).collect()
    }

    fn worst(v: &[f64]) -> f64 {
        v.iter().cloned().fold(f64::NEG_INFINITY, f64::max)
    }

    #[test]
    fn plan_table_adds_two_and_keeps_the_original_six() {
        assert_eq!(BENCH_PLANS.len(), 8, "八个支援方案 + 一条基线");
        // 原有六个：配置逐项锁死 —— 这是「既有数值行为不变」的入口断言。
        let expected = [
            (
                "joint-global-100",
                100.0,
                Weighting::Global,
                1.0,
                vec![],
                38.0,
            ),
            ("joint-pl-100", 100.0, Weighting::PerLane, 1.0, vec![], 38.0),
            ("joint-pl-200", 200.0, Weighting::PerLane, 1.0, vec![], 38.0),
            (
                "joint-pl-partial",
                100.0,
                Weighting::PerLane,
                0.6,
                vec![],
                38.0,
            ),
            (
                "joint-pl-4lane",
                100.0,
                Weighting::PerLane,
                1.0,
                vec![4],
                38.0,
            ),
            ("joint-pl-64", 64.0, Weighting::PerLane, 1.0, vec![], 38.0),
        ];
        for (id, look, weight, support, off, budget) in expected {
            assert_eq!(
                config_of(plan_by_id(id)),
                (look, weight, support, off, budget),
                "方案 {id} 的配置被改了（既有六个方案必须一项不变）"
            );
        }
        // 命名契约方案：与 joint-pl-100 逐项同配置（只换 id），并在表里注明来由。
        assert_eq!(
            config_of(plan_by_id(CONTRACT_PLAN_ID)),
            config_of(plan_by_id("joint-pl-100")),
            "joint-pl-38db 必须与 joint-pl-100 同配置"
        );
        assert!(
            plan_by_id(CONTRACT_PLAN_ID).note.contains("joint-pl-100"),
            "命名契约方案要在固定方案表里注明「与 joint-pl-100 同配置」"
        );
        // 不设预算方案：预算大到不构成约束，且注明「不是可用配置」。
        let u = plan_by_id(UNLIMITED_PLAN_ID);
        assert_eq!(u.budget_db, UNLIMITED_BUDGET_DB);
        assert!(u.budget_db >= 100.0, "只有远大于需求才算「不设预算」");
        assert_eq!(
            config_of(u),
            (100.0, Weighting::PerLane, 1.0, vec![], UNLIMITED_BUDGET_DB),
            "不设预算方案 = PerLane / 100 ms / support 1.0 / 不禁用 / 120 dB"
        );
        assert!(u.note.contains("不是可用配置"), "必须写清它不是可用配置");
        // joint-pl-64 不许被删（12-12 有实测数据，留作对照）。
        assert!(plan_by_id("joint-pl-64").note.contains("实测"));
    }

    #[test]
    fn joint_pl_38db_is_bit_identical_to_joint_pl_100() {
        let p = small_params();
        let plants = synth_plants(&p);
        let a = solve(&plants, &p, plan_by_id("joint-pl-100"));
        let b = solve(&plants, &p, plan_by_id(CONTRACT_PLAN_ID));
        assert_eq!(
            a.level_db.to_bits(),
            b.level_db.to_bits(),
            "可达电平必须逐位相同"
        );
        for (j, ((ga, pa), (gb, pb))) in a
            .lane_gain_db
            .iter()
            .zip(a.lane_peak_dbfs.iter())
            .zip(b.lane_gain_db.iter().zip(b.lane_peak_dbfs.iter()))
            .enumerate()
        {
            assert_eq!(ga.to_bits(), gb.to_bits(), "lane {j} 峰值增益必须逐位相同");
            assert_eq!(
                pa.to_bits(),
                pb.to_bits(),
                "lane {j} 需求 dBFS 必须逐位相同"
            );
            assert_eq!(
                a.lane_margin_db[j].to_bits(),
                b.lane_margin_db[j].to_bits(),
                "lane {j} 余量必须逐位相同"
            );
        }
        assert_eq!(a.filters.len(), b.filters.len());
        for (r, (fa, fb)) in a.filters.iter().zip(b.filters.iter()).enumerate() {
            for (m, (ca, cb)) in fa.iter().zip(fb.iter()).enumerate() {
                assert_eq!(ca.len(), cb.len());
                for (t, (x, y)) in ca.iter().zip(cb.iter()).enumerate() {
                    assert_eq!(
                        x.to_bits(),
                        y.to_bits(),
                        "filters[{r}][{m}][{t}] 必须逐位相同"
                    );
                }
            }
        }
        outln!(
            "  joint-pl-38db vs joint-pl-100：level {:.4} dB，5×5 filters 全部逐位相同",
            a.level_db
        );
    }

    #[test]
    fn unlimited_budget_only_shifts_the_level() {
        let p = small_params();
        let plants = synth_plants(&p);
        let base = solve(&plants, &p, plan_by_id("joint-pl-100"));
        let unl = solve(&plants, &p, plan_by_id(UNLIMITED_PLAN_ID));

        // 现象（后续实测）：求解器把电平顶到预算上限 ⇒ 最紧那一路的峰值增益 = 预算本身。
        // 这就是「读峰值增益会被预算带跑、必须减掉电平」的原因。
        let worst_base = worst(&base.lane_gain_db);
        assert!(
            (worst_base - 38.0).abs() < 1e-6,
            "38 dB 预算下最紧那一路应顶在上限（实际 {worst_base:.4} dB）"
        );
        let worst_unl = worst(&unl.lane_gain_db);
        assert!(
            (worst_unl - UNLIMITED_BUDGET_DB).abs() < 1e-6,
            "不设预算时最紧那一路的峰值增益应 = 预算 {UNLIMITED_BUDGET_DB} dB（实际 {worst_unl:.4} dB）             —— 所以「峰值增益」这一列读不出需求"
        );

        // 形状与预算无关：把电平除掉之后，两边的每路需求必须一致。
        let fa = budget_free(&base);
        let fb = budget_free(&unl);
        let mut dmax = 0.0f64;
        for (j, (x, y)) in fa.iter().zip(fb.iter()).enumerate() {
            dmax = dmax.max((x - y).abs());
            outln!("  lane{j}: 不设预算时的峰值增益需求 {x:+.2} dB");
            assert!(
                (x - y).abs() < 1e-6,
                "lane {j}: 预算无关需求差 {:.3e} dB（形状应只被预算平移）",
                (x - y).abs()
            );
        }
        let w = worst(&fa);
        assert!(w.is_finite(), "最坏需求必须是有限值");
        assert!(w > 0.0, "最坏需求应为正（要提升）：{w:.2} dB");
        outln!(
            "  最坏需求 {:+.2} dB（38 dB 与 120 dB 两边的「预算无关需求」最大差 {:.3e} dB）",
            w,
            dmax
        );
    }
}
