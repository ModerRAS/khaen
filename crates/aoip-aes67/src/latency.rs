//! 延迟控制器：把 jitter 的到达偏差窗口转换成**目标缓冲延迟**（纯逻辑，无 IO/线程/时钟）。
//!
//! 三条前置约束（必须与 jitter 模块文档一起读）：
//! - 本模块**只产出决策、不应用**；应用在 group 层（按 PTP 墙钟的生效时刻切换）。
//! - 本 crate 零依赖 ⇒ 物理上够不到 ASRC 的 target_fill，隔离由依赖方向保证。
//! - 延迟调整的**有效分辨率是 1 block**：小于一块可能完全不生效；一旦生效就是
//!   恰好一次 2.67 ms 的不连续（跳帧或 NotDue）。所以是「宽滞回、少调整」：
//!   **上调一次到位，下调小步慢走**。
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
    /// 死区（帧）：取 max(1 block, 1 ptime)，由调用方算好传进来。
    ///
    /// 它不是"防抖"——它是**与分辨率匹配**的取值：小于一块的调整可能完全不生效。
    pub deadband_frames: u64,
    /// 连续多少个平静窗口后才允许下调。
    pub calm_windows: u32,
    /// 两次调整之间的最小间隔（ns）。
    pub cooldown_ns: u64,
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
    /// 预热结束，按观测直接定初值。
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
        Self {
            config,
            phase,
            target_frames,
        }
    }

    /// 当前目标（帧）。未启用时恒等于构造时给的值。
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
                self.target_frames = self.target_frames.max(needed);
                self.phase = Phase::Steady {
                    next_change_ns: now_ns.saturating_add(self.config.cooldown_ns),
                    calm: 0,
                };
                Some(Adjustment {
                    target_frames: self.target_frames,
                    reason: Reason::Startup,
                    at_ns: now_ns,
                })
            }
            Phase::Steady {
                next_change_ns,
                calm,
            } => {
                let deadband = self.config.deadband_frames;
                let mut calm = calm;

                // 上调：一次到位。每次调整都是一次可听事件，分多步只会堆事件。
                if needed > self.target_frames.saturating_add(deadband) {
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
                if needed.saturating_add(deadband) < self.target_frames {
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

    /// 观测需要的目标：迟到上界按块向上取整 + 死区，再夹到 [min, max]、块对齐。
    fn needed_frames(&self, window: ProbeWindow, block_frames: u64, block_ns: u64) -> u64 {
        let lateness_ns = window.max_ns.max(0) as u64;
        let blocks = ceil_div(lateness_ns, block_ns);
        let raw = blocks
            .saturating_mul(block_frames)
            .saturating_add(self.config.deadband_frames);
        let aligned = raw / block_frames * block_frames;
        aligned.clamp(self.config.min_frames, self.config.max_frames)
    }
}

fn ceil_div(value: u64, divisor: u64) -> u64 {
    value / divisor + u64::from(!value.is_multiple_of(divisor))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
