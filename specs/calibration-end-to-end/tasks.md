# 校准端到端交付：实施任务清单（检查卡）

> 设计依据：`design.md`（用户 2026-12-23 已确认）。需求编号见 `requirements.md`；F 编号见 `HANDOFF/20261223-khaen-calibration-closure/REPORT.md`。
> 使用规则：**一次只做当前未勾选的第一张卡**。先写/运行能暴露问题的测试确认失败，再改实现，再跑同一测试与门禁；通过且留下证据后才把 `[ ]` 改为 `[x]`。未获用户确认本清单及实施授权前不改产品代码。
> 写范围按 `khaen/AGENTS.md`：只改本卡列出的文件；公共文件（根 `Cargo.toml`/`Cargo.lock`、crate `lib.rs`、路由注册、共享 store）由 lead/集成人统一改动。不得改旧 `CalibrationView.vue`，不得用 raw 绕过合并应用，不得放宽真实分析/预算/质量校验。

## 全局完成定义（每张卡都适用）

- [ ] 复现失败已记录（失败测试名、断言/日志摘要、运行时间）；未复现不得直接改产品代码。
- [ ] 只改本卡写范围；发现别人未提交改动先停并报告，不覆盖、不 stash。
- [ ] `cargo fmt -p <相关 crate>`、`cargo clippy -p <相关 crate> --offline --all-targets -- -D warnings`、`cargo test -p <相关 crate> --offline` 退出码为 0；前端卡跑对应类型检查/单元测试。
- [ ] 涉及 HTTP/磁盘的卡用真实 HTTP + 临时目录 + 真实求解器/编译器验证，不以单测或 202/提交成功替代终态。
- [ ] 不操作真实设备、不出声、不部署、不 push、不新建 worktree；设备生效/声学复测写 NOT_RUN。

---

## M1：单点软件闭环（先交这一组，按顺序勾选）

### [x] M1-01 一次性安全测试栈与隔离闸门（前置：无）
- **允许修改**：`crates/daemon/tests/calibration_e2e_closure.rs`（新建）、`e2e/lib/stack.ts`、`e2e/tests/calibration-closure.spec.ts`（新建），若需公共 helper 由 lead 改 `e2e/lib` 的其他文件。
- **需求**：R7.3、设计 §8；安全前提 REPORT §1.2。
- **复现/验收**：测试栈显式设置 `KHAEN_RT_TARGET=process`、`KHAEN_MOTU_DISABLE=1`、`KHAEN_APPLY_ON_START=0`、`KHAEN_PLAN_WATCH=0`、`KHAEN_UPDATE=off`、`KHAEN_CAL_BACKEND=offline`、`KHAEN_CAL_MEASURE_TOOL=fake`、`KHAEN_CAL_MEASURE_PROGRAM=NO_EXTERNAL_WORKER_ALLOWED`、`KHAEN_CAL_MEASURE_RT_HOST_UNIT=off`；启动前断言外部 worker/设备/服务控制不可达，缺失任一项即拒绝启动。先写一个故意漏掉 `KHAEN_CAL_MEASURE_TOOL` 而失败的测试，再补守护使通过。仅 `offline` 不算隔离。
- **完成**：临时目录测试栈可起停并清理；隔离缺失测试失败、配置完整测试通过；日志落证据目录。

### [x] M1-02 测量捕获不可变保存（修 F2）（前置：M1-01）
- **允许修改**：`crates/daemon/src/calibration/measure_job.rs`、`crates/daemon/src/calibration/store.rs`（或实际 capture/index 模块）、`crates/daemon/tests/calibration_e2e_closure.rs`、`crates/daemon/tests/calibration_measure_only.rs`。
- **需求**：R2（测点身份/原始录音保留）、R3、设计 §4.1。
- **复现**：同工程同通道分别测位置 A、B，模拟采集内容不同；旧代码会覆写同一文件且第二次报 `E_MEASURE_CAPTURE`（用真实 HTTP + FakeMeasure 复现）。
- **完成**：每次采集先写独立 `capture_id` 目录、回执与 manifest，校验 sha256 成功后再原子更新有效索引；A、B 回读内容分别与各自输入一致；重测 B 中途失败不破坏已提交 A、B；删除/破坏任何校验让测试失败，不得移除校验。

### [x] M1-03 测量输入的设备档案来源与活动流程锁定（F9 后端部分）（前置：M1-02）
- **允许修改**：`crates/daemon/src/calibration/measure_job.rs`、`crates/daemon/src/calibration/api.rs`（仅测量相关 handler/模型）、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R3.2、R4.5、设计 §5。
- **复现**：无有效麦克风档案时测量仍由 worker 隐式用缺省，接口不说明来源；活动测量时切工程/通道/电平/草稿被接受或晚到结果写进新工程。先写失败测试。
- **完成**：测量请求必须解析并记录有效档案 ID/版本或明确拒绝缺省路径（不再静默缺省）；活动流程期间服务端拒绝冲突切换（409 带当前活动任务），异步完成只允许写回原 `project_id + job_id/capture 世代`，不匹配丢弃/隔离；不匹配响应不更新索引。

### [x] M1-04 求解输入快照与任务真实终态（修 F3）（前置：M1-03）
- **允许修改**：`crates/daemon/src/calibration/solve_job.rs`、`crates/daemon/src/calibration/store.rs`、`crates/daemon/src/calibration/api.rs`（仅 solve job handler/详情模型）、`crates/daemon/tests/calibration_e2e_closure.rs`、`crates/daemon/tests/calibration_solve.rs`、`crates/daemon/tests/calibration_jobs.rs`。
- **需求**：R1（202 非完成）、R4.1、R4.4、R4.5、设计 §4.2、§5。
- **复现**：提交求解后立即轮询只看到受理；或在求解进行中改工程/曲线后结果混用新旧输入。先写失败测试暴露 202 被当终态及非冻结输入。
- **完成**：受理时在同一锁内冻结工程测量/目标/配置/预算到 `solves/<job_id>/inputs/` 并记录摘要；求解器只读该冻结快照；状态由真实任务推进 `queued/running/succeeded/failed/cancelled`，`succeeded` 只由真实求解完成并发布产物后给出；轮询最终必须观察到 `succeeded` 与产物摘要；输入变更只标记旧解失效（含原因和重算范围），不改变已提交结果。

### [x] M1-05 每次求解的不可变产物 bundle 与只读下载（修 F4 后端身份）（前置：M1-04）
- **允许修改**：`crates/daemon/src/calibration/solve_job.rs`、`crates/daemon/src/calibration/solution_bundle.rs`（新建，若需注册由 lead 改 `mod`）、`crates/daemon/src/calibration/api.rs`（solves 下载/摘要 handler）、`crates/daemon/src/calibration/backend.rs`（仅 solve 产物路径）、`crates/daemon/tests/calibration_solve.rs`、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R5.1、R6.1、设计 §4.2。
- **复现**：同工程先后求解 J1、J2；旧实现按工程当前 `solution/solution.json` 下载，J1 下载得到 J2 字节（双解测试）。
- **完成**：`solution.json`、raw plan、manifest、每组/每位置报告均写入 `solves/<job_id>/` 并记录 sha256；下载/摘要接口只读该 job bundle 并逐项对账（job、solution_sha256、manifest），不读工程当前文件；双解后分别下载 J1/J2 字节与摘要互不串；缺失/摘要不符返回 409/404 明确错误，不降级读当前文件。

### [x] M1-06 求解请求预算字段 60 ms 受理、回显与显式拒绝（前置：M1-04）
- **允许修改**：`crates/daemon/src/calibration/api.rs`（create_job/solve_inputs_json）、`crates/daemon/src/calibration/solve_job.rs`（请求模型）、`crates/daemon/tests/calibration_e2e_closure.rs`、`crates/daemon/tests/calibration_jobs.rs`。
- **需求**：R4.2、设计 §5。
- **复现**：48 kHz 有效工程填 `total_latency_budget_ms: 60` 真实 HTTP 返回 400（REPORT 已复现，测试固化为失败用例）。
- **完成**：合法 60 ms 返回 202 且任务详情分开回显请求、有效限额及来源；留空兼容旧请求；负数/0/非数字/未知字段返回 422/400 明确字段，不静默忽略；不把准入通过说成已按预算重设计。

### [x] M1-07 最终编译的预算/模型/硬上限复核与双身份记录（前置：M1-05、M1-06）
- **允许修改**：`crates/daemon/src/calibration/model_artifact.rs`、`crates/daemon/src/calibration/backend.rs`（仅合并编译/校验）、`crates/daemon/src/calibration/solve_job.rs`（仅求解编译记录）、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R4.3、R6.1、设计 §4.3 第 3 步、§7。
- **复现**：构造最终合并图超预算/超硬上限或样本率不符，旧实现只检查求解图或未区分 `raw_plan_sha256` 与 `graph_id`；写失败测试。
- **完成**：求解和最终合并编译两处分别核对实际采样率、用户约束、模型设置、引擎硬上限并说明各自作用；最终图再次校验，超限在引擎准备/写盘前拒绝；记录区分解题原始 plan 摘要与实际编译图 `graph_id`；测试覆盖边界通过、超限拒绝、采样率不符拒绝。

### [x] M1-08 目标曲线保存/回读版本与按求解绑定对比（修 F1 后端部分）（前置：M1-05）
- **允许修改**：`crates/daemon/src/calibration/targets.rs`（或 targets handler 所在模块）、`crates/daemon/src/calibration/api.rs`（仅 targets/compare）、`crates/daemon/tests/calibration_targets.rs`、`crates/daemon/tests/calibration_compare.rs`、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R4.1、R4.5、R5.1、R5.3、设计 §4.2、§4.4。
- **复现**：求解后另存同组新曲线（或同组多条现行曲线），旧对比按最新曲线或文件时间混入新目标；写失败测试。
- **完成**：保存曲线返回并回读版本/ID，求解绑定当时曲线版本/ID；对比只读取该 solve bundle 绑定的测量、目标 ID/版本与预测，后存新曲线不改变 J1 对比；缺失/过期给出明确原因；仅有 PEQ 预测时标“基于测量的 PEQ 预测（未包含未建模处理）”，不得标应用后复测。

### [x] M1-09 合并应用操作日志、幂等与求解身份/配置复核（修 F4/F5/F6/F8 后端）（前置：M1-05、M1-07）
- **允许修改**：`crates/daemon/src/calibration/operations.rs`（新建）、`crates/daemon/src/calibration/model_artifact.rs`、`crates/daemon/src/calibration/backend.rs`（仅 apply 入口）、`crates/daemon/src/calibration/api.rs`（apply/operation handler）、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R6.1、R6.2、R6.3、R6.4、设计 §4.3。
- **复现**：双解场景用 J1 名义 apply 旧代码读到 J2（或同 `intent_id` 双击写两次版本/覆盖回滚基线）。先写失败测试。
- **完成**：apply 以 `(job_id,intent_id,expected_model_version)` 受理并持久化 `operations/<op_id>.json`；同工程同 intent 返回同一 op，不重复加版本/覆盖基线；新 intent 在操作未终结或版本不匹配返回 409 带当前事实。校验并加载只来自 `solves/<job_id>/` bundle 的冻结解；以当前已提交模型为基础保留路由/分频/低音管理/用户设置生成最终图；在创建快照、引擎准备、模型写入前任一项不符即拒绝并明确差异；写盘失败可证未切换则 failed，不确定则 needs_reconcile，绝不自动切 raw；raw 状态独立记录。

### [x] M1-10 合并应用后实际运行图读回与回滚操作（前置：M1-09）
- **允许修改**：`crates/daemon/src/calibration/operations.rs`、`crates/daemon/src/calibration/readback.rs`（新建或复用现有读回）、`crates/daemon/tests/calibration_e2e_closure.rs`、`crates/daemon/tests/model_calibration.rs`。
- **需求**：R6.3、R6.4、R6.5、设计 §4.3 第 4–5 步及回滚流程。
- **复现**：提交模型成功但读回失败/返回旧 `graph_id` 时旧实现可能报成功；或无法回滚、盲目回滚覆盖新 apply。先写失败测试。
- **完成**：apply 提交后 `applied_unverified`，只有实际运行图与 `expected_graph_id`、新版本一致才 `succeeded`；读回失败/不一致保留可对账状态不报成功。服务端计算 `can_rollback` 与原因；回滚目标必须是当前生效且模型版本仍为其产生的成功 apply，同锁校验后恢复精确旧模型字节/sha 与旧图并读回确认；若有更新 apply 成功拒绝盲目回滚并列出可用目标；状态不确定为 needs_reconcile。磁盘旧备份字节在刷新/重启后可复核。

### [x] M1-11 工程状态聚合与操作对账接口（前置：M1-03、M1-04、M1-05、M1-10）
- **允许修改**：`crates/daemon/src/calibration/api.rs`（只读 GET state/operation）、`crates/daemon/src/calibration/store.rs`（聚合只读）、`crates/daemon/tests/calibration_e2e_closure.rs`、`e2e/lib/stack.ts`。
- **需求**：R3.3、R6.3、R6.5、设计 §4.4。
- **复现**：旧页面刷新只能重新拼多个最新文件，无法得知活动 job、已完成测点、等待确认的测点、当前 apply/回滚及未知操作；写失败测试断言 state 字段缺失或读最新文件。
- **完成**：`GET /api/calibration/projects/{id}/state` 从磁盘/任务事实返回工程身份、活动任务与世代、捕获/测点及确认状态、最近求解及产物摘要、最近与进行中操作、当前模型版本/期望与实际图、可回滚性及原因；对账接口可查同 `intent_id`/op；只读，不触发出声/求解/应用；重启后结果一致。

### [x] M1-12 前端 API 与校准状态恢复/输入锁/晚到响应隔离（主视图，不走 raw）（前置：M1-11）
- **允许修改**：`webui/src/stores/calibV3.ts`、`webui/src/api/calibration.ts`（若存在）、`webui/src/types` 中校准类型（只加字段）、对应前端单测文件；不改旧 `CalibrationView.vue`。
- **需求**：R3.2、R3.3、R3.4、R6.3、R6.5、设计 §6。
- **复现**：旧控制器等待移麦不锁新测量、可切工程继续跑；只靠定时器本地状态，刷新/断网后把“提交成功”当结果；旧单测可先运行定位失败并固化。
- **完成**：首次进入及刷新从 state 接口恢复工程/活动任务/测点/求解/操作事实，无法唯一确定时要求用户选择；活动测量/求解期间禁用切工程/通道/电平/草稿并向后端传上下文世代；异步响应校验 `project_id + job_id/op_id + 世代`，不匹配丢弃不推进 UI；未知/取消中/终态区分，提供按原 job/op/intent 对账，不自动重试写请求。

### [x] M1-13 前端测量采集、移麦确认、曲线保存/回读与预算填写交互（前置：M1-12）
- **允许修改**：`webui/src/views/CalibrationViewV2.vue`、必要的 `webui/src/components` 新/改校准子组件、对应前端单测文件。
- **需求**：R1、R2、R3.1、R4.1、R4.2、R5.1、R5.3。
- **复现**：旧主流程不能清楚显示麦克风档案来源、每个位置独立录音和待确认；预算输入无或错误不显示；求解对比不显示绑定曲线版本。先跑前端测试或真实页面走查并记录失败截图。
- **完成**：页面可填/显示有效设备档案，启动测量显示受理≠完成并看到终态与产物摘要；采集完成核验产物后停在“请移动麦克风并确认下一位置”，确认前不发下一次测量；可保存目标曲线并回读版本/ID；预算字段可留空或填 60 ms 并显示服务端回显的请求/有效限额/来源；错误显示具体位置、通道、原因；对比展示该求解绑定曲线版本和预测类型；未支持 raw（保留高级二次确认入口，不默认）。

### [x] M1-14 前端合并应用/回滚/读回/对账交互与多端一致状态（前置：M1-13、M1-10）
- **允许修改**：`webui/src/views/CalibrationViewV2.vue`、相关校准子组件、`webui/src/stores/calibV3.ts`、对应前端单测文件。
- **需求**：R6.1–R6.5、设计 §6。
- **复现**：旧页面合并应用不展示将改变/保留项、当前版本与可回滚原因；双击/断网重复提交；刷新后状态不一致。先写控制器测试并运行确认失败。
- **完成**：应用前展示改变/保留通道、当前版本、是否可回滚及原因；点击生成并持久化 `intent_id`，按钮在途禁用但以服务端幂等为准；超时/断网/双击按原 op 对账，不新生成；成功只在服务端读回 `succeeded` 后显示；回滚展示目标/恢复版本与原因并同样读回；`applied_unverified`、`needs_reconcile`、未知分别显示并说明含义，不合并成成功/失败；刷新/第二客户端得到同一事实。

### [x] M1-15 真实浏览器单点闭环 E2E 与证据归档（M1 验收）（前置：M1-01 至 M1-14）
- **允许修改**：`e2e/tests/calibration-closure.spec.ts`、`e2e/lib/stack.ts`、`e2e/playwright.calibration-closure.config.ts`（新建，如需要）；证据只写 `HANDOFF/20261223-khaen-calibration-closure/evidence/`，不改产品逻辑。
- **需求**：R1–R6、验收成功链（REPORT §6）、设计 §8。
- **验收**：用一次性隔离栈（FakeMeasure 只替采集设备，真实浏览器→真实 HTTP→真实文件→真实求解器/编译器→测试引擎执行替身）在**同一个工程**连续完成：登录/空状态→确认工程与麦位→测量至终态核对 capture/receipt/manifest→保存并回读曲线→填 60 ms 预算→求解至 succeeded 核对产物与绑定曲线→对比→合并应用核对模型版、实际图、路由/分频保留、实际 PEQ 变化→硬刷新与第二浏览器上下文核对→回滚并读回旧模型/旧图/产物→重启测试栈再核对。保留同 run 的请求/响应、终态、磁盘摘要与页面截图；单点中故意重测失败/双击/断网/写盘失败按测试覆盖或另列子用例。缺陷回填并重开对应卡，不绕过。

## M2：多点、多组与复测（M1 通过后按顺序）

### [x] M2-01 多点等待确认与重测失败保护（前置：M1-15）
- **允许修改**：`crates/daemon/src/calibration/measure_job.rs`、`crates/daemon/src/calibration/api.rs`（测量相关）、`crates/daemon/tests/calibration_e2e_closure.rs`、`webui/src/stores/calibV3.ts`、`webui/src/views/CalibrationViewV2.vue`、`e2e/tests/calibration-closure.spec.ts`。
- **需求**：R2.1–R2.3、R3.1–R3.4。
- **验收**：A、B 不同位置独立保存；每点结束需用户确认已移麦后才可发下一点；重复 ID 拒绝或显式转重测；切工程不带走活动队列；重测失败保留原 A/B；浏览器验证。

### [x] M2-02 多测点拟合：设计点/验证点角色、权重与可解释错误（前置：M2-01）
- **允许修改**：`crates/daemon/src/calibration/solve_job.rs`、求解相关 crate 内仅多点输入适配与报告输出、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R4.4、R4.5。
- **复现/验收**：两设计点加一验证点；改验证点不改变设计拟合系数；缺少必要通道/无设计点/带宽不足/质量不足报具体位置、通道与原因；带限低音炮不用带外未测锚点；有效设计点权重进入结果并可追溯。先写已知答案合成数据测试。

### [x] M2-03 一次求解提交多组目标映射、专用组优先与未覆盖通道保留（前置：M1-08、M2-02）
- **允许修改**：`crates/daemon/src/calibration/solve_job.rs`、`crates/daemon/src/calibration/api.rs`（solve 请求模型）、`crates/daemon/src/calibration/model_artifact.rs`（组保留）、`crates/daemon/tests/calibration_e2e_closure.rs`、`webui/src/stores/calibV3.ts`、`webui/src/views/CalibrationViewV2.vue`。
- **需求**：R4.1、R6.2。
- **复现/验收**：前端 `buildSolveRequest` 每次只构造一个键；后端 `assign_group_curves` 专用组优先 `all`。修复后一次请求可传多组，预览显示专用组优先、未覆盖通道及其原校正是否保留；不得静默遗漏/移除其他组校正；旧单组兼容。

### [x] M2-04 对比图多位置/组/通道选择与旧接口兼容（前置：M2-02、M2-03）
- **允许修改**：`crates/daemon/src/calibration/api.rs`（compare）、`webui/src/views/CalibrationViewV2.vue`、相关对比子组件、`webui/src/stores/calibV3.ts`、`crates/daemon/tests/calibration_compare.rs`、`crates/daemon/tests/calibration_e2e_closure.rs`。
- **需求**：R5.2、R5.3。
- **验收**：同一通道多位置可按位置/组/通道选择，标示角色、权重、覆盖和有效频段；不把不同位置判重复、不擅自只选最后或混合验证点；旧单点接口兼容。

### [x] M2-05 真实浏览器多点 + 多组目标完整闭环 E2E（M2 验收）（前置：M2-01 至 M2-04）
- **允许修改**：`e2e/tests/calibration-closure.spec.ts`、`e2e/lib/stack.ts`；证据写 `HANDOFF/20261223-khaen-calibration-closure/evidence/`。
- **需求**：R2、R4、R5、R6 全量软件验收；设计 §8。
- **验收**：真实浏览器同一工程依次完成 A、B 两点确认与重测失败场景；主箱与低音炮不同目标一次求解；按位置/组/通道对比；合并应用后保存路由/分频/低音管理并刷新/第二客户端核对；回滚恢复旧模型/旧图并重启复核；保留完整证据。

## 明确不做（未获授权）

- [ ] 真实 MOTU/设备控制面写入、真实出声、部署、push、新建 worktree：保持 NOT_RUN，永不作为通过条件。
- [ ] 新算法研究、无关重构、命名清理、扩展 `post_fir`、把 raw apply 变默认：不在本清单。

## 当前进度

- 已确认：需求 1–6 与 7.3（2026-12-23）；技术设计（2026-12-23）。
- 已完成实现任务：M1-01～M1-15、M2-01～M2-04（19/20）。仅剩 M2-05 真实浏览器多点+多组目标完整闭环 E2E；未签收、目标保持 active。
- 2026-12-24 上午补充：M1-04/M1-05 完成（solve-freeze 子任务核心 + lead 接线 apply_solve）。求解受理在 jobs 锁内先冻结 `projects/<id>/solves/<job_id>/inputs`，实际求解只读冻结 work 副本；产物和 manifest 只在 job bundle，下载/解包逐项对账 sha，缺失/篡改明确错误。新增真实 HTTP 测试 `calibration_e2e_closure` 2 passed（202 后破坏 live 输入仍成功并绑定旧目标；J1/J2 各下各的字节且篡改/缺失拒绝）。旧 `calibration_solve` 的实时路径断言已迁移到 bundle，52 passed/1 ignored；全套 daemon 47 suites、1148 passed、0 failed、6 ignored。浏览器旧投影撤销后回归通过：1 passed/54.7s，PEQ 4 bands、回滚逐字节回基线。
- M1-07 进展（未勾）：最终合并前真实 compile + admission 复核落盘，`calibration_final_budget` 5 passed；硬上限/越预算/采样率错配在 prepare/写盘前拒绝，回执区分 raw_plan_sha256、solve_plan_graph_id、final graph_id。未决口径：最终图预算当前取当前已提交 model.total_latency_budget_ms，不自动沿用某次 solve 请求的 60 ms 一次性预算，需产品确认后接线再勾卡。
- M1-12～14 前端部分进展（未勾整卡）：输入锁、晚到响应世代隔离、MicProfile 实际来源/ID/version、曲线保存回读、预算回显/错误已落盘；前端 1192 passed。仍缺完整服务端 state 对账/意图幂等/移麦确认等待等前置与验收，故不提前勾卡。
- 2026-12-24 凌晨补充：M1-03 后端完成。真实 HTTP 回归 6 passed：无有效 MicProfile 在排队前 409 mic_profile_missing 且 FakeMeasure 调用数为 0、无 job；有效 profile 的测量索引新增 `profile_id`（校准/序列号/朝向的 sha256）与 `version`（另覆盖保存的采集设备/updated_at 的 sha256），A/B 独立捕获保留。活动 job 的单任务互斥已有真实 HTTP/后端回归覆盖（第二 job 409 switch_busy + active_job_id）；异步落盘只写原 job/project 的不可变捕获目录，失败不更新索引。
- 2026-12-23 夜补充：真实 Chromium 单点主链场景已实跑通过（测量 succeeded → 目标曲线保存回读 → 预算 60 ms 求解 succeeded → 合并应用版本 24→25、lane 0 四段 PEQ 且路由/分频/低音管理保留 → 刷新恢复 → 第二上下文恢复 → 二次确认回滚 → 模型逐字节恢复基线且版本 24 → 再次刷新仍显示已恢复）。证据在 `HANDOFF/20261223-khaen-calibration-closure/evidence/`，详见 REPORT §8。此结果仅证明该单点主链，**不勾选 M1-15**：前置 M1-03～M1-14 仍缺卡内要求的锁、冻结快照、幂等/丢响应/故障恢复等验收，M2 与真机 NOT_RUN。
- 2026-12-24 09:10 补充（Round 7）：
  - M1-07 已勾：最终合并预检同时尊重当前模型预算与绑定求解请求的显式预算（两者都有取更严，均无则引擎硬上限）；`merged_from_job` 从本 job `solves/<job_id>/snapshot.json` 的 `request.total_latency_budget_ms` 读取，禁止最终合并偷偷放宽求解时用户的 60 ms 约束。新增「1 ms 热延迟无预算可通过、显式 0.1 ms 必拒」单测；`calibration_final_budget` 6 passed。回执记录 `final_graph:{budget_ms,budget_source,budget_samples,latency_samples,...}`，source 路径改为真实 `solves/<job_id>/`。真实浏览器 60 ms 求解→合并应用通过（1 passed/51.3s）。
  - M1-08 已勾：`compare` 优先只读不可变 solve bundle（ `?project=&group=&job=<id>` 可选；缺省取最新成功 bundle），冻结测量/IR、snapshot 绑定的目标曲线（`inputs/targets/<id>.json`，校验 curve_id/content id/group）和该 job 的 solution 预测；工程里后存第三条现行曲线、或再求解 J2，都不改变显式 J1 的 target/曲线。预测响应显式标 `analysis_kind=peq_prediction_from_measured`、`post_apply_remeasurement=false`、`includes_unmodeled_processing=false` 与中文限制标签。旧无 solves/ 的夹具保留 legacy 只读路径；真实 HTTP `calibration_e2e_closure` 2 passed（含 J1/J2 pinned compare）。`calibration_compare` 8、`calibration_targets` 15 passed。
  - 本轮独立门禁：全量 daemon 47 suites、1149 passed、0 failed、6 ignored；fmt --check、strict clippy 全 exit 0；web 仍 typecheck/build/1192 tests 绿（本轮未改 web）。证据：[test-daemon-round7.log]、[browser-round7.log]、SHA256SUMS。
  - 仍未勾：M1-09～M1-14、M1-15 全卡、M2。前端锁/世代/显示为部分实现，不冒充整卡；真实设备/声学 NOT_RUN。
- 2026-12-24 11:20 补充（Round 9 进行中）：
  - M1-11 已勾：state jobs 只聚合本工程（求解 summary.project / 测量 inputs_measure.project），新增 active_task、job_generation 可重读摘要；measurements 保留真实持久 captures；顶层与 measurements 内 awaiting_confirmation 明确指最近成功测量作业，capture_persisted 与 record count来自真实索引；守护进程不持久物理移麦，physical_move_confirmed=null + requires_client_confirmation=true，绝不伪造已确认。GET op/id 与 intent 查询、runtime/operation_views/latest_solve 原契约继续。真实 Chromium 场景 1 passed（1.5m，evidence/browser-run-round9.log）：流程结束真正 kill 并同 stateDir 重启 daemon，重新登录后 model version24/sha 与回滚后一致、latest_operation=rollback succeeded、v2 op=rolled_back/can_rollback false、captures 数保留、新进程 runtime graph/version=null（未 apply 任何图）如实上报。前端恢复与移麦确认交互正在续作，不因后端接口完成而提前勾 M1-12～15。
- 2026-12-24 12:08 补充（Round 9 收尾）：
  - M1-14 已勾：前端 typecheck exit0、node --test 1216/1216、pnpm build exit0。刷新 hydrate 从 state.operation_views/latest_operation_v2 恢复操作（仅 succeeded+reconcile.verified 算已验证，恢复不终结 intent/不自动重发写）；model version 取 model.version，不拿 runtime.version 冒充。应用成功后额外只读 GET 同 op 视图并清掉应用前旧的不可回滚原因，使 can_rollback/rollback_reason/rollback_restore_version 来自服务端；视图应用前后显示当前模型版本、将改变通道、保留路由/分频/低音管理/用户设置、回滚可用性/恢复版本/原因。
  - M1-13 已实现待整卡签收：多测点 succeeded 核验报告/产物摘要后停 awaiting_confirm，用户显式确认（confirmNextPosition）前不发下一点；确认仅本地 localStorage 标 project|job|position|artifactSha、server_recorded:false，重复/并发确认幂等，失败/取消不推进，单点保持原流程。预算区显示服务端 solve.budget_echo：effective_limit_ms、source、plan_latency_ms及请求回显，缺失明确未报告。未在真实浏览器验证多点确认交互（留 M2/后续），故暂不勾 M1-13。
  - 后端补 budget_echo：从冻结请求/真实 solution 的 plan.sample_rate_hz/admission.budget.latency_samples 派生，显式60ms@96k→5760 samples、source=solve_request.total_latency_budget_ms、host_hard_limit_samples=16384；留空→host_admission_hard_limit、约170.67ms@96k；实际plan latency=0ms 如实显示（纯PEQ夹具无额外延迟）。
  - 真浏览器最终回归 1 passed（1.4m，browser-run-round9.log，截图 browser-round9）：真实 UI 可见 budget 60ms/source/plan0ms；应用前当前model24、将改变通道0；应用后当前25、Rollback available → v24、恢复版本24、保留项；重放/CAS/GET op/state；回滚后模型逐字节基线 sha 508ce10fb473 前12、v2 rolled_back；真正杀进程同 stateDir 重启后状态恢复且 runtime null。daemon最终 fmt/clippy exit0、48 suites/1153 passed/0 failed/6 ignored。
  - 未勾/下一步：M1-12 仍缺活动测量 job 从 state.active_task/latest_measure_job 恢复并继续轮询、歧义选择完整验收；M1-13 多点确认只有 controller/node 单测未真浏览器；M1-15 缺 applied_unverified/needs_reconcile 故障浏览器子用例与全卡签收；M2、真机/声学 NOT_RUN。
- 2026-12-24 12:18 补充（Round 10 进行中）：
  - M1-13 已勾：除 Round9 controller 单测外，新增真实 Chromium 多点队列场景（evidence/browser-multipoint-round10.log，**1 passed 17.4s**，截图08-multipoint-await-confirm/09-multipoint-two-captures）：同一工程 multipoint-confirm 排队 A、B，真实 POST 启动 A；A succeeded 并核验产物后 UI 停 measure-position-confirm，1.5s 间隔后测量 POST 仍为1且 state jobs只有A、captures.position_id全A、awaiting_confirmation=A/capture_persisted=true/physical_move_confirmed=null。用户显式点击确认后才发第2次 POST，B succeeded 后 state jobs=2全部succeeded、captures positions=[A,B]、capture_count=2、awaiting_confirmation=B且未自动发第三点。预算生效上限/来源/实际时延、曲线保存回读、MicProfile显示、移麦确认与整卡交互现已覆盖。
  - M1-12 活动测量 job 刷新恢复由 frontend-locking 继续实现中，不提前勾卡；M1-15 待 M1-12 完成后综合验收。
- 2026-12-24 12:42 补充（Round 10）：
  - M1-12 已勾：前端 hydrate 分区恢复（solve/measure 独立，不因本地 solve 跳过活动测量）。state.active_task 本工程 measure queued/running，或 active_job_id+jobs 唯一匹配时，只读 getMeasureJob 校验 job id/顶部 inputs_measure.project，恢复既有轮询到真实终态，不 POST 新测量；跨工程/未报告归属/ID冲突/多匹配/详情不一致/晚到 epoch 均只读警告 measure-recovery-warning，不轮询不污染状态；本地已有测量/重复 hydrate 不重复读/不重复计时器；solve running 恢复续轮询。新增10项单测（refresh-confirm文件共23），前端1226 passed。边界：刷新不重建原多点队列位置/不自动续跑下一测点（符合用户显式确认）。
  - M1-15 已勾（M1 单点软件闭环验收，15/20）：真实 Chromium 全套同 run **3 passed（1.9m）**：隔离缺失拒绝；单点完整链（预算可见生效上限/来源/实际时延、合并应用、实际图/模型版本分离、路由分频保留、实际PEQ4段、重放/CAS/GET对账、刷新/第二客户端、回滚逐字节、真重启）；真实多点队列（A成功停确认、1.5s无第二POST、显式确认才发B、A/B独立落盘、无第三点）。失败/边界子用例另列组件/集成测试：双击/超时保持同意图不重发（前端单测），读回图形不匹配 failed_verify、运行图不可得 needs_reconcile 且同意图重放不二次写/新意图被阻/显式对账匹配后才成功（Rust测试）；新增真实写盘前失败注入（merged-rollback路径被普通文件占用）：prepare失败在任何model/产物/引擎prepare前可证未切换→操作终止 failed（修复原来停在prepared的缺陷）、base=new=原版本、无artifact、无引擎prepare/commit；同意图重放返回同一failed不写，新意图可受理且仍失败不推进模型。未做真实硬件磁盘故障/真机声学，NOT_RUN。
  - M1 全15卡检查完成。M2 只读审计结论：M2-02后端现成多点分类/角色权重/FIR训练有很强实现但默认测试把慢权重回归标ignored，缺HTTP端到端/可解释覆盖验收；M2-03后端 assign_group_curves 已能消费多组且specificity优先，但前端buildSolveRequest仍单键、缺多组映射预览/专用覆盖all明细/未覆盖保留；M2-01缺点管理/显式重测/跨端确认；M2-04 compare完全缺多位置/通道维度；M2-05缺多点+多组真实浏览器闭环。M2 未开始实施/未勾。
- 2026-12-24 13:55 补充（Round 11）：
  - M2-01 已勾：前端 addMeasurementPosition 对队列内重复 position_id 明确拒绝(measure_position_duplicate不push不改旧队列)；savedPositions已有同ID默认拒绝(measure_position_already_saved)，用户显式勾选 measure-position-retake 才允许入队并标本地意图retake_existing=true/retake_server_recorded=false，入队后复位；开始/清理/切工程复位。重测失败/取消保留原A/B，成功才替换该位置并保留其他位置（node测试mock+后端现有merge/report及工具失败早退不写索引）。A/B独立保存+每点等待移卡确认已由真实Chromium多点场景覆盖。
  - M2-02 已勾：solve_job 多点分类/角色/权重/holdout原能力加强验收。默认快速权重已知答案（信息量4:1交换改变系数、结果权重复原，5.18s）替代只靠ignored慢测；显式慢权重旧测仍通过62.85s。无效多点plan错误带真实position/label/role/weight及design/validation计数；fit_peq错误保留solver原因+group+真实通道/位置身份；质量门补真实failing channels/位置来源；带宽不足窄带已知答案报具体通道/位置原因；带限低通fit_group级输入仅带内实测不造带外锚点。报告每通道fit统计新增design_position_residuals仅design，不改写旧holdout/validation统计；多点+post-FIR明确不支持不静默降级。未声称真实带限测量→analysis→HTTP全链。
  - M2-03 已勾：后端assign_group_curves已知答案3测+preview builder；solution.solve.group_mapping_preview实际落盘并由lead api.rs job_detail只读透传，真实HTTP detail front/all两组两通道均explicit_specific/is_dedicated_override/overrides_all/fit_executed=true；preview含declared_groups/channels[]/unprocessed_channels[{preserved_model_correction:true}]；合并测试逐字段确认未处理model channel2/3原id/sink/index/role/name/HPF/LPF/design mode保留。前端buildSolveRequest/startSolve发完整group_curves map，逐派生组选择UI(solve-group-map-curve-*)，清空组不发送/全部清空不用旧单组兜底，保留旧单组兼容；解析并展示专用覆盖all/fallback all/未处理通道保留/缺失不伪造。真实browser多组UI仍待M2-05。
  - M2-04 已勾：compare.rs纯加法 position_id/dac可选，旧curves{measured,target,predicted}+summary保留；根selection{...status,reason...}+positions[]角色/权重/holdout/design_included/reasons；每位置通道分别读同DAC多位置IR不合并且measured/predicted为旧同形单通道块，target为组级整条；validation/holdout predicted=null reason=predicted_unavailable_holdout绝不进design预测；多design未选 selection.status=ambiguous/position_ambiguous且根三曲线null不取最后/不混；not_found稳定，非法dac/空position400；缺失/畸形bundle稳定原因不回落live；旧单点走legacy_single_point+元数据null原因。calibration_compare 11 passed（新3），compare lib10，closure2。前端类型/query解析positions/selection/coverage/valid_band/valid_band_reason/channel.reasons，store选择状态改选作废旧响应，UI compare-positions/compare-position-select/compare-dac-select/compare-position-row/channel/coverage/频段及歧义/holdout文案；新增9项M2 mapping/compare/retake测试。真实browser多位置对比UI仍未走查→归M2-05。
  - 本轮集成验证：daemon fmt/clippy exit0，全量48 suites、1166 passed、0 failed、6 ignored；前端typecheck exit0、1235 tests全pass、pnpm build exit0(index-BNLh_H_r.js)；最终binary嵌入最终dist后旧M1浏览器全套回归3 passed(1.7m)无退化。M2-05 尚未写真实浏览器多点+多组/验证点/权重/多位置选择闭环，故不勾、不宣称目标完成。
- 2026-12-24 11:00 补充（Round 8）：
  - M1-09 已勾（新意图路径）：`operations.rs` 持久化 `projects/<project>/operations/<op_id>.json`（`khaen-calibration-operation/v2`，prepared/committing/applied_unverified/succeeded/failed/failed_verify/needs_reconcile/rolled_back）。POST /api/model/calibration 的 job 请求带 `intent_id`+`expected_model_version` 时，同 intent 在读取 bundle/编译前即返回原成功回执或同一未决 op，不二次写；CAS 不符 409 model_version_conflict、未决 op 409 operation_in_progress/operation_not_terminal；冻结 bundle 身份/配置/最终预算仍先校验。兼容旧 `{"job"}` 与直接产物 body 保留但不产生 v2 op（新 UI 永远走三字段路径，此兼容口是残余边界，不可作为客户端验收路径）。
  - M1-10 已勾：合并 apply 提交后先把 applied_unverified 与原回执落盘再读回；只有实际运行图 graph_id 等于本次提交且 status.actual_version 等于 commit 回执的运行图版本才 succeeded。**实际控制面版本计数与 model.json config_version 不同**（E2E 实测运行图1/model25），操作持久化 `runtime_version` 单独核对，不以模型版本冒充运行版本。读回缺失/不一致分别 failed_verify/needs_reconcile 不报成功；显式 POST reconcile 只在重新读回匹配后推进；回滚成功后 apply 操作推进 rolled_back，模型/图读回确认与逐字节恢复由真实浏览器覆盖。
  - 真实验证：Chromium M1-15 场景 1 passed (1.0m)，E2E 新增断言真实 POST 三字段、同 intent 重放同 op/不加版本、stale CAS 409、GET op-by-id/by-intent、state operation_views/latest_solve/measurements、回滚后 v2 rolled_back。daemon 全量/ fmt / clippy 见 REPORT §11。前端 typecheck、1203 tests、pnpm build 全绿。
  - 仍未勾：M1-11（state 已加 runtime/latest_solve/measurements/operation_views，但 pending 确认与跨重启完整恢复未验收）、M1-12～M1-14（前端 apply 意图/读回/可见对账已落地；刷新自动恢复操作、预算有效限额来源、移麦确认交互、应用前变更/保留概览与 rollback 按钮用服务端 can_rollback 仍缺）、M1-15 全卡（当前仅单点主链+幂等读回；故障/重启子用例未覆盖）、M2。真机/声学/真实设备 NOT_RUN；E2E 仅 debug 构建显式环境开关下由零输入块引擎替身驱动块边界，不是实际声学或生产出声。
- 2026-12-24 14:44 补充（Round 12）：
  - **M2-05 未勾（总进度仍 19/20）**：新增并单测通过真实 Chromium M2 闭环场景（2.2m）：同工程真实浏览器 A/B 两测点（A design/1.0，B validation/0.6，通道0,1,7；A成功停确认、显式确认后B、共6条真实捕获）→ UI 分别为 all/sub 保存不同曲线并逐组映射 → 真实 solver 一次求解 succeeded（all用于front主箱=fallback_all，sub专用覆盖，三通道全部fit）→ step4真实多位置/通道选择器→合并应用保留路由/分频/低音管理→硬刷新及第二浏览器context核对→二次确认回滚到基线逐字节→同stateDir真重启后模型/回滚/捕获/runtime事实复核。
  - **真实缺陷修复**：多组多点求解产物冻结6条WAV+IR约28MB；backend.rs 的 sync() 原先每个终态GET都重新完整哈希bundle，job_detail一次调用多次sync，1Hz轮询使调试daemon单核饱和、认证请求>10s超时。现仅在 manifest.json 尚未登记时做完整校验，已验bundle后续只读轻量report元数据。修复后同一真实浏览器用例2.2m通过；daemon fmt/clippy绿、48 suites/1166 passed/0 failed/6 ignored。
  - M2-05剩余缺口（不提前签收）：真实浏览器验证了重复已保存A未勾选时拒绝、显式retake仅本地标记入队且不写服务端；但未在真实浏览器让显式重测走到工具/分析终态失败并核对旧A/B保留（该失败/取消保护目前仅自动测试覆盖）。浏览器对比仅实际选择A及dac0，未实际切B/holdout或sub组；多位置holdout与多组由后端/前端自动测试覆盖。真机/声学/部署/push仍NOT_RUN。Goal保持active。

- 2026-12-24 15:17 补充（Round 13，M2-05 签收）：真实 Chromium 扩展场景通过 2.9m：A/B 两点真实确认后，未授权重复被拒；清空已完成本地草稿，显式重测 A（草稿填回A的design/1.0身份）真实 POST 202 启动，再经真实 UI 取消；新 job 终态 cancelled，旧 A/B 六条捕获与取消前逐项相等（成功才替换）。terminal failed 的工具/分析失败保护继续由既有自动测试覆盖；浏览器验收用真实取消覆盖未成功重测路径，未伪称观测到 failed。
- Round13 对比真实UI实走：A/all/dac0 有实测/目标/预测；切 B/all/dac0，HTTP selection=B、role=validation、design_included=false、predicted=null、coverage.predicted_points=null、reasons.predicted=predicted_unavailable_holdout，页面 holdout 警告及预测不可用原因可见；切 sub 组自动默认唯一 design A，再选 dac7，sub A ch7 measured/target/predicted 非空、预测点数>0、目标与 all 不同。随后合并应用/第二客户端/回滚/真重启保持通过。
- Round13 只改 e2e/tests/calibration-closure.spec.ts 与交接文档；Round12 的 backend bundle 校验缓存修复保持，未改新算法/设备/部署。全量浏览器结果、三段门禁、证据归档与逐项复核见 REPORT §16 和 Round13 日志/截图；目标可在最终全套绿后复核 complete。
