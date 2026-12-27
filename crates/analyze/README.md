# khaen-analyze
离线分析工具链（包名 `khaen-analyze`，目录 `crates/analyze`）：WAV 频谱（Welch → 1/3 oct）、短时包络与掉音检测、逐带 SNR、两段录音相对频带电平对比。纯 Rust、只读 WAV、只写 JSON，确定性输出，不碰设备。

## 用法
- `khaen dev analyze <spectrum|envelope|compare|band-snr> …`（与独立 bin `khaen-analyze` 同实现）。
- 子命令参数与输出字段见 [docs/ANALYSIS.md](../../docs/ANALYSIS.md)；接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-analyze --offline`