# WorkDuo 同源软件架构方案（脚手架蓝图）

> **本文定位**：系统架构层的「半成品生成说明书」。拿到本文即可搭建一套与 WorkDuo 同源的新软件——技术栈、目录骨架、分层纪律、工程红线全部固化；业务能力留空，由后续迭代填充。
>
> **事实源**：本文件派生自 `.workspace/.norms/`（frontend / backend / git-commit）与 WorkDuo 仓库现状。规范与代码冲突时以仓库为准并回改本文件。
>
> **适用**：新建同类桌面端软件（本地优先 / 数据自持 / 可扩展为 Agent 平台）。不适用的业务语义一律留空。

---

## 0. 一句话架构

**Tauri 2 桌面壳 + React 19 前端 + Rust 内核 + SQLite 单一数据源**，前端持有数据访问层（mapper），Rust 持有计算与原生能力，两者仅通过 Tauri command / event 通信。

```
┌────────────────────────── 桌面壳 (Tauri 2) ──────────────────────────┐
│  WebView (WebView2 / WKWebView)                                      │
│  ┌──────────────────────── React 19 前端 ─────────────────────────┐ │
│  │  pages/ (页面)  components/ (UI 封装)  core/ (mapper/file/ipc)  │ │
│  │  store/ (Redux theme)   router/ (HashRouter)   types/          │ │
│  └───────────────────────────┬───────────────────────────────────┘ │
└──────────────┬─────────────────────────▲──────────────┬──────────────┘
       command │ invoke                │ event        │ invoke
               ▼                       │              ▼
┌────────────────────────── Rust 内核 ───────────────────────────────┐
│  lib.rs (命令注册)  engine/ (调度)  plugins/ (扩展)  hitl/ (人机协同)│
│  agent/ (智能体)     squad/ (多智能体)  host/ (服务托管)            │
│                            │ direct read (引擎内)                    │
│                            ▼                                         │
│                    SQLite (本地单文件数据库)                        │
└──────────────────────────────────────────────────────────────────────┘
```

**核心分工（不可颠倒）**

| 层 | 持有 | 不许做 |
|---|---|---|
| 前端 mapper | 全部 SQL 与业务数据读写（经 tauri-plugin-sql） | 不碰 Rust 逻辑 |
| Rust 内核 | 计算、原生能力、编排、长任务 | 不做前端页面相关 |
| 通信 | 只经 Tauri command（请求-响应）/ event（单向推送） | 禁止共享内存/全局变量耦合 |

---

## 1. 技术栈选型

### 1.1 前端

| 维度 | 选型 | 版本 | 硬约束 |
|---|---|---|---|
| 框架 | React + TypeScript | 19.x / 5.x+ | `strict` + `noUnusedLocals` + `noUnusedParameters`；`typecheck` EXIT 0 才算完成 |
| 构建 | Vite | 7.x | 配置文件由维护者管理，不随需求改动 |
| 桌面壳 | Tauri | 2.x | 路由**必须** `HashRouter`（`tauri://` 无 SPA fallback） |
| UI 库 | antd | v5 | **必须**经 `src/components/ui` 封装；**禁**裸 antd |
| 图标 | lucide-react + 本地内联 SVG | — | **禁** `@ant-design/icons`；**禁** Tailwind v4 / Appica UI（已弃用） |
| 路由 | react-router-dom | v7 | `createHashRouter`，页面注册到 `core/router/index.tsx` + `paths.ts` |
| 状态 | Redux Toolkit（仅 theme slice）+ 页面级 useState | 2.x | 仅跨页面状态才加全局 slice |
| 样式 | SCSS，与 tsx 严格分离 | — | 颜色/尺寸只用 `var(--color-*)` 令牌；**禁**内联魔法数 |
| Markdown | react-markdown + remark-gfm | 9.x | 一律经 `components/markdown/MarkdownRenderer` |
| 包管理 | pnpm | — | 优先 pnpm |

**可选按需引入**（不要预装，用到再加）：`@xyflow/react`（流程图）、`echarts`（图表）、`monaco-editor`（代码编辑）、`katex + remark-math`（公式）、`mermaid`、`@monaco-editor/react`。

### 1.2 后端（Rust）

| 维度 | 选型 | 版本 | 说明 |
|---|---|---|---|
| 框架 | Tauri | 2.x | 命令注册集中在 `lib.rs` |
| 序列化 | serde / serde_json | 1.x | 全部 IPC 边界类型 |
| 异步 | tokio | 1.x | features：`sync` `rt` `time` `process` |
| HTTP | reqwest | 0.12 | features：`json` `stream` |
| 数据库 | tauri-plugin-sql（前端侧）+ sqlx（Rust 只读） | 2.0 / 0.8 | SQLite |
| 日志 | tracing + tracing-subscriber + tracing-appender | — | tracing = slf4j 门面，subscriber = 订阅器，appender = 滚动落盘 |
| 工具 | regex / zip / chrono / futures-util | — | regex 为线性时间实现，禁 ReDoS |
| Tauri 插件 | opener / fs / dialog / http / notification / store / sql / shell | 2.x | 按需装；shell 子命令走白名单 |

**默认不引入**：向量库（lancedb）、arrow 等重型依赖——除非确定要做向量检索，届单独独立项。

### 1.3 工程红线（生成即内置）

```text
前端：typecheck 0 error/0 warning 是唯一强制门禁
后端：cargo check 必过，涉逻辑跑 cargo test
调试期严禁跑 vite build / npm run build（dist 污染，tauri build 时才自动构建）
包管理：AI 只登记依赖进 package.json，绝不自行 pnpm i / npm install
提交：编码工具只 commit，用户本人 push
```

---

## 2. 目录骨架（新建项目直接照抄）

```text
<project-root>/
├─ .workspace/                  # 工程元数据（随模板带走）
│  ├─ .norms/                   # 开发规范（事实源，先改规范再改代码）
│  │  ├─ README.md              # 通用总则 + 索引
│  │  ├─ frontend.md            # 前端规范
│  │  ├─ backend.md             # 后端规范
│  │  └─ git-commit.md          # 提交协作规范
│  ├─ .sys_tool/                # 工程脚本（MCP 工具面、门禁、评测）
│  └─ .eval-results/            # 验收证据
├─ docs/                        # 设计文档（contracts / design 分目录）
├─ public/                      # 静态资源
├─ src/                         # ============ 前端 ============
│  ├─ main.tsx                  # 入口：挂 ThemeProvider + RouterProvider
│  ├─ App.tsx                   # 仅壳，不写业务
│  ├─ assets/sql/
│  │  ├─ init.sql               # DDL 单一事实源（头部 SCHEMA_VERSION）
│  │  └─ updater.sql            # 版本迁移（幂等重放）
│  ├─ components/
│  │  ├─ ui/                    # antd 封装层（Button/Card/Modal/Input…，index.ts 统一导出）
│  │  │  ├─ Button.tsx / Card.tsx / Modal.tsx / Input.tsx / index.ts
│  │  │  ├─ notify.tsx          # useNotify()：message/notification/modal
│  │  │  └── *.scss             # .app-* 类名，frame/variant 映射
│  │  ├─ icons/                 # 本地内联 SVG
│  │  ├─ markdown/MarkdownRenderer.tsx   # 富渲染唯一入口
│  │  └─ <domain>/              # 跨页面业务组件
│  ├─ core/
│  │  ├─ router/index.tsx       # createHashRouter + 路由表
│  │  ├─ router/paths.ts        # 路径常量（唯一来源）
│  │  ├─ mapper/*.ts            # 数据访问层：SQL 全在这里
│  │  ├─ file/*.ts              # 领域落盘（Tauri/localStorage 双路）
│  │  ├─ ipc/                   # command 名集中 + invokeCommand 封装
│  │  ├─ db/                    # SqlService（启动执行 init.sql）
│  │  ├─ store/persistence.ts   # KV 配置（loadConfig/saveConfig）
│  │  ├─ store/themeSlice.ts    # 唯一全局 slice
│  │  ├─ config/                # APP_NAME / isTauri / API_BASE
│  │  └─ logBridge.ts           # 前端日志透传到 Rust tracing
│  ├─ pages/<module>/           # 一页一目录：index.tsx + index.scss + components/
│  ├─ styles/                   # 全局样式 + 设计令牌（--color-* / --radius-*）
│  ├─ types/
│  │  ├─ core.d.ts              # 编译期枚举
│  │  ├─ database.d.ts          # DB 行实体（与 DDL 同步）
│  │  └─ shims.d.ts             # 懒加载库类型补齐
│  ├─ hooks/
│  └─ utils/                    # format.ts / logger.ts（禁 console.log 裸用）
├─ src-tauri/                   # ============ 后端 ============
│  ├─ Cargo.toml
│  ├─ tauri.conf.json
│  ├─ capabilities/default.json # 插件权限最小集
│  ├─ assets/sql/               # （可选）Rust 侧引擎表
│  └─ src/
│     ├─ main.rs                # 入口
│     ├─ lib.rs                 # 命令注册（generate_handler!）+ setup 钩子
│     ├─ logging.rs             # tracing 初始化（滚动文件）
│     ├─ fs_helper.rs           # 文件读写助手
│     ├─ net.rs                 # HTTP 封装
│     ├─ agent/                 # 智能体内核（可留骨架）
│     │  ├─ engine/             # runtime/config/planner/pipeline/tools/llm
│     │  ├─ plugins/             # 扩展与沙箱
│     │  ├─ hitl/                # 审批 / 门禁（oneshot 零死锁）
│     │  └─ knowledge/           # 记忆与检索（可留空）
│     ├─ squad/                 # 多智能体编排（可留空）
│     └─ host/                  # 服务托管（可留空）
├─ package.json                 # scripts: dev/build/preview/typecheck/tauri
├─ tsconfig.json                # strict + @/* 别名
├─ vite.config.ts               # @ 别名 + 1420 固定端口
├─ eslint.config.js
└─ .gitignore
```

---

## 3. 关键机制说明

### 3.1 数据面：SQL 在前端

```
Rust 命令  ──（不碰业务表）──▶  引擎内部表（sqlx 只读）
前端页面  ──▶ core/mapper ──▶ tauri-plugin-sql ──▶ SQLite
```

- 建表语句唯一写在 `src/assets/sql/init.sql`，`SCHEMA_VERSION` + `PRAGMA user_version` 判版本迁移
- **mapper 内禁止 `CREATE TABLE`**
- 异构参数 JSON 字符串落单列；时间统一 epoch 毫秒，ISO 在 mapper 层互转
- mapper 内统一 `if (!isTauri)` 回退 `localStorage`（浏览器调试兜底）

**🔴 DDL 变更红线**：`ALTER TABLE ADD COLUMN` 后 `tsc` 查不出占位符错位，必须人工核对每个 `INSERT INTO <该表>` 的三要素：
1. 列清单 2. `VALUES` 的 `?` 数量 3. 参数数组长度 —— 三者相等且顺序一致。漏补报错，串列则错值进错列（历史踩坑：created_at 被填成 off）。

### 3.2 通信面：command + event

| 方向 | 机制 | 约束 |
|---|---|---|
| 前端 → Rust | `invoke('cmd_name', args)` | 命令名集中在 `core/ipc/`；**禁组件裸 invoke** |
| Rust → 前端 | `emit('event_name', payload)` | 事件**只增不改**，破坏性变更升版本 |
| 人机协同挂起 | `oneshot` 通道（`hitl/`） | 挂起必须配超时 + 兜底决策，**零死锁** |
| 长期任务 | 异步 + 可取消 | 不挂死、不丢锁、不留孤儿 run |

**前端调用范式**：
```ts
// ✅ 正确：经 ipc 层封装
import { invokeCommand } from '@/core/ipc'
const res = await invokeCommand('get_items', { id })

// ❌ 禁止：组件裸 invoke / 散落 SQL
import { invoke } from '@tauri-apps/api/core'
db.select('SELECT * FROM items')
```

### 3.3 前端纪律（生成即内置）

- **数据访问**：`core/mapper/*.ts`（SQL 全在 mapper），组件禁直写 SQL、禁裸 invoke
- **持久化**：`core/file/`（Tauri/localStorage 双路）或 `store/persistence.ts`
- **类型分层**：编译期枚举 → `types/core.d.ts`；DB 行 → `types/database.d.ts`；运行期选项 → `core/file`
- **消息提示**：统一 `useNotify()`，**禁**静态 `import { message } from 'antd'`（脱离 App 上下文导致主题错位/被顶栏遮挡）
- **表单**：所有输入框必须 `autoComplete="off"`
- **布局**：一级页面根容器 `width: 100%`，**禁** `max-width + margin: 0 auto` 居中限制（桌面大屏浪费空间）；卡片网格 `repeat(auto-fill, minmax(260px, 1fr))`
- **文案**：纯中文或纯英文缩写（ID/URL/KB），**禁**「中文（English）」混排
- **hover**：无位移/缩放
- **重库懒加载**：重型前端库必须动态 `import()` + `shims.d.ts` 补类型

### 3.4 后端纪律（生成即内置）

- **消息序列闭环**：每条 `tool_call.id` 必有结果
- **终态铁律**：不挂死、不丢锁、不残留孤儿 run；长任务异步 + 可取消
- **能力事实源**：能力可用性由注册表（ToolRegistry）决定，prompt 不能替代注册
- **安全边界**：路径走工作区边界守卫；高危命令过审批门 + 白名单；沙箱=语言运行时隔离，**无 Rust 沙箱**（cargo 检查走宿主工具链）
- **SQL 幂等**：所有 DDL 可重跑
- **契约同步**：命令/事件变更必须同步前端类型与文档
- **日志**：`tracing` 带关键 id 可排障；前端关键链路经 `logBridge` 透传同一份日志

---

## 4. 生成一个新项目的执行清单

### Phase 1 · 骨架落地（0.5 天）

- [ ] 拷贝 `.workspace/.norms/` 全部规范文件到新项目
- [ ] 按 §2 目录骨架建空目录（`pages/` 先留 dashboard 空页占位）
- [ ] `package.json`：写入 §1.1 依赖清单 + scripts（`dev`/`build`/`typecheck`/`tauri`），**不执行安装**
- [ ] `tsconfig.json`：`strict` + `noUnusedLocals` + `noUnusedParameters` + `@/*` 别名
- [ ] `vite.config.ts`：alias + `server.port = 1420` + `strictPort`
- [ ] `src-tauri/`：`Cargo.toml` 依赖 + `tauri.conf.json` + `capabilities/default.json`

### Phase 2 · 前端基座（1 天）

- [ ] 设计令牌 `src/styles/`（`--color-*` / `--radius-*`，light/dark 双套）
- [ ] `components/ui/`：`Button` / `Card` / `Modal` / `Input` / `Select` / `Tag` + `index.ts` 统一导出
- [ ] `components/ui/notify.tsx`：`useNotify()`（`App.useApp()`）
- [ ] `core/router/`：`createHashRouter` + `paths.ts` + 顶栏 `MENUS`
- [ ] `store/themeSlice.ts` + `ThemeProvider`（驱动 `<html>` 的 `.light`/`.dark` + antd 算法）
- [ ] `core/db/SqlService`：启动执行 `init.sql`（`SCHEMA_VERSION` 判版）
- [ ] `core/ipc/`：`invokeCommand` 封装
- [ ] `utils/logger.ts`（替代裸 console.log）
- [ ] 占位页面 `pages/dashboard`（根容器 `width: 100%`）

### Phase 3 · 后端基座（1 天）

- [ ] `logging.rs`：tracing + 滚动文件 + `log_frontend` 通道
- [ ] `lib.rs`：`generate_handler!` 注册 3 个探活命令 + setup 执行 SqlService
- [ ] `fs_helper.rs`：文件读写助手（工作区边界守卫）
- [ ] `net.rs`：reqwest 封装（超时 + 重试）
- [ ] `hitl/`：审批/门禁骨架（oneshot + 超时兜底范式）

### Phase 4 · 验证与交付（0.5 天）

- [ ] `npm run typecheck` EXIT 0，0 warning
- [ ] `cargo check` 通过
- [ ] `npm run tauri` 启动，窗口正常、路由可跳、主题可切
- [ ] `.workspace/.norms/` 与实际代码对齐（冲突先改规范）

---

## 5. 新增功能的通用路径（不涉及业务抽象的架构套路）

| 想加什么 | 落在哪 | 必改契约 |
|---|---|---|
| 新页面 | `pages/<module>/` + `core/router/index.tsx` + `paths.ts` + 顶栏 `MENUS` | 路由表 |
| 新数据表 | `assets/sql/init.sql` + `core/mapper/*.ts` + `types/database.d.ts` | DDL（**必查三要素**） |
| 新后端命令 | `src-tauri/…` 实现 + `lib.rs` 注册 + `core/ipc/` 封装 | 命令契约文档 |
| 新事件 | Rust `emit` + 前端 `listen` | 事件文档（只增不改） |
| 新 UI 组件 | `components/ui/`（通用）或 `pages/<module>/components/`（页面私有） | — |
| 新交互挂起点 | `agent/hitl/`（必须配超时 + 兜底） | 挂起契约 |

---

## 6. 与 WorkDuo 的差异说明

本文抽取的是**架构层共性**（技术栈 / 目录 / 分层 / 纪律），**刻意剔除业务能力**：

| 保留（架构） | 剔除（业务） |
|---|---|
| 技术栈与版本锁定 | 具体业务模块（知识库/技能/MCP/小分队…） |
| 目录骨架与分层 | 各模块的领域类型与表结构 |
| 数据面/通信面机制 | 具体工具集与 Agent 能力 |
| 工程红线与门禁 | 业务验收用例 |

新项目落地后，业务能力按 Phase 5+ 逐项填充，**架构纪律全程不变**。

---

## 附：规范来源

| 文件 | 覆盖范围 |
|---|---|
| `.workspace/.norms/README.md` | 通用总则（事实源/注释 WHY/契约先行/密钥红线/死代码即删） |
| `.workspace/.norms/frontend.md` | 前端全量规范（技术栈/数据层/红线/交互/布局/构建/自检清单） |
| `.workspace/.norms/backend.md` | 后端全量规范（模块分层/架构不变量/数据分工/自检清单） |
| `.workspace/.norms/git-commit.md` | 提交协作（工具 commit、用户 push、commit 信息风格） |

> 规范与代码冲突时**先改规范再改代码**；本架构方案同样受此约束。