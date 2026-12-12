#!/usr/bin/env bash
# khaen 发布构建：按目标架构给通用 CPU 调优（不做微架构特调），支持直接交叉编译。
#
# 用法：
#   ./deploy/build-release.sh [target-triple]
#   不给 triple 时按当前主机；否则用 rustc 目标（需已安装该 target + 对应链接器）。
#
# CPU 口径（用户 2026-11-26 定：目标就是正常 x86-64 与 aarch64，不针对特定芯片）：
#   - x86_64*  : -C target-cpu=x86-64-v2（SSE4.2/POPCNT 基线，2013+ 普通 x86-64 都能跑）
#   - aarch64* : -C target-cpu=generic（ARMv8-A 基线，NEON 是必选，大小核同二进制可跑）
#
# 交叉编译（x86_64 主机 → aarch64，apt multiarch 方案）：
#   sudo dpkg --add-architecture arm64 && sudo apt-get update
#   sudo apt-get install -y gcc-aarch64-linux-gnu libasound2-dev:arm64 pkg-config
#   rustup target add aarch64-unknown-linux-gnu
#   本脚本会自动设置 linker / pkg-config / 链接搜索路径（可用 AARCH64_LINKER 覆盖链接器）。
#
# 说明：target-cpu 只影响编译期代码生成（自动向量化/调度）；运行时 AVX2 路径由
# is_x86_feature_detected! 决定，无 AVX2 自动回退标量；aarch64 的 NEON 是基线指令。
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$(pwd)"
HOST="$(rustc -vV | sed -n 's/^host: //p')"
TARGET="${1:-${HOST}}"

case "${TARGET}" in
  x86_64-*) CPU_FLAGS="-C target-cpu=x86-64-v2" ;;
  aarch64-*) CPU_FLAGS="-C target-cpu=generic" ;;
  *) echo "unsupported target: ${TARGET} (expect x86_64-* or aarch64-*)" >&2; exit 2 ;;
esac

if [[ "${TARGET}" != "${HOST}" ]]; then
  case "${TARGET}" in
    aarch64-*)
      LINKER="${AARCH64_LINKER:-aarch64-linux-gnu-gcc}"
      if ! command -v "${LINKER}" >/dev/null 2>&1; then
        echo "missing cross linker: ${LINKER} (apt install gcc-aarch64-linux-gnu)" >&2
        exit 2
      fi
      export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="${LINKER}"
      # 让 alsa-sys 的 pkg-config 走 arm64 multiarch 的 .pc 与库路径
      # arm64 头/库位置：本机多架构安装在 /usr/lib/aarch64-linux-gnu；
      # CI 用解包的交叉 sysroot（AARCH64_SYSROOT=/opt/arm64-sysroot）避开 apt 版本错位。
      if [[ -n "${AARCH64_SYSROOT:-}" ]]; then
        ARM_LIB_DIR="${AARCH64_SYSROOT}/usr/lib/aarch64-linux-gnu"
        ARM_SYSROOT="${AARCH64_SYSROOT}"
      else
        ARM_LIB_DIR="/usr/lib/aarch64-linux-gnu"
        ARM_SYSROOT="/"
      fi
      export PKG_CONFIG_ALLOW_CROSS=1
      export PKG_CONFIG_PATH="${PKG_CONFIG_PATH:-${ARM_LIB_DIR}/pkgconfig:/usr/share/pkgconfig}"
      export PKG_CONFIG_LIBDIR="${PKG_CONFIG_LIBDIR:-${ARM_LIB_DIR}/pkgconfig:/usr/share/pkgconfig}"
      export PKG_CONFIG_SYSROOT_DIR="${PKG_CONFIG_SYSROOT_DIR:-${ARM_SYSROOT}}"
      # 交叉 gcc 默认 sysroot 里没有 arm64 的 ALSA 库，显式给链接器搜索路径
      CPU_FLAGS="${CPU_FLAGS} -C link-arg=-L${ARM_LIB_DIR}"
      ;;
    *)
      echo "no cross recipe for ${TARGET} (only aarch64 from x86_64 is supported)" >&2
      exit 2
      ;;
  esac
fi

# 构建期版本注入（daemon/build.rs → /healthz 的 version；CI tag 构建会预先导出）：
# 本地默认取根 Cargo.toml 的 workspace version 与 git HEAD，保证 /healthz 报 release 版本而不是 crate 版本。
if [[ -z "${KHAEN_BUILD_VERSION:-}" ]]; then
  KHAEN_BUILD_VERSION="$(grep -m1 '^version = ' Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p')"
  export KHAEN_BUILD_VERSION
fi
if [[ -z "${KHAEN_BUILD_COMMIT:-}" ]]; then
  KHAEN_BUILD_COMMIT="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
  export KHAEN_BUILD_COMMIT
fi
echo "==> build version ${KHAEN_BUILD_VERSION} commit ${KHAEN_BUILD_COMMIT:0:12}"

# 控制台必须在编译 daemon 之前构建：crates/daemon/build.rs 在编译期把仓库根 webui/dist
# 编进二进制（include_bytes!），而 webui/dist 自 2026-12-10 起不再入库（见根 .gitignore）。
# 前端构建与目标架构无关，交叉编译时也只在本机跑一次。
if [[ "${KHAEN_SKIP_WEBUI:-0}" != "1" ]]; then
  if ! command -v pnpm >/dev/null 2>&1; then
    echo "pnpm 未安装：daemon 编译需要 webui/dist，请先装 pnpm（或 KHAEN_SKIP_WEBUI=1 且 dist 已存在）" >&2
    exit 2
  fi
  echo "==> build webui (daemon embeds webui/dist)"
  ( cd "${ROOT}/webui" && pnpm install --frozen-lockfile && pnpm build )
fi

echo "==> build ${TARGET} on ${HOST} with RUSTFLAGS='${CPU_FLAGS}'"
export RUSTFLAGS="${CPU_FLAGS}${RUSTFLAGS:+ ${RUSTFLAGS}}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT}/target}"

# 发布件只允许三个可执行文件（用户 2026-12-13 裁决，T98-01）：
#   khaen          统一入口（产品命令 + dev 命名空间）
#   khaen-daemon   控制面
#   khaen-rt-host  数据面
# 研发期工具（khaen-sound / khaen-analyze / khaen-cal-tools / khaen-sweep / khaen-render …）
# 仍可在工作区 `cargo build`，但**不随发布件分发**：要出声/测量走 `khaen dev sound`。
RELEASE_BINS=(khaen khaen-daemon khaen-rt-host)

cargo build --release --locked \
  --target "${TARGET}" \
  -p khaen-cli -p khaen-daemon -p khaen-rt-host

BIN_DIR="${CARGO_TARGET_DIR}/${TARGET}/release"

# 断言 1：三个可执行都在（少一个就是构建配方坏了，不许打出残缺发布件）。
missing=()
for binary in "${RELEASE_BINS[@]}"; do
  [[ -f "${BIN_DIR}/${binary}" && -x "${BIN_DIR}/${binary}" ]] || missing+=("${binary}")
done
if (( ${#missing[@]} )); then
  echo "missing release executables in ${BIN_DIR}: ${missing[*]}" >&2
  exit 1
fi

# 断言 2：release 目录里没有混进别的可执行（防止以后有人往 -p 列表里加研发工具）。
strays=()
shopt -s nullglob
for candidate in "${BIN_DIR}"/khaen* "${BIN_DIR}"/rt-check "${BIN_DIR}"/khaen-lab*; do
  [[ -f "${candidate}" && -x "${candidate}" ]] || continue
  name="${candidate##*/}"
  allowed=0
  for binary in "${RELEASE_BINS[@]}"; do
    [[ "${name}" == "${binary}" ]] && allowed=1
  done
  (( allowed )) || strays+=("${name}")
done
shopt -u nullglob
if (( ${#strays[@]} )); then
  echo "release build produced non-product executables in ${BIN_DIR}: ${strays[*]}" >&2
  echo "发布件只允许 ${RELEASE_BINS[*]}；研发期工具不进发布件（T98-01）" >&2
  exit 1
fi

echo "==> built: ${BIN_DIR}（只含 ${RELEASE_BINS[*]}）"
