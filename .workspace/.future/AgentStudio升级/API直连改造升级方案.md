# API 直连改造升级方案（OpenAI 兼容 + Anthropic 双协议）

> - 创建日期：2026-12-04
> - **v2 校订：2026-12-04**——按仓库现状逐条核对（核对记录见附录 A），修正 4 处事实偏差、5 处会导致施工卡住的设计漏洞，并补 §5 UI 界面适配全章。
> - 状态：**M1 主线进行中——阶段一/二/三代码面已落地（B07 `35b8b6f`、B08 `2cb9126`），主线未收口**；
>   余 **B14**（§5.3/§5.4/§5.5/§5.7/§5.8/§7.1 六处未落点）+ **B16**（§5.9 点验与交付说明）。
>   逐条实测证据见 §6 排期回填与 `.workspace/.qbot/task_2026-12-07.md`「M1 落点覆盖表」。
>   （12-07 19:0x 更正，**原记"方案定稿，未开工"已过期**）
> - 关联文档：`AgentStudio升级方案-v1.md`
> - 读者：先给用户看懂（是什么/为什么），再给 Coding Agent 施工（怎么做/怎么测）

---

## 0. 一句话摘要

把现在"只听得懂 OpenAI 方言"的对话网关 `llm.rs`，改成"一个翻译台 + 多个翻译员"：**台子**负责打电话的通用规矩（限流、重试、取消、超时、心跳、发流），**翻译员**只负责一家厂商的方言（端点、认证、请求体、SSE 字段）。对外接口一行不改，OpenAI 代码原样搬进一号翻译员，新增二号翻译员支持 Anthropic——之后接任何厂商都是"加一个翻译员文件"。

---

## 1. 是什么：现状盘点与问题诊断

### 1.1 现状：对话出口只认一种方言

`src-tauri/src/agent/engine/llm.rs` 是**对话补全的唯一出口**（注意射程：向量/重排/图片生成不在内，见 §1.4）。

```
useChatRun（前端）
  → invoke('run_agent_task')                    src-tauri/src/agent/commands.rs:141
    → load_config()（装配 AgentRuntimeConfig）   agent/engine/config_loader.rs:63
    → 意图分流 / 规划 / 执行 / 压缩 / 小分队
      intent.rs:145、planner.rs:128、pipeline.rs:1481/1580/1895、
      simple_chat.rs:144/202、round_compactor.rs:1234/1283、
      runtime.rs:1126、squad_orchestrator.rs:3281/3372/4367/4418/4501
      = 共 15 处调用点，分布在 7 个文件
    → events.rs agent-event 事件流 → 前端 runtimeStore → MessageList
```

**访问路径不统一（搬家时必须处理）**：多数调用方走 `runtime.rs:38` 的 re-export，但

- `simple_chat.rs:13` 直接 `use crate::agent::engine::llm::call_llm_stream`；
- `tool_round.rs:13` 直接 `use ...::llm::StreamOutcome`，`runtime.rs:39` 另有 `StreamOutcome` 的 re-export。

模块由 `llm.rs` 变 `llm/` 后这些路径仍解析（mod.rs 同名即可），但 **`llm/mod.rs` 必须同时 re-export `StreamOutcome`**，否则 cargo 当场挂。

**问题**：这个文件里"打电话的通用能力"（限流、重试、取消、超时、心跳、用量统计）和"OpenAI 方言"（URL 拼接、请求体格式、响应/SSE 解析）焊死在一起。想接 Anthropic，就得在 1200 多行的核心文件里到处开洞——这是风险点的真正来源。

### 1.2 关键代码事实（施工前必须知道的现状）

| 事实 | 位置 | 说明 |
|---|---|---|
| 非流式入口 `call_llm` | `llm.rs:164` | 签名 `(cfg, messages, tools, cancel) -> Result<(Value, (u64,u64)), String>`；返回的是**已归一化的 `choices[0].message` 层**（`:357-363`） |
| 流式入口 `call_llm_stream` | `llm.rs:555` | 内含 MAX_RETRY=1 重试 + 空响应重试 + `emit_llm_usage` 上报（`:590-592`） |
| 单次流式 `call_llm_stream_once` | `llm.rs:619` | 发 HTTP + 读 SSE；**通用件与方言在同一段里交错**（切缝见 §4.1） |
| 流结果结构 `StreamOutcome` | `llm.rs:417` | `content / reasoning / tool_calls / usage / cached_tokens`——**没有 finish_reason/stop_reason 字段** |
| SSE 增量解析 | `llm.rs:965` `absorb_stream_delta` | 只吃 `delta.*`，是天然的 backend 接缝 |
| 参数白名单投递 | `llm.rs:1026` `apply_llm_params` | 前端 camelCase → 线协议 snake_case；白名单不含 Anthropic 专用键 |
| URL 强拼 | `llm.rs:1068` `normalize_chat_url` | 非 `/v1` 结尾一律补 `/chat/completions` |
| 认证写死 | `llm.rs:260-262`、`:684-686` | 只有 `Authorization: Bearer` |
| 协议无关通用件 | 超时 `:37-82`、限流 `:99`（`WD_LLM_RPM`）、取消竞争 `:136/:143`、心跳 `:192-219`、双超时+取消并发 `:750-811`、reasoning 节流 `:850-862`、共享客户端 `:508` | **这些是实测换来的资产，重构时必须原样保留** |
| 请求体量日志 | `llm.rs:474-496`（在 `attach_cache_key` 内） | T4 的仪器：system/tools/messages 字符数 + 缓存键回读 |
| re-export | `runtime.rs:38-39` | 作者已预留"无感迁移"路径（`llm.rs:5` 注释） |
| 模型配置来源 | `config_loader.rs:120` | **不是 JOIN**：先读 `agent_info` 拿 `llm_id`，再单独 `SELECT base_url, api_key, model_name, config FROM models WHERE id = ?` |
| 运行时配置构造点 | `config_loader.rs:883` | **全仓唯一生产构造点**（另有 `run.rs:836` 测试用）——加字段只需改一处 SELECT + 一处装配 |
| 运行时配置结构 | `types.rs:211` `AgentRuntimeConfig` | `llm_base_url / llm_api_key / llm_model_name / llm_config`——没有协议字段 |
| 前端模型类型 | `src/core/file/model-file.ts:90-117` | `ModelConfig`；`PROVIDER_OPTIONS` 在 `:146-177`，**共 20 项**（非 22） |
| 模型表 | `src/assets/sql/init.sql:29-48` | `models(provider, name, model_name, base_url, api_key, app_id, api_secret, category, enabled, tool_calls, config, ...)` |
| 迁移机制 | `updater.sql:5-8` + `SqlService.ts:119-193` | 版本号 + **内容指纹双封存**（详见 §3.3，硬性三步） |
| 连通性探针 | `src/utils/modelTest.ts:51-99` | 按 URL 末尾关键字分支，**刻意不做路径拼接**（`:50` 注释），无 Anthropic 分支 |

### 1.3 三个风险点（为什么必须改）

1. **接新厂商 = 动核心**：Anthropic 的 URL、认证、请求体、SSE 全不同，现状只能塞 if/else，越塞越危险。
2. **厂商变规矩 = 全量回归**：OpenAI 逻辑散在网关各处，某厂商改字段，爆炸半径是整个文件。
3. **参数方言碎片化**：`reasoning` 各家叫法不同（`reasoning` / `reasoning_content` / thinking），现在在网关里手工归一，新协议进来只会更乱。

### 1.4 射程声明（v2 新增，原方案在此说错）

**`llm.rs` 不是全应用唯一的模型出口。** 以下四条链路各说各话，本次改造**不在射程内**：

| 链路 | 位置 | 协议自述 |
|---|---|---|
| 向量 + 重排 | `src-tauri/src/agent/knowledge/embedding.rs:23/:58/:72-73/:311-325` | 自带 `EmbeddingProtocol { OpenAi, Tei }` + `detect_protocol(base_url)` **URL 后缀嗅探** |
| 图片生成 | `src-tauri/src/agent/engine/native/image.rs:210-217` | 直接 `.bearer_auth()` + Images API 解析 |
| 连通性探针 | `src/utils/modelTest.ts:147/:248` | 前端自拼 `Bearer` + body，经 `invoke('http_probe')` 发出（`net.rs:90` 是通用转发，不懂协议） |
| 讯飞 TTS/STT | `src/core/model/iflytek.ts:82/:111` | 签名 WebSocket，与 HTTP 协议无关 |

由此得出一条**必须写进方案**的约束：`api_protocol` 是加在四类模型共用的 `models` 表上的，因此

> **`api_protocol` 只对 `category ∈ {text, multimodal}` 的行有语义。** embedding / rerank / image / stt / tts 行一律忽略该列（读侧不判、写侧不校验、UI 不展示），向量与图片协议仍由各自模块按现有方式决定。改动这四条链路属另一个方案，本方案不承诺。

### 1.5 顺手发现的既有缺陷（不在本方案范围，必须记账）

`runtime.rs:1129` 在 `call_llm` 已归一化的 message 上**又钻一次 `choices`** → 恒取空 → `forced_memory_settle` 每次都判"无可沉淀记忆"。本方案红线禁止改调用方，所以：

- 阶段一**不修**，但要在 §4.1b 的契约测试里把"返回值形状"钉住，让这条违例被机器看见；
- 记入台账，另起一轮修（同形状违例还有 `extract_llm_content` 的兼容兜底在掩盖它）。

---

## 2. 为什么这样改：设计原则（翻译台模式）

**架构一句话**：应用内部所有代码对着同一个标准说话；标准后面坐几个翻译员，一人精通一家厂商的方言。

```
                    调用方（intent / planner / pipeline / simple_chat / squad / compactor）×15
                          │  签名不变：call_llm / call_llm_stream
                          ▼
        ┌── engine/llm/mod.rs（台子：通用规矩）──────────────────┐
        │ 限流 · 重试 · 取消 · 双超时 · 心跳 · 代理 · usage 上报      │
        │ ★ HTTP 发送 + SSE 按行切分 + 超时/取消判定 留在台子        │
        └──────────────┬──────────────┘
                       │ 按 cfg.llm_protocol 分发
        ┌──────────────┴──────────────┐
        ▼                             ▼
 engine/llm/openai.rs           engine/llm/anthropic.rs
 ①build_request ②absorb_event ③finalize（三家同构，见 §4.1）
        │                             │
        ▼                             ▼
 POST /chat/completions        POST {base}/v1/messages
 Bearer 认证                    x-api-key + anthropic-version
 data: 行 SSE                   event: + data: 行 SSE
```

**五条设计红线（Coding Agent 必须遵守）**：

1. **对外签名不变**：`call_llm` / `call_llm_stream` 的函数签名、返回类型、错误语义（含"任务已被用户取消"字符串约定、空响应返回 `Ok(空 StreamOutcome)` 约定）一律不动。15 处调用点零改动。
2. **阶段一行为零变化**：第一步只做"搬家"，搬完后应用行为与今天完全一致，随时可以停。
3. **协议翻译全部隔离**：任何协议判断只允许出现在 `mod.rs` 的分发点和 backend 文件内部，禁止扩散到 pipeline / tool_round / events 等任何其他文件。
4. **通用规矩不许抄两遍**：HTTP 发送、双超时、取消并发、reasoning 节流、重试包装**只存在一份**（在 `mod.rs`）。backend 若发现自己要实现这些，即为设计违例，停下回报。
5. **零新增第三方 crate**（含 dev-dependencies：`src-tauri/Cargo.toml` 现在连 `[dev-dependencies]` 段都没有，本方案不新开）。集成测试用手写 `std::net::TcpListener` 起本地 mock（见 §7.2），**不引入 wiremock**。

---

## 3. 怎么做：模块划分设计

### 3.1 Rust 侧：`llm.rs` 单文件 → `llm/` 目录

| 新文件 | 职责 | 来源 |
|---|---|---|
| `engine/llm/mod.rs` | **台子**：`call_llm` / `call_llm_stream` 对外签名；通用件（限流/重试/取消/双超时/心跳/代理/usage 上报）；**HTTP 发送 + SSE 字节流按行切分 + 取消并发检查**；re-export `StreamOutcome`；按 `cfg.llm_protocol` 分发 | 由现 `llm.rs` 精简 |
| `engine/llm/protocol.rs` | 协议无关类型与契约：`LlmProtocol` 枚举（`OpenAi` / `Anthropic`，含 `parse` 回退）、`StreamOutcome`（从 `llm.rs:417` 迁入）、backend 三函数的类型别名、统一错误约定 | 新建（类型搬家） |
| `engine/llm/openai.rs` | 翻译员一号：端点规整、Bearer、请求体、参数投递、`absorb_stream_delta`、usage 读取 | 现有代码原样搬迁（§4.2） |
| `engine/llm/anthropic.rs` | 翻译员二号：消息转换、认证、SSE 状态机、usage/stop 映射 | 全新编写（§4.3） |

> 为什么不用 trait：对外契约本身已协议无关，两个 backend 用同签名自由函数 + 枚举分发即为最小侵入；真出现第三家再演进 trait，调用方依然无感。

### 3.2 运行时类型与装配链

`types.rs:211` `AgentRuntimeConfig` 新增字段——**用枚举而非 String**，让"未知协议"在类型上不可表示（回退发生在读侧，不在用侧）：

```rust
pub llm_protocol: crate::agent::engine::llm::LlmProtocol, // Default = OpenAi
```

- `config_loader.rs:120` 的 SELECT 追加 `api_protocol`；`:883` 构造点填充 `LlmProtocol::parse(&get_str(&m, "api_protocol"))`。
- **容错范式抄现成的**：同文件 `:890-892` 的 `run_mode` 注释与写法（"老库缺列时 get_str 回空串 → parse 落默认档，不因升级顺序意外放宽"）——本字段照此办理，未知值落 `OpenAi` 并 `tracing::warn!` 点名原值。

### 3.3 数据层：models 表加一列（**迁移是硬性三步，v2 修正**）

`updater.sql:5-8` 头部已写明规矩，`ddl-contract.test.ts:330-341` 用断言钉住。漏任一步 = 封版库不重放或测试当场红：

```sql
-- ① src/assets/sql/updater.sql 末尾追加（段头必须匹配测试正则 /-{5,}\s*v(\d+)/）：
-- ---------- v52：模型新增接口协议字段（API 直连改造） ----------
ALTER TABLE models ADD COLUMN api_protocol TEXT NOT NULL DEFAULT 'openai';

-- ② src/assets/sql/init.sql:5 头部标记递增：SCHEMA_VERSION: 51 → 52
--    并在 :29-48 models 建表语句内加同名列（与 ALTER 定义逐字一致）
```

```ts
// ③ src/assets/sql/ddl-contract.test.ts:337 硬编码断言同步改：
expect(version, 'init.sql 没有 SCHEMA_VERSION 标记').toBe('52')
```

> **号数以开工时实测 `init.sql:5` 为准**（12-04 排期时追加）：上面的 52 是按当前库 `SCHEMA_VERSION: 51` 推的。
> T8「移除小分队」同样要在 `updater.sql` 加一版 `DROP TABLE`，若它先落地就占掉 52 → 本改造取 53，①②③ 三处号数一起改，别照抄本文数字。

并在该测试内补一条 v52 用例（本仓已验证有效的机检路子，见该文件 `:345-346` 注释原话："这类表引擎侧是 sqlx 直写、前端是 mapper 直读，两边列名靠人记，拼错就是'跑了但永远空'——tsc 与 cargo 都查不出来"）：

- 断言 `init.sql` 与 `updater.sql` 两路建出的 `models` 表列集合一致（复用现成 `buildDb()` / `buildUpdaterDb()`）；
- 断言 `api_protocol` 默认值为 `'openai'`（不是 `''`）。

> 补充事实：`SqlService.ts:136-145` 有内容指纹兜底，只加 ALTER 不涨版本号也会重放一次。**但不要依赖它**——指纹重放后 `user_version` 仍封在 51，与"末段版本号=封存目标"的约定矛盾，正是 v43 漏列的成因。按三步做。

前端 `ModelConfig` 同步新增：

```ts
apiProtocol?: 'openai' | 'anthropic'   // 缺省 'openai'；localStorage 旧数据无此字段按 openai 处理
```

### 3.4 落点清单（同类全覆盖，v2 补全）

| 层 | 文件 | 改动 | 详见 |
|---|---|---|---|
| Rust | `engine/llm/{mod,protocol,openai,anthropic}.rs` | 拆目录 + 新 backend | §4 |
| Rust | `agent/types.rs:211` | 加 `llm_protocol` | §3.2 |
| Rust | `agent/engine/config_loader.rs:120/:883` | 读列 + 装配 | §4.4 |
| Rust | `mcp_server.rs:951` `agent_list_models` | SELECT 加 `api_protocol` | §4.6 |
| SQL | `init.sql:5/:29-48`、`updater.sql` 末段 | 三步迁移 | §3.3 |
| TS | `core/file/model-file.ts:90-117` | 加 `apiProtocol` + 协议选项常量 | §5.1 |
| TS | `core/mapper/model-mapper.ts:44/:66/:89` | 列 ↔ 字段读写 | §5.6 |
| TS | `src/types/database.d.ts:14` `ModelConfigRow` | 加 `api_protocol?` | §5.6 |
| UI | `pages/model-settings/components/ModelFormModal.tsx` | 协议下拉 + 联动 + 端点回显 + 参数置灰 | §5.2-§5.4 |
| UI | `pages/model-settings/components/ModelList.tsx:202-207` | 协议 chip（仅非默认显示） | §5.5 |
| UI | `pages/agent-studio/components/StepModel.tsx:135-140` | 向导选模型处标注协议 | §5.5 |
| UI | `components/model/paramFields.ts:93-102` | 字段描述加"协议适用性"元数据 | §5.4 |
| 探针 | `utils/modelTest.ts:51-99/:147` | Anthropic 分支 + 认证头 + 端点规整 | §5.7 |
| 展示 | `pages/agent-studio/runs.tsx:770-775` | 缓存文案点名协议 | §5.8 |

> **死文件提醒**：`src/pages/model-settings/components/paramFields.ts` 已无任何 import 引用（活的那份在 `src/components/model/paramFields.ts`，搬家记录见其 `:8` 注释）。改字段描述只改活的，别改错地方。

---

## 4. Rust 侧详细设计

### 4.1 台子 `mod.rs`：留下什么、翻译员做什么（**v2 重新划定切缝**）

**留在 mod.rs（协议无关，一行逻辑不改只换位置）**：

| 通用件 | 现位置 | 说明 |
|---|---|---|
| 超时三档（call / stream_total / stream_chunk） | `llm.rs:37-82` | env 可调 |
| 限流 `llm_rate_limit_wait`（`WD_LLM_RPM`） | `llm.rs:93-132` | 按 model 限速 |
| 取消竞争 `race_cancel` / `user_cancelled_err` | `llm.rs:134-162` | 错误串含"取消"是重试层判定依据，**禁止改文案** |
| 心跳 HeartbeatGuard | `llm.rs:192-219` | 长静默防误判挂死 |
| **HTTP 发送 + 状态码/错误体处理** | 现散在 `:267-311`、`:697-719` | 两协议共用（backend 只交 `RequestSpec`） |
| **SSE 字节流按行切分 + 双超时 + 取消并发** | 现 `:721-888` | 2026-09-23 实测（慢模型 90s 锁不释放）换来的，**只此一份** |
| reasoning 增量节流（80 字 / 150ms） | 现 `:850-862` | 防 Tauri 事件风暴，协议无关 |
| 重试包装 + 空响应重试 + `emit_llm_usage` | `llm.rs:555-613` | 台子职责，不进 backend |
| HTTP 客户端 `shared_client`（尊重 network_proxy） | `llm.rs:508` | 两协议共用 |

**为什么必须这样切（v2 修正说明）**：原方案 §4.1 让 backend"构造请求体 → 发请求 → 读 SSE → 增量回调"，等于把双超时、取消 select、reasoning 节流各抄一份进 `anthropic.rs`——与红线"通用件原样保留"直接冲突，将来改超时只改一边就是漂移。改由台子持有循环、backend 只做纯函数，Anthropic 分支自动继承全部实测调出来的兜底。

**backend 岗位说明书（三家同构的三个纯函数）**：

```rust
// protocol.rs 约定；两文件各自实现，无 trait
pub(crate) fn build_request(cfg, messages, tools, stream: bool)
    -> Result<RequestSpec, String>;              // { url, headers: Vec<(String,String)>, body: Value }
pub(crate) fn new_stream_state() -> Self::State;  // 各家聚合状态（Anthropic 需 block 状态机）
pub(crate) fn absorb_event(json: &Value, st: &mut State) -> (content_delta, reasoning_delta);
pub(crate) fn finalize(st: State) -> StreamOutcome;   // tool_calls 必须是标准 OpenAI 形状
// 非流式另需：fn parse_response(data: Value) -> Result<(Value /*assistant_message*/, (u64,u64) /*usage*/, Option<u64> /*cached*/), String>
```

### 4.1b 隐式契约显式化（v2 新增，否则"零改动"是空话）

`call_llm` 返回的 `Value` 与 `StreamOutcome` 是**跨文件隐式契约**，搬家时必须钉死：

1. 非流式返回的 message **必须**含 `content: string`（不能是多模态数组）与 `tool_calls: [{id,type:"function",function:{name,arguments:string}}]`；`reasoning` / `reasoning_content` 二选一存在即兼容现状。`llm.rs:365-411` 的"reasoning 模型返空回填 + content 规范化"语义属**台子**还是**openai.rs**？定死：归 backend 的 `parse_response` 负责（Anthropic 同样要做数组→字符串规范化），台子只保证错误路径。
2. `StreamOutcome.tool_calls` 的 `id` 缺省时用 `call_stream_{idx}`（`llm.rs:937`）——Anthropic 的 `tool_use.id` 天然有值，照此即可。
3. **机检**：新增 `#[cfg(test)] fn assistant_message_shape_is_protocol_independent()`，用两家的真实 fixture 各跑一遍，断言下游 `extract_llm_content`（`llm.rs:1087`）与 `parse_tool_call` 读到的键集合相同。这条测试就是 §1.5 那类违例的探测器。

### 4.2 `openai.rs`：搬运映射表（阶段一施工图）

| 现有代码 | 去向 |
|---|---|
| `normalize_chat_url`（`:1068-1079`） | `openai.rs`，改名 `normalize_endpoint`，与 Anthropic 版共用测试向量表（§7.1） |
| 请求体构造 + Bearer 头（`:221-262`、`:644-693`） | `openai.rs::build_request` |
| 状态码/错误体、字节流循环、双超时、取消 select（`:267-331`、`:697-888`、`:750-811`） | **`mod.rs`**（台子，不进 backend） |
| `absorb_stream_delta`（`:965-1011`）→ `absorb_event` | `openai.rs`（单测随迁） |
| `apply_llm_params` / `wire_value`（`:1026-1066`） | `openai.rs` |
| reasoning 布尔→字典归一（`:237-251`、`:661-675`） | `openai.rs` |
| `stream_options.include_usage`（`:650`） | `openai.rs` |
| `read_usage`（`:531-544`） | `openai.rs`（Anthropic 版另写，字段名不同） |
| `attach_cache_key`（`:458-497`） | **拆两个函数**，见 §4.5 |
| 响应 message 规范化 + reasoning 返空回填（`:357-411`） | `openai.rs::parse_response`（Anthropic 需自做等价规范化） |

**验收口径**：搬家后调用点清单 = §1.1 的 **15 处**（`grep -rn "call_llm\(_stream\)\?(" src-tauri/src --include=*.rs | grep -v engine/llm/` 计数须为 15，与 §1.1 逐行对得上）；全部现有测试通过；§7.4 回归清单全绿。

### 4.3 `anthropic.rs`：协议差异全表

#### A. 请求侧差异

| 维度 | OpenAI 兼容（现状） | Anthropic Messages（新实现） |
|---|---|---|
| 端点 | 强补 `/chat/completions` | **算法（不靠举例）**：去尾部 `/`；已以 `/v1/messages` 结尾 → 原样；以 `/v1` 结尾 → 补 `/messages`；其余 → 补 `/v1/messages`。故 `api.anthropic.com`、`api.anthropic.com/v1`、`…/v1/messages`、`api.deepseek.com/anthropic`、`api.deepseek.com/anthropic/v1` 五种输入全部正确（DeepSeek 真实路径是 `POST /anthropic/v1/messages`，已核官方文档） |
| 认证 | `Authorization: Bearer` | `x-api-key` + `anthropic-version: 2023-06-01` |
| system | messages 数组内 `role:"system"` | **顶层 `system`**：提取全部 system 消息按序 `"\n\n"` 合并；合并后为空则**不发该字段**（空串会被拒） |
| max_tokens | 可选 | **必填**：取 `llm_config.maxTokens`（经 `apply` 同规则投递），缺省兜底 4096 并 `warn` 点名 |
| 工具定义 | `{type:"function", function:{name,description,parameters}}` | `{name, description, input_schema}`（`parameters` → `input_schema` 直搬） |
| 工具调用消息 | assistant 内 `tool_calls` | assistant content 数组内 `{type:"tool_use", id, name, input}`；`arguments` JSON.parse 为 `input`，失败保留原文本 + `warn` |
| 工具结果消息 | `role:"tool", tool_call_id` | `role:"user"` + `{type:"tool_result", tool_use_id, content:[{type:"text",text}]}`；**同一 assistant 轮并行的 N 个 tool 结果必须合并进同一条 user 消息**（pipeline 一轮多工具是常态，见 `protocol.rs:78` 现有配对补齐逻辑，转换时按 tool_use_id 分组） |
| 参数 | temperature/top_p/stop | `stop` → `stop_sequences`（数组）；`top_k` 支持；**`frequency_penalty` / `presence_penalty` Anthropic 不支持** → 丢弃 + `warn`（见 §5.4 UI 置灰，别重演"设了等于没设"） |
| tool_choice | `auto`/`none`/`required`/指定函数 | `{type:"auto"}`/`{type:"none"}`/`{type:"any"}`/`{type:"tool",name}` |
| 缓存 | `prompt_cache_key` | 请求侧 `cache_control:{type:"ephemeral"}` 本期**不做**（记 §9 待确认）；响应侧 `usage.cache_read_input_tokens` 要读 |

#### B. 响应侧差异

| 维度 | OpenAI 兼容 | Anthropic |
|---|---|---|
| 正文 | `choices[0].message.content` | content 数组：`type:"text"` 拼接 → content；`type:"thinking"` 拼接 → reasoning（**签名限制见 §4.3D**） |
| 工具调用 | `message.tool_calls` | `type:"tool_use"` → **转标准 OpenAI tool_calls**（`{id,type:"function",function:{name,arguments:JSON.stringify(input)}}`），保证 tool_round 零改动 |
| usage | `usage.prompt_tokens / completion_tokens` | `usage.input_tokens / output_tokens`；`cache_read_input_tokens` → `cached_tokens`（**保持 `Option` 语义**：Anthropic 未开 cache_control 时该字段缺失 → 记 `None`，不得塌成 0，理由见 `llm.rs:428-436` 注释） |
| ~~stop_reason 映射~~ | — | **本期不做（v2 删）**：`finish_reason` 在 `llm.rs:357-363` 已被丢弃、`StreamOutcome` 无对应字段、无调用方读取。加它 = 破红线 1。留 §9 待确认 |

#### C. 流式 SSE 差异（核心工作量）

OpenAI 是纯 `data:` 行；**Anthropic 是 `event:` + `data:` 成对**。台子按行切分后把 `data:` 的 JSON 交给 `absorb_event`，backend 维护 block 状态机：

```
message_start          → usage.input_tokens
content_block_start    → 按 index 开块（text / thinking / tool_use{id,name}）
content_block_delta    → 按 index 分发：
    text_delta         → 返回 content_delta，由台子经 on_text 回调上报
    thinking_delta     → 返回 reasoning_delta，走台子的 80字/150ms 节流（勿自行 emit）
    input_json_delta   → 累积 partial_json 到对应 tool_use 块
content_block_stop     → 块收尾（tool_use 解析累积 JSON）
message_delta          → usage.output_tokens
message_stop / ping    → 结束 / 忽略（ping 天然满足 chunk_timeout 语义）
error                  → 转 Err（含"取消"以外文案，保证被重试一次）
```

**事件名（v2 修正，原方案写的是不存在的常量）**：前端流式事件是 `EVT_AGENT_EVENT = "agent-event"`（`events.rs:512`）里的 `text_chunk` / `thinking_chunk`，由 `emit_text_chunk`（`events.rs:653`）/ `emit_thinking_chunk`（`events.rs:734`，带 `layer: plan|exec|selfcheck`）在**调用方**发出。网关只做 `on_text` / `on_reasoning` 回调，**不认识事件名、不涉及 events.rs**——这正是红线 3 的边界，改协议不需要动事件层。

心跳/超时/取消由台子提供，Anthropic 分支零改动继承（`llm_stream_chunk_timeout` 语义=两个 SSE 事件间最大间隔，对 Anthropic 同样成立）。

#### D. Extended thinking 与工具调用的硬约束（v2 新增，原方案会 400）

Anthropic 开启 thinking 且该轮产生 `tool_use` 时，后续请求**必须把该 assistant 轮的 thinking block（含 `signature`）原样回传**；否则官方端点返回 400。本方案的 `content`/`reasoning` 是拍平字符串，签名与块序无处存放。定死处置：

- **阶段二**：thinking 仅用于**无工具轮**（simple_chat / 意图 / 提炼 / 压缩）；带工具时（`tools` 非空）**强制不带 thinking 参数**并 `info` 点名"本轮带工具，已关闭扩展思考（签名回传未实现）"。
- **阶段三**：若要在 Anthropic 上同时拿思考与工具，须给 backend 的 stream state 增加块序/签名保留，并让历史回传能重建 thinking block——届时按 §4.1b 契约测试扩形，不得改调用方。
- 附带约束（官方）：`thinking.budget_tokens ∈ [1024, max_tokens)`，且开 thinking 时 `temperature`/`top_p`/`top_k` 必须保持默认（本方案取值即默认 1）。缺省 `budget_tokens = min(max_tokens - 1, 4096)`，不足 1024 则整段关闭 thinking 并 warn。
- 真机核对项（DeepSeek 兼容层）：官方文档称其兼容层会忽略 `top_k` 等字段，`thinking` 支持情况需实测确认 → 列入 §7.3 手工清单，不能凭文档断定。

### 4.4 config_loader 变更

`config_loader.rs:120` SELECT 追加 `api_protocol`，`:883` 装配处按 §3.2 的 `run_mode` 同款式回退。llm_id 为空时（`:117` 分支）走 `LlmProtocol::default()`。

### 4.5 `attach_cache_key` 拆分（v2 新增，防"零读数"）

现函数（`llm.rs:458-497`）同时干两件事：塞 `prompt_cache_key` + 打请求体量日志（system/tools/messages 字符数，T4 的仪器）。原方案说"Anthropic 分支不调用"→ Anthropic 链路体量归零，等于把仪器拆了。改为：

```rust
fn log_request_shape(body, cfg, messages, tools, via)  // 协议无关，两家都调（含 llm_protocol 字段打印）
fn set_prompt_cache_key(body, cfg)                     // 仅 OpenAI 分支调
```

并保证 Anthropic 分支日志里 `cached=网关未报` 与 `cached=0` 可区分（沿用 `read_usage` 的 Option 纪律）。

### 4.6 MCP 控制面同步（v2 新增）

内建 MCP 是本产品的对外控制面，外部 Agent 需要看得见协议：`mcp_server.rs:951` 的 `agent_list_models` SELECT 加 `api_protocol`。改后重跑仓库自带的契约机检 `mcp-contract-check.mjs`，确认契约快照同步。

---

## 5. UI 界面适配（v2 新增全章）

设计语言沿用现有模型页：单一强调色、页签无下划线、浮岛卡片、竖排表单、宽屏不居中（`ModelFormModal.scss` / `ModelList.scss` 现有变量为准，**不新增配色**）。文案纪律：可见文案不得出现"示例/模拟/默认假数据"字样，提示只陈述真实行为。

### 5.1 类型与常量（`core/file/model-file.ts`）

```ts
export type ApiProtocol = 'openai' | 'anthropic'

/** 接口协议选项。与"服务商"（品牌，20 项）解耦：协议只有两种方言，
 *  且 provider=custom 的中转站完全可能说 Anthropic 方言。 */
export const API_PROTOCOL_OPTIONS: ReadonlyArray<{ value: ApiProtocol; label: string }> = [
  { value: 'openai',    label: 'OpenAI 兼容' },
  { value: 'anthropic', label: 'Anthropic Messages' },
]

/** 仅这些分类存在"对话协议"语义；其余分类的表单不展示协议、后端忽略该列（§1.4）。 */
export const CHAT_CATEGORIES = ['text', 'multimodal'] as const

export interface ModelConfig {
  // ...现有字段全保留...
  apiProtocol?: ApiProtocol   // 缺省 'openai'
}
```

`createEmptyModel()`（`:180` 起）为 text/multimodal 草稿写入 `apiProtocol: 'openai'`。

### 5.2 接入/编辑弹窗（`ModelFormModal.tsx`）

**布局落点**：基础信息 `mfm__grid`（两列）内，「接口协议」放在**服务商右侧**，与服务商同一行；模型分类在首行 `mfm__span-2`，故顺序为：模型分类 → 展示名称/服务商 → **接口协议**/… 。

```
模型分类  [ 文本模型            ▾ ]           ← mfm__span-2
展示名称  [ ... ]        服务商 [ Anthropic ▾ ]
接口协议  [ Anthropic Messages ▾ ]  ←（仅文本/多模态分类出现）
API Base URL [ ... ]                ← mfm__span-2，下方新增"最终请求端点"回显
```

三条联动规则（`patch({provider})` 处）：

1. 分类切到非 `CHAT_CATEGORIES` → 隐藏协议下拉，且提交时强制 `apiProtocol='openai'`（该列对此类行无语义，不留脏值）。
2. 服务商选 `anthropic` → 协议自动切 `anthropic`；**用户手动改过协议后不再联动**（用一个 `protocolTouched` 局部 state 记住），中转站场景（provider=custom + Anthropic 方言）靠手动选，符合真实用法。
3. 服务商切到 `iflytek`（三件套分支，`:98/:244`）→ 隐藏协议下拉与"最终请求端点"回显（走签名 WebSocket，`:254` 现有 hint 已说明），原方案"隐藏干扰提示"含糊，这里定死：讯飞分支**不出现协议相关任何控件**。

### 5.3 Base URL 语义与"最终请求端点"回显（v2 关键决策）

> **〔12-07 22:4x B14 步 1 已落〕** `src/utils/modelTest.ts:51` 新增导出 `resolveEndpoint(base, protocol)`（§4.3A 五条算法的 TS 版）；`ModelFormModal.tsx:352-372` 的「最终请求端点」回显行与探针共用同一个函数 ⇒ 表单回显 = 探针请求 = 引擎请求三处同形；Base URL 校验补 scheme + 主机名（`ModelFormModal.tsx:49-55`，讯飞分支不查）。逐条 file:line 见任务单「M1 落点覆盖表」§5.3 行。

**现状不一致**（实测）：UI hint 写"填写可直接调用的完整地址（含端点路径），不做拼接"（`:299`），探针确实不拼（`modelTest.ts:50`），但 Rust 的 `normalize_chat_url` 会补 `/chat/completions`。同一个 URL，探针失败而引擎能跑。

本方案统一口径为**两协议都可填根地址或完整地址，由代码补全端点路径**，并把差异变成用户看得见、可亲手点验的东西：

- 协议为 `anthropic`：placeholder = `https://api.anthropic.com/v1/messages`；hint = `可填站点根地址或完整端点地址，系统自动补全 /v1/messages`。
- 协议为 `openai`：placeholder 保持现状；hint 同上句式改 `/chat/completions`。
- **新增回显行**（Base URL 下方，`.mfm__hint` 同款中性文字，非输入框）：实时用前端 `resolveEndpoint(baseUrl, protocol)` 算出并显示

  ```
  最终请求端点  https://api.deepseek.com/anthropic/v1/messages
  ```

  该函数即探针要用的同一个函数（§5.7），表单回显 = 探针请求 = 引擎请求三处同形。
- 校验：Base URL 非空且能解析出 `https?://` 主机名，否则 `errors.add('baseUrl')`。

### 5.4 分类参数按协议置灰（防"设了等于没设"重演）

> **〔12-07 22:4x B14 步 2 已落〕** `src/components/model/paramFields.ts:36/:45` 两个元数据 + `:59` 唯一判据出口 `paramDisabledReason`（组件内零协议分支）；`ParamFieldsForm.tsx` 新增 `protocol` / `thinkingEnabled` 与右侧原因文案，`ModelFormModal.tsx:459`、`StepModel.tsx:202` 都传。**一条判据按实况收窄**：`disabledWithThinking` 只在 `protocol==='anthropic'` 生效（依据就是 §4.3D 的官方端点硬约束；OpenAI 兼容侧 `reasoning` 不影响温度，一并置灰就成了"对真生效的参数说不生效"）——见任务单改口㉔，有单测钉住。

Anthropic 不支持 `frequencyPenalty` / `presencePenalty`，且开 thinking 时 `temperature` / `topP` / `topK` 必须保持默认。做法：给字段描述加元数据，**不动表单组件逻辑分支**（同类落点全覆盖，靠数据驱动）：

```ts
// components/model/paramFields.ts 的字段项新增：
unsupportedProtocols?: ApiProtocol[]        // 该协议下置灰并说明
disabledWithThinking?: boolean              // 开深度推理时置灰
```

`ParamFieldsForm.tsx` 新增可选 prop `protocol?: ApiProtocol` 与 `thinkingEnabled?: boolean`，`ModelFormModal` 与向导（`StepModel.tsx`）都传。置灰控件右侧文字：`Anthropic 协议不支持` / `深度推理开启时不生效`。

> 为什么必须做：M2-5 刚治过一次"向导里给角色调的温度等于没调"（`llm.rs:1016-1024` 注释原话）。让 UI 显示一个永远不进请求体的滑块，就是同一个坑的第二次。

`reasoning` 开关（`:100`）文案随协议变化：Anthropic 下标签改「深度推理（thinking）」，并按 §4.3D 标注"带工具的任务轮不启用"。

### 5.5 模型卡片与智能体向导

> **〔12-07 22:4x B14 步 3 已落〕** `StepModel.tsx:135-145` 选项标签追加 `· Anthropic`（禁用行同样带）；卡片 chip 一侧（§5.5 前半）判据同步换成 `ModelList.tsx:208` 的 `normalizeApiProtocol(m)`，与保存口/向导同源。

- **模型列表卡片**（`ModelList.tsx:202-207` 现有 chip 区）：仅当 `apiProtocol === 'anthropic'` 时追加一枚中性 chip `Anthropic`（与 `provider` / `category` / 工具 chip 同款 `.model-card__chip`）。**默认 openai 不显示**——每张卡多挂一个"OpenAI 兼容"是无效信息。
- **智能体向导步骤 2 选模型**（`StepModel.tsx:139`）：选项标签在 Anthropic 模型后追加 `· Anthropic`，即 `名称 · model_name · Anthropic`。角色绑定的是"哪套方言"，不标注就等于让用户盲选。

### 5.6 持久化（`core/mapper/model-mapper.ts`）

- `:44` 列清单加 `'api_protocol'`；`:66` `modelToRow` 写 `m.apiProtocol ?? 'openai'`；`:89` `rowToModel` 读 `r.api_protocol ?? 'openai'`（**空串/未知值也归 'openai'**，与 Rust 侧 parse 回退同口径）。
- `src/types/database.d.ts:14` 的 `ModelConfigRow` 加 `api_protocol?: string`。
- localStorage 降级路径：旧 JSON 无字段 → 读侧兜底 `'openai'`。

### 5.7 探针（`utils/modelTest.ts`）

> **〔12-07 22:4x B14 步 1 已落〕** `resolveProbe` 现签名 `(url, modelName, config, protocol, category)` 并已 export（供单测复用）；对话类**先按协议分发**（anthropic 分支排在所有 URL 关键字判断之前），URL 由 `resolveEndpoint` 补全；非对话类保持"按末尾关键字、不拼路径"。404 归因句点名「接口协议」下拉（`:287`）；文件头那句"不做任何路径拼接"的注释与实现一起改。

- 新增 `resolveEndpoint(base, protocol)`：算法即 §4.3A 那五条规则（TS 版），**并被 §5.3 的表单回显复用**；与 Rust 侧靠 §7.1 的共享向量表防漂移。
- `resolveProbe`（`:51`）签名加 `protocol` 参数；分支优先级：**`protocol === 'anthropic'` 且分类属 `CHAT_CATEGORIES` 时最先命中**（必须排在所有 URL 关键字判断之前，否则 `api.deepseek.com/anthropic` 这类地址会一路穿过 `/embed`、`/rerank`、`/images` 各分支，最终落到 `:98` 的默认对话分支——用 OpenAI 报文打 Anthropic 端点，探针结果与真实链路双向失真）。
- 请求：`POST`，headers `x-api-key` + `anthropic-version: 2023-06-01`（`buildHeaders` `:147` 现只拼 Bearer，需按协议分派），body `{model, max_tokens: 1, messages:[{role:"user",content:"ping"}]}`。
- 判定：200 且响应含 `content` 数组 → 成功；401/403 → 密钥问题；400 且报文含 `max_tokens` → 参数问题；404 → 提示"协议类型与站点不符，请检查接口协议下拉"。
- `net.rs:90` 的 `http_probe` 保持协议无关（只转发 url/method/headers/body），**不改**。

### 5.8 运行成本展示（`pages/agent-studio/runs.tsx:770-775`）

> **〔12-07 22:4x B14 步 4 已落；本节原判据被实测推翻〕** 网关实测回 `usage.cache_read_input_tokens: 0`，按 `read_usage` 的 Option 纪律是 `Some(0)` ⇒ UI 显示 0 而不是"网关未报"，**"判据不改"这句不成立**。现判据三态（未报 / 报 0 / 报 >0），出口是纯函数 `src/core/mapper/run-cost.ts:436 cacheVerdictText(cost, protocol?)`，渲染在 `runs.tsx:812`；归因句只在能唯一回查到协议时追加（`model-file.ts:192 pickProtocolByModelName`）。**标题里的 `:770-775` 是 B02 之前的位置**，实测原缓存格在 `:792-800`（任务单改口㉑）。

现有逻辑已把 `cachedPromptTotal === undefined` 显示为"网关未报"，Anthropic 分支（无 cache_control）天然落这一格、不会误报 0，**无需改判据**。只补一句归因，避免误读成"网关坏了"：该文案在有 `api_protocol='anthropic'` 的 run 上追加 `（Anthropic 协议需显式 cache_control 才计入缓存，本期未启用）`。

### 5.9 UI 验收清单（用户可亲手点验）

> **〔12-08 00:55 B16 已逐条真机点验〕** 上面 8 条 + 本单追加的 9~11 条共 **11 条，10 条实拍通过**（9223 WebView2 CDP，截图 `E:\Codes\ABC\wd-ui-shots\1207-B16\00~22.png`）。**第 8 条判红**：实测弹窗 `scrollHeight 1319 / clientHeight 720`，把新增的端点回显行整行遮掉后仍是 `1273 > 720`——**"新增两行仍在一屏内"这个前提在本章改造之前就不成立**（表单长，不是这两行撑爆的），真正的修法要动分类参数区排布密度，属新需求不入本方案，见任务单改口㉘。第 7 条原文的 `PRAGMA user_version = 52` 也已过时：现值 **54**（v53 被 B08 占、v54 被 B18-A 占）。

1. 新增模型 → 分类选"文本模型"、服务商选 Anthropic → 协议**自动**变 Anthropic，且立刻看得到"最终请求端点 = https://api.anthropic.com/v1/messages"。
2. 手动把协议改回 OpenAI 兼容 → 再切服务商再切回来，**协议不再被自动改写**（记住手动值）。
3. 分类切到"向量模型" → 协议下拉消失；保存后重开仍为向量、无残留 Anthropic 标记。
4. 协议 Anthropic → 频率惩罚/存在惩罚滑块**置灰**并显示"Anthropic 协议不支持"；开深度推理 → 温度/Top P/Top K 置灰。
5. 保存后在模型列表卡片上看到 `Anthropic` chip；智能体向导步骤 2 的模型选项后带 `· Anthropic`。
6. 点「测试连通性」→ DeepSeek 端点通过；把协议故意改成 OpenAI 兼容 → 探针失败并提示"协议类型与站点不符"，不是笼统的 HTTP 404。
7. 用旧库（升级前建的模型）打开编辑器 → 协议显示「OpenAI 兼容」且功能正常；SQLite `PRAGMA table_info(models)` 能看到 `api_protocol`，`PRAGMA user_version` = 52。
8. 全程不出现滚动条撑爆弹窗（`Modal width="50%"` 下新增两行控件仍在一屏内），且宽屏下表单不居中收窄。

---

## 6. 实施步骤：三个阶段任务卡（给 Coding Agent）

> 通用约束：先探索后修改，探索阶段只读；每阶段末跑 `cargo check` + `pnpm vitest run src/assets/sql/ddl-contract.test.ts` + 相关单测；**禁止改 `call_llm` / `call_llm_stream` 对外签名与错误文案**；禁止在 backend 之外出现协议判断；backend 禁止自己实现超时/取消/重试（红线 4）。
>
> **排期落点（12-04）**：阶段一 = 任务单 `.workspace/.qbot/task_2026-12-04.md` 的 **B07**，阶段二/三 = **B08**，两批标 `待排期`。
> 前置两条硬约束 + 一条择优：① T8 移除小分队先落地（决定调用点基线，且与 `mcp_server.rs` 冲突，不能并行）；
> ② 不在跑真任务的会话期间动 `src-tauri/**.rs`（重编译会打断运行）；
> ③ 择优——T7-4 重放器若已落地，阶段一的"行为零变化"就用重放判据（零 token）；未落地则退回跑一次真任务比对事件流。
>
> **排期与实况回填（12-07 19:0x，取代上面 `待排期`）**：本方案是一条主线 **M1**，四批一号段连续——
> **B07 阶段一**（已完成 `35b8b6f`，重放 9/9）、**B08 阶段二/三代码面**（已完成 `2cb9126`，fixture 档）、
> **B14 §5/§7.1 未落点补齐**（待执行）、**B16 §5.9 点验 + 冒烟 + 交付说明**（待执行）；§7.3 真机清单待用户给 key，按"未确定不入单"另立号。
> **12-07 22:47 值守棒回填**：**B14 已完成（代码面收口，七笔 `5fd6889`…`9e2f2f3`）**——下面点名的 §5.3 回显行、§5.4 置灰、§5.5 向导标注、§5.8 三态与归因句、§5.7 探针按 `protocol` 分发、§7.1 三处读点**全部转 ✅**（逐条 file:line 见任务单覆盖表）。本方案仍**未收口**：只剩 **B16**（§5.9 十条真机点验 + 网关真 key 对话 + 交付说明）与 §7.3 第 1/2 条（Anthropic 官方端点、DeepSeek 兼容层真机）。
> **B08 的"已完成"不等于本方案收口**：19:0x 逐条 grep 实测，§5.3 端点回显行、§5.4 参数按协议置灰、
> §5.5 向导标注、§5.8 成本文案**四处未落**，§5.7 探针只落了认证头（`resolveProbe` 无 `protocol` 入参，仍按 URL 后缀嗅探，
> 故根地址形态 `https://api.anthropic.com` 的探针会用 OpenAI 报文打 Anthropic 端点），§7.1 的
> `src/assets/test/endpoint-vectors.json` **已建但未入库、零运行时消费者**（两侧 Rust 测试各抄字面量）。
> **每条落点的实测证据（file:line）与批次归属见** `.workspace/.qbot/task_2026-12-07.md` 的「M1 落点覆盖表」——
> 判本方案做完没有只看那张表，本文件的章节存在性与批次"已完成"字样都不构成完成证据。

### 阶段一：纯搬家（OpenAI backend 提取，行为零变化）

1. 建 `engine/llm/` 目录：`mod.rs` / `protocol.rs` / `openai.rs`，按 §4.1 切缝与 §4.2 映射表搬代码（先搬类型与通用件，再搬 backend 三函数）。
2. `runtime.rs:38-39` re-export 路径不变；`llm/mod.rs` 须 re-export `call_llm` / `call_llm_stream` / `StreamOutcome` 三个符号（`simple_chat.rs:13`、`tool_round.rs:13` 是直连引用）。
3. 原 `#[cfg(test)]` 单测（`:1101-1218`）随迁到对应新文件，全部保持通过；新增 §4.1b 的形状契约测试。
4. **搬家自证（机检，不靠人眼看）**：阶段一提交前后各跑一次 §4.2 验收口径的调用点 grep，条数须为 15 且文件集合不变（**若 T8「移除小分队」已先落地，此数按收口后实测重钉：5 处在 `squad_orchestrator.rs`，删后为 10 处 / 6 文件**）；`openai.rs` 里的 SSE 解析函数与 `absorb_stream_delta` 旧实现做逐字节 diff（搬家阶段应为纯移动，除函数签名外无内容差异）。
5. **验收**：`cargo check` 零错误零新 warning；单测全绿；§7.4 回归清单全绿。
6. **禁止**：本阶段不新增任何 Anthropic 代码/字段/UI。做不完 Anthropic 可以永远停在阶段一，应用无损。

### 阶段二：Anthropic backend + 全链路打通

1. `types.rs` 加 `llm_protocol`（枚举）；`config_loader.rs:120/:883` 读列填充（§3.2 容错范式）。
2. DB 三步迁移（§3.3）+ `ddl-contract.test.ts` 补 v52 用例 → 测试须先红后绿。
3. `mod.rs` 分发点接 `anthropic.rs`，先做最小面：无工具、流式 + 非流式、system 提取、usage 映射。
4. 补 §4.3A/B 全部转换规则；thinking 按 §4.3D 的处置（带工具轮强制关闭）。
5. 前端：§5.1-§5.4（类型 + 表单 + 端点回显 + 参数置灰）。
6. **验收（fixture 为主门禁）**：§7.1 向量表与 §7.2 mock 全绿 → 再跑 §5.9 点验清单 1-5 → 有真 key 时补 §7.3。**没有 Anthropic/DeepSeek key 时，阶段二不得标"完成"，只能标"fixture 通过、真机待验"**（`AgentRuntimeConfig` 侧留 `info` 日志可自证发出的是 Anthropic 报文）。
7. **禁止**：不改 `simple_chat.rs` / `pipeline.rs` / `tool_round.rs` / `events.rs` / `protocol.rs` 任何一行——若发现"必须改"，说明设计有误，停下回报，不要顺手改。

### 阶段三：工具调用 + 探针 + MCP 同步

1. Anthropic 工具轮全流程：tool_use → tool_round 执行 → tool_result 合并回传（§4.3A 的"同轮多结果合并"）→ 续答。
2. 探针分支（§5.7）+ 模型卡片/向导标注（§5.5）+ 成本文案（§5.8）。
3. MCP：`mcp_server.rs:951` 加列（§4.6）+ 重跑 `mcp-contract-check.mjs`。
4. （可选）模型列表拉取：OpenAI `GET /v1/models`、Anthropic `GET /v1/models`（headers 同 Messages），按协议分支；仅填充 model_name 候选，不自动创建。
5. 文档收尾：本方案与 `AgentStudio升级方案-v1.md` 的模型接入段同步。

---

## 7. 测试方案

### 7.1 单元测试（`#[cfg(test)]`，随模块放置）

> **〔12-07 22:4x B14 步 5+6 已接线〕** `src/assets/test/endpoint-vectors.json` 入库并补到 openai / anthropic 各 10 条；三个读点：vitest `src/utils/modelTest.test.ts`（it.each 读文件）、`openai.rs:311 endpoint_vectors()`（`concat!(env!("CARGO_MANIFEST_DIR"), "/../src/assets/test/endpoint-vectors.json")` + serde_json，零新增 crate）、`anthropic.rs:474` 复用同一函数。两侧原先抄的字面量已删；有效性用变异自证（改错一条期望 → vitest 与 cargo 同时红）。

| 测试组 | 文件 | 覆盖点 |
|---|---|---|
| 消息转换 | `anthropic.rs` | ① system 提取合并（空则不发）；② tool_calls ↔ tool_use（arguments 非法 JSON 容错）；③ 同轮多 tool 结果合并进一条 user；④ tools 定义转换；⑤ 参数映射（stop→stop_sequences、max_tokens 兜底、penalty 丢弃、thinking 与 temperature/top_p/top_k 互斥） |
| SSE 解析 | `anthropic.rs` | **录制的完整 SSE 文本 fixture**（text + thinking + tool_use 混合、含 ping / error / message_stop）喂 `absorb_event`+`finalize`，断言回调序列、StreamOutcome 各字段、`cache_read_input_tokens`→`cached_tokens` 的 None/0 区分 |
| 端点规整（跨语言向量表） | `anthropic.rs` + `openai.rs` + `resolveEndpoint` | 单一事实源 `src/assets/test/endpoint-vectors.json`（≥10 条：根地址、`/v1`、`/v1/messages`、`/anthropic`、`/anthropic/v1`、带尾斜杠、chat 三类），vitest 与 cargo 各读同一文件断言；**注释互指**，防两套实现漂移 |
| 形状契约 | `protocol.rs` | §4.1b：两家产出的 message / StreamOutcome 键集合一致 |
| OpenAI 回归 | `openai.rs` | `absorb_stream_delta` / `apply_llm_params` / `normalize_endpoint` 原单测随迁通过 |

### 7.2 集成测试（**不引入 wiremock**，红线 5）

`src-tauri` 无 `[dev-dependencies]` 段，本方案不新开。做法：测试内用 `std::net::TcpListener` 起 127.0.0.1 随机端口，手搓最小 HTTP 响应头 + SSE 帧：

- mock 一个 Anthropic `/v1/messages` 流 → 走完整 `call_llm_stream` → 断言事件序列与 `StreamOutcome`；
- mock 断流（发完 `message_start` 后静默）→ 断言**台子的** chunk_timeout 与空响应重试在 Anthropic 分支同样生效（这正是 §4.1 切缝是否做对的判据）；
- mock OpenAI `/chat/completions` → 断言搬家后与改造前行为一致。

### 7.3 手工验证清单（有真 key 才打勾，无 key 明确记"真机待验"）

1. Anthropic 官方 key：连通性 → 流式对话 → 思考流 → 取消 → usage 环 → 会话轮次落库 token 数。
2. DeepSeek `https://api.deepseek.com/anthropic`：同上，并确认该兼容层对 thinking / tool_use / 流式收尾（不发 `[DONE]`）的真实支持度——官方文档称其忽略部分字段，**不得凭文档判定通过**。
3. 工具任务：绑定 Anthropic 模型的智能体跑一次带 MCP 工具的 COMPOSITE_TASK，确认 tool_round 正常、审批门禁行为不变。
4. 旧数据兼容：升级前创建的模型打开编辑器显示「OpenAI 兼容」且功能正常。

### 7.4 回归清单（阶段一完成后执行；能机检的都先机检，剩下才算手工）

- [ ] 调用点 grep = 15（机检，§6 阶段一 4）
- [ ] `cargo test` 全绿（含随迁单测）
- [ ] OpenAI 兼容模型：流式对话 / 非流式兜底 / 空响应重试
- [ ] DeepSeek R1：`reasoning_content` 思考流
- [ ] 带工具任务（native + MCP + Skill 各一）
- [ ] 对话中「停止」（确认"取消不重试"语义不变）
- [ ] 限流（低 RPM 模型观察等待与心跳日志）
- [ ] usage 上报（窗口占用环为单次请求口径）
- [ ] 网络代理（开代理走 `shared_client`）
- [ ] 小分队 / 轮次压缩（`squad_orchestrator`、`round_compactor` 各抽查一例）

---

## 8. 风险与回退

| 风险 | 缓解 | 回退 |
|---|---|---|
| 搬家引入回归 | 阶段一零行为变化 + §6 搬家自证（grep 计数 + 逐字节 diff）+ §7.2 OpenAI mock 对照 | `git revert` 阶段一提交，无数据迁移 |
| **超时/取消语义在两处漂移** | §4.1 把循环留在台子，backend 无复制路径；§7.2 断流测试专门打这条 | — |
| thinking + 工具轮 400 | §4.3D 带工具轮强制关 thinking | 关闭 Anthropic 侧 thinking 开关（§5.4 字段元数据置灰即可，无需改代码） |
| 迁移没生效（封版库缺列） | §3.3 三步 + `ddl-contract` v52 用例（两路同形 + 默认值） | 列有 `DEFAULT 'openai'`，读侧 parse 回退；回退只需不再读该列 |
| Anthropic 协议细节坑（input_json_delta 聚合、tool_result 合并） | fixture 驱动 + 真机双端点 | 分发点回退到仅 OpenAi，`anthropic.rs` 隔离存在但不启用 |
| **聚合网关不认 `x-api-key`**（现有 key 走 api.apiget.store，provider 只是路由标签） | §5.3 端点回显 + §7.3 真机项先探；若网关只透 Bearer，则 Anthropic 分支仅用于直连厂商 | 该模型改回 OpenAI 兼容协议，不动代码 |
| 〔12-07 19:4x **本行已被实测推翻，留原文不删〕**该网关**认** `x-api-key` 并回标准 Anthropic 报文（200 / 15.8s，证据见 CLI 方案 §1.3b）⇒ 上行的"仅用于直连厂商"这个退路实际用不上；B16 的真机档也因此从"假 key 冒烟"升为网关真机对话。**Anthropic 官方端点仍待验**。 |
| 缓存口径被误读为"Anthropic 缓存无效" | `cached_tokens` 保持 Option 语义 + §5.8 文案点名协议 | — |
| SSE 心跳超时对 Anthropic 过严/过松 | 台子 chunk_timeout 语义不变；Anthropic 有 ping 天然保活 | env 可调超时 |
| 探针与引擎端点规则漂移 | 共享向量表 `endpoint-vectors.json`（§7.1）双语言断言 | — |

---

## 9. 待确认（不阻塞开工，逐条给默认值）

| 项 | 默认处置（未拍板即按此做） |
|---|---|
| Anthropic `cache_control` 显式缓存断点 | 本期不做。T4 实测显示工具 schema 占基线 prompt 83%，Anthropic 上不写断点等于全量重发——**若 Anthropic 成为主力模型，此项优先级要重排** |
| `stop_reason` 是否进 `StreamOutcome` | 不进（无消费者）。将来若有调用方按停止原因分支决策，再连同该调用方一起设计 |
| 是否给 URL 自动嗅探协议（照 `embedding.rs:58 detect_protocol` 的路子） | 不做自动嗅探，以 DB 列为准；嗅探仅作"探针失败时的一句建议文案" |
| `frequency_penalty` 等 Anthropic 不支持参数：置灰 or 保留但落库不生效 | 置灰 + 说明（§5.4），与 M2-5 的教训一致 |
| 阶段一是否单独发版 | 是。阶段一是纯重构，可独立 commit/发布，作为"随时能停"的那一站 |

---

## 附录 A：v2 核对记录（2026-12-04，逐条实跑/实读）

**结论**：原方案的 Rust 行号引用质量很高，`llm.rs` 的 164 / 357 / 365 / 417 / 458 / 508 / 531 / 555 / 619 / 650 / 683 / 750 / 850 / 965 / 1026 / 1068 与 `runtime.rs:38-39`、`types.rs:211`、`config_loader.rs:63/:883`、`init.sql:29-48`、`updater.sql:16/:130-131`、`model-file.ts:90-117`、`modelTest.ts:51-99` **全部核对准确**。以下为主张与实况的差异：

| # | 原主张 | 实况 | 证据 |
|---|---|---|---|
| 1 | 14 处调用方 | **15 处**（7 文件） | grep 实跑，列表见 §1.1 |
| 2 | provider 22 个选项 | **20 个** | `model-file.ts:146-177` 逐条数 |
| 3 | llm.rs 是全应用唯一 LLM 出口 | 另有 3 条 Rust/前端独立模型出口 | `embedding.rs:23/:58/:311`、`native/image.rs:210-217`、`modelTest.ts:147`、`iflytek.ts:111` |
| 4 | 全部经 `runtime.rs:38` re-export | `simple_chat.rs:13`、`tool_round.rs:13` 直连 `engine::llm` | import 行 |
| 5 | `EVT_TEXT_CHUNK` / `EVT_THINKING_CHUNK` | 常量不存在；真名 `text_chunk`/`thinking_chunk`，且由调用方发 | `events.rs:206/:512/:653/:734` |
| 6 | 迁移只需 ALTER + init.sql + 补列清单 | 还须 `SCHEMA_VERSION` 51→52、段头格式匹配测试正则、改测试里硬编码 `'51'` | `updater.sql:5-8`、`ddl-contract.test.ts:336-338` |
| 7 | backend 自己发请求读 SSE | 会把双超时/取消/节流抄第二份，违反红线 | `llm.rs:750-811/:850-862` 与方言交织在同一段 |
| 8 | 映射 `stop_reason` → finish_reason | 无处落地（`call_llm` 只返回 message 层，结构无该字段） | `llm.rs:357-363`、`:417-437` |
| 9 | "不引入新 crate" 与 "dev-deps 加 wiremock" | 自相矛盾，且 Cargo.toml 无 `[dev-dependencies]` 段 | `src-tauri/Cargo.toml` 段落仅 package/lib/build-deps/deps |
| 10 | DeepSeek Anthropic 兼容端点存在 | **成立**（官方 base_url `https://api.deepseek.com/anthropic`，路径 `/anthropic/v1/messages`，收 `x-api-key`，不发 `[DONE]`） | DeepSeek 官方 API 文档 |
| 11 | 探针"与 Rust 侧同一套规则" | 现状两侧规则不同（探针 `:98` 原样 POST 不拼、引擎 `llm.rs:1068` 必补 `/chat/completions`），需本次统一 | `modelTest.ts:50/:98` |
