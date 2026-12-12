//! fixture：干净的 RT 模块——只依赖 RT 模块与 std（deps 必须 PASS）。

use std::time::Instant;

use crate::rt_helper::Helper;

pub fn touch() -> Instant {
    let _ = Helper { id: 1 };
    Instant::now()
}
