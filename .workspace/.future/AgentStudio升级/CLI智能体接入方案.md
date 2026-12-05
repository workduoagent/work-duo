# CLI 智能体接入方案（ACP 全量设计）

> - 创建日期：2026-12-04
> - 状态：**评审订版 v2（2026-12-05），已固化待施工**。本版吸收对照 T3 Code `effect-acp` 协议库（v1/v2 生成 schema 实测）的评审结论：§4.5 usage_update 字段名修正、§4.3 stopReason 六态枚举、§4.3b v1/v2 双版本兼容策略、§7.2 增 Early Stop 与终态排空两坑、§8 增两条风险。原 12-04 版以本版为准。
> - 排期落点：任务单 `.workspace/.qbot/task_2026-12-04.md` 的 **B09**（S1-S5），标 `待排期`；硬前置 B07（API 直连阶段一先落，避免 llm 侧并行动工），B08 不与本方案并行。
> - 评审锚点：T3 Code 仓库（`packages/effect-acp/` 协议库 4.5K 行 + `packages/provider-acp/` 适配 19.7K 行）——S1 验收标准与边界情况清单直接参照其测试表。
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
2. **接入向导**（新页面）：两步选择——
   - **CLI 提供商**：内置预设清单（Claude Code / Codex / Gemini CLI / OpenCode / Cursor / Grok / Qwen Code / GLM / **CodeBuddy** / **Qoder CLI CN**，见 §4.1 目录表）或 **本地自定义 ACP**（任意可执行文件 + 参数 + env + cwd）；
   - **一键授权**：拉起 CLI 的官方登录流程（浏览器流），实时检查登录状态；
   - **模型/模式确认**：从 CLI 广告的 session 配置项（configOptions）里选默认模型与权限模式（这就是"用户只要确定使用 CLI 提供哪些模型"）；
   - **不参与编排**：接入的智能体跳过 Skill/MCP/KB/插件/服务器等全部编排步骤（能力在 CLI 侧配置）。
3. **对话体验**：同一个对话页。CLI 智能体的正文流、思考流、工具卡、计划、审批卡全部复用现有渲染；新增展示 **Token 使用情况**（上下文 tokens 与费用，来自 ACP `usage_update`）。
4. **列表混合展示**：CLI 智能体在现有列表中出现（带「CLI」徽标），可对话/编辑/删除；编辑时进入 CLI 版配置（非编排向导）。

**明确不在产品范围**（避免 Coding Agent 自行加戏）：不做 checkpoint/恢复快照/会话回滚（ACP agent 无法倒带自身对话，T3 同款：下一轮起新会话携带保留的历史）；不做小分队编组（CLI agent 不进 squad）；不做 ACP Registry 站内在线目录搜索（放跳转链接）。**在范围内**：agent 回报的 diff 完整渲染（§4.5，三种 patch 格式）、terminal 托管（§4.3）、request_permission 的 question 型转 choice 卡。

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
     schema.gen.ts:6719），不是 contextTokens——v1 无此通知，前端展示按 used/size 渲染
反向请求：session/request_permission（宿主审批）、fs/read_text_file、fs/write_text_file、terminal/create
```

**内置预设数据源**（启动命令 / 登录 / 状态探测，全部为社区已确认的命令形态）：

| 提供商 | ACP 启动命令 | 登录命令（浏览器流） | 状态探测 |
|---|---|---|---|
| Claude Code | `claude-agent-acp`（或 `npx -y @zed-industries/claude-agent-acp`；新 scope `@agentclientprotocol/claude-agent-acp` 亦存在，实施时 `npm view` 择优） | `claude auth login` | `claude auth status`（JSON 输出） |
| Codex | `codex-acp`（或 `npx -y @zed-industries/codex-acp`） | `codex login` | `codex login status` |
| Gemini CLI | `gemini --experimental-acp` | `gemini` 交互内 `/auth` | `~/.gemini/oauth_creds.json` 存在性 |
| Qwen Code | `qwen --experimental-acp` | `qwen` 交互内 `/auth` | `~/.qwen/` 凭证文件（实施时实测） |
| OpenCode | `opencode acp` | `opencode auth login` | `opencode auth list` |
| Cursor | `cursor-agent acp` | `cursor-agent login` | `cursor-agent status` |
| Grok Build | `grok agent stdio`（原生 ACP） | `grok login` | `~/.grok/auth.json` |
| GLM (Z.AI) | `glm-acp-agent` | `ZAI_API_KEY` 注入即可 | 无（key 型） |
| CodeBuddy | `codebuddy --acp`（原生 ACP over stdio，**本机 2.188.1 实测有 `--acp` / `--acp-transport stdio\|streamable-http` / `--permission-mode` 全套 flag**） | `codebuddy login` | `codebuddy --version` + 登录态探测 |
| Qoder CLI CN | `qoderclicn --acp`（**原生 ACP，本机 1.1.104 握手实测通过**：npm 包 `@qodercn-ai/qoderclicn` 的 bundle/qoderclicn.js）。⚠️ 判定教训：`qoder`/`qodercli` 包装脚本 help 无 ACP 字样 ≠ 无 ACP——真正的 ACP 入口在 bundle 主 js 上，**探测必须打到真实可执行入口** | `qoderclicn login`（authMethods=`qoderclicn-login`，"Use your existing qoderclicn login"——用 CLI 自身登录态，宿主不代管） | initialize 握手（authMethod 由 agent 广告） |
| 本地自定义 ACP | 用户填写的可执行 + 参数 + env + cwd | 由 agent 自身 `authMethods` 提供 | initialize 握手结果 |

**授权立场**（与 T3/Caret 一致，也是与厂商条款兼容的唯一姿势）：**work-duo 不代管 OAuth token、不重放订阅凭证**。授权=拉起 CLI 官方登录命令 + 探测其状态；凭证始终留在 CLI 自己的配置目录。

---

## 2. 为什么这样设计（五条设计红线）

1. **同表两形态**：CLI 智能体是 `agent_info` 的一行（`runtime_kind='cli'`），不是新实体——列表、对话入口、删除、会话表全部自然复用。
2. **编排面与对话面解耦**：CLI 智能体不消费 work-duo 编排资产（Skill/MCP/KB/插件/服务器 ref 表对其空置）；work-duo 也不向 CLI 注入系统提示（CLI 有自己的提示词体系，注入会打架）。
3. **事件契约零新增事件名**：CLI 进程回传 → Rust 翻译层 → 既有 `agent-event`/`EVT_APPROVAL` 事件 → 前端 store 与渲染几乎零改动；唯一例外是 Token 展示需新增一个事件类型（§5.3，属最小增补）。
4. **授权不代管**：work-duo 只做"拉起登录 + 探测状态"，token 生命周期归 CLI——避免订阅凭证合规风险与刷新逻辑的维护负担。
5. **CLI 模块独立成目录**：`agent/cli/` 新目录，禁止给 `squad_orchestrator.rs`（5615 行）、`commands.rs`（2683 行）、`mcp_server.rs`（2820 行）三个巨型文件增重；`commands.rs` 只允许追加薄命令壳。

---

## 3. 怎么做：总体设计与模块划分

### 3.1 目标架构

```
前端
  列表页【构建智能体】【接入智能体】两入口
  接入向导（选提供商→命令探测→一键授权→模型/模式确认→完成）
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
                                               agent/cli/registry.rs（提供商目录+命令解析）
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
| `registry.rs` | 内置提供商目录（§1.3 表格的代码化：command/install_hint/login_cmd/status_cmd/凭据文件路径）；本地自定义条目；**命令解析**（绿便携 `binaries/` 优先 → npm 全局 `.bin` → PATH 回退；`where/which` 探测；拒绝含 shell 元字符的命令串） | 新写（探测逻辑参考 `exec.rs:699-739` 边界思路） |
| `process.rs` | 进程生命周期：tokio `Command` + `.stdin(piped).stdout(piped)` 双管道、按行分帧（`BufReader::lines`）、stderr 收集环（诊断用）、`kill_process_tree` + 取消信号（复用 `script_cancel.rs`）、崩溃检测 | 参照 `plugin_runner.rs`（教训规避）+ `script_cancel.rs` |
| `acp.rs` | ACP 报文层：JSON-RPC id 管理、请求/通知并发分发（通知按到达序先于后续响应应用）、initialize/session_new/prompt/cancel/set_config_option/authenticate 的构造与解析、反向请求（permission/fs/terminal）的上抛 | 参照 `mcp.rs` 报文语义，载体换 stdio |
| `auth.rs` | 授权：`authMethods` 优先（agent 自己管授权时走 `authenticate`）；否则**一键拉起登录**——Windows 以 `CREATE_NEW_CONSOLE` 起独立控制台跑 login 命令（不写用户 HOME，凭证落 CLI 自己目录）；**状态探测**——跑 status_cmd 解析 JSON / 探测凭据文件；探测超时与失败兜底 | 新写；login 命令执行复用 `exec.rs` 管道样式 |
| `translator.rs` | 事件映射（§4.5 全表）：ACP update → `agent-event`/`EVT_APPROVAL`/token 事件；runMode 不参与（红线 §4.5）；transcript → ChatMessage 适配器 | 新写 |
| `session_runner.rs` | 会话循环：load_config(cli 分支) → spawn → initialize →（authenticate）→ session/new → session/prompt → update 流消费 → 终态 → 落库 → 杀进程；会话恢复（同 session_id 复用 ACP session/load 若 agent 支持，否则重建会话+历史摘要首帧） | 新写 |

`agent/mod.rs` 挂 `pub mod cli;`。

### 3.3 数据模型（同表复用 + v53 迁移）

`agent_info` 加列（`runtime_kind` 决定运行时引擎，CLI 明细收进一个 JSON 列，避免碎列）：

```sql
-- updater.sql v53 段（同步 init.sql 建表 + ddl-contract.test.ts 硬编码断言 51→52→53 递增）
ALTER TABLE agent_info ADD COLUMN runtime_kind TEXT NOT NULL DEFAULT 'llm';   -- 'llm' | 'cli'
ALTER TABLE agent_info ADD COLUMN cli_config TEXT;                             -- CLI 配置 JSON（见下）
```

`cli_config` JSON 结构（存反序列化前的原文，Rust 侧 `serde_json::Value` → 强类型）：

```jsonc
{
  "provider": "claude-code",          // 内置目录 id；自定义条目为 "custom"
  "displayName": "Claude Code",       // 列表徽标名
  "command": "claude-agent-acp",      // 启动命令（解析后绝对路径存 resolvedCommand）
  "args": [],                          // 额外参数
  "env": {},                           // 注入环境变量（如 ZAI_API_KEY）
  "cwd": null,                         // 会话工作目录；null=对话时选择 workspace
  "sessionDefaults": { "model": "sonnet", "mode": "acceptEdits" },  // 向导确认的 configOptions 默认值
  "loginCmd": "claude auth login",     // 来自内置目录；自定义条目可空
  "statusCmd": "claude auth status"    // 同上
}
```

- `llmId` 对 CLI 智能体**置空**；七类 ref 关联表（agent_mcp_ref 等）**不写入**——即天然不参与编排。
- `agent_conversation_session/round` 完全复用：CLI 会话同样走 `createSession/appendRound`；`raw_messages_json` 写 ChatMessage 适配版（§4.5）；`tokens` 列置 0（CLI 侧自带计费口径，费用经事件透出，见 §4.5 usage 行）。

### 3.4 前端模块

| 文件 | 改动 |
|---|---|
| `pages/agent-studio/index.tsx` | 「新建智能体」→「构建智能体」；新增「接入智能体」按钮 → `navigate(agentCliNewPath)` |
| `pages/agent-studio/cli-wizard.tsx`（新） | 接入向导：①选提供商（内置卡片网格 + 自定义表单）→ ②命令探测（显示 resolved 路径/未安装提示与安装命令）→ ③一键授权（登录按钮 + 状态检查 + 手动执行命令兜底文案）→ ④模型/模式确认（读 configOptions 下拉）→ ⑤基本信息（名称/头像/描述）→ 保存 |
| `pages/agent-studio/edit`（路由分支） | `runtime_kind==='cli'` 的编辑进 CLI 版配置页（cli-wizard 复用，跳过授权步骤可选） |
| `pages/agent-studio/index.tsx` 列表卡片 | CLI 徽标；编排入口（编辑向导的编排步骤）对 CLI 条目隐藏 |
| `types/core.d.ts` + `core/mapper/agent-mapper.ts` | `AgentInfo.runtimeKind`、`cliConfig` 类型与读写（沿用以既有 COALESCE「缺省不动」惯例） |
| `session/runtimeStore.ts` + `session/types.ts` | 仅一处增补：`AgentEvent` 新增 `usage_update` 类型（contextTokens/cost），store 存 `usageInfo`；其余零改动 |
| `chat/MessageList.tsx` / `message-ui.tsx` | Token 用量条渲染（CLI 会话显示"上下文 X · 费用 $Y"；LLM 会话维持现状） |

---

## 4. Rust 详细设计

### 4.1 `registry.rs`：提供商目录与命令解析

- 内置目录 = §1.3 表格常量化（`providerId / displayName / acpCommand / installHint / loginCmd / statusCmd / credentialFiles / envKeys`）。两个 npm scope（`@zed-industries/`、`@agentclientprotocol/`）在实施时以 `npm view <pkg> version` 择可用者写入目录。
- **CodeBuddy 条目特殊形态**：ACP 启动是 **flag**（`codebuddy --acp [--acp-transport stdio]`）不是子命令，目录的 acpCommand 结构须支持 `command + args` 分离表达（本方案 cli_config 本就是 command/args 分离，天然兼容）；其 `--permission-mode`（acceptEdits/bypassPermissions/default/plan/dontAsk/auto）与向导④的 mode 下拉直接对接（比照 §4.3b 的 mode 语义）。
- **Qoder CLI CN 条目实测形态**（2026-12-05 本机握手实录，进目录的数据）：
  - 启动入口：`node <npm 包 bundle>/qoderclicn.js --acp`（npm 包 `@qodercn-ai/qoderclicn`；**ACP 入口不在包装脚本上**——`qoder`/`qodercli` 包装命令 help 无 ACP 字样，探测脚本若只查包装命令会误判"不支持"）；
  - 握手：`protocolVersion` 必须是**数字**（传字符串报 Invalid params）；authMethods 广告 `qoderclicn-login`（复用 CLI 自身登录态，不代管）；
  - agentCapabilities 实录：`loadSession:true`、sessionCapabilities={resume, list, fork, close, delete, additionalDirectories}、promptCapabilities={image, embeddedContext}、mcpCapabilities={http, sse}、_meta.qoder.promptQueueing=true——**resume/list/fork 全齐，会话续接直接走 session/load**（§4.6 的"不支持则摘要首帧"兜底对其不触发）；
  - 进程语义：stdin EOF 即 ThreadManager 关停（后续请求报 500 "ThreadManager is shut down"）——宿主必须**全运行期持有管道**，会话结束才杀（与 §4.2 策略一致）。
- **lazy catalog 双案例**：T3 registry 实注"Qoder CLI、OpenCode 属会话建立后才拉目录的 agent"——`cli_session_options` 探测按 §7.2 的 lazy advertisement 坑处理。**探测参数直接抄 T3 `probe.ts` 常量**：探测会话 60s 超时（PROBE_TIMEOUT_MS）、命令/模型广告宽限 5s（COMMAND/MODEL_ADVERTISEMENT_GRACE）、模型目录分批 24 个/批、30s 批超时（MODEL_DISCOVERY_BATCH_*）、目录上限（模型 256 / 命令行 2048 字符 / id 128 / name 160）——探测会话用完即删。
- 解析顺序：绿便携 `binaries/`（与 micromamba/bun 同目录策略）→ `npm 全局 prefix/.bin`（Windows `%APPDATA%\npm`，macOS/Linux 常见前缀探测）→ `PATH`（`where`/`which`）。**禁止**把用户输入直接拼进 shell 字符串；含 `|;&><$\`` 的命令串直接拒绝报错。
- 自定义条目：用户可覆盖内置（改 command/args/env），也可新建 `"provider":"custom"`。

### 4.2 `process.rs`：进程与管道

- spawn：`tokio::process::Command`，`stdin/stdout piped`、`stderr piped`、`kill_on_drop(true)`、Windows `CREATE_NO_WINDOW`（后台运行）+ 登录命令单独 `CREATE_NEW_CONSOLE`（可见窗口）。
- 读写模型：writer 侧 `stdin.write_all(line + "\n")`；reader 侧任务 `BufReader::lines()` 逐行送 `acp.rs` 分帧；stderr 独立任务收集进环形缓冲（容量上限，如 256KB）供诊断事件。
- 终止：正常态 `session/cancel` + 进程退出；用户点停止/任务取消 → `script_cancel::kill_process_tree`（杀树，防孙进程残留）；空闲保活策略 = 会话结束即杀（每次 run 冷启动，不做进程池——简单、无僵尸、符合现有 per-run 生命周期）。

### 4.3 `acp.rs`：报文层

- 分帧 = 按行 JSON；`id` 自增计数；请求表 `HashMap<id, oneshot::Sender>`；**通知先于后续响应应用**（到达序语义）。
- 方法面（client → agent）：`initialize` / `authenticate` / `session/new`（configOptions 随建会话下发）/ `session/prompt` / `session/cancel` / `session/load`（可选，capability 声明后才可用）。
  ⚠️ **`session/set_config_option` 不是标准方法名**（T3 v1/v2 schema 均无此方法）：模型/mode 的运行期切换，v1 走 `session/set_session_mode`，**v2 已把 mode 从会话级移除**（v1 wire schema 是 mode 的事实源，T3 runtimeModel.ts 明注）。实施时以拉到的 provider schema 为准；v2 agent 的 mode 预设降级为"启动参数传"或向导隐藏该下拉（§5.2 步骤④同步）。
- **stopReason 全枚举（六态，含开放 string）**：`end_turn / max_tokens / max_turn_requests / refusal / cancelled` + 任意 string。translator 映射：end_turn→完成；cancelled→与本地取消去重后按用户取消；refusal→error 事件（文案透出 agent 原话）；**max_tokens / max_turn_requests → error 事件但文案区分"agent 内部上限"与"失败"**（任务没失败，是 agent 自己的多轮预算到顶——照原样透出，不吞成成功也不吓报）；未知 string→按 error 透传原文，不崩。
- 反向请求（agent → client）：`session/request_permission` → 上抛 translator → 审批卡；`fs/read_text_file` / `fs/write_text_file` → 直接执行（**cwd 边界校验**：拒绝越出 session cwd，参照 `exec.rs` F009 思路；写操作追加 stderr 日志环留痕）；`terminal/create` → **完整实现会话级终端**（T3 `clientTerminals.ts` 同等能力，478 行参照）：创建托管终端对象（id/命令/cwd/退出状态）、`terminal/output` 流式回传输出（含 exitStatus）、`terminal/wait_for_terminal_exit` 应答、`terminal/kill`、`terminal/release`；输出环形缓冲设上限（T3 `MAX_AGENT_TERMINAL_OUTPUT_CHARS` 同款）防内存膨胀；每会话并发终端数设上限。**这关系到功能完整性**：Grok/Devin 类 agent 确实会把命令跑在宿主终端里并回报输出，砍掉它 = 这类 agent 的工具卡只有"启动了"没有结果。
- 超时沿用现有双超时思想：握手 30s 硬超时；prompt 期间"无产出静默"超时与用户取消并发（`race_cancel` 同款语义）。

### 4.3b 协议版本兼容（v1 / v2 双版本）

- **握手协商**：initialize 请求带 `protocolVersion`；agent 应答其支持的版本。实现按"应答版本"分支 translator 与 schema 解析，**不假设单一版本**。T3 实测：`claude-agent-acp` 需要 `CLAUDE_AGENT_ACP_EXPERIMENTAL_V2=0` 才回落 v1（环境变量进 registry 目录的 envKeys）。
- **差异清单（实施时以生成 schema 对照，不靠记忆）**：
  | 项 | v1 | v2 |
  |---|---|---|
  | mode 切换 | `session/set_session_mode`，会话级 | **已移除**——mode 进 new/prompt 的 configOptions |
  | usage_update | 无 | `{ used, size, cost? }` |
  | fs 反向请求 | `fs/read_text_file` / `fs/write_text_file` | 同名保留 |
  | session/load | `load_session` capability | `sessionCapabilities.resume`（不回放历史）与 `load` 并存，语义不同 |
- **兼容矩阵落点**：registry.rs 每个内置提供商标注"实测支持的版本"，向导②探测时一并显示；未知版本按 v1 解析 + 未知字段透传不崩。

### 4.4 `auth.rs`：一键授权与状态

1. **探测顺序**：先 `initialize` 看 `authMethods`——agent 自管授权时走 `authenticate(methodId)`（如 Grok）；
2. **一键登录**：无 ACP auth 时执行内置目录的 `loginCmd`——Windows `CREATE_NEW_CONSOLE` 弹独立控制台（用户在其中完成浏览器跳转/设备码），macOS/Linux 弹出引导卡片显示可复制命令（用户在系统终端执行）；**不等待登录完成**（浏览器流时长不可控）；
3. **状态检查**：执行 `statusCmd`（如 `claude auth status`）解析 JSON/文本；无状态命令的提供商探测凭据文件（Gemini `oauth_creds.json` 等）；结果三态：`logged_in / not_logged_in / unknown`，向前端返回结构化原文摘要。

### 4.5 `translator.rs`：事件映射全表（本方案的核心契约）

| ACP 侧 | work-duo 侧 | 备注 |
|---|---|---|
| `agent_message_chunk` | `text_chunk`（`emit_text_chunk(done=false)` 语义经 `agent-event`） | 由 session_runner 统一发送 |
| `agent_thought_chunk` | `thinking_chunk`（`layer='exec'`） | 节流内建于 translator（80 字/150ms 合并，与现有 runtimeStore 同参数）；T3 语义参照：thought 与 message 是**同一会话流的平行通道**，但 v1 里 thought 积累进 assistant 消息（`runtimeModel.ts:2525` thought chunks 落 assistant text）——翻译时保留为独立思考流，不并入正文 |
| `tool_call`（id/kind/title/locations/input） | `tool_started`（ToolStep：`callId=id`，`toolName=title`，args=input） | 现有工具卡直接渲染 |
| `tool_call_update`（status/completed 内容/diff） | `tool_finished`（result=content）+ **完整 diff 渲染管线**：content[] 里 `type:"diff"` 的三种 patch 格式全支持（T3 `acpToolCallDiffPatch` 源码级）——`git_patch`（有 `@@` 头时重组 `diff --git a/… b/…` 头）、`unified`（oldText/newText 经 structuredPatch 生成 hunks，`formatPatch(FILE_HEADERS_ONLY)` 输出）、snippet/omitted（T3 判为 unpreviewable：不渲染预览，改由 checkpoint/运行档案承载全文）；diff 变更行数计入现有工具卡的 +N/-M 显示（`agent_run_change` 对 CLI 会话不落库——work-duo 未动文件，计数直接取 diff hunks）；编辑数上限 `ACP_V1_DIFF_MAX_EDITS=1000` 防事件循环卡死 |
| `plan`（entries） | `plan_generated` / PlanStep 事件 | 复用计划面板 |
| `usage_update`（used, size, cost?） | **新增** `agent-event` type `usage_update`（透传原字段名） | 唯一前端增补；轮次表 tokens 置 0，不做 session 累计（CLI 自有计费）；v1 agent 无此通知 → 用量条隐藏 |
| `available_commands_update` / `session_info_update` / `current_mode_update` | `status` 文本事件 | 会话标题/斜杠命令数等轻提示；`current_mode_update` 仅 v1（v2 已移除会话级 mode） |
| `session/request_permission`（options） | `EVT_APPROVAL` → 现有审批卡（kind `'other'`，args 含工具名与摘要）；**options 原样透传**（T3 纪律：native option id 不改写，每个请求必须可拒）——`allow_always` 类选项选中时记入本次 run 会话级白名单，后续同目标同操作命中白名单直接回 allow；`kind:'question'` 型 permission（T3 `extractPermissionQuestion`）映射为现有 choice 卡而不是审批卡 | 决策回传映射 ACP 响应；兜底=拒绝（沿 approval.rs 纪律）；**permission 到达时对应 tool_call 已在前置流里**——把 toolCall 信息并进审批卡（T3 `withTrackedPermissionToolCall`） |
| `stopReason`（六态+开放 string，见 §4.3） | end_turn→完成；cancelled→用户取消（去重）；refusal→error；**max_tokens / max_turn_requests→error 但文案注明"agent 内部上限"**；未知→error 透传原文 | cancelled 需与本地取消信号去重；**终态到达后先排空在途 update（2-3s 窗口）再杀进程**——agent 的收尾输出在 stopReason 之后仍会到达（T3 "work outliving a turn"） |
| transcript（全文回传序列） | `raw_messages_json` = ChatMessage 数组：user 文本→`role:user`；agent_message 聚合→`role:assistant`；tool_call/result→`role:assistant(tool_calls)` + `role:tool` 标准格式 | **保证 context.rs/round_compactor 链路兼容**；无法表达的块（thinking）不入 raw，进 `segments_json` |

**runMode 与 gate.rs 的映射决策**：CLI 智能体**不消费** `runMode`（UI 对 CLI 条目隐藏该开关）。理由：权限模型两套语义（work-duo 判"动作档位"，CLI 判"自身 mode"），硬映射会语义错配。CLI 内部权限 = CLI 自己的 mode（用户在向导④选定默认 mode，经 `session/set_config_option` 生效）+ 宿主审批卡（request_permission）。`gate.rs` 零改动。

### 4.6 `session_runner.rs` 与旁路接入

- `runtime.rs` 旁路（§1.2 插入点）：`if cfg.runtime_kind == Cli { cli::session_runner::run(...).await; /* 复用 run_health_gate 收尾体检 */ return; }`——意图分流、DAG、ReAct、工具注册表全部不进入。
- `config_loader.rs`：读 `runtime_kind`/`cli_config` 填充 `AgentRuntimeConfig` 新字段（`runtime_kind: RuntimeKind`、`cli_config: Option<CliAgentConfig>`）；`llm_*` 字段对 CLI agent 留空。
- 会话续接：同 `session_id` 再次运行时优先 `session/load`（agent 声明支持时）；不支持则重建 ACP 会话，首帧 prompt 前附历史摘要块（`previous_conversation` 风格），保证 CLI 侧连续性。
- 记忆：`memory_mode` 终态钩子照常执行（沉淀对象是轮次文本，与引擎无关）；召回背景拼进首条 prompt。

### 4.7 新增 Tauri 命令（薄壳，追加进 `commands.rs`）

```
cli_list_providers          → registry 目录 + 探测状态（installed/resolvedPath）
cli_probe_command           → 解析命令并返回绝对路径/错误
cli_login                   → 拉起登录（返回"已弹窗/需手动执行命令+文案"）
cli_auth_status             → 三态探测（logged_in/not_logged_in/unknown + 原文摘要）
cli_session_options         → 连接 agent 取 configOptions（模型/effort/mode 列表，向导④用）
```

对话复用既有 `run_agent_task`（config_loader 分流）；审批复用 `submit_approval_decision`；停止复用既有取消通道（translator 收尾时补发 `session/cancel`）。

---

## 5. 前端详细设计

### 5.1 列表页（`index.tsx`）

- L165-168 按钮：文案「构建智能体」，`navigate(agentNewPath)` 不变；其后新增「接入智能体」（`variant="soft"` 同款样式）→ `agentCliNewPath`。
- 卡片：`agent.runtimeKind === 'cli'` 时显示「CLI · {cliConfig.displayName}」徽标；编辑按钮路由到 CLI 配置页；「对话」按钮不变。

### 5.2 接入向导（`cli-wizard.tsx`，五步）

1. **选提供商**：内置卡片网格（图标+名+安装状态）+「本地自定义 ACP」表单卡。**表单功能全量对齐 T3 `AddProviderInstanceDialog` + `ProviderInstanceCard`（源码级，非字段名级）**：
   - **ACP 来源下拉**：`registry`（从 ACP Registry 选）｜`local`（本地命令）——T3 `settings.ts` 的 source 双值结构，local 全功能；registry 侧提供跳转链接（agentclientprotocol.com/registry）与 agentId 手填——两者都以 §4.1 目录与 §4.4 authMethodId 流程完成接入，不做站内在线搜索（§1.1 已声明）；
   - **可执行文件**（单行，如 `dsh`）：必填校验文案照抄 T3（"Executable is required."）；
   - **参数**：逐行一个原样传入的参数、按启动顺序排列，**禁止 shell 展开**（T3 docs 原话"literal arguments (one per row—no shell expansion)"）；
   - **变量**（env）：name/value/sensitive 三元行编辑器（T3 `ProviderEnvironmentSection`）——
     ① 变量名正则校验 `/^[a-zA-Z_][a-zA-Z0-9_]*$/`（不合法的行阻止提交）；
     ② sensitive 变量值脱敏显示（valueRedacted），提交时剥离 UI 草稿字段；
     ③ 空行（无名且无值且非 sensitive）不进提交集合；
   - **authMethodId 可选字段**（T3 同款）："默认选 agent 广告的第一个自管方法"，手工覆盖留 `auto` 占位——对应 §4.4 的 authMethods 优先策略；
   - **cwd**：T3 无此字段（cwd 跟随环境），work-duo 保留为可选（对接 workspace 绑定，缺省=对话时选择）；
   - **Executable override 语义**（T3 settings.ts commandPath）：Registry 条目允许用本机路径覆盖分发可执行文件而**保留其参数与环境**——内置目录条目同样吃这个字段，与"绿便携 binaries 优先"解析链衔接。
2. **命令确认**：`cli_probe_command` 结果——绿路径显示；未安装显示 installHint + 复制按钮（安装动作由用户在系统终端执行，work-duo 不代装 npm 包）。
3. **授权**：`cli_login` 按钮（Windows 弹控制台 / 其他平台显示复制命令）→「检查登录状态」调 `cli_auth_status` → 三态展示；`unknown` 允许继续（部分提供商探测不可靠）。
4. **模型/模式确认**：`cli_session_options` 拉 configOptions → 模型下拉 + 模式（mode/effort）下拉 + 免填默认值提示；存 `sessionDefaults`。**v2 agent 不渲染 mode 下拉**（协议已移除会话级 mode；`sessionDefaults.mode` 置空并在 UI 注明"该 agent 的模式由其自身管理"）。
5. **基本信息**：名称/头像/描述 → 保存 `agent_info`（`runtime_kind='cli'` + `cli_config`）。

### 5.3 对话页与 Token 展示

- `session/types.ts`：`AgentEvent` 联合新增 `{ type: 'usage_update'; contextTokens: number; costUsd?: number }`；`runtimeStore.ts` 存 `usageInfo` 字段（每次覆盖）。
- `message-ui.tsx`：会话头部/尾部用量条——CLI 会话显示「上下文 {contextTokens} · 费用 {costUsd}」（cost 缺省时只显示 tokens）；LLM 会话维持现有 usage 环不变。
- 对话输入、审批卡、计划面板、工具卡、停止按钮：**零改动**（事件契约复用）。

---

## 6. 实施顺序（S1→S5 为施工次序，全量交付，无分期取舍）

> 通用约束：遵循「先探索后修改」；每阶段结束跑 `cargo check` + 既有测试；红线 §2 全程有效；DDL 变更走 v53 三步（updater.sql 段 + init.sql 同步 + ddl-contract.test.ts 断言递增）。

**S1 协议与进程层（测试先行，纯 Rust，无前端）**
1. `agent/cli/` 目录骨架 + `process.rs`（双管道/分帧/杀树/取消）+ `acp.rs`（报文层/反向请求上抛）。
2. **fake ACP agent fixture**（`src-tauri/tests/fixtures/fake_acp_agent.mjs`：node 脚本模拟 agent——initialize 应答、流式 update、tool_call、request_permission、usage_update、stopReason 全覆盖）驱动集成测试：握手/流式/权限 allow-deny/取消/崩溃恢复。
3. 验收：`cargo test acp` 全绿；真实 `npx -y @zed-industries/claude-agent-acp` 手工握手成功（手测脚本或临时命令）。

**S2 会话循环与落库融合（数据层同阶段）**
1. v53 加列三步；`config_loader` 分支；`runtime.rs` 旁路；`session_runner.rs`（含 transcript→ChatMessage 适配、续接策略、记忆钩子）。
2. `translator.rs` 事件映射全表（§4.5）。
3. 验收：用 fake agent 完整跑通一次 `run_agent_task`——轮次落库、raw 可被 context 重建、审批卡能应答、停止按钮生效；**既有 LLM 智能体全场景回归不受影响**。

**S3 目录与授权（可与 S2 并行）**
1. `registry.rs`（内置目录 + 解析链）+ `auth.rs`（拉起/探测）+ 五个 `cli_*` 命令。
2. 验收：本机实测——Claude Code/Codex 至少各完成一次"探测→登录→状态 logged_in"；未安装时给出明确 installHint。

**S4 前端接入面**
1. 列表页双按钮 + 徽标；`cli-wizard.tsx` 五步向导；编辑路由分支；mapper/types。
2. 验收：从「接入智能体」到列表出现 CLI 智能体全程可用；构建向导对 CLI 条目不可达。

**S5 对话融合收尾**
1. `usage_update` 事件 + store + 用量条渲染；`status` 轻提示；崩溃/断流错误文案。
2. 验收：真实 Claude Code 会话——流式正文/思考/工具卡/审批/停止/Token 展示全链路；回归 §7.4 清单。

---

## 7. 测试方案

### 7.1 集成测试（fake agent fixture 驱动，S1 建、S2/S5 持续用）

覆盖场景：initialize 握手与 authMethods、authenticate 流、session/new 与 configOptions、流式 text/thought 增量、tool_call 全生命周期、request_permission allow/deny/always、usage_update、stopReason 三态、session/cancel、进程崩溃后错误路径、fs 请求越界拒绝。

### 7.2 单元测试

- `acp.rs`：分帧（粘包/半行）、id 配对、通知先于响应序；
  **边界情况清单直接参照 T3 `effect-acp/src/protocol.test.ts`（1498 行）的测试表**——粘包/半行/配对/通知序之外它还测了：解析失败不崩（decode_failed 通道）、string id 与 number id 混用、请求上下文传递；
- **Early Stop（T3 实证坑）**：在 agent 注册 prompt 前发 cancel 会被吞或卡死会话——`session_runner` 的取消路径 gate 在"首条 update 或 prompt 应答已到达"上；
- **Work outliving a turn（T3 实证坑）**：stopReason 之后 agent 仍会发 update（后台任务/子任务收尾）——终态处理先排空在途通知（短窗口）再杀进程；杀进程前给 stderr 环留最后一条诊断；
- **Lazy config advertisement（T3 实证坑）**：configOptions 可能延迟到会话打开后才广告——向导④与 `cli_session_options` 要等广告到达再展示，未广告的已存选项跳过而非报错；
- **探测必须打到真实可执行入口（2026-12-05 误判实录）**：Qoder CLI 的 ACP 入口在 npm 包 bundle 主 js，包装脚本（`qoder`/`qodercli`）help 无 ACP 字样——只查包装命令会误判"不支持 ACP"。registry 目录的 acpCommand 一律指向**最终执行体**；`cli_probe_command` 探测除 `--help` 文本扫描外，对"未命中 ACP 字样"的候选补一次真实握手（initialize 应答含 agentInfo 即算支持），双向确认后才写"不支持"；
- `translator.rs`：映射表逐行快照（ACP update → 期望事件序列；transcript → ChatMessage 数组比对）；
- `registry.rs`：解析顺序（绿便携/npm/.bin/PATH）、非法命令串拒绝；
- `auth.rs`：status JSON 解析、凭据文件探测、三态归一。

### 7.3 live 测试（可选开关，仿 Caret live test）

env 开关控制下用真实 `claude-agent-acp` 跑一轮 "pong" 往返（依赖本机登录态，不进 CI）。

### 7.4 手工验证清单（S5 验收）

- [ ] Claude Code：接入向导全流程（探测→登录→选模型）→ 对话（流式/思考/工具卡/审批/停止）→ Token 条显示
- [ ] Codex：同上（重点：ChatGPT 登录弹窗路径）
- [ ] 自定义 ACP：手填命令接入一个本地脚本 agent
- [ ] CLI 智能体编辑页不出现编排步骤；LLM 智能体编辑不受影响
- [ ] 多轮续接：第二次对话历史上下文成立（session/load 或摘要首帧）
- [ ] 停止后无残留进程（任务管理器核对 CLI 子进程树）
- [ ] diff 渲染：agent 回报 git_patch / unified / snippet 三种格式各自显示正确；>1000 编辑的大 diff 不卡界面（显示为 unpreviewable 提示）
- [ ] terminal/create：Grok 类 agent 的终端命令在 work-duo 内可见输出与退出状态；kill 后终端对象清理
- [ ] 回归：LLM 智能体对话/工具任务/取消/usage 环/小分队全不受影响

---

## 8. 风险与对策

| 风险 | 对策 | 兜底 |
|---|---|---|
| npm scope 漂移（@zed-industries vs @agentclientprotocol） | 目录常量化，实施时 `npm view` 校验；向导②展示 installHint 用户自装 | 目录项可覆盖（自定义条目机制） |
| CLI 未安装/版本不齐导致握手失败 | 向导②强探测；错误文案含 installHint | 手动执行命令兜底文案 |
| Windows 控制台弹窗被安全软件拦截 | 登录卡片同时给出可复制命令（用户系统终端自跑） | `unknown` 态允许继续 |
| ACP 版本演进（v1 字段增删） | 报文层对未知通知/字段**透传不崩**（serde 忽略未知字段）；握手时记录 agent 协议版本入日志 | 按提供商枚举做最小兼容矩阵 |
| raw_messages_json 适配失真破坏上下文重建 | translator 单测快照锁格式；fake agent 多轮场景验证 context 重建 | raw 为空时既有"user/assistant 文本重建"兜底天然生效 |
| usage_update 各家字段不齐（无 cost） | cost 可选渲染；tokens 恒有则显示 | 无 usage 事件则用量条隐藏 |
| 进程残留（孙进程） | 杀树 + 会话结束即杀策略 | 诊断环记录未终止进程警告 |
| v1/v2 版本漂移（mode 移除、usage 字段差异） | §4.3b 兼容矩阵 + 握手记录版本；向导按版本隐藏失效控件 | 未知版本按 v1 解析 + 未知字段透传不崩 |
| Early Stop（prompt 注册前取消被吞） | 取消 gate 在首条 update/应答到达（§7.2） | 超时（握手 30s 同款硬超时）后强制杀树 |
| stopReason 后输出截断（work outliving a turn） | 终态排空在途 update 2-3s 再杀树（§4.5） | 排空窗口内未到齐的 update 丢弃并记诊断 |

---

## 9. 与《API 直连改造升级方案》的边界

一句划界，防止施工串线：**API 直连方案改造的是"构建侧"的模型方言层（llm.rs 网关），本方案新增"接入侧"的智能体进程引擎（agent/cli/）——两者共享 agent_info 表与对话 UI，但代码路径零交集**（唯一接触点：`runtime_kind` 分流与 `AgentRuntimeConfig` 新字段）。施工顺序建议先落 API 直连方案阶段一（纯搬家，行为零变化），再动本方案 S1；两方案的 DDL 各占一个 SCHEMA_VERSION，不合并。
