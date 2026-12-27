# khaen-sound-lab

低频支援实验链路（lab）：设计、激励、被控对象、校验与版本登记；纯计算与落盘，**永远不打开音频设备**（出声动作只由 `khaen-sound` 的闸门决定）。

## 用法
- 库 crate：被 `khaen-sound`（sound-tool）依赖；能力经 `khaen dev sound lab` 暴露。
- examples：`lane_id`、`lr4_chain_probe`、`plan_from_bench`、`sim_window`（`cargo run -p khaen-sound-lab --example <name>`）。
- 接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-sound-lab --offline`