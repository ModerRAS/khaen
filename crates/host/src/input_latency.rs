//! 生产链自适应延迟适配器（**默认关闭**）。
//!
//! 决策逻辑只有一份，住在 `khaen-aoip-aes67::latency`（纯逻辑、无 IO、零依赖）；
//! 本模块只做两件事：
//! 1. 把本 crate 的 [`crate::input_probe::ProbeWindow`] 转成控制器认识的那个窗口类型；
//! 2. 把控制器挡在一个可选值后面 —— **`disabled()` 时一次都不会被调用**。
//!
//! 为什么控制器不住在这里：`khaen-host` 依赖 `khaen-asrc`，控制器若长在这里，
//! 将来很容易顺手去改 ASRC 的 `target_fill`，两个回路就会抢同一个水位。
//! 放在零依赖的 crate 里，那条约束由依赖方向保证。

use khaen_aoip_aes67::latency::{Adjustment, Controller, ControllerConfig};

/// 生产链的自适应延迟（默认就是 disabled，即「固定 4 ms、每路自锚」不变）。
pub struct AdaptiveLatency {
    controller: Option<Controller>,
    /// 两次决策之间允许的最小间隔（ns）。默认 1 s。
    min_interval_ns: u64,
    /// 下一次允许决策的时刻（ns；0 = 从未决策过）。
    next_allowed_ns: u64,
}

impl AdaptiveLatency {
    /// 默认状态：关闭。不分配、不决策、不改变任何行为。
    pub fn disabled() -> Self {
        Self {
            controller: None,
            min_interval_ns: 1_000_000_000,
            next_allowed_ns: 0,
        }
    }

    /// 显式开启（只有配置说了才走这里）。
    pub fn enabled(config: ControllerConfig, target_frames: u64) -> Self {
        Self {
            controller: Some(Controller::new(config, target_frames)),
            min_interval_ns: 1_000_000_000,
            next_allowed_ns: 0,
        }
    }

    /// 是否在跑自适应（状态出口用）。
    pub fn is_enabled(&self) -> bool {
        self.controller.is_some()
    }

    /// 当前目标延迟（帧）。关闭时返回传入的固定值由调用方决定，这里只报控制器视角。
    pub fn target_frames(&self) -> Option<u64> {
        self.controller.as_ref().map(Controller::target_frames)
    }

    /// 是否仍在启动预热（窗口内只测量、不决策）。
    pub fn is_starting(&self) -> bool {
        self.controller
            .as_ref()
            .is_some_and(Controller::is_starting)
    }

    /// 设置两次决策之间的最小间隔（ns）。生产上建议 1 s：setpoint 换了要让 PI 环先收敛，
    /// 不允许两次调整叠在一起（叠加会让环一直追一个移动的目标）。
    pub fn set_min_interval_ns(&mut self, min_interval_ns: u64) {
        self.min_interval_ns = min_interval_ns.max(1);
    }

    /// 带限速的 poll：距上次决策不足 `min_interval_ns` 时直接返回 None。
    ///
    /// 这是调用方唯一需要的入口——限速逻辑放在这里，而不是让每个调用方各写一遍。
    pub fn poll_limited(
        &mut self,
        window: Option<crate::input_probe::ProbeWindow>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> Option<Adjustment> {
        if self.next_allowed_ns != 0 && now_ns < self.next_allowed_ns {
            return None;
        }
        let decision = self.poll(window, now_ns, block_frames, block_ns)?;
        self.next_allowed_ns = now_ns.saturating_add(self.min_interval_ns);
        Some(decision)
    }

    /// 一步到位：限速决策 → 把新目标交给调用方，**调用方不需要知道决策结构**。
    ///
    /// 返回是否真的发生了一次调整（用于计数/日志，不参与控制）。
    /// `apply` 只在有决策时被调用一次；没有决策时一次都不调，因此 `disabled` 下
    /// 连回调都不会触发。
    pub fn poll_and_apply<F: FnOnce(u64)>(
        &mut self,
        window: Option<crate::input_probe::ProbeWindow>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
        apply: F,
    ) -> bool {
        match self.poll_limited(window, now_ns, block_frames, block_ns) {
            Some(decision) => {
                apply(decision.target_frames);
                true
            }
            None => false,
        }
    }

    /// 吃一个窗口，实必要时产出一条决策。**不应用**——应用由调用方在块边界做。
    pub fn poll(
        &mut self,
        window: Option<crate::input_probe::ProbeWindow>,
        now_ns: u64,
        block_frames: u64,
        block_ns: u64,
    ) -> Option<Adjustment> {
        let controller = self.controller.as_mut()?;
        controller.observe(window.map(convert), now_ns, block_frames, block_ns)
    }
}

fn convert(window: crate::input_probe::ProbeWindow) -> khaen_aoip_aes67::jitter::ProbeWindow {
    khaen_aoip_aes67::jitter::ProbeWindow {
        min_ns: window.min_ns,
        max_ns: window.max_ns,
        samples: window.samples,
    }
}

/// 状态出口（给 status JSON / 界面用）。字段名与 `input_buffers` 契约一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaptiveStatus {
    /// `fixed` | `adaptive`
    pub mode: &'static str,
    /// `default` | `config`（让用户知道这个值是他设的还是默认的）
    pub mode_source: &'static str,
    /// 当前目标延迟（帧）。关闭时为调用方给的固定值。
    pub target_frames: u64,
    /// 是否仍在启动预热（界面显示「预热中」）。
    pub starting: bool,
}

impl AdaptiveLatency {
    /// 出状态。关闭时 `mode = "fixed"`、`mode_source = "default"`、`starting = false`。
    pub fn status(&self, fixed_frames: u64) -> AdaptiveStatus {
        match &self.controller {
            None => AdaptiveStatus {
                mode: "fixed",
                mode_source: "default",
                target_frames: fixed_frames,
                starting: false,
            },
            Some(controller) => AdaptiveStatus {
                mode: "adaptive",
                mode_source: "config",
                target_frames: controller.target_frames(),
                starting: controller.is_starting(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_and_never_decides() {
        let mut adaptive = AdaptiveLatency::disabled();
        assert!(!adaptive.is_enabled());
        assert_eq!(adaptive.target_frames(), None);
        assert!(!adaptive.is_starting());
        // 关闭时即使喂窗口也不产出决策。
        let window = crate::input_probe::ProbeWindow {
            min_ns: 0,
            max_ns: 50_000_000,
            samples: 4800,
        };
        assert!(adaptive
            .poll(Some(window), 10_000_000_000, 128, 2_666_666)
            .is_none());
    }

    #[test]
    fn enabled_controller_starts_in_warmup() {
        let config = ControllerConfig {
            enabled: true,
            ..ControllerConfig::default()
        };
        let mut adaptive = AdaptiveLatency::enabled(config, 192);
        assert!(adaptive.is_enabled());
        assert_eq!(adaptive.target_frames(), Some(192));
        assert!(adaptive.is_starting(), "frame 0 之后仍在预热窗口内");
        // 预热期内即便迟到很多也不决策。
        let window = crate::input_probe::ProbeWindow {
            min_ns: 0,
            max_ns: 80_000_000,
            samples: 4800,
        };
        assert!(adaptive
            .poll(Some(window), 1_000_000, 128, 2_666_666)
            .is_none());
    }
    /// 限速是最后一个安全属性：同一秒内最多一次调整，关闭时回调一次都不触发。
    #[test]
    fn poll_and_apply_is_rate_limited_and_silent_when_disabled() {
        let window = crate::input_probe::ProbeWindow {
            min_ns: 0,
            max_ns: 100_000_000,
            samples: 9600,
        };

        let mut disabled = AdaptiveLatency::disabled();
        let mut applied = 0usize;
        let fired = disabled.poll_and_apply(Some(window), 1_000_000_000, 128, 2_666_666, |_| {
            applied += 1
        });
        assert!(!fired);
        assert_eq!(applied, 0);

        let mut config = ControllerConfig {
            enabled: true,
            startup_ns: 0,
            deadband_frames: 1,
            cooldown_ns: 0,
            min_frames: 0,
            ..ControllerConfig::default()
        };
        config.calm_windows = 1;
        let mut adaptive = AdaptiveLatency::enabled(config, 192);
        adaptive.set_min_interval_ns(1_000_000_000);

        let mut calls = 0usize;
        let _ =
            adaptive.poll_and_apply(Some(window), 1_000_000_000, 128, 2_666_666, |_| calls += 1);
        let _ =
            adaptive.poll_and_apply(Some(window), 1_000_000_001, 128, 2_666_666, |_| calls += 1);
        assert!(calls <= 1, "同一秒内最多一次调整，实际 {calls}");
    }
}
