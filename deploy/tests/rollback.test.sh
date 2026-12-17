#!/usr/bin/env bash
# rollback.sh 行为回归测试：不连设备、不需要 root、不碰真 systemd。
#
# 钉住的契约（2026-12-17 N150 0.2.56→0.2.55 真机演练踩到）：
#   rollback.sh 切 current 之后，若 khaen-rt-host 正在运行，必须先重启它再重启 daemon；
#   否则 daemon 已是旧版本、数据面 rt-host 的 exe 还指向新 release（只查 daemon healthz 发现不了）。
#   rt-host 未运行时不自动启动（出声仍要时间窗与许可）。
#
# 怎么跑（工作站即可；Linux 与 Windows Git Bash 都行，都不需要 root）：
#   bash deploy/tests/rollback.test.sh
#   Windows：& 'C:\Program Files\Git\bin\bash.exe' deploy/tests/rollback.test.sh
# 退出码：0 = 全过；1 = 有断言失败；2 = 环境不满足。
#
# 做法：KHAEN_ROLLBACK_ROOT 指到临时目录，PATH 最前放假 systemctl（只记账）；
# 不验真 systemd 重启是否成功、不验设备上的 exe 切换（真机由 T404 F 演练覆盖）。
set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY_DIR="$(cd "${TEST_DIR}/.." && pwd)"
ROLLBACK_SH="${ROLLBACK_SH:-${DEPLOY_DIR}/rollback.sh}"

PASS=0
FAIL=0
ok()  { PASS=$((PASS + 1)); printf '[PASS] %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); printf '[FAIL] %s\n' "$*"; }
eq() {
  if [[ "$2" == "$3" ]]; then ok "$1 = $3"; else bad "$1：期望 [$2] 实得 [$3]"; fi
}
die() { printf 'ERROR: %s\n' "$*" >&2; exit 2; }

[[ -f "${ROLLBACK_SH}" ]] || die "找不到 rollback.sh：${ROLLBACK_SH}"
for tool in bash readlink ln mv mktemp; do
  command -v "${tool}" >/dev/null 2>&1 || die "缺少依赖：${tool}"
done

WORK="$(mktemp -d)" || die "mktemp 失败"
trap 'rm -rf "${WORK}"' EXIT

BIN="${WORK}/bin"
LOG="${WORK}/systemctl.log"
RT_ACTIVE="${WORK}/rt-active"
mkdir -p "${BIN}"
: > "${LOG}"
: > "${RT_ACTIVE}"

cat > "${BIN}/systemctl" <<'FAKE_SYSTEMCTL'
#!/usr/bin/env bash
set -u
printf '%s\n' "$*" >> "${FAKE_SYSTEMCTL_LOG:?}"
if [[ "${1:-}" == "is-active" ]]; then
  unit="${@: -1}"
  if [[ "${unit}" == *rt-host* ]]; then
    [[ "$(cat "${FAKE_RT_ACTIVE:?}" 2>/dev/null)" == "1" ]]
    exit $?
  fi
fi
exit 0
FAKE_SYSTEMCTL
chmod +x "${BIN}/systemctl"
export PATH="${BIN}:${PATH}"
export FAKE_SYSTEMCTL_LOG="${LOG}"
export FAKE_RT_ACTIVE="${RT_ACTIVE}"

ROOT="${WORK}/opt-khaen"
RELEASES="${ROOT}/releases"
CURRENT="${ROOT}/current"
mkdir -p "${RELEASES}/0.2.55" "${RELEASES}/0.2.56"
ln -s "${RELEASES}/0.2.56" "${CURRENT}"
if [[ ! -L "${CURRENT}" ]]; then
  echo "[SKIP] 本机 Git Bash 不能创建 symlink（Windows 需开发者模式/管理员）；CI Linux 跑完整用例"
  exit 0
fi
export KHAEN_ROLLBACK_ROOT="${ROOT}"

# 场景 1：rt-host 在跑 → 先 restart rt-host，再 restart daemon；不带参数回上一个版本。
printf '1\n' > "${RT_ACTIVE}"
: > "${LOG}"
bash "${ROLLBACK_SH}" >/dev/null 2>&1; rc=$?
eq "active 场景退出码" 0 "${rc}"
eq "回退到 0.2.55" "${RELEASES}/0.2.55" "$(readlink -f "${CURRENT}")"
lo="$(cat "${LOG}")"
rt_line="$(grep -n '^restart khaen-rt-host\.service$' "${LOG}" | head -n 1 | cut -d: -f1 || true)"
daemon_line="$(grep -n '^restart khaen-daemon\.service$' "${LOG}" | head -n 1 | cut -d: -f1 || true)"
if [[ -n "${rt_line}" && -n "${daemon_line}" && "${rt_line}" -lt "${daemon_line}" ]]; then
  ok "active 场景先 restart rt-host 再 restart daemon（行 ${rt_line} < ${daemon_line}）"
else
  bad "active 场景重启顺序不对：rt=${rt_line:-无} daemon=${daemon_line:-无} log=[${lo//$'\n'/; }]"
fi

# 场景 2：指定版本前滚；rt-host 未运行 → 不自动启动，只重启 daemon。
printf '0\n' > "${RT_ACTIVE}"
: > "${LOG}"
bash "${ROLLBACK_SH}" 0.2.56 >/dev/null 2>&1; rc=$?
eq "inactive 场景退出码" 0 "${rc}"
eq "前滚到 0.2.56" "${RELEASES}/0.2.56" "$(readlink -f "${CURRENT}")"
if grep -q '^restart khaen-rt-host\.service$' "${LOG}"; then
  bad "rt-host 未运行时不应重启/启动它"
else
  ok "rt-host 未运行时没有 restart/start rt-host"
fi
if grep -q '^restart khaen-daemon\.service$' "${LOG}"; then
  ok "inactive 场景仍重启 daemon"
else
  bad "inactive 场景缺少 daemon restart"
fi

# 场景 3：目标版本未安装 → 退出 1，current 与 systemctl 都不动。
: > "${LOG}"
bash "${ROLLBACK_SH}" 9.9.9 >/dev/null 2>&1; rc=$?
eq "不存在版本退出码" 1 "${rc}"
eq "失败时 current 不变" "${RELEASES}/0.2.56" "$(readlink -f "${CURRENT}")"
if [[ -s "${LOG}" ]]; then bad "失败路径不应调用 systemctl：$(cat "${LOG}")"; else ok "失败路径未调用 systemctl"; fi

printf '\nrollback.test: PASS=%d FAIL=%d\n' "${PASS}" "${FAIL}"
[[ "${FAIL}" -eq 0 ]]
