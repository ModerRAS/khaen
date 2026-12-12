# deps fixture —— 依赖方向门禁的自我证明

每个 `manifests/*.txt` 配一份 `root/`（假的 host / rt-host 源码树），用 `rt-check deps --root root --manifest manifests/X`
跑：

| 清单 | 期望 | 说明 |
| --- | --- | --- |
| pass.txt | PASS | RT 模块只依赖 RT 模块（含 `use super::command::X` 解析到更深一层模块文件的情况） |
| fail.txt | FAIL C-DEP | `rt_bad.rs` 引用 `host/src/control_thing.rs`；`needy.rs` 用 `use super::ControlThing` 命中父模块 `rt-host/src/control/mod.rs`（[exclude]） |
| allow.txt | PASS | fail.txt + `[allow-dep]` 两条带理由的基线（`--strict` 下仍然 FAIL） |
| stale.txt | FAIL C-DEP-STALE | 基线指向的引用已不存在（豁免不得腐烂） |
| scope.txt | FAIL C-DEP-SCOPE | 基线右端不是 [exclude]（必须是控制面模块） |
| noreason.txt | FAIL C-NOREASON | 基线条目没写理由 |

fixture 里的 .rs 只做文本扫描，不参与编译。
