# khaen daemon HTTP API 合同（工程版 v1.2，2026-11-26）

> 本文件是**前端（webui/）与后端（crates/daemon/）之间的唯一 API 约定**，lead 维护。
> 两边并行开发时必须先按本文件实现；任何 breaking change 必须先改本文件并通知 lead，禁止单边改字段/路径。
> 通用规则：JSON UTF-8、同源；写操作需会话 cookie + `X-KHAEN-CSRF`；**不假成功**（未实现返回 501 unsupported / 503 not_wired + reason，UI 显示原因、不编数据）。

## 1. 通用约定
- 认证：`cookie: khaen_session=<token>`；写请求（POST/PUT/DELETE）必须带 `X-KHAEN-CSRF: <csrf>`（来自登录响应或 `GET /api/auth/session`）。
- 成功响应：HTTP 2xx + JSON；**`ok:true` 是推荐字段但不保证所有端点都有**（/api/status、/api/device、/api/meta 等只读端点历史上没有；新端点应带）。UI 解析成功以 HTTP 2xx + 文档字段为准，不得因缺 `ok` 判失败。
- 错误响应（daemon 本体）：非 2xx + **M1 契约** `{ "error": { "code": "<稳定码>", "message": "<人读>", "details": {...}? } }`。
- 错误响应（经 host_link 转发的 rt-host 错误）：`{ "ok": false, "error": "<稳定码>", "message": "<人读>", "details"?: {...} }`。
- **新增端点一律用 M1 错误体**；前端 client 必须同时兼容上述两种错误体（先把 `error` 当对象取 code/message，否则当字符串用）。
- 稳定错误码与 HTTP 映射：

| code | HTTP | 含义 |
|---|---|---|
| `bad_request` | 400 | 参数缺失/非法 |
| `unauthorized` | 401 | 无/过期会话 |
| `forbidden` | 403 | 已登录但被策略禁止（如 restart_disabled） |
| `not_found` | 404 | 资源/端点不存在 |
| `engine_token_invalid` / `no_base_plan` / `no_history` / `busy` | 409 | 两阶段/历史/并发冲突 |
| `admission_rejected` | 409 | 方案准入拒绝 |
| `plan_abi_unsupported` | 409 | plan 需要 ABI v4（`post_fir`），但当前 rt-host 不支持（旧 rt-host 无 `plan_abi_max`/值 < 4，或控制 status 不可得）；daemon 在转发 prepare 前拒绝，当前方案不变（ABI v4 版本门） |
| `model_structure_mismatch` | 409 | 请求的方案需要通道模型里不存在的 DAC 行（audio-profile commit 拒绝，且**不写任何东西**） |
| `unsupported` | 501 | op 存在但未实现（不假成功） |
| `not_wired` | 503 | 后端能力未接线（不假成功） |
| `host_link_unavailable` | 503 | daemon→rt-host 控制通道不可用 |
| `E_MUTE_BLOCKED_BY_DEVICE` | 409 | 解除静音被设备/安全状态拒绝（**没有下发任何 mute 请求**，用户意图也不写盘；`details.device` / `details.fault` 给实测原因）。见 §4.2 |
| `reconfigure_failed` / `ERR_RECONFIGURE_*` | 502 | 数据面热重配失败（含 rolled_back 明细） |
| 其它 | 500 | 内部错误 |

- **两阶段通用语义**：`prepare` 只生成草稿并返回一次性 `engine_token`，不改变运行态；`changed`/`diff`/`current`/`target` 属**可选**回执字段（没有时 UI 显示“服务端未上报”并展示本地 target 预览，不得编造）。`commit {engine_token}` 在块边界生效并返回真实回执；`abort {engine_token}` 丢弃草稿。token 只能消费一次。
- **read-only 永远 200**：`GET /api/status`、`GET /api/channels`、`GET /api/meta` 拿不到数据时返回 `null` + `reasons`，不返回 500、不编数值。
- 新增/修改端点：只允许**加法**（新字段可选、旧字段不删不改义）；breaking change 必须升 `/api/meta` 的 `api_version` 并更新本文件。

## 2. 认证与元信息
| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/healthz` | — | `{ok, uptime_s, version}`（version=release 版本） |
| GET | `/api/auth/status` | — | `{configured, authenticated}`（匿名；**无 `ok`/`initialized` 字段**） |
| POST | `/api/auth/setup` | `{password, confirm}`（≥8 字符、两次一致） | **201** `{csrf, expires_in}` + `Set-Cookie: khaen_session`；已配置 409 `already_configured`，弱密码 400 `weak_password`，不一致 400 `password_mismatch` |
| POST | `/api/auth/login` | `{password}` | **200** `{csrf, expires_in}` + `Set-Cookie`；未配置 409 `not_configured`，密码错 401 `invalid_credentials`，同源 60s 内失败 5 次后 429 `rate_limited` |
| GET | `/api/auth/session` | 需会话 | `{authenticated:true, csrf, expires_at}`（RFC3339）；无会话 401 |
| POST | `/api/auth/logout` | — | **200** `{ok:true}` + 清 Cookie（幂等） |
| POST | `/api/auth/password` | `{old, new}` | **200** `{csrf, expires_in}` + 新 Set-Cookie（旧会话全部失效） |
| GET | `/api/meta` | — | `{ok?, api_version:number, web_version:string, ops:string[], surfaces:string[], calibration:{wired:boolean, reason:string|null}, host_link:{...}, not_wired:[{op?,reason}|{surface?,reason}]}`；`not_wired` 项 op/surface 二选一；`surfaces` 实际为字符串数组（也兼容 `{surface:bool}` 旧形态）；前端把 `api_version` 归一化成 string。 |

## 3. 状态与只读视图
| 方法 | 路径 | 成功响应要点 |
|---|---|---|
| GET | `/api/status` | `{daemon:{version,uptime_s,bind}, host_link:{connected,mode,target,age_ms}, format:{...}, input:{...}, output:{...}, plan:{version,graph_id,...}, mode?, muted?, safe, reconfigure:{generation,...}, not_wired:[], reasons:{}}`（`ok` 可缺省；拿不到的部分为 null + reasons）。**`mode` 为【加法】字段**：来自 rt-host 控制 status 顶层 `mode`（如 `aes67`），仅 socket 主路径有真值；file 回退/process 目标/链路不可用/旧 socket 缺字段时 `null` + 非空 `reasons.mode`，不编造。**`host_link.mode` 是控制通道传输模式 `socket/file/none`，与音频模式不是一回事**。**`readback` 为【加法】字段**：控制面 `base_plan`（启动时加载或最近一次 commit 的方案）的只读语义快照（volume/layout/routing 的“当前值”数据源；commit 后在下一个块边界生效，`switch_pending` 另行如实上报），形状 `{available,source:"base_plan",sample_rate,block_size,content:{in_channels,out_lanes,folds:[{src,dst,gain}]},crossover:{lanes,filters:[{lane,taps}]},matrix:{rows,cols,decimation,interpolation,taps},protection:{lanes,entries:[{lane,delay_samples,polarity,gain_db,peq_bands}]},routing:{dac_channels,routes:[{lane,dac}]}}`；**只给控制面语义，不复制 FIR/矩阵系数**。仅 socket 主路径有真值；file 回退/process 目标/链路不可用/旧 rt-host 为 `null` + `reasons.readback`，不拿默认布局或缓存冒充当前值。**`format.encoding` 已补源**：socket 主路径取 rt-host control status `format.encoding`（当前 `S24_3LE`，即数据面 ALSA 输出编码）；file/process/旧 rt-host 仍为 `null` + `reasons.format.encoding`，不把编码写死成本地默认。**`fault` 为【加法】字段**：socket 主路径原样转发 rt-host control status 顶层 `fault`（`null` = 明确无锁存故障；有故障时含 `reason/scope/recoverability/recoverable/action/calibration_bypassable/block/message`，契约见 `docs/CONTRACTS.md` B.1.1）；file/process/旧 rt-host 无此字段时 `null` + `reasons.fault`，不把“没报”当成“没有故障”。 |
| GET | `/api/events` | 无（SSE 流） | 已实现：`text/event-stream`，每秒推一帧 `event: status`，`data` 是 `/api/status` 的同一份聚合 JSON（同一函数 `status::aggregate`，不新增数据源、不编数值）。认证走既有 cookie（EventSource 自动带同源 cookie），GET 不改状态故不需要 CSRF 头。客户端断开即结束；每 15 s 一条 `:` 心跳注释 |
| GET | `/api/device` | 设备监督器快照 `{wired, state, source, ...}`（process 目标时才有 `target`；`ok` 可缺省），不可用给 null+reason |
| GET | `/api/coeff` | 当前已生效方案 `{ok, version, graph_id, ...}` |
| GET | `/api/plan/history` | `{ok, schema:"khaen-plan-history/v1", current:{...}, entries:[{version,graph_id,sha256,committed_at?},...], versions（= entries 别名）}`；v0.1.11 真 daemon 另带 `source`（daemon-process/rt-host/file/none）、`pagination`、`reasons`（缺失字段原因） |
| GET | `/api/plan/{sha256}` | 路径参数 = 64 位小写十六进制 | 已实现：把该 sha 对应的方案字节原样返回（`application/octet-stream`），用于「下载方案」。未存过 404 `not_found`；路径参数非法 400 `invalid_request`；读文件失败 500 `internal_error` |
| POST | `/api/plan/inspect` | 请求 `{plan_path, plan_sha256?}`；响应 `{ok, decoded, admission, graph_id, budget}`（只读试运行） |
| GET | `/api/routing` | `{ok, schema:"khaen-routing/v1", rows:[{id,label}], columns:[{id,label}], crosspoints:[], reasons:{}, source}`：rows=内容声道（rt-host channels status `current.content_channels`；回退方案库解码结构 `source="plan-inspect"`），columns=DAC 输出（`current.channels`），crosspoints 恒空 + `reasons.crosspoints`（现有来源没有 per-crosspoint 的 gain/polarity/delay，不 0.0 假填）；拿不到 rows/columns/source 时空数组/null + reasons |
| PUT | `/api/routing` | 请求整表替换 `{cells:[{in_channel,out_channel,gain_db,connected}], expected_version?, request_id?}`（请求接受 `in`/`out` 作为别名，**响应只出现 `in_channel`/`out_channel`**）；`gain_db ∈ [-60,0]`（-60=已连接但静音），断开只由 `connected:false` 表达；成功后经 apply_model 编译→prepare→commit，返回 `{ok, cells, version, config_version, apply_at, graph_id}`；`request_id` 幂等，`expected_version` 不符 → 409 `version_conflict` |
| POST | `/api/routing:preset` | 请求 `{name, expected_version?, request_id?}`，`name ∈ center_downmix|lfe_assign|fanout`：预设只是**往 cells 写条目**（center_downmix 为 C→L/R 各 −3 dB、下限 −60；lfe_assign 沿用原增益；fanout 只展开到有 role 的输出，超矩阵上限整条 422、不部分写入），然后走与 `PUT /api/routing` 相同的 apply_model 管线；响应含 `{ok, cells, version, config_version, apply_at, changed, graph_id}`，**不含任何 `*_applied` 字段** |
| GET | `/api/sinks` | `{ok, schema, sinks:[{id, channel_count, channels:[], roles:{}}], config_version, device}`：按 model 的 `sink_id` 分组；`device` 原样透传设备监督器快照，未接线时 `{wired:false,...}` + `reasons`，不编 `detected` |
| GET | `/api/limits` | `{ok, schema, model_schema:"khaen-model/v1", max_*, crossover_modes, crossover_types_by_mode:{iir,fir}, taps_min|max|default|options, crossover_latency_ms}`：能力上限全部取自实现常量，不是文档假设 |
| GET | `/api/bass` | `{ok, schema, relations:[], crossovers:[], calibration_suggestion:null, version, config_version, sample_rate, latency_ms?}`：采样率未知时 `latency_ms=null` + `reasons` |
| PUT | `/api/bass` | 请求整表替换 `{relations:[], crossovers:[], expected_version?, request_id?}`；角色必须在该通道 `role` 中真实存在否则 422，`hpf < lpf`，`taps` 仅对 `fir` 有效；与 `PUT /api/routing` 走同一条 apply_model 管线（版本 +1、`request_id` 幂等、`expected_version` 乐观锁 409） |
| GET | `/api/motu` | `{schema:"khaen-motu/v1", detected, model, card_id, card_index, control_reachable, reason, reason_detail, channel_count, channels:[{channel,name,datastore}], mute, vol:[{channel,linear,db}], state:{...}, read_error, write:{status,single_key,readback,two_phase,batch,max_channels_per_request,reason}, not_wired:[], reasons:{}, cache:{age_ms,stale,last_error}}`（只读；`ok` 可缺省） | **`cache` 为【加法】字段**：有近期请求时 daemon 后台约 2 秒刷新一次，约 30 秒无请求后停止；瞬时读失败保留上一份成功快照并置 `stale=true`/`last_error`，不把已知字段清成 null。
| GET | `/api/calibration/wizard` | `{ok, schema, config, defaults, saved, updated_at, reasons}`（PUT 同形 + `set_fields`；详见 §7） |
| GET | `/api/calibration/wizard/state` | `{ok, schema, current_step, steps:[{step,key,status,reason,task}], active_job_id, last_job_id, measurement, snapshot, updated_at, reasons}`（8 步 gate 由 daemon 判定；详见 §7） |
| GET | `/api/system/info` | `{ok, schema:"khaen-system-info/v1", version, crate_version, release_version, commit, build_profile, rustc, target, bind, state_dir, rt_status_file, uptime_s, host, hostname, kernel, os, services:{daemon,rt_host}, devices:[], host_link:{connected,since,socket,status_age_ms}, restart:{allowed,reason,target,last_restarted_at}, engine:{allowed,reason,source}, reasons:{}}`（整组缺失给空组、拿不到的值 null + `reasons.<字段路径>`，采集失败只降级不 500）。`restart` 的门禁是 `KHAEN_ALLOW_RESTART`，`target` 恒为 `rt-host`。**`engine` 为【加法】字段**：`{allowed:boolean, reason:string|null, source:"env:KHAEN_ALLOW_ENGINE_CONTROL"}`，与 `POST /api/system/engine` 的守卫是**同一份判定**（同一个 `DaemonState::engine_policy()`，即启动时用 `KHAEN_ALLOW_ENGINE_CONTROL` 解析的策略，info 不另抄一份、不读第二处环境变量），因此 info 说 `allowed:false` 时该端点必然 403 `unsupported` 且 `details.reason` 与 `engine.reason` 逐字相同；未开启时 `reason` 是人能照着改的说明（含 env 名），关闭原因同时进 `reasons.engine`（与 `restart` 同口径）。**UI 必须先用它决定启停按钮能不能点**，不得靠“点一次被 403 学到” |
| GET | `/api/system/logs?unit=&lines=` | `unit` ∈ `daemon`/`rt-host`（也接受 `rt_host`；其它值 400 `invalid_request`，details 给 `allowed`）；`lines` ∈ 1..=500（默认 200）。200 → `{ok, schema:"khaen-system-logs/v1", unit, unit_name, requested_lines, lines:[...], truncated, source:"journalctl", reason:null}`；journalctl 不可用 → 503 `logs_unavailable` + details{reason,unit}（不展示假数据） |
| GET | `/api/system/diagnostics` | **附件下载**：`Content-Disposition: attachment; filename=...`，正文为诊断包（非内联 JSON）；前端用带认证的 blob 下载，不走 JSON 解析 |

### 3.1 采样率回读字段（rt-host 只读 `/proc/asound` 补 `device_rate`）

`/api/status` 的 `format.device_rate` / `format.rate_asserted` 是**设备此刻实际播放速率**的回读
结论，不再是“rt-host 没配速率监督器就永远 `null`”。数据来源按优先级取：

| 优先级 | 来源 | 说明 |
|---|---|---|
| 1 | 设备监督器 | rt-host 配了 `KHAEN_RATE_READ`/`KHAEN_RATE_ASSERT` 时**以它为准**（它要连续稳定回读才断言，语义未改） |
| 2 | `/proc/asound/card<N>/pcm<D>p/sub0/hw_params` | 流已经协商好的 hw 参数：`rate: 48000 (48000/1)` |
| 3 | `/proc/asound/card<N>/stream0` | 兜底：`Momentary freq = 48000 Hz (0x6.0000)`（`hw_params` 报 `closed`/读不到时仍能看出设备正在跑的速率） |

字段（全部是**加法**字段，旧读方忽略即可）：

| 字段 | 类型 | 含义 |
|---|---|---|
| `format.device_rate` | 整数 Hz 或 `null` | 读到的设备实际播放速率。**读不到就是 `null`，不编数值**——典型情形：非 Linux（没有 `/proc/asound`，如 Windows 开发机）、设备名不是 `hw:` 写法（`default`/`plughw:` 映射不到单个 PCM 节点）、卡不在 `/proc/asound/cards`（设备拔了/重插后换了卡号）、两个文件都读不到或 `rate:` 行格式异常 |
| `format.rate_asserted` | 布尔 | **仅当“读到的设备速率”与“方案速率”两边都已知且相等**时为 `true`；读不到或方案速率未知为 `false`；两者都读到但不相等为 `false`（此时必须看 `rate_mismatch`）。旧 rt-host 没有该字段时 daemon 给 `null` + 原因 |
| `format.rate_mismatch` | `{device, plan}` 或 `null` | **不一致时的可诊断字段**：两个数值都点名（现场典型：MOTU 被外部设备改到 192 kHz → `{"device":192000,"plan":48000}`，与 `format.plan_rate=48000` 对不上）。一致或读不到都是 `null`（未知 ≠ 不匹配） |
| `format.rate_readback` | 对象或 `null` | 诊断：`provenance`（`device_supervisor`/`proc_asound`/`null`）、`source`（`hw_params`/`stream0`/`null`）、`card`/`pcm`（读的是哪个 PCM 节点）、`reason`（读不到时的人读原因，点名文件与失败原因） |
| `reasons.format.device_rate` | 字符串 | 读不到时的一行原因（与 `rate_readback.reason` 同源），**不把“没数据”写成 0 或上一次的成功值** |

口径与代价（如实）：

- **只在非 RT 的控制/监督路径读**：控制线程的 `status` 最多每 1 秒读一次 `/proc`（限频缓存；读失败同样缓存，不把上一次成功值当成现在），**RT 块路径一行未加**（`rt-check` 的 RT 依赖方向门禁保持绿）。
- 结论变化时打**一行**非 RT 日志（例：`khaen-rt-host: device rate readback: 192000 Hz != plan 48000 Hz (source hw_params, card2/pcm0p, device hw:CARD=UltraLitemk5,DEV=0)`），相同结论不重复打，避免 daemon 每秒轮询刷屏。
- **设备健康判据不变**：未知 ≠ 不匹配（`device_rate=null` 不产生故障，见 §4.2）；只有“两个数值都读到且不等”才点名两个数报故障。
- 时间窗：`/proc` 是内核状态，读到的时刻 ≠ 音频块的时刻；设备在两次回读之间被改速，最多一个回读周期（≤1 s）才能被看到。
- 边界（未接）：`KHAEN_STATUS_FILE` 的 `khaen-rt-status/v1` 状态文件里的 `device_rate`/`rate_asserted` 仍只反映**设备监督器**的回读（本任务只补控制 status → `/api/status` 的 socket 主路径）；daemon 走 file 回退时这两个字段仍是 `null`/`false` + 原因。
- 真机验证（N150 重插 MOTU 后速率仍报 48000、被外部改到 192 kHz 能被 `rate_mismatch` 抓到）属 **NOT_RUN**：需要下一版发布件上验证（写作时设备 muted、无出声窗口）。

## 4. 控制面（两阶段）
| 方法 | 路径 | 请求 | 说明 |
|---|---|---|---|
| POST | `/api/mute` | `{mute:bool}`（旧名 `muted` 作为别名接受） | 静音立即生效，响应带真实回执（mute/muted 均回传）+ `persisted` / `persist_reason`（用户意图是否写进 `model.json`；见 §14）+ `latch_cleared`（这次解除静音顺带清掉的陈旧安全锁存说明；null = 没清）。解除静音要先过设备健康门：不健康 → **409 `E_MUTE_BLOCKED_BY_DEVICE`** 且不发请求（§4.2） |
| POST | `/api/prepare` | `{plan_path, plan_sha256}`（**必填**，缺省视为 400） | 方案草稿 -> `{ok, engine_token, graph_id, action, budget}`；v4 方案在旧 rt-host 上 409 `plan_abi_unsupported`（不转发 prepare，当前方案不变） |
| POST | `/api/commit` | `{engine_token}` | 生效 -> `{ok, version, graph_id, applied_block}` |
| POST | `/api/abort` | `{engine_token}` | 丢弃草稿 -> `{ok, aborted}` |
| POST | `/api/surface` | `{surface:"volume"|"routing"|"layout", data:{...}}` | 语义界面第一阶段（返回 engine_token）；mode/format 分别走各自字段见下 |
| POST | `/api/rollback` | `{target?:number}` | 历史旧版本准备成草稿（返回 token），commit 后生效 |
| POST | `/api/format` | 与 format prepare 字段相同（见 §5） | 控制面编译格式两阶段 |
| POST | `/api/device/retry` | — | 触发设备监督器重试 |

`surface` 的 `data` 形状（与 `docs/CONTRACTS.md` B.1.2 一致）：
- volume: `{gains_db:[{lane:number, gain_db:number}]}`
- routing: `{routes:[[lane,dac],...], dac_channels?:number}`
- layout: `{in_channels:number, out_lanes:number, folds:[[src,dst,gain],...]}`
- mode（走 `/api/surface {surface:"mode", data:{mode:"off"|"on"|"aes67"}}`）
- format（走 `/api/surface {surface:"format", data:{sample_rate?,chunksize?,channels?}}` 或 `/api/format`）

### 4.1 MOTU 设备控制（实际实现）
| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/api/motu` | — | 见 §3（只读设备快照） |
| POST/PUT | `/api/motu/volume` | `{stage:"prepare", channel: 1|2|"both" 或 channels:[1]|[2]|[1,2], db?:number 或 linear?:number}` | `{ok, engine_token, token, created_at, expires_in_s, target, write_plan, commit_supported, two_phase, writes_device:false, applies_to, target_device}`（**不写设备**；>2 通道 400 `motu_batch_rejected`） |
| POST/PUT | `/api/motu/volume` | `{stage:"commit", engine_token:<token>}` | `{ok, applied, idempotent, engine_token, created_at, linear, db, channels:[{channel,真值回读}], write_plan, writes_device:true, target_device}` |

- 该端点只有 prepare/commit 两阶段，**没有 abort**；未提交草稿由后端 TTL 过期（UI 用本地“取消”丢弃即可，不假定服务端草稿已删）。
- `writes_device` 必须如实：prepare=false、commit 成功=true；失败时不得显示成已写入。
- **`/api/mute` 是应用输出软件静音，不写 MOTU/CueMix**：成功 200 只返回控制面回执 + `muted` 别名；没有 `motu` 字段，也不因 mute/unmute 改变任何 CueMix 状态。MOTU 控制是同一项目内的独立可选模块，只由 `/api/motu*` 的显式设备操作驱动。

### 4.2 解除静音的设备健康门（2026-12-13 现场修复）

**现场**：用户点网页「保存并重启」后没声音；此后在网页解除静音也像没反应——手动给 rt-host 发
`{"op":"mute","mute":false}` 返回 `ok:true, mute:false`，但 1 s 后 `status` 又变回 `mute=true`，
只有 `systemctl restart khaen-rt-host` 之后再解除才恢复。

**根因（两条，都在 daemon 侧）**：

1. `daemon` 设备监督器的 `requires_mute()` 是**锁存**语义（`SafetySupervisor::clear_fault()` 只从
   `Faulted` 成功，而监督器一旦 `latched` 就停止推进），设备恢复后锁存不会自己清；
   `poll_device()` 每 `KHAEN_DEVICE_POLL_MS`（默认 500 ms）重新下发 `mute=true`，于是用户的解除静音
   被永久压回去（`restore_state=blocked` 也是同一条锁存造成的）。
2. 升级上来的 `model.json` 没有静音开关；旧实现"意图未知就什么都不做"，而 rt-host 启动是
   fail-closed 静音 → 永远没声音。

**现在的语义（`POST /api/mute {mute:false}` 与 `PUT /api/volume {muted:false}` 同一份实现）**：

| 步骤 | 行为 |
|---|---|
| 1 设备健康判据 | `device_health()` 当场判定：daemon 监督器生命周期 `absent` → 不健康；rt-host 自报 `device_state=absent`/`absent_since!=null`/`fault!=null`/`runtime_state=faulted`/`silent=true&&mute=false` → 不健康。**速率判据只看真实的 `device_rate` 与 `plan_rate` 是否不一致**（两者都是正整数且不等才判故障，文案点名两个数值）；`device_rate=null`（没配速率断言/老设备/监督器未接线）**不产生故障**，嵌套 `device.rate_asserted` 只在监督器接线时作为故障文案的补充说明、从不单独触发。未知 ≠ 不匹配（旧实现曾把 `rate_asserted=false` 当故障，导致 Web UI 解除静音被 409 假拒）。**锁存本身不算"此刻坏着"**（否则判据变成死结） |
| 2 健康 | 先 `clear_fault()` 清掉陈旧锁存，再下发 `mute=false`；响应带 `latch_cleared`（人读说明），审计里一条 `outcome=latch_cleared` |
| 3 不健康 | **不发任何 mute 请求**，返回 409 `E_MUTE_BLOCKED_BY_DEVICE`（`details.device` = 监督器 + rt-host 相关字段，`details.fault` = 逐条原因，`details.retry` = 恢复后重试）。`desired_mute` 也不写（不留假成功），消息里说明"设备恢复后再试" |
| 4 `mute:true` | 与以前一样：加静音永远安全，不过健康门 |

`poll_device()` 的强制静音保留（真故障时必须压住），但**不再压回"用户已表达且设备健康"的解除**：
`requires_mute()==true` 时若设备此刻健康且 `desired_mute==false`（配置里就是用户要出声）→ 自动
`clear_fault()` 并跳过本轮强制静音。安全性：真故障时健康判据不成立，静音照旧；清完之后下一轮
仍从 `requires_mute()` 重新判断，监督器若再次发现故障会在一个轮询周期内重新锁存。

## 5. /api/channels（数据面热重配，两阶段）
| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/api/channels` | — | 恒 200 只读快照（字段见下） |
| PUT | `/api/channels` | `{stage:"prepare"|"commit"|"abort", ...}`（见下） | 两阶段回执（见下） |
| PUT | `/api/channels/{id}` | 单通道 `{...}`：改 `polarity`(±1) / `level_db` / `delay_ms` / 分频设计(`hpf_hz`,`hpf_type`,`lpf_hz`,`lpf_type`,`taps`,`mode`) / `name`,`role`,`label`，整图重编下发 | `{ok, channel:{...}, version, config_version, apply_at, graph_id, profile_sync:{state:"updated"|"unchanged"|"no_saved_profile"|"unreadable"|"skipped"|"failed", updated, revision, changed_dacs[], reasons[]}}`；未知通道 404、校验失败 422、`expected_version` 不符 409 |

- GET `/api/channels`：恒 200；`{ok, schema:"khaen-channels/v1", target, runtime_mode, current:{channels,content_channels,sample_rate,block_frames,aes67_group,aes67_port,aes67_payload_type,aes67_channels,aes67_map,jitter_frames,device}, device:{name,probe,state}, format:{...}, generation, busy, pending, last_gap_ms, last_result, applied:{...}, input:{channels,map,source,sdp_sha256,streams}, output:{channels,dac_map,channels_source}, mapping, plan:{graph_id,...}, hot_reconfigure:{wired,reason}, not_wired, reasons}`（`target`/`runtime_mode` 是 v0.1.11 真 daemon 实际字段：控制目标与 process/rt-host 运行时模式）。
- PUT `/api/channels` 请求 `{stage:"prepare"|"commit"|"abort", ...}`：
  - prepare 可带 `channels`/`content_channels`/`sample_rate`/`aes67_group`/`aes67_port`/`aes67_payload_type`/`aes67_channels`/`aes67_map`/`jitter_frames`/`sdp`/`mapping`/`dac_map`；`channels` 是输出宽度（引擎/设备/DAC），`content_channels` 是引擎输入宽度（plan `content.in_channels` / AES67 输入总线宽度），两者独立；**只给 `channels` 时输入宽度跟随它**（兼容旧客户端），显式给 `content_channels` 才独立。`aes67_map` 的槽位必须 < `content_channels`（不是 < `channels`）。`content_channels` 当前上限 64（host 输入总线实现上限；plan ABI 预算更大，后续放开）。`sdp` 是原始 SDP 文本，由 rt-host 解析并替换 AES67 接收参数，与显式 `aes67_*` 字段互斥（冲突 fail-closed）；成功后 `channels_status.input_source` 变为该 SDP 的 `sdp`+sha256；响应 `{ok, changed, diff, current, target, engine_token, token, commit_supported, blockers, admission, graph:{action,reason}, warnings}`。
  - commit `{stage:"commit", engine_token}` 响应 `{ok, applied, changed, generation, gap_ms, format, graph_dropped, rolled_back?, routing:{...}, idempotent?}`；失败按 §1 错误码 + `details.rolled_back`。
  - abort `{stage:"abort", engine_token}` 响应 `{ok, aborted, aborted_token, local:{...}}`。
- **输入模式 / 采集统计（加法字段）**：rt-host `channels_status.input_mode` 为 `"aes67"` 或 `"alsa_capture"`；`input.capture` 是采集统计对象（`device/blocks_captured/frames_captured/frames_delivered/blocks_skipped/frames_dropped/partial_blocks/queue_full/underruns/xruns/read_errors/recycle_full/running/last_error`；AES67 模式或快照不可用为 `null` + `reasons.input.capture.stats`）。采集模式下没有 AES67 收流：`input_streams` 是空数组、`input.source=null`，daemon `/api/channels.input.mode/capture` 透传并把 `input.channels/map/source/sdp_sha256` 给 `null` + 说明原因（不把未使用的 AES67 配置当当前输入）。daemon 与 rt-host 版本不一致时各加法字段按旧行为降级为 `null` + `reasons`。
- **多路 AES67（加法字段）**：rt-host 启动时可用 `KHAEN_AES67_ADDITIONAL_STREAMS` 配多路流（Linux 支持多个组播组共用同一 UDP 端口，如 NSP `239.69.16.150/151:5004`；非 Linux 不承诺）；`channels_status.input_streams` 是只读数组（第一项 `primary:true`，字段 `group/port/payload_type/channels/map/output_channels/jitter_frames/stats`；`stats` 来自运行时快照，含 `packets/frames_received/frames_filled/underruns/overruns/lost/late/reanchors/malformed/foreign_payloads/ssrc/jitter_fill/asrc_bypasses`，快照不可用时为 `null` + `reasons.input_streams.stats`），daemon `/api/channels.input.streams` 透传，rt-host status 文件同名字段为每路统计数组（无 config）；旧 rt-host 不报 → `null` + `reasons.input.streams`，不编造流表。`channels_status.current` 仍是主流视图。**多流运行时的 channels 热重配未实现**：prepare/commit 会 fail-closed（`reconfigure_failed`, `stage:"multi_input"`），改流表需重启 rt-host。
- **输入/输出宽度**：`channels_status.current` 同时给出 `channels`（输出）与 `content_channels`（输入）；`channels_prepare` 可只改其中一个。2 输入 → 22 输出的热重配写法是 `{channels:22, content_channels:2}`（并给出匹配的 `aes67_channels`/`aes67_map` 或 `sdp`）。`channels` 变化的 diff 会同时出现在 `channels` 和 `content_channels`（旧客户端只给 `channels` 时输入跟随）；`content_channels` 显式变化只出现在自己的 diff。
- **输入来源**：`input.source` / `input.sdp_sha256` 来自 rt-host `channels_status` 的加法字段 `input_source:{source:"sdp"|"manual"|"settings", sdp_sha256?, settings_sha256?}`（启动配置来源；SDP 摘要为原文 sha256，settings 来源时 `input.settings_sha256` 是 `KHAEN_AES67_INPUT_FILE` 原文 sha256，`sdp_sha256` 为 null + 原因）。旧 rt-host 不报 → `null` + `reasons.input.source`；`manual` 时 `sdp_sha256` 为 null 并有明确原因，不编造。
- **当前值来源**：`mapping` 优先取 rt-host 控制 status 的 `readback.routing`（真实已加载 base plan 的 lane->DAC，即使方案由别的 daemon/重启前准备）；拿不到或形状不完整（越界、DAC 重复占用等）时退回 daemon 在 prepare/upload 时记录的方案 routing。两条来源都不可用、方案图被 channels_commit 丢弃或 mirror 未记录时 `mapping=null`，UI 必须显示“当前值未知”并给原因，禁止用旧值冒充当前值。

## 5.6 AES67 输入设置与 SAP 发现
| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/api/aes67/input` | — | 恒 200：{schema:"khaen-aes67-input/v1", available, path, exists, config, sha256, validation:{ok,errors}, apply:{allowed,reason,target}, reason} |
| PUT | `/api/aes67/input` | {config:{schema:"khaen-aes67-input/v1",streams:[...]}, apply?:bool} | 保存回执：{ok,saved,changed,requested_apply,applied,path,sha256,config,validation,restart,reason,buffers} |
| GET | `/api/aes67/input-buffers` | — | 恒 200：{schema:"khaen-aes67-input-buffers/v1", available, source, path, status_at, status_age_ms, stale_after_ms, input_mode, reason, streams_reason, streams:[...], reasons} |
| GET | `/api/aes67/sap` | — | 恒 200：{schema:"khaen-aes67-sap/v1", available, reason, sessions:[{key,name,sdp_sha256,received_ms,announce_period_ms,profile,profile_error?}], counters} |

- 设置文件：默认 KHAEN_STATE_DIR/aes67-input.json（可用 KHAEN_AES67_INPUT_FILE 覆盖），rt-host 启动时读取同一路径；streams[0] 是主流，其余是额外流；每项 {group,port,payload_type,channels,map,jitter_frames?,mode?,latency_ms?,name?}，map 是 RTP 声道 -> 输入总线槽位，必须与 channels 等长且槽位 < rt-host 输入宽度。**缺省缓冲模式是 adaptive**（不写 mode 或写 `null` 都是 adaptive；写 `"fixed"` 才回退），初始目标 4 ms（192 帧 @48 kHz，见 5.6.2）。文件不合法时 daemon 的 validation.ok=false 并给逐条原因。
- PUT 的 apply=false（缺省）只原子落盘；apply=true 只有 daemon 的 KHAEN_ALLOW_RESTART=1 才允许，并调用 systemctl restart khaen-rt-host（当前运行期多流热重配未实现，流表变化必须重启数据面）。保存成功但重启失败时 ok=false, saved=true, applied=false，响应带稳定原因。
- SAP：daemon 懒启动 RFC 2974 监听（224.2.127.254:9875，KHAEN_SAP_INTERFACE 可指定接口），只做发现，不自动改配置；profile 是 khaen_aoip_aes67::input_profile 的确定性 JSON（destination/port/payload_type/channels/channel_order/...），无法解析时 profile=null + profile_error 稳定码。
- 兼容：旧的 KHAEN_AES67_GROUP/KHAEN_AES67_ADDITIONAL_STREAMS 启动配置仍可用；rt-host 检测到 KHAEN_AES67_INPUT_FILE 时以设置文件为准（与 KHAEN_AES67_SDP/KHAEN_AES67_ADDITIONAL_STREAMS 同时给出会 fail-closed，标量 KHAEN_AES67_GROUP 等被忽略并打印警告）。

### 5.6.1 输入缓冲 / 自适应抖动（状态出口，已接入 WebUI）

**数据来源只有一处**：rt-host 状态文件（默认 `/var/lib/khaen/rt-host-status.json`，`KHAEN_RT_STATUS_FILE` 可改）的 `input_buffers[]`。rt-host 控制通道的 `channels_status.input_streams[].mode/mode_source` 是**启动配置推导值**（mode 由 `config.adaptive` 算出，mode_source 由启动时的每流 mode 来源给出），不是运行中的实时状态，daemon 不拿它填本端点的 mode/target。

`GET /api/aes67/input-buffers`（恒 200）顶层字段：

| 字段 | 语义 |
|---|---|
| `schema` | 固定 `khaen-aes67-input-buffers/v1` |
| `available` | 是否读到可用的逐流缓冲快照；`false` 时 `streams=[]` 且 `reason` 非空 |
| `source` | 固定 `"rt-host status file"`（取数路径写在这里，不暗示控制通道有这份数据） |
| `path` | 状态文件绝对路径（daemon 启动时注入） |
| `status_at` | 状态文件 mtime（RFC3339，UTC）；读不到 mtime 时为 `null` |
| `status_age_ms` | mtime 与请求时刻之差（毫秒）；文件不存在时为 `null`（**不填 0**） |
| `stale_after_ms` | 本端点采用的过期窗口（当前 30000 ms）：状态文件按 `KHAEN_STATS_EVERY_BLOCKS`（默认 4000 块 ≈ 10.7 s @48k/128）周期原子写，窗口取 ≈2.8 个周期，容忍一次写盘被状态写线程丢弃 |
| `input_mode` | rt-host 数据面输入模式（`aes67` / `alsa_capture`）；旧 rt-host 不报 → `null` + `reasons.input_mode` |
| `reason` | 顶层不可用原因（`available=true` 时为 `null`） |
| `streams_reason` | `available=true` 但 `streams=[]` 时的原因（例如 `input_mode=alsa_capture` 本来就没有 AES67 输入流）；有流时为 `null` |
| `streams` | 逐流数组，顺序与 rt-host 输入表（设置文件 `streams[]`）一致，见下 |
| `reasons` | 字段路径 → 原因的映射（例如 `reasons.input_mode`）；正常为空对象 |

`streams[]` 每项（字段名/类型与 rt-host 状态文件 `input_buffers[]` 同形，另加 `*_reason` 加法字段）：

| 字段 | 语义 / null 原因 |
|---|---|
| `stream_id` | 稳定流标识 `group:port`（与设置文件同格式）；`stream_id_reason` 说明为 null 的原因 |
| `mode` | `fixed` / `adaptive`（实时值）；**不从配置推导**。缺省流的实时值是 `adaptive`（缺省即自适应）。非法字符串 → `null` + `mode_reason`（不猜 fixed） |
| `mode_source` | `default`（设置文件**没写**该流 mode = 跑缺省值，现在等于 adaptive）/ `config`（设置文件显式写了 fixed 或 adaptive）；`mode_source_reason` 同上。**它回答的是「这个 mode 是配的还是缺省给的」，不是「mode 是什么」** |
| `target_ms` | 当前目标缓冲延迟（毫秒；rt-host 用 `latency_frames * 1000 / plan_rate` 算出）；`target_ms_reason` |
| `latency_frames` | 当前目标延迟（帧）；`latency_frames_reason` |
| `starting` | 自适应控制器是否仍在启动预热窗口；`starting_reason` |
| `probe` | `{min_ms, max_ms, samples}`：自上次时间线重建以来的到达偏差（毫秒，负 = 早到）；还没有样本 → `null` + `probe_reason`（rt-host 原文优先） |
| `alignment` | 跨流对齐组；当前恒 `null` + `alignment_reason`（需要每流 SDP ts-refclk/mediaclk + 锁定的 PTP，本版本不提供，**不编造对齐组**） |
| `adjustments` | 最近 ≤16 次调整（旧 → 新）；**一次都没调整过是空数组**（事实），快照里的记录不可重建时 `null` + `adjustments_reason` |
| `adjustments_count` | 已生效的调整次数（累计）；`adjustments_count_reason` |
| `counters` | 见下 |
| `reasons` | 该流逐字段缺失原因（路径 → 原因）；正常为空对象 |

`adjustments[]` 每项（rt-host 落盘全部字段）：

- `before_frames` / `after_frames`：调整前后的目标帧数。
- `reason`：方向（`startup` / `raise` / `lower`）。
- `cause`：控制器原因，机读四选一——`underrun_raise`（真欠载证据触发的抬升）、`deficit_raise`（只有迟到峰值证据的抬升）、`drain_after_stable`（300 s 无欠载后的缓慢下调）、`floor_guard`（下调被失败记忆挡住，目标不变；**它不是一次调整，正常不会出现在 `adjustments[]` 里**）。与 `reason` 语义不同：`reason` 是方向，`cause` 是证据来源；**不从 `reason` 反推 cause**。
- `deficit_frames`：本次决策依据的缺口估计（帧）。抬升 = 迟到峰值推出的 needed；下调 = 最近窗口的 needed。
- `floor_frames`：本次决策时的失败记忆下限（帧；0 = 还没有欠载证据）。= 最近一次欠载证据时的目标 + margin。
- `at_ns`：决策时刻（**单调钟 ns，不是墙钟**；只能用于记录之间的先后/间隔）。
- `cause_reason` / `deficit_frames_reason` / `floor_frames_reason`：只有对应值为 `null` 时才给稳定原因。当前 rt-host 会落这三列，**正常是「有值 + reason 为 null」**；`null` 只可能来自旧 rt-host（旧版写入的状态文件）或一条被截断的记录——这时 daemon 既不会从 `reason` 反推 cause，也不会把缺口/下限算出来，并在 `streams[].reasons` 里同时给出逐字段原因（键 `cause` / `deficit_frames` / `floor_frames`）。

`counters`：`underruns`（累计欠载，真值）、`underruns_after_decrease`（最近一次下调后的欠载块数；没有自适应快照时 `null` + 原因）、`not_due`/`skips`（这条链上**不存在**的计数：host 生产环没有 NotDue/Skips 状态）→ `null` + 各自 `*_reason`，**不填 0**（0 在这些字段上等于「健康」，会被误读）。

`available=false` 的判定（`reason` 逐条给出具体原因，`streams=[]`）：

1. 状态文件不存在 / stat 失败 / 不可读 / 不是合法 JSON / 不是 JSON 对象 / schema 不是 `khaen-rt-status/v1`；
2. 状态文件超过 `stale_after_ms` 没更新（进程退出或卡住时不能把旧快照当实时）；
3. 文件新鲜但**没有 `input_buffers` 段**（旧 rt-host 或部分写入）；
4. `input_buffers` 不是数组。

> 本端点不返回 500：聚合任务 panic 时给完整 schema + `available=false` + 原因，HTTP 仍是 200。未认证仍是既有的 401（全局 auth 中间件）。

**`PUT /api/aes67/input` 的 `buffers` 加法块**（保存回执里，说明这次保存把每路缓冲设置写成了什么、以及数据面何时才认）：

```json
"buffers": {
  "schema": "khaen-aes67-input-buffer-settings/v1",
  "applies_at": "rt-host restart",
  "restart_required": true,
  "reason": "the buffer mode (fixed|adaptive) and latency_ms are read when rt-host builds its AES67 input bus at startup: ...",
  "streams": [
    {"index": 0, "group": "239.69.16.150", "port": 5004, "name": null,
     "mode": "adaptive", "mode_source": "config", "latency_ms": 8.0, "jitter_frames": null,
     "changed": {"mode": true, "latency_ms": true}}
  ]
}
```

- 每路 `mode`/`latency_ms` 是**保存后的生效配置值**（`mode_source=default` 表示设置文件没写 mode、按缺省 **adaptive** 生效），不是运行状态；运行状态看 `GET /api/aes67/input-buffers`。
- `changed.mode` 比较的是**生效模式**：上一份没写 mode（缺省 adaptive）与这一份显式写 `"adaptive"` 之间路由相同，不算改动（否则会把保存记成"改了模式"）。
- `changed.{mode,latency_ms}` 是「相对上一份设置文件」的结论；上一份文件读不到时为 `null`（不猜）。
- `restart_required`：这次保存**改了设置文件**且数据面没有重启成功 → `true` + `reason`（缓冲模式/目标延迟是 rt-host **启动期**装配输入总线时读的；多流输入热重配未实现）；`changed=false` 或 `apply=true` 且重启成功 → `false` + `reason=null`。
- 请求体里每路可写 `mode:"fixed"|"adaptive"` 与 `latency_ms`（毫秒，1.0–50.0，越界**拒绝**不 clamp；与 `jitter_frames` 同时给出时以 `latency_ms` 为准）。非法值 → **400** M1 错误体，`error.code="bad_request"`，`error.message` 点名字段与合法范围（例如 `streams[0].mode must be "fixed" or "adaptive", got bogus`、`streams[0].latency_ms must be within 1..=50 ms, got 60`）。保存成功 200；`apply=true` 且重启失败 → 503（既有语义 `ok=false, saved=true, applied=false`，不冒充已生效）。

WebUI：`/aes67` 页的「输入缓冲 / 自适应」区块逐流显示 mode / target_ms / latency_frames / probe min…max / 调整次数 / 最近调整（原因 + 前后帧与 ms + 相对最新一条的间隔）/ underruns，并提供 fixed/adaptive 与 latency_ms 的编辑（保存后显示「等 rt-host 重启后生效」，不显示已生效）。没写 mode 的流按**生效模式**显示 adaptive，并在编辑区标注「这是默认值」（`mode_source=default`）；切换控件保持可用，只把真正改过的字段写进 PUT。

### 5.6.2 缺省：自适应默认开启 + 初始 4 ms（2026-12-12）

| 项 | 缺省 | 说明 |
| --- | --- | --- |
| 每流 `mode` | `adaptive` | 设置文件没写 `mode`（或写 `null`）⇒ adaptive；显式 `"fixed"` 才回退到每路自锚（PUT 写 fixed 仍然生效） |
| 初始目标延迟 | **4 ms = 192 帧 @48 kHz** | 显式 `latency_ms` 优先；没有则按 `jitter_frames` / `KHAEN_JITTER_FRAMES`（缺省 192 帧）起步；控制器预热后按实测到达偏差收敛 |
| `mode_source` | `default` | **含义**：这一路的 mode 来自缺省，用户没有配置它；`config` = 设置文件显式写了。界面不得把 `default` 显示成「用户设置」 |
| 引擎侧边界 | 不变 | 目标下限 = 1 块（128 帧）；上限 = min(ring−4 块, 3/4 ring)（4 ms 目标 → ring 1024 → 10.67 ms）。初始 192 帧落在 [128, 512] 内 |

为什么是 4 ms 而不是更大的「魔法默认值」：192 帧是引入自适应之前的既有默认（128 帧块 + 半块余量），4 ms 只是**起点**——控制器在 3 s 预热后按实测到达偏差抬/降（抬升要有证据、下降要求 300 s 无欠载且不破失败记忆下限），最终目标由现场抖动决定。设计与被否掉的备选方案见 `docs/DESIGN.md`「输入缓冲缺省：自适应默认开启」。

三条路径的缺省一致：设置文件；以及没有设置文件时的 `KHAEN_AES67_GROUP` / `KHAEN_AES67_SDP` / `KHAEN_AES67_ADDITIONAL_STREAMS`（后两条没有每流 mode 旋钮，`mode_source` 恒 `default`）。

证据：`cargo test -p khaen-rt-host` 的 `no_config_file_stream_ends_up_adaptive_at_192_frames_from_default` —— 没有设置文件时走真实启动路径 + 真 `Aes67Input` + 状态文件同一渲染，得到 `mode=adaptive`、`latency_frames=192`、`target_ms=4.0`、`mode_source=default`。

## 6. 方案文件上传
| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/plan/upload` | 二进制 plan 与 sha 校验头（见 daemon 实现） | 201 首次、200 已存在（dedup）、400 sha 不符；响应 `{ok, stored_path, sha256, dedup}` |

## 7. 校准（calibration）——实际形状（backend 已实现并被测试锁定，本表即 canonical）
现状：uploads/wizard/jobs/artifacts 已可用；生产后端为 JobManager + OfflineJobBackend（`KHAEN_CAL_BACKEND=off` 可关；初始化失败 → not_wired + 真实 reason）。同一 JobManager 也能驱动 **rt-host 真实测量 job**（kind `single_point_rt_host`，见 §7.2）；测量成功后会调用 rt-host `cal_solve` 产出 predicted-only 的 `design.json`；job 还会执行 `compile`：把 rt-host 写出的 plan 字节**读回来自己校验**（sha256/KHAENPLN/ABI v3/graph_id）并落 `plan/plan.bin` + `compile/compile-report.json`。plan 的**应用**仍由用户显式两阶段控制面操作（prepare → commit）完成，job 不自动 apply。同一 JobManager 还能跑**求解 job**（kind `calibration_solve`，见 §7.3）：**不测量、不开设备**，吃工程目录里已落盘的测量/分析产物 + 按组目标曲线，产出 `projects/<id>/solution/solution.json` + `projects/<id>/plan/plan.bin`（判定恒 `PREDICTED_ONLY`）。**下表是前端必须适配的实际形状**；标【加法】的字段是已落地的增量。

**字段命名（2026-11-26 裁决 H）**：job 对象用 `id`/`status`（crates/daemon tests 已锁定）；只有创建响应与 cancel 回执用 `job_id`，cancel 同时回 `status` 和 `state` 两字段（同源别名）。前端解析可对 job_id|id、state|status 双接受做防御，但契约测试必须断言本表的实际 canonical 形状。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/calibration/uploads` | 原始字节 body（不是 multipart；Content-Type 只接受 `application/octet-stream` / `audio/wav`；≤64 MiB）。**上传不解析内容**：plan 字节与 WAV 都走这里，内容格式在使用它的 job 阶段校验 | `{upload_id, sha256, bytes, created}`（201 首次 / 200 已存在去重；`upload_id` = 内容 sha256；**无 schema 字段**）；不支持的 Content-Type 400 M1 |
| GET | `/api/calibration/jobs` | `?limit=&offset=`（1..=200） | `{ok, schema, available, reason?, engine?, active_job_id?, total, limit, offset, jobs:[{id, kind, status, verdict?, created_at, created_unix, started_at?, finished_at?, updated_unix, progress, duration_ms?, error?:{code,message}, reason?}], reasons}` |
| POST | `/api/calibration/jobs` | `{kind:"single_point_offline", inputs:{plan_sha, baseline_upload_id, applied_upload_id, centers_hz:[...], tolerance_db, min_bands}}`（同刻只允许一个 active job，冲突 409 `switch_busy`；`plan_sha` = plan 字节上传到 `/api/calibration/uploads` 得到的 upload_id，不是文件路径）。同一路由也接受 `kind:"single_point_rt_host"`（§7.2）、`kind:"single_point_measure"`（只录测量，不求解）与 `kind:"calibration_solve"`（§7.3 求解） | 202 `{ok, job_id, state, location}` |
| GET | `/api/calibration/jobs/{id}` | — | `{ok, schema, job:{id, kind, status, step?, verdict?, created_at, created_unix, started_at?, finished_at?, updated_unix, progress, duration_ms?, engine?, steps:[{name,status,started_at?,finished_at?,sha256?,detail?}], artifacts:[{name,sha256,bytes,content_type,downloadable}], inputs?, result?, error?:{code,message}, reason?, apply_state, applied_version?, applied, apply:{state, applied_version?, previous_version?, applied_at?, plan_sha256?, error?:{code,message}}}, result, artifacts, error, reasons}`（顶层 result/artifacts/error 与 job 内同源【加法】；`applied` 与 `apply.error` 是【加法】：`applied = (apply_state == "applied")`，`apply.error` 是最近一次 apply **对账**失败（daemon 侧稳定码，如 `E_SOLVE_PLAN_MISMATCH`/`plan_unavailable`）+ 人读消息，成功 commit 后为 null；控制面 prepare/commit 自己的业务错误仍只在当次响应的 M1 错误体里，不写进 job） |
| POST | `/api/calibration/jobs/{id}/cancel` | — | `{ok, job_id, status, state}`（状态字符串 `cancelled`；status/state 同源别名） |
| POST | `/api/calibration/jobs/{id}/apply` | 旧单发 `{}` / 两阶段 `{stage:"prepare"}`、`{stage:"commit" 或 "abort", engine_token}`（stage 缺省 = 旧单发；未知字段 400；token 只能消费一次） | prepare 200 = 控制面 prepare 体 + 【加法】`{stage:"prepare", job_id, plan_sha256, previous_version, engine_token}`；commit 200 = `{stage:"commit", applied:true, job_id, applied_version, applied_block, graph_id, sha256, previous_version, readback, job, reasons}`；abort 200 = `{stage:"abort", aborted:true, job_id, plan_sha256, control}`；未知/已消费 token 409 `engine_token_invalid`；**kind `calibration_solve` 同一端点可用**（plan 在工程目录；下发前先与 `solution.json` / 工程 `manifest.sha256` / job 报告四方对账，不符 409 `E_SOLVE_PLAN_MISMATCH`，见 §7.3）；同一 job 已有应用回执再 apply → 409 `apply_already_applied`（details.receipt 给既有回执，不重复下发） |
| POST | `/api/calibration/jobs/{id}/rollback` | 同 apply | 同 apply |
| GET | `/api/calibration/projects/{project_id}/operations/{operation_id}` | — | 只读操作对账视图：持久化 `operation`（v2 状态机，含 `runtime_version`，与模型 `new_model_version/config_version` 分开）、实际运行图 `runtime:{graph_id,version,source,model_version}`（`version=actual_version` 为控制面运行图计数；`model_version` 为已提交 model.json 版本）、回滚确认成功后 apply 操作推进 `rolled_back`、`reconcile:{verified,persisted_status,observed_matches,graph_matches,version_matches,reason}`、`can_rollback`/`rollback_job_id`/`rollback_reason`/`rollback_restore_version`；不写盘、不触发引擎或测量；未知 op 404 `operation_not_found` |
| GET | `/api/calibration/projects/{project_id}/operations?intent_id=...` | — | 按工程+意图查同一持久化操作（结构同上）；未知 intent 404；只读 |
| POST | `/api/calibration/projects/{project_id}/operations/{operation_id}/reconcile` | — | 显式读回对账：仅 applied_unverified/failed_verify/needs_reconcile 且实际运行图 `graph_id` 与本次 commit 回执/操作持久化的控制面 `runtime_version` 同时匹配才推进 succeeded 并返回操作视图（绝不拿 model config_version 冒充 actual_version）；仍不匹配 409 `operation_still_unverified`（details 带双方事实）；不重写模型/不触发出声 |
| GET | `/api/calibration/projects/{project_id}/state` | — | 只读工程聚合（供刷新/第二客户端恢复）：`{schema:"khaen-calibration-project-state/v1", project, active_job_id, measurement_backend_wired, jobs:[...], latest_measure_job_id, latest_solve_job_id, model:{version, sha256, path, reason}, latest_operation, operations:[...], rollback:{can_rollback, job_id, restore_version, reason}}`；不写盘、不出声 |
| GET | `/api/calibration/projects/{project_id}/state` | — | 只读工程聚合（M1-11）：原字段保留；`jobs` 只含归属本工程（求解 summary.project/测量 inputs_measure.project）；新增 `operation_views`（v2 操作视图）、`latest_operation_v2`、`runtime:{graph_id,version,source,model_version}`、`active_task`（活动 job 摘要；不属于本工程或无活动为 null）、`job_generation:{project_jobs,latest_measure_job_id,latest_job_updated_unix,active_job_id}`、`latest_solve`（本工程最近 solve 冻结摘要，predicted_only=true, remeasured_after_apply=false）、`measurements:{state,capture_count,captures,awaiting_confirmation,pending_confirmation,note}`、顶层 `awaiting_confirmation`（最近成功测量作业作为待确认候选，`capture_persisted`/`recorded_captures_for_position` 来自索引；`physical_move_confirmed=null,requires_client_confirmation=true`，守护进程不持久物理移麦确认）。真重启同 stateDir：模型/回滚 op/captures 恢复，新进程引擎未 apply 图时 runtime.graph_id/version=null。不写盘、不出声 |
| POST | `/api/model/calibration` | 产物 JSON（`khaen-delay-proposal/v1`，body 直接是产物本身）**或** `{"job":"job-00xx"}`（daemon 从该求解 job 的 `solves/<job_id>/solution/solution.json` 不可变 bundle 生成产物，推荐）；≤4 MiB | 200 `{ok:true, mode:"merged", graph_id, model_written:true, applied:{version, config_version, dac_channels, apply_at, latency, calibration, modal_eq, artifact}, model_before, model_routing, source?}`；详见 §7.6。兼容旧 body `{"job":...}` 仍按原路径执行但不产生 v2 操作；新 UI/客户端必须带 `intent_id`+`expected_model_version`：同工程同 intent 永远返回同一 op（成功保存的 original_response 原样返回、未决不二次提交），CAS 不符 409 `model_version_conflict`，未决 409 `operation_in_progress`/`operation_not_terminal` 带 details，提交后读回不匹配 409 `applied_unverified` 且模型只写一次。回执新增 `operation_id, operation_status(succeeded|applied_unverified), runtime_version`（及 `applied.runtime_version`；来自控制面 commit 回执，是运行图版本计数，不等于模型 version）。raw 的 `/jobs/{id}/apply` 一个字节都不动 |
| GET | `/api/calibration/jobs/{id}` | — | 【solve 加法】`solve.budget_echo:{requested_ms,requested_present,effective_limit_ms,effective_limit_samples,source:"solve_request.total_latency_budget_ms"|"host_admission_hard_limit",host_hard_limit_samples:16384,sample_rate_hz,plan_latency_samples,plan_latency_ms,basis}`：从冻结请求/求解配置/真实 solution.json 派生；显式预算收紧硬上限，留空为 host 硬上限，实际消耗不冒充限额；最终合并另见 apply 回执 final_graph.budget_ms/budget_source |
| GET | `/api/calibration/jobs/{id}/artifacts/{name}` | — | 二进制/JSON 产物（白名单 + manifest sha 重算，校验失败 400/404） |
| GET/PUT | `/api/calibration/wizard` | 配置对象（PUT 为部分字段 patch） | GET `{ok, schema, config, defaults, saved, updated_at, reasons}`；PUT 同形 + 【加法】`set_fields`（daemon 实际写入字段；未知字段 400） |
| POST | `/api/calibration/wizard/apply` | `{job_id?}`（缺省用 last_job_id） | **apply 回执**（与 `/jobs/{id}/apply` 旧单发同形：`{ok, applied:true, job_id, applied_version?, applied_block?, graph_id?, sha256?, snapshot, ack, readback, applied_at, job, reasons}`）；无可用 job 409 `no_applicable_job`，未接线 503 not_wired |
| POST | `/api/calibration/mic/calibration` | 原始 UMIK txt **或** Neumann MA1 原始频响 txt（不是 multipart；≤1 MiB；可选 `X-KHAEN-FILENAME`） | 200 `{ok, sha256, filename, bytes, serial, format, sensitivity_dbv_per_pa, reference_mv_per_pa, parsed:{serno,sens_factor_db?,points,format,reference_mv_per_pa,sensitivity_dbv_per_pa,source_was_inverted}}`（内容寻址存 `<state_dir>/calibration/mics/<sha256>.txt`；MA1 文件无 SERNO，`serial` 为空，PUT 时必须显式给 serial；详见 §7.1） |
| GET | `/api/calibration/mic` | — | 200 `{ok, schema:"khaen-mic-profile/v1", profile\|null, reasons:[string], calibration:{state:"calibrated"\|"uncalibrated", calibrated, absolute_spl, offset_db, source, reasons, mic_format, mic_sensitivity_dbv_per_pa, interface_gain_db, adc_reference_dbv, mic_cal_sha256, interface_cal_sha256, response_curve_available, response_curve_semantics:"ADD", response_curve_source_was_inverted, capture_route}}`（无 profile 时 calibration.state=uncalibrated；详见 §7.1） |
| PUT | `/api/calibration/mic` | `{device?, serial?, orientation?, cal_sha256?, vendor?, model?, capture_route?, interface_calibration?}`（部分更新；未知字段 400） | 同 GET（保存后的 profile；详见 §7.1） |
| GET | `/api/calibration/mic/status` | — | 恒 200 `{ok, schema, profile\|null, reasons, rt_host}`；`rt_host` 为 rt-host `cal_status` 的实时 UMIK 状态，未接线/不可用时 `available:false` + 稳定 code/reason（不造假；详见 §7.1） |
| GET | `/api/calibration/groups` | `?layout=`（可选，仅核对；与派生布局不一致 400） | 200 `{ok, schema:"khaen-calibration-groups/v1", layout, source:"audio_profile"\|"unavailable", groups:[{id, roles, channels, inherits}], reasons}`（组由布局派生、不落盘；派生不出来 -> `unavailable` + 空 groups + reasons，不硬猜） |
| GET | `/api/calibration/measurement/positions` | `?project=<id>`（必填，按工程校验） | 200 `{ok, schema:"khaen-calibration-measure-positions/v1", project, mode:"none"\|"legacy"\|"multipoint", positions:[{position_id, label, role, weight, channels, capture_count}], unpositioned_channels, layout: object\|null}`；有已保存布局但尚无测量索引时返回 `mode:"none"` + 空 positions + layout（不再 404）；`layout` 来自 `projects/<id>/measurement/layout-plan.json`；400 `invalid_request`，404 `E_MEASURE_POSITIONS_PROJECT_NOT_FOUND`/（无布局时）`E_MEASURE_POSITIONS_NOT_FOUND`，422 `E_ANALYSIS_MEASUREMENT`，500 `calibration_layout_corrupt`；另有 `layout_consistency:{status:"no_layout"\|"no_saved_positions"\|"consistent"\|"conflicts", checked_positions, conflicts:[{position_id, fields:[label\|role\|weight\|missing_in_layout]}]}` 只读比对已保存测点与布局计划（缺失字段按默认 role=design/weight=1.0/label=null 比较；仅披露不改数据）；`layout_coverage:{declared_positions, measured_declared_positions, measured_positions, unmeasured_positions:[position_id...]}` 列出布局已声明但尚无保存采集的测点（按布局顺序；无布局 declared=0） |
| PUT | `/api/calibration/measurement/positions` | `?project=<id>`；body `{schema:"khaen-measurement-layout/v1", layout_id?, positions:[{position_id, label?, role?:"design"\|"validation", weight?, physical_point_id?}]}`（≤64 KiB，1..=64 点） | 200 `{ok, schema:"khaen-measurement-layout/v1", project, layout:{schema, layout_id, positions:[{position_id,label,role,weight,physical_point_id}]}, layout_sync:{updated_captures, unmatched_saved_positions}}`；缺省 role=design、weight=1.0、physical_point_id=position_id；至少一个 design，单点 design-only 合法，validation/holdout 可选；同一 position_id 或同一 physical_point_id 重复声明 400（重测同一物理点不算 validation）；有已保存 measurement.json 时同名 position_id 的采集 position_label/position_role/position_weight 按新布局同步写回（label=null 移除字段；未在布局声明的已保存测点不改采集、列在 unmatched_saved_positions）；先写布局计划再写索引（索引写失败回滚布局并报错）；坏索引/索引工程不匹配 422 `E_ANALYSIS_MEASUREMENT` 且不写盘；已保存布局在测量 job 声明 position_id 时强制核对存在性与 role/label/weight 一致（冲突 400 于 validate，不碰设备）；详见 §7 |
| PATCH | `/api/calibration/measurement/positions` | `?project=<id>`；body `{position_id, label?: string\|null, role?: "design"\|"validation"\|null, weight?: number\|null}`（≤64 KiB；未知字段 400；至少一个可更新字段） | 200 同 GET 列表 + `updated_captures`（该 position_id 在 measurement.json 中更新的采集条数）+ `layout_updated`（同一 position_id 的已保存布局计划项是否同步更新）；只改这些采集的 `position_label`/`position_role`/`position_weight`（null 清除字段，缺省字段不变），若已保存布局计划存在同一 position_id 则同口径更新其 label/role/weight 并重新校验（会使布局计划失效如无 design 测点 409 `E_MEASURE_POSITIONS_LAYOUT_CONFLICT` 且不写盘）；先原子写回 measurement.json，再原子写回布局计划（布局写失败回滚索引并报错）；不改采集文件、不删除布局计划项；非法位置/角色/权重 400，未知 position_id 404 `E_MEASURE_POSITIONS_POSITION_NOT_FOUND`，缺少/坏索引沿用 GET 的 404/422 错误；详见 §7 |
| DELETE | `/api/calibration/measurement/positions` | `?project=<id>&position_id=<id>`（可选 `remove_layout_position=true\|false`，缺省 false） | 200 同 GET 列表与 layout + `removed_captures`、`removed_files`、`kept_shared_files`、`missing_files`、`file_removal_errors`、`layout_updated`；从 measurement.json 移除该 position_id 的全部采集，并删除不再被其它采集引用的安全 artifact 文件（共享文件保留计数）；默认布局计划不改；`remove_layout_position=true` 且已保存布局计划含该 position_id 时同时移除该项并重新校验（会使布局失效如无 design 测点 409 `E_MEASURE_POSITIONS_LAYOUT_CONFLICT` 且不写盘不删文件；布局中无该项 `layout_updated=false`），先写 measurement.json 再写布局计划（布局写失败回滚索引）；未知 position_id 404 `E_MEASURE_POSITIONS_POSITION_NOT_FOUND`；若会清空索引全部采集 409 `E_MEASURE_POSITIONS_LAST_CAPTURES` 且不写盘不删文件；坏索引 422；文件删除失败写入 `file_removal_errors`（不掩盖）；详见 §7 |
| POST | `/api/calibration/target-curves` | `{project?, layout?, group, points:[{hz,db}], interpolation?, edge_policy?, normalization?, reference_gain_db?, curtains?, max_boost_db?, name?, note?, base_id?}` | 201 `{ok, schema:"khaen-calibration-target-curve/v1", project, id, sha256, group, points, point_count, interpolation, edge_policy, normalization, coverage, boost, max_boost_db, curtains, points_sha256, family, source, base_id, superseded_by, created_at, updated_at, layout_current, layout_matches_current, group_channels}`；同内容幂等 200；语义非法 400 `E_TARGET_CURVE_INVALID`（details.reason 给 `E_TGT_*`/coverage/curtains_*/group_*/layout_unavailable 子码，不静默修正）；形状错误 400 `invalid_request` |
| GET | `/api/calibration/target-curves` | `?project=&layout=&group=&include_superseded=&limit=&offset=` | 200 `{ok, schema:"khaen-calibration-target-curves/v1", project, total, limit, offset, curves:[...摘要...], reasons}` |
| GET | `/api/calibration/target-curves/{id}` | `?project=` | 200 单条曲线（含 `layout_current`/`layout_matches_current`/`group_channels`）；不存在 404 `E_TARGET_CURVE_NOT_FOUND`；文件与 id 不符 500 `E_TARGET_CURVE_STORE` |
| PUT | `/api/calibration/target-curves/{id}` | body 同 POST | 200 新版本（新 id + `superseded_from`）；旧条目写 `superseded_by`；已 superseded 再 PUT 409 `E_TARGET_CURVE_IN_USE` |
| DELETE | `/api/calibration/target-curves/{id}` | `?project=` | 204；被 `base_id` 引用 409 `E_TARGET_CURVE_IN_USE`（details.referenced_by）；删除当前版本时先把版本链里的直接前驱清空 `superseded_by` 提升回当前（`updated_at` 更新），再删当前版本；删除仍有旧版本指向它的被取代历史版本 409 |

- **wizard/state 第 2 步（`layout_channels`）**：`/api/channels` 已实现，daemon 不再固定返回 `not_available` 与占位的后续任务标识。daemon 按 `/api/status` 的 `format.channels` 判定：可读（非 null、>0）→ `passed`（只读步骤；reason 说明实时映射看 `/api/channels`、编辑用「方案与声道」页）；不可读 → `blocked` + 真实 reason（fail-closed）。

- 状态枚举（canonical）：`queued|running|succeeded|failed|cancelled`（双 l，与实现/现有测试一致；旧文档的 `canceled` 作废）。
- job 审计字段：`job_id, kind, state, created_at/started_at/finished_at`（RFC3339）、`duration_ms, steps, apply, error`；【加法】`created_unix, updated_unix, progress`。
- **`step` 字段语义（与 `steps[].name` 同一套阶段名）**：`step` 是「当前 / 最近一个进入过的阶段」，取值只来自该 job 种类的冻结阶段表（离线 5 步、rt-host 6 步、measure `validate|measure|bundle`、solve `validate|solve_g|bundle`），**不新造名字**。① 运行中 = 正在跑的阶段；② 终态（`succeeded|failed|cancelled`）= **最后一个进入过的阶段**——成功即最后一步，失败/取消即失败/取消所在阶段，job 结束时**不会**被清成 `null`（因此不会出现 `step=null` 却 `steps` 全绿的自相矛盾）；③ 还没进入任何阶段（`queued`）或索引里没有可信的阶段记录（失败阶段下标越界）→ `null`，不编。**边界**：daemon 重启后从 checkpoint 恢复/重建的 job，若索引里没有阶段记录，`step` 允许为 `null`（如实不补）。
- `measured`/`simulated` 必须如实标记；**模拟结果不得写成实测**。
- 离线 job（`single_point_offline`）不开设备、不出声：JobRequest 对它的 `audible_sweep_authorized` 要求为 false（诚实标注）；真实 UMIK 采集 job 是 §7.2 的 `single_point_rt_host`（daemon 侧已接线；真机窗口实测 NOT_RUN）。
- 离线 job 输入校验（2026-11-27 真 daemon 实测）：plan 的 `sample_rate` 必须等于两段 WAV 的采样率，否则 job failed + 稳定码 `E_OFFLINE_JOB_ALIGNMENT`；WAV 接受 PCM16/24/32 或 float32、1–8 通道（多通道按均值折单声道）、任意非零采样率。
- 预测电平范围：只覆盖 **identity content/matrix/routing + protection PEQ**；plan 带 folds/非恒等段时 job failed + `E_OFFLINE_JOB_LEVELS`（detail 内是 `E_PLAN_LEVELS_*` 稳定码），不静默少算——所以校准 job 的 plan 必须用 identity 方案，不能直接拿 22 通道 audio-profile 生成的折叠方案。
- succeeded job artifacts 至少含 `plan.bin / predicted.json / observed.json / report.json / artifacts.manifest.json`；下载响应头 `x-khaen-artifact-sha256` == 列表 sha == body sha（report schema `khaen-closed-loop-report/v1`，manifest schema `khaen-calibration-artifacts/v1`）。
- apply/rollback 必须按 `host_link.target` 路由（process=进程内、rt-host=控制通道），不得固定打到 daemon 进程内引擎。
- **求解 job 的 apply（复用同一条两阶段控制面）**：kind `calibration_solve` 的方案在工程目录（`projects/<id>/plan/plan.bin`），apply 前 daemon 先做**四方对账**：① `solution/solution.json` 的 `plan.{sha256,bytes,graph_id}`；② 工程根 `manifest.sha256` 里 `plan/plan.bin` 与 `solution/solution.json` 两行；③ 磁盘字节的 sha256/字节数；④ job 报告记录的 solution/plan/manifest sha256 与 graph_id。全部一致才把该路径 + 已复核 sha256 交给控制面 `prepare`（控制面会再校验一次 sha256），随后照旧 `commit`。任一项不符 → **409 `E_SOLVE_PLAN_MISMATCH`**，`details` 带 `step`（`solution`/`manifest`/`plan_bytes`/`plan_sha256`/`plan_decode`/`graph_id`/`plan_geometry`/`job_record`）与期望/实际 sha256、字节数，消息里同样写明；文件缺失/不可读仍是 409 `plan_unavailable`（"没有方案"与"方案对不上账"不混码）。对账失败**一次都不发** `prepare`，并把失败码写进 job 的 `apply.error`（GET 详情可见）。同一 job 已有回执时重复 apply → 409 `apply_already_applied` + `details.receipt`，不重复下发。
- 错误体：成功 2xx + 上述字段；失败 M1 错误体（见 §1）。

### 7.1 麦克风 profile 与 UMIK 校准文件（真实校准输入：MicProfile 持久化 + UMIK 校验/存储，2026-11-28 更新）

真实校准把“UMIK 序列号 + 校准文件 + 朝向”作为测量输入；daemon 侧做 **MicProfile 持久化 + UMIK txt 校验/存储**，并把 `GET /api/calibration/mic/status` 的 `rt_host` 段接到 rt-host 的只读 `cal_status`（经既有 host link，仅 `rt-host` 目标）。status 只读，不触发任何测量/出声；拿不到实时状态时如实降级为 `available:false` + 原因，绝不编造 declared/open。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/calibration/mic/calibration` | 原始 UMIK txt **或** Neumann MA1 频响 txt（不是 multipart；≤1 MiB；可选请求头 `X-KHAEN-FILENAME`，只接受 bare filename，路径分隔符 400）。**不解析 Content-Type** | 200 `{ok, sha256, filename, bytes, serial, format, sensitivity_dbv_per_pa, reference_mv_per_pa, parsed:{serno, sens_factor_db\|null, points, format, reference_mv_per_pa, sensitivity_dbv_per_pa, source_was_inverted}}`；内容寻址存 `<state_dir>/calibration/mics/<sha256>.txt`（0600 原子写），同内容重复上传幂等。MA1 文件无 SERNO：`serial` 为空字符串，`sensitivity_dbv_per_pa = 20*log10(reference_mv_per_pa/1000)`；inverted 头在解析时归一成 ADD 语义曲线 |
| GET | `/api/calibration/mic` | — | 200 `{ok, schema:"khaen-mic-profile/v1", profile\|null, reasons:[string], calibration}`；无 profile 时 profile=null、reasons 至少一条、calibration.state="uncalibrated" |
| PUT | `/api/calibration/mic` | `{device?, serial?, orientation?, cal_sha256?, vendor?, model?, capture_route?, interface_calibration?}`（部分更新；未知字段 400 `calibration_mic_unknown_field`） | 同 GET（保存后的 profile，reasons 为空）+ calibration 状态 |
| GET | `/api/calibration/mic/status` | — | **恒 200** `{ok, schema, profile\|null, reasons, rt_host}`；可用 = `{available:true, reason:null, mode, declared, open, device, declaration_source, reasons, calibration:{simulated, engine}}`，不可用 = `{available:false, code, reason}`（`code` ∈ process_target / host_link_unavailable / unsupported / not_wired / unknown_op / malformed_cal_status_reply / internal_error；`reason` 含 code+message，不吞错） |

- **MicProfile schema**（`<state_dir>/calibration/mic.json`，0600 原子写）：`{schema:"khaen-mic-profile/v1", device, serial, orientation, cal_sha256, cal_filename, cal_path, parsed:{serno, sens_factor_db|null, points, format, reference_mv_per_pa, sensitivity_dbv_per_pa, source_was_inverted}, updated_at, format:"umik_txt"|"ma1_frd", vendor, model, sensitivity_dbv_per_pa, capture_route:{schema:"khaen-capture-route/v1", device, input_channels:[u16], capture_channels?}, interface_calibration|null}`；`cal_path` 是内容寻址的绝对路径；旧 profile 缺新字段时按 UMIK legacy 默认恢复（`format=umik_txt`、`capture_route=legacy(device)`、`interface_calibration=null`）。
- **`interface_calibration`**：`{schema:"khaen-interface-calibration/v1", label?, gain_db?, adc_reference_dbv?, uncertainty_db?, source?, calibrated(只读计算), sha256(只读内容寻址)}`；未知字段 400。`calibrated` 仅当 `gain_db` 与 `adc_reference_dbv` 都给出时为 true，客户端不得传 `calibrated`/`sha256` 伪造。
- **SPL 标定链**：UMIK 用校准文件 `Sens Factor` + USB 链常数（`offset = 112.2 + sens_factor`）；MA1 必须同时有文件头换算的灵敏度、`interface_calibration.gain_db` 和 `interface_calibration.adc_reference_dbv` 才 `calibrated=true`（`offset = 94 - sensitivity_dbv_per_pa - gain_db + adc_reference_dbv`）；缺任一项 `calibrated=false`，`calibration.reasons` 列出缺失项。未标定时测量仍可运行显式电平，但 **`inputs.target_spl_db` 闭环在碰设备前被拒（400 `E_MEASURE_INPUT`）**；所有测量/分析报告带 `mic_calibration` 字段（含 calibrated/offset/source/sha256/reasons），不把默认常数冒充已标定。
- **频响曲线真实生效**：上传的 ADD 频响曲线（MA1 inverted 已归一）在求解与对比时按对数频率插值应用到实测响应（`corrected = measured + correction(f) - correction(1 kHz)`），并计入 `measured_curve_sha256`；求解受理快照 `inputs/snapshot.json` 的 `request.mic_calibration` 冻结 SPL 标定与曲线点，求解/对比只读快照、不回查当前 `mic.json`。旧快照无此字段按未标定 legacy 处理，不伪造已应用。
- **REST `reasons` 是字符串数组**（本切片固定为数组；无 profile/损坏时至少一条原因，不冒充已保存）。
- **UMIK txt 解析规则（保守，拒绝而不是猜）**：UTF-8/ASCII 无 BOM、≤1 MiB；**首行必须声明 SERNO**（真实 miniDSP 首行形如 `"Sens Factor =-0.0109999dB, SERNO: 7187696"`，也接受 `SERNO: 123` / `SERNO 123`）；首行 `Sens Factor=<f64>dB` 写入 `parsed.sens_factor_db`，缺失为 `null`；数据前允许空行与注释行（`"`/`#`/`;`/`*`/`'` 开头——真实文件第 2 行就是引号注释）；数据行必须恰好两列可解析 f64，频率有限且 >0、灵敏度有限；至少 1 点、至多 100000 点；不静默截断、不跳过坏行。
- **PUT 语义**：首次保存必须给全 `device`/`orientation`/`cal_sha256`（UMIK 的 `serial` 可省略，按文件 SERNO 填，给了就必须一致；MA1 文件无 SERNO，必须显式给 `serial`）；`cal_sha256` 必须指向已上传文件（按内容寻址路径读取并复核字节 sha256）；`cal_filename`/`cal_path`/`parsed`/`updated_at` 由服务端写。`device` 是 ALSA 设备名（如 `hw:CARD=U18dB,DEV=0`）；`capture_route` 是采集设备 + 候选输入通道（0-based）集合，测量 job 以其中 `input_channels[0]` 为采集通道、`effective_capture_channels` 为读取宽度传给 worker。
- **稳定错误码（M1 错误体，见 §1）**：400 `calibration_mic_invalid`（文件/字段非法，details.field 指向坏行或字段）、400 `calibration_mic_unknown_field`（PUT 未知字段）、400 `calibration_mic_not_found`（PUT 引用的 cal_sha256 没有已上传文件）、400 `calibration_mic_serial_mismatch`（PUT serial 与文件 SERNO 不一致，details 给 serial/serno/cal_sha256）、400 `calibration_mic_orientation_invalid`（不是 `0deg`/`90deg`，details.allowed）、413 `calibration_mic_too_large`（>1 MiB：details.limit_bytes；>100000 点：details.limit_points）。
- **存储与安全**：磁盘文件名只由字节 sha256 决定，客户端文件名不参与路径拼接；`mic.json` 与校准文件/回执均 0600 原子写（同目录 `.tmp-*` → rename）；文件不存在/hash 不符 400，不拿默认值冒充。
- **status 实时段（2026-11-28）**：`rt_host` 的字段逐个映射 rt-host `cal_status` 回执，daemon 不重算、不补值：`mode` ← 顶层 `mode`（`playback`/`calibration`）；`declared`/`open`/`device`/`declaration_source` ← `umik.declared`/`umik.open`/`umik.device`/`umik.declaration_source`；`calibration.{simulated,engine}` ← 顶层 `simulated`/`engine`；`reasons` ← 顶层 `reasons.mic`（UMIK 声明缺失原因，字符串或 null）。字段缺失/显式 null 时如实 null；回执缺 `umik` 或字段类型不符按畸形回执降级，不当成功。`declaration_source` 的来源是 rt-host：`cal_enter_override`（该会话 `cal_enter` 请求内的 mic 覆盖）/ `env`（rt-host 环境变量声明）/ `missing`（没有 UMIK 声明）。
- **status 降级语义**：只有 `rt-host` 目标有实时状态——daemon 经既有 host link 发 `{op:"cal_status"}`（合法 op 表 `CAL_OPS` 与 `crates/rt-host/src/control/cal/mod.rs` 同源；`cal_status` 只读可重试，其余 `cal_*` 非幂等不重试）。`process` 目标没有校准能力 → `available:false` + `code:"process_target"`；rt-host 未接线（`KHAEN_CAL=off`）→ `code:"unsupported"`；socket 不可用 → `code:"host_link_unavailable"`；畸形回执 → `code:"malformed_cal_status_reply"`。这些降级**不改变 HTTP 200**，也**不影响** `profile`/`reasons`（仍来自 `<state_dir>/calibration/mic.json`）。

### 7.2 rt-host 真实测量 job（`single_point_rt_host`：measure → solve → compile，2026-11-28）

真实测量由 rt-host 在真实设备上播放扫频、由 UMIK 采集；daemon 只经既有 host link（控制面同一个控制通道）驱动 `cal_enter -> cal_measure -> cal_status -> cal_solve -> cal_leave`，并把 **rt-host 真实回执**落成证据产物。测量成功后调用 rt-host `cal_solve`，落单点设计 `design.json`（predicted-only FIR 设计，回执 verdict 恒 `PREDICTED_ONLY`）。`compile` 把 cal_solve 回执里 `design.plan.path` 指向的 **plan 字节读回来自己验证**（普通文件、大小上限、sha256 等于回执、`KHAENPLN` 魔数、`Plan::decode` ABI v3、解码出的 graph_id/block_size/sample_rate/channels 与回执一致），通过后落 `plan/plan.bin` + `compile/compile-report.json`（job 目录内相对路径；rt-host 的绝对路径只留在 design.json 回执里，不进 artifact registry）。**job 永不自动 apply**：应用是用户对 job 产物显式调用的两阶段控制面操作（`prepare` → `commit`，按 host_link.target 路由）；`PREDICTED_ONLY` 不是 PASS，且没有 remeasure/holdout 复核，**job 不报 PASS**。

后端选择（`KHAEN_CAL_BACKEND`；`off`/`0` 仍由 main 关停）：未设置/`offline` = 现状离线 job；`rt-host` = 真实测量模式（离线 job 仍可用）；`auto` = 启动时做一次只读 `cal_status` 探测，成功进 rt-host，失败**降级 offline** 并把真实原因写进 `/api/status` 的 calibration reason 与创建错误（不静默）。真实测量还要求 `KHAEN_RT_TARGET=rt-host`（process 目标没有校准数据面）。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/calibration/jobs` | `{kind:"single_point_rt_host", inputs:{audible:true, channels?:[u32], level_dbfs?:f64}}` | 202 `{ok, job_id, state, location}`（与离线 job 同形） |

- **inputs 校验（400 `invalid_request`，`details.field` 指向字段）**：`audible` 必须存在且为 `true`（P08：真实测量会出声/采音，静默请求一律拒绝）；`channels` 可选，非空、≤22 项、非负整数、不重复（缺省=rt-host 自己的 `KHAEN_CAL_CHANNELS`）；`level_dbfs` 可选，有限且在 `[-60, -1]`（缺省=rt-host 自己的电平）；未知字段 400（不静默忽略）。
- **创建期校验（不排队假 job）**：后端必须是 rt-host 模式且控制通道可用，否则 503 `not_wired` + 稳定 reason；`MicProfile` 必须已保存（否则 **409 `mic_profile_missing`**，message 带缺失/损坏原因）；同一时刻已有 active job → 409 `switch_busy`。
- **wizard/state 联动**：最近 job 为 `single_point_rt_host` 时，第 5 步不再要求两段离线 WAV——job allocated/running 时 `blocked`（可在第 5 步启动并轮询），`succeeded` 时 `passed`。第 6 步（analysis）以 `design.json` artifact 为 gate：job `succeeded` 且 design artifact 存在 → `passed`（reason 明说 verdict 是 `PREDICTED_ONLY`、不是实测 PASS）；succeeded 但缺 design.json → `not_available`（如实报证据缺口，不给任务号）；job 未成功 → `blocked`（可重试）。第 7 步（design）以 compile 产物为 gate：`plan.bin` 与 `compile-report.json` artifact 都存在 → `passed`（reason 明说 plan 已被 compile 验证、verdict 仍是 `PREDICTED_ONLY`、未做 remeasure/holdout、运行数据面未动）；succeeded 但缺 compile 产物 → `blocked`（重跑 job，不假装有方案）。第 8 步（review_apply）：job `apply_state=applied` → `passed`；否则 `blocked` 并提示手动两阶段 apply（`POST .../apply` 先 `stage=prepare` 再 `stage=commit`）；**不再返回 `not_available` 占位**。
- **job steps（6 步，顺序固定）**：`validate` → `sweep_capture` → `quality_check` → `solve_g` → `compile` → `bundle`。详情 `steps[].name` 就是这六个机器名（与离线 job 的 5 步不同）。
  - `validate`：目标必须是 rt-host；MicProfile 必须可用且校准文件可读、sha256 与声明一致；`audible_sweep_authorized` 必须 true；再做一次只读 `cal_status` 预检（设备缺失/未启动/**不可绕过的安全故障**/合成引擎(simulated)/rt-host 未接线在进入校准模式前失败；**输入域 underrun/overrun 锁存（`fault.calibration_bypassable=true`）不再阻塞**，对应 rt-host 故障码 `ERR_RUNTIME_INPUT_UNDERRUN`；**用户静音不再拒绝**。进入后 rt-host 先暂停 AES67 输入、清掉仅输入域的锁存故障并开校准旁路，因此“没有 AES67 输入”也能做本地测量；输出/处理器/方案/设备故障仍 fail-closed）。失败稳定码：`E_MIC_PROFILE` / `E_RT_HOST` / `E_AUDIBLE` / `UNAVAILABLE`。
  - `sweep_capture`：`cal_enter{audible:true, mic:{device,serial,cal_path,cal_sha256,orientation}, channels?, level_dbfs?}`（`mic` 来自已保存的 MicProfile，按会话覆盖）→ `cal_measure{audible:true}`（异步 accepted，取 `measure_id`/`session_id`）→ 每 **250 ms** 轮询一次 `cal_status`（总超时默认 **30 min**，可配置），每轮检查取消令牌；`done` 时写 `measurement.json`。**成功路径不在这里 `cal_leave`**（`solve_g` 必须在校准模式下、measurement 成功之后调用 `cal_solve`，leave 延后到 `bundle`）；**失败/取消仍然立刻 `cal_leave`**（既定语义：`cal_enter/cal_measure/cal_leave/cal_solve` 不重试）。
  - `quality_check`：读 `measurement.json`，只搬运 rt-host 真实给出的 `quality`/`verdict` 字段。rt-host 当前 `cal_status` 只提供测量摘要（`snr_db`/`capture_peak_dbfs`/`xruns`/`clipped_samples`/`valid_slots`/`total_slots`），没有闭环质量门对象 → `quality.json` 写 `available:false` + `verdict:null` + 原因，**绝不写假 PASS**。失败/取消时先 `cal_leave` 再返回原错误。
  - `solve_g`：在校准模式下、本会话 measurement 成功后调用 `cal_solve{target:"flat"}`（异步控制 op，不重试）→ 把回执里的 `design` 对象与 `verdict`/`note` **逐字段拷贝**成 `design.json`（缺失即 null，不补值；daemon 不重算设计），并校验 `design.measure_id` 等于本 job 的 `measurement.json measure_id`、`design.applied` 不得为 true。缺 `design` 对象/非对象/与本次测量错配 → 稳定码 `E_CAL_SOLVE`（**不伪造 design**）。失败/取消时先 `cal_leave` 再返回原错误。
  - `compile`：读 `design.json` 的 `design.plan`（path/sha256/graph_id/bytes/block_size/sample_rate/channels）→ **由 daemon 真读** `design.plan.path`（必须是绝对路径、普通文件、大小在 (0, 64 MiB] 内）→ 重算 sha256 并与回执比对 → 校验 `KHAENPLN` 魔数 → `Plan::decode`（ABI v3）→ 解码出的 graph_id/block_size/sample_rate/channels 必须与回执一致 → 写 job 目录内 `plan/plan.bin`（`ArtifactKind::CalibrationDraft`）与 `compile/compile-report.json`（schema `khaen-calibration-rt-host-compile/v1`；`source:"rt-host cal_solve"`、`verdict:"PREDICTED_ONLY"`、`applied:false`、`plan_sha256/graph_id/bytes/block_size/sample_rate/channels` + `receipt` 原件 + 原因）。失败稳定码：文件层（不可读/非普通文件/空/超上限/sha256 或 bytes 不符）→ `E_CAL_PLAN`；字节层（魔数/ABI 解码/graph_id 或元数据不符）→ `E_PLAN_ABI`；design.json 缺失/不可解析 → `E_DESIGN_ARTIFACT`。**失败/取消时先 cal_leave 再返回原错误；绝不伪造 plan，也不写 PASS**。
  - `bundle`：`cal_leave` 幂等（**成功路径只在这里调用一次**；restart 后 resume 到 bundle 时补一次）→ 读 measurement/quality/design/plan/compile-report 证据（plan 会把 sha256 与 compile-report 重算比对）→ 写 `report.json`（真实 job id/`measure_id`/artifact sha256 + design 的 sha/verdict 与 plan 的 sha/graph_id 汇总；`verdict` 仍 null 并在 notes 说明 design 是 predicted-only、plan 已校验但 job 永不 apply、没有 remeasure/holdout）。design.json 或 compile 产物缺失/不可解析 → `E_DESIGN_ARTIFACT` / `E_CAL_PLAN`。
- **artifacts（白名单 + manifest sha 重算校验，均可下载）**：`measurement.json`（schema `khaen-calibration-rt-host-measurement/v1`；逐字段拷贝 rt-host `cal_status` 的 `measure` 对象与 `engine/simulated/real_capture/umik` 快照，缺失即 null，不补默认值）；`quality.json`（schema `khaen-calibration-rt-host-quality/v1`）；`design.json`（schema `khaen-calibration-rt-host-design/v1`，含 `job_id`/`measure_id`/`design`/`verdict`/`note`，后两者与 `design` 连缺失即 null，不补值；`design` 是 rt-host `cal_solve` 回执原样拷贝，predicted-only 设计）；`plan.bin`（job 内相对路径 `plan/plan.bin`：compile 从 rt-host 回执路径读回并验证过的 ABI v3 方案字节，**与 rt-host 写出的字节逐字节相同**；下载 sha 等于 compile-report 的 `plan_sha256`）；`compile-report.json`（job 内路径 `compile/compile-report.json`，schema `khaen-calibration-rt-host-compile/v1`，见 `compile` stage）；`report.json`（schema `khaen-calibration-rt-host-report/v1`，含 measurement/quality/design/plan/compile-report 的真实 sha256、design verdict 与 plan sha/graph_id 汇总；`plan.applied=false`）；`artifacts.manifest.json`（JobManager 终态写，schema `khaen-calibration-artifacts/v1`）。`plan/plan.bin` 是 job 目录内相对路径（rt-host 的绝对路径只出现在 design.json 回执内容里，不进 artifact registry/下载路径）。
- **详情加法字段**：`inputs_rt_host:{audible, channels, level_dbfs}` 回显会话输入；`inputs` 为 null（rt-host job 不读上传录音），`reasons` 说明；`result` 为 null（不做闭环判定）且 `verdict` 为 null（quality.json 无 verdict、design 的 `PREDICTED_ONLY` 不是 PASS），`reasons` 另给 `plan` 说明（compile 验证过的 plan sha/graph_id 与“job 不自动 apply，需显式两阶段 apply”）；`engine` 来自 rt-host 回执；**design/plan 都不是 PASS，也不能当成实测通过**。
- **取消**：`POST /api/calibration/jobs/{id}/cancel` 协作式推进；轮询循环每 250 ms 检查取消，随后 `cal_leave`，job 终态 `cancelled`（不产生 `measurement.json`）；`quality_check`/`solve_g` 阶段同样检查取消并 `cal_leave`，取消时不产生 `design.json`。若取消恰好落在 stage 边界（没有 stage 可跑），backend 释放时兜底补一次 `cal_leave`；**每个 job 执行实例最多发出一次 `cal_leave`**（leave 失败不重试；兜底只在一次都没发过时生效；进程崩溃后 resume 到 bundle 的新实例会补一次，属跨进程兜底）。
- **失败语义**：rt-host 业务错误码原样进 job `error.code`（如 `measure_failed`、`E_QUALITY_SNR`、`mic_declaration_invalid`、`mic_cal_file_invalid`、`device_absent`、`audio_blocked`、`format_unsupported`），`error.message` 同时保留 code/stage_code/人读原因；daemon 侧稳定码 `E_RT_HOST`（控制通道不可用/目标不对）、`E_CAL_STATUS`（`cal_status` 回执畸形）、`E_CAL_MEASURE`（`cal_measure` 回执缺 measure_id/session_id）、`E_CAL_SOLVE`（`cal_solve` 回执缺 design 对象/与本次测量错配，不伪造设计）、`E_DESIGN_ARTIFACT`（compile/bundle 缺 `design.json`/不可解析）、`E_CAL_PLAN`（`design.plan.path` 不可读/不是普通文件/空/超过 64 MiB/plan sha256 或 bytes 与回执不符——daemon 必须真读文件，不静默跳过 compile）、`E_PLAN_ABI`（plan 字节无 `KHAENPLN` 魔数/ABI v3 解码失败/解码出的 graph_id 或 block_size/sample_rate/channels 与回执不一致）、`E_MEASURE_TIMEOUT`、`E_CAL_LEAVE`（成功路径 `bundle` 的 leave 失败）、`E_MIC_PROFILE`、`UNAVAILABLE`。`cal_leave` 失败不掩盖原错误：原错误保留（含取消语义），message 追加 leave 失败，并尽力写 `cal_leave.json` 证据。
- **apply（仍是用户显式两阶段操作）**：job succeeded 且 compile 通过后，`POST /api/calibration/jobs/{id}/apply` 走**现有两阶段控制面**：`{stage:"prepare"}` → 控制面草稿 + 一次性 `engine_token`（回执带 `job_id/plan_sha256/previous_version`；plan 路径是 job 目录内的 `plan/plan.bin`，sha 由 daemon 重算并与 compile-report 比对）；`{stage:"commit", engine_token}` → 块边界生效并回写 job `apply_state=applied`/`applied_version`/`applied_block`；`{stage:"abort", engine_token}` 丢弃草稿。按 `host_link.target` 路由（rt-host = 控制通道，process = 进程内）。**job 永不自动 apply**（rt-host job 计划里没有 apply stage），`PREDICTED_ONLY` 不是 PASS，apply 成功也不代表实测通过；rollback 仍只对 Full job 生效。旧单发 `{}` 语义保留。
- **daemon 重启**：rt-host 测量会话状态在 rt-host 内存里，不可跨进程 resume；重启时尽力 `cal_leave` 后把 pending job **abandon 成 failed** 并带真实原因（不假装还在跑）。
- **设备/出声**：只有目标=rt-host、设备存在且未安全故障才会进入校准模式；可闻授权由请求显式给出。rt-host `cal_enter` 会在块线程原子地记录原 user mute → **暂停 AES67 输入**（停收包线程并清抖动缓冲，不依赖外部发送端停止）→ 打开校准旁路 → 软件静音；`cal_leave` 关闭旁路、恢复输入、并把原 user mute 原样恢复（不强制静音）。静音状态下也可以进入和测量（扫频经旁路可闻），状态字段 `input_paused`/`calibration_bypass`/`program_mute` 如实上报。daemon 侧全链路（测量→solve→compile→两阶段 apply）用脚本化 rt-host 回执 + 真实 ABI v3 plan 临时文件测过；**真机 UMIK/MOTU 窗口实测是 NOT_RUN**（需出声窗口与用户授权），真机 plan 回读与真机两阶段 apply 同样是 NOT_RUN（不得当成已实测）。

### 7.2.1 第 1 步「测量只录」（`single_point_measure`，D-038/D-041）

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/calibration/jobs` | `{kind:"single_point_measure", inputs:{audible:true, project?, channels?:[u32], level_dbfs?:f64, sample_rate_hz?, target_spl_db?:f64, levels?:[{channel,level_dbfs}], bands?:[{channel,start_hz,end_hz}], probe?:{seconds?,repeats?}, position_id?, position_label?, position_role?:"design"\|"validation", position_weight?}}`（后四个是面向闭环逐通道配平的加法字段，见 §7.2.1.1；带 position_id 且存在已保存布局时，显式 position_label/role/weight 须与布局一致（矛盾 400），省略字段在 validate 阶段按布局规范化值补齐并落盘到采集元数据，避免缺省成 design/1.0/null） | 202 `{ok, job_id, state, location}` |

- **它做什么**：daemon 先停 `khaen-rt-host`（独占声卡），调用隐藏的 `khaen measure-worker measure …` 在 `projects/<id>/measurement/capture/ch<N>.wav` 写扫频回采，再起 rt-host 并重推当前方案。这一步**只录**：不算 IR、不拟合、不出方案（第 3 步才求解）。rt-host 是否真的被停/起由 job steps 如实记录。
- **设备（显式透传）**：daemon **显式**把播放设备（自己的 `KHAEN_ALSA_DEVICE`）与采集设备（已保存的 `MicProfile.device`）作为 `--playback-device`/`--capture-device` 传给 worker，**不依赖** worker 的 `hw:0,0` 缺省（新装机器上 daemon 的 env 里没有 `KHAEN_UMIK_DEVICE`，那样采到的是 MOTU 自己的输入）；没有可用 profile 时不传采集参数，worker 退回自己的缺省。
- **产物**：`measurement/capture/ch<N>.wav`、`measurement/measurement.json`（采集索引）、`measurement/tool-receipt.json`（测量工具回执，含 `backend`：真实 ALSA 时不是 `fake`；`fake` 只出现在测试后端，必须如实标注）、工程根 `manifest.sha256`（覆盖 `measurement/` 下全部文件）。**失败诊断**：测量 stage 失败时 job 目录里也会写一份**失败版 `report.json`**（schema `khaen-calibration-measure-failure/v1`，含 worker 退出码/pid/是否回收/输出尾部；成功版由 bundle stage 写），见 §7.2.1.2。
- **采集索引字段**：`schema/job_id/kind/project/tool/tool_version/recorded_unix/imported_unix/sample_rates_hz/points/frames/total_bytes/captures[{channel,artifact,bytes,sha256,sample_rate_hz,channels,frames,recorded_unix,level_dbfs?,sweep?,stimulus_source?}]/tool_receipt{artifact,sha256,bytes}`。daemon 对每个 WAV 重算 sha256 并核 RIFF/WAVE 头与回执一致后才写索引（不信任回执本身）。`level_dbfs`/`sweep`/`stimulus_source` 是逐采集测量声明的加法字段（见下一条）。
- **逐采集测量声明（纯加法）**：`captures[]` 的每个条目可以带
  - `level_dbfs`：该通道**实际**驱动电平（dBFS）；
  - `sweep`：该通道**生效**的扫频声明，字段 `start_hz/end_hz/seconds/fade_ms/repeats/repeat_gap_seconds/pre_seconds/post_seconds`；
  - `stimulus_source`：逐字段的人读来源（哪个回执键、pre 的两半怎么相加），只供排障，消费方可忽略。

  **`sweep.pre_seconds` 已经包含设备 settle**：测量 job 写的是 `回执 sweep.pre_seconds + 回执 devices.settle_ms/1000`（µs 取整），口径与求解侧从回执推导缺省 stimulus **完全一致**（`154ce43`）——采集文件里扫频起点在 settle+pre，所以分析侧读到这个值就直接当播放起点用，**绝不再叠加 settle**（否则少算/多算整段 settle，质量门的 `direct_sound` 会按错误起点判）。
  
  **取值优先级（回执内部）**：逐采集键（逐采集声明的 `captures[].level_dbfs`/`.sweep`）> 回执根键（根级的 `levels[channel].level_dbfs`、根 `sweep`）> **不写**。上游没给的字段不写进索引（缺字段不编）；读侧再回落到请求的 `stimulus`，最后才用分析缺省。`pre_seconds` 尤其严格：回执有 `sweep.pre_seconds` 但**没有** `devices.settle_ms` 时**不写**（只写 pre 会少算整段 settle，正是推导缺省时踩到的坑），原因原文写进 `stimulus_source.pre_seconds`。
  
  **合并时逐采集字段跟着条目走**：两个不同电平/频段的 job 合并后，每个 capture 保留自己那一份 `level_dbfs`/`sweep`，互不覆盖；旧索引里这些字段畸形 -> 整份不合并（与既有"不猜、不平半份"同一判据，原因写进 `merge_skipped_reason`）。
  
  **为什么（2026-12-14 N150 + MOTU + UMIK-1 真机实测）**：同一条 -24 dBFS 扫频下各声道链路增益差约 **13 dB**（前置峰值 93 dB SPL、顶置 98–101、低音炮 107.9），所以驱动电平必须**逐通道**给；低音炮必须**带限**扫频（全带宽扫过炮后几乎全静音、只剩一个瞬态，分析直接报 `E_ANALYSIS_ONSET`）。在这之前索引里只有一个项目级刺激声明，同一工程里用不同电平/不同频段测出来的通道没法一起求解，只能拆成两个工程（真机上的做法）。
- **跨批次合并**：同一工程多次测量时，索引**累加**而不是整份覆盖——本次测到的声道用新捕获替换旧条目，本次没测的声道**保留**旧条目（artifact/sha256/bytes/frames/recorded_unix 原样），`points/frames/total_bytes/sample_rates_hz` 按合并结果重算，`job_id` 为最后写入者。加法字段：`tool_receipts:[{job_id,artifact,sha256,bytes}]`（时间序，≤32，丢最旧）、`merged:bool`、`merged_from_jobs:[...]`（≤32）。
- **不合并的边界（不猜、不平半份）**：索引不存在/非 JSON/schema 或 `project` 不符/缺 `job_id`/captures 条目畸形时，整份退回「只用本次捕获」，原因原文写进 `merge_skipped_reason`。旧版索引（只有单条 `tool_receipt`）由 `job_id` 推导历史，不算猜。
- **为什么重要**：0.2.35 之前分批测量会让前一批声道从索引里消失（真机 job-0035/0036 实测：先测 `[0,1]` 再测 `[2,3,4,5,7]`，索引只剩 `[2,3,4,5,7]`，front 组求解直接 `E_SOLVE_NO_CHANNELS`）。有了跨批次合并，分批测量才有意义；合并后 `bundle` 仍按磁盘真实字节复算，旧 WAV 被删/改会如实失败（`E_MEASURE_CAPTURE`）。

#### 7.2.1.1 按目标声压的闭环逐通道配平（D-050）

**为什么不能预测声压**：2026-12-14 在 N150 + MOTU UltraLite-mk5 + UMIK-1 上，用**同一个** -24 dBFS
扫频逐通道回采，峰值声压是 前置 **93** / 顶置 **98–101** / 低音炮 **107.9** dB SPL——同一个数字电平
在声道之间差 **13 dB** 以上；大信号还有 **6–8 dB 压缩**（顶置的隐含链路增益在 -24 dBFS 时
122.4/124.9 dB，降到 -44.9 dBFS 时变成 130.0/131.0 dB）。喇叭灵敏度 + 功放增益 + 房间位置共同决定，
没有可靠先验。用户要求「不许超过 80 dB SPL」，并明确 **D-050：不许预测声压，要用闭环从低电平往上调**。

**请求（`kind:"single_point_measure"` 的 `inputs`，四个都是加法字段；都不给时行为与逐采集声明版逐字一致）**

| 字段 | 类型 | 含义与约束 |
|---|---|---|
| `target_spl_db` | 可选数字 | 目标峰值声压（dB SPL），**60..=95**；给了就走闭环。必须先给 `channels`（闭环要按通道逐个配平，不能退回 worker 默认单通道）。 |
| `levels` | 可选数组 | `[{channel:u32, level_dbfs:f64}]`，显式逐通道驱动电平（-60..=-1 dBFS）。**给了就不再搜索**（`target_spl_db` 同时给也不再搜索——电平优先）。通道不得重复，且必须是本次 `channels` 的子集。 |
| `bands` | 可选数组 | `[{channel:u32, start_hz:f64, end_hz:f64}]`，逐通道带限（对应 worker 的 `--channel-band`）。范围 `20..=20000` Hz 且 `start_hz < end_hz`；通道不得重复且必须是 `channels` 的子集。与闭环**相互独立**：只给 bands 时就是纯逐通道带限。 |
| `probe` | 可选对象 | `{seconds?:f64, repeats?:u32}`，探针扫频形状。`seconds` 默认 **1.0**（0.25..=5）、`repeats` 默认 **1**（1..=8）。只有闭环用；正式测量固定用 worker 缺省的 **5 s × 3 遍**。 |

**闭环怎么做（daemon 侧编排，不碰设备代码）**

1. **起始电平 = 允许的最低驱动电平（`-60 dBFS`）**，不是声压预测。真机实测链路上第一轮是
   57 / 70 / 77.9 dB SPL（前置/顶置/低音炮），**全部低于 80 dB 目标**：任何链路都不可能在第一轮被推响。
   （任务书里写的 `clamp(target_spl_db - 20, -60, -1)` 是量纲错的：target 是 dB SPL、电平是 dBFS，
   按字面算恒得 -1 dBFS = 允许的最高电平，真机第一轮就会是 116–136 dB SPL。）
2. **每轮探针**：用 `probe` 的**短扫频** + 当前逐通道电平 + 逐通道带限跑一次 worker，产物落在
   **job 目录**的 `probe/round-<N>/`（`<job artifacts>/probe/round-<N>/`），**不进工程
   `measurement/` 索引**（探针不是测量数据，不能进求解输入）。读每份采集 WAV 的峰值 →
   `SPL = spl_from_dbfs(peak_dbfs, UMIK_SENS_FACTOR_DB)`（= 峰值 dBFS + **112.2 - 0.011**，与
   §7.5 的 `channels[].spl_peak_db` 同一份常数、唯一口径）→ 交给电平搜索决定下一轮电平。
3. **修正规则**：`step = clamp(target - 实测SPL, ±12 dB)`，下一轮电平 = 当前电平 + step（夹到
   `[-60, -1] dBFS`）。从下往上时步长永远不超过误差本身 ⇒ 线性链路不越目标、压缩链路更不会越；
   收敛判据只看**本轮实测**（`|target - 实测| <= 1.0 dB`），不按轮次推断。最多 **6 轮**。
4. **收敛后才正式测量**：用**收敛后的逐通道电平** + 逐通道带限跑一次正式测量（`--sweep-seconds`/
   `--repeats` 都不传 = worker 缺省的 5 s × 3 遍），产物进工程索引与 `manifest.sha256`；索引里每个
   capture 自带 `level_dbfs`（逐采集声明），所以"这个采集是用多少 dBFS 测的"有唯一答案。
5. **采集不到声音就停**：探针峰值低于 **-70 dBFS** 时判 `E_LEVEL_SEARCH_IMPOSSIBLE`——绝不把
   "没测到"当成"还差 20 dB"去抬电平（麦克风/路由/静音断了会被一路推到上限）。

**失败语义（job failed，不静默用最后一轮）**

| 情况 | `error.code` | 说明 |
|---|---|---|
| 用了满 6 轮仍不收敛 | `E_LEVEL_SEARCH_NOT_CONVERGED` | 轮次用完；`error.message` 带**每一轮**的实测 SPL、电平与耗时。 |
| 电平顶到 -60/-1 dBFS 仍差 / 通道集合不符 / 探针没声音 | `E_LEVEL_SEARCH_IMPOSSIBLE` | 目标不可达，不继续猜。 |
| 配置非法（目标越界等） | `E_LEVEL_SEARCH_INVALID` | 调用方错误。 |

三者都不会产出新的测量索引条目；探针轮次的证据仍留在 job 目录（`level-search.json` + `probe/`）。

**400 边界错误（创建期）**：`levels`/`bands` 的通道不是本次 `channels` 的子集（或缺 `channels`）→
HTTP **400** `invalid_request`，`error.message` 首段是 **`E_MEASURE_CHANNEL`**，`details.field`
是 `inputs.levels` / `inputs.bands` / `inputs.channels`；`target_spl_db`、`level_dbfs`、带限范围、
`probe.seconds`/`probe.repeats` 越界或非有限 → 400，message 首段是 **`E_LEVEL_SEARCH_INVALID`**，
`details.field` 精确到 `inputs.target_spl_db` / `inputs.levels[0].level_dbfs` /
`inputs.bands[0].start_hz` / `inputs.bands[0].end_hz` / `inputs.probe.seconds` / `inputs.probe.repeats`。
（稳定码写在 message 首段是因为 `CalibrationError.code` 是固定枚举 `invalid_request`；job 失败侧
的 `error.code` 就是上表里的真码。）未知字段在 `levels[]`/`bands[]`/`probe{}` 内部一律 400。

**`report.json` 的 `level_search` 段（job 目录里另有同内容的 `level-search.json`）**

```json
{
  "target_spl_db": 80.0,
  "tolerance_db": 1.0,
  "start_level_dbfs": -60.0,
  "max_step_db": 12.0,
  "max_rounds": 6,
  "probe": { "seconds": 1.0, "repeats": 1 },
  "rounds": [
    {
      "round": 1,
      "probes": [{ "channel": 0, "level_dbfs": -60.0, "spl_peak_db": 57.0 },
                 { "channel": 7, "level_dbfs": -60.0, "spl_peak_db": 77.9 }],
      "status": "continue",
      "next_levels": [{ "channel": 0, "level_dbfs": -48.0 },
                      { "channel": 7, "level_dbfs": -57.9 }],
      "elapsed_seconds": 16.4,
      "code": null,
      "reason": null
    }
  ],
  "final_levels": [{ "channel": 0, "level_dbfs": -37.0 },
                   { "channel": 7, "level_dbfs": -57.9 }],
  "converged": true,
  "total_elapsed_seconds": 38.9
}
```

- `status` ∈ `continue | converged | exhausted | impossible`；`code` 恒等于 status 的稳定码
  （`continue`/`converged` 为 `null`）。**终态轮不给 `next_levels`**（空数组），失败时
  `final_levels` 也是空数组——绝不让"最后一轮的电平"看起来像收敛结果。
- 每轮每通道的**实测 SPL** 与**实际耗时**（`elapsed_seconds`，含设备 settle）都在里面：探针是会出声的
  （默认每通道每轮约 5.2 s），这个段就是"校准更安静但更久"的账本。
- 没走闭环的 job（没给 `target_spl_db`，或给了显式 `levels`）该段是 `null`，原因写在
  `report.json` 的 `level_search_note`。

**时长安全**：`validate` stage 在**碰设备之前**按「通道数 × 6 轮 × (每通道 6 s 固定开销 +
`probe.seconds` × `probe.repeats`)」核对 **600 s** 探针预算，超出即以 `E_MEASURE_INPUT` 失败
（不让 job 超时把一轮扫频打断）。默认 8 通道 = 336 s，落在预算内。
#### 7.2.1.2 设备独占守卫与失败诊断

**真机依据（2026-12-14 下午，N150 + MOTU UltraLite-mk5 + UMIK-1，三次测量失败）**

1. **job-0059 / job-0062 `ABANDONED`**：另一个会话在同一台设备上反复
   `systemctl stop/start khaen-daemon`（journal 15:00/15:05/15:06/15:09/15:10），把正在跑的
   measure-only job 直接打断成 abandoned。
2. **job-0065 `E_MEASURE_TOOL` "measurement worker ... failed (exit status: 4)"**：worker 日志显示它
   已经开始测通道 0（驱动电平 -60 dBFS）随后退出 4；同一时刻 daemon journal 有
   `rt-host control socket ... Connection refused`，而
   `/proc/asound/card0/pcm0p/sub0/status` 是 `state RUNNING, owner_pid = khaen-rt-host`——
   **"停掉 rt-host" 与 "worker 抢设备" 之间存在竞态**：rt-host 还没真正让出 PCM，worker 起来必然拿不到。
   旧错误还把诊断丢光了，只剩一行 "exit status: 4"。

**起 worker 前的守卫（停 rt-host 之后、spawn 之前）**

`ExternalTool` 在 `suspend()` 之后、spawn worker 之前等两件事**同时**成立：

1. **rt-host 确实停了**：`systemctl is-active --quiet khaen-rt-host` 说 inactive，
   **且**控制 socket（默认 `/run/khaen/rt-host.sock`）不再可连接（能连 = 进程还在，哪怕 systemd 说它停了）；
2. **目标播放设备空了**：默认读 `/proc/asound`——`cards` 把 `hw:CARD=<id>,DEV=<n>` 的卡名映射成
   card 序号，再逐 `card<N>/pcm<M>p/sub<K>/status` 读 `state` 与 `owner_pid`；**只有
   `state: CLOSED` 算空闲**（`RUNNING` 就是真机那次 rt-host 仍握着 card0 的样子）。
   探测实现可注入（`DeviceOccupancyProbe`），单测用假实现与 `/proc/asound` fixture 目录，
   不碰设备。请求没点名播放设备 / 不是 `hw:` 名字 / 读不到 `/proc/asound` = **判断不了**：
   不因为"探测不到"阻塞测量（回执里写原因），这也是 Windows 开发机上的行为。

仍被占用就有界重试：**21 次 × 250 ms = 5 s**（`DEVICE_GUARD_PROBES`/`DEVICE_GUARD_INTERVAL`），
耗尽即失败——此时 **worker 一次都没起**，不会出现两个进程抢同一块 PCM。

**稳定错误码（job `error.code`）**

| 情况 | `error.code` | 说明 |
|---|---|---|
| 停 rt-host 后设备仍被占用（或 rt-host 仍可达） | `E_MEASURE_DEVICE_BUSY` | `error.message` 点名**设备**（如 `hw:CARD=UltraLitemk5,DEV=0`）与**持有者 pid**，并说明"另一个会话/服务正在使用设备、worker 没有启动"。`details` 见下表（`reason=device_held` 或 `rt_host_running`）。 |
| 停/启 rt-host 本身失败（systemctl 执行不了/命令失败） | `E_MEASURE_TOOL` | 既有语义不变：`suspend()` 失败直接失败，不 spawn worker。 |
| 测量成功但 rt-host 启不回来 | `E_MEASURE_RT_HOST_RESTART` | **绝不报成功**：数据面没人管，必须显式失败；message 说明 data plane is down，`details.rt_host_restart_failed=true`、`details.rt_host_error` 给 systemctl 原文。 |
| 测量失败 + rt-host 也启不回来 | 原错误码 | 第一现场优先（例如 `E_MEASURE_DEVICE_BUSY`/`E_MEASURE_TOOL`），message 追加恢复失败，同样带 `details.rt_host_restart_failed=true` + `details.rt_host_error`。 |
| worker 退出非 0 / 超时 / 观察不了 | `E_MEASURE_TOOL` | `error.message` 是**人话**（退出码、pid、是否回收、耗时），完整排障信息在 `details`（`exit_code`/`worker_output`/…）。绝不再出现只有 "exit status: 4" 的哑错误。 |

**job 失败体的形状（含失败诊断）**

`GET /api/calibration/jobs/{id}`、列表行与 `apply.error` 里的失败体是
`{code, message}`，**只有当 backend 真的提供了细节时**才多一个 `details` 键（对象）：
**没有细节时省略该键**——不是 `"details": null`，也不是 `"details": {}`（既有失败路径的形状不变，
例如 solve 的 `E_SOLVE_QUALITY` 仍是 code+message）。`details` 的值是**扁平标量**
（字符串/整数/布尔/null；不嵌套对象/数组），键名稳定：

| `details` 键 | 类型 | 含义 |
|---|---|---|
| `exit_code` | 整数或 null | worker 进程退出码（被信号杀掉时为 null，不编 0）。 |
| `worker_output` | 字符串 | worker 的 stdout/stderr **尾部**：各取最后 **20 行**，合并后从尾部截断到 **≤4096 字节**。 |
| `worker_pid` | 整数或 null | worker 子进程 pid。 |
| `worker_reaped` | 布尔 | 子进程是否已被 `wait()` 回收；**false = 可能还残留**（如实报，不假装干净）。 |
| `worker_started` | 布尔 | 是否真的起过 worker（守卫失败时为 false：一次都没起）。 |
| `timed_out` | 布尔 | 是否因超时被杀。 |
| `elapsed_ms` | 整数 | 本次 worker 执行耗时（毫秒）。 |
| `device` | 字符串或 null | 守卫探测的播放设备（ALSA 名）。 |
| `holder_pid` | 整数或 null | `/proc/asound` 里占着 PCM 的 `owner_pid`。 |
| `pcm_node` / `state` | 字符串 | 占用的 PCM 节点（如 `card0/pcm0p/sub0`）与 `status` 的 `state`。 |
| `reason` | 字符串 | `device_held` / `rt_host_running`（守卫失败）；其它失败不写。 |
| `probes` / `waited_ms` | 整数 | 守卫探测了几次、等了多久。 |
| `rt_host` / `rt_host_evidence` | 字符串 | 守卫看到的 rt-host 状态（`stopped`/`running`/`unknown`）与判据。 |
| `rt_host_restart_failed` / `rt_host_error` | 布尔 / 字符串 | 启回 rt-host 失败时如实写（见上表）。 |

**取消与回收**：`POST /api/calibration/jobs/{id}/cancel` 在校验/测量进行中协作式生效；
worker 轮询循环每 100 ms 检查取消，**取消时 kill + wait 回收子进程**（不能让一个进程继续占设备），
job 终态是 `cancelled`（不冒充 failed），`details` 照常带 `worker_pid`/`worker_reaped`/`worker_output`；
如果回收失败，`worker_reaped=false` 与 pid 会写进失败版 `report.json`（见下）。

**失败版 `report.json`（job 目录，schema `khaen-calibration-measure-failure/v1`）**：
测量 stage 失败时 daemon 会把现场证据写进 job 目录的 `report.json`（成功版的
`report.json` 由 bundle stage 写，两者不会同时出现）：`{schema, job_id, kind:"single_point_measure",
generated_unix, project, failed:true, cancelled, error:{code,message,details}, verdict:null,
verdict_reason, worker:{started,exit_code,pid,reaped,timed_out,output_tail}, plan/design:{available:false,
reason}, applied:false, notes}`。写盘失败不掩盖真实错误（`error.code`/`error.message`/`error.details`
已经是第一现场）。

**NOT_RUN / 边界**

- 2026-12-14 那个"rt-host 仍持有 card0 时 worker 起来必挂"的竞态**本身**无法在单测里复现：单测用
  注入的设备探测 + 假 runner 证明"忙就重试、耗尽就 `E_MEASURE_DEVICE_BUSY`、空闲才 spawn"，
  真机复现仍需设备窗口（NOT_RUN）。
- `/proc/asound` 解析用 fixture 目录测过（cards 映射、`state`/`owner_pid`、CLOSED 才算空闲），
  真机 `/proc/asound` 结构与 fixture 一致（2026-12-14 现场读取），但**非 Linux 平台不做设备探测**
  （恒"判断不了"= 不阻塞，原因写进回执）。
- daemon 被 `SIGKILL`/重启时，已经 spawn 的 worker 子进程**不会**被旧进程回收（没有 parent-death
  signal）；这类 `ABANDONED` job 仍由 JobManager 的 abandon 语义报出来（如实写 abandoned，
  不假装成功）。**父进程死亡后子进程的自动回收不在本任务范围**（需 systemd KillMode / pdeathsig，
  另派任务）。

### 7.3 求解 job（`calibration_solve`：工程测量 + 按组曲线 -> 求解结果 + 编译好的方案）

四步链的第 3 步（D-037/D-038）。它**不测量、不开设备、不出声**：吃工程目录里前两步已经落盘的测量（`projects/<id>/measurement/`）与分析产物，按"当前布局派生出的组 -> 用户目标曲线"做 PEQ 拟合，把结果编译成 ABI v3 方案字节并过 host 准入预算。请求显式给 `inputs.fir` 时还调用 `design_post_fir_lanes` 做每 lane 混合相位 FIR（单 lane 门失败回退 δ@D），把 `fir_lanes` 写进 `solution.json` 并把方案编译为 **ABI v4**（`post_fir`）；不给 `inputs.fir` 时行为/字节与旧链路相同（ABI v3）。判定恒 **`PREDICTED_ONLY`**（拟合残差 + 准入），没有 remeasure/holdout，**不是测量 PASS**。**job 本身永不 apply**；第 4 步"应用"是用户显式调用的两阶段控制面操作，现已对本 kind 生效（plan 在工程目录，apply 前先对账，见本节 apply 条）。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/api/calibration/jobs` | `{kind:"calibration_solve", inputs:{project?, group_curves:{<组 id>:<曲线 id>}, stimulus?, block_size?, channels?, fir?}}`（与离线/rt-host/measure 同一路由、同一 202 形状；同刻只允许一个 active job，冲突 409 `switch_busy`） | 202 `{ok, job_id, state, location}` |

- **inputs 形状**：
  - `project`（可选字符串）：工程 id，1..=64 个 ASCII 字母/数字/`-`/`_`；缺省取 `KHAEN_CAL_MEASURE_PROJECT`，再缺省 `default`（与 measure-only job 同一解析）。
  - `group_curves`（**必填对象**）：至少一条 `{组 id: 曲线 id}`。组 id ∈ `all|front|surround|height|sub|custom`（必须是当前布局**真的派生出来**的组）；曲线 id 是 `projects/<id>/targets/<id>.json` 的内容 sha256（`POST /api/calibration/target-curves` 返回的 `id`）。
  - `stimulus`（可选对象）：本次测量的扫频声明，字段 `sample_rate_hz/start_hz/end_hz/seconds/level_dbfs/fade_ms/repeats/repeat_gap_seconds/pre_seconds/post_seconds/tail_s` 全部可选。**缺省的字段从测量回执推导，不是硬编码缺省**：`sample_rate_hz`/`level_dbfs` 取 `projects/<id>/measurement/tool-receipt.json` 的同名根键，`start_hz/end_hz/seconds/fade_ms/repeats/repeat_gap_seconds/post_seconds` 取回执 `sweep.*`，**`pre_seconds` = 回执 `sweep.pre_seconds` + 回执 `devices.settle_ms`/1000**（采集文件里扫频起点在 settle+pre：2026-12-14 N150 真机实测，回执 `sweep.pre_seconds=1.5` + `devices.settle_ms=1200` 时采集里起点是 2.7 s，只按 1.5 声明会让质量门的 `direct_sound` 检查报 `+1221.75 ms from the declared playback start` 并以 `E_SOLVE_QUALITY` 失败；同一份测量声明 2.7 后全过，重算不重测）。请求里**显式给了的字段永远优先**（显式 `pre_seconds` 不会再叠加 settle）。回执不存在/JSON 坏/字段缺失或类型不对时该字段**退回分析默认**（48 kHz 口径），原因写进 `projects/<id>/solution/solution.json` 的 `stimulus_source.fields.<字段>.reason` 与 `notes`（不猜、不静默，`stimulus_source.receipt.status` 取 `read|missing|unreadable|invalid_json|skipped`）。
  - `block_size`（可选整数）：方案块长，必须是 ABI 支持的块长（缺省 `khaen_core::rt::DEFAULT_BLOCK_SIZE`）。
  - `channels`（可选整数）：方案 DAC 宽度 1..=64。**缺省 = 运行期引擎通道数**（读 `<state_dir>/model.json` 的 `dac_channels`；读不到时才退回「最大被处理通道号 + 1」）；给了但与运行期通道数不一致 → 创建期 400 `invalid_request`（`details.field=inputs`，message 同时给出两个宽度）。为什么必须相等：方案是给**正在跑的那个引擎**加载的，控制面在 prepare 编译期校验 `plan.channels == config.channels`，不等就 `{stage} channel mismatch`——只测一组（例如 front 两路）时按「最大被处理通道号 + 1」编译出来的窄方案永远 apply 不了（2026-12-13 真机彩排实测，见 HANDOFF/20261214-khaen-real-measure-window/）。比被处理通道还窄同样拒收（不静默截断）。
  - `fir`（可选对象；**缺省不设计 FIR，输出仍 ABI v3**）：每 lane 混合相位 FIR。字段：必填 `taps`（整数 8..=4096）、`band_hz`（`[lo_hz, hi_hz]`，20..=20000 且 lo<hi）、`latency_samples`（声明的对齐延迟 D，整数，`D+1 <= 4096`）、`lanes`（要设计 FIR 的 DAC lane 数组，非空、不可重复；**显式列 lane**——是否排除 sub 由调用方决定；未列/未过门的 lane 一律 δ@D 占位；要求每个列出的 lane 都是已测通道且有按组目标曲线，否则 `solve_g` 结构化失败 `E_SOLVE_FIR`）。可选 `smoothing_oct`/`eval_smoothing_oct`（缺省均 1/3，只给 `smoothing_oct` 时 eval 同值）、`boost_db`（缺省 6）、`cut_db`（缺省 12）、`band_cap`（`[lo,hi,cap_db]`）、`limits`（`[max_mag_db,max_phase_deg,rms_db]`，缺省 1/5/0.5）、`phase_policy`（`{mode:"zero"}` 缺省，或 `{mode:"budget", frac, frac_lo?}`；`zero` 不接受 frac/frac_lo，`budget` 必填 frac∈[0,1]，frac_lo∈[0,1]）。未知字段 400。
    输出：`solution/solution.json` 顶层加 `fir_lanes`（schema `khaen-fir-lanes/v1`，与校准产物同形，含每 lane `coeffs`/`phase_family`/`coeff_sha256`）、`fir`（schema `khaen-t403-solve-fir/v1`：解析后的 spec、`requested_lanes`/`applied_lanes`/`fallback_lanes`/`delta_lanes`、每 lane `outcomes` 诊断）、`inputs.fir`、`plan.post_fir`，且 `plan.schema` 为 `khaen-plan/v4`。真实 22-lane 基线需在 `lanes` 显式列出要设计的 lane（如 `[0,1,2,3,4,5]`；sub lane7 是否按设计建议排除由调用方决定，其余 lane 自动 δ@D）。
  - 未知字段一律 400（不静默忽略）。
- **创建期校验（400 `invalid_request`，`details.field` 指向字段）**：空 `group_curves` -> `inputs.group_curves`；坏组 id / 坏曲线 id（不是 64 位小写 hex）-> `inputs.group_curves.<组>`；坏块长 -> `inputs.block_size`；`channels` 越界 -> `inputs.channels`；`stimulus.sample_rate_hz` 不在 `[44100,48000,88200,96000]` -> `inputs.stimulus.sample_rate_hz`；非法 `fir`（空/重复 lanes、taps 越界、D 过大、band 非法、budget 缺 frac、zero 带 frac、采样率非 48 kHz 等）-> `inputs.fir`；未知字段 -> `inputs.<字段>`。输入非法不排队假 job。
- **job steps（3 步，顺序固定）**：`validate` → `solve_g` → `bundle`。没有 `sweep_capture`/`measure`/`quality_check`/`compile` 独立步骤：
  - `validate`：输入形状/工程 id/块长/通道 + 工程目录与 `measurement/measurement.json` 存在性 + 声明组在当前布局里可派生。失败码：`E_SOLVE_INPUT` / `E_SOLVE_PROJECT` / `E_SOLVE_MEASUREMENT` / `E_SOLVE_GROUP_UNKNOWN`。
  - `solve_g`：一次确定性的求解通过——重跑质量门（与第 2 步同一分析函数）-> 按组回读并核对曲线（内容 sha256/组归属）-> PEQ 拟合（`target_source=user_curve`）-> 若给 `inputs.fir` 则读分析 IR 的原始 f32 样本，逐 lane 跑混合相位 FIR 设计（`applied && passed` 才出 FIR；门失败/设计错误单 lane 回退 δ@D，不阻断其它 lane；未测/无目标 lane、重复/非法配置 -> `E_SOLVE_FIR`）-> plan 编译（无 FIR 为 v3；有 `post_fir` 为 v4）-> 准入预算（v4 含 worst-lane 峰延迟）。失败时把**求解器自己的细粒度步骤与稳定码**原样写进 `error.code`/`error.message`（message 形如 `calibration_solve step quality_check: ...`），不改码、不降级。
  - `bundle`：**只从磁盘复核**（solution/plan 的 sha256 与工程根 `manifest.sha256` 逐行相符；plan 重新解码为 khaen plan（无 FIR 为 ABI v3，带 `post_fir` 为 v4）且 graph_id/采样率/块长/通道数与 solution 记录一致），然后写 job 目录里的 `report.json`。
- **产物（工程目录是唯一真相，job 目录只有报告）**：`projects/<id>/solution/solution.json`（schema `khaen-calibration-solution/v1`：每通道 PEQ 系数/拟合统计/输入 sha256/方案身份/准入预算/判定，**无墙钟时间戳**所以同输入可逐字节复现；`inputs.stimulus` 是**有效声明**（回执推导后的值），`stimulus_source` 逐字段记录来源 `request|receipt|default` + 原因，job 侧 `report.json` 也带这一块；`verdict` 只含 `status`（恒 `PREDICTED_ONLY`）、`applied`、`reason`——测量质量门是否通过看 `analysis.pass`，**没有**任何「实测 PASS」字段，勿把质量门读成声学实测）、`projects/<id>/plan/plan.bin`（无 `inputs.fir` 为 ABI v3 方案字节，带 `inputs.fir` 为含 `post_fir` 的 ABI v4 方案字节）、工程根 `manifest.sha256`（sha256sum 格式：测量行由 measure job 写，solution/plan 行由本步追加/刷新并复核其余行）。**job 目录不复制 plan/solution**（避免"两份同名字节、哪份是真的"）；REST 下载 `solution.json`/`plan.bin` 是**只读视图**，daemon 每次请求都从工程目录读字节并重算 sha256。带 `inputs.fir` 时 `solution.json` 额外含 `fir_lanes`/`fir`/`inputs.fir`/`plan.post_fir`，`plan.bin` 为 ABI v4；`artifact_from_solution` 把 `fir_lanes` 原样带进校准产物（并 fail-closed 重解析），因此 `POST /api/model/calibration` 的 artifact 或 `{"job":"job-00xx"}` 会把每 lane 混合相位 FIR 合并进 model 编译（raw plan apply 则原样下发 v4）。
- **artifacts（可下载）**：`solution.json`、`plan.bin`（工程目录文件的只读视图；`sha256` 与 `report.json`/`solution.json`/`manifest.sha256` 对账，字节被改过 -> 409 `artifact_sha_mismatch`）、`report.json`（job 目录；schema `khaen-calibration-solve-report/v1`，含 solution/plan/manifest 的真实 sha256、graph_id、样本率/块长/通道、targets、admission、fit warnings、verdict）、`artifacts.manifest.json`（JobManager 终态写）。列表 `downloadable=true` 的四个名字都可下载。
- **失败语义**：`error.code` 是稳定码，M1 错误体只用于创建期 4xx；job 失败时 `error.code`/`error.message` 直接取自求解器：`E_SOLVE_INPUT`（输入形状/块长/通道）、`E_SOLVE_PROJECT`（工程目录不存在/工程 id 与测量记录不一致）、`E_SOLVE_MEASUREMENT`（测量索引/IR 缺失或 sha256 不符/格式不对）、`E_SOLVE_QUALITY`（质量门不过，不硬算）、`E_SOLVE_GROUP_UNKNOWN`（组不在布局里/布局不可派生）、`E_SOLVE_CURVE_MISSING`（曲线文件不存在）、`E_SOLVE_CURVE_STORE`（曲线文件不可信）、`E_SOLVE_CURVE_GROUP_MISMATCH`（曲线属于别的组）、`E_SOLVE_NO_CHANNELS`、`E_SOLVE_FIT`、`E_TARGET_CURVE_INVALID`（求解器对用户曲线的门，**原样透传**）、`E_SOLVE_FIR`（每 lane 混合相位 FIR 设计/装配失败：未测/无目标 lane、非法参数/配置错误）、`E_SOLVE_PLAN`（plan 编译/复核失败）、`E_SOLVE_ADMISSION`（准入预算不过）、`E_SOLVE_MANIFEST`（工程清单不符）、`E_SOLVE_IO`（产物写盘/读回失败）。失败不落 solution/plan（绝不写"看起来像"的产物）。
- **详情加法字段**：`inputs_solve:{project, group_curves, stimulus, block_size, channels, fir}`（原始请求形状，不补默认值）与 `solve:{project, solution:{name, artifact, sha256}, plan:{name, artifact, sha256, graph_id}, manifest_sha256, channels, admission_accepted, verdict, fit_warnings, applied, note}`（求解完成后才有；`verdict` 恒 `PREDICTED_ONLY`；`applied` 如实反映 apply 段——当前为 `(job.apply_state == "applied")`，此前恒 false）。顶层 `verdict`/`result` 为 `null` + `reasons` 说明"没有实测 PASS"。
- **apply（已接线，仍是用户显式两阶段操作）**：`POST /api/calibration/jobs/{id}/apply`（旧单发 `{}` 或 `stage:"prepare"` → `stage:"commit"`）对本 kind 生效，走的是**同一条**既有控制面 prepare -> commit（按 `host_link.target` 路由），**不另写一套 apply**。下发前先对账（顺序固定，任一步失败即 409 `E_SOLVE_PLAN_MISMATCH`，消息与 `details` 都带期望/实际 sha256 与字节数）：
  1. `solution/solution.json` 可读、schema=`khaen-calibration-solution/v1`、声明了 `plan.{sha256,bytes,graph_id}`（`details.step=solution`）；
  2. 工程根 `manifest.sha256` 可读、格式正确、含 `solution/solution.json` 与 `plan/plan.bin` 两行（`step=manifest`）；
  3. solution 字节的 sha256 == manifest 行 == job 报告记录（`step=manifest` / `solution_sha256`）；
  4. plan 字节的 sha256 与字节数 == solution 声明 == manifest 行 == job 报告记录（`step=plan_bytes` / `plan_sha256` / `manifest` / `job_record`）；
  5. plan 能解码为 khaen plan（无 FIR 的 ABI v3 或带 `post_fir` 的 ABI v4），解码出的 graph_id 与 solution/job 记录一致、采样率/块长/通道数与 solution 一致（`step=plan_decode` / `graph_id` / `plan_geometry`）。
  文件缺失/不可读仍是既有 409 `plan_unavailable`；对账失败时**一次都不发**控制面 `prepare`，失败码写进 job 的 `apply.error`（GET 详情见 `apply.error.code`）。commit 成功后 job `apply_state=applied`、`apply.applied_version/applied_at/plan_sha256` 回写（`apply.plan_sha256` 取工程方案身份），GET 详情 `applied:true`。**幂等**：同一 job 已有回执再 apply → 409 `apply_already_applied`（`details.receipt` 给既有回执），不会第二次下发 prepare/commit。`PREDICTED_ONLY` 不是 PASS，apply 成功也不代表实测通过；job 本身永不自动 apply。
- **取消/重启**：取消在 stage 边界生效（`solve_g` 是一次不可中断的离线数学通过，不出声、不碰设备）；daemon 重启时 pending 的求解 job 被 **abandon 成 failed** 并带真实原因（同一条请求重提即可，不自动 resume）。

### 7.4 第 4 步「对比」（`GET /api/calibration/compare`，只读加法端点）

四步页第 4 步要看的「测量 / 目标 / 求解预测」三条曲线此前没有后端来源（groups/target-curves 只给曲线，
solve job 只给摘要）。本端点是**只读视图**：不测量、不求解、不写盘、不碰设备，只把工程目录里
已经落盘的真实产物拼成同一 dB 基准下的三条曲线。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/api/calibration/compare` | `?project=<id>&group=<组 id>`（`project` 可选，缺省取 `KHAEN_CAL_MEASURE_PROJECT`，再缺省 `default`；`group` 必填） | 200 `{ok, schema:"khaen-calibration-compare/v1", project, group, layout, channels, available, summary:{measured, target, predicted}, curves:{measured, target, predicted}, reasons, reason_details, notes}` |

**三条曲线的来源（只读已有产物）**

- `measured`：`projects/<id>/analysis/report.json` 的每通道 IR 引用（`artifact` + `sha256`）→ 读
  `projects/<id>/analysis/ir/ch<N>.f32` 时按报告记录的 sha256 复核 → 复用**求解器同一条**口径
  （`solve_job::measured_curve`）得到**相对 1 kHz 的对数网格幅度**。逐通道：
  `{dac, point_count, freq_min_hz, freq_max_hz, sample_rate_hz, response_sha256, ir:{artifact,sha256,frames,sample_rate_hz}, points:[{hz,db}]}`；
  `point_count/freq_min_hz/freq_max_hz` 是跨通道聚合（最大点数 / 最小频率 / 最大频率）。
- 顶层 `summary`：三条曲线各自 `{channel_count, point_count, freq_min_hz, freq_max_hz}`（缺失项为 `null`），
  供前端先看点数与频率范围再决定画图；`curves` 里是同源明细（更完整的字段在那里）。
- `target`：`projects/<id>/targets/` 里该组**当前版本**（`superseded_by = null`，多条取 `created_at` 最新）
  的文件，点集**逐点原样**返回（不重采样、不裁剪、不归一化）：`{curve_id, sha256, points_sha256,
  created_at, updated_at, layout, group, name, note, interpolation, edge_policy, normalization,
  reference_gain_db, curtains, point_count, freq_min_hz, freq_max_hz, family, curve_source, points:[{hz,db}]}`。
- `predicted`：`projects/<id>/solution/solution.json` 里该组每通道的 PEQ `b`/`a` 系数，按
  `crates/calibration/src/plan_levels.rs` 文档的 biquad 稳态口径算级联幅度，再叠到 measured 上：
  **`predicted(f) = measured(f) + peq(f) − peq(1 kHz)`**（1 kHz 锚点与 measured/target 同源）。
  逐通道 `{dac, point_count, freq_min_hz, freq_max_hz, sample_rate_hz, peq_band_count, fit:{modal_residual_after_p,trim_db,headroom_db,headroom_pass}, points:[{hz,db}]}`，
  顶层另有 `source` / `basis` / `anchor_hz` / `solution:{path,sha256,plan_sha256,plan_graph_id,plan_sample_rate_hz,verdict}`。
  **predicted 是预测不是实测**：没有 remeasure、没有 holdout，`basis` 与 `notes` 都明说。

**null 语义 + 稳定原因码**（`reasons` 的键是缺失项、值是稳定码；`reason_details` 同键给人读细节）

| 键 | 稳定码 | 含义 |
|---|---|---|
| `project` | `project_missing` | 工程目录不存在（第 1 步测量还没跑过；工程目录由测量 job 创建）。**这是 200 的缺失态，不是 404** |
| `layout` | `layout_unavailable` | 当前布局不可派生（无 audio profile / 通道模型），组→通道未知 |
| `measured` | `measurement_missing` / `analysis_missing` / `analysis_unreadable` / `ir_missing` / `ir_untrustworthy` / `measured_unavailable` | 没有测量索引 / 有测量但没有分析 / 分析报告畸形 / IR 文件缺失 / IR 与报告 sha256 不符 / 算不出幅度曲线 |
| `target` | `target_missing` / `target_unreadable` | 该组没有当前版本曲线 / 有文件但内容与 id 不符 |
| `predicted` | `solution_missing` / `solution_unreadable` / `solution_group_missing` / `predicted_needs_measured` / `predicted_unavailable` | 没有 solution.json / 畸形或缺 `plan.sample_rate_hz` / solution 里没有该组通道 / 没有实测曲线可叠 / 预测点算不出来 |

- 缺失项一律 `null`（`curves.<项> = null`），**不补点、不插值、不拿默认曲线顶上**；`available` 只在三条
  曲线都存在时为 `true`。
- 布局不可派生时 `layout:null`、`channels:[]`，三条都给 `null` + `layout_unavailable`（不按 2.0 硬猜）。

**状态码**

| 情况 | HTTP / code | 说明 |
|---|---|---|
| 成功 | 200 | 三条齐全或部分缺失（缺失走 `available:false` + `reasons`，**不是** 404/409/500） |
| 未知 query 参数 / 缺 `group` / 空 `group` / 非法 `project` | 400 `invalid_request` | `details.field` 指向字段（全局 M1 错误体，见 §1） |
| 工程目录不存在 / 还没测过 | **200**（`reasons.project = project_missing`） | 先跑第 1 步测量；**不是 404**，理由见下一条 |
| 布局可派生但没有这个组 | 404 `E_COMPARE_GROUP_NOT_FOUND` | 请求写错（该组不在当前布局里），不是缺数据；`details.groups` 给当前可派生的组 |
| 目标曲线 / solution 文件损坏 | 200（`target_unreadable` / `solution_unreadable`） | 只读视图不修复、不 500；磁盘原文件不动 |

- **为什么「工程还没测过」是 200 而不是 404（2026-12-14）**：本端点的其它缺失态（没有测量、
  没有目标曲线、没有 solution、布局不可派生）都是 200 + `available:false` + 稳定原因码；「工程没测过」
  是同一类"数据还没有"。用 404 有两处代价：① 浏览器每次打开对比页都会记一条 404（前端只能把它当
  "请求失败"，任何"零 console error"的验收都会被误红）；② 404 与"端点不存在"无法区分，前端也拿不到
  `reasons`，只能原样贴 code/message。所以改成 200 + `reasons.project = project_missing` + 人读
  `reason_details`（写清"还没有测量结果，先做第 1 步测量"），三条曲线各自的原因码照旧给（**加法，不顶替**）。
  **真正的请求错误不变**：参数非法仍 400，组不在当前布局里仍 404。历史错误码
  `E_COMPARE_PROJECT_NOT_FOUND` 不再由本端点返回（只留给旧客户端/旧日志查阅，不要拿它判断工程是否存在）。

- 只读纪律：端点不写任何文件（集成测试断言调用前后工程目录逐字节不变），也不读设备状态。

### 7.5 分析报告的质量码与声压字段（`projects/<id>/analysis/report.json`）

第 1 步（measure-only）之后、求解之前，daemon 离线跑一次分析：产物是
`projects/<id>/analysis/report.json`（schema `khaen-calibration-analysis-report/v1`）与
`analysis/ir/ch<N>.f32`。本节只说明**质量门**口径（`verdict.pass` / `channels[].checks[]`），
**不是**"声学实测 PASS"——求解 job 的 `verdict` 恒 `PREDICTED_ONLY`。

**逐通道检查（5 项，全部通过该通道才 `pass:true`；任一不过 -> 通道 fail -> 工程 `verdict.pass:false`，fail-closed）**

| 检查名 | 判定（括号内为默认阈值） |
|---|---|
| `snr` | 宽带 SNR ≥ `min_snr_db`（**10 dB**） |
| `headroom` | 采集峰值 ≤ `peak_ceiling_dbfs - clip_headroom_db`（默认 ≤ -7 dBFS） |
| `direct_sound` | 直达声相对声明播放起点的偏移在允许窗内 |
| `coverage` | 有效 1/3 oct 覆盖频段满足该通道**自己的**扫频带要求：**全带宽**或**没有逐采集声明**-> `min_coverage_hz..max_coverage_hz`（**50..16000 Hz**，今天的口径不变）；**带限扫频** -> 按带相对判（见 §7.5.1） |
| `mic_headroom`（新增） | 峰值离**数字满量程**的余量 ≥ `min_mic_headroom_db`（**2 dB**，即峰值 ≤ -2 dBFS） |

**稳定码 `E_ANALYSIS_MIC_OVERLOAD`**：`mic_headroom` 不通过时的稳定码，判定为
`mic_headroom_db < min_mic_headroom_db`（`mic_headroom_db = 0 - capture.peak_dbfs`，所以
默认要求峰值 ≤ -2 dBFS）。它写在报告的 `channels[].checks[].code` 与
`verdict.failures[].code`（其余检查的 `code` 是 `null`，按名取即可）。**它是质量门失败，
不是分析失败**：分析照样成功、报告照样写，只是该通道与整个工程判不达标；求解 job 的
`quality_check` 因此以 `E_SOLVE_QUALITY` 失败（消息里带失败的检查名与数值）。

为什么必须加这个门（2026-12-14 真机依据，N150 + MOTU + UMIK-1 18 dB 增益版，驱动电平
-24 dBFS）：四步校准实测 `clipped_samples=0`（数字上离满量程还差得远，旧质量门直接放行），
但**低音炮峰值 -4.3 dBFS = 107.9 dB SPL**（RMS 90.5 dB SPL，麦克风只剩 4.3 dB 余量），
前置/环绕峰值 91–94 dB SPL（RMS 77–80）、顶置 98–101 dB SPL——绝对声压全部远超"居家
≤ 80 dB SPL"的目标。数字没削波 ≠ 没有过载：采集 WAV 就是麦克风的数字信号，所以既要报出声压，
也要在余量不足时拒收该采集（提示"降低驱动电平重测"）。

**三个新字段（`channels[]`，加法字段；既有字段不变）**

| 字段 | 含义 |
|---|---|
| `spl_peak_db` | 采集峰值声压（dB SPL）= `capture.peak_dbfs` + 112.2 + SensFactor(-0.011) |
| `spl_rms_db` | 采集**有声部分** RMS 声压（dB SPL）。口径 = `khaen_calibration::measure::spl_summary` 的 active RMS（只统计幅度 > 峰值 1% 的样本）；全段 RMS 会被前导静音拉低十几 dB，不代表实际声压，故不用 |
| `mic_headroom_db` | 峰值离数字满量程还剩多少 dB = `0 - capture.peak_dbfs`（负值只可能出现在本就被 `E_ANALYSIS_CLIP` 拒掉的硬削波采集上） |

- dBFS→dB SPL 的常数只有一份：`crates/calibration/src/measure.rs` 的
  `SPL_OFFSET_DB = 112.2` 与 `UMIK_SENS_FACTOR_DB = -0.011`（与
  `crates/sound-tool/src/cli.rs:1612` 同口径）；daemon 直接复用，不另抄一份。
- 阈值随报告原样落盘：`request.thresholds.min_mic_headroom_db`（缺省 2.0），与既有阈值走同一条序列化路径。
- **声压提示（只写 `notes`，不改变 verdict）**：任一通道 `spl_peak_db > 90.0` 时，`notes`
  多一条"峰值声压 {最大值} dB SPL 已超过 90 dB SPL 居家提示阈值（驱动 {level_dbfs} dBFS），
  建议降低驱动电平"。90 dB SPL 只是"已经明显偏响"的提示线，用户要求的实际目标是
  ≤ 80 dB SPL，所以不要因为 `verdict.pass:true` 就认为声压达标。

### 7.5.1 逐采集生效声明与覆盖率口径

2026-12-14 N150 + MOTU + UMIK-1 真机实测：同一条 -24 dBFS 扫频下各声道链路增益差约 **13 dB**
（前置峰值 93 dB SPL、顶置 98–101、低音炮 107.9），低音炮还必须**带限**扫频（全带宽扫过去几乎
全静音、只剩一个瞬态，分析报 `E_ANALYSIS_ONSET`）。所以"整个工程一个项目级 stimulus"不成立：
同一工程里不同电平/不同频段测出来的通道必须能一起分析。测量 job 把**每个 capture
自己的**声明写进 `measurement/measurement.json`（见 §7.2.1），分析逐通道使用它。

**逐通道优先级（逐字段独立回落，全部写进报告，不静默）**

1. `captures[].level_dbfs` / `captures[].sweep`（该通道自己的声明）；
2. 请求里的 `stimulus`（`POST /api/calibration/jobs` 的 `inputs.stimulus`）；
3. 分析缺省 `StimulusSpec::default()`（48 kHz / 20 Hz–20 kHz / 5 s / -30 dBFS / pre 1.5 s / 尾部 0.3 s）。

`pre_seconds` 用的是测量时记下的**生效值（已含设备 settle）**，分析侧不再加 settle。
覆盖读方接口（`analysis/report.json` 的加法字段，既有字段不变）：

| 字段 | 含义 |
|---|---|
| `channels[].stimulus` | 该通道**生效**的完整声明（11 个字段，与 `request.stimulus` 同形） |
| `channels[].stimulus_source.capture_declared` | 该通道在测量索引里有没有逐采集声明 |
| `channels[].stimulus_source.fields.<字段>` | 逐字段来源：`capture` / `request` / `default`（11 个字段全给） |
| `channels[].stimulus_source.coverage_rule` | `full-band` / `band-limited`（见下） |
| `channels[].stimulus_source.coverage_requirement` | 覆盖率要求的人读文案（含"要求来自哪条声明"） |
| `channels[].stimulus_source.notes` | 该通道的回落说明（哪几个字段来自请求/缺省、pre 为什么不用再加 settle） |


全局 `notes` 也会写：哪几条通道没有逐采集声明（回落）、哪几条通道的 `pre_seconds` 来自逐采集声明
（已含 settle）、哪几条通道走带限相对口径。`sample_rate_hz` 记为 `capture`——它是采集自己的事实
（索引里记录的就是 WAV 头采样率，分析从不重采样；与请求不一致直接 `E_ANALYSIS_RATE_MISMATCH`）。

**覆盖率判定（`coverage` 检查）**

- **全带宽 / 没有逐采集声明**：口径**不变**——`valid_low_hz <= 50` 且 `valid_high_hz >= 16000`
  （阈值 `min_coverage_hz`/`max_coverage_hz`，随报告落盘）。既有测试与真机记录都依赖它。
  声明了但声明起点 <= 20 Hz 且终点 >= 20000 Hz 的通道也走这条（"全带宽"就是今天那件事）。
- **带限扫频**（逐采集声明了自己的频带且不是全带宽）：按带相对判——
  `valid_low_hz <= start_hz * 1.1` 且 `valid_high_hz >= end_hz * 0.9`，频带先夹到 **[20, 20000] Hz**。
  下界要求再抬到 **25 Hz**（1/3 oct 网格最低带）：20 Hz 起点的低音炮扫频不可能在 25 Hz 以下有
  可判定的带，不加这个下限的话**正是要它过的那条真实用例永远过不了**。
- 检查的 `detail` 逐字写清要求来自哪条声明（例如
  `captures[channel=3].sweep 20.0..200.0 Hz ... valid_low_hz <= 25.0 Hz ... valid_high_hz >= 180.0 Hz`）。

**声压/麦克风余量不变**：`spl_peak_db`/`spl_rms_db`/`mic_headroom_db` 与 `mic_headroom` 门
继续按**实际采集**算，绝不用声明电平去推（声明电平只影响参考扫频的幅度，IR 峰值归一化后
被约掉，不参与过载判定）。

### 7.6 第 4 步 apply 的**合并**路径（`POST /api/model/calibration`，2026-12-14）

#### 为什么需要它（真机实测缺口）

四步链的第 3 步（求解）除了 `projects/<id>/solution/solution.json` 之外，还会写一份
`projects/<id>/plan/plan.bin`：它由 `khaen_calibration::plan_compile::compile_peq_design` 生成，
content / crossover / matrix / protection / routing **全部 identity**，只把 PEQ 加在测量过的通道上
（"纯 PEQ 夹具"）。而设备上正在跑的方案是**从 model.json 编译出来的**（`startup_apply` +
`model::compile`），里面有真正的路由与低音管理。

2026-12-14 真机 `GET /api/status` 的 `readback.content.folds` 实测（8 lane，dst7 = 低音炮）：

| src | dst | gain | 含义 |
|---|---|---|---|
| 0 | 0 | 1.0 | 前置左直达 |
| 0 | 7 | 0.5012 | 前置左低频按 -6 dB 折进炮 |
| 3 | 0 | 1.0 | LFE 进前置左 |
| 3 | 7 | 1.0 | LFE 进炮 |

所以 raw apply（`POST /api/calibration/jobs/{id}/apply`，把 `plan.bin` 推给引擎）会**用 identity
路由覆盖设计路由**：低音炮不再收到前置低频、各通道变全频直通（小喇叭还有安全风险）。这就是当天
真机 apply 之后只能立刻 rollback 的原因。

#### 两条路径的区别（默认行为不变）

| | raw apply | merged apply（本节） |
|---|---|---|
| 端点 | `POST /api/calibration/jobs/{id}/apply`（**不变**） | `POST /api/model/calibration`（新增） |
| 下发的东西 | 工程里的 `plan/plan.bin` 原样 | **从 model 重新编译**的方案 |
| 路由/分频/低音管理 | 被 plan 的 identity 段**覆盖** | **保留**（model 自己的 cells / design / bass） |
| 模态 EQ | plan 的 protection PEQ（只有校准段） | 合并进 model 每 lane PEQ（在既有 IIR 分频段之后） |
| model.json | 不动 | **写**（version +1，与 /api/routing 等写路径同一套事务） |
| 产物落盘 | 不落校准产物 | 落 `<state_dir>/calibration/apply-plan.json`（重启后 `startup_apply` 会再合并一次） |

#### 请求（二选一）

1. **body 直接是校准产物**（`khaen-delay-proposal/v1`，见 §7.6.3 的逐字字段）：算法侧的
   `CalibrationApplyPlan` 产物，或本 daemon 上一次生成的那一份。
2. `{"job":"job-00xx"}`（推荐）：daemon 从该求解 job 的工程目录读 `solution/solution.json`，
   **按当前 model 现算指纹**生成产物再合并。只在 body 恰有一个 `job` 字段时按这个形状解析（其它字段 400）。

判据（全部在**写之前**核对，任一不符都不写）：

- `solution.json` / 产物的 `sample_rate` 必须等于运行期采样率（不同采样率的 biquad 系数等于给错滤波器）；
- 产物 `config_fingerprint` 必须命中**当前 model** 的候选指纹
  （`channel 名 + 分频 + 极性 + 已连接路由格子` 的 FNV-1a 摘要；四个候选口径见 §7.6.3）；
- `modal_eq.channels[].index`（DAC 序号）必须落在当前 lane 数内；
- 从 `solution.json` 转换时：schema / `channels[].dac`（唯一、非负、不越界）/ `peq.bands` /
  系数（有限、`freq_hz>0`、`q>0`、`a0=1`）/ 至少一条 band，全部 fail-closed。

#### 响应（200）

```json
{
  "ok": true,
  "mode": "merged",
  "graph_id": "<按 model 编译出来的那份方案的 graph_id（64 位十六进制）>",
  "model_written": true,
  "applied": {
    "version": 4,
    "config_version": 4,
    "dac_channels": 8,
    "apply_at": 11,
    "latency": { "...": "与写路径同一份派生对象" },
    "calibration": { "used": true, "session_id": "...", "config_fingerprint": "...", "modal_bands": 3,
                     "lanes": [{"index": 0, "channel": "motu:0", "bands": 2}], "artifact_install": {"sha256": "...", "persisted": true} },
    "modal_eq": { "used": true, "bands": 3, "lanes": [0, 7] },
    "artifact": { "session_id": "...", "sample_rate": 48000, "config_fingerprint": "fnv1a64:...",
                  "solution_sha256": "...", "bands": 3, "lanes": [0, 7],
                  "channels_without_bands": [3], "artifact_sha256": "...", "preview": {"used": true} }
  },
  "model_before": { "version": 3, "cells": 4, "connected_cells": 4 },
  "model_routing": { "cells": 4, "connected_cells": 4, "folds_expected": 4, "note": "..." },
  "source": { "kind": "solve_job", "job_id": "job-0007", "project": "default", "solution_sha256": "...",
              "runtime_source": "rt-host-channels-status", "runtime_sample_rate": 48000, "runtime_lanes": 8 }
}
```

`applied.artifact` 只在 `{"job":...}` 入口出现（产物是 daemon 生成的）；直接送产物时为 `null`。
`model_routing.folds_expected` = `model.cells` 里 `connected` 的条数（编译规则：每条已连接 cell 一条 fold），
用它和 `/api/status.readback.content.folds.len()` 对账即可。

#### 稳定错误码（M1 错误体，见 §1）

| 状态 | code | 场景 |
|---|---|---|
| 400 | `bad_request` | body 不是 JSON 对象 / 既无 `schema` 也无 `job` / job 形状多出未知字段 / `job` 不是字符串 |
| 400 | `invalid_calibration` | 产物 JSON 解析或字段校验失败（`details.kind`/`details.message` 给解析器的具体原因，如未归一化的 a0） |
| 409 | `calibration_fingerprint_mismatch` | 产物指纹与当前 model 的四个候选指纹都不符（配置改过了 / 产物来自别的机器）：**不写** |
| 409 | `calibration_sample_rate_mismatch` | 产物/求解声明的采样率与运行期不符，或运行期采样率未知：**不写** |
| 409 | `calibration_dac_out_of_range` | 产物引用的 DAC 序号超出当前 lane 数：**不写** |
| 409 | `calibration_solution_missing` | job 记着工程，但 `projects/<id>/solution/solution.json` 读不到：**不写** |
| 409 | `calibration_job_not_solve` | 该 job 不是 `calibration_solve`（没有 `solution.json`），或 job 索引里没有 solve 摘要 |
| 409 | `job_not_succeeded` | job 还没成功 |
| 409 | `calibration_artifact_not_mergeable` | 产物通过解析但编译判据判定"不会合并"（防御性，正常不可达） |
| 409 | `calibration_merge_mismatch` | 预检说会合并、apply 回执说没合并（毫秒级并发窗口里 model 被改了）：`details` 带 `model_written:true`、`graph_id`、完整回执；用同一 job 重试即可（届时按新 model 重算指纹） |
| 404 | `job_not_found` | job 不存在 |
| 413 | `invalid_calibration` | body 超过 4 MiB + 64 KiB |
| 422 | `calibration_solution_*` / `invalid_calibration` | 求解结果内容不合法（下面是 `calibration_solve` 转换的细分码，全部 422） |
| 422 | `calibration_solution_unreadable` / `_schema` / `_channels` / `_dac` / `_dac_out_of_range` / `_peq` / `_band` / `_sample_rate` / `_empty` | 分别是：读不出/坏 JSON；schema 不是 `khaen-calibration-solution/v1`；缺 `channels`；`dac` 缺失/非法/重复；`dac` 越界；缺 `peq`/[`peq.bands`]；band 系数非法；没声明 `plan.sample_rate_hz`；一条 band 都没有 |
| 503 | `device_offline` | 拿不到运行期格式（rt-host 控制通道不可用）：与写路径同一份判据 |

#### 7.6.1 怎么验证"路由没被覆盖、PEQ 段数增加了"（可断言字段）

合并 apply 成功后（同一台机器上 `KHAEN_RT_TARGET=rt-host`）：

1. `GET /api/status` → `readback.content.folds`：**仍然是 model 的接线**，逐条 `{src,dst,gain}`
   与 apply 之前一致（本例 4 条，含 `{src:0,dst:7,gain:0.5012}`）。raw apply 之后这里会变成 identity
   （通常只有 `{src:i,dst:i,gain:1.0}`）。
2. 同响应 `readback.protection.entries[]` → 每 lane 的 `peq_bands`（段数）：合并的 lane 段数**增加**
   （本例 lane 0：IIR LR4 高通的 2 段 + 校准 2 段 = 4；lane 7：1 + 1 = 2），其它 lane 不变。
3. 同响应 `readback.crossover.filters[]`：分频滤波器**没变**（`kind`/`taps`/`biquads`/`invert` 与 apply 前一致）；
   `readback.routing.routes[]`（lane→DAC）与 `readback.matrix` 同样不变。
4. 旁证：`GET /api/channels` 的 `calibration` 块（`used`/`session_id`/`config_fingerprint`/`modal_bands`/`lanes`/`reason`）
   与本次回执一致；`readback.available` 为 false 时（进程内目标 / 老 rt-host）读不到回读，只能靠第 4 条旁证。

daemon 单元测试 `crates/daemon/src/calibration/model_artifact.rs` 的
`merged_apply_keeps_the_model_routing_folds_instead_of_identity` 就是 1–3 的本地等价断言：
apply 前后各编译一次 model，比较 `plan.content.folds`（逐条相等、非 identity）与
`plan.protection.entries[].peq.len()`（合并 lane 增加、其它 lane 不变）。

#### 7.6.2 重启之后

产物落在 `<state_dir>/calibration/apply-plan.json`（与 raw 路径无关的独立文件，原子安装：
编译/下发成功后才 rename）。daemon 重启的 `startup_apply` 读 model.json 编译时会**再把它合并进去**，
所以重启不会丢模态 EQ、也不会改变路由。

想撤销合并：对 `{"job":...}` 合并调用 legacy `POST /api/calibration/jobs/{id}/rollback {}`。
合并成功前 daemon 把旧 `model.json`、旧 `calibration/apply-plan.json`（或“当时不存在”的标记）与旧控制面
`actual_version` 保存在 `<state_dir>/calibration/merged-rollback/<job_id>/`；回滚时先把控制面切回旧版本，
再恢复旧模型/产物的原始字节，成功后删掉快照，响应形状与 raw rollback 相同（`rolled_back:true`，
`restored_version` 是控制面旧版本，`job` 为 `rolled_back`）。job 的 `apply_state` 仍是 `not_applied`，
所以 raw 排障入口依旧可用；一旦 raw apply 成功，或当前 `model.json` 的版本/落盘字节已不等于那次合并的结果
（版本号不涨的 AES67 内容对齐、mute 等写入也会用合并后的 sha256 识别），旧快照不再可用
（返回 409 `rollback_unavailable`，绝不覆盖之后改过的模型）。

并发：合并 apply/回滚、直接写 model 的 HTTP 入口（通道属性 / 路由 / 预设 / 低音）与
`PUT /api/aes67/input` 保存后的内容通道对齐共用同一把流程锁；合并的“读旧快照→合并→落盘”不会与这些写入
互相覆盖（用 FakeTransport commit 闸门做确定性并发测试）。

两阶段回滚：`POST .../rollback {"stage":"prepare"}` 对 merged apply 返回 `stage:"prepare"`、`target_version`（旧控制面版本）、`merged_rollback:true` 与 `engine_token`；prepare 只签发控制面草稿，**不改 model/产物/job**。随后 `{"stage":"commit","engine_token":"..."}` 在提交引擎前恢复快照中的旧 model/产物，成功后与 legacy 一样回到 `rolled_back` 并删快照；commit 时若快照已失效/缺失，返回 409 `rollback_unavailable` 并 abort 已取走的草稿 token，不覆盖当前状态。
直接 POST artifact body（不带 `job`）的合并没有 job 回执，也没有快照，仍可用重新合并或删产物后重启来撤销。

#### 7.6.3 产物逐字字段（算法侧产出方必须照这个形状）

```json
{
  "schema": "khaen-delay-proposal/v1",
  "session_id": "cal-default-1797219609707",
  "sample_rate": 48000,
  "config_fingerprint": "fnv1a64:eec9990d74700dc7",
  "delay": { "reference_channel": "", "channels": [] },
  "modal_eq": {
    "include": true,
    "channels": [
      { "channel": "FRONT-L", "index": 0,
        "bands": [ { "type": "peaking", "freq_hz": 63.0, "q": 8.0, "gain_db": -4.5,
                     "b": [0.5, -0.5, 0.25], "a": [1.0, -0.5, 0.25] } ] }
    ]
  },
  "excluded": [],
  "notes": ["..."],
  "diagnostics": null
}
```

- `modal_eq.channels[].index` 是**唯一 join key**（DAC 序号）；`channel` 只作人读（designer 名）。
- `b`/`a` 必须是**已归一化**（`a[0] = 1`）的 RBJ biquad 系数；`type`/`freq_hz`/`q`/`gain_db` 只作追溯
  （daemon 与 plan 编译只用 `b`/`a`，**不重算系数**）。
- 本 daemon 生成的产物里 `delay.channels` 恒为空：这条路径**绝不**改 `model.hot.delay_ms`
  （延迟由 model/其它校准产物管理）。
- 指纹口径：四类候选（`daemon-id`/`role-name` × `user-polarity`/`effective-polarity`，见
  `crates/daemon/src/model/calibration.rs` 的 `live_config_fingerprints`）；本 daemon 生成时用主口径
  `daemon-id + effective-polarity`。配置一变四个候选一起变，所以"指纹不符"这条判据不会被削弱。

**加法字段：`fir_lanes`（可选，每 lane 混合相位 FIR → ABI v4 `post_fir`）**

```json
"fir_lanes": {
  "schema": "khaen-fir-lanes/v1",
  "latency_samples": 480,
  "entries": [
    { "lane": 0, "phase_family": 0, "coeffs": [0.0, "…"], "coeff_sha256": "<hex>" }
  ]
}
```

- `entries` 必须覆盖 `0..lanes-1` 每条 lane 恰好一次；`lanes = entries.len()` 必须等于运行期 DAC/lane 数
  （真实 22-lane 基线：CH0–CH5 → lane 0–5、CH7(sub) → lane 7，其余 lane 用 δ@D 占位；见
  `HANDOFF/20261216-khaen-t403b-device-plan/REPORT.md`）。
- 每条 `coeffs` 为 1..=4096 个有限 f32（JSON 数字按 f32 量化）；`phase_family` ∈ 0..=3；每 lane 冲激峰位必须
  ≥ `latency_samples`（声明对齐延迟 D；否则 422）。`coeff_sha256` 可选；若给出必须等于系数按 ABI 顺序编码为
  little-endian f32 字节的 SHA-256（`fir_coeffs_sha256`），不符即拒绝。
- 无该字段的旧产物行为不变（仍按 ABI v3 编译，字节/graph_id 不变）。有该字段且当前配置指纹/采样率/lane 数匹配时，
  合并 apply 编译出 ABI v4 方案；指纹/采样率不符时关闭 FIR（不静默套旧系数），仍产出 v3。
- 解析/形状/峰位/校验失败：apply 返回 422 `invalid_calibration`，什么都不写。旧 rt-host 在 prepare 前被 daemon 的
  409 `plan_abi_unsupported` 拒绝（`status.plan_abi_max < 4` 或缺失；见 CONTRACTS B.1），不产生草稿、当前方案不变。
- `fir_lanes` 随 `calibration/apply-plan.json` 一起落盘；`startup_apply`/`apply_model` 从同一份产物再读取并合并；
  `GET /api/routing` 的 `latency.parts.post_fir_samples` 也取这份已安装 FIR，延迟口径为 `max(声明 D, 各 lane 峰)`。

## 8. 系统
| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/system/password` | `{current, new}` | `{ok}` |
| POST | `/api/system/restart` | `{confirm}`（或 `{target:"rt-host"}`） | 已实现：`KHAEN_ALLOW_RESTART=1` 时经 systemctl 重启 rt-host 并返回回执；未启用返回 403 `restart_disabled`；daemon 自重启 501 `unsupported`；非法 target 501。**UI 必须如实显示 403/501 原因，不得假装已重启** |
| POST | `/api/system/engine` | `{action:"start"\|"stop"}` | 已实现：启停引擎 `khaen-rt-host`（它独占 ALSA 声卡，停引擎=释放声卡）。`KHAEN_ALLOW_ENGINE_CONTROL=1` 时经 systemctl 执行并返回回执；未启用返回 403 `unsupported` + reason；systemctl 失败返回 503 + reason；非法 action 400。门禁值先由 `GET /api/system/info` 的 `engine:{allowed,reason,source}` 给出（同一份判定，见 §3），UI 据此在点击前禁用按钮并展示原因。**启动引擎不等于可以出声**（出声仍受操作窗口约束）；UI 必须如实显示 403/503 原因，不得假装已切换 |

## 9. UI 行为约定（前端必须遵守）
1. 每个页面先 `GET /api/meta`（或缓存的 capability）决定展示哪些入口；`not_wired` 的能力显示原因，不渲染可点击的假操作。
2. 写操作一律两阶段：先 prepare（拿到 changed/diff 再让用户确认），再 commit；abort 必须可达。
3. 提交成功以服务端回执为准（graph_id/version/generation/applied_block），不本地伪造；失败展示稳定错误码 + message + rolled_back 等 details。
4. 所有轮询页面（status/motu/channels/jobs）在 401 时跳登录；503/501 显示"未接入/不可用"而不是错误弹窗轰炸。
5. i18n：所有面向用户文案走 zh-CN/en-US 两个 key，同步更新 `i18n:check`。
6. 错误解析：同时兼容 M1 `{error:{code,message,details}}` 与转发 `{ok:false,error:"<code>",message}`；401 统一跳登录；501/503 显示“未实现/未接入 + reason”，不弹重复错误。
7. 当前值不可读时（volume 逐 lane 增益、layout 内容、mode 当前值；routing 用 `/api/channels.mapping` 且需标注来源/降级）：显示“当前值不可读（无数据源）”，不得用默认值/上次值冒充，除非 UI 明示“本地草稿”。
8. 每个新页面/交互必须有对应 mock 契约测试覆盖 prepare/commit/abort/401/503/失败回执；测试断言 path/method/body 与本节及对应章节一致。

## 10. 变更流程
- lead 维护本文件；backend/frontend 子任务发现缺失端点或字段，先在任务中记录“合同缺口”，lead 裁决后更新本文件，再到代码落地。
- 合同测试要求：后端 `crates/daemon/tests/` 断言各端点 shape/错误码；前端 `webui/tests/` 断言所调用的 path/method/body 与本文件一致；两边都跑 fmt/clippy/test。

## 11. 裁决记录（2026-11-26，v1.1–v1.2）
- **A 错误体**：保持 M1 `{error:{code,message,details}}` 为 daemon 规范；host_link 转发错误体照旧；新增端点沿用 M1；不做全站 breaking 改造。
- **B 状态拼写**：canonical=`cancelled`（双 l）。
- **C job 创建**：kind=`single_point_offline`，inputs 为 plan_sha/baseline_upload_id/applied_upload_id/centers_hz/tolerance_db/min_bands；`repeats/drive_level_dbfs/holdout_points` 对离线 job 无意义，不进请求。
- **D plan/history**：保留 `current/entries`，【加法】`ok:true` + `versions` 别名。
- **E 过期项**：mute 字段=`mute`；diagnostics=附件下载；restart 已实现（见 §8）；history 形状按实际。
- **F prepare**：`plan_sha256` 必填（不做缺省自动计算）。
- **G2 surface prepare**：`changed/diff/current/target` 可选，缺省 UI 如实显示“服务端未上报”。
- **G3 当前值**：暂不新增 GET /api/surface 读接口；除 routing 可用 `/api/channels.mapping`（标注来源/降级）外，其余显示“当前值不可读”。**例外（v1.2 加法）**：音频模式当前值现可从 `GET /api/status.mode` 读到（来源=rt-host 控制 status 顶层 mode，仅 socket；file/process/不可用时 null+reason）；UI 有真值显示真值，null 时如实显示“不可读+原因”。可读 surface 状态其余项仍为后续独立任务。
- **G5**：以本文件 §7 的“实际形状 + 加法目标”为准（前端先适配实际形状）。
- **G6**：routing 当前值来源与降级口径见 §5 末条与 §9.7。
- **H2（v1.2，认证 §2 形状，2026-11-27 实测）**：以上表 §2 实际形状为准——`/api/auth/status` 是 `{configured,authenticated}`（无 ok/initialized）、setup 201、login/session/password 的 token 响应是 `{csrf, expires_in}`、session 是 `{authenticated,csrf,expires_at}`、logout 200 `{ok:true}`。前端（webui/src/api/auth.ts）已按此实现；本次由**真 daemon 本地冒烟**核实（见 HANDOFF/20261126-khaen-engineering-integration/evidence/local-daemon-smoke.json）。
- **H3（v1.2 补充，2026-11-27 真 daemon 实测）**：校准 §7 离线 job 全链路核实（profile→plan→plan 上传→WAV 上传→建 job→succeeded→5 artifacts 下载→两阶段 apply prepare→commit 生效）；两阶段 apply 实际回执形状见 §7 表，plan 必须作为 calibration upload 上传（plan_sha=upload_id）；`/api/audio-profile/plan` 生成的 22ch 方案在当前 2ch 引擎下 inspect.compile 如实报 `content channel mismatch`（不假成功）。证据：HANDOFF/20261126-khaen-engineering-integration/evidence/daemon-calibration-e2e.json。不升 api_version。
- **H（v1.2，校准 §7 字段）**：以**后端实际形状**为准修正 §7——job 对象 canonical=`id`/`status`（backend tests 已锁定，不改后端加别名）；创建响应=`{ok, job_id, state, location}`、cancel=`{ok, job_id, status, state}`（status/state 同源别名）；job 详情顶层 result/artifacts/error；uploads 返回 `{upload_id,sha256,bytes,created}`（无 schema）；wizard/apply 返回 apply 回执（无 location）。前端解析保持宽容（job_id|id、state|status）但契约测试断言实际 canonical 形状；本修正不改任何实际行为，不升 api_version。

## 12. 音频通道 profile（输入/输出映射与布局）——v1.2 新增
状态（v1.2，2026-11-27）：**daemon 后端已实现并有测试锁定**（`crates/daemon/src/audio_profile/`、`speaker_test.rs`）——GET `/api/audio-profile` 200（默认 2.0 布局 + `schema`/`validation`）；PUT 两阶段 prepare→commit/abort（一次性 token，120 s TTL）；POST `/api/audio-profile/plan` 生成按当前 `inputs.channels`（1–256）与 `device.channels`（1–22）的 ABI v3 方案（滤波器来源 identity，inspect 的 compile 结果如实返回，不假成功）；`GET /api/device/inputs` 永远 200，`available:false` + 真实 reason（ALSA 只暴露设备级 capture PCM，不暴露逐通道 analog/optical 角色，因此不编通道表），同时用加法字段 `alsa_capture` 返回真实枚举到的 ALSA capture 设备（Linux；非 Linux 为 null）。`POST /api/speaker-test` 由 `KHAEN_SPEAKER_TEST` 控制：off → 503 `not_wired`+reason、窗口外 → 403 `sound_window_closed`、正常时转发 rt-host `test_tone`（默认 -30 dBFS、500..=10000 ms、必须 `audible`+`confirm`）；`POST /api/speaker-test/stop` 不按开关/窗口拦截，但 process 目标如实 503。新增端点一律 M1 错误体、成功带 `ok:true`。

### 12.1 数据模型（`khaen-audio-profile/v1`，保存在 daemon 状态目录）
```json
{
  "schema": "khaen-audio-profile/v1",
  "device": { "channels": 22 },
  "outputs": [
    { "dac": 0, "enabled": true,  "role": "L", "gain_db": 0.0, "custom_label": null },
    { "dac": 1, "enabled": true,  "role": "R", "gain_db": 0.0, "custom_label": null },
    { "dac": 2, "enabled": false, "role": "None" }
  ],
  "inputs": {
    "channels": 2,
    "sources": [
      { "kind": "aes67",  "enabled": true,  "gain_db": 0.0,
        "channels": [{"channel":0,"role":"L"},{"channel":1,"role":"R"}],
        "preset": "stereo" },
      { "kind": "device", "enabled": true,  "gain_db": 0.0,
        "channels": [{"channel":0,"role":"L"},{"channel":1,"role":"R"}] }
    ]
  },
  "downmix": {
    "center": { "mode": "auto", "gain_db": -3.0 },
    "lfe":    { "mode": "auto", "gain_db": -3.0, "include_heights": false }
  },
  "fanout": { "mode": "unity" }
}
```
- 角色 canonical（19 个）：`L,R,C,Lw,Rw,Ls,Rs,Lb,Rb,LFE,Sub,Tfl,Tfr,Tml,Tmr,Trl,Trr,Custom,None`；地面最多 9、天空最多 6（9.1.6 上限）；**同角色可重复任意多只**；显示名走 i18n（`speakerRole.*`），代码只用 canonical。
- `device.channels` 可选 1–22，缺省 22（MOTU 默认）；不是固定值。`outputs` 行数 = `device.channels`（缺省 22 行），`enabled=false` 时 role 必须为 `None`；结构性错误只有：启用但角色 None、dac 越界、全部禁用、Custom 无 custom_label。重复角色、缺少角色都**不是错误**（缺少只给 informational warning）。**注意**：plan ABI v3 本身支持输入/输出宽度解耦（`content.in_channels` 与 `routing.dac_channels` 是两个字段）；daemon profile 也把输入宽度独立成 `inputs.channels`（1..=256，缺省 = `device.channels` 以兼容旧 profile），plan 生成用 `content.in_channels = inputs.channels`、`routing.dac_channels = device.channels`。因此 2 输入 / 22 输出方案可直接由 profile 生成；rt-host 侧仍需 `KHAEN_INPUT_CHANNELS=2 KHAEN_OUTPUT_CHANNELS=22`（或 SDP）与之一致。
- `inputs.sources`：`aes67`（RTP 流，当前 2ch）与 `device`（声卡采集通道，**模拟输入和光口都算声卡输入**，按设备实际采集通道列出）。每通道一个角色标签；**两个源可同时启用、各自设成相同的声道布局**，进引擎后按角色**自动求和混音**（每源可选 `gain_db`，默认 0）。AES67 通道顺序在 daemon 侧按预设顺序（5.1/7.1 = L,R,C,LFE,Ls,Rs[,Lb,Rb]；天空前→中→后：Tfl,Tfr,Tml,Tmr,Trl,Trr）；daemon **没有 SDP 解析器**，SDP 的 `channel-order=SMPTE2110.(...)` 由 rt-host 收流侧消费，因此 profile capability 的 `channel_order` 如实给 null、`channel_order_source` 给 `none` + reason，不把 SDP 内容伪造成 daemon 已解析。
- `downmix` / `fanout` / `preset` 均可选；缺省值见 §12.6，全部可配置（UI 给选项，默认值如下）。

### 12.2 端点
| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/api/audio-profile` | — | `{ok, schema, profile, validation:{ok, errors[], warnings[]}, capability:{aes67:{channels, map, channel_order?, channel_order_source:"sdp"|"manual"|"none"}, device_inputs:{available, optical_mode:"spdif"|"adat"|null, sample_rate, channels:[{index, label?}], reason?}}, plan:{lanes, enabled_outputs, dac_channels, graph_id?}, revision, saved, reasons}`；read-only 永远 200，不可用字段 null + reasons |
| PUT | `/api/audio-profile` | `{stage:"prepare", profile}` → `{ok, stage:"prepare", profile, validation, diff:{outputs_changed, inputs_changed, downmix_changed, fanout_changed}, token, expires_in_s}`（不碰引擎）；`{stage:"commit", token}` → `{ok, applied:true, saved:true, profile, revision, model_sync:{synced, model_written, roles_written, changed_dacs[], cleared_dacs[], uncovered_dacs[], created_skeleton, reason?}}`；`{stage:"abort", token}` → `{ok, aborted:true}` |
| POST | `/api/audio-profile/plan` | `{}` | `{ok, plan_path, sha256, lane_count, inspect, folds_preview:[{source, channel, role, lane}], downmix_applied:[{kind:"center"|"lfe", gain_db, lanes:[...]}]}`；之后走现有 `/api/prepare` + `/api/commit`（不自动提交） |
| GET | `/api/device/inputs` | — | `{ok, available, optical_mode, sample_rate, channels:[{index,label?,kind:"analog"|"optical"}], source:"motu-alsa", alsa_capture:[{name,description,card,device,channels_min,channels_max,rate_min,rate_max,open_error}], reason?}`（模拟 + 光口全部算声卡输入通道）；**`alsa_capture` 为【加法】字段**：真实枚举到的 ALSA capture PCM（设备名/通道数范围/打开错误），Linux 上由 alsa crate 只读探测，非 Linux 为 `null`；ALSA 不暴露逐通道 analog/optical 角色，所以 `channels` 在拿到设备级元数据源前保持 `null` + reason，不编数值 |
| GET | `/api/channels` | — | 加法字段 `speaker_roles:[{dac, role, enabled}]`、`input_roles:[{source, channel, role}]` |
| GET | `/api/device/outputs` | — | `{ok, alsa_playback:[{name,description,card,device,channels_min,channels_max,rate_min,rate_max,open_error}]\|null, reason}`；真实 ALSA playback 设备能力，Linux 由 alsa crate 只读探测；非 Linux/不可用为 null + reason；不表示当前 rt-host 正在使用哪张卡 |
| POST | `/api/speaker-test` | `{dac:0..21（协议上限 MAX_OUTPUT_CHANNELS-1；实际设备更窄时 rt-host 按 format.channels 拒绝）, ms:500..10000, kind:"noise"|"sine", db?:number, freq_hz?:number, audible:true, confirm:true}` | `{ok, dac, ms, kind, freq_hz, level_db, total_blocks, remaining_ms}`（rt-host 实际回执，透传）；默认 db=-30，范围 -60..-12 |
| POST | `/api/speaker-test/stop` | `{}` | `{ok, stopped:boolean}`（幂等）；无测试音时另带 `reason`，有测试音时另带 `was_active` |
| GET | `/api/status` | — | 加法字段 `speaker_test:{active, dac, remaining_ms, kind}` |

- 错误语义：`bad_request` 400（结构错误/参数越界/未带 `audible`+`confirm`）、`busy` 409（校准或热重配中）、`sound_window_closed` 403（配置了 `KHAEN_SOUND_WINDOW` 且在窗口外）、`not_wired` 503（后端/rt-host 未接线）。

- **profile ↔ 通道模型的单一真相**：`stage:"commit"` 不再只写 `audio-profile.json`——它**先把 profile 的角色写进 `model.json`，再落 profile**；profile 写失败会把 model 回滚到操作前，回滚也失败时用 `details.stage:"rollback"` + `model_rolled_back:false` 明说「model 持新角色、profile 是旧内容」。因此 `startup_apply` 下次启动按最后一次 commit 的角色下发，不会出现「保存成功但重启后布局退回」。
- 失败回执 `details` 新增：`stage(model|validation|profile|rollback)`、`step(model_read|model_write|model_roles|profile_write|model_rollback)`、`model_written`、`profile_saved`、`model_rolled_back`、`model_code`、`model_sync`。
- `reasons.profile_model_drift` 语义收窄为**兜底告警**：正常流程后应为空；判据不再比较设备通道数（模型宽度跟随运行期设备，profile 宽度是方案声明）。
- 反方向：`PUT /api/channels/{id}` 改角色成功后会**写回已存 profile**（只改 `outputs[].role/enabled/custom_label`，不动输入角色/下混/fan-out/方案宽度），回执给 `profile_sync`；写回失败**不回滚**已下发的模型（回滚只会造新分叉），靠 `profile_sync.state:"failed"` + 下次 GET 的 drift 告警暴露。

### 12.3 方案生成语义（profile → plan）
1. 启用输出按 canonical 角色顺序排序为 lane 0..N-1（同角色内按 DAC 升序）；`content.in_channels=inputs.channels`、`out_lanes=N`、`crossover/matrix/protection.lanes=N`、`routing.dac_channels=device.channels`，routes 为 N 条启用行；未启用 DAC **不进路由、不写 CueMix、不做特殊静音**（输出缓冲自然为零）。
2. folds：已启用输入通道按角色 fan-out 到同角色所有 lane（默认 gain 1.0，乘该源 `gain_db`；AES67 与声卡输入同角色自动求和）；缺 C → C 输入额外 fold 到 L/R lane（每 lane 用 `downmix.center.gain_db`）；缺 LFE/Sub → LFE 输入额外 fold 到其它所有启用 lane（`downmix.lfe.gain_db`，`include_heights` 默认 false）——下混只在 folds 增益层，不占矩阵。
3. `fanout.mode`：`unity`（默认，每 lane 1.0）或 `group`（同角色组按 1/√N 归一化，给被动并联音箱用）。
4. 生成预览必须列出真实 fold 列表与下混应用明细；生成后必须 inspect → prepare → commit。

### 12.4 MOTU/CueMix 控制边界（硬规则；独立可选模块）
> 以下 4 类是 MOTU/CueMix 模块的显式设备操作，不是 `/api/mute` 的实现；`/api/mute` 只做应用软件静音，不写 CueMix（DECISIONS D-017）。

CueMix/控制面写入只允许 4 类用途：①切采样率；②切光口模式 ADAT↔Toslink(S/PDIF)；③整体静音；④整体音量。除此之外不通过 CueMix 写任何东西（不做 per-channel mute/gain/路由，不给未使用 DAC 静音，不给测试音选通道）。只读探测（采样率、光口模式、全局音量/静音）允许，用于能力上报。

### 12.5 UI 约定（“音频映射 / Speaker Layout”页）
1. 输入区两块：AES67、声卡输入；每块可启用，逐通道角色下拉（同一套角色 + 未使用）。AES67 显示顺序来源（SDP / 预设 / 手动）；声卡输入显示只读能力（光口模式、采样率、通道数）。
2. 输出区两步：先选角色与数量（地面 9 / 天空 6 / LFE/Sub，可重复），再逐只分配 DAC；快捷预设 2.0/5.1/7.1/5.1.2/5.1.4/7.1.4/9.1.6 只做填充。
3. 实时校验：重复角色不报错并显示组统计；缺 C / 缺 LFE 显示下混提示与实际增益；显示“将生成 N lane、未使用 DAC 保持无信号”。
4. 每行“识别”按钮：确认框（通道、时长、-30 dBFS 默认），调用 `/api/speaker-test`，出声中可立即停止。
5. 保存草稿（PUT prepare → 展示 diff）→ 应用（POST plan → inspect → prepare/commit）；默认**两步**，用户确认后才生效。
6. 错误/未接线一律显示 null/原因，不编数据；i18n 同步 zh-CN/en-US。

### 12.6 默认值与可选项（用户 2026-11-26 决定：全部给选项 + 默认值）
| 配置 | 默认 | 可选 |
|---|---|---|
| 布局 | 2.0（L=DAC0、R=DAC1，其余禁用） | 快捷预设 2.0/5.1/7.1/5.1.2/5.1.4/7.1.4/9.1.6 + 任意自定义/重复 |
| 输入源 | 只启用 AES67（ch0=L、ch1=R）；声卡输入关闭 | 两块可**同时启用、各设相同布局**，引擎按角色自动求和混音；每源 gain_db 默认 0 |
| AES67 顺序 | SDP channel-order 优先；无则预设顺序 | 手动逐通道改角色 |
| 缺中置下混 | auto，C→L/R 各 -3 dB | auto/none，增益可调 |
| 缺低音炮下混 | auto，LFE→其它音箱各 -3 dB，不含天空 | auto/none，增益可调，可含天空 |
| 同角色 fan-out | unity（每 lane 1.0，用每路 gain_db 微调） | group（1/√N） |
| 声卡输入通道 | 按设备实际采集通道只读列出（Toslink 2ch / ADAT 48k 8ch、96k 4ch + 模拟输入） | 用户逐通道标角色，未用留空 |
| 保存方式 | 两步：保存草稿 + 手动“应用”才重建方案 | 前端可记住上次选择，不默认自动应用 |
| 测试音 | 带限粉噪（500 Hz–4 kHz）1 s、-30 dBFS、20 ms 淡入淡出 | 时长 0.5–3 s（硬上限 10 s）、电平 -40/-30/-20（硬上限 -12）、噪声/正弦 |
| 测试音授权 | `KHAEN_SPEAKER_TEST=on` 才启用；窗口外 403 | 出声窗口配置 `KHAEN_SOUND_WINDOW` |
## 13. 软件总音量 `/api/volume`（D-030，加法端点）

软件内的**总音量**：与每通道增益相乘（通道增益管校准/平衡，总音量管“现在多大声”），
与声卡/功放硬件音量无关（MOTU/CueMix 音量仍只由 `/api/motu*` 显式操作）。真值源是 rt-host
输出级的 `master_gain`（保护/DSP 之后、静音之前），daemon 不自己算电平。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| GET | `/api/volume` | — | **恒 200**：`{ok, db, db_source, snapshot_db, muted, applied_block, available, reason, source, persisted_db, reasons}` |
| PUT | `/api/volume` | `{db:number}` **或** `{muted:boolean}`（二选一；两者都给 400） | `{ok, op, receipt:{...}, db, db_source, snapshot_db, muted, applied_block, idempotent, available, reason, source, persisted, persist_reason, persisted_db}` |

- **范围 −60…0 dB，上限恒为 0**：软件内只减不增，任何路径都不得产生 >0 dB 的总增益；
  `db > 0` 或 `db < -60` → **400 `bad_request`**，`details.field="db"`、`details.range_db=[-60,0]`、
  `details.value=<原值>`，message 点名字段与范围（**不静默钳制**）。
- `db = 0`：不改变电平（输出级 bit-exact 直通）；`db <= -60`：视作静音（线性增益 0）。
- **静音开关复用既有 `program_mute`**（等价 `POST /api/mute`，不另造状态）：`{muted:true|false}` 走
  同一 `mute` op（rt-host 侧仍会立即打断测试音）。rt-host 的启动静音策略
  （`KHAEN_START_MUTED`，默认静音）仍是重启后的**唯一 fail-closed 基线**；
  `mute` **开关本身**（配置里只有一个字段）写进 `model.json` 的 `desired_mute`，
  由 §14 的看门狗在方案重推完成后按它恢复（设备缺失/安全故障时保持静音）。
- **解除静音的设备健康门**：`{muted:false}` 与 `POST /api/mute {mute:false}` 是**同一份实现**
  （`send_user_mute`）：设备不健康 → **409 `E_MUTE_BLOCKED_BY_DEVICE`** 且不发请求；健康 → 先清陈旧
  锁存再下发，响应多一个 `latch_cleared` 字段。详见 §4.2。
- **持久化**：`db` 下发成功后写进既有设置文件 `model.json` 的加法字段 `master_volume_db`
  （不新开配置文件、不改 `graph_id`/`config_version`）；daemon 的恢复看门狗（`KHAEN_VOLUME_RESTORE`，
  默认开，周期 `KHAEN_VOLUME_RESTORE_MS` 默认 2000 ms）在 rt-host 重启后按持久值重新下发（op 幂等），
  所以“重启 rt-host / daemon 都回到上次的值”。`model.json` 还不存在（新装、种子未写）时值仍会生效，
  但回执 `persisted:false` + `persist_reason`，**不谎报“已保存”**。
- **拿不到就 null + 原因（不编数值）**：`db`/`muted`/`applied_block` 是 rt-host 回读；链路不可用、
  `KHAEN_RT_TARGET=process`（daemon 进程内引擎没有输出级）、或旧 rt-host 不报该字段时给 `null` +
  非空 `reason` 与 `reasons.*`。`persisted_db` 是 daemon 侧持久设置（显式分开，别和回读混成一个数）。
- `PUT` 在 `KHAEN_RT_TARGET=process` 下 **503 `host_link_unsupported`** + 具体原因（不假成功）；
  控制通道不可用 **503 `host_link_unavailable`**；rt-host 业务错误原样转发（稳定码 + message）。
- **`db` 是「当前生效值」，不是「上一块发布的快照值」**：rt-host 的 `status` 读的是块线程
  发布的快照，而控制命令的「立即发布」发生在块边界 apply **之前**，所以命令刚受理时快照还停在上一块
  （`master_volume_db` 旧值、`master_volume_requested_db` 已是本次值）。daemon 回读规则：两字段都报且
  不同 → 取 `requested` 并标 `db_source="acknowledged"`；相同或只有快照字段 → 取快照并标
  `db_source="snapshot"`；**只有 requested 没有 snapshot 时给 null**（不拿受理值冒充生效值）。
  `snapshot_db` 如实给出快照里的值，便于审计两者差异；`db_source`/`snapshot_db` 在拿不到回读时恒 `null`。
- `PUT` 成功后返回的 `db`/`muted` 是**真回读**（同上规则），`receipt` 里始终有已受理的目标值与
  `applied_block`；回读仍是旧值时用回执兜底并保持 `db_source` 标注，**不把请求原样回显冒充回读**。
- `GET/PUT` 的 `source` 为 `rt-host` 或 `daemon-process`（后者恒 `available:false`）。
- 端点不碰设备、不出声：只改数字域增益。
## plan_watch（0.2.12 起 `/api/status` 的加法字段）

daemon 的**方案看门狗**：每 `KHAEN_PLAN_WATCH_MS`（默认 1000 ms）用既有控制通道 `status` op 读引擎自报的 `graph_id`，与「本进程最后一次成功下发的 graph_id」比较；**只在不一致时**把已编译的同一份方案再 prepare+commit 一次（不重编译、不写 `model.json`、**不动 `config_version`**——引擎重启不是配置变更）。唯一例外是「引擎重启检测」：graph_id 相同、但引擎累计块数显示它是**新起的进程**时，也会强制重推一次（见本节末尾「引擎重启检测与强制重推」）。存在的理由：rt-host 启动时按 `KHAEN_PLAN`（本机为 `plans/identity22.bin`）载入静态直通方案，daemon 原先只在自身启动时下发，于是 `systemctl restart khaen-rt-host` 之后路由/下混/滤波**静默失效**而界面仍显示有路由（2026-12-12 真机复现：graph 从 `640bfeaf…` 掉成 `a0aaf336…`，重启 daemon 后恢复）。

`plan_watch` 字段（**加法**，旧 rt-host 或看门狗关闭时为 `null` + `reasons.plan_watch`）：

- `phase`：`not_started` / `waiting` / `in_sync` / `pushed` / `deferred` / `offline` / `stale_plan` / `failed`；
- `in_sync`：引擎当前 graph 是否等于期望 graph；
- `engine_online`：控制 socket 是否可用；
- `desired_graph_id` / `engine_graph_id`：期望与实测的 graph id（十六进制）；
- `pushes` / `failures`：本进程成功重下发次数 / 连续失败次数；
- `engine_restarts` / `restart_pushes`（加法字段）：本进程检测到的**引擎重启**次数 / 其中「graph 相同、为引擎重启强制重推同一份方案」的次数（见下）；
- `last_push_at` / `next_attempt_in_ms`：上次成功时刻、退避剩余时间；
- `last_error` / `detail`：失败原因与人类可读说明。

行为边界：用户 prepare/commit 事务在途、channels 热重配在飞、校准测量或测试音播放中一律**让位**；失败指数退避 1→2→4…上限 30 s 且每轮打日志；引擎离线退避 1→…→15 s 且不下发不编译；成功后 5 s 冷却（rt-host 状态按块发布，防连推两次）；旧运行期格式（采样率/块长变了）的方案报 `stale_plan` 不推。开关：`KHAEN_PLAN_WATCH=0` 关闭，`KHAEN_PLAN_WATCH_MS=<ms>` 调周期，**非法值启动即失败（退出码 2）**。

### 引擎重启检测与强制重推（2026-12-14 真机实测）

**背景/前因（实测）**：2026-12-14 N150 上单独 `systemctl restart khaen-rt-host` 之后，rt-host 从 `KHAEN_PLAN` 载入的方案 **graph_id 与之前完全相同**（现场 `17eca95b…`），但引擎停在 fail-closed 的 `RuntimeState::Muted`（`state=muted, safe=true`，日志每 5 s 打 "safety requires mute"），要等控制面再 prepare+commit 一次才进 `running`。看门狗只比 `graph_id` ⇒ 判 `in_sync` ⇒ 不再下发 ⇒ 引擎一直静音，直到 daemon 重启（启动下发才推一次）。对用户表现为「重启引擎后没声，得再重启一次 daemon」。

**判据（累计块数单调回退）**：每轮除了 `graph_id`，还记下 rt-host status 顶层的**累计块数** `blocks`：

- 本轮 `blocks` < 上轮记录的 `blocks` ⇒ **引擎进程重启过**（计数从 0 重新长）；
- 本进程首次观测到 `blocks` 且它很小（`blocks == 0`，或按 `format.block_size`/`format.sample_rate` 折算的累计运行时长 ≤ **3 s**）⇒ 引擎刚起；
- 任一成立 ⇒ **即使 `graph_id` 相同也强制重推一次**（同一份已编译方案 prepare+commit，不重编译、不写 `model.json`、不动 `config_version`），日志为 `engine restarted (blocks reset N->M): forcing a re-push of the same graph`，`phase` 仍是 `pushed`、`restart_pushes` +1。

**有界性**：检测是**边沿触发**的（同一个 `blocks` 值不会每轮都算一次重启），检测到的这一代重启只有**一次成功下发**才算服务掉——所以 1 s 轮询里引擎静音不跑块（`blocks` 一直停在 0）也只会推一次；推失败不记账，按既有失败计数/指数退避继续重试（不放弃）。`engine_restarts` 是本进程检测到的重启代数，`restart_pushes` 是其中真正推成功的次数。

**用户静音不跳过**：`mute=true`/`runtime_state=muted` 时重推照样发生——换图不改变输出静音，跳过只会让引擎一直停在 fail-closed 的 muted。让位条件（用户编辑在途 / 热重配在飞 / 校准测量 / 测试音）不受影响，照样让位，下一轮再试。

**为什么不拿 `age_ms` 当判据**：`age_ms` 是「最近一份快照的年龄」，随发布周期在 0…周期之间来回跳，**不是单调量**；拿它做回退检测会把每个发布周期都当成一次重启（误推会打断实时输出）。只有**不报 `blocks` 的旧 rt-host** 才退到兜底证据：控制链路**连续断 2 轮以上又恢复**（引擎进程当时确实不在），此时 `age_ms` 只用来描述恢复后的快照有多新；单轮瞬时超时不算（否则控制通道抖一下就推一次）。

**代价/边界**：daemon 重启后的第一轮如果恰好看不到大块数（引擎刚起、或引擎不报 `blocks`），会多推一次同一份方案——代价是一次块边界换图（同一份字节，听感上无变化），收益是「引擎重启后必须有人再推一次」这条隐性依赖消失。`KHAEN_RT_TARGET=process`（进程内引擎）没有「引擎进程重启」，看门狗仍报 `unsupported`、不发任何控制请求。

**违背信号**：① 因为 `mute=true` 就跳过重启重推；② 每轮都强制重推（丢了边沿触发/有界性）；③ 用 `age_ms` 之类非单调量当重启判据；④ 为重启重推去改 `model.json`/`config_version`。

**验证**：单元测试（假引擎，Windows 可跑，见 `crates/daemon/src/plan_watch.rs` 的 `mod tests`）覆盖 graph 相同+块数回退只推一次、块数单调增长不推、引擎刚起（blocks=0）推一次、强制重推失败退避后仍重试、`mute=true` 不跳过、不报 `blocks` 的旧引擎按链路断过 2 轮判重启。**Linux 真机（N150）复验「restart khaen-rt-host 后不再需要重启 daemon」为 NOT_RUN**（设备只读，任务禁止重启服务，由 lead 安排窗口复验）。

## 14. 用户静音意图恢复（`/api/status` 的加法字段）

**痛点**：rt-host 每次（重新）启动都按 `KHAEN_START_MUTED=1` fail-closed 静音（安全设计，不变）。
方案看门狗（`plan_watch`）1 s 内把方案推回去，但**没人恢复静音开关**——用户装新版 /
`systemctl restart khaen-rt-host` 之后听到的是静音，要自己去网页点“取消静音”。

**做法（按用户原话定稿：「直接把是否静音写到配置里，到下一次启动的时候直接读」）**：

- 配置里就**一个**开关：`model.json` 的 `desired_mute`（`true`=静音，`false`=出声，
  缺省=从没写过）。**没有第二份"上次观测状态"**，也不把运行态（保护静音/校准静音/
  commit_mode 引起的静音）往配置里写——那些是"结果"，不是用户的开关。
- **写**：只有用户入口成功后写——`POST /api/mute`、`PUT /api/volume {muted}`。
- **读**：daemon 启动时读；rt-host（重新）起来后，过**方案门 + 安全门**再按配置值恢复：
  配置 `true` → 保持静音且**零请求**；配置 `false` → 发 unmute（核对回执 `mute` + 块边界回读，
  失败 3 次后 `failed` + 指数退避）。
- **配置缺失**（老版本升级上来从没写过）→ 默认 `false`（**有声音**），状态里标
  `restore_basis="default"`；默认值**不写回**配置（不伪造用户意图）。写过就标 `"config"`。
- **安全门不放宽**：`runtime_state=faulted`、`device_state=absent`、`fault` 非 null、
  `silent=true` 而 `mute=false`、daemon 监督器 `requires_mute()` → `blocked` + 原因；
  `runtime_state=idle/starting`、`input_paused=true`、校准中、方案未 `in_sync` → `pending`（等条件）。
  注意 rt-host 的 `safe_mode` 含"用户自己按的静音"，不能单独当安全判据。
  daemon 设备监督器的 `requires_mute()` 是**锁存**：只有用户显式解除静音且设备此刻健康时才会
  被清掉（§4.2），看门狗本身绝不代替用户去解除静音。

- **落盘点**：`model.json` 的加法字段 `desired_mute: bool`（`true`=用户要静音，`false`=用户要出声，
  缺省=从没表过态）。只在两个用户入口**成功后**写入：`POST /api/mute`、`PUT /api/volume {muted}`。
  设备保护静音、校准/测试音的内部静音**不写**这里（那是引擎的“结果”，不是“用户意图”）。
  不改 `graph_id` / `config_version`。`model.json` 还不存在时接口回 `persisted:false` + `persist_reason`，
  不谎报已保存。
- **恢复时序**：`KHAEN_MUTE_RESTORE_MS`（默认 1000 ms）一轮。只有 `plan_watch.in_sync=true`
  （引擎自报 graph 就是 daemon 最后一次成功下发的方案 = 方案重推完成）且安全门放行时，
  才按 `desired_mute` 下发 `mute` op；期望“未静音”时核对回执的 `mute` 字段 + 块边界后的回读，
  失败最多重试 3 次，仍失败记 `failed` 并指数退避（1→2→4…上限 30 s，不静默放弃）。
  期望“静音”且引擎已静音时**一个请求都不发**；引擎报未静音时只补 `mute=true`（安全方向）。
- **安全边界（硬规则：绝不强行解除静音）**：`runtime_state=faulted`（安全故障锁存）、
  `device_state=absent`（设备不存在）、`fault` 非 null、`silent=true` 而 `mute=false`（保护静音）、
  daemon 设备监督器 `requires_mute()` 时 → `blocked` + 原因；`runtime_state=idle/starting`、
  `input_paused=true`、校准测量中、方案还没 in_sync → `pending`（等条件）。
  **注意**：rt-host 的 `safe_mode` 本身包含“用户自己按的静音”（`runtime_state=muted`），
  所以不能拿它单独当安全判据，必须按上面逐条取。
- **`GET /api/status` 字段**（顶层，加法）：

| 字段 | 类型 | 含义 |
|---|---|---|
| `desired_mute` | `bool`/`null` | 配置里的静音开关（`null` = 从没写过 → 按默认"有声音"处理，**不**等于"重启后保持静音"） |
| `actual_mute` | `bool`/`null` | rt-host 自报的 `mute`（与顶层 `muted` 同源；拿不到为 null） |
| `restore_state` | string | `restored`（无待恢复）/ `pending`（等条件）/ `blocked`（安全边界，不会解除静音）/ `failed`（发过但未确认，已退避）/ `disabled`（看门狗关闭） |
| `restore_basis` | string/`null` | 这一轮恢复的依据：`config`（配置里真的存着开关）/ `default`（缺失 → 默认有声音）/ `null`（看门狗还没跑出结论） |
| `blocked_reason` | `string`/`null` | `blocked` / `failed` 的真实原因 |
| `mute_restore` | object | 同一份数据 + `restore_basis` / `attempts` / `last_attempt_at` / `restored_at` / `enabled` / `interval_ms` / `detail`（`detail` 里写明依据与依据值） |
| `mute_audit` | object | **静音状态审计**（加法字段）：`{total, limit, events:[{at, source, target, observed, outcome, detail}]}`，最近 `limit` 条。`source` 是稳定机器码：`user:/api/mute` / `user:/api/volume` / `mute_restore` / `poll_device:requires_mute` / `poll_device:intent_priority`；`outcome`：`applied` / `idempotent` / `failed` / `blocked` / `latch_cleared` |

**开关**：`KHAEN_MUTE_RESTORE=0` 关闭（`restore_state=disabled`），`KHAEN_MUTE_RESTORE_MS=<200..60000>`
调周期；非法值**启动即失败（退出码 2）**。`KHAEN_RT_TARGET=process`（进程内引擎）不参与恢复：
没有独立的 rt-host 重启可对照；配置里有开关时 `restore_state=blocked` + 原因，没有开关时
`restored` + 说明（进程内引擎保持它当前的静音状态，不自动解除）。

**静音审计**：daemon 侧每次真的改了静音都记一条——stdout 一行
`khaen-daemon mute-audit at=... source=... target=... observed=... outcome=...`
（`journalctl -u khaen-daemon | grep mute-audit` 直接定案），同一份数据也在
`/api/status.mute_audit`。rt-host 侧对应 `journalctl -u khaen-rt-host | grep mute-audit`，`source` ∈
`startup` / `control:mute` / `commit_mode` / `calibration` / `channels_commit` / `safety:fault` / `safety:recover`。
**只在状态真的变化时记**（回执幂等/同值重压不记），避免刷屏。

**plan prepare/commit 不动静音**（取证）：`prepare_json`/`store_plan_draft`/`commit_json`
（`crates/rt-host/src/control/core.rs`）里没有 `ControlCommand::Mute`、没有 `request_mute`、也不写
`status.muted`。**会**改静音的是：`commit_mode`（surface=mode，`target==Off` → 静音、`aes67/on` →
解除；既有语义，现留痕 `source=commit_mode`）、校准 enter/leave、`channels_commit` 的临时静音。

**NOT_RUN**：N150 真机验证（重启 rt-host 后自动回到配置里的状态且无声音泄漏、journal 里的
`mute-audit` 行与页面/接口一致）需在真机上做；本轮只有假 rt-host 传输的自动化测试。

## 15. 一键自动更新 /api/update/*

**背景**：用户要求「在后台点一下按钮，能够全都自动更新」。设备上装一个版本要：拉 tar.gz → 校验
sha256 → 解包 → 逐文件校验 manifest → 安装到 /opt/khaen/releases/<ver> → 原子切 current → 重启
daemon。这套流程现在由 daemon 自己驱动（不再要求人 ssh 上去跑 install.sh），前端只点一个按钮。

**为什么是 202 + job（而不是同步请求）**：下载/校验/装包几十秒到几分钟，并且安装脚本最后会重启
daemon 自己；同步 HTTP 请求必然超时，也看不到真实步骤。所以 `POST /api/update/apply` 只做同步
可校验的部分（开关/忙碌/目标版本/降级/磁盘/执行器能力），把 job 落盘后立刻回 202；真实步骤与
进度由前端轮询 `GET /api/update/status` 读取（**进度只来自后端真实事件，前端不自己造**）。

**为什么安装要脱离 daemon 生命周期**：`deploy/install.sh` 最后执行 `systemctl restart khaen-daemon`。
daemon 的直接子进程与 daemon 在同一个 systemd cgroup 里，restart 会把它一起 SIGTERM；`setsid`/
`nohup` 只脱离进程组、不脱离 cgroup，属于假隔离。因此 daemon 用 `systemd-run --unit=khaen-update-<id>`
`--collect` 起瞬态 unit 跑安装脚本；**这一步要求 daemon 以 root 运行且宿主有 systemd-run**，
否则 `apply`/`rollback` 直接 503 `E_UPDATE_UNSUPPORTED`（不假装能更新）。

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| GET | `/api/update/status` | 无 | 200（**永远 200**）：`{ok,schema:"khaen-update/v1",enabled,disabled_reason,current:{version,commit,crate_version,release_version},latest:{version,notes,published_at,size,sha256,asset_name,asset_url,sha256_url,source,fetched_at}\|null,update_available,checked_at,job:{id,kind,step,step_label,progress,started_at,ended_at,from_version,target_version,error:{code,message}\|null,rollback:{target_version,script,started_at,ended_at,ok,error}\|null,handoff_at,log_path,archive_path}\|null,rollback:{available,version,path,script,reason},capability:{available,reason},source,deploy_root,updates_dir,auto_rollback,install_timeout_ms,reasons}`；状态文件损坏只写 `reasons.state_file`，不 500 |
| POST | `/api/update/check` | `{}`（空体等价） | 200：同 status 形状（`latest` 已刷新、`checked_at` 已写）。只读：不动 job。失败码：503 `E_UPDATE_SOURCE`（本地源不存在/scheme 不支持）、502 `E_UPDATE_NETWORK`（连不上/HTTP 非 200/curl 失败）、502 `E_UPDATE_PARSE`（不是发布文档/没有可用的 tar.gz/没有 sha256 资产且没有 digest）、403 `E_UPDATE_DISABLED`。message 带真实原因 |
| POST | `/api/update/apply` | `{version?:string,allow_downgrade?:boolean}`（空体 = 更新到 latest） | **202**：同 status 形状（`job.step=downloading` 起）。同步拒绝：409 `E_UPDATE_BUSY`（已有 job 在跑，details.job_id/step）、409 `E_UPDATE_SAME_VERSION`（目标 == 当前）、409 `E_UPDATE_DOWNGRADE`（目标 < 当前且没给 allow_downgrade=true，details.current/target）、409 `E_UPDATE_NO_TARGET`（还没 check 过，或请求的版本不是源里公布的版本）、507 `E_UPDATE_DISK`（可用空间 < 包大小 x 2，details.required_bytes/available_bytes）、502 `E_UPDATE_PARSE`（源没公布 sha256/字节数）、503 `E_UPDATE_UNSUPPORTED`（宿主不能脱离生命周期执行）、403 `E_UPDATE_DISABLED`、400 `bad_request`（字段类型错） |
| POST | `/api/update/rollback` | `{}`（空体） | **202**：同 status 形状（`job.kind=rollback`，`job.step=rolling_back`）。409 `E_UPDATE_NO_ROLLBACK`（deploy_root 下没有别的 release / 没有 rollback.sh）、409 `E_UPDATE_BUSY`、503 `E_UPDATE_UNSUPPORTED`、403 `E_UPDATE_DISABLED` |

**job 状态机（步骤全部真实）**：

| step | 含义 | progress 上界 |
|---|---|---|
| `downloading` | 正在下载 `latest.asset_url` 到 `<updates_dir>/<asset>` | 0.05 → 0.40（按 transport 实测字节线性推进；对端不给长度时停在 0.05） |
| `verifying` | 校验整包 sha256（不符 → `E_UPDATE_SHA_MISMATCH`） | 0.50 |
| `extracting` | 系统 tar 解包到 `<updates_dir>/stage-<job_id>/` | 0.60 |
| `verifying_manifest` | 逐条校验 `manifest.json` 的 path/bytes/sha256 与解包内容（不符 → `E_UPDATE_MANIFEST_MISMATCH`，message 带条目名与期望/实际） | 0.65 → 0.80（按已核对文件数） |
| `installing` | 已交棒 `systemd-run ... <stage>/deploy/install.sh <archive>`；daemon 即将被脚本重启 | 0.90 |
| `rolling_back` | 安装失败后的自动回滚 / 手动回滚正在执行（同样是脱离生命周期执行） | 0.90 |
| `succeeded` | 新 daemon 的 `/healthz` 版本 == 目标版本（**重启后对账**写入） | 1.0 |
| `failed` | 任一步失败（`job.error.code/message` 原样给前端；失败时进度停在失败那一刻，不补到 100%）。**失败细节**：backend 提供细节时 `job.error` 还会带 `details`（扁平标量对象；**没有细节时该键省略**，见 §7.2.1.2） | 失败时的值 |
| `rolled_back` | 回滚后 daemon 的版本 == 回滚目标 | 1.0 |

**安装结果如何判定（重启后对账 + 超时）**：交棒前 daemon 先把状态写成 `step=installing` +
`target_version` + `handoff_at/handoff_unix_ms` 落盘（脚本一运行就可能杀掉本进程，之后再写来不及）。
新 daemon 启动时读 `<state_dir>/update-state.json` 并调用 `reconcile_startup`：

1. `step=installing` 且运行版本 == 目标 → 记 `succeeded`（版本是唯一可信证据；不轻信脚本退出码）；
2. `step=installing` 且版本没变 → 记 `failed`（`E_UPDATE_INSTALL_FAILED`），并按 `KHAEN_UPDATE_AUTO_ROLLBACK`
   （默认开）**自动回滚**到 `from_version`：`systemd-run ... <rollback.sh> <from_version>`，回滚结果写
   `job.rollback`；下一次重启看到版本 == 回滚目标 → `rolled_back`，否则 `E_UPDATE_ROLLBACK_FAILED`；
3. 其它非终态（downloading/verifying/extracting/verifying_manifest）→ 记 `failed`（`E_UPDATE_INTERRUPTED`，
   还没交棒，什么都没装，不需要回滚）；
4. daemon 没回来（安装把服务搞挂）：下一次启动同样走到 1/2 的判断；daemon 一直活着但脚本早退：
   看门狗（`KHAEN_UPDATE_WATCHDOG_MS`，默认 5000 ms）在 `handoff_at + KHAEN_UPDATE_INSTALL_TIMEOUT_MS`
   （默认 180000 ms）之后触发同一套对账 —— 这就是「状态文件超时」的含义。

**状态文件**（`<state_dir>/update-state.json`，schema `khaen-update-state/v1`，原子写：tmp + rename）：

```json
{
  "schema": "khaen-update-state/v1",
  "checked_at": "2026-12-13T10:00:00Z",
  "latest": { "version": "0.3.0", "notes": "...", "published_at": "...", "size": 12345678,
              "sha256": "<64 hex>", "asset_name": "khaen-0.3.0-linux-x86_64.tar.gz",
              "asset_url": "https://.../khaen-0.3.0-linux-x86_64.tar.gz",
              "sha256_url": "https://.../khaen-0.3.0-linux-x86_64.tar.gz.sha256",
              "source": "https://api.github.com/repos/ModerRAS/khaen/releases",
              "fetched_at": "2026-12-13T10:00:00Z" },
  "job": { "id": "upd-1797130604-0", "kind": "update", "step": "installing",
           "step_label": "installing 0.3.0: deploy/install.sh is running; khaen-daemon will restart",
           "progress": 0.9, "started_at": "...", "ended_at": null,
           "from_version": "0.2.19", "target_version": "0.3.0",
           "error": null, "rollback": null,
           "handoff_at": "...", "handoff_unix_ms": 1797130604000,
           "log_path": "/var/lib/khaen/updates/upd-...install.log",
           "archive_path": "/var/lib/khaen/updates/khaen-0.3.0-linux-x86_64.tar.gz" }
}
```

**更新源**（`KHAEN_UPDATE_SOURCE`，缺省 GitHub Releases API）：

- GitHub 原生形状：`GET https://api.github.com/repos/ModerRAS/khaen/releases`（数组，取第一条非 draft 非
  prerelease）；从 `assets` 选名字含 `linux-x86_64.tar.gz` 的包（`KHAEN_UPDATE_TARGET` 决定架构标记），
  同名 `.sha256` 资产会被自动拉取（发布流水线上传的就是 sha256sum 格式）；没有 `.sha256` 时接受 assets
  的 `digest`（`sha256:...`）。
- 任意 https/http URL 或 `file:` 路径（离线镜像/测试）：接受本节的归一化文档
  `{schema:"khaen-update-source/v1",version,notes?,published_at?,asset:{name,url?,size?,sha256?}}`，
  相对 `url` 按文档所在目录/URL 解析；`file:` 指向目录时自动读 `<dir>/release.json`。
- **sha256 是硬要求**：源没公布 sha256 时 `apply` 直接 502 `E_UPDATE_PARSE`（绝不装未校验的包）。
- https 走系统 curl/wget（N150 部署脚本已强制依赖 curl），http 用 std 的最小实现（含 chunked 与重定向），
  file 直接读；不引入任何新的第三方 crate（仓库离线构建）。

**磁盘/权限**：可用空间必须 ≥ 包大小 x 2（下载 + 解包），用 `df -P -k` 实测；daemon 需要写
`<state_dir>/updates`（N150 为 `/var/lib/khaen/updates`）、root 权限调用 `systemd-run`；解包/校验
用系统 `tar` 与 daemon 自带的 sha256（`khaen_core::sha256`）。

**开关与配置**（daemon 启动时解析一次，handler 不读环境）：

| 变量 | 默认 | 说明 |
|---|---|---|
| `KHAEN_UPDATE` | 开 | `0`/`false`/`off` 关闭（端点 403 `E_UPDATE_DISABLED`）；其它值按 fail-closed 视为关闭并给原因 |
| `KHAEN_UPDATE_SOURCE` | GitHub Releases API | 任意 https/http URL 或 `file:` 路径 |
| `KHAEN_UPDATE_DIR` | `<state_dir>/updates` | 下载/解包/日志目录 |
| `KHAEN_UPDATE_DEPLOY_ROOT` | `/opt/khaen` | releases/current 的根；rollback 从这里的真实文件系统读 |
| `KHAEN_UPDATE_INSTALL_TIMEOUT_MS` | 180000 | 交棒后等新 daemon 回来的超时（看门狗用） |
| `KHAEN_UPDATE_AUTO_ROLLBACK` | 1 | 安装失败是否自动回滚 |
| `KHAEN_UPDATE_WATCHDOG_MS` | 5000 | 看门狗轮询间隔 |

**安全边界**：check 只读；apply 的每次失败都在拉起 install.sh **之前**中止；安装脚本以
`<stage>/deploy/install.sh <archive>` 调用（不带 `--no-restart`，脚本会自己重启 daemon）；安装脚本与
rollback.sh 都是**发布包内**的版本（不执行设备上被手改过的脚本）；manifest 的 path 拒绝绝对路径与
`..` 穿越；包的 sha256 与 manifest 逐文件校验都通过才交棒。

**NOT_RUN**：N150 真机的一键更新（真下载 GitHub 资产 + systemd-run + 重启 + 对账）需要设备窗口，
本轮只有假更新源/假执行器的自动化测试（`crates/daemon/tests/update.rs`，25 条）；前端 E2E 用假后端
验证写路径。
