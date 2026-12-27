# khaen-mimo-joint

联合求解 + 每路预算约束的低频支援设计器：以 5 源 × 5 喇叭的完整滤波器矩阵为未知量，把每只喇叭的复合输出峰值作为硬预算。纯计算库（无 IO、无设备、无日志），可被测量工具与运行时复用。

## 用法
- 库 crate：被 `khaen-sound-lab` 依赖，因此只经 `khaen dev sound` 可达；无 bin。
- examples：`alloc_compare`、`bottleneck`、`robustness`；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-mimo-joint --offline`