# khaen-designer

FIR 滤波器工具箱：线性相位 / 最小相位 / 砖墙 / 变迹 / 分频 / 目标导入；纯数学设计器（无 I/O、无硬件、无仓库外路径依赖）。

## 用法
- 库 crate：被 calibration、modal-design、cal-tools、daemon 等依赖。
- 部分旧模块已标 OBSOLETE（`#[deprecated]`），现状与删除条件见 [docs/OBSOLETE.md](../../docs/OBSOLETE.md)。
- examples：`mixed_phase_design`、`mixed_phase_auto_target`（`cargo run -p khaen-designer --example <name>`）。
- 接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-designer --offline`