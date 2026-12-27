# khaen-metrics

低频 MIMO 评估指标的统一口径（离线，纯函数，不打印、不读文件）：band / EDC / envelope / FFT / peakdip / preringing / spread / tail。

## 状态与用法
> **离线研究库：未接入任何可执行文件或产品链路**（接线见 [docs/CRATES.md](../../docs/CRATES.md)）；不是废弃模块。
- 库 crate：只被离线研究 crate（td-design / admm-design / budget / mimo-controller）依赖；无 bin、无示例。
- 口径与 Python 参考实现的对齐说明见 `src/lib.rs` 头注释与各函数注释。

## 测试
- `cargo test -p khaen-metrics --offline`