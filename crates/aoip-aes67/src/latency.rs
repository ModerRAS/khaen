//! 延迟控制器：把 jitter 的到达偏差窗口转换成**目标缓冲延迟**（纯逻辑，无 IO/线程/时钟）。
//!
//! 三条前置约束（必须与 jitter 模块文档一起读）：
//! - 本模块**只产出决策、不应用**；应用在 group 层（按 PTP 墙钟的生效时刻切换）。
//! - 本 crate 零依赖 ⇒ 物理上够不到 ASRC 的 target_fill，隔离由依赖方向保证。
//! - 延迟调整的**有效分辨率是 1 block**：小于一块可能完全不生效；一旦生效就是
//!   恰好一次 2.67 ms 的不连续（跳帧或 NotDue）。所以是「宽滞回、少调整」：
//!   **上调一次到位，下调小步慢走**。
//!
//! ## 升延迟的两条路径（**并列读，别以为矛盾**，p2p偏差口径与欠载抬升修订）
//! 同一个动作（把目标延迟调大）在两种触发条件下的代价**完全不同**，必须并列写清：
//! - **欠载窗口内抬 = 免费**：欠载时输出本来就在静音（缺口已经发生），此时把目标抬到
//!   观测需要值只是**延长这一次停顿**，不额外产生任何缺口、不额外产生不连续。
//! - **正常播放期抬 = 必然多出一次缺口**：读指针要往后挪，块分辨率下没有不连续的办法，
//!   一定停/跳一次（2.67 ms）。这不是实现缺陷，是「调整分辨率 = 1 块」的物理代价，改不了。
//!
//! 两条并列写的用途：只读前一条会得出「升延迟不要钱、随时可以升」的错误结论；
//! 正确结论是**正常播放期不升**，等下一次欠载窗口（或 reanchor）——只有那时才免费。
//! 降延迟方向相反：正常播放期可以走慢 slew（第 3 步），欠载期不动指针。
//!
//! ## 死区与稳态（到达包与死区修正 定稿）
//! `deadband_frames` 只加一次（在 `needed_frames` 里），比较不再重复加减：
//! - **稳态落点** = 迟到 + 死区（默认迟到 0 ⇒ 1 块 = 2.67 ms）；
//! - **上调门槛** = 目标 − 死区：缓冲区被吃掉一块就抬价，**赶在欠载之前**；
//! - **下调门槛** = 目标 > 迟到 + 死区：保留一块余量，不贴着极限跑。
//!
//! 修之前死区生效两次（落点 2×死区 = 5.33 ms、上调门槛 = 迟到 > 目标，即欠载之后
//! 才反应），见 `tests/adaptive_controller.rs` 的实测对照。
//!
//! ## 决策即事件（到达包与死区修正）
//! 上层按「一次调整 = 一次可听事件」计数，所以 `observe` **只在目标值真的变化时**
//! 返回 `Some`：预热结束若 `needed <= target`，只切状态、不产决策（曾经无条件发
//! 一条 `Startup` no-op，被算成一次调整，生产链还会多写一次 setpoint）。
//!
//! 目标函数：**给定抖动/丢包下，把欠载概率压到 < ε 的最小延迟**。
//! 它不是 BBR 的「最大吞吐 + 最小 RTT」——两者不等价，写混会朝错的方向收敛。
//!
//! ## 偏差口径：p2p，不再单独用 max（p2p偏差口径与欠载抬升修订，取代 到达包与死区修正 的「只用 max」）
//! 探针窗口里的偏差是**相对首包锚点**的绝对量：首包到达时刻整体平移，窗口里所有值
//! 同步平移。因此：
//! - **只用 max 不够**：锚点平移直接混进 `max`，`max` 随锚点漂，目标跟着漂；
//! - **p2p = max − min 才是平移不变量**：max 与 min 同步平移、差值不动，它才是
//!   「窗口内抖动跨度」，与锚点无关。这正是 到达包与死区修正 那条理由反过来说明的事。
//!
//! 取整必须**先在 ns 域相减、再统一按块取整**：`ceil_div(max_ns − min_ns, block_ns)`。
//! **禁止**分别取整再相加——两个舍入误差会叠起来，白多留一整块（+2.67 ms）。
//! 实测账（2026-12-12，max = 2.918 ms、min = −1.996 ms）：
//! - 先相减再取整（采用）：p2p = 4.914 ms ⇒ ceil(4.914 / 2.6667) = 2 块，+1 块死区
//!   = **3 块 = 384 帧**；
//! - 分别取整再相加：2 块 + 1 块（min 那侧）+ 1 块死区 = **4 块 = 512 帧** ❌（白多一块）；
//! - 旧口径（只用 max）：ceil(2.918 / 2.6667) = 2 块，+1 块 = **3 块 = 384 帧**
//!   ⇒ 与 p2p **今天完全一致**。所以这次改动**数值零风险**，改的是原理：
//!   消掉「锚点平移」对目标的影响（换块长 / 换锚点时不再跟着漂）。
//!
//! ### 变更记录（旧理由**不删**，只标注被谁取代）
//! 到达包与死区修正（2026-12-11）原文：
//! > 偏差口径见 jitter 模块：绝对偏差被首包到达时刻整体平移过，所以这里只用
//! > **窗口内最大偏差**作为「迟到多久」的上界，不用 min 去解释网络延迟。
//!
//! → 被 p2p偏差口径与欠载抬升修订（2026-12-12，设计 `HANDOFF/20261211-khaen-asrc-slew-design` §15.7.1）
//! 取代。旧理由的前半句仍然成立（偏差确实被整体平移），但由它推出的「只用 max」不成立：
//! 平移不变量是 **max − min**，不是 max。后半句也不受影响——本模块同样**不单独用 min**
//! 去解释网络延迟（min 只用来与 max 相减，不作为「链路更快」的证据）。

use crate::jitter::ProbeWindow;

/// 抬升/下调的余量（块）：1 块 = 2.67 ms。`deadband_frames` 配成 1 块就是它的帧数形式。
///
/// 名字对齐设计（§14.10 的 `MARGIN_BLOCKS`）；实际生效值仍由
/// `deadband_frames`（帧）按块向上取整得来，语义**不变**（到达包与死区修正）。
pub const MARGIN_BLOCKS: u64 = 1;

/// p95 近似的子窗口数：把一个探针窗口切成 20 段（jitter 侧每段只维护一个 max）。
pub const P95_SUBWINDOWS: usize = 20;

/// 子窗口样本充足判据：每子窗口 >= 100 包（约 2 s @1000 pps）。
pub const MIN_SUBWINDOW_SAMPLES: u64 = 100;

/// 稳定多久才允许把 `unsafe_floor` 衰减一档（10 min）。
///
/// 失败记忆只在**环境变化证据**下衰减，不按目标值定时衰减（§14.5/§14.6）。
pub const FLOOR_STABLE_NS: u64 = 600_000_000_000;

/// 抬升用的是哪一路统计量（抬升统计字段：**必须如实上报**，不许在路径上静默切换）。
///
/// 「不做半套」：要么有 p95，要么明确没有——没有时 `estimator` 必须说 `max`，
/// 用户才能解释「为什么这次目标跳了 8 块而不是 2 块」。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Estimator {
    /// 退化为窗口 `max`（样本不足 / 调用方没有 p95 通道）。
    #[default]
    Max,
    /// 20 个子窗口 max 的**次大值**（p95 近似，见 `p95_subwindow`）。
    P95Subwindow,
}

impl Estimator {
    /// 状态出口用的名字（`/api/status` 的 `estimator` 字段；机读，别翻译）。
    pub fn as_str(self) -> &'static str {
        match self {
            Estimator::P95Subwindow => "p95_subwindow",
            Estimator::Max => "max",
        }
    }
}

/// 控制器配置（**默认启用**，p2p偏差口径与欠载抬升修订；关闭时恒返回 None，行为与改造前逐位一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerConfig {
    /// 显式开关。默认 **true**（自适应）；`false` = 固定模式，行为与改造前**逐位一致**
    /// （回归护栏 回归护栏：该承诺仍然成立，只是不再是默认值）。
    pub enabled: bool,
    /// 启动预热时长（ns）：这段时间内只测量、不决策。
    pub startup_ns: u64,
    /// 目标下限（帧）。
    pub min_frames: u64,
    /// 目标上限（帧）。
    pub max_frames: u64,
    /// 死区（帧）。按块**向上取整**并至少 1 块（到达包与死区修正）：传 ptime 级的值（如 48 帧）
    /// 也等于 1 块，不会因为按块对齐被整除掉。
    ///
    /// 它不是"防抖"——它是**与分辨率匹配**的取值：小于一块的调整可能完全不生效。
    ///
    /// **只在 `needed_frames` 里加一次**（到达包与死区修正）：稳态落点 = 迟到 + 1 个死区，
    /// 上调门槛 = 目标 − 1 个死区（欠载之前一块），下调门槛 = 目标 > 迟到 + 1 个死区。
    pub deadband_frames: u64,
    /// 连续多少个平静窗口后才允许下调。
    pub calm_windows: u32,
    /// 两次调整之间的最小间隔（ns）。
    pub cooldown_ns: u64,
}

impl ControllerConfig {
    /// 生效的目标上下界。`min_frames > max_frames`（配置写错）时收敛成单点，
    /// 不让 `clamp` panic——这个类型在接收链路上，宁可退化也不许崩。
    ///
    /// **关闭时下限按 0 算**（p2p偏差口径与欠载抬升修订）：`enabled = false` 的承诺是「行为与改造前逐位
    /// 一致」，而本次把默认 `min_frames` 从 0 改成 128（块分辨率下限，2 ms 物理不可达）。
    /// 若把 128 也施加到固定模式上，`latency_ms = 1`（48 帧）这类既有配置会被静默抬价
    /// ——那就不是逐位一致了。所以固定模式沿用改造前的界 `[0, max_frames]`。
    pub fn bounds(&self) -> (u64, u64) {
        let low = if self.enabled { self.min_frames } else { 0 };
        if low <= self.max_frames {
            (low, self.max_frames)
        } else {
            (self.max_frames, self.max_frames)
        }
    }

    /// 观测需要的目标帧数（**纯函数**，目标阶梯验收 的属性断言直接调它）：
    ///
    /// ```text
    /// p2p_blocks = ceil_div(max_ns - min_ns, block_ns)          // 先在 ns 域相减
    /// deadband_blocks = max(ceil_div(deadband_frames, block_frames), 1)
    /// needed = clamp((p2p_blocks + deadband_blocks) * block_frames, min_frames, max_frames)
    /// ```
    ///
    /// 注意死区按**块**向上取整并至少 1 块（到达包与死区修正；`MARGIN_BLOCKS` = 1 块）：块下的死区
    /// 在按块对齐时会被整除掉（48 帧死区曾经与 0 完全等价），等于「配了但没生效」。
    pub fn needed_frames(&self, window: &ProbeWindow, block_frames: u64, block_ns: u64) -> u64 {
        if block_frames == 0 || block_ns == 0 {
            let (low, high) = self.bounds();
            return low.min(high);
        }
        let blocks = p2p_blocks(window, block_ns);
        let deadband_blocks = self.deadband_frames.div_ceil(block_frames).max(1);
        let raw = blocks
            .saturating_add(deadband_blocks)
            .saturating_mul(block_frames);
        let (low, high) = self.bounds();
        raw.clamp(low, high)
    }
}

impl Default for ControllerConfig {
    /// p2p偏差口径与欠载抬升修订 的默认值（设计 §15.7.4/§15.7.5；**相对 前一默认值基线 只改三项**）：
    /// - `enabled: true`——出厂即自适应；`mode: fixed` / `enabled = false` 可逐位回退；
    /// - `min_frames: 128`（1 块 = 2.67 ms）——2 ms（96 帧）落在块网格外，物理不可达；
    /// - `max_frames` / `deadband_frames` / `calm_windows` / `cooldown_ns` **不变**。
    fn default() -> Self {
        Self {
            enabled: true,
            startup_ns: 2_000_000_000,
            min_frames: 128,      // 1 块 = 2.67 ms（块分辨率下限，2 ms 不可达）
            max_frames: 1_536,    // 32 ms @48k，12 块整（网格可达）
            deadband_frames: 128, // = MARGIN_BLOCKS(1) × 块 = 「+1 块」余量
            calm_windows: 3,
            cooldown_ns: 1_000_000_000,
        }
    }
}

/// 这次决策为什么发生（机读；界面显示人话由上层映射）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// 预热结束，按观测直接定初值。**只有目标真的变了才会发这一条**。
    Startup,
    /// 抬升：欠载窗口内**一次到位**（`on_underrun_window`，p2p偏差口径与欠载抬升修订），或兼容路径
    /// 的「迟到超出死区 ⇒ 一次跳到 needed」（`observe`，到达包与死区修正，第 3 步删除）。
    Raise,
    /// 下调：证据触发的一次 1 块（第 3 步加慢 slew；本步只判定）。
    Lower,
}

/// 一次决策。**不应用**，只描述"应该变成多少、为什么"。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Adjustment {
    /// 新目标（帧，块对齐）。
    pub target_frames: u64,
    pub reason: Reason,
    /// 决策发生的时刻（ns，调用方给）。
    pub at_ns: u64,
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    /// 预热：只测量。
    Starting { until_ns: u64 },
    /// 稳态：正常决策。
    Steady { next_change_ns: u64, calm: u32 },
}

/// 延迟控制器（单流一个实例；不共享、不加锁）。
#[derive(Debug)]
pub struct Controller {
    config: ControllerConfig,
    phase: Phase,
    target_frames: u64,
    /// 最近一次**欠载窗口抬升**用的统计量（抬升统计字段：必须如实上报，不许静默切换）。
    estimator: Estimator,
    /// 曾有抬升被 `max_frames` 硬顶截住（到顶后不再增长，状态要能看出 `capped`）。
    capped: bool,
    /// 已证实**不安全**的最高档位（帧）：drain/回退到这个档位时欠载过（失败记忆 §14.5）。
    ///
    /// 只在「环境变化证据」下衰减（10 min 稳定 / p2p 下降 / reanchor），不按时间衰减目标。
    unsafe_floor: Option<u64>,
}

impl Controller {
    /// 新建。target_frames 是**当前实际目标**（固定模式下就是 4 ms 对应的帧数）。
    ///
    /// 构造期就把目标夹进 `[min_frames, max_frames]`（到达包与死区修正）：调用方给的值可能是
    /// 旧配置、或上游 clamp 之前的残留。之前只在 `needed` 里夹、从不回头修
    /// `target_frames`，于是 `new(cfg, 4096)` + `max_frames = 1536` 会带着越界
    /// 目标长期运行，只能靠「每次 1 块」慢慢爬回来。
    ///
    /// 注意上下界是**控制器自己的** `[min_frames, max_frames]`（关闭时下限按 0，见
    /// [`ControllerConfig::bounds`]）；jitter 环的物理边界 `[block, capacity − 4·block]`
    /// 归应用方（两者对账需要「回读生效值」通道）。
    pub fn new(config: ControllerConfig, target_frames: u64) -> Self {
        let phase = if config.enabled {
            Phase::Starting {
                until_ns: config.startup_ns,
            }
        } else {
            Phase::Steady {
                next_change_ns: 0,
                calm: 0,
            }
        };
        let (low, high) = config.bounds();
        Self {
            config,
            phase,
            target_frames: target_frames.clamp(low, high),
            // 还没抬升过 ⇒ 只有窗口 max 一路可用，如实报 max（不做半套）。
            estimator: Estimator::Max,
            capped: false,
            unsafe_floor: None,
        }
    }

    /// 当前目标（帧）。未启用时恒等于构造时给的值（已按 `[min, max]` 夹过）。
    pub fn target_frames(&self) -> u64 {
        self.target_frames
    }

    /// 是否仍在预热。
    pub fn is_starting(&self) -> bool {
        matches!(self.phase, Phase::Starting { .. })
    }

    /// 最近一次欠载窗口抬升用的统计量（抬升统计字段 状态字段；从未抬升 = `max`）。
    ///
    /// 「不做半套」（设计 §15.7.2 R1 裁决）：要么真有 p95，要么如实说 max；
    /// 不许在某些路径上偷偷用 max 却报 p95。
    pub fn estimator(&self) -> Estimator {
        self.estimator
    }

    /// 是否曾有抬升被 `max_frames`（32 ms）硬顶截住。到顶后不再增长，需要告警。
    pub fn capped(&self) -> bool {
        self.capped
    }

    /// 已证实不安全的最高档位（帧）；`None` = 还没探测失败过。
    pub fn unsafe_floor(&self) -> Option<u64> {
        self.unsafe_floor
    }

    /// 记一次「探测到这一档（或更低）时欠载了」：失败记忆 §14.5。
    ///
    /// 由应用方（jitter / ASRC 侧在真欠载后回读生效值）调用；控制器只记**最高**的那个
    /// 已证不安全档位，不做丢包/迟到归因（§13.9b：不归因，缓冲不够就加）。
    pub fn record_unsafe_level(&mut self, frames: u64) {
        self.unsafe_floor = Some(match self.unsafe_floor {
            Some(floor) => floor.max(frames),
            None => frames,
        });
    }

    /// 吃一个偏差窗口，必要时产出一条决策（**兼容路径**，p2p偏差口径与欠载抬升修订 时仍是 host 生产环的入口）。
    ///
    /// - window：非 RT 线程取走的窗口统计；为空返回 None（无样本不决策）。
    /// - now_ns：调用时刻（PTP 墙钟）。
    /// - block_frames / block_ns：一个 block 的帧数与时长，用来把延迟量化到块。
    ///
    /// # 它不再是「抬升」的唯一入口（p2p偏差口径与欠载抬升修订）
    /// 本步把抬升语义改成「**欠载窗口触发**的一次到位」（[`Controller::on_underrun_window`]），
    /// 因为只有欠载窗口里抬延迟是**免费**的；正常播放期抬必然多一次缺口。
    /// 但欠载事件来自 jitter 环，而第 1 步**不碰 jitter**，所以这条路径暂时保留 到达包与死区修正
    /// 的「迟到 > 目标就抬到 needed」触发（数字与改造前完全一致，供 host 的
    /// `adaptive: true` 生产环继续工作）。**第 3 步**由 jitter 侧欠载事件改接
    /// `on_underrun_window` 后，这里的上调分支整段删除。
    ///
    /// 下调分支已经接上证据触发的判定 [`drain_decision`]（本步只判定，慢 slew 在第 3 步）：
    /// 兼容路径没有单独的 p2p 基线通道，用「窗口有 >= 1 块余量」当 `p2p_dropped` 证据，
    /// 与旧门槛 `needed < target` 在块网格上等价 ⇒ 旧的 calm/cooldown 行为逐位不变。
    pub fn observe(
        &mut self,
        window: Option<ProbeWindow>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> Option<Adjustment> {
        if !self.config.enabled {
            return None;
        }
        let window = window?;
        if block_frames == 0 || block_ns == 0 {
            return None;
        }
        let needed = self.needed_frames(window, block_frames, block_ns);

        match self.phase {
            Phase::Starting { until_ns } => {
                if now_ns < until_ns {
                    // 预热：偏差虚高（锚点就是首包，偏差恒 0，启动瞬间抖动最大），
                    // 现在决策等于开局把缓冲抬上去、之后降不回来。
                    return None;
                }
                // 预热结束**只上调、绝不下调**：下调永远是危险方向（可能跳帧/欠载），
                // 而且要经过平静窗口与冷却才允许发生。
                let new_target = self.target_frames.max(needed);
                self.phase = Phase::Steady {
                    next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
                    calm: 0,
                };
                if new_target == self.target_frames {
                    // **数值没变 = 没有事件**（到达包与死区修正）：上层按「一次调整 = 一次可听
                    // 事件」计数，发一条 no-op 会把 0 变化算成一次调整；生产链还会
                    // 拿它写一次 setpoint。预热状态照样结束（上面已经切到 Steady）。
                    return None;
                }
                self.target_frames = new_target;
                Some(Adjustment {
                    target_frames: new_target,
                    reason: Reason::Startup,
                    at_ns: now_ns,
                })
            }
            Phase::Steady {
                next_change_ns,
                calm,
            } => {
                let mut calm = calm;

                // 死区**只在 `needed_frames` 里加一次**（到达包与死区修正 修正）。
                //
                // 曾经这里再各加减一次死区（`needed > target + deadband`、
                // `needed + deadband < target`），等于死区生效两次：稳态落点是
                // 2×deadband（默认 2 块 = 5.33 ms），而且上调门槛化简成「迟到 > 目标」
                // ——欠载已经发生之后才抬价。现在两个比较都是与 `needed` 直接比：
                // - 上调门槛 = 目标 − 死区（缓冲区被吃掉一块时就抬，赶在欠载之前）；
                // - 下调门槛 = 目标 > 迟到 + 死区（保留一块余量，不贴着极限跑）。

                // 上调：一次到位。每次调整都是一次可听事件，分多步只会堆事件。
                if needed > self.target_frames {
                    self.target_frames = needed;
                    self.phase = Phase::Steady {
                        next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
                        calm: 0,
                    };
                    return Some(Adjustment {
                        target_frames: needed,
                        reason: Reason::Raise,
                        at_ns: now_ns,
                    });
                }

                // 下调：**证据触发**的 1 块（本步只加判定与钩子；慢 slew 在第 3 步）。
                //
                // 兼容路径的 evidence 映射：窗口有 >= 1 块余量（`needed < target`）就当
                // `p2p_dropped = true`——这与旧门槛在块网格上**完全等价**（两者都是块整数倍，
                // `needed < target` <=> `needed <= target − 1 块`），再叠加旧的
                // `calm_windows` + `cooldown` 作限速，旧行为逐位不变。
                // 真正的证据通道（p2p 基线下降 / 10 min 稳定 / reanchor）走
                // [`Controller::consider_drain`]，由第 3 步接上。
                if needed < self.target_frames {
                    calm = calm.saturating_add(1);
                } else {
                    calm = 0;
                }
                let evidence = DrainEvidence {
                    stable_for_ns: 0,
                    p2p_dropped: needed < self.target_frames,
                    reanchor: false,
                };
                let interval_ok = calm >= self.config.calm_windows && now_ns >= next_change_ns;
                if let DrainDecision::Probe(lowered) = drain_decision(
                    self.target_frames,
                    needed,
                    self.unsafe_floor,
                    evidence,
                    block_frames,
                    interval_ok,
                ) {
                    self.target_frames = lowered;
                    self.phase = Phase::Steady {
                        next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
                        calm: 0,
                    };
                    return Some(Adjustment {
                        target_frames: lowered,
                        reason: Reason::Lower,
                        at_ns: now_ns,
                    });
                }

                self.phase = Phase::Steady {
                    next_change_ns,
                    calm,
                };
                None
            }
        }
    }

    /// 观测需要的目标（p2p + 死区，块对齐，夹到 [min, max]）——见
    /// [`ControllerConfig::needed_frames`]（规则只有一份，这里只是转调）。
    fn needed_frames(&self, window: ProbeWindow, block_frames: u64, block_ns: u64) -> u64 {
        self.config.needed_frames(&window, block_frames, block_ns)
    }

    /// **欠载窗口**里抬目标（p2p偏差口径与欠载抬升修订 的主入口；第 2/3 步由 jitter 侧接入）。
    ///
    /// 语义（设计 §13.2 / §15.7.3）：欠载时输出本来就在静音，此时抬目标**不额外产生缺口**，
    /// 只是把这次停顿延长到新目标所需。公式：
    ///
    /// ```text
    /// target = clamp(max(target + 1 块, p95 + 1 块), min_frames, max_frames)
    /// ```
    ///
    /// - 每次欠载**必涨至少 1 块**（哪怕 p95 比当前目标还小）：这是「缓冲不够就扩」的
    ///   最小动作（§13.9b，不归因、不做丢包判定）。
    /// - `p95_ns = None` ⇒ 退化为窗口 [`ProbeWindow::max_ns`]，`estimator` 报
    ///   [`Estimator::Max`]（样本不足就不装 p95，抬升统计字段）。
    /// - 被 `max_frames` 截住时置 [`Controller::capped`]（32 ms 硬顶，不再增长）。
    ///
    /// 返回 `None` = 目标没变（已在硬顶 / 配置关闭 / 块参数非法）——**数值没变不是事件**（到达包与死区修正）。
    pub fn on_underrun_window(
        &mut self,
        window: ProbeWindow,
        p95_ns: Option<i64>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> Option<Adjustment> {
        if !self.config.enabled || block_frames == 0 || block_ns == 0 {
            return None;
        }
        let (new_target, estimator, capped) = raise_target(
            self.target_frames,
            &window,
            p95_ns,
            block_frames,
            block_ns,
            &self.config,
        );
        // 估计量如实上报：本次用哪一路就报哪一路，不静默切换（抬升统计字段）。
        self.estimator = estimator;
        self.capped |= capped;
        // 欠载窗口也是一次「时间线刚断过」的时刻：冷却从这里重新计时。
        // 预热期同样要处理——**真缺口就是真证据**，预热只压制「偏差虚高」造成的抬价，
        // 不该让已经发生的欠载继续发生；这一下同时也结束预热（预热只测量，不空转）。
        self.phase = Phase::Steady {
            next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
            calm: 0,
        };
        if new_target == self.target_frames {
            return None;
        }
        self.target_frames = new_target;
        Some(Adjustment {
            target_frames: new_target,
            reason: Reason::Raise,
            at_ns: now_ns,
        })
    }

    /// 稳态窗口 + 证据 ⇒ 决定**是否**下探一档（本步只判定；慢 slew 是第 3 步）。
    ///
    /// 三条证据输入（设计 §14.6，替代定时盲探）：
    /// - `p2p_dropped`：本次 p2p 比上次收敛时低 >= 1 块（环境确实变好）；
    /// - `stable_for_ns >= FLOOR_STABLE_NS`（10 min 无欠载）且 `unsafe_floor` 高于
    ///   `needed`：允许把失败记忆衰减一档再试；
    /// - `reanchor`：时间线重建（SSRC 变化 / 流重启 / 时钟跳变 / 配置变更）⇒
    ///   `unsafe_floor` 与平静计数全部清零，**这一拍不降**（旧统计无意义）。
    ///
    /// 返回 [`DrainDecision`]：`Probe(frames)` 已把 `target_frames` 记为候选值
    /// （应用方负责用 slew 把指针慢慢挪过去）；`SkipUnsafe` = 该档位已证不安全，
    /// **跳过且不算一次探测**（失败记忆，T20）。
    pub fn consider_drain(
        &mut self,
        window: ProbeWindow,
        evidence: DrainEvidence,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> DrainDecision {
        if !self.config.enabled || block_frames == 0 || block_ns == 0 {
            return DrainDecision::NoEvidence;
        }
        let needed = self.needed_frames(window, block_frames, block_ns);
        let (next_change_ns, calm) = match self.phase {
            // 预热只测量、不决策（下调更是危险方向）。预热**到点后**由第一次稳态观测
            // 结束（不产决策：目标是配置值，抬价只走欠载窗口）。
            Phase::Starting { until_ns } if now_ns >= until_ns => {
                let next_change_ns = now_ns.saturating_add(self.config.cooldown_ns);
                self.phase = Phase::Steady {
                    next_change_ns,
                    calm: 0,
                };
                (next_change_ns, 0)
            }
            Phase::Starting { .. } => return DrainDecision::NoEvidence,
            Phase::Steady {
                next_change_ns,
                calm,
            } => (next_change_ns, calm),
        };

        if evidence.reanchor {
            // 新时间线：p2p 基线、失败记忆、平静计数全部失效（§14.9）。
            self.unsafe_floor = None;
            self.phase = Phase::Steady {
                next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
                calm: 0,
            };
            return DrainDecision::NoEvidence;
        }

        // 10 min 稳定 ⇒ 失败记忆衰减一档（只在环境变化证据下衰减，不按时间衰减目标）。
        if let Some(floor) = self.unsafe_floor {
            if floor > needed && evidence.stable_for_ns >= FLOOR_STABLE_NS {
                self.unsafe_floor = Some(floor.saturating_sub(block_frames).max(needed));
            }
        }

        let has_evidence = evidence.p2p_dropped
            || (evidence.stable_for_ns >= FLOOR_STABLE_NS && self.unsafe_floor.is_some());
        let calm = if has_evidence {
            calm.saturating_add(1)
        } else {
            0
        };
        let interval_ok = calm >= self.config.calm_windows && now_ns >= next_change_ns;
        let decision = drain_decision(
            self.target_frames,
            needed,
            self.unsafe_floor,
            evidence,
            block_frames,
            interval_ok,
        );
        match decision {
            DrainDecision::Probe(frames) => {
                self.target_frames = frames;
                self.phase = Phase::Steady {
                    next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
                    calm: 0,
                };
                DrainDecision::Probe(frames)
            }
            other => {
                self.phase = Phase::Steady {
                    next_change_ns,
                    calm,
                };
                other
            }
        }
    }
}

fn ceil_div(value: u64, divisor: u64) -> u64 {
    value / divisor + u64::from(!value.is_multiple_of(divisor))
}

/// 窗口的峰峰值（ns）：**先在 ns 域相减**，再交给取整。
///
/// 这是对首包锚点平移**不变**的抖动跨度：max 与 min 同步平移、差值不动
/// （p2p偏差口径与欠载抬升修订；单独取 max 会把锚点平移量也算进迟到，见模块文档的变更记录）。
pub fn p2p_ns(window: &ProbeWindow) -> u64 {
    window.max_ns.saturating_sub(window.min_ns).max(0) as u64
}

/// 峰峰值按块**向上**取整——**唯一允许的取整方式**。
///
/// **禁止**分别把 max、min 按块取整再相加：两个舍入误差会叠加，白多留一整块
/// （实测 p2p = 4.914 ms：正确 2 块，分别取整 2 + 1 = 3 块 ⇒ 目标多一块 = +2.67 ms）。
pub fn p2p_blocks(window: &ProbeWindow, block_ns: u64) -> u64 {
    if block_ns == 0 {
        0
    } else {
        ceil_div(p2p_ns(window), block_ns)
    }
}

/// p95 近似：**已完成**子窗口 max 的**次大值**（丢掉最高的 1/20 ≈ 5%）。
///
/// - `sub_max_ns`：已完成的子窗口 max（jitter 侧**跳过正在写的那个**，顺序无妨）；
/// - `min_samples`：这些子窗口里**最少**那个的包数；
/// - 返回 `None` = 样本不足 ⇒ 调用方**必须**退化为窗口 max，并把 `estimator` 报成
///   `max`（不许在路径上静默切换，抬升统计字段）。
///
/// 判据（定死，两边不许各算一套）：已完成子窗口数 >= `P95_SUBWINDOWS − 1`
/// （跳过正在写的那一个）且 `min_samples >= MIN_SUBWINDOW_SAMPLES`。
///
/// 为什么是次大值：子窗口 max 恒 >= 该子窗口内任一包的偏差，所以次大值是 p95 的**保守侧**
/// 近似（不会低估），方向是「多留一点余量」；单点离群只污染一个子窗口，被丢掉后不进抬升决策。
///
/// **失效边界（必须写清）**：它丢弃的是「最高的 1/20 子窗口」，不是「最高的 5% 包」。
/// **连续 >= 2 个子窗口异常**时次大值会被抬起 ⇒ 近似失效、退化为接近 max。这是可接受的
/// 退化（持续异常本身就是真抖动放大，此时抬高目标正是想要的反应）；两侧都不会低估。
pub fn p95_subwindow(sub_max_ns: &[i64], min_samples: u64) -> Option<i64> {
    if sub_max_ns.len() < P95_SUBWINDOWS - 1 || min_samples < MIN_SUBWINDOW_SAMPLES {
        return None;
    }
    let mut best = i64::MIN;
    let mut second = i64::MIN;
    for &value in sub_max_ns {
        if value > best {
            second = best;
            best = value;
        } else if value >= second {
            // `>=`：重复值也算一个真实档位（并列最大时次大值 = 最大值）。
            second = value;
        }
    }
    if second == i64::MIN {
        None
    } else {
        Some(second)
    }
}

/// 欠载窗口抬升目标（**纯函数**，目标阶梯验收 属性断言与单测直接调它）：
///
/// ```text
/// target = clamp(max(target + 1 块, p95 + 1 块), min_frames, max_frames)
/// ```
///
/// - 返回 `(新目标, 估计量, capped)`；`capped` = 被 `max_frames` 硬顶截住。
/// - `p95_ns = None` ⇒ 用窗口 `max_ns`，`estimator = Max`。
/// - 每次欠载**至少 +1 块**（§13.9b：缓冲不够就扩，不归因、不判丢包）。
pub fn raise_target(
    target_frames: u64,
    window: &ProbeWindow,
    p95_ns: Option<i64>,
    block_frames: u64,
    block_ns: u64,
    config: &ControllerConfig,
) -> (u64, Estimator, bool) {
    let (low, high) = config.bounds();
    let (statistic_ns, estimator) = match p95_ns {
        Some(p95) => (p95, Estimator::P95Subwindow),
        None => (window.max_ns, Estimator::Max),
    };
    if block_frames == 0 || block_ns == 0 {
        return (target_frames.clamp(low, high), estimator, false);
    }
    // 「这次不能比现在更差」：欠载窗口里至少 +1 块（哪怕 p95 比当前目标还小）。
    let by_raise = target_frames.saturating_add(block_frames);
    let by_statistic = ceil_div(statistic_ns.max(0) as u64, block_ns)
        .saturating_add(MARGIN_BLOCKS)
        .saturating_mul(block_frames);
    let raw = by_raise.max(by_statistic);
    let capped = raw > high;
    (raw.clamp(low, high), estimator, capped)
}

/// 下调/探测的**证据**（非 RT 侧汇总后传进来；p2p偏差口径与欠载抬升修订 第 1 步只加接口与判定）。
///
/// 证据触发替代「定时盲探」（§14.6）：没有证据就不探，**不计时也不试**——
/// 每次失败的探测都是一次可听静音，只有失败记忆（`unsafe_floor`）能把它压成一次性代价。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrainEvidence {
    /// 距上次欠载（或上次探测成功）以来的稳定时长（ns）。
    pub stable_for_ns: u64,
    /// 本次窗口 p2p 比**上次收敛时**的 p2p 低 >= 1 块（环境确实变好）。
    pub p2p_dropped: bool,
    /// 时间线重建（reanchor / SSRC 变化 / 流重启 / 配置变更）⇒ 旧结论全部失效。
    pub reanchor: bool,
}

/// 证据触发的下调判定结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainDecision {
    /// 可以下探到这一档（帧，块对齐）。**本步只判定**：应用方负责用慢 slew 把指针挪过去。
    Probe(u64),
    /// 证据不足 / 未过冷却 / 已经在地板上：什么都不做。
    NoEvidence,
    /// 候选档位 <= `unsafe_floor`：已证不安全，**跳过且不算一次探测**（失败记忆，T20）。
    SkipUnsafe,
}

/// 证据触发的下调判定（**纯函数**；第 3 步的 slew 只管用 [`DrainDecision::Probe`]）。
///
/// - `needed_frames` = p2p + 死区（下探的地板，绝不贴到极限以下跑）；
/// - `unsafe_floor` = 已证实不安全的最高档位：候选 <= 它就直接跳过，不再反复试探同一档；
/// - `interval_ok` = 冷却/探测间隔已过（限速由调用方给，不在本函数里藏计时器）。
pub fn drain_decision(
    target_frames: u64,
    needed_frames: u64,
    unsafe_floor: Option<u64>,
    evidence: DrainEvidence,
    block_frames: u64,
    interval_ok: bool,
) -> DrainDecision {
    if block_frames == 0 {
        return DrainDecision::NoEvidence;
    }
    let candidate = target_frames
        .saturating_sub(block_frames)
        .max(needed_frames);
    if let Some(floor) = unsafe_floor {
        // **失败记忆优先于证据**：已知这一档会欠载，环境证据再足也不重试。
        if candidate <= floor {
            return DrainDecision::SkipUnsafe;
        }
    }
    let evidence_ok = evidence.p2p_dropped
        || (evidence.stable_for_ns >= FLOOR_STABLE_NS && unsafe_floor.is_some());
    if !evidence_ok || !interval_ok || candidate >= target_frames {
        return DrainDecision::NoEvidence;
    }
    DrainDecision::Probe(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jitter::{self, JitterConfig};

    fn window(max_ns: i64) -> Option<ProbeWindow> {
        Some(ProbeWindow {
            min_ns: 0,
            max_ns,
            samples: 100,
        })
    }

    fn config() -> ControllerConfig {
        ControllerConfig {
            enabled: true,
            startup_ns: 2_000_000_000,
            min_frames: 128,
            max_frames: 1_536,
            deadband_frames: 128,
            calm_windows: 3,
            cooldown_ns: 1_000_000_000,
        }
    }

    const BLOCK_FRAMES: u64 = 128;
    const BLOCK_NS: u64 = 2_666_666;

    #[test]
    fn disabled_controller_never_decides() {
        let mut c = Controller::new(
            ControllerConfig {
                enabled: false,
                ..config()
            },
            192,
        );
        assert!(c
            .observe(window(50_000_000), 10_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        assert_eq!(c.target_frames(), 192);
    }

    #[test]
    fn empty_window_is_not_a_sample() {
        let mut c = Controller::new(config(), 192);
        assert!(c
            .observe(None, 10_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
    }

    #[test]
    fn startup_suppresses_decisions() {
        let mut c = Controller::new(config(), 192);
        assert!(c.is_starting());
        // 预热期内给一个很大的迟到，也不许抬价。
        assert!(c
            .observe(window(80_000_000), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        assert_eq!(c.target_frames(), 192);
        // 预热结束：按观测定初值，reason = Startup。
        let adj = c
            .observe(window(8_000_000), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .expect("startup decision");
        assert_eq!(adj.reason, Reason::Startup);
        assert!(!c.is_starting());
    }

    #[test]
    fn raise_jumps_straight_to_need() {
        let mut c = Controller::new(config(), 192);
        c.observe(window(0), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS);
        let base = c.target_frames();
        // 迟到 16 ms -> 6 块 + 死区 1 块 = 7 块 = 896 帧，一步到位，不是逐块爬。
        let adj = c
            .observe(window(16_000_000), 4_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .expect("raise");
        assert_eq!(adj.reason, Reason::Raise);
        assert!(adj.target_frames > base);
        assert_eq!(c.target_frames(), adj.target_frames);
    }

    #[test]
    fn deadband_absorbs_small_spread() {
        let mut c = Controller::new(config(), 512);
        c.observe(window(1_000_000), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS);
        let base = c.target_frames();
        // 迟到不到一块：不产生决策。
        assert!(c
            .observe(window(1_000_000), 4_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        assert_eq!(c.target_frames(), base);
    }

    #[test]
    fn lower_requires_calm_windows_and_steps_one_block() {
        let mut c = Controller::new(config(), 1_024);
        c.observe(window(0), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS);
        let start = c.target_frames();
        assert_eq!(start, 1_024);

        // 平静 1、2 个窗口：不动。
        assert!(c
            .observe(window(0), 4_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        assert!(c
            .observe(window(0), 5_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        // 第 3 个平静窗口 + 过冷却：降 1 块。
        let adj = c
            .observe(window(0), 6_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .expect("lower");
        assert_eq!(adj.reason, Reason::Lower);
        assert_eq!(adj.target_frames, start - BLOCK_FRAMES);
    }

    #[test]
    fn clamps_to_max() {
        let mut c = Controller::new(config(), 192);
        c.observe(window(0), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS);
        let adj = c
            .observe(window(500_000_000), 4_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .expect("raise");
        assert_eq!(adj.target_frames, config().max_frames);
    }

    #[test]
    fn clamps_to_min() {
        let mut c = Controller::new(
            ControllerConfig {
                min_frames: 384,
                ..config()
            },
            128,
        );
        c.observe(window(0), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS);
        assert_eq!(c.target_frames(), 384);
    }

    #[test]
    fn ceil_div_rounds_up() {
        assert_eq!(ceil_div(0, 10), 0);
        assert_eq!(ceil_div(1, 10), 1);
        assert_eq!(ceil_div(10, 10), 1);
        assert_eq!(ceil_div(11, 10), 2);
    }

    // ==== 收口：稳态 / 方向 / 单次调整量 / 跳帧边界 / 分组隔离 ====
    //
    // 上面那批测试证明「每条分支能跑通」，下面这批钉的是**可验收的性质**：
    // 稳态不许动、方向必须跟着漂移走、下调一次只许一块、每路状态互不串。
    // 应用这些决策到真实播放偏移后会怎样（跳几块/丢不丢数据）在
    // `tests/adaptive_controller.rs` 里用合成到达序列回答。

    /// 统一入口：固定块参数喂一个窗口。
    fn feed(controller: &mut Controller, max_ns: i64, now_ns: u64) -> Option<Adjustment> {
        controller.observe(window(max_ns), now_ns, BLOCK_FRAMES, BLOCK_NS)
    }

    /// 稳态不动：目标已经等于「迟到 + 死区」那个固定点时，预热之后一次决策都不许再发生。
    #[test]
    fn steady_state_does_not_move() {
        // 128 = 零迟到时的固定点（死区恰好 1 块），不是随便挑的数。
        let mut c = Controller::new(config(), BLOCK_FRAMES);
        // 目标已经等于 needed（128）：启动只切状态，不发决策。
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        assert!(!c.is_starting(), "预热必须照样结束");
        for step in 0..200u64 {
            assert!(
                feed(&mut c, 0, 3_000_000_000 + (step + 1) * 5_000_000).is_none(),
                "steady window {step} produced a decision"
            );
        }
        assert_eq!(c.target_frames(), BLOCK_FRAMES);
    }

    /// 漂移方向：迟到 → 上调；平静 → 下调。方向反了这条立刻红。
    #[test]
    fn drift_direction_follows_the_observation() {
        let mut c = Controller::new(config(), 256);
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        let base = c.target_frames();

        // 迟到 16 ms → 上调。
        let raise = feed(&mut c, 16_000_000, 4_000_000_000).expect("raise");
        assert_eq!(raise.reason, Reason::Raise);
        assert!(raise.target_frames > base, "迟到时目标必须变大");

        // 之后一直平静 → 下调（要 calm_windows + cooldown，所以扫一段）。
        let raised = raise.target_frames;
        let mut lowered = None;
        for step in 1..4_000u64 {
            let now = 4_000_000_000 + step * 1_000_000;
            if let Some(adj) = feed(&mut c, 0, now) {
                assert_eq!(adj.reason, Reason::Lower);
                lowered = Some(adj.target_frames);
                break;
            }
        }
        let lowered = lowered.expect("平静足够久必须下调");
        assert!(lowered < raised, "平静时目标必须变小");
    }

    /// 单次调整量：**下调永远恰好一块**——块对齐的物理最小可调量。
    #[test]
    fn lower_step_is_always_exactly_one_block() {
        let deadband = config().deadband_frames;
        let mut c = Controller::new(config(), 1_024);
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        let mut previous = c.target_frames();
        let mut steps = Vec::new();
        for i in 1..40_000u64 {
            let now = 3_000_000_000 + i * 1_000_000;
            if let Some(adj) = feed(&mut c, 0, now) {
                assert_eq!(adj.reason, Reason::Lower);
                steps.push(previous - adj.target_frames);
                previous = adj.target_frames;
                if adj.target_frames <= deadband {
                    break;
                }
            }
        }
        assert!(steps.len() >= 2, "要能连续下调，got {steps:?}");
        assert!(
            steps.iter().all(|&delta| delta == BLOCK_FRAMES),
            "每次下调必须恰好一块，got {steps:?}"
        );
    }

    /// 单次调整量：**上调没有块数上限**（一次到位），且同一次漂移只发一条决策。
    ///
    /// 上下不对称是刻意的（「上调一次到位、下调小步慢走」），这里把它钉成数字：
    /// 16 ms 迟到 = ceil(16 ms / 2.6667 ms) = 7 块 + 死区 1 块 = 8 块 = 1024 帧，
    /// 从 2 块（256）一次跳到 8 块，单次变化 6 块。
    #[test]
    fn raise_is_one_unbounded_jump_not_a_block_ramp() {
        let mut c = Controller::new(config(), 256);
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        let before = c.target_frames();
        let raise = feed(&mut c, 16_000_000, 4_000_000_000).expect("raise");
        assert_eq!(raise.reason, Reason::Raise);
        assert_eq!(raise.target_frames, 1_024);
        assert_eq!(raise.target_frames - before, 6 * BLOCK_FRAMES);
        // 同一份迟到再喂一次：不许拆成第二条决策（一次漂移一条事件）。
        assert!(feed(&mut c, 16_000_000, 4_500_000_000).is_none());
    }

    /// 冷却：下调之后冷却未过时，再平静也不许连着降。
    #[test]
    fn cooldown_blocks_a_second_lower() {
        let mut c = Controller::new(config(), 640);
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        let t0 = 4_000_000_000;
        assert!(feed(&mut c, 0, t0 + 5_000_000).is_none());
        assert!(feed(&mut c, 0, t0 + 10_000_000).is_none());
        let first = feed(&mut c, 0, t0 + 15_000_000).expect("first lower");
        assert_eq!(first.reason, Reason::Lower);
        assert_eq!(first.target_frames, 512);
        // 冷却期（1 s）内继续平静：一次都不许再降。
        for step in 1..=3u64 {
            assert!(feed(&mut c, 0, t0 + 15_000_000 + step * 5_000_000).is_none());
        }
        assert_eq!(c.target_frames(), 512);
    }

    /// 分组不混流（控制器侧）：每流一个实例、没有共享/静态状态。
    /// A 的迟到绝不能让 B 的目标动一下，反之亦然。
    #[test]
    fn controllers_are_per_stream_state() {
        let mut a = Controller::new(config(), 256);
        let mut b = Controller::new(config(), 256);
        assert!(feed(&mut a, 0, 3_000_000_000).is_none());
        assert!(feed(&mut b, 0, 3_000_000_000).is_none());

        let raised = feed(&mut a, 16_000_000, 4_000_000_000).expect("a raises");
        assert!(raised.target_frames > 256);
        assert!(
            feed(&mut b, 0, 4_000_000_000).is_none(),
            "B 不许继承 A 的抬价"
        );
        assert_eq!(b.target_frames(), 256);

        // 反向：B 自己迟到只改 B。
        let a_before = a.target_frames();
        let b_raised = feed(&mut b, 32_000_000, 5_000_000_000).expect("b raises");
        assert!(b_raised.target_frames > 256);
        assert_eq!(a.target_frames(), a_before);
    }

    // ---- 已发现缺陷：只钉现状，不在这里修 -------------------------------

    /// 死区**只生效一次**（到达包与死区修正 修正，原缺陷已修）。
    ///
    /// 修之前 `needed_frames` 加一次死区、两个比较再各加减一次：稳态落点 2×死区
    /// （默认 2 块 = 5.33 ms），上调门槛化简成「迟到 > 目标」，即**欠载已经发生
    /// 之后**才抬价。现在：落点 = 迟到 + 1 个死区，上调门槛 = 目标 − 1 个死区。
    #[test]
    fn deadband_applies_exactly_once() {
        let deadband = config().deadband_frames;

        // ① 落点：观测恒为 0 ⇒ 目标稳定在 1 个死区，不是 2 个。
        let mut c = Controller::new(config(), 1_024);
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        for i in 1..40_000u64 {
            let _ = feed(&mut c, 0, 3_000_000_000 + i * 1_000_000);
        }
        assert_eq!(
            c.target_frames(),
            deadband,
            "稳态落点必须 = 1×deadband：实测 {}，期望 {deadband}",
            c.target_frames()
        );

        // ② 上调门槛 = 目标 − 死区：目标 2 块时，迟到吃掉那块余量就抬（赶在欠载前）。
        let mut c = Controller::new(config(), 2 * BLOCK_FRAMES);
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "启动时数值不变 ⇒ 不许发决策"
        );
        assert!(
            feed(&mut c, BLOCK_NS as i64, 4_000_000_000).is_none(),
            "迟到恰好一块 = 余量刚好吃完，还不该动（实测有决策，阈值无决策）"
        );
        let raise = feed(&mut c, BLOCK_NS as i64 + 1, 4_500_000_000).expect("raise");
        assert_eq!(raise.reason, Reason::Raise);
        assert_eq!(
            raise.target_frames,
            3 * BLOCK_FRAMES,
            "迟到超一块 ⇒ 抬到 3 块：实测 {}，期望 {}",
            raise.target_frames,
            3 * BLOCK_FRAMES
        );
    }

    /// 预热结束**只在目标真的变化时**才发决策（到达包与死区修正 修正，原缺陷已修）。
    ///
    /// 修之前无条件发一条 `Reason::Startup`：上层按「一次调整 = 一次可听事件」计数
    /// 会把 0 变化算成一次调整，生产链还会多写一次 setpoint。
    #[test]
    fn startup_is_silent_when_nothing_changes() {
        let mut c = Controller::new(config(), 1_024);
        let before = c.target_frames();
        assert!(
            feed(&mut c, 0, 3_000_000_000).is_none(),
            "数值没变：实测有决策，期望 None"
        );
        assert_eq!(c.target_frames(), before, "目标不许被 no-op 改动");
        assert!(!c.is_starting(), "预热必须照样结束");
        // 预热结束之后的下一个平静窗口同样安静（状态确实切过去了）。
        assert!(feed(&mut c, 0, 4_000_000_000).is_none());
    }

    /// 构造期就把初始目标夹进 `[min_frames, max_frames]`（到达包与死区修正 修正，原缺陷已修）。
    ///
    /// 修之前 `Controller::new(cfg, 4096)` + `max_frames = 1536` 会带着越界目标
    /// 长期运行：预热那一行只有 `max()`，没有 `clamp()`，只能靠「每次 1 块」慢慢
    /// 爬回来（默认 3 块平静 + 1 s 冷却 = 20 块要 20 s）。
    #[test]
    fn new_clamps_the_initial_target() {
        let cfg = config();
        let c = Controller::new(cfg, 4_096);
        assert_eq!(
            c.target_frames(),
            cfg.max_frames,
            "越界初值必须收敛到 max_frames：实测 {}，期望 {}",
            c.target_frames(),
            cfg.max_frames
        );

        // 下限方向同样收敛（min_frames = 128）。
        let c = Controller::new(cfg, 64);
        assert_eq!(
            c.target_frames(),
            cfg.min_frames,
            "低于 min_frames 的初值必须抬上来：实测 {}，期望 {}",
            c.target_frames(),
            cfg.min_frames
        );

        // 夹过的值在预热结束后也不许反弹。
        let mut c = Controller::new(cfg, 4_096);
        assert!(feed(&mut c, 0, 3_000_000_000).is_none(), "无变化不发决策");
        assert_eq!(c.target_frames(), cfg.max_frames);

        // 配置写错（min > max）不 panic，收敛到上限。
        let broken = ControllerConfig {
            min_frames: 2_048,
            max_frames: 1_024,
            ..config()
        };
        let c = Controller::new(broken, 1_500);
        assert_eq!(
            c.target_frames(),
            1_024,
            "min > max 时按上限收敛，不许 panic"
        );
    }

    /// 小于一块的 deadband 按**块向上取整并至少 1 块**（到达包与死区修正 修正，原缺陷已修）。
    ///
    /// 修之前 `raw / block_frames * block_frames` 把不足一块的死区整除掉：照文档
    /// 「取 max(1 block, 1 ptime)」传 ptime = 48 帧时，死区实际等于 0，配了不生效。
    #[test]
    fn sub_block_deadband_rounds_up_to_one_block() {
        /// 观测恒为 1 块迟到时，稳态落点（= 迟到 + 生效死区）。
        fn floor_with(deadband: u64) -> u64 {
            let mut c = Controller::new(
                ControllerConfig {
                    deadband_frames: deadband,
                    min_frames: 0,
                    ..config()
                },
                1_024,
            );
            let _ = feed(&mut c, 0, 2_000_000_000);
            for i in 1..40u64 {
                let _ = feed(&mut c, 0, 2_000_000_000 + i * 1_000_000_000);
            }
            c.target_frames()
        }

        // 48 帧（1 ms ptime）必须按 1 块生效，与显式配 1 块同效。
        assert_eq!(
            floor_with(48),
            BLOCK_FRAMES,
            "48 帧死区必须等于 1 块：实测 {}，期望 {}",
            floor_with(48),
            BLOCK_FRAMES
        );
        assert_eq!(
            floor_with(48),
            floor_with(BLOCK_FRAMES),
            "48 帧死区与 128 帧死区必须同效"
        );
        // 2.5 块向上取整到 3 块（宁可多留余量，也不让配的余量打折）。
        assert_eq!(
            floor_with(320),
            3 * BLOCK_FRAMES,
            "320 帧死区必须向上取整到 3 块：实测 {}，期望 {}",
            floor_with(320),
            3 * BLOCK_FRAMES
        );
    }

    /// NOTE(legacy-defect): **同一个数两个主人**（setpoint 与播放偏移的耦合）。
    ///
    /// `Adjustment.target_frames` 在 `aoip::jitter` 里是**播放偏移**，在
    /// `host::aes67_input` 里被写进 **ASRC 的 setpoint**（`target_fill_frames`）——
    /// 一个数、两条物理含义、两个下游各自还有一套 clamp。控制器只往下发、不回读
    /// 实际生效值，所以内部那份可以和真实值分叉，而它下一次决策还拿分叉后的值做比较。
    ///
    /// 这里把分叉钉成数字：控制器自己的界是 `[min_frames, max_frames]`，jitter 环的
    /// 物理界是 `capacity − 4·block`；两者之间没有对账通道，同一个数可以差 320 帧。
    /// **修法（回读生效值 / apply-ack）由 lead 在 host + asrc 侧做**，这里只钉现状。
    #[test]
    fn legacy_target_is_one_copy_for_two_owners() {
        // 控制器允许到 8192，jitter 环只到 8192 − 4×128 = 7680。
        let mut c = Controller::new(
            ControllerConfig {
                min_frames: 0,
                max_frames: 8_192,
                ..config()
            },
            8_000,
        );
        assert!(feed(&mut c, 0, 2_000_000_000).is_none(), "无变化不发决策");
        assert_eq!(c.target_frames(), 8_000, "控制器认为目标 = 8000 帧");

        let jitter_config = JitterConfig::aes67_default(1).expect("config");
        let (writer, reader) = jitter::channel(jitter_config).expect("channel");
        let applied = writer.set_target_latency_frames(c.target_frames());
        assert_eq!(
            applied, 7_680,
            "jitter 侧 clamp 到 capacity − 4·block：实测 {applied}，期望 7680"
        );
        assert_eq!(reader.latency_frames(), 7_680);
        assert_ne!(
            applied,
            c.target_frames(),
            "同一变量两份值，无人对账：实测 {applied} vs {}",
            c.target_frames()
        );
    }

    // ==== p2p偏差口径与欠载抬升修订 第 1 步：p2p 口径 / 欠载窗口抬升 / 证据触发下调 / 默认值 ====

    /// 带 min 的窗口（p2p偏差口径与欠载抬升修订 之前所有测试的 min 都是 0，p2p 与 max 恰好同值）。
    fn window_range(min_ns: i64, max_ns: i64) -> ProbeWindow {
        ProbeWindow {
            min_ns,
            max_ns,
            samples: 1_000,
        }
    }

    /// 实测窗口（2026-12-12 抓包）：max = +2.918 ms、min = −1.996 ms。
    fn measured_window() -> ProbeWindow {
        window_range(-1_996_000, 2_918_000)
    }

    /// 让控制器走完预热且不产生决策（`observe` 的启动分支只切状态）。
    fn steady_controller(target: u64) -> Controller {
        let mut c = Controller::new(
            ControllerConfig {
                startup_ns: 0,
                ..config()
            },
            target,
        );
        assert!(c
            .observe(window(0), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        assert!(!c.is_starting(), "预热必须已经结束");
        c
    }

    /// 分步取整反例：当前实测数据下，**两种口径都得 3 块 = 384 帧**（这次改动数值零风险）。
    ///
    /// 这是「先算 ns 差值再取整」与「只用 max」在今天完全一致的原因；
    /// 口径分歧只在**换块长 / 换锚点**时才出现（见下一个反例测试）。
    #[test]
    fn p2p_and_max_agree_on_the_measured_window() {
        let cfg = config();
        let w = measured_window();
        assert_eq!(p2p_ns(&w), 4_914_000, "p2p = 2.918 − (−1.996) ms");

        let p2p_blocks_ = p2p_blocks(&w, BLOCK_NS);
        let max_only_blocks = ceil_div(w.max_ns as u64, BLOCK_NS);
        assert_eq!(p2p_blocks_, 2, "p2p 4.914 ms 按块向上取整");
        assert_eq!(max_only_blocks, 2, "旧口径 max 2.918 ms 按块向上取整");

        // +1 块死区（MARGIN_BLOCKS = 1 块）后两者都是 3 块 = 384 帧。
        assert_eq!((p2p_blocks_ + MARGIN_BLOCKS) * BLOCK_FRAMES, 384);
        assert_eq!((max_only_blocks + MARGIN_BLOCKS) * BLOCK_FRAMES, 384);
        assert_eq!(cfg.needed_frames(&w, BLOCK_FRAMES, BLOCK_NS), 384);
    }

    /// 分步取整反例 反例：**分别取整再相加会得 4 块 = 512 帧**（白多留一整块 = +2.67 ms）。
    ///
    /// 这条测试的用途是钉死「我们**不是**那样算的」——只断言正确值 384 挡不住有人把实现
    /// 改成 `ceil(max) + ceil(-min)`（那种写法常被 clamp 拉回 384 附近，数值偶尔撞上）。
    #[test]
    fn separating_the_rounding_would_waste_a_whole_extra_block() {
        let cfg = config();
        let w = measured_window();
        let max_blocks = ceil_div(w.max_ns as u64, BLOCK_NS); // 2 块
        let min_blocks = ceil_div((-w.min_ns) as u64, BLOCK_NS); // 1 块（早到 1.996 ms）
        assert_eq!((max_blocks, min_blocks), (2, 1));
        let wrong = (max_blocks + min_blocks + MARGIN_BLOCKS) * BLOCK_FRAMES;
        assert_eq!(wrong, 512, "分别取整再相加 = 4 块 = 512 帧（错）");

        let needed = cfg.needed_frames(&w, BLOCK_FRAMES, BLOCK_NS);
        assert_eq!(needed, 384, "正确实现 = 3 块 = 384 帧");
        assert_ne!(
            needed, wrong,
            "禁止分别取整再相加：那会白多留一整块（+2.67 ms）"
        );
        // 两个舍入误差叠起来的账：2 + 1 + 1 = 4 块，而正确是 ceil(4.914/2.6667) + 1 = 3 块。
        assert_eq!(p2p_blocks(&w, BLOCK_NS) + 1, 2 + 1);
    }

    /// p2p 是**首包锚点平移不变量**：窗口整体平移 ±d，需要的目标一模一样。
    ///
    /// 这正是 p2p偏差口径与欠载抬升修订 换口径的理由（旧 `max` 口径会跟着锚点漂）。旧理由保留在模块文档的
    /// 「变更记录」里，不删。
    #[test]
    fn needed_is_invariant_to_the_first_packet_anchor() {
        let cfg = config();
        let base = cfg.needed_frames(&measured_window(), BLOCK_FRAMES, BLOCK_NS);
        for shift_ns in [-8_000_000i64, -1_000_000, 0, 1_234_567, 8_000_000] {
            let shifted = window_range(-1_996_000 + shift_ns, 2_918_000 + shift_ns);
            assert_eq!(
                cfg.needed_frames(&shifted, BLOCK_FRAMES, BLOCK_NS),
                base,
                "锚点平移 {shift_ns} ns 不许改变目标（p2p 与锚点无关）"
            );
        }
        // 对照：只用 max 的口径会随平移变（这就是被取代的原因）。
        let shifted_far = window_range(2_918_000, 2_918_000 + 4_914_000);
        assert!(
            ceil_div(shifted_far.max_ns.max(0) as u64, BLOCK_NS)
                > ceil_div(measured_window().max_ns as u64, BLOCK_NS),
            "旧 max 口径在锚点平移后块数会变——p2p 不会"
        );
    }

    /// 目标阶梯验收 ②：目标 == `ceil((p2p + MARGIN_BLOCKS × block_ns) / block_ns) × block_frames`。
    ///
    /// 两条写法（先加余量再取整 / 先 p2p 取整再加 1 块）在整数块网格上等价，
    /// 这里逐点断言，防止后人只改一边。
    #[test]
    fn needed_matches_the_ns_domain_formula() {
        let cfg = config();
        for p2p in [
            0i64,
            1,
            100_000,
            BLOCK_NS as i64 - 1,
            BLOCK_NS as i64,
            BLOCK_NS as i64 + 1,
            4_914_000,
            16_000_000,
        ] {
            let w = window_range(0, p2p);
            let ns_domain =
                ceil_div(p2p as u64 + MARGIN_BLOCKS * BLOCK_NS, BLOCK_NS) * BLOCK_FRAMES;
            assert_eq!(
                cfg.needed_frames(&w, BLOCK_FRAMES, BLOCK_NS),
                ns_domain,
                "p2p = {p2p} ns 的目标必须等于 ns 域公式"
            );
        }
    }

    /// 目标阶梯验收 ③：单调性——p2p 增大，目标不减；并且夹在 [min, max] 里。
    #[test]
    fn needed_is_monotone_in_p2p_and_clamped() {
        let cfg = config();
        let mut previous = 0;
        for blocks in 0..=16i64 {
            let w = window_range(-blocks * BLOCK_NS as i64 / 2, blocks * BLOCK_NS as i64 / 2);
            let needed = cfg.needed_frames(&w, BLOCK_FRAMES, BLOCK_NS);
            assert!(needed >= previous, "{blocks} 块 p2p 时目标不能变小");
            assert!(
                (cfg.min_frames..=cfg.max_frames).contains(&needed),
                "目标必须在 [min, max] 里：{needed}"
            );
            previous = needed;
        }
        // 极端 p2p（500 ms）夹到 32 ms 硬顶。
        let huge = window_range(0, 500_000_000);
        assert_eq!(
            cfg.needed_frames(&huge, BLOCK_FRAMES, BLOCK_NS),
            cfg.max_frames
        );
    }

    /// 欠载窗口抬升：`max(target + 1 块, p95 + 1 块)`，两个方向都钉成数字。
    #[test]
    fn raise_takes_the_larger_of_target_and_p95_terms() {
        let cfg = config();
        let small = window_range(0, 1_000_000);
        // ① p95 很小 ⇒「至少 +1 块」赢。
        let (t, est, capped) =
            raise_target(128, &small, Some(1_000_000), BLOCK_FRAMES, BLOCK_NS, &cfg);
        assert_eq!((t, est, capped), (256, Estimator::P95Subwindow, false));
        // ② 目标很高 ⇒「至少 +1 块」赢。
        let (t, _, _) = raise_target(1_024, &small, Some(1_000_000), BLOCK_FRAMES, BLOCK_NS, &cfg);
        assert_eq!(t, 1_152);
        // ③ p95 很大 ⇒ p95 项赢：8 ms 比 3 块（7.999998 ms）多一点点 ⇒ ceil = 4 块，
        //    再 +1 块余量 = 5 块 = 640 帧；此时「至少 +1 块」（256）不占优。
        let big = window_range(0, 8_000_000);
        let (t, _, _) = raise_target(128, &big, Some(8_000_000), BLOCK_FRAMES, BLOCK_NS, &cfg);
        assert_eq!(t, 640);
    }

    /// p95估计检验：p95 近似遇 **20 ms 单点离群**只涨到 p95 对应块数，不涨到 max 对应块数。
    #[test]
    fn p95_subwindow_filters_a_single_outlier() {
        // 19 个已完成子窗口，其中一个 20 ms 离群，其余 2.9 ms（≈ 实测 max）。
        let mut sub_max_ns = [2_900_000i64; P95_SUBWINDOWS - 1];
        sub_max_ns[7] = 20_000_000;
        let p95 = p95_subwindow(&sub_max_ns, MIN_SUBWINDOW_SAMPLES).expect("样本充足");
        assert_eq!(p95, 2_900_000, "次大值丢掉最高的 1/20，离群点不参与");

        let window = window_range(0, 20_000_000);
        let (p95_target, estimator, _) =
            raise_target(128, &window, Some(p95), BLOCK_FRAMES, BLOCK_NS, &config());
        assert_eq!(estimator, Estimator::P95Subwindow);
        assert_eq!(
            p95_target, 384,
            "p95 = 2.9 ms ⇒ ceil(2.9/2.6667)=2 块 + 1 = 3 块 = 384 帧"
        );
        // 对照：没有 p95 通道时退化为 max ⇒ 9 块 = 1152 帧（离群值带跑目标）。
        let (max_target, max_estimator, _) =
            raise_target(128, &window, None, BLOCK_FRAMES, BLOCK_NS, &config());
        assert_eq!(max_estimator, Estimator::Max);
        assert_eq!(max_target, 1_152, "max = 20 ms ⇒ 8 块 + 1 = 9 块");
        assert!(p95_target < max_target);
    }

    /// 「样本足够」的判据定死：不足 19 个已完成子窗口 / 每子窗口 < 100 包 ⇒ None（退化 max）。
    #[test]
    fn p95_subwindow_needs_enough_samples() {
        let enough = [2_000_000i64; P95_SUBWINDOWS - 1];
        assert_eq!(
            p95_subwindow(&enough, MIN_SUBWINDOW_SAMPLES),
            Some(2_000_000)
        );
        assert_eq!(
            p95_subwindow(&enough[..P95_SUBWINDOWS - 2], MIN_SUBWINDOW_SAMPLES),
            None,
            "少于 19 个已完成子窗口 ⇒ 样本不足"
        );
        assert_eq!(
            p95_subwindow(&enough, MIN_SUBWINDOW_SAMPLES - 1),
            None,
            "每子窗口不到 100 包 ⇒ 样本不足"
        );
        // 并列最大：次大值 = 最大值（不许因为去重把档位吃掉）。
        assert_eq!(
            p95_subwindow(&[5_000_000i64; P95_SUBWINDOWS - 1], 100),
            Some(5_000_000)
        );
    }

    /// 抬升统计字段：估计量**如实上报**——喂 p95 就报 p95_subwindow，没喂就报 max，无静默切换。
    #[test]
    fn estimator_is_reported_honestly() {
        let mut c = steady_controller(384);
        assert_eq!(c.estimator(), Estimator::Max, "还没抬升过 ⇒ 只有 max 一路");

        let adj = c
            .on_underrun_window(
                window_range(0, 8_000_000),
                Some(2_900_000),
                2_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS,
            )
            .expect("p95 抬升");
        assert_eq!(adj.reason, Reason::Raise);
        assert_eq!(c.estimator(), Estimator::P95Subwindow);
        assert_eq!(c.estimator().as_str(), "p95_subwindow");

        let adj = c
            .on_underrun_window(
                window_range(0, 8_000_000),
                None,
                3_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS,
            )
            .expect("max 抬升");
        assert_eq!(adj.reason, Reason::Raise);
        assert_eq!(c.estimator(), Estimator::Max, "没喂 p95 ⇒ 必须如实报 max");
        assert_eq!(c.estimator().as_str(), "max");
    }

    /// 每次欠载**至少 +1 块**（哪怕 p95 比当前目标小），数值不变不发决策（到达包与死区修正）。
    #[test]
    fn every_underrun_window_raises_by_at_least_one_block() {
        let mut c = steady_controller(384);
        let quiet_window = window_range(0, 0); // p95 = 0 ⇒ 只能靠「至少 +1 块」
        let first = c
            .on_underrun_window(quiet_window, Some(0), 2_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .expect("欠载必涨");
        assert_eq!(first.target_frames, 384 + BLOCK_FRAMES);
        let second = c
            .on_underrun_window(quiet_window, Some(0), 3_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .expect("欠载必涨");
        assert_eq!(second.target_frames, 384 + 2 * BLOCK_FRAMES);
    }

    /// 32 ms 硬顶：到顶后不再增长，`capped` 如实置位（硬顶状态前提 的状态前提）。
    #[test]
    fn raise_stops_at_the_hard_ceiling_and_reports_capped() {
        let mut c = steady_controller(384);
        let adj = c
            .on_underrun_window(
                window_range(0, 100_000_000),
                Some(100_000_000),
                2_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS,
            )
            .expect("一跳到顶");
        assert_eq!(adj.target_frames, config().max_frames);
        assert!(c.capped(), "被 32 ms 硬顶截住必须置 capped");
        // 已经在顶上：再欠载也没有数值变化 ⇒ **没有事件**（到达包与死区修正）。
        assert!(c
            .on_underrun_window(
                window_range(0, 100_000_000),
                Some(100_000_000),
                3_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS,
            )
            .is_none());
        assert_eq!(c.target_frames(), config().max_frames);
    }

    /// 下调：**证据不满足就不降**（不周期盲探）。
    #[test]
    fn drain_requires_evidence() {
        let mut c = steady_controller(640);
        let w = window_range(0, 100_000); // p2p ≈ 0 ⇒ needed 只有 1 块，余量充足
        for step in 0..8u64 {
            let now = 2_000_000_000 + step * 1_000_000_000;
            assert_eq!(
                c.consider_drain(w, DrainEvidence::default(), now, BLOCK_FRAMES, BLOCK_NS),
                DrainDecision::NoEvidence,
                "没有证据（p2p 没下降 / 稳定不足 10 min / 非 reanchor）不许下探"
            );
        }
        assert_eq!(c.target_frames(), 640, "证据不满足时目标必须纹丝不动");
    }

    /// 下调：候选档位命中 `unsafe_floor` ⇒ **跳过且不算一次探测**（失败记忆，T20）。
    #[test]
    fn drain_skips_a_proven_unsafe_level() {
        let mut c = Controller::new(
            ControllerConfig {
                startup_ns: 0,
                calm_windows: 0,
                cooldown_ns: 0,
                ..config()
            },
            512,
        );
        assert!(c
            .observe(window(0), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        c.record_unsafe_level(384);
        assert_eq!(c.unsafe_floor(), Some(384));

        let evidence = DrainEvidence {
            p2p_dropped: true,
            ..DrainEvidence::default()
        };
        assert_eq!(
            c.consider_drain(
                window_range(0, 0),
                evidence,
                2_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS
            ),
            DrainDecision::SkipUnsafe,
            "下探到 384 会重演那次欠载 ⇒ 跳过"
        );
        assert_eq!(c.target_frames(), 512, "已证不安全的档位不许真的下探");
    }

    /// 下调：证据成立、且不撞失败记忆 ⇒ 只降一块（慢 slew 应用在第 3 步）。
    #[test]
    fn drain_probes_one_block_when_evidence_allows() {
        let mut c = Controller::new(
            ControllerConfig {
                startup_ns: 0,
                calm_windows: 0,
                cooldown_ns: 0,
                ..config()
            },
            640,
        );
        assert!(c
            .observe(window(0), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        c.record_unsafe_level(256);
        let evidence = DrainEvidence {
            p2p_dropped: true,
            ..DrainEvidence::default()
        };
        assert_eq!(
            c.consider_drain(
                window_range(0, 0),
                evidence,
                2_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS
            ),
            DrainDecision::Probe(512),
            "候选 = max(640 − 128, needed 128) = 512，高于 floor 256 ⇒ 允许"
        );
        assert_eq!(c.target_frames(), 512);
    }

    /// reanchor：时间线重建 ⇒ 失败记忆与平静计数清零，**这一拍不降**。
    #[test]
    fn reanchor_resets_state_and_does_not_lower() {
        let mut c = Controller::new(
            ControllerConfig {
                startup_ns: 0,
                calm_windows: 0,
                cooldown_ns: 0,
                ..config()
            },
            640,
        );
        assert!(c
            .observe(window(0), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        c.record_unsafe_level(384);
        let evidence = DrainEvidence {
            p2p_dropped: true,
            reanchor: true,
            ..DrainEvidence::default()
        };
        assert_eq!(
            c.consider_drain(
                window_range(0, 0),
                evidence,
                2_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS
            ),
            DrainDecision::NoEvidence
        );
        assert_eq!(c.unsafe_floor(), None, "新时间线：旧结论全部失效");
        assert_eq!(c.target_frames(), 640, "reanchor 这一拍不许降");
    }

    /// 10 min 稳定：允许把 `unsafe_floor` **衰减一档**再试（不按时间衰减目标本身）。
    #[test]
    fn ten_minutes_of_stability_decays_the_unsafe_floor() {
        let mut c = Controller::new(
            ControllerConfig {
                startup_ns: 0,
                calm_windows: 0,
                cooldown_ns: 0,
                ..config()
            },
            1_024,
        );
        assert!(c
            .observe(window(0), 1_000_000_000, BLOCK_FRAMES, BLOCK_NS)
            .is_none());
        c.record_unsafe_level(768);
        let evidence = DrainEvidence {
            stable_for_ns: FLOOR_STABLE_NS,
            ..DrainEvidence::default()
        };
        let decision = c.consider_drain(
            window_range(0, 0),
            evidence,
            2_000_000_000,
            BLOCK_FRAMES,
            BLOCK_NS,
        );
        assert_eq!(c.unsafe_floor(), Some(640), "768 衰减一档到 640");
        assert_eq!(decision, DrainDecision::Probe(896), "衰减后允许下探一档");
    }

    /// 回归护栏 回归护栏：`enabled = false` 时**行为与改造前逐位一致**。
    ///
    /// 「逐位一致」= ① 构造期仍按改造前的界 `[0, max_frames]` 夹（不施加新的 128 帧下限，
    /// 否则 `latency_ms = 1` 的既有配置会被静默抬价）；② 三个入口都恒返回「不动作」；
    /// ③ 目标值、估计量、capped、失败记忆都停在初值。
    #[test]
    fn disabled_controller_is_bit_identical_to_before() {
        let disabled = ControllerConfig {
            enabled: false,
            ..ControllerConfig::default()
        };
        for (given, expected) in [(0u64, 0u64), (48, 48), (192, 192), (4_096, 1_536)] {
            assert_eq!(
                Controller::new(disabled, given).target_frames(),
                expected,
                "关闭时初值夹法与改造前一致：{given} -> {expected}"
            );
        }
        let mut c = Controller::new(disabled, 192);
        assert!(c
            .observe(
                Some(measured_window()),
                9_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS
            )
            .is_none());
        assert!(c
            .on_underrun_window(
                measured_window(),
                Some(20_000_000),
                9_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS
            )
            .is_none());
        assert_eq!(
            c.consider_drain(
                measured_window(),
                DrainEvidence {
                    p2p_dropped: true,
                    reanchor: true,
                    ..DrainEvidence::default()
                },
                9_000_000_000,
                BLOCK_FRAMES,
                BLOCK_NS
            ),
            DrainDecision::NoEvidence
        );
        assert_eq!(c.target_frames(), 192);
        assert_eq!(c.estimator(), Estimator::Max);
        assert!(!c.capped());
        assert_eq!(c.unsafe_floor(), None);
    }

    /// 默认启用与下限约束：默认值 = 自适应启用、下限 128 帧（2 ms 物理不可达）、上限 1536、死区 128。
    #[test]
    fn defaults_are_adaptive_with_a_one_block_floor() {
        let cfg = ControllerConfig::default();
        assert!(cfg.enabled, "p2p偏差口径与欠载抬升修订：出厂默认启用自适应");
        assert_eq!(cfg.min_frames, BLOCK_FRAMES, "2 ms（96 帧）落在块网格外");
        assert_eq!(cfg.max_frames, 1_536, "32 ms，12 块整");
        assert_eq!(cfg.deadband_frames, BLOCK_FRAMES, "= MARGIN_BLOCKS 块");
        // 默认起点验收：默认起点 4 ms = 192 帧原样保留。
        assert_eq!(Controller::new(cfg, 192).target_frames(), 192);
        // 块分辨率下限验收：低于一块的请求被抬到 128（块分辨率下限，不许低于它跑）。
        assert_eq!(Controller::new(cfg, 48).target_frames(), BLOCK_FRAMES);
        assert_eq!(Controller::new(cfg, 0).target_frames(), BLOCK_FRAMES);
    }
}
