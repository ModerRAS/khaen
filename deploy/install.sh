#!/usr/bin/env bash
# khaen 发布安装脚本：校验 manifest -> 解包到 releases/<version> -> 原子切换 current -> 重启服务。
#
# 用法：sudo ./install.sh <发布的 tar.gz 路径> [--no-restart]
# 约定：/opt/khaen/releases/<version>/ 只读存放，/opt/khaen/current 是指向它的符号链接；
#       任何失败都在切换前中止，设备上不留半成品。
#
# 幂等（2026-12-13 N150 真机踩到）：重装同版本 / 重跑本脚本时**不覆盖**已安装的 release 目录
# （安全语义见 docs/DEPLOY-GATE.md），但退出前必须把「与解包无关」的安装后状态收敛掉——unit 文件、
# daemon-reload、两个 unit 的 enable、/etc/khaen 的 env 模板，见 converge_installed_state()。
# 为什么：原来 enable 写在「已安装则退出」之后，于是重装同版本后 khaen-rt-host 永远是 disabled，
# 断电重启后数据面不启动、用户听不到声音（deploy/verify-deploy.sh 报 FAIL「rt-host 没有开机自启」）。
set -euo pipefail

# 落盘位置。默认值就是生产路径；三个 khaen_install_* 变量只为 deploy/tests/install-idempotent.test.sh
# 存在：测试要在**工作站**上（非 root、不必是 Linux）把整条安装流程真跑一遍，路径不可注入就测不了。
# 生产部署永远不设它们（设了也只是把安装根换到别处，不存在"靠环境变量绕过校验"的口子）。
ROOT="${KHAEN_INSTALL_ROOT:-/opt/khaen}"
RELEASES="${ROOT}/releases"
CURRENT="${ROOT}/current"
UNIT="khaen-daemon.service"
UNIT_RT="khaen-rt-host.service"
UNIT_DIR="${KHAEN_INSTALL_UNIT_DIR:-/etc/systemd/system}"
CONF_DIR="${KHAEN_INSTALL_CONF_DIR:-/etc/khaen}"
# legacy v1 keeper 的 udev 规则目录（只用于把 tspi-motu-48k-keeper 的规则改名让位；测试重定向用）。
UDEV_DIR="${KHAEN_INSTALL_UDEV_DIR:-/etc/udev/rules.d}"

ARCHIVE="${1:-}"
RESTART=1
shift || true
for arg in "$@"; do
  case "${arg}" in
    --no-restart) RESTART=0 ;;
    *) echo "unknown argument: ${arg}" >&2; exit 2 ;;
  esac
done

if [[ -z "${ARCHIVE}" || ! -f "${ARCHIVE}" ]]; then
  echo "usage: $0 <khaen-<version>-linux-x86_64.tar.gz> [--no-restart]" >&2
  exit 2
fi

# ---------------- 安装后的状态收敛（新装 与「同版本已安装」两条路径都跑） ----------------
#
# 为什么单独抽成函数（2026-12-13 N150 真机踩到）：
#   本脚本对已存在的 release 目录拒绝覆盖（安全语义不变，见 docs/DEPLOY-GATE.md）。而原来的
#   `systemctl enable` 写在那个早退点**之后**：于是「重装同版本 / 重跑安装脚本」——发布流程里最常见的
#   动作——跑完后 khaen-rt-host 永远是 disabled。现象是网页能开、设备在线，但断电重启后数据面不启动，
#   用户听到的是静音。现场证据：deploy/verify-deploy.sh 判 FAIL「rt-host 没有开机自启
#   （is-enabled=disabled）」；手工 systemctl enable 之后 is-enabled=enabled。
#   修法：把「不依赖解包」的安装后动作抽成本函数，两条路径在退出前都跑一次（早退路径不写 release 目录）。
#
# 做什么（全部幂等；只**读** release 目录，不写它）：
#   1. unit 文件就位：从 release 的 deploy/ 取。内容相同也照装一遍（install 幂等，mode 也一致）。
#      发布件不带 unit 的旧版本跳过——不能 enable 一个不存在的 unit。
#   2. systemctl daemon-reload：unit 内容换过就必须重载，否则 is-enabled / 运行态会跟文件对不上。
#   3. enable 两个 unit（开机自启）。为什么必须 enable（T47，2026-12-13 用户实测）：家用产品断电/
#      重启后引擎必须自己起来；只装不启用时重启后只有控制面在跑，数据面永远不启动，只能人工救。
#      但 rt-host **只 enable、不 start**：它独占 ALSA 设备，出声需要窗口与明确许可。控制面也不在这里
#      启动——重启留在调用方，受 --no-restart 控制。
#   4. /etc/khaen/*.env 缺失时用 release 里的 example 补上；已有的**一律不覆盖**（现场调过的不能冲掉）。
#   5. legacy v1 keeper 让位（2026-12-15 N150 重启实测）：停用并 disable legacy keeper 的
#      service/timer，把它的 udev 规则改名为 *.disabled-by-khaen（保留原文件，可改回），
#      再 udevadm control --reload-rules。原因：unit 的 Conflicts 只在 keeper 正在运行时挡住
#      rt-host；v1 的 udev 规则在 MOTU USB add 时 `systemctl --no-block restart
#      tspi-motu-48k-keeper.service`，开机时 keeper 先起，rt-host 就被 Conflicts 跳过（journal 里
#      可能一行都没有），daemon 报 startup apply FAILED。只动名字带 tspi-motu-48k-keeper 的
#      规则；tspi-motu-net.service 不动（MOTU CueMix 控制需要）。找不到 legacy 文件时什么都不做。
# 不做什么：不写 release 目录、不动 current 符号链接（拒绝覆盖路径**不切换版本**，换版用 rollback.sh）、
#   不重启任何进程。
#
# CONVERGE_ENABLE_STATE：收敛后用 systemctl is-enabled **回读**的实测状态
# （形如 "khaen-daemon.service=enabled khaen-rt-host.service=enabled"），调用方在结论行里复述。
# 为什么不只说"我执行过 enable"：is-enabled 的取值还有 enabled-runtime（只到本次关机）、masked、static，
# 只有回读才是证据——verify-deploy.sh 的判据同样只认 enabled。
CONVERGE_ENABLE_STATE=""
converge_installed_state() {
  local release_dir="$1"
  local unit state installed="" unit_dir_ready=0 pair example target
  local legacy_unit legacy_rule moved=0

  CONVERGE_ENABLE_STATE=""

  # 1. unit 文件（installed 是我们自己拼的 unit 名单：只有两个常量名，不需要数组）
  for unit in "${UNIT}" "${UNIT_RT}"; do
    if [[ ! -f "${release_dir}/deploy/${unit}" ]]; then
      echo "    note: ${release_dir}/deploy/${unit} 不存在，跳过这个 unit（这个发布件不带它）"
      continue
    fi
    if (( unit_dir_ready == 0 )); then
      install -d -m 0755 "${UNIT_DIR}"
      unit_dir_ready=1
    fi
    install -m 0644 "${release_dir}/deploy/${unit}" "${UNIT_DIR}/${unit}"
    installed="${installed} ${unit}"
    echo "    unit file: ${UNIT_DIR}/${unit}"
  done

  # 2. 重载 + 3. enable 并回读状态
  if [[ -n "${installed}" ]]; then
    systemctl daemon-reload
    echo "    systemctl daemon-reload"
    # shellcheck disable=SC2086  # installed 由本函数用两个常量 unit 名拼成，这里的拆分是故意的
    for unit in ${installed}; do
      if ! systemctl enable "${unit}"; then
        echo "ERROR: systemctl enable ${unit} 失败（unit 被 mask 或文件损坏？）——开机自启没有收敛" >&2
        return 1
      fi
      state="$(systemctl is-enabled "${unit}" 2>/dev/null || true)"
      state="${state//[[:space:]]/}"
      CONVERGE_ENABLE_STATE="${CONVERGE_ENABLE_STATE}${CONVERGE_ENABLE_STATE:+ }${unit}=${state:-unknown}"
    done
  fi

  # 4. 配置模板：只补缺失的，已有的一律不覆盖
  install -d -m 0755 "${CONF_DIR}"
  for pair in "daemon.env.example:daemon.env" "rt-host.env.example:rt-host.env"; do
    example="${pair%%:*}"
    target="${pair##*:}"
    if [[ -f "${release_dir}/deploy/${example}" && ! -e "${CONF_DIR}/${target}" ]]; then
      install -m 0640 "${release_dir}/deploy/${example}" "${CONF_DIR}/${target}"
      echo "    installed ${CONF_DIR}/${target} from example; edit before starting"
    fi
  done

  # 5. legacy v1 keeper 让位（见函数头注释）
  for legacy_unit in tspi-motu-48k-keeper.service tspi-motu-48k-keeper.timer; do
    if [[ -e "${UNIT_DIR}/${legacy_unit}" ]]; then
      systemctl disable --now "${legacy_unit}" >/dev/null 2>&1 || true
      echo "    legacy keeper neutralized: systemctl disable --now ${legacy_unit}（恢复 v1：systemctl enable --now ${legacy_unit}）"
    fi
  done
  shopt -s nullglob
  for legacy_rule in "${UDEV_DIR}"/*tspi-motu-48k-keeper*.rules; do
    [[ -e "${legacy_rule}" ]] || continue
    mv "${legacy_rule}" "${legacy_rule}.disabled-by-khaen"
    moved=1
    echo "    legacy keeper udev rule moved aside: ${legacy_rule} -> ${legacy_rule}.disabled-by-khaen"
  done
  shopt -u nullglob
  if (( moved == 1 )) && command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    echo "    udevadm control --reload-rules"
  fi

  echo "    unit enable state: ${CONVERGE_ENABLE_STATE:-<这个 release 不带 unit>}"
}

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

echo "==> verify archive checksum (if provided)"
if [[ -f "${ARCHIVE}.sha256" ]]; then
  ( cd "$(dirname "${ARCHIVE}")" && sha256sum -c "$(basename "${ARCHIVE}.sha256")" )
fi

echo "==> unpack"
tar -xzf "${ARCHIVE}" -C "${WORK}"
STAGE="$(find "${WORK}" -maxdepth 1 -mindepth 1 -type d | head -n 1)"
[[ -n "${STAGE}" ]] || { echo "archive has no top-level directory" >&2; exit 1; }

echo "==> verify manifest"
python3 - "${STAGE}" <<'PY'
import hashlib, json, pathlib, sys
stage = pathlib.Path(sys.argv[1])
manifest = json.loads((stage / "manifest.json").read_text())
if manifest.get("schema") != "khaen-release/v1":
    sys.exit("unexpected manifest schema: %r" % manifest.get("schema"))
for entry in manifest["files"]:
    target = stage / entry["path"]
    if not target.is_file():
        sys.exit("missing file: %s" % entry["path"])
    digest = hashlib.sha256(target.read_bytes()).hexdigest()
    if digest != entry["sha256"]:
        sys.exit("checksum mismatch: %s" % entry["path"])
print("manifest ok: version=%s commit=%s files=%d" % (manifest["version"], manifest["commit"][:12], len(manifest["files"])))
PY

echo "==> verify release ships exactly three executables (khaen / khaen-daemon / khaen-rt-host)"
python3 - "${STAGE}" <<'PY'
import pathlib, sys
stage = pathlib.Path(sys.argv[1])
bindir = stage / "bin"
allowed = {"khaen", "khaen-daemon", "khaen-rt-host"}
if not bindir.is_dir():
    sys.exit("release has no bin/ directory: %s" % bindir)
names = {entry.name for entry in bindir.iterdir() if entry.is_file()}
missing = sorted(allowed - names)
extra = sorted(names - allowed)
if missing:
    sys.exit("release is missing executables: %s" % ", ".join(missing))
if extra:
    sys.exit(
        "release contains non-product executables: %s（发布件只允许 %s；研发期工具走 khaen dev，不分发）"
        % (", ".join(extra), ", ".join(sorted(allowed)))
    )
print("release executables ok: %s" % ", ".join(sorted(names)))
PY

echo "==> verify version consistency (package dir / manifest / BUILD)"
python3 - "${STAGE}" <<'PY'
import json, pathlib, re, sys
stage = pathlib.Path(sys.argv[1])
manifest = json.loads((stage / "manifest.json").read_text())
version = manifest["version"]
commit = manifest["commit"]
m = re.match(r"^khaen-(?P<version>.+)-linux-(?P<arch>x86_64|aarch64)$", stage.name)
if not m:
    sys.exit("unexpected package directory name: %s" % stage.name)
if m.group("version") != version:
    sys.exit("manifest version %r != package dir version %r" % (version, m.group("version")))
build = stage / "BUILD"
if not build.is_file():
    sys.exit("missing BUILD file (build provenance)")
fields = {}
for line in build.read_text().splitlines():
    if ":" in line:
        key, value = line.split(":", 1)
        fields[key.strip()] = value.strip()
if fields.get("version") != version:
    sys.exit("BUILD version %r != manifest version %r" % (fields.get("version"), version))
if fields.get("commit") != commit:
    sys.exit("BUILD commit %r != manifest commit %r" % (fields.get("commit"), commit))
if fields.get("target") != manifest.get("target"):
    sys.exit("BUILD target %r != manifest target %r" % (fields.get("target"), manifest.get("target")))
print("version consistency ok: %s (%s)" % (version, commit[:12]))
PY

VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "${STAGE}/manifest.json")"
TARGET_DIR="${RELEASES}/${VERSION}"
if [[ -e "${TARGET_DIR}" ]]; then
  # 不覆盖已安装的 release：安全语义保持不变（docs/DEPLOY-GATE.md：同版本重装会被拒绝，换版本用 rollback.sh）。
  echo "release ${VERSION} already installed at ${TARGET_DIR}; refusing to overwrite" >&2
  # 但**退出前必须收敛状态**（2026-12-13 N150 真机）：原实现直接 exit，enable 那段根本没跑到，
  # 于是重装同版本后 khaen-rt-host 仍 disabled，断电重启后数据面不启动 → verify-deploy.sh 判 FAIL。
  # 早退路径只做「与解包无关」的收敛：不写 release 目录、不切 current、不重启任何进程。
  echo "==> converge installed state (no unpack, no overwrite): ${TARGET_DIR}"
  converge_installed_state "${TARGET_DIR}"
  echo "release ${VERSION} already installed; nothing unpacked; ensured unit enable state: ${CONVERGE_ENABLE_STATE:-<none>}"
  echo "note: 同版本重装不重启控制面（二进制没换）；需要恢复运行：sudo systemctl restart ${UNIT}"
  exit 1
fi

echo "==> install to ${TARGET_DIR}"
install -d -m 0755 "${RELEASES}"
cp -a "${STAGE}" "${TARGET_DIR}"
chown -R root:root "${TARGET_DIR}"
chmod -R a-w "${TARGET_DIR}"

echo "==> switch current atomically"
ln -sfn "${TARGET_DIR}" "${CURRENT}.tmp"
mv -Tf "${CURRENT}.tmp" "${CURRENT}"

# 安装后的状态收敛：unit 文件 + daemon-reload + 两个 unit 的 enable + /etc/khaen 的 env 模板。
# 与「同版本已安装」早退路径**共用同一个函数**——两条路径只差"有没有解包/切 current"，收敛动作必须一致。
echo "==> converge installed state"
converge_installed_state "${TARGET_DIR}"

if [[ "${RESTART}" -eq 1 ]]; then
  echo "==> restart ${UNIT}"
  systemctl enable --now "${UNIT}"
  systemctl restart "${UNIT}"
  systemctl --no-pager --lines=5 status "${UNIT}" || true
fi

if systemctl cat "${UNIT_RT}" >/dev/null 2>&1; then
  echo "note: ${UNIT_RT} is enabled (it starts automatically after a machine reboot) but NOT started now;"
  echo "      it takes the ALSA device exclusively. Start it only in an approved sound window:"
  echo "      sudo systemctl start ${UNIT_RT}"
fi

echo "installed ${VERSION} -> ${CURRENT}"
echo "rollback: sudo $(dirname "$0")/rollback.sh"
