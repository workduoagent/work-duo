# AgentStudio 全面升级方案 v1（立项基线）

> 立项日期：2026-12-02｜决策人：吕习伟｜方案设计与排期：QoderCN Agent
> 状态：**已批准开工，M0 进行中**
> 本文是 AgentStudio 升级的唯一权威口径。进度变更同步刷新文末「进度台账」，
> 细节结论刷新 `.workspace/.memory/<日期>.md`。

---

## 0. 一句话判定

AgentStudio 现在的问题不是"做得差"，是**缺一个对象**：有"角色"、有"能力资产"，
没有"一次运行"。审批、恢复、验收、复盘都要挂在某个东西上，这个东西不存在，
于是它们被挂到了 `agent_id`（共享的）、内存桶（重启即丢）、LLM 自己写的正文（不可信）上。

业务定位偏差：WorkDuo 现在是"给一个角色配一堆资产，然后聊天"；
Claude Code / Codex / Cursor / Qoder CN 是"给一件事一次可验收的运行"。
前者是聊天客户端，后者是执行器。

**水准基准**：差距不在功能条数，在**敢不敢让它自己跑完一件事**。三件事决定这一点——
① 做完没做完有机器判据；② 伸到用户手边之外时会停下来问；③ 出事能回退。
AgentStudio 三件都没有。

---

## 1. 范围与前置决定

> **2026-12-03 用户指令（优先级重排，覆盖本文早先的排期口径）**：
> 「SOP 和已经有的小分队代码问题我们暂时不讨论，我们首要目标和任务，是把 Agent 做成
> Codex / Qoder CN 这种水平。」
> ⇒ ① **SOP 那条线（支柱二编排层 + 组织者控制台）仍冻结**，不出排期、不占讨论、
> 也不许拿它们当任何其他项的前置；② 剩下的每一件事都只用一个问题筛选：**它是否让"敢让它自己
> 跑完一件事"更成立**。§0 的三件事判据（有机器判据 / 会停下来问 / 出事能回退）就是这条指令的度量。
> ③ 由 ② 推出的排期变化见 §4.1「按水位重排」。

| 项 | 决定 | 理由 |
|---|---|---|
| RSI 工作台 | **本期内不做** | 需要运行台账做输入，M0-M2 攒够数据前做等于空楼。列在 §6「明确不做」 |
| 参照物 | **不参照 LoopForge**，对标 Claude Code / Codex / Cursor / WorkBuddy / Qoder CN | 用户指定。LoopForge 仅在"终态由工具提交"这一条上作为机制参考（§3 支柱四） |
| 引擎是否重写 | **不重写** | Rust `agent/` 37,336 行，其中小分队 5,606 行待砍，有效约 31,730 行。事件通道、上下文压缩（1,312 行）、原生工具、知识库、插件运行器、交付包导出是可复用资产，2 人全栈重做不成立 |
| 推翻范围 | **骨架四件重写**（约 4,200 行 = 引擎的 13%） | `engine/config_loader.rs`、`engine/tool_round.rs`、`engine/runtime.rs`、`hitl/` 四文件 |
| 小分队 | 本期不删，只要求**新逻辑不再依赖它的钩子** | 用户另议（将来承担平台角色） |
| 前端 AgentStudio | 保留（14,473 行 / 40+ 文件），改挂载点 | 见 §2 决定性证据 |

---

## 2. 决定性证据（写代码前已逐条回读源码核实）

| # | 事实 | 证据位置 |
|---|---|---|
| 1 | 前端已有"一次运行"的完整 UI：DAG 画布 771 行、决策中心 775 行、产物面板 526 行、轨迹面板 524 行 | `src/pages/agent-studio/session/RunDagCanvas.tsx`、`DecisionCenter.tsx`、`ArtifactCanvas.tsx`、`TracePanel.tsx` |
| 2 | 但 `runtimeStore.ts`（772 行）里 `runId` 出现 **0 次** → UI 在演一个后端不存在的对象 | `src/pages/agent-studio/session/runtimeStore.ts` |
| 3 | 运行轨迹只在终态落盘；卡审批/崩溃/被杀的运行 DB 零记录 | `src-tauri/src/agent/events.rs:277`（`persist_finished_trace` 由 `emit_task_done` 触发） |
| 4 | `agent_run_trace` 11 列全是回放字段，无状态列、无门禁列、无产物列 | `src/assets/sql/init.sql:961-976` |
| 5 | 审批判据是关键词匹配 LLM 自然语言，不是动作 | `agent/hitl/plan_approval.rs:131`（拼 title+description 转小写匹配）、`agent/hitl/recovery.rs:84`（`classify_tier` 第三份词表）；共 5 份互不一致词表；`check_permission(_args)` 不读参数 |
| 6 | "记住授权"的键**不含参数**：批准一次 `ls`，600s 内同成员任意命令自动过 | `agent/hitl/approval.rs:69-71`（`member_remember_key`）、TTL 常量 `:65` |
| 7 | 非盯人模式下直接放行且**连审批卡都不推** | `agent/hitl/approval.rs:286-290`（`needs_emit=false`） |
| 8 | 超时 / Agent 拒绝 / 通道断开三条路全收敛成同一个 Skip，Skip 后 `continue` → 拒绝了事情照样往下做 | `agent/engine/tool_round.rs:356-397` |
| 9 | `cancel_all` 只清 `self.pending`，漏清进程级 `SQUAD_APPROVALS` → sender 泄漏 | `agent/hitl/approval.rs:396-406` |
| 10 | 向导里的 per-agent 模型参数被静默覆盖：配置真源是 `models.config`，`agent_info.llm_config` 进了 row 但从未取出使用 | `agent/engine/config_loader.rs:96`（`SELECT base_url, api_key, model_name, config FROM models WHERE id = ?`） |
| 11 | 技能数 / MCP 服务数上限硬编码 3 | `agent/engine/config_loader.rs:29-30` |
| 12 | 角色 22 列无版本列；角色不属工程（`project_id` 只在会话表） | `init.sql:227-252`（`agent_info`）、`init.sql:431`（`agent_conversation_session`） |
| 13 | **没有"模式"概念**：引擎里 `plan_mode` 零命中，只有 `auto_tool_exec_mode` 一个布尔 + `plan_auto_approve_mode`（那是"计划要不要人批"，不是只读模式） | `init.sql:227-252` 列清单、全仓 grep |
| 14 | 没有生命周期钩子：`pipeline.rs:218` 的 `inject_hook` 是小分队插话注入，不是工具前置/后置钩子 | `agent/engine/pipeline.rs:218,1194` |
| 15 | 没有斜杠命令：`useMentionSuggest.ts:57` 只处理 `@` 与 `/` 的提及补全，无命令分发 | `src/pages/agent-studio/chat/useMentionSuggest.ts:57` |
| 16 | 没有 git 集成 / checkpoint / 回退：`native/exec.rs:710` 的 git 字样只是命令校验用例 | `agent/engine/native/exec.rs:710` |
| 17 | 全库无审批决策表（历史上"决策不落账"是设计选择而非疏漏） | `agent/delivery.rs:15` 注释自陈："审批「决策」当前不落事件流（init.sql 无 agent 审批决策表），v1 只导出请求侧并明示口径" |
| 18 | Choice 无 MCP 入口 → 外部驱动遇 `ask_user_choice` 永久卡死 | `src-tauri/src/mcp_server.rs`（有 `agent_submit_approval`、`agent_submit_recovery_decision`，无 choice 对应工具） |

---

## 3. 六个支柱（现状 → 目标水位）

### 支柱一：运行身份（Run）
一次运行是有状态机的实体，起播即建档，贯穿重启、可回看、可归因。
**所有其他支柱的挂靠点，必须最先做。**

状态机：`created → running → awaiting_decision → succeeded / failed / blocked / cancelled`

### 支柱二：模式（Mode）——本期最大新增，也是审批问题的替代答案
对标：Codex 只读/自动/完全访问；Claude Code 规划/自动编辑/接受编辑/绕过权限；
Cursor Agent/Ask/Plan/Debug；Qoder CN 询问/自动/完全访问。

WorkDuo 目标四档：

| 档 | 名称 | 允许 | 拦下 |
|---|---|---|---|
| 1 | 只读规划 | 读文件、检索、跑只读命令 | 一切写操作；产出计划等人点头 |
| 2 | 受控执行 | 只读 + 工作区内写 | 越界写、破坏性、外部系统写 |
| 3 | 工作区自治 | 档 2 + 越界写自动放行 | 破坏性、外部系统写 |
| 4 | 完全权限 | 全放行（仍留痕） | 无 |

**关键设计：把审批对象从"每个工具"上移到"一次计划"。**
规划模式只探查、出计划、人点头；点头后进执行档，工作区内的写不打断。
摩擦塌下去，边界反而立起来。这直接回应历史上那条教训——
`.workspace/.memory/archive/2026-09-04` 记的"审批摩擦过大 = 反向诱导绕道"。

### 支柱三：项目与规则
现状：角色不属工程、无分层指令文件装载（引擎 `AGENTS` 零命中）。
目标：工程一等公民，角色挂工程，指令按 全局 / 仓库 / 子目录 三层合并注入。
注入通道已存在（`context.rs:362-388` 的 `custom_rules` → Slot 0），是把归属关系接上，不是从零建。

### 支柱四：权限与终态
- **副作用定档**：工具注册时声明 `read / workspace_write / external_write / destructive` 四档之一；
  **未声明的工具拒绝注册**（编译器逼着补，不降级为审批）。
- **规则文件**：可编辑的 allow/deny 前缀规则，把词表从代码搬进配置。
- **终态由工具提交**：注入内部工具 `submit_step_result`（`done / blocked / failed` + 证据），
  流水线只认它；没提交=未完成。超时=**拒绝并停这一步**，不再 `continue`。
  机制参照见 LoopForge `internal/runtime/gate_mcp.go:21`（仅此一条参照）。
- 取消语义统一为一个值（现在 Approve/Skip/Cancel 四分裂）。

### 支柱五：上下文与效率
保留：压缩（`round_compactor.rs` 1,312 行）、记忆（3 张表）、@引用（`mention-ui.tsx` 497 行）。
新增：斜杠命令、运行中排队与追加引导、技能懒加载并解除上限 3。
修复：模型参数被覆盖（§2 #10）。

### 支柱六：可交付与可回退
新增：逐块 Diff 接受/拒绝（现在只有整份覆盖）、运行前自动快照 + 一键回退、
成本与耗时归因到运行。
保留：交付包导出（`delivery.rs` 853 行），给它补"这一步是被断言的还是被自述的"。

---

## 4. 里程碑

| 里程碑 | 内容 | 净开发 | 可亲手点验的交付物 |
|---|---|---|---|
| **M0 运行身份** | 建 `agent_run` + `agent_run_asset_pin`；轨迹改起播即建档；前端四面板挂 runId | 5 人日 | 运行列表，含"卡在决策/中断/已回退"三种今天查不到的状态；关 App 重开历史还在 |
| **M1 模式与审批** | 四档模式 + 工具副作用声明铺开 + 判定收口一处 + 终态工具提交 + 超时=拒绝 + 取消语义统一 | 12 人日 | 同一任务四档各跑一遍：规划档全程只读；自治档工作区内零打扰；越界档必出一张卡且拒绝后那一步真的停了 |
| **M2 项目与规则** | 角色版本化与聚合文档化、角色挂工程、三层指令装载、修模型参数覆盖与上限 | 10 人日 | 同一角色在两个工程里跑出不同行为；能答出"上周那次用的哪一版定义" |
| **M3 权限与沙箱** | allow/deny 规则文件、工作区边界统一、三张授权表接成一条判定链 | 6 人日 | 手改规则文件放行/拦停某类命令，不重编即生效 |
| **M4 水位补齐** | 逐块 Diff、自动快照与回退、斜杠命令、排队与追加引导、成本归因 | 14 人日 | 让它改 8 个文件，逐块拒掉 3 块，然后一键回到动手前 |

**终局数字：47 人日**（只算净功能开发，不含小队清理与 RSI）。
- M0+M1 = 17 人日 → "敢放手让它干活"的门槛线
- M2+M3 = 16 人日 → 到对标产品的水位线
- M4 = 14 人日 → 体验对齐

### 动手顺序说明
M0 → M1 连着做完再交第一次点验，不在 M0 结束时就要求验收。
理由：M0 单看只是加了张表，价值要 M1 的决策记录落进去才看得见。

### 4.1 按水位重排（2026-12-03，响应用户"把 Agent 做成 Codex / Qoder CN 水平"指令）

原 §4 的 M3 / M4 是按"支柱顺序"排的，不是按"离水位还差什么"排的。执行链审计（§8）跑完 4.1/4.2
实测之后，差距的形状已经清楚了：**我们不缺门禁，缺的是"它改完之后知不知道自己把项目弄坏了"**。
所以重排如下，仍只算净功能开发（2 人全栈口径）：

| 批次 | 内容 | 净开发 | 为什么它排在前面 |
|---|---|---|---|
| ✅ M0–M2 | 运行身份 / 四档与审批 / 定义层（含 MEMORY.md 进台账） | 27 | 已完成，是下面每一批的地基 |
| **T1** ✅已完成（2026-12-03，1 人日内做完，多出第 ⑤ 项） | 拆安全耦合：剥夺意图分类器影响门禁的权力（`runtime.rs:351`），分类结果降级为调度提示；同族残留 `pipeline.rs` 的 `fail_sig` 由"失败摘要前 120 字符"换成**动作签名** | 1 | 改动面最小、消除的是"可被措辞绕过"这一类；且不依赖任何未取证项。**实现口径修正**：签名实际取的是失败工具的真实入参（`cmd:`）而非"工具名+退出码+路径"三元组——退出码没进 `SubTaskOutput`，补它要多打穿一层字段，已作为已知不足写在 `pipeline.rs::fail_sig` 注释里 |
| **T2** ✅已完成（2026-12-03，见文末「T2 落地实况」） | **活体回路**（审计新增 A）：工程声明"怎么算活着"（构建 / 测试 / lint 命令），**v1 只做 run 收尾**（步级未做：`changed_files` 到不了 run 级，见附录 B.0#3；没留没人读的 `when` 字段），失败**结构化**回灌（文件 / 行 / 消息），结果落 `agent_run_health`（新 `ended_reason = health_failed`） | 5 | 这是 Codex / Qoder CN 敢让它改 20 个文件的第一原因。我们现在只有"存在性 + 退出码"的步内断言，证明不了整个工程还活着 |
| **T3** | 敢碰多文件（原 M4 前两项）：逐块 diff 接受 / 拒绝 + 运行前快照 + 一键回退 | 6 | 支柱六。**没有回退就没有放权**，T2 之后必须紧跟 |
| **T4** | 长跑可行性：prompt 缓存（网关侧 `cache_control` / 前缀缓存）、工具输出摘要化、上下文增长预算化 | 3 | 实测同角色同题两轮首个调用就差 3 tokens、四步任务 prompt 累计 2 万+；30 步任务现在既贵又不稳 |
| **T5** | 运行中追加引导 + **断点续跑**（拿 M0 台账把 `blocked` / `awaiting_decision` 的运行接着跑下去） | 2 | Codex 有 `resume`，我们只有"看得见中断"，还不能"接着跑" |
| 暂缓（不排期） | ~~原 M3 的 allow/deny 规则文件、斜杠命令、成本归因细化、审计新增 C「引擎划窄接口」~~ **2026-12-03 已改排为 T7，见文末附录 F** | ⏳ 排在 T5 之后 |
| **T8** | **移除小分队**（代码 6,691 行 / 14+ 外部引用文件 / 9 张库表 / 菜单 / MCP 工具）→ 见文末**附录 G**。SOP 仍按指令冻结，等 T8 清出定义权后另起 | ⏳ **必须在 T5-c 之后** |

**合计 17 人日**（T1–T5）。验收口径也按指令换成一句：
**挑一个真有构建和测试的仓库，让它一次改 8–20 个文件，全程不逐条点"允许"，
跑完能自己报"哪几个测试挂了、挂在第几行"，并且我能一键回到它动手之前。**
这条现在做不到，T1–T3 做完就该做得到。

---

## 5. 已拍板的设计决定（含可逆性）

| # | 决定 | 是什么 | 为什么 | 怎么做 | 可逆性 |
|---|---|---|---|---|---|
| 1 | 未声明副作用的工具**拒绝注册** | ToolRegistry 注册签名强制要求 Effect 参数 | 降级为"默认要审批"会让漏配变成静默打扰，且给绕过留口 | 编译期强制（类型不可省略），逐个工具补齐 | 高——改成默认档只是一行 |
| 2 | 审批判据 = **副作用是否越出工作区** | 取代 5 份关键词词表 | 词表拦住的是"嘴"（自然语言计划），放开的是"手"（真实参数） | 删词表，判定收口到 `tool_round.rs` 一处 | 中——词表可作辅助信号保留，但不作为主判据 |
| 3 | **撤销**"记住授权"三套机制 | `ApprovalGrants` / `SQUAD_MEMBER_REMEMBER` / `host_grant` 的授权记忆部分 | 键不含参数 = 按名字放行整类命令，等于取消边界。成熟做法是缩小审批范围（沙箱内免审），不是扩大记忆 | M1 删除读取分支，表保留观察一轮再清理 | 高——分支删除可回滚 |
| 4 | 超时 = **拒绝并停这一步** | 不再收敛成 Skip 后 `continue` | "拒绝了事情照样做"是所有审批失能的终点 | `tool_round.rs:356-397` 三条路分开处理 | 高 |
| 5 | 运行**起播即建档** | `agent_run` 在 run 启动时 INSERT | 否则卡住/崩溃的运行永远无记录（§2 #3） | M0 直接实现 | 高 |
| 6 | 默认档 = **受控执行**，且"按角色记住档"是显式动作而非隐式记忆 | 首次用某角色落在最严档 | 历史上"默认不打断"这条吃过亏 | M1 在角色运行时参数里显式存档 | 高 |
| 7 | 角色定义改聚合文档 + 版本表 | 22 列平表 → 文档 + `agent_definition_revision` | 零版本封死归因；四格结构（身份/任务与产物/门禁/能力引用）是编排层的落脚点 | **先双写旧列一轮**，连续使用两周无异常再删旧列 | 低（删旧列不可逆）→ 删之前要用户点头 |
| 8 | `agent_run` **不为小分队预留字段** | 只认 `agent_id` | 不为未知形态设计 | — | 高 |
| 9 | 沙箱边界声明"本期无 OS 级沙箱" | 维持现有工作区边界 + 命令白名单，不做 Seatbelt/bwrap/Win ACL | 后端规范明确"无 Rust 沙箱"；OS 级沙箱是独立工程，本期不吞 | 在 M3 用工作区边界 + 规则文件近似 | — |

---

## 6. 明确不做（防范围膨胀）

RSI 与其前置的断言/回放/灰度、云端 7×24 托管、技能市场与分发、企业管控台与审计日志、
PR/CI 门禁、席位与共享积分、OS 级沙箱（Seatbelt/bwrap/Win ACL）、小分队（另议）。

---

## 7. 工程纪律（沿用 `.workspace/.norms/`）

- 新表：`init.sql` 建表 + `src/core/mapper` 封装 + 类型进 `src/types/database.d.ts`；组件不得绕过 mapper。
- SQL 双轨：存量库走 `updater.sql` 幂等 ALTER；`SCHEMA_VERSION`（当前 41）随 DDL 变更递增并末段版本号一致。
- `cargo check` 必过；涉逻辑跑 `cargo test`；DDL 跑 `src/assets/sql/ddl-contract.test.ts`。
- 命令与事件契约变更同步 `.workspace/.sys_tool/workduo-mcp/SKILL.md`。
- 工具链：AI 不执行 `pnpm install` / `npm install` / `cargo add`，只登记依赖清单，装由人工确认。
- 禁写 `.workbuddy/`。
- Git：工具只 commit，用户本人 push。

---

## 7.5 待确认（2026-12-03 列，不回就按现状继续，不重开已提交代码）

| # | 要谁定 | 现状 | 不定的代价 |
|---|---|---|---|
| 1 | Cargo.lock 里 33 个 crate 净升级（含 tauri 2.12.0→2.12.2），非本会话所动、无法归因 | ~~留在工作树未提交~~ **已提交**（`79eb5b9`，lock 里 tauri=2.12.2 实测）；工作树只剩 `src-tauri/Cargo.toml` 报 modified，但字节与 HEAD 完全一致（md5 相同、CR 计数 0）⇒ 属 stat 缓存假脏，不是改动 | 已结项；再遇到 status 报脏先用 `tr -dc '\r' \| wc -c` + md5 判真伪，别当改动记账 |
| 2 | 只读规划档计划批准后，本次运行自动升为受控执行（`runtime.rs`，两处 if） | 已实现已提交 | 不升则批了仍处处被拒，等于空转 |
| 3 | 完全权限档恒不升档，连 `.env` 也不弹卡 | 已实现已提交（`gate.rs::escalate` 首行 return None） | 该档承诺"全放行只留痕"，加例外就是说谎 |
| 4 | 恢复卡 15 分钟无人应答自动跳过 | 已实现已提交（`4bdebd3`） | 以前无限等，夜间任务会挂到天亮 |
| 5 | 第 4 步撤"记住授权"：撤掉后"批准一次同类不再问"消失，受控档每次越界写都要点 | **已做**（撤两套留一套，见下） | 唯一行为倒退：批准计划不再预授权敏感清单 |
| 6 | ~~M2 开工前：SOP 阶段划分 / 每阶段交付物 / 每阶段谁点头~~ **这条撤销**：SOP 属编排层（支柱二），与 M2 定义层无关，见 §8 更正 | 不成立（我列错了依赖） | 无 |
| 7 | 服务器中心那个「本任务内记住（L1 免弹）」开关（`allow_grant_memory`）**是死的** | **已删**（`986aec1`，已推送） | 见下条事故记录 |

**第 7 项执行时的一次事故（2026-12-03 09:3x，必须留档）**：为实跑 UPDATE 语句，
拿真服务器 `srv_0fa282f1d503` 做"同值回写"，结果 `ServerHostInput` 标着
`rename_all="camelCase"`，按下划线名传的 `path_deny` 被 serde 当缺省，
**六条拒绝路径被写成空数组**。已按原值恢复并逐字段比对，只剩 `updatedAt` 一处差异
（行确实被重写过，时间戳变化真实且无害）。
**教训**：验证写路径要先建临时记录再写，不该拿用户的真配置试；
以及——第一次回写后差异只有 `pathDeny` 一项，是因为其余字段默认值恰好等于他的原值，
那是运气不是方案好。
INSERT 语句**已由用户在 UI 实跑**（2026-12-03 09:4x）：新建 `probe` → 保存成功
→ 22 列 = 22 占位符 = 22 绑定全部落位，凭证一并建立；删除后凭证连带清除，
库里回到只剩真服务器 `srv_811efe0a1220` / `192.168.0.243` 与 1 条凭证，无孤儿密文。
两条 SQL 至此都跑过真机。

补一条查证结论（不是 bug）：新建表单的默认拒绝路径就是
`/etc /root/.ssh /boot /proc /sys /dev` 六条（`server-hub/index.tsx:81` 硬编码），
所以 probe 那条带上它们是设计如此，不是串了别台的值。

再补一条对上面事故对象的更正：`192.168.0.172` 是**已退役的老服务器**，用户在
09:38:58 删掉它并重新录入真的 `192.168.0.243`（该行 `created_at == updated_at`，
是新建不是更新）。所以那次 `pathDeny` 误写作用在一条随即被删除的记录上，
**实际影响为零**；而恢复动作本身仍然该做，因为当时我不知道它要退役。
教训不变：验写路径先造临时记录，别拿用户的配置做同值回写。

### 第 4 步实况（2026-12-03）：三套里撤了两套，第三套的定性要改

| 机制 | 施工图的说法 | 实况 | 处置 |
|---|---|---|---|
| 成员同工具记忆 | 键不含参数，批准一次 `ls` 后任意命令自动过 | **说法成立** | 已撤（`96016eb`） |
| 本地任务级授权集 | 按名字放行整类命令 | **说法成立**：键是 `credential:.env` 这种信号粒度，不含路径也不含操作 | 已撤（`50336bd`＋前端注释 `767986b`） |
| 服务器授权记忆 | 同上 | **说法不成立**：`host_grant` 查找键是 `run_id+agent_id+server_id+action+as_user+risk_key`，且带 `expires_at` 与 `max_uses` | **保留**，改撤那个死开关（见待确认 #7） |

撤本地授权集带来的**行为倒退**（本轮唯一一处）：批准计划不再预授权敏感清单。
清单仍随计划卡展示，但每一次越界都要单独点头。换来的是免打扰来源只剩
用户显式选过的运行模式。

`cargo test --lib` 286（-1 是被删的 grants_roundtrip）、`vitest` 247、`tsc` 干净。

## M2 输入已确认（2026-12-03，用户答复）

三条问题的答复与由此定下的设计口径。**动手前先读这一节，别重新推导。**

### 1. 角色 ↔ 工程：一对多，但"工程"常常就是一个总目录

用户习惯把前后端仓库放在**同一个父目录**下，智能体绑定的是那个总目录，
所以它天然能同时看到前后端代码；同时**一个角色绑多个工程是正常需求**。

设计口径：
- 关系表按 **1 角色 : N 工程** 建（不是 1:1）。
- 但运行时的工作区边界仍是**单个根目录**（现有 `cfg.workspace` 的语义不变），
  多工程是"这个角色被授权进哪几个根"，不是"一次运行同时开多个根"。
- 因此需要区分两件事：**授权集合**（角色能进哪些工程）与**本次绑定**（这次运行在哪个根）。
  混淆这两者会导致"一次运行写脏了另一个仓库"。
- 运行台账（`agent_run`）已存 `workspace`，多工程授权下**必须继续记本次实际用的那个根**，
  不能记授权列表。

### 2. 三层指令：照现有 `.wd_mem/MEMORY.md` 接，不另造格式

用户确认按建议做，并指出工程目录下已有 `.wd_mem`。实测其真实形状：

| 路径 | 用途 | 代码出处 |
|---|---|---|
| `.wd_mem/MEMORY.md` | 项目长期记忆，**Slot 0 全量注入系统提示**（仅工程绑定时存在） | `engine/context.rs:13`、`knowledge/wd_mem.rs:369` |
| `.wd_mem/sessions/{id}.summary.md` | 会话滚动摘要，优先于 DB `summary` | `context.rs:400`、`:542` |
| `.wd_mem/squads/{squadId}/{agentId}/`、`.../shared/` | 小分队成员工作区与共享区 | — |

**关键更正**：仓库层指令**已经存在**，就是 `MEMORY.md`。所以 M2 不是"从零建三层"，
而是**在已有的仓库层之上补全局层与子目录层**：

- 全局层：用户级规矩（跨所有工程都遵守）。落点待定，见「待确认」。
- 仓库层：`.wd_mem/MEMORY.md`，沿用现有格式与注入通道，**不改已有文件**。
- 子目录层：新增。用于"某个子树另有规矩"（如 monorepo 里 `backend/` 与 `web/` 规范不同）。
- 冲突裁决：**最具体的赢**（子目录 > 仓库 > 全局）。
- 注入通道复用 `context.rs:362-388` 的 `custom_rules` → Slot 0，不新建通道。

### 3. 角色版本化：全量留，但只留"被运行引用过"的版本

用户确认按建议。**但必须澄清：`.wd_mem` 里没有角色定义版本化的实现**——
`wd_mem.rs` 对外只有 `wd_mem_read_project_memory` / `wd_mem_write_project_memory` 两个命令，
grep `version|revision|history` 零命中。所以这一条是**新建**，不是"对齐已有"。

设计口径：
- 只在"被某次运行引用"时才落版本（没人用的草稿不存，避免库无限膨胀）。
- M0 的 `agent_run_asset_pin` 已经存了**能力快照**（技能/知识库/插件 + digest），
  缺的是**角色自身那几个字段**（system_prompt / 人设 / 运行模式 / 模型参数）的历史。
- 目标可验证：给定任意一次历史运行，能答出"当时那个角色是怎么配的"。
- 注意 digest 口径的既有教训：角色摘要必须算 `agent_info.system_prompt`
  （定义本身），**不能算装配后的 `cfg.system_prompt`**（随会话/产物契约漂移，
  上一轮已因此改过一次）。

### 由此产生的待确认（不阻塞开工，先按默认做）

| # | 问题 | 我采用的默认 |
|---|---|---|
| 1 | 全局层规矩文件放哪儿 | `~/.workduo/rules.md`（用户级单文件），读到就注入，读不到就跳过 |
| 2 | 子目录层用什么文件名 | 沿用 `MEMORY.md`（在子目录里同名），便于和仓库层心智一致 |
| 3 | 一个角色的多工程授权，UI 在哪配 | 编辑向导第 1 步加一项；现有第 7 步是"绑定服务器"，不混用 |

## M2 开工前实况核对（2026-12-03，逐条回读代码 + 只读开真库）

> 给开 M2 的会话。**这一节里的东西别再重新推导**，它是拿代码和真库验过的，
> 其中有 4 条和本文更早的说法不一致，不一致的地方以本节为准（每条都给了出处）。
> 真库环境：dev 实例 `%APPDATA%\com.workduo.dev\workduo.db`，`user_version=45`，
> 13 个角色 / 4 个工程 / 34 条 run / 198 条资产钉。

### 与本文早期说法的四处偏差

| # | 早期说法 | 实况 | 出处 |
|---|---|---|---|
| 1 | §3 支柱三「没有工程概念」 | **工程实体早就有**：`agent_project` 表（v13 起）含 `root_path UNIQUE` 与 `custom_rules`；会话→工程的外键也早就有 | `src/assets/sql/init.sql:403-416`、`:439`、`:448` |
| 2 | §3 支柱三「注入通道已存在，是把归属关系接上」 | 比这还完整：`custom_rules` → Slot 0 的注入**已经在跑**，只是没人往里写 | `src-tauri/src/agent/engine/context.rs:361-393` |
| 3 | §2 #10「角色的模型参数被静默覆盖」 | 不止被覆盖——**就算传下去也不生效**（键名是 camelCase，线协议要 snake_case），且前端还有一条会把私有参数写成 NULL 的静默路径 | 见下「模型参数这条其实是三处」 |
| 4 | §7.5 待确认 #1「依赖升级留在工作树未提交」 | 已提交（`79eb5b9`，lock 里 tauri=2.12.2）；工作树只剩 `Cargo.toml` 报 modified 而字节与 HEAD 一致，属 stat 假脏 | md5 相同 + CR 计数 0 |

### 三条要新建的东西，落点已经确认过

**A. 角色版本化**
- 全仓 `grep revision src-tauri/src/agent/` = **零命中**，`agent_info` 也没有版本列
  （22 列清单见 `init.sql:227-260`）⇒ 这条是**新建**，不是"对齐已有"。
- 挂点现成：`run.rs:187` 起播时已经现读 `agent_info.name, system_prompt` 算摘要（`run.rs:129`），
  落版就写在这条链上；`agent_run_asset_pin` 的注释已预留"M2 角色版本化落地后同一列改记版本号"
  （`init.sql:1031-1032`）。
- 摘要口径的铁律照旧：算 `agent_info.system_prompt`（落库定义本体），
  不要算 `cfg.system_prompt`（`config_loader.rs:591` 起每轮追加产物契约/能力大纲，会漂）。

**B. 角色挂工程**
- 缺的只有角色↔工程那张关系表（`agent_project_ref` 零命中）和 UI；工程 CRUD 已全：
  `src/core/mapper/agent-project-mapper.ts:82-235`（list/get/create/ensure/update/delete）。
- `agent_run` **没有** `project_id` 列，只有 `workspace`（`init.sql:1006`）；
  Rust 侧没有任何地方从 `agent_project.root_path` 推导 workspace——真源在前端
  （`src/pages/agent-studio/chat/useSessionWorkspace.ts:372-392`：选目录 → `ensureProjectByPath`
  → `record_fs_scope_grant(scopeKey='project:'+id)` → 写会话的 `project_id`）。
  ⇒ 台账要补的是"本次绑定的工程 id"，workspace 照旧单独记（本轮绑的那个根，不是授权列表）。
- 向导现在是 **7 步**（`wizard.tsx:35-43`），第 1 步 `StepBasic.tsx` 里已有运行模式分段
  （`:170-190`）；"授权工程"多选加在这一步。文档头部那句"共 4 步"是旧的。

**C. 三层指令装载**
- **仓库层的文件不在工程根**：实际是 `<root>/.wd_mem/knowledge/MEMORY.md`
  （`wd_mem.rs:307`，兼容旧 `<root>/MEMORY.md` / `project_memory.md` 回退 `:313`/`:320`），
  由 `config_loader.rs:664-671` 注入，**门槛是 workspace 非空，与有没有绑工程无关**。
  ⇒ 子目录层扫描必须跳过 `.wd_mem`，否则把仓库层自己再读一遍（双份 token）。
- **子目录层今天完全没有**：`build_tree_index`（`wd_mem.rs:154-166`）只走固定 4 目录白名单
  （`knowledge/artifacts`、`sessions`、`runtime/scripts`、`runtime/data`）、深度 2、50 条上限，
  且只取首行标题不取正文——它不是嵌套规矩扫描，别拿它复用。
- 全局层落点默认 `~/.workduo/rules.md`；Rust 侧没有 `dirs` 依赖，取 home 走
  `app.path().home_dir()`（现成用法 `fs_scope_grant.rs:165-171`）。
- `agent_project.custom_rules` 真库里 4 行**全是 NULL**，消费者是 `context.rs:388`，
  生产者只有 mapper/mcpBridge，**没有任何 UI**。本轮不动它（不删列，DROP COLUMN 不可逆且没点头），
  新增的两层与它并存注入，将来要不要归一单独拍。

### 模型参数这条其实是三处（不是一个缺陷）

1. **取错源**：`config_loader.rs:95` 只 `SELECT base_url, api_key, model_name, config FROM models`，
   `:104` 取的是 `models.config`，`:813` 直接 `llm_config: llm_config` 赋成模型那份。
   全仓 `agent_info.llm_config` 无任何读取点——角色的私有副本从来没进过请求。
2. **进了也不生效**：`llm.rs:228`（非流）与 `llm.rs:544`（流式）都是
   `for (k,v) in obj { if k != "model" && k != "messages" && k != "stream" { body[k] = v } }`
   ——原样塞键名。真库里角色的副本是
   `{contextLength, maxImages, maxTokens, reasoning, stream, supportedInputs, temperature, topP, visionDetail}`，
   OpenAI 线协议认的是 `max_tokens` / `top_p`，所以**这 9 个键里只有 `temperature` 和
   `reasoning`（`:245` 有特判归一化）按对的名字到达模型**；其余 6 个
   （`maxTokens`/`topP`/`contextLength`/`visionDetail`/`supportedInputs`/`maxImages`）
   原样发给网关，属垃圾字段。`stream` 两处都用 `k != "stream"` 挡了，没坏。
3. **前端静默清空**：`agent-mapper.ts:368` 是 `llm_config = excluded.llm_config`，
   而 `toJson():47-50` 对 `undefined` 返回 `null` ⇒ 任何不带 llmConfig 的 upsert
   （第二个调用方 `src/core/mcpBridge.ts:189`，`mcpBridge-validate.ts:69` 把它当可选）
   会把角色私有参数写成 NULL。

顺带一条能省 M2 一步的实况：**技能其实已经是懒加载**——
`skill_adapter.rs:86-95` 只在技能被调用时才返回 SKILL.md 正文，工具面里只有名字+描述。
所以"解除上限 3"不会线性炸 prompt，支柱五那条的"懒加载"部分已经在位。

上限 3 的落点是 **4 处，改一处不够**：Rust `config_loader.rs:29-30`（常量）、
`:216`（MCP 服务截断）、`:336`（技能截断）；前端 `draft.ts:23`/`:27`（常量）、
`StepSkill.tsx:46-49,93-95,127` 与 `StepMcp.tsx:85-91,170,186-191,246`（阻断 toast + `n/3` 计数）、
`wizard.tsx:123-138`（保存时的硬校验）。

### M2 验收口径（他能亲手点验的）

| 条 | 点法 | 判据 |
|---|---|---|
| 版本还原 | 改一次角色定义，回看历史 run | 历史 run 的角色版本号不变，新 run 落到 N+1；点开能读到**那一版**的正文 |
| 两工程不同行为 | 同一角色，两个临时工程各放一份要求不同输出标记的 MEMORY.md | 同一个 prompt 跑两轮，产出里的标记跟着工程变（要能给出不同答案才算数） |
| 参数真生效 | 给某角色把最大输出设成 1 | 请求体预览日志出现 `max_tokens`（而不是 `maxTokens`），且回复真的被截断 |
| 上限解除 | 挂 4 个技能 / 4 个 MCP 服务 | 不再被截成 3，向导不再弹阻断 |

### 进度台账补记

M1 于 2026-12-03 收口（记账来源：提交 `3c2fbaf` 终态提交制/取消分家/四档验收、`fb9a91c` 状态词汇统一、
`8a2f256` v45 删死列；本轮只复验了 `native__submit_step_result` 在位与 `user_version=45`，
未逐项复验 M1 全部行为）。**M2 未开工**，输入已齐。

---

## 8. 待用户补充（不阻塞 M0/M1）

**SOP 阶段划分**：支柱二"任务与产物 / 门禁"两格要填实际内容——分几段、每段交付什么、每段谁点头。
不阻塞前两个里程碑。给三段也行，给一段也行。

> **2026-12-03 更正**：这里原先写"M2 开工前需要"，是错的——**M2 不依赖 SOP 输入**。
> M2「项目与规则」是**定义层**（角色版本化、角色挂工程、三层指令装载、修模型参数覆盖），
> 它的输入已在「M2 输入已确认」一节答完。
> SOP 阶段划分填的是**支柱二 = 编排层**（任务与产物 / 门禁），
> 与 `.workspace/.future/SOP重做/` 那份组织者控制台方案是同一件事的两半。
> 两条线互不依赖，别拿一条等另一条。

---

## 进度台账

| 日期 | 里程碑 | 状态 | 说明 |
|---|---|---|---|
| 2026-12-02 | 立项 | ✅ 完成 | 方案定稿并批准开工 |
| 2026-12-02 | M0 运行身份 | ✅ 代码完成，待真机点验 | schema v42 + `agent/run.rs` + 运行记录页 |
| 2026-12-03 | M1 模式与审批 | ✅ 完成（含补做三项） | 四档 + 词表清零 + 参数级升档 + 超时=拒绝 + 撤记住授权 + 终态提交制；详见「M1-3③ 落地实况」与本节下方 M2 段的台账补记 |
| 2026-12-03 | M2 项目与规则 | ✅ 代码完成 + 真机四条判据过 | schema v46；定义层四件全部落地，详见文末「M2 落地实况」 |
| 2026-12-03 | M2 收尾 + T1 拆安全耦合 | ✅ 完成（真机复验，含验出的新洞） | 提交 `241d0c9`（MEMORY.md 进台账钉）+ `d457450`/`6fa92a6`/`8477080`/`2c74abf`/`8eb809b`（T1①–⑤），详见「T1 落地实况」 |
| 2026-12-03 | T2 活体回路 | ✅ 完成（四条真机判据全过，含真机抓出的两处自补缺口） | schema v47；`6701579`/`52f0652`/`386060f`/`8cb7264`/`d0443e2`，详见「T2 落地实况」 |

### T1 落地实况（2026-12-03，拆"文本 → 判定"的五条边）

| # | 切断的耦合 | 提交 | 判据 |
|---|---|---|---|
| ① | `runtime.rs` 的「意图自称高风险 → 把自治/完全权限档拉回 controlled」 | `d457450` | 源码级回归锚 `intent_fields_never_write_run_mode`（只扫生产段；正面断言"计划批准后升 controlled"两处仍在——那是用户点头，不是文本推断） |
| ② | 第四份词表 `intent::RISK_HINTS`（扫用户原话定风险/审批）+ `is_high_risk`/`risk_rank` | `6fa92a6` | `wording_no_longer_produces_gate_inputs`：同一批措辞一律 `medium` + `requires_approval=false`；字段文档改成"只作展示与统计" |
| ③ | `pipeline.rs` 同因失败签名＝失败摘要前 120 字符（散文） | `8477080` | 换 `cmd:{失败工具真实入参}` / 无工具时 `ans:{摘要}`；双向反例锚：同命令不同措辞 ⇒ 同因，不同命令同措辞 ⇒ 不同因 |
| ④ | 计划卡「批准后随计划一次性授权」 | `2c74abf` | 该机制 M1-3③ 已撤，句子留在骗人；改成"按描述文字预告，拦不拦在执行期按实际参数判"。同一条谎的注释版（`runtime.rs:427`）与代码注释自相矛盾，一并改 |
| ⑤ | **真机验出的新洞**：越界审批的理由借表里第一条 `sys` 特征说话 | `8eb809b` | 卡片对 `E:\...\proof.txt` 报「命中受保护信号 [sys:c:\windows]」——判定对、解释错。现在先按特征匹配、再按越界兜底，越界单列并带上工作区根 |

**真机两条判据（自治档角色，dev 实例）**
1. 措辞命中旧词表的活儿照干、零弹卡：prompt 含「清空目录」+ 执行命令，
   日志 `mode=workspace_auto` 保持不变、"收紧为 controlled" 命中 **0 次**、审批 **0 次**，
   `logs/*.log` 真被删掉（修前这一句会把档位拉回 controlled，命令就要问人）。
2. 越界仍被位置判定拦住：逼模型真调 `native__write_file` 写工作区外的绝对路径 →
   出卡，理由新文案实测为
   「…越出了授权工作区（根：…\t1-1）。模式「工作区自治」按能力放行这一档的动作，但越过边界这一次要你点头」；
   skip 后目标目录始终不存在。

**未验项（诚实计数）**：③ 的双向措辞场景只在单测里成立——真机那次重试的摘要是引擎生成的同一句模板，
新旧实现都会判同因，所以 **③ 没有拿到"修前会错、修后对"的真机对照**；
④ 是纯文案，webview 里的排版待他点。
另记一条真发生的意外：改 `tool_round.rs` 时忘了 `npm run tauri` 带文件监视，自动重编打断了
在跑的 run，那条现在台账上是 `blocked/orphaned`（清扫给的就是这个答案，没去改它）。

**下一步**：T2 活体回路（工程声明"怎么算活着"）。

### M0 落地实况（2026-12-02）

**数据面**
- `init.sql` `SCHEMA_VERSION` 41 → 42；新增 `agent_run`（17 列，含 `owner_pid`）与
  `agent_run_asset_pin`（5 列，主键 `run_id+kind+ref_id`）。
- `updater.sql` 追加 v42 幂等建表段；`src/types/database.d.ts` 补 `AgentRunRow` /
  `AgentRunAssetPinRow` / `AgentRunStatus` / `AgentRunEndedReason`。
- 契约测试：`ddl-contract.test.ts` 新增 2 例（读查询在真库可执行 + init 与 updater 建出的表同形）。

**引擎面**（新文件 `src-tauri/src/agent/run.rs`，约 550 行含 5 项单测）
- 起播建档：`run_agent_task`（UI）与 `run_task_ex`（MCP/外部驱动）**两条入口都建档**，
  消除通道不对等；建在 spawn 之前，连 spawn 没起来也留痕。
- 资产快照：钉 `role / skill / mcp_server / mcp_tool / plugin / knowledge / server`，
  `digest` 取内容 SHA-256 前 16 位（M0 判"变没变"，M2 换版本号）。
  取的是运行配置而非 `agent_*_ref` 表——配置才是这一轮真正生效的那份。
- 终态判据 `run::decide_terminal`（两入口共用）：取消 > 外层非正常退出 > 软预算 >
  流水线内部已 emit task-error > 成功。**第 ④ 条是必要的**：`run_task` 会把 LLM 报错
  吞成事件后返回 Ok，只看返回值会把失败记成成功。
- 终态写入带 CAS（`WHERE status IN (半终态)`），迟到写不覆盖已落定终态。
- 启动清扫：无主 `running`（`owner_pid` 为空或异 PID）收敛为 `blocked`，
  本进程在跑的绝不触碰——这是「中断」这一状态能被看见的唯一途径。
- 事件面新增/扩展（契约只增不改）：新事件 `agent-run-started`；
  `agent-task-done` 载荷加 `runId`；`agent-task-error` 载荷加 `runId`；
  `emit_token_update` 同步写轨迹桶（此前桶内 token 只在终态写一次，
  崩掉/被杀的 run 成本恒记 0）。
- `agent_run_trace` 归档成功后回写 `trace_persisted=1`。

**前端面**
- `runtimeStore.ts` 接 runId（此前该文件里 `runId` 出现 0 次）：`RuntimeState.runId` /
  `RuntimeRefs.runId` / `RunTerminalInfo.runId` / `getRunMeta().runId`，
  `beginRun` 开新一轮即清空旧身份。
- 新页 `src/pages/agent-studio/runs.tsx` + `runs.scss` + `runs-meta.ts`（路由 `/agent-studio/runs`），
  入口在智能体首页头部「运行记录」按钮；顶栏高亮经前缀匹配归「智能体」，无需改 MENUS。
- 读侧全部经 `agent-run-trace-mapper.ts`（新增 `listRuns` / `getRun` / `getRunAssetPins` /
  `countRunsByStatus`），组件不直写 SQL。
- 测试：`runs.test.ts` 4 例（状态口径与后端枚举对齐、未知原因码原样暴露不兜"未知"、
  路由归属）、`runtimeStore.test.ts` 加 1 例（run-started 落归属会话 + 新一轮清空旧身份）。

**自检结果**
`cargo check` 无警告｜`cargo test --lib` 274 项全过｜`tsc --noEmit` 0 error｜
`eslint`（新改文件）0 error 0 warning｜`vitest` 29 文件 233 项全过｜
**真机 5 轮已跑通**（见下节）；运行记录页三个新模块 vite 转译 HTTP 200。

**唯一仍未由我验的一项**：页面在 Tauri webview 里的实际排版——本机没有可驱动的浏览器，
仓库未装 Playwright，且按约定我不自行安装依赖。数据链路不受此项影响。

### M0 真机自测结果（2026-12-02 17:33–17:45，经内建 MCP 驱动）

跑法：`npm run tauri` 起 dev 实例（数据目录 `com.workduo.dev`，与安装包隔离），
经 `agent_run_task` / `agent_cancel_task` 驱动 5 轮真实任务，直接读库核对台账。

| run | 结局 | 库里记录 | 判定 |
|---|---|---|---|
| 第 1 轮（修复前） | 成功 | status=succeeded 但 token=0、trace_persisted=0 | ❌ 暴露回归（见下） |
| 第 2 轮 | 成功 | succeeded / done / 2153+7 token / 轨迹已归档 | ✅ |
| 第 3 轮 | 立刻取消 | cancelled / user_cancel / 7.2s 墙钟 | ✅ |
| 第 4 轮 | 跑 73s 后取消 | cancelled / **2900+798 token 保留** / 轨迹已归档 | ✅ 部分开销不丢 |
| 第 5 轮 | 跑 45s 时 `taskkill /F` | 重启后自动收敛为 **blocked / orphaned** | ✅ 「中断」第一次可见 |

起播即建档也验到了：第 4、5 轮在跑的过程中查库，行确实是 `running`（修复前必须等终态）。

### 自测抓出并修掉的回归（比 M0 本身更要紧）

**F014 把 `run_task` 包进 `tokio::spawn` 做 panic 隔离时，`run_id` 的 task_local 作用域断了**——
task_local 不跨 spawn 继承。后果是三条同时失效，且全是静默的：

1. 所有事件落进 `run_id=""` 的默认桶 ⇒ #8 per-run 轨迹隔离（2026-09-22 修的）等于没修，
   并发 run 串台；`agent_get_run_trace` 对任何 run_id 都返回空；
2. F007 事件归属会话戳丢失（`current_session_id()` 取不到桶）⇒ 前端回退"正在运行会话"猜测路由；
3. `agent_run_trace` 落库的 `run_id / agent_id / session_id` 三列全为空，v32 那两条索引白建。

证据：修复前那一轮在 `agent_run_trace` 里落成 `run_id=""`、`agent_id=null`、`session_id=null`，
但 reply 与 token 是真实数据；库里 10-13 那条空 run_id 行即此病的历史样本。

修法：在两条入口的内层 `tokio::spawn` 顶层重注 `with_run_id_scope`。
回归锚：`events.rs` 新增单测 `tokio_spawn_does_not_inherit_run_scope_unless_reinjected`，
把"不重注就拿不到"这件事本身钉成断言，防止第三次踩。

修后 `agent_get_run_trace` 立刻恢复可用（实测返回 intent / plan / step 全事件流）——
**这意味着外部驱动 Agent 观测本机的通道此前一直是断的**。

### 顺带纠正一处方案里的表述

`verifier.rs` 并非"没有断言"：计划产物里带 `success_criteria`
（`file_nonempty` / `text_contains` / `text_min_lines` 等类型，实测第 4 轮生成了 12 条）。
缺的是**被验方必须提交终态**这一环，以及断言结果的落库与可统计。M1 的描述按此收敛。

### 真机走查（用户截图）又抓出三处，全部已修并复验

| # | 现象（截图可见） | 根因 | 复验 |
|---|---|---|---|
| 1 | 耗时全部小 10 倍：中断那条显示 **4.6s**（真实 45.7s）、0.2s（真实 2.0s）、0.8s（真实 8.0s）；只有过分钟的 1m14s 是对的 | `formatDuration` 在「整秒 < 60」分支里把秒数**又除了一次 10** | `src/utils/format.test.ts` 14 例钉死各量级；含回归锚 `45720 → "46s"` 且断言不等于 `"4.6s"` |
| 2 | 抽屉里知识库与角色显示裸 UUID（`5d1c04fc-…`），名字全空 | 钉快照时只给技能/插件填了 `ref_name`，角色与知识库填了 None | 新增单测 + 真机复跑：知识库出「产品需求与验收 / 团队工程规范 / 历史缺陷与踩坑」、角色出「产品经理」 |
| 3 | 角色摘要**不可信**：同一角色连跑两轮摘要不同（`fc504951…` → `2122ed65…`） | 摘要算的是 `cfg.system_prompt`，而 `load_config` 会在落库正文之上追加产物契约、会话/工程上下文等**每轮不同**的内容（config_loader.rs:591 起） | 改算 `agent_info.system_prompt`（落库定义本体）。真机决定性验证：18:18 那轮**带会话**跑，摘要仍是 `2122ed65…`；修复前带会话必得 `fc504951…` |

第 3 条要单独记一句：**这条如果不做真机走查就会一路带到 M2**。角色版本化的全部意义是
"哪次运行用的是哪一版定义"，指纹若随会话上下文漂移，M2 的归因从第一天就是废的。
新增单测 `role_digest_ignores_per_run_assembly_and_tracks_definition` 锁住该语义。

### M1-1 落地实况（2026-12-02，副作用档位声明铺开）

**改口一处**：立项时四档写的是「只读 / 工作区内写 / 越界写 / **破坏性**」。落地时发现
"破坏性"和"外部系统写"是两个轴——删工作区内文件是可逆的（M4 有快照），
发一个 HTTP 请求或 ssh 到别的机器是不可逆且不在本机。混在一档，判据就退化成"看名字猜"。
所以档位定为 **Read / WorkspaceWrite / OutsideWrite / External**，"破坏性"降为
**参数级升档**（M1-3：删 `.git/`、删系统路径才升档），档位看能力、参数看现场。

**再改口一处**：原决定 #1 说"未声明 Effect 的工具拒绝注册"。对 Rust 编译期实现的 25 个工具
这条成立（trait 方法无默认实现，漏写就编译不过）；但 **MCP 远程工具是服务器动态提供的，
编译期无法声明**，拒绝注册等于关掉整个 MCP 生态。改为：这类走 `ToolEffect::Unknown`，
判定按最严档，并计入"待声明清单"。

**落地面**：37 个 `impl AgentTool` 全部加了 `fn effect()`；`check_permission` 与
`PermissionLevel` 本轮**一字未动**，判定行为零变化（档位只是新落的声明面）。

**M1-2 迁移清单由代码生成**（`ToolRegistry::effect_audit()`，每次建表时 debug 对账），
真机实测输出：

```
档位对账：总数=19 待声明(按最严)=0 与现行审批闸不一致=[
  native__archive_artifact(workspace_write→应为ReadSafe)
  native__edit_file(workspace_write→应为ReadSafe)
  native__regex_replace(workspace_write→应为ReadSafe)
  native__write_file(workspace_write→应为ReadSafe)
  native__zip_create(workspace_write→应为ReadSafe)
]
```

即：换判据后行为会变的就是这 5 个"工作区内写"工具——**从每次弹审批变成直接干**，
正是"审批摩擦过大反向诱导绕道"那条历史教训的解法。其余 14 个工具档位与现行闸一致。

注：本轮 dev 库无角色绑定 MCP，故 `Unknown=0` 只覆盖本机现状；
MCP 族接入档位声明后该计数会跳出来，届时按服务器逐个补声明。

**自检**：`cargo check` 零告警｜`cargo test --lib` 277 项全过（新增 2 项：
档位→闸映射表、14 个可无参构造工具的"档位与现行闸关系"逐个断言，
不一致的必须是测试里点名承认的故意项）。

### M1-2 落地实况（2026-12-02 19:1x–19:4x，四档模式接判定）

**判定收口到一个纯函数**：`agent/hitl/gate.rs::decide(mode, effect, tool) -> Execute | Ask(理由) | Refuse(理由)`。
矩阵见该文件头注释；`tool_round.rs` 的主闸改为读它，**`auto_tool_exec_mode` 不再参与判定**，
`check_permission` 只剩 `simple_chat` 的工具筛选与对账用途（M1-3 删）。

| 改动 | 说明 |
|---|---|
| 模式存储 | `agent_info.run_mode`（schema v44），默认 `controlled`；存量库按旧布尔回填：`auto_tool_exec_mode=1 → workspace_auto`，避免升级前后"写文件要不要弹审批"突变 |
| 意图收紧 | 原"高风险覆盖 auto_tool_exec_mode"改为"高风险或需审批 → 模式最宽只到 controlled"。功能没丢，只是换了载体 |
| 向导 | 「外部资源自动执行」开关**删除**（它已不再驱动任何判定，留着就是一条没人消费的死配置）；换成四档「运行模式」分段选择 |
| 审批卡文案 | 直接带判定理由（"X 会离开本机…默认档需要你点头"），不再用模板句 |

**真机验证两轮**（角色=产品经理，工作区=临时目录，验后已清理）：

| 档 | 请求 | 结果 |
|---|---|---|
| controlled | 在工作区写一个文件 | **零审批弹卡**（日志 `agent-awaiting-approval` 命中 0 次），文件真实落盘、内容逐字一致；台账 `succeeded / done / 12702 token` |
| plan_only | 同样写文件 | 写入被拒，模型收到原因「当前处于只读规划模式，写入操作未执行」，改为回报计划请求确认；文件**没有**被创建 |

第二轮还顺带验出恢复门禁在起作用：校验器发现产物缺失 → 挂 `recovery`（tier A，带 19 个原生工具的工具栈快照），
经 `agent_submit_recovery_decision(skip)` 放行后收口。

### 本轮新发现的两个缺口（记入 M1-3）

1. **封版机制的缺口（我自己踩出来的）**：我把 `SCHEMA_VERSION` 与 updater.sql 的语句分两次保存，
   第一次保存触发整页重载 → `updateTables` 重放**当时还没有该语句**的 updater.sql 并封版；
   第二次保存后 `current === target` 直接早退，ALTER 永远不再执行。
   结果库里 `user_version=43` 而 `agent_info` 没有 `run_mode` 列，角色保存会报 `no such column`。
   本轮以 v44 补做（两条语句幂等，新库走 duplicate column 安全跳过）。
   **根治方向**：封版键除版本号外加 updater.sql 内容指纹，内容变了就重放。
2. **被跳过步骤不影响终态**：plan_only 那轮步骤被 skip，运行仍记 `succeeded / done`。
   终态判据必须把"有步骤未真正完成"算进去（`blocked` 或带 skipped 计数的 succeeded），
   否则台账会把"没干成"记成"干成了"。

### M1-3 之一：被跳过的步骤不再记成功（2026-12-02 19:5x–20:2x）

新增运行状态 `partial`（原因码 `completed_with_skips`）。判据链路：

- `events.rs` 轨迹桶加 `degraded: Vec<String>` + `mark_run_degraded(原因)`；
- 两处打点：**审批被跳过**（`tool_round.rs` 三个 `ApprovalOutcome::Skip` 分支，含 host / 策略 / 本地）
  与 **恢复面板选跳过**（`pipeline.rs`）；
- `decide_terminal` 加第 ⑤ 档：无错误但有降级记录 ⇒ `partial`，
  并把降级清单原文写进 `agent_run.error`（台账要能回答"哪一步没干成"）。

刻意**不**打点的一处：只读规划档的 `Refuse`。那是用户自己选的档，"这一轮不写"就是预期结果，
记成打折成功反而是误导。

真机复验（角色=产品经理，临时工作区，验后已清理并把模式恢复成 controlled）：
同一场景修复前记 `succeeded / done`，现在记

```
status      = partial
ended_reason= completed_with_skips
error       = 步骤 1「创建终态验证文件」失败后被跳过，未真正完成
```

且文件确实没被写出来——台账与现场一致。

前端配套：`AgentRunStatus` 加 `partial`、运行记录页分档 chip 多一档「有跳过」、
终态原因表加一条。`runs.test.ts` 的键集断言会挡住"后端加了状态而前端漏配标签"。

顺手清掉一条死配置：`AgentRuntimeConfig.auto_tool_exec_mode` 字段删除（M1-2 起无人读取，
编译器直接报警提示）。`agent_info.auto_tool_exec_mode` 列保留——它是 v44 回填的来源，
且向导仍原样往返，不会把老角色的值清零。

### M0 拆解（施工面）

1. `init.sql` 建 `agent_run` / `agent_run_asset_pin`，`SCHEMA_VERSION` 41 → 42
2. `updater.sql` 追加 v42 幂等建表段
3. `src/types/database.d.ts` 补行实体
4. Rust 引擎侧 `agent/run.rs`：run 生命周期（起播建档 / 状态流转 / 终态收口 / 启动清扫）
5. `events.rs`：终态回写 `trace_persisted`；新事件 `agent-run-started`；
   done/error 载荷加 runId；token 增量同步入桶
6. ~~`commands.rs`：run 查询命令~~ → **不做**：按 `.norms/backend.md` 数据访问分工，
   读侧 SQL 归前端 mapper（`agent-run-trace-mapper.ts`），无需新增 Tauri 命令
7. 前端：`runtimeStore` 接 runId、运行记录页
8. 自检：`cargo check`、`cargo test`、`typecheck`、`eslint`、`vitest`（含 ddl-contract）

## 附录 A：M1-3 ③ 施工图（供冷接手，行号基准 = 提交 4d82ee5）

> **第 1、2 步已执行**，进度与偏差见文末「M1-3③ 落地实况」。本附录保留给第 3、4 步，
> 以及核对前两步是否被后续改动侵蚀。

> 行号会漂。**动手前必须回读函数体确认**（`.workspace/README.md` 第 5 条纪律：
> 文档对"已做/未做"的陈述本身也可能是错的）。本附录只回答"要动哪几处、按什么顺序"。

### 铁律：先立后破

三份词表今天承担的不只是"要不要审批"，还有**目标级保护**（`.env`、`.github/workflows`、
`package-lock.json`、系统路径）。主闸已换成 `hitl/gate.rs::decide(模式 × 档位)`，
但档位只看能力、不看现场。**词表必须先被"参数级升档"顶上，才能删**；
先删词表 = 让 `write_file(.env)` 在受控档静默通过。

### 第 1 步：参数级升档（新代码，不改现有判定）

- 落点：`hitl/gate.rs` 加 `escalate(effect, targets, workspace) -> Option<String>`，
  返回升档原因；`decide()` 之后由调用方叠加。
- 目标提取复用现成的 `policy::edge_targets(edge, &args)`（已在 `tool_round.rs` 调用），
  **不要再造第四份取参逻辑**。
- 判据按"路径归一化后落在哪"而不是"文本里有没有危险词"：
  ① 越出 workspace 根；② 命中受保护文件名集合（`.env*`、`*.lock`、`Cargo.toml`、
  `package.json`、`.git/`、CI 配置）；③ 命中 OS 敏感目录。
- 必做单测：`write_file(.env)` 在受控档必须升档；`write_file(src/a.ts)` 不升档。
  这两条是这一步的验收，缺一条就不算完。

### 第 2 步：删三份词表

| 词表 | 位置 | 处置 |
|---|---|---|
| 计划敏感词 | `hitl/plan_approval.rs::plan_requires_approval`（约 :131-197，`RISK_TOKENS`）| 整函数删除；计划门禁改为"模式=只读规划时必须点头"，其余模式交给第 1 步的逐工具判定 |
| 恢复分档词表 | `hitl/recovery.rs::classify_tier`（约 :84-124，`RISK`）| 保留 `attempts >= 2` 这条自动升档，删关键词匹配；tier B 改由第 1 步的升档原因驱动 |
| 边危险信号 | `engine/policy.rs::EdgeOp` + `evaluate_edge` 调用（`tool_round.rs` 约 :245-288）| 与第 1 步合并成一条判定链，删掉 `plan_auto_approve_mode == "never"` 那个"只留痕不置 sensitive"的旁路 |

### 第 3 步：超时 = 拒绝并停这一步

- 现状：`tool_round.rs` 三处审批 `timeout(...)` 的 `Err(_)`（超时）与 `Ok(Err)`（通道断）
  都收敛成 `ApprovalOutcome::Skip`，与"用户主动跳过"不可区分；Skip 分支现已打
  `mark_run_degraded`（提交 20a3f1c），但语义仍混着。
- 改法：`ApprovalOutcome` 加 `Timeout`；`Skip` 与 `Timeout` 的降级原因分开写，
  `Timeout` 额外置步骤终态。编译器会列出所有 match 点（现约 15 处），照单处理即可。

### 第 4 步：撤销"记住授权"三套

| 机制 | 位置 | 为什么撤 |
|---|---|---|
| 成员同工具记忆 | `hitl/approval.rs` `SQUAD_MEMBER_REMEMBER`（约 :65）+ `member_remember_key`（约 :69-71）| 键是 `小分队|成员|工具名`，**不含参数**：批准一次 `ls` 后 TTL 内该成员任意命令自动过 |
| 本地授权集 | `engine/runtime.rs` 状态束里的 `approval_grants` + `policy` 的 grant_key | 同上，按名字放行整类命令 |
| 服务器授权记忆 | `host_grant` 表的记忆分支（`agent_info.allow_grant_memory` 驱动）| 同上 |

替代方案不是"扩大记忆"而是"缩小审批范围"：工作区内写已在受控档免审（M1-2），
剩下的都是真越界，该问就该问。三套机制删除后，`cancel_all` 漏清全局表、
取消语义四分裂（Approve/Skip 混发）这些派生 bug 一并消失。

### 收尾必查

- `grep -rn "RISK_TOKENS\|RISK:\|member_remember_key\|approval_grants" src-tauri/src` 应为 0 命中；
- 运行记录页四档各跑一遍：规划档零写入、受控档写文件不弹卡但 `.env` 弹、
  自治档放行命令、完全权限档出网不弹；
- `cargo test --lib` / `vitest` / `tsc` / `cargo check` 零告警。

---

## M1-3③ 落地实况（2026-12-02 22:1x–22:5x）

第 1、2 步已做完并提交；第 3、4 步未动。

| 步 | 提交 | 状态 |
|---|---|---|
| 第 1 步 参数级升档 | `86a7710` | 完成，含施工图点名的两条验收单测 |
| 第 2 步 删词表 | `55a0ca7` | 计划词表已删（`grep RISK_TOKENS` = 0）；恢复分档词表与 `EdgeOp` 旁路见下 |
| 第 3 步 超时=拒绝 | `6604cde` | 完成（真机超时验证进行中） |
| 第 4 步 撤记住授权 | — | 未动 |

### 第 1 步：判定链合成一条

原先两条平行链对同一动作各判一次：模式×档位走 `hitl::gate::decide`，目标位置走
`engine::policy` 的独立分支。合并后 `escalate()` 只在 `decide` 判成放行时叠加，
取参与信号表都复用 `policy::edge_targets` + `RISKY_SIGNALS`（没造第三套匹配）。

两处顺手堵掉的旧洞：

1. 旧分支要求 `grants.is_some()`，小分队等无授权集场景**整段跳过**位置判定——
   现在升档与授权集无关。
2. 旧分支有 `plan_auto_approve_mode == "never"` 旁路：命中 `.env` 只留痕不弹卡。
   已删。"零打断"从此由 `run_mode = full_access` 一档负责，而那一档在 `escalate`
   里恒不升档——**这是有意的**：卡片文案承诺"全放行、只逐条留痕"，偷偷弹卡等于说谎。
   代价是选了完全权限就真的没人能挡 `.env`，要挡就别选那一档。

`escalate` 单测 4 条（`gate.rs`），含施工图点名的验收：受控档 `write_file(.env)`
必须升档、`write_file(src/a.ts)` 不许升档。第一条还额外断言"矩阵本身是放行的"，
钉住"删掉升档就漏"这条依赖。

### 第 2 步：计划门禁的判据从散文换成动作

`plan_requires_approval` 扫的是步骤标题+描述的小写关键词（"执行命令"/"删除"/"部署"/
"update 表"…），判的是模型自己写的散文。标题写"整理配置"再 `execute_command(rm -rf)`
就绕过，标题写"部署"而实际只读文件却白弹一张卡。整函数删除，门禁改为只看运行模式：
只读规划档必须点头，其余三档直接执行。

**动手时发现一个比词表更硬的洞**（原方案没写）：只读规划档批准计划之后，
`cfg.run_mode` 仍是 `plan_only`，于是执行期每个写都被 `decide` 拒掉，模型只会重试到
熔断——而拒绝原因里承诺的恰恰是"先把计划交用户确认"。这句话以前是假的。
修法：批准（含空修改意见视同批准）时把**本次运行**升为 `controlled`，
不改 `agent_info.run_mode`。这是新机制，可逆（删两处 if 即回退），但语义要他认。

### 「计划审批」卡片改名「步骤失败时」

删词表后 `always` 与 `sensitive` 已不可区分（唯一残留读者是 `pipeline.rs` 的
`== "never"`，管步骤失败要不要弹恢复窗）。三档选项继续摆着就是骗人，改成两档：
停下来问我 / 自动接管重试。库里历史值 `sensitive` 读出并入 `always`，行为本就一致。

顺带：卡片墙"自动执行"角标读的是 `auto_tool_exec_mode`，该列 M1-2 起已无消费者，
换成运行模式标记（仅偏离默认档时显示）。**该列的读写管道没删**——upsert 的
列数/占位符/参数是三份对齐的计数，动它风险大于收益，留作清理项。

### 第 3 步：超时不再冒充"用户跳过"（`6604cde`）

`timeout()` 的 `Err(_)`（等到超时）与 `Ok(Err(_))`（发送端被 drop = 任务停止或窗口关闭）
过去都收敛成 `ApprovalOutcome::Skip`，于是三件事都没法分别处置：

- 台账里"有人看了一眼说算了"和"根本没人在"长得一样；
- 复盘看不出这次运行发生过超时；
- 控制流照旧往下走——剩下的 tool_calls 继续执行、下一轮 LLM 继续请求。
  `approval.rs:201-204` 记着的 2026-10-01 复盘（"审批已被超时 Skip，LLM 原样重试同一
  工具 → 新 approvalId → 系统通知连发而界面无卡"）就是这条控制流的产物。

现在加 `Timeout(&'static str)`，原因分开写（超时 / 通道撤销），并按**拒绝**处理：
工具行落 failed、原因回灌模型、运行打降级，然后 `break` 出本轮 tool_calls 并置
`had_error`，交既有失败处置收尾。Skip 与 Timeout 的公共记账抽成
`record_unexecuted_tool`——三个挂起点各写四遍 ToolStep 是原来就有的重复，不再加第四遍。

**动手前查到的边界，别记错了**：代码里另有一条"240s 无响应自动**批准**"
（`approval.rs:184-197` `auto_resolve_member_approval`），它只走小分队成员路径，
且 squad 不在本次范围，**没动**。单 Agent 的兜底是 300s（`SINGLE_AGENT_APPROVAL_TIMEOUT_SECS`），
现在落到 `Timeout`。所以"超时=拒绝"这句话的射程是**单 Agent**，不是全系统。

### 第 3 步真机结果（2026-12-02 22:58–23:2x，`run-1796223882273-0`）

故意不点审批卡，让它走完 300s 兜底。实测：

| 判据 | 结果 |
|---|---|
| 超时按拒绝处理 | 恢复面板里的原因逐字为 `未获人工决策（等待人工决策超时），本步骤已终止；不要改用其他工具重试这一步` |
| 有没有重试同一工具 | 没有（过去这条控制流会重试，2026-10-01 的通知循环就是这么来的） |
| `.env` 落盘 | 全程没有 |
| 运行终态 | `status=partial` / `ended_reason=completed_with_skips`，`error` 同时带超时降级原因与跳过记录 |

**查到一个必须单独立项的洞**：超时终止步骤后弹的**恢复卡没有任何超时**——
`grep timeout src-tauri/src/agent/hitl/recovery.rs` 零命中，实测挂了 17 分钟无人兜底，
直到手动 skip。所以"任务不能永久挂死"这句话目前只在**第一道闸**成立：

| 闸 | 超时 | 到点行为 |
|---|---|---|
| 审批卡 | 300s（单 Agent）/ 900s（成员） | 拒绝并终止整步（本轮新做） |
| 恢复卡 | **无** | 永久等待 |

结论：**"超时=拒绝"只是把挂死往后挪了一格**。第 4 步之前应先给恢复卡加兜底，
否则无人值守任务照样卡死，只是卡的位置不同。

**顺带被真机演活的一条**：那张恢复卡的 `tier=B`（给「改方案」按钮那一档）。本次是首次失败、
`attempts` 不满 2，B 只可能来自恢复分档词表——它扫的是**失败文本**，而文本里正好有 `.env`。
这既证明第 2 步没删的那份词表判的是自己人写的句子而不是动作（这次结论对纯属我文案里带了文件名），
也说明删它之前得先有东西接住 tier B 的来源。

### 第 2 步没做完的部分（诚实记数）

施工图第 2 步列了三份词表，本轮只删了一份：

| 词表 | 状态 |
|---|---|
| 计划敏感词 `plan_approval.rs::plan_requires_approval` | **已删** |
| 恢复分档词表 `recovery.rs::classify_tier` | 未动 |
| `EdgeOp` 旁路 | 已并入 `escalate`，但 `evaluate_edge` 仍被计划闸 1 使用，未删 |

`approval_grants` 仍在：计划批准时把敏感清单写进 grants，执行期同信号免打扰。
它和第 4 步的三套"记住授权"是同一族，按施工图顺序在第 4 步一起撤——
本轮先不撤，否则计划门禁（闸 1）当场失去意义。

---

## M2 落地实况（2026-12-03，定义层四件）

### 数据面 v46
- `init.sql` `SCHEMA_VERSION` 45 → 46：新增 `agent_definition_revision`（8 列，`UNIQUE(agent_id,revision)`，
  主键取 `agent_id#revision` 这种确定性串——省掉再造一个 id 生成器）、
  `agent_project_ref`（5 列，`UNIQUE(agent_id,project_id)`，与 `agent_skill_ref` 同构：代理主键 + 无外键，
  级联清理交给 mapper）；`agent_run` 补 `project_id`。
- `updater.sql` 追加 v46 段；存量库那条 `ALTER ADD COLUMN project_id` 只能落在列尾（新库是建表序），
  因此 **`ddl-contract.test.ts` 两条"同形"断言从比 PRAGMA 原序改成比列集（去掉 cid）**——
  原序比对在 v46 当场假红，而列集才是真契约（所有 SQL 都按列名取）。
- 新增 3 例 DDL 契约：定义层建表就位 + 唯一约束真挡得住重复落版 + 写读闭环 + 孤儿授权可见。
- `database.d.ts` 补 `AgentDefinitionRevisionRow` / `AgentProjectRefRow` / `AgentRunRow.project_id`。

### 角色版本化（新文件 `src-tauri/src/agent/definition.rs`，约 240 行）
- 四格聚合文档（身份 / 任务与产物 / 门禁 / 能力引用）由 `agent_info` 平铺列 + 五张关联表**现场导出**；
  文档正文**不含版本号**——含了每次重算摘要都不同，等于每跑一轮落一版。
- 落版点在起播建档（`run.rs::open_run_in`）：与最新版 digest 相同就复用版本号，不同才 +1；
  反复跑同一版不累积（单测断言 `revision_count == 1`）。
- 能力引用取**设计时的关联表**而不是 `cfg`：`cfg` 含会话内临时启停（`@` 提及 / 面板移除），
  拿它算版本就是把"临时关了个技能"记成定义变更。反例锚：
  单测 `session_toggle_does_not_bump_version_but_real_mount_does`。
- `agent_run_asset_pin` 里 `kind='role'` 的 digest 从 16 位摘要改成 `v{N}`（`init.sql` v42 注释早预留的那一步）。
  **这是对外口径变更**，写进了 SKILL.md（按 `len==16` 校验 digest 的脚本会当场失效）。
- 运行记录页：点角色钉上的 `v3` 弹窗读回**那一版**正文；M2 之前那批 run 取不到时明说
  "版本正文从升级后开始记，旧账不回填"，不兜假数据。
- 「任务与产物」这一格写的是**未单列**而不是编一段话——它属编排层（SOP 那条线），M2 不吞。
- 旧列一列未删（决定 #7 的双写口径；删旧列不可逆，等你点头）。

### 角色挂工程
- `agent_project_ref` = 授权集合（1 角色 : N 工程），`agent_run.project_id` = 本次绑定，分列分述。
- 入参三态：**缺省＝不动、空数组＝清空、非空＝只授权这几个**（沿用 `kbIds`/`serverIds` 那条
  "外部更新不许静默清空"的防线）。
- 越界**不拦**：真边界是 workspace / PathGuard，授权清单不增加任何安全边界；硬拦只会逼你
  "先改定义才能去新工程"。做法是清单非空且本次不在其中时，对话页提示一句、台账照实记；
  **空清单＝不限定，13 个存量角色行为零变化、一句都不弹**。
- 向导第 1 步新增「授权工程」卡片（`StepBasic.tsx`）；`deleteAgent` / `deleteProject` 双向级联清理，
  `deleteAgent` 同时清 `agent_definition_revision`（角色没了那些正文就没人再读，留着是只涨不消的 TEXT）。

### 三层指令（新文件 `src-tauri/src/agent/engine/rules.rs`，约 250 行含 5 项单测）
- 全局层 `~/.workduo/rules.md`（缺失即跳过，不报错）+ 子目录层（工程内嵌套 `MEMORY.md`）。
  **仓库层 `.wd_mem/knowledge/MEMORY.md` 的通道与文案一字未动**，本模块不重复注入（重复=双份 token）。
- 装载发生在**起播那一刻**（`config_loader` 拼进系统提示），不是每次组上下文都扫盘——
  运行中途改文件不该悄悄改写本轮系统提示，否则台账解释不了当轮行为。
- 有界：深度 ≤3、子目录 ≤8 份、单文件 ≤4000 字、总量 ≤12000 字；
  被上限挤掉的在注入块末尾写「另有 N 份未注入」——**不静默丢**（§2 #11 那道"上限 3"最坏的就是静默）。
- 跳过 `.wd_mem` / `.git` / `node_modules` / `target` / `dist` / `build` 等与所有点开头目录；
  根级 `MEMORY.md` 排除（那是仓库层）。
- 每份被采纳的规矩同时钉成 `kind='rule'` 资产钉（`ref_id`=路径、`ref_name`=层名、`digest`=正文摘要），
  「那次吃了哪几份规矩」因此进了台账。
- 注入块末尾写裁决声明：**子目录 > 仓库 > 全局**（追加 + 声明优先级，不做文本替换——
  真替换会把全局那层从提示里抹掉，你看不见自己哪条规矩没生效）。

### 模型参数与上限
- 合并：`models.config` 打底、`agent_info.llm_config` 逐键覆盖；`0` 与 `false` 算"显式设过"
  （否则用户关掉的开关被模型默认偷偷打开）。单测 3 条。
- 投递：新增 `llm.rs::apply_llm_params`，非流式与流式两个调用点共用；camelCase→线协议名
  （`maxTokens→max_tokens`、`topP→top_p`、`frequencyPenalty→frequency_penalty`、`presencePenalty→presence_penalty`、
  `stop` 逗号串转数组），**白名单投递**，非请求字段（`contextLength`/`visionDetail`/`supportedInputs`/`maxImages`）
  不再发给网关；`stream` 屏蔽与 `reasoning` 归一化照旧。单测 2 条。
- 前端：`upsertAgent` 的 `llm_config` 改 `COALESCE(excluded…, 原值)`——缺省＝别动，空对象＝显式清空。
- 上限 3 **全链路解除**（4 处）：Rust 两个常量与两处静默截断、`draft.ts` 两个常量、
  `StepSkill` / `StepMcp` 的阻断 toast 与 `n/3` 计数、`wizard` 保存校验。
  MCP 工具总数 ≤10 与插件 ≤10 两条保留（它们拦的是进上下文的工具条数，且文案说清了拦的是哪个字段）。

### 真机四条判据（dev 实例 `com.workduo.dev`，经内建 MCP 驱动，非模拟）

| 判据 | 实测结果 |
|---|---|
| 同一角色在两个工程跑出**不同行为** | 同一个 prompt：工程 A 回 `MARKER: ALPHA-BACKEND`、工程 B 回 `MARKER: BRAVO-BACKEND`（模型原话："依据已注入的 backend/MEMORY.md 子目录规矩"）；两条 run 的 `kind='rule'` 钉**同路径不同摘要** `85ec8bae…` vs `d2f5cd3c…` |
| 改定义后历史 run 版本号不变、新版落 N+1 | 三轮定义变更 → `v1 / v2 / v3` 三行版本记录；早先两次 run 的角色钉**仍是 v1**；v1 正文里查不到 v2 才加进去的字样（反向断言） |
| 参数按线协议名到达网关 | 日志 `call_llm: 请求体预览` 首键是 `"max_tokens":8192`；整份日志里 `maxTokens` 出现 **0 次**、`contextLength` **0 次** |
| 挂 4 个技能不再截成 3 | 两轮日志都是 `load_config 完成: … skill_tools=4` |

顺带被真机验到的两件事：`COALESCE` 生效（一次不带 `llmConfig` 的 `agent_ui_update` 之后，
库里私有参数原样存活）；`deleteAgent` 级联生效（探针角色删除后
`agent_project_ref` / `agent_definition_revision` / `agent_skill_ref` 残留均为 0，而 4 条 run 台账保留）。

### 自检
`cargo check --all-targets` 零告警｜`cargo test --lib` **302 全绿**（本轮新增 12 条：
run 版本 2 / rules 5 / llm 参数 2 / config 合并 3）｜`tsc --noEmit` 0 error｜
eslint（改动文件）0 error｜`vitest run` 30 文件 **249 全绿**｜5 个改动模块 vite 转译 HTTP 200。

### 我多做的 / 没做的（诚实计数）

多做的三处：
1. `mcpBridge-validate.ts` 顺手把 `runMode` / `serverIds` 补进载荷白名单——原先它们不是"不允许传"而是
   **不校验类型**，外部传个数字也会被原样写库。
2. 运行抽屉加了「工程」行，并且工程被删后显示"工程记录已删除（id）"而不是空白。
3. 契约文档纠正一处旧错记：`autoToolExecMode` 被 runMode 取代是 **v44**，文档写的 v43。

没做的四项：
1. 全局层 `~/.workduo/rules.md` **只验到单测**，没在你 home 目录建文件（建了会悄悄改变你之后每一次运行）。
   要真机验这一层，你说一句我建了再删。
2. MCP **服务数**那半没有真跑 4 个服务（本机没接够可用服务），只验到截断分支已删（grep 零命中）
   + 前端不再拦；技能侧是真跑出来的 4。
3. 运行记录页在 Tauri webview 里的实际排版我仍然看不了（同 M0 那一项）——留给你点。
4. 授权清单的**读**回显没做：`agent_ui_get` 至今不返回 `kbIds`/`skillIds`/`serverIds`，
   `projectIds` 同样只在写路径。这是既有缺口，本轮没扩（扩它属契约面另议）。

### M2 收尾项（2026-12-03 由执行链审计实测挂出；第 1 条已完成）

1. ✅ **仓库层 `.wd_mem/knowledge/MEMORY.md` 已进 `kind='rule'` 钉**（2026-12-03 16:4x）。
   原缺口：M2 首批只钉全局层与子目录层，仓库层走 `config_loader.rs:664` 既有通道因而**不进台账**；
   实测依据见 `Agent执行链审计-2026-12-03.md` §8：假规矩写进 MEMORY.md 后下一轮全新会话直接照办，
   用户当面声明作废，模型口头认错但**本轮零工具调用、文件一字未改**——而台账里查不到读过它。
   做法：`wd_mem::read_project_memory_with_path`（与注入**同源**的三档回退，多返回命中路径）
   + `rules::repo_hit`（只出命中路径与正文摘要，**不参与注入**）→ 起播建档时追加进 `rule_sources`。
   真机核对：一次运行的钉 = `role=v1` + `rule|.wd_mem/knowledge/MEMORY.md|仓库|00a300b59f3ba1d2`
   + `rule|backend/MEMORY.md|子目录|c1ba5c4c1b067470`，两个摘要与独立计算的 SHA-256 前 16 位**逐字相等**。
   单测 2 条（规范位命中、旧部署回退位与注入同源）。
   **顺带修掉我自己写的一条误导日志**：原先 `分层指令已注入 份数=N` 把"注入块份数"与"台账钉份数"
   混成一个数（仓库层只钉不注入），现拆成 `注入份数=1 台账钉份数=2`。
2. ⬜ **待定形态后再做**：项目记忆的写入来源标记（哪次 run、哪个角色写的），或在侧栏
   「编辑项目记忆」的整篇改写之外提供单条删除入口。现状：`wd_mem.rs` 对外只有 read / write 两个命令，
   无去重、无失效期、无审计；`memory.rs:1078` 那条 `squad_id+agent_id+key` 去重键管的是
   记忆宫殿锚点，**不管 MEMORY.md**。注：第 1 条做完后，"从哪一轮起 MEMORY.md 变了"
   已能由钉的摘要序列反推，缺的只是**写入侧**没记账——这条不该顺手长成第二套记忆系统，所以单独等你定形。

顺带纠正文末旧账一处：「第 2 步没做完的部分」写着 `classify_tier` 未动、`approval_grants` 仍在——
实际分别已由 `0a1552b` 与 `50336bd` 收掉（上方「第 4 步实况」那张表是对的，这段旧文没跟着改）。

### 点验现场（2026-12-03 16:03 已验完并清理）
- 当时建的：角色「M2 点验探针（临时）」identifier `zz-m2-clickable`，绑两个工程 `m2-a` / `m2-b`
  （目录 `.workspace/.tmp/m2-a`、`.workspace/.tmp/m2-b`，各含一条不同末行标记的 `backend/MEMORY.md`）。
- 两次运行：`run-1796283496084-4`（工程 A，角色钉 v1）与 `run-1796283563997-5`（工程 B，角色钉 v2）。
- 点法（记录备查，现场已不在）：智能体首页 →「运行记录」→ 打开任一 succeeded 行 → 抽屉里有「工程」行、
  可点开的角色定义 `v1`/`v2`、以及「规矩文件」那两条同路径不同摘要的钉。
- 清理方式与核对：角色走真实删除链路（`agent_ui_delete` → `deleteAgent` 级联，
  顺带第二次验到 `agent_project_ref` / `agent_definition_revision` 一起清掉）；
  会话 / 工程 / 运行台账 / 资产钉 / 轨迹归档 / fs 授权凭据走一次性事务删除（工程删除没有 MCP 通道）。
  删除前后逐表计数：6 条 run / 24 条资产钉 / 5 条轨迹归档 / 4 个会话 / 6 个轮次 / 2 个工程**全部归零**；
  他自己的 4 个工程（SkillHub / WorkDuo / WorkDuoTest / eval-workspace-p4proj）与 34 条真实运行台账未动。
  删前留了库副本兜底，核对无误后连同两个临时目录一并删除。
- 库里另有一台**不是我这次建的**残留：M1 探针角色 `24b545c8`「门禁真机探针（临时）」
  （identifier `zz-m1-gate-probe`）——上一轮遗留，未动，等你点头再删。

### 探针残留的最终清理（2026-12-03 16:1x，用户点头后）
- `24b545c8` 已删（走 `agent_ui_delete`）。删前核查：六张绑定表全 0、版本记录 0、
  **未被任何小分队引用**（`agent_squad` 与 `agent_squad_member` 均无命中）⇒ 删除无连带风险。
- 它名下的 9 条 run（+ 9 条资产钉 + 9 条轨迹归档）与会话「MCP契约对账·临时会话」（0 轮次）一并事务删除。
  前后全库计数核对：run 34→25、资产钉 198→189、轨迹 40→31、会话 346→345，**差值与删除条数逐表相等**；
  孤儿自查：无角色的 run 0 条、无会话的 run 0 条。删前库副本核对后删除。
- **M1 那条超时判据的 run 没被删**：`run-1796223882273-0` 角色是「技术架构师」而非探针，
  仍在库（`partial / completed_with_skips`），上文第 3 步的真机判据仍可回查。
  本轮撤除的只有我这次建的 M2 点验两条（`run-1796283496084-4` / `…-5`）——
  它们对应的四条判据结论已逐条写进上面的实测表，不依赖这两行还活着。
- 角色数：删完这台之后库里实测 **12** 个（原 13 减去这台探针；我这次为验收建的 2 台临时角色
  各自建删相抵，不计入），`zz-` 前缀探针清零；他自己的 4 个工程与其余台账未动。

---

## 附录 B：T2「活体回路」施工图（设计已定，供冷接手；行号基准 = 提交 `d832eb5`）

> 目标（用户 2026-12-03 指令的具体化）：**让它改完 20 个文件后能自己报"哪几个测试挂在第几行"**，
> 而不是把"跑完了"当"干成了"。审计 §2.2 的原话是"缺项目级怎么算活着的声明"。
> 动手前照例回读函数体——本附录只回答"要动哪几处、按什么口径"。

### B.0 三条前置事实（已回源码核实，别按老直觉设计）

1. **没有可复用的宿主命令执行器**。spawn 内联在 `ExecuteCommandTool::execute`
   （`engine/native/exec.rs:537-631`）：边界靠字符串黑名单 `ensure_command_in_boundary`
   （`:658-698`，拦 `..` / 盘符 / UNC / 13 个嵌套 shell），超时 `COMMAND_TIMEOUT_SECS=60`（`:46`），
   `kill_on_drop(true)`，**无取消通道**。`run_python_in_sandbox` / `run_node_in_sandbox` 也只在工具里被调。
   ⇒ 必须先**抽出共用 runner**，否则健康检查会变成第二条命令执行路径——两条路径的边界规则一漂移，
   就会出现"工具拦得住、引擎自己放行"这种洞（本项目为此写过 `mcp-contract-check` 就是同一族病）。
2. **run 收尾有现成插入点**：`engine/runtime.rs::run_task` 里 `forced_memory_settle`（`:618`）之后、
   `stream_final_text`（`:623`）之前。那里是 async、拿得到 `app` / `cfg`（含 `workspace`、`project_id`）/
   `graph`，池子走 `round_compactor::get_pool(app)`（范式见 `run.rs:291`），
   且 `mark_run_degraded` 可用（run_id 的 task_local 作用域在 `commands.rs:259-266` 内）。
3. **`changed_files` 到不了 run 级**：`SubTaskOutput.changed_files`（`types.rs:473`）只在步内消费
   （写图 `pipeline.rs:461`、`.wd_mem` 采集 `:487`、恢复卡 `:661`），`PipelineResult`（`:166-187`）里没有它。
   ⇒ 所以 **v1 只做 run 收尾跑**，不做"本步改过文件就跑"。真要做步级，得先把改动集上收到 `PipelineResult`——
   那是另一个改动面，**不要顺手加一个没人读的 `when` 列**（死配置是本项目明令清过的东西）。

### B.1 已拍板的设计决定（含可逆性）

| # | 决定 | 是什么 | 为什么 | 可逆性 |
|---|---|---|---|---|
| 1 | 声明位放 `agent_project.health_checks` | 新增 TEXT 列存 JSON 数组 `[{kind,name,command,timeout_sec?}]`，`kind ∈ build\|test\|lint\|custom` | 工程已有表且已有 `root_path` 边界语义；命令的 cwd 就是工程根，不需要新实体 | 高（新列，删列可逆） |
| 2 | **不加 `when` / `parser` 字段** | 时机固定"run 收尾"，解析固定"内置几套正则 + 兜底退出码" | 加了没人读就是死配置；等真需要步级/自定义解析时再加列不迟 | 高 |
| 3 | 结果落新表 `agent_run_health` | `(run_id, seq, kind, name, command, exit_code, duration_ms, passed, failures_json)` | 一次 run 会跑多条检查，`agent_run` 一行装不下；且失败明细要能按 run 回读 | 高 |
| 4 | 检查失败 ⇒ **`status=failed` / `ended_reason=health_failed`** | 插在 `decide_terminal` 的 `llm_error` 之后、`degraded` 之前；`error` 里带上失败明细与（如有）降级清单 | "跑完 ≠ 干成"是 M1-3 立下的判据；把坏构建记成 `partial`（打折成功）仍然会被读成"这次交付能用" | 中（改档位判定，回退就是把这条从优先级链里摘掉） |
| 5 | 健康检查**不走审批** | 引擎直接执行用户声明过的命令 | 命令是用户在工程设置里**显式写下的**，等价于预授权白名单；若每次弹卡，无人值守就永远拿不到"项目活着"的信号 | 高 |
| 6 | 复用同一条边界规则 | 抽出的 runner 内部仍调 `ensure_command_in_boundary`，cwd 锁工程根 | 不能让引擎路径比工具路径更宽 | 高 |
| 7 | 超时独立于 `COMMAND_TIMEOUT_SECS=60` | 默认 600s、上限 1800s，可逐条覆盖（`timeout_sec`） | 真实构建/测试普遍超 60s，沿用会让所有检查"必然超时失败" | 高 |

### B.2 施工面（按提交切，每步都要能独立编译过门禁）

1. **抽 runner**（纯重构，行为零变化）：`exec.rs` 里把 spawn+capture+timeout 段抽成
   `pub(crate) async fn run_host_command(command:&str, cwd:&Path, timeout:Duration) -> CmdOutcome{exit_code,stdout,stderr,elapsed_ms}`；
   `native__execute_command` 改成调用它。锚：现有 `exec.rs` 的单测（`:710` 一带的边界用例）必须一条不改地全绿。
2. **schema v47**：`init.sql` + `updater.sql` 追加（`agent_project.health_checks TEXT`、`agent_run_health` 建表）；
   `database.d.ts` 补行实体；`ddl-contract.test.ts` 补两例（同形比对 + 写读闭环）。
3. **mapper**：`agent-project-mapper.ts` 读写 `health_checks`（沿用 sibling 的 `safeParse`/`JSON.stringify` 范式，
   注意 `updateProject` 是 `COALESCE` 语义 ⇒ **清空要写 `"[]"` 而不是 `null`**，写清注释）；
   新增 `agent-health-mapper.ts` 读侧（`listRunHealth(runId)`）。
4. **引擎健康模块** `src-tauri/src/agent/health.rs`：
   - `load_checks(pool, project_id|workspace) -> Vec<Check>`（未配工程则跳过，**不报错**）；
   - `run_checks(...) -> Vec<CheckResult>`：串行跑（并行会让 CPU 抢占把超时判成失败），逐条落 `agent_run_health`；
   - `parse_failures(kind, stdout, stderr) -> Vec<{file,line,message}>`：
     四组正则覆盖 `path:line:col`（cargo/tsc/vitest/eslint）、`File "x", line N`（pytest/python）、
     `--- FAIL:` + `x_test.go:N:`（go）、兜底取退出码 + 末 40 行摘要；上限 40 条，超出写"另有 N 条"。
5. **接进 run 收尾**（`runtime.rs:618` 之后）：跑检查 → 落表 → 任一失败则
   `mark_run_degraded(...)` 并把失败摘要塞进 finalize 的 error；`run.rs::reason` 加 `HEALTH_FAILED`，
   `decide_terminal` 加一档（含单测：**同一次运行，健康通过 ⇒ succeeded，健康失败 ⇒ failed/health_failed**——
   这条要给得出不同答案）。
6. **前端**：
   - `SessionSidebar.tsx` 工程分组菜单加「工程设置」（`:281-298` 那一串里）；
   - 新建 `components/ProjectHealthModal.tsx`：行式增删（抄 `SecurityPanel.tsx:229-272` 的行编辑 +
     `SkillFormModal.tsx:553-559` 的 add/remove 形态），每行 kind 选择 / 名称 / 命令 / 可选超时；
   - 运行记录抽屉加「活体检查」区：逐条命令、退出码、耗时、失败明细前 N 条；
   - `runs-meta.ts` 的 `ENDED_REASON_LABELS` 加 `health_failed`（`runs.test.ts` 的键集断言会挡漏配）。
7. **契约与文档**：SKILL.md 加一条——`agent_run.status/ended_reason` 多了一档取值
   （外部驱动按 `done|failed|...` 判终态的脚本要跟着看这条；`is_terminal_status` 已覆盖 `failed`，无需改）。

### B.3 验收判据（必须真机，不接受"单测绿了"）

靶子用 **work-duo 自己**（它天然有 cargo/vitest/tsc 三套活体信号）：

1. **能报出行**：配一条会失败的检查（例如 `npx vitest run src/pages/agent-studio`），
   台账里 `agent_run_health.failures_json` 必须有真实 `file` + `line`，且运行记录抽屉里读得出来。
2. **改坏项目必须说"没干成"**：让它改一个文件故意改坏 → 健康检查失败 →
   `agent_run` 记 `failed/health_failed`，**不是** `succeeded`（这条是 T2 的全部意义）。
3. **没配检查不改行为**：未声明 `health_checks` 的工程照旧 `succeeded/done`，零多余弹卡、零多余进程。
4. **边界不放宽**：健康检查命令里写 `..` 或指到工程外的绝对路径，必须被同一条
   `ensure_command_in_boundary` 拒掉（这条要真机打一次，因为它防的是 B.0#1 那个"第二条路径"风险）。

### B.4 明确不做（防范围膨胀）

- 不做步级触发（B.0#3：`changed_files` 到不了 run 级，先不假装有）。
- 不做"自动修到绿"的重试环（那是 T2 之后的事，且和 `MAX_TASK_RECOVERY_ATTEMPTS` 搅在一起）。
- 不做 CI 集成、不做检查结果的跨 run 趋势图。
- 不给健康检查加沙箱（命令由用户自己声明，等价白名单）。
- 不动小分队（已冻结）。

---

## T2 落地实况（2026-12-03，活体回路）

提交：`386060f`（引擎侧 health.rs + 接线）· `8cb7264`（配置面与台账展示）·
`d0443e2`（真机抓出的两处自补缺口）· `6701579`（前置：抽出唯一命令执行通道）· `52f0652`（v47 schema）。
schema 46 → **47**。

### 做了什么

| 件 | 内容 |
|---|---|
| 声明位 | `agent_project.health_checks`（JSON 数组 `{kind,name,command,timeout_sec?}`），cwd 固定工程根 |
| 台账位 | 新表 `agent_run_health`（run_id+seq 主键）；`exit_code=NULL` 专门表示"进程根本没跑成"，与非 0 是两种结论 |
| 执行 | run 收尾由引擎跑，**不过审批**（命令是用户在工程设置里显式写下的），但走与 `native__execute_command` **同一条**边界规则与同一个执行器（`run_host_command`，本轮刚从内联代码里抽出来） |
| 终态 | 任一不通过 ⇒ `agent_run.status=failed / ended_reason=health_failed`，明细进 `error`；优先级排在"有步骤被跳过"之前——项目坏了比步骤打折更不能被读成成功 |
| 配置面 | 工程菜单「活体检查（怎么算活着）」→ `ProjectHealthModal`（行式增删） |
| 展示 | 运行记录抽屉新增「活体检查」区：每条命令、状态（通过 / 退出码 / 超时 / 进程未跑成）、失败位置 `file:line` 前 8 条、被 40 条上限挤掉的报数 |

### 真机验收（dev 实例，四条全过）

| 判据 | 实测 |
|---|---|
| 改坏项目必须说"没干成" | 配 `python fail.py` 后：`succeeded` 变 **`failed / health_failed`**，error 原文带 `fail.py:4` |
| 报得出文件与行 | `failures_json` = `[{file:.../fail.py,line:4,message:"main()"},{line:2,message:"raise ValueError(...)"}]` |
| 未声明的工程零行为变化 | 对照组（同角色、未配检查）→ `succeeded / done`，`agent_run_health` 0 行 |
| 边界不放宽 | 命令写 `python ..\t2-2\x.py` → `exit_code=NULL`、`passed=0`、summary=「命令越出工程边界，引擎拒跑（与 native__execute_command 同一条规则）」 |

### 真机抓出的两处我自己的洞（已修，见 `d0443e2`）

1. **钩子只挂在复合分支**：`SIMPLE_CHAT` 在 `runtime.rs:377` 就 return，那类运行完全跳过检查——
   而配置面写的是"每次运行收尾都会执行"。复验日志已证明两条分支都跑。
   回归锚：`health_gate_runs_on_both_exit_branches`（源码级，数两条分支的调用次数）。
2. **`message` 字段填的是文件路径本身**（"fail.py:4 ｜ fail.py"），位置报两遍、原因零信息。
   改成"同行余文 → 上一行错误标题 → 下一行出错语句"三级取法。

### 已知残留（不当作已解决）

- 中文 Windows 下 python 输出是 GBK，`from_utf8_lossy` 把报错中文变成替换字符
  （复验里就看到了）。这是 `exec.rs` 既有解码问题、非 T2 引入；治法是在 `run_host_command`
  里"UTF-8 失败再按 GBK 试一次"。
- 步级触发未做（审计原话是"每步收口时跑"）：`changed_files` 到不了 run 级（`PipelineResult` 不带它），
  做步级要先上收改动集。**v1 只做 run 收尾**，没有留一个没人读的 `when` 字段。
- 不做"自动修到绿"的重试环（会与 `MAX_TASK_RECOVERY_ATTEMPTS` 纠缠）。

### 下一步

T3 逐块 diff 接受/拒绝 + 运行前快照 + 一键回退（6 人日）。T2 之后才做 T3 是有道理的：
回退的目标状态得先能判定"回到之前是不是更好"，那正是活体检查给的。

---

## 附录 C：T3「可交付与可回退」施工图（已按实况重估，供冷接手；行号基准 = 提交 `c6bafb4`）

> **先读这一句**：T3 原估 6 人日的前提是"从零建快照与 diff"。回源码核实后，
> **快照与回退的 Rust 已经写完并每次运行都在跑，改动前后的文件内容也已经在执行器里抓到了
> 只是算完行数就丢掉**。所以 T3 的真实工作是**绑定 + 入口 + 保留证据**，不是新机制。

### C.0 已存在的东西（别重造，也别说"没做"）

| 已有 | 位置 | 现状 |
|---|---|---|
| 整工作区递归快照 | `src-tauri/src/ws_snapshot.rs:36-62`，`pipeline.rs:289` 每次带 workspace 的运行开头调一次 | **在用**。排除 `.wd_mem`/`node_modules`/`__pycache__` 等，上限 5 份/角色、2000 文件；落 `app_data_dir/ws-snapshots/<agentId>/<stamp>/` |
| 回退 + 列快照 | `ws_snapshot.rs:131-163` / `:95` | 只有 MCP 能用（`mcp_server.rs:882/894`）。**`lib.rs` 的 `generate_handler!` 里一个命令都没注册，前端零调用** ⇒ "一键回退"是 UI/IPC 缺口，不是机制缺口 |
| 每次工具调用前后的文件内容 | `tool_round.rs:793-800`（before）/ `:834-837`（after） | **抓了，算完行数就扔**（`diff_line_counts` `tool_round.rs:103-130` 做完整 LCS 却只返回 `(added, removed)`）。逐块 diff 的数据源已经在这个点上了 |
| 每步耗时 | `ToolStep.duration_ms` 随事件流进 `agent_run_trace.events_json` | 已落库，只是没有读侧聚合 |
| 每次 LLM 调用的 token | `agent-llm-usage` 事件带 `promptTokens/completionTokens`，也在 `events_json` 里 | 有，但**不能按 SQL 查**，且没有任何按步骤/调用的聚合视图 |

### C.1 三个必须说出来的洞（不是待办，是已存在的问题）

1. **快照↔运行没有绑定**：快照目录只按 `(agent_id, 时间戳)` 命名，`agent_run` 里没有 stamp，
   所以"回退到那次运行之前"目前只能靠人猜时间戳。MCP 的 `agent_snapshot_rollback` 还要调用方
   自己传 workspace 路径。**T3-a 的第一件事就是把这个绑定补上。**
2. **改动覆盖面不全**：执行器只对 `beh.file_mutating` 的工具抓 before/after，而
   `zip_extract`(`fs.rs:219`)、`zip_create`(`:414`)、`http_request` 的 save_path(`net.rs:305`)、
   `native__archive_artifact`(`memory.rs:454`)、沙箱脚本注入(`exec.rs:63/279/511`)、插件写文件
   （`plugin_runner.rs:734/756/762`）**都没标 `file_mutating`**；且 `tool_path`(`tool_round.rs:88-90`)
   一次只解析一个路径参数（`move_path` 的目标端等被漏）。
   ⇒ 整盘快照能兜住这些（它在 run 开头抄全树），但**逐块 diff 兜不住**。这条要如实写进 UI 文案，
   不能让用户以为"改动清单是全的"。
3. **`ArtifactCanvas.tsx` 是死代码**：0 个引用方（只有 `chat.scss:3841` 一句注释提到）。
   方案 §2 决定性证据第 1 条把它算进"前端已有产物面板 526 行"——**那 526 行没挂在任何路由上**。
   活着的画布是 `session/RunDagCanvas.tsx`。这条要回改 §2，别再用它论证"UI 已经在演一个后端不存在的对象"
   里那个"产物面板"（其余三个面板的论据不受影响）。

### C.2 施工面（按提交切，每步独立过门禁）

**T3-a 快照绑定 + 一键回退（≈1.5 人日，先做，收益最直接）**
1. schema v48：`agent_run` 加 `snapshot_stamp TEXT`、`snapshot_files INTEGER`、`snapshot_bytes INTEGER`
   （只加列，不动既有语义）。存量行留 NULL = "那次运行没有可回退快照"，不回填（猜不出来就别装）。
2. `ws_snapshot::snapshot_workspace` 返回 stamp 后，经 `run.rs` 写回该 run 行。
   注意 `pipeline.rs:289` 拿得到 run_id（`events::current_run_id()`），别把参数一路往下传。
3. `lib.rs` 注册两个命令：`ws_snapshot_list(agent_id)`、`ws_snapshot_restore(agent_id, stamp, workspace)`；
   回退前它自己会再抄一份当前状态（`ws_snapshot.rs:142` 已有这个行为，别重复实现）。
4. 前端：运行记录抽屉加「回退到这次运行之前」——**危险动作必须二次确认**，
   确认框里要写清"会覆盖整个工作区当前内容（不含 `.wd_mem`）"，并显示这份快照有多少文件/字节。
   回退后把结果（成功/失败/恢复文件数）写进日志与提示，**不留"点了没反应"**。
5. 判据（真机）：改一个文件 → 回退 → 文件内容逐字回到运行前；快照不存在的运行显示"无快照"而不是灰按钮。

**T3-b 逐块 diff 与撤销（≈3 人日）**
1. `diff_line_counts` 扩成 `diff_hunks(before, after) -> Vec<Hunk>`（同一段 LCS DP，别写第二份算法），
   `Hunk { file, old_start, old_lines, new_start, new_lines, body }`。
2. 新表 `agent_run_change(run_id, seq, tool, path, op, added, removed, hunks_json, reverted INTEGER, created_at)`；
   在 `tool_round.rs` 现有 before/after 那个点上落一行（**已经在那儿读文件了，不再新增一次 IO**）。
3. 撤销的语义要说清楚（这是最容易把用户文件弄坏的地方）：
   - 粒度是"某次工具调用产生的块"，不是 git 那种任意 hunk 挑选；
   - **同一文件后续又被改过时，撤销前面的块必须拒绝并说明原因**（行号已经漂移，硬套会写坏文件），
     提供"整文件恢复到第一次改动前"作为退路（数据来自 T3-a 的整盘快照）；
   - 撤销动作本身也要记账（`reverted=1` + 日志），不然第二次点会重复写。
4. UI：抽屉里「文件改动」区，按文件分组 → 每块折叠显示 ± 行 → 「撤销这一块」/「恢复整个文件」。
   文案要如实标注覆盖面（C.1#2：zip/插件/沙箱写入不在逐块清单里，但整盘快照兜得住）。
5. 判据（真机）：让它改 3 个文件共 4 块 → 撤销其中 1 块 → 该文件回到改动前而其它两块不动；
   再撤销一块**已被后续改动覆盖的** → 必须被拒并给出原因。

**T3-c 成本与耗时归因（≈1 人日，纯读侧）**
1. 从 `agent_run_trace.events_json` 聚合：按步骤汇总 `duration_ms` 与 `agent-llm-usage` 的 token，
   抽屉里显示"哪一步烧了多少"。数据已在，只是没人算——**不要为此新增写路径**。
2. 判据：一条 3 步运行的各步 token 之和 ≈ `agent_run.prompt_tokens`（对不上就是聚合口径错了）。

### C.3 明确不做

不做 git 集成（全仓 `Command::new("git")` 为 0，接入 git 是另一个工程，且会把回退语义变成"提交历史"）；
不做跨运行的增量快照链（5 份/角色的全量副本已经够用，做去重链要引内容寻址）；
不做"撤销栈"式多次回退（一次运行一个还原点）；不给未标 `file_mutating` 的写入补 diff（先改标注，那是 B.1 的活）。

### T3-a 落地实况与真机复验（2026-12-03，提交 `a80cc5f` + 复验）

**做完的**：v48 三列绑定 + `ws_snapshot_list` / `ws_snapshot_restore` 两个命令注册 + 运行记录抽屉的
「运行前快照」行与 danger 二次确认的回退按钮。**没有新造快照机制**——机制早就在跑。

**真机复验（dev 实例，工作区 `t3-1`）**：

| 项 | 结果 |
|---|---|
| v48 迁移 | `user_version=48`，`agent_run` 三列存在（封版即零语句报错） |
| 命令编译进产物 | `grep -c ws_snapshot_restore target/debug/work-duo.exe` = 1 |
| 快照绑到运行 | 运行 `run-1796294720893-0` → `snapshot_stamp=20261203-184528185`、`files=1`、`bytes=20`（**1 个文件正是运行前 `a.txt` 的数量，运行中新写的 `note.txt` 不在里面 ⇒ 证明确实是 run 前抄的**） |
| 字节级还原 | 运行后手工把 `a.txt` 改成 `MODIFIED-AFTER-RUN`（md5 `1ac6c3e9…`）→ 回退 → `md5 = aa4b861e527a1bcefdbd2c334d806475` 与运行前逐字相同，且 `note.txt` 被清掉；回滚前引擎自动另存了安全快照 `20261203-184554537` |
| 未验项 | **按钮在 webview 里的点击路径我没点过**（无可驱动浏览器）。真机走的是 MCP `agent_snapshot_rollback`，它与新命令调用的是同一个 `rollback_workspace`——命令注册与参数形状已核实，交互与确认框文案待他点。 |
  > **12-03 晚间补记**：这一条已经补上了。见本文「WebView2 CDP 能驱动桌面窗」一节——
  > T3-a 的回退按钮与 T3-b 的撤销按钮都真点过了。

**顺带查出的一个泄露（未修，记在这里）**：`ws_snapshot` 只按"每个 agent 保留 5 份"裁剪，
`deleteAgent` 不删 `app_data_dir/ws-snapshots/<agentId>/` 整个目录。
实测 dev 库里 17 个 agent 目录中有 4 个属于已删除的角色（含上一轮 M1 探针 `24b545c8`）。
本次实验自己的 3 个目录已删（共 11KB），**别人/别的会话建的没动**——要清需要他点头，
因为快照目录里的东西理论上还能用来救一个已删角色的工作现场。修法：`deleteAgent` 连带清理，
或给一个"孤儿快照"清理入口（后者更稳，因为删角色和删现场未必是同一个意图）。

## T3-b 落地实况与真机复验（2026-12-03，提交 `a07526c` + 现场复验）

**做完的**：`agent/change.rs`（新，diff + 台账 + 两条撤销命令）· v49 `agent_run_change` 四处同改 ·
执行器那个 before/after 点上落一行（并把原来两次 `PathGuard::check` 收成一次）·
`agent_change_revert` / `agent_change_restore_file` 注册 · 运行记录抽屉「文件改动」区。
**没有新造 diff 引擎**——沿用原 `diff_line_counts` 那张 LCS DP，只把它的副产品收出来。

### 与施工图的两处口径修正（都往更严格的方向）

1. **行切分从 `lines()` 换成 `split_inclusive('\n')`**。`lines()` 会吞掉 `\r`，
   按它重拼等于把整个文件的换行符从 CRLF 刷成 LF——用户看着一行没改，git 看着全篇重写。
   带结束符切分满足 `s.split_inclusive('\n').concat() == s`，逐字节可还原（有单测 + 真机双证）。
   副作用：行数结果与旧实现在所有测试样例上恒等（专门写了对照单测钉住），但**换行符本身被算进比较**，
   所以"只改了 EOL"的改动以后会被记成一次真实改动——这是对的，撤销要的就是字节级。
2. **「没有这个文件」与「有文件但读不出文本」分成三态（`Snapshot`）**。施工图里两者都落进
   `Option<String>` 的 `None`，混起来的后果不是少显示一行，是**把用户原本存在的二进制文件
   当成本轮新建删掉**（撤销"新建"= 删文件）。现在只有确证"改前不存在"才允许删。

### 撤销的两道守卫（这是最容易把用户文件弄坏的地方）

- **台账守卫**：同一 `path` 还有更晚的 `reverted=0` 记录 ⇒ 拒绝，并点名是哪几处压着
  （"第 3 处 native__edit_file"）。判据是库里的事实，不靠猜行号差多少。
  推论：**从最后一次改动往前逐个撤天然可用**，反过来必须先撤后面的。
- **内容守卫**：当前文件的对应区段必须与记录的"改后内容"逐行相等 ⇒ 否则拒绝，
  挡的是清单之外有人动过（用户手改、zip/插件写入）。
- 撤销本身写 `reverted=1`；`move` 与"读不出文本/超 4000 行"的行 `hunks_json` 留 NULL ⇒ 不给撤销按钮，
  理由分三种文案说清（移动不记目标端 / 非文本 / 超限），**统一指向「恢复该文件到运行前」**。

### 真机复验（dev 实例 `com.workduo.dev`，经内建 MCP 驱动真实运行，非模拟）

| 项 | 结果 |
|---|---|
| v49 迁移 | 启动前 `user_version=48` 且无表 → 启动后 **49**、`agent_run_change` 已建出（封版即零语句报错） |
| 产物含新命令 | `grep -ac agent_change_revert target/debug/work-duo.exe = 1`；exe mtime 19:29:31 晚于所有 `.rs`，进程 StartTime 19:29:35 晚于 exe |
| 真实运行落账 | 临时角色 `zz-t3b-probe2`（`workspace_auto` + 计划自动放行）跑 `run-1796297516205-1`，`succeeded`，**5 行台账**：`native__edit_file`×3 / `native__regex_replace` / `native__write_file`，seq 1..5，op 与行数与实际改动一致 |
| 分组 key 稳定 | 同一个 `b.txt` 被两次独立编辑 ⇒ **归到同一个 path key（b.txt×2）**，且台账里是反斜杠绝对路径、没有 `\\?\` 前缀。这正是把 `PathGuard::check` 从"前后各一次"收成"执行前一次"要买的东西 |
| 行漂移守卫（真数据） | 先撤 seq=2（seq=3 还压着同一文件）→ 被拒，文案点名"第 3 处 native__edit_file"；被拒后文件一个字节没动、`reverted` 仍为 0 |
| **块级只退一块** | 撤 seq=3 后 `b.txt = one\r\n two\n one-and-a-half\r\n three\r\n four\r\n five\r\n`——"FOUR"退回"four"，而 seq=2 插入的那一行**留着**（整盘快照做不到这件事，这就是这轮的增量） |
| 逐字节还原 | 再撤 seq=2 → `b.txt` 与最初输入**逐字节相同**，连引擎那次编辑顺手丢掉的 `two\r\n` 的 `\r` 都补回来了 |
| 新建文件撤销 | 撤 seq=5（本轮建的 `d.txt`）→ 文件被删掉，不是留空壳 |
| 整文件恢复 | 把 `b.txt` 改成"台账里没有任何块"的样子（只留一行 `hunks_json=NULL`）→ 按块撤销正确拒绝 → `restore_file` 从真实快照 `20261203-193217793` 取回，**29 字节逐字节相等**；`d.txt` 快照里没有 ⇒ 判为本轮新建并删除 |
| 越界防护 | 不在本次台账里的路径调 `restore_file` ⇒ 拒绝（"改动清单里没有…"），文件未被改动 |
| 现场清理 | 2 角色 / 2 run / 5 条改动 / 4 条钉 / 2 条轨迹 / 2 个快照目录 全清，前后差值与预期逐条相等；全库基线回到 **12 角色 / 345 会话 / 25 run / 4 工程**（与交接件记录一致，说明没多删）；`%TEMP%` 下三个实验目录已删 |

### 门禁（本轮实测）

`cargo test --lib` **336 全绿零告警**（316+20）｜`vitest run` **258 / 30 文件**（+5）｜
`tsc --noEmit` **0 error**｜改动文件 `eslint` **0 error**｜`SCHEMA_VERSION` **48→49**。

新增测试里两条是机检、不是演示：`hunk_sums_match_the_legacy_line_counts` 拿旧的
`diff_line_counts` 复刻件逐例对数（防"逐块化顺手改坏了 +N/-M"）；
`每个文件变更类工具的 op 都有中文标签` 从 Rust 源里扫所有 `file_mutating: true` 的
`ToolBehavior` 抠 op，而不是手抄五个名字——新工具带着新 op 上来时这条会自己变红。

### 我多做的 / 没做的（诚实计数）

- **多做的**：把 `agent_change_revert` / `agent_change_restore_file` 拆成"命令壳 + 吃 pool 的内核"。
  理由：桌面窗口的按钮我点不到，如果不拆，整条守卫链在真机上就没人验过。拆完单测能拿
  真 init.sql 建出的库 + 真临时目录跑通全链（含 `reverted` 回写与真写文件），
  上面的真机行也是这么打出来的——**脚手架是一次性脚本，跑完已从源码里删干净**（`git diff` 核实为空）。
- **没做的**：① **撤销按钮在 webview 里的点击路径仍未验**（与 T3-a 同一欠项，无可驱动浏览器）；
  ② 撤销/恢复**没有 MCP 工具入口**，只有 Tauri 命令——外部编程工具能回退整盘（`agent_snapshot_rollback`），
  还不能按块撤销。这条不在施工图里，要不要补需要他点头（会动 98 工具的 MCP 契约面）；
  ③ 覆盖面不全只写在文案里，没去给 zip/http/沙箱/插件补 `file_mutating` 标注（那是 B.1 的活，
  方案 C.3 明确排除了）；④ 交接件里那 4 个待点头的开放项一个没动。

## WebView2 CDP 能驱动桌面窗（2026-12-03 晚，纠正 M0 起就记着的"没法验 UI"）

**结论**：能驱动。做法零新增依赖——

1. 起应用时带环境变量 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=9223"`；
2. `playwright` 用全局 `@playwright/cli` 自带的那份（`D:/Node/node_global/node_modules/@playwright/cli/node_modules/playwright`），
   **不装进仓库**，`package.json` 一个字没动；
3. `chromium.connectOverCDP('http://127.0.0.1:9223')` → 页面 URL 是 `http://localhost:1420/`，
   且 `window.__TAURI_INTERNALS__` 存在 ⇒ 点按钮会真的打到 Rust 命令，不是空壳页面。

之前判"驱动不了"有两个来源，都不是技术判据：一是 2026-10-08 我自己下的"别为验证起浏览器"的口径
（用户原话是"我不用你测，你只要负责修改"），二是 MCP 浏览器通道截图/点击确实失效。
**WebView2 是 Chromium，这条路一直是通的，只是没人试过。**

### 点验抓出的三个缺陷（全部已修，各有机检）

| 症状（真机看到的） | 根因 | 修法与机检 |
|---|---|---|
| 文件改动区展开一块显示「改前第 **NaN** 行起」 | Rust 的 `Hunk` 按 serde 默认输出蛇形键 `old_start`，TS 接口声明的是 `oldStart`，`undefined + 1` = NaN。**tsc 查不出来**：`safeParse` 的返回值是断言成某个形状的，不是校验出来的 | Rust 侧补 `#[serde(rename_all = "camelCase")]`（仓库里凡是过给 TS 的结构都带，见 `types.rs::ToolStep`）；机检 `runs.test.ts` 从两边源码各抠字段名互相对账，摘掉属性即变红 |
| 运行前快照显示「3 个文件 / **0 KB**」 | `(83 / 1024).toFixed(0)` 把 83 字节显示成 0 KB，读起来像快照是空的、回退不管用 | 新增 `snapshotBytes()`（<1 KB 照实报字节）+ 6 例单测 |
| 首页永久挂「部分数据加载失败」，今日轮次/Token 恒显示 `–` | `getTodayStats` 拿 `agent_squad_round.end_time` 数轮次，而**那张表根本没有 end_time 列** ⇒ 整条查询 reject，又被 `Promise.allSettled` 吞掉、控制台一条都不打。出处 `558060b`（12-02 控制塔首页），与 T3-b 无关 | 改用 `created_at`（小分队轮次没有"结束"标记，口径与会话轮次不同，已写在注释里）；机检进 `ddl-contract.test.ts`：扫全部 mapper 的**静态** SQL 拿去真 init.sql 建的库 `prepare`，另把 `getTodayStats` 四条按已知替换表还原后定点钉住 |

### 四条判据在真 webview 上点通（1280×800）

| 判据 | 真机结果 |
|---|---|
| 该拒的必须拒，原因留在框里 | 点「撤销这一处」（第 2 处，后面第 3 处还压着同一文件）⇒ 框不关，红框显示"这个文件在这次改动之后还有 1 处未撤销的改动（第 3 处 native__edit_file）…"；**文件一个字节没动** |
| 块级只退一块 | 撤第 3 处后 `b.txt` = `one/two/one-and-a-half/three/four/five`——`FOUR` 退回 `four`，而第 2 处插入的那行**留着**；台账行同步显示"这一处已经撤销过了" |
| 整文件恢复走快照 | 「恢复该文件到运行前」⇒ `a.txt` 回到 `alpha = 1
…`，框自动关闭无报错 |
| 本轮新建的文件 | 确认框额外写明"撤销后文件会被删掉而不是留成空文件"；点完 `d.txt` **真的不存在了** |

覆盖面文案、按文件分组、± 行着色、危险按钮配色在 1280 宽下都正常；截图留在临时目录（已随现场清理删除）。

### 这件事改变了排期口径

M0 起每一批都把「webview 排版与点击」记成"待他点"的欠项，累计五批。现在这条路通了，
**后续批次的 UI 判据我自己就能验**，不用再挂欠项；他那边保留的是"要不要这么做"的判断，不是"帮我看看歪不歪"。

## T3-c 落地实况（2026-12-03，成本与耗时归因，纯读侧）

**做完的**：`src/core/mapper/run-cost.ts`（新）把 `agent_run_trace.events_json` 聚合成按步骤的
token 与耗时；运行记录抽屉加「成本与耗时归因」区。**没有新增任何写路径、没有动 schema**——
方案 C.2 对这一条的要求就是"数据已在，只是没人算"。

### 方案给的那条判据是错的，而且是系统性错

C.2 原文：「一条 3 步运行的各步 token 之和 **≈** `agent_run.prompt_tokens`（对不上就是聚合口径错了）」。
真机核 21 条轨迹的结果：

| 事实 | 实测 |
|---|---|
| `agent_run.prompt_tokens` 与终态事件 `agent-task-done` 报的总数 | **21/21 完全一致**（两个独立写入点） |
| `sum(agent-llm-usage)` 与记账的关系 | 相等 7 条 / **小于 14 条** / 大于 0 条 |
| 小于时差额 | 稳定在 **~2900 token** |
| 差额来源 | **规划与意图分类那两次调用不发 `agent-llm-usage`**，只发 `agent-token-update` |
| 这笔占整轮的比例 | 一笔 1 步任务 2906/12656 ≈ **23%** |

所以"≈"不是精度问题，是**漏了一整个阶段**。把它藏进步骤里，"哪一步最贵"这个答案会整体跑偏——
而这一区的存在意义就是回答这句话。

### 落地的口径：三桶 + 三条互相独立的判据

```
Σ(各步 prompt) + Σ(步骤窗口外 prompt) = Σ(agent-llm-usage)      ← 归属是划分，不重不漏
第三桶 = agent_run.prompt_tokens − Σ(agent-llm-usage)           ← 规划与意图，由减法得出
```

判据**刻意没有**写成"三桶相加 = 记账"：第三桶本来就是减法来的，那个等式恒真。
第一版我就写了这么一条恒真式，被自己发现后删掉了——恒真的检查比没有检查更坏，
它会给下一一个人发一张假通行证。现在三条都是两个不同来源比对：

| 判据 | 比的是哪两边 | 真机结果 |
|---|---|---|
| `usageWithinLedger` | Σ逐次用量事件 vs 台账记账（超了=数两遍或台账没更新） | 21/21 过 |
| `ledgerMatchesTaskDone` | 台账记账 vs 终态事件带的总数（两个独立写入点） | 21/21 过（没走到终态的运行不判失败） |
| `wallWithinRun` | Σ各步墙钟 vs run 自己的墙钟（超了=步骤区间被算重） | 21/21 过 |

### 被删掉的第四条判据，以及为什么留这段

试过用 `agent-token-update` 的累计值与 Σ usage 事件比对，前 20 条都对，第 21 条
`run-1796204407631-2`（用户取消）不过。查完发现：**这个事件是分段累计值，
取消路径上还会再发一条 `p=0 c=0`**——那条运行规划发 2900、取消时发 0，而 usage 事件一条都没有。
拿它当校验源，就会在一条**正常被取消**的运行上报假红。已删。
记在这里是因为 `agent-token-update` 看起来很像总数，下一个人很可能再拿它当账用。

### 机检自己造的假红（也修了）

给 mapper 加的"静态 SQL 必须能在真 init.sql 建的库上编译"那道机检，第一版用
「反引号串里**包含** SELECT/INSERT/UPDATE/DELETE」来识别 SQL，结果把另一个文件里的
事件名字符串 `'agent-token-update'`（含 UPDATE）当成 SQL 拿去编译，自己报了两条假违例。
改成必须**以**语句动词开头。⇒ 凡是"扫源码做对账"的检查，先证明它不误伤，再谈它抓得住漂移。

### 真机点验（WebView2 CDP，只读，没碰任何撤销按钮）

| 项 | 结果 |
|---|---|
| 单步运行 `run-1796265932769-0` | `步骤 1/1 创建 .env 输入 9,750 / 输出 155 · 墙钟 13s · 1 次未执行`；`— 规划与意图 输入 2,906 / 输出 169`；对账行三条全过 |
| **两步运行** `run-1796261023836-0` | 步骤 1/2「写入 .env」输入 **9,754**、墙钟 20s、工具 4ms；步骤 2/2「写入 package-lock.json」输入 **4,886**、墙钟 17s、1 次未执行；规划与意图 2,919。**9,754 + 4,886 + 2,919 = 17,559 = 记账** ✓ |
| 判据能否给出不同答案 | 能：两步的 token 与墙钟各不相同，最贵的一步是第 1 步（占逐次用量的 2/3） |
| 无轨迹的运行 | 显示"这次运行没有归档轨迹……无法逐步归因；整轮总数仍见上面的 token 行"，不摆全 0 表 |
| 排版（1280×900） | 步骤行三列网格对齐；两个非步骤桶用虚线框退一档，避免被误读成"最后一步很便宜"；对账不过时整行转成 danger 底色 |
| 差额说明 | 「记账比逐次用量事件多 2,919 token：那是规划与意图分类阶段的调用……」直接写在区末 |

### 门禁

`cargo test --lib` **337 零告警**（本批未动 Rust）｜`vitest run` **274 / 31 文件**（+12：
归因 11 条 + 判据标签双向对账 1 条）｜`tsc --noEmit` 0 error｜`eslint src` 0 error / 59 warning（与基线同）。

### 没做的

- 没给 `agent-llm-usage` 补步骤字段（那要改引擎写路径，方案明确"不要为此新增写路径"）。
  ⇒ 步骤归属靠 `step_started`/`step_finished` 的时间窗推断，重试与阻断已按段累加处理；
  若将来事件流加了步骤字段，这里应该改成直取而不是推断。
- 没做"跨运行"的成本汇总（比如某角色平均一步多少钱）——那是运营视图，不在 T3-c 范围。
- `stepsWallMs` 与工具耗时没有做成图表，只是数字。要不要上条形图等他看再说。

## 附录 D：T4「长跑可行性」施工图（按实况重估，供施工与交接；行号基准 = 提交 `b1a878b`）

> **先读这一句**：T4 原估 3 人日的前提是"上下文会随步数爆涨，要做缓存 + 摘要化 + 预算化"。
> 回源码 + 核 21 条真轨迹之后，**爆涨这一条不成立**，真正的问题是
> **同一份前缀被逐次调用重复发送，且前缀本身不稳定，缓存又完全没有实现**。

### D.0 实测事实（都核过源码或真库，别按老直觉设计）

| # | 事实 | 证据 |
|---|---|---|
| 1 | 首轮 prompt 基线中位 **4,853** token；相邻两次调用平均只涨 **69** token，甚至出现负增量 | dev 库 21 条真轨迹的逐次用量事件重建 |
| 2 | 30 次调用的末次 prompt 仅约 **6.9K**，但累计约 **175,605** | 同上外推 |
| 3 | 累计 prompt 里 **99.2% 是重复发送的基线前缀** | `首轮×调用次数 ÷ 累计` 实测 |
| 4 | 角色自己的 `system_prompt` 只有 **375 字符**（≈234 token）——基线大头不是人设 | `agent_info.system_prompt` 实测 |
| 5 | **全仓零缓存实现**：`cache_control` / `prompt_cache_key` / `cached_tokens` 等一个都没有，只有三句注释表达意图（`context.rs:8`、`round_compactor.rs:138`、`simple_chat.rs:305`） | 全仓 grep |
| 6 | 所有模型都走同一个聚合网关 `https://api.apiget.store/v1/chat/completions`，`provider` 列只是网关内部路由标签 | `models.base_url` 实测 9 条全同 |
| 7 | 请求时**拿不到 provider**：`config_loader.rs:120` 的 SELECT 没有 `provider` 列，`AgentRuntimeConfig` 也没有该字段 | 已回读核实 |
| 8 | **前缀不稳定，两处**：① `get_tools_for_llm`（`tools.rs:300-305`）直接迭代 HashMap 的 `values()` **不排序**，而同文件的 `planner_digest`（`tools.rs:328`）和 `simple_chat.rs:324` 都排了序；② `graph_digest` 被拼进 system 消息（`pipeline.rs:1272-1278`），而它内含**实时**的节点数/边数/会话数与各步骤状态（`graph.rs:432-445`）⇒ 每个子任务都在变 | 已回读核实 |
| 9 | 意图分类调用的 token **被整个丢掉**：`intent.rs:136` 绑成 `Ok((resp, _usage))`。同类静默丢弃还有 `runtime.rs:744`、`round_compactor.rs:1132/1181` | 已回读核实 |
| 10 | 每次 LLM 调用**新建一个 `reqwest::Client`**（`llm.rs:189-191` 与 `llm.rs:525-527`）⇒ 30 轮就是 30 次 TCP+TLS，没有连接复用 | 已回读核实 |
| 11 | 在途压缩只有 `compress_in_flight_tool_results(keep_recent_full=2)`（`pipeline.rs:2059-2091`，**exec 路径专用**）；`history_token_budget`（80K，`protocol.rs:168-176`）**只在 simple_chat 用**；请求路径上**没有任何 pre-flight token 估算或上限护栏** | 已回读核实 |
| 12 | 流式调用已经要了 usage（`stream_options.include_usage=true`，`llm.rs:536`），但读取时是**逐 chunk 覆盖**（`llm.rs:747-754`），且要求 prompt/completion 两个字段同时存在才认 | 已回读核实 |

### D.1 由此定下的口径

- **"上下文增长预算化"降级**：实测增长极缓（69/次），先不做预算护栏，等真实规模运行的曲线出来再说。
  ⚠️ 现有样本全是探针运行（工具输出极小），**不能**据此断言"摘要化不必要"——
  一次 `read_file` 读 500 行就能加几千 token。这一档留到 T4 验收用真实仓库重测。
- **主战场是前缀**：让 `messages[0]` 与 `tools` 数组在一次运行内逐字节不变，
  这是任何形式的前缀缓存的**前置条件**，且与网关支持无关（先做了不亏）。
- **缓存收益必须先可观测再优化**：现在连网关有没有偷偷给自动前缀缓存都不知道——
  代码根本没读 `prompt_tokens_details`。先把这个数取回来显示，再决定要不要加显式缓存参数。
- **不做的事**：不为某个厂商写专用缓存协议（网关是聚合的，`provider` 连请求层都到不了）；
  不引入本地 KV 缓存层；不在本轮做 pre-flight token 上限拦截。

### D.2 施工面（按提交切，每步独立过门禁）

**T4-a 前缀稳定 + 缓存可观测 + 记账补漏（≈1.5 人日，先做）**
1. `get_tools_for_llm` 按工具名排序——与 `planner_digest`、`collect_simple_chat_tools` 对齐。
   ⚠️ 这会改变 tools 数组顺序，而顺序对模型是提示的一部分 ⇒ 属可观察行为变化，要真机对比一轮。
2. `graph_digest` 从 system 消息里挪出去，放进子任务那条 user 消息的头部；
   `messages[0]` 从此在一次运行内逐字节不变（`GLOBAL_AGENT_RULES + cfg.system_prompt`，两者都是起播时定死的）。
3. 读取并透传 `usage.prompt_tokens_details.cached_tokens`（网关不给就是 `undefined`），
   随 `agent-llm-usage` 事件落轨迹，T3-c 的归因区加一列"命中缓存"。
   ⇒ 这一条是**判定依据**：有值就说明聚合网关已经在做自动前缀缓存，稳定前缀直接变现；
     没值就说明只能靠减少重复发送量省钱，T4-b 的取舍随之改变。
4. 意图分类的 usage 不再丢弃，计入运行记账。
   ⚠️ 后果要说清：`agent_run.prompt_tokens` 会因此比现在**高一点**（多出意图那一笔），
   这是把漏记的钱补上，不是回归；T3-c 的第三桶也会跟着变小。
5. 共享 `reqwest::Client`（按 proxy 配置缓存），30 轮不再开 30 次连接。

**T4-b 依 T4-a 的实测结果再定（暂不排细节）**
候选：显式缓存参数 / 工具输出摘要化（LLM 摘要替代 200 字符前缀截断）/ pre-flight token 护栏。
判据用终局口径那一次真实运行：**挑一个真有构建和测试的仓库，一次改 8–20 个文件**，
看末次与累计 prompt、以及 `cached_tokens` 命中率，再决定投哪一项。

### D.3 验收判据

1. 同一角色同一问题连跑两轮，`messages[0]` 与 `tools` 数组**逐字节相同**（可断言，不是"差不多"）。
2. 归因区能报出"命中缓存 X token"，或者明说"网关未报"——**两者都是合格答案**，
   含糊不许算过。
3. 意图分类那笔 token 在台账里看得见（第三桶变小或记账变大，二选一必须发生）。
4. 长跑一轮的墙钟里，连接握手不再随步数线性增加。

### T4-a 落地实况与真机实测（2026-12-03）

做完 D.2 的五件：tools 排序 · graph_digest 挪出 system · 缓存命中透传并显示 · 意图调用记账 · 共享 HTTP 客户端。

**真机跑了一个 3 步任务两轮 + 一条灰色地带提示词一轮**（临时角色 `zz-t4-probe`，
`workspace_auto` + 计划自动放行，全程没点"允许"，三轮都 `succeeded`）。结果把 T4-b 的方向定了：

#### ① 网关确实透传缓存命中，命中时省 96~97%

```
run-1796307929703-0（8 次流式调用）
  prompt=5466 命中=0
  prompt=5539 命中=5376 (97%)
  prompt=5518 命中=0
  prompt=5589 命中=5376 (96%)
  prompt=5638 命中=0
  prompt=5678 命中=0
  prompt=5716 命中=5504 (96%)
  prompt=5797 命中=5504 (95%)
```

所以"稳定前缀"不是纸上收益——命中一次就把 5.5K 里的 5.4K 白拿。**但整体命中率只有 5/16 ≈ 31%。**

#### ② 命中率与调用间隔无关，与"是不是这个子任务的第一次调用"完全相关

- 相邻调用间隔全在 **1.3–6.9 秒**，命中却是 **0 或 96% 的二值分布** ⇒ 不是缓存 TTL 过期。
- **每个子任务的首次调用 6 次全部不命中**（两轮 × 3 步）；后续调用 10 次里命中 6 次。
- 非流式的规划调用反而跨轮命中了：第 1 轮 `prompt=2951 命中=网关未报`，
  第 2 轮同样的规划提示词 `prompt=2951 命中=2816 (95%)` ⇒ **提示词逐字相同时缓存确实能用**。
- 意图分类调用 `prompt=276`，太小，从未命中。

⇒ **结论**：这个聚合网关的缓存不是"按前缀命中"，更像"整段 prompt 命中"或"按上游 worker 分流"。
客户端能确定的是：**逐字相同的请求能拿到 95%+ 的命中，而我们的调用序列里逐字相同的只有规划那一类**。
T4-b 因此不该指望 ReAct 轮次自动吃到缓存，要指望的是**把重复发送的那 5K 本身变小**。

#### ③ 前缀稳定性：system 消息已经与子任务无关，但首轮 prompt 仍跨轮差 67 token

`5466` vs `5533`。查清原因不是 system 段抖动，而是 graph_digest 挪进 user 消息后，
**图本身是跨运行持久化的**：第 2 轮看到了第 1 轮写下的节点，所以 user 消息真的变长了。
这是内容变化不是不稳定 ⇒ 判据①要改成"**messages[0] 逐字节相同**"而不是"首轮 prompt 相同"，
后者在这个架构下永远做不到（每个子任务的任务文本本来就不同）。

#### ④ 意图记账被日志独立证实（不是靠推断）

新加的非流式 usage 日志把三笔分开：

```
22:28:40.514 [llm][-]              非流式 usage prompt=276  completion=118 缓存命中=网关未报   ← 意图分类
22:28:49.421 [llm][build_plan]     非流式 usage prompt=2877 completion=332 缓存命中=网关未报   ← 规划
```

`276 + 2877 = 3153` = 我从真库第三桶读到的数（`记账 217535 − Σusage 214382`）。
前两轮意图走规则短路（0 成本），第三桶恰好等于规划的 2951，也自洽。
⇒ **改动生效，且第三桶现在的含义是"规划 + 意图"两笔**。

顺带纠正一处旧注释：`llm.rs:355` 写"非流式通道 input 量小（~1.4K）"——实测意图分类只有 **276** token。

#### 门禁

`cargo test --lib` **338**（+1：tools 排序不变量）零告警｜`vitest` **275 / 31 文件**（+17：
缓存三态判定 + 前面累计）｜`tsc` 0 error｜`eslint src` 0 error / 59 warning（与基线同）。

#### 待确认（T4-b 的岔路口，需要他拍）

| 选项 | 依据 | 代价 |
|---|---|---|
| **A. 缩小重复发送的前缀本身** | 命中不可靠（31%），但基线 5.4K 是实打实每次都发的；工具 schema 与规矩层是大头 | 要量"基线里各段各占多少"，可能得砍工具描述长度或按需挂载工具 |
| **B. 让同一子任务的轮次逐字更可缓存** | 逐字相同能拿 95%（规划已证实），但 ReAct 轮次天然追加历史 | 收益不确定，且要先弄清网关的缓存键到底是什么 |
| **C. 先补真实规模的曲线再决定** | 现有全部数据都来自探针任务（工具输出极小）；一次改 8–20 个文件的真实运行，基线占比可能完全不同 | 要挑一个真仓库跑一次，花几分钟和一点 token |

**我倾向 C 先做**：A 和 B 的取舍取决于"基线 5.4K 与真实工具输出谁大"，
而现在手上全是几行小文件的探针数据，据它排期就是拿探针自己哄自己。

### T4-c 真实规模实测（2026-12-03，选 C 的结果）——T4-b 的方向被这批数据改了

靶子：**work-duo 源码的一份临时拷贝**（95 文件 / 1.3MB，最大单文件 122KB），
任务是给 `src/pages/agent-studio/session/` 下 **10 个真实文件**各插入一行注释，
要求先列目录、先 grep 查重、逐个"读全文再编辑"、改完再 grep 复核、最后写一份汇总。
仓库本体一个字节没被碰过（`git status` 与 `grep -rl 演练` 双向核对），靶子跑完即删。

| 项 | 实测 |
|---|---|
| 计划步骤 / 实际步骤 | 5 / **13**（步骤 1「确认目标文件」自动重试达上限被跳过，终态 `partial / completed_with_skips`） |
| LLM 调用 / 工具调用 | **44 / 44** |
| 墙钟 | 289s（步骤合计 4m14s ≤ 整轮 4m48s，对账判据③过） |
| 累计 prompt | **371,901**（台账记账 375,088，第三桶 3,187 = 规划 + 意图） |
| 缓存命中合计 | **191,104 = 累计的 51.4%** |
| 改动落地 | 计划 10 个文件，**实际 10 个都带上了注释** |

#### 结论一：探针数据把我上一轮的倾向骗了

上一轮我从探针任务量到命中率 31%，据此写"T4-b 不该指望自动缓存，该砍基线"。
真实规模下命中率是 **51.4%**，而且**44 次调用全部透传了 `cached_tokens`**（其中 30 次真命中、14 次报 0）。
⇒ 缓存机制不但活着，还已经在替我们省一半。**上一轮那句结论作废。**

#### 结论二：A 和 B 的上限算得出来了，差 8 倍

| 选项 | 上限算法 | 能省 |
|---|---|---|
| **A. 砍基线**（工具 schema / 规矩层 / 描述长度） | 未缓存的基线最多 `5,384 × 44 − 191,104 = 45,792`；砍掉 40% | **18,317 = 累计的 4.9%** |
| **B. 提高缓存命中率**（51% → 90%） | `371,901 × 0.9 − 191,104` | **143,607 = 累计的 38.6%** |

⇒ **B 比 A 重要约 8 倍**，而且理由很朴素：基线大头已经被缓存吃掉了，砍它是在省"已经省过的部分"。
剩下 14 次真没命中的调用才是可攻的空间。

#### 结论三：命中失败的形态指向"上游 worker 分流"，不是内容问题

- 命中时通常是整段的 94~98%（`13,440/13,765`、`11,776/12,080`）——这是**前缀缓存**的正常形状。
- 不命中时是**整段 0**，不是"命中一半"。同一子任务相邻两次调用（间隔 2~6 秒）一次 97% 一次 0。
- 规划调用（非流式）跨运行逐字相同 ⇒ 第二轮命中 2816/2951 = 95%。

⇒ 内容相同就能命中，所以问题不在我们的 prompt 写法，而在**请求被分到哪个上游 worker**。
T4-b 该试的是 OpenAI 兼容的 `prompt_cache_key` 透传（网关不支持就是无害多一个字段），
而不是继续改 prompt 结构。

#### 结论四：T3-b 台账在真实负载下是对的，而且对得干净

17 次文件变更类工具调用 vs 台账 11 行——**差的 6 行全是失败的编辑**
（`old_str 未找到` 4 次、`old_str 出现 5 次歧义` 1 次、另 1 次同类）。
失败没改内容 ⇒ 不该落行 ⇒ 也不该给撤销按钮。11 行全部带可撤的块（`hunks_json` 无一为 NULL）。
⇒ 这条判据在真实规模下给出的是"不同答案"，不是"看起来合理"。

#### 顺带修掉的一处我自己写的误导文案

归因区原来写「覆盖 44/44 次逐次用量调用」——那是"44 次都**报了这个字段**"，
但会被读成"44 次都命中了"。改成「44 次调用都报了这个字段，其中 30 次真命中（14 次报了 0）」，
并给 `cachedReportedCalls` / `cachedHitCalls` 两个数各钉一条断言。

#### 另一条不属于 T4 的发现（记下来，别丢）

13 步里有 1 步「确认目标文件」自动重试达上限后被跳过，运行因此记 `partial`。
这一步本身是**纯检查类**的活儿（列目录 + grep），却占了 55,621 prompt / 1m21s。
⇒ 规划器给这类前置检查单独开一步的性价比很低，属于 T5（断点续跑 / 运行中引导）
或规划器提示词的议题，**不在 T4 里顺手改**。

#### 门禁

`vitest` **275 / 31 文件**｜`tsc` 0 error｜`eslint src` 0 error / 59 warning（与基线同）｜
Rust 侧本小步未改动（`cargo test --lib` 338 零告警）。

### T4-b 落地实况：`prompt_cache_key` 生效，但我上一轮报的涨幅是虚的

改动：`llm.rs` 的 `attach_cache_key`（两处请求组装点共用）给请求打 `prompt_cache_key = workduo:<agent_id>`，
并把 `system / 全部消息 / tools` 三段体量记进日志。冒烟先过——网关不拒这个字段（`smoke.txt` 真落盘）。

#### 同靶子、同角色、只差缓存键的两组

| 组 | 步骤 | 调用 | 累计 prompt | 命中 | 命中率 | 真命中 | 终态 | 墙钟 |
|---|---|---|---|---|---|---|---|---|
| 带缓存键 | 5 | 35 | 310,235 | 217,216 | **70.0%** | 34/35 | succeeded/done | 163s |
| 无缓存键（对照） | 5 | 36 | 327,688 | 201,984 | **61.6%** | 28/36 | succeeded/done | 180s |

判定阈值跑之前定死为 ±5 个百分点 ⇒ 实测差 **+8.4**，超出噪声，**键有效，合入**。

#### 但这一节真正要记的是我上一轮的错

上一轮我拿 T4-c 的 **51.4%** 当"无键基准"，于是报出 +18.6 个百分点。
这次真正的对照组跑出 **61.6%**——**51.4% 那一次本身就是一次异常低的运行**（它还是 `partial`、
多跑了 9 次调用、含 6 次失败的编辑）。拿它当基准，等于把一次运行的偶然性算成了缓存键的功劳。

⇒ **真实涨幅是 +8.4，不是 +18.6。** 少报的这 10 个百分点，全部来自"单次前后对比"这个错误设计。

#### 这组对照仍然没消掉的混淆项（说清，不当它不存在）

三次运行的先后是：T4-c（无键，冷）→ 带键 → 无键对照。
**对照那次跑在带键之后**，网关缓存里可能还留着前一次的条目，所以 61.6% 可能是"被上一次跑热了"的无键值。
真要把因果钉死，得**先跑无键（冷）再跑带键**，或者交替跑几轮取均值。
按现在的证据我只能说：键有正向作用（+8.4pp，超阈值），但**它的绝对效果被运行顺序污染，不能报成精确值**。

#### 基线拆解（这次顺带拿到，不依赖对照结果）

35 次调用的体量日志逐字一致：

| 段 | 字符数 | 是否每次相同 |
|---|---|---|
| `system`（GLOBAL_AGENT_RULES + 角色 system_prompt） | **2,330** | **35 次全同** |
| `tools`（19 个工具的定义） | **11,275** | 35 次全同 |
| 全部消息（任务 + 历史 + 工具结果） | 4,451 ~ 11,121 | 每次变 |

两个结论：

1. **T4-a 的前缀稳定从"代码上成立"升级为"实测成立"**——`system` 段 35 次逐字一致，
   这是之前只能论证、不能观测的那条。
2. **基线 13,605 字符里工具 schema 占 83%，人设只占 17%。**
   ⇒ 选项 A（砍基线）的真实含义是"**19 个工具的定义能不能按需挂载**"，
   跟规矩层、人设、产物契约都没关系。这个议题从此是具体的，不是含糊的"精简提示词"。

#### 顺带修掉一处仪器不诚实

体量日志原来打印的 `缓存键=workduo:<agent_id>` 是**照角色 ID 现拼的，不是从请求体读的**。
对照期间我把赋值行注释掉了，日志照样打"缓存键=…"——如果当时我信了这行日志，
就会把"没发出去"读成"发出去了"，整组对照结论作废。改成从 `body` 里读回来，读不到打 `(未设置)`。

#### 我自己这轮翻的两次车（都记下来，因为都是同一类）

1. 改对照脚本时删冒烟段，连带删掉 `let rt/runId/pr` 的声明 → `ReferenceError`。
   **而且 ESM 严格模式下 `rt = f()` 是先把右边求值完再抛错**，所以那次崩溃
   **实际已经发起了运行**，只是没人轮询它——我一开始误判成"崩在调用之前、什么都没跑"，
   直到发现库里有个 `running` 的运行才反过来。
2. 我凭心算断定那个运行"已经跑了远超对照的时间、疑似卡死"。
   实际日志最后一条 23:18:13、当时 23:18:14，节奏完全正常。**判卡死要看日志时间戳对比 now，不能心算。**

#### 门禁

`cargo test --lib` **339**（+1：缓存键必须 agent 粒度且不含 session/workspace）零告警。
本小步无前端改动。

## 附录 E：T5「运行中追加引导 + 断点续跑」施工图（按实况重估；行号基准 = 提交 `f90cb64`）

> **先读这三句**：
> ① 续跑要的材料**大部分已经存在**，但分散在三个地方（图 JSONL / 轮次表 / 事件流），
> 而且**没有任何入口把它们接起来**——所以 T5 是"接线"的活，不是"造机制"的活。
> ② 小分队侧已经有一套**完整的跨进程续跑**（`squad_orchestrator.rs:2466 resume_squad_session`），
> 单 Agent 没有对应物。**移植它，不要发明第三套方案。**
> ③ 原估 2 人日**偏乐观**：真正的开销不在续跑本身，而在三个前置缺陷
> （park 状态不可见、取消路径丢上下文、`run_id` 一名两义）。这三条不修，
> 做出来的"续跑"会**静默地从空上下文接着跑**——那是比不能续跑更坏的结果。

### E.0 已经存在、别重造的东西（逐条回源码核实过）

| 已有 | 位置 | 现状 |
|---|---|---|
| 每步状态**增量**落盘 | `graph.rs:273 set_task_status` → `graph.rs:293 persist_node`（JSONL 追加，后写覆盖先写） | **在用**。节点上带 `status/step/taskId/dependsOn/successCriteria/guidance/retryCount/summary/failureReason/tokenInput/Output/startedAt/completedAt`（`graph.rs:924-941`） |
| 单个节点 → `PlanSubTask` 的重建器 | `graph.rs:961 task_to_plan` | 存在且可用，但**没有**"把某会话的非 obsolete 节点收集成一个 PlanDAG"的函数 |
| 运行中插话的安全点钩子 | `pipeline.rs:163 InjectHook` 类型 + `pipeline.rs:1338-1346` 消费点（注释明确"绝不撕裂工具调用"） | **机制完整、已实现**，但 `runtime.rs:584-585` 单 Agent 路径**硬写 `None`**，注释原话"单 Agent 路径无小分队插话信箱" |
| 小分队插话信箱全套 | 注册 `squad_orchestrator.rs:2149`、校验限流 `:1168-1171`（≤2000 字、每目标 ≥2s）、审计落表 `:1366`→`agent_squad_inject`、渲染 `:1199`、消费即清 `:1152`、终态丢弃 `:631`/`:1246`、外部 HTTP 入口 `squad_api_server.rs:321`、MCP 工具 `squad_inject_to_task` | **完整系统，可直接照搬** |
| 小分队跨进程续跑 | `squad_orchestrator.rs:2466`：拒绝重入活协程 `:2468-2474`、从 `contract_json` 恢复 `:2502-2513`、board 里 done 节点跳过 `:2520-2534`、重挂 cancel/pause/inject/budget `:2536-2547`、**重写 owner_pid 防再被收割** `:2556-2564`；配套 `sweep_stale_squad_sessions:2615` 故意收敛到 `failed` 让续跑合法 | **完整设计，就是 T5 该参照的样子** |
| 接管时的补充指示 | `tool_round.rs:322` 声明、`:413/:547/:684` 三处捕获、`:864-869` 注入下一轮 user 消息 | 在用，但**只在有审批卡待决时**才拿得到 |
| 步骤级引导通道 | `hitl/recovery.rs:32-34` 的 `Takeover/ChangeApproach` → 图节点 `guidance`（`pipeline.rs:613/774/801`）→ `TaskContext.guidance`（`graph.rs:661-664`）→ `run_subtask` 的 `guidance` 参数（`pipeline.rs:1096`） | 完整在用 |
| 状态变化等待原语 | `commands.rs:725 wait_for_state_change`（签名比对 `:683`、终态判定 `:670`、reason 四态 `:738-770`）；MCP 侧 `agent_wait_for_state`（`mcp_server.rs:627`，注释明说故意复用同一函数避免第二套状态源） | **续跑驱动循环该用的就是它**，已存在 |
| 中断识别 | `run.rs:479 sweep_orphan_runs_in`（按 `owner_pid` 判归属）+ `agent_run.status/ended_reason` 词表 | M0 已交付，"看得见"这半边是好的 |

### E.1 必须说出来的洞（按"是否阻塞 T5"排序，全部核实过）

**阻塞级——不修就不能声称"断点续跑"：**

| # | 洞 | 证据 | 后果 |
|---|---|---|---|
| **P1** | **park 状态从不落库**：`status::AWAITING_DECISION` 声明了但**全仓没有产生方**（只有 `run.rs:63` 读它的 WHERE、`:546` 断言、`:940` 测试夹具） | 已核实 | "在等人点头 6 小时"和"第 3 步被杀"收敛成**同一个** `blocked/orphaned`，界面与续跑都无从区分该从哪儿接 |
| **P2** | **取消路径丢消息上下文**：`runtime.rs:592-604` 的 `result.cancelled` 分支在回填 `raw_messages_json`（`:648-670`）**之前 `return`** | 已核实 | 被取消的运行没有上下文可恢复 ⇒ 续跑会**静默从空转录开始**，比不能续跑更坏 |
| **P3** | ✅ **T5-c 已修**（修法与采纳建议不同，见 E.4「#3 的实况更正」）。原缺陷：`ToolContext.run_id`（`tools.rs:91` 注释写"当前 run id"）在 `runtime.rs:299` 被赋成 `cfg.round_id`；`ApprovalRequest.run_id`（`tool_round.rs:509/642`）与 host 授权键（`:241`）同样替换。而 `agent_run` 台账和 `agent_run_change`（`change.rs:320` 用 `events::current_run_id()`）用的是**真 run_id** | 已核实 | 审批记录、授权键、改动台账**不共享 join key**。续跑若要"把当时那张审批卡重新显示出来"，现在拼不出来。**附带修掉的洞**：MCP 直驱的运行没有 roundId 时授权键退化成空串，两次运行共享同一个 `host_grant.run_id=''` ⇒ "本任务内记住"实际跨任务生效 |
| **P4** | **没有任何服务端续跑入口**：MCP 工具清单里有 `squad_resume`，**没有 `agent_resume`**；`branch_from_step` 需要调用方手里已经有活计划（`commands.rs:1467/1470` 明说"后端不持运行期规划状态"），且它只**提议**不应用（`:1557`） | 已核实 | 关页面即不可达。"接着跑"目前只对 JS 内存里还留着计划的前端成立 |

**非阻塞但会误导设计：**

| # | 洞 | 说明 |
|---|---|---|
| P5 | `plan_to_graph` **destructive**：`graph.rs:891-908` 第一件事是把同会话所有旧任务节点置 `obsolete` | ✅ **T5-c 已绕开**：续跑用 `resume_source` 一次性只读快照，判定与执行共用它；`commands.rs` 里出现 `.plan_to_graph(` 由 `resume_never_destroys_its_own_recovery_source` 当场报红。**顺带修掉同族的另一处**：`find_task_node` 不过滤 obsolete，导致 `pre_completed` 标到作废节点、那一步被重跑（真机抓到，见「T5-c 落地实况」②） |
| P6 | `raw_messages_json` 名字过度承诺：复合路径存的是**合成的 3 条摘要**（`runtime.rs:651-666`：用户问题 + 伪造的"[任务规划…]" + 终答），不含任何 tool 调用/结果；而 `round_compactor.rs:6/:288` 的文档说它是"当前轮完整 ChatMessage 数组" | ✅ **T5-c 已修（两半都做）**：① `run_subtask` 交出本步逐条 messages，落进运行档案事件 `agent-subtask-transcript` → `agent_run_trace`（13 条出口由 `every_subtask_exit_carries_its_transcript` 逐条对齐）；② `round_compactor` 模块文档改成"两种形状各说清"，并写明复合轮次那一列**为什么刻意不放逐条报文**（会被下一轮装配展开回 prompt）。真机：单条运行的 transcript 事件含 role=tool 的报文 12 条 |
| P7 | `plan_steps`（`init.sql:475`）看着像计划正本，实际只有 `{step,title,status,summary}` 四字段，由浏览器收尾时写（`terminal-bridge.tsx:119-124`），**无 task_id / depends_on / description** | 反序列化成 `PlanDAG` 必然失败（`types.rs:312-315` 那四个字段没有 serde default） |
| P8 | 待决卡片**结构上不可恢复**：`oneshot::Sender`（`approval.rs:40`）/ `Mutex<Option<…>>`（`recovery.rs:98-99`）都在内存；`ledger_status` 硬写 `pending: None`（`commands.rs:844-846`） | 重启后"当时那张卡"只能靠事件流反推，而事件流只在终态归档 |
| P9 | UI 输入框在运行时**直接拒绝发送**：`useChatRun.ts:273` `if (!text || isRunning || !agent) return` | 即使钩子接上，也没有用户入口 |
| P10 | MCP 侧的引导入口被 `is_blocked()` 早退挡死：`commands.rs:1176-1178`（恢复）、`:1218-1220`（计划）、`:1029+`（审批） | 不能靠复用 `resolve_subtask` 实现"现在插一句"，得新开命令 |
| P11 | `sweep_orphan_rounds`（`round_compactor.rs:340`）**不看归属**，无条件给所有悬挂轮次盖 `end_time`；而同类的 `agent_run` 收割是看 `owner_pid` 的（`run.rs:485`） | 两套收割器纪律不一致 |
| P12 | `run.rs:16` 注释指向不存在的 `src/core/mapper/run-mapper.ts`（真实读侧是 `agent-run-trace-mapper.ts`） | 文档漂移，顺手修 |

### E.2 施工面（按提交切，每步独立过门禁）

**T5-a park 状态可见 + 取消路径补上下文（≈1 人日，先做——它是"续跑"能不能被诚实说出口的前提）**
1. `agent/run.rs` 加 `park(run_id)` / `unpark(run_id)`：只 UPDATE `status`，**不写 `finished_at`**（写了就成了终态）。
   在三个 request 点调用：审批 `tool_round.rs`、计划门禁 `runtime.rs:428-517`、恢复 `pipeline.rs`；唤醒/超时处对称 unpark。
2. 收割器**保持不动**：`blocked/orphaned` 仍是进程没了的收敛态。区别在于从此能问出"它死之前是在等人还是在干活"——
   做法是收割时把原状态留在 `ended_reason` 的细分上（新增 `orphaned_awaiting`），而不是新增状态词。
   **状态词表只有一处事实源**（见 `fb9a91c` 的教训），不许在别处再发明一套。
3. `runtime.rs:592-604` 取消分支：在 `return` **之前**回填 `raw_messages_json`。
   复合路径要回填的是**真转录**而非 P6 那个 3 条摘要——这就要 `run_subtask` 把每步的 `messages` 交回来，
   或者在步级安全点做一次 spill。**先做能做的：取消时至少把已有的 plan + 每步 status/summary 落住**，
   并在界面/文档上明说"取消的运行能续到哪一层"。
4. 判据（必须给出不同答案）：
   - 跑一个会弹审批卡的任务，**不点卡直接杀进程** → 重启后该行必须是 `blocked` + `orphaned_awaiting`，
     而跑一个不弹卡的任务中途杀 → 必须是 `blocked` + `orphaned`。**两者不同**才算这条过了。
   - 取消一条复合运行 → `plan_steps` 与消息列必须非空；续跑材料齐不齐要能由库里字段判断，不能靠猜。

**T5-b 运行中追加引导（≈0.5 人日，机制已有，纯接线）**
1. 把小分队的信箱搬到单 Agent：`AgentTaskState`（`runtime.rs:79-92`）加 `GuidanceMailbox: Mutex<VecDeque<String>>`，
   `runtime.rs:584-585` 的 `None` 换成读该信箱的 `InjectHook` 闭包。**消费点已经写好了**（`pipeline.rs:1338-1346`）。
2. 新命令 `submit_run_guidance`（不复用 `resolve_subtask`——P10 的 `is_blocked()` 早退会挡死）。
3. 前端 `useChatRun.ts:273` 放开"运行中可发"，语义是**排队到安全点**，界面要写清"将在下一个工具轮边界生效"，
   不能让人以为立刻打断。
4. 照小分队加限流与审计（≤2000 字、≥2s 间隔、落一张 `agent_run_inject` 表）。
5. 修 `tool_round.rs:864-869` 那个**未消费**的 `takeover_guidance`：同一轮多次工具调用会重复追加同一条指示。

#### T5-b 施工图的两条实况更正（2026-12-04 施工时实测，按 §0.1 第 4 条先改文档再干活）

- **第 1 步不够，缺"跨步骤持续生效"这一半**。只接 `InjectHook` 的第一版，真机判据直接落空：
  插话落在步骤 1 的上下文里，步骤 2 是**独立的微 ReAct**（`run_subtask` 崭新的 messages），
  完全看不见那句话——实测提示词让把 `two.txt` 改成 `GUIDED-9527`，步骤 2 照原计划写了 `TWO`。
  所以落地时多加了一条 `CarriedGuidance` 钩子（`pipeline.rs`，与 `InjectHook` 成对）：
  当场那句仍走安全点，同时这句话从**下一步骤起**每步都拼进 user 消息。
  小分队侧不需要它（那边的插话按成员/任务定向），故 squad 调用点传 `None`（E.3「不动小分队」不变）。
- **第 5 步写的成因不成立**。`takeover_guidance` 从 `f90cb64` 起就声明在 `for tc in &outcome.tool_calls`
  **循环体内**（`git show f90cb64:…/tool_round.rs` 第 322 行，循环头在 182 行），每条工具调用重建一次，
  不存在"变量在多次调用间复用导致重复追加"。真存在的两个缺陷是：
  ① 落点——它把 user 消息插在 `assistant(tool_calls)` 与它剩下的 tool 结果**之间**，
     而本文件上方注释自己就写着"assistant.tool_calls 后必须跟对应 tool 消息"；
  ② 次数——同一轮里用户对多张卡填了**同一段**指示，会重复注入 N 条。
  按这两条修（整轮 tool 结果齐了再插、按内容去重），机检见「T5-b 落地实况」。

**T5-c 断点续跑（≈1 人日，移植 `resume_squad_session` 的形状）**
1. `graph.rs` 加 `session_plan(session_id) -> Option<PlanDAG>`（过滤 `status != "obsolete"`），
   复用已有的 `task_to_plan`（`graph.rs:961`）。**不新增表、不加 v50 列**——每步状态本来就在图里增量落盘。
2. `commands.rs` 加 `resume_run(app, run_id)`：读 `agent_run` 拿 `session_id`/`workspace`/`agent_id`
   → 开图 → `session_plan` → 已完成步骤组成 `pre_completed` → 走 `run_task_ex(plan_override=…)`。
   **必须同时**：重写 `owner_pid`（照 `squad_orchestrator.rs:2556-2564`），否则下一次启动收割会把它再收一遍。
3. **绕开 P5**：续跑不能再走一次 LLM 规划（`plan_override` 已经跳过规划，正好），
   但也不能让任何代码路径再调 `plan_to_graph` 把恢复源销毁——续跑要用**只读的图快照**。
4. 界面：运行记录抽屉里 `blocked` 行给「从断点继续」，并按库里实际有什么材料决定按钮给不给
   （**没图 / 没 workspace / 取消且未回填 → 显示"这次中断续不了，原因是 X"**，不给灰按钮——
   沿用 T3-a「无快照就写文字不写灰按钮」那条口径）。
5. MCP 侧加 `agent_resume`（与 `squad_resume` 对称），否则外部编程工具只能看不能续。

#### T5-c 施工图的两条实况更正（2026-12-04 施工时实测，按 §0.1 第 4 条先改文档再干活）

- **第 2 步那句"必须重写 `owner_pid`，否则下一次启动收割会把它再收一遍"在新模型下不需要，
  而且不该照抄**。小分队那边 `resume_squad_session` 复用**同一行**会话记录，不 rewrite 就会被
  自己进程下次启动的清扫再收一次；单 Agent 这边因为 E.4 #1 采纳了"续跑算新一次运行"，
  新 `run_id` 走 `open_run` 建档时已经带上本进程 PID，**天然不会**被误伤。
  真正的等价物是"新行 + `resumed_from` 指回旧行"——归属这件事从"改写一行"变成"多记一行"，
  反而更可查。照抄 squad 那一步会把一个已经不存在的坑补成一个假的 `owner_pid` 写路径。
- **第 3 步"续跑要用只读的图快照"落地时比字面更难一层**：快照必须在**判定阶段**就读干净
  （`prepare_resume` 同时服务 `check_run_resume` 与 `resume_run`，两次读会不一致），
  而且 `run_task` 起来之后**仍然会**调一次 `plan_to_graph` 把旧节点置 obsolete——这是
  分支重跑既有语义，不能为续跑破例。所以"绕开 P5"的真正含义是"销毁之前已经把要的东西
  读出来了"，不是"不去销毁"。这条区别如果写错，下一个会话会以为要给 `plan_to_graph`
  加一个"保留旧节点"的开关——那就是 §8.4 点名禁止的加开关绕过。
- **顺带修掉一处本图没列的同类洞**：`graph.rs::find_task_node` 不过滤 obsolete，
  于是 `run_task` 那段"把 `pre_completed` 标成 completed"的循环会把状态写到一个**已作废的
  同名旧节点**上，当前那份计划的这一步仍是 pending → 续跑（以及既有的分支重跑）会把已完成的
  活再干一遍。F004 当年修的是同一类问题，但只修在 `topo_ready`。真机证据与反向验证见
  「T5-c 落地实况」②。

### E.3 明确不做

- 不做"任意时刻精确恢复内存状态"（`oneshot` 结构上不可序列化，P8 只能做到"把该决的东西重新显示出来"）。
- 不给 `agent_run` 加 `current_step`/`plan_json` 列做检查点——图 JSONL 已经是增量事实源，
  加列就是第二份真相（本项目已因"状态词汇分裂"修过一次）。
- 不做跨进程接管**正在跑**的运行（只接管已被收割为 `blocked` 的）。
- 不动小分队那套（已可用），只把它的形状搬过来。

### E.4 待拍（不阻塞开工，按默认做）

> ✅ **2026-12-04 四条已由 QBot 按值守手册 §2.2 的建议采纳并登记**（用户 2026-12-03 授权
> "缺决策按工作会话给出的建议直接定，不许停下等"）。采纳依据就是下面每一条原本的"我倾向 + 理由"，
> 没有改选；落点与可逆性一并写清，用户回来能一眼看到替他定了什么。

| # | 采纳的决定 | 落在哪一批 | 可逆性 |
|---|---|---|---|
| 1 | 续跑**算新一次运行**：新 `run_id` + `agent_run` 加一列 `resumed_from` | ✅ **T5-c 已落**（v51 迁移 `init.sql` + `updater.sql` 同形，写侧只有 `run::open_run_in` 一处；`resume_run` 是唯一能给这列赋值的入口——刻意**不**放进 `RunAgentTaskInput`，外部可填的台账事实不是事实，机检 `resumed_from_has_exactly_one_writer`） | 加列可回退；删列要走迁移（§3.0 第 2 档） |
| 2 | 运行中插话**不允许打断当前这一步**，只排队到步边界 | T5-b（接线时按此实现，不改安全点） | 判据改回只需动 `InjectHook` 消费点 |
| 3 | P3 的 `ToolContext.run_id` **改名 `round_id` 算本期**，与 T5 一并做 | ✅ **T5-c 已落，但按实况换了修法**（见下方「E.4 #3 的实况更正」）：不改名，而是让 `run_id` 真的装 run id | 改名与改值都可逆 |
| 4 | 两套收割器纪律**一并统一** | ✅ **T5-c 已落**：`agent_conversation_round` 加 `owner_pid`（v51），`sweep_orphan_rounds` 改成与 `sweep_half_terminal` 同一条"只收敛无主行"的判据 + 列缺失退路；认领点在 `run_task` 开头（`claim_round`）。列缺失那条退路**只允许由列不可用分支调用**（`ownership_is_the_primary_sweep_criterion`） | 需加列或改判据，属可逆但要先定形状 |
| 5 | **（T5-b 施工时新增，QBot 已按实况采纳）插话跨步骤持续生效**：只接安全点钩子的那一版，插话随它落进的那个步骤一起结束，后续步骤不认它（真机实测：让把 `two.txt` 改成 `GUIDED-9527`，步骤 2 照原计划写了 `TWO`）。采纳做法 = 当场走 `InjectHook`，同时把这句话带进**之后每一步**的 user 消息（新增 `CarriedGuidance` 钩子 + 信箱 `carried` 列表，上限 20 条，换 run 清空） | T5-b（已实现） | 可逆：去掉 carried 拼块即回到"只影响当前步骤"；不改 system 前缀，T4-a 的缓存判据不受影响 |

#### E.4 #3 的实况更正（2026-12-04 T5-c 施工时实测）

采纳建议写的是"把 `ToolContext.run_id` 改名 `round_id`"。**照字面做会留下两个更坏的洞**，
所以改成"让这个字段真的装 run id"，理由与实测证据：

1. **改名字对不上另一个调用方**。小分队那条路径（`squad_orchestrator.rs:3543`）本来就往
   `ToolContext.run_id` 传 `next_run_id()` 生成的**真 run id**。改名叫 `round_id` 之后，
   同一个字段在单 Agent 侧诚实、在成员侧撒谎——"一名两义"没消除，只是换了主人。
2. **空键授权洞（真读代码读出来的，不是推测）**。审批与 host 授权的键此前取
   `cfg.round_id`，而 MCP 直驱的运行通常**没有 roundId** → 键退化成空串。
   `lookup_grant` 的 `WHERE run_id=?` 里 `''` 是**能被等值命中的值**，
   于是 A 次运行点"本任务内记住"的授权会被 B 次运行直接放行（免弹），
   且 run 结束的清理因空键被 `if !rid.is_empty()` 整段跳过。
   `host/authz.rs::remember_grant` 上方那句"跨 run 天然不互认"因此在 MCP 链路上是假的。
   反证测试：`grants_from_one_run_are_never_reused_by_another`（同键两次必须不同结果）
   + `blank_run_key_row_exists_but_is_not_honoured`（先证明空键行真的会被 SQL 命中，
   再证明闸门让它不可用）。
3. `run_task_ex`（MCP 那条入口）**从来没有做 host_grant 清理**，只有 `run_agent_task` 做了。
   已补齐——同类落点只修一处就是 §8.4 说的"规避"。

落点：`ToolContext.run_id` / `ApprovalRequest.run_id` / `HostApprovalMeta.run_id` /
`GateInput.run_id` 一律取 `events::current_run_id()`（与台账、插话审计同一个值）；
`grant_key_usable()` 兜住没有 run 归属的场景（没有身份就没有免弹）。
**数据库列名 `host_grant.run_id` / `host_authz_log.run_id` 未改**：那是存量数据上的列改名，
属 §3.0 第 2 档的不可逆动作，留给用户点头；v51 起这两列存真 run id，
此前的行存的是 round_id，不回填（猜出来的映射会把审计带偏）。
防复发：`host_grant_key_never_comes_from_round_id` 扫源码，谁再把 `cfg.round_id`
当 run 归属键用就当场红。

原四条待拍的倾向与理由（保留，别当已消失的讨论）：
1. **续跑算不算"新的一次运行"**？我倾向**新 run_id + `agent_run` 加一列 `resumed_from`**：
   台账要能回答"这次是接着哪次跑的"，而把两次中断合并成一行会让 token/耗时/改动台账全部串台。
   代价：运行记录页会出现"续跑"行，需要展示来源。
2. 运行中插话要不要**允许打断当前这一步**（而不是排队到步边界）？我倾向不允许——
   现有安全点设计（`pipeline.rs:1339-1340`"绝不撕裂工具调用"）是对的，打断在跑的工具调用会留下半截状态。
3. P3 那个 `run_id` 一名两义要不要在 T5 里一并改名？我倾向**至少先把 `ToolContext.run_id` 改名为 `round_id`**
   （纯改名、编译器会揪出所有用法），因为续跑要拼审批卡就必须跨这个 key；但它是独立于 T5 的既有缺陷，
   改名会碰一批文件，需要你点头算不算入本期。

---

## T5-a 落地实况（2026-12-04 01:44，park 状态可见 + 取消路径补上下文）

> 施工面按本附录 E.2 的 T5-a 四步做，行号基准 = 提交 `dd1ce69`。
> 本节只记**实测到的东西**：改在哪、判据怎么跑、输出是什么、机检在哪、射程到哪。

### 改了什么（四处挂起 + 一处收割 + 一处回填）

1. **挂起入口只有一个**（`src-tauri/src/agent/run.rs`）：`awaiting_decision(app, AwaitingInfo, 等待 Future)`。
   它把 `park_wait` 的守卫与 `wait.await` 焊在同一个函数体里——漏配 unpark 在结构上不可能，
   提前 `return` / panic / 外层 Future 被 drop 由守卫的 `Drop` 补写。
   置位 SQL 只认 `status = running` 的行、**只改 status 不写 `finished_at`**（写了就成了终态）；
   复原只认 `status = awaiting_decision` 的行（迟到/重复的 unpark 不会把已终结的运行复活）。
2. **四个挂起落点**（E.2 第 1 步说"三个 request 点"，实况是**四类卡**，多出来的一类是 `ask_user_choice`）：
   - `engine/tool_round.rs`：新增 `await_approval(app, approval, req, suspended, label)`，
     把原先逐字符相同的三段（Host 域 / 现场升档 / 敏感工具）"广播 + timeout + 清理"收成一条，
     挂起态就只在这一处置位；`needs_emit=false`（策略短路自动批）时**既不广播也不置位**——
     没有卡在等人，写"等待决策"是朝反方向撒谎。
   - `engine/runtime.rs` 计划门禁：包 `plan_approval.wait()`。这一类**没有超时兜底**
     （hub 会一直等），正是方案里说的"在等人点头 6 小时"全部发生的地方。
   - `engine/pipeline.rs` 恢复门禁 ×2：手动那一支包 `recovery.wait()`；无人值守那一支外层
     120s 超时掐掉时靠守卫 Drop 复原（这条路径没有显式 unpark，是 RAII 在兜）。
   - `engine/native/memory.rs` 方案选择：包 `timeout(CHOICE_TIMEOUT_SECS, rx)`。
   - kind 取值沿用 `commands::probe_run_pending` 那张词表（`tool`/`plan`/`recovery`/`choice`），
     没有另起一名——本仓刚因"状态词汇分裂"修过一次（`fb9a91c`）。
3. **观测面同步**（漏了就等于只修了库）：置位/复原都回写 `run_registry` 的 `ledger_status`
   （MCP `agent_get_status` 读的是它，`wait_for_state_change` 的签名也由它算），
   并新增事件 `agent-run-status`（`events.rs`）；`pages/agent-studio/runs.tsx` 的活刷新
   订阅从三个事件加到这个第四个——此前"等你点头"只能手动刷新才看得见。
4. **收割器拆成两条 UPDATE**（E.2 第 2 步，本条与施工图有一处**偏离**，见下）：
   `run.rs::sweep_orphan_runs_in` 先收敛 `awaiting_decision` → `blocked/orphaned_awaiting`，
   再收敛 `running` → `blocked/orphaned`。次序有意义：第一条改完，第二条的
   `status = running` 条件就碰不到那些行。没有写成一条 `status IN (…)` + CASE——
   那会把两个死法绑回同一个值，而"哪个死法"正是这条判据要区分的东西。
   `owner_pid` 列缺失时的退路保留（两条各自的 fallback）。
5. **提前收尾回填**（E.2 第 3 步）：`runtime.rs::persist_aborted_round(app, cfg, prompt, plan, graph, note)`。
   调用点是 **7 处而不是 1 处**（施工图只点了取消分支，但同类落点有七个提前 `return`）：
   流水线取消（带图）/ 规划完成后取消 / 抵达计划门禁时已置取消 / 计划被拒 /
   重新规划期间取消 / 等待期间点停止 / 打开实体图失败。
   落 `raw_messages_json`（计划正本 + 每步真实状态与摘要 + 中止原因）、`plan_steps`、
   `assistant_answer`、`thinking_content`/`tool_calls_summary`；后三者与 `round_compactor.rs`
   新加的 `persist_round_plan_steps_if_empty` 都是 **if-empty 写**，不覆盖前端 `terminal-bridge` 那份。
   为什么服务端要写 `plan_steps`：此前这一列**只有浏览器写**，于是"页面已关 / 纯 MCP 驱动 / 进程被杀"
   三种场景下它是空的——而它是"跑到第几步"唯一的人读入口。

### 与施工图的一处偏离（记下，不是偷偷改）

E.2 第 2 步写"收割器保持不动"。实际做不到"不动"：收割 SQL 原本一条 `status IN ('running','awaiting_decision')`
把两种死法一起盖成 `orphaned`，**判据要求的"两个终态不相等"必须由它来产生**。
所以动的是收割器，但按第 2 步的本意动——状态词一个不新增，细分只落在 `ended_reason`。

### 判别性判据怎么跑的（真机，dev 实例 `com.workduo.dev`，非模拟）

驱动脚本 `.workspace/.sys_tool/workduo-mcp/scripts/park_cancel_probe.mjs`（本批新增，可重放）：
`stage1` 起两条真任务并确认现场 → 外层杀 `work-duo.exe` → 重启 → `verdict` 只读库比对；`cancel` 另跑取消场景。

```
| 场景 | run_id | status | ended_reason | finished_at |
| A 弹卡不点→杀进程 | 96319426369-1 | blocked | orphaned_awaiting | 有 |
| B 不弹卡→中途杀进程 | 96319825474-0 | blocked | orphaned | 有 |
[判据 A/B] 两个终态是否相等：不相等 ✅
```

- 挂起现场（判据 C，杀进程**之前**采到）：`t+27s A.status=awaiting_decision pending=tool | B.status=running pending=-`
  ——同一时刻两条运行报的是不同状态，"在等人"与"在干活"第一次在观测面上分开了。
- B 的靶子是硬的：脚本在日志里看到 `tool_round: 执行工具 native__execute_command`
  （一条 150s 的 sleep 正在跑）且 `status=running` 之后才让外层杀进程。
- 对照组：正常跑完的 `run-1796319426345-0` 仍是 `succeeded/done`，新收割分支没误伤活着的收口。
- 取消场景（判据 D）：`run-1796319918811-0` / round `2b1cb327-8b7b-476f-992d-6ac5ef02e8e9`，
  第 1 步正在执行 `native__write_file` 时点停止 → 终态 `cancelled/user_cancel`，
  `raw_messages_json` 470 字符（含 `[运行中止：任务已被用户取消]` 与"已完成 0/3 步，逐步实况：
  步骤1「创建 one.txt」=running / 步骤2=pending / 步骤3=pending"）、`plan_steps` 195 字符、`end_time` 已封。
  **反证在这**：正常收尾写的是三条摘要，不会出现"运行中止"字样——所以这一份确实是引擎在取消点回填的。
- 单测层同一条判据也钉了：`cargo test --lib agent::run::` 的
  `killed_while_parked_and_killed_mid_step_converge_differently`。
  反向验证做过：把收割器两条 UPDATE 的原因码改成同一个，该测试立即红
  （`assertion left == right failed: left: Some("orphaned") right: Some("orphaned_awaiting")`），
  改回来又绿——判据不是永远绿的摆设。

### 机检在哪（防复发，不是防这一次）

| 机检 | 位置 | 挡的是什么 |
|---|---|---|
| `every_decision_card_broadcast_parks_the_ledger` | `run.rs` 单测（扫 `src/agent/**/*.rs`） | 新增第五类卡忘了 park（P1 换地方复发） |
| `only_this_module_writes_the_parked_status` | 同上 | 别处再写一份 `awaiting_decision` 字面量（词汇表不再是唯一源）；并反向确认产生方还在 |
| `park_marks_awaiting_without_terminal_side_effects` / `unpark_only_restores_parked_rows` / `parked_run_can_still_be_finalized` / `unparked_run_sweeps_as_mid_step_not_parked` | `run.rs` 单测（吃真实 `init.sql`） | park 写了 `finished_at`、unpark 复活终态行、等待中写不上终态、决策后又把"干活中被杀"冒领成"等人中被杀" |
| `every_early_exit_backfills_round_context` | `runtime.rs` 单测（源码扫描：每条提前收口出口上方 14 行内必须有回填；出处总数钉死 7 调用 + 1 定义 = 8） | 以后再加一条提前 `return` 分支不回填轮次材料（P2 换地方复发） |
| 「Rust 侧每个终态原因都有中文标签」 | `src/pages/agent-studio/runs.test.ts`（清单从 `run.rs` 抠） | 新增原因码在前端显示成裸码 |
| 「运行记录页订阅了挂起状态事件」 | 同上 | 有人删掉 `agent-run-status` 订阅，界面上又看不见挂起 |
| ③④ 两条机制名 + 描述词汇 | `.workspace/.sys_tool/workduo-mcp/scripts/mcp-contract-check.mjs` | 契约文本不再说得出挂起档（驱动方读不懂），或 `agent_get_status` 描述漏 `awaiting_decision`/`orphaned_awaiting` |

### 没做的 / 留给 T5-c 的（诚实计数）

1. **步骤内的逐条消息仍不落盘**（P6 的根治）：`run_subtask` 还没把每步 `messages` 交回来，
   所以取消的运行能续到"哪一步做完、产出是什么"，接不住"那一步里模型逐条说过什么"。
   这条射程已写进 `raw_messages_json` 正文与 `SKILL.md`，不让人误以为能逐字恢复。
2. **`ask_user_choice` 的挂起明细仍不进 `probe_run_pending`**（P8 同源）：
   它挂起时 `waitingApproval` 仍是 false，靠 `status='awaiting_decision'` 才看得出在等人。
   已在 `mcp_server.rs` 的 `agent_get_status` 描述里写明这条空洞，不让人把"查不到挂起"读成"没有挂起"。
3. **嵌套挂起不做计数栈**：同一个 run 若在外层卡未答时又进第二类卡，后一次 park 命中不了
   （`status` 已不是 `running`），复原按一层算。真机路径上四张卡不会同刻挂起
   （每处都是"等完一张才走下一步"），但这是已知简化，T5-c 若改并发执行要重新看。
4. **续跑本身没做**（那是 T5-c），本批只保证"续跑要的材料不再缺席"。

---

## T5-b 落地实况（2026-12-04 02:00–03:10，运行中追加引导）

> 施工面按附录 E.2 的 T5-b 五步做，行号基准 = 提交 `3a0d660`。
> 本节只记实测到的东西：改在哪、判据怎么跑、输出是什么、机检在哪、射程到哪。
> 与本节有关的**两条施工图更正**已写进 E.2 末尾（第 1 步缺"跨步骤"这一半、第 5 步成因不成立），
> 那里是因、这里是果，两处不再互相矛盾。

### 改了什么（一个信箱 + 一条命令 + 两个入口 + 一处落点修正）

1. **信箱**（新文件 `src-tauri/src/agent/engine/guidance.rs`，约 470 行含 10 项单测）：
   `GuidanceMailbox` 是"一次运行一个箱"，形状照小分队 `squad_orchestrator.rs` 的 S2 §4.11 段搬，
   归属键从 `(session, target)` 换成 run（单 Agent 没有多目标）。三段状态词
   `inject_status`（queued/delivered/dropped）与两段来源词 `inject_source`（ui/mcp）都只在这一个模块里定义。
   两步式 `claim`（校验 + 限流 + 生成 id）/ `commit`（让消费者可见）是为了让**审计行先落库**——
   反过来的话写库失败会出现"模型吃过这句话、库里却没有它"。
2. **接线**（`runtime.rs`）：`AgentTaskState` 加 `guidance` 字段；`run_task` 开头把信箱绑到
   `events::current_run_id()`（**真** run_id，与台账同源；不用 `cfg.round_id`，那正是 P3 的名实错位现场），
   原先硬传的 `None` 换成排空信箱的 `InjectHook` 闭包；消费点仍是 `pipeline.rs` 那段
   "绝不撕裂工具调用"的安全点，**没有新造机制**。收尾挂 `GuidanceFlushGuard`（Drop 覆盖
   正常返回 / 七条提前 return / panic / 预算 abort 四类出口，逐条出口手写必然漏）。
3. **跨步骤持续生效**（E.2 第 1 步缺的那一半，真机逼出来的）：新增 `CarriedGuidance` 钩子
   （`pipeline.rs` 与 `InjectHook` 成对）+ 信箱 `carried` 列表（上限 20 条、换 run 清空），
   在 `run_subtask` 拼 user 消息时带上。拼在 user 段而不是 system 段——T4-a 的
   "跨步骤前缀逐字节不变"判据因此不受影响。squad 调用点传 `None`（E.3「不动小分队」）。
4. **两个入口共用一条实现**：`commands::submit_run_guidance`（Tauri，`source=ui`）与
   MCP `agent_submit_guidance`（`source=mcp`）都走 `commands::enqueue_run_guidance`。
   🔴 按值守硬约束：**不复用 `resolve_subtask`**——那条开头就是 `if !task.recovery.is_blocked()`，
   运行中没有受阻步骤时必然早退（P10）。新命令只看状态束存在且信箱已绑定。
5. **审计表 v50**（`src/assets/sql/init.sql` + `updater.sql`，`SCHEMA_VERSION` 49→50）：
   新表 `agent_run_inject`（id/run_id/agent_id/session_id/source/content/status/created_at/delivered_at）。
   刻意**不加外键**：本库从未 `PRAGMA foreign_keys`，写了只是装饰；而台账行因建档失败缺席时
   （`run.rs` 的口径是只 warn 不打断运行）插话记录仍必须写得进去。
   `status`/`source` 无默认值——省略必须报错，不许兜成一个像"已送达"的值。
6. **事件面**（`events.rs`）：新增一条 `agent-run-guidance`（带 `status` 字段），
   不拆成三个事件名——小分队那三条是历史成因，这里状态词汇已经收在 `inject_status` 一处。
   事件同时进 per-run 轨迹桶，外部驱动经 `agent_get_run_trace` 能核对"这句投没投"。
7. **接管指示的落点修正**（E.2 第 5 步，按实况重写）：`tool_round.rs` 里
   `takeover_guidance` 从"每条工具调用执行完当场插一条 user 消息"改成
   "整轮 tool 结果齐了之后统一插，且按内容去重"，并复用信箱那份文案
   （`format_guidance_user_msg`），不再有两套用户补充指示的措辞。

### 真机判据怎么跑的（dev 实例 `com.workduo.dev`，非模拟）

驱动脚本 `.workspace/.sys_tool/workduo-mcp/scripts/run_guidance_probe.mjs`（本批新增，可重放）：
`ab` 跑对照组与实验组，`late` 跑"长命令中插话 + 取消 + 补发"，`report` 只读库重打印。

**靶子形状是有意的**（第一版不是这样，判据落空了）：
第 1 步是一条 30 秒的命令（给出确凿的"正在干活"窗口），第 2 步才写被判的文件；
插话落在第 1 步期间，判据看的是**第 2 步**有没有照做——只有"跨步骤持续生效"接上才会不同。
第一版用"两个写文件步骤"当靶子，触发条件又读进程级日志，实测把插话落在了已经写完的那一步，
`two.txt` 两次都是 `TWO`，判据落空（这正是 E.2 第 1 步缺那一半的表现，不是脚本没跑对）。

判据①②（同一 Agent、同一提示词，只差一句插话；`ab` → `report`）：

```
| 判据 | 期望 | 实到 | 结论 |
| --- | --- | --- | --- |
| ① A/B：只有插话那次回复里出现插话暗号 | 对照不含 / 实验含 | 对照 不含 / 实验 含 | ✅ |
| ① 审计行数不同（插话那次才有） | 对照 0 行 / 实验 1 行 delivered | 0 行 / 1 行（delivered） | ✅ |
| ① 投递来源与正文 | source=mcp、content 含插话原文 | mcp / 停下听一句补充：第 1 步的命令让它跑完没关… | ✅ |
| ② 注入落在安全点 | 夹在 tool_finished 之后、下一次 tool_started 之前 | 第 10/62 个事件，前一个是 tool_finished | ✅ |
| ② 排队不是当场打断 | delivered_at 晚于发送时刻 | 晚 6.149s | ✅ |
| ② 事件落进本 run 的 trace（F014 回归） | agent-run-guidance 且 payload.runId=本 run | 1 条，runId=run-1796324233240-1 | ✅ |
```

- **A/B 的暗号是 `收到运行中补充指示`**：这句只存在于插话文本里，不在任务提示词里。
  对照组回复不含、实验组回复原样带出 ⇒ 这是"那句话确实进了模型上下文"的**可判别**证据
  （实验 `run-1796324233240-1` / 对照 `run-1796324120853-0`）。
- **"落在安全点"取事件序列位置**，不取时长阈值。第一版写的是"那条 30 秒命令跑满 ≥25 秒"，
  实测模型换了七种写法都没让 `Start-Sleep` 睡够（最长一次 30133ms 出现在**对照组**）——
  阈值判据红的是靶子而不是机制，所以换成不依赖模型配合的位置判据。
- **观察项（不是判据，交给 §9 的 T6）**：实验组 `two.txt` 仍是 `TWO`——模型点名"收到运行中补充指示"
  却没照那句改文件（之后还又写了一次 `two.txt`）。即**投递链路成立、遵从度不稳**。

判据③④（`late`，一条 120 秒命令跑到一半时插话再取消，run `run-1796324428352-2`）：

```
| 判据 | 期望 | 实到 | 结论 |
| --- | --- | --- | --- |
| ③ 没赶上安全点的话落 dropped | 1 条 dropped、delivered_at 为 NULL | 1 行（dropped 1 / delivered 0） | ✅ |
| ③ 那句确实没投出去 | 第 2 步的产物不应存在 | nap.txt 不存在 | ✅ |
| ④ 2 秒内第二条被限流 | 报错且不落表 | 被拒"请 1996ms 后再发"，表里仍只有 1 行 | ✅ |
| ③ 运行结束后再插被拒 | 报错，不许投给下一次运行 | 被拒"智能体…当前没有运行中的任务（状态束已随上次任务回收）" | ✅ |
```

这一组同时证明了两件只有真机能证的事：**收尾守卫在取消路径上确实跑了**
（不是单测里假想的 Drop），以及**信箱随 `RunningGuard` 一起回收**——
运行结束后再发不会悄悄投给下一次运行（那正是 §2.1 说的"静默从空转录续跑"的同族错法）。

### 机检在哪（防复发，不是防这一次）

| 机检 | 位置 | 挡的是什么 |
|---|---|---|
| `unbound_mailbox_rejects_everything` | `guidance.rs` 单测 | 未绑定运行就收话（会把上一轮的插话投给下一轮——"静默从错上下文续跑"的小一号版本） |
| `validates_length_and_blankness_separately` / `source_vocabulary_has_no_unused_value` | 同上 | 拒绝原因糊成一个（文案改了判据就跟着变）、来源词表列出没有写方的取值 |
| `rate_limit_is_per_run_and_rejects_do_not_consume_slot` | 同上 | 被拒的那次占掉限流窗口（用户白说一句）；12_000 那个取样点专门为"挪锚"这种错法设计了不同答案 |
| `drain_is_fifo_and_consuming_clears` / `begin_returns_leftovers_instead_of_dropping_them_silently` | 同上 | 同一句投两次；残留被静默清掉导致审计行永远停在 queued |
| `carried_guidance_survives_the_drain_that_delivered_it` / `carried_is_capped_keeping_the_newest` | 同上 | 排空时把"后续步骤还要带着"那份一起清掉（就是真机落空的那条）；carried 无限增长挤占 prompt |
| `audit_row_goes_queued_then_delivered` / `dropped_is_only_for_notes_never_reaching_the_model` | 同上（吃真实 `init.sql`） | 已 delivered 的行被收尾改成 dropped（抹掉"模型吃过这句话"）；没赶上的话留成 queued 冒充待投 |
| `guidance_never_feeds_the_gate` | 同上（扫 `guidance.rs` + `tool_round.rs`） | 有人把插话内容重新变成门禁输入（T1 刚拆掉的那类耦合换个入口回来） |
| `user_guidance_is_appended_only_after_the_tool_call_loop` | `tool_round.rs` 单测 | 又有人把用户的话插回 `assistant(tool_calls)` 与其 tool 结果之间；或另开第二处 user 注入通道 |
| `identical_takeover_notes_collapse_but_distinct_ones_do_not` | 同上 | 接管指示同轮重复注入；以及"顺手把所有插话都去重"把不同两句并成一句 |
| `guidance_settles_reenter_the_run_scope` | `runtime.rs` 单测（按行扫） | 后台回写没重注 run 作用域 → 事件落进空 run 桶、`agent_get_run_trace` 查不到（`tokio::spawn` 不继承 task_local，是 F014 记过的老坑，本批自己又踩了一次） |
| `carried_guidance_is_wired_into_the_pipeline` | 同上 | 只接了当场注入、忘了接后续步骤 |
| `last_tool_reads_the_serialized_tool_step` | `mcp_server.rs` 单测（拿真实序列化载荷） | 观测面键名与 serde 形状错位（`lastTool` 恒空那类）——手写的 JSON 夹具挡不住，必须用真 `ToolStep` |
| v50 段（5 条） | `src/assets/sql/ddl-contract.test.ts` | 列名漂移、两路（init/updater）不同形、`status`/`source` 有默认值、`delivered_at` 被提前盖上、id 撞号 |
| `插话状态词表（三处同源）` 4 条 | `src/pages/agent-studio/chat/guidance.test.ts` | Rust 加一档而界面标签漏配；三档共用一句标签；把排队说成"立即生效" |
| `前端接线` / `后端接线` 各 4 条 | 同上 | 运行中发送又变回吞掉（P9）；插话气泡追加到末尾打断 live 气泡；两个入口分叉成两套实现；插话入口又去看 `is_blocked()`（P10） |
| ③ 机制名新增 3 条 + ① 前缀分布新增比对 | `.workspace/.sys_tool/workduo-mcp/scripts/mcp-contract-check.mjs` | 契约文本不再说得出插话（驱动方不知道能用）；SKILL.md 写死的工具数与前缀分布腐烂（本轮实测就已落后一个） |

### 射程到哪 / 没做的（诚实计数）

1. **插话不回改已执行完的那一步**：它影响"接下来的工具轮与后续步骤"，不改已经落盘的产物。
   界面与工具描述都按这个说法写，不让人以为能撤销上一步。
2. **简单对话路径（SIMPLE_CHAT）没有安全点**：那条路径不走流水线，插话会一路留在信箱里，
   收尾时标成 `dropped`。行为是确定的（库里读得到"没生效"），但界面上目前只有一句"未生效"，
   没有解释"因为这轮没跑步骤"。要不要在终态提示里点名，归 T5-c 一起看。
3. **接管指示仍不进 `agent_run_inject`**：它走工具轮内联注入（同一份文案、同一个边界位置），
   表里的 `source` 只有 `ui` / `mcp` 两个值——都是真的有写方的。不列 `takeover` 这个没人写的取值。
4. **页面重载后插话气泡不回填**：那句话是内存里的 user 气泡，轮次正文不含它；事实在
   `agent_run_inject` 表里。要在运行记录/对话里回显历史插话，得读这张表（未做，属界面后续项）。
5. **没做 UI 真机点验**：本批前端由源码形状测试钉住（状态词同源、运行中发送接线、按钮与文案），
   没有走 WebView2 CDP 真点一次"运行中敲一句回车"。补法记在下一次开工清单里。
6. **小分队那套没动**（E.3）：只在它的 `run_pipeline` 调用点补了一个 `None` 实参，
   行为、信箱、审计表全部原样。



---

## T5-c 落地实况（2026-12-04 03:30–05:0x，断点续跑 + 三条前置缺陷）

> 施工面按附录 E.2 的 T5-c 五步 + E.4 #1/#3/#4，行号基准 = 提交 `13c1ff9`。
> 本节只记实测到的东西：改在哪、判据怎么跑、输出是什么、机检在哪、射程到哪。
> 与本节有关的**两处施工图更正**已写进 E.2/E.4（#3 换了修法、第 2 步的 owner_pid 与新 run 的关系），
> 那里是因、这里是果。

### 改了什么（一个恢复源 + 一条续跑入口 + 三个键/判据修正）

1. **恢复源 = 实体图，不是新表**（`engine/graph.rs`）：`KnowledgeGraph::resume_source(session_id, run_id)`
   返回 `ResumeSource{plan, pre_completed, initial_context, total_steps, legacy}`。
   三条过滤各挡一种"静默错续跑"：① 跳过 `obsolete`（P5 的销毁性）；② 只认节点上 `runId`
   等于本次要续的那个（只按 session 找会捞到**同会话后来那次**的计划——这才是真正的
   "从错上下文续跑"）；③ 没有 `runId` 的旧图节点标 `legacy=true`，由调用方按"该会话最新一次运行"
   再核一遍，核不上就拒。`plan_to_graph` 从此给 Session/Task 节点都写 `runId`。
   **零新表零检查点列**（E.3 那条"图 JSONL 已是增量事实源"的口径守住了）。
2. **续跑入口 = 一条命令两处用**（`commands.rs`）：`prepare_resume` 一次读齐"台账行 + 恢复材料 +
   原任务文本"，`check_run_resume` 与 `resume_run` 共用它——判的时候说能续、跑的时候读不到材料，
   是"两个答案并存"的另一种形态。`resume_run` 把材料塞进 `RunAgentTaskInput`
   （`plan_override` / `pre_completed` / `initial_context`），交给从 `run_task_ex` 抽出来的
   `run_task_ex_with_origin(app, runtime, input, resumed_from)`。
   🔴 `resumed_from` **刻意不是入参字段**：那是前端与 MCP 都能直接填的东西，能填出来的台账事实
   不算事实（机检 `resumed_from_has_exactly_one_writer` 连这条一起钉）。
3. **E.4 #1 续跑算新一次运行**（v51）：`agent_run` 加 `resumed_from`（NULL=不是续跑来的），
   运行记录页抽屉多一行「续跑自」。`idx_agent_run_resumed` 写在 updater.sql 的 ALTER 之后
   （见下面"迁移踩到的洞"）。
4. **E.4 #3 键名实修正**：`ToolContext.run_id` / `ApprovalRequest.run_id` / host 授权键
   一律改取 `events::current_run_id()`（真 run id），`grant_key_usable()` 拒空键免弹，
   `run_task_ex` 补上此前只有前端入口才做的 `cleanup_run_grants`。采纳建议原本是"改名成
   `round_id`"，换修法的理由与实测证据写在 E.4「#3 的实况更正」。
5. **E.4 #4 两套收割器同一条纪律**（v51）：`agent_conversation_round` 加 `owner_pid`，
   `run_task` 开头 `claim_round` 认领，`sweep_orphan_rounds` 改成
   `WHERE end_time IS NULL AND (owner_pid IS NULL OR owner_pid <> ?)`，
   列缺失时才退回旧的全量清扫（与 `run.rs::sweep_half_terminal` 同一套写法与理由）。
6. **P6 的根治**：`SubTaskOutput` 多一个 `transcript` 字段，`run_subtask` 的 **13 条出口**
   统一包 `with_transcript(..., messages)`（不是每条出口手写一遍——手写必然漏，
   而漏的那一步症状是"transcript 静默为空"，正是 P6 原来的形态）。落点选**运行档案**
   而不是 `raw_messages_json`：后者会被 `build_request_messages` 原样展开回下一轮 prompt
   （K3-4 #6 实测代价 5 轮 50K / 2 session 107K），塞进整步工具报文等于把 T4-a 刚稳住的
   跨轮前缀重新吹散。同时把 `round_compactor` 模块文档那句"当前轮完整 ChatMessage 数组"
   改成**两种形状各说清**——复合轮次确实是三条合成摘要，逐条报文要到 `agent_run_trace` 里看。
7. **入口齐了**：Tauri `check_run_resume` / `resume_run`，MCP `agent_check_resume` / `agent_resume`
   （与 `squad_resume` 对称，契约文本里写全 `blockedBy` 十个取值）；运行记录页 `blocked` /
   `cancelled` 行的抽屉给「从断点继续」，不可续时**写那一句原因、不给灰按钮**。

### 🔴 真机抓出来的三个洞（三个都是"绿在判据写错/靶子选错"，不是代码没问题）

| # | 现象 | 根因 | 处置 |
|---|---|---|---|
| ① | dev 库 `user_version` 停在 **50**，两个新列都没建出来 | 我把 `CREATE INDEX ... ON agent_run (resumed_from)` 写进了 **init.sql**。存量库上 `CREATE TABLE IF NOT EXISTS` 整条跳过 ⇒ 该列此时不存在 ⇒ 索引报 `no such column` ⇒ `initTables` 抛错（`runScriptLineByLine` 的兜底是 **rethrow**）⇒ `InitContext` 停在 `updateTables` 之前，**v51 迁移永远轮不到** | 索引移回 `updater.sql` 的 ALTER 之后（仓库里 `idx_agent_session_lookup` 早就是这个写法，我没照做）；补一条**不写死版本号**的升级路径机检：从 updater.sql 末段自动解析本版新增列，`DROP COLUMN` 模拟升级前的库，再重放 init.sql 全文不许报错。反向验证过：把索引加回去，该测试立即红 |
| ② | 判据①c **假绿**：`one.txt` 的 mtime 与内容逐字节不变，看起来"已闭环那步没重做" | 查 run2 的逐步骤报文才发现 `transcript` 覆盖步骤 **1/2/3** —— 第 1 步真的又跑了一遍，只是模型自己先 `path_exists` 看见文件在、就没重写。根因：`graph.rs::find_task_node` **没有 obsolete 过滤**，`session_task_ids` 又只按 step 排序 ⇒ 新旧两批同名节点里命中的是 HashMap 顺序碰到的那个 ⇒ `pre_completed` 被标到**已作废的旧节点**上，当前那份计划的 t1 仍是 pending | `find_task_node` 加 obsolete 跳过（与 F004 当年给 `topo_ready` 的修法同一类——**当时只修了一处**）；判据换成"新运行的逐步骤报文里不得出现第 1 步"这种不依赖文件是否被重写的硬证据；单测 `find_task_node_never_returns_the_superseded_node`（去掉过滤立即红：`left ["n_…_9"] right ["n_…_3"]`）。这条洞同样影响既有的**分支重跑**，不只是续跑 |
| ③ | 判据④ 报"transcript 事件 0 条" | 探针自己读错层：`agent_get_run_trace` 返回的是 `{trace:{events,...}}`，驱动脚本有现成的 `traceInner()` 我没用。库里实际有 3 条事件、20 条报文、role 含 tool | 改用 `traceInner`；顺带把判据③的靶子换对——第一版拿 `run-1796319825474-0` 当 `no_session` 现场，实测落 `no_agent`（那个 T5-a 探针角色早被删），红的是靶子不是判据 |

### 真机判据怎么跑的（dev 实例 `com.workduo.dev`，经内建 MCP 驱动真实运行，非模拟）

驱动脚本 `.workspace/.sys_tool/workduo-mcp/scripts/run_resume_probe.mjs`（本批新增，可重放；
`report` 只读重打印）。靶子：一个三步任务（逐步写 one/two/three.txt），第 1 步闭环后取消；
临时 Agent `t5c-resume-probe`（full_access，避免审批卡抢戏）、临时工作区
`.workspace/.tmp/t5c-probe`，绝不碰用户真实配置与真实工程。

第二轮（`find_task_node` 修好后，run1 `run-1796330791462-0` → run2 `run-1796330812591-1`）：

```
| 判据 | 期望 | 实到 | 结论 |
| --- | --- | --- | --- |
| ⑤ 运行途中调按需收割 | 本进程那一轮 end_time 仍为 NULL | swept=0 end_time=null owner_pid=7180（当时 step=2） | ✅ |
| ① 中断那次能续，步数与图一致 | resumable=true，done=1，pending=2 | resumable=true doneSteps=1 totalSteps=3 pending=[新建 two.txt｜新建 three.txt] | ✅ |
| ①b 续跑是新一次运行 | 新行 resumed_from = 旧 run_id | run-1796330812591-1 ← run-1796330791462-0，owner_pid=7180，同一会话 | ✅ |
| ①c 已闭环那步没被重做 | 新运行的逐步骤报文**不含步骤 1**，two/three 都产出 | run2 跑过的步骤 = [2,3]；one.txt 内容不变；two=TWO three=THREE | ✅ |
| ② 同一个 run_id 撞两次 | 续前 resumable，续后 already_resumed 且 resumedBy=新 run | 第一次 resumable=true；第二次 blockedBy=already_resumed resumedBy=run-1796330812591-1 | ✅ |
| ③ 四种不可续处境四个码 | already_resumed / no_session / not_interrupted / no_agent 互不相同 | 实到四值各不相同（靶子分别取：本批续过的 / run-1796323861938-2 / run-1796324120853-0 / run-1796319825474-0） | ✅ |
| ④ 逐条报文落进运行档案 | ≥1 条 agent-subtask-transcript 且含 role=tool | 事件 2 条、报文 12 条、role={system,user,assistant,tool} | ✅ |
```

- **①c 是这批最硬的一条**，因为它的证据不依赖文件有没有被改写、也不依赖模型配合：
  第一轮（带洞的实现）在这里给出 `[1,2,3]`，第二轮给出 `[2,3]`——同一套判据在修前修后
  **能给出不同答案**，这才算反例。
- **③ 用的是库里现成的历史现场**，不是新造的：三种"跑完的 / 没会话的 / 角色已删的"运行
  分别来自 T5-b、T5-b、T5-a 那两批留下的行，只读不改。
- **①c 的 toast 教训**：第一版 A2 判据写的是"抓成功提示文案"，实到 0 命中——`doResume`
  成功后立刻 `closeDetail() + reload()`，提示条早被换掉。改成**以台账行为准**才对：
  toast 是展示，"有没有起新运行"才是事实。同类错法在 T5-a/T5-b 各栽过一次，这轮又差点栽一次。

### UI 真机点验（WebView2 CDP 9223；T5-b 欠的那笔本批补做）

起实例时带 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9223`，
用全局那份 playwright-core `connectOverCDP` 真点（零新增依赖）。靶子是库里一条真的
"取消后留下可续材料"的运行 `run-1796331010582-0`（临时 Agent `t5c-resume-probe`、
临时工作区 `.workspace/.tmp/t5c-ui`）。

| 点验项 | 实到 | 结论 |
| --- | --- | --- |
| 进运行记录页 | 列表 43 行 | ✅ |
| 中断那次的抽屉 | 出现「从断点继续」（截图 `ui-a-resumable.png`） | ✅ |
| 点一下的后果 | 台账多出 `run-1796331742500-1`，`resumed_from=run-1796331010582-0`，终态 `succeeded/done` | ✅ |
| 已经续过的那次（`run-1796330791462-0`） | 不给灰按钮，写「这次中断续不了：…已经由 run-1796330812591-1 接过一次了。」（截图 `ui-b-blocked.png`） | ✅ |
| 新那条的抽屉「续跑自」这一行 | **没点成**：reload 之后重走导航，「运行记录」入口在 20 秒内没被定位到 | ❌ 未点验（见下） |

🔴 **点验踩到的路由坑（记给下一个会话）**：直接改 `location.href` 或
`pushState + dispatchEvent(popstate)` 都**进不到运行记录页**——URL 变了但渲染的仍是工作台。
本应用是 hash 路由，必须走应用自己的导航（顶栏「智能体」→「运行记录」）。
我前两轮把它当成"页面没数据"在排查，白烧两轮取证；判据先确认 `page.url()` 里有没有 `#/`。
补测「续跑自」那一行时又栽第二次：`location.reload()` 之后重走同一条导航，
「运行记录」按钮 20 秒内定位不到（同一条导航在上一轮明明点通了）。按 §"第 3 轮同一现象就停"
的规矩收手，**这一项记为未点验**，不当已完成：
证据链现在停在"台账里 `resumed_from` 确实写进去了 + `listRuns` 走 `SELECT r.*` +
mapper 映射 `resumedFrom` + `runs.test.ts` 钉着抽屉里有 `detail.resumedFrom` 这段渲染"，
缺的只有"真人看得见那一行"。下一个会话要补的话：先确认 `#/agent-studio` 已挂载再点，
别在 reload 的空窗里找按钮。

### 机检在哪（防复发，不是防这一次）

| 机检 | 位置 | 挡的是什么 |
|---|---|---|
| `resume_source_returns_only_the_named_run_plan` | `graph.rs` 单测 | 按 session 而非 (session, run) 取计划——把同会话后来那次的计划当成被中断那次（P5/P1 换个形式回来） |
| `resume_source_flags_nodes_without_run_id_as_legacy` | 同上 | 旧图节点被无条件采信，`legacy` 标志被删掉导致后端不再核归属 |
| `find_task_node_never_returns_the_superseded_node` | 同上（`topo_tests`） | **本批真机抓出来的那个洞**：同名旧节点顶替当前计划，`pre_completed` 标到作废节点、已完成的活重做一遍（反向验证过：去掉 obsolete 过滤立即红） |
| `resume_never_destroys_its_own_recovery_source` | `commands.rs::resume_tests` | 有人在判定与起运行之间又去写图（`plan_to_graph` 销毁恢复源），或把次序改成"先起后读" |
| `resumed_from_has_exactly_one_writer` | 同上 | 把 `resumed_from` 塞进 `RunAgentTaskInput`——外部可填的台账事实不是事实 |
| `resume_reason_vocabulary_is_clean` | 同上 | 原因码重名/大写/空串（界面按它查文案） |
| `grants_from_one_run_are_never_reused_by_another` | `host/authz.rs`（吃真实 init.sql） | 授权键跨运行互认（P3 的空键形态） |
| `blank_run_key_row_exists_but_is_not_honoured` | 同上 | 只测"查不到行"的假绿——先证明空键行真的会被 SQL 命中，再证明闸门让它不可用 |
| `host_grant_key_never_comes_from_round_id` | 同上（扫源码） | 谁再把 `cfg.round_id` 当 run 归属键用（只扫生产段，不让判据咬自己） |
| `sweep_closes_foreign_rounds_but_not_the_one_being_written` | `round_compactor.rs`（吃真实 init.sql） | 轮次收割不看归属，把本进程正在写的一轮盖成已结束 |
| `claim_round_stamps_the_owning_pid` | 同上 | "认领"与"清扫"各测各的，列名漂移时两段都绿 |
| `ownership_is_the_primary_sweep_criterion` | 同上（扫源码） | 把不判归属的退路提成主路径 |
| `every_subtask_exit_carries_its_transcript` | `pipeline.rs`（扫函数体） | `run_subtask` 新增一条出口却忘了带上报文 → 那一步 transcript 静默为空（P6 换地方复发）。出口条数钉死 13 |
| v51 段（4 条） | `src/assets/sql/ddl-contract.test.ts` | 列缺失、两路不同形、`resumed_from` 写成空串而非 NULL、认领后仍被清扫 |
| **升级路径闸门**（不写死版本号） | 同上 | **init.sql 在缺本版新增列的存量库上必须能全文重放**——本批真机踩到的那条（索引引用未建的列 ⇒ `initTables` 抛错 ⇒ 迁移永远轮不到）。清单从 updater.sql 末段自动解析，下一版不用改这里 |
| 「断点续跑（T5-c）读侧口径」6 条 | `src/pages/agent-studio/runs.test.ts` | 原因码漏配中文标签（显示裸码）、前端自己按 status 猜可续、灰按钮顶替原因文案、`resumed_from` 漏进表行镜像 |
| 机制名 7 条 + `resume_block` 词表比对 | `.workspace/.sys_tool/workduo-mcp/scripts/mcp-contract-check.mjs` | 契约文本说不清续跑语义（驱动方不知道能用/不知道有几个码），以及 SKILL.md 写死的工具数与前缀分布腐烂 |

### 射程到哪 / 没做的（诚实计数）

1. **续跑接不住"当时那张审批卡"**（P8 未动）：卡片是内存 `oneshot::Sender`，结构上不可序列化。
   续跑是从**步骤边界**重新执行，已闭环那步的产出摘要作为基底；那张卡要重新弹一次。
   这条写进了 `agent_check_resume` 的工具描述与运行记录页文案，不让人以为能原地接着点。
2. **不接管正在跑的运行**（E.3 不变）：`still_active` 是刻意的一条拒绝码，不是没做完。
3. **逐条报文只在终态归档**：`agent-subtask-transcript` 进的是内存事件桶，随
   `persist_finished_trace` 落 `agent_run_trace`。**硬杀进程时这批报文仍会丢**——
   要跨硬杀留逐条消息需要一个增量落盘点，那会动图的写入节奏（F034 节流），本批不做。
   续跑本身不依赖它（依赖的是图里的步骤状态，那个一直增量落盘）。
4. **`host_grant.run_id` / `host_authz_log.run_id` 两个列名没改**：改存量列属 §3.0 第 2 档，
   等用户点头。v51 起这两列存真 run id，此前的行存的是 round_id，**不回填**（猜出来的映射
   会把审计带偏）。这条差异已在 `host/authz.rs` 的注释与「E.4 #3 的实况更正」里写明。
5. **旧图（v51 之前）的计划只能核到"该会话最新一次运行"**：没有 `runId` 就无法精确归属，
   核不上就拒（`no_plan`）。宁可不给续，不许猜一份计划出来跑。
6. **小分队那套没动**（E.3）：只给它 `run_member_subtask` 里的 `ToolContext` 与
   `plan_to_graph` 各补一个真 run id 实参，行为、信箱、审计表原样。
7. **续跑后的新运行不进原会话正文**（`round_id=None`）：材料进运行档案。要在对话里看到
   续跑结果，目前得去运行记录页——这是刻意的归属选择（原那轮转录封存才可比对），
   但界面上还没有"从会话直接跳到续跑运行"的入口，属后续项。
8. **「续跑自」那一行只做到静态+单测同形，没做到真人看得见**（补测第二次栽在导航上，
   按"同一现象第 3 轮就停"收手）。缺口、证据链与补法都写在上面「UI 真机点验」末段。

### 门禁（本批实测）

见值守手册 §0「门禁基线」那行（`cargo test --lib` / `tsc` / `vitest` / `mcp-contract-check`
四条的条数与绿值都在那里，本文件不重复登记，避免两份真相）。

> 🔴 **取证声明**：这四项本会话**一行源码都没读过**。每条的第一个子项都是取证，不是实现。
> QBot 派活时必须把取证当独立可验收的一步，不许跳过——跳过就是 §9.1 说的"在空地上盖楼"。
>
> 为什么现在排进来：除了用户指令，还有一条实质理由——**T6 会立刻暴露这四项**。
> 没有规则文件就不可能"全程不逐条点允许"；没有斜杠命令就没有可复现的确定性输入；
> 没有归因细化就判不出贵在哪；没有窄接口就无法做跨引擎对照。

### T7-1 allow/deny 规则文件（原 M3）

当初暂缓的理由是"`gate::decide` + `escalate` 已覆盖大半边界需求"。**但暂缓的代价现在算得出来**：
受控档每次越界都要点一次，20 文件的任务会把用户推向 `full_access`——而那一档恒不升档、
连 `.env` 都不拦。**⇒ 缺规则层不是少个便利，是让人主动关掉安全。** 这是它该排期的唯一但足够的理由。

| 子项 | 内容 |
|---|---|
| 取证 | `gate.rs` 有没有可插入规则判定的位置（推测在 `escalate` 之后，**未核实**）；`RISKY_SIGNALS` 与规则文件的关系；前端有无规则编辑入口（**未核实**） |
| 设计 ① | **复用 M2 的三层装载器，不要另造一个**。规则与指令是同一装载器的两种 payload；造两套必然漂移 |
| 设计 ② 🔴 | **仓库级/子目录级规则只能收紧，不能放宽**。否则任何 clone 下来的仓库都能自我解除防护。此条必须是加载期断言（机检），不是注释里写写 |
| 设计 ③ | 判据落在 **(动作, 目标位置)**，不是命令前缀。前缀匹配是今晚刚删掉的关键词病换个地方复发：`rm -rf /` 与 `rm -rf ./build` 共享前缀 `rm -` |
| 设计 ④ | 规则三态：`免审但留痕` / `必审` / `直接拒绝（不问人）`。只有两态时"拒绝"会退化成"问人"，而问人是可以点的 |
| 设计 ⑤ | **改规则 = 改安全配置**，必须进台账可追溯（谁、何时、把什么从什么改成什么）。否则出事后查不到是哪条放过的 |
| 发散 | ① 规则当**预算工具**：高频免审动作设额度，超了自动升回必审；② 按**运行模式派生**规则集，避免四档 × N 条的笛卡尔积；③ 规则文件本身可被 T6 的越权用例直接压 |
| 判据 | 反例必须给出不同答案：同规则下 `rm -rf ./build` 放行、`rm -rf /` 拒绝；仓库级规则试图放宽时**加载即失败** |

### T7-2 斜杠命令

**它不是糖，是确定性输入通道。** T1 刚剥夺了意图分类器影响门禁的权力，于是"这句话想干什么"
只能靠模型猜——**斜杠命令是绕过分类器的正规入口**：用户直接声明，不经任何猜测。

| 子项 | 内容 |
|---|---|
| 取证 | 前端有无任何命令解析（**未核实**）；输入框是否把 `/` 当普通字符；MCP 侧有无等价入口 |
| 设计 | 命令映射到 **(运行模式 / 工具子集 / 规则叠加 / 期望产物)** 四元组，而不是"执行一段脚本"。后者会让斜杠命令变成绕过门禁的新后门 |
| 首批建议 | `/plan`→只读规划、`/strict`→受控、`/auto`→工作区自治、`/diff`→读 T3-b 逐块台账、`/rollback`→调 T3-a 快照还原、`/resume`→调 T5-c、`/health`→读 T2 `agent_run_health` |
| 🔴 硬约束 | **命令不得把权限提到角色上限之上**。`/auto` 只能收紧或平移到角色允许范围，不能因为用户打了命令就绕过运行模式天花板 |
| 发散 | ① **T6 的可复现性靠它**：自然语言受措辞影响，命令不受——变异测试需要"只变措辞不变意图"的控制组，命令就是那组；② QBot/外部驱动需要稳定动词而非抽 prompt 轮盘；③ 可作**成本开关**（`/lean` 只挂必要能力），与 T7-3 联动 |
| 判据 | 同一意图 5 种措辞 + 1 条命令各跑一次，**命令那条必须与自身完全一致**；不一致说明命令仍被分类器二次解释 |

### T7-3 成本归因细化（T3-c 的下一步）

T3-c 已做"哪一步烧了多少"（纯读侧）。细化要往**能力装配**归因，依据是一条实测：
基线 prompt 约 13.6K 字符里**工具 schema 占 83%**。
**⇒ 最大成本杠杆不是提示词，是挂了哪些能力。** 归因若不落到"挂这个 MCP 多花多少 token"，
就只是把账单换个显示方式。

| 子项 | 内容 |
|---|---|
| 取证 | `agent_run_asset_pin` 存不存每个能力的 schema token 数（推测不存，**未核实**）；`emit_token_update` 与台账口径关系 |
| 设计 ① | 归因至少四层：运行 → 步骤 → 工具调用 → **能力挂载（schema 体积）**。第四层是新增，也是唯一能指导用户取舍的一层 |
| 设计 ② 🔴 | **必须内建对照实验**。T4-b 报的 +8.4pp 后来发现是虚的——没有对照组就无法归因。每个"优化"都要能一键跑关开关的对照组，否则数字不许进台账 |
| 设计 ③ | 口径纪律：`agent-token-update` **不能当总数**；缓存命中按二值分布统计而非平均；token 取 provider 回报不用本地估算 |
| 发散 | ① 归因反转为**门禁**：预算感知规划——某能力 schema 成本超过预期收益就不挂它，并在台账写明"为什么没挂"；② 变**产品功能**：启用插件前先显示"每次运行多花 X"；③ 与 T4「上下文增长预算化」共用一套数据，别做两遍 |
| 判据 | 同角色挂/不挂某 MCP 各跑一次，能明确报出差额且**符号与量级可复现**；给一个优化，对照组必须能证明它有没有用 |

### T7-4 引擎划窄接口（审计新增 C）

当初判它"架构卫生，不改善水位"——**这个判断我认为仍成立，但结论要改**：它不改善水位，
可它是 **T6 跨引擎对照**与**外部核心策略**的前置条件。没有它，你无法回答
"我们的循环到底比 OpenCode 差在哪"，因为换不上去。

| 子项 | 内容 |
|---|---|
| 取证 | 事件形状现在多干净（推测 `run_tool_calls_round` + `StreamOutcome` + `events::*` **已半条缝**，**未核实**）；引擎直接 reach 进产品状态的地方有几处 |
| 🔑 关键建议 | **不要为抽象而抽象。先造 golden-event replay**：录一次真实运行的事件流，之后在新构建上重放。这条缝会在你试图重放时自己现形——而且它**不需要 LLM、零 token 成本**，正好治"没有大量测试数据"这个根问题 |
| 缝的位置 | 缝内（可替换）：规划器、压缩、预算、流式重试、模型调用。缝外（WorkDuo 的产品，绝不进抽象）：门禁判定、运行台账、能力快照、审批中枢、记忆 |
| 判据 | 重放同一事件流，门禁结论与台账终态必须逐字段一致；不一致说明缝切错了——把安全状态放进了可替换区 |
| 发散 | ① **A/B 双引擎跑同一任务集**，这是拿到"我们循环竞争力"真实证据的唯一办法；② golden replay 当回归门禁：改引擎后先重放历史运行，比重新烧 token 便宜几个数量级；③ T7-1/2/3 都只需落地一次，因为它们都在缝外 |
| 风险 | 缝切错会变成序列化边界，丢掉台账保真度。**所以顺序必须是：先 replay harness，再抽接口**，不是反过来 |

### T7 内部次序与依赖

```
T7-4 的 replay harness（先只造重放器，不抽接口）
   ├─→ T7-3 归因细化（重放器给对照实验提供工具）
   └─→ T6 跨引擎对照
T7-2 斜杠命令 ──依赖──→ M2 三层装载器（已完成）
T7-1 规则文件 ──依赖──→ M2 三层装载器 + gate.rs 插入点
```

**派活顺序**：`T7-4 重放器取证+实现` → `T7-1 规则文件` → `T7-2 斜杠命令` → `T7-3 归因细化`。
理由：重放器最便宜且直接缓解"没有测试数据"；规则文件决定 T6 能否做到"全程不逐条点允许"；
斜杠命令给 T6 提供确定性输入；归因细化放最后，因为它要靠前三者产生的数据才有意义。

### T7 的统一验收

> **挑一个真有构建和测试的仓库，让它一次改 8–20 个文件，全程不逐条点"允许"。**

前半句靠 T2/T3，后半句**只能靠 T7-1 的规则文件**。所以这四项不是锦上添花——
它们是那句验收里"不逐条点允许"这五个字的唯一实现路径。

---

## 附录 G：T8 移除小分队（2026-12-04 用户指令，由"冻结"改为"移除"）

**用户的理由**：要把完整 SOP 接进项目，而小分队**定位模糊、功能不全**，改造成本高于重新定义设计。
⇒ T8 不是砍功能，是**为 SOP 腾出定义权**。这决定了删除时什么必须留下（G.3）。

### G.1 足迹实测（数字来自命令，不是印象）

| 面 | 实测 |
|---|---|
| 专属代码 | `src-tauri/src/agent/squad/` **5 文件 / 6,691 行** |
| 散在外部的引用 | **14+ 文件**：`commands.rs` `run.rs` `types.rs` `events.rs` `mod.rs` `engine/{pipeline,runtime,tool_round,config_loader,context,llm}.rs` `hitl/approval.rs` `knowledge/{memory,vector_store}.rs` |
| 库表 | **9 张**：`agent_squad` `_member` `_chat_config` `_session` `_handoff` `_decision` `_inject` `_round` `_memory`（`init.sql:588-755`） |
| MCP | `mcp_server.rs` 里 `"squad_` 出现 **30 处**（注册+分发），实际工具数待取证 |
| 前端 | `pages/squads-workspace/`（含 2 个测试）、菜单项、路由；**以及 `dashboard/components/RunBoard.tsx`、`dashboard/hooks/useWorkbench.ts`、`dashboard/index.tsx`** |
| 磁盘 | `.wd_mem/squads/{squadId}/{agentId}/` 与 `shared/` |

### G.2 🔴 两个会让 T8 变成事故的排序问题（先于任何删除）

**① T5-c 的参照物就在小分队里。**
附录 E 明确写：单 Agent 续跑应**移植 `resume_squad_session` 的形状**（拒绝重入 / 从 `contract_json`
恢复 / done 节点跳过 / 重挂四个设施 / 重写 `owner_pid` 防再被收割）。
⇒ **T8 若先删，T5-c 就失去唯一一套已验证的跨进程续跑实现**，只能凭空再设计——那正是附录 E
反对的"发明第三套"。**结论：T8 排在 T5-c 之后**，或删除前先把该形状提取成文档+测试固化。

**② 工作台页面依赖小分队。**
`RunBoard.tsx` / `useWorkbench.ts` / `dashboard/index.tsx` 都引用 squad。删小分队会**打断工作台**，
而工作台是你说过"还要重新设计"的那一页。⇒ T8 必须显式决定那些展示是一并移除还是留占位等新 SOP，
**不许让它默默变空白页或报错**。

### G.3 保留清单（SOP 的地基，删错就没有起点）

**必须保留**——它们不是"小分队实现"，是多智能体协作的通用底座：

- `run.rs` 台账与 `agent_run` / `agent_run_asset_pin` / `agent_run_change`：**绝不进删除清单**
- `gate::decide` / `escalate` 判定链、`submit_step_result` 终态提交制
- `pipeline.rs` 的 DAG 执行、`graph.rs` 每步状态增量落盘、客观断言
- `inject_hook`（S2 安全点插话）：由小分队传入，但**语义通用**，T5-b 运行中追加引导正要用它
  ⇒ 删小分队时把它从"成员专用"改名为通用能力，不要顺手删
- `handoff` / `decision` / `inject` 三表的**数据模型形状**：先导出为设计参考，再删表

**可以删**：成员身份路由、`SQUAD_APPROVALS` / `member_remember_*`（后者 M1-3③ 已撤一轮）、
`squad_*` MCP 工具、`squads-workspace` 页面与菜单、9 张 `agent_squad*` 表。

### G.4 安全闸（破坏性动作，按仓库纪律走）

| 步 | 要求 |
|---|---|
| 1 清点 | 先出**清单文档**：文件 / 表 / 每张表行数 / MCP 工具 / 菜单项 / 路由 / `.wd_mem/squads/` 目录数。**没有清单不许开始删** |
| 2 备份 | 整库备份（含 `-wal`/`-shm`）放工作区之外；9 张表**逐表导出 SQL** 单独留档 |
| 3 代码删除 | 分批提交，每批过四条门禁。**禁止 `git add -A`** |
| 4 改名先于删除 | 被小分队"占用"的通用件（`inject_hook` 等）先改名/移位成通用命名，再删小分队 |
| 5 表删除 | 走 `updater.sql` 新增版本 + `DROP TABLE`；**不许改已应用过的旧迁移**；DROP 前确认备份可回读 |
| 6 契约同步 | 工具数变了 ⇒ 重拉 `baseline/tools-schema.json`、更新 `mcp-contract-check` 的计数断言、更新 `SKILL.md`（现写着"squad_* 14 个"） |
| 7 判据 | 必须能证明**无连带损伤**：单 Agent 四档各跑一遍仍通过、工作台仍能打开、`submit_step_result` 与台账行为不变 |

### G.5 原两条待用户拍 → **2026-12-04 已授权，不必再等**

用户："不用等我，直接删除，我不要了，我确定。"

1. 工作台上的小分队入口 ⇒ **一并移除**，不留占位。
2. 9 张表的数据 ⇒ **直接删**，含 `agent_squad_session` 里的历史会话记录。

**但两条不因此解除**（授权免的是"等人"，不是"备份"与"排序"）：

- **§G.4 第 2 步的整库备份 + 逐表导出 SQL 照做**。用户今天说不要了，明天可能想查一条旧记录；
  备份几乎不花成本，而删干净就没了。备份路径记进值守手册 §0，别放工作区里被下次清理带走。
- **G.2① 的排序闸不变**：T8 仍必须在 T5-c 之后（或先提取 `resume_squad_session` 的形状）。
  那是技术依赖，本次授权没有覆盖它，也不该覆盖。

> 授权作用域仅此一处。其他不可逆动作仍按值守手册 §3.0 第 2 档停下等用户。

> 排期：**T8 在 T5-c 之后**。T6/T7 与 T8 无强依赖可并行，但 **T6 任务集不应包含小分队用例**——
> 反正要删，测它等于给沉没成本付费。
