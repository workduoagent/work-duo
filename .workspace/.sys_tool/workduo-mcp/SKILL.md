---
name: workduo-mcp
description: WorkDuo 桌面应用（Tauri2 + React19）内建 MCP Server 的集成指南。面向外部编程工具（AI IDE / Agent 框架等任意支持 MCP 的客户端），说明如何将 127.0.0.1:18755/mcp（Streamable HTTP）注册为标准 MCP Server，并以 UI 级真实链路驱动 WorkDuo 全模块（Agent 对话 / 本地插件 / 知识库 / 记忆宫殿 / 技能中心）。覆盖：102 个工具分层（S3 起含小分队 squad_* 14 个；T5-c 起含续跑 agent_check_resume / agent_resume）、UI 级各模块流程、插件脚本范式（scripts/）、已知坑与根因修复。
agent_created: true
---

# WorkDuo MCP 集成指南（内建 MCP Server + 外部编程工具对接）

## 概览 / 何时使用

WorkDuo 自身就是一个标准 MCP Server，无需任何 sidecar / Node 进程。启动 WorkDuo 后会在
`127.0.0.1:18755/mcp` 暴露 MCP Streamable HTTP 端点。将端点注册到你的编程工具后，即可通过该工具的
MCP 客户端 **UI 级**驱动 WorkDuo 全模块。

**核心设计：所有操作均为「UI 级真实链路」**——MCP 工具经 Tauri 事件 `mcp:intent` 派发到前端
`src/core/mcpBridge.ts` 的**与界面按钮同一个**真实 handler，走完整 Tauri2 流程
（前端校验 → mapper SQL → tauri-plugin-sql / 或 kbFs 落盘 / 或 Rust 命令），副作用与真人点击
**完全一致**，并且：
1. **全部留痕**：数据落到 workduo.db 的同一张表，用户可在 WorkDuo 界面直接抽查（插件列表、知识库详情、
   记忆宫殿、会话历史等）。
2. **可自动化**：外部编程工具拿到真实可选集（模型/技能/MCP/插件/知识库/记忆）后，可自动装配智能体、
   自动编写插件、自动检索知识库、自动沉淀记忆——同一份工具面既支持人工操作，也支持 Agent 驱动的生态迭代。

触发场景：
- 在任意支持 MCP 的编程工具里接入 WorkDuo 的全部能力（核心诉求：把端点信息记进本 skill）。
- 端到端驱动 Agent 对话链路（意图 → 规划 → 工具 → 回复），尤其验证「知识库有没有被检索」。
- 系统化管理四大模块：**本地插件（百宝箱→插件）编写**、**知识库（创建/导入/编辑/移除/重建索引）**、
  **记忆宫殿（设置→记忆，锚定/更新/删除/召回/蒸馏候选）**、**技能中心（设置→技能中心，创建/编辑/删除/启停/文件读写/导入导出）**，
  全部 UI 级、全部留痕可抽查。
- 外部 Agent 按需选用现有工具、或自行准备内容（如写插件脚本），实现生态自动迭代。

## 架构要点

- 端点：`POST http://127.0.0.1:18755/mcp`（Streamable HTTP；可选 `GET /mcp` SSE）。
- 开关：`app_config.mcp_server_enabled`（默认启用）、`mcp_server_port`（默认 18755）。改端口/开关需重启 WorkDuo。
- 启动位置：`src-tauri/src/mcp_server.rs::start_mcp_server`，在 app setup 中以独立 std 线程监听。
- 工具分层，共 **102** 个（前缀按工具名的第一段算，与 `mcp-contract-check.mjs` ① 的口径同一份算法：
  `agent_*` 41（含 `agent_server_bind`、T5-c 的 `agent_check_resume`/`agent_resume`）= 引擎层 + 模块发现层 + Agent/会话 UI 意图层，
  `kb_*` 15、`squad_*` 14、`skill_*` 10、`memory_*` 9、`plugin_*` 8、`server_*` 5）。
  引擎层含 `agent_get_run_progress`、`agent_sweep_orphan_rounds`、`agent_session_compact_status`、
  `agent_project_ensure`/`agent_project_list`、`agent_snapshot_list`/`agent_snapshot_rollback`。
  **别在文档或描述里写死工具计数之外的分层数字**——改一次工具就要漏改一处（2026-12-03 对账实锤：
  旧分层写 16+7+54+6+14=97，却声明"共 98"）。
- **并发语义（P2-5，2026-09-23 明确）**：同一 Agent 同一时刻只有一个 run（per-agent 运行锁，第二个 `agent_run_task` 直接 Err「已有任务正在运行」）；**并行 = 多个 Agent 各自跑**（不同 Agent 互不影响）。需要并行跑多个任务时，为每个任务装配/复用一个独立 Agent（`agent_ui_create`）。
- **工具轮分级（Batch C，2026-09-23）**：子任务工具轮预算基线 16（env `WD_SUBTASK_MAX_ITERATIONS`），带诊断回灌的修复型轮 +8（`WD_SUBTASK_REPAIR_EXTRA_ITERATIONS`）——修复型任务「跑测试→读码→改码→再跑测试」天然多轮，基线对其过紧（C-H1 实测）。
- 引擎层 + 模块发现层由 Rust 直调；UI 意图层经 `mcp:intent` 派发到 `src/core/mcpBridge.ts` 真实 handler，
  前端 `invoke('mcp_resolve_result', {id, ok, data})` 回传。技能模块同样走此「UI 意图层」——`skill:*` 意图
  由 `mcpBridge` 路由到与 skill-hub 页面**同一个**真实 handler（`skill-mapper` + `skillFs`，落盘先行再入库）。

## 连接器注册（标准 MCP 接入）

WorkDuo 内建 MCP Server 是标准 Streamable HTTP 端点，可注册到**任意支持 MCP 的编程工具**
（如各类 AI IDE / Agent 框架）。注册入口因工具而异，但核心信息一致：

- 传输类型：Streamable HTTP（不同客户端字段名可能为 `http` / `streamable-http` / `sse`，以你的工具为准）。
- URL：`http://127.0.0.1:18755/mcp`
- 安全边界（MCP 对账 2026-12-03 核实，驱动方必读）：闸门**只判身份，不区分工具**——
  `decide_access` / `authorize` 之后没有 per-tool 权限档、没有按设备的白名单。
  也就是说：拿到有效凭证（或本机回环且开了本机信任）的调用方，可以调 **102 个工具里的任意一个**，
  包括 `kb_delete` / `agent_ui_delete` / `server_host_delete` / `agent_snapshot_rollback` 这类破坏性写路径。
  两条真实红线：① `server_host_save` 不接收凭证字段，服务器密码/私钥只能在 App「百宝箱 → 服务器」UI 录入
  （明文经外部会话记录会泄露）；② 浏览器页面发起的请求（带 `Origin` 头）一律 403，
  带不匹配 token 的请求直接 401，**不会回退到本机信任**（伪造/已吊销凭证混不过去）。
  写路径清单（destructive 14 / mutating 24 / read 61，由 `mcp-contract-check.mjs` ⑤ 现算，别抄这里的数）
  与每条的代价说明，跑 `node mcp-contract-check.mjs --static` 看「⑤ 写路径明细」。
- 鉴权（F001 信任协议，2026-10-02 起）：本机回环且「本机信任」开启时免凭证；跨设备/关闭本机信任须配对获取设备令牌，以 `headers: { Authorization: "Bearer <token>" }` 携带。本机令牌文件 `%APPDATA%/com.workduo.dev/mcp-token.txt`（开发实例）或 `%APPDATA%/com.workduo/mcp-token.txt`（安装版），驱动脚本按此顺序自动取存在的那个（驱动脚本自动读取）。配对入口：WorkDuo 设置→安全中心。
- 响应信封不统一（实测 2026-12-03，40 个只读工具）：`{data, ok}` 21 个（UI 意图层经
  `mcp:intent` 回传的原样包装）、`{count, rows}` 10 个（发现层/小分队列举）、其余为工具自带形状
  （`{count, items}`、`{run_id, trace}`、`{lines}`、裸数组、`{members, squad}`…）。
  **没有任何工具描述写过自己返回哪种信封**，所以驱动侧一律先用 `unw()` 剥 `{data,ok}`、
  再用 `asRows()` 兼容 `rows|items|数组`；`agent_get_run_trace` 还要先 `traceInner()` 剥 `trace`。
  形状改动已被 `mcp-contract-check.mjs` ② 锁成基线漂移检测（改信封会直接报违例）。
- 仅本机可用，**需 WorkDuo 处于运行状态**。

标准 `mcpServers` 配置示例（键名以你所用工具为准）：

```json
{
  "mcpServers": {
    "workduo": {
      "url": "http://127.0.0.1:18755/mcp"
    }
  }
}
```

注册后验证端点存活：

```bash
curl -s -X POST http://127.0.0.1:18755/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
```

应返回含 102 个工具的 `tools` 数组（2026-09-25 起含服务器托管层 server_host_* / agent_server_bind；2026-12-04 T5-c 起含续跑两条）。

> 注意：部分客户端会缓存工具清单。若改过 Rust 后工具数/签名没刷新，**重新加载该 MCP Server 连接**即可；
> 也可直接打上面的 `tools/list` 端点绕过缓存核对。

---

## 工具清单（102 个，按层）

### A. 引擎层（Rust 直调，无需前端）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `agent_run_task` | 运行 Agent 任务，返回 `run_id`（复用 `run_task_ex`）。**`expectedArtifacts`（P2-2）**：传期望产物清单（相对工作空间路径）→ 注入系统提示做收尾核对，防「做了活不落盘最终产物」 | `agentId`(主键 id) / `prompt` / `workspace`(=绑定工作空间的绝对路径,不传则自由对话) / `sessionId` / `roundId` / `attachments` / `expectedArtifacts` 等 |
| `agent_get_status` | 查询 `run_id` 状态（含审批挂起详情：`waitingApproval`/`pending`）。**终态三态（2026-09-23 起）**：`done`（正常完成）/ `error`（超时或预算耗尽，`error` 字段带 `run_budget_exhausted` 等结构化原因）/ `cancelled`（用户取消，error=`cancelled_by_user`） | `run_id` |
| `agent_wait_for_state` | **推荐的等待原语**：阻塞到状态签名变化 / 终态 / 超时，返回 `{changed,reason,before,after,detail}` | `run_id` / `timeout_ms` |
| `agent_wait_task` | 轮询终态；卡在审批时带 `interrupted=true` 提前返回 | `run_id` / `timeout_ms` |
| `agent_submit_approval` | 回传高危工具审批决策（approve/skip/takeover） | `approvalId`/`decision`(+`agentId`/`guidance`/`remember`/`grantKey`) |
| `agent_submit_plan_decision` | 回传计划审批门禁决策（approve/reject/revise） | `decision`(+`agentId`/`guidance`) |
| `agent_submit_recovery_decision` | 回传步骤级恢复决策（子任务失败重试耗尽后的恢复门禁；不回应则 run 永久挂起） | `decision`(retry/skip/takeover/change-approach)+`guidance?`(+`agentId`) |
| `agent_cancel_task` | 取消指定 Agent 的当前任务 | `agentId?` |
| `agent_submit_guidance` | **运行中追加引导（T5-b）**：往一条正在跑的运行里插一句话，排队到下一个工具轮边界生效，**不打断当前那一次工具调用**；不需要有卡待决。返回 `{guidanceId, runId, status:'queued', effectiveAt:'next_tool_round', pending}`；无在跑运行/过长/2 秒内连发/空内容都是 Err（不是 `Ok(false)`）。每句的去向落 `agent_run_inject`（queued→delivered\|dropped），也可在 `agent_get_run_trace` 的 `agent-run-guidance` 事件里看到 | `content`（必填，≤2000 字）+`agentId?` |
| `agent_get_run_logs` | 增量读 Rust 运行日志 | `cursor` / `since_ts` / `level` / `limit` |
| `agent_get_run_trace` | 取**指定 run** 的轨迹缓冲；**返回外层是 `{"run_id":..., "trace":{...}}` 包裹**，取字段须先剥 `trace` 层：`r.trace.{events, thinking, reply, counts}`。#8 per-run：必须传 `run_id`（由 `agent_run_task` 返回的 `run_id`），按 run 取独立桶，**并发 run 互不串台**；不传则返回空桶 | `run_id`（必填，来自 `agent_run_task` 返回） |
| `agent_get_run_history` | **历史 run 归档索引（台账 D4）**：按 `session_id`/`agent_id` 过滤（至少传一个）列 `agent_run_trace` 落盘表（v32），started_at 倒序默认 20 条；每条含 run_id / reply 首行 / tokens / 事件数——先选 run 再用 `agent_get_run_trace` 回放完整时间线（trace 内存 miss 自动回退查 DB，同一工具即可回放历史） | `session_id` 或 `agent_id`（至少一个），`limit` 可选 |
| `agent_get_run_progress` | **长任务进度观测（P2-1）**：轮询这个而非干等。返回 `{status, elapsedSec, budgetSec, step, totalSteps, stepTitle, lastTool}`——elapsedSec 逼近 budgetSec 即将进入预算软窗口（最后 30s 停止发起新步骤）。step/totalSteps 来自规划事件（SIMPLE_CHAT 为 0/0） | `run_id`（必填） |
| `agent_sweep_orphan_rounds` | **孤儿轮次按需清扫**：并发/取消/崩溃遗留 end_time IS NULL 轮次，此前仅启动时清扫；返回 {ok, swept}。用途：并发/取消后调用并断言无残留「进行中」轮次。**T5-c 起按 `owner_pid` 判无主**（与 agent_run 同一条纪律）：本进程正在写的那一轮不会被盖 end_time，所以运行途中调它也安全 | 无入参 |
| `agent_check_resume` | **断点续跑·判定（T5-c，只读）**：问"这条中断运行能不能续、不能的话是因为什么"。返回 `{runId, resumable, blockedBy?, blockedDetail?, status, endedReason?, totalSteps, doneSteps, pendingTitles[], resumedBy?}`。**先判后跑**：`agent_resume` 的拒绝原因就是这里的 `blockedDetail`，两边同一份判据（`commands::prepare_resume`），不许驱动方自己按 status 猜 | `run_id` |
| `agent_resume` | **断点续跑·执行（T5-c）**：接着一条已断掉的运行往下跑，返回**新的** `run_id`。续跑算新一次运行（台账 `agent_run.resumed_from` 记来源）；计划与每步状态从**实体图**恢复（不新增检查点列），已闭环步骤跳过执行、其产出摘要作为基底；不再走一次 LLM 规划；只接 `blocked` / `cancelled`，正在跑的不抢 | `run_id` |
| `agent_session_compact_status` | 会话滚动压缩状态+成本观测：{totalTurns,summaryRoundCount,pendingUncompacted,triggerThreshold(5),willTriggerNext,summaryChars,tokens{prompt,completion,tools},projectBound}；pendingUncompacted≥5 触发后台压缩；projectBound=false 时 .wd_mem/sessions 文件轨不落盘 | `sessionId` |
| `agent_project_ensure` | 项目绑定（P-4，sessions 文件轨前置）：为会话/agent 绑定工作空间项目，projectBound=true 后 sessions 轨才落盘 | 见 `agent_list_*` 装配指引 |
| `agent_project_list` | 列出已绑定项目（P-4 配套查询口） | 无入参 |
| `agent_snapshot_list` | **工作空间快照列举（D' 产物回滚，2026-09-24）**：每次 run_task 前引擎自动对工作空间业务文件做快照（排除 .wd_mem/node_modules 等），每 agent 保留最近 5 份。返回 {ok, count, snapshots:[{stamp, path, files}]} | `agentId` |
| `agent_snapshot_rollback` | **工作空间回滚到指定快照（D'）**：清空业务文件并从快照恢复（内部结构保留），回滚前自动安全快照（可撤销）。⚠️ 覆盖当前业务文件——先确认无未保存改动。产物回滚正确场景：run1 产物 → run2 写坏 → 回滚到 run2 **前**的快照（= run1 完好状态） | `agentId` / `stamp`（list 返回）/ `workspace`（绝对路径） |

### B. 模块发现层（Rust 直读 workduo.db，零业务副作用）
| 工具 | 作用 |
|---|---|
| `agent_list_models` | 模型（含 `config`=默认参数副本；大脑须 `category∈{text,multimodal}` 且 `enabled=1`） |
| `agent_list_skills` | 技能（≤3） |
| `agent_list_mcps` | 已接入 MCP 服务 |
| `agent_list_mcp_tools` | 某 MCP 下工具（入参 `mcp_id`）；`mcpTools` 以 `{mcpId, toolId}` 为最小单元 |
| `agent_list_plugins` | 本地插件（≤10） |
| `agent_list_kbs` | 知识库（绑定后获得 `native__kb_search`；检索默认全绑定库，按库用其 `kb_ids` 入参传库 id/identifier，`tags` 仅文档级标签、不是库名） |
| `agent_list_scenarios` | 场景分类（取 `value`） |

### C. UI 意图层 — Agent 与会话（派发前端真实 handler）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `agent_ui_create` / `agent_ui_update` | 创建/更新 Agent（须先调各 `agent_list_*` 取真实可选集）。M2 起 `payload.projectIds` 写授权工程（缺省=不动 / `[]`=清空 / 非空=只授权这几个），`runMode`、`serverIds` 也进了载荷校验白名单（原先不校验类型） | `payload`(AgentUpsertInput) |
| `agent_ui_delete` / `agent_ui_get` / `agent_ui_list` | 删除/查询/列出 Agent | `id` / 无 |
| `agent_session_create` | 新建会话（=对话页「新建对话」） | `payload={agentIdentifier, sessionName?, projectId?}` |
| `agent_round_create` | 追加一轮（=对话页「发送」） | `payload={sessionId, llmCode?, roundIndex, userQuestion?, startTime?}` |
| `agent_round_update` | 回填一轮结果到 UI | `payload={roundId, patch?}` |
| `agent_session_update` | 更新会话状态（置 COMPLETED/ERROR） | `payload={id, patch?}` |
| `agent_session_list` / `agent_session_get` / `agent_round_list` | 列会话/查会话/列轮次 | `agentIdentifier` / `id` / `sessionId` |

### D. UI 意图层 — 本地插件模块（百宝箱 → 插件）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `plugin_list` | 列全部插件（FaaS） | `scenario?` |
| `plugin_get` | 按 id 查插件（含脚本） | `id` |
| `plugin_upsert` | **编写/增/改**插件（id 空=新建） | `name`/`identifier`/`description`/`runtime`(`python`\|`bun`)/`scriptContent`/`parametersSchema` + `dependencies?`/`sampleParams?`/`timeoutSec?`/`scenario?` |
| `plugin_delete` | 真实删除插件（级联清 ref） | `id` |
| `plugin_set_enabled` | 启用/禁用 | `id` / `enabled` |
| `plugin_test` | 端到端试跑（沙箱执行） | `pluginId` / `params?` |
| `plugin_extract_meta` | 从头注释解析元数据（不落库） | `runtime` / `script` |
| `plugin_list_run_logs` | 列执行日志 | `pluginId` / `limit?` |

> ⚠️ 插件 runtime **只有 `python` 与 `bun`**（TypeScript），**没有 `node`**。用户说的「Node」对应 `bun`。
> 脚本范式见本 skill 的 `scripts/` 目录（`plugin.python.template.py` / `plugin.bun.template.ts`）。

### E. UI 意图层 — 知识库模块
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `kb_list` | 列全部知识库 | `scenarioFilter?` |
| `kb_get` | 按 id 查知识库（含 path） | `id` |
| `kb_create` | 新建知识库（建目录+写行+扫资产） | `identifier`/`name`/`description?`/`logo?`/`scenario?` |
| `kb_update` | 编辑元数据（identifier 变则改名目录） | `id`/`identifier?`/`name`/`description?`/`logo?`/`scenario?` |
| `kb_delete` | 删除知识库（级联清向量段+目录） | `id` |
| `kb_list_assets` | 列资产 | `kbId` |
| `kb_add_file` | 新增文本文件 + 触发增量索引 | `kbId`/`relPath`/`content` |
| `kb_import_file` | 导入二进制文件（base64）+ 触发索引 | `kbId`/`relPath`/`base64` |
| `kb_create_folder` | 建文件夹（仅落盘） | `kbId`/`relPath` |
| `kb_remove_file` | 移除文件/目录（删盘+清库+删向量段） | `kbId`/`relPath` |
| `kb_rebuild_index` | 全量重建索引（异步，进度走事件） | `kbId` |
| `kb_add_tag` | **打标签·增**：给资产追加标签（幂等，已存在忽略） | `kbId`/`assetId`/`tag` |
| `kb_remove_tag` | **打标签·删**：从资产移除标签 | `kbId`/`assetId`/`tag` |
| `kb_rename_tag` | **打标签·改**：资产内标签改名（保序） | `kbId`/`assetId`/`from`/`to` |
| `kb_get_tags` | **打标签·查**：读取资产当前全部标签（Agent 判读/检索用） | `kbId`/`assetId` |

> 索引机制：`kb_chunks` 为 LanceDB 向量表，真实 chunk id 格式 = `{asset_id}#{chunk_index}`
> （`knowledge.rs` 构造，非设计文档所述 `kb_id/...`）。移除文件按 `kb_id='..' AND asset_id='..'` 删段；
> 重建索引逐资产 force 重切重嵌。

### F. UI 意图层 — 记忆宫殿模块（设置 → 记忆宫殿）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `memory_list` | 列记忆（全局视图） | `agentId?`/`category?`/`query?` |
| `memory_heatmap` | 按日召回热力图 | `agentId?` |
| `memory_anchor` | **锚定/编写**记忆（UPSERT） | `key`/`content`/`category?`(`default 'other'`)/`agentId?`/`sessionId?`/`anchored?` |
| `memory_update` | 编辑记忆（仅更新非空字段） | `id`/`key?`/`content?`/`category?` |
| `memory_delete` | 删除记忆（级联清事件+向量） | `id` |
| `memory_recall` | 手动召回 +1 | `id` |
| `memory_list_candidates` | 列蒸馏候选（pending） | 无 |
| `memory_confirm_candidate` | 采纳候选（转记忆） | `id` |
| `memory_reject_candidate` | 忽略候选 | `id` |

> ⚠️ `agent_memories.category` SQL 默认 `'general'`，但 Rust/前端枚举是 `'other'`。写入务必显式传
> `category`（如 `'other'`），不要依赖默认值，否则存量数据会出现枚举外的 `'general'`。
> 记忆宫殿即 `agent_memories` 表的用户管理台（与 `.wd_mem` 工程记忆是两套存储）。

### G. UI 意图层 — 技能中心模块（设置 → 技能中心 / skill-hub）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `skill_list` | **枚举全部技能**（本模块唯一枚举入口，无入参），返回 `{count, rows}`。发现已有技能后再用 `skill_get` / `skill_list_files` 深入；其余模块均有 `*_list`，本工具补齐前技能模块缺失此能力 | 无 |
| `skill_get` | 按 id 查单个技能（含 `skillMarkdown` 正文与 `path`） | `id` |
| `skill_upsert` | **创建/编辑**技能并落盘（SKILL.md + 脚本 + 资源）：`skill` 必填 `identifier`/`name`；可选 `scripts:[{name,language,content}]`、`resources:[{name,dir,base64}]`（dir 为空=根目录）。落盘先行再入库，与 skill-hub 页面完全一致 | `skill` / `scripts?` / `resources?` |
| `skill_delete` | **真实删除**技能（删库行 + 删磁盘目录），不可逆 | `id` |
| `skill_set_status` | 启用/禁用（卡片右上角 Switch；`status`: 1 启用 / 0 禁用） | `id` / `status` |
| `skill_list_files` | 列技能目录下文件树（目录优先、同名排序） | `identifier` / `skillPath?` |
| `skill_read_file` | 读技能目录下某文件，返回 `base64` | `identifier` / `relPath` / `skillPath?` |
| `skill_write_file` | 覆盖写入技能目录下某**文本**文件 | `identifier` / `relPath` / `content` / `skillPath?` |
| `skill_export` | 把技能目录打包为 ZIP，返回 `base64`（导出/备份） | `identifier` / `skillPath?` |
| `skill_import` | **导入**技能并落盘+入库：`identifier`/`name` 必填；可选 `description`/`scenario`/`tags`/`skillMarkdown`/`zipBase64`/`files:[{relPath,base64}]`（与导入弹窗同款：SKILL.md→`skillMarkdown`，`logo.*`→根目录；`instruction` 保持为空、不与 SKILL.md 混用） | `identifier` / `name` / `zipBase64?` / `files?` |

> ⚠️ **`instruction` 与 `skillMarkdown` 是两个独立字段**：`skillMarkdown` 落盘为 `<identifier>/SKILL.md`；
> `instruction` 仅入库、不写文件、可选。导入/编写时请分别维护，不要用 SKILL.md 内容去填 `instruction`。
> ⚠️ 本模块与插件/KB/记忆同源走「UI 意图层」：`skill_*` 经 `mcp:intent` 派发到 `mcpBridge` 的 `skill:*` 分支，
> 复用 `src/core/mapper/skill-mapper.ts` + `src/core/file/skillFs.ts` 真实 handler，副作用与在 skill-hub 界面操作完全一致、可抽查。

### H. 服务器托管层（Rust 直调 host::commands，Rust 直写 agent_server_ref）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `server_host_list` | **枚举全部服务器档案**（本模块枚举入口），返回名称/地址/端口/登录用户/认证指纹/路径白黑名单/提权策略/自动模式；凭证只回 `hint` 永不回明文 | 无 |
| `server_host_get` | 按 id 查单个档案 | `id` |
| `server_host_save` | **新增/编辑**档案（upsert）：`id`(srv_ 前缀)/`name`/`host`/`user` 必填；`pathAllow`/`pathDeny` 远端黑白名单；`sudoMode(none|sudo_cmd|sudo_full)`/`sudoUser`；`hostAutoMode(strict|balanced|auto)`；`l3Policy(reject|single_shot)`。⚠️ **凭证红线：本通道不收 `secret`/`keyPassphrase`**（传入即报错）——凭证录入/改密只能在 App「百宝箱→服务器」UI 进行；编辑省略 secret=保留原凭证 | `id` / `name` / `host` / `user` / 其余可选（无凭证字段） |
| `server_host_delete` | **真实删除**档案 + 凭证密文 + 绑定引用（级联），不可逆 | `id` |
| `server_host_test_connection` | russh 真实 SSH 握手 + 认证 + `whoami/uname/$HOME` 三连，返回 `{ok, loginUser, osHint, home, latencyMs, error}`。凭证仅用已存密文（不收凭证明文） | 同 save 结构（无凭证字段） |
| `agent_server_bind` | **绑定**服务器到智能体（agent_server_ref 先删后插，`serverIds[0]` = primary/默认 Host；空数组=全部解绑）。绑定后该 Agent 注册 12 个 `host__*` 工具（走 HostAuthz 独立授权域） | `agentId` / `serverIds[]` |

> ⚠️ 本层是 **Rust 直调**（非 UI 意图）：直接复用 Tauri 命令层 `host::commands` 与 DB 写入，副作用与 ServerHub 界面操作同源。
> Agent 侧的 `host__*` 工具（12 个）是 **Agent 注册表工具**（同 `native__*`），不在 MCP 契约面——通过 `agent_run_task` 驱动 Agent 实跑验证（见流程 6）。

---

### I. 小分队工具族（Rust 直调 squad_orchestrator，S3 批次3 落地）
| 工具 | 作用 | 关键入参 |
|---|---|---|
| `squad_list` / `squad_get` | 列编队（含 member_count）/ 查编队（成员/工具面/策略） | `squadId`（内部 id 或 unique_id） |
| `squad_run` | 触发协作：contract 直达波次（跳过主管规划与 L1）；wait=false 预生成 sessionId 立即返回 | `squadId` / `prompt?`(覆盖 schedule_prompt) / `contract?`=[{title,assignee,instruction?,dependsOn?,expectedArtifacts?}] / `wait?` |
| `squad_get_session` / `squad_list_rounds` | 查会话（status/board_json/contract_json/pack_json）/ 列轮次（kind=plan/subtask/handoff/checkpoint/system/inject/summary/metrics/delivery） | `sessionId` 或 `squadId`(取最新)，`limit?` |
| `squad_submit_decision` | 三门禁决议：plan(approve/reject) / checkpoint(continue/rework) / delivery(approve/reject) | `gate` / `decision` / `sessionId` |
| `squad_cancel` / `squad_pause` / `squad_resume` | 取消（穿线+注册表）/ 暂停（波次边界挂起）/ 续跑（带 sessionId=跨进程重入恢复） | `squadId` / `sessionId?`(resume 显式重入) |
| `squad_talk_to_task` / `squad_inject_to_task` | 等待中预嘱(pre_talk) / 运行中打断(soft/hard)；无人值守（schedule/api）会话三路统一拒绝 | `taskId` / `content` / `mode?` / `sessionId` |
| `squad_broadcast_note` | 团队广播（board 决策卡+广播轮；同样受无人值守拒绝约束） | `note` / `sessionId` |
| `squad_export_pack` / `squad_anchor_memory` | 导出交付包（pack JSON+Markdown）/ 锚定小分队记忆（专属表 agent_squad_memory，协作时经 load_squad_memory_block 注入） | `sessionId` / `squadId`+`key`+`content`+`category?` |

> ⚠️ 契约要点：board_json.tasks 键=任务 id（t1/t2…），title/assignee/status 是字段值；squad_run 默认
> wait=true 会阻塞至终态——无人值守驱动一律 `wait:false` + `squad_get_session` 轮询。checkpoint 挂起
> **不改 status**（恒 running），观测信号=最新轮 kind='checkpoint'。

## 小分队验收回归与发布门禁（squad_eval_harness，§10）

`scripts/squad_eval_harness.mjs`——17 用例回归（编排并行/DAG/群聊/门禁/失败/取消/交付包/记忆/交接/打断/预嘱/像素/预算/锁/无人值守/信封/续跑幂等），夹具=正式生态 4 套编队（可临时改成员 Agent 配置，自动还原）：

```bash
node --experimental-sqlite .workspace/.sys_tool/workduo-mcp/scripts/squad_eval_harness.mjs env          # 环境自检
node --experimental-sqlite .workspace/.sys_tool/workduo-mcp/scripts/squad_eval_harness.mjs run [--cases S-ORCH-1,S-PIPE-1]
node --experimental-sqlite .workspace/.sys_tool/workduo-mcp/scripts/squad_eval_harness.mjs gate --out .workspace/.eval-results/squad-20260929-final
npm run squad:eval   # 同 run
npm run squad:gate   # 同 gate
```

证据落 `.workspace/.eval-results/squad-<stamp>/`（每用例一 JSON：caseId/status/autoPass/asserts）；`release_gate.mjs`
第②b 步读 squad 证据目录的 gate.json（--squad-dir 指定，缺目录 SKIP 不阻断，版本归档含 squad_gate.json）。
断言纪律：扫 board_json/rounds.kind/inject.status/handoff 表/盘面产物等结构化证据，不 grep 转录全文。

## 各模块 UI 级流程

### 流程 1：Agent 对话驱动（结果可抽查）
1. `agent_ui_list` → 取目标 Agent 的 `identifier`（给 session_create）与 `id`（给 run_task）。
2. `agent_session_create` `{agentIdentifier, sessionName?}` → 取 `session.id`。
3. `agent_round_create` `{sessionId, roundIndex:0, userQuestion:"..."}` → 取 `round.id`。
4. `agent_run_task` `{agentId:<id 主键>, prompt, sessionId, roundId, workspace}` → `{run_id}`。`workspace` 传**真实目录绝对路径**即把 Agent 绑定到该工作空间（不传则自由对话沙盒）。
5. `agent_wait_for_state` `{run_id, timeout_ms:120000}`（`agent_wait_task` 只认终态与审批挂起，覆盖不到门禁切换）。
6. `agent_get_run_trace` `{run_id}` → 返回 `{"run_id":..., "trace":{events,thinking,reply,counts}}`（**先剥 `trace` 层**再取字段）；查 `trace.events` 有无 `native__kb_search`、`trace.reply` 是否非空。#8 per-run 后**必须传 `run_id`**，否则取空桶。
7. `agent_round_update` `{roundId, patch:{assistantAnswer, thinkingContent, ...}}`（不回填则 UI 历史看不到正文）。
8. `agent_session_update` `{id, patch:{status:"COMPLETED"}}`。
9. `agent_session_get` / `agent_round_list` 核对持久化。

### 流程 1.1：挂起与放行（HITL，外部 Agent 自主应答）
> **门禁策略（`planAutoApproveMode`，装配 Agent 时显式指定）**：`'always'`=每次计划都人工确认（默认，最严格）｜`'sensitive'`=仅含敏感操作的计划需确认｜`'never'`=计划自动放行、全自动执行（**外部无人值守驱动推荐**——否则每轮复合任务都会卡计划门禁）。注意：计划门禁只是三层挂起之一，选 `never` 后高危工具审批与恢复门禁仍独立生效。
触发条件：`agent_wait_task` 返回 `interrupted=true` 且 `waitingApproval=true`，或 `agent_get_status` 出现 `pending`/`recoveryWaiting`（任务卡在高危工具审批、计划门禁或恢复门禁）。此时**不要重试 run_task**，而是按 `pending.kind` 应答：
1. 读 `pending`：`{kind:"tool", request:{approvalId, toolName, description, args, kind, hint}}`、`{kind:"plan", goal, stepCount}` 或 `{kind:"recovery", request:{step, title, reason, summary, tier, …}}`。
2. 高危工具审批（kind=tool）→ `agent_submit_approval` `{approvalId, decision}`（`approve`/`skip`/`takeover`，takeover 带 `guidance`；同信号想免重复询问可加 `remember:true`+`grantKey`）。
3. 计划门禁（kind=plan）→ `agent_submit_plan_decision` `{decision}`（`approve`/`reject`/`revise`，revise 带 `guidance`）。
4. 恢复门禁（kind=recovery，`recoveryWaiting=true`）→ `agent_submit_recovery_decision` `{decision}`（`retry`/`skip`/`takeover`/`change-approach`，takeover 与 change-approach 带 `guidance`；reason 已含失败摘要，判断不了就 `skip` 让流水线继续）。
5. 应答后再次 `agent_wait_for_state`（推荐）或 `agent_get_status` 继续等，直到 `status` 进终态（`succeeded`/`partial`/`blocked`/`failed`/`cancelled`）（同一挂起可能多次出现：每步都可能触发）。
6. 卡死/想中止 → `agent_cancel_task` `{agentId}`。
> 说明：MCP 决策与前端弹窗**同源**（同一 Hub），UI 点「允许/跳过」和外部 Agent 调 `agent_submit_*` 效果一致、幂等。恢复门禁在 `get_status` 以 `recoveryWaiting=true` + `pending.kind='recovery'` 透出（2026-09-22 起支持）。

#### 2026-12-02 起挂起语义有四处变化（外部驱动必读）

1. **要不要点头改由 `runMode` 决定，不再由 `planAutoApproveMode` 决定。** 判据收在
   `src-tauri/src/agent/hitl/gate.rs`，两步：`decide(模式 × 工具副作用档位)` 判**能力**，
   `escalate(目标路径)` 判**现场位置**（越出 workspace 根，或命中受保护路径表
   `.env` / CI 配置 / lockfile / 系统目录）。
   `planAutoApproveMode` 如今只剩失败轴（`never`=步骤失败自动接管重试，其余=停下来等决策），
   计划关键词词表已删除。**无人值守驱动请装配 `runMode:'workspace_auto'` 或 `'full_access'`，
   不要再用 `planAutoApproveMode:'never'` 当免审批开关**——它已经不管这件事了。
   `full_access` 恒不升档（连 `.env` 也不弹卡），代价是那档真的全放行。
2. **两道挂起都有上限了**，`interrupted=true` 不再必然意味着"必须有人应答才能继续"：
   审批卡 300s（单 Agent）/ 900s（成员）到点**按拒绝处理并终止本步骤**（不重试同一工具）；
   恢复卡 900s 到点**按跳过处理**。两条都会在降级清单里写各自专属的原因。
3. **终态多一档**：`status='partial'` + `ended_reason='completed_with_skips'`。
   `agent_run.error` 是降级原因**清单**，可能同时含"未获人工决策（等待人工决策超时）"
   与"步骤 N 失败后被跳过"两句话。只判 `done`/`error` 的旧脚本会把 partial 当成未知状态。
4. **`agent_get_status` 的必填项是 `run_id`**（文档此前写 `agentId`，实际 schema 要求
   `run_id`，传错直接参数校验失败）。另：`agent_get_run_trace` 在 2026-12-02 前**恒返回空桶**
   ——内层 `tokio::spawn` 不继承 task_local，轨迹全落进 `run_id=""`；已修复并加了回归锚单测。
   同期新增事件 `agent-run-started`（携带 `run_id`），以及落库表 `agent_run` /
   `agent_run_asset_pin`（能力快照，digest 为 SHA-256 前 16 位）。

#### 2026-12-03 起（M1 三项收口，外部驱动必读）

1. **步骤终态由工具提交**：流水线只认 `native__submit_step_result`（`done`/`blocked`/`failed`
   加 `evidence`，done 必须带可核验证据）。模型只用文字说"做完了"而没提交 → 该步记
   `未提交步骤终态（native__submit_step_result）…`，整轮落 `partial`。它是引擎内部工具，
   **不在 `tools/list` 里**（注册在 Agent 侧 `ToolRegistry`，MCP 工具数因此没变），
   驱动方调不到它；只需要知道 **`partial` 现在有第三个来源："没提交"，不是"被拒"**。
2. **取消与跳过分家**：`agent_cancel_task` 唤醒挂起审批给的是 `Cancelled`，不再是
   "用户选了跳过这一步"。真机核对：挂审批卡时点停止 → 台账
   `cancelled` / `user_cancel` / `error=NULL`，且**不再弹恢复卡**；
   而 `decision:'skip'` 仍记 `…未获授权，本步骤已跳过` 并进降级清单（→ `partial`）。
3. **自动跳过也记账**：`planAutoApproveMode:'never'` 下步骤重试耗尽会被自动跳过，
   过去这两条分支不写降级原因，于是"每一步都没干成"的运行仍记 `succeeded/done`
   ——无人值守恰恰推荐 `never`，等于台账在最没人盯的时刻说谎。现已补齐。
4. **四档 `runMode` 的真实行为**（`gate.rs::decide` 矩阵，四档均已真机验）：

| runMode | Read | WorkspaceWrite | OutsideWrite | External/Unknown | escalate(现场升档) |
|---|---|---|---|---|---|
| `plan_only` 只读规划 | 执行 | 拒绝 | 拒绝 | 拒绝 | 不必升（已经全拒） |
| `controlled` 受控执行（缺省） | 执行 | 执行 | 问人 | 问人 | 问人 |
| `workspace_auto` 工作区自治 | 执行 | 执行 | 执行 | 问人 | 问人 |
| `full_access` 完全权限 | 执行 | 执行 | 执行 | 执行 | **恒不升档** |

   另有一层**意图收紧**：分类器判定 `requires_approval` 或高风险时，比 controlled 更宽的档
   会被收紧成 controlled（`runtime.rs`）。所以"给了 full_access 却仍弹卡"先去看日志
   `模式由 … 收紧为 controlled`，别直接怀疑门禁。

#### 2026-12-03 起（M2 定义层，外部驱动必读）

1. **角色钉的 `digest` 换形态了**：`agent_run_asset_pin` 里 `kind='role'` 那一行，
   过去是正文的 SHA-256 前 16 位，现在是人读的**版本号 `v3`**（其余 kind 仍是 16 位摘要）。
   按 `len==16` 校验 digest 的脚本会当场失效——判"定义变没变"请改读版本号，
   要正文去 `agent_definition_revision`（见下条）。老账不回填，v42~v45 那些 run 记的还是摘要。
2. **角色定义可还原**：新表 `agent_definition_revision(agent_id, revision, definition, digest, source)`。
   起播建档时若定义相对最新版有变才落一行（草稿不落，反复跑同一版不累积）。
   `definition` 是四格聚合文档（身份 / 任务与产物 / 门禁 / 能力引用），
   取的是**落库列与绑定关系**，不是装配后的系统提示。运行时真源仍是 `agent_info` 平铺列，
   旧列一列未删（本轮双写，删列要用户点头）。
3. **`kind='rule'` 是新钉**：本次起播实际读到的规矩文件，
   `ref_id` 是路径（子目录 / 仓库层为相对工程根的斜杠路径），`ref_name` 是层名
   （**全局 / 仓库 / 子目录** 三种），`digest` 是正文摘要。没有它，"这轮到底吃了哪几份规矩"
   就只能靠猜。仓库层（`.wd_mem/knowledge/MEMORY.md`）也钉——它是 M2 收尾项补上的，
   因为实测撞到"假规矩写进 MEMORY.md 后下一轮照办且永不自纠"，不钉就追不到源头。
4. **三层指令**：全局层 `~/.workduo/rules.md`、仓库层 `.wd_mem/knowledge/MEMORY.md`（既有通道，未动）、
   子目录层为工程内嵌套的 `MEMORY.md`。冲突裁决 **子目录 > 仓库 > 全局**（追加 + 声明，不是文本替换）。
   装载发生在**起播那一刻**：驱动方改了规矩文件，必须起一轮新 run 才生效，
   正在跑的那轮不受影响（这是有意的，否则台账里的定义解释不了当轮行为）。
   有界：深度 ≤3、子目录文件 ≤8、单文件 ≤4000 字、总量 ≤12000 字，
   被挤掉的会在注入块末尾写"另有 N 份未注入"，不静默丢。
5. **`agent_run` 多了 `project_id`（v46）**：本次**实际绑定**的工程，取自会话行
   `agent_conversation_session.project_id`；未绑工程为 NULL，不回填猜测值。
   角色的授权清单是另一张表 `agent_project_ref`（1 角色 : N 工程），
   写它走 `agent_ui_update` 的 `payload.projectIds`：**缺省＝不动，空数组＝清空，非空＝只授权这几个**。
   越界**不拦**（真边界是 workspace/PathGuard，硬拦只会逼人先改定义才能干活），
   但清单非空且本次工程不在其中时，对话页会提示一句、台账照实记。
6. **上限 3 解除**：Rust 侧 `MAX_SKILLS` / `MAX_MCP_SERVERS` 已删（原先超出部分**静默截断**，
   挂 5 个技能运行时只用 3 个且无处可查）。MCP 工具总数 ≤10、插件 ≤10 两条不变。
7. **模型参数这条链路修好了**（方案 §2 #10）：`agent_info.llm_config` 现在逐键覆盖   `models.config`（假值 `0`/`false` 算"显式设过"）；投递前按 OpenAI 线协议改名
   （`maxTokens→max_tokens`、`topP→top_p`、`frequencyPenalty→frequency_penalty`、
   `presencePenalty→presence_penalty`，`stop` 逗号串转数组），
   非请求字段（`contextLength`/`visionDetail`/`supportedInputs`/`maxImages`）**不再发给网关**。
   判据：日志 `call_llm: 请求体预览` 里出现的是 `max_tokens` 而不是 `maxTokens`。
8. **T2 活体回路（v47）多了一个对外可见的终态原因**：`agent_run.ended_reason = health_failed`
   （终态 `status = failed`）。它的意思是"步骤都跑完了，但工程自己声明的构建/测试/lint 不绿"——
   **不是崩、不是取消、也不是"有步骤被跳过"**，驱动脚本按 `failed` 分类时要把这一档单独看。
   明细两处可查：`agent_run.error`（人读一句，带 `文件:行`）与新表 `agent_run_health`
   （逐条命令、退出码、超时、`failures_json` 里的 `{file,line,message}`，上限 40 条）。
   触发条件：`agent_project.health_checks` 非空。为空或 NULL 的工程 **一条命令都不跑**，
   终态与 T2 之前完全一致（`succeeded/done`），所以老脚本零影响。
   命令是用户在工程设置里显式写下的，因此执行时**不弹审批**；但越出工程根的路径
   （`..\` / 其它盘符 / UNC）会被与 `native__execute_command` 同一条边界规则拒跑并记为未通过
   （`exit_code=NULL`，summary 写明"命令越出工程边界，引擎拒跑"）。

#### 2026-12-04 起（T5-a 挂起态可见 + 提前收尾留材料，外部驱动必读）

1. **`status='awaiting_decision'` 从此真的有值了**（此前它只在常量表里声明，全仓没有产生方）。
   四类人工卡片在挂起期间都会把台账与 `agent_get_status` 翻成它：
   `tool`（高危操作审批）、`plan`（计划确认）、`recovery`（步骤失败处置）、
   `choice`（`ask_user_choice` 的方案选择）。kind 与 `pending.kind` 同一张词表，不是两套名字。
   **它是活的半终态**：既不是在干活，也没结束——`is_terminal_status` 不认它。
   驱动方正确的读法：看到 `awaiting_decision` 就去应答（`agent_submit_approval` /
   `agent_submit_plan_decision` / `agent_submit_recovery_decision`），别去重发任务。
   `agent_wait_for_state` 在"开始等人"与"收到决策"两个时刻都会以 `reason=state_changed` 立刻返回，
   不需要自己每 20 秒轮询状态。
2. **`blocked` 现在分两种死法**（`ended_reason` 细分，状态词没加档）：
   `blocked` + `orphaned` = 干活中被杀；`blocked` + `orphaned_awaiting` = **那张卡正等人点头时被杀**。
   续跑点因此不同：前者要重跑那一步，后者要先把那张卡重新显示/重新应答。
   按旧脚本只判 `status=='blocked'` 的仍然工作，只是分不清这两种——想分就判 `ended_reason`。
3. **取消、计划被拒、规划后即刻取消、实体图打不开——四种提前收尾都会回填轮次材料**：
   `raw_messages_json`（计划正本 + 每步真实状态与摘要 + 中止原因）、`plan_steps`、
   `assistant_answer`、`thinking_content`/`tool_calls_summary`（全部 if-empty 写，不覆盖前端那份）。
   🔴 **射程写死在这里**：接得住"哪一步做完了、产出是什么"，**接不住**"那一步里模型逐条说过什么"
   ——后者要 `run_subtask` 交出每步 messages，属 T5-c，本轮不假称有。
4. 以上三条各有机检，改坏了会红：`cargo test --lib` 的
   `agent::run::tests::killed_while_parked_and_killed_mid_step_converge_differently`（两个终态必须不等）、
   `every_decision_card_broadcast_parks_the_ledger`（新增一类卡却忘了 park）、
   `only_this_module_writes_the_parked_status`（状态词汇表必须仍是唯一源）、
   `agent::engine::runtime::tests::every_early_exit_backfills_round_context`（新增提前 return 分支必须补回填），
   以及本脚本第④项（描述漏挂起词汇即违例）。

#### 2026-12-04 起（B01 零交付原因码，外部驱动必读）

1. **`agent_run.ended_reason` 又多一档 `no_effective_change`**（终态 `status = failed`）。
   意思是"计划里有写类步骤，但这次运行**没有改动任何业务文件**"（引擎内部记忆区
   `.wd_mem/` 的文件不算交付）。**不是崩、不是取消、不是"有步骤被跳过"（那条仍是
   `completed_with_skips`），也不是 `health_failed`（那条是"改坏了"）**——这条是
   "压根没有可验的东西"。判成功的老脚本 `status=='succeeded'` 不受影响；把
   `failed` 一律归"运行异常"的脚本要为这一档单独留一行：它是**任务层面的失败**
   （模型没干活），不是引擎故障。
2. 伴随机制：只读勘查步（planner 标 `read_only` 的步骤）收口用 `state=recon`、
   不进完成度统计；同一子任务内第二次全文 `read_file` 返回「缓存命中」短标记、
   不占工具轮预算。超轮熔断文案在零改动时明写「本步没有产出任何文件改动」。
3. 机检：`pipeline.rs` 的 `zero_change_write_steps_yield_no_effective_change` /
   `circuit_breaker_summary_zero_change_never_claims_verified`、
   `memory.rs` 的 `read_only_step_cannot_close_as_done`、
   `native/fs.rs` 的 `repeated_full_read_within_step_is_free`。

#### 2026-12-04 起（T5-b 运行中追加引导，外部驱动必读）

1. **`agent_submit_guidance` 是"跑到一半再说一句"的唯一入口**（前端输入框运行中发送走的是同一条
   Rust 实现 `commands::enqueue_run_guidance`，只是 `source` 记 `ui` / `mcp` 不同）。
   判据是**这条运行还活着**，不是"有没有卡待决"——所以步骤正常执行中、或正卡在审批/计划/恢复门禁时都能发。
   🔴 别去复用 `agent_submit_recovery_decision` 的 `takeover` 顶替它：那条开头是
   `if !recovery.is_blocked() { return false }`（方案里的 P10），没受阻就必然早退。
2. **它是排队，不是打断**：这句话在**下一个工具轮边界**注入，正在执行的那一次工具调用跑完才轮到它
   （返回体 `effectiveAt='next_tool_round'` 就是这个意思）。真机实测：30 秒的命令照常跑满、
   结果不被撕，插话晚 2 秒多才落进上下文。
3. **它对之后的每一步都算数**：每个步骤是独立的微 ReAct 上下文，只做当场注入的话，
   这句话会随它落进的那一步一起结束（第一版判据就是这么落空的）。所以现在除了当场那一次，
   这句话还会拼进**后续每个步骤**的 user 消息（上限 20 条，换一次运行清空）。
   它不进 system 段，所以 T4-a 那条"跨步骤前缀逐字节不变"的缓存判据不受影响。
4. **每一句都有下落**：入队即落 `agent_run_inject`（`queued`）→ 注入时 `delivered`（带
   `delivered_at`）→ 运行先到终点没赶上安全点则 `dropped`（`delivered_at` 留 NULL）。
   库外还可以看 `agent_get_run_trace` 里的 `agent-run-guidance` 事件（三段状态同一张词表）。
   被拒的（过长 / 2 秒内连发 / 空 / 没有运行）**不入表、不占窗口**，直接 Err。
5. 机检：`cargo test --lib` 的 `agent::engine::guidance::tests::*`（含"未绑定运行一律拒收"
   "被拒不占限流窗口""carried 随排空留存""两个终态各来自不同现场"）、
   `agent::engine::tool_round::tests::user_guidance_is_appended_only_after_the_tool_call_loop`
   （用户的话不得再插回 tool_calls 序列中间）、
   `agent::engine::runtime::tests::guidance_settles_reenter_the_run_scope`
   （后台回写必须重注 run 作用域，否则事件落进空 run 桶、trace 里查不到）、
   前端 `src/pages/agent-studio/chat/guidance.test.ts`（三处状态词同源）与
   `src/assets/sql/ddl-contract.test.ts` 的 v50 段（init/updater 两路同形 + 写读闭环）。

#### 2026-12-04 起（T5-c 断点续跑，外部驱动必读）

1. **先判后跑**：`agent_check_resume(run_id)` 是唯一的可续性判据（Rust `commands::prepare_resume`，
   前端运行记录页调的是同一个命令）。`agent_resume` 拒绝时返回的就是那句 `blockedDetail`——
   两边同一份判据，不存在"这里说能续、那里报不能续"。
2. **`blockedBy` 取值**（与 Rust `commands::resume_block` 同源，也是前端 `RESUME_BLOCK_LABELS` 的键）：
   `no_run`（台账查不到）/ `no_agent`（角色已删除）/ `not_interrupted`（那次是跑完的：
   `succeeded` | `partial` | `failed` 都没有断点）/ `still_active`（还在跑或正等人点头）/
   `no_session`（自由会话没有会话归属）/ `no_workspace`（没绑工作目录）/
   `no_graph`（那个工作目录的实体图打不开）/ `no_plan`（图里那份计划已不属于这次运行，
   被同会话后来的任务作废了——P5 的销毁性）/ `already_done`（每步都闭环）/
   `already_resumed`（已经被别的运行接过，`resumedBy` 给那条的 run_id）。
3. **续跑算新一次运行**：`agent_resume` 返回**新的** `run_id`，台账 `agent_run.resumed_from`
   记来源。要"这次比上次多干了什么"，就拿新 run 与旧 run 各查一次
   `agent_get_run_progress` / `agent_get_status`。并到一行会把 token、耗时、改动台账、
   快照全部串台，所以不做。
4. **续跑的射程**（这条最容易被说错）：接得住"哪一步做完、产出是什么"——已闭环步骤跳过执行，
   其摘要作为基底喂给未完成的步骤；**接不住"当时那张审批卡"**（卡片是内存 oneshot，结构上不可
   序列化），也**不接管正在跑的运行**（只接 `blocked` / `cancelled`）。
5. **每步的逐条消息看运行档案**：T5-c 起 `run_subtask` 把本步的完整报文交出来，落进
   `agent-subtask-transcript` 事件 → 终态归档到 `agent_run_trace`，用
   `agent_get_run_trace(run_id)` 读。刻意**不**并进 `agent_conversation_round.raw_messages_json`：
   那一列会被下一轮装配原样展开回 prompt（历史轮全量回带的实测代价是 5 轮 50K），
   复合轮次那一列仍是三条合成摘要——这是文档 previously 过度承诺、现在写明的那处（P6）。
6. 机检：`cargo test --lib` 的 `agent::engine::graph::tests::resume_source_*`
   （按 (session, run) 取计划；被后来任务作废的取不到）、
   `agent::commands::resume_tests::*`（原因词表自洽 / 续跑不得自己销毁恢复源 / `resumed_from`
   只有一个写方）、`host::authz::tests::grants_from_one_run_are_never_reused_by_another`
   （授权键跨运行不互认）、`agent::engine::round_compactor::tests::sweep_closes_foreign_rounds_*`
   （轮次收割按 `owner_pid`）、`agent::engine::pipeline::f014_tests::every_subtask_exit_carries_its_transcript`
   （13 条出口逐条对齐）、`src/assets/sql/ddl-contract.test.ts` 的 v51 段、
   前端 `src/pages/agent-studio/runs.test.ts` 的「断点续跑（T5-c）读侧口径」。

### 标准驱动循环（无人值守推荐形态）

```text
agent_ui_create(payload: runMode='workspace_auto', planAutoApproveMode='never',
                llmId + llmConfig 必填)            → agent.id
  → agent_run_task(agentId, prompt, workspace=绝对路径) → run_id
  → agent_wait_for_state(run_id, timeout_ms)      # 一次阻塞，别轮询 agent_get_status
      reason=state_changed → 读 detail.pending 应答（agent_submit_approval /
                             agent_submit_plan_decision / agent_submit_recovery_decision）→ 再 wait
      reason=terminal      → 核对 agent_get_status 的 status / endedReason / error
      reason=gone          → 内存与台账都查不到，别再等
  → agent_get_run_trace(run_id) 取 reply/thinking → agent_round_update 回填正文
  → 判成功：status=='succeeded' && endedReason=='done'；partial 不是成功；
     endedReason=='health_failed' 表示"跑完了但工程不活"（见上面 T2 第 8 条）。
```

`agent_wait_task` 只认终态与审批挂起，覆盖不到"门禁之间切换"，新驱动一律用
`agent_wait_for_state`。run 已不在内存注册表（App 重启过 / 别的进程跑的）时，
两个工具都会回读 `agent_run` 表并带 `source:'ledger'`——此时 `pending` 恒为 null，
**"查不到挂起"不等于"没有挂起"**。

### 流程 1.2：多模态与附件类用例（上下文传递验证，2026-09-26 补）
> `agent_run_task` 的 `attachments` 参数：`[{type, dataUrl, name, mime?, size?, content?}]`。
> 三类路由的传递语义不同，验收断言也不同：
>
> | type | 引擎行为 | 传递语义 | 第二问断言 |
> |---|---|---|---|
> | `image` | data URL 注入多模态 `image_url` 数组（需多模态模型） | 原文留在活跃轮 raw_messages_json；token 按固定 1200/图计（不随 base64 虚高） | `trace.reply` 能引用第一问对图的结论（指代不断链） |
> | `text` | 全文内联进 user 消息 | 同上（真体量计入 token，压缩保护窗管住） | 同上 |
> | `file` | base64 落盘 `workspace/.attachments/`，注入「路径 + 解析指引」提示 | base64 不进消息（零虚高）；路径随历史回放，模型可 `native__read_file` 重读 | 第二问能说出文件路径/重新解析文件 |
>
> **多轮指代用例模板（图片场景）**：
> 1. `agent_round_create` round 0 + `agent_run_task` prompt「识别图中说的是哪个国家」+ `attachments:[{type:"image",dataUrl:"data:image/png;base64,...",name:"map.png"}]` → 等终态 → 断言 `trace.reply` 含具体地名。
> 2. 同 session `agent_round_create` round 1 + `agent_run_task` prompt「@AnySearch 帮我搜索上面说的国家的详细信息」（**不带附件**）→ 等终态。
> 3. **核心断言**：`trace.reply` 不出现「请补充国家名称 / 我看不到你说的国家」类澄清反问——出现即上下文断链（曾因四层缺陷叠加实锤：装配 off-by-one 排除 round0 / base64 按文本算 token 触发过早压缩 / 意图与规划器无会话背景 / 背景缺助手结论，均已修复 99b8bae）。
> 4. DB 级证据（可选）：查 `agent_conversation_round` 两轮的 `assistant_answer` 均非空；`agent_conversation_session.summary_round_count=0`（保护窗内不压缩）。
>
> **已知坑**：附件测试**不要**把超大 base64 塞进 `prompt` 文本里（应走 `attachments` 参数）——曾实测 prompt 里带图 264K 字符把压缩摘要输入撑爆（白烧 18 万 tokens/18s，已剥离但仍是坏实践）。

### 流程 2：插件编写（百宝箱 → 插件）
1. 读本 skill `scripts/plugin.python.template.py` 或 `plugin.bun.template.ts`，复制并改写 `run(params)`。
2. （可选）`plugin_extract_meta` `{runtime, script}` 预览元数据。
3. `plugin_upsert` `{name, identifier, description, runtime('python'|'bun'), scriptContent, parametersSchema, dependencies?, timeoutSec?, scenario?}`。
4. `plugin_test` `{pluginId, params}` 端到端试跑，核对返回的 `result`/`stdout`/`exitCode`。
5. 绑定到 Agent：`agent_ui_update.payload.pluginIds=[<pluginId>]`（≤10）。
6. `plugin_list` / `plugin_get` 核对已落库（前端插件列表可直接抽查）。

### 流程 2.1：产物契约（xlsx / 图表类硬约定，2026-09-23 L2 实测补）
> 用户要 `.xlsx` / 走势图等**二进制产物**时：**禁止让 Agent 手写二进制**（L2 实测 A-M2 产物 0%）。
> 必须经 `plugin_upsert` 装配官方模板（或复用已绑定插件）→ `plugin_test` → Agent 调用生成：
> - **Excel**：`scripts/plugin.xlsx_writer.template.py`——入参 `{outPath, sheets: {sheetName: [["cell",...],...]}}`（支持 `{headers:[...], rows:[...]}` 形态）；
> - **图表 PNG**：`scripts/plugin.chart_png.template.py`——入参 `{outPath, kind:'line'|'bar'|'scatter', ys, xs?, title?, xLabel?, yLabel?}`（Agg 后端，无显示环境可用）。
>
> 硬约定：输出路径必须是 **workspace 相对路径**；文件名与用户要求**逐字一致**；缺依赖走 Runner exit 42 自愈（`dependencies` 头注释已声明 openpyxl / matplotlib）。

### 流程 3：知识库管理
1. `kb_create` `{identifier, name, description?, scenario?}` → 取 `kb.id`。
2. `kb_add_file` `{kbId, relPath:"docs/readme.md", content:"# ..."}` 或 `kb_import_file` `{kbId, relPath, base64}`。
3. 若需整库重嵌：`kb_rebuild_index` `{kbId}`（异步，进度走 `agent-kb-index-progress` 事件）。
4. `kb_list_assets` `{kbId}` 核对资产与 `indexedAt` 已填充。
5. 移除文件：`kb_remove_file` `{kbId, relPath}`（自动同步删向量段）。
6. **打标签（文档级，存 `knowledge_asset.meta_data.tags`）**：
   > 标签归属于**当前文档（资产）**——在 KB 详情页选中文档后打的标签只属于该文档，不是全库共享。
   > 因此 CRUD 必须带 `assetId`（目标文档的资产 id，经 `kb_list_assets` 取），与详情页「选中文件→标签面板」完全一致。
   - 先 `kb_list_assets` `{kbId}` 取目标资产 `id`。
   - 查：`kb_get_tags` `{kbId, assetId}` → `{assetId, tags}`（Agent 判读/检索某文件主题用；也可直接从 `kb_list_assets` 的 `metaData.tags` 读）。
   - 增：`kb_add_tag` `{kbId, assetId, tag}`（已存在幂等忽略，返回 `{ok,existed,tags}`）。
   - 改：`kb_rename_tag` `{kbId, assetId, from, to}`（文档内改名，保序）。
   - 删：`kb_remove_tag` `{kbId, assetId, tag}`（从 tags 过滤，返回 `{ok,removed,tags}`）。
7. `kb_list` / `kb_get` 核对（前端知识库详情页可直接抽查）。

### 流程 4：记忆宫殿管理（设置 → 记忆）
1. `memory_anchor` `{key, content, category?('other'), agentId?, sessionId?}` 新增/更新一条记忆。
2. `memory_list` / `memory_heatmap` 核对。
3. 蒸馏候选：`memory_list_candidates` → `memory_confirm_candidate` / `memory_reject_candidate`。
4. 召回演示：`memory_recall` `{id}`。

### 流程 5：技能中心管理（设置 → 技能中心）
0. **先发现**：`skill_list`（无入参）枚举全部技能，取 `rows[].identifier` / `id` 后再深入——`skill_get` 等都需要已知 id/identifier，没有列表入口时外部无法起步。
1. `skill_upsert` `{skill:{identifier,name,description?,scenario?,tags?,skillMarkdown?}, scripts?, resources?}` 新建/编辑技能（自动落盘 `<identifier>/SKILL.md` + 脚本 + 资源）。
2. 核对：`skill_get` `{id}` 看 `skillMarkdown` / `path`；`agent_list_skills` 看是否已进可选集（装配 Agent 时 `enabledSkillIds` 引用）。
3. 文件级微调：`skill_list_files` `{identifier}` 看结构 → `skill_read_file` `{identifier, relPath}` 取内容（base64）→ `skill_write_file` `{identifier, relPath, content}` 改后回写。
4. 启停：`skill_set_status` `{id, status:0|1}`（禁用后该技能不进引擎工具集）。
5. 导入/导出：`skill_import` `{identifier, name, zipBase64|files}` 从包导入；`skill_export` `{identifier}` 取 ZIP base64 备份。
6. 删除（红线，真实不可逆）：`skill_delete` `{id}`（删库行 + 删磁盘目录）；必须显式传 `id`，不批量/静默删。

### 流程 6：服务器托管验证（录机 → 绑定 → 实跑 host__* → 审批自答）
0. **先发现**：`server_host_list` 看已有档案；没有则请**用户在 UI「百宝箱→服务器」录入**（MCP 通道不收凭证明文，`server_host_save` 传 secret 即报错）→ `server_host_test_connection` 确认 `{ok:true}`（loginUser/osHint/home/latencyMs，仅用已存凭证）。
1. **绑定**：`agent_list` 选目标 Agent（或 `agent_ui_create` 自助建无人值守测试 Agent：isActive/autoToolExecMode 宽松 + planAutoApproveMode=never）→ `agent_server_bind` `{agentId, serverIds:[...]}`（第一个为默认 Host）。
2. **实跑**：`agent_run_task` `{agentId, prompt}`（明确指示远程操作，如「连接服务器查看 /var/www 目录并上传 xxx」）→ `agent_wait_task` 等终态；`agent_get_run_trace` 核对 `host__*` 工具调用链与 HostAuthz 决策。
3. **审批自答（HITL）**：`agent_wait_task` 带 `interrupted=true` 返回时，`agent_get_status` 取 `pending.request`（host 域含 `hostMeta`：主机/身份/操作/风险级别）→ `agent_submit_approval` `{approvalId, decision:'approve'|'skip', remember}` 提交（host 域 remember 写 host_grant 分表，仅本任务内有效，run 结束强制过期）。
4. **验证清单**：①连接/状态 ②exec（含 as_user 提权与超时）③SFTP 上传/下载/目录树 ④同信号「记住」后免弹 ⑤run 结束后 host_grant 清空（再次同操作重新弹卡）⑥L3 命令按 `l3Policy` 拒绝或单次批准 ⑦`server_host_delete` 后绑定与工具注销。
5. **红线**：生产服务器操作一律先与用户确认范围；`pathAllow` 建议白名单最小化；**凭证不落聊天记录**——MCP 通道已硬性不收 `secret`/`keyPassphrase`（save/test_connection 传入即报错），录入/改密唯一入口是 App UI。

---

## 外部 Agent 如何自助驱动（生态迭代）

本工具面的设计目标之一：**让外部 Agent 也能像人类一样 UI 级驱动 WorkDuo，实现生态自助迭代**。
建议顺序：

1. **先看清可选集**：调模块发现层（`agent_list_*` / `plugin_list` / `kb_list` / `memory_list`）
   读取 workduo.db 真实状态——这是「看到能做什么、有哪些可选值」的唯一权威来源。
2. **按需选用或自助准备**：
   - 装配智能体 → 走流程 1 的 `agent_ui_create`（先 list 再组装 `payload`）。
   - 需要新能力 → 用 `plugin_upsert` 编写插件（参考 `scripts/` 范式），再绑到 Agent。
   - 需要知识 → 用 `kb_*` 建库/导文件/重建索引，再绑到 Agent 获得 `native__kb_search`。
   - 需要长期记忆 → 用 `memory_anchor` 沉淀。
3. **操作后必回填验证**：每次写操作后，重新调用对应的 list/get 工具核对变更已落到同一张表
   （即 UI 读取的表），确保**留痕可抽查**。例如 `plugin_upsert` 后 `plugin_get` 确认、`kb_add_file`
   后 `kb_list_assets` 确认 `indexedAt` 非空。
4. **删除的纪律（红线）**：`plugin_delete` / `kb_delete` / `memory_delete` 都是**真实不可逆删除**。
   - 必须**显式传入 id**，绝不批量/静默删除。
   - 示例数据清理请**故意、显式**地进行，以便人工抽查留痕；不允许「随意删除示例数据」。
   - 不确定时优先用「新增一条带 `demo_` 前缀的标记数据 + 事后再显式删」的方式，而非就地覆盖/抹除。

---

## 前端日志透传（前端操作统一留存到后端日志）

WorkDuo 的知识库等模块大量逻辑在**前端 TS** 完成（kbFs 落盘、索引钩子、mapper 聚合）。为让后端排错时也能看到前端链路，
新增**前端 → 后端日志透传**：

- Rust 命令 `logging::log_frontend(level, module, message)`（`src-tauri/src/logging.rs`）把前端日志以与 `tracing`
  **完全一致**的格式落同一份每日滚动文件：
  `[时间][模块][fe][web:0]-LEVEL-内容`
  因此 `agent_get_run_logs` 的 `since_ts` / `level` 过滤对前端日志同样生效。
- 前端桥 `src/core/logBridge.ts` 暴露 `fe.info/warn/error/debug(module, msg)`，内部 `invoke('log_frontend', …)`，
  **fire-and-forget（失败静默，绝不影响业务）**。
- 已埋点模块：`kbFs`（写/删/扫）、`kb-index`（sync/remove 触发点）、`knowledge-mapper`（create/delete/syncAssets）、
  `mcpBridge`（`kb:*` 意图入口）；前端日志的模块字段形如 `kbFs` / `kb-index` / `kb` / `mcpBridge.kb`。

**用法**：跑完 UI 级操作后，调 `agent_get_run_logs`（或直接看 `workduo.log.YYYY-MM-DD`）即可一并看到 `[fe]` 前端行，
与 Rust 原生日志交叉比对定位「前端做了什么、Rust 侧索引是否跟上」。

## 标准驱动脚本

本 skill 的 `scripts/` 目录提供可循环利用的标准驱动（纯 Node 标准库，无需依赖，直连 `127.0.0.1:18755/mcp`）：

| 脚本 | 作用 |
|---|---|
| `agent_task_driver.mjs` | **标准驱动库**（ESM import 复用）：MCP 客户端 / 终态轮询 + 三类挂起自动应答（计划审批·工具审批·恢复门禁）/ 轨迹解包 `traceInner` / KB 事件提取 / 增量日志。**新驱动一律 import 本库，禁止复刻客户端逻辑** |
| `agent_e2e_audit.mjs` | **全模块四阶段评分审计**（100 分制：P1 发现 → P2 KB+插件装配 → P3 RAG 快路径/捷径/诊断 → P4 复合产物磁盘穿透 + 留痕一致性），报告写 cwd `e2e_audit_report.json` |
| `agent_intent_probe.mjs` | **意图探针**：KB 事实问答核验「SIMPLE_CHAT 快路径 + 检索命中」（`PROBE_KB_ID` 指定已索引 KB，exit 0 = PASS） |
| `tool_contract_probe.mjs` | **工具契约边界防御探针**（L2 pillar②）：轰「坏入参」断言快速结构化拒绝——缺必填 / 非法枚举(node) / 越界引用 / 空标识 / 未知审批 / 超大文本；含 `memory_anchor` 缺 category 漂移观测（已知坑#7，记 WARN）。exit 0=全拒绝 / 1=有违反(挂死或静默接受) / 2=含已知漂移 | `node tool_contract_probe.mjs`（**无需模型**，坏入参在校验层拒绝） |
| `kb_driver.mjs` | KB 全链路回归（create→add_file→rebuild→list_assets→logs） |
| `l2_eval_harness.mjs` | **L2 生态测评编排**（并发+故障注入+三维评分）：`env` / `run --cases A-M1,B-M1 [--concurrency N]` / `inject --fault F-1` / `score`。案例目录 A/B×M/H 覆盖爬取/ETL/全栈/MCP聚合器。工作空间默认 `E:/Codes/ABC/work-duo/eval-workspace/`。**run 预算（2026-09-23 已修复）**：默认 1800s + 预算前 30s 软窗口（停止发起新步骤、在途收尾）；超时终态 `error` + `error=run_budget_exhausted` + reply 含已产出文件表；取消为独立终态 `cancelled`。超时判据看终态与产物，不用「慢=死」 |
| **发布门禁** | `node l2_eval_harness.mjs gate [--out] [--faults-dir] [--faults F-1,F-4,...] [--min-done 90] [--min-artifacts 90] [--min-resolved 80] [--min-files 5]`——12+N 条断言、PASS/FAIL+退出码，挂 CI |

驱动约定（详见 `scripts/README.md`）：驱动只做参数编排与断言，**能力缺口回流 SKILL+MCP 层**；`agent_get_run_trace` 用 `traceInner()` 剥 `{"trace":…}` 层；无人值守装配 Agent 用 `runMode:'workspace_auto'`（放行命令与脚本，出网/远程仍要点）或 `runMode:'full_access'`（全放行只留痕）+ `planAutoApproveMode:'never'`（后者现在只管步骤失败自动接管重试）；`autoToolExecMode` 已无消费者，别再传；复合任务 `agent_run_task` 必须传 `workspace` 绝对路径。

### kb_driver 用法（在 skill 目录下执行）

```bash
node scripts/kb_driver.mjs
```

> 注意：UI 级工具（如 `kb_*` / `plugin_*` / `memory_*` / `agent_ui_*`）经 `dispatch_ui` 统一回包 **`{ok,data}` 信封**，
> 驱动解析时务必 `unwrap .data` 才是真实载荷（首版驱动曾因未拆 data 取不到 `kb_create` 的 `id`）。

## 沙箱守卫与环境开关（2026-09-24）

沙箱从「依赖隔离」升级为「**默认离线 + 文件有界的依赖隔离**」——运行用户脚本（run_python_sandbox / run_node_sandbox）时自动注入，依赖安装 / 环境管理通道不受影响：

- **网络默认关**：代理 env 指向 127.0.0.1:9（拦 requests/urllib/httpx/axios/fetch）+ Python `sitecustomize` 禁 socket（raw 层含 DNS）。脚本联网报 `RuntimeError: 沙箱默认离线…`
- **文件系统有界**：写/删/移/解压仅放行 **工作空间 + 系统临时目录**，越界 `PermissionError: 沙箱文件系统有界…`（Python sitecustomize / Bun --preload guard.js）
- **逃生开关**：`WD_SANDBOX_NET=on`（放行联网）/ `WD_SANDBOX_FS=off`（放行文件写入）——App 启动 env，需重启生效
- **LLM 限流**：`WD_LLM_RPM=<每分钟请求数>`（按模型计数，0/未设置=不限）
- **产物回滚**：每次 run_task 前自动快照工作空间业务文件（每 agent 留 5 份），`agent_snapshot_list` / `agent_snapshot_rollback` 按需回滚（回滚前自动安全快照）

## 已知坑与根因修复（改完需 `npm run tauri` 重新构建才生效）

1. **意图分类 100% 失准（SIMPLE_CHAT）**：`intent.rs::extract_content` 旧逻辑按 LLM envelope
   （`choices[0].message.content`）解析，但 `call_llm` 运行时返回**已归一化的 message 对象**（无 `choices`
   键）→ 取空 → 一律 SIMPLE_CHAT。**修复**：改读 `resp["content"]`。
2. **KB 从不检索**：`run_simple_chat` 传 `&[]` 空工具集 → `native__kb_search` 永不调用。**修复**
   （`runtime.rs`）：Agent 绑定 KB 且 intent==SIMPLE_CHAT 时强制 COMPOSITE_TASK + requires_tool/planning。
3. **HTTP 响应被截断**：早期手写 HTTP 在 body 前多写一行 `\r\n` → `Content-Length` 错 → 严格客户端截断。
   **修复**：严格单 `\r\n\r\n` 分隔。
4. **`agent_run_task` 入参命名**：Rust `RunAgentTaskInput` 是 `camelCase`，MCP schema 须暴露 `agentId`
   （非 `agent_id`）。
5. **`agentId` 取值**：`run_task_ex` 内部 `WHERE id = ?`，故 `agentId` 必须传**主键 `id`**（来自
   `agent_ui_list` 的 `id`），不是 `identifier`；而 `agent_session_create.agentIdentifier` 才是 `identifier`。
6. **插件 runtime 无 `node`**：只 `python`/`bun`；外部 Agent 设 `node` 会校验失败，TS 脚本用 `bun`。
7. **记忆 category 默认不一致**：SQL 默认 `'general'`，枚举是 `'other'`；`memory_anchor` 必须显式传 `category`。
8. **`kb_chunks.id` 真实格式** = `{asset_id}#{chunk_index}`（`knowledge.rs` 构造），与设计文档
   `kb_id/...` 描述不符；引用知识库内容时以此为准。
9. ~~squad_orchestrator envelope bug~~ **已修**（2026-09-27，4 处取文统一 `extract_llm_content`，由 squad_eval_harness S-ENV-1 回归钉住）。
10. **UI 级工具回包统一 `{ok,data}` 信封**：`kb_*` / `plugin_*` / `memory_*` / `agent_ui_*` 经 `dispatch_ui` 返回
   `{ok,data}`，驱动须 `unwrap .data`；引擎层工具（agent_run_task 等）直返原始结构，不套信封。
11. **前端日志已透传到后端**：`kbFs`/`kb-index`/`knowledge-mapper`/`mcpBridge(kb:*)` 的关键操作会经 `log_frontend`
   落到同一份 Rust 日志（`[时间][模块][fe][web:0]-LEVEL-内容`），`agent_get_run_logs` 可一并回看——排 KB 问题优先看
   这些 `[fe]` 行确认「前端写盘/触发索引」是否真发生。KB 驱动见 `scripts/kb_driver.mjs`。
12. **`agent_run_task.workspace` = 绑定工作空间**：传真实目录绝对路径即把 Agent 绑定到该工作空间（不传=自由对话沙盒）。外部工具按需在调用时带上即可。

## 集成核对清单

- [ ] `tools/list` 返回 102 个工具（前缀分布 agent 41 / kb 15 / squad 14 / skill 10 / memory 9 / plugin 8 / server 5，与正文分层一致；由 mcp-contract-check.mjs ① 自动比对源码注册数与前缀分布）。
- [ ] 端口 18755 有监听；外部编程工具已成功连上该 MCP Server。
- [ ] 绑定 KB 的 Agent 跑「kb_chunks 的 id 字段格式是什么？」→ trace events 出现 `native__kb_search`，reply 引用 KB。
- [ ] `plugin_upsert` 编写插件后 `plugin_test` 返回 `ok:true`；前端插件列表可见。
- [ ] `kb_create`+`kb_add_file`+`kb_rebuild_index` 后 `kb_list_assets` 的 `indexedAt` 非空。
- [ ] `memory_anchor` 后 `memory_list` 可见该记忆；`category` 为显式传入值。
- [ ] `skill_upsert` 后 `skill_get` 可见 `skillMarkdown` / `path`，`agent_list_skills` 已含该技能；技能磁盘目录生成 SKILL.md。
- [ ] `skill_import` 后 `skill_get` 可见导入的 `skillMarkdown` 与资源文件（经 `skill_list_files` 核对目录结构）。
- [ ] 所有写操作均可经对应 list/get 工具或 WorkDuo 界面抽查（留痕）。
