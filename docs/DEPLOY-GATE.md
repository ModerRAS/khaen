# 部署门禁（D-042）：三段，红则不部署

> 依据：决策 **D-042「部署门禁：把"低级错误"变成机器检查，红则不许部署」**
> （HANDOFF/20261127-khaen-requirements-alignment/DECISIONS.md）。
> 本文件说明**每一条低级错误由哪一条机器检查兜住**、怎么跑、退出码什么意思、以及哪些还没在真机上跑过。

## 1. 一句话规则

**三段门禁，缺一段或任一段红 → 不部署。**
不许「先部署再补测」，不许把门禁脚本用 `|| true` 吞掉，不许为了让某次发布过而放宽判据
（放宽判据本身就是 D-042 列出的违背信号）。

| 段 | 什么时候跑 | 跑在哪 | 入口 |
| --- | --- | --- | --- |
| 第 1 段 · 装机前 | 发版/装机**之前** | CI + 本地工作站 | `check` / `webui` / `WebUI 浏览器 E2E` 三个 CI job + `deploy/build-release.sh` + `deploy/smoke-test.sh` |
| 第 2 段 · 装机后 · 设备侧 | 装机**之后**、宣布可用之前 | **工作站**，通过 ssh + curl 打设备 | `deploy/install-and-verify.sh`（装机编排，最后调用 `deploy/verify-deploy.sh`） |
| 第 3 段 · 装机后 · 浏览器侧 | 同上，跑在设备上 | 工作站上的真实浏览器（Playwright），`BASE_URL` 指向设备 | `e2e/tests/device-smoke.spec.ts`（`npm run test:device`） |

三段是**互补**的，不是备选：第 1 段证明「放进去的东西对」，第 2 段证明「设备上跑的是这个东西」，
第 3 段证明「用户真的能看见、点得动」。

## 2. 历史 5 个低级错误 → 对应哪条检查

这 5 条全部是**实测**发生过的、进过用户眼睛的问题（D-042 背景），每一条都必须有一个机器判据兜住：

| # | 曾经的低级错误（实测） | 当时为什么全绿 | 现在的机器检查 | 在哪一段 |
| --- | --- | --- | --- | --- |
| 1 | `/aes67` **整页白屏**（vue-i18n 裸 `@` → 运行期 SyntaxError），13 个视口全白，从 0.2.11 起就存在 | 类型检查管不到运行期；只读 E2E 不查「正文是否为空」 | `device-smoke` 用例 2：**每个路由**都要求 `document.body` 文本非空、`main.app-main` 宽高 > 0、console error = 0、pageerror = 0、资源 404 = 0 | 3 |
| 2 | `/volume` **写请求 403**（写接口默认 `new ApiClient()` 没带 CSRF），用户一点就失败 | 单测注入假 client；E2E 只读不写 | `device-smoke` 用例 3：真的用鼠标点一次滑杆 → 断言**没有任何 403/401**、PUT 2xx、回读一致、还原；`verify-deploy.sh` 第 7 项：登录 + CSRF + `PUT /api/volume` + 回读 + 还原，**403 直接 FAIL** | 2 + 3 |
| 3 | 侧栏折叠**压住内容**（硬编码 `width:232px`，重叠 129,024 px²） | 元素存在就算过，没量几何 | `device-smoke` 用例 4：折叠后 `aside.app-sidebar` 与 `main.app-main` 的矩形**相交面积 ≤ 1 px²**，且侧栏宽度必须真的变小（防止「点了没反应」的假绿） | 3 |
| 4 | 路由矩阵**表头错位**（`translateX` 与 `scrollLeft` 叠加，列头压到格子上） | 同上，只查「存在/不溢出」 | `device-smoke` 用例 5：`.k-mx-wrap` 横向滚动 **0 / 中 / 最大** 三处，逐对检查 `thead th` 与 `tbody td.c` 的矩形不相交 | 3 |
| 5 | 设备页**自动选了 5.1.4 预设**（前端自造默认值覆盖 daemon 真相） | 单测测的是「拿到数据怎么渲染」 | 第 1 段 `webui` / `E2E` job（前端单测 + 矩阵 E2E）拦根因；第 2 段 `master_volume_db` 必须为真值（null 直接红）、第 3 段用例 2 的 console/pageerror 兜住「显示出编造数值」的后果 | 1（+ 2/3 兜底） |
| 附加 | **装了新版、跑的还是旧版**（2026-11-26 踩过） | 只查文件存在，没查进程 | `verify-deploy.sh` 第 3 项：`readlink /proc/<pid>/exe` 必须是该版本目录下的二进制，且 `/proc/<pid>/stat` 的启动时刻**晚于安装时刻**；**只查文件不算通过** | 2 |

> 第 5 条要如实说明：它是**数据口径**问题，最合适的落点是第 1 段的前端单测与矩阵 E2E。
> 第 2/3 段只能兜住它「看得见的后果」，**不声称**在那里能精确复现根因——把检查说大等于下一次漏。

## 3. 三段怎么跑

### 3.1 第 1 段 · 装机前（CI + 本地）

```bash
# CI：check / webui / WebUI 浏览器 E2E 三个 job 全绿（.github/workflows/ci.yml）
# 本地等价：仓库根
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo fmt --all --check
cd webui && pnpm install --frozen-lockfile && pnpm run build && pnpm run test && pnpm run i18n:check && cd ..
bash deploy/build-release.sh                     # 内部断言：发布件只含三个可执行
bash deploy/smoke-test.sh http://127.0.0.1:8730   # 对**真 daemon** 过一遍控制面契约
```

### 3.2 第 2 段 · 装机后 · 设备侧（工作站执行）

```bash
# 凭据**只**从环境变量读：不进脚本、不落盘、不进 shell 历史
export KHAEN_DEPLOY_PASSWORD='<设备管理员密码>'
bash deploy/verify-deploy.sh \
  --ssh root@192.168.63.222 \
  --base-url http://192.168.63.222 \
  --release ./dist/khaen-0.2.14-linux-x86_64.tar.gz \
  --strict-skips
```

手边没有发布件时至少给 `--expect 0.2.14`（依赖发布件的两项会 SKIP，且 `--strict-skips` 会把它判红）。

### 3.3 第 3 段 · 装机后 · 浏览器侧（工作站执行，目标=设备）

```bash
cd e2e
BASE_URL=http://192.168.63.222 KHAEN_DEPLOY_PASSWORD='<设备管理员密码>' npm run test:device
```

这一层**没有 globalSetup**（不会起本地临时栈），`testMatch` 只收 `device-smoke.spec.ts`，单 worker 串行。
没有设备凭据时 5 条用例全部 **skip**——那不是通过，是「没验收」。

### 3.4 一条命令装机 + 第 2 段验收（工作站执行，推荐）

`deploy/install-and-verify.sh` 按固定顺序把「装机」做完：**任一步失败即停**（不放宽、不尽力而为），
最后一步调用第 2 段门禁 `deploy/verify-deploy.sh` 并**透传它的退出码**。

> 整轮**发版**（bump 版本 → tag → push → **等 CI 两个 run 都绿** → 下载发布件 → 装机 → 门禁）
> 用 `deploy/release.sh`：用法、十个步骤、失败分支与 NOT_RUN 清单见 [`RELEASE.md`](RELEASE.md)。

```bash
# 可选：给了密码才能读 /api/status 的恢复状态；不给则回退设备侧 python3 读控制 socket
export KHAEN_DEPLOY_PASSWORD='<设备管理员密码>'
bash deploy/install-and-verify.sh \
  --release ./dist/khaen-0.2.19-linux-x86_64.tar.gz \
  --ssh root@192.168.63.222 \
  --base-url http://192.168.63.222 \
  --expect 0.2.19
```

| 步骤 | 做什么 | 失败即停的理由（全部是实测踩过的坑） |
| --- | --- | --- |
| 1 预检 | tar 可读；有 `<tar>.sha256` 先校验；解包到临时目录（幂等：先清旧的同名目录）；读 manifest；断言 `deploy/install.sh` 与三个可执行都在 | 手工装机踩过「没解包就调 install.sh」（路径不存在）和「解包目录与 tar 包路径混用」（2026-12-13） |
| 2 上传 | 一次 `scp` 把包 + sha 传到设备 `/tmp` | 设备 sshd 短时间多次连接会瞬时断连，远程命令必须合并 |
| 3 设备校验 | 设备上 `sha256sum -c`，不符即停 | 半传/传错包不许继续 |
| 4 安装 | `bash <设备解包目录>/deploy/install.sh <设备 /tmp 下的 tar>` | install.sh 自己再校验 manifest/BUILD/三可执行，失败在切换 `current` 前中止；T47 起它还会 `systemctl enable khaen-rt-host`（只启用开机自启，**不**现在启动进程——出声仍需窗口与许可） |
| 5 重启 rt-host | `systemctl restart khaen-rt-host`（除非 `--no-restart-rt-host`） | install.sh 只重启 khaen-daemon，**数据面换版后仍是旧进程**（2026-11-26 踩过；`verify-deploy.sh` 第 3 项就是抓这个） |
| 6 等就绪 | 轮询 `/healthz` 到 2xx 且 `version` == 期望（超时 60 s） | 「装了新 daemon、HTTP 还是旧版本」不靠猜 |
| 7 等静音恢复 | 读 `GET /api/status`（要密码）等 `restore_state` 到终态，或设备侧 `python3` 读控制 socket 等 `mute=false`（超时 30 s）；`blocked` 打印 `blocked_reason` 并如实说「引擎是安全的、但没恢复出声」 | rt-host 每次启动都 fail-closed 静音；0.2.18+ 的 T42 看门狗要等方案重推完成才按用户持久意图恢复，**不等就会以为装机坏了**（2026-12-13 手工装机两次） |
| 8 门禁 | 调同目录 `verify-deploy.sh`，透传退出码 | 装机后验收就是第 2 段门禁，不许跳过 |

纪律与开关：

- **退出码**：`0` 全过（可能有 SKIP）；`1` 有 FAIL；`2` 参数/依赖/前置问题（含 verify-deploy 自己报 2）。
- `--dry-run`：只做本地预检并打印将要执行的命令，**不连设备**；`--self-test`：不连设备，
  64 条断言（参数/退出码、JSON 标量提取、静音状态分类、安装脚本生成、`--expect` 不一致、
  官方 sha 校验、dry-run 零远程调用、假设备端到端编排与门禁退出码透传等），可进 CI。
- `--no-restart-rt-host`：步骤 5、7 判 **SKIP**（不是通过）——换版后不重启 rt-host，跑的还是旧二进制。
- **远程连接预算**：scp 1 次 + ssh 至多 2 次（步骤 3-5 合并成 1 次 ssh；无密码时步骤 7 再用 1 次）；
  `verify-deploy.sh` 自身的连接另计。
- **安装阶段不自动重试**：中途断连会让「到底装没装」不确定，且 install.sh 对同名 release 目录
  会拒绝覆盖（设计如此）；失败就如实报错并停，先上设备核对 `/opt/khaen/current`。
- 同版本重装会被 install.sh 拒绝（设计如此）；要换回去用 `deploy/rollback.sh`。

## 4. `deploy/verify-deploy.sh` 的检查项与退出码

### 4.1 九组检查（每项都打印 PASS/FAIL/SKIP/WARN + 实测值）

| # | 检查 | 判据 | 为什么在这一段 |
| --- | --- | --- | --- |
| 1 | 版本目录 | `readlink -f /opt/khaen/current` == `/opt/khaen/releases/<期望版本>`；`current/bin` 恰好是 `khaen / khaen-daemon / khaen-rt-host` | 切换没生效 / 发布件混进研发期工具 |
| 2 | 落地文件 | 设备上 `sha256sum current/bin/<每个可执行>` == 发布件 `manifest.json` 的 `files[]` 里 `path == "bin/<可执行>"` 条目的 sha256（manifest 是多行 JSON，必须按**条目**取，不能按行 grep） | 装了旧包、或半新半旧 |
| 3 | **运行中进程** | 取 `systemctl show -p MainPID --value <unit>` 的**主进程**：`readlink /proc/<pid>/exe` == `<该版本目录>/bin/<名字>`，且 `/proc/<pid>/stat` 推出的启动时刻 **≥ 安装时刻**（安装时刻 = `current` 符号链接自身 mtime，可用 `--start-tolerance` 吸收秒级取整）；unit 不存在才回退到扫 `/proc`，并打印可信度更低。额外扫到的同名进程（例如手工起的 `--version` 探测进程）**降级 WARN**，不判红 | **只查文件不算通过**（2026-11-26 踩过）；**按 `pgrep` 抓进程会把残留进程当成主进程**（2026-12-13 踩过，见 §8） |
| 4 | `/healthz` | 2xx 且 `version` == 期望版本（`v` 前缀归一） | 二进制里打进的是别的版本 |
| 5 | 服务端 index asset ↔ 参考 `webui/dist` | `/` 返回的 `/assets/index-<hash>.js` 文件名与内容 sha256 == 参考 `webui/dist/assets/index-*.js`。**参考件来源不可信时降级 WARN（不判红）**：来源 = `clean`（工作树对 `webui/src` / `webui/package.json` / `webui/vite.config.*` 干净，且 `git rev-parse HEAD` == 发布件 `manifest.json` 的 `commit`）或 `explicit`（用户 `--dist` 显式指定）→ 不一致判 FAIL；`dirty` / `commit_mismatch` / `no_git` → 打印原因与两条生效办法（提交前端改动后重跑，或 `--dist <发布件对应目录>`）后降级 WARN | 旧 bundle 被打进二进制（发布件本身不含 dist，daemon 编译期内嵌）；**但工作树有未提交前端改动时 dist 会被重建成新哈希，本机参考件根本不属于这个发布件 → 判红就是假红**（2026-12-13 实测两次）。所以这一项只作参考，硬判据在 5b |
| 5b | **二进制内嵌 asset ↔ 服务端 asset**（2026-12-13 新增） | 走 ssh 在**设备侧**跑 `strings <exe>`（设备没有 `strings` 时回退 `grep -a -o -E`）取二进制里内嵌的 `index-<hash>.js` 名，要求服务端 `/` 引用的那个 asset 名在其中。检查对象优先取**运行中 khaen-daemon 的 `/proc/<pid>/exe`**（第 3 项已证明它是本版本目录里的二进制、且启动晚于安装）；拿不到 exe 才退回 `current/bin/khaen-daemon` 并打印「弱一档」。不依赖本机 dist | 「旧 bundle 被打进二进制」的**硬判据**：daemon 的 `build.rs` 把 `webui/dist` 每个文件 `include_bytes!` 进二进制、URL 就是二进制里的字符串常量，所以这条链（进程 → exe → 内嵌表 → 服务端 asset）自证，且不受工作树状态影响 |
| 6 | 控制面 | 对 `/run/khaen/rt-host.sock` 发 `{"op":"status"}`，要求 `runtime_state` == running、`mute` 存在、`master_volume_db` **存在且不为 null**；三者**打印实测值**，不猜。读法回退 **socat → nc -U → python3**（设备自带），三种都不可用才 SKIP 并列出设备上有什么；有工具却读不到 = 控制面没响应，判 FAIL | 数据面没接线 / 编数值；**设备没有 socat、nc 是 netcat-traditional（不支持 `-U`）时不许直接 SKIP**（2026-12-13 踩过） |
| 7 | 写路径 | 登录拿会话 → 取 CSRF → `PUT /api/volume {db: 非默认值}` → **任何 403 立即 FAIL** → `GET` 回读一致 → 还原原值并回读确认 | D-033：用户一点就 403 正是这条漏的 |
| 8 | **rt-host 开机自启**（T47） | `systemctl show -p LoadState khaen-rt-host` == `loaded`，且 `systemctl is-enabled khaen-rt-host` == **`enabled`**（`enabled-runtime` 只到本次关机 → FAIL；空/读不到 → FAIL）。判据归类由 `unit_enable_verdict` 做，取值表由 `--self-test` 8 条样本覆盖 | 装了不 enable 的现场：真实断电/重启后**数据面根本不会启动**——控制面在跑、网页能开、用户听到的是静音（2026-12-13 用户实测，只能人工 `systemctl start` 救回来）。`deploy/install.sh` 现在会 `systemctl enable`（仍**不** start：出声要窗口与许可） |

#### 4.1.1 第 5 项为什么降级、5b 为什么是硬判据（2026-12-13 决策）

- **背景/前因**：第 5 项原来拿**本机** `webui/dist` 与服务端 index 的 asset 比文件名 + sha256。工作树里
  有未提交的前端改动时 `webui/dist` 会被重建成**新哈希**，于是「服务端 index-AAAA / 本机 index-BBBB」
  必然不一致——2026-12-13 两天内实测两次假红，而设备上的二进制其实是对的（`strings` 能证明它内嵌并
  对外提供的就是发布件那份 asset）。D-042 那条判据的本意是「旧 bundle 没被打进二进制」，不是
  「本机构建产物与发布件逐字节相同」。
- **被否掉的备选**：
  1. **直接删掉第 5 项**：丢掉「asset 内容 sha256 与参考件一致」这条信息；干净工作树下它是最便宜的
     一致性证据。
  2. **永久降级为 WARN**：等于把「旧 bundle 被打进二进制」从门禁里删掉，违反 D-042（不许把 FAIL 改成
     WARN 来让某次发布过关）。
  3. **要求用户先提交 / `git stash` 再跑**：脚本不许替用户动工作树（多 agent 共享工作区，`stash` 会毁
     别人在途改动，见仓库 AGENTS.md §3）。
- **选择**：按**参考件来源**决定这一项的强度（`clean` / `explicit` → FAIL；`dirty` / `commit_mismatch` /
  `no_git` → WARN），同时把「旧 bundle」的硬判据搬到**设备侧**第 5b 项（二进制内嵌 asset 名 == 服务端
  asset 名）。5b 不依赖工作树，所以降级不会让真缺陷漏过去；工作树干净且 HEAD == 发布件 commit 时，
  第 5 项行为与改前完全一致。
- **代价/边界**：多一条 ssh 检查（`test -f` + 一段远端脚本，≤ 4 次连接）；设备上 `strings` 与
  `grep -a` 都不可用时 5b 判 **SKIP** 并在报告里点名（不是通过）。参考件来源为 `explicit`（`--dist`）
  时第 5 项仍判 FAIL —— 那是用户明示「这份 dist 是发布件的」，脚本不替用户改判。
- **违背信号**（出现即说明偏离本决策）：把 5b 也改成「读不到就当通过」；为了某次发布把 `clean` 之外的
  来源一律判 FAIL 或一律判 WARN；删掉 `--dist` 的权威语义；或者让 5b 去读本机 dist 来「比对」
  （那等于把假红源头搬回来）。

补充纪律：

- **不猜原值**：第 7 项若 `GET /api/volume` 回 `available=false`（拿不到真实原值），**不写**，判 SKIP 并说明
  ——宁可少测一项，也不许编一个「原值」去还原（D-008）。
- **不碰出声**：唯一的设备侧写操作是 `/api/volume` 的数字域增益（D-030），不碰声卡/功放、不解除静音。
- **脚本本体不用 Python**（D-032）：JSON 只取少数标量字段，用 `sed`/`grep` 精确提取；脚本自带
  `--self-test` 用真实响应形状的样本自检这些解析函数（可在 CI 跑，不连设备）。
  唯一例外是**设备侧**读控制 socket 的最后回退：设备上 `socat` 缺失、`nc` 是 netcat-traditional
  （不支持 `-U`）时，用设备自带的 `python3` 连一次 unix socket 读一行 JSON（程序用 base64 传输，
  避免引号层数失控）。这不是"项目内新增 Python 依赖"：脚本仍是纯 bash，python3 只是设备上已有的读法。
- **ssh 抗抖动**（2026-12-13 实测）：设备 sshd 在短时间内多次连接后会偶发一次
  `Connection closed by 192.168.63.222 port 22`，等几十秒即恢复。门禁因此：① 本机 ssh 支持时用
  `ControlMaster` 复用连接（探测失败/不可用则如实降级为逐次连接）；② 每条 ssh 命令在**连接类失败**
  （退出码 255）上重试 3 次、间隔 2/5/10 秒，重试逐次打印，3 次都失败才判红。远端命令自身的非 0
  退出码**不**重试（否则每条检查白等 17 秒）。
- **第 5 项的参考件来源判定**（2026-12-13 起）：`git status --porcelain -- webui/src webui/package.json
  webui/vite.config.*` 为空 **且** `git rev-parse HEAD` == 发布件 `manifest.json` 的 `commit` → 参考件可信
  （不一致判 FAIL）；`dirty` / `commit_mismatch` / `no_git` → 降级 WARN，并同时打印原因与两条办法
  （提交前端改动后重跑，或 `--dist <发布件对应目录>`）。`--dist` 显式指定 = 用户声明「这份 dist 就是
  发布件的」，仍判 FAIL。真正的旧 bundle 判据在 5b，不依赖本机任何文件。
- **WARN 不是「通过」**：第 5 项降级产生的 WARN 逐条进汇总与交接报告；`--strict-skips` 只把 SKIP 判红，
  WARN 仍需人确认——这也是降级文本必须写出「怎么得到干净比对」的原因。

### 4.2 退出码（语义固定）

| 退出码 | 含义 |
| --- | --- |
| `0` | 没有 FAIL。可能有 SKIP——**SKIP 不是通过**，必须逐条写进交接报告 |
| `1` | 至少一项 FAIL（明细逐条打印，含实测值）→ **不部署** |
| `2` | 参数/依赖/前置问题（不是设备问题）：用法错、缺 `curl`/`ssh`、发布件读不出来、缺 `--expect`/`--release` |

- 默认 SKIP 不判红，但正式发布建议加 `--strict-skips`（SKIP 也算红）。
- 脚本被 `|| true`、被判据放宽 = 门禁失效（D-042 违背信号）。

## 5. `e2e/tests/device-smoke.spec.ts` 的 5 条用例

| # | 用例 | 判据 |
| --- | --- | --- |
| 1 | 路由表取自源码 | 从 `webui/src/router/index.ts` 的 `routes` 解析页面路由（跳过 redirect/参数/`/login`），解析出 ≥ 10 条且不重复——解析器坏掉必须红，不许「零路由、零失败」的假绿 |
| 2 | 每个路由 | 逐路由：`document.body` 文本非空、`main.app-main` 宽高 > 0、console error = 0、pageerror = 0、资源 404 = 0、没有被踢回 `/login` |
| 3 | 写路径 `/volume` | 真的用鼠标点滑杆（页面自己的 client 发请求）→ 写请求里 **0 个 403/401** → PUT 2xx → 回读与写入一致 → 还原原值并回读确认。`available=false` 或控件被禁用 = 红，不 skip |
| 4 | 折叠侧栏 | 点 `.brand__collapse` 后侧栏宽度必须变小（防假绿），且与 `main.app-main` 相交面积 ≤ 1 px² |
| 5 | 路由矩阵 | `.k-mx-wrap` 横向滚动 0 / 中 / 最大三处，`thead th` 与 `tbody td.c` 逐对不相交；矩阵没有表头/数据格 = 红（没测到东西不算通过） |

纪律：

- **不点静音开关**：设备上解除静音是「出声前置动作」（工作区 AGENTS.md §5.1），门禁不许顺手把设备解除静音。
  软件总音量（`/api/volume`）是数字域增益（D-030），改它不出声，所以第 3 条用它做写路径判据。
- 失败截图/结果 JSON 落在 `KHAEN_E2E_EVIDENCE`（默认 `HANDOFF/20261212-khae-webui-e2e/evidence`）。
- 设备凭据从 `KHAEN_DEPLOY_PASSWORD`（可用 `KHAEN_DEVICE_PASSWORD_ENV` 改名字）读，不落盘。

## 6. 「发布件只有三个可执行」落在哪（与 CLI 收口一致）

「发布件只允许 `khaen` / `khaen-daemon` / `khaen-rt-host`」由**三处**断言，缺一不可：

| 位置 | 断言 |
| --- | --- |
| `deploy/build-release.sh` | `RELEASE_BINS=(khaen khaen-daemon khaen-rt-host)`；少一个 → 退出 1；`target/.../release` 里混进研发期工具 → 退出 1 |
| `deploy/install.sh` | 解包后检查 `bin/` 恰好是这三个（多一个也拒绝），否则切换 `current` 之前就中止 |
| `deploy/smoke-test.sh` | 对 `/opt/khaen/current/bin` 做集合比对（`KHAEN_REQUIRE_RELEASE=1` 时目录不存在也算失败） |
| `deploy/verify-deploy.sh` | 第 1 项顺带断言设备上 `current/bin` 的集合 |

> 依赖说明：这三处断言由 **T98-01（D-040，入口统一）**落地，已在 HEAD。
> 本文档只登记「谁在哪断言」，不重复实现；改发布件配方时四处一起看。

## 7. 判据纪律（违反即视为门禁失效）

1. 不许 `|| true`、不许把失败改成警告、不许「先部署再补测」；
2. 不许只为让某次发布过而放宽阈值（相交面积、404 计数、403 判定、sha256 比对都是硬判据）；
3. **SKIP ≠ 通过**：SKIP 必须在交接报告里逐条说明原因，正式发布用 `--strict-skips`；
4. 实测 / 预测 / NOT_RUN 必须分清（本文件第 8 节即为此）；
5. 门禁脚本自身要有自检（`verify-deploy.sh --self-test`）——否则「解析错了」和「设备坏了」分不开。

## 8. 现状：哪些跑过、哪些只能等真机（NOT_RUN）

截至 2026-12-13（本文件与两个门禁脚本落地时）：

| 项 | 状态 |
| --- | --- |
| `deploy/verify-deploy.sh` 语法（`bash -n`） | **实测** 通过 |
| `verify-deploy.sh --self-test` 的 T47 新增 8 条（`systemctl is-enabled` 归类：enabled / 带换行空格 / enabled-runtime / disabled / static / masked / 空串 / 未知取值） | **实测** 通过（`自检: 0 项失败`，本机 Git Bash） |
| 第 8 项「rt-host 开机自启」对真机 N150 的判定 | **NOT_RUN**：本机没有 systemd/设备；归属逻辑由 `--self-test` 覆盖，真实取值等下一次部署门禁跑 |
| `deploy/install.sh` 在设备上真的 `systemctl enable khaen-rt-host`、断电重启后引擎自起 | **NOT_RUN**：需要用户在部署窗口执行（本任务不连设备、不动设备状态） |
| `verify-deploy.sh --self-test`（JSON 标量提取 / `/proc/<pid>/stat` starttime / 版本归一 / 数值归一 / JSON 转义 / **多行 manifest 的 `files[]` 条目解析** / **游离进程过滤（MainPID 除外）** / ssh 重试计划 / **参考件来源归类（clean / explicit / no_git / dirty / commit_mismatch 与优先级）** / **二进制内嵌 asset 名解析与比对（match / missing / empty / no_served）**，共 **63** 条断言） | **实测** 通过（`自检: 0 项失败`，本机 Git Bash；改前 46 条 → 新增 17 条） |
| 第 5 项的**来源降级**与第 5b 项的**真实执行路径**（假设备：`PATH` 注入 fake `ssh` + node 只读 HTTP 充当 daemon + 假 `current/bin` 树；四个场景） | **实测** 通过：① clean 来源 + 文件名不一致 → FAIL；② dirty 来源 + 不一致 → 3 条 WARN、FAIL 总数 9→7（降级不判红）；③ `--dist` 显式 + 不一致 → 仍 FAIL；④ 二进制内嵌旧 `index-*.js` → 5b FAIL；内嵌与干净 dist 一致时 5b PASS（读法 `strings`）。**不是真机**：验的是判定与编排，不验设备行为 |
| 第 5b 项对**真机 N150** 的 `strings <exe>` 判定（真实 daemon 二进制 + 真实 80 端口 index） | **NOT_RUN**：本任务不连设备（部署窗口由 lead 执行）；判定逻辑与两种结论由上一行的假设备烟测覆盖 |
| `verify-deploy.sh` 参数与退出码 0/2（`--help`、缺 `--ssh`、缺 `--expect`、未知参数） | **实测** 通过 |
| `verify-deploy.sh` 退出码 1（FAIL 路径，含 ssh 不可达 / HTTP 不可达 / 控制 socket 不存在） | **实测** 通过（本机 127.0.0.1 不可达场景） |
| 第 4 项 `/healthz`、第 5 项 index asset 文件名+sha256、第 7 项登录 + CSRF 获取 | **实测** 通过（对**本机临时 daemon**，非设备） |
| 第 1/2/3/6 项（版本目录、manifest sha256、运行中进程、控制面 socket） | **实测** 通过：见下方 2026-12-13 真机一轮（此前是 NOT_RUN；本地无法伪造 `/proc`/`/opt/khaen`/rt-host socket） |
| 第 7 项的「真写 + 回读 + 还原」 | **NOT_RUN**：本机临时 daemon 上 `/api/volume` 是 `available=false`（无 rt-host 控制通道），脚本按设计判 SKIP 而不是编一个值去写 |
| `device-smoke` 用例 1/4/5（路由解析、折叠侧栏、矩阵三处滚动） | **实测** 通过（对本机临时 daemon + 设备夹具） |
| `device-smoke` 用例 2 的 11 个路由 | 10/11 **实测** 通过；`/system/logs` 在 Windows 本机栈返回 503（无 journald）而红——**真机上应为 200**，属 NOT_RUN |
| `device-smoke` 用例 3（写路径） | **NOT_RUN**：本机栈 `available=false`，用例按设计判红 |
| 对 N150（192.168.63.222）的实际执行（2026-12-13，只读；`--release` 用设备上 0.2.15 发布件的 manifest 副本，无 `KHAEN_DEPLOY_PASSWORD`） | **实测**：脚本修 A/B/C/D 之后 **PASS 16 / FAIL 0 / SKIP 1 / WARN 0**，`DEPLOY GATE: PASS`；唯一 SKIP 是第 7 项写路径（没给管理员密码） |
| 设备侧「瞬时断连 → 重试后恢复」真实一轮 | **NOT_RUN**（不可按需复现，且不许扰动设备）：重试用 `PATH` 注入的假 ssh 验证（前两次返回 255「Connection closed」，第三次转到真 ssh → 门禁照常全绿） |
| 游离进程 WARN 的真实样本 | **NOT_RUN**：设备当前没有游离进程（重启后已消失），造一个就等于写设备状态；该过滤逻辑由 `--self-test` 的回归样本覆盖 |
| `deploy/install-and-verify.sh` 语法（`bash -n`） | **实测** 通过（2026-12-13） |
| `install-and-verify.sh --self-test`（64 条断言：参数/退出码、JSON 标量提取、静音状态分类、安装脚本生成、官方 sha 校验、dry-run 零远程调用、假设备端到端与门禁退出码透传） | **实测** 通过 |
| `install-and-verify.sh --dry-run` 对 0.2.19 发布件（预检 version=0.2.19、官方 sha 校验通过；步骤 2-8 只打印命令；退出码 0） | **实测** 通过 |
| 假设备端到端（PATH 注入假 ssh/scp/curl + 假 verify-deploy）：PASS / blocked / failed / install 失败 / 登录 401 / scp 失败 / `--no-restart-rt-host` | **实测** 通过（不是真机；验证的是步骤编排与判定，不验证设备行为） |
| `install-and-verify.sh` 对 N150 的真机执行（真装 0.2.19、真重启 rt-host、真等静音恢复） | **NOT_RUN**：本轮只做 dry-run / self-test；真机由 lead 和用户在下一次部署窗口执行 |

## 9. 关联

- 决策：D-042（本门禁）、D-031（UI 几何判据）、D-033（写路径发版证据）、D-040（三二进制）、
  D-008（不编数值）、D-030（软件总音量）、D-032（不新增 Python）
- 发版（一条命令，含等 CI）：`deploy/release.sh`；说明：[`RELEASE.md`](RELEASE.md)
- 脚本：`deploy/install-and-verify.sh`（装机编排）、`deploy/verify-deploy.sh`、`deploy/smoke-test.sh`、`deploy/install.sh`、`deploy/build-release.sh`、`deploy/rollback.sh`
- 测试：`deploy/tests/install-idempotent.test.sh`、`deploy/tests/release.test.sh`
- 浏览器：`e2e/tests/device-smoke.spec.ts`、`e2e/playwright.device.config.ts`、`e2e/README.md`
- 部署说明：`docs/DEPLOY.md`；CLI 口径：`docs/CLI.md`


