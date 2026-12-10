//! 延迟控制器：把 jitter 的到达偏差窗口转换成**目标缓冲延迟**（纯逻辑，无 IO/线程/时钟）。
//!
//! 三条前置约束（必须与 jitter 模块文档一起读）：
//! - 本模块**只产出决策、不应用**；应用在 group 层（按 PTP 墙钟的生效时刻切换）。
//! - 本 crate 零依赖 ⇒ 物理上够不到 ASRC 的 target_fill，隔离由依赖方向保证。
//! - 延迟调整的**有效分辨率是 1 block**：小于一块可能完全不生效；一旦生效就是
//!   恰好一次 2.67 ms 的不连续（跳帧或 NotDue）。所以是「宽滞回、少调整」：
//!   **上调一次到位，下调小步慢走**。
//!
//! ## 死区与稳态（T292 定稿）
//! `deadband_frames` 只加一次（在 `needed_frames` 里），比较不再重复加减：
//! - **稳态落点** = 迟到 + 死区（默认迟到 0 ⇒ 1 块 = 2.67 ms）；
//! - **上调门槛** = 目标 − 死区：缓冲区被吃掉一块就抬价，**赶在欠载之前**；
//! - **下调门槛** = 目标 > 迟到 + 死区：保留一块余量，不贴着极限跑。
//!
//! 修之前死区生效两次（落点 2×死区 = 5.33 ms、上调门槛 = 迟到 > 目标，即欠载之后
//! 才反应），见 `tests/adaptive_controller.rs` 的实测对照。
//!
//! ## 决策即事件（T292）
//! 上层按「一次调整 = 一次可听事件」计数，所以 `observe` **只在目标值真的变化时**
//! 返回 `Some`：预热结束若 `needed <= target`，只切状态、不产决策（曾经无条件发
//! 一条 `Startup` no-op，被算成一次调整，生产链还会多写一次 setpoint）。
//!
//! 目标函数：**给定抖动/丢包下，把欠载概率压到 < ε 的最小延迟**。
//! 它不是 BBR 的「最大吞吐 + 最小 RTT」——两者不等价，写混会朝错的方向收敛。
//!
//! 偏差口径见 jitter 模块：绝对偏差被首包到达时刻整体平移过，所以这里只用
//! **窗口内最大偏差**作为「迟到多久」的上界，不用 min 去解释网络延迟。

use crate::jitter::ProbeWindow;

/// 控制器配置（**默认关闭**；关闭时恒返回 None，默认行为一行不变）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerConfig {
    /// 显式开关。默认 false：没有配置就是固定 4 ms。
    pub enabled: bool,
    /// 启动预热时长（ns）：这段时间内只测量、不决策。
    pub startup_ns: u64,
    /// 目标下限（帧）。
    pub min_frames: u64,
    /// 目标上限（帧）。
    pub max_frames: u64,
    /// 死区（帧）。按块**向上取整**并至少 1 块（T292）：传 ptime 级的值（如 48 帧）
    /// 也等于 1 块，不会因为按块对齐被整除掉。
    ///
    /// 它不是"防抖"——它是**与分辨率匹配**的取值：小于一块的调整可能完全不生效。
    ///
    /// **只在 `needed_frames` 里加一次**（T292）：稳态落点 = 迟到 + 1 个死区，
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
    fn bounds(&self) -> (u64, u64) {
        if self.min_frames <= self.max_frames {
            (self.min_frames, self.max_frames)
        } else {
            (self.max_frames, self.max_frames)
        }
    }
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            startup_ns: 2_000_000_000,
            min_frames: 0,
            max_frames: 1_536, // 32 ms @48k
            deadband_frames: 128,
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
    /// 观测到的迟到超出死区 → 一次跳到目标。
    Raise,
    /// 连续平静窗口后下调 1 块。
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
}

impl Controller {
    /// 新建。target_frames 是**当前实际目标**（固定模式下就是 4 ms 对应的帧数）。
    ///
    /// 构造期就把目标夹进 `[min_frames, max_frames]`（T292）：调用方给的值可能是
    /// 旧配置、或上游 clamp 之前的残留。之前只在 `needed` 里夹、从不回头修
    /// `target_frames`，于是 `new(cfg, 4096)` + `max_frames = 1536` 会带着越界
    /// 目标长期运行，只能靠「每次 1 块」慢慢爬回来。
    ///
    /// 注意上下界是**控制器自己的** `[min_frames, max_frames]`；jitter 环的物理
    /// 边界 `[block, capacity − 4·block]` 归应用方（两者对账需要「回读生效值」通道）。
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

    /// 吃一个偏差窗口，必要时产出一条决策。
    ///
    /// - window：非 RT 线程取走的窗口统计；为空返回 None（无样本不决策）。
    /// - now_ns：调用时刻（PTP 墙钟）。
    /// - block_frames / block_ns：一个 block 的帧数与时长，用来把延迟量化到块。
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
                    // **数值没变 = 没有事件**（T292）：上层按「一次调整 = 一次可听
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

                // 死区**只在 `needed_frames` 里加一次**（T292 修正）。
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

                // 下调：跌慢。必须连续平静若干窗口、过了冷却，且一次只降一块。
                if needed < self.target_frames {
                    calm = calm.saturating_add(1);
                    if calm >= self.config.calm_windows && now_ns >= next_change_ns {
                        let lowered = self.target_frames.saturating_sub(block_frames).max(needed);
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
                } else {
                    calm = 0;
                }

                self.phase = Phase::Steady {
                    next_change_ns,
                    calm,
                };
                None
            }
        }
    }

    /// 观测需要的目标：迟到上界 + 死区，两者都按**块**取整，再夹到 [min, max]。
    fn needed_frames(&self, window: ProbeWindow, block_frames: u64, block_ns: u64) -> u64 {
        let lateness_ns = window.max_ns.max(0) as u64;
        let blocks = ceil_div(lateness_ns, block_ns);
        // 死区按块**向上取整**并至少 1 块（T292）：块下的死区在按块对齐时会被整除掉
        // （48 帧死区曾经与 0 完全等价），等于"配了但没生效"。向上取整保证配的余量
        // 一定兑现，且「不动作」仍是安全侧（多留余量只会更少调整）。
        let deadband_blocks = self.config.deadband_frames.div_ceil(block_frames).max(1);
        let raw = blocks
            .saturating_add(deadband_blocks)
            .saturating_mul(block_frames);
        let (low, high) = self.config.bounds();
        raw.clamp(low, high)
    }
}

fn ceil_div(value: u64, divisor: u64) -> u64 {
    value / divisor + u64::from(!value.is_multiple_of(divisor))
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

    /// 死区**只生效一次**（T292 修正，原缺陷已修）。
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

    /// 预热结束**只在目标真的变化时**才发决策（T292 修正，原缺陷已修）。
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

    /// 构造期就把初始目标夹进 `[min_frames, max_frames]`（T292 修正，原缺陷已修）。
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

    /// 小于一块的 deadband 按**块向上取整并至少 1 块**（T292 修正，原缺陷已修）。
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
}
