#!/usr/bin/env bash
# khaen 回滚：把 current 指回上一个 release 并重启服务。
#
# 用法：sudo ./rollback.sh [<version>]
#   不带参数：回到 releases/ 中按名字排序的上一个版本。
#   带参数：切到指定版本（必须已安装）。
set -euo pipefail

ROOT="${KHAEN_ROLLBACK_ROOT:-/opt/khaen}"
RELEASES="${ROOT}/releases"
CURRENT="${ROOT}/current"
UNIT="${KHAEN_ROLLBACK_DAEMON_UNIT:-khaen-daemon.service}"
RT_UNIT="${KHAEN_ROLLBACK_RT_UNIT:-khaen-rt-host.service}"

CURRENT_TARGET="$(readlink -f "${CURRENT}" || true)"
[[ -n "${CURRENT_TARGET}" ]] || { echo "current symlink is missing; nothing to roll back from" >&2; exit 1; }
CURRENT_VERSION="$(basename "${CURRENT_TARGET}")"

if [[ $# -ge 1 ]]; then
  TARGET_VERSION="$1"
else
  TARGET_VERSION="$(ls -1 "${RELEASES}" | grep -v -x "${CURRENT_VERSION}" | sort -V | tail -n 1)"
fi
[[ -n "${TARGET_VERSION}" ]] || { echo "no other release installed" >&2; exit 1; }

TARGET_DIR="${RELEASES}/${TARGET_VERSION}"
[[ -d "${TARGET_DIR}" ]] || { echo "release not installed: ${TARGET_VERSION}" >&2; exit 1; }

echo "rollback ${CURRENT_VERSION} -> ${TARGET_VERSION}"
ln -sfn "${TARGET_DIR}" "${CURRENT}.tmp"
mv -Tf "${CURRENT}.tmp" "${CURRENT}"
# 数据面二进制也要跟着 current 切换：rt-host 在跑时重启它，否则实例仍跑切换前的版本
# （rollback 只重启 daemon 的话，/proc/<rt-host>/exe 还指向旧 release）。
# rt-host 未运行时不自动启动——出声需要窗口与明确许可。
if systemctl is-active --quiet "${RT_UNIT}"; then
  systemctl restart "${RT_UNIT}"
fi
systemctl restart "${UNIT}"
systemctl --no-pager --lines=5 status "${UNIT}" || true
echo "current -> ${CURRENT}"
