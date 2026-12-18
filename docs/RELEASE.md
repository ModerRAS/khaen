# 发版（一条命令）：`deploy/release.sh`

> 依据：决策 **D-042「部署门禁：把"低级错误"变成机器检查，红则不许部署」**。
> 本文件说明：这条命令做什么、每个参数什么语义、失败时怎么办、哪些已在本机跑过、哪些还是 NOT_RUN。
> 门禁三段的分工见 `docs/DEPLOY-GATE.md`；本文件只讲**发版这一条流水线**。

## 1. 一句话

```bash
bash deploy/release.sh --bump patch
```

一条命令走完「前置检查 → bump 版本 → 提交+tag → push → **等 CI 两个 run 都绿** → 下载发布件 → 装机 →
重启数据面 → 跑部署门禁 → 一行总结」。**任一步失败即停**，并打印「下一步怎么办」。
它不会自动重试、不会 `--force`、不会 amend 已推提交。

## 2. 为什么要有它（实测踩过的低级错误 → 现在的机器判据）

| # | 曾经的低级错误（实测） | 当时为什么没拦住 | 现在的机器判据（第几步） |
| --- | --- | --- | --- |
| 1 | **CI 还没绿就发版**：tag 推上去后 `ci` job 红了（Linux 上 `-D dead_code`），`release` job 照样成功并发布了发布件（2026-12-13） | 「等 ci 绿」是人肉步骤；`ci` 与 `release` 是两个独立 workflow，谁也不会等谁 | **第 6 步**：按这次 commit 找 `ci.yml` 与 `release.yml` 两个 run，**两个都 `success`** 才继续；任一失败打印失败 job + `gh run view <id> --log-failed`；超时（默认 40 分钟）也退出非零。**失败时绝不下载、不装机、不跑门禁** |
| 2 | **装了新版、跑的还是旧版**：忘了 `systemctl restart khaen-rt-host`（2026-11-26 踩过） | `install.sh` 只重启控制面 `khaen-daemon`；数据面是独立 unit，进程镜像不会自己变 | **第 8 步**：固定 `install → systemctl restart khaen-rt-host → 等 8 s → readlink /proc/<pid>/exe`，exe 必须等于 `releases/<版本>/bin/khaen-rt-host`，否则判红并打印实测 exe |
| 3 | **用户没声音**：rt-host 重启后 fail-closed 静音，没人处理 | 手工流程里「恢复静音」只是口头约定 | **第 8 步**：打印 `program_mute` 实测值并给提示/人工命令。**默认不解除静音**（解除静音是出声前置动作，需要出声窗口与许可，见工作区 AGENTS §5.1）；只有显式 `--unmute` 才做，并先打印许可提示 |
| 4 | 改了 `Cargo.toml` 版本却忘了 `Cargo.lock` | `cargo check` 不加 `--locked` 时 Cargo 会自动改锁文件，看不出漏 | **第 3 步**：`cargo update --workspace --offline` 只刷新 workspace 成员，然后 **`cargo check --workspace --locked --offline`**（`--locked` 才是判据） |
| 5 | tag 与 `Cargo.toml` 版本不一致 / 重打已存在的 tag | 靠人记 | **第 3 步**：版本必须递增、tag 必须以 `v` 开头且版本部分等于目标版本；tag 已存在时只有「已指向 HEAD 且 Cargo.toml 已是目标版本（续跑）」才放行。**已推的 tag 永不删/改** |
| 6 | **本机 `webui/dist` 旧构建让门禁假红**（0.2.68 实测）：前端只改注释也会改 Vue scope id 与 asset 名；旧 dist 被门禁当权威参考件，正确 CI 发布件被判 PASS18/FAIL2 | `dist` 是 ignored 构建产物，git 干净 + HEAD 一致仍不代表它是最新 | **第 1 步**：源码比 `webui/dist/index.html` 新时自动 `pnpm build` 重建（dry-run 只打印）；`verify-deploy.sh` 直跑时把过期参考件降级 WARN，设备侧仍用第 5b 项硬判据 |

## 3. 用法

### 3.1 先看计划（不联网、不写文件、不连设备）

```bash
bash deploy/release.sh --bump patch --dry-run
```

### 3.2 真发版

```bash
# 凭据只从环境变量读：不落盘、不进 argv（verify-deploy.sh 从 stdin 喂给 curl）
export KHAEN_DEPLOY_PASSWORD='<设备管理员密码>'
printf 'khaen 0.2.27\n\n- 修复：…\n' > /tmp/notes-0.2.27.md
bash deploy/release.sh --bump patch --notes /tmp/notes-0.2.27.md
```

### 3.3 参数

| 参数 | 说明 |
| --- | --- |
| `--version X.Y.Z` | 目标版本（不带 v）。**与 `--bump` 二选一**。必须严格大于当前版本 |
| `--bump patch/minor/major` | 按当前版本递增：`0.2.26→0.2.27` / `→0.3.0` / `→1.0.0` |
| `--notes <file>` | annotated tag 的说明文件（`git tag -a -F`）。不给则用默认一行「khaen X.Y.Z」 |
| `--tag <vX.Y.Z>` | 覆盖 tag 名。必须以 `v` 开头（`release.yml` 只在 `v*` tag 上触发），版本部分必须等于目标版本 |
| `--ssh <user@host>` | 设备 SSH 目标（默认 `root@192.168.63.222`；BatchMode，先配好密钥/known_hosts） |
| `--base-url <url>` | daemon HTTP 基址（默认 `http://192.168.63.222`） |
| `--arch <x86_64/aarch64>` | 下载哪个架构的发布件（默认 `x86_64`；设备 N150 是 x86_64） |
| `--device-root <dir>` | 设备安装根（默认 `/opt/khaen`，与 `install.sh` / `verify-deploy.sh` 一致） |
| `--remote-tmp <dir>` | 设备侧上传目录（默认 `/tmp`） |
| `--unit <name>` | 数据面 unit（默认 `khaen-rt-host`） |
| `--out-dir <dir>` | 发布件下载目录（默认 `dist/release/<tag>`，已被 `.gitignore`） |
| `--wait-seconds <s>` | `systemctl restart` 之后等多久再核 exe（默认 8） |
| `--ci-timeout <s>` | 等 CI 的总超时（默认 3600 s = 60 分钟；2026-12-18 实测 CI 43m30s，原 40 分钟默认值会误超时） |
| `--unmute` | **显式**解除静音（默认不做）。先打印「出声前置动作需许可」再做 |
| `--dry-run` | 只打印将要执行的命令与顺序：不写任何文件、不联网、不连设备、不跑 cargo/gh |
| `--self-test` | 不联网/不连设备，自检纯函数与设备脚本形状（65 条断言，可进 CI） |
| `--help, -h` | 用法 |

环境变量：

| 变量 | 说明 |
| --- | --- |
| `KHAEN_DEPLOY_PASSWORD` | 设备管理员密码。只被第 9 步的 `deploy/verify-deploy.sh` 使用（从 stdin 喂 curl，不进 argv/ps）。本脚本只检查它是否为空，**不打印、不写文件、不进 argv**。不给也能发版，但门禁里依赖登录的两项会 SKIP（**SKIP 不是通过**，必须写进交接） |
| `KHAEN_RELEASE_GATE_SCRIPT` | 覆盖门禁脚本路径（默认同目录 `verify-deploy.sh`；**仅供测试**注入假门禁） |

### 3.4 退出码

| 退出码 | 含义 |
| --- | --- |
| `0` | 十步全过（门禁可能有 SKIP，必须逐条写进交接） |
| `1` | 某一步失败：cargo 红 / push 被拒 / CI 红或超时 / 下载或 sha 不符 / 设备侧失败 / 门禁红 |
| `2` | 用法或**前置条件**问题：参数错、缺依赖、工作树脏、分支不是 main、远端不同步、tag 已存在、门禁自己报 2 |

## 4. 十个步骤（每步失败就停）

| 步 | 做什么 | 失败了会打印什么 |
| --- | --- | --- |
| 1 前置检查 | 工作树干净（例外：`tools/khaen_lab/metrics.py`、`specs/`；仓库根的旧手工下载件只 WARN）/ 分支是 `main` / 本地 `main` == `origin/main`（real 模式先 `git fetch`）/ 有 `webui/dist` / 依赖齐全 / `gh auth status` 通过 | 逐条 `[BLOCK]` + 三条下一步（提交或移走改动 / `git switch main && git pull --rebase` / `cargo xtask ui`） |
| 2 预热检查 | `cargo check --workspace --locked --offline`（**改版本号之前**） | 「先把编译错误修好」「cargo check 不替代 CI：fmt/clippy/test/webui/E2E 在第 6 步的 CI 里」 |
| 3 bump 版本 | 只改 `Cargo.toml` 的 `[workspace.package] version` 一行（复核 diff 只有 ±1 行）→ `cargo update --workspace --offline` → `cargo check --workspace --locked --offline` | 版本不递增 / tag 冲突 / `cargo update` 失败 / `--locked` 失败（多为 lock 没跟上）/ Cargo.toml 改动不是单行 |
| 4 提交 + tag | `git add -- Cargo.toml Cargo.lock`；`git commit -m "release: 版本 X.Y.Z" -- Cargo.toml Cargo.lock`；`git tag -a vX.Y.Z -F <notes>`（复核 tag 是 annotated 且指向 HEAD） | 暂存区有别人的路径（多 agent 共享工作树）/ commit 失败 / tag 失败 / tag 不是 annotated |
| 5 推送 | `git push origin main`；`git push origin refs/tags/vX.Y.Z` | 「脚本**不会** `--force`：先 `git fetch && git status` 看清差异」/「不许删远端 tag：换新版本号」 |
| 6 等 CI | `gh run list --workflow=ci.yml` 与 `--workflow=release.yml`，按这次 commit 过滤，两个都 `completed` 且 `success` 才继续；每 20 s 轮询 | 失败 job 名 + `gh run view <id> --log-failed` +「本次没有下载/装机/门禁」「修好后必须发新版本（已推的 tag 不许删/改）」；超时同样退出非零 |
| 7 下载发布件 | `gh release download <tag> --pattern 'khaen-*.tar.gz*' --clobber` → `sha256sum -c <tar>.sha256` | 资产缺失 / sha 不符（「删掉 dist/release/<tag> 重跑」）/ 版本与架构对不上 |
| 8 部署 | `scp` 包+sha（连接失败 255 重试一次）→ 设备侧**一次 ssh** 内：`sha256sum -c` → `install.sh` → `systemctl restart khaen-rt-host` → 等 8 s → 核 `/proc/<pid>/exe` → 打印静音状态（`--unmute` 才解除） | 逐项打印：校验失败 / install 失败（「**不要自动重试安装**，先核对 `readlink -f /opt/khaen/current`」）/ restart 失败（「不重启就没有换版本」）/ exe 不是新版本（「systemctl restart 真的生效了吗」）/ BUILD 版本不符 |
| 9 门禁 | `bash deploy/verify-deploy.sh --ssh … --base-url … --expect <版本> --release <包>`，退出码必须 `0` | 门禁自己的 `[FAIL]` 逐条 +「门禁红了＝部署没完成」「SKIP 不是通过」；退出码 2 按前置问题处理 |
| 10 总结 | 一行：版本 · tag · `ci`/`release` 的 run id · 门禁 PASS 数（SKIP 数）· 设备 exe 路径 | — |

## 5. `--dry-run` 的真实输出（摘要）

```text
$ bash deploy/release.sh --bump patch --dry-run
khaen 发版（一条命令）：deploy/release.sh
  仓库:  /c/WorkSpace/Audio/khaen
  模式:  DRY-RUN（只打印计划；不写文件、不联网、不连设备）
  目标:  --bump patch（从 Cargo.toml 当前版本递增）
  设备:  root@192.168.63.222（daemon http://192.168.63.222，安装根 /opt/khaen，unit khaen-rt-host）
  门禁:  /c/WorkSpace/Audio/khaen/deploy/verify-deploy.sh
  静音:  默认不解除静音（只打印状态与提示）
  凭据:  $KHAEN_DEPLOY_PASSWORD（未设置（门禁里依赖登录的项会 SKIP））

==> 步骤 1/10 · 前置检查（工作树干净 / 分支 main / 远端已同步）  [DRY-RUN]
       [DRY-RUN] 不联网：真跑会先执行 git fetch --quiet origin main，再比对
[WARN] 未提交的旧手工流程下载件：khaen-0.2.26-linux-x86_64.tar.gz（不影响发版；建议移到 dist/release/ 或删除）
[WARN] 未设置 $KHAEN_DEPLOY_PASSWORD：门禁里依赖登录会话的项（恢复状态 / 写路径）会 SKIP——SKIP 不是通过，交接必须写明

==> 步骤 3/10 · bump 版本并刷新 Cargo.lock  [DRY-RUN]
       当前版本：0.2.26
       --bump patch：0.2.26 → 0.2.27
  [DRY-RUN]   把 Cargo.toml 的 [workspace.package] version 从 "0.2.26" 改成 "0.2.27"（只改这一行）
  [DRY-RUN]   cargo update --workspace --offline     # 只刷新 workspace 成员的版本，不动外部依赖
  [DRY-RUN]   cargo check --workspace --locked --offline

==> 步骤 6/10 · 等 CI：这次 commit 的 ci.yml 与 release.yml 都必须 success  [DRY-RUN]
  [DRY-RUN]   gh run list --workflow=ci.yml --limit 30 --json databaseId,headSha,status,conclusion,event --jq <表达式>
  [DRY-RUN]   # 每 20 s 轮询一次，直到两个 run 都 completed；超时 3600 s 退出非零

==> 步骤 8/10 · 部署到设备（scp → sha256sum -c → install.sh → restart khaen-rt-host → 等 8s → 核 exe）  [DRY-RUN]
  [DRY-RUN]   scp -o BatchMode=yes -o ConnectTimeout=10 <tar> <tar>.sha256 root@192.168.63.222:/tmp/
  [DRY-RUN]   ssh … root@192.168.63.222 "bash -s -- '/tmp/khaen-0.2.27-linux-x86_64.tar.gz' … 'khaen-rt-host' '8' '0'"
  [DRY-RUN]   设备侧脚本（stdin）依次做：
  [DRY-RUN]   | sha256sum -c "$(basename "$SHA")"
  [DRY-RUN]   | bash "$WORK/$PKG/deploy/install.sh" "$TAR"
  [DRY-RUN]   | systemctl restart "$UNIT"
  [DRY-RUN]   | sleep "$WAIT"
  [DRY-RUN]   | exe="$(readlink "/proc/$pid/exe" …)"

==> 步骤 10/10 · 总结  [DRY-RUN]
  [DRY-RUN]   khaen 0.2.27 · tag v0.2.27 · CI run ci=<dry-run> release=<dry-run> · 门禁 PASS 0 · 设备 exe <dry-run: /opt/khaen/releases/0.2.27/bin/khaen-rt-host>

[DRY-RUN] 计划已打印完毕：**没有**执行任何写操作（未改文件、未 commit/tag/push、未联网、未连设备）。
```

`--dry-run` 会把前置检查**真跑一遍**（只读命令），所以计划里能提前看到「真跑会不会在第 1 步停」；
它**不**判红（退出码 0），因为 dry-run 的职责是把计划说清楚，不是替你做决定。

## 6. 与 `deploy/install-and-verify.sh` 的关系（为什么有两个入口）

两个脚本**并列**，职责不同：

| 入口 | 用在什么时候 | 它做什么 |
| --- | --- | --- |
| `deploy/release.sh` | **整轮发版**（bump → tag → push → CI → 下载 → 装机 → 门禁） | 一条龙；第 8 步自己按顺序做「scp → 设备校验 → install → restart → 等 → 核 exe」，第 9 步调 `verify-deploy.sh` |
| `deploy/install-and-verify.sh` | 发布件**已经发出来**，只想重装/重跑门禁（回滚演练、只换本地包） | 上传 → 校验 → install → restart rt-host → 等 /healthz → 等静音恢复终态 → **自己调** `verify-deploy.sh` |

没有让 `release.sh` 去调 `install-and-verify.sh` 的理由（明确的取舍）：

1. 它内部**会再跑一次** `verify-deploy.sh`，而第 9 步本来就要跑门禁——门禁一次几十条 ssh/curl，
   设备 sshd 在短时多次连接后会偶发 `Connection closed`，跑两遍是白增失败面。
2. 它把「等静音恢复到终态（30 s）」当必经步骤；而 `release.sh` 的口径是**默认不解除静音**、
   只打印 `program_mute` 实测值与提示（出声是需许可的前置动作）。
3. 第 8 步要求在 restart 之后**先核 exe** 再进第 9 步门禁；这条顺序在装机编排里没有位置。

两者共用的纪律是同一套：一次 scp、设备侧合并成一次 ssh、安装阶段不自动重试、设备已是该版本就跳过安装。

## 7. 失败了怎么办（断点续跑）

**续跑用同一个版本号**，脚本的每一条失败提示里给的也正是这条命令：

```bash
bash deploy/release.sh --version 0.2.27 --notes /tmp/notes-0.2.27.md
```

**不要**用 `--bump patch` 续跑：它每次都从**当前**版本再算一个新版本（0.2.27 → 0.2.28），
那是「发新版本」，不是「续跑」。只有第 5 步被拒、tag 冲突、CI 红这类**必须换版本**的失败才用 `--bump`。

已完成的步骤会跳过（同一个 `--version` 下）：第 3 步「版本已是目标值」→ 不改版本行；
第 4 步「tag 已指向 HEAD」→ 不重复 commit/tag；第 5 步「已同步」→ push 为空操作；
第 7 步 `--clobber` 重下；第 8 步「设备已是该版本」→ 跳过安装、只重启并复核。干跑测试的场景 17 钉住了这一点。

| 失败在哪 | 处理 | 重跑 |
| --- | --- | --- |
| 第 1 步前置 | 提交/移走非发版改动；或 `git switch main && git pull --rebase`；缺 `webui/dist` 时先 `(cd webui && pnpm install --frozen-lockfile && pnpm build)`；源码比 dist 新时真跑会自动重建（dry-run 只提示） | `--version <同一版本>` |
| 第 2/3 步 cargo | 修编译/lock 问题 | `--version <同一版本>` |
| 第 3/4 步 tag 冲突 | **换新版本号**（已推的 tag 不许删/改；也不许 amend 已推提交） | `--bump patch` |
| 第 5 步 push 被拒 | `git fetch && git status` 看清差异，必要时 `git pull --rebase` | `--version <同一版本>` |
| 第 6 步 CI 红 | 修 CI 红的项，然后**发新版本** | `--bump patch --notes …` |
| 第 6 步 CI 超时 | 看 `gh run list --commit <sha> --limit 10`；run 还在跑就直接续跑继续等 | `--version <同一版本>` |
| 第 7 步下载/sha | 删 `dist/release/<tag>` 重下（`--clobber` 会覆盖） | `--version <同一版本>` |
| 第 8 步设备侧 | 按提示排（`systemctl status khaen-rt-host`、`journalctl -u khaen-rt-host`、核对 `/opt/khaen/current`）；设备已是该版本时第 8 步会跳过安装、只重启并复核 | `--version <同一版本>` |
| 第 9 步门禁红 | 按门禁的 `[FAIL]` 逐条修；门禁红了＝部署没完成 | `--version <同一版本>` |
| 第 9 步 5/7「index asset 名/sha 不一致」 | 本地 `webui/dist` 是**旧构建**（门禁拿它当参考件）：`(cd webui && pnpm build)` 重建到与当前前端源码一致（`release.sh` 发版前会自动重建；直接跑 `verify-deploy.sh` 时过期参考件只降级 WARN），再重跑 | `--version <同一版本>` |

## 8. 硬保证（都在代码里，不靠自觉）

- **永不** `git push --force`、**永不** amend 已推提交、**永不**删/移动已存在的 tag。
- 版本号只能递增；tag 与 `Cargo.toml` 版本必须一致（CI 也会独立校验一次）。
- 只提交 `Cargo.toml` 与 `Cargo.lock`（`git commit` 带 pathspec）；暂存区里若有别人的
  路径就停下报告，不替别人提交（多 agent 共享工作树，见仓库 `AGENTS.md` §3）。
- 凭据只从 `KHAEN_DEPLOY_PASSWORD` 读：不打印、不写文件、不进 argv；脚本里没有 `set -x`。
- 门禁与 CI 的退出码**不被吞**：`|| true` 会让门禁失效（D-042 的违背信号）。
- 默认**不**解除静音；`--unmute` 才做，并打印「出声前置动作需许可」。

## 9. 一次性前置条件

1. `gh auth login` 过一次（第 6 步 `gh run list` 与第 7 步 `gh release download` 都要它）。
2. `webui/dist` 存在：daemon 编译期 `include_bytes!` 内嵌它 → `cargo xtask ui` 或
   `(cd webui && pnpm install --frozen-lockfile && pnpm build)`。CI 里由 `pnpm build` 负责。
3. 设备 ssh 免密（`BatchMode=yes`：不接受交互式密码/主机密钥确认）。
4. **本脚本自己必须已经提交，并且 git mode = 100755**：CI 的 `Deploy scripts are executable` 一步会
   检查 `deploy/*.sh` 全部是 `100755`，否则整轮 CI 直接红（第 6 步就会拦住发版）。
   Windows 上写的文件默认记成 `100644`，需要：

   ```bash
   git add deploy/release.sh
   git update-index --chmod=+x deploy/release.sh
   ```

5. 工作树干净：明确例外只有 `tools/khaen_lab/metrics.py`（本工作区的实验脚本）与 `specs/`
   （需求草稿）；仓库根残留的 `khaen-*-linux-*.tar.gz`（旧手工流程下载的发布件）只 WARN——
   建议移到 `dist/release/`。

## 10. 干跑测试（假 `gh`/假 `ssh` + 一次性 fixture 仓库）

```bash
bash deploy/tests/release.test.sh          # 133 条断言；不联网、不连设备、不碰本仓库
```

- **怎么假**：一次性 fixture 仓库（`mktemp` 里 `git init -b main` + 本地 bare remote），
  PATH 最前面放**假 cargo / gh / ssh / scp**；git / tar / sha256sum 用真的（push 到本地 bare 远端）。
  假门禁通过 `KHAEN_RELEASE_GATE_SCRIPT` 注入。
  Windows Git Bash 上要用 `BASH_ENV=` 启动被测脚本（测试里已这么做）：默认
  `BASH_ENV=$HOME/.bashrc` 会在每个子 bash 里重置 PATH，把真 cargo 顶到假 cargo 前面。
- **覆盖**：17 个场景 / 133 条断言——dry-run 零写零调用；正常路径的**顺序判据**
  （`cargo check → cargo update → commit → tag → push → 两个 run 都绿 → download → scp → 设备 → 门禁`）；
  CI 红（`ci` / `release` 两种）、CI 超时、`scp` 失败、设备 exe 不是新版本、门禁 FAIL、
  sha 不符；工作树脏、分支不是 `main`、版本不递增、tag 已存在、缺参数；允许清单不阻断也不进货；
  默认不解除静音 vs `--unmute`。
- **不覆盖**（要真环境）：真 push、真 CI、真设备装机/重启/门禁、真 `gh` 下载——见 §11。
- **建议**：把 `bash deploy/tests/release.test.sh` 加进 `.github/workflows/ci.yml`（与
  `deploy/tests/install-idempotent.test.sh` 并列）。本任务的写范围不含 `.github/`，所以**没有**改 CI。

## 11. 现状：实测 / NOT_RUN（分清）

| 项 | 状态 |
| --- | --- |
| `bash -n deploy/release.sh` | **实测** 通过（rc=0，Git Bash） |
| `deploy/release.sh --help` | **实测** 通过（rc=0，打印全部参数与退出码） |
| `deploy/release.sh --self-test` | **实测** 通过（57 条断言 0 失败：版本比较/递增、Cargo.toml 单行替换、允许清单归类、远程路径字符集、gh TSV 解析、设备脚本形状与 install<restart<exe 顺序、日志解析） |
| `deploy/release.sh --bump patch --dry-run`（真实仓库，HEAD=0.2.26） | **实测** 通过：打印 10 步 + 计划 0.2.26→0.2.27；跑完 `git status --porcelain` 与跑前**逐字节相同**（没有写任何文件） |
| `bash deploy/tests/release.test.sh`（17 场景 / 133 条断言） | **实测** 通过（本机 Git Bash；假 gh/ssh/scp/cargo + fixture 仓库） |
| 真发版一轮（真 push、真 CI 两个 run、真下载、真装机、真重启、真门禁） | **NOT_RUN**：由 lead 在发版窗口执行；本任务不 push、不连设备 |
| 第 6 步对真实 `gh run list --json … --jq` 的解析 | **NOT_RUN**（需要真实 run）：假 gh 直接输出 `--jq` 的**结果形状**（`<id>\t<status>\t<conclusion>`），解析路径由此覆盖 |
| 第 8 步在 N150 上的真实顺序（install → restart → 等 8 s → exe） | **NOT_RUN**（不连设备）：设备侧脚本形状与顺序由 `--self-test` + 干跑测试断言；真机行为等发版窗口 |
| 静音：默认不解除 / `--unmute` 才解除 | **实测**（脚本层面：设备侧脚本的 `UNMUTE` 参数默认 `0`、`--unmute` 时 `1`）；真机解除静音的效果 **NOT_RUN** |

## 12. 关联

- 决策：D-042（部署门禁三段）、D-040（发布件只装三个可执行）、D-032（脚本本体不用 Python）、
  D-008（不编数值）、D-030（软件总音量）
- 门禁与三段分工：`docs/DEPLOY-GATE.md`
- 部署细节（设备/服务/PTP）：`docs/DEPLOY.md`
- 脚本：`deploy/release.sh`（本文件）、`deploy/verify-deploy.sh`（第 9 步）、
  `deploy/install-and-verify.sh`（并列入口）、`deploy/install.sh`、
  `deploy/build-release.sh`、`deploy/rollback.sh`、`deploy/smoke-test.sh`
- 测试：`deploy/tests/release.test.sh`、`deploy/tests/install-idempotent.test.sh`
- CI：`.github/workflows/ci.yml`（第 6 步的 `ci`）、`.github/workflows/release.yml`
  （第 6 步的 `release`、第 7 步的发布件）
