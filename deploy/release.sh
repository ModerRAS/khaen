#!/usr/bin/env bash
# khaen 一条命令发版 + 部署 + 门禁（**工作站**执行；不在设备上运行本脚本）
#
# 依据：D-042（部署门禁三段：装机前 / 装机后设备侧 / 浏览器侧，任一段红则不部署）。
# 本脚本把「发版 + 部署 + 门禁」这条反复手工做的流程固定成一条命令：每步失败即停，并打印下一步怎么办。
#
# 为什么要有它（2026-12-13 实测踩到的两类低级错误）：
#   1) **CI 还没绿就发版**。release.yml 与 ci.yml 是两个独立 workflow：tag 推上去后 ci job 红了
#      （Linux 上 dead_code），release job 仍然成功并发布了发布件——因为「等 ci 绿」是发版流程里的
#      人肉步骤，漏了没人拦。本脚本第 6 步把「这次 commit 的 ci 与 release 两个 run 都 success」
#      设成硬门：任一失败或超时 → 退出非零，**不下载、不装机、不跑门禁**。
#   2) **部署后忘了重启 rt-host**（跑的还是旧二进制）、**忘了恢复静音**（用户没声音）。本脚本第 8 步
#      固定「install → systemctl restart khaen-rt-host → 等 8 s → 核 /proc/<pid>/exe」的顺序，并把
#      静音状态**打印出来**；解除静音是「出声前置动作」（工作区 AGENTS §5.1），默认**不做**，
#      只在你显式给 --unmute 时做（并打印许可提示）。
#
# 十个步骤（任一步失败即停；--dry-run 只打印这些命令与顺序，不做任何写操作）：
#   1 前置检查   工作树干净（只允许明确列出的例外）/ 当前分支 main / 远端已同步；
#                real 模式还会 fetch origin 并检查 gh 认证、git/cargo/gh/ssh/scp/sha256sum/tar
#   2 预热检查   cargo check --workspace --locked --offline（**改版本号之前**先验一次）
#   3 bump 版本  --version X.Y.Z 或 --bump patch|minor|major → 改 Cargo.toml、
#                cargo update --workspace --offline 刷 Cargo.lock、再跑一次
#                cargo check --workspace --locked --offline（--locked 保证 lock 真的一致）
#   4 提交 + tag git add -- Cargo.toml Cargo.lock；git commit -- Cargo.toml Cargo.lock；
#                git tag -a vX.Y.Z -F <说明文件>（--notes 给文件，否则用「khaen X.Y.Z」）
#   5 推送       git push origin main；git push origin refs/tags/vX.Y.Z（**永不 --force**）
#   6 等 CI      gh run list 找这次 commit 的 ci.yml 与 release.yml 两个 run，两个都 success 才继续；
#                任一失败 → 打印失败 job 与日志命令；超时（默认 60 分钟）→ 也退出非零
#   7 下载发布件 gh release download vX.Y.Z --clobber → 校验 sha256 与 .sha256 文件一致
#   8 部署       scp 包+sha → 设备 sha256sum -c → install.sh → systemctl restart khaen-rt-host
#                → 等 8 s → 核运行进程 exe == 新版本目录里的二进制（+ 打印静音状态；--unmute 才解除）
#   9 门禁       deploy/verify-deploy.sh --expect <版本> --release <包>，退出码必须是 0（PASS）
#   10 总结      一行：版本 / tag / 两个 CI run id / 门禁 PASS 数 / 设备 exe 路径
#
# 用法：
#   # 先看清要做什么（不联网、不写文件、不连设备）
#   bash deploy/release.sh --bump patch --dry-run
#   # 真发版（凭据只从环境变量读，不落盘、不进 shell 历史）
#   export KHAEN_DEPLOY_PASSWORD='<设备管理员密码>'
#   bash deploy/release.sh --bump patch --notes ./release-notes.md
#   # 中途失败后**用同一个版本号**续跑（失败提示里会给这条命令）：--version 0.2.27
#   # 本脚本没有「只发不部署」开关：发版与部署/门禁捆绑是它的目的（D-042）。
#
# 退出码：
#   0 = 十步全过（门禁可能有 SKIP——SKIP 不是通过，必须逐条写进交接报告）
#   1 = 某一步失败（cargo 红 / push 被拒 / CI 红或超时 / 下载或 sha 不符 / 设备侧失败 / 门禁红）
#   2 = 用法或前置条件问题（参数错、缺依赖、工作树脏、分支不是 main、远端不同步、tag 已存在）
#
# 硬纪律（都在代码里，不是靠自觉）：
#   - **永不** git push --force、**永不** amend / 改已推的提交、**永不**删或移动已存在的 tag；
#     版本号只能递增（CI 的 "Verify tag matches workspace version" 与这里的检查一致）。
#   - 凭据只从 **KHAEN_DEPLOY_PASSWORD** 读：本脚本只检查它是否为空，**不打印、不写文件、不进 argv**；
#     verify-deploy.sh 自己用 stdin 传密码（不进 argv/ps）。
#   - 默认**不**解除静音：解除静音是出声前置动作，需要出声窗口与用户许可；只有 --unmute 才做，
#     并且会打印提示。门禁（verify-deploy.sh）本身也从不解除静音。
#   - 只提交 Cargo.toml 与 Cargo.lock（git commit 带 pathspec）：多 agent 共享工作树，
#     暂存区里若有别人的路径就停下报告。
#   - 发版只跑 cargo check（第 2/3 步）**不替代** CI：fmt/clippy/test/webui/E2E 全在 CI 里，
#     所以第 6 步必须等 ci.yml 绿——这正是「CI 还没绿就发版」那条低级错误的机器判据。
#
# 依赖：bash + git + cargo + gh + ssh + scp + sha256sum + tar（--dry-run 与 --self-test 不需要
# gh/ssh/scp/设备）。脚本本体不用 Python（D-032）。
#
# 实测/未跑（2026-12-13 本脚本落地时，详见 docs/RELEASE.md §6）：
#   - bash -n / --help / --dry-run / --self-test / 假 gh+ssh 编排测试：**实测**通过（deploy/tests/）
#   - 真发版一轮（真 push、真 CI、真装机、真门禁）：**NOT_RUN**（由 lead 在发版窗口执行）
set -uo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." >/dev/null 2>&1 && pwd)"
# 门禁脚本路径（测试用 KHAEN_RELEASE_GATE_SCRIPT 指向假门禁；生产不设，默认同目录 verify-deploy.sh）
GATE_SCRIPT="${KHAEN_RELEASE_GATE_SCRIPT:-${SCRIPT_DIR}/verify-deploy.sh}"

# ---------------- 默认参数 ----------------
VERSION_ARG=""
BUMP_KIND=""
NOTES_FILE=""
TAG_ARG=""
DRY_RUN=0
UNMUTE=0
HELP=0
SELF_TEST=0
MAIN_BRANCH="main"
REMOTE="origin"
ARCH="x86_64"
SSH_TARGET="root@192.168.63.222"
BASE_URL="http://192.168.63.222"
DEVICE_ROOT="/opt/khaen"
DEVICE_UNPACK_ROOT="/tmp/khaen-release"
REMOTE_TMP="/tmp"
RT_UNIT="khaen-rt-host"
OUT_DIR=""
CI_TIMEOUT=3600          # 60 分钟（2026-12-18 实测 CI 43m30s：原 40 分钟默认值会在 E2E 收尾前误超时）
CI_POLL=20               # 每 20 s 查一次 gh run list
POST_RESTART_WAIT=8      # systemctl restart 之后等 8 s 再核 exe
PASSWORD_VAR="KHAEN_DEPLOY_PASSWORD"

STEP_TOTAL=10
STEP_NO=0
STEP_TITLE=""
CUR_VERSION=""
TARGET_VERSION=""
TAG=""
COMMIT=""
ARTIFACT_DIR=""
TAR_NAME=""
CI_RUN_ID=""
CI_CONCL=""
RELEASE_RUN_ID=""
RELEASE_CONCL=""
GATE_PASS_N=0
GATE_SKIP_N=0
GATE_FAIL_N=0
RUNNING_EXE=""
WORK_DIR=""
RE_RUN_HINT=""

cleanup() { [[ -n "${WORK_DIR}" && -d "${WORK_DIR}" ]] && rm -rf "${WORK_DIR}"; return 0; }
trap cleanup EXIT

# ---------------- 输出 ----------------
note() { printf '       %s\n' "$*"; }
warn() { printf '[WARN] %s\n' "$*"; }
pass() { printf '[PASS] %s\n' "$*"; }

# 命令的可读形式（参数按需加引号；不含任何凭据——本脚本从不把密码放进 argv）
show_cmd() {
  local out="" a
  for a in "$@"; do out+="$(printf '%q' "${a}") "; done
  printf '%s' "${out% }"
}

# run_cmd <说明> <命令...>：dry-run 只打印；real 打印并执行。返回命令退出码。
run_cmd() {
  local label="$1"; shift
  if (( DRY_RUN )); then
    printf '  [DRY-RUN] %s\n' "${label}"
    printf '  [DRY-RUN]   %s\n' "$(show_cmd "$@")"
    return 0
  fi
  printf '       $ %s\n' "$(show_cmd "$@")"
  "$@"
}

stage() {
  STEP_NO=$((STEP_NO + 1))
  STEP_TITLE="$1"
  if (( DRY_RUN )); then
    printf '\n==> 步骤 %d/%d · %s  [DRY-RUN]\n' "${STEP_NO}" "${STEP_TOTAL}" "${STEP_TITLE}"
  else
    printf '\n==> 步骤 %d/%d · %s\n' "${STEP_NO}" "${STEP_TOTAL}" "${STEP_TITLE}"
  fi
}

# die_step <原因> <下一步提示...>：执行期失败 → 退出 1
die_step() {
  local why="$1"; shift
  printf '\n[FAIL] 步骤 %d/%d · %s：%s\n' "${STEP_NO}" "${STEP_TOTAL}" "${STEP_TITLE}" "${why}" >&2
  if (( $# > 0 )); then
    printf '       下一步（按顺序处理）：\n' >&2
    local hint
    for hint in "$@"; do printf '         - %s\n' "${hint}" >&2; done
  fi
  printf '\n停止：每步失败即停（不自动重试、不 --force、不 amend 已推提交）。\n' >&2
  exit 1
}

# die_pre <原因> <下一步提示...>：用法/前置条件问题 → 退出 2
die_pre() {
  local why="$1"; shift
  printf '\n[FAIL] 前置条件：%s\n' "${why}" >&2
  if (( $# > 0 )); then
    printf '       下一步（按顺序处理）：\n' >&2
    local hint
    for hint in "$@"; do printf '         - %s\n' "${hint}" >&2; done
  fi
  printf '\n没有做任何写操作（前置检查在建版本号之前，这是故意的）。\n' >&2
  exit 2
}

usage() {
  cat <<'USAGE'
用法：
  deploy/release.sh (--version X.Y.Z | --bump patch|minor|major) [选项]
  deploy/release.sh --dry-run (--version X.Y.Z | --bump patch|minor|major)   # 只看计划

必填（二选一）：
  --version X.Y.Z          目标版本（不带 v）。Cargo.toml 的 [workspace.package] version 与 tag
                           vX.Y.Z 都用它；必须严格大于当前版本（re-tag 旧版本会被拒）。
  --bump patch|minor|major 按当前版本自动递增：patch 0.2.26→0.2.27；minor 0.2.26→0.3.0；major→1.0.0。

可选：
  --notes <file>           annotated tag 的说明文件（git tag -a vX.Y.Z -F <file>）。
                           不给则用默认一行「khaen X.Y.Z」。
  --tag <vX.Y.Z>           覆盖 tag 名（默认 v<版本>）。必须以 v 开头：release.yml 只在 v* tag 上触发；
                           版本部分必须等于目标版本（release.yml 会校验 tag 与 Cargo.toml 一致）。
  --ssh <user@host>        设备 SSH 目标（默认 root@192.168.63.222；BatchMode，需先配好密钥）。
  --base-url <url>         daemon HTTP 基址（默认 http://192.168.63.222）。
  --arch <x86_64|aarch64>  下载哪个架构的发布件（默认 x86_64；设备 N150 是 x86_64）。
  --device-root <dir>      设备安装根（默认 /opt/khaen；与 install.sh / verify-deploy.sh 一致）。
  --remote-tmp <dir>       设备侧上传目录（默认 /tmp）。
  --unit <name>            数据面 unit（默认 khaen-rt-host）。
  --out-dir <dir>          发布件下载目录（默认 <repo>/dist/release/<tag>；dist/ 已被 .gitignore）。
  --wait-seconds <s>       systemctl restart 之后等多久再核 exe（默认 8；测试用 0）。
--ci-timeout <s>         等 CI 的总超时（默认 3600 s = 60 分钟）。
  --unmute                 部署后**显式**解除静音（默认不做）。解除静音是出声前置动作，
                           需要出声窗口与用户许可（工作区 AGENTS §5.1）；脚本会先打印提示再做。
  --dry-run                只打印将要执行的命令与顺序：不写任何文件、不联网、不连设备、不跑 cargo/gh。
  --self-test              不联网、不写仓库文件、不连设备，自检纯函数（可进 CI）。
  --help, -h               打印本用法。

环境变量：
  KHAEN_DEPLOY_PASSWORD    设备管理员密码。只被 deploy/verify-deploy.sh 使用（它从 stdin 喂给 curl，
                           不进 argv/ps）。本脚本只检查它是否为空；**不打印、不写文件、不加进 argv**。
                           不给也能发版，但门禁里依赖登录的两项会 SKIP（SKIP 不是通过）。
  KHAEN_RELEASE_GATE_SCRIPT 覆盖门禁脚本路径（默认同目录 verify-deploy.sh；仅供测试注入假门禁）。

十个步骤（任一步失败即停；--dry-run 只打印它们）：
  1 前置检查  工作树干净（例外：tools/khaen_lab/metrics.py、specs/；旧手工流程下载在仓库根的
              khaen-*-linux-*.tar.gz 只 WARN）/ 分支是 main / 本地 main == origin/main
  2 预热检查  cargo check --workspace --locked --offline（改版本号之前先验，红了就别改版本）
  3 改版本    --version 或 --bump → 改 Cargo.toml 单行、cargo update --workspace --offline 刷新
              Cargo.lock、再 cargo check --workspace --locked --offline（--locked 是真判据）
  4 提交+tag  git add -- Cargo.toml Cargo.lock；git commit -- Cargo.toml Cargo.lock；
              git tag -a vX.Y.Z -F <notes>（annotated；已存在且指向 HEAD 则幂等跳过）
  5 推送      git push origin main；git push origin refs/tags/vX.Y.Z（永不 --force）
  6 等 CI     gh run list 找这次 commit 的 ci.yml 与 release.yml；**两个都 success** 才继续。
              任一失败 → 打印失败 job 与「gh run view <id> --log-failed」；超时 → 退出非零。
  7 下载      gh release download vX.Y.Z --clobber；校验 .tar.gz 的 sha256 与 .sha256 文件一致
  8 部署      scp 包+sha → 设备 sha256sum -c → install.sh → systemctl restart khaen-rt-host
              → 等 8 s → 核运行进程 /proc/<pid>/exe == releases/<版本>/bin/khaen-rt-host
              → 打印静音状态（--unmute 才解除；默认不解除并给出提示）
  9 门禁      deploy/verify-deploy.sh --expect <版本> --release <包>，退出码必须 0（PASS）
  10 总结     一行：版本 / tag / ci 与 release 的 run id / 门禁 PASS 数 / 设备 exe 路径

退出码：0=十步全过（门禁可能有 SKIP，必须写进交接）；1=某步失败；2=用法/前置条件问题。

典型用法：
  # 1) 先看计划（今天仓库里有未跟踪的 specs/ 与旧发布件，--dry-run 会说明它们是例外还是阻断）
  bash deploy/release.sh --bump patch --dry-run
  # 2) 真发版：凭据走环境变量，tag 说明走文件
  export KHAEN_DEPLOY_PASSWORD='<设备管理员密码>'
  printf 'khaen 0.2.27\n\n- 修复：…\n' > /tmp/notes-0.2.27.md
  bash deploy/release.sh --bump patch --notes /tmp/notes-0.2.27.md
  # 3) 中途失败后**用同一个版本号**续跑（脚本失败提示里已给出这条命令）：
  #      deploy/release.sh --version 0.2.27 --notes /tmp/notes-0.2.27.md
  #    第 1-5 步幂等（版本已改 / tag 已指向 HEAD / 已同步就跳过），第 6 步继续等 CI，
  #    第 7 步 --clobber 重下，第 8 步设备已是该版本就跳过安装、只重启并复核。
  #    注意：--bump 每次都会从当前版本**再算一个新版本**（0.2.27 → 0.2.28），那是"发新版本"，
  #    不是"续跑"；要修代码重发时用它（已推的 tag 不许删/改）。
USAGE
}

# ============================================================================
# 纯函数（--self-test 覆盖；不读写仓库文件）
# ============================================================================

# 版本归一：去空白与前导 v/V（tag 是 v0.2.26，Cargo.toml 是 0.2.26）。
norm_version() { printf '%s' "${1:-}" | tr -d '[:space:]' | sed -E 's/^[vV]//'; }

is_semver() { printf '%s' "${1:-}" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; }

# semver_cmp <a> <b> → -1 / 0 / 1（只比较三位数字；本项目不用预发布后缀）
semver_cmp() {
  local a="$1" b="$2" i an bn
  local -a ap=() bp=()
  IFS=. read -r -a ap <<< "${a}"
  IFS=. read -r -a bp <<< "${b}"
  for i in 0 1 2; do
    an="${ap[$i]:-0}"
    bn="${bp[$i]:-0}"
    if (( 10#${an} > 10#${bn} )); then printf '1'; return 0; fi
    if (( 10#${an} < 10#${bn} )); then printf -- '-1'; return 0; fi
  done
  printf '0'
}

# bump_version <当前版本> <patch|minor|major>
bump_version() {
  local cur="$1" kind="$2" major minor patch
  is_semver "${cur}" || return 1
  IFS=. read -r major minor patch <<< "${cur}"
  case "${kind}" in
    patch) patch=$(( 10#${patch} + 1 )) ;;
    minor) minor=$(( 10#${minor} + 1 )); patch=0 ;;
    major) major=$(( 10#${major} + 1 )); minor=0; patch=0 ;;
    *) return 1 ;;
  esac
  printf '%s.%s.%s' "${major}" "${minor}" "${patch}"
}

# Cargo.toml 的 [workspace.package] version（本项目版本的唯一事实源；tag 必须与它一致）。
workspace_version_in() {
  local file="$1" v=""
  [[ -f "${file}" ]] || return 1
  v="$(awk '
    /^\[workspace\.package\][[:space:]]*$/ { in_section = 1; next }
    /^\[/ { in_section = 0 }
    in_section && /^version[[:space:]]*=/ {
      line = $0
      sub(/^version[[:space:]]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      exit
    }
  ' "${file}")"
  v="$(norm_version "${v}")"
  [[ -n "${v}" ]] || return 1
  printf '%s' "${v}"
}

# set_workspace_version_in <file> <x.y.z>：**只**改 [workspace.package] 段里的 version 一行。
# 为什么不用 sed -i：Windows Git Bash 上 sed -i 的临时文件语义/权限不可控；这里 awk 生成后
# 用 cat 覆盖（保留原文件 mode/owner），再复核「真的只有那一行变了」。
#
# **行尾必须原样保留**（2026-12-13 实跑踩到）：awk 的 print 默认用 ORS="\n"，而本仓 Windows
# 检出里 Cargo.toml 是 **CRLF**（core.autocrlf=false，CRLF 是提交内容本身）。若不保留，生成的
# 临时文件整份变成 LF，"真的只有那一行变了" 的复核会把 50 行全判成改动 → 发版第 3 步直接失败。
# 所以先探测原文件行尾，再让 awk 用同样的行尾输出。
set_workspace_version_in() {
  local file="$1" want="$2" tmp changed crlf=0
  [[ -f "${file}" ]] || return 1
  # 行尾探测用 tr/wc 而不是 grep：git-bash 的 grep 会把含 CR 的文本当二进制、-q 不保证命中。
  if [[ -n "$(head -c 65536 "${file}" | tr -cd '\r')" ]]; then crlf=1; fi
  tmp="$(mktemp "${TMPDIR:-/tmp}/khaen-cargo-toml.XXXXXX")" || return 1
  if ! KHAEN_TOML_CRLF="${crlf}" awk -v want="${want}" '
    BEGIN { if (ENVIRON["KHAEN_TOML_CRLF"] == "1") ORS = "\r\n" }
    { sub(/\r$/, "") }
    /^\[workspace\.package\][[:space:]]*$/ { in_section = 1; print; next }
    /^\[/ { in_section = 0; print; next }
    in_section && !done && /^version[[:space:]]*=/ {
      sub(/"([^"]*)"/, "\"" want "\"")
      done = 1
    }
    { print }
  ' "${file}" > "${tmp}"; then
    rm -f "${tmp}"
    return 1
  fi
  if ! awk '
    /^\[workspace\.package\][[:space:]]*$/ { in_section = 1; next }
    /^\[/ { in_section = 0 }
    in_section && /^version[[:space:]]*=/ { v = $0; exit }
    END {
      sub(/^version[[:space:]]*=[[:space:]]*"/, "", v)
      sub(/".*$/, "", v)
      print v
    }
  ' "${tmp}" | grep -Fxq "${want}"; then
    rm -f "${tmp}"
    return 1
  fi
  changed="$(diff -U0 "${file}" "${tmp}" 2>/dev/null | grep -cE '^[+-][^+-]' || true)"
  if [[ "${changed}" != "2" ]]; then
    rm -f "${tmp}"
    return 1
  fi
  cat "${tmp}" > "${file}" || { rm -f "${tmp}"; return 1; }
  rm -f "${tmp}"
  return 0
}

# 工作树里某个未提交路径的归类：ok（明确例外，静默）/ warn（允许但提醒）/ block（阻断发版）
dirty_verdict() {
  local p="${1:-}"
  p="${p%/}"
  case "${p}" in
    tools/khaen_lab/metrics.py) printf 'ok' ;;
    specs|specs/*) printf 'ok' ;;
    khaen-*-linux-x86_64.tar.gz|khaen-*-linux-x86_64.tar.gz.sha256) printf 'warn' ;;
    khaen-*-linux-aarch64.tar.gz|khaen-*-linux-aarch64.tar.gz.sha256) printf 'warn' ;;
    *) printf 'block' ;;
  esac
}

# 路径 → 发版前的安全字符集（远程命令里只允许这些；发布件名/版本/目录都满足）
is_safe_remote_path() { printf '%s' "${1:-}" | grep -Eq '^[A-Za-z0-9._/-]+$'; }

# gh run list 的一行（"<id>\t<status>\t<conclusion>"，conclusion 缺失时是字面 null）
run_tsv_field() { printf '%s' "${1:-}" | cut -f"$2"; }

# 运行结论：只有 success 才算通过（completed 只说明跑完了；null=还没结论）
conclusion_ok() { [[ "$(printf '%s' "${1:-}" | tr -d '[:space:]')" == "success" ]]; }

# 设备侧脚本的 STEP_OK 标记
marker_present() { grep -qx "STEP_OK $2" "$1" 2>/dev/null; }
# 设备侧脚本打印的 KEY=VALUE
dev_value() { sed -n "s/^$2=//p" "$1" 2>/dev/null | head -n 1; }

# ============================================================================
# 设备侧脚本（一次 ssh 内完成：校验 → 安装 → 重启 → 等 → 核 exe → 打印静音状态）
# ============================================================================
build_device_script() {
  cat <<'DEVICE_SCRIPT'
set -euo pipefail
TAR="$1"; SHA="$2"; PKG="$3"; VERSION="$4"; WORK="$5"; ROOT="$6"; UNIT="$7"; WAIT="$8"; UNMUTE="$9"

echo "==> 设备侧预检：root 与必需工具"
if [ "$(id -u)" -ne 0 ]; then
  echo "ERROR: 远端用户不是 root：install.sh 要写 /opt、/etc 与 systemd unit"
  exit 11
fi
for tool in sha256sum tar systemctl; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "ERROR: 设备缺必需工具：$tool"
    exit 12
  fi
done

echo "==> 校验上传包 sha256：sha256sum -c $(basename "$SHA")"
cd "$(dirname "$TAR")"
sha256sum -c "$(basename "$SHA")"
echo 'STEP_OK checksum'

WANT="$ROOT/releases/$VERSION"
CUR="$(readlink -f "$ROOT/current" 2>/dev/null || true)"
printf 'CURRENT=%s\n' "$CUR"
if [ "$CUR" = "$WANT" ]; then
  echo "==> 设备已在这个版本（install.sh 拒绝覆盖同版本，设计如此）：跳过解包与安装，只重启并复核"
  echo 'STEP_OK installed-already'
else
  echo "==> 解包并安装：$WORK/$PKG/deploy/install.sh"
  rm -rf "$WORK/$PKG"
  mkdir -p "$WORK"
  tar -xzf "$TAR" -C "$WORK"
  if [ ! -f "$WORK/$PKG/deploy/install.sh" ]; then
    echo "ERROR: 解包目录里没有 deploy/install.sh：$WORK/$PKG（发布件不完整）"
    exit 13
  fi
  # D-040：发布件 bin/ 只许三个可执行。为什么在这里也断言：install.sh 的同类检查发生在
  # **解包到设备之后**，那时多余的可执行已经落到设备上了；先在解包目录上用同一判据拦一次，
  # 代价是一个包被拒，而不是「装完再发现」。
  want_bins="khaen khaen-daemon khaen-rt-host"
  got_bins=""
  if [ -d "$WORK/$PKG/bin" ]; then
    got_bins="$(cd "$WORK/$PKG/bin" && for f in *; do if [ -f "$f" ] && [ -x "$f" ]; then printf '%s\n' "$f"; fi; done | sort | tr '\n' ' ' | sed 's/[[:space:]]*$//')"
  fi
  want_sorted="$(printf '%s\n' $want_bins | sort | tr '\n' ' ' | sed 's/[[:space:]]*$//')"
  if [ "$got_bins" != "$want_sorted" ]; then
    echo "ERROR: 发布件 bin/ 不是恰好三个可执行（D-040）：got=[$got_bins] want=[$want_sorted]"
    exit 17
  fi
  echo 'STEP_OK package-bins'
  bash "$WORK/$PKG/deploy/install.sh" "$TAR"
  echo 'STEP_OK install'
fi

echo "==> 重启数据面：systemctl restart $UNIT"
systemctl restart "$UNIT"
echo 'STEP_OK restart'

echo "==> 等 ${WAIT}s（rt-host 启动 + 方案重推 + T42 静音看门狗）"
sleep "$WAIT"
echo 'STEP_OK waited'

echo "==> 核对运行中数据面进程的 exe（只查文件不算：2026-11-26 踩过「装了新版跑的还是旧版」）"
pid="$(systemctl show -p MainPID --value "$UNIT" 2>/dev/null || true)"
case "$pid" in
  ''|0|*[!0-9]*)
    echo "ERROR: $UNIT 的 MainPID 不可用（pid=${pid:-<空>}）：服务没起来，或 systemd 判失败（Restart 循环）"
    exit 14 ;;
esac
exe="$(readlink "/proc/$pid/exe" 2>/dev/null || true)"
printf 'RUNNING_PID=%s\n' "$pid"
printf 'RUNNING_EXE=%s\n' "$exe"
want_exe="$WANT/bin/khaen-rt-host"
if [ "$exe" != "$want_exe" ] && [ "$exe" != "$want_exe (deleted)" ]; then
  echo "ERROR: 运行中的数据面不是这个版本：exe=$exe 期望=$want_exe（「装了新版、跑的还是旧版」）"
  exit 15
fi
printf 'BUILD_VERSION=%s\n' "$(sed -n 's/^version:[[:space:]]*//p' "$WANT/BUILD" 2>/dev/null | head -n 1)"
echo 'STEP_OK exe'

# 静音状态：只**读**。解除静音是出声前置动作（需要出声窗口与用户许可），只有 --unmute 才做。
if [ -x "$ROOT/current/bin/khaen" ]; then
  mute="$("$ROOT/current/bin/khaen" volume get --json 2>/dev/null || true)"
  printf 'MUTE_JSON=%s\n' "$(printf '%s' "$mute" | tr -d '\n\r')"
fi

if [ "$UNMUTE" = "1" ]; then
  echo "==> --unmute：向 rt-host 发 {\"op\":\"mute\",\"mute\":false}"
  "$ROOT/current/bin/khaen" volume unmute || { echo "ERROR: khaen volume unmute 失败（控制面没接线？）"; exit 16; }
  echo 'STEP_OK unmute'
fi
DEVICE_SCRIPT
}

# ============================================================================
# 步骤 1：前置检查
# ============================================================================
PF_BLOCKS=()
PF_WARNS=()

# 本机 webui/dist 的新鲜度（0.2.68 门禁事故）：它被 .gitignore 忽略，但既是 daemon 编译期内嵌件、
# 又是 verify-deploy 第 5 项的参考件。前端源码（哪怕只改注释/空白）比 dist/index.html 新时必须先重建，
# 否则门禁会拿旧参考件把正确的 CI 发布件误判 RED。没有 webui/src 的测试夹具直接返回空（不判旧）。
# 输出：比 dist/index.html 新的前端输入文件（每行一个，可能为空）。
webui_dist_stale_files() {
  local root="${1:-}" dist_index="${1:-}/webui/dist/index.html"
  [[ -n "${root}" && -d "${root}/webui/src" && -f "${dist_index}" ]] || return 0
  find "${root}/webui/src" "${root}/webui/public" "${root}/webui/index.html" "${root}/webui/package.json" \
       "${root}/webui/pnpm-lock.yaml" "${root}/webui/vite.config.ts" "${root}/webui/vite.config.js" \
       "${root}/webui/vite.config.mts" "${root}/webui/vite.config.mjs" \
       -type f -newer "${dist_index}" -print 2>/dev/null || true
}

preflight() {
  stage "前置检查（工作树干净 / 分支 main / 远端已同步）"
  PF_BLOCKS=()
  PF_WARNS=()

  if ! git -C "${REPO_ROOT}" rev-parse --git-dir >/dev/null 2>&1; then
    PF_BLOCKS+=("仓库根 ${REPO_ROOT} 不是 git 工作树")
    report_preflight
    return 0
  fi

  local branch head remote_head ahead behind line status path verdict tool counts staged_other
  local -a missing=()
  branch="$(git -C "${REPO_ROOT}" symbolic-ref --short -q HEAD 2>/dev/null || true)"
  if [[ "${branch}" != "${MAIN_BRANCH}" ]]; then
    PF_BLOCKS+=("当前分支是 [${branch:-<detached HEAD>}]，发版只允许 ${MAIN_BRANCH}")
  fi

  # 工作树：明确例外交给 dirty_verdict；其它一律阻断（发版只许改 Cargo.toml/Cargo.lock）
  while IFS= read -r line; do
    [[ -n "${line}" ]] || continue
    status="${line:0:2}"
    path="${line:3}"
    case "${path}" in
      *' -> '*) path="${path##* -> }" ;;
      '"'*) PF_BLOCKS+=("工作树里有需要人工看的路径（git 加了引号的非常规文件名）：${line}"); continue ;;
    esac
    verdict="$(dirty_verdict "${path}")"
    case "${verdict}" in
      ok) ;;
      warn) PF_WARNS+=("未提交的旧手工流程下载件：${path}（不影响发版；建议移到 dist/release/ 或删除）") ;;
      *) PF_BLOCKS+=("工作树不干净：${status} ${path}（发版只允许改 Cargo.toml/Cargo.lock；明确例外：tools/khaen_lab/metrics.py、specs/）") ;;
    esac
  done < <(git -C "${REPO_ROOT}" status --porcelain=v1 2>/dev/null)

  # 暂存区：如果有别人的路径，第 4 步就会把别人的改动一起提交（多 agent 共享工作树）
  staged_other="$(git -C "${REPO_ROOT}" diff --cached --name-only 2>/dev/null | grep -vx -e 'Cargo.toml' -e 'Cargo.lock' || true)"
  if [[ -n "${staged_other}" ]]; then
    PF_BLOCKS+=("暂存区里有非发版路径：$(printf '%s' "${staged_other}" | tr '\n' ' ')（脚本不替别人提交）")
  fi

  # 远端同步：real 模式先 fetch（只更新 refs/remotes，不碰工作树）；dry-run 不联网只看本地 ref
  head="$(git -C "${REPO_ROOT}" rev-parse HEAD 2>/dev/null || true)"
  if (( DRY_RUN )); then
    note "[DRY-RUN] 不联网：真跑会先执行 git fetch --quiet ${REMOTE} ${MAIN_BRANCH}，再比对"
    note "          git rev-parse HEAD 与 git rev-parse ${REMOTE}/${MAIN_BRANCH}"
  else
    printf '       $ %s\n' "$(show_cmd git -C "${REPO_ROOT}" fetch --quiet "${REMOTE}" "+refs/heads/${MAIN_BRANCH}:refs/remotes/${REMOTE}/${MAIN_BRANCH}")"
    if ! git -C "${REPO_ROOT}" fetch --quiet "${REMOTE}" "+refs/heads/${MAIN_BRANCH}:refs/remotes/${REMOTE}/${MAIN_BRANCH}" 2>"${WORK_DIR}/fetch.err"; then
      PF_BLOCKS+=("无法 fetch ${REMOTE}/${MAIN_BRANCH}（$(tr -d '\r' < "${WORK_DIR}/fetch.err" 2>/dev/null | tail -n 1)）：脚本不会在不确定远端状态时推 tag")
    fi
  fi
  remote_head="$(git -C "${REPO_ROOT}" rev-parse "${REMOTE}/${MAIN_BRANCH}" 2>/dev/null || true)"
  if [[ -z "${remote_head}" ]]; then
    PF_BLOCKS+=("读不到 ${REMOTE}/${MAIN_BRANCH}（远端没有这个分支？先 git push -u ${REMOTE} ${MAIN_BRANCH}）")
  elif [[ "${head}" != "${remote_head}" ]]; then
    behind="?"; ahead="?"
    counts="$(git -C "${REPO_ROOT}" rev-list --left-right --count "${REMOTE}/${MAIN_BRANCH}...HEAD" 2>/dev/null || true)"
    if [[ -n "${counts}" ]]; then behind="${counts%%[[:space:]]*}"; ahead="${counts##*[[:space:]]}"; fi
    PF_BLOCKS+=("本地 ${MAIN_BRANCH}（${head:0:12}）与 ${REMOTE}/${MAIN_BRANCH}（${remote_head:0:12}）不同步：本地领先 ${ahead} / 落后 ${behind}（发版只在已同步的主干上改版本号）")
  fi

  # 第 2 步要编译 daemon：它编译期 include_bytes! 内嵌 webui/dist，没有 dist 一定红
  if [[ ! -d "${REPO_ROOT}/webui/dist/assets" ]]; then
    PF_BLOCKS+=("缺少 webui/dist（daemon 编译期 include_bytes! 需要它）：先跑 cargo xtask ui 或 (cd webui && pnpm install --frozen-lockfile && pnpm build)")
  fi

  # 参考件新鲜度：源码比 dist 新 → 真跑时自动 pnpm build（dry-run 只打印计划）。
  # 为什么自动而不是只阻断：dist 是 ignored 构建产物，漏重建是流程坑；构建与架构无关，重建后本机参考件才可信。
  local stale_first="" stale_after="" pnpm_log="${WORK_DIR}/webui-rebuild.log" rebuilt_asset=""
  stale_first="$(webui_dist_stale_files "${REPO_ROOT}" | head -n 1)"
  if [[ -n "${stale_first}" ]]; then
    stale_first="${stale_first#"${REPO_ROOT}/"}"
    if (( DRY_RUN )); then
      note "[DRY-RUN] 本机 webui/dist 比前端源码旧（${stale_first}）：真跑会先 (cd webui && pnpm build) 再发版"
    elif ! command -v pnpm >/dev/null 2>&1; then
      PF_BLOCKS+=("本机 webui/dist 比前端源码旧（${stale_first}），但缺少 pnpm 无法重建：先 (cd webui && pnpm install --frozen-lockfile && pnpm build)")
    else
      note "本机 webui/dist 比前端源码旧（${stale_first}）：先重建前端参考件（pnpm build，日志 ${pnpm_log}）"
      if ( cd "${REPO_ROOT}/webui" && if [[ -d node_modules ]]; then pnpm build; else pnpm install --frozen-lockfile && pnpm build; fi ) >"${pnpm_log}" 2>&1; then
        stale_after="$(webui_dist_stale_files "${REPO_ROOT}" | head -n 1)"
        if [[ -n "${stale_after}" ]]; then
          PF_BLOCKS+=("pnpm build 返回 0，但 webui/dist 仍比前端源码旧（${stale_after#"${REPO_ROOT}/"}）：检查 ${pnpm_log}（构建是否真的刷新了 dist）")
        else
          rebuilt_asset="$(ls -1 "${REPO_ROOT}/webui/dist/assets"/index-*.js 2>/dev/null | head -n 1 || true)"
          note "前端参考件已重建：${rebuilt_asset##*/}"
        fi
      else
        PF_BLOCKS+=("重建 webui/dist 失败（pnpm build 退出码非 0，日志 ${pnpm_log}）：修复前端构建后重跑")
      fi
    fi
  fi

  # 依赖（dry-run 不要求，只提示）
  for tool in git cargo gh ssh scp sha256sum tar; do
    command -v "${tool}" >/dev/null 2>&1 || missing+=("${tool}")
  done
  if (( ${#missing[@]} > 0 )); then
    if (( DRY_RUN )); then
      PF_WARNS+=("缺少命令：${missing[*]}（dry-run 不需要它们；真跑需要）")
    else
      PF_BLOCKS+=("缺少命令：${missing[*]}（真跑需要 git/cargo/gh/ssh/scp/sha256sum/tar）")
    fi
  fi

  # gh 认证：CI 那一整段全靠它；早失败比等到第 6 步好
  if (( ! DRY_RUN )) && command -v gh >/dev/null 2>&1; then
    printf '       $ %s\n' "$(show_cmd gh auth status)"
    if ! gh auth status >/dev/null 2>&1; then
      PF_BLOCKS+=("gh 未认证或令牌失效：先 gh auth login（第 6 步 gh run list 与第 7 步 gh release download 都要它）")
    fi
  elif (( DRY_RUN )); then
    note "[DRY-RUN] 真跑会检查 gh 认证：gh auth status"
  fi

  # 凭据：只检查存在性，绝不打印内容
  if [[ -z "$(printenv "${PASSWORD_VAR}" 2>/dev/null || true)" ]]; then
    PF_WARNS+=("未设置 \$${PASSWORD_VAR}：门禁里依赖登录会话的项（恢复状态 / 写路径）会 SKIP——SKIP 不是通过，交接必须写明")
  fi

  report_preflight
  return 0
}

report_preflight() {
  local item
  if (( ${#PF_WARNS[@]} > 0 )); then
    for item in ${PF_WARNS[@]+"${PF_WARNS[@]}"}; do warn "${item}"; done
  fi
  if (( ${#PF_BLOCKS[@]} == 0 )); then
    pass "工作树 / 分支 ${MAIN_BRANCH} / ${REMOTE}/${MAIN_BRANCH} 同步：前置检查通过"
    return 0
  fi
  for item in ${PF_BLOCKS[@]+"${PF_BLOCKS[@]}"}; do printf '[BLOCK] %s\n' "${item}"; done
  if (( DRY_RUN )); then
    warn "上面 ${#PF_BLOCKS[@]} 项会让真跑停在第 1 步（dry-run 只打印计划，不判红）"
    return 0
  fi
  die_pre "前置检查有 ${#PF_BLOCKS[@]} 项不满足（见上面 [BLOCK]）" \
    "工作树脏：把非发版改动提交/移走（明确例外只有 tools/khaen_lab/metrics.py、specs/）" \
    "分支/远端：git switch ${MAIN_BRANCH} && git pull --rebase，确认与 ${REMOTE}/${MAIN_BRANCH} 一致" \
    "缺少 webui/dist：cargo xtask ui（CI 里是 pnpm build，daemon 编译期要内嵌它）"
}

# ============================================================================
# 步骤 2：改版本号之前的 cargo 检查
# ============================================================================
check_before_bump() {
  stage "预热检查：cargo check --workspace --locked --offline（改版本号之前）"
  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   cargo check --workspace --locked --offline\n'
    printf '  [DRY-RUN]   # 工作目录 %s；失败即停，不进入第 3 步\n' "${REPO_ROOT}"
    return 0
  fi
  local rc=0
  run_cmd "cargo check（改版本号前）" cargo check --workspace --locked --offline || rc=$?
  if (( rc != 0 )); then
    die_step "cargo check --workspace --locked --offline 失败（退出码 ${rc}）" \
      "先把编译错误修好：这一步在改版本号之前，红了就不该发版（改了再回退只会更乱）" \
      "本地排查：cargo check --workspace --locked --offline（工作区根 ${REPO_ROOT}）" \
      "注意 cargo check 只覆盖编译面；fmt/clippy/test/webui/E2E 由第 6 步的 CI 兜住"
  fi
  pass "cargo check（改版本号前）= 0"
}

# ============================================================================
# 步骤 3：bump 版本 + 刷新 Cargo.lock + 再 check
# ============================================================================
set_version() {
  stage "bump 版本并刷新 Cargo.lock"
  local cargo_toml="${REPO_ROOT}/Cargo.toml" cmp rc=0 touched changed_lines
  if ! CUR_VERSION="$(workspace_version_in "${cargo_toml}")"; then
    die_step "读不到 Cargo.toml 的 [workspace.package] version（本项目版本的唯一事实源）" \
      "确认 ${cargo_toml} 里有 [workspace.package] 段与 version 行"
  fi
  if ! is_semver "${CUR_VERSION}"; then
    die_step "Cargo.toml 的版本不是 X.Y.Z 形状：[${CUR_VERSION}]" "先手工修正版本行"
  fi
  note "当前版本：${CUR_VERSION}"

  if [[ -n "${VERSION_ARG}" ]]; then
    TARGET_VERSION="${VERSION_ARG}"
  elif [[ -n "${BUMP_KIND}" ]]; then
    TARGET_VERSION="$(bump_version "${CUR_VERSION}" "${BUMP_KIND}")" || die_pre "--bump ${BUMP_KIND} 无法从 ${CUR_VERSION} 计算"
    note "--bump ${BUMP_KIND}：${CUR_VERSION} → ${TARGET_VERSION}"
  else
    die_pre "必须给 --version X.Y.Z 或 --bump patch|minor|major"
  fi
  is_semver "${TARGET_VERSION}" || die_pre "目标版本不是 X.Y.Z 形状：[${TARGET_VERSION}]"

  cmp="$(semver_cmp "${TARGET_VERSION}" "${CUR_VERSION}")"
  case "${cmp}" in
    -1) die_pre "目标版本 ${TARGET_VERSION} 小于当前版本 ${CUR_VERSION}：版本号只能递增（CI 与门禁都以 tag 为唯一事实源）" ;;
    0) note "Cargo.toml 已是 ${TARGET_VERSION}：跳过改版本行（续跑路径），仍刷新并复核 Cargo.lock" ;;
  esac

  TAG="${TAG_ARG:-v${TARGET_VERSION}}"
  if [[ "${TAG}" != v* ]]; then
    die_pre "tag [${TAG}] 不以 v 开头：release.yml 只在 v* tag 上触发（不会发布发布件）"
  fi
  if [[ "$(norm_version "${TAG}")" != "${TARGET_VERSION}" ]]; then
    die_pre "tag [${TAG}] 的版本部分（$(norm_version "${TAG}")）与目标版本 ${TARGET_VERSION} 不一致（release.yml 会拒绝发布）"
  fi
  note "目标：版本 ${TARGET_VERSION} · tag ${TAG}"
  RE_RUN_HINT="deploy/release.sh --version ${TARGET_VERSION}"
  if [[ -n "${NOTES_FILE}" ]]; then RE_RUN_HINT="${RE_RUN_HINT} --notes ${NOTES_FILE}"; fi

  # 重打/挪动已存在的 tag 是禁止的：release.yml 以 tag 为版本唯一事实源，已推的 tag 不许删/改。
  # 合法的幂等只有一种：tag 已指向 HEAD **且** Cargo.toml 已经是目标版本（续跑）。
  # 这条冲突必须在跑 cargo（第 3 步的 update/check）**之前**判掉，否则会白改一版 Cargo.toml 再失败。
  if git -C "${REPO_ROOT}" rev-parse -q --verify "refs/tags/${TAG}" >/dev/null 2>&1; then
    local existing_tag_commit head_now
    existing_tag_commit="$(git -C "${REPO_ROOT}" rev-list -n1 "${TAG}" 2>/dev/null || true)"
    head_now="$(git -C "${REPO_ROOT}" rev-parse HEAD 2>/dev/null || true)"
    if [[ "${cmp}" != "0" || "${existing_tag_commit}" != "${head_now}" ]]; then
      if [[ "${existing_tag_commit}" == "${head_now}" ]]; then
        die_pre "tag ${TAG} 已存在且指向 HEAD，但 Cargo.toml 是 ${CUR_VERSION} 而要发 ${TARGET_VERSION}：改了版本号就必须换新 tag" \
          "版本号必须递增（已推的 tag 不许删/改，也不许 amend 已推提交）：用 --bump patch 或 --version 换新版本" \
          "如果你以为在续跑：git tag --points-at HEAD 与 git show HEAD:Cargo.toml | grep '^version' 看清楚"
      else
        die_pre "tag ${TAG} 已存在且指向 ${existing_tag_commit:0:12}，不是当前 HEAD ${head_now:0:12}" \
          "版本号必须递增（已推的 tag 不许删/改，也不许 amend 已推提交）：用 --bump patch 或 --version 换新版本" \
          "如果你以为在续跑：先 git log --oneline -3 与 git tag --points-at HEAD 看清楚"
      fi
    fi
    note "tag ${TAG} 已存在且指向 HEAD、Cargo.toml 已是 ${TARGET_VERSION}：续跑（幂等）"
  fi

  if (( DRY_RUN )); then
    if [[ "${cmp}" != "0" ]]; then
      printf '  [DRY-RUN]   把 Cargo.toml 的 [workspace.package] version 从 "%s" 改成 "%s"（只改这一行）\n' "${CUR_VERSION}" "${TARGET_VERSION}"
      printf '  [DRY-RUN]   cargo update --workspace --offline     # 只刷新 workspace 成员的版本，不动外部依赖\n'
    else
      printf '  [DRY-RUN]   版本未变化，不改 Cargo.toml；仍会刷新并复核 Cargo.lock\n'
    fi
    printf '  [DRY-RUN]   cargo check --workspace --locked --offline   # --locked 保证 Cargo.lock 真的与 Cargo.toml 一致\n'
    return 0
  fi

  if [[ "${cmp}" != "0" ]]; then
    if ! git -C "${REPO_ROOT}" diff --quiet -- Cargo.toml Cargo.lock; then
      die_step "Cargo.toml / Cargo.lock 有未提交改动" \
        "先把它们恢复或提交（脚本不替你决定），再重跑：${RE_RUN_HINT}" \
        "禁止 git checkout -- . / git restore .（多 agent 共享工作树，会毁别人在途改动）；只看这两个文件：git diff -- Cargo.toml Cargo.lock"
    fi
    if ! set_workspace_version_in "${cargo_toml}" "${TARGET_VERSION}"; then
      die_step "改 Cargo.toml 的版本行失败（期望只改一行）" "手工把 [workspace.package] version 改成 ${TARGET_VERSION} 后重跑：${RE_RUN_HINT}"
    fi
    pass "Cargo.toml 版本：${CUR_VERSION} → $(workspace_version_in "${cargo_toml}")"

    run_cmd "cargo update（只刷新 workspace 成员版本）" cargo update --workspace --offline || rc=$?
    if (( rc != 0 )); then
      die_step "cargo update --workspace --offline 失败（退出码 ${rc}）" \
        "手工刷新锁文件：cargo update --workspace --offline（离线失败多半是缓存里缺依赖，先问 lead 再动）" \
        "然后重跑：${RE_RUN_HINT}"
    fi
  fi

  rc=0
  run_cmd "cargo check（改版本号后，--locked）" cargo check --workspace --locked --offline || rc=$?
  if (( rc != 0 )); then
    die_step "改版本号后 cargo check --workspace --locked --offline 失败（退出码 ${rc}）" \
      "多半是 Cargo.lock 没跟上：确认 cargo update --workspace --offline 真的改了 Cargo.lock（git diff --stat Cargo.lock）" \
      "不要 --frozen / 不要手工改 lock 里的 workspace 成员版本；改完重跑：${RE_RUN_HINT}"
  fi

  # 版本行之外不许有别的改动（发布提交必须可解释）
  touched="$(git -C "${REPO_ROOT}" status --porcelain=v1 -- Cargo.toml Cargo.lock 2>/dev/null || true)"
  note "待提交：$(printf '%s' "${touched}" | tr '\n' ' ')"
  if printf '%s' "${touched}" | grep -q 'Cargo.toml'; then
    changed_lines="$(git -C "${REPO_ROOT}" diff -U0 -- Cargo.toml | grep -cE '^[+-][^+-]' || true)"
    if [[ "${changed_lines}" != "2" ]]; then
      die_step "Cargo.toml 的改动不是「版本号单行」（+/- ${changed_lines} 行）" \
        "只看这两个文件的差异：git diff -- Cargo.toml；把非版本号的改动拆出去后重跑：${RE_RUN_HINT}"
    fi
  fi
  pass "版本 ${TARGET_VERSION}：Cargo.toml 与 Cargo.lock 一致（--locked 通过）"
}

# ============================================================================
# 步骤 4：提交版本号 + 打 annotated tag
# ============================================================================
commit_and_tag() {
  stage "提交版本号 + 打 annotated tag（${TAG}）"
  local head tag_obj tag_commit rc=0 staged_other notes
  head="$(git -C "${REPO_ROOT}" rev-parse HEAD)"

  # tag 已存在：只允许「已指向 HEAD」（续跑），否则停（不许删/改已推的 tag）
  if git -C "${REPO_ROOT}" rev-parse -q --verify "refs/tags/${TAG}" >/dev/null 2>&1; then
    tag_commit="$(git -C "${REPO_ROOT}" rev-list -n1 "${TAG}" 2>/dev/null || true)"
    if [[ "${tag_commit}" != "${head}" ]]; then
      die_pre "tag ${TAG} 已存在且指向 ${tag_commit:0:12}，不是当前 HEAD ${head:0:12}" \
        "版本号必须递增（已推的 tag 不许删/改，也不许 amend 已推提交）：用 --bump patch 或 --version 换新版本" \
        "如果你以为在续跑：先 git log --oneline -3 与 git tag --points-at HEAD 看清楚"
    fi
    note "tag ${TAG} 已存在且指向 HEAD（${head:0:12}）：续跑，跳过 commit/tag"
  fi

  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   git add -- Cargo.toml Cargo.lock\n'
    printf '  [DRY-RUN]   git commit -m "release: 版本 %s" -- Cargo.toml Cargo.lock   # 只提交这两个路径\n' "${TARGET_VERSION}"
    if [[ -n "${NOTES_FILE}" ]]; then
      printf '  [DRY-RUN]   git tag -a %s -F %s   # annotated，说明来自 --notes\n' "${TAG}" "${NOTES_FILE}"
    else
      printf '  [DRY-RUN]   git tag -a %s -F <临时文件>   # annotated，默认说明「khaen %s」\n' "${TAG}" "${TARGET_VERSION}"
    fi
    printf '  [DRY-RUN]   git show --no-patch --format=%%H %s\n' "${TAG}"
    return 0
  fi

  # 暂存区里不许有别人的路径（AGENTS.md §3：只提交自己的文件）
  staged_other="$(git -C "${REPO_ROOT}" diff --cached --name-only 2>/dev/null | grep -vx -e 'Cargo.toml' -e 'Cargo.lock' || true)"
  if [[ -n "${staged_other}" ]]; then
    die_pre "暂存区里有非发版路径：$(printf '%s' "${staged_other}" | tr '\n' ' ')" \
      "先 git restore --staged <那些路径>（不要动别人的工作树文件），再重跑：${RE_RUN_HINT}"
  fi

  run_cmd "git add（只这两条路径）" git -C "${REPO_ROOT}" add -- Cargo.toml Cargo.lock
  if git -C "${REPO_ROOT}" diff --cached --quiet -- Cargo.toml Cargo.lock; then
    note "没有版本改动需要提交（HEAD 已是 ${TARGET_VERSION}）：跳过 commit"
  else
    printf '       $ %s\n' "$(show_cmd git -C "${REPO_ROOT}" commit -m "release: 版本 ${TARGET_VERSION}" -- Cargo.toml Cargo.lock)"
    git -C "${REPO_ROOT}" commit -m "release: 版本 ${TARGET_VERSION}" -- Cargo.toml Cargo.lock || rc=$?
    if (( rc != 0 )); then
      die_step "git commit 失败（退出码 ${rc}）" \
        "看 git status --short 与 git diff --cached；index.lock 冲突时等 1 秒重试（不要删锁文件）" \
        "然后重跑：${RE_RUN_HINT}"
    fi
    pass "提交：$(git -C "${REPO_ROOT}" log --oneline -1)"
  fi
  COMMIT="$(git -C "${REPO_ROOT}" rev-parse HEAD)"

  if git -C "${REPO_ROOT}" rev-parse -q --verify "refs/tags/${TAG}" >/dev/null 2>&1; then
    note "tag ${TAG} 已存在（续跑）"
  else
    notes="${WORK_DIR}/tag-notes.txt"
    if [[ -n "${NOTES_FILE}" ]]; then
      notes="${NOTES_FILE}"
    else
      printf 'khaen %s\n' "${TARGET_VERSION}" > "${notes}"
    fi
    printf '       $ %s\n' "$(show_cmd git -C "${REPO_ROOT}" tag -a "${TAG}" -F "${notes}")"
    git -C "${REPO_ROOT}" tag -a "${TAG}" -F "${notes}" || rc=$?
    if (( rc != 0 )); then
      die_step "git tag -a ${TAG} 失败（退出码 ${rc}）" \
        "确认 tag 名合法、--notes 文件可读；然后重跑：${RE_RUN_HINT}" \
        "绝不改/删已存在的 tag：换新版本号重发"
    fi
    pass "annotated tag：$(git -C "${REPO_ROOT}" for-each-ref --format='%(refname:short) %(objecttype) %(subject)' "refs/tags/${TAG}")"
  fi

  # 复核：tag 必须是 annotated 且解析到 HEAD（CI 的 release.yml 靠 tag 定版本）
  tag_obj="$(git -C "${REPO_ROOT}" cat-file -t "refs/tags/${TAG}" 2>/dev/null || true)"
  if [[ "${tag_obj}" != "tag" ]]; then
    die_step "refs/tags/${TAG} 不是 annotated tag（类型 ${tag_obj:-?}）" \
      "仅当这个轻量 tag **没推到远端**时：git tag -d ${TAG} 后重跑 ${RE_RUN_HINT}；否则换新版本号"
  fi
  tag_commit="$(git -C "${REPO_ROOT}" rev-list -n1 "${TAG}" 2>/dev/null || true)"
  if [[ "${tag_commit}" != "$(git -C "${REPO_ROOT}" rev-parse HEAD)" ]]; then
    die_step "tag ${TAG} 未指向 HEAD" "换新版本号重发（不许改已推的 tag）"
  fi
  pass "tag ${TAG} → $(git -C "${REPO_ROOT}" rev-parse --short HEAD)"
}

# ============================================================================
# 步骤 5：推送 main + tag
# ============================================================================
push_branch_and_tag() {
  stage "推送 ${MAIN_BRANCH} 与 tag（永不 --force）"
  local rc=0
  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   git push %s %s\n' "${REMOTE}" "${MAIN_BRANCH}"
    printf '  [DRY-RUN]   git push %s refs/tags/%s\n' "${REMOTE}" "${TAG}"
    printf '  [DRY-RUN]   # 只用普通 push：脚本没有 --force，也不会 amend 已推提交\n'
    return 0
  fi
  run_cmd "push ${MAIN_BRANCH}" git -C "${REPO_ROOT}" push "${REMOTE}" "${MAIN_BRANCH}" || rc=$?
  if (( rc != 0 )); then
    die_step "git push ${REMOTE} ${MAIN_BRANCH} 被拒（退出码 ${rc}）" \
      "脚本**不会** --force：先 git fetch ${REMOTE} && git status 看清差异，必要时 git pull --rebase 后重跑" \
      "如果是权限/保护分支：按仓库策略走 PR（发版脚本不绕过保护）" \
      "重跑：${RE_RUN_HINT}"
  fi
  rc=0
  run_cmd "push tag ${TAG}" git -C "${REPO_ROOT}" push "${REMOTE}" "refs/tags/${TAG}" || rc=$?
  if (( rc != 0 )); then
    die_step "git push ${REMOTE} refs/tags/${TAG} 被拒（退出码 ${rc}）" \
      "远端已有同名 tag 且指向别处？git ls-remote --tags ${REMOTE} ${TAG} 看清；**不许**删远端 tag" \
      "换新版本号重发；分支已推成功，重跑会跳过 main 的推送"
  fi
  COMMIT="$(git -C "${REPO_ROOT}" rev-parse HEAD)"
  pass "已推送：${MAIN_BRANCH} 与 ${TAG}（commit ${COMMIT:0:12}）"
}

# ============================================================================
# 步骤 6：等 CI（ci.yml 与 release.yml 两个 run 都 success）
# ============================================================================
# 说明：用 gh 自带的 --jq（gh 内嵌 jq，CI 工作流已经在用 -q）把 JSON 压成 TSV，
#       脚本本体不引入 jq/python（D-032）。
find_run_tsv() {
  local workflow="$1" expr
  expr='.[] | select(.headSha=="'"${COMMIT}"'" and .event=="push") | "\(.databaseId)\t\(.status)\t\(.conclusion)"'
  gh run list --workflow="${workflow}" --limit 30 \
    --json databaseId,headSha,status,conclusion,event --jq "${expr}" 2>/dev/null | head -n 1
}

report_failed_run() {
  local id="$1" workflow="$2" jobs jid jname
  printf '       %s：run %s 结论不是 success\n' "${workflow}" "${id}"
  jobs="$(gh run view "${id}" --json jobs --jq '.jobs[] | select(.conclusion=="failure") | "\(.databaseId)\t\(.name)"' 2>/dev/null || true)"
  if [[ -n "${jobs}" ]]; then
    printf '       失败的 job：\n'
    while IFS=$'\t' read -r jid jname; do
      [[ -n "${jname}" ]] && printf '         - %s（job %s）\n' "${jname}" "${jid}"
    done <<< "${jobs}"
  else
    printf '       （没解析出失败的 job：整个 run 失败/被取消，或 API 还没回填）\n'
  fi
  printf '       看日志：gh run view %s --log-failed\n' "${id}"
  printf '       看状态：gh run view %s --json status,conclusion,jobs\n' "${id}"
}

wait_for_ci() {
  stage "等 CI：这次 commit 的 ci.yml 与 release.yml 都必须 success"
  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   gh auth status\n'
    printf '  [DRY-RUN]   gh run list --workflow=ci.yml --limit 30 --json databaseId,headSha,status,conclusion,event --jq <表达式>\n'
    printf '  [DRY-RUN]     表达式：%s\n' '.[] | select(.headSha=="<第 4 步的 commit>" and .event=="push") | "\(.databaseId)\t\(.status)\t\(.conclusion)"'
    printf '  [DRY-RUN]   gh run list --workflow=release.yml --limit 30 ...（同上，查 release.yml 的 run）\n'
    printf '  [DRY-RUN]   # 每 %s s 轮询一次，直到两个 run 都 completed；超时 %s s 退出非零\n' "${CI_POLL}" "${CI_TIMEOUT}"
    printf '  [DRY-RUN]   # 任一 run 失败：gh run view <id> --json jobs（列失败 job）+ gh run view <id> --log-failed\n'
    return 0
  fi

  COMMIT="$(git -C "${REPO_ROOT}" rev-parse HEAD)"
  local deadline line ci_status="" ci_concl="" rel_status="" rel_concl="" last_ci="" last_rel="" sleep_for remaining state
  deadline=$(( SECONDS + CI_TIMEOUT ))
  CI_RUN_ID=""
  RELEASE_RUN_ID=""

  while :; do
    line="$(find_run_tsv ci.yml)"
    if [[ -n "${line}" ]]; then
      CI_RUN_ID="$(run_tsv_field "${line}" 1)"
      ci_status="$(run_tsv_field "${line}" 2)"
      ci_concl="$(run_tsv_field "${line}" 3)"
    else
      ci_status=""; ci_concl=""
    fi
    line="$(find_run_tsv release.yml)"
    if [[ -n "${line}" ]]; then
      RELEASE_RUN_ID="$(run_tsv_field "${line}" 1)"
      rel_status="$(run_tsv_field "${line}" 2)"
      rel_concl="$(run_tsv_field "${line}" 3)"
    else
      rel_status=""; rel_concl=""
    fi

    state="ci=${ci_status:-<尚未出现>} release=${rel_status:-<尚未出现>}"
    if [[ "${ci_status}|${rel_status}" != "${last_ci}|${last_rel}" ]]; then
      note "${state}（已等 $(( SECONDS - (deadline - CI_TIMEOUT) )) s / 超时 ${CI_TIMEOUT} s）"
      last_ci="${ci_status}"
      last_rel="${rel_status}"
    fi

    if [[ "${ci_status}" == "completed" && "${rel_status}" == "completed" ]]; then
      CI_CONCL="${ci_concl}"
      RELEASE_CONCL="${rel_concl}"
      break
    fi

    if (( SECONDS >= deadline )); then
      die_step "等 CI 超时（${CI_TIMEOUT} s）：ci=${ci_status:-尚未出现} release=${rel_status:-尚未出现}" \
        "超时 ≠ 通过：gh run list --commit ${COMMIT} --limit 10 看清两个 run 到底怎么了（排队？卡住？）" \
        "本次**没有**下载发布件、没有装机、没有跑门禁" \
        "run 还在跑就重跑本脚本继续等：${RE_RUN_HINT}（第 1-5 步幂等，第 6 步继续轮询）"
    fi
    sleep_for="${CI_POLL}"
    remaining=$(( deadline - SECONDS ))
    (( sleep_for > remaining )) && sleep_for="${remaining}"
    (( sleep_for > 0 )) && sleep "${sleep_for}"
  done

  if ! conclusion_ok "${CI_CONCL}"; then
    report_failed_run "${CI_RUN_ID}" "ci.yml"
    die_step "ci.yml 的 run ${CI_RUN_ID} 结论是 ${CI_CONCL:-null}（不是 success）" \
      "先修 CI 红的那条（例如只在 Linux 构造的枚举变体在 Windows 侧被 -D dead_code 判红：用 #[cfg_attr(target_os = \"linux\", allow(dead_code))]）" \
      "修好后必须发**新版本**：${TAG} 已推，不许删/改已推的 tag；用 --bump patch" \
      "本次**没有**下载发布件、没有装机、没有跑门禁——这正是「CI 没绿就发版」的机器判据"
  fi
  if ! conclusion_ok "${RELEASE_CONCL}"; then
    report_failed_run "${RELEASE_RUN_ID}" "release.yml"
    die_step "release.yml 的 run ${RELEASE_RUN_ID} 结论是 ${RELEASE_CONCL:-null}（不是 success）" \
      "看上面的失败 job 与 gh run view ${RELEASE_RUN_ID} --log-failed（常见：arm64 交叉 sysroot、tag 与 Cargo.toml 版本不一致、webui 构建）" \
      "修好后发新版本（--bump patch）；本次没有下载/装机/门禁"
  fi
  pass "CI 全绿：ci.yml run ${CI_RUN_ID}（${CI_CONCL}）· release.yml run ${RELEASE_RUN_ID}（${RELEASE_CONCL}）"
}

# ============================================================================
# 步骤 7：下载发布件 + 校验 sha256
# ============================================================================
download_release() {
  stage "下载发布件并校验 sha256（${TAG}）"
  local dir="${OUT_DIR:-${REPO_ROOT}/dist/release/${TAG}}" rc=0
  ARTIFACT_DIR="${dir}"
  TAR_NAME="khaen-${TARGET_VERSION}-linux-${ARCH}.tar.gz"
  note "目录：${dir}（dist/ 已被 .gitignore，不会弄脏工作树）"

  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   gh release download %s --pattern %s --dir %s --clobber\n' "${TAG}" "'khaen-*.tar.gz*'" "${dir}"
    printf '  [DRY-RUN]   ( cd %s && sha256sum -c %s )\n' "${dir}" "${TAR_NAME}.sha256"
    printf '  [DRY-RUN]   # 校验：%s 的 sha256 必须与 %s.sha256 一致（不符即停）\n' "${TAR_NAME}" "${TAR_NAME}"
    return 0
  fi

  mkdir -p "${dir}" || die_step "建不了下载目录：${dir}" "检查权限/磁盘：${dir}"
  run_cmd "gh release download" gh release download "${TAG}" --pattern 'khaen-*.tar.gz*' --dir "${dir}" --clobber || rc=$?
  if (( rc != 0 )); then
    die_step "gh release download ${TAG} 失败（退出码 ${rc}）" \
      "release job 绿了但资产没挂上？gh release view ${TAG} 看资产列表" \
      "发布件还没生成完：等一会儿重跑：${RE_RUN_HINT}（第 7 步 --clobber 会重下）"
  fi

  if [[ ! -f "${dir}/${TAR_NAME}" ]]; then
    die_step "下载目录里没有 ${TAR_NAME}（只有：$(ls -1 "${dir}" 2>/dev/null | tr '\n' ' ')）" \
      "确认 ${TAG} 发布了 ${ARCH} 包：gh release view ${TAG}；架构用 --arch 指定"
  fi
  if [[ ! -f "${dir}/${TAR_NAME}.sha256" ]]; then
    die_step "下载目录里没有 ${TAR_NAME}.sha256（无法校验完整性）" \
      "release.yml 的 Package 步骤生成它；若资产确实缺失，重跑 release job 后再来"
  fi

  ( cd "${dir}" && sha256sum -c "${TAR_NAME}.sha256" ) || rc=$?
  if (( rc != 0 )); then
    die_step "sha256 校验失败：${TAR_NAME} 与 ${TAR_NAME}.sha256 不一致" \
      "下载损坏或被替换：删掉 ${dir} 重跑：${RE_RUN_HINT}（--clobber 会重下）" \
      "核对发布件 sha：gh release view ${TAG} --json assets"
  fi
  pass "发布件 sha256 一致：${TAR_NAME}"
}

# ============================================================================
# 步骤 8：部署到设备
# ============================================================================
deploy_device() {
  stage "部署到设备（scp → sha256sum -c → install.sh → restart ${RT_UNIT} → 等 ${POST_RESTART_WAIT}s → 核 exe）"
  local tar="${ARTIFACT_DIR}/${TAR_NAME}" sha pkg remote_tar remote_sha unmute_flag=0 device_log rc=0 attempt=1 remote_cmd
  sha="${tar}.sha256"
  pkg="${TAR_NAME%.tar.gz}"
  remote_tar="${REMOTE_TMP}/${TAR_NAME}"
  remote_sha="${REMOTE_TMP}/${TAR_NAME}.sha256"
  (( UNMUTE )) && unmute_flag=1
  device_log="${WORK_DIR}/device.log"
  remote_cmd="bash -s -- '${remote_tar}' '${remote_sha}' '${pkg}' '${TARGET_VERSION}' '${DEVICE_UNPACK_ROOT}' '${DEVICE_ROOT}' '${RT_UNIT}' '${POST_RESTART_WAIT}' '${unmute_flag}'"

  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   scp -o BatchMode=yes -o ConnectTimeout=10 %s %s %s:%s/\n' "${tar}" "${sha}" "${SSH_TARGET}" "${REMOTE_TMP}"
    printf '  [DRY-RUN]   ssh -o BatchMode=yes -o ConnectTimeout=10 %s "%s"\n' "${SSH_TARGET}" "${remote_cmd}"
    printf '  [DRY-RUN]   设备侧脚本（stdin）依次做：\n'
    build_device_script | sed 's/^/  [DRY-RUN]   | /'
    if (( UNMUTE )); then
      printf '  [DRY-RUN]   --unmute：ssh %s %s\n' "${SSH_TARGET}" "$(printf '%q' "${DEVICE_ROOT}/current/bin/khaen volume unmute")"
    else
      printf '  [DRY-RUN]   不解除静音（默认）：只打印静音状态并给提示；确需解除时加 --unmute\n'
    fi
    return 0
  fi

  if ! ( is_safe_remote_path "${TAR_NAME}" && is_safe_remote_path "${pkg}" && is_safe_remote_path "${REMOTE_TMP}" \
         && is_safe_remote_path "${DEVICE_ROOT}" && is_safe_remote_path "${DEVICE_UNPACK_ROOT}" ); then
    die_step "远程路径里有不安全字符（只接受 [A-Za-z0-9._/-]）：tar=${TAR_NAME} tmp=${REMOTE_TMP} root=${DEVICE_ROOT}" \
      "用默认目录或改成仅含字母数字点斜杠的路径"
  fi

  # --- scp：连接类失败（255）重试一次；安装阶段**绝不**自动重试（影响「到底装没装」的判断）---
  while :; do
    printf '       $ %s\n' "$(show_cmd scp -o BatchMode=yes -o ConnectTimeout=10 "${tar}" "${sha}" "${SSH_TARGET}:${REMOTE_TMP}/")"
    scp -o BatchMode=yes -o ConnectTimeout=10 "${tar}" "${sha}" "${SSH_TARGET}:${REMOTE_TMP}/" 2>"${WORK_DIR}/scp.err"
    rc=$?
    if (( rc == 0 )); then break; fi
    if (( rc == 255 && attempt == 1 )); then
      note "scp 连接失败（255，设备 sshd 瞬时断连？）：3 s 后重试一次（scp 覆盖是幂等的）"
      attempt=2
      sleep 3
      continue
    fi
    die_step "scp 上传失败（退出码 ${rc}）：$(tr -d '\r' < "${WORK_DIR}/scp.err" 2>/dev/null | tail -n 2 | tr '\n' ' ')" \
      "BatchMode=yes：不接受交互式密码/主机密钥确认；先 ssh ${SSH_TARGET} 一次或配好 known_hosts" \
      "本次没有安装任何东西（设备未改动）；修好后重跑：${RE_RUN_HINT}"
  done
  pass "scp：${TAR_NAME} + .sha256 → ${SSH_TARGET}:${REMOTE_TMP}/"

  # --- 设备侧一次 ssh 做完校验/安装/重启/等/核 exe ---
  printf '       $ %s\n' "$(show_cmd ssh -o BatchMode=yes -o ConnectTimeout=10 "${SSH_TARGET}" "${remote_cmd}")"
  : > "${device_log}"
  build_device_script | ssh -o BatchMode=yes -o ConnectTimeout=10 "${SSH_TARGET}" "${remote_cmd}" 2>&1 | tee "${device_log}"
  rc=${PIPESTATUS[1]}
  if (( rc != 0 )); then
    sed -n 's/^ERROR: /       设备侧错误：/p' "${device_log}" 2>/dev/null | tail -n 3
  fi

  if ! marker_present "${device_log}" checksum; then
    die_step "设备侧 sha256sum -c 没有通过（远端 rc=${rc}）" \
      "上传包损坏或与 .sha256 不匹配：删本地 ${ARTIFACT_DIR} 重下后重跑：${RE_RUN_HINT}" \
      "设备未改动（校验在安装之前）"
  fi
  pass "设备侧 sha256sum -c 通过"
  if ! marker_present "${device_log}" install && ! marker_present "${device_log}" installed-already; then
    die_step "设备侧 install.sh 没有成功（远端 rc=${rc}）" \
      "看上面设备侧输出；install.sh 在切换 current 之前失败会中止，设备不留半成品" \
      "**不要自动重试安装**：先 ssh ${SSH_TARGET} 核对 readlink -f ${DEVICE_ROOT}/current，再决定" \
      "中途断连（255）会让「到底装没装」不确定；确认后再重跑：${RE_RUN_HINT}"
  fi
  if marker_present "${device_log}" install; then
    pass "install.sh 成功（current → ${DEVICE_ROOT}/releases/${TARGET_VERSION}）"
  else
    note "设备已在 ${TARGET_VERSION}（install.sh 拒绝覆盖同版本，设计如此）：跳过安装，只重启并复核"
  fi
  if ! marker_present "${device_log}" restart; then
    die_step "systemctl restart ${RT_UNIT} 失败（远端 rc=${rc}）" \
      "上设备看：systemctl status ${RT_UNIT} --no-pager -l；journalctl -u ${RT_UNIT} -n 80" \
      "unit 被 mask / rt-host 起不来是常见原因；**不重启就没有换版本**（数据面镜像不会自己变）" \
      "二进制已换版本，可重跑：${RE_RUN_HINT}（第 8 步会跳过安装，重新 restart 并核 exe）"
  fi
  pass "systemctl restart ${RT_UNIT} 成功"
  if ! marker_present "${device_log}" waited; then
    die_step "设备侧等待 ${POST_RESTART_WAIT}s 没有完成（远端 rc=${rc}）" "重跑：${RE_RUN_HINT}"
  fi
  local running want build_version mute_json program_mute=""
  if ! marker_present "${device_log}" exe; then
    running="$(dev_value "${device_log}" RUNNING_EXE)"
    want="${DEVICE_ROOT}/releases/${TARGET_VERSION}/bin/khaen-rt-host"
    die_step "运行中的数据面不是这个版本：exe=${running:-<读不到>} 期望=${want}" \
      "「装了新版、跑的还是旧版」（2026-11-26 踩过）：systemctl restart ${RT_UNIT} 真的生效了吗？" \
      "上设备核对：systemctl show -p MainPID --value ${RT_UNIT} 然后 readlink /proc/<pid>/exe" \
      "重跑：${RE_RUN_HINT}（第 8 步幂等：跳过安装，只重启并复核）"
  fi
  RUNNING_EXE="$(dev_value "${device_log}" RUNNING_EXE)"
  build_version="$(dev_value "${device_log}" BUILD_VERSION)"
  if [[ -n "${build_version}" && "$(norm_version "${build_version}")" != "${TARGET_VERSION}" ]]; then
    die_step "设备上发布件 BUILD 的版本（${build_version}）与目标 ${TARGET_VERSION} 不一致" \
      "装错包/发布件被替换：核对 gh release view ${TAG} 的资产与本地 ${ARTIFACT_DIR} 的 sha256"
  fi
  pass "运行进程 exe = ${RUNNING_EXE}（BUILD version ${build_version:-<未读到>}）"

  # --- 静音：只打印，默认不解除 ---
  mute_json="$(dev_value "${device_log}" MUTE_JSON)"
  if [[ -n "${mute_json}" ]]; then
    program_mute="$(printf '%s' "${mute_json}" | tr -d '\n\r' | sed -n 's/.*"program_mute"[[:space:]]*:[[:space:]]*\(true\|false\).*/\1/p' | tail -n 1)"
  fi
  if (( unmute_flag == 1 )); then
    printf '[WARN] --unmute：解除静音是**出声前置动作**，需要出声窗口与用户许可（工作区 AGENTS §5.1）\n'
    note "已向 rt-host 发 {op:mute, mute:false}（设备侧输出见上；STEP_OK unmute 为回执）"
    if ! marker_present "${device_log}" unmute; then
      die_step "解除静音失败（远端 rc=${rc}）" \
        "上设备手工核对：${DEVICE_ROOT}/current/bin/khaen volume get --json" \
        "不解除静音不影响版本正确性；修好后再跑：${RE_RUN_HINT} --unmute"
    fi
    pass "已解除静音（khaen volume unmute 成功）"
  else
    note "静音状态（program_mute）：${program_mute:-<读不到>}（脚本默认**不**解除静音）"
    printf '       提示：rt-host 每次启动都按 KHAEN_START_MUTED=1 fail-closed 静音（安全设计），\n'
    printf '             T42 看门狗会按 model.json 里用户的持久意图恢复；若用户期望出声而这里仍是 true：\n'
    printf '             - 确认在出声窗口并已获许可后，加 --unmute 重跑本脚本，或人工执行：\n'
    printf '               ssh %s %s\n' "${SSH_TARGET}" "${DEVICE_ROOT}/current/bin/khaen volume unmute"
    printf '             - 解除静音是出声前置动作（工作区 AGENTS §5.1），所以脚本默认不做。\n'
  fi
}

# ============================================================================
# 步骤 9：部署门禁（verify-deploy.sh，必须 PASS）
# ============================================================================
run_gate() {
  stage "部署门禁：verify-deploy.sh（要求 PASS）"
  local tar="${ARTIFACT_DIR}/${TAR_NAME}" rc=0 gate_log
  local -a gate_args=(--ssh "${SSH_TARGET}" --base-url "${BASE_URL}" --expect "${TARGET_VERSION}" --release "${tar}")

  if (( DRY_RUN )); then
    printf '  [DRY-RUN]   bash %s %s\n' "${GATE_SCRIPT}" "$(show_cmd "${gate_args[@]}")"
    printf '  [DRY-RUN]   # 退出码必须是 0（PASS）；1=有 FAIL（部署没完成），2=门禁自己的参数/依赖问题\n'
    printf '  [DRY-RUN]   # 凭据走环境变量 %s（不落盘、不进 argv）\n' "${PASSWORD_VAR}"
    return 0
  fi

  if [[ ! -f "${GATE_SCRIPT}" ]]; then
    die_step "找不到门禁脚本：${GATE_SCRIPT}" \
      "门禁不许跳过（D-042）：本仓库应带 deploy/verify-deploy.sh（发布件里也有）" \
      "从发布件取：tar -xzf ${tar} -C /tmp 然后用里面的 deploy/verify-deploy.sh"
  fi

  gate_log="${WORK_DIR}/gate.log"
  printf '       $ %s\n' "$(show_cmd bash "${GATE_SCRIPT}" "${gate_args[@]}")"
  bash "${GATE_SCRIPT}" "${gate_args[@]}" 2>&1 | tee "${gate_log}"
  rc=${PIPESTATUS[0]}
  GATE_PASS_N="$(grep -c '^\[PASS\]' "${gate_log}" 2>/dev/null || true)"
  GATE_SKIP_N="$(grep -c '^\[SKIP\]' "${gate_log}" 2>/dev/null || true)"
  GATE_FAIL_N="$(grep -c '^\[FAIL\]' "${gate_log}" 2>/dev/null || true)"
  note "门禁计数：PASS ${GATE_PASS_N} / SKIP ${GATE_SKIP_N} / FAIL ${GATE_FAIL_N}（退出码 ${rc}）"

  case "${rc}" in
    0) ;;
    2) die_pre "门禁自己报「参数/依赖/前置问题」（退出码 2）：不是设备问题" \
         "按上面 ERROR 行修（缺 --expect/--release、缺 curl/ssh、发布件读不出来）" \
         "修好后重跑：${RE_RUN_HINT}（第 8 步幂等：设备已是该版本就只重启并复核）" ;;
    *) die_step "门禁未 PASS（退出码 ${rc}；PASS ${GATE_PASS_N} / SKIP ${GATE_SKIP_N} / FAIL ${GATE_FAIL_N}）" \
         "按上面 [FAIL] 行逐条处理；门禁红了＝部署没完成（D-042），不许 || true 吞掉" \
         "SKIP 不是通过：${GATE_SKIP_N} 项 SKIP 必须逐条写进交接报告（正式发布建议人工复核 --strict-skips）" \
         "修好后重跑：${RE_RUN_HINT}" ;;
  esac
  pass "门禁 PASS（PASS ${GATE_PASS_N} / SKIP ${GATE_SKIP_N} / FAIL ${GATE_FAIL_N}）"
}

# ============================================================================
# 步骤 10：总结（一行）
# ============================================================================
summarize() {
  stage "总结"
  local line skip_txt="" exe_txt
  if [[ "${GATE_SKIP_N:-0}" != "0" ]]; then skip_txt="（SKIP ${GATE_SKIP_N}，必须写进交接）"; fi
  exe_txt="${RUNNING_EXE:-<dry-run: ${DEVICE_ROOT}/releases/${TARGET_VERSION}/bin/khaen-rt-host>}"
  line="khaen ${TARGET_VERSION} · tag ${TAG} · CI run ci=${CI_RUN_ID:-<dry-run>} release=${RELEASE_RUN_ID:-<dry-run>} · 门禁 PASS ${GATE_PASS_N:-0}${skip_txt} · 设备 exe ${exe_txt}"
  if (( DRY_RUN )); then
    printf '  [DRY-RUN] 真跑最后会打印这一行：\n'
    printf '  [DRY-RUN]   %s\n' "${line}"
    printf '\n[DRY-RUN] 计划已打印完毕：**没有**执行任何写操作（未改文件、未 commit/tag/push、未联网、未连设备）。\n'
    return 0
  fi
  printf '\n%s\n' "${line}"
  printf '后续（不在本脚本范围，D-042 第 3 段）：\n'
  printf '  cd e2e && BASE_URL=%s npm run test:device    # 浏览器侧 device-smoke\n' "${BASE_URL}"
  printf '  （它会真的用鼠标点页面；没有凭据时 5 条用例全 skip = 没验收，不是通过）\n'
}

# ============================================================================
# 参数解析
# ============================================================================
parse_args() {
  local -a expanded=()
  local arg
  for arg in "$@"; do
    case "${arg}" in
      --*=*) expanded+=("${arg%%=*}" "${arg#*=}") ;;
      *) expanded+=("${arg}") ;;
    esac
  done
  set -- ${expanded[@]+"${expanded[@]}"}

  while (( $# > 0 )); do
    case "$1" in
      --version)  [[ $# -ge 2 ]] || { printf 'ERROR: --version 缺少值\n' >&2; return 2; }; VERSION_ARG="$(norm_version "$2")"; shift 2 ;;
      --bump)     [[ $# -ge 2 ]] || { printf 'ERROR: --bump 缺少值\n' >&2; return 2; }; BUMP_KIND="$2"; shift 2 ;;
      --notes)    [[ $# -ge 2 ]] || { printf 'ERROR: --notes 缺少值\n' >&2; return 2; }; NOTES_FILE="$2"; shift 2 ;;
      --tag)      [[ $# -ge 2 ]] || { printf 'ERROR: --tag 缺少值\n' >&2; return 2; }; TAG_ARG="$2"; shift 2 ;;
      --ssh)      [[ $# -ge 2 ]] || { printf 'ERROR: --ssh 缺少值\n' >&2; return 2; }; SSH_TARGET="$2"; shift 2 ;;
      --base-url) [[ $# -ge 2 ]] || { printf 'ERROR: --base-url 缺少值\n' >&2; return 2; }; BASE_URL="${2%/}"; shift 2 ;;
      --arch)     [[ $# -ge 2 ]] || { printf 'ERROR: --arch 缺少值\n' >&2; return 2; }; ARCH="$2"; shift 2 ;;
      --device-root) [[ $# -ge 2 ]] || { printf 'ERROR: --device-root 缺少值\n' >&2; return 2; }; DEVICE_ROOT="${2%/}"; shift 2 ;;
      --remote-tmp)  [[ $# -ge 2 ]] || { printf 'ERROR: --remote-tmp 缺少值\n' >&2; return 2; }; REMOTE_TMP="${2%/}"; shift 2 ;;
      --unit)     [[ $# -ge 2 ]] || { printf 'ERROR: --unit 缺少值\n' >&2; return 2; }; RT_UNIT="$2"; shift 2 ;;
      --out-dir)  [[ $# -ge 2 ]] || { printf 'ERROR: --out-dir 缺少值\n' >&2; return 2; }; OUT_DIR="${2%/}"; shift 2 ;;
      --wait-seconds) [[ $# -ge 2 ]] || { printf 'ERROR: --wait-seconds 缺少值\n' >&2; return 2; }; POST_RESTART_WAIT="$2"; shift 2 ;;
      --ci-timeout)   [[ $# -ge 2 ]] || { printf 'ERROR: --ci-timeout 缺少值\n' >&2; return 2; }; CI_TIMEOUT="$2"; shift 2 ;;
      --unmute)   UNMUTE=1; shift ;;
      --dry-run)  DRY_RUN=1; shift ;;
      --self-test) SELF_TEST=1; shift ;;
      --help|-h)  HELP=1; shift ;;
      *) printf 'ERROR: 未知参数：%s（--help 看用法）\n' "$1" >&2; return 2 ;;
    esac
  done

  (( HELP )) && return 0
  (( SELF_TEST )) && return 0

  if [[ -n "${VERSION_ARG}" && -n "${BUMP_KIND}" ]]; then
    printf 'ERROR: --version 与 --bump 只能给一个\n' >&2; return 2
  fi
  if [[ -z "${VERSION_ARG}" && -z "${BUMP_KIND}" ]]; then
    printf 'ERROR: 必须给 --version X.Y.Z 或 --bump patch|minor|major（--help 看用法）\n' >&2; return 2
  fi
  if [[ -n "${VERSION_ARG}" ]] && ! is_semver "${VERSION_ARG}"; then
    printf 'ERROR: --version 必须是 X.Y.Z（不带 v）：%s\n' "${VERSION_ARG}" >&2; return 2
  fi
  if [[ -n "${BUMP_KIND}" ]]; then
    case "${BUMP_KIND}" in
      patch|minor|major) ;;
      *) printf 'ERROR: --bump 只接受 patch|minor|major：%s\n' "${BUMP_KIND}" >&2; return 2 ;;
    esac
  fi
  if [[ -n "${NOTES_FILE}" && ! -r "${NOTES_FILE}" ]]; then
    printf 'ERROR: --notes 文件不可读：%s\n' "${NOTES_FILE}" >&2; return 2
  fi
  case "${ARCH}" in
    x86_64|aarch64) ;;
    *) printf 'ERROR: --arch 只接受 x86_64|aarch64：%s\n' "${ARCH}" >&2; return 2 ;;
  esac
  case "${BASE_URL}" in
    http://*|https://*) ;;
    *) printf 'ERROR: --base-url 必须是 http(s):// 开头：%s\n' "${BASE_URL}" >&2; return 2 ;;
  esac
  printf '%s' "${CI_TIMEOUT}" | grep -Eq '^[1-9][0-9]*$' || { printf 'ERROR: --ci-timeout 必须是正整数秒：%s\n' "${CI_TIMEOUT}" >&2; return 2; }
  printf '%s' "${POST_RESTART_WAIT}" | grep -Eq '^[0-9]+$' || { printf 'ERROR: --wait-seconds 必须是非负整数：%s\n' "${POST_RESTART_WAIT}" >&2; return 2; }
  return 0
}

# ============================================================================
# 自检（--self-test：不联网、不连设备、不写仓库文件）
# ============================================================================
self_test() {
  printf '\n==> SELF-TEST：纯函数与设备脚本形状（不联网 / 不连设备 / 不写仓库文件）\n'
  local total=0 failures=0
  st_ok() { total=$((total + 1)); printf '[PASS] %s\n' "$*"; }
  st_bad() { total=$((total + 1)); failures=$((failures + 1)); printf '[FAIL] %s\n' "$*"; }
  eq() { if [[ "$2" == "$3" ]]; then st_ok "$1 = $3"; else st_bad "$1：期望 [$3] 实得 [$2]"; fi; }

  eq 'norm_version v0.2.26' "$(norm_version 'v0.2.26')" '0.2.26'
  eq 'norm_version 带空格' "$(norm_version ' 0.2.26 ')" '0.2.26'
  if is_semver '0.2.26'; then st_ok 'is_semver 0.2.26'; else st_bad 'is_semver 误判 0.2.26'; fi
  if is_semver 'v0.2.26'; then st_bad 'is_semver 放过了带 v 的版本'; else st_ok 'is_semver 拒 v0.2.26'; fi
  if is_semver '0.2'; then st_bad 'is_semver 放过了 0.2'; else st_ok 'is_semver 拒 0.2'; fi

  eq 'semver_cmp 相等' "$(semver_cmp '0.2.26' '0.2.26')" '0'
  eq '默认 CI 超时 60 分钟（实测 43m30s 的回归）' "${CI_TIMEOUT}" '3600'
  eq 'semver_cmp 大于' "$(semver_cmp '0.2.27' '0.2.26')" '1'
  eq 'semver_cmp 小于' "$(semver_cmp '0.2.25' '0.2.26')" '-1'
  eq 'semver_cmp minor 进位' "$(semver_cmp '0.3.0' '0.2.99')" '1'
  eq 'semver_cmp major 优先' "$(semver_cmp '1.0.0' '0.99.99')" '1'
  eq 'semver_cmp 补零' "$(semver_cmp '0.2.9' '0.2.10')" '-1'
  eq 'bump patch' "$(bump_version '0.2.26' patch)" '0.2.27'
  eq 'bump minor' "$(bump_version '0.2.26' minor)" '0.3.0'
  eq 'bump major' "$(bump_version '0.2.26' major)" '1.0.0'
  eq 'bump patch 9->10' "$(bump_version '0.2.9' patch)" '0.2.10'
  if bump_version '0.2.26' 'weird' >/dev/null 2>&1; then st_bad 'bump_version 接受了非法 kind'; else st_ok 'bump_version 拒非法 kind'; fi

  # Cargo.toml 版本行的定位与单行替换（用临时副本，不碰仓库文件）
  # webui/dist 新鲜度：临时目录里验证「源码比 dist 新」判据（不碰仓库 dist）。
  local stale_root="${WORK_DIR}/stale-fixture"
  mkdir -p "${stale_root}/webui/src/views" "${stale_root}/webui/dist/assets"
  : > "${stale_root}/webui/src/views/A.vue"
  : > "${stale_root}/webui/dist/index.html"
  touch -t 202601010000 "${stale_root}/webui/src/views/A.vue"
  touch -t 202601010001 "${stale_root}/webui/dist/index.html"
  eq 'dist 比前端源码新 -> 不判旧' "$(webui_dist_stale_files "${stale_root}")" ''
  touch -t 202601020000 "${stale_root}/webui/src/views/A.vue"
  eq '前端源码比 dist 新 -> 判旧并指出该文件' "$(webui_dist_stale_files "${stale_root}")" "${stale_root}/webui/src/views/A.vue"
  eq '没有 webui/src 的夹具 -> 不判旧' "$(webui_dist_stale_files "${stale_root}/no-such-repo")" ''
  rm -rf "${stale_root}"

  local tmpdir cargo dlines ds o_install o_restart o_exe log tsv
  tmpdir="$(mktemp -d)"
  cargo="${tmpdir}/Cargo.toml"
  {
    printf '[workspace]\nmembers = []\n\n'
    printf '[workspace.package]\nversion = "0.2.26"\nedition = "2021"\nrust-version = "1.87"\n\n'
    printf '[profile.release]\nlto = "thin"\n'
  } > "${cargo}"
  cp "${cargo}" "${tmpdir}/orig.toml"
  eq 'workspace_version_in 读 [workspace.package].version' "$(workspace_version_in "${cargo}")" '0.2.26'
  if set_workspace_version_in "${cargo}" '0.2.27'; then
    st_ok 'set_workspace_version_in 成功'
    eq '改后版本' "$(workspace_version_in "${cargo}")" '0.2.27'
    if grep -q '^rust-version = "1.87"$' "${cargo}"; then st_ok 'rust-version 没被误改'; else st_bad 'rust-version 被误改（awk 段范围写错了）'; fi
    dlines="$(diff -U0 "${tmpdir}/orig.toml" "${cargo}" 2>/dev/null | grep -cE '^[+-][^+-]' || true)"
    eq 'Cargo.toml 只改 version 一行（+/- 2 行）' "${dlines}" '2'
  else
    st_bad 'set_workspace_version_in 失败'
  fi
  # CRLF 检出（Windows 且 core.autocrlf=false 时，仓库里的 Cargo.toml 本身就是 CRLF）：
  # 2026-12-13 实跑踩到——awk 默认把整份写成 LF，「只改一行」的复核于是判成 50 行全变、步骤 3
  # 直接失败。这里锁住两件事：行尾原样保留、单行替换照样通过。
  {
    printf '[workspace]\r\nmembers = []\r\n\r\n'
    printf '[workspace.package]\r\nversion = "0.2.26"\r\nedition = "2021"\r\n'
  } > "${tmpdir}/crlf.toml"
  cp "${tmpdir}/crlf.toml" "${tmpdir}/crlf-orig.toml"
  if set_workspace_version_in "${tmpdir}/crlf.toml" '0.2.27'; then
    st_ok 'set_workspace_version_in 对 CRLF 文件成功'
    eq 'CRLF 改后版本' "$(workspace_version_in "${tmpdir}/crlf.toml")" '0.2.27'
    dlines="$(diff -U0 "${tmpdir}/crlf-orig.toml" "${tmpdir}/crlf.toml" 2>/dev/null | grep -cE '^[+-][^+-]' || true)"
    eq 'CRLF 文件也只改 version 一行' "${dlines}" '2'
    if [[ "$(tr -cd '\r' < "${tmpdir}/crlf.toml" | wc -c | tr -d ' ')" == "$(tr -cd '\r' < "${tmpdir}/crlf-orig.toml" | wc -c | tr -d ' ')" ]]; then
      st_ok 'CRLF 行尾数量未变（没被整份转成 LF）'
    else
      st_bad 'CRLF 行尾被改（整份转 LF）'
    fi
  else
    st_bad 'set_workspace_version_in 对 CRLF 文件失败'
  fi
  printf '[workspace]\nmembers = []\n' > "${tmpdir}/noversion.toml"
  if workspace_version_in "${tmpdir}/noversion.toml" >/dev/null 2>&1; then
    st_bad 'workspace_version_in 对缺 version 的文件没有报错'
  else
    st_ok 'workspace_version_in 缺 version 时返回非 0'
  fi
  rm -rf "${tmpdir}"

  # 工作树允许清单：明确例外静默、旧发布件 WARN、其它阻断
  eq 'dirty: metrics.py 例外' "$(dirty_verdict 'tools/khaen_lab/metrics.py')" 'ok'
  eq 'dirty: specs/ 例外' "$(dirty_verdict 'specs/')" 'ok'
  eq 'dirty: specs/x.md 例外' "$(dirty_verdict 'specs/x.md')" 'ok'
  eq 'dirty: 根目录旧发布件 WARN' "$(dirty_verdict 'khaen-0.2.26-linux-x86_64.tar.gz')" 'warn'
  eq 'dirty: 旧发布件 sha WARN' "$(dirty_verdict 'khaen-0.2.26-linux-x86_64.tar.gz.sha256')" 'warn'
  eq 'dirty: Cargo.toml 阻断' "$(dirty_verdict 'Cargo.toml')" 'block'
  eq 'dirty: crates 下源码阻断' "$(dirty_verdict 'crates/core/src/lib.rs')" 'block'
  eq 'dirty: 空路径阻断' "$(dirty_verdict '')" 'block'

  # 远程路径字符集
  if is_safe_remote_path 'khaen-0.2.27-linux-x86_64.tar.gz'; then st_ok 'safe: 发布件名'; else st_bad 'safe 误判发布件名'; fi
  if is_safe_remote_path '/opt/khaen'; then st_ok 'safe: /opt/khaen'; else st_bad 'safe 误判 /opt/khaen'; fi
  if is_safe_remote_path 'a b'; then st_bad 'safe 放过了空格'; else st_ok 'safe 拒空格'; fi
  if is_safe_remote_path '/tmp/x;rm'; then st_bad 'safe 放过了分号'; else st_ok 'safe 拒分号'; fi

  # gh run list 的 TSV 解析与结论判定
  tsv="$(printf '12345\tcompleted\tsuccess')"
  eq 'run_tsv_field id' "$(run_tsv_field "${tsv}" 1)" '12345'
  eq 'run_tsv_field status' "$(run_tsv_field "${tsv}" 2)" 'completed'
  eq 'run_tsv_field conclusion' "$(run_tsv_field "${tsv}" 3)" 'success'
  if conclusion_ok 'success'; then st_ok 'conclusion_ok success'; else st_bad 'conclusion_ok 误判 success'; fi
  if conclusion_ok 'failure'; then st_bad 'conclusion_ok 放过了 failure'; else st_ok 'conclusion_ok 拒 failure'; fi
  if conclusion_ok 'null'; then st_bad 'conclusion_ok 放过了 null'; else st_ok 'conclusion_ok 拒 null'; fi
  if conclusion_ok ''; then st_bad 'conclusion_ok 放过了空串'; else st_ok 'conclusion_ok 拒空串'; fi

  # 设备侧脚本：必须包含关键步骤与标记（顺序由 marker 决定，脚本改坏了这里就红）
  ds="$(build_device_script)"
  printf '%s' "${ds}" | grep -q '^set -euo pipefail$' && st_ok '设备脚本 set -euo pipefail' || st_bad '设备脚本缺 set -euo pipefail'
  printf '%s' "${ds}" | grep -q 'sha256sum -c' && st_ok '设备脚本含 sha256sum -c' || st_bad '设备脚本缺 sha256sum -c'
  printf '%s' "${ds}" | grep -q 'deploy/install.sh' && st_ok '设备脚本含 install.sh' || st_bad '设备脚本缺 install.sh'
  printf '%s' "${ds}" | grep -q 'systemctl restart "$UNIT"' && st_ok '设备脚本含 restart rt-host' || st_bad '设备脚本缺 restart'
  printf '%s' "${ds}" | grep -q 'sleep "$WAIT"' && st_ok '设备脚本含等待（restart 之后）' || st_bad '设备脚本缺 sleep'
  printf '%s' "${ds}" | grep -q 'readlink "/proc/$pid/exe"' && st_ok '设备脚本核 /proc/<pid>/exe' || st_bad '设备脚本没核 exe'
  printf '%s' "${ds}" | grep -q 'STEP_OK exe' && st_ok '设备脚本打印 STEP_OK exe' || st_bad '设备脚本缺 STEP_OK exe'
  printf '%s' "${ds}" | grep -q 'volume unmute' && st_ok '设备脚本含 --unmute 路径' || st_bad '设备脚本缺 unmute 路径'
  printf '%s' "${ds}" | grep -q 'if \[ "$UNMUTE" = "1" \]' && st_ok '设备脚本 unmute 受 UNMUTE=1 控制' || st_bad '设备脚本 unmute 没受开关控制'
  o_install="$(printf '%s\n' "${ds}" | grep -n "STEP_OK install'" | head -n 1 | cut -d: -f1)"
  o_restart="$(printf '%s\n' "${ds}" | grep -n "STEP_OK restart'" | head -n 1 | cut -d: -f1)"
  o_exe="$(printf '%s\n' "${ds}" | grep -n "STEP_OK exe'" | head -n 1 | cut -d: -f1)"
  if [[ -n "${o_install}" && -n "${o_restart}" && -n "${o_exe}" ]] && (( o_install < o_restart && o_restart < o_exe )); then
    st_ok "设备脚本顺序：install(${o_install}) < restart(${o_restart}) < exe(${o_exe})"
  else
    st_bad "设备脚本顺序错：install=${o_install} restart=${o_restart} exe=${o_exe}"
  fi

  # 设备日志解析（marker / KEY=VALUE）
  log="${WORK_DIR}/st-device.log"
  printf 'RUNNING_EXE=/opt/khaen/releases/0.2.27/bin/khaen-rt-host\nMUTE_JSON={"program_mute":true}\nSTEP_OK exe\n' > "${log}"
  if marker_present "${log}" exe; then st_ok 'marker_present 命中'; else st_bad 'marker_present 没命中'; fi
  if marker_present "${log}" install; then st_bad 'marker_present 误命中 install'; else st_ok 'marker_present 拒未出现的标记'; fi
  eq 'dev_value RUNNING_EXE' "$(dev_value "${log}" RUNNING_EXE)" '/opt/khaen/releases/0.2.27/bin/khaen-rt-host'
  eq 'dev_value MUTE_JSON' "$(dev_value "${log}" MUTE_JSON)" '{"program_mute":true}'
  eq 'dev_value 缺失字段 -> 空' "$(dev_value "${log}" NOPE)" ''
  eq 'program_mute 解析（true）' "$(printf '%s' '{"ok":true,"program_mute":true}' | sed -n 's/.*"program_mute"[[:space:]]*:[[:space:]]*\(true\|false\).*/\1/p' | tail -n 1)" 'true'

  printf '\n自检: %d 项断言，%d 项失败\n' "${total}" "${failures}"
  if (( failures > 0 )); then
    printf 'SELF-TEST: FAIL\n'
    return 1
  fi
  printf 'SELF-TEST: PASS（只验纯函数与设备脚本形状；编排/失败分支由 deploy/tests/release.test.sh 覆盖）\n'
  return 0
}

# ============================================================================
# 主流程
# ============================================================================
main() {
  local parsed=0 mode_text target_text mute_text cred_text
  parse_args "$@" || parsed=$?
  if (( parsed != 0 )); then
    printf '\n（--help 看用法）\n' >&2
    exit 2
  fi
  if (( HELP )); then usage; exit 0; fi

  WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/khaen-release.XXXXXX")" || { printf 'ERROR: mktemp 失败\n' >&2; exit 2; }
  if (( SELF_TEST )); then
    self_test
    exit $?
  fi

  mode_text="实跑"
  (( DRY_RUN )) && mode_text="DRY-RUN（只打印计划；不写文件、不联网、不连设备）"
  if [[ -n "${BUMP_KIND}" ]]; then
    target_text="--bump ${BUMP_KIND}（从 Cargo.toml 当前版本递增）"
  else
    target_text="版本 ${VERSION_ARG}"
  fi
  mute_text="默认不解除静音（只打印状态与提示）"
  (( UNMUTE )) && mute_text="**会**解除静音（--unmute）"
  if [[ -n "$(printenv "${PASSWORD_VAR}" 2>/dev/null || true)" ]]; then
    cred_text="已设置，不会被打印/落盘"
  else
    cred_text="未设置（门禁里依赖登录的项会 SKIP）"
  fi

  printf 'khaen 发版（一条命令）：deploy/release.sh\n'
  printf '  仓库:  %s\n' "${REPO_ROOT}"
  printf '  模式:  %s\n' "${mode_text}"
  printf '  目标:  %s\n' "${target_text}"
  printf '  设备:  %s（daemon %s，安装根 %s，unit %s）\n' "${SSH_TARGET}" "${BASE_URL}" "${DEVICE_ROOT}" "${RT_UNIT}"
  printf '  门禁:  %s\n' "${GATE_SCRIPT}"
  printf '  静音:  %s\n' "${mute_text}"
  printf '  凭据:  $%s（%s）\n' "${PASSWORD_VAR}" "${cred_text}"

  preflight
  check_before_bump
  set_version
  commit_and_tag
  push_branch_and_tag
  wait_for_ci
  download_release
  deploy_device
  run_gate
  summarize

  if (( DRY_RUN )); then
    printf '\n[DRY-RUN] 退出码 0（计划打印成功；真跑按上面 10 步执行，失败即停）\n'
  else
    printf '\n发版 + 部署 + 门禁全部完成（步骤 10/10）。\n'
  fi
  exit 0
}

main "$@"
