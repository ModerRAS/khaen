# khaen-budget

增益预算受限的低频校正（离线）：平滑目标曲线、最小/线性相位 FIR 实现、晚到能量与平坦度评估；带限用 8193 抽头时域 FIR 线性卷积。

## 状态与用法
> **离线研究库：未接入任何可执行文件或产品链路**（接线见 [docs/CRATES.md](../../docs/CRATES.md)）；不是废弃模块。
- 库 crate + example `budget-parity`：`cargo run --release -p khaen-budget --example budget-parity`。
- 口径表与「为什么不用频域矩形窗」见 `src/lib.rs` 头注释；相关算法线索引见 [docs/algorithms/README.md](../../docs/algorithms/README.md)。

## 测试
- `cargo test -p khaen-budget --offline`