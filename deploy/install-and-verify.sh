#!/usr/bin/env bash
# khaen 一条命令装机 + 验收（工作站的 bash 脚本；**不**在设备上运行本脚本）
#
# 依据：D-042（部署门禁三段，红则不部署）。本脚本把「第 2 段装机」的历史低级错误变成机器步骤：
# 预检 -> 上传 -> 设备校验 -> 安装 -> **重启 rt-host** -> 等就绪 -> **等静音恢复** -> 跑门禁。
# 门禁本身仍是 deploy/verify-deploy.sh（本脚本只负责按正确顺序调用它并透传退出码）。
#
# 用法：
#   deploy/install-and-verify.sh --release <tar.gz|解包目录> --ssh <user@host> --base-url <url> \
#       [--expect <ver>] [--no-restart-rt-host] [--dry-run] [--self-test]
#
# 凭据只从环境变量读（不落盘、不进 argv）：
#   KHAEN_DEPLOY_PASSWORD  设备管理员密码。给了才能读 GET /api/status 的 restore_state /
#                          blocked_reason（该端点要登录会话）；没给则回退到设备侧 python3 读控制
#                          socket（只能核对 mute=false）。同一变量也被 verify-deploy.sh 使用。
#
# ---------------------------------------------------------------------------
# 为什么必须重启 rt-host（2026-11-26 真机踩过）
# ---------------------------------------------------------------------------
# deploy/install.sh 只切换 /opt/khaen/current 并重启**控制面** khaen-daemon；
# **数据面** khaen-rt-host 是独立 systemd unit，换版后进程镜像不会自己变——于是「装了新版、
# 跑的还是旧版」，网页/healthz 都绿、声音却来自旧二进制。2026-11-26 就是这样被部署门禁抓到的
# （verify-deploy.sh 第 3 项查 readlink /proc/<pid>/exe 与启动时刻晚于安装时刻）。
# 所以本脚本在 install.sh 之后**总是** systemctl restart khaen-rt-host（除非显式
# --no-restart-rt-host）；不重启的部署不算部署完。
#
# 为什么必须等静音恢复（2026-12-13 三次手工装机里两次出问题）
# ---------------------------------------------------------------------------
# rt-host 每次（重新）启动都按 KHAEN_START_MUTED=1 **fail-closed 静音**（安全设计，不改）。
# 0.2.18+ 的 daemon 静音恢复看门狗（T42，docs/API.md §14）会先等 plan_watch.in_sync=true
# （方案重推完成，<1 s），再按 model.json 里持久化的用户意图 desired_mute 恢复 mute；
# 期望出声时失败最多重试 3 次，仍失败记 failed 并退避；遇到设备缺失/安全故障/进程内引擎
# 目标时记 **blocked** 且**绝不**解除静音。
# 也就是说：重启 rt-host 之后**立刻**看状态往往还是 pending，必须等；不等的后果就是
# 「装完用户听不到声音，以为自己按了静音/以为装机坏了」。历史上有两次就是忘了这一步。
# 本脚本等 restore_state 到终态（restored / blocked / disabled / failed，超时 30 s）：
#   - restored  -> 通过（用户意图已恢复成实际状态）；
#   - blocked   -> **照实报**：引擎是安全的，但没有恢复出声（打印 blocked_reason），不强行解除；
#   - disabled  -> KHAEN_MUTE_RESTORE=0，看门狗关闭，判 SKIP 并说明；
#   - failed    -> 发过但没被回执/回读确认（已在退避重试），判 FAIL（用户可能听不到声音）。
# 没给密码时读不到 restore_state，只能等控制 socket 的 mute=false；超时判 FAIL 并在输出里
# 说明「给 KHAEN_DEPLOY_PASSWORD 才能区分『用户意图静音』与『没恢复』」。
#
# 其它纪律（都是实测教训，别改回去）
# ---------------------------------------------------------------------------
# 1. **不自动重试安装阶段**：scp 可以重试（幂等覆盖），但 install.sh 中途断连会留下「到底装没装」
#    的不确定状态，且 install.sh 对同名 release 目录会拒绝覆盖（这是设计），重试只会得到一个
#    看不懂的错。所以安装阶段一次到位：失败就如实报错并停（绝不「尽力而为」）。
# 2. **远程命令合并成少数几次 ssh**：2026-12-13 实测设备 sshd 在短时间多次连接后会偶发
#    Connection closed，逐检查一次 ssh 会把一次装机打成几十次连接。本脚本：scp 1 次
#    （tar + sha 一起传）、ssh 1 次（校验 + 解包 + 安装 + 重启 rt-host 合成一个远端脚本）、
#    ssh <=1 次（没密码时读控制 socket 的静音等待）。verify-deploy.sh 自己的连接另计。
# 3. **参数/依赖问题用退出码 2**，设备侧问题用 1；被 || true 吞掉就等于没有门禁。
# 4. 本脚本不碰声卡/CueMix/ALSA 音量：唯一设备侧写操作是 install.sh（写 /opt、/etc、systemd）
#    与 systemctl restart khaen-rt-host；重启后按用户持久意图恢复静音是 T42 的产品行为，
#    不是脚本自己解除静音。
#
# 退出码：
#   0 = 每一步都 PASS（可能有 SKIP；SKIP 不是通过，必须逐条写进交接报告）
#   1 = 至少一步 FAIL（明细逐条打印）
#   2 = 参数/依赖/前置问题（用法错、缺 tar/ssh/scp/curl、发布件不存在、门禁脚本自己报 2）
#
# 依赖：bash + tar + sha256sum + (真跑时) ssh + scp + curl。**脚本本体不用 Python**（D-032）；
# 设备侧只有控制 socket 兜底用到设备自带的 python3（与 verify-deploy.sh 同一条豁免）。
#
# 自检：--self-test 不连设备，验证参数解析 / 步骤编排 / JSON 标量提取 / 静音状态分类 /
#       安装脚本生成 / dry-run 不产生任何远程调用（用假 ssh/scp/curl 断言）。
# 冒烟：--dry-run 只做本地预检并打印将要执行的命令，不连设备。
set -uo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" >/dev/null 2>&1 && pwd)"
SCRIPT_PATH="$SCRIPT_DIR/$(basename -- "${BASH_SOURCE[0]:-$0}")"

# ---------------- 默认值与全局状态 ----------------
RELEASE_ARG=""
RELEASE_ABS=""
SSH_TARGET=""
BASE_URL=""
EXPECT_RAW=""
EXPECTED_VERSION=""
DRY_RUN=0
SELF_TEST=0
HELP=0
RESTART_RT_HOST=1
PASSWORD_VAR="KHAEN_DEPLOY_PASSWORD"
SSH_TIMEOUT=10
WAIT_HEALTH_TIMEOUT=60
WAIT_MUTE_TIMEOUT=30
DEVICE_TMP="/tmp"
DEVICE_UNPACK_ROOT="/tmp/khaen-install-verify"
RT_UNIT="khaen-rt-host"
RT_SOCKET="/run/khaen/rt-host.sock"
STEP_TOTAL=8
declare -a STEP_NAMES=( "" "预检" "上传" "设备校验" "安装" "重启 rt-host" "等就绪" "等静音恢复" "门禁" )
declare -a STEP_STATUS=( "" "" "" "" "" "" "" "" "" )
declare -a STEP_DETAIL=( "" "" "" "" "" "" "" "" "" )
declare -a FAILS=()
declare -a SKIPS=()
declare -a WARNS=()
HALT_RC=0
LOCAL_ROOT=""
BODY_FILE=""
JAR=""
DEVICE_LOG=""
SSH_ERR=""
TAR=""
SHA=""
PKG=""
PKG_DIR=""
REMOTE_TAR=""
REMOTE_SHA=""

cleanup() {
  if [[ -n "$LOCAL_ROOT" && -d "$LOCAL_ROOT" ]]; then
    rm -rf "$LOCAL_ROOT"
  fi
}
trap cleanup EXIT

usage() {
  cat <<'USAGE'
用法：
  deploy/install-and-verify.sh --release <tar.gz|解包目录> --ssh <user@host> --base-url <url> \
      [--expect <ver>] [--no-restart-rt-host] [--dry-run] [--self-test]

必填：
  --release <path>   发布件：tar.gz，或已解包的 khaen-<ver>-linux-<arch> 目录（目录会重新打包，
                     manifest 仍由设备上的 install.sh 校验；包的 sha 是新算的）。
  --ssh <target>     设备 SSH 目标（user@host，通常是 root@192.168.63.222）。
                     走 BatchMode：不接受交互式密码/主机密钥确认，先配好密钥与 known_hosts。
  --base-url <url>   daemon HTTP 基址（如 http://192.168.63.222）；/healthz 与 /api/status 用。

可选：
  --expect <ver>     期望版本（v0.2.19 或 0.2.19）。缺省从发布件 manifest 读；给了就必须一致。
  --no-restart-rt-host  不重启 khaen-rt-host（步骤 5、7 判 SKIP）。默认**必须**重启，否则跑的还是
                     旧数据面二进制（2026-11-26 踩过）。
  --dry-run          只打印将要执行的命令，不连设备（本地预检仍然执行：解包/校验/读 manifest）。
  --self-test        不连设备，验证参数解析与步骤编排（>=10 条断言，可用于 CI）。
  --help, -h         打印本用法。

环境变量：
  KHAEN_DEPLOY_PASSWORD  设备管理员密码（可选）。给了才能读 /api/status 的 restore_state /
                         blocked_reason；不给则回退设备侧 python3 读控制 socket（只能核对 mute=false）。
                         verify-deploy.sh 也用同一个变量。

步骤（任一步失败即停，绝不「尽力而为」）：
  1 预检      tar 可读；有 <tar>.sha256 就先校验；解包到临时目录（幂等清旧同名目录）；读 manifest；
              检查 deploy/install.sh 与三个可执行都在（历史错误 #1：没解包就调 install.sh）。
  2 上传      scp 包 + sha 到设备 /tmp（一次 scp 传两个文件）。
  3 设备校验  设备上 sha256sum -c，不符即停。
  4 安装      bash <设备解包目录>/deploy/install.sh <设备 /tmp 下的 tar>。
  5 重启      systemctl restart khaen-rt-host（除非 --no-restart-rt-host）。
  6 等就绪    轮询 /healthz 到 2xx 且 version == 期望（超时 60 s）。
  7 等静音    读 /api/status（要密码）等 restore_state 终态，或设备侧 python3 读控制 socket 等
              mute=false（超时 30 s）；blocked 打印 blocked_reason 并如实说「引擎安全但没恢复出声」。
  8 门禁      调用同目录 verify-deploy.sh（存在时）并透传其退出码。

退出码：0=全过（可能有 SKIP）；1=有 FAIL；2=参数/依赖/前置问题。
USAGE
}

# ---------------- 输出与记账 ----------------
section() { printf '\n==> %s\n' "$*"; }
note() { printf '       %s\n' "$*"; }
err() { printf 'ERROR: %s\n' "$*" >&2; }

step_emit() {
  local index="$1" status="$2"
  shift 2
  STEP_STATUS[index]="$status"
  STEP_DETAIL[index]="$*"
  printf '[%s] 步骤 %d/%d %s：%s\n' "$status" "$index" "$STEP_TOTAL" "${STEP_NAMES[index]}" "$*"
  case "$status" in
    FAIL) FAILS+=("步骤 $index ${STEP_NAMES[index]}：$*") ;;
    SKIP) SKIPS+=("步骤 $index ${STEP_NAMES[index]}：$*") ;;
  esac
}
step_pass() { step_emit "$1" PASS "${@:2}"; }
step_fail() { step_emit "$1" FAIL "${@:2}"; }
step_skip() { step_emit "$1" SKIP "${@:2}"; }
step_dry() { step_emit "$1" DRY-RUN "${@:2}"; }
step_warn() {
  WARNS+=("$*")
  printf '[WARN] %s\n' "$*"
}

skip_remaining() {
  local from="$1" reason="$2" i
  for ((i = from; i <= STEP_TOTAL; i++)); do
    if [[ -z "${STEP_STATUS[i]:-}" ]]; then
      step_skip "$i" "$reason"
    fi
  done
}

# ---------------- 小工具 ----------------
norm_version() { printf '%s' "$1" | tr -d '[:space:]' | sed -E 's/^[vV]//'; }

# 发布件目录名 khaen-<ver>-linux-<arch> -> 版本号。非该形状返回 1。
version_from_pkg_name() {
  local pkg="$1" rest
  case "$pkg" in
    khaen-*-linux-x86_64) rest="${pkg#khaen-}"; rest="${rest%-linux-x86_64}" ;;
    khaen-*-linux-aarch64) rest="${pkg#khaen-}"; rest="${rest%-linux-aarch64}" ;;
    *) return 1 ;;
  esac
  [[ -n "$rest" ]] || return 1
  printf '%s' "$rest"
}

arch_from_target() {
  case "$1" in
    x86_64-*|amd64-*) printf 'x86_64' ;;
    aarch64-*|arm64-*) printf 'aarch64' ;;
    *) return 1 ;;
  esac
}

# 从 JSON 文本里取顶层标量（只取部署门禁用得到的字段；不做通用解析，D-032 不新增 Python）。
# 提取失败返回空串，由调用方判「字段缺失」——不把缺失折成默认值（D-008）。
json_str() { printf '%s' "$1" | tr -d '\n\r' | sed -n 's/.*"'"$2"'"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | tail -n 1; }
json_bool() { printf '%s' "$1" | tr -d '\n\r' | sed -n 's/.*"'"$2"'"[[:space:]]*:[[:space:]]*\(true\|false\).*/\1/p' | tail -n 1; }
json_null() { printf '%s' "$1" | tr -d '\n\r' | grep -q '"'"$2"'"[[:space:]]*:[[:space:]]*null'; }
json_escape() {
  local value="$1"
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  printf '%s' "$value"
}

# /healthz 判据：2xx 且 version == 期望（v 前缀归一）。
health_matches() {
  local code="$1" body="$2" want="$3" version
  [[ "$code" =~ ^2[0-9][0-9]$ ]] || return 1
  version="$(json_str "$body" version)"
  [[ -n "$version" ]] || return 1
  [[ "$(norm_version "$version")" == "$(norm_version "$want")" ]]
}

# restore_state -> 处理类别（见文件头与 docs/API.md §14）。
restore_class() {
  case "$1" in
    restored) printf 'pass' ;;
    blocked) printf 'blocked' ;;
    disabled) printf 'skip' ;;
    failed) printf 'fail' ;;
    pending) printf 'wait' ;;
    "") printf 'missing' ;;
    *) printf 'unknown' ;;
  esac
}

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || {
    err "缺少依赖：$1（$2）"
    exit 2
  }
}

# ---------------- 参数解析 ----------------
# 返回 2 = 参数问题（调用方决定退出）；HELP/SELF_TEST 交给 main。
parse_args() {
  local -a expanded=()
  local arg
  for arg in "$@"; do
    case "$arg" in
      --*=*) expanded+=("${arg%%=*}" "${arg#*=}") ;;
      *) expanded+=("$arg") ;;
    esac
  done
  set -- ${expanded[@]+"${expanded[@]}"}

  while (($# > 0)); do
    case "$1" in
      --release)
        [[ $# -ge 2 ]] || { err "--release 缺少值"; return 2; }
        RELEASE_ARG="$2"; shift 2 ;;
      --ssh)
        [[ $# -ge 2 ]] || { err "--ssh 缺少值"; return 2; }
        SSH_TARGET="$2"; shift 2 ;;
      --base-url)
        [[ $# -ge 2 ]] || { err "--base-url 缺少值"; return 2; }
        BASE_URL="$2"; shift 2 ;;
      --expect)
        [[ $# -ge 2 ]] || { err "--expect 缺少值"; return 2; }
        EXPECT_RAW="$2"; shift 2 ;;
      --no-restart-rt-host) RESTART_RT_HOST=0; shift ;;
      --dry-run) DRY_RUN=1; shift ;;
      --self-test) SELF_TEST=1; shift ;;
      --help|-h) HELP=1; shift ;;
      *) err "未知参数：$1（--help 看用法）"; return 2 ;;
    esac
  done

  if ((HELP)); then return 0; fi
  if ((SELF_TEST)); then return 0; fi

  [[ -n "$RELEASE_ARG" ]] || { err "缺少 --release <tar.gz|解包目录>"; return 2; }
  [[ -n "$SSH_TARGET" ]] || { err "缺少 --ssh <user@host>（设备侧检查全走它）"; return 2; }
  [[ -n "$BASE_URL" ]] || { err "缺少 --base-url <url>（/healthz 与 /api/status 要用）"; return 2; }
  case "$BASE_URL" in
    http://*|https://*) ;;
    *) err "--base-url 必须是 http(s):// 开头：$BASE_URL"; return 2 ;;
  esac
  BASE_URL="${BASE_URL%/}"
  if [[ ! -e "$RELEASE_ARG" ]]; then
    err "--release 指向的路径不存在：$RELEASE_ARG"
    return 2
  fi
  if [[ ! -r "$RELEASE_ARG" ]]; then
    err "--release 指向的路径不可读：$RELEASE_ARG"
    return 2
  fi
  return 0
}

# ---------------- 步骤 1：预检 ----------------
preflight() {
  section "步骤 1/$STEP_TOTAL 预检（本地）"
  local unpack_root="$LOCAL_ROOT/unpack"
  local version="" commit="" target="" arch="" pkg="" top="" sidecar="" sha_mode=""
  local manifest="" manifest_text="" binary="" pkg_version="" pkg_arch="" sha_label=""

  mkdir -p "$unpack_root" || { step_fail 1 "创建本地临时目录失败：$unpack_root"; return 1; }

  if [[ -d "$RELEASE_ARG" ]]; then
    # ---- 解包目录模式：manifest 是唯一事实来源；设备安装仍要 tar，所以这里重新打包 ----
    RELEASE_ABS="$(cd "$RELEASE_ARG" && pwd)"
    manifest="$RELEASE_ABS/manifest.json"
    if [[ ! -f "$manifest" || ! -r "$manifest" ]]; then
      step_fail 1 "解包目录里没有可读的 manifest.json：$RELEASE_ABS（不是 khaen-release/v1 发布件？）"
      return 1
    fi
    manifest_text="$(cat "$manifest")"
    version="$(norm_version "$(json_str "$manifest_text" version)")"
    commit="$(json_str "$manifest_text" commit)"
    target="$(json_str "$manifest_text" target)"
    if [[ -z "$version" ]]; then
      step_fail 1 "manifest.json 里没有 version"
      return 1
    fi
    if ! arch="$(arch_from_target "$target")"; then
      local target_label="$target"
      [[ -n "$target_label" ]] || target_label="<缺失>"
      step_fail 1 "manifest target 不受支持：$target_label（只认 x86_64 / aarch64）"
      return 1
    fi
    pkg="khaen-$version-linux-$arch"
    if [[ ! -f "$RELEASE_ABS/deploy/install.sh" ]]; then
      step_fail 1 "解包目录里没有 deploy/install.sh：$RELEASE_ABS（历史错误 #1：没解包就调 install.sh）"
      return 1
    fi
    for binary in khaen khaen-daemon khaen-rt-host; do
      if [[ ! -f "$RELEASE_ABS/bin/$binary" ]]; then
        step_fail 1 "解包目录缺少 bin/$binary：$RELEASE_ABS"
        return 1
      fi
    done
    PKG="$pkg"
    PKG_DIR="$unpack_root/$pkg"
    mkdir -p "$PKG_DIR"
    if ! cp -a "$RELEASE_ABS/." "$PKG_DIR/" 2>/dev/null; then
      cp -R "$RELEASE_ABS/." "$PKG_DIR/" || {
        step_fail 1 "复制解包目录到临时目录失败：$RELEASE_ABS"
        return 1
      }
    fi
    mkdir -p "$LOCAL_ROOT/upload"
    TAR="$LOCAL_ROOT/upload/$pkg.tar.gz"
    if ! tar -czf "$TAR" -C "$unpack_root" "$pkg"; then
      step_fail 1 "从解包目录重新打包失败：$TAR"
      return 1
    fi
    sha_mode="repacked"
    note "解包目录模式：重新打包为 $(basename "$TAR")（manifest 仍由设备上的 install.sh 校验；包 sha 是新算的，不是官方发布件 sha）"
  elif [[ -f "$RELEASE_ARG" ]]; then
    # ---- tar.gz 模式 ----
    RELEASE_ABS="$(cd "$(dirname "$RELEASE_ARG")" && pwd)/$(basename "$RELEASE_ARG")"
    local tar_base
    tar_base="$(basename "$RELEASE_ABS")"
    if [[ ! "$tar_base" =~ ^[A-Za-z0-9._-]+$ ]]; then
      step_fail 1 "发布件文件名含不安全字符（远程命令只接受 [A-Za-z0-9._-]）：$tar_base"
      return 1
    fi
    TAR="$RELEASE_ABS"
    top="$(tar -tzf "$TAR" 2>/dev/null | sed -n '1p')" || true
    top="${top%/}"
    if [[ -z "$top" || "$top" == */* ]]; then
      step_fail 1 "不是可读的 tar.gz 或顶层不是单一目录：$TAR"
      return 1
    fi
    local stray
    stray="$(tar -tzf "$TAR" 2>/dev/null | awk -v t="$top" 'index($0, t "/") != 1 && $0 != t { print; exit }')"
    if [[ -n "$stray" ]]; then
      step_fail 1 "tar 顶层不是单一目录（$top 之外还有条目：$stray）——解包目录与 tar 包路径不许混用"
      return 1
    fi
    if ! version="$(version_from_pkg_name "$top")"; then
      step_fail 1 "发布件顶层目录不是 khaen-<ver>-linux-<arch> 形状：$top"
      return 1
    fi
    pkg="$top"
    PKG="$pkg"

    # 官方 .sha256：有就**先**校验（历史错误 #2：解包目录与 tar 包路径混用会在这里暴露）。
    sidecar="$TAR.sha256"
    if [[ -f "$sidecar" ]]; then
      if ! (cd "$(dirname "$sidecar")" && sha256sum -c "$(basename "$sidecar")") >"$LOCAL_ROOT/sha-check.log" 2>&1; then
        local detail
        detail="$(tr '\n' ' ' <"$LOCAL_ROOT/sha-check.log" | tr -s ' ' | cut -c1-240)"
        [[ -n "$detail" ]] || detail="sha256sum -c 非 0"
        step_fail 1 "官方 .sha256 校验失败：$(basename "$sidecar")（$detail）——包损坏或 sha 文件与包名不匹配"
        return 1
      fi
      sha_mode="official"
      note "官方 .sha256 校验通过：$(basename "$sidecar")"
    else
      sha_mode="generated"
      note "没有 $(basename "$TAR").sha256：上传前本地新算一个（只证明传输完整，不证明来源）"
    fi

    # 解包到临时目录（幂等：先清旧的同名目录）。
    rm -rf "$unpack_root/$pkg"
    if ! tar -xzf "$TAR" -C "$unpack_root"; then
      step_fail 1 "解包失败：$TAR"
      return 1
    fi
    PKG_DIR="$unpack_root/$pkg"
  else
    step_fail 1 "--release 既不是文件也不是目录：$RELEASE_ARG"
    return 1
  fi

  # ---- 两种模式共用的布局检查（在「解包之后」做，历史错误 #1 在这里被机器抓住）----
  if [[ ! -f "$PKG_DIR/manifest.json" ]]; then
    step_fail 1 "解包目录里没有 manifest.json：$PKG_DIR"
    return 1
  fi
  manifest_text="$(cat "$PKG_DIR/manifest.json")"
  version="$(norm_version "$(json_str "$manifest_text" version)")"
  commit="$(json_str "$manifest_text" commit)"
  target="$(json_str "$manifest_text" target)"
  if [[ -z "$version" ]]; then
    step_fail 1 "manifest.json 里没有 version：$PKG_DIR"
    return 1
  fi
  if [[ -z "$commit" ]]; then
    step_fail 1 "manifest.json 里没有 commit：$PKG_DIR"
    return 1
  fi
  if [[ ! -f "$PKG_DIR/deploy/install.sh" ]]; then
    step_fail 1 "解包目录里没有 deploy/install.sh：$PKG_DIR（历史错误 #1：没解包就调 install.sh）"
    return 1
  fi
  for binary in khaen khaen-daemon khaen-rt-host; do
    if [[ ! -f "$PKG_DIR/bin/$binary" ]]; then
      step_fail 1 "解包目录缺少 bin/$binary：$PKG_DIR"
      return 1
    fi
  done
  if ! pkg_version="$(version_from_pkg_name "$(basename "$PKG_DIR")")"; then
    step_fail 1 "解包目录名不是 khaen-<ver>-linux-<arch> 形状：$(basename "$PKG_DIR")"
    return 1
  fi
  if [[ "$(norm_version "$pkg_version")" != "$version" ]]; then
    step_fail 1 "manifest version=$version 与包目录名版本=$pkg_version 不一致（装错包/改名过）"
    return 1
  fi
  if [[ -n "$target" ]]; then
    case "$(basename "$PKG_DIR")" in
      *-linux-x86_64) pkg_arch="x86_64" ;;
      *-linux-aarch64) pkg_arch="aarch64" ;;
      *) pkg_arch="" ;;
    esac
    if [[ -n "$pkg_arch" && "$pkg_arch" != "$(arch_from_target "$target" || true)" ]]; then
      step_fail 1 "包目录架构 $pkg_arch 与 manifest target $target 不一致"
      return 1
    fi
  fi

  # ---- 期望版本：--expect 必须与 manifest 一致（装错包/写错版本都在这里停）----
  if [[ -n "$EXPECT_RAW" ]]; then
    local want
    want="$(norm_version "$EXPECT_RAW")"
    if [[ -z "$want" ]]; then
      step_fail 1 "--expect 是空值"
      return 1
    fi
    if [[ "$want" != "$version" ]]; then
      step_fail 1 "--expect $want 与发布件 manifest version $version 不一致（装错包或写错版本）"
      return 1
    fi
    EXPECTED_VERSION="$want"
  else
    EXPECTED_VERSION="$version"
  fi

  # ---- 上传用的 sha 文件：统一按 <tar 名>.sha256 生成，设备上 sha256sum -c 才能直接跑 ----
  local tar_base sha_base official_hash local_hash target_label
  tar_base="$(basename "$TAR")"
  sha_base="$tar_base.sha256"
  mkdir -p "$LOCAL_ROOT/upload"
  SHA="$LOCAL_ROOT/upload/$sha_base"
  if ! (cd "$(dirname "$TAR")" && sha256sum "$tar_base") >"$SHA"; then
    step_fail 1 "生成本地 sha256 失败：$TAR"
    return 1
  fi
  if [[ "$sha_mode" == "official" && -f "$TAR.sha256" ]]; then
    # 官方 sha 已校验通过，这里再显式比一次（防止 sha 文件在校验之后被换掉）。
    official_hash="$(sed -n 's/^\([0-9a-fA-F]\{64\}\)[[:space:]].*/\1/p' "$TAR.sha256" | head -n 1 | tr 'A-F' 'a-f')"
    local_hash="$(sed -n 's/^\([0-9a-fA-F]\{64\}\)[[:space:]].*/\1/p' "$SHA" | head -n 1 | tr 'A-F' 'a-f')"
    if [[ -n "$official_hash" && "$official_hash" != "$local_hash" ]]; then
      step_fail 1 "官方 .sha256 的哈希与本地重算不一致（official=$(printf '%s' "$official_hash" | cut -c1-16)… local=$(printf '%s' "$local_hash" | cut -c1-16)…）"
      return 1
    fi
  fi

  case "$sha_mode" in
    official) sha_label="官方 .sha256 已校验" ;;
    generated) sha_label="无官方 .sha256，上传前本地新算" ;;
    repacked) sha_label="解包目录重新打包，本地新算" ;;
    *) sha_label="$sha_mode" ;;
  esac
  target_label="$target"
  [[ -n "$target_label" ]] || target_label="<缺失>"
  note "版本：$EXPECTED_VERSION（manifest $version，commit $(printf '%s' "$commit" | cut -c1-12)，target $target_label）"
  note "包：$PKG；解包目录 $PKG_DIR；sha：$sha_label"
  step_pass 1 "version=$EXPECTED_VERSION commit=$(printf '%s' "$commit" | cut -c1-12) pkg=$PKG sha=$sha_mode"
  return 0
}

# ---------------- 步骤 2：上传 ----------------
upload_release() {
  section "步骤 2/$STEP_TOTAL 上传（scp 1 次传两个文件）"
  local tar_base sha_base rc attempt=1 remote_target
  tar_base="$(basename "$TAR")"
  sha_base="$(basename "$SHA")"
  REMOTE_TAR="$DEVICE_TMP/$tar_base"
  REMOTE_SHA="$DEVICE_TMP/$sha_base"
  remote_target="${SSH_TARGET}:${DEVICE_TMP}/"
  while :; do
    scp -o BatchMode=yes -o ConnectTimeout="$SSH_TIMEOUT" "$TAR" "$SHA" "$remote_target" 2>"$SSH_ERR"
    rc=$?
    if ((rc == 0)); then break; fi
    if ((rc == 255 && attempt == 1)); then
      note "scp 连接失败（退出码 255，设备 sshd 可能瞬时断连）：3s 后重试一次（scp 覆盖是幂等的）"
      attempt=2
      sleep 3
      continue
    fi
    local reason=""
    reason="$(tr -d '\r' <"$SSH_ERR" 2>/dev/null | tail -n 2 | tr '\n' ' ')"
    [[ -n "$reason" ]] || reason="<无 stderr>"
    step_fail 2 "scp 失败（退出码 $rc）：$reason"
    note "BatchMode=yes：不接受交互式密码/主机密钥确认；先 ssh 一次目标或配好 known_hosts 再重跑"
    return 1
  done
  step_pass 2 "scp $tar_base + $sha_base -> $remote_target"
  return 0
}

# ---------------- 步骤 3-5：设备侧（一次 ssh） ----------------
remote_error_line() {
  local line=""
  line="$(sed -n 's/^ERROR: //p' "$DEVICE_LOG" 2>/dev/null | tail -n 1)"
  [[ -n "$line" ]] || line="<无结构化错误，见上面的设备侧输出>"
  printf '%s' "$line"
}

# 设备侧安装脚本（一次 ssh 内完成：root 预检 -> sha256sum -c -> 解包 -> install.sh -> 重启 rt-host）。
# 用带引号的 heredoc + 位置参数，避免远端 $() / 引号在本地被展开；参数 charset 已在预检里收紧。
build_device_script() {
  cat <<'DEVICE_SCRIPT'
set -euo pipefail
TAR="$1"
SHA="$2"
PKG="$3"
WORK="$4"
UNIT="$5"
RESTART="$6"

echo "==> 设备侧预检（root / 必需工具）"
[ "$(id -u)" -eq 0 ] || {
  echo "ERROR: 远端用户不是 root（id=$(id -u)）：install.sh 要写 /opt、/etc 和 systemd unit"
  exit 11
}
for tool in sha256sum tar systemctl; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "ERROR: 设备缺必需工具：$tool"
    exit 12
  }
done

echo "==> 校验上传包 sha256（sha256sum -c）"
cd /tmp
sha256sum -c "$(basename "$SHA")"
echo 'STEP_OK checksum'

echo "==> 解包（幂等：先清旧的同名目录 $WORK/$PKG）"
rm -rf "$WORK/$PKG"
mkdir -p "$WORK"
tar -xzf "$TAR" -C "$WORK"
[ -f "$WORK/$PKG/deploy/install.sh" ] || {
  echo "ERROR: 解包目录里没有 deploy/install.sh（历史错误 #1：没解包就调 install.sh）：$WORK/$PKG"
  exit 13
}

echo "==> 安装：bash $WORK/$PKG/deploy/install.sh $TAR"
bash "$WORK/$PKG/deploy/install.sh" "$TAR"
echo 'STEP_OK install'

if [ "$RESTART" = "1" ]; then
  echo "==> 重启数据面：systemctl restart $UNIT"
  systemctl restart "$UNIT"
  echo 'STEP_OK restart'
else
  echo "==> 跳过重启数据面（--no-restart-rt-host）：数据面仍在跑旧二进制，步骤 5/7 会被判 SKIP"
fi
DEVICE_SCRIPT
}

device_install_phase() {
  section "步骤 3-5/$STEP_TOTAL 设备侧：校验 -> 安装 -> 重启（合并为 1 次 ssh）"
  local script remote_cmd rc ok_checksum=1 ok_install=1 ok_restart=1 restart_flag=1
  if ((RESTART_RT_HOST == 0)); then restart_flag=0; fi
  script="$(build_device_script)"
  remote_cmd="bash -s -- '$REMOTE_TAR' '$REMOTE_SHA' '$PKG' '$DEVICE_UNPACK_ROOT' '$RT_UNIT' '$restart_flag'"
  : >"$DEVICE_LOG"
  note "远端命令：ssh $SSH_TARGET \"$remote_cmd\"（脚本走 stdin）"
  printf '%s\n' "$script" | ssh -o BatchMode=yes -o ConnectTimeout="$SSH_TIMEOUT" "$SSH_TARGET" "$remote_cmd" 2>&1 | tee "$DEVICE_LOG"
  rc=${PIPESTATUS[1]}

  grep -q '^STEP_OK checksum' "$DEVICE_LOG" 2>/dev/null && ok_checksum=0
  grep -q '^STEP_OK install' "$DEVICE_LOG" 2>/dev/null && ok_install=0
  grep -q '^STEP_OK restart' "$DEVICE_LOG" 2>/dev/null && ok_restart=0

  if ((ok_checksum == 0)); then
    step_pass 3 "sha256sum -c 通过（设备 $(basename "$REMOTE_SHA")）"
  else
    step_fail 3 "设备侧校验失败：$(remote_error_line)（ssh 退出码 $rc）"
  fi
  if ((ok_checksum != 0)); then
    step_skip 4 "因步骤 3 校验失败未执行"
  elif ((ok_install == 0)); then
    step_pass 4 "install.sh 成功（current -> 新版本；daemon 由 install.sh 重启）"
  else
    step_fail 4 "install.sh 失败或被中止：$(remote_error_line)（ssh 退出码 $rc）"
  fi
  if ((ok_install != 0)); then
    step_skip 5 "因步骤 4 安装失败未执行"
  elif ((restart_flag == 0)); then
    step_skip 5 "给了 --no-restart-rt-host：没有重启数据面（跑的还是旧二进制；步骤 7 也跳过）——这不是通过"
  elif ((ok_restart == 0)); then
    step_pass 5 "systemctl restart $RT_UNIT 成功（换版后必须重启数据面，否则跑的是旧二进制）"
  else
    step_fail 5 "systemctl restart $RT_UNIT 失败：$(remote_error_line)（ssh 退出码 $rc）"
  fi

  if ((rc != 0)); then
    note "设备侧脚本退出码 $rc；最后 20 行："
    tail -n 20 "$DEVICE_LOG" 2>/dev/null | sed 's/^/       /'
    if ((rc == 255)); then
      note "ssh 连接断开（255）：安装阶段**故意不自动重试**——中途断连会让「到底装没装」不确定，"
      note "且 install.sh 对同名 release 会拒绝覆盖。请先上设备核对 /opt/khaen/current 再决定。"
    fi
  fi

  if [[ "${STEP_STATUS[3]:-}" == "PASS" && "${STEP_STATUS[4]:-}" == "PASS" ]]; then
    if ((restart_flag == 0)) || [[ "${STEP_STATUS[5]:-}" == "PASS" ]]; then
      return 0
    fi
  fi
  return 1
}

# ---------------- 步骤 6：等就绪 ----------------
wait_health() {
  section "步骤 6/$STEP_TOTAL 等就绪（/healthz 2xx 且 version == $EXPECTED_VERSION）"
  local start=$SECONDS deadline=$((SECONDS + WAIT_HEALTH_TIMEOUT))
  local code body version last="无响应"
  while ((SECONDS < deadline)); do
    code="$(curl -sS --max-time 5 -o "$BODY_FILE" -w '%{http_code}' "$BASE_URL/healthz" 2>/dev/null)"
    [[ -n "$code" ]] || code="000"
    body="$(cat "$BODY_FILE" 2>/dev/null || true)"
    if health_matches "$code" "$body" "$EXPECTED_VERSION"; then
      version="$(json_str "$body" version)"
      step_pass 6 "/healthz HTTP $code version=$version（期望 $EXPECTED_VERSION，等待 $((SECONDS - start))s）"
      return 0
    fi
    if [[ "$code" =~ ^2[0-9][0-9]$ ]]; then
      last="HTTP $code version=$(json_str "$body" version)"
    else
      last="HTTP $code"
    fi
    sleep 1
  done
  step_fail 6 "等待 $WAIT_HEALTH_TIMEOUT s 超时：$last（期望 2xx 且 version=$EXPECTED_VERSION；daemon 没起来或还是旧版？）"
  return 1
}

# ---------------- 步骤 7：等静音恢复 ----------------
login_with_password() {
  local password="$1" body code
  body="{\"password\":\"$(json_escape "$password")\"}"
  # 密码从 stdin（--data-binary @-）喂给 curl：不进 argv / 不进 ps。
  code="$(printf '%s' "$body" | curl -sS --max-time 10 -o "$BODY_FILE" -w '%{http_code}' \
    -c "$JAR" -X POST -H 'Content-Type: application/json' \
    --data-binary @- "$BASE_URL/api/auth/login" 2>/dev/null)"
  unset body
  [[ -n "$code" ]] || code="000"
  LOGIN_CODE="$code"
  LOGIN_BODY="$(cat "$BODY_FILE" 2>/dev/null || true)"
}

http_get_status() {
  local code
  code="$(curl -sS --max-time 10 -o "$BODY_FILE" -w '%{http_code}' -b "$JAR" -c "$JAR" \
    "$BASE_URL/api/status" 2>/dev/null)"
  [[ -n "$code" ]] || code="000"
  HTTP_CODE="$code"
  LAST_BODY="$(cat "$BODY_FILE" 2>/dev/null || true)"
}

wait_mute_restore_via_http() {
  local password="$1" start=$SECONDS deadline code state reason desired actual last_state="未取到状态"
  login_with_password "$password"
  case "$LOGIN_CODE" in
    200) ;;
    401)
      step_fail 7 "登录失败 HTTP 401：$PASSWORD_VAR 里的密码不对（或设备换了密码）"
      return 1 ;;
    429)
      step_fail 7 "登录被限速 HTTP 429（同源 60s 内失败 5 次）：等一分钟再跑，不许改脚本绕过"
      return 1 ;;
    409)
      note "登录 HTTP 409 not_configured：设备还没 setup 管理员密码，读不了 /api/status —— 回退控制 socket"
      wait_mute_restore_via_socket
      return $? ;;
    000)
      step_fail 7 "登录请求不可达：$BASE_URL/api/auth/login"
      return 1 ;;
    *)
      step_fail 7 "登录返回 HTTP $LOGIN_CODE：${LOGIN_BODY:0:160}"
      return 1 ;;
  esac

  deadline=$((SECONDS + WAIT_MUTE_TIMEOUT))
  while ((SECONDS < deadline)); do
    http_get_status
    code="$HTTP_CODE"
    if [[ "$code" == "000" ]]; then
      last_state="HTTP 000（不可达）"
      sleep 1
      continue
    fi
    if [[ ! "$code" =~ ^2[0-9][0-9]$ ]]; then
      if [[ "$code" == "401" ]]; then
        step_fail 7 "登录后 GET /api/status 仍 401（会话失效）"
        return 1
      fi
      last_state="HTTP $code"
      sleep 1
      continue
    fi
    state="$(json_str "$LAST_BODY" restore_state)"
    reason="$(json_str "$LAST_BODY" blocked_reason)"
    desired="$(json_bool "$LAST_BODY" desired_mute)"
    actual="$(json_bool "$LAST_BODY" actual_mute)"
    case "$(restore_class "$state")" in
      missing)
        note "/api/status 没有 restore_state 字段（daemon 低于 0.2.18？）—— 回退控制 socket"
        wait_mute_restore_via_socket
        return $? ;;
      pass)
        step_pass 7 "/api/status restore_state=restored（desired_mute=${desired:-<null>} actual_mute=${actual:-<null>}，等待 $((SECONDS - start))s）"
        return 0 ;;
      disabled)
        step_skip 7 "restore_state=disabled：设备上 KHAEN_MUTE_RESTORE=0，看门狗关闭（重启后不会自动恢复出声，需要人工处理）"
        return 0 ;;
      blocked)
        step_pass 7 "/api/status restore_state=blocked（引擎在安全边界：不会解除静音）blocked_reason=${reason:-<空>}"
        step_warn "静音恢复被安全边界挡住：引擎是安全的，但**没有恢复出声**。blocked_reason=${reason:-<空>}；按原因处理（设备缺失/安全故障/进程内引擎目标）后再核对，绝不强行解除静音"
        printf '\n       !! 引擎是安全的，但没有恢复出声：用户现在可能听不到声音 !!\n\n'
        return 0 ;;
      fail)
        step_fail 7 "restore_state=failed：发过 mute 但没被回执/回读确认（已在指数退避重试）blocked_reason=${reason:-<空>}"
        return 1 ;;
      wait)
        last_state="restore_state=pending（desired_mute=${desired:-<null>} actual_mute=${actual:-<null>}）"
        sleep 1
        continue ;;
      *)
        last_state="restore_state=${state:-<空>}（未知值）"
        sleep 1
        continue ;;
    esac
  done
  step_fail 7 "等待 $WAIT_MUTE_TIMEOUT s 仍未到终态：$last_state（0.2.18+ 重启后自动恢复的前提没满足：plan_watch 未 in_sync 或 daemon 看门狗没跑）"
  return 1
}

# 设备侧静音等待脚本（没密码时的兜底）：一次 ssh，设备上 python3 连控制 socket 轮询 mute=false。
build_socket_wait_script() {
  cat <<'SOCKET_WAIT'
set -u
sock="$1"
timeout_s="$2"
if [ ! -S "$sock" ]; then
  printf 'RESULT no-socket\n'
  exit 0
fi
if ! command -v python3 >/dev/null 2>&1; then
  printf 'RESULT no-python3\n'
  exit 0
fi
python3 - "$sock" "$timeout_s" <<'PY_WAIT'
import json
import socket
import sys
import time

sock = sys.argv[1]
timeout_s = float(sys.argv[2])
deadline = time.time() + timeout_s
last_text = ""
last_json = {}
while True:
    try:
        conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        conn.settimeout(3.0)
        conn.connect(sock)
        conn.sendall(b'{"op":"status"}\n')
        buf = b""
        while b"\n" not in buf:
            chunk = conn.recv(65536)
            if not chunk:
                break
            buf += chunk
        conn.close()
        last_text = buf.decode("utf-8", "replace").strip()
        if last_text:
            last_json = json.loads(last_text.splitlines()[0])
            if last_json.get("ok") is True and last_json.get("mute") is False:
                print("RESULT restored")
                print("LAST " + json.dumps(last_json))
                raise SystemExit(0)
    except Exception as exc:
        last_text = str(exc)[:200]
    if time.time() >= deadline:
        break
    time.sleep(1.0)
print("RESULT timeout")
if last_json:
    print("LAST " + json.dumps(last_json))
elif last_text:
    print("LAST_ERR " + last_text.replace("\n", " ")[:200])
PY_WAIT
SOCKET_WAIT
}

wait_mute_restore_via_socket() {
  local script out rc result last mute
  script="$(build_socket_wait_script)"
  out="$(printf '%s\n' "$script" | ssh -o BatchMode=yes -o ConnectTimeout="$SSH_TIMEOUT" \
    "$SSH_TARGET" "bash -s -- '$RT_SOCKET' '$WAIT_MUTE_TIMEOUT'" 2>"$SSH_ERR")"
  rc=$?
  if ((rc != 0)); then
    step_fail 7 "设备侧读控制 socket 失败（ssh 退出码 $rc）：$(tr -d '\r' <"$SSH_ERR" 2>/dev/null | tail -n 2 | tr '\n' ' ')"
    return 1
  fi
  result="$(printf '%s\n' "$out" | sed -n 's/^RESULT //p' | head -n 1)"
  last="$(printf '%s\n' "$out" | sed -n 's/^LAST //p' | head -n 1)"
  mute="$(json_bool "$last" mute)"
  case "$result" in
    restored)
      step_pass 7 "控制 socket（$RT_SOCKET）读到 mute=false（runtime_state=$(json_str "$last" runtime_state)）—— 0.2.18+ 的静音恢复已生效"
      return 0 ;;
    timeout)
      step_fail 7 "等待 $WAIT_MUTE_TIMEOUT s mute 仍为 ${mute:-<读不到>}：这正是历史上「重启 rt-host 后忘了恢复静音」的现象；给 $PASSWORD_VAR 才能读 /api/status 区分「用户意图静音」与「没恢复」"
      return 1 ;;
    no-socket)
      step_fail 7 "控制 socket 不存在：$RT_SOCKET（rt-host 没起来，或 KHAEN_CONTROL=off）"
      return 1 ;;
    no-python3)
      step_skip 7 "设备没有 python3，无法读控制 socket；给 $PASSWORD_VAR 可走 /api/status（SKIP 不是通过）"
      return 0 ;;
    *)
      step_fail 7 "设备侧静音等待结果无法识别：${result:-<空>}（设备输出：${out:0:200}）"
      return 1 ;;
  esac
}

wait_mute_restore() {
  section "步骤 7/$STEP_TOTAL 等静音恢复（T42：重启 rt-host 后 fail-closed 静音需要恢复）"
  if ((RESTART_RT_HOST == 0)); then
    step_skip 7 "给了 --no-restart-rt-host：没有重启就没有「重启后恢复」可等，静音状态未核对（SKIP 不是通过）"
    return 0
  fi
  local password=""
  if [[ -n "$PASSWORD_VAR" ]]; then
    password="$(printenv "$PASSWORD_VAR" 2>/dev/null || true)"
  fi
  if [[ -n "$password" ]]; then
    wait_mute_restore_via_http "$password"
    return $?
  fi
  note "环境变量 $PASSWORD_VAR 为空：读不了 /api/status 的 restore_state（该端点需要登录会话），"
  note "改用设备侧 python3 读控制 socket，只能核对 mute=false（无法区分「用户意图静音」与「没恢复」）"
  wait_mute_restore_via_socket
  return $?
}

# ---------------- 步骤 8：门禁 ----------------
run_gate() {
  section "步骤 8/$STEP_TOTAL 部署门禁（同目录 verify-deploy.sh）"
  local gate="$SCRIPT_DIR/verify-deploy.sh" rc
  if [[ ! -f "$gate" ]]; then
    step_skip 8 "同目录没有 verify-deploy.sh（$gate）：门禁未跑（SKIP 不是通过）"
    return 0
  fi
  printf '       bash %q --ssh %q --base-url %q --expect %q --release %q\n' \
    "$gate" "$SSH_TARGET" "$BASE_URL" "$EXPECTED_VERSION" "$RELEASE_ABS"
  bash "$gate" --ssh "$SSH_TARGET" --base-url "$BASE_URL" \
    --expect "$EXPECTED_VERSION" --release "$RELEASE_ABS"
  rc=$?
  case "$rc" in
    0)
      step_pass 8 "verify-deploy.sh PASS（退出码 0；其中 SKIP 明细见上方门禁输出，必须写进交接）"
      return 0 ;;
    1)
      step_fail 8 "verify-deploy.sh RED（退出码 1：至少一项 FAIL，明细见上面门禁输出）"
      return 1 ;;
    2)
      step_fail 8 "verify-deploy.sh 退出码 2（门禁自己的参数/依赖/前置问题；透传为 2）"
      HALT_RC=2
      return 1 ;;
    *)
      step_fail 8 "verify-deploy.sh 未知退出码 $rc"
      return 1 ;;
  esac
}

# ---------------- dry-run ----------------
dry_run_plan() {
  section "DRY-RUN：只打印将要执行的命令，不连设备（本地预检已执行完）"
  local password="" restart_flag=1
  if ((RESTART_RT_HOST == 0)); then restart_flag=0; fi

  printf '\n[DRY-RUN] 步骤 2/%d 上传：\n' "$STEP_TOTAL"
  printf '  scp -o BatchMode=yes -o ConnectTimeout=%s %q %q %q:%s/\n' \
    "$SSH_TIMEOUT" "$TAR" "$SHA" "$SSH_TARGET" "$DEVICE_TMP"
  step_dry 2 "scp <tar> + <sha> -> $SSH_TARGET:$DEVICE_TMP/"

  printf '\n[DRY-RUN] 步骤 3-5/%d 设备侧（合并为 1 次 ssh；下面每一行就是远端脚本将执行的内容）：\n' "$STEP_TOTAL"
  printf '  ssh %s "bash -s -- %s %s %s %s %s %s"\n' \
    "$SSH_TARGET" "'$DEVICE_TMP/$(basename "$TAR")'" "'$DEVICE_TMP/$(basename "$SHA")'" \
    "'$PKG'" "'$DEVICE_UNPACK_ROOT'" "'$RT_UNIT'" "'$restart_flag'"
  build_device_script | sed 's/^/  | /'
  step_dry 3 "ssh ... ; cd /tmp && sha256sum -c $(basename "$SHA")"
  step_dry 4 "tar -xzf <tar> -C $DEVICE_UNPACK_ROOT ; bash $DEVICE_UNPACK_ROOT/$PKG/deploy/install.sh <tar>"
  if ((restart_flag == 0)); then
    step_dry 5 "跳过（给了 --no-restart-rt-host：不重启数据面，跑的还是旧二进制）"
  else
    step_dry 5 "systemctl restart $RT_UNIT"
  fi

  printf '\n[DRY-RUN] 步骤 6/%d 等就绪：\n' "$STEP_TOTAL"
  printf "  curl -sS --max-time 5 -o <body> -w '%%{http_code}' %s/healthz   # 每秒 1 次，最多 %ss，直到 2xx 且 version==%s\n" \
    "$BASE_URL" "$WAIT_HEALTH_TIMEOUT" "$EXPECTED_VERSION"
  step_dry 6 "轮询 $BASE_URL/healthz（最多 $WAIT_HEALTH_TIMEOUT s）到 2xx 且 version==$EXPECTED_VERSION"

  printf '\n[DRY-RUN] 步骤 7/%d 等静音恢复：\n' "$STEP_TOTAL"
  password="$(printenv "$PASSWORD_VAR" 2>/dev/null || true)"
  if ((RESTART_RT_HOST == 0)); then
    step_dry 7 "跳过（给了 --no-restart-rt-host，不重启就没有「重启后恢复」可等）"
  elif [[ -n "$password" ]]; then
    printf "  curl -sS -c <jar> -X POST -H 'Content-Type: application/json' --data-binary @- %s/api/auth/login   # 密码走 stdin，不进 argv\n" "$BASE_URL"
    printf "  curl -sS -b <jar> -c <jar> %s/api/status   # 每秒 1 次，最多 %ss，等 restore_state 到 restored/blocked/disabled/failed\n" "$BASE_URL" "$WAIT_MUTE_TIMEOUT"
    step_dry 7 "登录后轮询 /api/status（最多 $WAIT_MUTE_TIMEOUT s）等 restore_state 终态"
  else
    printf '  ssh %s "bash -s -- %s %s"   # 脚本走 stdin：设备自带 python3 连控制 socket，最多等 %ss 到 mute=false\n' \
      "$SSH_TARGET" "'$RT_SOCKET'" "'$WAIT_MUTE_TIMEOUT'" "$WAIT_MUTE_TIMEOUT"
    printf '  设备侧 python3 轮询脚本（stdin）：\n'
    build_socket_wait_script | sed 's/^/  | /'
    step_dry 7 "设备侧 python3 轮询控制 socket（最多 $WAIT_MUTE_TIMEOUT s）到 mute=false"
  fi

  printf '\n[DRY-RUN] 步骤 8/%d 门禁：\n' "$STEP_TOTAL"
  if [[ -f "$SCRIPT_DIR/verify-deploy.sh" ]]; then
    printf '  bash %q --ssh %q --base-url %q --expect %q --release %q\n' \
      "$SCRIPT_DIR/verify-deploy.sh" "$SSH_TARGET" "$BASE_URL" "$EXPECTED_VERSION" "$RELEASE_ABS"
    step_dry 8 "调用 $SCRIPT_DIR/verify-deploy.sh 并透传退出码"
  else
    step_dry 8 "同目录没有 verify-deploy.sh，将判 SKIP"
  fi

  note "远程连接预算：scp 1 次 + ssh <=2 次（安装阶段 1 次合并校验/安装/重启；无密码时静音兜底 1 次）；verify-deploy.sh 自身的连接另计"
}

# ---------------- 汇总 ----------------
summary() {
  section "汇总"
  local i pass=0 skip=0 fail=0 dry=0 status warn_count skip_count fail_count
  warn_count=${#WARNS[@]}
  skip_count=${#SKIPS[@]}
  fail_count=${#FAILS[@]}
  for ((i = 1; i <= STEP_TOTAL; i++)); do
    status="${STEP_STATUS[i]:-SKIP}"
    if [[ -z "${STEP_STATUS[i]:-}" ]]; then
      STEP_DETAIL[i]="未执行"
      status="SKIP"
    fi
    printf '  [%s] %d/%d %s：%s\n' "$status" "$i" "$STEP_TOTAL" "${STEP_NAMES[i]}" "${STEP_DETAIL[i]:-}"
    case "$status" in
      PASS) pass=$((pass + 1)) ;;
      SKIP) skip=$((skip + 1)) ;;
      FAIL) fail=$((fail + 1)) ;;
      DRY-RUN) dry=$((dry + 1)) ;;
    esac
  done
  if ((dry > 0)); then
    printf 'PASS %d / SKIP %d / FAIL %d / DRY-RUN %d\n' "$pass" "$skip" "$fail" "$dry"
  else
    printf 'PASS %d / SKIP %d / FAIL %d\n' "$pass" "$skip" "$fail"
  fi
  printf '远程连接预算：scp 1 次 + ssh <=2 次（安装阶段 1 次合并「校验/安装/重启」；无密码时静音兜底 1 次）；verify-deploy.sh 自身的连接另计\n'
  if ((warn_count > 0)); then
    printf '\nWARN（不判红，但必须处理并写进交接报告）：\n'
    for item in "${WARNS[@]}"; do printf '  - %s\n' "$item"; done
  fi
  if ((skip_count > 0)); then
    printf '\nSKIP（不是通过；逐条说明原因）：\n'
    for item in "${SKIPS[@]}"; do printf '  - %s\n' "$item"; done
  fi
  if ((fail_count > 0)); then
    printf '\nFAIL 明细（任一条红 = 部署没完成）：\n'
    for item in "${FAILS[@]}"; do printf '  - %s\n' "$item"; done
  fi
}

finish() {
  local rc="$1" fail_count=0
  fail_count=${#FAILS[@]}
  if ((rc == 0 && fail_count > 0)); then
    printf 'WARN：有 FAIL 但退出码被算成 0 —— 按门禁纪律强制改判 1（不许静默通过）\n'
    rc=1
  fi
  summary
  printf '\n退出码 %d（0=全过；1=有 FAIL；2=参数/依赖问题）\n' "$rc"
  exit "$rc"
}

# ---------------- 主流程 ----------------
main() {
  if ! parse_args "$@"; then
    exit 2
  fi
  if ((HELP)); then
    usage
    exit 0
  fi
  if ((SELF_TEST)); then
    self_test
    exit $?
  fi

  require_cmd tar "解包发布件要用"
  require_cmd sha256sum "校验发布件与上传包要用"
  if ((DRY_RUN == 0)); then
    require_cmd ssh "设备侧操作全走它"
    require_cmd scp "上传发布件要用"
    require_cmd curl "/healthz 与 /api/status 要用"
  fi

  LOCAL_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/khaen-install-verify.XXXXXX")" || {
    err "mktemp 失败"
    exit 2
  }
  BODY_FILE="$LOCAL_ROOT/body.json"
  JAR="$LOCAL_ROOT/cookies.jar"
  DEVICE_LOG="$LOCAL_ROOT/device-install.log"
  SSH_ERR="$LOCAL_ROOT/ssh.err"

  if ! preflight; then
    skip_remaining 2 "步骤 1 预检失败，未继续（每步失败即停）"
    finish 1
  fi
  if ((DRY_RUN)); then
    dry_run_plan
    finish 0
  fi

  if ! upload_release; then
    skip_remaining 3 "步骤 2 上传失败，未继续"
    finish 1
  fi
  if ! device_install_phase; then
    skip_remaining 6 "设备侧（校验/安装/重启）失败，未继续"
    finish 1
  fi
  if ! wait_health; then
    skip_remaining 7 "步骤 6 等就绪失败，未继续"
    finish 1
  fi
  if ! wait_mute_restore; then
    skip_remaining 8 "步骤 7 静音恢复未通过，未继续"
    finish 1
  fi
  if ! run_gate; then
    if ((HALT_RC != 0)); then
      finish "$HALT_RC"
    fi
    finish 1
  fi
  finish 0
}

# ---------------- 自检（--self-test：不连设备） ----------------
self_test() {
  section "SELF-TEST：不连设备（参数解析 / 步骤编排 / JSON 提取 / 静音分类 / 安装脚本 / dry-run 无远程调用）"
  local total=0 failures=0
  st_ok() { total=$((total + 1)); printf '[PASS] %s\n' "$*"; }
  st_bad() {
    total=$((total + 1))
    failures=$((failures + 1))
    printf '[FAIL] %s\n' "$*"
  }
  eq() {
    if [[ "$2" == "$3" ]]; then
      st_ok "$1 = $3"
    else
      st_bad "$1：期望 [$3] 实得 [$2]"
    fi
  }

  # --- 纯函数 ---
  eq 'norm_version v0.2.19' "$(norm_version 'v0.2.19')" '0.2.19'
  eq 'norm_version 带空格' "$(norm_version ' 0.2.19 ')" '0.2.19'
  eq 'version_from_pkg_name' "$(version_from_pkg_name 'khaen-0.2.19-linux-x86_64')" '0.2.19'
  eq 'version_from_pkg_name aarch64' "$(version_from_pkg_name 'khaen-1.2.3-linux-aarch64')" '1.2.3'
  if version_from_pkg_name 'not-a-release' >/dev/null 2>&1; then
    st_bad 'version_from_pkg_name 对非发布件名没有返回非 0'
  else
    st_ok 'version_from_pkg_name 非发布件名返回非 0'
  fi
  eq 'arch_from_target x86_64' "$(arch_from_target 'x86_64-unknown-linux-gnu')" 'x86_64'
  eq 'arch_from_target aarch64' "$(arch_from_target 'aarch64-unknown-linux-gnu')" 'aarch64'
  if arch_from_target 'riscv64-unknown-linux-gnu' >/dev/null 2>&1; then
    st_bad 'arch_from_target 对不支持的目标没有返回非 0'
  else
    st_ok 'arch_from_target 不支持的目标返回非 0'
  fi

  local health='{ "ok": true, "version": "0.2.19", "uptime_s": 12 }'
  eq 'healthz.version' "$(json_str "$health" version)" '0.2.19'
  eq 'healthz.ok' "$(json_bool "$health" ok)" 'true'
  local status='{"ok":true,"desired_mute":false,"actual_mute":false,"restore_state":"restored","blocked_reason":null,"mute_restore":{"restore_state":"restored","blocked_reason":null}}'
  eq 'status.restore_state' "$(json_str "$status" restore_state)" 'restored'
  eq 'status.desired_mute' "$(json_bool "$status" desired_mute)" 'false'
  eq 'status.actual_mute' "$(json_bool "$status" actual_mute)" 'false'
  if json_null "$status" blocked_reason; then
    st_ok 'status.blocked_reason = null'
  else
    st_bad 'status.blocked_reason 未识别为 null'
  fi
  local blocked='{"restore_state":"blocked","blocked_reason":"device absent: the output device is not present"}'
  eq 'status.blocked_reason 文本' "$(json_str "$blocked" blocked_reason)" 'device absent: the output device is not present'
  eq 'json_escape' "$(json_escape 'a"b\c')" 'a\"b\\c'

  local rt='{"ok":true,"runtime_state":"running","mute":false,"program_mute":false,"master_volume_db":-12.0}'
  eq 'rt.socket.mute' "$(json_bool "$rt" mute)" 'false'
  eq 'rt.socket.runtime_state' "$(json_str "$rt" runtime_state)" 'running'

  eq 'restore_class restored' "$(restore_class restored)" 'pass'
  eq 'restore_class blocked' "$(restore_class blocked)" 'blocked'
  eq 'restore_class disabled' "$(restore_class disabled)" 'skip'
  eq 'restore_class failed' "$(restore_class failed)" 'fail'
  eq 'restore_class pending' "$(restore_class pending)" 'wait'
  eq 'restore_class 空' "$(restore_class '')" 'missing'

  if health_matches 200 "$health" 0.2.19; then st_ok '/healthz 判据：2xx + 版本一致'; else st_bad '/healthz 判据误判了正常响应'; fi
  if health_matches 200 "$health" 0.2.18; then st_bad '/healthz 判据放过了版本不一致'; else st_ok '/healthz 判据：版本不一致判红'; fi
  if health_matches 500 '{"ok":false,"version":"0.2.19"}' 0.2.19; then st_bad '/healthz 判据放过了 500'; else st_ok '/healthz 判据：非 2xx 判红'; fi

  local device_script socket_script ssh_calls
  device_script="$(build_device_script)"
  if printf '%s' "$device_script" | grep -q 'sha256sum -c'; then st_ok '安装脚本含 sha256sum -c'; else st_bad '安装脚本缺 sha256sum -c'; fi
  if printf '%s' "$device_script" | grep -q 'deploy/install.sh'; then st_ok '安装脚本含 deploy/install.sh'; else st_bad '安装脚本缺 deploy/install.sh'; fi
  if printf '%s' "$device_script" | grep -q 'systemctl restart "\$UNIT"'; then st_ok '安装脚本含 systemctl restart rt-host'; else st_bad '安装脚本缺 systemctl restart rt-host'; fi
  if printf '%s' "$device_script" | grep -q '^set -euo pipefail$'; then st_ok '安装脚本 set -euo pipefail'; else st_bad '安装脚本缺 set -euo pipefail'; fi
  socket_script="$(build_socket_wait_script)"
  if printf '%s' "$socket_script" | grep -q 'python3'; then st_ok '静音兜底脚本用设备 python3'; else st_bad '静音兜底脚本缺 python3'; fi
  if printf '%s' "$socket_script" | grep -q 'mute'; then st_ok '静音兜底脚本判 mute'; else st_bad '静音兜底脚本没判 mute'; fi
  eq '步骤数' "$STEP_TOTAL" '8'
  eq '步骤名 5' "${STEP_NAMES[5]}" '重启 rt-host'
  eq '步骤名 8' "${STEP_NAMES[8]}" '门禁'
  # 远程调用集中：脚本里显式的 ssh 调用只应有 2 处（安装阶段 1 + 静音兜底 1）。
  ssh_calls="$(grep -cE 'ssh -o Batch[M]ode=yes' "$SCRIPT_PATH" 2>/dev/null || true)"
  if [[ "$ssh_calls" =~ ^[0-9]+$ ]] && ((ssh_calls <= 2)); then
    st_ok "显式 ssh 调用 $ssh_calls 处（<=2：安装 1 + 静音兜底 1）"
  else
    st_bad "显式 ssh 调用 ${ssh_calls:-?} 处（应 <=2，否则一次装机会打出多条连接）"
  fi

  # --- 子进程：参数解析 / dry-run 不连设备 ---
  local st_root rc out binary tool fake_pkg
  st_root="$(mktemp -d "${TMPDIR:-/tmp}/khaen-install-selftest.XXXXXX")" || { st_bad 'mktemp 失败'; return 1; }
  fake_pkg="khaen-9.9.9-linux-x86_64"
  mkdir -p "$st_root/src/$fake_pkg/bin" "$st_root/src/$fake_pkg/deploy" "$st_root/fakebin"
  printf '%s\n' '{"schema":"khaen-release/v1","version":"9.9.9","commit":"0123456789abcdef0123456789abcdef01234567","target":"x86_64-unknown-linux-gnu","files":[]}' \
    >"$st_root/src/$fake_pkg/manifest.json"
  printf 'schema: khaen-build/v1\nversion: 9.9.9\ncommit: 0123456789abcdef0123456789abcdef01234567\ntarget: x86_64-unknown-linux-gnu\n' \
    >"$st_root/src/$fake_pkg/BUILD"
  printf '#!/usr/bin/env bash\necho fake install.sh\n' >"$st_root/src/$fake_pkg/deploy/install.sh"
  for binary in khaen khaen-daemon khaen-rt-host; do
    printf 'fake\n' >"$st_root/src/$fake_pkg/bin/$binary"
  done
  tar -czf "$st_root/$fake_pkg.tar.gz" -C "$st_root/src" "$fake_pkg"
  for tool in ssh scp curl; do
    cat >"$st_root/fakebin/$tool" <<FAKE
#!/usr/bin/env bash
printf '%s %s\n' "$tool" "\$*" >>"$st_root/device-calls.log"
exit 97
FAKE
    chmod +x "$st_root/fakebin/$tool"
  done

  out="$(bash "$SCRIPT_PATH" --help 2>&1)"
  rc=$?
  eq '--help 退出码' "$rc" '0'
  if printf '%s' "$out" | grep -q '用法：'; then st_ok '--help 打印用法'; else st_bad '--help 没打印用法'; fi

  bash "$SCRIPT_PATH" --bogus >/dev/null 2>&1
  eq '未知参数退出码' "$?" '2'
  bash "$SCRIPT_PATH" --release "$st_root/$fake_pkg.tar.gz" --ssh root@example.invalid >/dev/null 2>&1
  eq '缺 --base-url 退出码' "$?" '2'
  bash "$SCRIPT_PATH" --release "$st_root/$fake_pkg.tar.gz" --base-url http://example.invalid >/dev/null 2>&1
  eq '缺 --ssh 退出码' "$?" '2'
  bash "$SCRIPT_PATH" --ssh root@example.invalid --base-url http://example.invalid >/dev/null 2>&1
  eq '缺 --release 退出码' "$?" '2'
  bash "$SCRIPT_PATH" --release "$st_root/nope.tar.gz" --ssh root@example.invalid --base-url http://example.invalid >/dev/null 2>&1
  eq '发布件不存在退出码' "$?" '2'

  out="$(PATH="$st_root/fakebin:$PATH" bash "$SCRIPT_PATH" --dry-run \
    --release "$st_root/$fake_pkg.tar.gz" --ssh root@example.invalid --base-url http://example.invalid 2>&1)"
  rc=$?
  eq 'dry-run（tar）退出码' "$rc" '0'
  if printf '%s' "$out" | grep -q '步骤 1/8 预检'; then st_ok 'dry-run 输出含步骤 1'; else st_bad 'dry-run 输出缺步骤 1'; fi
  if printf '%s' "$out" | grep -q 'DRY-RUN'; then st_ok 'dry-run 输出含 DRY-RUN 状态'; else st_bad 'dry-run 输出缺 DRY-RUN'; fi
  if printf '%s' "$out" | grep -q 'scp -o BatchMode'; then st_ok 'dry-run 打印 scp 命令'; else st_bad 'dry-run 没打印 scp 命令'; fi
  if printf '%s' "$out" | grep -q 'systemctl restart'; then st_ok 'dry-run 打印 rt-host 重启'; else st_bad 'dry-run 没打印 rt-host 重启'; fi
  if printf '%s' "$out" | grep -q 'verify-deploy.sh'; then st_ok 'dry-run 打印门禁命令'; else st_bad 'dry-run 没打印门禁命令'; fi
  if [[ -s "$st_root/device-calls.log" ]]; then
    st_bad "dry-run 竟然调用了远程命令：$(cat "$st_root/device-calls.log")"
  else
    st_ok 'dry-run 没有调用 ssh/scp/curl（假命令未被触发）'
  fi

  out="$(PATH="$st_root/fakebin:$PATH" bash "$SCRIPT_PATH" --dry-run \
    --release "$st_root/src/$fake_pkg" --ssh root@example.invalid --base-url http://example.invalid 2>&1)"
  rc=$?
  eq 'dry-run（解包目录）退出码' "$rc" '0'
  if printf '%s' "$out" | grep -q '重新打包'; then st_ok '解包目录模式会重新打包'; else st_bad '解包目录模式没有重新打包说明'; fi

  bash "$SCRIPT_PATH" --dry-run --release "$st_root/$fake_pkg.tar.gz" --ssh root@example.invalid \
    --base-url http://example.invalid --expect 1.0.0 >/dev/null 2>&1
  eq '--expect 与 manifest 不一致退出码' "$?" '1'

  # 官方 .sha256：正确的过、错误的停。
  (cd "$st_root" && sha256sum "$fake_pkg.tar.gz" >"$fake_pkg.tar.gz.sha256")
  PATH="$st_root/fakebin:$PATH" bash "$SCRIPT_PATH" --dry-run \
    --release "$st_root/$fake_pkg.tar.gz" --ssh root@example.invalid --base-url http://example.invalid >/dev/null 2>&1
  eq 'dry-run（官方 sha 正确）退出码' "$?" '0'
  printf '%s\n' "0000000000000000000000000000000000000000000000000000000000000000  $fake_pkg.tar.gz" \
    >"$st_root/$fake_pkg.tar.gz.sha256"
  PATH="$st_root/fakebin:$PATH" bash "$SCRIPT_PATH" --dry-run \
    --release "$st_root/$fake_pkg.tar.gz" --ssh root@example.invalid --base-url http://example.invalid >/dev/null 2>&1
  eq 'dry-run（官方 sha 错误）退出码' "$?" '1'


  # --- 假设备端到端：验证「步骤编排 / 门禁退出码透传 / 远程连接预算」（不连真设备） ---
  local e2e="$st_root/e2e" e2e_rc calls
  rm -f "$st_root/$fake_pkg.tar.gz.sha256"   # 上一段故意写坏过官方 sha，这里回到「无 sidecar」场景
  mkdir -p "$e2e/deploy" "$e2e/bin"
  cp "$SCRIPT_PATH" "$e2e/deploy/install-and-verify.sh"
  printf '#!/usr/bin/env bash\nexit ${FAKE_GATE_RC:-0}\n' > "$e2e/deploy/verify-deploy.sh"
  cat > "$e2e/bin/scp" <<'EOF'
#!/usr/bin/env bash
echo "scp $*" >> "$FAKE_CALLS"
exit 0
EOF
  cat > "$e2e/bin/ssh" <<'EOF'
#!/usr/bin/env bash
echo "ssh $*" >> "$FAKE_CALLS"
last="${!#}"
case "$last" in
  *"bash -s --"*) echo 'STEP_OK checksum'; echo 'STEP_OK install'; echo 'STEP_OK restart'; exit 0 ;;
esac
echo 'unexpected ssh command' >&2
exit 9
EOF
  cat > "$e2e/bin/curl" <<'EOF'
#!/usr/bin/env bash
out=""; url=""
while (($#)); do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w) shift 2 ;;
    -b|-c|-X|-H|--max-time|--data-binary) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
code=200; body='{}'
case "$url" in
  */api/auth/login) body='{"csrf":"x","expires_in":3600}' ;;
  */api/status) body="${FAKE_STATUS}" ;;
  */healthz) body='{"ok":true,"version":"9.9.9","uptime_s":1}' ;;
esac
[ -n "$out" ] && printf '%s' "$body" > "$out"
printf '%s' "$code"
EOF
  chmod +x "$e2e/bin/"* "$e2e/deploy/verify-deploy.sh"
  e2e_run() {
    local name="$1" gate_rc="$2" status="$3" rc=0
    : > "$e2e/calls.log"
    KHAEN_DEPLOY_PASSWORD=secret FAKE_CALLS="$e2e/calls.log" FAKE_GATE_RC="$gate_rc" FAKE_STATUS="$status" \
      PATH="$e2e/bin:$PATH" bash "$e2e/deploy/install-and-verify.sh" \
      --release "$st_root/$fake_pkg.tar.gz" --ssh root@example.invalid \
      --base-url http://example.invalid --expect 9.9.9 >"$e2e/$name.log" 2>&1
    rc=$?
    printf '%s' "$rc"
  }
  local status_ok='{"ok":true,"desired_mute":false,"actual_mute":false,"restore_state":"restored","blocked_reason":null}'
  local status_blocked='{"ok":true,"desired_mute":false,"actual_mute":false,"restore_state":"blocked","blocked_reason":"device absent"}'
  eq '假设备端到端（全 PASS）退出码' "$(e2e_run baseline 0 "$status_ok")" '0'
  if grep -q 'PASS 8 / SKIP 0 / FAIL 0' "$e2e/baseline.log"; then
    st_ok '假设备端到端：8 个步骤全 PASS'
  else
    st_bad '假设备端到端：汇总不是 8 PASS'
  fi
  eq '假设备端到端 ssh 调用数' "$(grep -c '^ssh ' "$e2e/calls.log" 2>/dev/null || true)" '1'
  eq '假设备端到端 scp 调用数' "$(grep -c '^scp ' "$e2e/calls.log" 2>/dev/null || true)" '1'
  eq '门禁 RED 透传退出码 1' "$(e2e_run gate-red 1 "$status_ok")" '1'
  eq '门禁 rc=2 透传退出码 2' "$(e2e_run gate-2 2 "$status_ok")" '2'
  eq '静音 blocked 不判红' "$(e2e_run blocked 0 "$status_blocked")" '0'
  if grep -q '引擎是安全的，但没有恢复出声' "$e2e/blocked.log"; then
    st_ok '静音 blocked 时如实说明「引擎安全但没恢复出声」'
  else
    st_bad '静音 blocked 时没有如实说明'
  fi

  rm -rf "$st_root"

  printf '\nSELF-TEST：%d 条断言，%d 条失败\n' "$total" "$failures"
  if ((failures > 0)); then
    return 1
  fi
  return 0
}

main "$@"
