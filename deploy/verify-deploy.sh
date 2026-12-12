#!/usr/bin/env bash
# khaen 部署门禁 · 第二段：装机后 · 设备侧（跑在**工作站**，通过 ssh + curl 验收**设备**）
#
# 依据：D-042（部署门禁三段，缺一段或任一段红 → 不部署）。本脚本只做第 2 段；
# 第 1 段（装机前：CI/check/webui/E2E/发布件 sha）与第 3 段（浏览器侧 device-smoke.spec.ts）不在本脚本里。
#
# 为什么必须有这一段（全部是实测踩过的坑，见 docs/DEPLOY-GATE.md）：
#   - 历史上出现过「装了新版、跑的还是旧版」：只查文件不算，必须查**运行中进程**的
#     readlink /proc/<pid>/exe 与启动时刻（2026-11-26 踩过）；
#   - 出现过「服务端 index 指的 asset 与发布件不是同一份」（旧 bundle 被打进二进制）；
#   - 出现过「用户一点就 403」（写请求漏带 CSRF）——所以写路径必须真的带会话 + CSRF 写一次再回读。
#
# 用法（凭据**只**从环境变量读，不进脚本、不落盘、不进 shell 历史）：
#   KHAEN_DEPLOY_PASSWORD='<管理员密码>' ./deploy/verify-deploy.sh \
#       --ssh root@192.168.63.222 \
#       --base-url http://192.168.63.222 \
#       --release ./dist/khaen-0.2.14-linux-x86_64.tar.gz
#
#   # 已知期望版本、手边没有发布件时，至少给 --expect（依赖发布件的检查会 SKIP）：
#   KHAEN_DEPLOY_PASSWORD='...' ./deploy/verify-deploy.sh --ssh root@192.168.63.222 --expect 0.2.14
#
# 参数：
#   --ssh <host>            必填。设备 SSH 目标（user@host）。设备侧检查全走它。
#   --base-url <url>        daemon HTTP 基址，默认 http://192.168.63.222
#   --expect <version>      期望版本（v0.2.14 或 0.2.14 均可）。缺省时从 --release 的 manifest.json 读。
#   --release <path>        发布件：tar.gz 或已解包目录（含 manifest.json）。给了就校验已安装二进制的 sha256。
#   --dist <dir>            参考 webui/dist（含 assets/index-*.js）。发布件本身不含 dist（daemon 编译期内嵌），
#                           默认取本脚本上一级仓库的 webui/dist；都没有则该项 SKIP。
#   --password-env <VAR>    存管理员密码的环境变量名，默认 KHAEN_DEPLOY_PASSWORD。
#   --device-root <dir>     设备安装根，默认 /opt/khaen。
#   --socket <path>         控制 socket，默认 /run/khaen/rt-host.sock。
#   --start-tolerance <s>   「进程启动晚于安装时刻」允许的秒级容差，默认 0（不放宽；只用于时钟取整）。
#   --timeout <s>           curl/ssh 单次超时，默认 10。
#   --strict-skips          SKIP 也算红（正式发布前的门禁建议打开；默认 SKIP 只记录不判红）。
#   --self-test             不连设备，只验证本脚本的解析逻辑（JSON 标量提取 / /proc starttime /
#                           版本归一 / 数值归一 / JSON 转义）。可进 CI：脚本改坏了就红。
#   --help
#
# 退出码（语义固定；脚本被 || true 吞掉就等于没有门禁）：
#   0 = 无 FAIL（可能有 SKIP，SKIP 必须逐条写进交接报告）
#   1 = 至少一项 FAIL（明细逐条打印，含实测值）
#   2 = 参数/依赖/前置问题（不是设备问题：用法错、缺 curl/ssh、发布件读不出来）
#
# 明确不做：不启动/重启任何服务，不装机，不写设备配置，不出声。
#   唯一的设备侧写操作是 /api/volume 的一次非默认值写入 + 还原（D-030：只改数字域增益，不碰声卡/功放）；
#   原值读不出来（available=false）就不写（写路径判 SKIP 并说明），绝不猜一个「原值」去还原。
#
# 依赖：bash + ssh + curl + sha256sum + tar + grep/sed。**不使用 Python**（D-032：项目内不新增 Python；
#   这里只取少数标量 JSON 字段，用 sed/grep 精确提取，不引解析器）。
set -uo pipefail

SSH_TARGET=""
BASE_URL="http://192.168.63.222"
EXPECT_VERSION_RAW=""
RELEASE_PATH=""
DIST_DIR=""
PASSWORD_VAR="KHAEN_DEPLOY_PASSWORD"
DEVICE_ROOT="/opt/khaen"
CONTROL_SOCKET="/run/khaen/rt-host.sock"
START_TOLERANCE=0
TIMEOUT=10
SSH_TIMEOUT=10
STRICT_SKIPS=0
SELF_TEST=0

usage() { awk 'NR==1{next} /^set -uo pipefail/{exit} {print}' "$0" | sed 's/^# \{0,1\}//'; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --ssh) SSH_TARGET="${2:-}"; shift 2 ;;
    --base-url) BASE_URL="${2:-}"; shift 2 ;;
    --expect) EXPECT_VERSION_RAW="${2:-}"; shift 2 ;;
    --release) RELEASE_PATH="${2:-}"; shift 2 ;;
    --dist) DIST_DIR="${2:-}"; shift 2 ;;
    --password-env) PASSWORD_VAR="${2:-}"; shift 2 ;;
    --device-root) DEVICE_ROOT="${2:-}"; shift 2 ;;
    --socket) CONTROL_SOCKET="${2:-}"; shift 2 ;;
    --start-tolerance) START_TOLERANCE="${2:-0}"; shift 2 ;;
    --timeout) TIMEOUT="${2:-10}"; SSH_TIMEOUT="${2:-10}"; shift 2 ;;
    --strict-skips) STRICT_SKIPS=1; shift ;;
    --self-test) SELF_TEST=1; shift ;;
    --help|-h) usage; exit 0 ;;
    *) echo "unknown argument: $1（--help 看用法）" >&2; exit 2 ;;
  esac
done

BASE_URL="${BASE_URL%/}"

# ---------------- 结果记账（任何一项都不许静默跳过） ----------------
PASS_COUNT=0
SKIP_COUNT=0
FAIL_COUNT=0
FAILS=()
SKIPS=()

ok()   { PASS_COUNT=$((PASS_COUNT + 1)); printf '[PASS] %s\n' "$*"; }
bad()  { FAIL_COUNT=$((FAIL_COUNT + 1)); FAILS+=("$*"); printf '[FAIL] %s\n' "$*"; }
skip() { SKIP_COUNT=$((SKIP_COUNT + 1)); SKIPS+=("$*"); printf '[SKIP] %s\n' "$*"; }
note() { printf '       %s\n' "$*"; }
section() { printf '\n==> %s\n' "$*"; }

die() { printf 'ERROR: %s\n' "$*" >&2; exit 2; }

# ---------------- 依赖与前置 ----------------
command -v curl >/dev/null 2>&1 || die "missing dependency: curl"
command -v ssh  >/dev/null 2>&1 || die "missing dependency: ssh"
command -v sha256sum >/dev/null 2>&1 || die "missing dependency: sha256sum"
# --self-test 不连设备，不需要这两项；其余用法一律要求（没有期望值的门禁是假绿）。
if [[ "${SELF_TEST}" -eq 0 ]]; then
  [[ -n "${SSH_TARGET}" ]] || die "缺少 --ssh <user@host>：设备侧检查（版本目录/进程/控制面/sha256）全都要它"
  [[ -n "${EXPECT_VERSION_RAW}" || -n "${RELEASE_PATH}" ]] \
    || die "缺少 --expect <version> 或 --release <path>：没有期望值就不是门禁（不做「看起来绿」的检查）"
fi

TMP_DIR=""
cleanup() { if [[ -n "${TMP_DIR}" && -d "${TMP_DIR}" ]]; then rm -rf "${TMP_DIR}"; fi; }
trap cleanup EXIT
TMP_DIR="$(mktemp -d)" || die "mktemp failed"
JAR="${TMP_DIR}/cookies.jar"
BODY_FILE="${TMP_DIR}/body.json"

# ---------------- 小工具 ----------------
# 版本号归一：去掉前导 v/V 与空白（tag 是 v0.2.14，manifest/healthz 是 0.2.14）。
norm_version() { printf '%s' "${1:-}" | tr -d '[:space:]' | sed -E 's/^[vV]//'; }

# 从 JSON 文本里取顶层标量字段的实际值（只支持部署门禁用得到的标量；不做通用解析）。
# 为什么不用 jq/python：jq 在设备/工作站上不保证存在；D-032 禁止新增 Python。
# 提取失败返回空串，由调用方判「字段缺失」——不把缺失折成默认值（D-008）。
json_str()  { printf '%s' "$1" | tr -d '\n\r' | sed -n 's/.*"'"$2"'"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | tail -n 1; }
json_num()  { printf '%s' "$1" | tr -d '\n\r' | sed -n 's/.*"'"$2"'"[[:space:]]*:[[:space:]]*\(-\{0,1\}[0-9][0-9.eE+-]*\).*/\1/p' | tail -n 1; }
json_bool() { printf '%s' "$1" | tr -d '\n\r' | sed -n 's/.*"'"$2"'"[[:space:]]*:[[:space:]]*\(true\|false\).*/\1/p' | tail -n 1; }
json_null() { printf '%s' "$1" | tr -d '\n\r' | grep -q '"'"$2"'"[[:space:]]*:[[:space:]]*null'; }

# JSON 字符串转义（密码里可能有引号/反斜杠；只处理这两个，不过度设计）。
json_escape() { local s="$1"; s="${s//\\/\\\\}"; s="${s//\"/\\\"}"; printf '%s' "${s}"; }

remote() {
  ssh -n -o BatchMode=yes -o ConnectTimeout="${SSH_TIMEOUT}" -o LogLevel=ERROR "${SSH_TARGET}" "$1"
}

# 三个 http 函数把结果写进**全局** HTTP_CODE / LAST_BODY，自己返回 0。
#
# 纪律：**绝对不要**写成 code="$(http_get /x)" —— 命令替换会开子 shell，
# 函数里赋的 LAST_BODY 出了子 shell 就丢了（2026-12-13 本地栈实测踩到：
# 状态码是 200，但响应体永远是空串，于是「读到 version 字段」全判假红）。
HTTP_CODE=""
LAST_BODY=""
http_get() {
  local path="$1" code
  code="$(curl -sS --max-time "${TIMEOUT}" -o "${BODY_FILE}" -w '%{http_code}' \
    -b "${JAR}" -c "${JAR}" "${BASE_URL}${path}" 2>/dev/null)" || code="000"
  HTTP_CODE="${code}"
  LAST_BODY="$(cat "${BODY_FILE}" 2>/dev/null || true)"
  return 0
}

# http_send_stdin <method> <path> <csrf|->：请求体从**当前 shell 的 stdin** 读。
# 调用方用 here-string（<<<"$body"）喂进来，不要用管道：管道右侧同样是子 shell。
# 密码因此不进 argv/ps；here-string 只是 bash 的匿名临时文件，进程退出即消失。
http_send_stdin() {
  local method="$1" path="$2" csrf="$3" code
  local args=(-sS --max-time "${TIMEOUT}" -o "${BODY_FILE}" -w '%{http_code}'
              -b "${JAR}" -c "${JAR}" -X "${method}" -H 'Content-Type: application/json')
  if [[ "${csrf}" != "-" ]]; then args+=(-H "X-KHAEN-CSRF: ${csrf}"); fi
  code="$(curl "${args[@]}" --data-binary @- "${BASE_URL}${path}" 2>/dev/null)" || code="000"
  HTTP_CODE="${code}"
  LAST_BODY="$(cat "${BODY_FILE}" 2>/dev/null || true)"
  return 0
}

http_put_json() {
  local path="$1" body="$2" csrf="$3" code
  local args=(-sS --max-time "${TIMEOUT}" -o "${BODY_FILE}" -w '%{http_code}'
              -b "${JAR}" -c "${JAR}" -X PUT -H 'Content-Type: application/json')
  if [[ "${csrf}" != "-" ]]; then args+=(-H "X-KHAEN-CSRF: ${csrf}"); fi
  code="$(curl "${args[@]}" --data-binary "${body}" "${BASE_URL}${path}" 2>/dev/null)" || code="000"
  HTTP_CODE="${code}"
  LAST_BODY="$(cat "${BODY_FILE}" 2>/dev/null || true)"
  return 0
}

is_2xx() { [[ "$1" =~ ^2[0-9][0-9]$ ]]; }
# 两位小数归一（回读比较用；-12 与 -12.0 不该判成不一致）。
num2() { printf '%s' "$1" | awk '{printf "%.2f", $1}'; }

# ---------------- 自检（--self-test：不连设备） ----------------
# 为什么要有：本脚本的判据全靠下面这些解析函数，它们平时只在真机上跑到；没有自检的话
# 「解析错了」和「设备坏了」分不开，而且没人能在 CI 里验证门禁脚本本身。
# 样本取自真实响应形状（docs/API.md §2/§13、crates/rt-host/src/control/core.rs 的 status）。
self_test() {
  local fails=0
  st_ok()  { printf '[PASS] %s\n' "$*"; }
  st_bad() { fails=$((fails + 1)); printf '[FAIL] %s\n' "$*"; }
  eq() { if [[ "$2" == "$3" ]]; then st_ok "$1 = $3"; else st_bad "$1: 期望 [$3] 实得 [$2]"; fi }

  local health='{ "ok": true, "version": "0.2.14", "uptime_s": 1234 }'
  eq 'healthz.version'  "$(json_str  "$health" version)"  '0.2.14'
  eq 'healthz.ok'       "$(json_bool "$health" ok)"       'true'
  eq 'healthz.uptime_s' "$(json_num  "$health" uptime_s)" '1234'

  local login='{"csrf":"c0ffee-csrf","expires_in":3600}'
  eq 'login.csrf' "$(json_str "$login" csrf)" 'c0ffee-csrf'

  local vol='{"ok":true,"db":-6.0,"muted":false,"applied_block":7,"available":true,"reason":null,"source":"rt-host","persisted_db":-3.0,"reasons":{}}'
  eq 'volume.db'        "$(json_num  "$vol" db)"        '-6.0'
  eq 'volume.available' "$(json_bool "$vol" available)" 'true'
  eq 'volume.source'    "$(json_str  "$vol" source)"    'rt-host'
  if json_null "$vol" reason; then st_ok 'volume.reason = null'; else st_bad 'volume.reason 未识别为 null'; fi
  if json_null "$vol" persisted_db; then st_bad 'volume.persisted_db 被误判为 null'; else st_ok 'volume.persisted_db 不是 null'; fi

  local status='{"ok":true,"runtime_state":"running","silent":false,"mute":false,"master_volume_db":-12.0,"master_volume_gain":0.25,"master_volume_applied_block":42,"program_mute":false,"format_mismatch":false}'
  eq 'status.runtime_state' "$(json_str  "$status" runtime_state)" 'running'
  eq 'status.mute'          "$(json_bool "$status" mute)"          'false'
  eq 'status.master_volume_db' "$(json_num "$status" master_volume_db)" '-12.0'
  eq 'status.master_volume_applied_block' "$(json_num "$status" master_volume_applied_block)" '42'
  eq 'status.program_mute'  "$(json_bool "$status" program_mute)"  'false'
  eq 'status 缺字段 -> 空'  "$(json_num  "$status" no_such_field)" ''

  # /proc/<pid>/stat：comm 之后第 20 个字段 = 全行第 22 字段 = starttime。
  local stat_line='4242 (khaen-daemon) S 1 4242 4242 0 -1 4194560 123 0 0 0 5 3 0 0 20 0 4 0 12345 12345678 234 18446744073709551615'
  local rest="${stat_line#*) }"
  eq 'proc.starttime' "$(printf '%s' "$rest" | awk '{print $20}')" '12345'
  local btime=1000 hz=100
  eq 'proc.start_epoch' "$(( btime + 12345 / hz ))" '1123'

  eq 'norm_version v0.2.14' "$(norm_version 'v0.2.14')"  '0.2.14'
  eq 'norm_version  0.2.14' "$(norm_version ' 0.2.14 ')" '0.2.14'
  eq 'num2 -12'             "$(num2 '-12')"              '-12.00'
  eq 'num2 -12.0'           "$(num2 '-12.0')"            '-12.00'
  eq 'json_escape'          "$(json_escape 'a"b\c')"      'a\"b\\c'

  printf '\n自检: %d 项失败\n' "$fails"
  if [[ "$fails" -gt 0 ]]; then exit 1; fi
  printf 'SELF-TEST: PASS（只验解析逻辑；设备侧判据仍需真机跑 deploy/verify-deploy.sh）\n'
  exit 0
}
if [[ "${SELF_TEST}" -eq 1 ]]; then self_test; fi

# ---------------- 参考件：发布件 manifest / webui/dist ----------------
EXPECT_VERSION=""
RELEASE_ROOT=""
MANIFEST=""
MANIFEST_VERSION=""

if [[ -n "${RELEASE_PATH}" ]]; then
  if [[ -d "${RELEASE_PATH}" ]]; then
    RELEASE_ROOT="${RELEASE_PATH}"
  elif [[ -f "${RELEASE_PATH}" ]]; then
    command -v tar >/dev/null 2>&1 || die "缺少 tar，无法解包发布件"
    tar -xzf "${RELEASE_PATH}" -C "${TMP_DIR}" 2>/dev/null || die "解包失败：${RELEASE_PATH}"
    RELEASE_ROOT="$(find "${TMP_DIR}" -maxdepth 1 -mindepth 1 -type d | head -n 1)"
    [[ -n "${RELEASE_ROOT}" ]] || die "发布件里没有顶层目录：${RELEASE_PATH}"
  else
    die "发布件不存在：${RELEASE_PATH}"
  fi
  MANIFEST="${RELEASE_ROOT}/manifest.json"
  [[ -f "${MANIFEST}" ]] || die "发布件缺 manifest.json（不是 khaen-release/v1 发布件？）：${RELEASE_ROOT}"
  MANIFEST_VERSION="$(json_str "$(cat "${MANIFEST}")" version)"
  [[ -n "${MANIFEST_VERSION}" ]] || die "manifest.json 里读不到 version：${MANIFEST}"
  if [[ -n "${EXPECT_VERSION_RAW}" ]]; then
    if [[ "$(norm_version "${EXPECT_VERSION_RAW}")" != "$(norm_version "${MANIFEST_VERSION}")" ]]; then
      die "--expect ${EXPECT_VERSION_RAW} 与发布件 manifest version ${MANIFEST_VERSION} 不一致（先对齐期望值）"
    fi
  fi
  EXPECT_VERSION="$(norm_version "${MANIFEST_VERSION}")"
else
  EXPECT_VERSION="$(norm_version "${EXPECT_VERSION_RAW}")"
fi
[[ -n "${EXPECT_VERSION}" ]] || die "期望版本为空"

EXPECTED_DIR="${DEVICE_ROOT}/releases/${EXPECT_VERSION}"

# dist 参考件优先级：--dist > 发布件内 webui/dist > 仓库 webui/dist
if [[ -n "${DIST_DIR}" ]]; then
  :
elif [[ -n "${RELEASE_ROOT}" && -d "${RELEASE_ROOT}/webui/dist/assets" ]]; then
  DIST_DIR="${RELEASE_ROOT}/webui/dist"
elif [[ -d "$(dirname "$0")/../webui/dist/assets" ]]; then
  DIST_DIR="$(cd "$(dirname "$0")/.." && pwd)/webui/dist"
fi

printf 'khaen 部署门禁 · 设备侧（D-042 第 2 段）\n'
printf '  工作站:   %s\n' "$(uname -srm 2>/dev/null || echo unknown)"
printf '  设备 ssh: %s\n' "${SSH_TARGET}"
printf '  daemon:   %s\n' "${BASE_URL}"
printf '  期望版本: %s（目录 %s）\n' "${EXPECT_VERSION}" "${EXPECTED_DIR}"
printf '  发布件:   %s\n' "${RELEASE_ROOT:-(未提供，跳过 manifest sha256)}"
printf '  dist 参考: %s\n' "${DIST_DIR:-(未找到，跳过 index asset sha256)}"

# ============================================================
section '1/7 版本目录：readlink -f /opt/khaen/current'
# ============================================================
# 先单独探一次 ssh 可达性：后面每条设备侧检查的失败都能归因，而不是一句「读不到」。
SSH_OK=0
if remote "true" >/dev/null 2>&1; then
  SSH_OK=1
  ok "ssh 可达：${SSH_TARGET}（BatchMode：不接受交互式密码/主机密钥确认）"
else
  bad "ssh 不可达：${SSH_TARGET}（BatchMode=yes；连通性/密钥/known_hosts 任一不满足都会这样）——以下设备侧检查因此全红"
fi

CURRENT_EXISTS="$(remote "test -d ${DEVICE_ROOT}/current && echo yes || echo no" 2>/dev/null)"
if [[ "${CURRENT_EXISTS}" != "yes" ]]; then
  bad "设备上没有 ${DEVICE_ROOT}/current（未装机，或安装根不是 ${DEVICE_ROOT}）"
fi
CURRENT_TARGET=""
if ! CURRENT_TARGET="$(remote "readlink -f ${DEVICE_ROOT}/current" 2>/dev/null)"; then
  bad "读不到 ${DEVICE_ROOT}/current 的指向（current 不存在或 ssh 不可达；先看上面的 ssh 探测结果）"
elif [[ "${CURRENT_TARGET}" == "${EXPECTED_DIR}" ]]; then
  ok "current -> ${CURRENT_TARGET}（== 期望目录）"
else
  bad "current -> ${CURRENT_TARGET}（期望 ${EXPECTED_DIR}）"
fi

# 安装时刻 = current 符号链接自身的 mtime（install.sh 用 mv -Tf 换链，时刻即装机时刻）。
INSTALL_EPOCH=""
if INSTALL_EPOCH="$(remote "stat -c %Y ${DEVICE_ROOT}/current" 2>/dev/null)" && [[ -n "${INSTALL_EPOCH}" ]]; then
  install_txt="$(remote "date -d ${INSTALL_EPOCH} '+%F %T %Z'" 2>/dev/null || echo "epoch ${INSTALL_EPOCH}")"
  note "安装时刻: ${install_txt}（epoch ${INSTALL_EPOCH}）"
else
  INSTALL_EPOCH=""
  note "安装时刻读不到（stat 失败）：下面的「启动晚于安装」会判 FAIL，请先排查而不是放宽容差"
fi

# 发布件布局：/opt/khaen/current/bin 只允许三个可执行（T98-01 / D-040）。
BIN_LIST="$(remote "ls -1 ${DEVICE_ROOT}/current/bin 2>/dev/null" 2>/dev/null)"
ACTUAL_BINS="$(printf '%s\n' "${BIN_LIST}" | sed '/^$/d' | sort | tr '\n' ' ' | sed 's/ *$//')"
EXPECT_BINS="khaen khaen-daemon khaen-rt-host"
if [[ -z "${ACTUAL_BINS}" ]]; then
  bad "读不到 ${DEVICE_ROOT}/current/bin 的目录列表"
elif [[ "${ACTUAL_BINS}" == "${EXPECT_BINS}" ]]; then
  ok "current/bin = [${ACTUAL_BINS}]（发布件只允许三个可执行）"
else
  bad "current/bin = [${ACTUAL_BINS}]（期望 [${EXPECT_BINS}]：多出研发期工具或缺少产品可执行）"
fi

# ============================================================
section '2/7 落地文件：已安装二进制 sha256 == 发布件 manifest'
# ============================================================
if [[ -z "${MANIFEST}" ]]; then
  skip "未提供 --release，无法比对已安装二进制的 sha256（正式门禁必须补上这一段）"
else
  MANIFEST_JSON="$(cat "${MANIFEST}")"
  for bin in khaen khaen-daemon khaen-rt-host; do
    want="$(printf '%s' "${MANIFEST_JSON}" | tr '}' '\n' | grep -F "\"bin/${bin}\"" | sed -n 's/.*"sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' | head -n 1)"
    if [[ -z "${want}" ]]; then
      bad "发布件 manifest 里没有 bin/${bin} 的 sha256（发布件不完整）"
      continue
    fi
    got="$(remote "sha256sum ${DEVICE_ROOT}/current/bin/${bin} 2>/dev/null | cut -d' ' -f1" 2>/dev/null)"
    if [[ -z "${got}" ]]; then
      bad "读不到设备上 bin/${bin} 的 sha256"
    elif [[ "${got}" == "${want}" ]]; then
      ok "bin/${bin} sha256 ${got:0:16}… 与发布件一致"
    else
      bad "bin/${bin} sha256 不一致：设备 ${got} / 发布件 ${want}"
    fi
  done
fi

# ============================================================
section '3/7 运行中进程：exe 指向该版本 + 启动晚于安装（只查文件不算通过）'
# ============================================================
for name in khaen-daemon khaen-rt-host; do
  pid="$(remote "pgrep -x ${name} | head -n 1" 2>/dev/null)"
  if [[ -z "${pid}" ]]; then
    bad "${name}: 没有运行中的进程（装了不等于在跑）"
    continue
  fi
  exe="$(remote "readlink /proc/${pid}/exe" 2>/dev/null)"
  exe="${exe% (deleted)}"
  if [[ "${exe}" == "${EXPECTED_DIR}/bin/${name}" ]]; then
    ok "${name} pid=${pid} exe=${exe}"
  else
    bad "${name} pid=${pid} exe=${exe}（期望 ${EXPECTED_DIR}/bin/${name}）—— 跑的不是这个版本"
  fi

  # 进程启动时刻 = btime + starttime/CLK_TCK（/proc/<pid>/stat 第 22 字段）。
  proc_stat="$(remote "cat /proc/${pid}/stat" 2>/dev/null)"
  btime="$(remote "awk '/^btime/{print \$2; exit}' /proc/stat" 2>/dev/null)"
  hz="$(remote "getconf CLK_TCK" 2>/dev/null)"
  if [[ -n "${proc_stat}" && -n "${btime}" && -n "${hz}" && "${hz}" -gt 0 ]] 2>/dev/null; then
    rest="${proc_stat#*) }"
    starttime="$(printf '%s' "${rest}" | awk '{print $20}')"
    if [[ -n "${starttime}" ]]; then
      start_epoch=$(( btime + starttime / hz ))
      start_txt="$(remote "date -d ${start_epoch} '+%F %T %Z'" 2>/dev/null || echo "epoch ${start_epoch}")"
      note "${name} 启动时刻 ${start_txt}（epoch ${start_epoch}）"
      if [[ -z "${INSTALL_EPOCH}" ]]; then
        bad "${name}: 安装时刻未知，无法证明「启动晚于安装」（2026-11-26 踩过的坑）"
      elif [[ $(( start_epoch + START_TOLERANCE )) -ge "${INSTALL_EPOCH}" ]]; then
        ok "${name}: 启动晚于安装（start ${start_epoch} >= install ${INSTALL_EPOCH}，容差 ${START_TOLERANCE}s）"
      else
        bad "${name}: 启动早于安装（start ${start_epoch} < install ${INSTALL_EPOCH}）—— 换版后没重启，跑的是旧进程"
      fi
    else
      bad "${name}: /proc/${pid}/stat 解析失败（拿不到 starttime）"
    fi
  else
    bad "${name}: 读不到 /proc 启动时刻（proc_stat/btime/CLK_TCK 缺失）"
  fi
done

# ============================================================
section '4/7 /healthz：2xx 且 version == 期望版本'
# ============================================================
http_get /healthz
HEALTH_CODE="${HTTP_CODE}"
if [[ "${HEALTH_CODE}" == "000" ]]; then
  bad "/healthz 不可达（${BASE_URL}/healthz）"
elif ! is_2xx "${HEALTH_CODE}"; then
  bad "/healthz 返回 HTTP ${HEALTH_CODE}（期望 2xx）"
else
  health_version="$(json_str "${LAST_BODY}" version)"
  health_ok="$(json_bool "${LAST_BODY}" ok)"
  health_uptime="$(json_num "${LAST_BODY}" uptime_s)"
  if [[ -z "${health_version}" ]]; then
    bad "/healthz 2xx 但读不到 version 字段：${LAST_BODY:0:160}"
  elif [[ "$(norm_version "${health_version}")" == "$(norm_version "${EXPECT_VERSION}")" ]]; then
    ok "/healthz 2xx version=${health_version} ok=${health_ok} uptime_s=${health_uptime}"
  else
    bad "/healthz version=${health_version}（期望 ${EXPECT_VERSION}）—— 二进制里打进的是别的版本"
  fi
fi

# ============================================================
section '5/7 服务端 index asset：文件名与 sha256 == 发布件 webui/dist'
# ============================================================
http_get /
INDEX_CODE="${HTTP_CODE}"
SERVED_ASSET=""
if [[ "${INDEX_CODE}" == "000" ]]; then
  bad "/ 不可达（${BASE_URL}/）"
elif ! is_2xx "${INDEX_CODE}"; then
  bad "/ 返回 HTTP ${INDEX_CODE}（期望 2xx；静态资源没内嵌？）"
else
  SERVED_ASSET="$(printf '%s' "${LAST_BODY}" | grep -o '/assets/index-[A-Za-z0-9_-]*\.js' | head -n 1)"
  if [[ -z "${SERVED_ASSET}" ]]; then
    bad "/ 2xx 但 HTML 里找不到 /assets/index-*.js 引用（前端没打进二进制？）"
  else
    note "服务端 / 引用的 asset: ${SERVED_ASSET}"
    if [[ -z "${DIST_DIR}" || ! -d "${DIST_DIR}/assets" ]]; then
      skip "没有 dist 参考件，无法比对 ${SERVED_ASSET} 的文件名与 sha256（用 --dist 或 --release 指定）"
    else
      local_ref="$(ls -1 "${DIST_DIR}/assets"/index-*.js 2>/dev/null | head -n 1)"
      if [[ -z "${local_ref}" ]]; then
        bad "dist 参考件里没有 index-*.js：${DIST_DIR}/assets"
      else
        ref_name="/assets/$(basename "${local_ref}")"
        if [[ "${SERVED_ASSET}" == "${ref_name}" ]]; then
          ok "index asset 文件名一致：${ref_name}"
        else
          bad "index asset 文件名不一致：服务端 ${SERVED_ASSET} / 发布件 ${ref_name}"
        fi
        ref_sha="$(sha256sum "${local_ref}" | cut -d' ' -f1)"
        served_sha="$(curl -sS --max-time "${TIMEOUT}" "${BASE_URL}${SERVED_ASSET}" 2>/dev/null | sha256sum | cut -d' ' -f1)"
        if [[ "${served_sha}" == "${ref_sha}" ]]; then
          ok "index asset sha256 一致：${served_sha:0:16}…"
        else
          bad "index asset sha256 不一致：服务端 ${served_sha} / 发布件 ${ref_sha}"
        fi
      fi
    fi
  fi
fi

# ============================================================
section '6/7 控制面：socket status 的 runtime_state / mute / master_volume_db'
# ============================================================
SOCK_EXISTS="$(remote "test -S ${CONTROL_SOCKET} && echo yes || echo no" 2>/dev/null)"
if [[ "${SOCK_EXISTS}" != "yes" ]]; then
  bad "控制 socket 不存在：${CONTROL_SOCKET}（rt-host 未起，或 KHAEN_CONTROL=off）"
else
  STATUS_JSON=""
  if remote "command -v socat >/dev/null 2>&1" >/dev/null 2>&1; then
    STATUS_JSON="$(remote "printf '{\"op\":\"status\"}\n' | socat -t 2 - UNIX-CONNECT:${CONTROL_SOCKET}" 2>/dev/null)"
  fi
  if [[ -z "${STATUS_JSON}" ]] && remote "command -v nc >/dev/null 2>&1" >/dev/null 2>&1; then
    STATUS_JSON="$(remote "printf '{\"op\":\"status\"}\n' | nc -U -w 2 ${CONTROL_SOCKET}" 2>/dev/null)"
  fi
  STATUS_JSON="$(printf '%s\n' "${STATUS_JSON}" | sed '/^[[:space:]]*$/d' | tail -n 1)"
  if [[ -z "${STATUS_JSON}" ]]; then
    skip "socket 在，但设备上没有 socat/nc 或 status 读回为空 —— 控制面字段未核对（设备上装 socat 后重跑）"
  else
    runtime_state="$(json_str "${STATUS_JSON}" runtime_state)"
    mute="$(json_bool "${STATUS_JSON}" mute)"
    master_db="$(json_num "${STATUS_JSON}" master_volume_db)"
    note "status 实测: runtime_state=${runtime_state:-<缺失>} mute=${mute:-<缺失>} master_volume_db=${master_db:-<缺失>}"
    if [[ -z "${runtime_state}" ]]; then
      bad "status 缺 runtime_state 字段（旧 rt-host？）"
    elif [[ "${runtime_state}" == "running" ]]; then
      ok "runtime_state=running"
    else
      bad "runtime_state=${runtime_state}（期望 running）"
    fi
    if [[ -z "${mute}" ]]; then
      bad "status 缺 mute 字段"
    else
      ok "mute=${mute}（实测值：只如实打印，不预设设备该不该静音）"
    fi
    if [[ -z "${master_db}" ]]; then
      if json_null "${STATUS_JSON}" master_volume_db; then
        bad "master_volume_db=null（D-030 要求 rt-host 必报当前生效值，不许编数）"
      else
        bad "status 缺 master_volume_db 字段"
      fi
    else
      ok "master_volume_db=${master_db}"
    fi
  fi
fi

# ============================================================
section '7/7 写路径：登录 + CSRF + PUT /api/volume 非默认值 + 回读一致 + 还原'
# ============================================================
CRED_VALUE=""
if [[ -n "${PASSWORD_VAR}" ]]; then
  CRED_VALUE="$(printenv "${PASSWORD_VAR}" 2>/dev/null || true)"
fi
CSRF=""
if [[ -z "${CRED_VALUE}" ]]; then
  skip "环境变量 ${PASSWORD_VAR} 为空：写路径未验证（D-033 要求发版前必须有真写一次的证据；正式门禁用 --strict-skips）"
else
  rm -f "${JAR}"
  login_body="$(printf '{"password":"%s"}' "$(json_escape "${CRED_VALUE}")")"
  http_send_stdin POST /api/auth/login - <<<"${login_body}"
  unset login_body
  login_code="${HTTP_CODE}"
  case "${login_code}" in
    200)
      CSRF="$(json_str "${LAST_BODY}" csrf)"
      if [[ -z "${CSRF}" ]]; then
        bad "登录 200 但响应体没有 csrf（写请求必带 X-KHAEN-CSRF）"
      else
        ok "登录成功，拿到 CSRF（长度 ${#CSRF}）"
      fi
      ;;
    401) bad "登录失败 HTTP 401（${PASSWORD_VAR} 里的密码不对）" ;;
    429) bad "登录被限速 HTTP 429（同源 60s 内失败 5 次；等一分钟再跑，不许改脚本绕过）" ;;
    409) bad "登录 HTTP 409 not_configured（设备还没 setup 管理员密码）" ;;
    *)   bad "登录返回 HTTP ${login_code}：${LAST_BODY:0:160}" ;;
  esac

  if [[ -n "${CSRF}" ]]; then
    http_get /api/volume
    vol_code="${HTTP_CODE}"
    if ! is_2xx "${vol_code}"; then
      bad "GET /api/volume 返回 HTTP ${vol_code}（写路径无法开始）"
    else
      vol_available="$(json_bool "${LAST_BODY}" available)"
      orig_db="$(json_num "${LAST_BODY}" db)"
      vol_source="$(json_str "${LAST_BODY}" source)"
      note "GET /api/volume: db=${orig_db:-<缺失>} available=${vol_available:-<缺失>} source=${vol_source:-<缺失>}"
      if [[ "${vol_available}" != "true" || -z "${orig_db}" ]]; then
        skip "无法回读当前总音量（available=${vol_available:-?}）：拿不到原值就不写，绝不猜一个值去还原（D-008）"
      else
        target_db="-12"
        if [[ "$(num2 "${orig_db}")" == "-12.00" ]]; then
          target_db="-11.5"
        fi
        http_put_json /api/volume "{\"db\":${target_db}}" "${CSRF}"
        put_code="${HTTP_CODE}"
        put_body="${LAST_BODY}"
        put_error_code="$(json_str "${put_body}" code)"
        if [[ "${put_code}" == "403" ]]; then
          bad "PUT /api/volume 返回 403 ${put_error_code:-forbidden}（CSRF/鉴权问题；用户一点就失败的正是这个）"
        elif [[ "${put_code}" == "401" ]]; then
          bad "PUT /api/volume 返回 401（会话失效）"
        elif is_2xx "${put_code}"; then
          ok "PUT /api/volume {db:${target_db}} -> HTTP ${put_code}（op=$(json_str "${put_body}" op)，无 403）"
          http_get /api/volume
          rb_code="${HTTP_CODE}"
          rb_db="$(json_num "${LAST_BODY}" db)"
          if ! is_2xx "${rb_code}"; then
            bad "PUT 后回读 GET /api/volume 返回 HTTP ${rb_code}"
          elif [[ -z "${rb_db}" ]]; then
            bad "PUT 后回读拿不到 db（响应：${LAST_BODY:0:160}）"
          elif [[ "$(num2 "${rb_db}")" == "$(num2 "${target_db}")" ]]; then
            ok "回读一致：db=${rb_db}（写入 ${target_db}）"
          else
            bad "回读不一致：写入 ${target_db}，回读 ${rb_db}"
          fi
          # 还原：必须回到原值并回读确认（原值只在本次运行内存里，不落盘）。
          http_put_json /api/volume "{\"db\":${orig_db}}" "${CSRF}"
          restore_code="${HTTP_CODE}"
          if is_2xx "${restore_code}"; then
            http_get /api/volume
            restored_db="$(json_num "${LAST_BODY}" db)"
            if [[ -n "${restored_db}" && "$(num2 "${restored_db}")" == "$(num2 "${orig_db}")" ]]; then
              ok "已还原原值 db=${orig_db}"
            else
              bad "还原后回读 ${restored_db:-<缺失>} != 原值 ${orig_db}（设备音量可能被留在非默认值，请手工恢复）"
            fi
          else
            bad "还原失败 HTTP ${restore_code}（原值 ${orig_db} dB 未恢复，请手工恢复）"
          fi
        else
          bad "PUT /api/volume 返回 HTTP ${put_code}（${put_error_code:-?}）：${put_body:0:160}"
        fi
      fi
    fi
    http_send_stdin POST /api/auth/logout "${CSRF}" <<<'{}'
    logout_code="${HTTP_CODE}"
    if [[ "${logout_code}" != "200" && "${logout_code}" != "204" ]]; then
      note "退出登录返回 HTTP ${logout_code:-???}（幂等收尾，不影响门禁结论）"
    fi
  fi
  unset CRED_VALUE
fi

# ============================================================
section '汇总'
# ============================================================
printf 'PASS %d / FAIL %d / SKIP %d\n' "${PASS_COUNT}" "${FAIL_COUNT}" "${SKIP_COUNT}"
if [[ ${#SKIPS[@]} -gt 0 ]]; then
  printf '\nSKIP（不是通过；必须逐条写进交接报告说明原因）：\n'
  for item in "${SKIPS[@]}"; do printf '  - %s\n' "${item}"; done
fi
if [[ ${#FAILS[@]} -gt 0 ]]; then
  printf '\nFAIL 明细（任一条红 = 不部署）：\n'
  for item in "${FAILS[@]}"; do printf '  - %s\n' "${item}"; done
fi

if [[ ${#FAILS[@]} -gt 0 ]]; then
  printf '\nDEPLOY GATE: RED（%d 项 FAIL）\n' "${#FAILS[@]}"
  exit 1
fi
if [[ "${STRICT_SKIPS}" -eq 1 && ${#SKIPS[@]} -gt 0 ]]; then
  printf '\nDEPLOY GATE: RED（--strict-skips：%d 项 SKIP 视为不通过）\n' "${#SKIPS[@]}"
  exit 1
fi
if [[ ${#SKIPS[@]} -gt 0 ]]; then
  printf '\nDEPLOY GATE: PASS（但有 %d 项 SKIP，未覆盖的检查不得当作已通过）\n' "${#SKIPS[@]}"
else
  printf '\nDEPLOY GATE: PASS（全部检查通过）\n'
fi
exit 0
