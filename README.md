# khaen

实时音频处理栈：内容 → 编译好的方案 → 校准后的输出。

发布件里只有三个可执行：`khaen`（统一入口与运维）、`khaen-daemon`（控制面 REST/WebUI）、`khaen-rt-host`（实时数据面）。

## 文档

| 文档 | 内容 |
| --- | --- |
| [crate 总览与接线状态](docs/CRATES.md) | 30 个 workspace crate 各自干什么、被谁用、哪些没有任何可执行文件引用；改代码前先看它 |
| [设计说明](docs/DESIGN.md) | 目标与约束、分层与链序、契约索引、重写启动时的迁移清单与里程碑 |
| [契约](docs/CONTRACTS.md) | 方案文件 ABI v3/v4、主机控制协议、校准产物 manifest |
| [CLI](docs/CLI.md) | `khaen` 统一入口：产品命令、`khaen dev` 开发期工具、隐藏子命令、退出码与机器检查 |
| [daemon HTTP API](docs/API.md) | 前端（webui）与后端（daemon）之间的唯一 API 约定 |
| [部署](docs/DEPLOY.md) | N150 只允许的三类落盘、安装与回滚 |
| [部署门禁](docs/DEPLOY-GATE.md) | D-042：每一条低级错误由哪条机器检查兜住，怎么跑 |
| [发版](docs/RELEASE.md) | `deploy/release.sh` 一条命令发版流水线 |
| [单点闭环复测](docs/CLOSED-LOOP.md) | 校准产物的闭环复测协议与现场手册（判据、证据、回滚） |
| [PTP](docs/PTP.md) | linuxptp 从钟接入与 daemon 状态上报 |
| [扬声器映射](docs/SPEAKER-MAPPING.md) | 输出通道角色与布局 profile 设计（草案） |
| [离线分析](docs/ANALYSIS.md) | `khaen-analyze`：频谱 / 包络 / band-snr / 对比 |
| [废弃实现总表](docs/OBSOLETE.md) | 模块级 OBSOLETE 表：为什么废弃、谁取代、删除条件、复核命令 |
| [算法索引](docs/algorithms/README.md) | 校准 / 模态均衡 / MIMO / 分频算法线的状态与证据索引 |

## 开发与门禁

- 仓库内工作协议见 [AGENTS.md](AGENTS.md)（写范围、提交纪律、门禁、架构约束）。
- 本地检查：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`；或一条 `cargo xtask check`。
- crate 增删 / 接线变化后跑 `python3 tools/check_crates_docs.py`：核对 [docs/CRATES.md](docs/CRATES.md) 的分类与链接（CI 也会跑）。

- 许可证：GPL-3.0（见 [LICENSE](LICENSE)）。

> 重写中。v1 实现保留在分支 `legacy/pre-rewrite`。