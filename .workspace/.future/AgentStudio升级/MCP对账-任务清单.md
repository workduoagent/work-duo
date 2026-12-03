# 下一轮交接件：M1 补做三项 + MCP 契约对账八条

> 顺序：**先 M1 补做 A→B→C，再 MCP 对账 1→8**（A 会改变对账基线，见文末依赖说明）。

> 2026-12-03 由上一会话（上下文耗尽）整理。新会话**直接从任务 1 顺着做到 8，中途别接别的活**。
> 权威口径见同目录 `AgentStudio升级方案-v1.md`；远端 HEAD = `683aabe`。

## M1 补做（三项，优先级高于下面的对账）

> 2026-12-03 上午核对：上一会话两次声称"M1 全部收口"是**记错了账**。
> 按方案支柱四原文核对，M1 里程碑定义的 6 项只完成 4 项，另 1 项验收做了一半。
> M0+M1 那 17 人日只走到约四分之三，"敢放手让它干活"这条线**尚未到**。

### A. 终态由工具提交（任务 #19）— 先做这个
方案原文：注入内部工具 `submit_step_result`（`done / blocked / failed` + 证据），
**流水线只认它；没提交 = 未完成**。参照 LoopForge `internal/runtime/gate_mcp.go:21`
（方案里唯一允许的外部参照）。

上一会话误记的原因：交付的是 `run::decide_terminal`——引擎从事件桶与降级清单
**推断**终态，不是工具**提交**终态。两回事。

要点：新工具副作用档位声明为 `Read`（只记账不写文件）；`success_criteria` 客观断言是
**证据来源**、`submit_step_result` 是**终态来源**，别写成互相覆盖；
回归测试必须能给出不同答案（模型自报完成但未提交 → 不算完成）。

### B. 取消语义统一（任务 #20）
方案原文：取消语义统一为一个值（现在 Approve/Skip/Cancel 四分裂）。
现状：`approval.rs:336` `cancel()` 与 `:377` `cancel_all()` 都发 `ApprovalOutcome::Skip`，
于是"用户取消整个任务"与"用户点了跳过这一步"共用同一个值和同一条降级原因。
**第 3 步把 Timeout 分出去之后这条分裂更显眼**（超时有自己的值了，取消还在冒充跳过）。
验收：任务挂审批卡时点取消，看台账 `status` / `ended_reason` / `error` 三样分别是什么。

### C. 四档模式各跑一遍的真机验收（任务 #21）
M1 验收判据原文：同一任务四档各跑一遍——规划档全程只读；自治档工作区内零打扰；
越界档必出一张卡且拒绝后那一步真的停了。
已真机跑过：`plan_only`（写类动作一律拒绝）、`controlled`（普通源文件不弹卡、`.env` 弹卡）。
**缺 `workspace_auto` 与 `full_access` 两档。**
`full_access` 那档要专门验它的承诺：连 `.env` 与出网都不弹卡（`gate.rs::escalate` 首行
对 FullAccess 直接 return None），但台账必须逐条留痕。

### 三项的次序与一条依赖
**A → B → C**。A 会改变 B 和 C 的判据：终态改成提交制之后，"取消"该记什么值、
"这一步真的停了"怎么断言，都得按新机制写；反过来先做 B/C，A 落地时它们要重跑。

**A 与下面 MCP 对账的依赖**：A 需要注册新工具，会改变 `tools/list` 的结果。
所以 A 做完之后，对账任务 1 的基线快照必须**重新拉一次**，别拿旧快照对。

---

## 为什么要做这件事（别把它当杂活）

WorkDuo 的内建 MCP（`127.0.0.1:18755/mcp`，99 工具）**就是产品本身**：Codex / WorkBuddy /
Claude Code 这类外部编程工具接进来，走的是同一条链路。上一会话驱动它做功能验证时，
工具描述与真实行为不一致**直接导致过错误结论**——`agent_get_status` 把台账里的
`partial / completed_with_skips` 报成 `done`，如果只信工具就会得出"运行都成功了"。

所以判据是：**描述骗了驱动方，驱动方的结论就不可信。** 这不是文档美观问题。

## 上一会话已确证并修掉的 4 处（新会话先复核没被回退）

| 缺陷 | 提交 | 复核方法 |
|---|---|---|
| `status` 词汇分裂（partial 被报成 done） | `fb9a91c` | 造一条含跳过的运行，比对工具报值与 `agent_run.status` |
| `wait_task_interactive` / `wait_task` 漏判 `cancelled`/`partial`/`blocked`/`failed` | `fb9a91c` | `run.rs` 测试 `every_terminal_status_is_recognised_by_waiters` |
| `agent_get_status` 描述写 `status(running\|done\|error)` + 必填实为 `run_id` | `683aabe` | 读 `mcp_server.rs` 该 tool(...) 块 |
| `agent_submit_approval` 的 `remember` 说"同信号不再询问"（本地机制已撤销） | `683aabe` | 同上 |
| SKILL.md 挂起语义四处变更 + 无人值守装配建议 | `3bcd0bd` | 读 `.workspace/.sys_tool/workduo-mcp/SKILL.md` |

## 任务清单

### 1. 拉全量 schema 建基线快照
`tools/list` → 落盘 `.workspace/.sys_tool/workduo-mcp/baseline/tools-schema.json`，
含 name / description / inputSchema（重点 `required` 与 enum）。
**必含断言**：工具数 == `mcp_server.rs` 里 `tool(` 的注册数。
连接器可能掉线，退路是直连 HTTP（范式见 `C:\Users\Administrator\AppData\Local\Temp\wd-mcp-drive.mjs`；
Windows 路径必须用正斜杠，反斜杠会在 bash→JSON 两层转义里炸）。

### 2. 只读工具最小入参逐个打
`*_list` / `*_get` / `agent_get_*` / `skill_read_file` 等，按「参数校验失败 / 语义错误 /
成功且形状符合描述」三类记账。抓 schema 漂移。
**写路径工具本任务不碰**，留给任务 5。

### 3. 描述里的机制名 grep 回代码【核心】
从工具描述与 SKILL.md 抽出所有机制名承诺：`记住该授权` / `同信号不再询问` / `L1 免弹` /
`planAutoApproveMode 当免审批开关` / `autoToolExecMode` / `host_grant` / `三层挂起` …
逐条 grep 回 Rust+TS 验证仍存在且语义一致。
每条产出：`描述原文 / 代码证据 file:line / 结论 一致|已失效|语义偏移`。
判"已失效"**必须给得出不同答案**（例：传 `remember=true` 后同键第二次仍弹卡才算反例成立）。

### 4. 枚举取值与真实产出对账
`agent_run.status`（succeeded|partial|blocked|failed|cancelled）、`ended_reason`
（done|completed_with_skips|orphaned|…）、`pending.kind`（tool|plan|recovery）、
`decision` 取值、recovery `tier`（A|B）、`run_mode` 四档。
做法：从 `agent_run` 全表统计实际出现过的 status×ended_reason 组合，与
`run.rs` 的 `status::` / `reason::` 常量表比对；描述里没有的取值算缺陷。
**别重复造** `is_terminal_status` 的覆盖测试，已存在。

### 5. 写路径工具清单与安全边界
逐个标注：是否需要明文凭证（`server_host_save` 按设计拒收 `secret`，只能走 UI）、
是否连带写别表（`server_host_delete` 连带清 `server_credential`）、能否回滚。
**必须点名这条纪律**：上一会话拿真服务器做"同值回写"，因 `ServerHostInput` 标了
`rename_all="camelCase"` 而传了下划线键，`pathDeny` 被 serde 当缺省、静默写成空数组。
→ **验写路径先造临时记录，绝不拿用户的真配置试。**

### 6. 观测类工具职责收敛 + 标准驱动循环
`agent_get_status` / `agent_wait_task` / `agent_wait_for_state`（新）/
`agent_get_run_progress` / `agent_get_run_trace` 五个都能看运行状态，定清各自边界。
已知：`agent_wait_task` 看不见门禁之间的切换，`agent_wait_for_state` 已覆盖
（实测 9.6s 抓到 tool→recovery 切换、1.57s 抓到审批卡出现）。
产出：SKILL.md 增加"标准驱动循环"一节 = `run_task` → `wait_for_state` 循环 →
按 `pending.kind` 分发三个 `submit_*`；并让 `agent_wait_task` 描述指向新工具。

### 7. 修确认为假的描述并同步契约文档
依赖 2/3/4/6 的结论。改 `mcp_server.rs` 的 `tool(...)` 描述/inputSchema +
`SKILL.md` 对应段落。
**两条纪律**：① 改一条描述就专门打一次那个输入；② 描述与代码**不能分两次保存**——
上一会话因分两次保存触发前端重载，导致封版号领先于语句、ALTER 永不执行，
事后靠 v44 幂等补做 + 封版键加内容指纹才治住。

### 8. 固化成可重复运行的契约校验脚本【核心】
交付 `.workspace/.sys_tool/workduo-mcp/scripts/mcp-contract-check.mjs`，输出机器可读结论：
① tools/list 与注册数一致；② 只读工具最小入参不报校验错；③ 描述抽出的机制名能在代码里
grep 到；④ 枚举取值与 `run.rs` 常量表一致；⑤ 违例逐条给 file:line。
静态部分（①③④⑤）**不依赖 App 在跑**；动态部分（②）18755 可达才跑，不可达就跳过并声明。
最后挂进同目录 `发布门禁流程.md`，让它成为改 MCP 后的默认动作。

## 环境提醒（上一会话实测）

- 判"实例是否含改动"只能比 `target/debug/work-duo.exe` 的 mtime 与源码 mtime；
  **PID 不能当重启信号**（重启后可能拿到同一个 PID）。`cargo.exe` 常驻是 `cargo run` 父进程，不代表在建。
- 取证期间改 `.rs` 会触发重编译并打断在跑的 run（后果：台账被启动清扫收敛成 `blocked/orphaned`）。
- 探外部连通性要用被验工具本身（`git ls-remote`），别用 `curl https://github.com`——
  上一会话被 curl 选中坏 IPv6 路由误导，得出"直连不通"的错误结论并据此建议改 git 配置。
- **推送不通时用他的本地 VPN 代理 `127.0.0.1:7897`**（常开工具，2026-12-03 他明确授权）：
  `HTTPS_PROXY=http://127.0.0.1:7897 HTTP_PROXY=http://127.0.0.1:7897 git push`。
  **只按命令带环境变量，不要写进 git config**（他的约束：配置改动只准仓库级、不许全局；
  且我的硬约束不允许改 git 配置）。当天实况：直连时好时坏，同一条 `git ls-remote`
  上午成功、下午报 `Failed to connect to port 443`，走代理立刻成功。
- 等待型 Monitor 只在终态出一行；`until` 的条件列表若以 `sleep` 结尾，只看最后一条退出码，循环会立刻退出。
- 迁移只在启动时跑；`user_version` 封上了才说明零语句报错。
