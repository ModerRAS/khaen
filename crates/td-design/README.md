# khaen-td-design

时域参数化 MIMO 低频控制器设计（离线）：控制器直接写成每路 L 个时域 FIR 抽头，时域长度是参数化本身而不是事后约束；目标/权重/正则词汇与 `khaen-mimo-controller::design` 一致（L 等于 FFT 长度时应收敛到闭式解）。

## 状态与用法
> **离线研究库：未接入任何可执行文件或产品链路**（接线见 [docs/CRATES.md](../../docs/CRATES.md)）；不是废弃模块，是纯 numpy/scipy 原型的 Rust 重写。
- 库 crate + example `td-parity`：`cargo run --release -p khaen-td-design --example td-parity`（与参考实现对照）。
- 问题形式、半谱 DC/Nyquist 因子与梯度约定见 `src/lib.rs` 头注释。

## 测试
- `cargo test -p khaen-td-design --offline`