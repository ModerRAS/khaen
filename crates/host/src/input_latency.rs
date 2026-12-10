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
}

impl AdaptiveLatency {
    /// 默认状态：关闭。不分配、不决策、不改变任何行为。
    pub fn disabled() -> Self {
        Self { controller: None }
    }

    /// 显式开启（只有配置说了才走这里）。
    pub fn enabled(config: ControllerConfig, target_frames: u64) -> Self {
        Self {
            controller: Some(Controller::new(config, target_frames)),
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

    /// 吃一个窗口，必要时产出一条决策。**不应用**——应用由调用方在块边界做。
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
}
