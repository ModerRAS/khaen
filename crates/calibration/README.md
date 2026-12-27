# khaen-calibration

校准数学核心：去卷积、扫频时间轴、IR/RT60、PEQ/相位拟合、方案编译；纯离线数学与契约层。

## 用法
- 库 crate：被 daemon / rt-host / analyze / measure-tool / cal-tools 依赖。
- 另带工作区 bin `khaen-cal-job`（不属发布件三个可执行）；daemon 的校准 job 编排见 [docs/API.md](../../docs/API.md) §7。
- 接线状态见 [docs/CRATES.md](../../docs/CRATES.md)。

## 测试
- `cargo test -p khaen-calibration --offline`