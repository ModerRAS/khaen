# khaen-admm-design

带时域支撑约束的 MIMO 低频 FIR 设计（ADMM 分裂）：频域闭式 x 更新 + 时域 z/u 更新；目标函数与 `khaen-mimo-controller::design` 逐项相同，只多一条时域支撑约束（L 不小于 N 时应复现闭式解）。

## 状态与用法
> **离线研究库：未接入任何可执行文件或产品链路**（接线见 [docs/CRATES.md](../../docs/CRATES.md)）；不是废弃模块。
- 库 crate + example `admm-parity`：`cargo run --release -p khaen-admm-design --example admm-parity`。
- 依赖 `khaen-metrics`、`khaen-mimo-controller`；推导与半谱约定见 `src/lib.rs` 头注释。

## 测试
- `cargo test -p khaen-admm-design --offline`