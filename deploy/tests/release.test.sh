#!/usr/bin/env bash
# khaen deploy/release.sh 的编排测试：**不联网、不连设备、不碰真仓库**。
#
# 测什么（release.sh 的职责是「顺序」与「失败即停」，不是重跑 cargo/CI）：
#   - 正常路径：preflight → cargo check → bump → cargo update → cargo check(--locked) → commit
#     → tag(annotated) → push main+tag → 等 ci/release 两个 run → 下载 → 校验 sha → scp
#     → 设备侧（install/restart/等/核 exe）→ 门禁 PASS → 总结一行；
#   - 失败分支：CI 红（ci / release）、CI 超时、scp 失败、设备 exe 不是新版本、门禁 FAIL、
#     工作树脏、分支不是 main、版本不递增、tag 已存在且不指向 HEAD、缺 --version/--bump；
#   - 关键顺序判据：**CI 没绿就绝不下载/装机/跑门禁**（这正是 2026-12-13 踩到的「CI 还没绿就发版」）；
#   - 允许清单：tools/khaen_lab/metrics.py、specs/ 不算脏且不会被提交；
#   - --dry-run 零写零调用；默认不解除静音、--unmute 才解除。
#
# 怎么做（为什么能这么测）：
#   - 一次性 **fixture 仓库**（mktemp 里 git init -b main + 本地 bare remote），里面放真 release.sh、
#     假 Cargo.toml/Cargo.lock、webui/dist/assets；**不是** khaen 仓库的副本，也不改本仓库。
#   - PATH 最前面放假 cargo / gh / ssh / scp：真 cargo 不编译、真 gh 不联网、真 ssh 不连设备。
#     git / tar / sha256sum 用真的（fixture 是本机 git 仓库，push 到本地 bare 远端）。
#   - 假 gh 的 run list 输出 release.sh 期望的「<id>\t<status>\t<conclusion>」TSV（gh --jq 的结果形状），
#     假 ssh 把设备侧脚本（stdin）存下来供断言，并打印 release.sh 要核的 STEP_OK/RUNNING_EXE 行。
#   - 假门禁脚本经 KHAEN_RELEASE_GATE_SCRIPT 注入（生产不设该变量 = deploy/verify-deploy.sh）。
#   - 子 bash 用 BASH_ENV= 启动：Windows Git Bash 的 ~/.bashrc 会在每个子 bash 里重置 PATH
#     （见 run_release 的注释），不清空就会让真 cargo 盖住假 cargo。
#
# 怎么跑（工作站即可；Linux 与 Windows Git Bash 都行）：
#   bash deploy/tests/release.test.sh
#   Windows：& 'C:\Program Files\Git\bin\bash.exe' deploy/tests/release.test.sh
# 退出码：0 = 全过；1 = 有断言失败；2 = 环境不满足（缺 git/tar/sha256sum/mktemp）。
#
# 不在范围（要真环境，见 docs/RELEASE.md §6 NOT_RUN）：真 push、真 CI（含 Linux dead_code 那类红）、
# 真设备装机/重启 rt-host/门禁、真 gh 下载发布件。
set -uo pipefail

TEST_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" >/dev/null 2>&1 && pwd)"
DEPLOY_DIR="$(cd -- "${TEST_DIR}/.." >/dev/null 2>&1 && pwd)"
RELEASE_SH="${DEPLOY_DIR}/release.sh"

PASS=0
FAIL=0
FAILED_NAMES=()
ok()  { PASS=$((PASS + 1)); printf '[PASS] %s\n' "$*"; }
bad() {
  FAIL=$((FAIL + 1)); FAILED_NAMES+=("$*"); printf '[FAIL] %s\n' "$*"
  # KHAEN_RELEASE_TEST_VERBOSE=1：退出码不对时把 release.sh 的输出尾巴打出来（排错用）
  if [[ "${KHAEN_RELEASE_TEST_VERBOSE:-0}" == "1" && "$*" == *退出码* && -f "${LAST_OUT}" ]]; then
    printf '       ── release.sh 输出（最后 25 行）──\n'
    tail -n 25 "${LAST_OUT}" | sed 's/^/       | /'
  fi
}
section() { printf '\n==> %s\n' "$*"; }
note() { printf '       %s\n' "$*"; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 2; }

[[ -f "${RELEASE_SH}" ]] || die "找不到 deploy/release.sh：${RELEASE_SH}"
for tool in git tar sha256sum mktemp; do
  command -v "${tool}" >/dev/null 2>&1 || die "缺少依赖：${tool}"
done

WORK="$(mktemp -d)" || die "mktemp 失败"
REAL_PATH="${PATH}"
cleanup() {
  chmod -R u+rwX "${WORK}" 2>/dev/null || true
  rm -rf "${WORK}"
}
trap cleanup EXIT

BIN="${WORK}/bin"
FAKE_LOG="${WORK}/fake.log"
FIXTURE="${WORK}/fixture"
REMOTE_DIR="${WORK}/remote.git"
GATE_SH="${WORK}/fake-gate.sh"
LAST_OUT=""
LAST_RC=0
mkdir -p "${BIN}"
# 假命令是独立进程，必须经环境变量拿到日志路径（否则 ${FAKE_LOG:?} 会让假命令直接失败）
export FAKE_LOG

# ============================================================================
# 假命令（PATH 注入）
# ============================================================================
write_fake_cargo() {
  cat > "${BIN}/cargo" <<'FAKE'
#!/usr/bin/env bash
# 假 cargo：记账；update 时真的往 Cargo.lock 追加一行（模拟刷新 workspace 成员版本）。
printf 'cargo %s\n' "$*" >> "${FAKE_LOG:?}"
case "$1" in
  check)  exit "${FAKE_CARGO_CHECK_RC:-0}" ;;
  update) printf '# refreshed by fake cargo update --workspace\n' >> "Cargo.lock"; exit "${FAKE_CARGO_UPDATE_RC:-0}" ;;
  --version) printf 'cargo 1.99.1 (fake)\n'; exit 0 ;;
  *) exit 0 ;;
esac
FAKE
  chmod +x "${BIN}/cargo"
}

write_fake_gh() {
  cat > "${BIN}/gh" <<'FAKE'
#!/usr/bin/env bash
# 假 gh：run list 输出 release.sh 期望的 TSV（= gh --jq 的结果），release download 现造一个
# 发布件形状的 tar.gz + .sha256（真 tar/sha256sum），auth status 直接通过。
printf 'gh %s\n' "$*" >> "${FAKE_LOG:?}"
ver=""
dir=""
prev=""
case "$1 $2" in
  "auth status")
    exit "${FAKE_GH_AUTH_RC:-0}" ;;
  "run list")
    case "$*" in
      *ci.yml*)      if [[ -n "${FAKE_GH_CI+x}" ]]; then printf '%s\n' "${FAKE_GH_CI}"; else printf '101\tcompleted\tsuccess\n'; fi ;;
      *release.yml*) if [[ -n "${FAKE_GH_RELEASE+x}" ]]; then printf '%s\n' "${FAKE_GH_RELEASE}"; else printf '202\tcompleted\tsuccess\n'; fi ;;
    esac
    exit "${FAKE_GH_LIST_RC:-0}" ;;
  "run view")
    if [[ -n "${FAKE_GH_JOBS:-}" ]]; then printf '%s\n' "${FAKE_GH_JOBS}"; fi
    exit "${FAKE_GH_VIEW_RC:-0}" ;;
  "release download")
    for a in "$@"; do
      case "$prev" in
        --dir) dir="$a" ;;
      esac
      case "$a" in
        v[0-9]*) ver="${a#v}" ;;
      esac
      prev="$a"
    done
    [[ -n "$dir" && -n "$ver" ]] || { printf 'fake gh: bad download args\n' >&2; exit 1; }
    if [[ -n "${FAKE_GH_DOWNLOAD_RC:-}" ]]; then exit "${FAKE_GH_DOWNLOAD_RC}"; fi
    stage="khaen-${ver}-linux-x86_64"
    mkdir -p "$dir/$stage/deploy"
    printf 'version: $ver\ncommit: deadbeefdeadbeef\n' > "$dir/$stage/BUILD"
    printf '#!/bin/sh\nexit 0\n' > "$dir/$stage/deploy/install.sh"
    chmod +x "$dir/$stage/deploy/install.sh"
    ( cd "$dir" && tar -czf "$stage.tar.gz" "$stage" && sha256sum "$stage.tar.gz" > "$stage.tar.gz.sha256" && rm -rf "$stage" ) >/dev/null 2>&1 || { printf 'fake gh: tar failed\n' >&2; exit 1; }
    # 模拟「包与 .sha256 不一致」：改坏包
    if [[ "${FAKE_GH_CORRUPT:-0}" == "1" ]]; then printf 'corrupted\n' >> "$dir/$stage.tar.gz"; fi
    exit 0 ;;
  *)
    exit 0 ;;
esac
FAKE
  chmod +x "${BIN}/gh"
}

write_fake_ssh() {
  cat > "${BIN}/ssh" <<'FAKE'
#!/usr/bin/env bash
# 假 ssh：记账；把 release.sh 通过 stdin 送来的设备侧脚本存下来；打印预设的设备侧输出。
printf 'ssh %s\n' "$*" >> "${FAKE_LOG:?}"
if [[ -n "${FAKE_DEVICE_SCRIPT_LOG:-}" ]]; then
  cat > "${FAKE_DEVICE_SCRIPT_LOG}"
else
  cat > /dev/null
fi
if [[ -n "${FAKE_SSH_OUT:-}" ]]; then printf '%s\n' "${FAKE_SSH_OUT}"; fi
if [[ -n "${FAKE_SSH_ERR:-}" ]]; then printf '%s\n' "${FAKE_SSH_ERR}" >&2; fi
exit "${FAKE_SSH_RC:-0}"
FAKE
  chmod +x "${BIN}/ssh"
}

write_fake_scp() {
  cat > "${BIN}/scp" <<'FAKE'
#!/usr/bin/env bash
printf 'scp %s\n' "$*" >> "${FAKE_LOG:?}"
exit "${FAKE_SCP_RC:-0}"
FAKE
  chmod +x "${BIN}/scp"
}

write_fake_gate() {
  cat > "${GATE_SH}" <<'FAKE'
#!/usr/bin/env bash
printf 'gate %s\n' "$*" >> "${FAKE_LOG:?}"
printf '[PASS] gate item 1\n[PASS] gate item 2\n[PASS] gate item 3\n'
if [[ "${FAKE_GATE_SKIP:-0}" == "1" ]]; then printf '[SKIP] gate item 4\n'; fi
if [[ "${FAKE_GATE_RC:-0}" != "0" ]]; then printf '[FAIL] gate item 9（fake）\n'; fi
exit "${FAKE_GATE_RC:-0}"
FAKE
  chmod +x "${GATE_SH}"
}

# 假 pnpm：只有 webui/dist 比源码旧时 preflight 才调用；记录调用并按 Vite 形状刷新 dist/index.html。
write_fake_pnpm() {
  cat > "${BIN}/pnpm" <<'FAKE'
#!/usr/bin/env bash
printf 'pnpm %s (cwd=%s)\n' "$*" "${PWD##*/}" >> "${FAKE_LOG:?}"
if [[ "${1:-}" == "build" ]]; then
  printf '<!doctype html><script src="/assets/index-fixture.js"></script>\n' > dist/index.html
  : > dist/assets/index-fixture.js
fi
exit "${FAKE_PNPM_RC:-0}"
FAKE
  chmod +x "${BIN}/pnpm"
}

write_fake_cargo
write_fake_gh
write_fake_ssh
write_fake_scp
write_fake_gate
write_fake_pnpm
export PATH="${BIN}:${REAL_PATH}"

# ============================================================================
# fixture 仓库（每个场景重建一次；**不是** khaen 仓库的副本）
# ============================================================================
setup_fixture() {
  rm -rf "${FIXTURE}" "${REMOTE_DIR}"
  mkdir -p "${FIXTURE}/deploy" "${FIXTURE}/webui/dist/assets" "${FIXTURE}/webui/src" "${FIXTURE}/webui/node_modules"
  mkdir -p "${FIXTURE}/tools/khaen_lab"
  cat > "${FIXTURE}/Cargo.toml" <<'TOML'
[workspace]
members = []

[workspace.package]
version = "0.2.26"
edition = "2021"
rust-version = "1.87"

[profile.release]
lto = "thin"
TOML
  printf '# fixture lock（假 cargo 的 update 会往这里追加一行）\n' > "${FIXTURE}/Cargo.lock"
  printf '/dist/\n/target/\n/webui/node_modules/\n' > "${FIXTURE}/.gitignore"
  : > "${FIXTURE}/webui/dist/assets/index-fixture.js"
  printf 'export const fixture = 1\n' > "${FIXTURE}/webui/src/main.ts"
  printf '<!doctype html><script src="/assets/index-fixture.js"></script>\n' > "${FIXTURE}/webui/dist/index.html"
  # 明确例外之一：工作区里长期存在的非发版文件（不许被提交）
  printf '# fake metrics tool\n' > "${FIXTURE}/tools/khaen_lab/metrics.py"
  cp "${RELEASE_SH}" "${FIXTURE}/deploy/release.sh"
  chmod +x "${FIXTURE}/deploy/release.sh"

  git -C "${FIXTURE}" init -q -b main
  git -C "${FIXTURE}" config user.email "test@example.invalid"
  git -C "${FIXTURE}" config user.name "khaen release test"
  git -C "${FIXTURE}" config commit.gpgsign false
  git -C "${FIXTURE}" add -A
  git -C "${FIXTURE}" commit -q -m "fixture: 初始提交"

  git init -q --bare "${REMOTE_DIR}"
  git -C "${FIXTURE}" remote add origin "${REMOTE_DIR}"
  git -C "${FIXTURE}" push -q -u origin main

  # 基准：dist/index.html 比前端源码新（不触发自动重建）；场景 18 单独把源码改新。
  touch -t 202601010000 "${FIXTURE}/webui/src/main.ts"
  touch -t 202601010001 "${FIXTURE}/webui/dist/index.html"

  : > "${FAKE_LOG}"
  LAST_OUT="${WORK}/last.out"
  LAST_RC=0
}

# 跑 fixture 里的 release.sh（参数原样透传）。返回码 → LAST_RC，输出 → LAST_OUT。
run_release() {
  LAST_OUT="${WORK}/last.out"
  # BASH_ENV= 是**测试环境**补丁，不是被测脚本的口子：Windows Git Bash 默认 BASH_ENV=$HOME/.bashrc，
  # 每个非交互子 bash 启动都会把 .cargo/bin、mingw bin 重新顶到 PATH 最前面，于是假 cargo 被真 cargo 盖住，
  # 假 gh/ssh/scp 同理会失守。清空 BASH_ENV 后子进程完全按本测试导出的 PATH 解析命令。
  ( cd "${FIXTURE}" && BASH_ENV= bash deploy/release.sh "$@" ) > "${LAST_OUT}" 2>&1
  LAST_RC=$?
}

# 设备侧「一切正常」的输出（版本随目标版本变）
device_ok_output() {
  local ver="$1"
  printf 'STEP_OK checksum\n'
  printf 'STEP_OK install\n'
  printf 'STEP_OK restart\n'
  printf 'STEP_OK waited\n'
  printf 'RUNNING_PID=4242\n'
  printf 'RUNNING_EXE=/opt/khaen/releases/%s/bin/khaen-rt-host\n' "${ver}"
  printf 'BUILD_VERSION=%s\n' "${ver}"
  printf 'STEP_OK exe\n'
  printf 'MUTE_JSON={"ok":true,"program_mute":true}\n'
}

# ============================================================================
# 断言
# ============================================================================
assert_rc() { # <名字> <期望>
  if [[ "${LAST_RC}" == "$2" ]]; then ok "$1（退出码 ${LAST_RC}）"; else bad "$1：期望退出码 [$2] 实得 [${LAST_RC}]"; fi
}
assert_out_has() { # <名字> <ERE>
  if grep -qE "$2" "${LAST_OUT}" 2>/dev/null; then ok "$1"; else bad "$1（输出里没有匹配 /$2/）"; fi
}
assert_out_lacks() { # <名字> <ERE>
  if grep -qE "$2" "${LAST_OUT}" 2>/dev/null; then bad "$1（输出里不该有 /$2/）"; else ok "$1"; fi
}
assert_log_has() { # <名字> <ERE>
  if grep -qE "$2" "${FAKE_LOG}" 2>/dev/null; then ok "$1"; else bad "$1（调用日志里没有匹配 /$2/）"; fi
}
assert_log_lacks() { # <名字> <ERE>
  if grep -qE "$2" "${FAKE_LOG}" 2>/dev/null; then bad "$1（调用日志里不该有 /$2/：$(grep -E "$2" "${FAKE_LOG}" | head -n 2 | tr '\n' ';')）"; else ok "$1"; fi
}
log_line() { grep -nE "$1" "${FAKE_LOG}" 2>/dev/null | head -n 1 | cut -d: -f1; }
assert_script_has() { # <名字> <ERE>：设备侧脚本（stdin 给假 ssh 的那份）里有没有某个片段
  if grep -qE "$2" "${FAKE_DEVICE_SCRIPT_LOG}" 2>/dev/null; then ok "$1"; else bad "$1（设备侧脚本里没有匹配 /$2/）"; fi
}
assert_order() { # <名字> <前 ERE> <后 ERE>
  local a b
  a="$(log_line "$2")"
  b="$(log_line "$3")"
  if [[ -n "${a}" && -n "${b}" ]] && (( a < b )); then ok "$1（$2 @${a} < $3 @${b}）"; else bad "$1（顺序不对：$2 @${a:-缺} / $3 @${b:-缺}）"; fi
}
git_fx() { git -C "${FIXTURE}" "$@"; }
assert_eq() { # <名字> <期望> <实得>
  if [[ "$2" == "$3" ]]; then ok "$1 = $3"; else bad "$1：期望 [$2] 实得 [$3]"; fi
}

# ============================================================================
# 场景 1：--dry-run 只打印计划，零写、零外部调用
# ============================================================================
section "1/18 --dry-run：打印 10 步，但零写操作、零外部调用"
setup_fixture
HEAD_BEFORE="$(git_fx rev-parse HEAD)"
run_release --bump patch --dry-run
assert_rc '1.1 --dry-run 退出码 0' 0
for n in 1 2 3 4 5 6 7 8 9 10; do
  if grep -qE "步骤 ${n}/10" "${LAST_OUT}"; then ok "1.2 打印了步骤 ${n}/10"; else bad "1.2 缺少步骤 ${n}/10"; fi
done
assert_out_has '1.3 计划里写明 0.2.26 → 0.2.27' '0.2.26 → 0.2.27'
assert_out_has '1.4 计划里说明不解除静音（默认）' '不解除静音（默认）'
assert_out_has '1.5 计划里给出 10 步后的总结行形状' '门禁 PASS 0'
assert_out_has '1.6 声明没有执行任何写操作' '没有\*\*执行任何写操作'
assert_eq '1.7 Cargo.toml 版本没变' '0.2.26' "$(git_fx show HEAD:Cargo.toml | grep -m1 '^version' | sed 's/.*"\(.*\)".*/\1/')"
assert_eq '1.8 HEAD 没变（没有 commit）' "${HEAD_BEFORE}" "$(git_fx rev-parse HEAD)"
assert_eq '1.9 没有建 tag' '' "$(git_fx tag -l)"
assert_eq '1.10 工作树干净（没有写文件）' '' "$(git_fx status --porcelain)"
assert_eq '1.11 一次假命令都没调用（没联网/没连设备/没跑 cargo）' '' "$(cat "${FAKE_LOG}")"
assert_eq '1.12 没有生成下载目录' '' "$(ls -1 "${FIXTURE}/dist" 2>/dev/null || true)"

# ============================================================================
# 场景 2：正常路径（CI 绿 → 下载 → 部署 → 门禁 PASS）
# ============================================================================
section "2/18 正常路径：bump → commit → tag → push → 等 CI → 下载 → 部署 → 门禁"
setup_fixture
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(device_ok_output 0.2.27)"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '2.1 退出码 0' 0
assert_eq '2.2 Cargo.toml 版本 = 0.2.27' '0.2.27' "$(git_fx show HEAD:Cargo.toml | grep -m1 '^version' | sed 's/.*"\(.*\)".*/\1/')"
assert_log_has '2.3 改版本号之前跑过 cargo check' '^cargo check --workspace --locked --offline'
assert_log_has '2.4 刷过 Cargo.lock（cargo update --workspace）' '^cargo update --workspace --offline'
assert_order '2.5 顺序：先 check（bump 前）再 update（bump 后）' '^cargo check' '^cargo update'
assert_eq '2.6 Cargo.lock 真被刷新并提交' '1' "$(git_fx show HEAD:Cargo.lock | grep -c 'refreshed by fake cargo update')"
assert_eq '2.7 发布提交信息' 'release: 版本 0.2.27' "$(git_fx log -1 --format=%s)"
assert_eq '2.8 发布提交只含 Cargo.toml + Cargo.lock' 'Cargo.lock Cargo.toml' \
  "$(git_fx show --name-only --format= HEAD | grep -v '^$' | sort | tr '\n' ' ' | sed 's/ *$//')"
assert_eq '2.9 tag v0.2.27 是 annotated' 'tag' "$(git_fx cat-file -t refs/tags/v0.2.27)"
assert_eq '2.10 tag 指向发布提交' "$(git_fx rev-parse HEAD)" "$(git_fx rev-parse 'v0.2.27^{commit}')"
assert_eq '2.11 tag 默认说明' 'khaen 0.2.27' "$(git_fx tag -n1 v0.2.27 | sed 's/^v0.2.27 *//')"
assert_eq '2.12 main 已推到远端' "$(git_fx rev-parse HEAD)" "$(git -C "${REMOTE_DIR}" rev-parse main)"
assert_eq '2.13 tag 已推到远端' 'v0.2.27' "$(git -C "${REMOTE_DIR}" tag -l v0.2.27)"
assert_log_has '2.14 查了 ci.yml 的 run' 'gh run list --workflow=ci.yml'
assert_log_has '2.15 查了 release.yml 的 run' 'gh run list --workflow=release.yml'
assert_log_has '2.16 gh release download 用了 --clobber' 'gh release download v0.2.27 .*--clobber'
assert_order '2.17 顺序：两个 run 都绿后才下载' 'gh run list --workflow=release.yml' 'gh release download'
assert_order '2.18 顺序：下载后才 scp' 'gh release download' '^scp '
assert_order '2.19 顺序：scp 后才上设备（ssh）' '^scp ' '^ssh '
assert_order '2.20 顺序：设备侧之后才跑门禁' '^ssh ' '^gate '
assert_log_has '2.21 门禁带 --expect 0.2.27' 'gate .*--expect 0\.2\.27'
assert_log_has '2.22 门禁带 --release <下载到的包>' 'gate .*--release .*khaen-0\.2\.27-linux-x86_64\.tar\.gz'
assert_eq '2.23 发布件与 .sha256 都落到 dist/release/v0.2.27' 'khaen-0.2.27-linux-x86_64.tar.gz khaen-0.2.27-linux-x86_64.tar.gz.sha256' \
  "$(ls -1 "${FIXTURE}/dist/release/v0.2.27" | tr '\n' ' ' | sed 's/ *$//')"
assert_out_has '2.24 设备侧 sha256sum -c 通过' 'sha256sum -c 通过'
assert_out_has '2.25 install.sh 成功（current 指向新版本）' 'install\.sh 成功'
assert_out_has '2.26 重启了 rt-host' 'systemctl restart khaen-rt-host 成功'
assert_out_has '2.27 核了运行进程 exe' '运行进程 exe = /opt/khaen/releases/0\.2\.27/bin/khaen-rt-host'
assert_out_has '2.28 默认不解除静音：给出提示与人工命令' '默认\*\*不\*\*解除静音'
assert_out_has '2.29 门禁 PASS' '门禁 PASS（PASS 3'
assert_out_has '2.30 一行总结：版本' 'khaen 0\.2\.27 · tag v0\.2\.27'
assert_out_has '2.31 一行总结：两个 CI run id' 'ci=101 release=202'
assert_out_has '2.32 一行总结：门禁 PASS 数' '门禁 PASS 3'
assert_out_has '2.33 一行总结：设备 exe 路径' '设备 exe /opt/khaen/releases/0\.2\.27/bin/khaen-rt-host'
assert_out_has '2.34 打印了「全部完成」' '发版 \+ 部署 \+ 门禁全部完成'
# 设备侧脚本的形状（release.sh 通过 stdin 发给 ssh 的那份）
assert_script_has '2.35 设备侧脚本含 sha256sum -c' 'sha256sum -c'
assert_script_has '2.36 设备侧脚本含 install.sh' 'deploy/install.sh'
assert_eq '2.37 设备侧脚本含 systemctl restart' '1' "$(grep -c 'systemctl restart "$UNIT"' "${FAKE_DEVICE_SCRIPT_LOG}")"
assert_eq '2.38 设备侧脚本核 /proc/<pid>/exe' '1' "$(grep -c '/proc/$pid/exe' "${FAKE_DEVICE_SCRIPT_LOG}")"
# 默认不解除静音：设备脚本会带 UNMUTE="0"（脚本里那段 unmute 代码存在但不执行），
# 判据看**传参**：ssh 远端命令最后两个参数是 WAIT 与 UNMUTE。
assert_log_has '2.39 默认不带 --unmute：设备脚本的 UNMUTE 参数是 0' "'khaen-rt-host' '8' '0'"
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 3：ci.yml 红（2026-12-13 的「CI 还没绿就发版」）
# ============================================================================
section "3/18 ci.yml 红：退出非零、打印失败 job 与日志命令，且不下载/不装机/不跑门禁"
setup_fixture
export FAKE_GH_CI="$(printf '101\tcompleted\tfailure')"
export FAKE_GH_JOBS="$(printf '77\tcheck')"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '3.1 退出码 1' 1
assert_out_has '3.2 点名 ci.yml 的 run 与结论' 'ci\.yml 的 run 101 结论是 failure'
assert_out_has '3.3 打印了失败的 job 名' 'check（job 77）'
assert_out_has '3.4 打印了看日志的命令' 'gh run view 101 --log-failed'
assert_out_has '3.5 说明本次没有下载/装机/门禁' '没有\*\*下载发布件'
assert_log_lacks '3.6 没有下载发布件' 'gh release download'
assert_log_lacks '3.7 没有 scp' '^scp '
assert_log_lacks '3.8 没有上设备' '^ssh '
assert_log_lacks '3.9 没有跑门禁' '^gate '
assert_out_lacks '3.10 没有打印「全部完成」' '全部完成'
assert_eq '3.11 tag 已经推上去（这是既定事实，脚本不许删/改）' 'v0.2.27' "$(git -C "${REMOTE_DIR}" tag -l v0.2.27)"
unset FAKE_GH_CI FAKE_GH_JOBS KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 4：release.yml 红
# ============================================================================
section "4/18 release.yml 红：同样退出非零且不碰设备"
setup_fixture
export FAKE_GH_RELEASE="$(printf '202\tcompleted\tfailure')"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '4.1 退出码 1' 1
assert_out_has '4.2 点名 release.yml 的 run' 'release\.yml 的 run 202 结论是 failure'
assert_out_has '4.3 打印了看日志的命令' 'gh run view 202 --log-failed'
assert_log_lacks '4.4 没有下载' 'gh release download'
assert_log_lacks '4.5 没有 scp/ssh/门禁' '^(scp|ssh|gate) '
unset FAKE_GH_RELEASE KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 5：等 CI 超时（run 一直没 completed）
# ============================================================================
section "5/18 等 CI 超时：退出非零（超时 ≠ 通过）"
setup_fixture
export FAKE_GH_CI="$(printf '101\tin_progress\tnull')"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch --ci-timeout 2
assert_rc '5.1 退出码 1' 1
assert_out_has '5.2 报超时' '等 CI 超时'
assert_out_has '5.3 说清超时不是通过' '超时 ≠ 通过'
assert_log_lacks '5.4 超时后没有下载' 'gh release download'
assert_log_lacks '5.5 超时后没有 scp/门禁' '^(scp|gate) '
unset FAKE_GH_CI KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 6：scp 失败
# ============================================================================
section "6/18 scp 失败：停在上传，不上设备、不跑门禁"
setup_fixture
export FAKE_SCP_RC=1
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '6.1 退出码 1' 1
assert_out_has '6.2 报 scp 失败' 'scp 上传失败'
assert_out_has '6.3 提示 BatchMode/known_hosts' 'BatchMode=yes'
assert_log_lacks '6.4 没有上设备' '^ssh '
assert_log_lacks '6.5 没有跑门禁' '^gate '
unset FAKE_SCP_RC FAKE_DEVICE_SCRIPT_LOG KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 7：设备上跑的还是旧版本（exe 不是新版本）
# ============================================================================
section "7/18 设备跑的还是旧版（exe 不匹配）：退出非零，不跑门禁"
setup_fixture
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(printf 'STEP_OK checksum\nSTEP_OK install\nSTEP_OK restart\nSTEP_OK waited\nRUNNING_PID=1111\nRUNNING_EXE=/opt/khaen/releases/0.2.26/bin/khaen-rt-host\nBUILD_VERSION=0.2.26\n')"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '7.1 退出码 1' 1
assert_out_has '7.2 点名运行中的 exe 与期望' '运行中的数据面不是这个版本'
assert_log_lacks '7.3 没有跑门禁' '^gate '
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 8：门禁 FAIL
# ============================================================================
section "8/18 门禁 FAIL：退出非零，且不打印「全部完成」"
setup_fixture
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(device_ok_output 0.2.27)"
export FAKE_GATE_RC=1
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '8.1 退出码 1' 1
assert_out_has '8.2 报门禁未 PASS' '门禁未 PASS'
assert_out_has '8.3 提醒 SKIP 不是通过' 'SKIP 不是通过'
assert_out_lacks '8.4 没有打印「全部完成」' '全部完成'
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT FAKE_GATE_RC KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 9：工作树里有非例外改动 → 停在第 1 步（不写任何东西）
# ============================================================================
section "9/18 工作树脏（非例外路径）：退出码 2，第 1 步就停"
setup_fixture
mkdir -p "${FIXTURE}/crates/core/src"
printf '// in-flight work of another agent\n' > "${FIXTURE}/crates/core/src/lib.rs"
HEAD_BEFORE="$(git_fx rev-parse HEAD)"
run_release --bump patch
assert_rc '9.1 退出码 2' 2
assert_out_has '9.2 点名该路径（git 会把整个未跟踪目录折叠成 crates/）' 'crates/'
assert_out_has '9.3 说明唯一例外清单' 'tools/khaen_lab/metrics\.py'
assert_eq '9.4 HEAD 没变' "${HEAD_BEFORE}" "$(git_fx rev-parse HEAD)"
assert_eq '9.5 没有建 tag' '' "$(git_fx tag -l)"
assert_log_lacks '9.6 没跑 cargo' '^cargo '
rm -rf "${FIXTURE}/crates"

# ============================================================================
# 场景 10：允许清单（metrics.py / specs/）不阻断、也不被提交
# ============================================================================
section "10/18 允许清单：metrics.py 改动 + specs/ 未跟踪，不阻断发版也不进货"
setup_fixture
printf '# local tweak\n' >> "${FIXTURE}/tools/khaen_lab/metrics.py"
mkdir -p "${FIXTURE}/specs"
printf '# spec draft\n' > "${FIXTURE}/specs/draft.md"
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(device_ok_output 0.2.27)"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '10.1 没有被例外清单误判（退出码 0）' 0
assert_eq '10.2 发布提交里没有 metrics.py' '0' "$(git_fx show --name-only --format= HEAD | grep -c 'metrics.py' || true)"
assert_eq '10.3 发布提交里没有 specs/' '0' "$(git_fx show --name-only --format= HEAD | grep -c 'specs/' || true)"
assert_out_lacks '10.4 没有把这些文件判成阻断' '\[BLOCK\]'
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 11：分支不是 main
# ============================================================================
section "11/18 分支不是 main：退出码 2"
setup_fixture
git_fx checkout -q -b feature
run_release --bump patch
assert_rc '11.1 退出码 2' 2
assert_out_has '11.2 点名当前分支' '当前分支是 \[feature\]'
assert_eq '11.3 没有建 tag' '' "$(git_fx tag -l)"

# ============================================================================
# 场景 12：版本号不递增
# ============================================================================
section "12/18 --version 比当前版本小：退出码 2（版本只能递增）"
setup_fixture
run_release --version 0.2.1
assert_rc '12.1 退出码 2' 2
assert_out_has '12.2 说明版本只能递增' '版本号只能递增'

# ============================================================================
# 场景 13：tag 已存在且不指向 HEAD
# ============================================================================
section "13/18 tag 已存在且不指向 HEAD：退出码 2（不许改已推的 tag）"
setup_fixture
git_fx tag -a v0.2.27 -m "old tag"
run_release --version 0.2.27
assert_rc '13.1 退出码 2' 2
assert_out_has '13.2 点名 tag 冲突' 'tag v0\.2\.27 已存在且指向'
assert_out_has '13.3 给出「版本号必须递增」的办法' '版本号必须递增'
assert_log_lacks '13.4 没有跑 cargo（冲突在改版本之后、推送之前）' '^cargo update'

# ============================================================================
# 场景 14：缺 --version / --bump
# ============================================================================
section "14/18 缺 --version/--bump：退出码 2 并给用法"
setup_fixture
run_release --dry-run
assert_rc '14.1 退出码 2' 2
assert_out_has '14.2 提示必须给 --version 或 --bump' '必须给 --version X\.Y\.Z 或 --bump'

# ============================================================================
# 场景 15：--unmute（默认不做，显式才做）
# ============================================================================
section "15/18 --unmute：显式解除静音（并打印出声许可提示）"
setup_fixture
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(device_ok_output 0.2.27; printf 'STEP_OK unmute\n')"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch --unmute
assert_rc '15.1 退出码 0' 0
assert_log_has '15.2 --unmute 时设备脚本的 UNMUTE 参数是 1' "'khaen-rt-host' '8' '1'"
assert_out_has '15.3 打印了出声前置动作的许可提示' '出声前置动作'
assert_out_has '15.4 报已解除静音' '已解除静音'
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 16：发布件 sha256 与 .sha256 不一致
# ============================================================================
section "16/18 发布件 sha 不符：停在第 7 步（不上设备）"
setup_fixture
export FAKE_GH_CORRUPT=1
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '16.1 退出码 1' 1
assert_out_has '16.2 报 sha256 校验失败' 'sha256 校验失败'
assert_log_lacks '16.3 没有 scp' '^scp '
assert_log_lacks '16.4 没有上设备/门禁' '^(ssh|gate) '
unset FAKE_GH_CORRUPT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 17：续跑幂等（同一条命令再跑一次：不改版本、不重复提交、不重打 tag）
# ============================================================================
section "17/18 续跑幂等：同一条命令再跑一次仍然 rc=0，且不产生第二个提交"
setup_fixture
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(device_ok_output 0.2.27)"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
run_release --bump patch
assert_rc '17.1 第一轮退出码 0' 0
HEAD_AFTER_FIRST="$(git_fx rev-parse HEAD)"
COMMITS_AFTER_FIRST="$(git_fx rev-list --count HEAD)"
TAG_SHA_AFTER_FIRST="$(git_fx rev-parse 'v0.2.27^{commit}')"
: > "${FAKE_LOG}"
# 续跑必须用**同一个版本号**：--bump patch 每次都会从当前版本再算一个新版本（0.2.27 → 0.2.28），
# 那是"发新版本"而不是"续跑"；脚本所有失败提示里给出的也都是 --version <目标版本>。
run_release --version 0.2.27
assert_rc '17.2 第二轮（续跑，--version 0.2.27）退出码 0' 0
assert_eq '17.3 没有产生第二个提交' "${HEAD_AFTER_FIRST}" "$(git_fx rev-parse HEAD)"
assert_eq '17.4 提交数没变' "${COMMITS_AFTER_FIRST}" "$(git_fx rev-list --count HEAD)"
assert_eq '17.5 tag 没被移动/重打' "${TAG_SHA_AFTER_FIRST}" "$(git_fx rev-parse 'v0.2.27^{commit}')"
assert_out_has '17.6 说明「已是该版本，跳过改版本行」' '已是 0\.2\.27'
assert_out_has '17.7 说明 tag 续跑' '续跑'
assert_log_lacks '17.8 续跑没有再跑 cargo update' '^cargo update'
assert_log_has '17.9 续跑仍然跑了 cargo check --locked' '^cargo check --workspace --locked --offline'
assert_log_has '17.10 续跑仍然等 CI（两个 run 都绿）' 'gh run list --workflow=release\.yml'
assert_log_has '17.11 续跑仍然跑门禁' '^gate '
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 场景 18：本机 webui/dist 过期（0.2.68 门禁假红事故）→ preflight 自动重建后再发版
# ============================================================================
section "18/18 本机 webui/dist 过期：preflight 自动重建，不让门禁拿旧参考件误判"
setup_fixture
export FAKE_DEVICE_SCRIPT_LOG="${WORK}/device-script.sh"
export FAKE_SSH_OUT="$(device_ok_output 0.2.27)"
export KHAEN_RELEASE_GATE_SCRIPT="${GATE_SH}"
touch -t 202601010000 "${FIXTURE}/webui/dist/index.html"
touch -t 202601020000 "${FIXTURE}/webui/src/main.ts"
run_release --bump patch --dry-run
assert_rc '18.1 过期时 --dry-run 仍退出 0' 0
assert_out_has '18.2 dry-run 说明真跑会先重建旧 dist' 'DRY-RUN.*本机 webui/dist 比前端源码旧.*pnpm build'
assert_log_lacks '18.3 dry-run 不调用 pnpm（零写）' '^pnpm '
assert_eq '18.4 dry-run 不重建 dist（mtime 仍旧于源码）' 'newer' "$([[ "${FIXTURE}/webui/src/main.ts" -nt "${FIXTURE}/webui/dist/index.html" ]] && printf newer || printf older)"
run_release --bump patch
assert_rc '18.5 过期时真跑自动重建并成功' 0
assert_out_has '18.6 真跑日志说明检测到旧 dist' '本机 webui/dist 比前端源码旧'
assert_log_has '18.7 真跑在发版前调用 pnpm build' '^pnpm build \(cwd=webui\)'
assert_out_has '18.8 重建后正常完成并打印门禁 PASS 3' '门禁 PASS 3'
assert_eq '18.9 重建后 dist 不再旧于源码' 'older' "$([[ "${FIXTURE}/webui/src/main.ts" -nt "${FIXTURE}/webui/dist/index.html" ]] && printf newer || printf older)"
assert_eq '18.10 重建只动 ignored dist，工作树仍干净' '' "$(git_fx status --porcelain)"
unset FAKE_DEVICE_SCRIPT_LOG FAKE_SSH_OUT KHAEN_RELEASE_GATE_SCRIPT

# ============================================================================
# 汇总
# ============================================================================
printf '\n=========================================\n'
if (( FAIL == 0 )); then
  printf 'TEST: PASS（%d 项断言全过）\n' "${PASS}"
  printf '范围：release.sh 的 10 步编排、失败分支、顺序判据、允许清单、dry-run 零写、默认不解除静音。\n'
  printf '不在范围（要真环境）：真 push、真 CI、真设备装机/重启/门禁、真 gh 下载——见 docs/RELEASE.md §11 的 NOT_RUN。\n'
  exit 0
fi
printf 'TEST: FAIL（%d 项通过，%d 项失败）\n' "${PASS}" "${FAIL}"
for name in ${FAILED_NAMES[@]+"${FAILED_NAMES[@]}"}; do printf '  - %s\n' "${name}"; done
exit 1
