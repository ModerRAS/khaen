# khaen-mimo-controller

低频 MIMO 控制器设计（离线）：l×1 MIMO、逐频点闭式解、增益上限 λ 扫描、FIR 实现、留出点协议；问题形式照 Brännmark/Bahne/Ahlén, IEEE TASLP 21(6):1201-1216, 2013。是其它实验设计器（td-design / admm-design / budget）的共同参考与词汇来源。

## 状态与用法
> **离线研究库：未接入任何可执行文件或产品链路**（接线见 [docs/CRATES.md](../../docs/CRATES.md)）；不是废弃模块。
- 库 crate + example `mimo-parity`：`cargo run --release -p khaen-mimo-controller --example mimo-parity`。
- 依赖 `khaen-metrics`；公式与口径见 `src/lib.rs` 头注释。

## 测试
- `cargo test -p khaen-mimo-controller --offline`