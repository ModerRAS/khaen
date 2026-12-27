# khaen-modal-design

模态 MIMO 设计：测量摄取、公共时基、目标、求解、正则化、验证与逐路径系数 artifact；纯离线设计工具。

## 用法
- 库 crate：被 calibration、cal-tools 依赖；无 bin。
- examples 与说明见 `src/lib.rs` 头注释；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-modal-design --offline`