# xtask

`cargo xtask` 的构建辅助（纯 Rust、无第三方依赖）：把「先 pnpm build 再 cargo build」的硬顺序固化成命令，另含版本核对。

## 用法
- `cargo xtask ui`：安装前端依赖并构建 `webui/dist`。
- `cargo xtask ui-check`：在临时目录构建并与 `webui/dist` 逐字节比对，不写仓库。
- `cargo xtask versions`：打印 webui 与 workspace 版本（`--strict` 不一致时失败）。
- `cargo xtask check`：fmt --check + clippy -D warnings + test + ui-check。
- `cargo xtask build`：ui + cargo build --release。
- 不属运行期工具，不随发布件分发；接线见 [docs/CRATES.md](../docs/CRATES.md)。