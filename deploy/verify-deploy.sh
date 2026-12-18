#!/usr/bin/env bash
# khaen 部署门禁 · 第二段：装机后 · 设备侧（跑在**工作站**，通过 ssh + curl 验收**设备**）
#
# 依据：D-042（部署门禁三段，缺一段或任一段红 → 不部署）。本脚本只做第 2 段；
# 第 1 段（装机前：CI/check/webui/E2E/发布件 sha）与第 3 段（浏览器侧 device-smoke.spec.ts）不在本脚本里。
#
# 为什么必须有这一段（全部是实测踩过的坑，见 docs/DEPLOY-GATE.md）：
#   - 历史上出现过「装了新版、跑的还是旧版」：只查文件不算，必须查**运行中进程**的
#     readlink /proc/<pid>/exe 与启动时刻（2026-11-26 踩过）；
#   - 出现过「服务端 index 指的 asset 与发布件不是同一份」（旧 bundle 被打进二进制）。
#     这条现象有**两个**来源，2026-12-13 实测踩到过后者两次（误报）：① 二进制里真打进了旧 bundle；
#     ② 本机 webui/dist 本来就不属于这个发布件（工作树有未提交的前端改动时 dist 被重建成新哈希）。
#     所以拆成两条互补判据：第 5 项比对**本机参考件**（来源可疑时降级 WARN，不判红）；
#     第 5b 项在**设备上**直接看运行中二进制内嵌的 asset 名是否就是服务端提供的那个（不依赖本机
#     dist，是"旧 bundle"这个缺陷的硬判据）。
#   - 出现过「用户一点就 403」（写请求漏带 CSRF）——所以写路径必须真的带会话 + CSRF 写一次再回读。
#   - 发布件只装三个可执行（D-040）：除了查 bin/ 恰好三个，还要查**这唯一的 khaen 是否真的带齐
#     dev 入口**（第 1b 项）——旧工具不再分发，入口少一个就等于那个工具在设备上不存在。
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
#                           显式给出 = 你声明"这份 dist 就是这个发布件的"，第 5 项因此**不**因工作树
#                           不干净而降级（仍判 FAIL）；不给时只有「工作树干净且 HEAD == 发布件 commit」
#                           才允许判红（否则降级 WARN，见第 5 项说明）。
#   --password-env <VAR>    存管理员密码的环境变量名，默认 KHAEN_DEPLOY_PASSWORD。
#   --device-root <dir>     设备安装根，默认 /opt/khaen。
#   --socket <path>         控制 socket，默认 /run/khaen/rt-host.sock。
#   --start-tolerance <s>   「进程启动晚于安装时刻」允许的秒级容差，默认 0（不放宽；只用于时钟取整）。
#   --timeout <s>           curl/ssh 单次超时，默认 10。
#   --strict-skips          SKIP 也算红（正式发布前的门禁建议打开；默认 SKIP 只记录不判红）。
#   --self-test             不连设备，只验证本脚本的解析逻辑（JSON 标量提取 / /proc starttime /
#                           版本归一 / 数值归一 / JSON 转义 / 多行 manifest 的 files[] 条目解析 /
#                           游离进程过滤 / ssh 重试计划 / 参考件来源归类（干净/脏/commit 不符/无 git/
#                           --dist 显式）/ 二进制内嵌 asset 名解析与比对）。可进 CI：脚本改坏了就红。
#   --help
#
# 退出码（语义固定；脚本被 || true 吞掉就等于没有门禁）：
#   0 = 无 FAIL（可能有 SKIP/WARN，SKIP/WARN 必须逐条写进交接报告）
#   1 = 至少一项 FAIL（明细逐条打印，含实测值）
#   2 = 参数/依赖/前置问题（不是设备问题：用法错、缺 curl/ssh、发布件读不出来）
#
# 明确不做：不启动/重启任何服务，不装机，不写设备配置，不出声。
#   唯一的设备侧写操作是 /api/volume 的一次非默认值写入 + 还原（D-030：只改数字域增益，不碰声卡/功放）；
#   原值读不出来（available=false）就不写（写路径判 SKIP 并说明），绝不猜一个「原值」去还原。
#
# 依赖：bash + ssh + curl + sha256sum + tar + grep/sed（可选 base64）。
#   **脚本本体不用 Python**（D-032：项目内不新增 Python；这里只取少数标量 JSON 字段，用 sed/grep
#   精确提取，不引解析器）。唯一例外是**设备侧**读控制 socket 的最后回退：设备没有 socat、nc 又是
#   netcat-traditional（不支持 -U）时，用设备自带的 python3 连一次 unix socket（2026-12-13 实测）。
#   这是"设备上本来就有的工具"，与"项目内新增 Python 依赖"无关：脚本本身仍是纯 bash。
#
# ssh 抗抖动（2026-12-13 实测）：设备 sshd 在短时间内多次连接后会偶发一次
#   `Connection closed by 192.168.63.222 port 22`，等几十秒即恢复。把它当成"不可达"会让 7 项检查
#   全红（假红）。所以：本机 ssh 支持时用 ControlMaster 复用连接，且每条 ssh 命令在**连接类失败**
#   （退出码 255）上重试 3 次、间隔 2/5/10 秒；重试逐次打印，最后仍失败才判红。
set -uo pipefail

SSH_TARGET=""
BASE_URL="http://192.168.63.222"
EXPECT_VERSION_RAW=""
RELEASE_PATH=""
DIST_DIR=""
# 1 = 用户用 --dist 显式给了参考件（= 声明“这份 dist 就是发布件的”，第 5 项不再因工作树不干净降级）。
DIST_EXPLICIT=0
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
    --dist) DIST_DIR="${2:-}"; DIST_EXPLICIT=1; shift 2 ;;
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

# 仓库根（本脚本的上一级）。第 5 项要用它判断参考 webui/dist 的来源（工作树是否干净、HEAD 是否
# 就是发布件的 commit）。脚本可能被拷到别处运行（例如工作站没有 .git），所以只求值、不假设是工作树。
REPO_ROOT="$(cd "$(dirname "$0")/.." 2>/dev/null && pwd)"

# ---------------- 结果记账（任何一项都不许静默跳过） ----------------
PASS_COUNT=0
SKIP_COUNT=0
FAIL_COUNT=0
WARN_COUNT=0
FAILS=()
SKIPS=()
WARNINGS=()

ok()   { PASS_COUNT=$((PASS_COUNT + 1)); printf '[PASS] %s\n' "$*"; }
bad()  { FAIL_COUNT=$((FAIL_COUNT + 1)); FAILS+=("$*"); printf '[FAIL] %s\n' "$*"; }
skip() { SKIP_COUNT=$((SKIP_COUNT + 1)); SKIPS+=("$*"); printf '[SKIP] %s\n' "$*"; }
# WARN：值得提醒但**不判红**（例如 systemd 主进程之外的游离同名进程）。不改退出码，汇总里逐条列出。
warn() { WARN_COUNT=$((WARN_COUNT + 1)); WARNINGS+=("$*"); printf '[WARN] %s\n' "$*"; }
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
SSH_ERR=""
# ssh 连接复用参数（非空表示本机 ssh 支持 ControlMaster）；由 probe_ssh_mux 填充。
SSH_MUX_OPTS=()
SSH_MUX_LABEL="逐次新建连接"

# 收尾时关闭 ControlMaster（路径在调用时才求值：定义这一刻 TMP_DIR 还是空的）。
ssh_mux_close() {
  [[ -n "${TMP_DIR}" ]] || return 0
  ssh -n -o BatchMode=yes -o ConnectTimeout=2 -o LogLevel=ERROR \
    -o "ControlPath=${TMP_DIR}/ssh-mux-%C" -O exit "${SSH_TARGET:-}" >/dev/null 2>&1 || true
}
cleanup() {
  ssh_mux_close
  if [[ -n "${TMP_DIR}" && -d "${TMP_DIR}" ]]; then rm -rf "${TMP_DIR}"; fi
}
trap cleanup EXIT
TMP_DIR="$(mktemp -d)" || die "mktemp failed"
SSH_ERR="${TMP_DIR}/ssh.err"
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

# ---------------- ssh：重试 + 连接复用 ----------------
# 见文件头：设备 sshd 在短时间内多次连接后会偶发一次 `Connection closed`，等几十秒即恢复。
# 只重试、不吞错误：3 次都失败仍把 255 交给调用方判红。
SSH_ATTEMPTS=3
SSH_RETRY_DELAYS=(2 5 10)
# 重试事件落**文件**而不是变量：`out="$(remote ...)"` 会开子 shell，函数里的计数/数组出了子 shell
# 就丢了（本脚本文件头第 141 行同一条纪律）。调用方常把 stderr 重定向到 /dev/null，所以即时打印
# 只是"顺带看到"，**汇总里必定重印一遍**，保证"重试了几次"永远能在输出里查到。
SSH_RETRY_LOG="${TMP_DIR}/ssh-retries.log"
: > "${SSH_RETRY_LOG}" 2>/dev/null || true

ssh_retry_count() { wc -l < "${SSH_RETRY_LOG}" 2>/dev/null | tr -d ' ' || printf '0'; }

# 一次连接类失败（退出码 255）后的等待。把 ssh 自己的 stderr 最后一行打出来（能看出是
# "Connection closed" 还是认证/超时），并把"第几次失败"写进输出——门禁输出要能自证重试过。
ssh_retry_wait() {
  local attempt="$1" delay reason note
  delay="${SSH_RETRY_DELAYS[$((attempt - 1))]:-10}"
  reason="$(tr -d '\r' < "${SSH_ERR}" 2>/dev/null | sed '/^[[:space:]]*$/d' | tail -n 1)"
  note="ssh 连接失败（第 ${attempt}/${SSH_ATTEMPTS} 次）：${reason:-<无 stderr>}；${delay}s 后重试"
  printf '%s\n' "${note}" >> "${SSH_RETRY_LOG}" 2>/dev/null || true
  printf '       %s\n' "${note}" >&2
  sleep "${delay}"
}

# 在设备上跑一条命令（-n：不读 stdin）。**只在 rc==255（ssh 自身的连接/认证错误）上重试**；
# 远端命令自己的非 0 退出码（`test -d` 不成立、`readlink` 失败等）立即返回，不白等 17 秒。
remote() {
  local cmd="$1" attempt=1 rc=0 out=""
  while (( attempt <= SSH_ATTEMPTS )); do
    out="$(ssh -n -o BatchMode=yes -o ConnectTimeout="${SSH_TIMEOUT}" -o LogLevel=ERROR \
      ${SSH_MUX_OPTS[@]+"${SSH_MUX_OPTS[@]}"} "${SSH_TARGET}" "${cmd}" 2>"${SSH_ERR}")"
    rc=$?
    if (( rc != 255 )); then printf '%s' "${out}"; return "${rc}"; fi
    if (( attempt < SSH_ATTEMPTS )); then ssh_retry_wait "${attempt}"; fi
    attempt=$((attempt + 1))
  done
  return "${rc}"
}

# 在设备上跑一段**多行只读**脚本（stdin 传脚本，远端 `bash -s -- <args...>`）。
# 为什么需要它：/proc 扫描、socat/nc/python3 回退这类逻辑塞进一条带多层引号的 ssh 命令会失控。
# 注意：这里**不能**加 -n——加了 stdin 会接到 /dev/null，远端 bash 立刻 EOF，什么都不跑。
remote_script() {
  local script="$1"; shift
  local attempt=1 rc=0 out=""
  while (( attempt <= SSH_ATTEMPTS )); do
    out="$(printf '%s' "${script}" | ssh -o BatchMode=yes -o ConnectTimeout="${SSH_TIMEOUT}" \
      -o LogLevel=ERROR ${SSH_MUX_OPTS[@]+"${SSH_MUX_OPTS[@]}"} "${SSH_TARGET}" "bash -s -- $*" 2>"${SSH_ERR}")"
    rc=$?
    if (( rc != 255 )); then printf '%s' "${out}"; return "${rc}"; fi
    if (( attempt < SSH_ATTEMPTS )); then ssh_retry_wait "${attempt}"; fi
    attempt=$((attempt + 1))
  done
  return "${rc}"
}

# 探测本机 ssh 能不能用 ControlMaster：复用一条连接能显著减少新建连接数，从而降低触发设备
# sshd 短时断连的概率（只是降低概率，不能替代上面的重试）。为什么要探测而不是无脑加参数：
# Windows/Git Bash 的 ssh 会因为 ControlPath 过长**静默**退化成逐次连接，且每条命令打一行警告；
# 所以确认 session 复用 socket 真的建出来了，没建就整场关掉。
probe_ssh_mux() {
  local path="${TMP_DIR}/ssh-mux-%C"
  if ! ssh -n -o BatchMode=yes -o ConnectTimeout="${SSH_TIMEOUT}" -o LogLevel=ERROR \
      -o ControlMaster=auto -o "ControlPath=${path}" -o ControlPersist=60 \
      "${SSH_TARGET}" true >/dev/null 2>&1; then
    SSH_MUX_LABEL="逐次新建连接（ControlMaster 探测失败；重试仍然生效）"
    return 0
  fi
  if compgen -G "${TMP_DIR}/ssh-mux-*" >/dev/null 2>&1; then
    SSH_MUX_OPTS=(-o ControlMaster=auto -o "ControlPath=${path}" -o ControlPersist=60)
    SSH_MUX_LABEL="ControlMaster 复用（ControlPath ${path}）"
  else
    SSH_MUX_LABEL="逐次新建连接（本机 ssh 的 ControlMaster 不可用：session 复用 socket 未建立）"
  fi
}
if [[ -n "${SSH_TARGET}" ]]; then probe_ssh_mux; fi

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

# ---------------- 发布件 manifest（files[] 数组） ----------------
# manifest 是 `khaen-release/v1`：{"schema","version","commit","target","files":[{"path","bytes","sha256"}]}。
# 关键：CI（.github/workflows/release.yml）用 `json.dumps(indent=2, sort_keys=True)` 写它，
# 所以**同一个条目的 path 与 sha256 不在同一行**。2026-12-13 实测：旧实现先按行 grep 再在同一行找
# sha256，多行 JSON 下恒取空 → 三项 bin/ 检查全部假红（发布件其实是完整的）。
# 现在先把每个 files[] 条目压成一行（条目的边界是 "},{"），再在**同一行**里取 path ↔ sha256。
# 去掉换行后，files[] 条目的边界是 "}," + 缩进空白 + "{"（indent=2 的 manifest 里条目前面有空格），
# 所以必须用 [[:space:]]* 吃掉缩进；只匹配 ",}" 会漏（2026-12-13 自检抓到）。
manifest_compact() { printf '%s' "$1" | tr -d '\n\r' | sed -E 's/\},[[:space:]]*\{/}\n{/g'; }

# manifest_sha <manifest 文本> <条目 path>：取该条目的 sha256；空串 = manifest 里没有这个条目。
manifest_sha() {
  manifest_compact "$1" \
    | grep -E "\"path\"[[:space:]]*:[[:space:]]*\"$(printf '%s' "$2" | sed 's/[.]/\\./g')\"" \
    | sed -n 's/.*"sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' | head -n 1
}

# manifest 里登记的所有 path（判 FAIL 时打印"实际有哪些条目"，不能只说一句"没有"）。
manifest_paths() {
  manifest_compact "$1" | sed -n 's/.*"path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p'
}

# ---------------- 参考件来源：本机 webui/dist 能不能代表这个发布件 ----------------
# 为什么需要这一层（2026-12-13 实测两次误报）：第 5 项拿【本机 webui/dist】与服务端 index 的 asset
# 比文件名 + sha256。工作树里有未提交的前端改动时，dist 会被重建成【新哈希】，于是"服务端是
# index-AAAA / 本机是 index-BBBB"必然不一致——可设备上的二进制其实是对的。反过来，"旧 bundle 被
# 打进二进制"这个真缺陷必须仍然抓得住，所以不是把判据删掉，而是：
#   - 参考件来源可信（干净 + 就是发布件那个 commit）→ 不一致仍判 FAIL（原语义不变）；
#   - 来源不可信（脏工作树 / HEAD != 发布件 commit / 没有 git）→ 降到 WARN 并给出生效办法；
#   - 用户用 --dist 显式指定 = 声明"这份 dist 是发布件的"，仍判 FAIL（不猜用户意图）；
#   - 真正的硬判据搬到设备侧第 5b 项（二进制内嵌 asset 名 == 服务端 asset 名，不依赖本机 dist）。
# 纯函数（不读环境），便于 --self-test 覆盖归类。
# dist_provenance <git_ok 0|1> <porcelain 文本> <HEAD commit> <发布件 commit> <--dist 显式 0|1> [dist 过期 0|1]
# 输出：explicit | stale | no_git | dirty | commit_mismatch | clean
# stale：本地 dist 比前端源码旧（0.2.68 门禁事故）——即使 git 干净且 HEAD 是发布件 commit，
# 旧参考件也不能当作权威判 FAIL；显式 --dist 仍优先（用户声明它权威）。
dist_provenance() {
  local git_ok="${1:-0}" porcelain="${2:-}" head_commit="${3:-}" release_commit="${4:-}" explicit="${5:-0}" stale="${6:-0}"
  if [[ "${explicit}" == "1" ]]; then printf 'explicit'; return 0; fi
  if [[ "${stale}" == "1" ]]; then printf 'stale'; return 0; fi
  if [[ "${git_ok}" != "1" ]]; then printf 'no_git'; return 0; fi
  # porcelain 的状态行以空格开头（" M path"），所以先去掉所有空白再判空。
  if [[ -n "$(printf '%s' "${porcelain}" | tr -d '[:space:]')" ]]; then printf 'dirty'; return 0; fi
  if [[ -n "${head_commit}" && -n "${release_commit}" && "${head_commit}" != "${release_commit}" ]]; then
    printf 'commit_mismatch'
    return 0
  fi
  printf 'clean'
}
# 归类的【人读理由】（打印到 note 行；也用于 WARN 文本：必须说清"为什么不可信"）。
# webui_dist_stale_reason <仓库根> <dist 目录>：dist/index.html 比任一前端输入旧时输出该输入（相对仓库根），否则输出空。
# 没有 webui/src 或没有 index.html 时不判过期（缺件由下游 SKIP/既有检查负责）。
webui_dist_stale_reason() {
  local root="${1:-}" dist="${2:-}" ref="${2:-}/index.html" newer=""
  [[ -n "${root}" && -n "${dist}" && -d "${root}/webui/src" && -f "${ref}" ]] || return 0
  newer="$(find "${root}/webui/src" "${root}/webui/public" "${root}/webui/index.html" "${root}/webui/package.json" \
       "${root}/webui/pnpm-lock.yaml" "${root}/webui/vite.config.ts" "${root}/webui/vite.config.js" \
       "${root}/webui/vite.config.mts" "${root}/webui/vite.config.mjs" \
       -type f -newer "${ref}" -print -quit 2>/dev/null || true)"
  [[ -n "${newer}" ]] && printf '%s' "${newer#"${root}/"}"
  return 0
}
dist_provenance_reason() {
  local verdict="${1:-}" head_commit="${2:-}" release_commit="${3:-}" stale_detail="${4:-}"
  case "${verdict}" in
    explicit) printf '用户用 --dist 显式指定了权威参考件（视为发布件对应的 dist）' ;;
    stale) printf '本机 webui/dist 比前端源码旧（%s 比 dist/index.html 新）：参考件已过期，需先 (cd webui && pnpm build) 再比对' "${stale_detail:-?}" ;;
    no_git) printf '本机没有可用的 git 元数据（脚本不在仓库工作树里），无法证明参考件来自当前提交' ;;
    dirty) printf '工作树里有未提交的前端改动（git status --porcelain -- webui/src webui/package.json webui/vite.config.*），参考件可能已被重建成新哈希' ;;
    commit_mismatch) printf '本机 HEAD（%s）不是发布件的 commit（%s），参考件不代表这个发布件' "${head_commit:-?}" "${release_commit:-?}" ;;
    clean) printf '工作树干净且 HEAD 就是发布件 commit（参考件来自当前提交）' ;;
    *) printf '未知来源（%s）' "${verdict:-空}" ;;
  esac
}

# 第 5 项的比较结论怎么记账：来源可信 → FAIL（原语义）；来源不可信 → WARN（不判红，但必须留痕）。
asset_cmp_outcome() {
  local verdict="${1:-}" message="${2:-}"
  case "${verdict}" in
    clean|explicit) bad "${message}" ;;
    *) warn "${message}（参考件来源不可信 → 降级 WARN，不判红；见本节「参考件来源」一行）" ;;
  esac
}

# ---------------- 第 5b 项：二进制内嵌 asset 名 ↔ 服务端 asset 名 ----------------
# daemon 用 build.rs 把 webui/dist 的每个文件 include_bytes! 进二进制，URL 路径是二进制里的字符串
# 常量（crates/daemon/src/webui_assets.rs 的 WEBUI_DIST_FILES 表），所以 strings <exe> 里一定有
# "/assets/index-<hash>.js"。这条判据【不依赖本机 dist】，是"旧 bundle 被打进二进制"的硬判据。
# 从设备回传文本里取内嵌 asset 名（去重排序；tool= 行与其它字符串自然被过滤掉）。
embedded_asset_names() {
  printf '%s\n' "${1:-}" | sed -n 's/.*\(index-[A-Za-z0-9_-]*\.js\).*/\1/p' | sort -u
}

# asset_embed_verdict <服务端 asset（/assets/index-x.js 或 index-x.js）> <内嵌名换行列表>
# 输出：match（内嵌列表里有同名 asset）/ missing（列表非空但不含它）/ empty（列表为空）/ no_served
asset_embed_verdict() {
  local served="${1:-}" names="${2:-}" wanted
  if [[ -z "${served}" ]]; then printf 'no_served'; return 0; fi
  wanted="${served##*/}"
  if [[ -z "$(printf '%s' "${names}" | tr -d '[:space:]')" ]]; then printf 'empty'; return 0; fi
  if printf '%s\n' "${names}" | grep -Fxq -- "${wanted}"; then printf 'match'; else printf 'missing'; fi
}

# ---------------- 设备侧进程采集（只读） ----------------
# 输出每行 "pid|启动epoch|exe|args"。为什么按 /proc/<pid>/exe 匹配而不是 ps 的 argv：
# `khaen-daemon --version` 这种"挂着不退出"的探测进程 argv 里同样有名字；只有 exe 能说明它跑的
# 是哪个 release 目录里的二进制（2026-12-13 实测：门禁把一个这样的残留进程当成主进程，于是判出
# 「跑的是 0.2.12」「启动早于安装」两项假红，而 systemd 的 MainPID 其实是健康的 0.2.15）。
PROC_SCAN_SCRIPT=$(cat <<'PROC_SCAN'
set -u
name="$1"
btime=$(awk '/^btime/{print $2; exit}' /proc/stat 2>/dev/null)
hz=$(getconf CLK_TCK 2>/dev/null || echo 100)
case "$hz" in ''|*[!0-9]*|0) hz=100 ;; esac
case "$btime" in ''|*[!0-9]*) btime=0 ;; esac
for p in /proc/[0-9]*; do
  pid=${p#/proc/}
  exe=$(readlink "$p/exe" 2>/dev/null) || continue
  case "$exe" in
    */"$name"|*/"$name (deleted)") ;;
    *) continue ;;
  esac
  ticks=$(sed 's/^.*) //' "$p/stat" 2>/dev/null | awk '{print $20}')
  case "$ticks" in ''|*[!0-9]*) ticks=0 ;; esac
  printf '%s|%s|%s|%s\n' "$pid" "$(( btime + ticks / hz ))" "$exe" "$(tr '\0' ' ' < "$p/cmdline" 2>/dev/null)"
done
PROC_SCAN
)

proc_scan() { remote_script "${PROC_SCAN_SCRIPT}" "$1"; }

# 纯函数：从扫描结果里挑出**不是**主进程（MainPID）的同名进程（游离进程，只判 WARN）。
strays_from_scan() {
  local scan="$1" main_pid="${2:-}" pid rest
  while IFS='|' read -r pid rest; do
    [[ -z "${pid}" ]] && continue
    [[ -n "${main_pid}" && "${pid}" == "${main_pid}" ]] && continue
    printf '%s|%s\n' "${pid}" "${rest}"
  done <<< "${scan}"
}

# systemctl is-enabled 的结论归类（T47）：只有 "enabled" 才真的会开机自启。
#
# 为什么要归类而不是字符串比较：is-enabled 的输出去掉换行/空格后还有一堆取值
# （disabled/enabled-runtime/static/masked/indirect/...），直接 grep "enabled" 会把
# enabled-runtime（只到本次关机）误判成通过——而真实断电重启后正是它不会启动。
unit_enable_verdict() {
  case "$(printf '%s' "${1:-}" | tr -d '[:space:]')" in
    enabled) printf 'ok' ;;
    enabled-runtime) printf 'runtime_only' ;;
    "") printf 'unknown' ;;
    *) printf 'not_enabled' ;;
  esac
}

# ---------------- D-040：发布件的 khaen 必须带全部 dev 工具入口 ----------------
# 为什么在部署门禁里查，而不只在发版构建时查：发布件只装三个可执行（D-040），设备上**没有别的
# 办法**拿到被漏掉的 dev 工具——旧 khaen-sound / khaen-analyze / khaen-sweep 等一律不再分发。
# 入口少一个 = 那个工具在设备上等于不存在，只能重新发版。所以「bin/ 恰好三个」与「这唯一的
# khaen 真的带齐了 dev 入口」必须成对检查。
# 判据来自**真实执行** current/bin/khaen 的输出与退出码：帮助文本/二进制字符串都能骗人。
DEV_TOOLS_EXPECTED="sound analyze cal-tools render measure motu rt-check"
# `khaen dev list` 的表格行 → 工具名（列首 "khaen dev <name>"；排序去重后输出）。
dev_tools_from_list() {
  printf '%s\n' "${1:-}" \
    | sed -n 's/^[[:space:]]*khaen dev[[:space:]][[:space:]]*\([a-z][a-z-]*\).*$/\1/p' \
    | sort -u
}
# 缺哪些 dev 入口（输入：dev list 输出；输出：按固定顺序的名字，空格分隔；全在则空串）。
missing_dev_tools() {
  local present missing="" tool
  present=" $(dev_tools_from_list "${1:-}" | tr '\n' ' ')"
  for tool in ${DEV_TOOLS_EXPECTED}; do
    case "${present} " in
      *" ${tool} "*) ;;
      *) missing="${missing}${missing:+ }${tool}" ;;
    esac
  done
  printf '%s' "${missing}"
}
# 缺哪些 `dev sound` 子命令（输入：`khaen dev sound -h` 的输出）。
# 两种形态都算数：兜底实现打印 "khaen dev sound gate …"，转发给旧工具时打印 "khaen-sound gate …"。
missing_dev_sound_subcommands() {
  local usage="${1:-}" sub missing=""
  for sub in gate inspect play measure; do
    if printf '%s\n' "${usage}" \
      | grep -Eq "(khaen dev sound|khaen-sound)[[:space:]]+${sub}([[:space:]]|$)"; then
      continue
    fi
    missing="${missing}${missing:+ }${sub}"
  done
  printf '%s' "${missing}"
}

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

  # --- A 回归样本：发布件 manifest 是**多行** JSON（release.yml 用 json.dumps(indent=2, sort_keys=True)
  # 写出），同一个条目的 path 与 sha256 不在同一行。旧实现按行 grep 再找 sha256，多行 JSON 下恒取空
  # → 三项 bin/ 检查全部假红（2026-12-13 实测）。样本字段与真实 0.2.15 发布件同形。
  local manifest='{
  "commit": "4972cc12db1c4231d69ffc23798c75e14865da17",
  "files": [
    {
      "bytes": 298,
      "path": "BUILD",
      "sha256": "2ff7d44bb147f21b6ebc5f95f4fe8c3484df480d46a3b2b89f424606c85847bf"
    },
    {
      "bytes": 856856,
      "path": "bin/khaen",
      "sha256": "5e60b02caebcfb957ce6982c2da74b1370d8d80adb89705a69df10e63a2d9fc4"
    },
    {
      "bytes": 11308816,
      "path": "bin/khaen-daemon",
      "sha256": "daf88a5bf835aed60117a7b8998e8eefeb23c20e32917c52b312f0342e0aa762"
    }
  ],
  "schema": "khaen-release/v1",
  "target": "x86_64-unknown-linux-gnu",
  "version": "0.2.15"
}'
  eq 'manifest bin/khaen sha256' \
    "$(manifest_sha "${manifest}" 'bin/khaen')" \
    '5e60b02caebcfb957ce6982c2da74b1370d8d80adb89705a69df10e63a2d9fc4'
  eq 'manifest bin/khaen-daemon 不与 bin/khaen 串' \
    "$(manifest_sha "${manifest}" 'bin/khaen-daemon')" \
    'daf88a5bf835aed60117a7b8998e8eefeb23c20e32917c52b312f0342e0aa762'
  eq 'manifest 缺条目 -> 空串' "$(manifest_sha "${manifest}" 'bin/khaen-rt-host')" ''
  eq 'manifest 条目列表' \
    "$(manifest_paths "${manifest}" | tr '\n' ' ' | sed 's/ *$//')" \
    'BUILD bin/khaen bin/khaen-daemon'

  # --- B 回归样本：systemd MainPID 之外的同类进程（例如 `--version` 残留进程）只能算 WARN，
  # 不能顶替主进程参与"跑的是哪版""启动早于安装"的判断。
  local scan='1696835|1797109816|/opt/khaen/releases/0.2.15/bin/khaen-daemon|/opt/khaen/current/bin/khaen-daemon
1614591|1796000000|/opt/khaen/releases/0.2.12/bin/khaen-daemon|/opt/khaen/current/bin/khaen-daemon --version'
  eq 'strays 排除 MainPID' \
    "$(strays_from_scan "${scan}" '1696835' | cut -d'|' -f1 | tr '\n' ' ' | sed 's/ *$//')" \
    '1614591'
  eq 'strays 没有 MainPID 时全列出' \
    "$(strays_from_scan "${scan}" '' | cut -d'|' -f1 | tr '\n' ' ' | sed 's/ *$//')" \
    '1696835 1614591'
  eq 'strays 全是主进程 -> 空串' \
    "$(strays_from_scan '1696835|1797109816|/opt/khaen/releases/0.2.15/bin/khaen-daemon|/opt/khaen/current/bin/khaen-daemon' '1696835')" ''

  # --- E（T47 回归样本）：rt-host 必须真的开机自启。is-enabled 的取值要归类，
  # 不能拿 grep "enabled" 判——enabled-runtime 只到本次关机，真实断电重启后没有引擎。
  eq 'is-enabled enabled'       "$(unit_enable_verdict 'enabled')"            'ok'
  eq 'is-enabled 带换行空格'    "$(unit_enable_verdict $' enabled\n')"     'ok'
  eq 'is-enabled enabled-runtime（只到关机，不算通过）' \
    "$(unit_enable_verdict 'enabled-runtime')" 'runtime_only'
  eq 'is-enabled disabled'      "$(unit_enable_verdict 'disabled')"          'not_enabled'
  eq 'is-enabled static'        "$(unit_enable_verdict 'static')"            'not_enabled'
  eq 'is-enabled masked'        "$(unit_enable_verdict 'masked')"            'not_enabled'
  eq 'is-enabled 读不到（空串）' "$(unit_enable_verdict '')"                  'unknown'
  eq 'is-enabled 未知取值按不通过' "$(unit_enable_verdict 'weird-value')"     'not_enabled'

  # --- D：ssh 重试计划（3 次尝试、间隔 2/5/10 秒）。设备实测的一次 Connection closed 靠这个恢复。
  eq 'ssh 总尝试次数'        "${SSH_ATTEMPTS}" '3'
  eq 'ssh 重试间隔'          "${SSH_RETRY_DELAYS[*]}" '2 5 10'

  # --- F（D-040 回归样本）：发布件只装三个可执行，dev 工具的唯一入口是 `khaen dev`；
  # 入口缺一个就必须判红（设备上没有别的办法拿到那个工具）。样本是 `khaen dev list` 的真实
  # 输出形状（列宽与中文说明同 crates/cli/src/dev.rs 的 list()）。
  local dev_list
  dev_list="$(printf '%s\n' \
    'khaen dev —— 开发期工具（开发期工具，不用于用户环境；不随发布件分发）' \
    '' \
    '  khaen dev sound       原工具 khaen-sound          已接入口：子命令/参数与 khaen-sound 逐字一致' \
    '  khaen dev analyze     原工具 khaen-analyze        未迁移' \
    '  khaen dev cal-tools   原工具 khaen-cal-tools      未迁移' \
    '  khaen dev render      原工具 khaen-render         未迁移' \
    '  khaen dev measure     原工具 khaen-measure        未迁移' \
    '  khaen dev motu        原工具 khaen-motu           未迁移' \
    '  khaen dev rt-check    原工具 rt-check             未迁移')"
  eq 'dev_tools 解析（排序去重）' \
    "$(dev_tools_from_list "${dev_list}" | tr '\n' ' ' | sed 's/ *$//')" \
    'analyze cal-tools measure motu render rt-check sound'
  eq 'dev 入口齐全 -> 无缺失' "$(missing_dev_tools "${dev_list}")" ''
  eq 'dev 缺 motu -> 只点名 motu' \
    "$(missing_dev_tools "$(printf '%s\n' "${dev_list}" | grep -v 'khaen dev motu')")" 'motu'
  eq 'dev 输出为空 -> 全部缺失（按固定顺序）' \
    "$(missing_dev_tools '')" 'sound analyze cal-tools render measure motu rt-check'

  local sound_usage
  sound_usage="$(printf '%s\n' \
    'khaen dev sound —— 出声/测量入口（子命令与参数与 khaen-sound 逐字一致）' \
    '' \
    '  khaen dev sound gate                    现在能不能出声（0=允许 / 3=拒绝）' \
    '  khaen dev sound inspect <WAV>            看文件响多久、最长连续几秒（不播放）' \
    '  khaen dev sound play <WAV> [--device DEV] [--dry-run]' \
    '  khaen dev sound measure --wav <WAV> --out <DIR> --tag <NAME> [--lead] [--tail] [--gain-db] [--dry-run]')"
  eq 'dev sound 子命令齐全' "$(missing_dev_sound_subcommands "${sound_usage}")" ''
  eq 'dev sound 缺 play -> 只点名 play' \
    "$(missing_dev_sound_subcommands "$(printf '%s\n' "${sound_usage}" | grep -v 'dev sound play')")" 'play'
  # 转发路径：同目录/PATH 有 khaen-sound 时打印的是旧工具的用法（khaen-sound <sub>），也必须算齐全。
  local khaen_sound_usage
  khaen_sound_usage="$(printf '%s\n' \
    'khaen-sound gate                             检查现在能不能出声（不出声，退出码 0/3）' \
    'khaen-sound inspect <WAV>                    看文件响多久、最长连续几秒（不播放）' \
    'khaen-sound play <WAV> [--device DEV] [--dry-run]' \
    'khaen-sound measure --wav <WAV> --out <DIR> --tag <NAME>')"
  eq '转发时 khaen-sound 用法也算齐全' "$(missing_dev_sound_subcommands "${khaen_sound_usage}")" ''

  # --- G（2026-12-13 误报回归样本）：第 5 项比的是「本机 webui/dist」，它只有在**来源可信**时才能
  # 判红：工作树有未提交的前端改动时 dist 会被重建成新哈希，于是比对必然不一致（实测两次假红，
  # 而设备上的二进制其实是对的）。来源归类是纯函数，这里把 5 种取值与优先级钉住。
  eq '来源 clean（干净 + HEAD == 发布件 commit）' \
    "$(dist_provenance 1 '' 'abc123' 'abc123' 0)" 'clean'
  eq '来源 stale（dist 比源码旧 -> 不判权威 FAIL）' \
    "$(dist_provenance 1 '' 'abc123' 'abc123' 0 1)" 'stale'
  eq '来源 stale 仍被显式 --dist 压过' \
    "$(dist_provenance 1 '' 'abc123' 'abc123' 1 1)" 'explicit'
  eq '来源 explicit（--dist 显式指定 = 权威参考件）' \
    "$(dist_provenance 0 '' '' '' 1)" 'explicit'
  eq '来源 no_git（工作站不在仓库工作树里）' \
    "$(dist_provenance 0 '' '' '' 0)" 'no_git'
  eq '来源 dirty（webui 有未提交改动）' \
    "$(dist_provenance 1 ' M webui/src/views/CalibrationViewV2.vue' 'abc123' 'abc123' 0)" 'dirty'
  eq '来源 dirty（未跟踪的新文件也算脏）' \
    "$(dist_provenance 1 '?? webui/src/components/calibration/New.vue' 'abc123' 'abc123' 0)" 'dirty'
  eq '来源 commit_mismatch（HEAD 不是发布件 commit）' \
    "$(dist_provenance 1 '' 'fff000' 'abc123' 0)" 'commit_mismatch'
  eq '来源 clean（发布件没登记 commit -> 不因 commit 降级）' \
    "$(dist_provenance 1 '' 'abc123' '' 0)" 'clean'
  eq '来源优先级：dirty 压过 commit_mismatch' \
    "$(dist_provenance 1 ' M webui/src/x.ts' 'fff' 'aaa' 0)" 'dirty'
  eq '来源优先级：explicit 压过 dirty' \
    "$(dist_provenance 1 ' M webui/src/x.ts' 'fff' 'aaa' 1)" 'explicit'
  # 理由文本必须点出「为什么不可信」：用户看到一条 WARN 得知道怎么处理。
  case "$(dist_provenance_reason dirty 'head' 'rel')" in
    *未提交*) st_ok 'dirty 的理由文本说明了未提交改动' ;;
    *) st_bad 'dirty 的理由文本没说清原因' ;;
  esac
  case "$(dist_provenance_reason commit_mismatch 'fff000' 'abc123')" in
    *fff000*abc123*) st_ok 'commit_mismatch 的理由文本带两个 commit' ;;
    *) st_bad 'commit_mismatch 的理由文本缺 commit' ;;
  esac
  case "$(dist_provenance_reason stale 'abc123' 'abc123' 'webui/src/views/CalibrationViewV2.vue')" in
    *"比前端源码旧"*CalibrationViewV2.vue*"pnpm build"*) st_ok 'stale 的理由文本带旧文件与重建办法' ;;
    *) st_bad 'stale 的理由文本没说清过期与重建办法' ;;
  esac
  # 过期检测：用临时目录（不动仓库）验证 mtime 判定；没有 webui/src 的夹具不判旧。
  local stale_root="" stale_dist=""
  stale_root="$(mktemp -d)"
  stale_dist="${stale_root}/webui/dist"
  mkdir -p "${stale_root}/webui/src/views" "${stale_dist}/assets"
  : > "${stale_root}/webui/src/views/A.vue"
  : > "${stale_dist}/index.html"
  touch -t 202601010000 "${stale_root}/webui/src/views/A.vue"
  touch -t 202601010001 "${stale_dist}/index.html"
  eq 'dist 比源码新 -> 不判过期' "$(webui_dist_stale_reason "${stale_root}" "${stale_dist}")" ''
  touch -t 202601020000 "${stale_root}/webui/src/views/A.vue"
  eq '源码比 dist 新 -> 判过期并指出该文件' "$(webui_dist_stale_reason "${stale_root}" "${stale_dist}")" 'webui/src/views/A.vue'
  eq '没有 webui/src 的夹具 -> 不判过期' "$(webui_dist_stale_reason "${stale_root}/no-such-repo" "${stale_dist}")" ''
  rm -rf "${stale_root}"

  # --- H（第 5b 项）：二进制内嵌 asset 名 ↔ 服务端提供的 asset 名（不依赖本机 dist 的硬判据）。
  # 样本是 strings 输出的真实形状：同一个 asset 名会在 URL 字符串与 include 路径里重复出现，
  # 还混着别的 chunk 名与契约字符串（不能被当成 index-*.js）。
  local embed_raw embed_names
  embed_raw="$(printf '%s\n' \
    'tool=strings' \
    'index-9f2c1a4b.js' \
    'index-9f2c1a4b.js' \
    '/assets/index-9f2c1a4b.js' \
    'other-chunk-77aa11.js' \
    'khaen-calibration-compare/v1')"
  embed_names="$(embedded_asset_names "${embed_raw}")"
  eq '内嵌 asset 名解析（去重，只认 index-*.js）' \
    "$(printf '%s' "${embed_names}" | tr '\n' ' ' | sed 's/ *$//')" 'index-9f2c1a4b.js'
  eq '内嵌 asset 含服务端 asset -> match' \
    "$(asset_embed_verdict '/assets/index-9f2c1a4b.js' "${embed_names}")" 'match'
  eq '内嵌 asset 不含服务端 asset -> missing' \
    "$(asset_embed_verdict '/assets/index-deadbeef.js' "${embed_names}")" 'missing'
  eq '二进制里读不到 asset 名 -> empty' \
    "$(asset_embed_verdict '/assets/index-deadbeef.js' '')" 'empty'
  eq '没有服务端 asset -> no_served' \
    "$(asset_embed_verdict '' "${embed_names}")" 'no_served'
  eq 'grep -a 回退（没有 strings）也认' \
    "$(asset_embed_verdict '/assets/index-1234abcd.js' "$(embedded_asset_names "$(printf '%s\n' 'tool=grep-a' 'index-1234abcd.js')")")" 'match'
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
# 发布件 manifest 里的 commit（没有该字段/没给 --release 时为空）。第 5 项用它判断本机 HEAD 是否
# 就是发布件那个 commit —— 不一致时本机 webui/dist 不能代表这个发布件（降级 WARN，见第 5 项）。
MANIFEST_COMMIT=""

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
  MANIFEST_TEXT="$(cat "${MANIFEST}")"
  MANIFEST_VERSION="$(json_str "${MANIFEST_TEXT}" version)"
  MANIFEST_COMMIT="$(json_str "${MANIFEST_TEXT}" commit)"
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
printf '  ssh 传输: %s\n' "${SSH_MUX_LABEL}"
printf '  ssh 重试: 每条命令最多 %s 次尝试，间隔 %ss\n' "${SSH_ATTEMPTS}" "${SSH_RETRY_DELAYS[*]}"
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
  ok "ssh 可达：${SSH_TARGET}（BatchMode：不接受交互式密码/主机密钥确认；本次已重试 $(ssh_retry_count) 次）"
else
  bad "ssh 不可达：${SSH_TARGET}（BatchMode=yes，已重试 $((SSH_ATTEMPTS - 1)) 次仍失败；连通性/密钥/known_hosts 任一不满足都会这样）——以下设备侧检查因此全红"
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
  install_txt="$(remote "date -d @${INSTALL_EPOCH} '+%F %T %Z'" 2>/dev/null || echo "epoch ${INSTALL_EPOCH}")"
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
section '1b/7 khaen dev 命名空间：发布件的统一入口必须带全部 dev 工具（D-040）'
# ============================================================
# 为什么单独一节：发布件只装三个可执行，旧工具一律不再分发，它们的能力只剩 `khaen dev …`
# 这一个入口（见 docs/CLI.md §3）。入口少一个，那个工具在设备上就等于不存在。
# 判据是**执行** current/bin/khaen（不是 grep 帮助文本/二进制）。
if [[ "${SSH_OK}" -ne 1 ]]; then
  bad "ssh 不可达，无法验证 ${DEVICE_ROOT}/current/bin/khaen 的 dev 入口"
else
  DEV_LIST_RC=0
  DEV_LIST_OUT="$(remote "${DEVICE_ROOT}/current/bin/khaen dev list 2>&1" 2>/dev/null)" || DEV_LIST_RC=$?
  if [[ "${DEV_LIST_RC}" -ne 0 ]]; then
    bad "current/bin/khaen dev list 执行失败（rc=${DEV_LIST_RC}）：$(printf '%s' "${DEV_LIST_OUT}" | head -n 3 | tr '\n' ' ')"
  else
    MISSING_DEV="$(missing_dev_tools "${DEV_LIST_OUT}")"
    if [[ -z "${MISSING_DEV}" ]]; then
      ok "khaen dev list 带全部 dev 入口：$(dev_tools_from_list "${DEV_LIST_OUT}" | tr '\n' ' ' | sed 's/ *$//')"
    else
      bad "khaen dev list 缺 dev 入口：${MISSING_DEV}（发布件只装三个可执行，缺的入口没有别的替代；D-040）"
    fi
    SOUND_USAGE_RC=0
    SOUND_USAGE="$(remote "${DEVICE_ROOT}/current/bin/khaen dev sound -h 2>&1" 2>/dev/null)" || SOUND_USAGE_RC=$?
    if [[ "${SOUND_USAGE_RC}" -ne 0 ]]; then
      bad "current/bin/khaen dev sound -h 执行失败（rc=${SOUND_USAGE_RC}）"
    else
      MISSING_SOUND="$(missing_dev_sound_subcommands "${SOUND_USAGE}")"
      if [[ -z "${MISSING_SOUND}" ]]; then
        ok "khaen dev sound 用法里列出了 gate / inspect / play / measure（子命令名没被改名）"
      else
        bad "khaen dev sound 缺子命令：${MISSING_SOUND}（AGENTS.md 的出声四步按这些名字写死，改名即失效）"
      fi
    fi
  fi
fi

# ============================================================
section '2/7 落地文件：已安装二进制 sha256 == 发布件 manifest'
# ============================================================
# 判据：manifest.files[] 里 path == "bin/<可执行>" 的 sha256 == 设备 current/bin/<可执行> 的 sha256。
# manifest 是多行 JSON（CI 用 json.dumps(indent=2, sort_keys=True) 写），path 与 sha256 不同行，
# 所以按**条目**聚合后再取（manifest_sha）。旧实现按行 grep，多行 JSON 下 sha256 恒为空，三项全假红。
if [[ -z "${MANIFEST}" ]]; then
  skip "未提供 --release，无法比对已安装二进制的 sha256（正式门禁必须补上这一段）"
else
  MANIFEST_JSON="$(cat "${MANIFEST}")"
  MANIFEST_BINS="$(manifest_paths "${MANIFEST_JSON}" | grep '^bin/' | tr '\n' ' ' | sed 's/ *$//')"
  note "manifest 登记的 bin 条目: ${MANIFEST_BINS:-<无>}"
  for bin in khaen khaen-daemon khaen-rt-host; do
    want="$(manifest_sha "${MANIFEST_JSON}" "bin/${bin}")"
    if [[ -z "${want}" ]]; then
      bad "发布件 manifest 里没有 bin/${bin} 的 sha256（发布件不完整；manifest 实际 bin 条目：${MANIFEST_BINS:-<无>}）"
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
section '3/7 运行中进程：systemd MainPID 的 exe + 启动晚于安装（只查文件不算通过）'
# ============================================================
# 判据来源固定为 systemd 的 MainPID（2026-12-13 实测教训）：旧实现直接 pgrep -x，命中的是一个
# 手工探测留下的 `khaen-daemon --version` 残留进程，于是把健康的状态判成「跑的是 0.2.12」
# 「启动早于安装」两项红。谁在提供服务只有 systemd 说了算；额外扫到的同名进程降级 WARN 并打印
# （这类"游离进程"值得提醒：`--version` 不退出本身就是产品缺陷，也会占端口/设备）。
# 只有在 unit 不存在（非 systemd 部署 / LoadState 读不到）时才回退到扫 /proc，并如实说明可信度更低。
BTIME="$(remote "awk '/^btime/{print \$2; exit}' /proc/stat" 2>/dev/null)"
HZ="$(remote "getconf CLK_TCK" 2>/dev/null)"
if [[ ! "${HZ}" =~ ^[1-9][0-9]*$ ]]; then
  note "读不到 CLK_TCK（HZ=${HZ:-空}），按 100 换算进程启动时刻"
  HZ=100
fi

# 单个进程的启动时刻 = btime + starttime/CLK_TCK（/proc/<pid>/stat 第 22 字段）。
proc_start_epoch() {
  local pid="$1" proc_stat starttime
  proc_stat="$(remote "cat /proc/${pid}/stat 2>/dev/null" 2>/dev/null)"
  [[ -n "${proc_stat}" ]] || return 1
  starttime="$(printf '%s' "${proc_stat#*) }" | awk '{print $20}')"
  [[ "${starttime}" =~ ^[0-9]+$ ]] || return 1
  # shellcheck disable=SC2004  # BTIME/HZ 是全局量，这里就是纯整数运算
  printf '%s' "$(( BTIME + starttime / HZ ))"
}

# 第 5b 项要用「运行中的 khaen-daemon」这条链（进程 -> exe -> 二进制里内嵌的 asset 表），所以这里
# 把它的 pid 与 exe 记到全局：5b 不重复读 /proc，也不需要本机 dist 参与。
DAEMON_PID=""
DAEMON_EXE=""

for name in khaen-daemon khaen-rt-host; do
  unit="${name}.service"
  scan="$(proc_scan "${name}" 2>/dev/null || true)"
  load_state="$(remote "systemctl show -p LoadState --value ${unit} 2>/dev/null" 2>/dev/null | tr -d '[:space:]')"
  pid=""
  via=""
  if [[ "${load_state}" == "loaded" ]]; then
    main_pid="$(remote "systemctl show -p MainPID --value ${unit} 2>/dev/null" 2>/dev/null | tr -d '[:space:]')"
    via="systemd ${unit} MainPID"
    if [[ "${main_pid}" =~ ^[1-9][0-9]*$ ]]; then
      pid="${main_pid}"
    else
      bad "${name}: ${unit} 已加载但 MainPID=${main_pid:-空}（服务没在跑；装了不等于在跑，看 systemctl status ${unit}）"
    fi
  else
    note "${name}: 没有可用的 systemd unit（LoadState=${load_state:-读不到}），回退到扫 /proc"
    via="扫描 /proc（回退：无 systemd unit，可信度低于 MainPID）"
    pid="$(printf '%s\n' "${scan}" | awk -F'|' -v want="${EXPECTED_DIR}/bin/${name}" '$3 == want {print $1; exit}')"
    if [[ -z "${pid}" ]]; then
      pid="$(printf '%s\n' "${scan}" | awk -F'|' '$1 != "" {print $1; exit}')"
    fi
    if [[ -z "${pid}" ]]; then
      bad "${name}: 没有运行中的进程（装了不等于在跑）"
    fi
  fi

  if [[ -n "${pid}" ]]; then
    exe="$(remote "readlink /proc/${pid}/exe 2>/dev/null" 2>/dev/null)"
    exe="${exe% (deleted)}"
    if [[ "${name}" == "khaen-daemon" ]]; then
      DAEMON_PID="${pid}"
      DAEMON_EXE="${exe}"
    fi
    if [[ "${exe}" == "${EXPECTED_DIR}/bin/${name}" ]]; then
      ok "${name} pid=${pid} exe=${exe}（${via}）"
    else
      bad "${name} pid=${pid} exe=${exe}（期望 ${EXPECTED_DIR}/bin/${name}）—— 跑的不是这个版本（${via}）"
    fi

    if [[ ! "${BTIME}" =~ ^[0-9]+$ ]]; then
      bad "${name}: 读不到 /proc/stat 的 btime，无法换算启动时刻"
    elif start_epoch="$(proc_start_epoch "${pid}")"; then
      start_txt="$(remote "date -d @${start_epoch} '+%F %T %Z'" 2>/dev/null || echo "epoch ${start_epoch}")"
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
  fi

  # 游离进程：exe 指向同名二进制、但不是 systemd 的 MainPID。降级 WARN（不判红），逐条打印。
  stray_list="$(strays_from_scan "${scan}" "${pid}")"
  while IFS='|' read -r s_pid s_epoch s_exe s_args; do
    [[ -z "${s_pid}" ]] && continue
    s_txt="${s_epoch}"
    if [[ "${s_epoch}" =~ ^[0-9]+$ && "${s_epoch}" -gt 0 ]]; then
      s_txt="$(remote "date -d @${s_epoch} '+%F %T %Z'" 2>/dev/null || echo "epoch ${s_epoch}")"
    fi
    warn "${name}: 游离进程 pid=${s_pid} exe=${s_exe} 起始=${s_txt} args=${s_args:-<空>}（不是 systemd 主进程，别让它被当成服务；确认后清理）"
  done <<< "${stray_list}"
done

# ---------------------------------------------------------------------------
# rt-host 开机自启（T47）：装了但没 enable 的现场，真实断电/重启后数据面根本不会起来
# —— 控制面在跑、网页能开、用户听到的却是静音（2026-12-13 用户实测，只能靠 restart 救回来）。
# 判据：systemctl is-enabled 必须是 enabled（enabled-runtime 只到本次关机，不算）。
# ---------------------------------------------------------------------------
section '3b/7 rt-host 开机自启：systemctl is-enabled == enabled'
rt_load_state="$(remote "systemctl show -p LoadState --value khaen-rt-host.service 2>/dev/null" 2>/dev/null | tr -d '[:space:]')"
if [[ "${rt_load_state}" != "loaded" ]]; then
  bad "khaen-rt-host.service 没有加载（LoadState=${rt_load_state:-读不到}）：unit 没装，断电重启后没有引擎、没有声音 —— 先跑 deploy/install.sh"
else
  rt_enabled="$(remote "systemctl is-enabled khaen-rt-host.service 2>/dev/null" 2>/dev/null)"
  case "$(unit_enable_verdict "${rt_enabled}")" in
    ok)
      ok "rt-host 开机自启：systemctl is-enabled khaen-rt-host = enabled（断电重启后引擎会自己起来）"
      ;;
    runtime_only)
      bad "rt-host 只 enable 到本次关机（is-enabled=enabled-runtime）：真实断电/重启后数据面不会启动，用户听到的是静音 —— 重跑 deploy/install.sh（它现在会 systemctl enable）"
      ;;
    unknown)
      bad "读不到 rt-host 的 enabled 状态（ssh/systemd 异常）：无法证明重启后引擎会起来"
      ;;
    *)
      bad "rt-host 没有开机自启（is-enabled=${rt_enabled:-空}）：装好但没 enable，真实断电/重启后数据面不会启动、没有声音 —— 重跑 deploy/install.sh（它现在会 systemctl enable）"
      ;;
  esac
fi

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
section '5/7 服务端 index asset ↔ 参考 webui/dist（参考件来源不可信时降级 WARN）'
# ============================================================
# 判据分两半（2026-12-13 实测两次误报后拆开）：
#   本项：拿**本机参考件**（--dist，或仓库 webui/dist）与服务端 index 引用的 asset 比文件名 + 内容
#         sha256。它能抓住"二进制里打进的是旧 bundle"，但前提是参考件确实属于这个发布件；工作树
#         有未提交的前端改动时 dist 会被重建成新哈希 → 本项必然假红（设备上的二进制其实是对的）。
#   5b 项：在设备上直接看运行中二进制内嵌的 asset 名 == 服务端提供的 asset 名（不依赖本机 dist）。
# 本项语义：参考件来源可信（干净 + HEAD 就是发布件 commit，或用户 --dist 显式指定）→ 不一致判 FAIL；
# 来源不可信 → 降级 WARN，并打印怎么得到干净比对。下游判据不会因此变松：5b 才是硬判据。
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

    # ---- 参考件来源：只有「干净且就是发布件 commit」（或用户显式 --dist）才允许判 FAIL ----
    GIT_OK=0
    HEAD_COMMIT=""
    WEBUI_PORCELAIN=""
    if command -v git >/dev/null 2>&1 &&
      [[ "$(git -C "${REPO_ROOT}" rev-parse --is-inside-work-tree 2>/dev/null)" == "true" ]]; then
      GIT_OK=1
      HEAD_COMMIT="$(git -C "${REPO_ROOT}" rev-parse HEAD 2>/dev/null)"
      # 只看会影响 dist 内容的输入；故意不看 webui/dist（它被 .gitignore 忽略，本来就是构建产物）。
      WEBUI_PORCELAIN="$(git -C "${REPO_ROOT}" status --porcelain -- \
        webui/src webui/package.json webui/vite.config.ts webui/vite.config.js \
        webui/vite.config.mts webui/vite.config.mjs 2>/dev/null)"
    fi
    # 本地 dist 过期（源码比 dist/index.html 新）也不能当权威参考件；release.sh 会在发版前自动重建，
    # 这里再把关一次：直接跑门禁时旧参考件降级 WARN，避免把正确的 CI 发布件误判 RED。
    DIST_STALE_REASON="$(webui_dist_stale_reason "${REPO_ROOT}" "${DIST_DIR}")"
    DIST_STALE=0
    [[ -n "${DIST_STALE_REASON}" ]] && DIST_STALE=1
    DIST_PROVENANCE="$(dist_provenance "${GIT_OK}" "${WEBUI_PORCELAIN}" "${HEAD_COMMIT}" "${MANIFEST_COMMIT}" "${DIST_EXPLICIT}" "${DIST_STALE}")"
    note "参考件来源: ${DIST_PROVENANCE} —— $(dist_provenance_reason "${DIST_PROVENANCE}" "${HEAD_COMMIT}" "${MANIFEST_COMMIT}" "${DIST_STALE_REASON}")"

    if [[ -z "${DIST_DIR}" || ! -d "${DIST_DIR}/assets" ]]; then
      skip "没有 dist 参考件，无法比对 ${SERVED_ASSET} 的文件名与 sha256（用 --dist 或 --release 指定）"
    else
      # 只在「真的要拿参考件比对」时才提醒降级（连参考件都没有就只是 SKIP，不必再造一条 WARN）。
      if [[ "${DIST_PROVENANCE}" != "clean" && "${DIST_PROVENANCE}" != "explicit" ]]; then
        warn "第 5 项已降级：本机 webui/dist 不能代表这个发布件（$(dist_provenance_reason "${DIST_PROVENANCE}" "${HEAD_COMMIT}" "${MANIFEST_COMMIT}" "${DIST_STALE_REASON}")）。要得到干净的比对：① 重新 (cd webui && pnpm build)（源码/参考件过期时）或把前端改动提交后重跑；② 用 --dist <发布件对应的 dist 目录> 显式指定权威参考件。旧 bundle 的硬判据见第 5b 项（设备侧内嵌 asset 名），本项降级不放宽它。"
      fi
      local_ref="$(ls -1 "${DIST_DIR}/assets"/index-*.js 2>/dev/null | head -n 1)"
      if [[ -z "${local_ref}" ]]; then
        asset_cmp_outcome "${DIST_PROVENANCE}" "dist 参考件里没有 index-*.js：${DIST_DIR}/assets"
      else
        ref_name="/assets/$(basename "${local_ref}")"
        if [[ "${SERVED_ASSET}" == "${ref_name}" ]]; then
          ok "index asset 文件名一致：${ref_name}"
        else
          asset_cmp_outcome "${DIST_PROVENANCE}" "index asset 文件名不一致：服务端 ${SERVED_ASSET} / 参考件 ${ref_name}"
        fi
        ref_sha="$(sha256sum "${local_ref}" | cut -d' ' -f1)"
        served_sha="$(curl -sS --max-time "${TIMEOUT}" "${BASE_URL}${SERVED_ASSET}" 2>/dev/null | sha256sum | cut -d' ' -f1)"
        if [[ "${served_sha}" == "${ref_sha}" ]]; then
          ok "index asset sha256 一致：${served_sha:0:16}…"
        else
          asset_cmp_outcome "${DIST_PROVENANCE}" "index asset sha256 不一致：服务端 ${served_sha} / 参考件 ${ref_sha}"
        fi
      fi
    fi
  fi
fi

# ============================================================
section '5b/7 二进制内嵌 asset ↔ 服务端提供的 asset（设备侧硬判据，不依赖本机 dist）'
# ============================================================
# 为什么单独一条：第 5 项比的是**本机参考件**，工作树不干净 / 验的不是这个 commit 时必然误报
# （2026-12-13 实测两次）。但「旧 bundle 被打进二进制」这个真缺陷必须有一条不依赖工作树的判据：
# daemon 的 build.rs 把 webui/dist 里每个文件 include_bytes! 进二进制，URL 路径作为字符串常量存在
# （crates/daemon/src/webui_assets.rs 的 WEBUI_DIST_FILES），所以 strings <exe> 里一定有
# "/assets/index-<hash>.js"。判据链：运行中进程（第 3 项的 pid/exe）-> exe 里的内嵌表 -> 服务端 asset。
# 第 3 项已证明「exe 是本版本目录里的二进制 + 启动晚于安装」，两者合起来把「跑的是发布件」钉死。
ASSET_STRINGS_SCRIPT=$(cat <<'ASSET_STRINGS'
set -u
exe="$1"
if command -v strings >/dev/null 2>&1; then
  printf 'tool=strings\n'
  strings "$exe" 2>/dev/null | grep -oE 'index-[A-Za-z0-9_-]+\.js' | sort -u
elif command -v grep >/dev/null 2>&1; then
  printf 'tool=grep-a\n'
  grep -a -o -E 'index-[A-Za-z0-9_-]+\.js' "$exe" 2>/dev/null | sort -u
else
  printf 'tool=none\n'
fi
ASSET_STRINGS
)

if [[ -z "${SERVED_ASSET}" ]]; then
  skip "第 5 项没拿到服务端 index 引用的 asset（/ 不可达，或 HTML 里没有 /assets/index-*.js），无法比对二进制内嵌 asset"
else
  EMBED_TARGET=""
  EMBED_VIA=""
  if [[ -n "${DAEMON_EXE}" ]]; then
    EMBED_TARGET="${DAEMON_EXE}"
    EMBED_VIA="运行中 khaen-daemon（pid ${DAEMON_PID}）的 exe"
  else
    EMBED_TARGET="${EXPECTED_DIR}/bin/khaen-daemon"
    if [[ -n "${DAEMON_PID}" ]]; then
      EMBED_VIA="已安装二进制（第 3 项拿到了 pid ${DAEMON_PID} 但读不到 exe，弱一档）"
    else
      EMBED_VIA="已安装二进制（第 3 项没拿到运行中的 khaen-daemon，不能证明进程正跑它，弱一档）"
    fi
  fi
  note "内嵌 asset 的检查对象: ${EMBED_TARGET}（${EMBED_VIA}）"
  EMBED_EXISTS="$(remote "test -f ${EMBED_TARGET} && echo yes || echo no" 2>/dev/null)"
  if [[ "${EMBED_EXISTS}" != "yes" ]]; then
    bad "找不到要检查的二进制：${EMBED_TARGET}（${EMBED_VIA}）"
  else
    EMBED_RAW="$(remote_script "${ASSET_STRINGS_SCRIPT}" "${EMBED_TARGET}" 2>/dev/null)"
    EMBED_TOOL="$(printf '%s\n' "${EMBED_RAW}" | sed -n 's/^tool=//p' | head -n 1)"
    EMBED_NAMES="$(embedded_asset_names "${EMBED_RAW}")"
    EMBED_COUNT="$(printf '%s\n' "${EMBED_NAMES}" | sed '/^$/d' | wc -l | tr -d ' ')"
    EMBED_LIST="$(printf '%s' "${EMBED_NAMES}" | tr '\n' ' ' | sed 's/ *$//')"
    case "$(asset_embed_verdict "${SERVED_ASSET}" "${EMBED_NAMES}")" in
      match)
        ok "二进制内嵌的 asset 名 == 服务端提供的 asset：$(basename "${SERVED_ASSET}")（读法 ${EMBED_TOOL}，共 ${EMBED_COUNT} 个内嵌 asset 名）"
        ;;
      missing)
        bad "二进制内嵌的 asset 名里没有服务端提供的 $(basename "${SERVED_ASSET}")：内嵌的是 [${EMBED_LIST:-<空>}]（${EMBED_VIA}；读法 ${EMBED_TOOL}）—— 二进制里打进的不是这个 index 引用的 bundle"
        ;;
      empty)
        if [[ "${EMBED_TOOL}" == "none" ]]; then
          skip "设备上没有 strings/grep，读不出二进制里的 asset 名（${EMBED_TARGET}）：这条硬判据本轮未覆盖（装 binutils 后重跑）"
        else
          bad "${EMBED_VIA} 的 exe 里一个 index-*.js 字样都读不到（读法 ${EMBED_TOOL}）：服务端却提供 ${SERVED_ASSET} —— 二进制里没有内嵌前端资源表？"
        fi
        ;;
      *)
        skip "服务端 asset 名为空，无法比对二进制内嵌 asset（见第 5 项）"
        ;;
    esac
  fi
fi

# ============================================================
section '6/7 控制面：socket status 的 runtime_state / mute / master_volume_db'
# ============================================================
# 读法回退顺序：socat → nc -U → python3（2026-12-13 实测设备上没有 socat，nc 是 netcat-traditional
# 不支持 -U，旧实现于是直接 SKIP；设备其实有 python3，一次 unix socket 连接就能读回 status）。
# 三种都不可用才 SKIP（并说清楚设备上有什么）；有工具却读不到 = 控制面真的没响应，判 FAIL。
CONTROL_READ_SCRIPT=$(cat <<'CONTROL_READ'
set -u
sock="$1"
py_b64="$2"
if command -v socat >/dev/null 2>&1; then
  out=$(printf '{"op":"status"}\n' | socat -t 2 - UNIX-CONNECT:"$sock" 2>/dev/null)
  case "$out" in *'"ok"'*) printf 'tool=socat\n%s\n' "$out"; exit 0 ;; esac
fi
if command -v nc >/dev/null 2>&1; then
  out=$(printf '{"op":"status"}\n' | nc -U -w 2 "$sock" 2>/dev/null)
  case "$out" in *'"ok"'*) printf 'tool=nc\n%s\n' "$out"; exit 0 ;; esac
fi
if command -v python3 >/dev/null 2>&1 && command -v base64 >/dev/null 2>&1; then
  out=$(printf '%s' "$py_b64" | base64 -d | python3 - "$sock" 2>/dev/null)
  case "$out" in *'"ok"'*) printf 'tool=python3\n%s\n' "$out"; exit 0 ;; esac
fi
have=""
for t in socat nc python3 base64; do
  command -v "$t" >/dev/null 2>&1 && have="$have $t"
done
if [ -z "$have" ]; then
  printf 'tool=none\nreason=no-tool\n'
else
  printf 'tool=none\nreason=read-failed\ntools=%s\n' "$have"
fi
CONTROL_READ
)

# 设备侧 python3 回退程序：用 base64 传过去。原因是多行 python 源码塞进一行 argv 里引号层数会
# 失控；base64 字符集只有 [A-Za-z0-9+/=]，放进单引号里绝对安全。只读：发一次 {"op":"status"}.
CONTROL_READ_PY=$(cat <<'CONTROL_READ_PY'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(3)
s.connect(sys.argv[1])
s.sendall(b'{"op":"status"}\n')
buf = b''
while b'\n' not in buf:
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
sys.stdout.write(buf.decode("utf-8", "replace").strip())
CONTROL_READ_PY
)
CONTROL_READ_PY_B64="$(printf '%s' "${CONTROL_READ_PY}" | base64 | tr -d '\n')"

SOCK_EXISTS="$(remote "test -S ${CONTROL_SOCKET} && echo yes || echo no" 2>/dev/null)"
if [[ "${SOCK_EXISTS}" != "yes" ]]; then
  bad "控制 socket 不存在：${CONTROL_SOCKET}（rt-host 未起，或 KHAEN_CONTROL=off）"
else
  STATUS_RAW="$(remote_script "${CONTROL_READ_SCRIPT}" "${CONTROL_SOCKET}" "${CONTROL_READ_PY_B64}" 2>/dev/null)"
  read_tool="$(printf '%s\n' "${STATUS_RAW}" | sed -n 's/^tool=//p' | head -n 1)"
  read_reason="$(printf '%s\n' "${STATUS_RAW}" | sed -n 's/^reason=//p' | head -n 1)"
  read_tools="$(printf '%s\n' "${STATUS_RAW}" | sed -n 's/^tools=//p' | head -n 1)"
  STATUS_JSON="$(printf '%s\n' "${STATUS_RAW}" | sed '/^tool=/d;/^reason=/d;/^tools=/d' | sed '/^[[:space:]]*$/d' | tail -n 1)"
  if [[ -z "${STATUS_JSON}" ]]; then
    if [[ "${read_reason}" == "no-tool" ]]; then
      skip "socket 在，但设备上没有 socat/nc -U/python3 任何一种能读 unix socket —— 控制面字段未核对（装 socat 后重跑）"
    else
      bad "控制 socket 在，但三种读法都读不到 status（设备有：${read_tools:-未知}）—— 控制面没响应（看 journalctl -u khaen-rt-host）"
    fi
  else
    note "status 读法: ${read_tool}"
    runtime_state="$(json_str "${STATUS_JSON}" runtime_state)"
    mute="$(json_bool "${STATUS_JSON}" mute)"
    master_db="$(json_num "${STATUS_JSON}" master_volume_db)"
    note "status 实测: runtime_state=${runtime_state:-<缺失>} mute=${mute:-<缺失>} master_volume_db=${master_db:-<缺失>}"
    if [[ -z "${runtime_state}" ]]; then
      bad "status 缺 runtime_state 字段（旧 rt-host？）"
    elif [[ "${runtime_state}" == "running" ]]; then
      ok "runtime_state=running"
    elif [[ "${runtime_state}" == "muted" && "${mute}" == "true" ]]; then
      # RuntimeState::Muted 的语义是「用户静音，不是故障」（crates/host/src/safety.rs:46），
      # 引擎此时照常跑块、只输出静音。用户把设备静音着装机是合法状态，硬期望 running 会假红
      # （2026-12-14 实测：0.2.41 装好后用户静音，其它 20 项全 PASS，只有这一条红）。
      ok "runtime_state=muted 且 mute=true（用户静音，不是故障）"
    else
      bad "runtime_state=${runtime_state}（期望 running，或 muted 且 mute=true；faulted 一律红）"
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
printf 'PASS %d / FAIL %d / SKIP %d / WARN %d\n' \
  "${PASS_COUNT}" "${FAIL_COUNT}" "${SKIP_COUNT}" "${WARN_COUNT}"
printf 'ssh 重试累计 %d 次；ssh 传输 %s\n' "$(ssh_retry_count)" "${SSH_MUX_LABEL}"
if [[ "$(ssh_retry_count)" -gt 0 ]]; then
  printf '\nssh 重试明细（瞬时断连不判红，但必须留痕）：\n'
  sed 's/^/  - /' "${SSH_RETRY_LOG}"
fi
if [[ ${#SKIPS[@]} -gt 0 ]]; then
  printf '\nSKIP（不是通过；必须逐条写进交接报告说明原因）：\n'
  for item in "${SKIPS[@]}"; do printf '  - %s\n' "${item}"; done
fi
if [[ ${#WARNINGS[@]} -gt 0 ]]; then
  printf '\nWARN 明细（降级提醒：不判红，但每条都要确认并写进交接报告）：\n'
  for item in "${WARNINGS[@]}"; do printf '  - %s\n' "${item}"; done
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
if [[ ${#SKIPS[@]} -gt 0 || ${#WARNINGS[@]} -gt 0 ]]; then
  printf '\nDEPLOY GATE: PASS（但有 %d 项 SKIP / %d 项 WARN，未覆盖的检查不得当作已通过）\n' \
    "${#SKIPS[@]}" "${#WARNINGS[@]}"
else
  printf '\nDEPLOY GATE: PASS（全部检查通过）\n'
fi
exit 0
