# khaen-rt-check（可执行 `rt-check`）

离线 RT 契约检查：ABI 布局、`forbid` 禁止调用、`drop-audit` 析构审计、`coverage` RT 模块清单覆盖、`deps` 依赖方向。已接入 CI（`RT contract checks` 步骤）。

## 用法
- CI 与常规：`cargo run -q -p khaen-rt-check -- <子命令>`（子命令与规则见 `src/lib.rs` 头注释）。
- 也可 `khaen dev rt-check …`（同一库入口）。
- 历史与边界（PASS ≠ 逐行检查过 RT 路径）见 [docs/OBSOLETE.md](../../docs/OBSOLETE.md) §4；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-rt-check --offline`