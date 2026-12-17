#!/usr/bin/env bash
# khaen WebUI E2E 入口（CI 与本地共用）。
#
# 前置：khaen-daemon 已构建、webui/dist 已构建（CI 里由前面的 step 负责）。
# 本脚本只负责：按阶段跑测试（栈的起停由 Playwright globalSetup/globalTeardown 做）。
#
# 用法：
#   bash scripts/e2e.sh                 # 全量（CI 用这个）
#   PHASE=1 bash scripts/e2e.sh         # Phase 1: chromium 13 视口 × 11 页面
#   PHASE=2 bash scripts/e2e.sh         # Phase 2: webkit + firefox（matrix + layout-quality + calibration-v3 + mobile-page-height + acceptance-v2-daemon + format-apply-error + webui-inputs-stick + webui-aes67-buffer-latency + aes67-layout + routing-mobile-edit + routing-matrix-state + routing-pin + update + known-bugs + criteria-selfcheck）
#   PHASE=3 bash scripts/e2e.sh         # Phase 3: 路由矩阵横向滚动专项
#   PHASE=4 bash scripts/e2e.sh         # 写路径（真实 client + 真实 CSRF）与 CSRF 负向用例
#   PHASE=dpr bash scripts/e2e.sh       # 高分屏 DPR 扫描
#   PHASE=bugs bash scripts/e2e.sh      # 四个已知 bug 定点取证
#   SKIP_PHASE2=1 ...                   # CI 只装了 chromium 时用
set -euo pipefail

cd "$(dirname "$0")/.."

export KHAEN_E2E_PORT="${KHAEN_E2E_PORT:-8799}"
PHASE="${PHASE:-all}"

echo "[e2e] phase=$PHASE port=$KHAEN_E2E_PORT"

case "$PHASE" in
  1)   npx playwright test --project=chromium tests/matrix.spec.ts ;;
  2)
    npx playwright test --project=webkit --project=firefox tests/matrix.spec.ts tests/layout-quality.spec.ts tests/calibration-v3.spec.ts tests/mobile-page-height.spec.ts tests/acceptance-v2-daemon.spec.ts tests/format-apply-error.spec.ts tests/webui-inputs-stick.spec.ts
    npx playwright test --project=webkit --project=firefox tests/aes67-layout.spec.ts tests/routing-mobile-edit.spec.ts tests/routing-matrix-state.spec.ts tests/routing-pin.spec.ts tests/update.spec.ts tests/known-bugs.spec.ts
    npx playwright test --project=webkit --project=firefox --workers=1 tests/webui-aes67-buffer-latency.spec.ts
    # T423：写路径（真实 client + CSRF）扩到 webkit/firefox；写接口全覆盖断言新栈曲线 total=1 / jobs total=1，
    # 必须每个引擎各自起一份全新栈（单独 npx 调用、顺序执行），不能把两引擎并进同一次多 project 运行。
    npx playwright test --project=webkit tests/write-path.spec.ts
    npx playwright test --project=firefox tests/write-path.spec.ts
    npx playwright test --project=webkit --project=firefox tests/criteria-selfcheck.spec.ts
    ;;
  3)   npx playwright test --project=chromium tests/routing-pin.spec.ts ;;
  dpr) npx playwright test --project=chromium tests/dpr.spec.ts ;;
  bugs) npx playwright test --project=chromium tests/known-bugs.spec.ts ;;
  selfcheck) npx playwright test --project=chromium tests/criteria-selfcheck.spec.ts ;;
  4) npx playwright test --project=chromium tests/write-path.spec.ts ;;
  all)
    rc=0
    # 逐段跑：某段失败也继续跑完，最后统一返回非零（一次只看第一段失败太费时间）
    npx playwright test --project=chromium tests/matrix.spec.ts    || rc=1
    npx playwright test --project=chromium tests/routing-pin.spec.ts || rc=1
    npx playwright test --project=chromium tests/dpr.spec.ts       || rc=1
    npx playwright test --project=chromium tests/known-bugs.spec.ts || rc=1
    # Phase 4：写路径（真实 client + 真实 CSRF）。0.2.13 的 403 就是只读 E2E 漏掉的。
    npx playwright test --project=chromium tests/write-path.spec.ts || rc=1
    # 四步校准页真 daemon 验收（三视口；关键控件/键盘/后端拒收 E_TARGET_CURVE_INVALID+E_TGT_*/保存回读/求解/应用；T417 起进 CI）。
    npx playwright test --project=chromium tests/calibration-v3.spec.ts || rc=1
    # 属性页输入/应用/回读：T412 起进 CI（2xx 回读一致 + 回读不一致报错），同时钉住旧页本机任务名。
    npx playwright test --project=chromium tests/webui-inputs-stick.spec.ts || rc=1
    # 路由矩阵展开/铺满/显式滤波回归（T405；T413 起进 CI——此前只在本地跑，CI 漏回归）。
    npx playwright test --project=chromium tests/routing-matrix-state.spec.ts || rc=1
    # 格式页「应用」失败 toast/顶栏保留 daemon 原文（T407；T413 起进 CI）。
    npx playwright test --project=chromium tests/format-apply-error.spec.ts || rc=1
    # AES67 页布局回归（三视口审计 + 列宽/结构/日志链接；T414 起进 CI）。
    npx playwright test --project=chromium tests/aes67-layout.spec.ts || rc=1
    # AES67 缓冲目标延迟：逐字输入 12.5 真回读（真 daemon 写设置文件；T414 起进 CI）。
    npx playwright test --project=chromium tests/webui-aes67-buffer-latency.spec.ts || rc=1
    # 路由页手机列表式编辑器 + 桌面矩阵可读性（2xx 回读 + CSRF 负向；T414 起进 CI）。
    npx playwright test --project=chromium tests/routing-mobile-edit.spec.ts || rc=1
    # 手机页高收敛/折叠组（/devices、/attrs；T414 起进 CI）。
    npx playwright test --project=chromium tests/mobile-page-height.spec.ts || rc=1
    # 一键更新写路径（假后端 202→进度→succeeded；T414 起进 CI）。
    npx playwright test --project=chromium tests/update.spec.ts || rc=1
    # 布局质量判据（三视口 × aes67/volume/routing；AES67 页高预算 + 正文英文/纵向判据；T415 起进 CI）。
    npx playwright test --project=chromium tests/layout-quality.spec.ts || rc=1
    # 真 daemon 数据下 11 页 × 3 视口逐页布局走查（T415 起进 CI；证据路径可用 KHAEN_ACCEPT_EVIDENCE 改）。
    npx playwright test --project=chromium tests/acceptance-v2-daemon.spec.ts || rc=1
    # 判据自检放最后：它证明遮挡检测本身还活着（防"为了跑绿放宽判据"）
    npx playwright test --project=chromium tests/criteria-selfcheck.spec.ts || rc=1
    if [ "${SKIP_PHASE2:-0}" != "1" ]; then
      npx playwright test --project=webkit --project=firefox tests/matrix.spec.ts || rc=1
      # Phase 2 也跑布局质量判据与真 daemon 四步校准（T419 起；此前只锁 chromium，多引擎只覆盖 matrix）。
      npx playwright test --project=webkit --project=firefox tests/layout-quality.spec.ts || rc=1
      npx playwright test --project=webkit --project=firefox tests/calibration-v3.spec.ts || rc=1
      # T420：手机页高/折叠分组 + 真 daemon 11 页 × 3 视口也扩到 webkit/firefox（证据文件名按引擎隔离）。
      npx playwright test --project=webkit --project=firefox tests/mobile-page-height.spec.ts || rc=1
      npx playwright test --project=webkit --project=firefox tests/acceptance-v2-daemon.spec.ts || rc=1
      # T421：格式页失败原文（证据按引擎隔离）+ 输入框/应用回读也扩到 webkit/firefox。
      npx playwright test --project=webkit --project=firefox tests/format-apply-error.spec.ts tests/webui-inputs-stick.spec.ts || rc=1
      # AES67 缓冲目标延迟会写本地临时 daemon 的设置文件：两引擎 --workers=1 串行，避免并发写同一份设置。
      npx playwright test --project=webkit --project=firefox --workers=1 tests/webui-aes67-buffer-latency.spec.ts || rc=1
      # T422：AES67 布局、路由手机编辑/矩阵状态、路由钉列、一键更新、已知 bug 取证也扩到 webkit/firefox。
      # 证据都按引擎命名；routing-matrix-state 的「滚轮改一格」在 Firefox 因 Playwright 报 pointer:coarse 而按设计跳过（其余判据仍跑）。
      npx playwright test --project=webkit --project=firefox tests/aes67-layout.spec.ts tests/routing-mobile-edit.spec.ts tests/routing-matrix-state.spec.ts tests/routing-pin.spec.ts tests/update.spec.ts tests/known-bugs.spec.ts || rc=1
      # T423：写路径也扩到 webkit/firefox。写接口全覆盖依赖全新 daemon 状态（目标曲线/job total=1），
      # 每个引擎单独起栈、顺序执行（证据名已按引擎后缀隔离）。
      npx playwright test --project=webkit tests/write-path.spec.ts || rc=1
      npx playwright test --project=firefox tests/write-path.spec.ts || rc=1
      # T424：判据自检（遮挡/误报/一字一行/长英文段落）也扩到 webkit/firefox，证明判据在三引擎都活着。
      npx playwright test --project=webkit --project=firefox tests/criteria-selfcheck.spec.ts || rc=1
    fi
    exit "$rc"
    ;;
  *) echo "unknown PHASE: $PHASE" >&2; exit 2 ;;
esac
