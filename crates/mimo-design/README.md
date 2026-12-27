# khaen-mimo-design

低频 MIMO FIR 设计库：求解器、测量质量门、authority 权重与安全限幅。

> 实现状态与适用范围（含对仿真/合成输入的约束）以 `src/lib.rs` 头注释为准。

## 用法
- 库 crate：被 calibration、cal-tools 依赖；无 bin。
- 接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-mimo-design --offline`