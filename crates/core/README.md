# khaen-core

khaen 的核心库：方案文件格式（ABI v3/v4 容器）、实时类型与卷积/分频内核。内核层保持零第三方依赖。

## 用法
- 库 crate（无 bin）：被 host、calibration、daemon、rt-host 等上层依赖，不单独运行。
- 方案文件 ABI 见 [docs/CONTRACTS.md](../../docs/CONTRACTS.md)；分层与实时约束见 [docs/DESIGN.md](../../docs/DESIGN.md)。
- 接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-core --offline`