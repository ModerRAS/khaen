# CLI —— `khaen` 统一入口

> 状态：`status` / `doctor` / `volume` 已实现（直连 rt-host 控制 socket 与 daemon `/healthz`）；
> `project` / `measure` / `solve` / `apply` 为占位（退出码 4，不假装成功）；
> `khaen dev sound` 已接入口（子命令与参数与 `khaen-sound` 逐字一致）。
> 目标机上的实测 **NOT_RUN**（本机是 Windows 开发机，没有 rt-host 控制 socket）。

## 1. 硬规则：发布件只有三个可执行文件

`/opt/khaen/current/bin` 里**只允许**这三个文件（用户 2026-12-13 裁决，T98-01）：

| 可执行 | 角色 |
| --- | --- |
| `khaen` | 统一入口（本文件描述的 CLI） |
| `khaen-daemon` | 控制面（REST/WebUI） |
| `khaen-rt-host` | 数据面（AES67 → 方案图 → ALSA） |

其余一切研发期工具（`khaen-sound`、`khaen-analyze`、`khaen-cal-tools`、`khaen-sweep`、
`khaen-render`、`khaen-measure`、`khaen-closed-loop*`、`khaen-motu-cuemix`、`rt-check` …）
**在工作区里仍然可以 `cargo build`，但不再随发布件分发**。要用它们就走 `khaen dev …`。

三道闸门保证这条规则不靠自觉：

| 位置 | 检查 |
| --- | --- |
| `deploy/build-release.sh` | 只构建 `-p khaen-cli -p khaen-daemon -p khaen-rt-host`，并断言 release 目录里有且仅有这三个可执行 |
| `deploy/install.sh` | 校验 manifest 之后，断言包内 `bin/` 恰好是这三个文件 |
| `deploy/smoke-test.sh` | 设备侧断言 `KHAEN_BIN_DIR`（默认 `/opt/khaen/current/bin`）里恰好三个可执行（`KHAEN_REQUIRE_RELEASE=1` 时目录缺失也算失败） |

## 2. 产品命令（发布件对用户/运维的唯一界面）

| 命令 | 作用 | 真的做了什么 |
| --- | --- | --- |
| `khaen status [--json]` | 运行时状态 | 经 rt-host 控制 socket 发 `{"op":"status"}`；daemon `/healthz` 只用来回答「控制面还活着吗」。拿不到 rt-host 状态 → 退出码 1 |
| `khaen doctor [--json]` | 只读自检 | 平台、rt-host socket 连通性、daemon `/healthz`、`KHAEN_CONTROL_SOCKET`/`KHAEN_RT_SOCKET` 一致性、发布件目录是否混进研发工具。有 fail → 退出码 1 |
| `khaen volume [get] [--json]` | 读软件总音量 | rt-host `status` 的 `master_volume_db` / `requested` / `gain` / `program_mute`；缺字段一律 `null` + 说明 |
| `khaen volume set <dB> [--dry-run]` | 设软件总音量 | 校验 `[-60, 0] dB` → 发 `{"op":"master_volume","db":…}`，回执原样打印 |
| `khaen volume mute` / `unmute [--dry-run]` | 静音开关 | 发 `{"op":"mute","mute":true/false}`（即 `program_mute`） |
| `khaen project` | 占位 | **未实现**，退出码 4，打印缺什么 |
| `khaen measure` | 占位 | **未实现**（产品测量链路在 daemon 编排里，CLI 还没接） |
| `khaen solve` | 占位 | **未实现**（在 `/api/calibration/*`） |
| `khaen apply` | 占位 | **未实现**（prepare/commit/abort 还没转发） |

约定：

- **不编数**：拿不到的字段打印 `null` + 原因，不补 0；
- **不假成功**：连不上/被拒一律非 0；
- `--dry-run` 只打印将要发送的那一行 JSON，不碰控制面。

## 3. `dev` 命名空间（开发期工具，不用于用户环境）

`khaen dev …` 是**开发期工具**的入口，不是产品入口；它依赖的工具不随发布件分发。

```
khaen dev list                                     # 工具表 + 迁移状态
khaen dev sound <子命令> [参数…]                    # 出声/测量入口
khaen dev analyze|cal-tools|render|measure|motu|rt-check   # 未迁移占位（退出码 4，报出原可执行文件名）
```

### 3.1 `khaen dev sound` —— 子命令与参数与 `khaen-sound` **逐字一致**

工作区 `AGENTS.md` §5.1 的出声四步按这些名字写死，所以**不许改名、不许加新参数**：

```
khaen dev sound gate                                     # 问权限：0=允许 / 3=拒绝（无参数）
khaen dev sound inspect <WAV>                            # 看文件响多久、最长连续几秒（不播放）
khaen dev sound play <WAV> [--device DEV] [--dry-run]    # 干跑 / 真出声
khaen dev sound measure --wav <WAV> --out <DIR> --tag <NAME> [--lead] [--tail] [--gain-db] [--dry-run]
```

实现方式（两条路，行为对调用方一致）：

1. **转发**：同目录或 `PATH` 上有 `khaen-sound` 时，argv 逐字交给它（stdio 继承、退出码原样返回）。
   因此 `gate` 的审计行、`play` 的电平上限、`measure` 的产物都与旧工具完全一致。
2. **兜底**（发布件不带 `khaen-sound` 时）：`gate` / `inspect` 用 `khaen_sound` 库的同一套判定
   （闸门常量、WAV 包络），`gate` 照写审计行；`play` / `measure` 要开播放设备、必须过原工具的
   闸门与审计，**CLI 还没等价实现** → 如实报「未迁移」并返回 4。

出声四步照旧：`gate`（0 才继续）→ `play --dry-run` → 限时真出声（单次连续 ≤10 分钟）→
立刻恢复静音（`khaen volume mute` 或向控制 socket 发 `{"op":"mute","mute":true}`）。

## 4. 退出码

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功 |
| 1 | 运行失败（连不上控制通道、契约不符、自检有失败项） |
| 2 | 用法错误（未知子命令、参数不认识、`volume set` 越界） |
| 3 | 出声闸门拒绝（`khaen dev sound gate`，与 `khaen-sound gate` 一致） |
| 4 | 未实现（产品占位命令、未迁移的 dev 工具或 `dev sound` 子命令） |

## 5. 环境变量

| 变量 | 用在哪 | 默认 |
| --- | --- | --- |
| `KHAEN_CONTROL_SOCKET` | rt-host 侧的控制 socket 路径（CLI 优先读它） | `/run/khaen/rt-host.sock` |
| `KHAEN_RT_SOCKET` | daemon 侧的同一条 socket（CLI 在缺前者时读它） | 同上 |
| `KHAEN_DAEMON_URL` | daemon 基地址（只用于 `/healthz` 探活） | `http://127.0.0.1:8730` |
| `KHAEN_SOUND_AUDIT` | `dev sound` 的出声审计日志 | `/var/lib/khaen-sound/audit.jsonl` |
| `KHAEN_BUILD_VERSION` | 构建期版本注入（`deploy/build-release.sh` 设置） | 未注入时 `--version` 明说 |

## 6. 为什么这样做（方案理由）

- **背景**：发布件里混着一堆测试工具（`khaen-sound`、`khaen-sweep`、`khaen-cal-*`、`khaen-render*`…），
  用户要求入口统一、产品里不许出现测试工具。
- **备选方案（否掉）**：① 保留这些二进制、只在文档里标注「别用」——靠自觉，2026-12-09 的出声事故
  就是靠自觉失效；② 直接删 crate / 删 bin——开发期能力一起没了，测试与测量没法做。
- **选择**：新建薄客户端 `khaen`（`crates/cli`），产品命令直连既有控制面；研发期工具收进
  `khaen dev` 命名空间，发布件只装三个可执行。
- **代价/边界**：`khaen` 不复制业务逻辑（rt-host/daemon 仍是唯一事实源），因此控制面不可用时它
  只能报不可用；`dev sound` 的真播放仍依赖原工具（迁移未完成，见下）。
- **违背信号**：发布件里又出现第三个以上的可执行；产品命令开始自己编数值；`dev sound` 改名或加参数。

## 7. 还没做的

- `khaen dev sound play` / `measure` 的**真播放**还没迁移（现在转发给 `khaen-sound`；发布件不带它时退出码 4）。
- 产品命令 `project` / `measure` / `solve` / `apply` 仍是占位（退出码 4）。
- `khaen dev` 下其余工具（`analyze` / `cal-tools` / `render` / `measure` / `motu` / `rt-check`）未迁移。
- 设备上（N150）的 `khaen status` / `doctor` / `dev sound gate` 实测 **NOT_RUN**。
