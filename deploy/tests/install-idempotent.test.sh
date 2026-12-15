#!/usr/bin/env bash
# khaen install.sh 幂等性回归测试：不连设备、不需要 root、不碰真 systemd。
#
# 钉住的行为（2026-12-13 N150 真机踩到）：deploy/verify-deploy.sh 报 FAIL「rt-host 没有开机自启
# （is-enabled=disabled）」。根因是 deploy/install.sh 在「release 已安装」时直接 exit，而
# systemctl enable 写在那之后——于是重装同版本（发布流程里最常见的动作）跑完后服务永远 disabled，
# 断电重启后数据面不启动。本测试要求：**同版本已安装 + 服务 disabled → 跑完必须 enabled**。
#
# 怎么跑（工作站即可；Linux 与 Windows Git Bash 都行，都不需要 root）：
#   bash deploy/tests/install-idempotent.test.sh
#   Windows：& 'C:\Program Files\Git\bin\bash.exe' deploy/tests/install-idempotent.test.sh
# 退出码：0 = 全过；1 = 有断言失败；2 = 环境不满足（缺 tar/install/sha256sum 或没有可用的 python3）。
#
# 复核「改前红、改后绿」（把任意一份 install.sh 指给测试跑）：
#   INSTALL_SH=/path/to/old/deploy/install.sh bash deploy/tests/install-idempotent.test.sh
#   旧脚本会在场景 2 的「早退路径把 rt-host 收敛成 enabled」判红。
#
# 做法与边界（为什么这样能测）：
#   - 落盘位置全部重定向到临时目录：KHAEN_INSTALL_ROOT / KHAEN_INSTALL_UNIT_DIR /
#     KHAEN_INSTALL_CONF_DIR / KHAEN_INSTALL_UDEV_DIR（install.sh 为此提供四个环境变量；生产部署
#     不设它们，默认就是 /opt/khaen、/etc/systemd/system、/etc/khaen、/etc/udev/rules.d）。
#     所以本测试不写 /opt、不写 /etc，也不会碰工作站上真实的 udev 规则。
#   - PATH 最前面放三个假命令，真 systemd 与真属主操作完全没被碰：
#       systemctl  只记账（daemon-reload/enable/is-enabled/start/restart…），enable 状态存临时文件；
#       chown      空实现（工作站上不是 root；Windows 的 chown 对 root:root 直接报 invalid user）；
#       python3    只在真 python3 不可用时指到 python（Windows Store 的 python3 是"去商店装"的占位器），
#                  install.sh 用它校验 manifest。
#   - 造一个**真发布件形状**的包（BUILD + manifest.json + bin/ 三可执行 + deploy/ 里的 unit 与 env
#     模板），让 install.sh 真跑，然后断言它到底做了什么。
#   - 本测试**不验**真 systemd 行为（enable 在设备上是否真的生效、断电重启后引擎是否真的自启）——
#     那要上设备，由 deploy/verify-deploy.sh 的 3b 项在真机上判（本任务报告里记为 NOT_RUN）。
set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY_DIR="$(cd "${TEST_DIR}/.." && pwd)"
INSTALL_SH="${INSTALL_SH:-${DEPLOY_DIR}/install.sh}"

PASS=0
FAIL=0
FAILED_NAMES=()
ok()  { PASS=$((PASS + 1)); printf '[PASS] %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); FAILED_NAMES+=("$*"); printf '[FAIL] %s\n' "$*"; }

# eq <名字> <期望> <实得>
eq() {
  if [[ "$2" == "$3" ]]; then
    ok "$1 = $3"
  else
    bad "$1：期望 [$2] 实得 [$3]"
  fi
}

section() { printf '\n==> %s\n' "$*"; }
note()    { printf '       %s\n' "$*"; }

die() { printf 'ERROR: %s\n' "$*" >&2; exit 2; }

# ---------------- 前置：依赖与安装脚本 ----------------
[[ -f "${INSTALL_SH}" ]] || die "找不到 install.sh：${INSTALL_SH}"
for tool in tar install sha256sum find mktemp; do
  command -v "${tool}" >/dev/null 2>&1 || die "缺少依赖：${tool}"
done

WORK="$(mktemp -d)" || die "mktemp 失败"
cleanup() {
  # release 目录在安装时被 chmod -R a-w（安装脚本的行为），清理前先把写权限还回来
  chmod -R u+rwX "${WORK}" 2>/dev/null || true
  rm -rf "${WORK}"
}
trap cleanup EXIT

BIN="${WORK}/bin"
SYSL="${WORK}/systemctl.log"
STATE="${WORK}/systemd-state"
UDAL="${WORK}/udevadm.log"
mkdir -p "${BIN}" "${STATE}"
: > "${SYSL}"
: > "${UDAL}"

# ---------------- 假 systemctl：只记账 ----------------
cat > "${BIN}/systemctl" <<'FAKE_SYSTEMCTL'
#!/usr/bin/env bash
# 假 systemctl：调用记到 $FAKE_SYSTEMCTL_LOG，unit 的 enable 状态存 $FAKE_SYSTEMCTL_STATE/<unit>.enabled。
# 真 systemd 完全不被调用——本测试在任何机器上都能跑。
set -u
: "${FAKE_SYSTEMCTL_LOG:?}"
: "${FAKE_SYSTEMCTL_STATE:?}"
printf '%s\n' "$*" >> "${FAKE_SYSTEMCTL_LOG}"
cmd="${1:-}"
shift || true
unit=""
for arg in "$@"; do
  case "${arg}" in
    -*) ;;
    *) unit="${arg}"; break ;;
  esac
done
state_file() { printf '%s/%s.enabled' "${FAKE_SYSTEMCTL_STATE}" "$1"; }
set_state()  { mkdir -p "${FAKE_SYSTEMCTL_STATE}"; printf '%s\n' "$2" > "$(state_file "$1")"; }
case "${cmd}" in
  enable)  set_state "${unit}" enabled;  exit 0 ;;
  disable) set_state "${unit}" disabled; exit 0 ;;
  is-enabled)
    s="$(cat "$(state_file "${unit}")" 2>/dev/null || true)"
    s="${s:-disabled}"
    printf '%s\n' "${s}"
    [[ "${s}" == "enabled" ]] && exit 0 || exit 1
    ;;
  *) exit 0 ;;  # daemon-reload / start / restart / stop / status / cat / show …
esac
FAKE_SYSTEMCTL

# ---------------- 假 chown：空实现 ----------------
cat > "${BIN}/chown" <<'FAKE_CHOWN'
#!/usr/bin/env bash
# 空实现：测试在工作站上跑、不是 root、也不验属主（属主是设备安装时的事；
# Windows Git Bash 的 chown 对 root:root 直接报 invalid user）。
exit 0
FAKE_CHOWN

chmod +x "${BIN}/systemctl" "${BIN}/chown"

# ---------------- 假 udevadm：只记账（legacy keeper 规则改名后 reload 用） ----------------
cat > "${BIN}/udevadm" <<'FAKE_UDEVADM'
#!/usr/bin/env bash
set -u
: "${FAKE_UDEVADM_LOG:?}"
printf '%s\n' "$*" >> "${FAKE_UDEVADM_LOG}"
exit 0
FAKE_UDEVADM
chmod +x "${BIN}/udevadm"

# Windows 的 python3 是 Store 占位器（跑起来只打印"去商店装 Python"）；install.sh 的 manifest 校验
# 用 python3，所以真不可用时指到 python。
if ! python3 -c 'import sys' >/dev/null 2>&1; then
  if command -v python >/dev/null 2>&1 && python -c 'import sys' >/dev/null 2>&1; then
    cat > "${BIN}/python3" <<'FAKE_PYTHON3'
#!/usr/bin/env bash
exec python "$@"
FAKE_PYTHON3
    chmod +x "${BIN}/python3"
    note "本机 python3 不可用，已用 python 顶替（仅测试内）"
  else
    die "既没有可用的 python3 也没有 python：install.sh 的 manifest 校验跑不了"
  fi
fi

export PATH="${BIN}:${PATH}"
export FAKE_SYSTEMCTL_LOG="${SYSL}"
export FAKE_SYSTEMCTL_STATE="${STATE}"
export FAKE_UDEVADM_LOG="${UDAL}"

# ---------------- 被测环境：重定向后的安装根 ----------------
ROOT="${WORK}/opt-khaen"
UNIT_DIR="${WORK}/etc-systemd-system"
CONF_DIR="${WORK}/etc-khaen"
UDEV_DIR="${WORK}/etc-udev"
mkdir -p "${UDEV_DIR}"
VERSION="0.2.19"
COMMIT="0123456789abcdef0123456789abcdef01234567"
TARGET="x86_64-unknown-linux-gnu"
PKG="khaen-${VERSION}-linux-x86_64"
ARCHIVE=""
LAST_RC=0
LAST_LOG=""

make_release() {
  local stage="${WORK}/pkg/${PKG}" exe
  rm -rf "${WORK}/pkg"
  mkdir -p "${stage}/bin" "${stage}/deploy"
  for exe in khaen khaen-daemon khaen-rt-host; do
    printf '#!/bin/sh\necho fake %s %s\n' "${exe}" "${VERSION}" > "${stage}/bin/${exe}"
    chmod 0755 "${stage}/bin/${exe}"
  done
  printf 'version: %s\ncommit: %s\ntarget: %s\n' "${VERSION}" "${COMMIT}" "${TARGET}" > "${stage}/BUILD"
  cp "${DEPLOY_DIR}/khaen-daemon.service" "${DEPLOY_DIR}/khaen-rt-host.service" \
     "${DEPLOY_DIR}/daemon.env.example" "${DEPLOY_DIR}/rt-host.env.example" "${stage}/deploy/"
  # 发布件里真的带 installer（install-and-verify 装机前会查 deploy/install.sh 在不在）
  cp "${INSTALL_SH}" "${stage}/deploy/install.sh"
  chmod 0755 "${stage}/deploy/install.sh"
  python3 - "${stage}" "${VERSION}" "${COMMIT}" "${TARGET}" <<'PY'
import hashlib, json, pathlib, sys
stage = pathlib.Path(sys.argv[1])
version, commit, target = sys.argv[2], sys.argv[3], sys.argv[4]
files = []
for path in sorted(stage.rglob("*")):
    if not path.is_file() or path.name == "manifest.json":
        continue
    data = path.read_bytes()
    files.append({
        "path": path.relative_to(stage).as_posix(),
        "bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    })
manifest = {
    "schema": "khaen-release/v1",
    "version": version,
    "commit": commit,
    "target": target,
    "files": files,
}
(stage / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
print("fake release manifest: %d files" % len(files))
PY
  ARCHIVE="${WORK}/${PKG}.tar.gz"
  tar -czf "${ARCHIVE}" -C "${WORK}/pkg" "${PKG}"
}

run_install() {
  LAST_LOG="${WORK}/install-$$-$RANDOM.log"
  : > "${SYSL}"   # 只保留本次运行的 systemctl 调用记录
  : > "${UDAL}"   # 只保留本次运行的 udevadm 调用记录
  KHAEN_INSTALL_ROOT="${ROOT}" \
  KHAEN_INSTALL_UNIT_DIR="${UNIT_DIR}" \
  KHAEN_INSTALL_CONF_DIR="${CONF_DIR}" \
  KHAEN_INSTALL_UDEV_DIR="${UDEV_DIR}" \
    bash "${INSTALL_SH}" "${ARCHIVE}" "$@" > "${LAST_LOG}" 2>&1
  LAST_RC=$?
}

show_log() { sed 's/^/       | /' "${LAST_LOG}"; }
syslog_matches() { grep -qE "$1" "${SYSL}" 2>/dev/null; }

assert_enabled() {   # <名字> <unit>
  local s
  s="$(cat "${STATE}/$2.enabled" 2>/dev/null || true)"
  s="$(printf '%s' "${s}" | tr -d '[:space:]')"
  eq "$1" "enabled" "${s:-<假 systemctl 里没有这个 unit 的记录>}"
}

assert_log_has() {   # <名字> <ERE>
  if syslog_matches "$2"; then
    ok "$1"
  else
    bad "$1（systemctl 调用日志里没有匹配 /$2/）"
  fi
}

assert_log_lacks() { # <名字> <ERE>
  if syslog_matches "$2"; then
    bad "$1（不该出现的 systemctl 调用：$(grep -E "$2" "${SYSL}" | head -n 3 | tr '\n' ';')）"
  else
    ok "$1"
  fi
}

assert_output_has() { # <名字> <ERE>
  if grep -qE "$2" "${LAST_LOG}" 2>/dev/null; then
    ok "$1"
  else
    bad "$1（install.sh 输出里没有匹配 /$2/）"
  fi
}

snapshot_release() { # 已安装 release 的文件数 + 内容摘要，供「拒绝覆盖」前后比对
  _count="$( cd "${ROOT}/releases/${VERSION}" && find . -type f | grep -c . )"
  _digest="$( cd "${ROOT}/releases/${VERSION}" && find . -type f -exec sha256sum {} + \
    | LC_ALL=C sort | sha256sum | cut -d' ' -f1 )"
}

print_summary() {
  printf '\n'
  printf '=========================================\n'
  if (( FAIL == 0 )); then
    printf 'TEST: PASS（%d 项断言全过）\n' "${PASS}"
    printf '范围：install.sh 的「安装后状态收敛」编排（新装 / 同版本已安装 / --no-restart / 幂等重跑）。\n'
    printf '不在范围：真 systemd 是否真的 enable、断电重启后数据面是否真的自启（要上设备，见任务报告 NOT_RUN）。\n'
    return 0
  fi
  printf 'TEST: FAIL（%d 项通过，%d 项失败）\n' "${PASS}" "${FAIL}"
  local name
  for name in ${FAILED_NAMES[@]+"${FAILED_NAMES[@]}"}; do
    printf '  - %s\n' "${name}"
  done
  return 1
}

# =====================================================================================
section "0/5 准备：造一个真发布件形状的包（${PKG}）"
make_release || die "造测试发布件失败"
ok "发布件：${ARCHIVE}"
note "被测脚本：${INSTALL_SH}"

# =====================================================================================
section "1/5 新装（没有已安装的 release）：解包 -> 切 current -> 收敛状态"
run_install
eq "1.1 新装退出码 0" "0" "${LAST_RC}"
if [[ -d "${ROOT}/releases/${VERSION}" ]]; then
  ok "1.2 release 目录就位：${ROOT}/releases/${VERSION}"
else
  bad "1.2 release 目录没有生成：${ROOT}/releases/${VERSION}"
fi
# current 的判据要照顾工作站：MSYS/Git Bash 在没有符号链接权限时会把 ln -s 退化成目录**拷贝**，
# 那里 readlink -f 只能读回自身。是符号链接就比目标，是拷贝就比内容——两种都必须指向同一份 release。
if [[ -n "$(readlink "${ROOT}/current" 2>/dev/null || true)" ]]; then
  eq "1.3 current 符号链接指向该 release" \
    "$(readlink -f "${ROOT}/releases/${VERSION}" 2>/dev/null || true)" \
    "$(readlink -f "${ROOT}/current" 2>/dev/null || true)"
else
  note "本机 ln -s 退化成目录拷贝（无符号链接权限），改验 current 里的二进制与该 release 一致"
  eq "1.3 current 里的 bin/khaen 与该 release 一致" \
    "$(sha256sum "${ROOT}/releases/${VERSION}/bin/khaen" | cut -d' ' -f1)" \
    "$(sha256sum "${ROOT}/current/bin/khaen" | cut -d' ' -f1)"
fi
assert_enabled "1.4 控制面 unit 开机自启（khaen-daemon）" "khaen-daemon.service"
assert_enabled "1.5 数据面 unit 开机自启（khaen-rt-host）" "khaen-rt-host.service"
if [[ -f "${UNIT_DIR}/khaen-daemon.service" ]]; then
  ok "1.6 unit 文件落到 UNIT_DIR"
else
  bad "1.6 unit 文件没落到 ${UNIT_DIR}"
fi
if [[ -f "${CONF_DIR}/daemon.env" ]]; then
  ok "1.7 /etc/khaen/daemon.env 由 example 补上"
else
  bad "1.7 缺少 ${CONF_DIR}/daemon.env"
fi
if [[ -f "${CONF_DIR}/rt-host.env" ]]; then
  ok "1.8 /etc/khaen/rt-host.env 由 example 补上"
else
  bad "1.8 缺少 ${CONF_DIR}/rt-host.env"
fi
# rt-host 只 enable、不 start：它独占 ALSA 设备，出声需要窗口与明确许可。
assert_log_lacks "1.9 没有 start/restart rt-host（只 enable，不抢 ALSA）" '^(start|restart|enable --now) khaen-rt-host'
assert_log_has "1.10 真的执行了 systemctl enable khaen-rt-host" '^enable khaen-rt-host\.service$'
if grep -q '^RuntimeDirectory=khaen$' "${UNIT_DIR}/khaen-rt-host.service" && \
   grep -q '^RuntimeDirectoryPreserve=yes$' "${UNIT_DIR}/khaen-rt-host.service"; then
  ok "1.11 rt-host unit 自带 RuntimeDirectory=khaen（/run tmpfs，重启后目录必须由 unit 创建）"
else
  bad "1.11 rt-host unit 缺 RuntimeDirectory=khaen / RuntimeDirectoryPreserve=yes"
fi
assert_log_lacks "1.12 没有 legacy keeper 时不动 keeper/udev" 'tspi-motu-48k-keeper'
if (( FAIL > 0 )); then note "install.sh 输出："; show_log; fi

# =====================================================================================
section "2/5 回归（本次修复）：同版本已安装 + 两个 unit 都 disabled -> 跑完必须 enabled"
# 现场状态：unit 被人手工 disable 过（或旧版脚本从没 enable 过）。
printf 'disabled\n' > "${STATE}/khaen-daemon.service.enabled"
printf 'disabled\n' > "${STATE}/khaen-rt-host.service.enabled"
eq "2.0 前置：rt-host 现在是 disabled" "disabled" "$(tr -d '[:space:]' < "${STATE}/khaen-rt-host.service.enabled")"
# 现场调过的 env 不许被重装冲掉
printf '# sentinel: 现场调过，重装不许覆盖\n' > "${CONF_DIR}/daemon.env"
# 快照：拒绝覆盖路径**不许**改动已安装的 release 目录
snapshot_release
release_count_before="${_count}"
release_digest_before="${_digest}"

run_install
eq "2.1 同版本重装退出码 1（refusing to overwrite，设计如此）" "1" "${LAST_RC}"
assert_enabled "2.2 早退路径把 khaen-rt-host 收敛成 enabled（改前这里是 disabled = 红）" "khaen-rt-host.service"
assert_enabled "2.3 早退路径把 khaen-daemon 也收敛成 enabled" "khaen-daemon.service"
assert_log_has "2.4 早退路径真的执行了 daemon-reload" '^daemon-reload$'
snapshot_release
eq "2.5 已安装 release 的文件数没变（不覆盖）" "${release_count_before}" "${_count}"
eq "2.6 已安装 release 的内容摘要没变（不覆盖）" "${release_digest_before}" "${_digest}"
assert_output_has "2.7 输出仍明确拒绝覆盖" 'refusing to overwrite'
assert_output_has "2.8 输出说明这次做了什么（already installed + 实测 enable 状态）" \
  'already installed; nothing unpacked; ensured unit enable state:.*khaen-rt-host\.service=enabled'
eq "2.9 已有 /etc/khaen/daemon.env 没被覆盖" \
  "# sentinel: 现场调过，重装不许覆盖" \
  "$(head -n 1 "${CONF_DIR}/daemon.env")"
assert_log_lacks "2.10 早退路径不重启控制面（二进制没换）" '^(start|restart) khaen-daemon'
if (( FAIL > 0 )); then note "install.sh 输出："; show_log; fi

# =====================================================================================
section "3/5 --no-restart 重装：状态收敛与 RESTART 开关无关"
printf 'disabled\n' > "${STATE}/khaen-daemon.service.enabled"
printf 'disabled\n' > "${STATE}/khaen-rt-host.service.enabled"
run_install --no-restart
eq "3.1 退出码 1（同版本拒绝覆盖）" "1" "${LAST_RC}"
assert_enabled "3.2 --no-restart 下 khaen-rt-host 仍被收敛成 enabled" "khaen-rt-host.service"
assert_enabled "3.3 --no-restart 下 khaen-daemon 也被收敛成 enabled" "khaen-daemon.service"
assert_log_lacks "3.4 --no-restart 下没有启动/重启任何 unit" '^(start|restart|enable --now) '
if (( FAIL > 0 )); then note "install.sh 输出："; show_log; fi

# =====================================================================================
section "4/5 已经 enabled 时再跑一次：仍然 enabled（幂等，不报错）"
run_install
eq "4.1 退出码 1（同版本拒绝覆盖）" "1" "${LAST_RC}"
assert_enabled "4.2 khaen-rt-host 仍 enabled" "khaen-rt-host.service"
assert_enabled "4.3 khaen-daemon 仍 enabled" "khaen-daemon.service"
# =====================================================================================
section "5/5 legacy v1 keeper 让位（2026-12-15 N150 重启实测）"
# 现场：v1 keeper 在 UNIT_DIR 里，udev 规则会在 MOTU USB add 时 restart 它；unit 的 Conflicts
# 让 rt-host 开机被跳过（journal 一行都没有，daemon 报 startup apply FAILED）。
# install.sh 必须：disable --now keeper service/timer、udev 规则改名（保留原文件）、reload 规则；
# tspi-motu-net 不动（MOTU CueMix 控制需要）。
printf '[Unit]\nDescription=fake legacy keeper\n' > "${UNIT_DIR}/tspi-motu-48k-keeper.service"
printf '[Unit]\nDescription=fake legacy keeper timer\n' > "${UNIT_DIR}/tspi-motu-48k-keeper.timer"
printf 'ACTION=="add", RUN+="/bin/systemctl --no-block restart tspi-motu-48k-keeper.service"\n' > "${UDEV_DIR}/95-tspi-motu-48k-keeper.rules"
printf 'ACTION=="add", RUN+="/bin/systemctl restart tspi-motu-net.service"\n' > "${UDEV_DIR}/96-tspi-motu-net.rules"
run_install
eq "5.1 退出码 1（同版本拒绝覆盖，但状态收敛照做）" "1" "${LAST_RC}"
if [[ -e "${UDEV_DIR}/95-tspi-motu-48k-keeper.rules.disabled-by-khaen" && ! -e "${UDEV_DIR}/95-tspi-motu-48k-keeper.rules" ]]; then
  ok "5.2 keeper udev 规则改名为 .disabled-by-khaen（原文件保留，可改回）"
else
  bad "5.2 keeper udev 规则没有改名（原文件应保留为 .disabled-by-khaen）"
fi
if [[ -e "${UDEV_DIR}/96-tspi-motu-net.rules" ]]; then
  ok "5.3 tspi-motu-net 的 udev 规则没被动（CueMix 控制要用）"
else
  bad "5.3 误动了 tspi-motu-net 的 udev 规则"
fi
assert_log_has "5.4 停用并 disable legacy keeper.service" '^disable --now tspi-motu-48k-keeper\.service$'
assert_log_has "5.5 停用并 disable legacy keeper.timer" '^disable --now tspi-motu-48k-keeper\.timer$'
if grep -qx 'control --reload-rules' "${UDAL}" 2>/dev/null; then
  ok "5.6 改了 udev 规则后执行 udevadm control --reload-rules"
else
  bad "5.6 没有执行 udevadm control --reload-rules"
fi
assert_enabled "5.7 keeper 让位不妨碍 rt-host 继续 enabled" "khaen-rt-host.service"
if (( FAIL > 0 )); then note "install.sh 输出："; show_log; fi

print_summary
exit $?
