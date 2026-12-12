# khaen WebUI E2E（真实浏览器）

用 Playwright 在**真实浏览器**里跑 khaen WebUI：多引擎 × 多视口 × 多 DPR，重点检查
「元素**真的看得见**（没被别的元素挡住）」，而不只是「元素存在 / 没有 console error / 不横向溢出」。

建立这个工程的原因：旧的 728 个逻辑单测 + `vue-tsc` 类型检查都**查不出「被挡住」**。
路由矩阵左侧行标题被推到格子上、文字盖住格子这种事，在旧判据下全绿，最后是用户自己发现的。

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
# 1) 构建 daemon（webui/dist 会被编译期嵌进二进制，所以要先构建前端）
cd webui && npm ci && npm run build && cd ..
cargo build -p khaen-daemon

# 2) 装 Playwright 与浏览器
cd e2e && npm ci
npx playwright install chromium          # CI 只装这个
npx playwright install webkit firefox    # 本地要跑 Safari/Firefox 才装
```

### 2.2 跑

```bash
cd e2e
npx playwright test --project=chromium tests/matrix.spec.ts          # Phase 1
npx playwright test --project=webkit --project=firefox tests/matrix.spec.ts   # Phase 2
npx playwright test --project=chromium tests/routing-pin.spec.ts     # Phase 3
npx playwright test --project=chromium tests/dpr.spec.ts             # 高分屏
npx playwright test --project=chromium tests/known-bugs.spec.ts      # 四个已知 bug
```

或用脚本一次跑全：

```bash
bash scripts/e2e.sh              # 全量
PHASE=1 bash scripts/e2e.sh      # 只跑 Phase 1
SKIP_PHASE2=1 bash scripts/e2e.sh   # CI（只装了 chromium）
```

产物：截图与结果 JSON 落在 `HANDOFF/<date>-khaen-webui-e2e/evidence/`
（可用 `KHAEN_E2E_EVIDENCE` 覆盖），Playwright 报告在 `.tmp/playwright-report`。

### 2.3 环境变量

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `KHAEN_E2E_PORT` | 8799 | 本地栈端口（同一时间只能跑一个 Playwright 进程，用锁文件挡住并发） |
| `KHAEN_E2E_WORKERS` | 4（CI 2） | 并发 worker 数 |
| `KHAEN_E2E_EVIDENCE` | HANDOFF 证据目录 | 截图/结果落盘位置 |
| `KHAEN_DAEMON_BIN` | `target/debug/khaen-daemon` | 指定 daemon 二进制 |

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

分层：Phase 1 = chromium × 全 13 视口 × 11 页面；Phase 2 = webkit/firefox × 4 代表视口；
Phase 3 = `/routing` × 全 13 视口 × 3 个滚动位置；DPR = 1280×800 固定视口 × 8 档 DPR。

---

## 4. 已知限制（别当成"全绿"）

- **本地栈没有 rt-host**：`/api/routing` 在 Windows 上是空表，所以路由矩阵专项
  用 `fixtures/device-routing.json`（由真机 `model.json` 派生）**顶替 GET /api/routing**；
- **engine/设备相关页面**在本地大量显示"未知"，这是宿主能力缺失，不是前端 bug；
- **webkit/firefox 只在 4 个代表视口跑**（全 13 视口 × 3 引擎 = 462 次，太慢）；
- 本工程**只做只读交互**：不点保存/应用/静音/改路由/校准；
- 尚未接入 CI（等基线稳定、bug 修完再接）。

---

## 5. 目录

```
e2e/
├── playwright.config.ts        三种引擎 project + globalSetup/Teardown
├── global-setup.ts             起本地临时栈
├── global-teardown.ts          停栈 + 删临时目录
├── lib/
│   ├── stack.ts                daemon 生命周期 + 会话 + storageState + 并发锁
│   ├── checks.ts               几何可见 / 遮挡 / 截断 / 区域重叠 判据实现
│   ├── key-elements.ts         每页"用户必须看到才能操作"的元素清单
│   ├── viewports.ts            视口 / 页面 / DPR 矩阵定义
│   └── run.ts                  上下文、console 采集、截图与结果落盘
├── tests/
│   ├── matrix.spec.ts          Phase 1/2 全矩阵
│   ├── routing-pin.spec.ts     Phase 3 路由矩阵横向滚动专项
│   ├── dpr.spec.ts             高分屏 DPR 扫描
│   └── known-bugs.spec.ts      四个已知 bug 定点取证
├── fixtures/                   真机状态只读快照（model / aes67-input / 派生 routing）
└── scripts/e2e.sh              CI/本地入口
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

