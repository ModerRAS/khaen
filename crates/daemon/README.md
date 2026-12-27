# khaen-daemon

控制面可执行 `khaen-daemon`（目录 `crates/daemon`）：REST API + 内嵌 WebUI、校准/求解/应用 job 编排、状态持久化；不跑实时音频线程，经 UNIX socket 与 rt-host 通信。

## 用法
- 由部署脚本/服务启动（见 [docs/DEPLOY.md](../../docs/DEPLOY.md)）；环境变量（`KHAEN_BIND` / `KHAEN_PORT` / `KHAEN_RT_TARGET` 等）见 `src/main.rs` 与 `src/host_link.rs` 头注释。
- HTTP API 契约见 [docs/API.md](../../docs/API.md)；主机控制协议见 [docs/CONTRACTS.md](../../docs/CONTRACTS.md)；接入状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-daemon --offline`