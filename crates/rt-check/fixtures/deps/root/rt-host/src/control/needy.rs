//! fixture：RT 模块用 use super::ControlThing 命中父模块 control/mod.rs（[exclude]）。

use super::ControlThing;

pub fn needs() -> ControlThing {
    ControlThing
}
