# khaen WebUI E2E（真实浏览器）

用 Playwright 在**真实浏览器**里跑 khaen WebUI：多引擎 × 多视口 × 多 DPR，重点检查
「元素**真的看得见**（没被别的元素挡住）」，而不只是「元素存在 / 没有 console error / 不横向溢出」。

建立这个工程的原因：旧的 728 个逻辑单测 + `vue-tsc` 类型检查都**查不出「被挡住」**。
路由矩阵左侧行标题被推到格子上、文字盖住格子这种事，在旧判据下全绿，最后是用户自己发现的。

> 状态（2026-12-18）：本地可跑的 E2E 全套已接入 CI。日常全量看 §2.4；单跑看 §2.2。

---

## 1. 它怎么跑起来的（方案 E：本地临时栈，不碰设备）

`globalSetup` 会：

1. 在系统临时目录建一个**一次性状态目录**；
2. 把 `fixtures/device-*.json`（N150 真机 `/var/lib/khaen/` 的**只读拷贝**）拷进去，让页面拿到与真机同形的数据；
3. 起一个 `khaen-daemon`，`KHAEN_BIND=127.0.0.1:<port>`、`KHAEN_STATE_DIR=<临时目录>`；
4. 用**随机管理员密码**走 `POST /api/auth/setup` 拿会话，写成 Playwright `storageState`；
5. 测试跑完 `globalTeardown` 停进程、删临时目录。

为什么不用真机：设备 daemon 的会话是**进程内内存**（`AuthStore::load` 只在启动时跑一次），
想注入测试会话必须重启 daemon；而设备正在被使用，不允许重启。本地起栈干净、可重复、CI 也能跑。

> 引擎/设备能力在本地是**缺失**的（没有 rt-host 控制通道、没有 ALSA），这是预期：
> 本工程只验**前端渲染与布局**，不验音频。

---

## 2. 怎么跑

### 2.1 前置

```bash
# 1) 构建 daemon（webui/dist 会被编译期嵌进二进制，所以要先构建前端；webui 用 pnpm，e2e 用 npm）
pnpm --dir webui install --frozen-lockfile
pnpm --dir webui build
cargo build -p khaen-daemon

# 2) 装 Playwright 与浏览器（CI 装三引擎：npx playwright install --with-deps chromium webkit firefox）
cd e2e && npm ci
npx playwright install chromium webkit firefox
```

### 2.2 单跑与脚本

```bash
cd e2e
# 默认真 daemon 栈（playwright.config.ts）
npx playwright test --project=chromium tests/matrix.spec.ts          # Phase 1
npx playwright test --project=webkit --project=firefox tests/matrix.spec.ts   # Phase 2 代表视口
npx playwright test --project=chromium tests/routing-pin.spec.ts     # Phase 3
npx playwright test --project=chromium tests/dpr.spec.ts             # 高分屏（故意单引擎）
npx playwright test --project=chromium tests/known-bugs.spec.ts      # 四个已知 bug

# 或脚本：默认真 daemon 栈，all = chromium 全量 + Phase 2（见 §2.4）
bash scripts/e2e.sh                 # 全量（CI 用这个）
PHASE=1 bash scripts/e2e.sh         # 只跑 matrix chromium
PHASE=2 bash scripts/e2e.sh         # 只跑 webkit/firefox（matrix + 各专项）
SKIP_PHASE2=1 bash scripts/e2e.sh   # 本地缺 webkit/firefox 时只跑 chromium
```

Windows 请在 Git Bash 里运行脚本；PowerShell 下裸 `bash` 可能是不可解析的占位，语法校验请用显式 Git bash 路径（Windows 实测教训）。

**mock 后端配置**（各自起 mock-auth-server + vite dev，纯内存不碰设备；见 §2.4）：
```bash
npx playwright test --config=playwright.compare.config.ts tests/compare-step.spec.ts
npx playwright test --config=playwright.acceptance.config.ts
npx playwright test --config=playwright.mock.config.ts --project=chromium
npx playwright test --config=playwright.mock.config.ts --project=webkit
```
**真 daemon 全页审计**（本地临时栈、零 page.route mock；必须逐引擎单独调用，各自新栈 + 独立证据目录）：
```bash
npx playwright test --config=playwright.audit.config.ts --project=chromium tests/webui-audit-vm.spec.ts
KHAEN_AUDIT_EVIDENCE=test-results/audit-evidence-webkit npx playwright test --config=playwright.audit.config.ts --project=webkit tests/webui-audit-vm.spec.ts
KHAEN_AUDIT_EVIDENCE=test-results/audit-evidence-firefox npx playwright test --config=playwright.audit.config.ts --project=firefox tests/webui-audit-vm.spec.ts
```

产物：默认栈的截图/结果 JSON 落 `HANDOFF/20261212-khaen-webui-e2e/evidence/`（可用 `KHAEN_E2E_EVIDENCE` 覆盖）；专项证据见 §2.3。Playwright 报告在 `playwright-report/`，失败产物在 `test-results/`。

### 2.3 环境变量

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `KHAEN_E2E_PORT` | 8799 | 默认栈端口（同一时间只能跑一个 Playwright 进程，用锁文件挡住并发） |
| `KHAEN_E2E_WORKERS` | 4（CI 2） | 并发 worker 数 |
| `KHAEN_E2E_EVIDENCE` | `HANDOFF/20261212-khaen-webui-e2e/evidence` | 默认栈截图/结果落盘位置 |
| `KHAEN_DAEMON_BIN` | `target/debug/khaen-daemon` | 指定 daemon 二进制 |
| `KHAEN_ACCEPT_EVIDENCE` | `HANDOFF/20261213-khaen-webui-prototype-v2-acceptance/evidence` | acceptance mock 与真 daemon 11 页布局的证据目录；CI 设 `.tmp/acceptance-evidence` |
| `KHAEN_CONTROL_TOUR_EVIDENCE` | `HANDOFF/20261213-khaen-webui-e2e/evidence` | 控件巡检证据目录（chromium=`control-tour.json`，webkit=`control-tour-webkit.json`） |
| `KHAEN_AUDIT_EVIDENCE` | `HANDOFF/20261214-khaen-webui-audit-vm/evidence` | 真 daemon 审计证据目录；CI 三引擎分别 `test-results/audit-evidence[-webkit|-firefox]` |
| `KHAEN_CONTROL_TOUR_OBSERVE_MS` | 1500 | 控件巡检每控件点击后观察窗口（ms） |
| `KHAEN_MOCK_EVENTS_SSE` | 关 | mock-auth-server 是否提供 `GET /api/events` SSE（acceptance 配置开；防 Firefox 把 EventSource 报成 JS 错误；control tour 保持关） |

### 2.4 CI 跑什么（`.github/workflows/ci.yml` 的 E2E job）

1. `Run E2E` → `bash scripts/e2e.sh`（`all`）：chromium 全量（matrix 143 + routing-pin + dpr + known-bugs + write-path + calibration-v3 + inputs-stick + routing-matrix-state + format-apply-error + aes67-layout + buffer-latency + routing-mobile-edit + mobile-page-height + update + layout-quality + acceptance-v2-daemon + criteria-selfcheck），随后 `SKIP_PHASE2≠1` 跑 Phase 2：`matrix`、`layout-quality`、`calibration-v3`、`mobile-page-height`、`acceptance-v2-daemon`、`format-apply-error`+`inputs-stick`、`buffer-latency`（`--workers=1`）、`aes67-layout`、`routing-mobile-edit`、`routing-matrix-state`、`routing-pin`、`update`、`known-bugs`、`write-path`（webkit/firefox **各自独立调用**，各起全新栈）、`criteria-selfcheck`。
2. `Run E2E (calibration compare step, mock backend)` → `playwright.compare.config.ts`，5 条 × 3 引擎 = 15。
3. `Run E2E (prototype-v2 acceptance, mock backend)` → `playwright.acceptance.config.ts`，8 条 × 3 引擎 = 24（`KHAEN_MOCK_EVENTS_SSE=1`）。
4. `Run E2E (WebUI control tour, mock backend)` → `playwright.mock.config.ts`，chromium 与 webkit 各 1 条**分别调用**（同一 mock 进程不能先后跑两引擎的初始化登录）。
5. `Run E2E (real-daemon WebUI audit, local temp stack)` → `playwright.audit.config.ts`，chromium / webkit / firefox 各 9 passed + 1 skipped（含 390×844 移动抽屉只读巡检；volume 在 process 目标下按设计 skip），**逐引擎独立调用**、各自新栈与证据目录。

---

## 3. 检查什么（判据）

每个「页面 × 视口 × 引擎」组合都跑：

1. **能渲染**：`.app-shell`/`main.app-main` 存在，且 `document.body.innerText.length > 50`（白屏判据）；
2. **无 console error / pageerror**：JS 级 console.error 与 pageerror 一条都不许有。
   「HTTP 资源加载失败」单独归类（`resourceErrors`），不算前端 bug——本地栈缺 journalctl 会让 `/api/system/logs` 503；
3. **不溢出**：`scrollWidth <= innerWidth + 1`，**横屏另查 scrollHeight**（横屏手机高 360，最容易纵向炸）；
4. **几何可见**：rect 非零、与视口有交、`checkVisibility({checkOpacity,checkVisibilityCSS})` 为真；
5. **遮挡（最关键）**：元素中心点 `document.elementFromPoint(cx,cy)` 必须命中**它自己或它的后代**；
6. **区域重叠**：相邻区域（侧栏 vs 主内容）用 rect 相交面积判，> 1px² 即 FAIL；
7. **文字未截断**：只有 `overflow: hidden/clip` 的元素才算截断（`scrollWidth > clientWidth + 1`）；
   `overflow: visible` 只是溢出可见，滚动容器本来就能滚，都不算；
8. **固定底栏覆盖**：页面最后一段内容与 `position: fixed` 底栏相交即 FAIL；
9. **行内叠字**：表格同一行内两个文字元素的 rect 在两轴上相交 > 2px 即 FAIL。

### 3.0 遮挡判据的两个「可数跳过」（重要，别误解成放宽）

遮挡判定会**跳过**两类元素，但跳过一律记账（`skippedSelfScroll` / `skippedClipped`，
页面级计数写进 `summary`，如 `PASS (skipped self-scroll=1 clipped=1)`）：

- `self-scroll`：审计为了看见该元素而**横向滚动**了容器。横向滚动会把内容推进
  `position: sticky` 的冻结列下方，此时"被挡住"是冻结列的正常行为（路由矩阵的行标题列就是这样）。
- `clipped`：元素被滚动/裁剪祖先裁掉（可见区域 < 2×2），或命中结果落在**祖先**上。
  祖先在 CSS 绘制顺序里永远在自己后代之下，不可能盖住后代 —— 命中祖先说明该点没绘制该元素。

判据本身有没有被改松，由 `tests/criteria-selfcheck.spec.ts` 反向证明：
注入全屏浮层后 `occluded` **必须被抓到**；正常元素**不许**误报。

每个组合都留一张截图 `<engine>-<viewport>-<page>.png` + 一份结果 JSON。

### 3.1 视口矩阵（用户 2026-12-12 定的比例表）

| 比例 | 横屏 | 竖屏 | 代表设备 |
| --- | --- | --- | --- |
| 4:3 / 3:4 | 1024×768 | 768×1024 | iPad、老显示器 |
| 16:10 / 10:16 | 1280×800 | 800×1280 | 笔记本、平板 |
| 3:2 / 2:3 | 1440×960 | 960×1440 | Surface |
| 16:9 / 9:16 | 1920×1080 | 360×640、412×732 | 显示器、小屏手机 |
| 18:9 / 9:18 | 720×360 | 360×720 | 全面屏手机 |
| 22:9 / 9:22 | 880×360 | 360×880 | 超长条手机（用户这台） |

手机档带 `hasTouch: true`（等价 `pointer: coarse`）——路由矩阵的 `--pin` hack 只在
`max-width:767px` 或 `pointer:coarse` 下生效，不开触摸会把横屏手机跑成假绿。

分层：`matrix` Phase 1 = chromium × 全 13 视口 × 11 页面；`matrix` Phase 2 = webkit/firefox × 4 代表视口；
Phase 3 = `/routing` × 全 13 视口 × 3 个滚动位置；DPR = 1280×800 固定视口 × 8 档 DPR（故意只跑 chromium）。
除 `matrix` 外，Phase 2 还跑 §2.4 列出的专项 spec（各自固定视口/引擎；`write-path` 每引擎单独起栈）。

---

## 4. 已知限制（别当成"全绿"）

- **本地默认栈没有 rt-host**：`/api/routing` 在 Windows 上是空表，所以路由矩阵专项
  用 `fixtures/device-routing.json`（由真机 `model.json` 派生）**顶替 GET /api/routing**；
- **engine/设备相关页面**在本地大量显示"未知"，这是宿主能力缺失，不是前端 bug；
- **`matrix` 的 webkit/firefox 只在 4 个代表视口跑**（全 13 视口 × 3 引擎 = 462 次，太慢）；其余专项按各自 spec；
- **真实设备写路径/声学仍未自动化**：`write-path` 走真实 client + 真 daemon（本地临时栈，rt-host 目标为 process，多处 503 是宿主缺失）；mock 配置覆盖契约；N150 真写回读与 `device-smoke` 需要 `KHAEN_DEPLOY_PASSWORD`/`KHAEN_AUDIT_PASSWORD`，没凭据时 5 条 device-smoke 全 skip（不是通过）；
- **按设计跳过的项**（出现 skipped 不等于失败）：Firefox 上 `write-path` 的顶栏「应用全部」失败保留 daemon code+message 整条与写接口全覆盖的 `routing-apply` 一格（Playwright Firefox 报 pointer:coarse，触屏守卫忽略滚轮）、`routing-matrix-state` 的「桌面滚轮改一格」一条（另有 Firefox `routing-mobile-edit` 覆盖路由写）；`audit` 的 volume 写用例（process 目标无软件总音量，真实写由 write-path/device-smoke 覆盖）；`device-smoke` 无凭据 5 条跳过；
- **`dpr.spec.ts` 故意只跑 chromium**（8 档 DPR 全页扫描太慢）；三引擎 DPR 行为另案；
- 审计栈的 `KHAEN_MEASURE_BACKEND=fake` 不出声；`/api/system/logs` 在无 journalctl 的机器上 503 属环境能力缺失（错误展示已实测；CI runner 上正常 200）。

---

## 5. 目录

```
e2e/
├── playwright.config.ts            默认真 daemon 栈 + 三引擎 project
├── playwright.device.config.ts     对 N150 的 device-smoke（无 globalSetup）
├── playwright.compare.config.ts    第 4 步对比（mock-auth-server 8941 + vite dev 8942）
├── playwright.acceptance.config.ts prototype-v2 逐页验收 + 四步主链路（8931/8932，mock SSE）
├── playwright.mock.config.ts       WebUI 控件动态巡检（8801/8802）
├── playwright.audit.config.ts      真 daemon 全页审计（本地临时栈、fake 测量后端）
├── global-setup.ts / global-teardown.ts + global-setup-audit.ts / global-teardown-audit.ts
├── lib/                            stack / checks / key-elements / viewports / run / calib-mock 等
├── scripts/
│   ├── e2e.sh                      CI/本地真 daemon 入口（all / 1 / 2 / 3 / dpr / bugs / selfcheck / 4）
│   └── mock-auth-server.mjs        mock 后端（含 opt-in /api/events SSE）
├── tests/
│   ├── matrix.spec.ts              视口全矩阵（Phase 1/2）
│   ├── layout-quality.spec.ts      布局质量（英文正文/纵向/页高）
│   ├── acceptance-v2*.spec.ts      prototype-v2 验收：逐页/四步/触屏/确认/真 daemon 11 页
│   ├── calibration-v3.spec.ts      真 daemon 四步主链路（三视口）
│   ├── compare-step.spec.ts        第 4 步三曲线/缺失态/失败态（mock）
│   ├── write-path.spec.ts          真实 client + CSRF + 2xx 回读 + 结构化错误
│   ├── routing-*.spec.ts / aes67-layout / webui-* / update / format-apply-error / mobile-page-height / known-bugs / dpr / criteria-selfcheck
│   ├── webui-controls.spec.ts      121 控件动态巡检（mock）
│   ├── webui-audit-vm.spec.ts      12 路由真 daemon 全页审计
│   └── device-smoke.spec.ts        真设备门禁（凭据只从环境变量读）
├── fixtures/                       真机状态只读快照（model / aes67-input / 派生 routing）
└── package.json
```

---

## 6. 部署门禁 · 第三段：对**设备**跑（D-042）

本工程默认跑的是**本地临时栈**（globalSetup 起）。部署门禁要求的第 3 段是**对设备**跑，
用**另一份配置**（没有 globalSetup，不会拿本地栈顶替设备）：

```bash
cd e2e
BASE_URL=http://192.168.63.222 \
KHAEN_DEPLOY_PASSWORD='<设备管理员密码>' \
  npm run test:device            # = playwright test --config=playwright.device.config.ts
```

- 只跑 `tests/device-smoke.spec.ts`（5 条用例），单 worker 串行；
- 凭据只从环境变量读（`KHAEN_DEPLOY_PASSWORD`，可用 `KHAEN_DEVICE_PASSWORD_ENV` 改名字），不落盘；
- **没凭据时 5 条用例全部 skip**——那不是通过，是「没验收」；
- 判据与「哪条历史低级错误由谁兜住」见 `docs/DEPLOY-GATE.md`。

判据摘要：每个路由都渲染出主内容 + console/pageerror/404 为 0；`/volume` 真的点一次滑杆 →
无 403 + 回读一致 + 还原；折叠侧栏后与主内容不相交；路由矩阵横向 0/中/最大三处表头不压格子。
**不点静音开关**（解除静音是出声前置动作，门禁不许顺手把设备解除静音）。
