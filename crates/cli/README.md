# khaen-cli（可执行 `khaen`）

统一入口：薄客户端 + 运维入口。产品命令（`status` / `doctor` / `volume` 等）把动作翻译成对 rt-host 控制 socket 的一行 JSON；`khaen dev …` 是开发期工具命名空间；`khaen measure` / 隐藏子命令 `khaen measure-worker` 编排产品测量。不碰声卡、不做 DSP。

## 用法
- 发布件 `khaen`；命令、退出码与边界逐条见 [docs/CLI.md](../../docs/CLI.md)。
- 开发期工具清单与迁移状态：`khaen dev list`；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-cli --offline`