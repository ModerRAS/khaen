# khaen-rt-host

实时数据面可执行 `khaen-rt-host`（目录 `crates/rt-host`）：AES67 RTP 输入 → 方案图 → ALSA `S24_3LE` 播放；独占音频设备；控制 socket 一行一个 JSON op（status / mute / prepare / commit / …）。

## 用法
- 发布件可执行之一，由部署服务启动；方案文件路径 `KHAEN_PLAN` 等见 `src/main.rs` 头注释。
- 控制协议见 [docs/CONTRACTS.md](../../docs/CONTRACTS.md)；产品命令与运维边界见 [docs/CLI.md](../../docs/CLI.md) §1–§2；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-rt-host --offline`