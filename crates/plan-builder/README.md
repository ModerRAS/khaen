# khaen-plan-builder

方案组装：把设计/校准输出（布局、分频、矩阵、post_fir、保护、路由）拼成 plan ABI v3/v4；公共入口 `PlanBuilder`，`build` fail-closed 校验，`build_bytes` 返回可直接落盘的字节。

## 用法
- 库 crate：被 calibration、daemon 依赖；example `mixed_phase_plan`。
- ABI 字段见 [docs/CONTRACTS.md](../../docs/CONTRACTS.md)；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-plan-builder --offline`