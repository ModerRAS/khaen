//! fixture：RT 模块引用了控制面模块（deps 必须 FAIL C-DEP）。

use crate::control_thing::ControlThing;

pub fn bad() -> ControlThing {
    ControlThing
}
