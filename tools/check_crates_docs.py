#!/usr/bin/env python3
"""核对 docs/CRATES.md 的 crate 清单、接线分类与真实 Cargo 工作区一致。

为什么要有这个脚本：CRATES.md 里「哪些 crate 在发布件链路上、哪些只经 khaen dev、
哪些没有任何可执行文件引用」是跨 crate 的全局事实。代码加了 crate / bin / normal 依赖
而文档没改，就会误导。这里用 `cargo metadata --no-deps` 重新计算分类，再与
docs/CRATES.md 的总表逐行比对；CI 的 "Crate docs wiring check" 步骤直接跑本脚本。

口径（与 docs/CRATES.md 一致）：
- 工作区成员 = cargo metadata 的 workspace_members（--no-deps 不拉第三方包）。
- 产品运行时链 = 从 khaen-daemon / khaen-rt-host 经 normal 依赖可达，或 khaen-cli 本身。
- 开发期工具 = 从 khaen-cli 经 normal 依赖可达但不是产品运行时链（只经 khaen dev 进入）。
- 独立工作区工具 = 以上之外、有自己的 [[bin]] 目标的成员（khaen-bench、xtask）。
- 离线研究库 = 其余成员（没有任何 bin 引用，也没有被产品/工具链路引用）。
- dev-dependencies / examples / 测试不算接线。

同时检查 docs/CRATES.md、README.md、docs/{DESIGN,OBSOLETE,CLI}.md 与各 crate README
中的本地 Markdown 链接目标存在。
"""
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOC = ROOT / 'docs' / 'CRATES.md'
LABELS = ('产品运行时链', '开发期工具', '独立工作区工具', '离线研究库')
PRODUCT_ROOTS = ('khaen-daemon', 'khaen-rt-host')
CLI = 'khaen-cli'


def fail(msg):
    print('CRATES check: ' + msg, file=sys.stderr)
    sys.exit(1)


def cargo_metadata():
    base = ['cargo', 'metadata', '--no-deps', '--format-version', '1']
    for extra in (['--offline'], []):
        try:
            r = subprocess.run(base + extra, cwd=ROOT, capture_output=True, text=True,
                               encoding='utf-8', timeout=120)
        except FileNotFoundError:
            fail('cargo not found in PATH')
        except subprocess.TimeoutExpired:
            fail('cargo metadata timed out')
        if r.returncode == 0:
            return json.loads(r.stdout)
    fail('cargo metadata failed: ' + r.stderr.strip()[:400])


def tracked_manifests():
    """只认 main 已提交的成员清单（git 索引）：工作树里别人未提交的新 crate 不要求文档先写。"""
    r = subprocess.run(['git', '-C', str(ROOT), 'ls-files', '-z', '--', 'crates', 'xtask'],
                       capture_output=True)
    if r.returncode != 0:
        fail('git ls-files failed: ' + r.stderr.decode('utf-8', 'replace').strip()[:200])
    files = r.stdout.decode('utf-8').split('\0')
    pat = re.compile(r'^(crates/[^/]+|xtask)/Cargo\.toml$')
    return {(ROOT / f).resolve() for f in files if pat.match(f)}


def classify(meta):
    tracked = tracked_manifests()
    members = set(meta['workspace_members'])
    pkgs = {p['name']: p for p in meta['packages']
            if p['id'] in members and Path(p['manifest_path']).resolve() in tracked}
    adj = {n: set() for n in pkgs}
    for n, p in pkgs.items():
        for d in p['dependencies']:
            if d.get('kind') is None and d['name'] in pkgs:
                adj[n].add(d['name'])

    def reach(roots):
        seen = set()
        stack = list(roots)
        while stack:
            x = stack.pop()
            if x in seen:
                continue
            seen.add(x)
            stack.extend(adj.get(x, ()))
        return seen

    product = reach(PRODUCT_ROOTS) | {CLI}
    dev = reach([CLI]) - product
    rows = {}
    for name, p in pkgs.items():
        d = Path(p['manifest_path']).parent.resolve().relative_to(ROOT.resolve()).as_posix()
        has_bin = any('bin' in t['kind'] for t in p['targets'])
        if name in product:
            label = LABELS[0]
        elif name in dev:
            label = LABELS[1]
        elif has_bin:
            label = LABELS[2]
        else:
            label = LABELS[3]
        rows[d] = (name, label)
    return rows


def parse_doc():
    if not DOC.is_file():
        fail('missing docs/CRATES.md')
    detail = {}
    summary = {}
    errors = []
    for lineno, line in enumerate(DOC.read_text(encoding='utf-8').splitlines(), 1):
        s = line.strip()
        if not s.startswith('|') or not s.endswith('|'):
            continue
        cells = [c.strip() for c in s.strip('|').split('|')]
        if len(cells) < 2 or cells[0] not in LABELS:
            continue
        if cells[1].isdigit():
            summary[cells[0]] = int(cells[1])
            continue
        if len(cells) < 3:
            continue
        d = cells[1].strip('`')
        pkg = cells[2].strip('`')
        if d in detail:
            errors.append(f'CRATES.md:{lineno}: duplicate row for {d}')
        detail[d] = (pkg, cells[0])
    return detail, summary, errors


LINK_RE = re.compile(r'\[[^\]]*\]\(([^)\s]+)\)')


def link_files():
    files = [DOC, ROOT / 'README.md', ROOT / 'docs' / 'DESIGN.md',
             ROOT / 'docs' / 'OBSOLETE.md', ROOT / 'docs' / 'CLI.md']
    for p in sorted((ROOT / 'crates').glob('*/README.md')):
        files.append(p)
    xt = ROOT / 'xtask' / 'README.md'
    if xt.is_file():
        files.append(xt)
    return files


def check_links():
    errors = []
    for p in link_files():
        if not p.is_file():
            continue
        txt = p.read_text(encoding='utf-8')
        txt = re.sub(r'```.*?```', '', txt, flags=re.S)
        txt = re.sub(r'`[^`\n]*`', '', txt)
        for m in LINK_RE.finditer(txt):
            t = m.group(1).strip('<>')
            if t.startswith(('http://', 'https://', '#', 'mailto:')):
                continue
            target = t.split('#', 1)[0]
            if not target:
                continue
            if not (p.parent / target).resolve().exists():
                errors.append(f'{p.relative_to(ROOT)}: broken link {t}')
    return errors


def main():
    expected = classify(cargo_metadata())
    detail, summary, errors = parse_doc()
    for d, (pkg, label) in sorted(expected.items()):
        if d not in detail:
            errors.append(f'CRATES.md 缺行：{d}（应为 {label}）')
            continue
        got_pkg, got_label = detail[d]
        if got_pkg != pkg:
            errors.append(f'{d}: 包名写的是 {got_pkg}，实际 {pkg}')
        if got_label != label:
            errors.append(f'{d}: 分类写的是 {got_label}，实际 {label}')
    for d in sorted(set(detail) - set(expected)):
        errors.append(f'CRATES.md 多行：{d}（不是当前工作区成员）')
    counts = {label: 0 for label in LABELS}
    for _, label in expected.values():
        counts[label] += 1
    for label in LABELS:
        if label not in summary:
            errors.append(f'CRATES.md 缺汇总行：{label}')
        elif summary[label] != counts[label]:
            errors.append(f'CRATES.md 汇总「{label}」写的是 {summary[label]}，实际 {counts[label]}')
    errors.extend(check_links())
    if errors:
        for e in errors:
            print('ERROR: ' + e, file=sys.stderr)
        print(f'CRATES check FAILED: {len(errors)} 个问题', file=sys.stderr)
        sys.exit(1)
    print('CRATES check OK: ' + ' / '.join(f'{k} {counts[k]}' for k in LABELS))


if __name__ == '__main__':
    main()