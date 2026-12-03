# CURRENT —— 当前进行中（跨工具接续入口）

> 每次收工刷新本文件；详细脉络见 `archive/` 按日文件。
>
> **接续顺序**：先读 `MEMORY.md`（长期约定与铁律）→ 再读本文件 → 需要历史再翻 `archive/`。
> 说明：2026-10-09 起项目记忆统一在本目录（原 `.workbuddy/memory/` 已迁入并入库），换设备只需读本目录。

## 当前进行中（2026-12-03 刷新）

**AgentStudio 升级项目**（立项方案：`.workspace/.future/AgentStudio升级/AgentStudio升级方案-v1.md`）

| 里程碑 | 内容 | 净开发 | 状态 |
|---|---|---|---|
| M0 | 运行身份（`agent_run` 实体 + 起播建档 + 运行记录页） | 5 人日 | ✅ **真机 5 轮自测通过** |
| M1 | 模式（四档）与审批（副作用定档 + 终态由工具提交 + 取消分家） | 12 人日 | ✅ 完成（含 12-03 补做三项，见方案「M1-3③ 落地实况」） |
| M2 | 项目与规则（角色版本化、挂工程、三层指令、修模型参数覆盖与上限） | 10 人日 | ✅ **代码完成 + 真机四条判据通过**（schema v46，见方案「M2 落地实况」） |
| M3 / M4 | 权限规则文件 · 斜杠命令 · 排队追加 · 成本归因 | 20 人日 | ⛔ **已被方案 §4.1 的 T 序列取代**（12-03 用户重排：SOP 与小分队冻结，首要目标=把 Agent 做到 Codex / Qoder CN 水平） |
**T 序列（现行排期，见方案 §4.1 与各批「落地实况」）**
| 批次 | 内容 | 状态 |
|---|---|---|
| T1 | 拆安全耦合（分类器不再影响门禁；失败签名换成动作签名） | ✅ 2026-12-03 |
| T2 | 活体回路（工程声明「怎么算活着」，失败结构化回灌，`ended_reason=health_failed`） | ✅ 2026-12-03（v47） |
| T3-a | 快照绑到运行 + 前端一键回退 | ✅ 2026-12-03（v48） |
| **T3-b** | **逐块改动台账与按块撤销**（`agent_run_change` + 整文件恢复到运行前） | ✅ **2026-12-03 代码完成 + 真机复验通过**（v49，见方案「T3-b 落地实况」） |
| T3-c | 成本与耗时归因（纯读侧，聚合 `agent_run_trace.events_json`） | ✅ 2026-12-03 完成 + webview 真机点验 |
| T4 | 长跑可行性：**T4-a 已完成**（前缀稳定 + 缓存可观测 + 意图记账 + 连接复用）；T4-b 待拍方向 | 🟡 2026-12-03 T4-a 完成并真机实测 |
| T5 | 运行中追加引导 + 断点续跑 | ⬜ ≈2 人日 |

- **SOP 阶段划分不属于 M2**（用户 12-03 更正）：它填的是支柱二 = 编排层（任务与产物 / 门禁），
  与 `.workspace/.future/SOP重做/` 那份组织者控制台方案是同一件事的两半，两条线互不依赖。
- M2 交付的四件：`agent_definition_revision`（角色版本，起播引用时落版，台账角色钉改记 `v{N}`）、
  `agent_project_ref` + `agent_run.project_id`（授权集合 vs 本次绑定，越界不拦只标注）、
  `agent/engine/rules.rs`（全局 `~/.workduo/rules.md` + 子目录 `MEMORY.md`，仓库层通道未动，
  子目录 > 仓库 > 全局）、模型参数真生效（私有副本逐键覆盖 + camelCase→线协议名）与上限 3 全链路解除。
- M2 的可点现场（角色 `zz-m2-clickable` 与两个工程）已于 12-03 16:03 验完并清理，**当前库里没有留探针**。
- **T3-b 交付的四件**：`agent/change.rs`（LCS 逐块 + 落账 + 两条撤销命令）、v49 `agent_run_change` 四处同改、
  执行器那个 before/after 点落一行（顺带把两次 `PathGuard::check` 收成一次，同一文件的两种路径写法才归得起来）、
  运行记录抽屉「文件改动」区。撤销两道守卫：同文件更晚的未撤销改动 ⇒ 拒绝并点名压着的是哪几处；
  当前内容与记录的改后内容逐行不等 ⇒ 拒绝（清单外有人改过）。`move` / 非文本 / 超 4000 行的行 `hunks_json` 留 NULL，
  不给撤销按钮，文案分三种原因并统一指向「恢复该文件到运行前」（走 T3-a 那份整盘快照）。
- **T3-b 真机三条硬判据已过**（dev 实例 + 内建 MCP 驱动真实运行，非模拟）：撤 seq=3 后 `FOUR→four`
  而 seq=2 插入的那行**留着**（块级，整盘快照给不出）；再撤 seq=2 后与最初输入**逐字节**相同，
  连引擎顺手丢掉的 `` 都补回来；`hunks_json=NULL` 的行按块撤销被拒、`restore_file` 从真实快照逐字节取回。
- **T3-b 的 webview 点验已完成**（12-03 晚）：起应用带 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9223`，
  再用全局 `@playwright/cli` 自带的 playwright `connectOverCDP` 接进去，**零新增依赖**。
  四条判据真点通：拒绝原因留在框里且不动文件 / 只退一块 / 整文件逐字节回快照 / 新建文件被删掉。
  抓出三个真缺陷（都有机检）：`hunks_json` 蛇形键 vs TS 驼峰（页面显示「第 NaN 行」）、
  快照体积显示成「0 KB」、首页 `getTodayStats` 引用了不存在的 `agent_squad_round.end_time`
  （⇒ 永久挂「部分数据加载失败」，又被 `Promise.allSettled` 吞掉、控制台不打日志）。
  **口径改变**：M0 起每批挂的「webview 排版待他点」欠项到此为止，后续 UI 判据我自己能验。
  撤销/恢复**只有 Tauri 命令、没有 MCP 工具入口**——外部编程工具能整盘回退还不能按块撤销，
  补它要动 98 工具的 MCP 契约面，**待他点头**。
- 未验项（M2 遗留，诚实计数）：全局层只到单测（没在用户 home 建文件）、MCP 服务数那半没真跑 4 个服务、
  webview 排版仍待用户看。
- **T4-c 真实规模实测已完成（选 C 的结果），T4-b 方向据此改了**：靶子是 work-duo 源码的临时拷贝
  （10 个真实文件 / 44 次 LLM 调用 / 289s / 累计 prompt 371,901）。四条结论：
  ① 命中率真实值是 **51.4%**（探针数据给的 31% 把我上一轮的结论带偏了，已作废）；
  ② **A 砍基线只能省 4.9%，B 提命中率能省 38.6%**，差 8 倍——基线大头已经被缓存吃掉，
  砍它是在省「已经省过的部分」；
  ③ 命中失败是「整段 0」而非「命中一半」，间隔 2~6 秒的同任务相邻调用一次 97% 一次 0
  ⇒ 指向**上游 worker 分流**，不是我们的 prompt 写法。T4-b 该试 `prompt_cache_key` 透传；
  ④ T3-b 台账在真实负载下对得干净：17 次变更调用 vs 11 行台账，差的 6 行全是失败的编辑
  （old_str 未找到 / 歧义），失败没改内容就不该落行。
  顺带修掉我自己写的误导文案：「覆盖 44/44 次」会被读成 44 次都命中，
  改成「其中 30 次真命中（14 次报了 0）」，两个计数各钉一条断言。
  另记一条不属于 T4 的：13 步里那步纯检查的前置步骤烧了 55,621 prompt / 1m21s 还重试达上限被跳过，
  规划器给检查类活儿单开一步性价比很低，留给 T5，不在 T4 顺手改。
- **T4-a 交付的五件**（`tools.rs` 排序 / `pipeline.rs` 图摘要挪出 system / `llm.rs`+`events.rs` 缓存命中透传 /
  `intent.rs`+`runtime.rs`+`simple_chat.rs` 意图调用记账 / `llm.rs` 共享 HTTP 客户端）。
  真机跑了 3 步任务两轮 + 灰色地带提示词一轮，四轮全 `succeeded`，结论四条：
  ① 聚合网关**确实透传** `cached_tokens`，命中一次省 96~97%；但整体命中率只有 **5/16 ≈ 31%**。
  ② 命中率与调用间隔无关（间隔全在 1.3–6.9s，命中是 0 或 96% 的二值），
  与"是不是该子任务的首次调用"完全相关——**6/6 首轮全部不命中**。
  ③ 逐字相同的请求能命中（第二轮规划调用 `2816/2951 = 95%`），所以缓存机制是活的，
  只是我们的 ReAct 轮次天然不重复。⇒ **T4-b 不该指望自动缓存，该指望把 5.4K 基线本身变小**。
  ④ 意图记账被新加的非流式日志独立证实：`276(意图) + 2877(规划) = 3153` = 真库第三桶。
  顺带纠正 `llm.rs:355` 旧注释："非流式 input ~1.4K" 实测意图只有 **276** token。
- **T4-a 未验/待拍**：判据①"两轮首轮 prompt 相同"在真实架构下做不到（图摘要随持久化的图变化），
  已改成"messages[0] 逐字节相同"这条可判的口径。T4-b 的三个岔路（缩小基线 / 提高逐字重复率 /
  先用真实规模仓库重测曲线）**倾向第三个**，理由：现有数据全来自几行小文件的探针任务。
- **T3-c 交付的一件**：`src/core/mapper/run-cost.ts` 把事件流聚合成按步骤的 token 与耗时 + 抽屉「成本与耗时归因」区。
  **没新增写路径、没动 schema**。方案 C.2 那条判据（各步之和 ≈ 记账）核过 21 条真轨迹后是错的：
  规划与意图调用**不发 `agent-llm-usage`**，系统性少算 ~2900 token（一笔 1 步任务占整轮 23%）。
  改成三桶 + 三条互相独立的判据（逐次用量≤记账 / 台账=终态事件 / Σ步骤墙钟≤整轮），21/21 全过；
  恒真的「三桶相加=记账」写过、发现了、删了。`agent-token-update` 是分段累计值且取消时补发 0，
  **不能当校验源**（会在正常被取消的运行上报假红），这条结论记在 `run-cost.ts` 注释里防后人误用。
  真机样本：2 步运行 `9,754 + 4,886 + 2,919 = 17,559 = 记账`，最贵的一步是第 1 步。
- 基线数字（T4-a 后实测）：`cargo test --lib` **338**（零告警）｜`vitest` **275 / 31 文件**｜`tsc` 0 error｜
  `SCHEMA_VERSION` **49**｜dev 库基线 **25 run / 345 会话 / 12 角色 / 4 工程**（清理实验现场后复核过）。
- schema 版本：41 → 42（M0）→ 44（M1-2 run_mode）→ 45（删死列）→ 46（M2 定义层）→ 47（T2 活体回路）
  → 48（T3-a 快照绑定）→ **49**（T3-b 逐块改动台账）。
- 新增 Tauri 事件 `agent-run-started`；`agent-task-done` / `agent-task-error` 载荷加 `runId`；
  新增命令 `ws_snapshot_list` / `ws_snapshot_restore`（T3-a）、`agent_change_revert` / `agent_change_restore_file`（T3-b）。

- **RSI 本期不做**（用户决定）；**不参照 LoopForge**，对标 Claude Code / Codex / Cursor / WorkBuddy / Qoder CN。
- 判定：**不重写引擎**（Rust `agent/` 37,336 行），只推翻骨架四件 ≈4,200 行。
- **M0 真机自测结论**（经内建 MCP 驱动 5 轮，只读开库核对）：起播即建档、取消带终态原因、
  跑一半强杀后重启自动收敛为「中断」——三条全部验到；取消的运行保留部分 token。
- **自测顺带抓出两级回归并修掉**：F014 把 `run_task` 包进 `tokio::spawn` 后 task_local 作用域断了，
  导致 #8 per-run 轨迹隔离、F007 事件归属戳、`agent_run_trace` 三列归属**同时静默失效**
  （即外部工具经 MCP 读轨迹的通道此前一直是空的）。修法见
  `.workspace/.memory/archive/2026-12-02.md`，已加回归锚单测。

## 当前状态（2026-10-07 刷新）

### 代码走查修复：47 项全部开工，**43 项闭环，3 项残项 + 1 项误判已推翻**

> 🔴 **残项权威口径 = `.workspace/.fix/残项台账.md`**（优先于本文件与报告各节）。
> 2026-10-07 不看文档、直接逐节回读代码 + 跑测试核定；README 曾写「47 项全清」属表述失真。

**P0 致命 7 项（F001-F007）全部完成 ✅** —— MCP 信任协议（配对制）/ 脚本路径边界 / CSP + fs 收敛（凭据化签发，schema v40）/ DAG 双层断裂（字段名 + taskId 命名空间）/ kbFs 越界 / MCP 桥载荷校验 / 事件归属。均在 2026-10-02~10-04 完成。

**P1 严重 11 项（F008-F018）全部完成 ✅**（2026-10-05~10-06）—— F008 路径边界原语 `fs_helper::ensure_path_in_roots` / F009 命令边界 / F010 沙箱封网 / F011-F016 squad 状态机 CAS 化、owner_pid 清扫、run 级墙钟、panic 安全网、成员图原子写、board 读改写门 / F017 events 裸锁 / F018 前端测试基建 + ESLint。

**UI 致命 2 项（F036/F037）完成 ✅** —— CSS 令牌半失效（补 42 项真实缺失）+ .dark 块 163 处旧深色字面量令牌化。

**P2 与工程债主体完成 ✅** —— F019-F035 全清（含 F028 经 Rust 实测**证伪为误判**并补 4 项回归；**F024 亦经复核证伪「残 10 处未接线」，实际全部已接共享实现**）；F042/F047 首页 + 顶栏、F043 Monaco 懒加载（6.5MB→1.08MB）、F044 Field 自动关联、F045 列表 memo、F046 列表三态、F048 导入进度、F049 沙箱脚本可取消、F050 长列表、F051 Tag variant、F052 间距刻度。

**🔴 3 项真实残项**：

| 项 | 残缺内容 | 价值判断 |
|---|---|---|
| **F038 第二阶段** | `SquadEditorModal` 未拆，仍内嵌 `index.tsx` 531-1700 行（1170 行 / 10 个 useState）；4 个 Pane 与 `useSquadEditor` 未创建 | ✅ **唯一真技术债**，但需单独一轮定状态归属 |
| **F041 尾项** | 表单就地校验仅 squads 编辑器一处试点 | 随各表单下次改动顺带迁移 |
| **F028 子项** | symlink TOCTOU 未做（Windows 缺 `GetFinalPathNameByHandleW`） | 需用户决策（唯一带安全属性） |

**✅ F024 已完成（复核推翻此前判断）** —— 此前记「残 10 处 `lsRead`/`lsWrite` 未接线」属**误判**：实测那 10 处全部已在调用 `lsList`/`lsSave`，每处函数体仅 1 行；那层包装是必要的类型标注 + storage key 封装，**不该拆**。全项目仅 `config-mapper.ts:73/77` 直调 localStorage，属正确保留（存 `Record<string,string>` 字典非数组）。
**教训**：判定残项必须**回读函数体**，不能只数定义处 —— 文档对「已做/未做」的陈述本身也可能是错的。

**刻意保留 ≠ 缺口**（理由写在报告原文各节）：F050 不引入虚拟化库（流式动态高度风险高）；F051/F052/F046 存量走渐进迁移。

### 基线状态（2026-10-08 全量实测校准）

- 前端测试 **204 项 / 27 文件全绿**；Rust `#[test]` **250 项** + `#[tokio::test]` **19 项**（分布 37/81 文件）。
- Rust 规模 **81 文件 / 51,006 行**（`agent/` 占 34,829 = 68%）；前端 `src/` **320 文件**（127 ts + 116 tsx + 50 scss）。
- `tsc --noEmit` **0 error**；ESLint **0 error / 59 warning**（exhaustive-deps + shims 第三方 any，属可接受债）。
- 首屏体积 1.08MB（Monaco 懒加载 + manualChunks）。
- MCP 工具 **98 个**（引擎 15 + 模块发现 7 + UI 意图 76）；Tauri 命令 **102 个**；原生工具 21 个；Tauri 事件 17 个。

### 本日已提交（3 个 commit）
`17870f2` 沙箱取消两缺陷 / `3337d74` 呼吸灯三处 + 交付门禁舞台入口 / `d49c7d9` 文档口径修正。

### 🔴 最大遗留缺口：真机 UIA 回归从未跑过

连续多轮改动集中在 UI 层（组件拆分 / 令牌体系 / Field error / Tag variant / 表单校验 / 删除确认 / 长列表 / 导入进度 / Monaco 懒加载），单测 + tsc + ESLint **测不出「组件拆完页面还歪不歪」**。优先验：
1. **squads-workspace**（改动最集中）
2. **agent-studio 向导 1280px 断点**（`minWidth: 1200`，笔记本最常见宽度）
3. **沙箱「停止」按钮**（F049 只验了信号链路 + 代码路径，**未验真实进程树中断**）
4. 首页 dashboard 统计与入口跳转
5. chat 页 Field 自动 id + 令牌明暗切换
6. 列表三态在断网/断库下是否显示「加载失败 + 重试」

## 2026-10-09 晚间新增（未提交，工作区）

### dev / 生产环境隔离（本轮改动，`cargo check --locked` + `typecheck` 均通过）

- **问题**：本地 dev 与安装版共用 `%APPDATA%\com.workduo`，开发测试直接读写生产数据。
- **方案**：Tauri 数据目录由 identifier 决定（编译期，运行期不可改），故在 `src-tauri/build.rs` 对 debug 构建注入 `TAURI_CONFIG={"identifier":"com.workduo.dev"}`（tauri-build 会 merge 到 tauri.conf.json 之上；**只覆盖字符串字段，数组字段如 app.windows 是整体替换，不能碰**）。
- **改动**：`build.rs`（dev identifier + `WORKDUO_MCP_DEFAULT_PORT=18756`，逃生开关 `WORKDUO_DEV_IDENTIFIER=0`）/ `Cargo.toml`（build-dep serde_json，lock 无需改）/ `mcp_server.rs`（`default_mcp_port()` + 新命令 `mcp_server_port`）/ `lib.rs`（注册）/ `SecurityPanel.tsx`（配对示例端口不再写死）。
- **首次 dev 启动数据为空**，需沿用生产数据：`cp -r /c/Users/louis/AppData/Roaming/com.workduo /c/Users/louis/AppData/Roaming/com.workduo.dev`。

### 🔴 新发现的既有隐患（与上述改动无关）

`schemars 0.8.22`（tauri-build 依赖）与 rustc 1.97.1 不兼容：`BTreeMap` 现为 3 泛型参数，schemars 仍写 `BTreeMap<K,V>` → E0107。已用基线代码（不含本轮改动）复现同样失败，证明**全新编译必挂**；本机 `target/` 有缓存所以 dev 不受影响，**换机器 / CI 从零编译会失败**。待决：升 tauri-build 或锁 rustc 版本。

### 记忆写入口径（用户 2026-10-09 当日重申）

**禁止再往 `.workbuddy/` 写记忆，统一写 `.workspace/.memory/`。** 本轮曾误建 `.workbuddy/memory/2026-10-09.md`，已迁回 `archive/2026-10-09.md` 并删除该目录树；铁律已写入 `MEMORY.md`。

### 其他待办（沿袭）

- README 922 行重写已被回退，**仍待重做**（见 `.memory/README.md` 待办表）。
- 本轮改动未提交，push 由用户本人执行。

## 环境事实（跨设备必读）

- WorkDuo MCP：`127.0.0.1:18755/mcp`；驱动脚本：`.workspace/.sys_tool/workduo-mcp/scripts/`。
- `target/debug/work-duo.exe` 是 dev 构建，依赖 Vite `localhost:1420`；本机当前 Vite 需双栈监听（`npm run dev -- --host ::`），否则 Windows localhost 优先走 IPv6 时可能出现 WebView 空白/网络错误。
- 用户约定：工具只执行本地 commit，**push 永远由用户本人执行**。
