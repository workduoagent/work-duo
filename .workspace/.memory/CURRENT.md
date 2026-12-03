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
| M3 | 权限规则文件与沙箱边界统一 | 6 人日 | ⬜ 下一个 |
| M4 | 逐块 Diff、快照回退、斜杠命令、排队追加、成本归因 | 14 人日 | ⬜ |

- **SOP 阶段划分不属于 M2**（用户 12-03 更正）：它填的是支柱二 = 编排层（任务与产物 / 门禁），
  与 `.workspace/.future/SOP重做/` 那份组织者控制台方案是同一件事的两半，两条线互不依赖。
- M2 交付的四件：`agent_definition_revision`（角色版本，起播引用时落版，台账角色钉改记 `v{N}`）、
  `agent_project_ref` + `agent_run.project_id`（授权集合 vs 本次绑定，越界不拦只标注）、
  `agent/engine/rules.rs`（全局 `~/.workduo/rules.md` + 子目录 `MEMORY.md`，仓库层通道未动，
  子目录 > 仓库 > 全局）、模型参数真生效（私有副本逐键覆盖 + camelCase→线协议名）与上限 3 全链路解除。
- **留了可点现场**：dev 库角色 `zz-m2-clickable` 绑 `.workspace/.tmp/m2-a|m2-b` 两个工程，
  run `…-4`（v1）/ `…-5`（v2）；运行记录页抽屉里点角色钉的 `v1`/`v2` 可读回那一版定义正文。验完待删。
- 未验项（诚实计数）：全局层只到单测（没在用户 home 建文件）、MCP 服务数那半没真跑 4 个服务、
  webview 排版仍待用户看。
- 基线数字（M2 后实测）：`cargo test --lib` **302**｜`vitest` **249 / 30 文件**｜`tsc` 0 error｜
  `SCHEMA_VERSION` **46**。
- schema 版本：41 → 42（M0）→ 44（M1-2 run_mode）→ 45（删死列）→ **46**（M2 定义层）。
- 新增 Tauri 事件 `agent-run-started`；`agent-task-done` / `agent-task-error` 载荷加 `runId`。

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
