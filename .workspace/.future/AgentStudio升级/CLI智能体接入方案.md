# CLI 智能体接入方案（ACP 全量设计）

> - 创建日期：2026-12-04
> - 状态：**评审订版 v3.1（2026-12-07 19:3x）——三条设计问题已全部拍板（用户："§10 三条都按你默认拍板"），定稿可施工**。
>   定案内容：**D1 宿主代执行取"只开读 + 每次必问"** / **D2 MCP 控制面取"做最小面"** /
>   **D3 checkpoint 取"本期不做，认下代价"**。三条已从"待拍板"提升为正文约束，
>   散落在 §1.1 / §2 红线 7 / §4.3 / §4.5 / §4.7 / §6 / §8，**§10 降级为定案记录（含被放弃的选项与代价）**。
>   **v2 自称"已固化待施工"不成立**：12-06 对 T3 `effect-acp` 源码的评审核出 6 条会改设计结论的事实错，
>   v2 一条未订（本文最后提交 = `a0971e0`，12-05 13:12）；本轮又核出 8 处过期断言（见 §11）。
> - **本轮共五条拍板（A/B 在 19:1x，D1/D2/D3 在 19:3x）**：
>   **A｜内置提供商目录全部剔除，只做"本地自定义 ACP"**——§1.3 十行、§4.1 目录常量化、§5.2 卡片网格、
>   §6 S3 目录验收全部随之删除。理由除"10 条里 8 条未验证"外，本轮新增一条硬证据：
>   **本机 PATH 实测只有 `qoderclicn` 存在，其余 9 个命令（claude/codex/gemini/qwen/opencode/cursor-agent/grok/codebuddy）全未安装**
>   ——即 v2 的 S3 验收条款"Claude Code/Codex 至少各完成一次探测→登录→logged_in"在本机**物理上执行不了**。
>   **B｜CLI 子进程不切身份**：一律继承 WorkDuo 进程自身的登录账号与 HOME，本期不做 `runAs` / 多用户切换
>   （§4.4 写明界面怎么呈现，§2 红线 6 为约束；多人/多身份走多实例部署，**这属本方案的已知限制而非待办**，
>   与 §10-D3 无关）。
>   **D1/D2/D3** 见上一行与 §10 定案记录。
> - 排期落点（**12-07 更正，原记 B09 已作废**）：B09 号位已被 12-07 单按"未确定事项不入单"移出（连注记都不留），
>   本方案**不再占用历史批次号**，待用户发话另立新号；原写的硬前置 B07（API 直连阶段一）**已成立并收口**
>   （B07 `35b8b6f`、B08 `2cb9126`），不再是前置。
> - **DDL 号位更正（本轮实测）**：本文原按 `v53` 排迁移，**53 已被 API 直连 B08 占用**
>   （`updater.sql:911` v53 = `models.api_protocol`，`init.sql:5` = SCHEMA_VERSION 53）⇒ 本方案取 **v54**。
> - 评审锚点：T3 Code 仓库（`E:\Codes\ABC\t3code`，只读）——**注意：S1 的"与 T3 同款"论据有 4 条经不起核对，
>   已逐条标注，别再拿"同款"当免做理由**。
> - 关联文档：`AgentStudio升级方案-v1.md`、`API直连改造升级方案.md`（同一套智能体体系的"构建"侧，本文是"接入"侧）
> - 读者：先给用户看懂（是什么/为什么），再给 Coding Agent 施工（怎么做/怎么测）

---

## 0. 一句话摘要与定位

**同一套智能体体系，两种来源**：

- 【构建智能体】= 现有能力：编排流程（勾选 Skill/MCP/KB/插件）+ API 直连模型，能力长在 work-duo 里；
- 【接入智能体】= 本方案新增：把本地 CLI 智能体（Claude Code、Codex、Gemini CLI 等，经 ACP 协议驱动）接入为 work-duo 智能体，**能力长在 CLI 那边**（CLI 自己的系统提示、工具、权限、模型），work-duo 只负责：把 CLI 接进来（一键授权）、把它的对话/思考/工具调用/计划流式渲染进现有对话 UI、把审批请求转成现有审批卡、把 Token 用量透出展示。

**同表同链路**：CLI 智能体与现有智能体共用 `agent_info` 表、同一对话页、同一套 `agent-event` 事件契约——只是运行时引擎不同（`runtime_kind` 分流：LLM 引擎走 pipeline，CLI 引擎走 ACP 会话循环）。

---

## 1. 是什么：需求定义与现状

### 1.1 用户可见变化（产品范围）

1. **列表页按钮**（`src/pages/agent-studio/index.tsx:165-168`）：「新建智能体」更名「**构建智能体**」；右侧新增「**接入智能体**」按钮。
2. **接入向导**（新页面）——**v3 起无内置提供商目录，只有"本地自定义 ACP"一条路**：
   - **命令定义**：可执行文件 + 参数（逐行、禁 shell 展开）+ env（可标 sensitive）+ cwd（可选）；
     已接入的条目可在向导①列表里**复制成新条目**（这是砍掉内置目录后替代"预设"的唯一机制）；
   - **握手确认**：拉起进程跑一次 `initialize`，把 agent 广告的 `protocolVersion` / `authMethods` /
     `agentCapabilities` / `configOptions` 原样显示——**能力以本机握手实测为准，不写厂商清单**；
   - **一键授权**：**仅当 agent 广告了自管 authMethod 时可用**（走 ACP `authenticate`）；否则退化为
     "请在终端用该 CLI 自行登录，WorkDuo 以当前账号运行、复用其登录态"（见 §4.4）；
   - **模型/模式确认**：从握手拉到的 configOptions 里选默认模型与权限模式（这就是"用户只要确定使用 CLI 提供哪些模型"）；
   - **不参与编排**：接入的智能体跳过 Skill/MCP/KB/插件/服务器等全部编排步骤（能力在 CLI 侧配置）。
3. **对话体验**：同一个对话页。CLI 智能体的正文流、思考流、工具卡、计划、审批卡全部复用现有渲染；新增展示 **Token 使用情况**（上下文 tokens 与费用，来自 ACP `usage_update`）。
4. **列表混合展示**：CLI 智能体在现有列表中出现（带「CLI」徽标），可对话/编辑/删除；编辑时进入 CLI 版配置（非编排向导）。

**明确不在产品范围**（避免 Coding Agent 自行加戏）：
- **不做 checkpoint/恢复快照/会话回滚**——ACP agent 无法倒带自身对话，下一轮起新会话携带保留的历史。
  ✅ **D3 已拍板（12-07）：认下这个代价，本期不做**。
  ⚠️ 原依据"这跟 T3 一样"是**错的**——T3 的 ACP provider 实际开着宿主侧 git checkpoint
  （`provider-acp/src/server/adapter.ts:1046-1048` `checkpointing.appCanCheckpointFilesystem: true`）。
  **所以"不做 checkpoint"是本方案的自设范围**，代价是：CLI 会话造成的文件改动**没有快照、不能一键回滚**
  （构建侧智能体有），两者行为不一致，对用户要在界面上说清（运行档案页对 CLI 会话标注"无快照"）。
- **不做宿主侧文件写入（D1 已拍板）**：宿主只实现 `fs/read_text_file`，
  **`fs/write_text_file` 连能力位都不广告**（`initialize` 的 `clientCapabilities` 里不给 write），
  让 agent 从一开始就不发这个请求——比"收到再拒"更干净，且与 T3 的实际做法一致。
  ⇒ 改文件这件事只能由 CLI 自己完成（受 CLI 自身 mode 与其审批约束），work-duo 不代手写文件。
- **不做小分队编组**——⚠️ **订正（12-07 实测）**：小分队整个功能已被 T8/B04 删除（`updater.sql:887` v52 `DROP TABLE agent_squad_*`，
  `agent/squad/` 模块与 MCP `squad_*` 14 工具同批移除），**这条约束对象已不存在**，保留仅作历史记录。
- **不做 ACP Registry 站内搜索**。⚠️ **订正（12-06 核对）**：v2 说"T3 不做"也**不成立**——T3 运行时会从 CDN 拉
  `registry.json`（`AcpRegistrySupport.ts:53`），它没有硬编码目录。v3 既然连内置目录都砍了，这条更不需要"同款"背书：
  **本方案连"目录"这个概念都不做**，用户自己填命令。
- **在范围内**：agent 回报的 diff 完整渲染（§4.5，三种 patch 格式）、
  **terminal 托管（§4.3，按 D1 取"每次必问、不记住"）**、request_permission 的 question 型转 choice 卡。

### 1.2 现状盘点（结合代码的施工前提）

| 事实 | 位置 | 对本方案的意义 |
|---|---|---|
| 「新建智能体」按钮 | `index.tsx:165-168` → `navigate(agentNewPath)` | 改名点；新按钮复制此结构 |
| 向导 7 步固定流 | `wizard.tsx:38-46`（basic/model/mcp/skill/plugin/kb/server） | CLI 智能体**不走**这套；走新向导 |
| AgentInfo 结构 | `core.d.ts:207-238`；`init.sql:227-260` | 同表加列的挂载点；`llmId` 对 CLI agent 置空 |
| 运行入口 | `commands.rs:141-175` `run_agent_task`（per-agent 运行锁 → load_config → open_run 建档 → spawn） | CLI 复用同一入口与建档，零新增命令路径 |
| 旁路插入点 | `engine/runtime.rs:426` `classify_intent` 之前 | CLI 模式在意图分流前整体旁路（含省掉灰区 LLM 分类） |
| 事件契约 | `events.rs:512-563`（`agent-event`/`agent-awaiting-approval`/…）；`session/types.ts:296-312` | CLI 事件翻译进既有契约，前端渲染零新增事件名 |
| 审批链 | `hitl/approval.rs:21-68`（oneshot 挂起）→ `runtimeStore.ts:664-677` → `submit_approval_decision` | ACP `session/request_permission` 直接映射 |
| **stdio 真空区** | `agent/mod.rs:27`、`plugins/mcp_adapter.rs:3-5` 两处"刻意回避"注释 | 全仓无 stdio JSON-RPC 实现——本方案首要交付 |
| **sidecar stdin 不可靠** | `plugin_runner.rs:436-438` 实测教训 | **必须用 tokio 原生 `Command` 双管道**，禁用 tauri_plugin_shell 通道 |
| 杀树样板 | `script_cancel.rs:160-180`（Windows `taskkill /T /F`） | CLI 会 spawn 孙进程，杀树必须用这套 |
| raw 真源约束 | `round_compactor.rs:62-83,297-317`；`context.rs:422-445` | `raw_messages_json`（OpenAI ChatMessage 数组）是上下文重建真源，ACP transcript 必须适配落库 |
| JSON-RPC 语义已有 | `mcp.rs:141-243`（client 侧）、`mcp_server.rs:92-111`（server 侧 oneshot 回传） | 报文构造与异步应答模式可类比，载体从 HTTP 换 stdio |
| runMode 门禁 | `hitl/gate.rs:91-171` | 仅作用于 work-duo 自有工具面；CLI 内部权限不走 gate（见 §4.5 映射决策） |

> **12-07 复核这张表**：15 行锚点里 12 行原样成立（`plugin_runner.rs:436-438`、`script_cancel.rs:160-180`、
> `mcp.rs:141-243`、`round_compactor.rs:62-83`、`wizard.tsx:38-46`、`core.d.ts:207`、`approval.rs:21` 区、
> `agent/mod.rs:26` 等逐条 sed 实测），**这张表的精度远高于本文其他章**。只有三处小飘与两处路径歧义：
> ① `run_agent_task` 在 `commands.rs:139`（非 141）；② 旁路点在 `runtime.rs:432` 的 `classify_intent` 调用行前（非 426）；
> ③ 事件常量块在 `events.rs:534-561`（`EVT_AGENT_EVENT`/`EVT_APPROVAL`/…，非 512-563——512 处是另一个函数）；
> ④ **`mcp.rs` 与 `script_cancel.rs` 都在 `src-tauri/src/` 根**，不在 `agent/` 下——本文其余表格用裸文件名，
>    施工者按上表 `agent/...` 的写法找会扑空，路径要写全；
> ⑤ `gate.rs` 那行的结论**要加一条**：`hitl/` 现状比我 12-05 写这份表时更严——`commands.rs:1418` 起
>    "本任务内记住"**只对 host 域生效**（写 `host_grant` 独立表），且 `:1427` 明写
>    **L3 一律不写 host_grant（仅单次批准或拒绝，禁止记住）**。§4.5 原写的 `allow_always` 会话级白名单
>    与此正面冲突——**12-07 已按 D1 定案：白名单删除、宿主侧一律不记住**（见 §2 红线 7、§10-D1）。

### 1.3 ACP 协议与生态事实（2026-10 社区确认，实施时以 `npm view` 复核）

**协议生命周期**（newline-delimited JSON-RPC 2.0 over stdio）：

```
spawn（CLI 进程，stdin/stdout 双管道）
 → initialize（protocolVersion + clientCapabilities）→ agentCapabilities + authMethods
 → （auth required 时）authenticate(methodId)
 → session/new（cwd）→ sessionId + configOptions（模型/effort/mode 选择器）
 → session/prompt（用户消息）→ 流式 session/update 通知 → stopReason 终态
 → session/cancel（停止）
通知流：agent_message_chunk / agent_thought_chunk / tool_call / tool_call_update /
        plan / usage_update(used, size, cost?) / current_mode_update /
        available_commands_update / session_info_update
  ⚠️ usage_update 真实字段是 { used, size, cost? }（ACP v2 schema 实测，T3 effect-acp
     schema.gen.ts:6719），不是 contextTokens——**订正（12-06 核对）：v1 也有 usage_update**
     （`schema-v1.gen.ts:6586`），v2 原记"v1 无此通知"错；前端展示按 used/size 渲染，
     "v1 agent 无此通知 ⇒ 用量条隐藏"这条判据一并作废（§4.5 usage 行同步改）
反向请求：session/request_permission（宿主审批）、fs/read_text_file、fs/write_text_file、terminal/create
```

**内置预设数据源：v3 已整节删除（用户 12-07 拍板）**。原 12-04/12-05 版在此放了 10 行厂商表
（Claude Code / Codex / Gemini CLI / Qwen Code / OpenCode / Cursor / Grok Build / GLM / CodeBuddy / Qoder CLI CN，
含启动命令、登录命令、状态探测三列）。**删除理由（按证据强度排）**：

1. **本机装不上**：12-07 实测本机 PATH 只有 `qoderclicn` 一个存在，其余 9 个命令全无 ⇒ 该表无法在本机自证，
   而原 §6 S3 / §7.4 的验收条款（"Claude Code/Codex 至少各完成一次探测→登录→logged_in"）**物理上执行不了**；
2. **十条里两条有实测、八条是文档抄录**：仅 Qoder CLI CN（本机 1.1.104 握手通过）与 CodeBuddy
   （`--acp` flag 存在，**握手未验**）沾过真机；其余为"社区已确认的命令形态"，即无出处的二手断言；
3. **与本文自己的立场矛盾**：§2 红线与 §4.1 都写"拒绝含 shell 元字符的命令串""能力以握手实测为准"，
   却又让用户一进来就选一个**没验过**的预设——预设值本身就是这套纪律要防的东西。

**因此本方案的提供商面收敛为一件事**：把"本地自定义 ACP"做扎实（命令 + 参数 + env + cwd + 握手回显 + 条目复制），
**不预置任何厂商条目**。曾经实测过的入口形态**只作为施工笔记保留在附录 A**，
它是证据、**不是配置源**，代码里不许 import 它。

**授权立场**（v3 补两条）：**work-duo 不代管 OAuth token、不重放订阅凭证**——授权 = 让 CLI 自己完成登录，
凭证始终留在 CLI 自己的配置目录。并且：
- **不切身份**：CLI 子进程继承 WorkDuo 进程自身的账号与 HOME，本期不做 `runAs`／多用户／独立登录目录切换；
  一个 WorkDuo 实例 = 一份 OS 登录身份 = 这些 CLI 各自的登录态（与服务器侧"一个 Linux 用户 = 一个人 =
  一份 Agent CLI 身份"的既定模型同构，只是本方案不实现切换那一半）；
- **原写"与 T3/Caret 一致"这条限定掉一半**：T3 对 `env_var` 型 authMethod **确实代管密钥**
  （存自己的 secret 后端再注入子进程 env，`server/auth.ts:372-374`）；登录态也不是靠跑 status 命令，
  而是持久化 `{binding, authenticated}`（`server/authenticationState.ts:14-16`）。
  ⇒ **本方案的 `statusCmd` + 凭据文件探测是 work-duo 自创，不是抄 T3**，其可靠性只能自己实测承担。

### 1.3b 网关双协议实测（12-07 19:4x，**与 API 直连方案共用的事实**）

用用户提供的网关 key（base_url `https://api.apiget.store`、model `gpt-6.1-terra`）各打一发，
**判据事先定死、只跑一次**，结果直接改写了两个方案里已有的三条结论：

| 方言 | 请求 | 结果 |
|---|---|---|
| Anthropic | `POST /v1/messages` + `x-api-key` + `anthropic-version: 2023-06-01` | **HTTP 200 / 15.8s**，标准 Anthropic 报文：`type:"message"`、`content:[{type:"text"}]`、`stop_reason:"end_turn"`、`usage:{input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, claude_cache_creation_5_m_tokens, claude_cache_creation_1_h_tokens}` |
| OpenAI（对照组） | `POST /v1/chat/completions` + `Authorization: Bearer` | **HTTP 200 / 10.3s**，`choices[0].message`、`finish_reason:"stop"`、`usage:{prompt_tokens, completion_tokens}` |

1. **同一 key、同一 model 名，两种方言都通** ⇒ **推翻** API 直连方案 §8 的风险行
   （"聚合网关不认 `x-api-key`，Anthropic 分支仅用于直连厂商"）：网关两边都说，
   **Anthropic 分支在这台机器上可以真机验**，不必等 Anthropic 官方 key；也再次印证"provider 只是路由标签"。
2. **`cache_read_input_tokens` 网关会回、且回 `0`** ⇒ **推翻** API 直连方案 §5.8 的假设
   （"Anthropic 分支无 cache_control，天然落'网关未报'一格，无需改判据"）。按 `read_usage` 的 Option 纪律，
   回 0 得到的是 `Some(0)`，UI 显示的是 **0**、不是"网关未报"。
   **判据要改成三态**：没回该字段→"网关未报"；回 0→"网关报 0（未命中缓存）"；回 >0→数值。
   否则用户看到 0 会误读成"缓存坏了"，而看到"网关未报"又掩盖了真问题。
3. **首包延迟 10–16s 量级**：探针 `PROBE_TIMEOUT_MS = 30000`（`modelTest.ts:48`）够用但**余量不到 2 倍**，
   流式/思考流验收按这个量级排超时，别用 5s 级判"卡死"。

> **key 的存放纪律**：`.workspace` 是 **git 跟踪**目录，**密钥不许写进本方案、任务单、任何仓库文件**。
> 只走 dev 库 `models.api_key` 的正常保存链路（`%APPDATA%\com.workduo.dev`，在仓库之外）——
> 这恰好就是 B16 要端到端验的那条 UI 保存路径，一举两得。

---

## 2. 为什么这样设计（五条设计红线）

1. **同表两形态**：CLI 智能体是 `agent_info` 的一行（`runtime_kind='cli'`），不是新实体——列表、对话入口、删除、会话表全部自然复用。
2. **编排面与对话面解耦**：CLI 智能体不消费 work-duo 编排资产（Skill/MCP/KB/插件/服务器 ref 表对其空置）；work-duo 也不向 CLI 注入系统提示（CLI 有自己的提示词体系，注入会打架）。
3. **事件契约零新增事件名**：CLI 进程回传 → Rust 翻译层 → 既有 `agent-event`/`EVT_APPROVAL` 事件 → 前端 store 与渲染几乎零改动；唯一例外是 Token 展示需新增一个事件类型（§5.3，属最小增补）。
4. **授权不代管**：work-duo 只做"拉起登录 + 探测状态"，token 生命周期归 CLI——避免订阅凭证合规风险与刷新逻辑的维护负担。
5. **CLI 模块独立成目录**：`agent/cli/` 新目录，禁止给巨型文件增重；`commands.rs` 只允许追加薄命令壳。
   ⚠️ **v3 更正（12-07 实测）**：原句点名的三个文件里 **`squad_orchestrator.rs`（原 5615 行）已随 T8/B04 整体删除**
   （`updater.sql:887` v52 掉 squad 表、`agent/squad/` 模块与 MCP `squad_*` 14 工具同批移除，现仅存注释残留），
   另两个的实测行数也变了：`commands.rs` **2364** 行（原记 2683）、`mcp_server.rs` **2389** 行（原记 2820）。
   ⇒ 约束本身继续有效，但**"不许给 squad_orchestrator.rs 加重量"这条已经没有对象**，别再照它排工作量。
6. **不切身份、不代管凭证（v3 新增，用户 12-07 拍板）**：CLI 子进程一律继承 WorkDuo 进程的 OS 账号与 HOME；
   本期**不实现** `runAs` / 独立登录目录 / 凭证托管。界面必须把这件事说明白（"当前以 `<whoami>` 运行，
   使用该账号下 `<可执行文件>` 自己的登录态"），**不许让用户误以为 WorkDuo 能替他登录**。
   多身份需求走"多实例部署"解决（每台机器/每个 OS 用户一个 WorkDuo），本方案不承诺单实例内隔离。
7. **宿主代执行只开读、且一律每次必问（D1 已拍板，12-07）**：
   - `clientCapabilities` **不广告 fs 写** ⇒ `fs/write_text_file` 在协议层就不存在（收到也拒，并记诊断）；
   - `fs/read_text_file` 可实现，但**硬限在 session cwd 内**（拒绝 `..`、符号链接逃逸、绝对路径越界），读也留痕；
   - `terminal/create` **必须先有一条获批的 permission 才可执行**（T3 同款闸门，
     `clientPolicy.ts:357-367` + `adapter.ts:8652-8670`），且**批准只在本次 create 内生效**——
     不给后续 create 复用、不写 `host_grant`、不建任何进程内白名单；
   - 因此 **`gate.rs` 确实零改动**：CLI 域没有"记住"通道，就没有绕过档位的旁路。
     这条同时闭合了 v3 在 §4.5 标记的"无档位旁路"警告。
8. **一层为限，防 ACP↔MCP 递归（D2 连带定案）**：WorkDuo 可经 ACP 拉起外部 CLI，而同一批 CLI 常经内建 MCP
   反向指挥 WorkDuo（本项目自测链路即如此）。**一条 run 只允许一层 CLI 子进程**——若某 CLI 会话经 MCP 回来
   要求再 spawn 一个 CLI，直接拒并记诊断（防止一次审批被链式放大）。

---

## 3. 怎么做：总体设计与模块划分

### 3.1 目标架构

```
前端
  列表页【构建智能体】【接入智能体】两入口
  接入向导（定义命令→握手确认→授权确认(含运行账号)→模型/模式确认→完成）【v3：无选提供商一步】
  对话页（现有 UI；CLI 徽标 + Token 用量展示）
        │ invoke('run_agent_task') 等既有入口 + 新增 cli_* 命令
        ▼
Rust
  commands.rs（薄壳：cli_* 命令组追加）
  engine/runtime.rs ── runtime_kind=='cli' ? ──► agent/cli/session_runner.rs（旁路意图/规划/ReAct）
        │                                            │
  engine/llm（构建侧，本方案不动）          agent/cli/acp.rs（协议报文层）
                                               agent/cli/process.rs（进程+stdio 管道）
                                               agent/cli/auth.rs（授权/状态探测）
                                               agent/cli/registry.rs（本地条目+命令解析+握手结果缓存）
                                               agent/cli/translator.rs（事件映射）
        │                                            │
        ▼                                            ▼
  agent-event / EVT_APPROVAL 事件流 ◄──────── 翻译进既有契约
  agent_conversation_session/round 落库 ◄──── transcript 适配为 ChatMessage
        ▼
前端 runtimeStore / MessageList（渲染零新增）
```

### 3.2 Rust 模块划分（新建 `src-tauri/src/agent/cli/` 目录）

| 文件 | 职责 | 来源/参照 |
|---|---|---|
| `mod.rs` | 子系统入口；`CliAgentConfig` 类型；对外函数（`run_cli_agent_session`、`cli_*` 命令实现） | 新写 |
| `registry.rs` | **v3 收敛后只做三件事**：① 用户自建条目的读写与"复制成新条目"（替代原内置目录的预设作用）；② **命令解析**（绿便携 `binaries/` 优先 → npm 全局 `.bin` → PATH 回退；`where`/`which` 探测；拒绝含 shell 元字符的命令串）；③ 握手结果缓存（agentCapabilities / authMethods / configOptions 原样存，供向导回显）。**不再有 command/install_hint/login_cmd/status_cmd/凭据文件路径五张厂商常量表** | 新写（探测逻辑参考 `exec.rs:699-739` 边界思路） |
| `process.rs` | 进程生命周期：tokio `Command` + `.stdin(piped).stdout(piped)` 双管道、按行分帧（`BufReader::lines`）、stderr 收集环（诊断用）、`kill_process_tree` + 取消信号（复用 `script_cancel.rs`）、崩溃检测 | 参照 `plugin_runner.rs`（教训规避）+ `script_cancel.rs` |
| `acp.rs` | ACP 报文层：JSON-RPC id 管理、请求/通知并发分发（通知按到达序先于后续响应应用）、initialize/session_new/prompt/cancel/set_config_option/authenticate 的构造与解析、反向请求（permission/fs/terminal）的上抛 | 参照 `mcp.rs` 报文语义，载体换 stdio |
| `auth.rs` | 授权：`authMethods` 优先（agent 自己管授权时走 `authenticate`）；否则**一键拉起登录**——Windows 以 `CREATE_NEW_CONSOLE` 起独立控制台跑 login 命令（不写用户 HOME，凭证落 CLI 自己目录）；**状态探测**——跑 status_cmd 解析 JSON / 探测凭据文件；探测超时与失败兜底 | 新写；login 命令执行复用 `exec.rs` 管道样式 |
| `translator.rs` | 事件映射（§4.5 全表）：ACP update → `agent-event`/`EVT_APPROVAL`/token 事件；runMode 不参与（红线 §4.5）；transcript → ChatMessage 适配器 | 新写 |
| `session_runner.rs` | 会话循环：load_config(cli 分支) → spawn → initialize →（authenticate）→ session/new → session/prompt → update 流消费 → 终态 → 落库 → 杀进程；会话恢复（同 session_id 复用 ACP session/load 若 agent 支持，否则重建会话+历史摘要首帧） | 新写 |

`agent/mod.rs` 挂 `pub mod cli;`。

### 3.3 数据模型（同表复用 + **v54** 迁移）

`agent_info` 加列（`runtime_kind` 决定运行时引擎，CLI 明细收进一个 JSON 列，避免碎列）：

```sql
-- updater.sql v54 段（**v3 更正：原写 v53，53 已被 API 直连 B08 的 models.api_protocol 占掉**）
-- 三步按 ddl-contract 的实际机制做，不是"51→52→53 递增"那种写法：
--   ① updater.sql 末尾追加段头 `-- ---------- v54：... ----------`（须匹配测试正则 /-{5,}\s*v(\d+)/）
--   ② init.sql 建表内加同名列，并把 init.sql:5 头部 `SCHEMA_VERSION: 53` → `54`
--   ③ ddl-contract.test.ts:326 的字面量由 toBe('53') 改成 toBe('54')（**只此一处硬编码，改字符串即可**）
ALTER TABLE agent_info ADD COLUMN runtime_kind TEXT NOT NULL DEFAULT 'llm';   -- 'llm' | 'cli'
ALTER TABLE agent_info ADD COLUMN cli_config TEXT;                             -- CLI 配置 JSON（见下）
```

`cli_config` JSON 结构（存反序列化前的原文，Rust 侧 `serde_json::Value` → 强类型）：

```jsonc
{
  // v3 改写：**无 provider 枚举字段**（原 "provider": "claude-code" 随内置目录删除）
  "entryId": "cli-1796600000000",      // 本地条目 id（复制时新生成，不复用）
  "displayName": "Qoder CLI CN",       // 用户自填的列表徽标名
  "command": "node",                   // 允许填宿主（node/npx/bun）；解析后绝对路径存 resolvedCommand
  "args": ["C:\\...\\bundle\\qoderclicn.js", "--acp"],   // 逐行原样传，禁 shell 展开
  "env": {},                           // 用户自填（可标 sensitive）；本方案不预置任何厂商环境变量
  "cwd": null,                         // 会话工作目录；null=对话时选择 workspace
  "sessionDefaults": { "model": "…", "mode": "…" },  // 从该条目 configOptions 里选的默认值（广告为空则整体缺省）
  "loginCmd": "",                      // **可选，用户自填**；空则向导不出现"拉起登录"按钮
  "statusCmd": "",                     // **可选，用户自填**；空则状态检查退化为 unknown + 引导文案
  "lastHandshake": {                   // v3 新增：握手结果缓存（向导回显与续接分支都读它）
    "protocolVersion": 2,              // 数字（传字符串会报 Invalid params）
    "authMethods": ["…"],
    "agentCapabilities": { "loadSession": true, "sessionCapabilities": ["resume","list","fork","close","delete"] },
    "okAt": "2026-12-07T19:00:00+08:00"
  }
}
```
> 示例取本机唯一实测过的入口（附录 A），**它是示例、不是预置值**——新建条目时所有字段为空。

- `llmId` 对 CLI 智能体**置空**；七类 ref 关联表（agent_mcp_ref 等）**不写入**——即天然不参与编排。
- `agent_conversation_session/round` 完全复用：CLI 会话同样走 `createSession/appendRound`；`raw_messages_json` 写 ChatMessage 适配版（§4.5）；`tokens` 列置 0（CLI 侧自带计费口径，费用经事件透出，见 §4.5 usage 行）。

### 3.4 前端模块

| 文件 | 改动 |
|---|---|
| `pages/agent-studio/index.tsx` | 「新建智能体」→「构建智能体」；新增「接入智能体」按钮 → `navigate(agentCliNewPath)` |
| `pages/agent-studio/cli-wizard.tsx`（新） | **v3 五步（无内置目录）**：①定义命令（已存条目列表 + 复制 + 新建表单）→ ②握手确认（resolved 路径 + initialize 原始应答回显；未找到只报错并列出搜过的三个解析根，**不给安装命令**）→ ③授权确认（**显示运行账号** + authMethods 有则『立即授权』、无则引导卡；自填 loginCmd/statusCmd 才出按钮）→ ④模型/模式确认（**按 configOptions 广告内容渲染，不按版本号一刀切**）→ ⑤基本信息（名称/头像/描述）→ 保存 |
| `pages/agent-studio/edit`（路由分支） | `runtime_kind==='cli'` 的编辑进 CLI 版配置页（cli-wizard 复用，跳过授权步骤可选） |
| `pages/agent-studio/index.tsx` 列表卡片 | CLI 徽标；编排入口（编辑向导的编排步骤）对 CLI 条目隐藏 |
| `types/core.d.ts` + `core/mapper/agent-mapper.ts` | `AgentInfo.runtimeKind`、`cliConfig` 类型与读写（沿用以既有 COALESCE「缺省不动」惯例） |
| `session/runtimeStore.ts` + `session/types.ts` | 仅一处增补：`AgentEvent` 新增 `usage_update` 类型（**字段 `{used,size,costUsd?}`，v3 已把原写的 contextTokens 改掉**，见 §5.3），store 存 `usageInfo`；其余零改动 |
| `chat/MessageList.tsx` / `message-ui.tsx` | Token 用量条渲染（CLI 会话显示"上下文 X · 费用 $Y"；LLM 会话维持现状） |

---

## 4. Rust 详细设计

### 4.1 `registry.rs`：本地条目与命令解析（**v3 整节改写：无内置目录**）

- **本节原第一、二条（内置目录常量化 + CodeBuddy flag 特殊形态）随 §1.3 的表一并删除**，
  连带删除的还有"两个 npm scope 用 `npm view` 择优"这条——它只在预置 `@zed-industries/*` vs
  `@agentclientprotocol/*` 包名时有意义；现在用户填什么就跑什么，包名不存在于代码里。
- **条目结构保持 `command` + `args` 分离**（这条设计要留）：现实里 ACP 入口三种形态都存在——
  子命令（`opencode acp`）、**flag**（`codebuddy --acp`、`qoderclicn --acp`）、
  以及**包装脚本不算入口、真正的入口是 bundle 主 js**（`node <pkg>/bundle/qoderclicn.js --acp`）。
  所以向导必须允许 args 逐行填，且**"可执行文件"字段允许填 `node`/`npx`/`bun` 这类宿主**，
  第一个参数才是脚本路径。原方案靠内置表消化掉这三种差异，现在这个差异由界面承担：
  **向导①要给出这三种形态的可复制示例**（示例来自附录 A 的实测记录，标注"仅供参考、不自动填入"）。
- **`protocolVersion` 必须是数字**（传字符串报 Invalid params）——这是 Qoder CLI CN 握手实测踩到的，
  报文层写死数字而非字符串，属跨家通用教训，保留。
- **探测必须打到最终执行体**（2026-12-05 误判实录，v3 继续有效）：包装命令的 `--help` 里没 ACP 字样
  ≠ 不支持 ACP。`cli_probe_command` 除文本扫描外，对"未命中 ACP 字样"的候选**补一次真实 `initialize` 握手**
  （应答含 agentInfo/agentCapabilities 即算支持），双向确认后才写"不支持"。
- 解析顺序：绿便携 `binaries/`（与 micromamba/bun 同目录策略）→ `npm 全局 prefix/.bin`（Windows `%APPDATA%\npm`，macOS/Linux 常见前缀探测）→ `PATH`（`where`/`which`）。**禁止**把用户输入直接拼进 shell 字符串；含 shell 元字符（竖线、分号、与号、重定向、反引号、`$`）的命令串直接拒绝报错。
- **v3 条目模型**：`{ id, displayName, command, args[], env{}, cwd?, resolvedCommand, lastHandshake }`，
  `lastHandshake` 存上一次 initialize 的原始应答（版本、能力、authMethods）用于列表回显与排障；
  条目本身存在 `cli_config` 内（每条智能体自带一份），`registry.rs` 另维护一份**可复用的本地条目库**
  （新增智能体时从库里挑，或就地新建后自动入库）。**没有 `provider: "claude-code"` 这类枚举值**——
  原 `cli_config.provider` 字段随之删掉，`displayName` 由用户自填（列表徽标用它）。
- **lazy catalog 双案例**：T3 registry 实注"Qoder CLI、OpenCode 属会话建立后才拉目录的 agent"——`cli_session_options` 探测按 §7.2 的 lazy advertisement 坑处理。**探测参数直接抄 T3 `probe.ts` 常量**：探测会话 60s 超时（PROBE_TIMEOUT_MS）、命令/模型广告宽限 5s（COMMAND/MODEL_ADVERTISEMENT_GRACE）、模型目录分批 24 个/批、30s 批超时（MODEL_DISCOVERY_BATCH_*）、目录上限（模型 256 / 命令行 2048 字符 / id 128 / name 160）——探测会话用完即删。
- 解析顺序：绿便携 `binaries/`（与 micromamba/bun 同目录策略）→ `npm 全局 prefix/.bin`（Windows `%APPDATA%\npm`，macOS/Linux 常见前缀探测）→ `PATH`（`where`/`which`）。**禁止**把用户输入直接拼进 shell 字符串；含 `|;&><$\`` 的命令串直接拒绝报错。
- 自定义条目：用户可覆盖内置（改 command/args/env），也可新建 `"provider":"custom"`。

### 4.2 `process.rs`：进程与管道

- spawn：`tokio::process::Command`，`stdin/stdout piped`、`stderr piped`、`kill_on_drop(true)`、Windows `CREATE_NO_WINDOW`（后台运行）+ 登录命令单独 `CREATE_NEW_CONSOLE`（可见窗口）。
- 读写模型：writer 侧 `stdin.write_all(line + "\n")`；reader 侧任务 `BufReader::lines()` 逐行送 `acp.rs` 分帧；stderr 独立任务收集进环形缓冲（容量上限，如 256KB）供诊断事件。
- 终止：正常态 `session/cancel` + 进程退出；用户点停止/任务取消 → `script_cancel::kill_process_tree`（杀树，防孙进程残留）；空闲保活策略 = 会话结束即杀（每次 run 冷启动，不做进程池——简单、无僵尸、符合现有 per-run 生命周期）。

### 4.3 `acp.rs`：报文层

- 分帧 = 按行 JSON；`id` 自增计数；请求表 `HashMap<id, oneshot::Sender>`；**通知先于后续响应应用**（到达序语义）。
- 方法面（client → agent）：`initialize` / `authenticate` / `session/new` / `session/prompt` / `session/cancel`
  / **`session/set_config_option`** / `session/load`（v1）或 `replayFrom`（v2）
  / **`session/close`、`session/delete`、`session/list`、`session/fork`、`session/resume`（capability 声明后）**。
  ⚠️ **v3 订正（12-06 对 T3 源码核对，原文这条写反了）**：`session/set_config_option` **不是**"非标准方法"——
  **v1 与 v2 的 schema 里都有**（`effect-acp/src/_generated/meta.gen.ts:8`、`schema.gen.ts:7418`、
  `schema-v1.gen.ts:7188`）。所以原方案据此推出的两条结论一并作废：
  ① "v2 agent 的 mode 预设降级为启动参数传 / 向导隐藏该下拉"（§5.2 步骤④要改回来）；
  ② "运行期切换 v1 走 `session/set_session_mode`"——**v1 的真名是 `session/set_mode` 与 `session/set_model`**
  （`rpc.ts:14-15`），照 `set_session_mode` 写会发到不存在的方法上。
  ⇒ 正解：**model 与 mode 的运行期切换统一走 `session/set_config_option`（v1/v2 通用）**，
  v1 专有方法作为兼容分支保留；本文 §4.5 末尾"mode 经 set_config_option 生效"那句与这段原本互相矛盾，现以本段为准。
  ⚠️ **并且**：`session/load` **只在 v1/compat 层存在**（`compat.ts:83-99` 的 `loadSession`），
  **v2 删掉了 `session/load`，改用 `replayFrom`**（`schema.gen.ts:5157-5182`）
  ——原 §4.6"续接优先 session/load"对 v2 agent 是打到不存在的方法上。
  ⚠️ **v2 遗漏补**：§4.1 的"探测会话用完即删"**在没有 `session/delete` 前做不成**（只 close 不 delete 会留悬挂会话），
  探测/向导临时会话必须走 close→delete 两步，且 delete 仅在 capability 声明时调。
- **stopReason 枚举（v3 订正：分版本，别一律按开放 string）**：`end_turn / max_tokens / max_turn_requests / refusal / cancelled`。
  ⚠️ **"任意 string 透传"这条兜底只对 v2 成立**——**v2 的 stopReason 是开放串**（`schema.gen.ts:517-522` + `:540`），
  **v1 是封闭五态**（`schema-v1.gen.ts:1188`）；对 v1 agent 期望未知串是错的，v1 解析到表外值应记诊断而非当合法态透传。
  translator 映射：end_turn→完成；cancelled→与本地取消去重后按用户取消；refusal→error 事件（文案透出 agent 原话）；
  **max_tokens / max_turn_requests → error 事件但文案区分"agent 内部上限"与"失败"**（任务没失败，是 agent 自己的多轮预算到顶——照原样透出，不吞成成功也不吓报）。
- 反向请求（agent → client）——**本节按 D1 定案改写（12-07 用户拍板"只开读 + 每次必问"）**：
  - `session/request_permission` → 上抛 translator → 审批卡（§4.5）；
  - `fs/read_text_file` → **可实现，但硬限在 session cwd 内**：拒绝 `..` 上跳、绝对路径越界、
    符号链接逃逸（resolve 后再判前缀，参照 `exec.rs` F009 思路）；每次读记一条诊断留痕；
  - ❌ `fs/write_text_file` → **宿主不实现，`initialize` 的 `clientCapabilities` 里不广告写能力**。
    原 v2 写的"直接执行（仅 cwd 边界校验）"**作废**——依据（12-06 对 T3 核对）：
    **T3 给 clientFileSystem 的适配只开读**，能力位按宿主是否提供算；
    一个能任意写文件的 CLI 子进程，其能力会**高于** work-duo 自有工具面
    （后者要过 `gate.rs::decide` 两步判据、`allow_sandbox` 开关、L3 禁记住）。
    **兜底**：agent 若仍发写请求（未按能力位收敛），一律拒并回 `method not found` 语义 + 诊断，**不许静默成功**。
  - `terminal/create` → **完整实现会话级终端**（T3 `clientTerminals.ts` 同等能力，478 行参照）：
    创建托管终端对象（id/命令/cwd/退出状态）、`terminal/output` 流式回传输出（含 exitStatus）、
    **`terminal/wait_for_exit`** 应答（⚠️ **v3 订正：方法名不是 `terminal/wait_for_terminal_exit`**，见 `rpc.ts:27`——
    照原拼写会发到一个不存在的方法上，agent 侧表现为永久等待）、`terminal/kill`、`terminal/release`；
    输出环形缓冲设上限（T3 `MAX_AGENT_TERMINAL_OUTPUT_CHARS` 同款）防内存膨胀；每会话并发终端数设上限。
    🔒 **闸门（D1 的核心，不是可选项）**：**每次 `terminal/create` 之前必须先有一条获批的
    `kind:"execute"` permission**（T3 `clientPolicy.ts:357-367` + `adapter.ts:8652-8670` 同款），
    批准**只覆盖本次 create**，不给后续 create 复用、不写 `host_grant`、不建进程内白名单；
    未获批直接拒。并发上限/输出上限照抄 T3 的 16/32/64 与 320KB 量级（实施时以其常量为准，别记数）。
    **这关系到功能完整性**：终端类 agent 确实会把命令跑在宿主终端里并回报输出，砍掉它 = 这类 agent 的
    工具卡只有"启动了"没有结果——所以是**加闸门**而不是砍功能。
    ⚠️ **代价已认**（D1 选 (b) 的已知结果）：终端型 agent 一轮可能弹好几张卡。
- 超时沿用现有双超时思想：握手 30s 硬超时；prompt 期间"无产出静默"超时与用户取消并发（`race_cancel` 同款语义）。

### 4.3b 协议版本兼容（v1 / v2 双版本）

- **握手协商**：initialize 请求带 `protocolVersion`（**数字**）；agent 应答其支持的版本。实现按"应答版本"分支 translator 与 schema 解析，**不假设单一版本**。原句"`claude-agent-acp` 需要 `CLAUDE_AGENT_ACP_EXPERIMENTAL_V2=0` 才回落 v1（环境变量进 registry 目录的 envKeys）"——**envKeys 这半句随内置目录一并作废**（v3 没有 registry 目录了）；该环境变量若要生效，只能由用户在自定义条目的 env 里自己填，**本方案不再预置任何厂商环境变量**。
- **差异清单（v3 按 12-06 源码核对订正版；实施时仍以拉到的 schema 对照，不靠记忆）**：
  | 项 | v1 | v2 |
  |---|---|---|
  | 运行期切换 model/mode | `session/set_mode` / `session/set_model`（`rpc.ts:14-15`，**不是 set_session_mode**） | **`session/set_config_option`（两版都有）**，mode 语义进 new/prompt 的 configOptions |
  | usage_update | **有**（`schema-v1.gen.ts:6586`，v2 原记"无"是错的） | `{ used, size, cost? }` |
  | stopReason | **封闭五态**（`schema-v1.gen.ts:1188`） | **开放 string**（`schema.gen.ts:517-522`/`:540`） |
  | fs 反向请求 | `fs/read_text_file` / `fs/write_text_file` | 同名保留。⚠️ **这行说的是协议命名，不是本方案的能力清单**——宿主按 D1 只实现 read，write **连能力位都不广告**（§2 红线 7） |
  | 会话续接 | `loadSession` capability + `session/load`（`compat.ts:83-99`） | **删 `session/load`，改 `replayFrom`**（`schema.gen.ts:5157-5182`）；另有 `sessionCapabilities.resume`（不回放历史） |
- **兼容矩阵落点（v3 改）**：**不再有"每个内置提供商标注实测支持版本"这张表**——版本事实改存在
  **每条本地条目的 `lastHandshake.protocolVersion`** 里（谁握手成功就记谁），列表与向导②回显该值；
  未知版本按 v1 解析 + 未知字段透传不崩（这条不变）。

### 4.4 `auth.rs`：授权面（**v3 整节改写：无内置登录命令，且不切身份**）

1. **唯一自动路径 = ACP 原生**：`initialize` 应答里的 `authMethods` 有自管方法时，走 `authenticate(methodId)`
   ——这是**本方案唯一能"点一下就授权"的情形**（对应 Qoder CLI CN 广告的 `qoderclicn-login` 这类）。
2. **无 authMethods 时不再有"一键登录"**：原第 2 条"执行内置目录的 `loginCmd`"整条删除——v3 没有内置目录，
   也没有任何预置登录命令。界面改为一张**引导卡**：显示"WorkDuo 当前以 `<whoami>` 账号运行，
   请在终端用 `<可执行文件>` 自行完成登录，然后回来点『重新握手』"，并给一个复制命令的按钮
   （命令内容由用户自己填，见下条）。**不代跑、不等待、不猜命令**。
3. **`loginCmd` / `statusCmd` 降级为"用户自填的可选字段"**（保留能力，去掉断言）：
   条目里填了才显示『拉起登录』/『检查登录状态』按钮；未填则界面直接显示"未配置状态命令，登录与否由你确认"，
   三态归一为 `logged_in / not_logged_in / unknown` 且 **`unknown` 允许继续**（原条款不变）。
   ⚠️ 诚实说明：**T3 并不靠 status 命令判登录态**，而是持久化 `{binding, authenticated}`
   （`server/authenticationState.ts:14-16`）——所以"跑 status_cmd 判登录"是 work-duo 自创做法，
   其可靠性只能逐家实测，**不许写进任何"与 T3 一致"的表述里**。
4. **身份边界（红线 6 的落地）**：spawn 一律继承父进程账号与 HOME；
   **不做** `runAs` / 切用户 / 独立 `--config-dir` 注入 / 凭证文件读写。列表卡与向导⑤都要显示运行账号，
   让用户知道"这个 CLI 用的是谁的登录态"——这是不切身份方案唯一必须付的学费。

### 4.5 `translator.rs`：事件映射全表（本方案的核心契约）

| ACP 侧 | work-duo 侧 | 备注 |
|---|---|---|
| `agent_message_chunk` | `text_chunk`（`emit_text_chunk(done=false)` 语义经 `agent-event`） | 由 session_runner 统一发送 |
| `agent_thought_chunk` | `thinking_chunk`（`layer='exec'`） | 节流内建于 translator（80 字/150ms 合并，与现有 runtimeStore 同参数）；T3 语义参照：thought 与 message 是**同一会话流的平行通道**，但 v1 里 thought 积累进 assistant 消息（`runtimeModel.ts:2525` thought chunks 落 assistant text）——翻译时保留为独立思考流，不并入正文 |
| `tool_call`（id/kind/title/locations/input） | `tool_started`（ToolStep：`callId=id`，`toolName=title`，args=input） | 现有工具卡直接渲染 |
| `tool_call_update`（status/completed 内容/diff） | `tool_finished`（result=content）+ **完整 diff 渲染管线**：content[] 里 `type:"diff"` 的三种 patch 格式全支持（T3 `acpToolCallDiffPatch` 源码级）——`git_patch`（有 `@@` 头时重组 `diff --git a/… b/…` 头）、`unified`（oldText/newText 经 structuredPatch 生成 hunks，`formatPatch(FILE_HEADERS_ONLY)` 输出）、snippet/omitted（T3 判为 unpreviewable：不渲染预览） | **修一处原文表格缺陷（v2 起此行少一个分隔符，备注列被并进第二列渲染）**。内容接续：diff 变更行数计入现有工具卡的 +N/-M 显示（`agent_run_change` 对 CLI 会话不落库——work-duo 未动文件，计数直接取 diff hunks）；编辑数上限 `ACP_V1_DIFF_MAX_EDITS=1000` 防事件循环卡死。⚠️ **v3 新发现的连锁矛盾**：原文对 snippet/omitted 写的兜底是"改由 **checkpoint**/运行档案承载全文"，但 §1.1 与 **§10-D3（已定案：本期不做 checkpoint）** 把 checkpoint 排除在外——**兜底路径不存在了**。所以 unpreviewable 的文案必须自带退路（明示"该 agent 未回传完整 diff，仅列文件与行数"），否则大 diff 在这条路上会**既没预览也没原文** |
| `plan`（entries） | `plan_generated` / PlanStep 事件 | 复用计划面板 |
| `usage_update`（used, size, cost?） | **新增** `agent-event` type `usage_update`（透传原字段名） | 唯一前端增补；轮次表 tokens 置 0，不做 session 累计（CLI 自有计费）；⚠️ **v3 订正：v1 也有 usage_update**（`schema-v1.gen.ts:6586`），原"v1 无此通知 → 用量条隐藏"判据作废；隐藏条件改成**"本次会话没收到 usage_update 通知"** |
| `available_commands_update` / `session_info_update` / `current_mode_update` | `status` 文本事件 | 会话标题/斜杠命令数等轻提示；`current_mode_update` 仅 v1（v2 已移除会话级 mode） |
| `session/request_permission`（options） | `EVT_APPROVAL` → 现有审批卡（kind `'other'`，args 含工具名与摘要）；**options 原样透传**（T3 纪律：native option id 不改写，每个请求必须可拒）；`kind:'question'` 型 permission（T3 `extractPermissionQuestion`）映射为现有 choice 卡而不是审批卡 | 决策回传映射 ACP 响应；兜底=拒绝（沿 approval.rs 纪律）；**permission 到达时对应 tool_call 已在前置流里**——把 toolCall 信息并进审批卡（T3 `withTrackedPermissionToolCall`）。🔴 **v3 删除原句"`allow_always` 选中时记入本次 run 会话级白名单，后续同目标同操作直接回 allow"**——它与仓库现行审批模型正面冲突：`commands.rs:1418` 起"本任务内记住"**只对 host 域生效**（写 `host_grant` 独立表），`:1427` 明写 **L3 一律不写 host_grant（仅单次批准或拒绝，禁止记住）**，而 12-04 审批链梳理已经**撤掉两套记住授权只留 host_grant**；再开一条进程内白名单 = 把删掉的东西换个名字装回来，且"同目标同操作"的匹配口径没有任何机检。**🔒 D1 已拍板（12-07）并升为正文约束**：① options **仍原样透传**（native option id 不改写，每个请求必须可拒）；② 用户即便点 `allow_always`，**WorkDuo 侧不建白名单、不写 `host_grant`、不做任何持久化**——下一次 `terminal/create` 照样弹卡；③ 审批卡在该选项旁固定显示「此选择只对该 CLI 自身生效，WorkDuo 的宿主动作仍每次询问」，**防止用户误以为点一次就全放行**。见 §2 红线 7、§10 D1。 |
| `stopReason`（**v3 分版本**，见 §4.3：v1 封闭五态 / v2 开放 string） | end_turn→完成；cancelled→用户取消（去重）；refusal→error；**max_tokens / max_turn_requests→error 但文案注明"agent 内部上限"**；v2 表外串→error 透传原文，**v1 表外值→记诊断事件不当合法态** | cancelled 需与本地取消信号去重；**终态到达后先排空在途 update（2-3s 窗口）再杀进程**——agent 的收尾输出在 stopReason 之后仍会到达（T3 "work outliving a turn"） |
| transcript（全文回传序列） | `raw_messages_json` = ChatMessage 数组：user 文本→`role:user`；agent_message 聚合→`role:assistant`；tool_call/result→`role:assistant(tool_calls)` + `role:tool` 标准格式 | **保证 context.rs/round_compactor 链路兼容**；无法表达的块（thinking）不入 raw，进 `segments_json` |

**runMode 与 gate.rs 的映射决策**：CLI 智能体**不消费** `runMode`（UI 对 CLI 条目隐藏该开关）。理由：权限模型两套语义（work-duo 判"动作档位"，CLI 判"自身 mode"），硬映射会语义错配。CLI 内部权限 = CLI 自己的 mode（用户在向导④选定默认 mode，经 `session/set_config_option` 生效）+ 宿主审批卡（request_permission）。`gate.rs` 零改动。

> ✅ **D1 已拍板（12-07），这条旁路已闭合**。原先的矛盾是：本段写"CLI 不消费 runMode、`gate.rs` 零改动"，
> 而 §4.3 又让宿主**代 agent 执行** `fs/write_text_file` 与 `terminal/create`——那两件事一旦执行就是
> **work-duo 亲自动的手**（文件写在你的盘上、命令跑在你的账号里），却绕开了 `decide(mode, effect, tool)`
> 的两步判据、`allow_sandbox` 开关和 L3 禁记住规则。定案后的口径：
> **fs 写不实现（能力位都不广告）+ terminal 每次必问且不记住 ⇒ 宿主代执行面里不存在"可放行的写动作"，
> 所以 `gate.rs` 保持零改动是真话了**。`gate.rs` 零改动的前提请连带读 §2 红线 7——
> **它依赖 D1，不是独立成立的结论**；将来若有人把 fs 写或"记住批准"加回来，这条前提立刻失效。

### 4.6 `session_runner.rs` 与旁路接入

- `runtime.rs` 旁路（§1.2 插入点）：`if cfg.runtime_kind == Cli { cli::session_runner::run(...).await; /* 复用 run_health_gate 收尾体检 */ return; }`——意图分流、DAG、ReAct、工具注册表全部不进入。
- `config_loader.rs`：读 `runtime_kind`/`cli_config` 填充 `AgentRuntimeConfig` 新字段（`runtime_kind: RuntimeKind`、`cli_config: Option<CliAgentConfig>`）；`llm_*` 字段对 CLI agent 留空。
  ⚠️ **v3 按仓库实况补两条**：① 构造点行号已漂——`AgentRuntimeConfig { ... }` 现在在 **`config_loader.rs:907`**
  （原方案写 :883/:886），SELECT 那段在 **:117-:142**，且 **B08 已经在这个区间加了 `api_protocol` 读取与
  `LlmProtocol::parse` 容错（:126/:138/:142）**，本方案的 `runtime_kind` 读取要接在同一段后面，**别再照 :886 下刀**；
  ② `llmId` 置空这件事 B08 之后有了新含义：`llm_id` 为空时走 `:117` 分支落 `LlmProtocol::default()`，
  CLI agent 天然落 openai 默认档——**没有副作用，但要在单测里钉住**（防止将来有人给默认档加请求）。
- 会话续接：⚠️ **v3 订正（原来打到不存在的方法）**：
  **`session/load` 是 v1/compat 概念**（`compat.ts:83-99`），**v2 已删除，改用 `replayFrom`**
  （`schema.gen.ts:5157-5182`）。所以续接次序按握手版本分支：
  ① v2 且广告 `sessionCapabilities.resume` → `session/resume`（不回放历史，只续会话）；
  ② v2 且支持 `replayFrom` → 带 `replayFrom` 重放；
  ③ v1 且 `loadSession` capability → `session/load`；
  ④ 都不支持（含 capability 未声明）→ 重建会话 + 首帧附历史摘要块（`previous_conversation` 风格）。
  **判据只看该条目的 `lastHandshake.agentCapabilities`，不看厂商名**（v3 已无厂商名）。
- 记忆：`memory_mode` 终态钩子照常执行（沉淀对象是轮次文本，与引擎无关）；召回背景拼进首条 prompt。

### 4.7 新增 Tauri 命令（薄壳，追加进 `commands.rs`）

```
cli_list_entries            → 本地条目库 + 每条的探测状态（resolvedPath / lastHandshake）【原 cli_list_providers，目录已砍】
cli_probe_command           → 解析命令并返回绝对路径/错误
cli_handshake               → 对候选命令跑一次真实 initialize，回原始应答（向导②的"双向确认"要用）【v3 新增】
cli_login                   → 仅当 agent 广告 authMethods 时走 authenticate；否则返回引导文案（不代跑）
cli_auth_status             → 三态探测（logged_in/not_logged_in/unknown + 原文摘要 + 运行账号 whoami）
cli_session_options         → 连接 agent 取 configOptions（模型/effort/mode 列表，向导④用）
cli_entry_duplicate         → 复制现有条目为新条目（替代原"从内置清单选"的路径）【v3 新增】
```

对话复用既有 `run_agent_task`（config_loader 分流）；审批复用 `submit_approval_decision`；停止复用既有取消通道（translator 收尾时补发 `session/cancel`）。

> ✅ **D2 已拍板（12-07，取"做最小面"）——本期落这三件**：
> ① `agent_ui_create/update/get` 的 schema 支持 `runtimeKind` + `cliConfig` 读写（**外部建得出、改得了**）；
> ② `agent_list`/`agent_get` 回显 `runtimeKind` 与 `lastHandshake` 摘要（**外部看得见是哪种引擎、握没握手**）；
> ③ 改完**必须重跑 `mcp-contract-check.mjs --dump` 刷新基线**——工具 schema 变更属契约变更，
>    不刷基线就是让下一次机检假红/假绿（现基线 89 工具，跑它要先 `cd .workspace/.sys_tool/workduo-mcp/scripts/`）。
> **明确留后批（不进本期）**：新增 `cli_*` 对应的 MCP 工具（探测/握手/条目复制）——它要单独定权限与审批语义，
> 塞进本期会把 S 阶段拖长。后批开工时另立批次号；**本期把"外部暂不能建条目、只能选已建条目"写进已知限制**，
> 不许让 `agent_ui_create` 对 `runtimeKind='cli'` 静默失败。
> 🔒 **防环（已升为 §2 红线 8）**：WorkDuo 经 ACP 拉起外部 CLI，而同一批外部 CLI 又常经 MCP 反向指挥 WorkDuo
> （本项目自测链路就是这么用的）——**一条 run 只允许一层 CLI 子进程，第二层请求直接拒并记诊断**，
> 否则一次审批可以被链式放大。

---

## 5. 前端详细设计

### 5.1 列表页（`index.tsx`）

- L165-168 按钮：文案「构建智能体」，`navigate(agentNewPath)` 不变；其后新增「接入智能体」（`variant="soft"` 同款样式）→ `agentCliNewPath`。
- 卡片：`agent.runtimeKind === 'cli'` 时显示「CLI · {cliConfig.displayName}」徽标；编辑按钮路由到 CLI 配置页；「对话」按钮不变。

### 5.2 接入向导（`cli-wizard.tsx`，五步 · **v3 按"无内置目录"重写 ①②③④**）

1. **定义命令**（原"选提供商"，v3 无卡片网格）：上半屏是**已存本地条目列表**（名称 + 解析到的路径 + 上次握手结果 +
   『复制为新条目』），下半屏是新建/编辑表单。**表单功能仍对齐 T3 `AddProviderInstanceDialog` 的字段与校验（源码级）**，
   但**去掉与目录相关的东西**：
   - ❌ **删「ACP 来源下拉 `registry`｜`local`」**：v3 只有 local 一条路，`registry` 分支连同"agentId 手填 +
     跳转 agentclientprotocol.com/registry"一起不实现（保留一个纯外链文字提示即可，不做数据接入）；
   - ❌ **删「Executable override（T3 `commandPath`）」**：该字段的语义是"用本机路径覆盖分发可执行文件、
     保留其参数与环境"——**没有分发目录就没有被覆盖对象**，v3 里"可执行文件"本身就是用户填的，
     这条 T3 语义无对应物（原方案说"内置目录条目同样吃这个字段"，随目录一并删）；
   - ✅ **可执行文件**（单行）：必填校验文案照抄 T3（"Executable is required."）；
     **允许填 `node`/`npx`/`bun` 这类宿主**，脚本路径写进参数第一行（见 §4.1 三种入口形态）；
   - ✅ **参数**：逐行一个原样传入的参数、按启动顺序排列，**禁止 shell 展开**；
   - ✅ **变量**（env）：name/value/sensitive 三元行编辑器——① 变量名正则 `/^[a-zA-Z_][a-zA-Z0-9_]*$/`
     不合法阻止提交；② sensitive 值脱敏显示（valueRedacted），提交剥离 UI 草稿字段；
     ③ 空行不进提交集合（三条校验经 12-06 核对与 T3 一致，保留）；
   - ✅ **authMethodId 可选字段**："默认选 agent 广告的第一个自管方法"，手工覆盖留 `auto`——
     但**候选值来自本条目握手回显，不来自目录**；
   - ✅ **cwd**：T3 无此字段（cwd 跟随环境），work-duo 保留为可选（对接 workspace 绑定，缺省=对话时选择）。
2. **握手确认**（原"命令确认"，v3 合并两步）：`cli_probe_command` 解析绝对路径 → `cli_handshake` 真跑一次
   `initialize` → 界面显示**应答原样**：协议版本、authMethods、agentCapabilities（resume/load/fork/close/delete 有无）、
   promptCapabilities（image/embeddedContext）。
   **未安装**时的文案改为"**未找到该命令，请先自行安装**"（⚠️ 原方案要求显示 `installHint`——
   v3 没有内置目录就**没有 installHint 数据源**，不许凭空生成安装命令），并给"打开本机 PATH 检查"与复制命令按钮；
   含 shell 元字符的命令串当场拒绝并说明原因。
3. **授权确认**：先显示一行**身份说明**（红线 6）："WorkDuo 以 `<whoami>` 运行，该 CLI 使用此账号下自己的登录态"。
   agent 广告了 authMethods → 显示『立即授权』（走 `authenticate`）；否则显示引导文案 + 用户自填的 `loginCmd`
   按钮（**字段为空就不显示按钮**）→「检查登录状态」（`cli_auth_status`，同样依赖用户自填 `statusCmd`）
   → 三态展示，`unknown` 允许继续。
4. **模型/模式确认**：`cli_session_options` 拉 configOptions → 模型下拉 + 模式（mode/effort）下拉 + 免填默认值提示；
   存 `sessionDefaults`。⚠️ **v3 订正（撤回原"v2 不渲染 mode 下拉"）**：`session/set_config_option`
   **v1/v2 都有**（见 §4.3 订正），所以 **v2 agent 照样渲染 mode 下拉**；
   真正的判据是**"该 agent 在 configOptions 里广告了哪些可选项就渲染哪些"**——广告为空才不渲染，
   并注明"该 agent 的模式由其自身管理"。**不许按版本号一刀切**。
5. **基本信息**：名称/头像/描述 → 保存 `agent_info`（`runtime_kind='cli'` + `cli_config`）。

### 5.3 对话页与 Token 展示

- `session/types.ts`：`AgentEvent` 联合新增 `{ type: 'usage_update'; used: number; size: number; costUsd?: number }`；
  `runtimeStore.ts` 存 `usageInfo` 字段（每次覆盖）。
  ⚠️ **v3 修一处本文自相矛盾**：§1.3/§4.5 已定死"真实字段是 `{used,size,cost?}`、**不是 contextTokens**"，
  但本节原先写的正是 `contextTokens: number` ——**照原样施工会做出一个协议里不存在的字段**。
  事件面透传原名 `used/size/cost`，UI 层再翻译成人话。
- `message-ui.tsx`：会话头部/尾部用量条——CLI 会话显示「上下文 {used}/{size} · 费用 {costUsd}」
  （cost 缺省时只显示 tokens；**收到过 usage_update 才渲染**，不再按版本号判隐藏，见 §4.5 订正）；
  LLM 会话维持现有 usage 环不变。
- 对话输入、审批卡、计划面板、工具卡、停止按钮：**零改动**（事件契约复用）。

---

## 6. 实施顺序（S1→S5 为施工次序，全量交付，无分期取舍）

> 通用约束：遵循「先探索后修改」；每阶段结束跑 `cargo check` + 既有测试；红线 §2 全程有效；
> DDL 变更走 **v54** 三步（updater.sql 段 + init.sql 同步含 `SCHEMA_VERSION: 53→54` + `ddl-contract.test.ts:326`
> 字面量 `'53'→'54'`）——**v3 更正：原写 v53，53 已被 API 直连 B08 占用；开工前仍要重取 `init.sql:5` 实测**。

**S1 协议与进程层（测试先行，纯 Rust，无前端）**

> **〔12-07 23:53 B17 已落，主会话核验后收口〕** `agent/cli/{mod,process,acp}.rs`（3,161/781/22 行，50 条用例） + `src-tauri/tests/fixtures/fake_acp_agent.mjs` 已入库（`f994699`）；`cargo test --lib` **422/0**、`cargo check --all-targets` 零 warning、真机握手 `qoderclicn --acp`（1.1.104，protocolVersion=**1**）过、D1 四项各有"正常档绿 / 破坏档红"两档对照。**本节第 3 条验收原写的 `npx -y @zed-industries/claude-agent-acp` 本机不存在，按 v3 换 qoderclicn 执行**。未落项如实登记：`authenticate()` 实调归 S3（B19），跨厂商形状差异今晚拿不到。明细见 `.workspace/.qbot/handoff_1207_B17.md`。

> **开工前置实测（12-07 19:3x 打过，别重复试）**：
> ① **tokio 不需要动 Cargo.toml**——`Cargo.toml:46` 只写了 `["sync","rt","time","process"]`，
>    但 `io-util` **已随依赖图传递开启**（现证：`plugin_runner.rs:22` 与 `host/sftp.rs:16` 都在用
>    `tokio::io::AsyncWriteExt` 且编译通过）。⇒ `BufReader::lines()` / `write_all()` 可用；
>    **但这是隐式依赖，别在别处删依赖时顺手关掉它**，S1 首个 commit 里跑一次 `cargo check` 自证。
> ② **`src-tauri/tests/` 目录不存在，`Cargo.toml` 无 `[dev-dependencies]` 段**——本仓现在所有测试
>    都是 in-crate `#[cfg(test)]`（`cargo test --lib` = 373 基线）。
>    **建议改法（v3.1，理由如下）**：fake agent 驱动的测试**放 in-crate**（`agent/cli/acp.rs` 与
>    `process.rs` 各自 `#[cfg(test)]`，用 `std::process::Command` 起 node），
>    只把 `fake_acp_agent.mjs` 当**数据文件**放 `src-tauri/tests/fixtures/`（新建该目录，不新建 test target）。
>    为什么：新建 integration test target 会多一个**完整链接**目标——target 现 27G、E 盘 159G，
>    一夜里多编一次链接不值得；且 in-crate 测试天然进现有 `cargo test --lib` 门禁，
>    不用改五条门禁的跑法（改门禁跑法属于机检面变更，得另批）。
>    原方案写的 `cargo test acp` 仍可用作筛选，但**不新增 target**。

1. `agent/cli/` 目录骨架 + `process.rs`（双管道/分帧/杀树/取消）+ `acp.rs`（报文层/反向请求上抛）。
   **S1 只新增文件 + `agent/mod.rs` 加一行 `pub mod cli;`，不接任何调用点**（旁路在 S2）——
   这是 S1 能与 M1 主线并行/同夜排期的唯一理由，务必守住：**S1 不碰 `types.rs`、`config_loader.rs`、
   `runtime.rs`、`init.sql`/`updater.sql`、任何前端文件**。
2. **fake ACP agent fixture**（`src-tauri/tests/fixtures/fake_acp_agent.mjs`：node 脚本模拟 agent——initialize 应答、流式 update、tool_call、request_permission、usage_update、stopReason 全覆盖）驱动集成测试：握手/流式/权限 allow-deny/取消/崩溃恢复。
   **S1 就要把 D1 闸门做成断言**（越早在协议层锁住，越不容易在 S2/S5 被"功能跑通"冲掉）：
   ① 我方 `initialize` 发出的 `clientCapabilities` **不含 fs 写**；② fixture 硬发 `fs/write_text_file` → 被拒且
   不静默成功；③ fixture 发 `terminal/create` **不带已获批 permission** → 被拒；④ fs 读越出 session cwd（`..` 与
   绝对路径两种）→ 被拒。
3. 验收（**v3 改**）：`cargo test acp` 全绿 + **真实握手对象从 `npx -y @zed-industries/claude-agent-acp` 换成
   本机唯一实测可握手的 `qoderclicn --acp`**（12-07 实测本机 PATH 无 claude/codex/其余 8 项，
   原验收条款在这台机器上执行不了）；**且 fake fixture 必须同时覆盖 v1 与 v2 两种应答形状**
   （否则 §4.3b 的分支只能靠真机验，而真机只有一个 agent、一个版本）。

**S2 会话循环与落库融合（数据层同阶段）**
1. **v54** 加列三步；`config_loader` 分支；`runtime.rs` 旁路（**实测插入点在 :432 `classify_intent` 前**）；
   `session_runner.rs`（含 transcript→ChatMessage 适配、**按能力分支的续接策略**、记忆钩子）。
2. `translator.rs` 事件映射全表（§4.5）。
3. 验收：用 fake agent 完整跑通一次 `run_agent_task`——轮次落库、raw 可被 context 重建、审批卡能应答、停止按钮生效；**既有 LLM 智能体全场景回归不受影响**。

**S3 本地条目与握手面（v3 整段改写：原"目录与授权"已无目录可建）**
1. `registry.rs`（**只做本地条目库 + 解析链 + 握手缓存**，无任何厂商常量）+ `auth.rs`（authMethods 优先、
   引导卡、可选 loginCmd/statusCmd、**显示运行账号**）+ §4.7 的 **7 个** `cli_*` 命令（原五个，v3 增
   `cli_handshake`、`cli_entry_duplicate`，删 `cli_list_providers` 换 `cli_list_entries`）。
2. 验收（**v3 换对象**）：本机用 `qoderclicn --acp` 完成"填命令→解析路径→握手回显 authMethods/capabilities→
   `authenticate` 走通→列表条目可复制"；再用 `fake_acp_agent.mjs` 当第二个条目验证"无 authMethods 的 agent"
   退化路径（引导卡 + unknown 允许继续）。
   ⚠️ **删掉原验收"未安装时给出明确 installHint"** —— v3 没有 installHint 数据源，凭空生成安装命令等于把
   刚砍掉的断言换个位置装回来；改为"未找到命令时只报错、只回显搜索过的三个解析根"。
3. **S3 必须先于 S4**（原方案允许 S3 与 S2 并行）：向导①②③的每一个控件都要吃握手回显，
   握手没落地就开前端，等于对着假数据调 UI。

**S4 前端接入面 + MCP 最小面（D2 已拍板，并入本阶段）**
1. 列表页双按钮 + 徽标；`cli-wizard.tsx` 五步向导；编辑路由分支；mapper/types；
   **另加 D2 三件**：`agent_ui_create/update/get` 的 schema 吃 `runtimeKind`+`cliConfig`、
   `agent_list`/`agent_get` 回显 `runtimeKind` 与 `lastHandshake`、重跑 `mcp-contract-check.mjs --dump` 刷基线。
2. 验收：从「接入智能体」到列表出现 CLI 智能体全程可用；构建向导对 CLI 条目不可达；
   **外部经 MCP 用 `agent_ui_create` 建一个 `runtimeKind='cli'` 的智能体能成功**（这是 D2 的判据，
   建成不了就是 schema 没吃到字段，别用 UI 建好再拿 MCP 读一遍冒充通过），
   且 `agent_ui_create` 对 cli 条目**不静默失败**（做不到的路径要显式报错，如"条目须先在 UI 建好"）。

**S5 对话融合收尾**
1. `usage_update` 事件 + store + 用量条渲染；`status` 轻提示；崩溃/断流错误文案。
2. 验收（**v3 换对象**）：真实会话全链路——原写"真实 Claude Code 会话"，**本机没装 claude**（12-07 实测），
   改成本机唯一实测可握手的 **`qoderclicn --acp`**；fake fixture 补跑一遍 Claude 形状的输出
   （含 request_permission 的 always 选项）保证翻译层覆盖到。回归 §7.4 清单。

---

## 7. 测试方案

### 7.1 集成测试（fake agent fixture 驱动，S1 建、S2/S5 持续用）

覆盖场景：initialize 握手与 authMethods、authenticate 流、session/new 与 configOptions、流式 text/thought 增量、
tool_call 全生命周期、request_permission allow/deny/always（**按 D1 定案断言：选 always 之后下一次 create 仍出卡，
且数据库里 `host_grant` 无新增行**）、
usage_update、**stopReason 按 v1 五态 / v2 开放串分别断言**（⚠️ 原写"三态"，与 §4.3 的枚举自相矛盾）、
session/cancel、进程崩溃后错误路径、fs 请求越界拒绝、**探测会话收尾 close→delete**（v3 补：没有 delete 断言，
"探测会话用完即删"就是句空话）。**fixture 必须能按参数切换 v1/v2 两种应答**，否则 §4.3b 分支无覆盖。

### 7.2 单元测试

- `acp.rs`：分帧（粘包/半行）、id 配对、通知先于响应序；
  **边界情况清单直接参照 T3 `effect-acp/src/protocol.test.ts`（1498 行）的测试表**——粘包/半行/配对/通知序之外它还测了：解析失败不崩（decode_failed 通道）、string id 与 number id 混用、请求上下文传递；
- **Early Stop（T3 实证坑）**：在 agent 注册 prompt 前发 cancel 会被吞或卡死会话——`session_runner` 的取消路径 gate 在"首条 update 或 prompt 应答已到达"上；
- **Work outliving a turn（T3 实证坑）**：stopReason 之后 agent 仍会发 update（后台任务/子任务收尾）——终态处理先排空在途通知（短窗口）再杀进程；杀进程前给 stderr 环留最后一条诊断；
- **Lazy config advertisement（T3 实证坑）**：configOptions 可能延迟到会话打开后才广告——向导④与 `cli_session_options` 要等广告到达再展示，未广告的已存选项跳过而非报错；
- **探测必须打到真实可执行入口（2026-12-05 误判实录，v3 保留且更重要）**：Qoder CLI 的 ACP 入口在 npm 包 bundle 主 js，包装脚本（`qoder`/`qodercli`）help 无 ACP 字样——只查包装命令会误判"不支持 ACP"。**v3 无内置目录，所以这条纪律现在直接落在用户填的字段上**：`cli_probe_command` 探测除 `--help` 文本扫描外，对"未命中 ACP 字样"的候选**必须补一次真实 `initialize` 握手**（`cli_handshake`），应答含 agentInfo/agentCapabilities 即算支持；双向确认后才写"不支持"。**这条是本方案唯一由用户承担试错的地方，界面要把"文本扫描未命中但握手成功"的结果显式说出来**，否则用户会以为自己填错了；
- `translator.rs`：映射表逐行快照（ACP update → 期望事件序列；transcript → ChatMessage 数组比对）；
- `registry.rs`：解析顺序（绿便携/npm/.bin/PATH）、非法命令串拒绝、**条目复制后 id 不复用**；
- `auth.rs`：**statusCmd 存在与否两条路径**（无该字段时走引导卡、有则解析 JSON/文本）、三态归一、
  **运行账号显示取自进程实际环境而非硬编码**（⚠️ 原列的"凭据文件探测"随内置目录删除——
  `~/.gemini/oauth_creds.json` 之类路径本来就是没验过的断言）。

### 7.3 live 测试（可选开关，仿 Caret live test）

**v3 换对象**：env 开关控制下用**本机真实可握手的 CLI**跑一轮 "pong" 往返（依赖本机登录态，不进 CI）——
原写 `claude-agent-acp`，**本机既没装 claude 也没装该 npm 包**（12-07 实测），跑不起来；
当前可用的是 `qoderclicn --acp`。开关设计不变，但**默认目标从"某个厂商包"改成"条目库里标记为 live 的条目"**，
这样换 CLI 不用改代码。

### 7.4 手工验证清单（S5 验收 · **v3 逐条换可执行对象**）

- [ ] **本地条目全流程（用 `qoderclicn --acp`）**：填命令→解析路径→握手回显（authMethods/capabilities 看得见）
  → `authenticate` → 选模型/模式 → 保存 → 列表出现 CLI 徽标 → 对话（流式/思考/工具卡/审批/停止）→ Token 条
- [ ] **无 authMethods 的退化路径**（用 `fake_acp_agent.mjs` 当第二个条目）：授权步骤显示引导卡与运行账号、
  未填 statusCmd 时不出现"检查登录状态"按钮、`unknown` 允许继续
- [ ] **复制条目**：复制后改命令能独立保存，两条目互不影响（v3 用这个动作替代原"从内置清单换厂商"）
- [ ] **命令含 shell 元字符被拒**：填 `a | b` / `$(x)` 当场报错，不进程内静默转义
- [ ] **未安装命令**：只报错 + 回显搜索过的三个解析根，**不出现任何编造的安装命令**
- [ ] CLI 智能体编辑页不出现编排步骤；LLM 智能体编辑不受影响
- [ ] 多轮续接：第二次对话历史上下文成立——**按条目握手广告的能力分别验**（v2 走 resume/replayFrom、
  v1 走 session/load、全无走摘要首帧），**不许只验一条就勾过**
- [ ] 停止后无残留进程（任务管理器核对 CLI 子进程树；孙进程重点）
- [ ] diff 渲染：agent 回报 git_patch / unified / snippet 三种格式各自显示正确；>1000 编辑的大 diff 不卡界面（显示为 unpreviewable 提示）
- [ ] terminal/create：**未获批时直接被拒**（D1 闸门，断言方式是 fake fixture 发 create 但不给 permission）；
      获批后命令在 work-duo 内可见输出与退出状态；kill 后终端对象清理；
      **连发两次 create 必须弹两次卡**（验"批准只覆盖本次"，一次放行不应复用）
- [ ] **fs 能力位（D1）**：`initialize` 应答里**不含 fs 写**；fixture 硬发 `fs/write_text_file` 时被拒且**不静默成功**；
      `fs/read_text_file` 读 cwd 外路径被拒（`..` 上跳与绝对路径越界各试一次）
- [ ] 回归：LLM 智能体对话/工具任务/取消/usage 环全不受影响
      （⚠️ 原列"小分队"已无对象——T8/B04 把 squad 整个删了，`updater.sql:887` v52 掉表）
- [ ] **MCP 面（v3 新增）**：外部 agent 经 `agent_ui_create` 能建出 CLI 智能体、`agent_list` 能回显
      `runtimeKind`；改完重跑 `mcp-contract-check.mjs` 并刷 `--dump` 基线（不刷=下次机检假红）

---

## 8. 风险与对策

| 风险 | 对策 | 兜底 |
|---|---|---|
| ~~npm scope 漂移（@zed-industries vs @agentclientprotocol）~~ **v3：该风险随内置目录删除而消失**——代码里不再有包名 | （无需对策） | 用户填什么跑什么 |
| **用户手填命令填错 / 填了不存在的路径**（v3 新增，替代上一条）：砍掉目录后**首填成本从"点一下"变成"自己找可执行文件"** | 向导②显示搜索过的三个解析根（binaries/ → npm prefix/.bin → PATH）；`cli_handshake` 双向确认；条目可复制复用 | 报错原文直出，**不编造安装命令** |
| CLI 未安装/版本不齐导致握手失败 | 向导②强探测；未安装文案只说"未找到" | 手动安装由用户在系统终端执行，work-duo 不代装 |
| Windows 控制台弹窗被安全软件拦截 | **v3 已弱化**：不再由本方案主动拉登录窗口（§4.4 第 2 条），仅当用户自填 loginCmd 时才弹 | `unknown` 态允许继续 |
| ACP 版本演进（v1 字段增删） | 报文层对未知通知/字段**透传不崩**（serde 忽略未知字段）；握手时记录 agent 协议版本入 `lastHandshake` | ~~按提供商枚举做最小兼容矩阵~~ **v3：无提供商枚举**，改成"按条目握手结果分支" |
| raw_messages_json 适配失真破坏上下文重建 | translator 单测快照锁格式；fake agent 多轮场景验证 context 重建 | raw 为空时既有"user/assistant 文本重建"兜底天然生效 |
| usage_update 各家字段不齐（无 cost） | cost 可选渲染；**渲染判据是"收到过该通知"，不是版本号**（§4.5 订正） | 无 usage 事件则用量条隐藏 |
| 进程残留（孙进程） | 杀树 + 会话结束即杀策略 | 诊断环记录未终止进程警告 |
| v1/v2 版本漂移（method 名与 usage/stopReason 差异） | §4.3b 订正后的差异表 + `lastHandshake.protocolVersion` 分支 | 未知版本按 v1 解析 + 未知字段透传不崩。⚠️ **撤回原句"向导按版本隐藏失效控件"**——§5.2④ 已订正为**按 configOptions 广告内容渲染**，按版本一刀切会误杀 v2 的 mode 下拉 |
| Early Stop（prompt 注册前取消被吞） | 取消 gate 在首条 update/应答到达（§7.2） | 超时（握手 30s 同款硬超时）后强制杀树 |
| stopReason 后输出截断（work outliving a turn） | 终态排空在途 update 2-3s 再杀树（§4.5） | 排空窗口内未到齐的 update 丢弃并记诊断 |
| ~~🔴 宿主代执行的越权面~~ **已按 D1 定案关闭（12-07）** | `clientCapabilities` 不广告 fs 写 + fs 读写死 cwd 根并留痕 + terminal 每次必问不记住（§2 红线 7、§4.3） | 残余风险只在"CLI 自己内部怎么执行"——那是 CLI 的 mode 与其自身审批的事，work-duo 不代做（§2 红线 3） |
| **不切身份带来的账号混淆**（v3 新增，红线 6 的代价） | 列表卡、向导③、审批卡三处都显示运行账号；`cli_auth_status` 返回值带 `whoami` | 多人/多身份走多实例部署，本方案不承诺单实例隔离 |
| **MCP 面与 UI 面不对称** | **已按 D2 定案（12-07）**：本期做最小面三件（`agent_ui_*` schema 吃 `runtimeKind`/`cliConfig`、`agent_list`/`agent_get` 回显、刷契约基线） | `cli_*` 的 MCP 工具留后批另立号，**已知限制要写界面/文档**：外部暂不能新建条目，只能选已建条目——不许 `agent_ui_create` 对 `runtimeKind='cli'` 静默失败 |

---

## 9. 与《API 直连改造升级方案》的边界（**v3 按实况重写**）

原句："两者共享 `agent_info` 表与对话 UI，但**代码路径零交集**（唯一接触点：`runtime_kind` 分流与
`AgentRuntimeConfig` 新字段）"——**"零交集"这个说法不准，v3 更正为"三个真实交点"**（API 直连 B07/B08 已落地，
这些不是预测，是实测）：

| 交点 | 实况 | 对本方案的影响 |
|---|---|---|
| `types.rs:211 AgentRuntimeConfig` | B08 已在此加 `llm_protocol`（现 :220） | 本方案再加 `runtime_kind`/`cli_config` 到**同一个 struct**，字段顺序与 Default 要一起改 |
| `config_loader.rs::load_config` | B08 改的是 :117-:142（SELECT + parse）与 :907（构造点，原写 :883） | **同一函数两处动刀**，并行开工必冲突；API 直连主线（B14/B16）未收口前别开这条 |
| SCHEMA_VERSION 序列 | `init.sql:5` = **53**（B08 占），`ddl-contract.test.ts:326` = `toBe('53')` | 本方案取 **54**；"各占一个版本、不合并"的原结论**成立**，但号变了 |

其余结论保留：**先落 API 直连、再动本方案 S1**——而且这条现在有了新依据：
API 直连 B14 会改 `modelTest.ts` / `ModelFormModal.tsx` / 向量表，本方案 S4 要改同一批前端页面与 mapper 惯例
（`core/mapper/agent-mapper.ts` 的 COALESCE「缺省不动」写法在 B08 刚被复用了一次），
**两方案在 `src/pages/agent-studio/` 与 `src/core/` 上是会正面撞的**，串行做比并行省一半返工。

---

## 10. 定案记录（D1 / D2 / D3，12-07 已拍板，结论已写进正文）

> **12-07 用户拍板："§10 三条都按默认拍板"** ⇒ 本节由"待拍板"**降级为定案记录**：结论列已生效并写进正文
> （落点见每行末列），放弃的选项与代价留在这里，**是为了防止下一棒把被拒的方案当遗漏补回来**。

| # | 问题 | **定案（生效）** | 放弃的选项与为什么 | 已写进正文的落点 |
|---|---|---|---|---|
| **D1** 🔒 | 宿主代执行（`fs/write_text_file` + `terminal/create`）走不走 work-duo 现有审批模型？ | **只开读 + 每次必问**：`clientCapabilities` 不广告 fs 写（协议层就不存在）；fs 读硬限 session cwd 内并留痕；`terminal/create` **每次**都必须先有一条获批的 `kind:"execute"` permission，批准只覆盖本次 create，**不写 host_grant、不建白名单**。已认代价：终端型 agent 一轮弹多张卡 | **(a) 接进 gate/host_grant 同源**——最一致，但要给 `gate.rs` 加"cli 域"输入、把"零改动"推翻，工作量与回归面都超出本期；**(c) 照 v2 原样**（写直接执行 + `allow_always` 进程内白名单）——**被拒的原因不是体验，是它和 12-04 撤两套记住授权只留 host_grant 的既有裁决打架**，且"同目标同操作"没有任何机检口径 | §1.1（不做宿主侧写入）· §2 红线 7 · §4.3 反向请求全条 · §4.5 permission 行③点 + runMode 段 · §8 风险表 |
| **D2** | MCP 控制面本期做不做？ | **做最小面**：① `agent_ui_create/update/get` 的 schema 支持 `runtimeKind`+`cliConfig`；② `agent_list`/`agent_get` 回显 `runtimeKind` 与 `lastHandshake`；③ **重跑 `mcp-contract-check.mjs --dump` 刷基线**。`cli_*` 的 MCP 工具**留后批另立号**，本期把"外部暂不能建条目"写进已知限制 | **全做**——`cli_*` 工具要单独定权限与审批语义，塞进来拖长 S 阶段；**全不做**——会造成"UI 能建、MCP 建不出"的反向状态缺失，与你"MCP 就是产品本身"的立场冲突 | §4.7 注记三件 + 防环升 §2 红线 8 · §6 S4 验收 · §7.4 清单 |
| **D3** | 不做 checkpoint 的代价认不认？ | **认，本期不做**；并在 §1.1 明写这是**自设范围**（不是 T3 同款），运行档案页对 CLI 会话标注"无快照" | **补做 checkpoint**——要给 checkpoint 的写入观测点覆盖"agent 自己写的文件"（现只覆盖 work-duo 工具面），那是另一份方案的工作量 | §1.1 排除项 · §10 本行 · 连锁项见下 |

> **D1 + D3 的一条连锁（施工必须处理，别漏）**：v2 对 unpreviewable 大 diff 写的兜底是
> "改由 **checkpoint**/运行档案承载全文"。D3 决定不做 checkpoint、D1 又否掉了宿主代写文件，
> **这条兜底路径两头都断了**——所以 §4.5 已要求 unpreviewable 文案自带退路（"该 agent 未回传完整 diff，仅列文件与行数"）。

另外三条 12-06 就挂过、**至今仍未拍**的范围项一并保留：**MCP-over-ACP 桥**（把 work-duo 的 MCP 工具反向暴露给
ACP agent）、**图片附件映射**（`promptCapabilities.image`）、**斜杠命令补全**（`available_commands_update`
目前只映射成 status 轻提示）。这三条不阻塞开工，但**动手前先问一句再做**，别当默认能力实现。

---

## 11. v3 事实订正清单（本轮逐条实测，供施工者核对，不含设计结论）

| # | 原文（v2） | 实况 | 证据 |
|---|---|---|---|
| 1 | 状态"已固化待施工" | 12-06 评审的 6 条 T3 硬错**一条未订**，本文最后提交停在 12-05 13:12 | `git log -- CLI智能体接入方案.md` → `a0971e0` |
| 2 | DDL 取 v53 | **53 已被 API 直连 B08 占用**，本方案取 54 | `init.sql:5` = SCHEMA_VERSION 53；`updater.sql:911` v53 段；`ddl-contract.test.ts:326` `toBe('53')` |
| 3 | 内置 10 家提供商目录 | **本机 PATH 只有 `qoderclicn` 存在**，其余 9 个命令全无 → S1/S3/S5 的原验收条款执行不了 | 12-07 逐个 `command -v` 实测 |
| 4 | 红线 5"禁止给 `squad_orchestrator.rs`（5615 行）增重" | **该文件已随 T8/B04 删除**；`commands.rs` 现 2364 行（原 2683）、`mcp_server.rs` 现 2389 行（原 2820） | `ls` 报 no such file；`updater.sql:887` v52 掉 squad 表；`wc -l` |
| 5 | `runMode 门禁` 与审批链描述 | 现行为"记住授权**只对 host 域生效**（写 `host_grant`），**L3 一律不写**" | `commands.rs:1418`、`:1427` |
| 6 | 锚点漂移（小） | `run_agent_task` 在 commands.rs:**139**；旁路点 runtime.rs:**432**；事件常量 events.rs:**534-561**；`mcp.rs`/`script_cancel.rs` 在 **src-tauri/src 根**（不在 agent/ 下） | 逐条 sed/grep 实测 |
| 7 | §5.3 `usage_update` 用 `contextTokens` 字段 | 与 §1.3/§4.5 自相矛盾（那两处已定死 `used/size/cost`），照原样施工会造出协议里不存在的字段 | 本文内部比对 |
| 8 | §7.1 "stopReason 三态" vs §4.3 "六态+开放 string" | 本文两处不一致；真值是 **v1 封闭五态 / v2 开放串** | `schema-v1.gen.ts:1188`、`schema.gen.ts:517-522` |

---

## 附录 A：本机实测过的 ACP 入口（**施工笔记，不是配置源**）

> 这是用户/我方亲手验过的记录，保留是为了"下次别重新试"。
> **代码里不许 import 本附录**（v3 已无内置目录）；界面若要给示例文案，须显式标注"仅供参考"。

**Qoder CLI CN（本机 1.1.104，握手实测通过）**
- 入口：`node <npm 包 @qodercn-ai/qoderclicn>/bundle/qoderclicn.js --acp`；
  ⚠️ 包装脚本 `qoder`/`qodercli` 的 help 里没有 ACP 字样 —— **只查包装命令会误判"不支持"**；
- `protocolVersion` 必须传**数字**，传字符串报 Invalid params；
- authMethods 广告 `qoderclicn-login`（"Use your existing qoderclicn login"，复用 CLI 自身登录态，宿主不代管）；
- agentCapabilities：`loadSession:true`、sessionCapabilities={resume, list, fork, close, delete, additionalDirectories}、
  promptCapabilities={image, embeddedContext}、mcpCapabilities={http, sse}、`_meta.qoder.promptQueueing=true`
  → **resume/list/fork/close/delete 全齐，续接与探测收尾清理都有真方法可打**；
- 进程语义：stdin EOF 即 ThreadManager 关停，后续请求报 500 "ThreadManager is shut down"
  → **宿主必须全运行期持有管道，会话结束才杀**（与 §4.2 一致）。

**CodeBuddy（2.188.1，flag 存在性实测，ACP 握手未验）**
- `--acp` / `--acp-transport stdio|streamable-http` / `--permission-mode`（acceptEdits/bypassPermissions/
  default/plan/dontAsk/auto）确实在 help 里；**但"有 flag"≠"握手通"**，接进来前要先跑一次 `cli_handshake`。
- 注意：凭据在 `~/.codebuddy/local_storage/entry_*.info`，**用 grep 名字探登录态会全漏**（12-06 踩过）；
  判能不能用只能靠 `codebuddy -p --tools ""` 实际跑一次。

**其余 8 家（claude / codex / gemini / qwen / opencode / cursor-agent / grok / glm）**
- **本机未安装、从未握手**；v2 表格里的启动命令、登录命令、状态探测三列**全部属未验证的二手断言**，
  故 v3 整表删除。将来谁验过谁进本附录，**不进代码**。
