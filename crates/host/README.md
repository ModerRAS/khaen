# khaen-host

主机侧库：块引擎、单设备所有权、SPSC 传输与后端接口；不含控制协议与 daemon。`BlockEngine::run_block` 与 `AudioBackend::capture/playout` 在实时路径上不得分配、加锁或做 IO。

## 用法
- 库 crate：被 daemon、rt-host 依赖（测试另有 calibration / plan-builder 的 dev 依赖）。
- examples 见 `crates/host/examples/`（如 `plan-check`、`plan_admit`、`plan_bench`、`aes67_bus_self_test`）。
- 设计与实时约束见 [docs/DESIGN.md](../../docs/DESIGN.md)、[docs/CONTRACTS.md](../../docs/CONTRACTS.md)。
- 接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-host --offline`